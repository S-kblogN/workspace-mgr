use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::git::GitRepo;
use crate::process;

#[derive(Debug, Clone, Serialize)]
pub struct BranchCleanupReport {
    pub status: &'static str,
    pub planned: Vec<BranchCleanupTarget>,
    pub deleted: Vec<BranchCleanupTarget>,
    pub skipped: Vec<SkippedBranch>,
    pub errors: Vec<CleanupFailure>,
    pub warnings: Vec<String>,
    pub remote_writes: bool,
}

impl Default for BranchCleanupReport {
    fn default() -> Self {
        Self {
            status: "not_run",
            planned: Vec::new(),
            deleted: Vec::new(),
            skipped: Vec::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
            remote_writes: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BranchCleanupTarget {
    pub branch: String,
    pub head_oid: String,
    pub pull_request: u64,
    pub local: bool,
    pub remote: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkippedBranch {
    pub branch: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CleanupFailure {
    pub branch: String,
    pub action: &'static str,
    pub error: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    number: u64,
    state: String,
    merged_at: Option<String>,
    merge_commit: Option<Commit>,
    head_ref_name: String,
    head_ref_oid: String,
    base_ref_name: String,
    is_cross_repository: bool,
}

#[derive(Deserialize)]
struct Commit {
    oid: String,
}

struct HostingRepository {
    host: String,
    path: String,
}

/// Cleanup is a best-effort follow-up to a successful refresh. Verification
/// and permission failures are reported without undoing the synchronized base.
pub fn execute(
    repo: &GitRepo,
    config: &Config,
    base_oid: &str,
    dry_run: bool,
) -> BranchCleanupReport {
    let mut report = BranchCleanupReport {
        status: if dry_run { "dry_run" } else { "complete" },
        ..BranchCleanupReport::default()
    };
    match plan(repo, config, base_oid, &mut report) {
        Ok(true) => {}
        Ok(false) => {
            report.status = "not_applicable";
            return report;
        }
        Err(error) => {
            report.status = "unavailable";
            report.warnings.push(format!(
                "merged-branch cleanup is unavailable; Git refresh remains successful: {error}"
            ));
            // Never apply a partial plan after a global verification failure.
            report.planned.clear();
            return report;
        }
    }
    if !dry_run {
        apply(repo, config, &mut report);
    }
    report
}

fn plan(
    repo: &GitRepo,
    config: &Config,
    base_oid: &str,
    report: &mut BranchCleanupReport,
) -> Result<bool> {
    repo.validate_remote_name(&config.git.remote)?;
    let Some(host) = hosting_repository(repo, &config.git.remote)? else {
        return Ok(false);
    };
    validate_push_destination(repo, &config.git.remote)?;
    let (locals, symbolic) = local_heads(repo)?;
    let remotes = remote_heads(repo, &config.git.remote)?;
    // A branch the listing leaves out is planned as one the remote does not
    // have. An answer without the shared branch proves no branch absent.
    if !remotes.contains_key(&config.git.branch) {
        return Err(crate::git::no_shared_branch(
            &config.git.remote,
            &config.git.branch,
            "a listing of its branches",
        ));
    }
    let default = remote_default(repo, &config.git.remote)?;
    let current = repo.current_branch()?;
    let branches = locals
        .keys()
        .chain(remotes.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    for branch in branches {
        let reason = if branch == config.git.branch {
            Some("configured base branch")
        } else if branch == default {
            Some("remote default branch")
        } else if current.as_deref() == Some(&branch) {
            Some("current branch")
        } else if symbolic.contains(&branch) {
            Some("symbolic local branch")
        } else {
            None
        };
        if let Some(reason) = reason {
            skip(report, &branch, reason);
            continue;
        }
        let proof = match merged_proof(repo, config, &host, &branch, base_oid) {
            Ok(Ok(proof)) => proof,
            Ok(Err(reason)) => {
                skip(report, &branch, &reason);
                continue;
            }
            Err(error @ Error::MissingCommand(_)) => return Err(error),
            Err(error) => {
                failure(report, &branch, "verification", error);
                continue;
            }
        };
        let local = locals.get(&branch);
        let remote = remotes.get(&branch);
        if local.is_some_and(|oid| oid != &proof.head_ref_oid) {
            skip(
                report,
                &branch,
                "local branch has new or unverified commits after the merged PR",
            );
            continue;
        }
        if remote.is_some_and(|oid| oid != &proof.head_ref_oid) {
            skip(
                report,
                &branch,
                "remote branch has new or unverified commits after the merged PR",
            );
            continue;
        }
        if remote.is_some() {
            match protected(repo, &host, &branch) {
                Ok(true) => {
                    skip(report, &branch, "protected remote branch");
                    continue;
                }
                Ok(false) => {}
                Err(error @ Error::MissingCommand(_)) => return Err(error),
                Err(error) => {
                    failure(report, &branch, "protection", error);
                    continue;
                }
            }
        }
        match repo.branch_worktrees(&branch) {
            Ok(paths) if !paths.is_empty() => {
                skip(
                    report,
                    &branch,
                    "branch is checked out in a worktree; its files and HEAD were preserved",
                );
                continue;
            }
            Err(error) => {
                failure(report, &branch, "verification", error);
                continue;
            }
            _ => {}
        }
        report.planned.push(BranchCleanupTarget {
            branch,
            head_oid: proof.head_ref_oid,
            pull_request: proof.number,
            local: local.is_some(),
            remote: remote.is_some(),
        });
    }
    Ok(true)
}

fn merged_proof(
    repo: &GitRepo,
    config: &Config,
    host: &HostingRepository,
    branch: &str,
    base: &str,
) -> Result<std::result::Result<PullRequest, String>> {
    let output = process::run(
        &hosting_command(),
        [
            "pr",
            "list",
            "--repo",
            &format!("{}/{}", host.host, host.path),
            "--head",
            branch,
            "--state",
            "all",
            "--limit",
            "100",
            "--json",
            "number,state,mergedAt,mergeCommit,headRefName,headRefOid,baseRefName,isCrossRepository",
        ],
        &repo.root,
    )?;
    let requests: Vec<PullRequest> = serde_json::from_str(&output.stdout).map_err(|error| {
        Error::message(format!("invalid merged-PR verification response: {error}"))
    })?;
    if requests.len() >= 100 {
        return Ok(Err(
            "PR query reached its limit; branch history is ambiguous".into(),
        ));
    }
    let requests = requests
        .into_iter()
        .filter(|pr| pr.head_ref_name == branch && !pr.is_cross_repository)
        .collect::<Vec<_>>();
    if requests.iter().any(|pr| pr.state == "OPEN") {
        return Ok(Err("branch has an open pull request".into()));
    }
    // Reused branch names retain multiple reviews. Do not guess which review
    // authorizes deleting the present ref, even if an older one was merged.
    if requests.len() != 1 {
        return Ok(Err(if requests.is_empty() {
            "no verified same-repository merged PR"
        } else {
            "branch has ambiguous or reused pull-request history"
        }
        .into()));
    }
    let pr = requests.into_iter().next().expect("one pull request");
    if pr.state != "MERGED" || pr.base_ref_name != config.git.branch {
        return Ok(Err("pull request is not merged".into()));
    }
    let timestamp = pr
        .merged_at
        .as_deref()
        .ok_or_else(|| Error::message("merged PR has no merge timestamp"))?;
    let merge = pr
        .merge_commit
        .as_ref()
        .ok_or_else(|| Error::message("merged PR has no merge commit"))?;
    if !crate::timestamp::is_rfc3339(timestamp) || !oid(&merge.oid) || !oid(&pr.head_ref_oid) {
        return Err(Error::message(
            "merged PR has invalid exact commit evidence",
        ));
    }
    let reachable = repo.is_ancestor(&merge.oid, base).map_err(|_| {
        Error::message("cannot verify the PR merge commit on the synchronized base")
    })?;
    if reachable {
        Ok(Ok(pr))
    } else {
        Ok(Err(
            "PR merge is not reachable from the synchronized base".into()
        ))
    }
}

fn protected(repo: &GitRepo, host: &HostingRepository, branch: &str) -> Result<bool> {
    let endpoint = format!("repos/{}/branches/{}", host.path, encoded_component(branch));
    let response = process::run(
        &hosting_command(),
        ["api", &endpoint, "--hostname", &host.host],
        &repo.root,
    )?;
    let value: serde_json::Value = serde_json::from_str(&response.stdout)
        .map_err(|error| Error::message(format!("invalid branch protection response: {error}")))?;
    value["protected"].as_bool().ok_or_else(|| {
        Error::message(
            "branch protection response did not positively identify its protection state",
        )
    })
}

fn apply(repo: &GitRepo, config: &Config, report: &mut BranchCleanupReport) {
    for target in report.planned.clone() {
        let check = (|| -> Result<bool> {
            verify_live_refs(repo, config, &target, target.remote)?;
            Ok(repo.branch_worktrees(&target.branch)?.is_empty())
        })();
        match check {
            Ok(true) => {}
            Ok(false) => {
                skip(
                    report,
                    &target.branch,
                    "mounted worktrees changed during cleanup",
                );
                continue;
            }
            Err(error) => {
                failure(report, &target.branch, "verification", error);
                continue;
            }
        }
        let mut deleted = target.clone();
        deleted.local = false;
        deleted.remote = false;
        if target.remote {
            let reference = format!("refs/heads/{}", target.branch);
            let lease = format!("--force-with-lease={reference}:{}", target.head_oid);
            let deletion = format!(":{reference}");
            match repo.run(["push", &lease, &config.git.remote, &deletion]) {
                Ok(_) => {
                    deleted.remote = true;
                    report.remote_writes = true;
                }
                Err(error) => {
                    failure(report, &target.branch, "remote", error);
                    continue;
                }
            }
        }
        if target.local {
            let result = (|| -> Result<()> {
                verify_live_refs(repo, config, &target, false)?;
                repo.ensure_branch_not_checked_out(&target.branch)?;
                repo.run([
                    "update-ref",
                    "--no-deref",
                    "-d",
                    &format!("refs/heads/{}", target.branch),
                    &target.head_oid,
                ])?;
                Ok(())
            })();
            match result {
                Ok(()) => deleted.local = true,
                Err(error) => failure(report, &target.branch, "local", error),
            }
        }
        if deleted.local || deleted.remote {
            if let Err(error) = remove_tracking_ref(repo, config, &target) {
                failure(report, &target.branch, "tracking", error);
            }
            report.deleted.push(deleted);
        }
    }
}

fn verify_live_refs(
    repo: &GitRepo,
    config: &Config,
    target: &BranchCleanupTarget,
    remote_present: bool,
) -> Result<()> {
    let local = repo.optional_oid(&format!("refs/heads/{}", target.branch))?;
    let remote = repo.remote_branch_oid(&config.git.remote, &target.branch, &config.git.branch)?;
    if local.as_deref() != target.local.then_some(target.head_oid.as_str())
        || remote.as_deref() != remote_present.then_some(target.head_oid.as_str())
    {
        return Err(Error::message(
            "branch has new or changed commits during cleanup; its remaining refs were preserved",
        ));
    }
    Ok(())
}

fn remove_tracking_ref(
    repo: &GitRepo,
    config: &Config,
    target: &BranchCleanupTarget,
) -> Result<()> {
    let reference = format!("refs/remotes/{}/{}", config.git.remote, target.branch);
    if repo.optional_oid(&reference)?.as_deref() != Some(&target.head_oid) {
        return Ok(());
    }
    // HEAD and other symbolic aliases are repository configuration, not stale
    // cached branch tips. Never dereference one while removing a cache ref.
    if repo.symbolic_target(&reference)?.is_some() {
        return Ok(());
    }
    repo.run([
        "update-ref",
        "--no-deref",
        "-d",
        &reference,
        &target.head_oid,
    ])?;
    Ok(())
}

fn local_heads(repo: &GitRepo) -> Result<(BTreeMap<String, String>, BTreeSet<String>)> {
    let mut result = BTreeMap::new();
    let mut symbolic = BTreeSet::new();
    for entry in repo.refs_under("refs/heads/", false)? {
        let name = entry
            .name
            .strip_prefix("refs/heads/")
            .ok_or_else(|| Error::message("local branch listing escaped heads"))?;
        repo.validate_branch(name)?;
        if entry.symbolic_target.is_some() {
            symbolic.insert(name.to_owned());
        }
        result.insert(name.to_owned(), entry.oid);
    }
    Ok((result, symbolic))
}

fn remote_heads(repo: &GitRepo, remote: &str) -> Result<BTreeMap<String, String>> {
    let listing = repo.remote_heads(remote)?;
    let mut result = BTreeMap::new();
    for row in GitRepo::ref_rows(&listing, "invalid remote branch listing") {
        let (id, reference) = row?;
        let name = reference
            .strip_prefix("refs/heads/")
            .ok_or_else(|| Error::message("remote branch listing escaped heads"))?;
        if !oid(id) {
            return Err(Error::message("remote branch has no exact commit ID"));
        }
        repo.validate_branch(name)?;
        if result.insert(name.to_owned(), id.to_owned()).is_some() {
            return Err(Error::message("remote branch listing repeated a ref"));
        }
    }
    Ok(result)
}

fn remote_default(repo: &GitRepo, remote: &str) -> Result<String> {
    repo.remote_default_branch(remote)?
        .ok_or_else(|| Error::message("cannot identify the remote default branch safely"))
}

fn validate_push_destination(repo: &GitRepo, remote: &str) -> Result<()> {
    let fetch = repo.remote_urls(remote, false, false)?.stdout;
    let pushes = repo.remote_urls(remote, true, true)?.stdout;
    let urls = pushes
        .lines()
        .filter(|url| !url.is_empty())
        .collect::<Vec<_>>();
    if urls.len() != 1 || urls[0] != fetch.trim_end() {
        return Err(Error::message(
            "automatic branch cleanup requires exactly one push URL identical to the verified fetch remote; differing or multiple push destinations were preserved",
        ));
    }
    Ok(())
}

fn hosting_command() -> String {
    #[cfg(feature = "test-storage")]
    if let Ok(path) = std::env::var("WORKSPACE_MGR_TEST_GH") {
        return path;
    }
    "gh".into()
}

fn hosting_repository(repo: &GitRepo, remote: &str) -> Result<Option<HostingRepository>> {
    #[cfg(feature = "test-storage")]
    if std::env::var_os("WORKSPACE_MGR_TEST_GH").is_some() {
        return Ok(Some(HostingRepository {
            host: "example.invalid".into(),
            path: "owner/archive-fixture".into(),
        }));
    }
    let url = repo.remote_urls(remote, false, false)?.stdout;
    let raw = url.trim();
    let (host, path) = if let Some((_, value)) = raw.split_once("://") {
        let (authority, path) = value
            .split_once('/')
            .ok_or_else(|| Error::message("invalid Git repository URL"))?;
        (authority.rsplit('@').next().unwrap_or(authority), path)
    } else if let Some((authority, path)) = raw.split_once(':') {
        (authority.rsplit('@').next().unwrap_or(authority), path)
    } else {
        return Ok(None);
    };
    let path = path
        .trim_end_matches('/')
        .strip_suffix(".git")
        .unwrap_or(path.trim_end_matches('/'));
    let pieces = path.split('/').collect::<Vec<_>>();
    if pieces.len() != 2
        || pieces.iter().any(|piece| {
            piece.is_empty()
                || !piece
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        })
        || host.is_empty()
        || !host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-.".contains(&c))
    {
        return Ok(None);
    }
    if matches!(host, "gitlab.com" | "bitbucket.org" | "codeberg.org") {
        return Ok(None);
    }
    Ok(Some(HostingRepository {
        host: host.into(),
        path: path.into(),
    }))
}

fn encoded_component(value: &str) -> String {
    let mut result = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            result.push(byte as char);
        } else {
            result.push_str(&format!("%{byte:02X}"));
        }
    }
    result
}

fn oid(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn skip(report: &mut BranchCleanupReport, branch: &str, reason: &str) {
    report.skipped.push(SkippedBranch {
        branch: branch.into(),
        reason: reason.into(),
    });
}

fn failure(report: &mut BranchCleanupReport, branch: &str, action: &'static str, error: Error) {
    report.errors.push(CleanupFailure {
        branch: branch.into(),
        action,
        error: error.to_string(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_branch_listing_fails_when_git_skips_a_broken_ref() {
        let directory = tempfile::tempdir().unwrap();
        let repo = GitRepo::init_with_ref_files(directory.path());
        repo.run([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "fixture",
        ])
        .unwrap();
        repo.run(["symbolic-ref", "refs/heads/alias", "refs/heads/main"])
            .unwrap();
        let head = repo.optional_oid("HEAD").unwrap().unwrap();
        let (heads, symbolic) = local_heads(&repo).unwrap();
        assert_eq!(
            heads,
            BTreeMap::from([
                ("alias".to_owned(), head.clone()),
                ("main".to_owned(), head)
            ])
        );
        assert_eq!(symbolic, BTreeSet::from(["alias".to_owned()]));

        std::fs::write(directory.path().join(".git/refs/heads/broken"), "garbage\n").unwrap();
        let error = local_heads(&repo).unwrap_err().to_string();
        assert!(error.contains("refs/heads/broken"), "{error}");
    }

    /// What the cleanup of merged branches does when the Git remote
    /// answers with an HTTP `200` without a body, which Git reads as a
    /// remote without refs. Each test runs in a process of its own, with a
    /// stand-in for `gh` that knows one merged pull request.
    #[cfg(all(unix, feature = "test-storage"))]
    mod empty_answers {
        use super::*;
        use crate::git::empty_answer::{Remote, apart};
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::path::{Path, PathBuf};

        const GH: &str = "WORKSPACE_MGR_TEST_GH";

        struct Fixture {
            _temp: tempfile::TempDir,
            repo: GitRepo,
            bare: PathBuf,
            base: String,
            merged: String,
        }

        fn git(directory: &Path, arguments: &[&str]) -> String {
            process::run("git", arguments.iter().copied(), directory)
                .unwrap()
                .stdout
        }

        /// A checkout on `main` with the branch `merged`, both also on the
        /// remote, and a pull request that merged `merged` into `main`.
        /// The stand-in for `gh` is written where this process was told to
        /// find it.
        fn fixture() -> Fixture {
            let temp = tempfile::tempdir().unwrap();
            let bare = temp.path().join("remote.git");
            let root = temp.path().join("checkout");
            fs::create_dir(&root).unwrap();
            let repo = GitRepo::init_with_ref_files(&root);
            for (key, value) in [
                ("user.name", "Cleanup fixture"),
                ("user.email", "cleanup@example.invalid"),
                ("commit.gpgsign", "false"),
            ] {
                repo.run(["config", key, value]).unwrap();
            }
            git(
                temp.path(),
                &["init", "-q", "--bare", bare.to_str().unwrap()],
            );
            // The remote's own HEAD names its default branch.
            git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
            repo.run(["remote", "add", "origin", bare.to_str().unwrap()])
                .unwrap();
            repo.run(["commit", "-q", "--allow-empty", "-m", "work"])
                .unwrap();
            repo.run(["branch", "merged"]).unwrap();
            let merged = repo.optional_oid("refs/heads/merged").unwrap().unwrap();
            repo.run(["commit", "-q", "--allow-empty", "-m", "merge"])
                .unwrap();
            let base = repo.optional_oid("HEAD").unwrap().unwrap();
            repo.run(["push", "-q", "origin", "main", "merged"])
                .unwrap();
            let gh = PathBuf::from(std::env::var_os(GH).unwrap());
            let requests = temp.path().join("pull-requests.json");
            fs::write(
                &requests,
                serde_json::json!([{
                    "number":1,"state":"MERGED","mergedAt":"2026-07-12T20:00:00Z",
                    "mergeCommit":{"oid":base},"headRefName":"merged","headRefOid":merged,
                    "baseRefName":"main","isCrossRepository":false
                }])
                .to_string(),
            )
            .unwrap();
            fs::write(
                &gh,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = api ]; then echo '{{\"protected\":false}}'; exit 0; fi\ncase \" $* \" in\n*' --head merged '*) cat '{}';;\n*) echo '[]';;\nesac\n",
                    requests.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
            Fixture {
                _temp: temp,
                repo,
                bare,
                base,
                merged,
            }
        }

        impl Fixture {
            fn local(&self) -> Option<String> {
                self.repo.optional_oid("refs/heads/merged").unwrap()
            }

            fn remote(&self) -> String {
                git(&self.bare, &["for-each-ref", "--format=%(refname)"])
            }

            fn cleanup(&self) -> BranchCleanupReport {
                execute(&self.repo, &Config::default(), &self.base, false)
            }
        }

        /// The place of the stand-in for `gh`, which has to be known when
        /// the process of the test starts.
        fn tools() -> (tempfile::TempDir, String) {
            let tools = tempfile::tempdir().unwrap();
            let gh = tools.path().join("gh").to_str().unwrap().to_owned();
            (tools, gh)
        }

        #[test]
        fn a_remote_answered_by_itself_has_its_merged_branch_cleaned_up() {
            let (_tools, gh) = tools();
            if !apart!((GH, gh.as_str())) {
                return;
            }
            let fixture = fixture();
            let Some(remote) = Remote::serving(&fixture.repo, &fixture.bare, |_| false) else {
                return;
            };
            remote.answer_for(&fixture.repo, "origin");
            let report = execute(&fixture.repo, &Config::default(), &fixture.base, true);
            assert_eq!(report.status, "dry_run", "{:?}", report.warnings);
            assert_eq!(report.planned.len(), 1);
            assert_eq!(report.planned[0].branch, "merged");
            assert!(report.planned[0].local && report.planned[0].remote);
        }

        #[test]
        fn empty_answers_make_no_cleanup_plan_and_delete_no_branch() {
            let (_tools, gh) = tools();
            if !apart!((GH, gh.as_str())) {
                return;
            }
            let fixture = fixture();
            let Some(empty) = Remote::empty(&fixture.repo) else {
                return;
            };
            empty.answer_for(&fixture.repo, "origin");
            let report = fixture.cleanup();
            unavailable(&fixture, &report);
            assert!(empty.served() >= 1);
        }

        /// Nothing was planned or deleted, because the listing of the
        /// remote's branches did not hold the shared branch.
        fn unavailable(fixture: &Fixture, report: &BranchCleanupReport) {
            assert_eq!(report.status, "unavailable");
            assert_eq!(report.warnings.len(), 1);
            assert!(
                report.warnings[0].contains(
                    "Git remote \"origin\" answered a listing of its branches without the shared branch \"main\""
                ),
                "{:?}",
                report.warnings
            );
            assert!(report.planned.is_empty() && report.deleted.is_empty());
            assert!(!report.remote_writes);
            assert_eq!(fixture.local(), Some(fixture.merged.clone()));
            assert_eq!(fixture.remote(), "refs/heads/main\nrefs/heads/merged\n");
        }

        // Read as it is, an empty listing of the remote's branches (1) plans
        // the merged branch as one the remote does not have. No plan is
        // made from it.
        #[test]
        fn an_empty_branch_listing_makes_no_cleanup_plan() {
            let (_tools, gh) = tools();
            if !apart!((GH, gh.as_str())) {
                return;
            }
            let fixture = fixture();
            let Some(remote) =
                Remote::serving(&fixture.repo, &fixture.bare, |listing| listing == 1)
            else {
                return;
            };
            remote.answer_for(&fixture.repo, "origin");
            unavailable(&fixture, &fixture.cleanup());
            assert_eq!(remote.listings(), 1);
        }

        // The listing of the remote's branches (1) and of its default branch
        // (2) are answered by the remote, and the plan deletes the merged
        // branch here and on the remote. The listing that confirms the
        // branch before it is deleted (3) is answered empty: read as it is,
        // it would say the remote branch was gone. It is refused, and no
        // branch is deleted.
        #[test]
        fn an_empty_confirmation_deletes_no_branch() {
            let (_tools, gh) = tools();
            if !apart!((GH, gh.as_str())) {
                return;
            }
            let fixture = fixture();
            let Some(remote) = Remote::serving(&fixture.repo, &fixture.bare, |listing| listing > 2)
            else {
                return;
            };
            remote.answer_for(&fixture.repo, "origin");
            let report = fixture.cleanup();
            assert_eq!(report.status, "complete", "{:?}", report.warnings);
            assert_eq!(report.planned.len(), 1);
            assert!(report.planned[0].local && report.planned[0].remote);
            assert!(report.deleted.is_empty());
            assert_eq!(report.errors.len(), 1);
            assert!(
                report.errors[0].error.contains(
                    "Git remote \"origin\" answered a listing of its refs without the shared branch \"main\""
                ),
                "{}",
                report.errors[0].error
            );
            assert!(!report.remote_writes);
            assert_eq!(fixture.local(), Some(fixture.merged.clone()));
            assert_eq!(fixture.remote(), "refs/heads/main\nrefs/heads/merged\n");
        }
    }
}
