//! What one cleanup run asks once and shares between its groups.
//!
//! Deletion is permanent, so nothing here decides anything. The run only
//! avoids repeating a question whose answer cannot differ (a Git object named
//! by its full identity), opens one storage client instead of one per group,
//! and lets groups that need the remote's refs at the same moment share one
//! answer, provided that answer was requested after each of them began to
//! need it. Everything is behind a `Mutex`: groups may run on several threads.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::Duration;

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::archive_git_control::ControlOids;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::git::GitRepo;
use crate::hex::encode_lower;
use crate::native_s3::S3Client;

/// Every archive registry binding is a tag below this namespace.
pub(crate) const BINDING_NAMESPACE: &str = "refs/tags/workspace-mgr/archive-registry/";
/// Repeats of a Git network call (fetch, ls-remote) that Git could not
/// complete. Failing to reach the remote says nothing about its refs.
const GIT_NETWORK_RETRIES: usize = 3;

/// The shared branch and every registry binding, by exact ref name.
pub(crate) type RemoteRefs = BTreeMap<String, String>;

struct Answer {
    /// The run's clock when this answer was requested.
    asked: u64,
    refs: Arc<RemoteRefs>,
}

pub(crate) struct PurgeRun {
    remote: String,
    branch: String,
    client: OnceLock<S3Client>,
    connecting: Mutex<()>,
    remote_named: OnceLock<()>,
    /// Orders "began to need an answer" against "requested an answer".
    clock: AtomicU64,
    answer: Mutex<Option<Answer>>,
    base: Mutex<Option<String>>,
    bodies: Mutex<BTreeMap<String, String>>,
    controls: Mutex<BTreeMap<String, ControlOids>>,
    shown: Mutex<BTreeMap<(String, String), String>>,
    unmapped: Mutex<BTreeSet<String>>,
    listings: AtomicUsize,
    fetches: AtomicUsize,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // No guarded value is left half-updated by a panic: each is replaced whole.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn valid_oid(oid: &str) -> bool {
    [40, 64].contains(&oid.len()) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl PurgeRun {
    pub(crate) fn new(repo: &GitRepo) -> Result<Self> {
        let config = Config::load(repo)?;
        Ok(Self {
            remote: config.git.remote,
            branch: config.git.branch,
            client: OnceLock::new(),
            connecting: Mutex::new(()),
            remote_named: OnceLock::new(),
            clock: AtomicU64::new(0),
            answer: Mutex::new(None),
            base: Mutex::new(None),
            bodies: Mutex::new(BTreeMap::new()),
            controls: Mutex::new(BTreeMap::new()),
            shown: Mutex::new(BTreeMap::new()),
            unmapped: Mutex::new(BTreeSet::new()),
            listings: AtomicUsize::new(0),
            fetches: AtomicUsize::new(0),
        })
    }

    pub(crate) fn remote(&self) -> &str {
        &self.remote
    }

    pub(crate) fn branch(&self) -> &str {
        &self.branch
    }

    pub(crate) fn branch_ref(&self) -> String {
        format!("refs/heads/{}", self.branch)
    }

    /// The run's one storage client. Opening it checks, once, that the bucket
    /// keeps object versions.
    pub(crate) fn client(&self, repo: &GitRepo) -> Result<&S3Client> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let _connecting = lock(&self.connecting);
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = S3Client::from_repo(repo)?;
        let versioning = client
            .call_s3(
                "get_bucket_versioning",
                &json!({"Bucket":client.bucket}),
                None,
            )?
            .value;
        if versioning["Status"] != "Enabled" {
            return Err(Error::message(format!(
                "S3 bucket {:?} does not have object versioning enabled",
                client.bucket
            )));
        }
        Ok(self.client.get_or_init(|| client))
    }

    pub(crate) fn validate_remote(&self, repo: &GitRepo) -> Result<()> {
        if self.remote_named.get().is_none() {
            repo.validate_remote_name(&self.remote)?;
            let _ = self.remote_named.set(());
        }
        Ok(())
    }

    fn network<T>(&self, mut call: impl FnMut() -> Result<T>) -> Result<T> {
        let mut failed = 0;
        loop {
            match call() {
                // The last failure is returned as Git reported it.
                Err(Error::Command { .. }) if failed < GIT_NETWORK_RETRIES => {
                    failed += 1;
                    thread::sleep(crate::native_s3::retry_delay(
                        failed,
                        Duration::from_secs(1),
                        Duration::from_secs(8),
                    ));
                }
                other => return other,
            }
        }
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::SeqCst)
    }

    /// One remote answer for the shared branch and every binding. The fetch
    /// and push destination is checked with each question, so an answer never
    /// comes from a remote that pushes would not reach.
    fn ask(&self, repo: &GitRepo) -> Result<RemoteRefs> {
        self.validate_remote(repo)?;
        let fetch = repo.run(["remote", "get-url", "--all", &self.remote])?;
        let push = repo.run(["remote", "get-url", "--push", "--all", &self.remote])?;
        if fetch.stdout.lines().count() != 1 || fetch.stdout != push.stdout {
            return Err(Error::message(
                "archive coordination requires one identical verified Git fetch and push destination",
            ));
        }
        let branch = self.branch_ref();
        let bindings = format!("{BINDING_NAMESPACE}*");
        self.listings.fetch_add(1, Ordering::SeqCst);
        let listing = self.network(|| {
            repo.run([
                "ls-remote",
                "--refs",
                "--",
                &self.remote,
                &branch,
                &bindings,
            ])
        })?;
        let mut refs = RemoteRefs::new();
        for line in listing.stdout.lines() {
            let (oid, name) = line
                .split_once('\t')
                .ok_or_else(|| Error::message("invalid archive coordination ref response"))?;
            // Git also answers for a ref that merely ends in a pattern. Such
            // a ref, a malformed identity or a repeated name is not an answer.
            if !valid_oid(oid)
                || (name != branch && !name.starts_with(BINDING_NAMESPACE))
                || refs.insert(name.to_owned(), oid.to_owned()).is_some()
            {
                return Err(Error::message(
                    "ambiguous archive coordination ref response",
                ));
            }
        }
        Ok(refs)
    }

    fn refs_since(&self, repo: &GitRepo, need: Option<u64>) -> Result<Arc<RemoteRefs>> {
        let mut answer = lock(&self.answer);
        if let Some(known) = answer.as_ref()
            && need.is_none_or(|need| known.asked > need)
        {
            return Ok(known.refs.clone());
        }
        // A failed question leaves no answer behind.
        *answer = None;
        let asked = self.tick();
        let refs = Arc::new(self.ask(repo)?);
        *answer = Some(Answer {
            asked,
            refs: refs.clone(),
        });
        Ok(refs)
    }

    /// The remote's refs as answered to a question sent after this call
    /// began. Callers that arrive while another question is in flight wait
    /// for it and then share the next one: none is served an older answer.
    pub(crate) fn fresh_refs(&self, repo: &GitRepo) -> Result<Arc<RemoteRefs>> {
        let need = self.tick();
        self.refs_since(repo, Some(need))
    }

    /// Any answer of this run. Never the last word before a deletion.
    pub(crate) fn known_refs(&self, repo: &GitRepo) -> Result<Arc<RemoteRefs>> {
        self.refs_since(repo, None)
    }

    /// A refused confirmation must not leave its answer to a later reader.
    pub(crate) fn forget_refs(&self) {
        *lock(&self.answer) = None;
    }

    /// The registry bindings of an answer in the remote's own line format.
    pub(crate) fn binding_lines(refs: &RemoteRefs) -> String {
        refs.iter()
            .filter(|(name, _)| name.starts_with(BINDING_NAMESPACE))
            .map(|(name, oid)| format!("{oid}\t{name}\n"))
            .collect()
    }

    /// The shared branch as fetched once in this run, or as last advanced.
    pub(crate) fn base(&self, repo: &GitRepo) -> Result<String> {
        let mut base = lock(&self.base);
        if let Some(known) = base.as_ref() {
            return Ok(known.clone());
        }
        self.validate_remote(repo)?;
        self.fetches.fetch_add(1, Ordering::SeqCst);
        let fetched = self.network(|| repo.fetch_branch(&self.remote, &self.branch))?;
        *base = Some(fetched.clone());
        Ok(fetched)
    }

    /// The remote answered that the shared branch is at `tip`. Fetch again
    /// only if this revision is not the one already held.
    pub(crate) fn advance(&self, repo: &GitRepo, tip: &str) -> Result<()> {
        if !valid_oid(tip) {
            return Err(Error::message("invalid shared branch revision"));
        }
        let mut base = lock(&self.base);
        if base.as_deref() == Some(tip) {
            return Ok(());
        }
        let commit = format!("{tip}^{{commit}}");
        let held = |repo: &GitRepo| -> Result<bool> {
            Ok(repo.run_unchecked(["cat-file", "-e", &commit])?.success())
        };
        if !held(repo)? {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            self.network(|| repo.fetch_branch(&self.remote, &self.branch))?;
            if !held(repo)? {
                return Err(Error::message(format!(
                    "{}/{} changed while it was being inspected; retry",
                    self.remote, self.branch
                )));
            }
        }
        *base = Some(tip.to_owned());
        Ok(())
    }

    /// `git show <revision>:<path>`. The revision is a full object identity,
    /// so a file once read never changes; a failure is never remembered and
    /// is returned with Git's own words.
    pub(crate) fn shown(
        &self,
        repo: &GitRepo,
        revision: &str,
        path: &str,
    ) -> Result<std::result::Result<String, String>> {
        if !valid_oid(revision) {
            return Err(Error::message("invalid shared branch revision"));
        }
        let key = (revision.to_owned(), path.to_owned());
        if let Some(known) = lock(&self.shown).get(&key) {
            return Ok(Ok(known.clone()));
        }
        let output = repo.run_unchecked(["show", &format!("{revision}:{path}")])?;
        if !output.success() {
            return Ok(Err(format!(
                "git show {revision}:{path} failed: {}",
                output.stderr.trim()
            )));
        }
        lock(&self.shown).insert(key, output.stdout.clone());
        Ok(Ok(output.stdout))
    }

    /// The control body a full Git object identity names.
    pub(crate) fn body(&self, repo: &GitRepo, oid: &str) -> Result<String> {
        if let Some(known) = lock(&self.bodies).get(oid) {
            return Ok(known.clone());
        }
        let body = crate::archive_git_control::read_body(&repo.root, oid)?;
        lock(&self.bodies).insert(oid.to_owned(), body.clone());
        Ok(body)
    }

    /// The control identities of a complete receipt body, written to the
    /// local object store so that a bound identity can be read back.
    pub(crate) fn control_ids(&self, repo: &GitRepo, body: &str) -> Result<ControlOids> {
        let key = encode_lower(Sha256::digest(body.as_bytes()));
        if let Some(known) = lock(&self.controls).get(&key) {
            return Ok(known.clone());
        }
        let ids = crate::archive_git_control::object_ids(&repo.root, body, true)?;
        lock(&self.controls).insert(key, ids.clone());
        Ok(ids)
    }

    /// A directory above a retired object that had no registry when this run
    /// looked. This only saves attaching a proof: the deletion itself still
    /// reads the registry and refuses a mapping that has no proof.
    pub(crate) fn is_unmapped(&self, source: &str) -> bool {
        lock(&self.unmapped).contains(source)
    }

    pub(crate) fn mark_unmapped(&self, source: &str) {
        lock(&self.unmapped).insert(source.to_owned());
    }

    /// Git network calls this run made: (ref listings, branch fetches).
    #[cfg(test)]
    pub(crate) fn round_trips(&self) -> (usize, usize) {
        (
            self.listings.load(Ordering::SeqCst),
            self.fetches.load(Ordering::SeqCst),
        )
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    /// Routes every fetch and ref listing of `origin` through a script that
    /// records the call, whatever code path asked. While a file named
    /// `refuse.<n>` exists beside the log, a call removes one and fails.
    pub(crate) fn count_round_trips(repo: &GitRepo, directory: &Path) -> PathBuf {
        let log = directory.join("upload-pack.log");
        let script = directory.join("counting-upload-pack");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho call >> '{log}'\nfor refusal in '{directory}'/refuse.*; do\n  if [ -e \"$refusal\" ]; then rm \"$refusal\"; echo 'fixture remote is unavailable' >&2; exit 1; fi\ndone\nexec git upload-pack \"$@\"\n",
                log = log.display(),
                directory = directory.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        repo.run([
            "config",
            "remote.origin.uploadpack",
            script.to_str().unwrap(),
        ])
        .unwrap();
        log
    }

    pub(crate) fn round_trips(log: &Path) -> usize {
        fs::read_to_string(log)
            .map(|calls| calls.lines().count())
            .unwrap_or(0)
    }

    fn fixture() -> (tempfile::TempDir, GitRepo, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let repo = GitRepo {
            root: temp.path().join("repo"),
        };
        let remote = temp.path().join("remote.git");
        fs::create_dir(&repo.root).unwrap();
        repo.run(["init", "-q", "-b", "main"]).unwrap();
        repo.run(["config", "user.name", "Fixture"]).unwrap();
        repo.run(["config", "user.email", "fixture@example.invalid"])
            .unwrap();
        repo.run(["init", "-q", "--bare", remote.to_str().unwrap()])
            .unwrap();
        repo.run(["remote", "add", "origin", remote.to_str().unwrap()])
            .unwrap();
        fs::write(
            repo.root.join(".workspace-mgr.toml"),
            "[git]\nremote='origin'\nbranch='main'\n",
        )
        .unwrap();
        repo.run(["add", "."]).unwrap();
        repo.run(["commit", "-q", "-m", "fixture"]).unwrap();
        repo.run(["push", "-q", "origin", "main"]).unwrap();
        let log = count_round_trips(&repo, temp.path());
        (temp, repo, log)
    }

    fn head(repo: &GitRepo) -> String {
        repo.run(["rev-parse", "HEAD"])
            .unwrap()
            .stdout
            .trim()
            .to_owned()
    }

    #[test]
    fn run_is_shared_between_group_threads() {
        fn shared<T: Sync + Send>() {}
        shared::<PurgeRun>();
    }

    #[test]
    fn one_answer_covers_the_branch_and_every_binding_and_is_reused_only_when_requested_later() {
        let (_temp, repo, log) = fixture();
        let tip = head(&repo);
        let tag = format!("{BINDING_NAMESPACE}fixture");
        repo.run(["push", "-q", "origin", &format!("{tip}:{tag}")])
            .unwrap();
        repo.run([
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/tags/unrelated"),
        ])
        .unwrap();
        let run = PurgeRun::new(&repo).unwrap();
        let need_before_any_answer = run.tick();
        let first = run.fresh_refs(&repo).unwrap();
        assert_eq!(
            *first,
            RemoteRefs::from([("refs/heads/main".to_owned(), tip.clone()), (tag, tip)])
        );
        assert_eq!(round_trips(&log), 1);
        // A reader that only wants an answer of this run does not ask.
        run.known_refs(&repo).unwrap();
        assert_eq!(round_trips(&log), 1);
        // A caller that began to need an answer before that question was sent
        // shares it: this is how groups running together ask once.
        run.refs_since(&repo, Some(need_before_any_answer)).unwrap();
        assert_eq!(round_trips(&log), 1);
        // A caller that arrives after the question was sent asks again.
        run.fresh_refs(&repo).unwrap();
        assert_eq!(round_trips(&log), 2);
        assert_eq!(run.round_trips(), (2, 0));
        run.forget_refs();
        run.known_refs(&repo).unwrap();
        assert_eq!(round_trips(&log), 3);
    }

    #[test]
    fn unreachable_remote_is_asked_again_and_a_final_failure_keeps_gits_answer() {
        let (temp, repo, log) = fixture();
        let run = PurgeRun::new(&repo).unwrap();
        fs::write(temp.path().join("refuse.1"), "").unwrap();
        run.fresh_refs(&repo).unwrap();
        assert_eq!(round_trips(&log), 2, "one refusal, then the answer");
        fs::write(temp.path().join("refuse.1"), "").unwrap();
        run.base(&repo).unwrap();
        assert_eq!(round_trips(&log), 4, "a refused fetch is repeated too");
        for refusal in 0..=GIT_NETWORK_RETRIES {
            fs::write(temp.path().join(format!("refuse.{refusal}")), "").unwrap();
        }
        let error = run.fresh_refs(&repo).unwrap_err().to_string();
        assert!(
            error.contains("fixture remote is unavailable")
                || error.contains("Could not read from remote repository"),
            "{error}"
        );
        assert_eq!(round_trips(&log), 4 + GIT_NETWORK_RETRIES + 1);
        // The failed question left no answer behind for a later reader.
        run.known_refs(&repo).unwrap();
        assert_eq!(round_trips(&log), 4 + GIT_NETWORK_RETRIES + 2);
    }

    #[test]
    fn answer_naming_a_ref_that_only_ends_in_the_branch_or_another_push_destination_is_refused() {
        let (temp, repo, log) = fixture();
        let run = PurgeRun::new(&repo).unwrap();
        let tip = head(&repo);
        repo.run([
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/heads/x/refs/heads/main"),
        ])
        .unwrap();
        let error = run.fresh_refs(&repo).unwrap_err().to_string();
        assert!(error.contains("ambiguous"), "{error}");
        repo.run(["push", "-q", "origin", ":refs/heads/x/refs/heads/main"])
            .unwrap();
        run.fresh_refs(&repo).unwrap();
        let asked = round_trips(&log);
        let foreign = temp.path().join("foreign.git");
        repo.run(["init", "-q", "--bare", foreign.to_str().unwrap()])
            .unwrap();
        repo.run([
            "remote",
            "set-url",
            "--push",
            "origin",
            foreign.to_str().unwrap(),
        ])
        .unwrap();
        let error = run.fresh_refs(&repo).unwrap_err().to_string();
        assert!(error.contains("identical verified"), "{error}");
        assert_eq!(round_trips(&log), asked, "the remote was not asked");
    }

    #[test]
    fn shared_branch_is_fetched_once_and_again_only_for_a_revision_not_held() {
        let (temp, repo, log) = fixture();
        let run = PurgeRun::new(&repo).unwrap();
        let first = run.base(&repo).unwrap();
        assert_eq!(first, head(&repo));
        assert_eq!(run.base(&repo).unwrap(), first);
        assert_eq!(round_trips(&log), 1);
        run.advance(&repo, &first).unwrap();
        assert_eq!(round_trips(&log), 1);
        // Another checkout publishes a revision this one has never seen.
        let other = GitRepo {
            root: temp.path().join("other"),
        };
        repo.run([
            "clone",
            "-q",
            temp.path().join("remote.git").to_str().unwrap(),
            other.root.to_str().unwrap(),
        ])
        .unwrap();
        fs::write(other.root.join("later.txt"), "later").unwrap();
        other.run(["add", "."]).unwrap();
        other
            .run([
                "-c",
                "user.name=Other",
                "-c",
                "user.email=other@example.invalid",
                "commit",
                "-q",
                "-m",
                "later",
            ])
            .unwrap();
        other.run(["push", "-q", "origin", "main"]).unwrap();
        let later = head(&other);
        assert!(run.shown(&repo, &later, "later.txt").unwrap().is_err());
        run.advance(&repo, &later).unwrap();
        assert_eq!(round_trips(&log), 2);
        assert_eq!(run.base(&repo).unwrap(), later);
        // A file that could not be read was not remembered as unreadable.
        assert_eq!(
            run.shown(&repo, &later, "later.txt").unwrap().unwrap(),
            "later"
        );
        let missing = run.shown(&repo, &later, "absent.txt").unwrap().unwrap_err();
        assert!(missing.contains("absent.txt"), "{missing}");
        assert!(missing.contains("does not exist"), "{missing}");
        // A revision the remote does not have fails instead of being trusted.
        let unknown = "0".repeat(later.len());
        assert!(run.advance(&repo, &unknown).is_err());
        assert_eq!(run.base(&repo).unwrap(), later);
        assert_eq!(run.round_trips(), (0, 3));
    }
}
