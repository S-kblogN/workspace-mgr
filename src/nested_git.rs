//! Nested repositories are opaque local payloads, never part of the outer
//! repository's publication. Archive checks that boundary and leaves their
//! contents, pointers, runtime paths and external registrations untouched.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use walkdir::WalkDir;

use crate::error::{Error, IoContext, Result};
use crate::git::GitRepo;

/// Require every nested repository to be untracked and excluded by a shared
/// repository ignore rule. User/global rules alone cannot establish this
/// boundary for another checkout.
pub(crate) fn validate(repo: &GitRepo, source: &str) -> Result<()> {
    validate_roots(repo, &roots(repo, source)?)
}

fn validate_roots(repo: &GitRepo, roots: &[String]) -> Result<()> {
    if roots.is_empty() {
        return Ok(());
    }
    let literals = roots
        .iter()
        .map(|root| format!(":(literal){root}"))
        .collect::<Vec<_>>();
    let mut tracked = BTreeSet::new();
    for batch in crate::git::pathspec_batches(&literals) {
        let mut args = vec!["ls-files", "-z", "--"];
        args.extend(batch.iter().map(String::as_str));
        let output = repo.run_bytes(args, None)?;
        tracked.extend(
            output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .map(<[u8]>::to_vec),
        );
    }
    let rules = shared_ignore_rules(repo, roots, None)?;
    for root in roots {
        if contains_tracked_path(&tracked, root.as_bytes()) {
            return Err(Error::message(format!(
                "nested Git repository {root:?} is tracked by the outer repository (including gitlinks); remove it from the outer Git index and ignore the entire directory in a shared .gitignore"
            )));
        }
        let (source, pattern) = &rules[root];
        validate_shared_ignore_rule(root, source, pattern)?;
    }
    Ok(())
}

/// Check both the current boundary and the rules that the move will leave at
/// its destination. A task-local relative ignore travels with the task; a
/// root ignore tied to only its old absolute repository path does not.
pub(crate) fn validate_move(repo: &GitRepo, source: &str, destination: &str) -> Result<()> {
    let source = crate::path::repo_path(source, "archive source")?;
    let destination = crate::path::repo_path(destination, "archive destination")?;
    let roots = roots(repo, &source)?;
    validate_roots(repo, &roots)?;
    if roots.is_empty() {
        return Ok(());
    }
    let shadow = tempfile::tempdir().map_err(|source| Error::Io {
        path: std::env::temp_dir(),
        source,
    })?;
    let mut future_roots = Vec::new();
    let mut copied_rules = BTreeSet::new();
    for root in &roots {
        let nested = Path::new(root)
            .strip_prefix(&source)
            .map_err(|_| Error::message("nested Git root is outside archive source"))?;
        let future_root = Path::new(&destination).join(nested);
        let target = shadow.path().join(&future_root);
        fs::create_dir_all(&target).at(&target)?;
        // Copy precisely the rules Git can encounter on its way to this
        // directory, replacing the moved task's prefix where appropriate.
        let mut parent = future_root.parent();
        while let Some(directory) = parent {
            let current = if let Ok(within_task) = directory.strip_prefix(&destination) {
                Path::new(&source).join(within_task)
            } else {
                directory.to_path_buf()
            };
            let ignore = repo.root.join(current).join(".gitignore");
            if copied_rules.insert(directory.to_path_buf())
                && metadata(&ignore)?.is_some_and(|value| value.is_file())
            {
                let copied = shadow.path().join(directory).join(".gitignore");
                if let Some(parent) = copied.parent() {
                    fs::create_dir_all(parent).at(parent)?;
                }
                fs::copy(&ignore, &copied).at(&copied)?;
            }
            parent = directory.parent();
        }
        future_roots.push(crate::path::to_slash(&future_root));
    }
    let rules = shared_ignore_rules(repo, &future_roots, Some(shadow.path()))?;
    for (root, future_root) in roots.iter().zip(&future_roots) {
        let (source, pattern) = &rules[future_root];
        validate_shared_ignore_rule(future_root, source, pattern).map_err(|error| {
            Error::message(format!(
                "archive would leave nested Git repository {root:?} unignored at {future_root:?}: {error}; use a task-local relative .gitignore rule or a shared rule that also covers the destination"
            ))
        })?;
    }
    Ok(())
}

/// Return repository-relative roots without descending into their payloads.
/// Callers that scan storage metadata can skip these opaque directories.
/// This discovers controls from filesystem metadata only: no nested Git
/// command, pointer parsing, config read, or external-path access is performed.
pub(crate) fn roots(repo: &GitRepo, source: &str) -> Result<Vec<String>> {
    let source = crate::path::repo_path(source, "archive source")?;
    crate::path::reject_symlink_traversal(&repo.root, &source, "archive source")?;
    let source_path = repo.root.join(&source);
    let mut roots = indexed_gitlinks(repo, &source)?;
    let opaque = opaque_ignored_directories(repo, &source)?;
    let indexed_roots = roots
        .iter()
        .map(|root| repo.root.join(root))
        .collect::<BTreeSet<_>>();
    let mut entries = WalkDir::new(&source_path).follow_links(false).into_iter();
    while let Some(entry) = entries.next() {
        let entry = entry
            .map_err(|error| Error::message(format!("inspect nested Git boundaries: {error}")))?;
        if !entry.file_type().is_dir() {
            continue;
        }
        let relative_bytes = entry
            .path()
            .strip_prefix(&repo.root)
            .expect("walker is inside the repository")
            .as_os_str()
            .as_encoded_bytes();
        let ignored = opaque.contains(relative_bytes);
        let marker = match repository_marker(entry.path()) {
            Ok(marker) => marker,
            // The outer ignore boundary was established without reading this
            // directory's children. An inaccessible ordinary ignored tree
            // remains opaque rather than becoming an archive content gate.
            Err(Error::Io { source, .. })
                if ignored && source.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                entries.skip_current_dir();
                continue;
            }
            Err(error) => return Err(error),
        };
        // Ordinary directory names are payload, not workspace-mgr paths.
        // Only a real Git boundary needs conversion for the ignore query.
        if indexed_roots.contains(entry.path()) || marker {
            let relative = crate::path::relative_to(entry.path(), &repo.root, "nested Git root")?;
            roots.insert(relative);
            entries.skip_current_dir();
        } else if ignored {
            // Outer Git ignore declares this complete, untracked local tree.
            // Do not inspect or infer repositories hidden inside it, and do
            // not impose destination requirements on ordinary cache content.
            entries.skip_current_dir();
        }
    }
    // A gitlink can be listed below a containing repository, but only the
    // outer opaque boundary needs to be returned or checked.
    let mut result = Vec::<String>::new();
    for root in roots {
        if !result
            .iter()
            .any(|parent| root.starts_with(&format!("{parent}/")))
        {
            result.push(root);
        }
    }
    Ok(result)
}

fn opaque_ignored_directories(repo: &GitRepo, source: &str) -> Result<BTreeSet<Vec<u8>>> {
    let literal = format!(":(literal){source}");
    let tracked = repo.run_bytes(["ls-files", "-z", "--", &literal], None)?;
    let tracked = tracked
        .stdout
        .split(|byte| *byte == b'\0')
        .filter(|path| !path.is_empty())
        .map(<[u8]>::to_vec)
        .collect::<BTreeSet<_>>();
    let ignored = repo.run_bytes(
        [
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
            "--",
            &literal,
        ],
        None,
    )?;
    let mut candidates = BTreeSet::new();
    for path in ignored.stdout.split(|byte| *byte == b'\0') {
        let Some(directory) = path.strip_suffix(b"/") else {
            continue;
        };
        if !contains_tracked_path(&tracked, directory) {
            candidates.insert(directory.to_vec());
        }
    }
    if candidates.is_empty() {
        return Ok(BTreeSet::new());
    }
    let candidates = candidates.into_iter().collect::<Vec<_>>();
    let queried = candidates.iter().map(Vec::as_slice).collect::<Vec<_>>();
    let rules = repo.ignore_rules(&queried, "cannot inspect outer Git ignore boundaries")?;
    let mut opaque = BTreeSet::new();
    for (candidate, rule) in candidates.iter().zip(rules) {
        if rule.is_some_and(|rule| !rule.negated()) {
            opaque.insert(candidate.clone());
        }
    }
    Ok(opaque)
}

fn contains_tracked_path(tracked: &BTreeSet<Vec<u8>>, root: &[u8]) -> bool {
    let mut prefix = root.to_vec();
    prefix.push(b'/');
    tracked.contains(root)
        || tracked
            .range(prefix.clone()..)
            .next()
            .is_some_and(|path| path.starts_with(&prefix))
}

fn shared_ignore_source(raw: &[u8]) -> bool {
    let Ok(raw) = std::str::from_utf8(raw) else {
        return false;
    };
    let source = Path::new(raw);
    !source.is_absolute()
        && source.file_name().is_some_and(|name| name == ".gitignore")
        && !source.components().any(|component| {
            matches!(component, std::path::Component::ParentDir) || component.as_os_str() == ".git"
        })
}

fn indexed_gitlinks(repo: &GitRepo, source: &str) -> Result<BTreeSet<String>> {
    let listing = repo.run_bytes(
        [
            "ls-files",
            "--stage",
            "-z",
            "--",
            &format!(":(literal){source}"),
        ],
        None,
    )?;
    let mut roots = BTreeSet::new();
    for entry in listing.stdout.split(|byte| *byte == b'\0') {
        // Do not decode or constrain unrelated tracked payload names.
        if !entry.starts_with(b"160000 ") {
            continue;
        }
        let Some(separator) = entry.iter().position(|byte| *byte == b'\t') else {
            return Err(Error::message("invalid outer Git index listing"));
        };
        let path = std::str::from_utf8(&entry[separator + 1..])
            .map_err(|_| Error::message("nested Git index paths must be UTF-8"))?;
        roots.insert(path.to_owned());
    }
    Ok(roots)
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn repository_marker(directory: &Path) -> Result<bool> {
    if let Some(control) = metadata(&directory.join(".git"))? {
        // A zero-byte regular .git file is a common uv/cache marker. A
        // nonempty pointer is an opaque control regardless of whether its
        // external target remains available after a move.
        if control.is_dir()
            || control.file_type().is_symlink()
            || (control.is_file() && control.len() > 0)
        {
            return Ok(true);
        }
    }
    // Recognizable bare repositories have no .git directory. Recognize their
    // local shape without opening HEAD, config, objects, refs, or links.
    Ok(
        metadata(&directory.join("HEAD"))?.is_some_and(|value| value.is_file())
            && metadata(&directory.join("objects"))?.is_some_and(|value| value.is_dir())
            && (metadata(&directory.join("refs"))?.is_some_and(|value| value.is_dir())
                || metadata(&directory.join("packed-refs"))?.is_some_and(|value| value.is_file())),
    )
}

/// The source and pattern of the rule that decides each root, both empty
/// when no rule does. With a `shadow`, the roots are asked about in that
/// directory standing in for the work tree.
fn shared_ignore_rules(
    repo: &GitRepo,
    roots: &[String],
    shadow: Option<&Path>,
) -> Result<BTreeMap<String, (String, String)>> {
    let queried = roots.iter().map(String::as_bytes).collect::<Vec<_>>();
    let failure =
        format!("cannot verify the Git ignore boundaries for nested repositories {roots:?}");
    let decided = match shadow {
        Some(shadow) => repo.shadow_ignore_rules(shadow, &queried, &failure)?,
        None => repo.ignore_rules(&queried, &failure)?,
    };
    let text = |bytes: Vec<u8>| {
        String::from_utf8(bytes)
            .map_err(|_| Error::message("nested Git ignore rules must be UTF-8"))
    };
    let mut rules = BTreeMap::new();
    for (root, rule) in roots.iter().zip(decided) {
        let rule = match rule {
            Some(rule) => (text(rule.source)?, text(rule.pattern)?),
            None => (String::new(), String::new()),
        };
        rules.insert(root.clone(), rule);
    }
    Ok(rules)
}

fn validate_shared_ignore_rule(root: &str, source: &str, pattern: &str) -> Result<()> {
    if source.is_empty() || pattern.starts_with('!') {
        return Err(Error::message(format!(
            "nested Git repository {root:?} must be ignored as an entire directory by a shared .gitignore before archiving"
        )));
    }
    if !shared_ignore_source(source.as_bytes()) {
        return Err(local_ignore_error(root, Path::new(source)));
    }
    // Repository and task-local ignore rules are shareable by publication,
    // including a rule introduced by the archive's current task changes.
    // Git ignores symlinked .gitignore files, so no target is opened here.
    crate::path::repo_path(source, "nested Git ignore source")?;
    Ok(())
}

fn local_ignore_error(root: &str, source: &Path) -> Error {
    Error::message(format!(
        "nested Git repository {root:?} is excluded only by a machine-local ignore rule in {}; carry the rule in a repository or task .gitignore before archiving",
        source.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    struct Fixture {
        _temp: tempfile::TempDir,
        repo: GitRepo,
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .trim_end()
            .to_owned()
    }

    fn initialize(root: &Path) {
        fs::create_dir_all(root).unwrap();
        git(root, &["init", "-b", "main"]);
        git(root, &["config", "user.name", "Nested Git Test"]);
        git(root, &["config", "user.email", "test@example.invalid"]);
        git(root, &["config", "core.excludesFile", ""]);
        fs::write(root.join("README.md"), "fixture\n").unwrap();
        git(root, &["add", "README.md"]);
        git(root, &["commit", "-m", "Initial"]);
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("outer");
            initialize(&root);
            fs::create_dir_all(root.join("task")).unwrap();
            Self {
                _temp: temp,
                repo: GitRepo::discover(&root).unwrap(),
            }
        }

        fn write(&self, path: &str, bytes: impl AsRef<[u8]>) {
            let absolute = self.repo.root.join(path);
            fs::create_dir_all(absolute.parent().unwrap()).unwrap();
            fs::write(absolute, bytes).unwrap();
        }

        fn marker(&self, directory: &str) {
            fs::create_dir_all(self.repo.root.join(directory).join(".git")).unwrap();
        }
    }

    #[test]
    fn batched_nested_boundaries_keep_literal_paths_and_per_root_rule_failures() {
        let fixture = Fixture::new();
        for root in ["task/[literal]", "task/back\\slash", "task/with space"] {
            fixture.marker(root);
        }
        fixture.write(
            "task/.gitignore",
            "/[[]literal]/\n/back\\\\slash/\n/with space/\n",
        );
        validate(&fixture.repo, "task").unwrap();
        validate_move(&fixture.repo, "task", "archive/task").unwrap();
        fixture.write("task/.gitignore", "/[[]literal]/\n/back\\\\slash/\n");
        let error = validate(&fixture.repo, "task").unwrap_err().to_string();
        assert!(error.contains("task/with space"), "{error}");
        assert!(
            error.contains("must be ignored as an entire directory"),
            "{error}"
        );
        fixture.write(
            "task/.gitignore",
            "/[[]literal]/\n/back\\\\slash/\n/with space/\n",
        );
        fixture.write("task/with space/forced", "tracked\n");
        git(
            &fixture.repo.root,
            &["add", "-f", "--", ":(literal)task/with space/forced"],
        );
        let error = validate(&fixture.repo, "task").unwrap_err().to_string();
        assert!(error.contains("task/with space"), "{error}");
        assert!(
            error.contains("is tracked by the outer repository"),
            "{error}"
        );
    }

    #[test]
    fn task_local_unpublished_ignore_keeps_nested_payload_opaque() {
        let fixture = Fixture::new();
        fixture.marker("task/vendor");
        fixture.write("task/.gitignore", "/vendor/\n");
        fixture.write("task/vendor/pyvenv.cfg", "/old/task/location\n");
        fixture.write(
            "task/vendor/data.dvc",
            "invalid unrelated storage metadata\n",
        );
        // No nested payload file, including this invalid pointer, is read.
        fixture.write("task/vendor/deeper/.git", [0xff, 0x00, 0xff]);
        validate(&fixture.repo, "task").unwrap();
        validate_move(&fixture.repo, "task", "archive/2026/10/task").unwrap();
        assert_eq!(roots(&fixture.repo, "task").unwrap(), ["task/vendor"]);
    }

    #[test]
    fn unignored_repository_or_only_ignored_control_directory_is_rejected() {
        let fixture = Fixture::new();
        fixture.marker("task/vendor");
        let error = validate(&fixture.repo, "task").unwrap_err().to_string();
        assert!(error.contains("must be ignored as an entire directory"));
        fixture.write("task/.gitignore", "/vendor/.git/\n");
        assert!(validate(&fixture.repo, "task").is_err());
    }

    #[test]
    fn root_shared_wildcard_rule_covers_source_and_destination() {
        let fixture = Fixture::new();
        fixture.marker("task/vendor");
        fixture.write(".gitignore", "vendor/\n");
        validate_move(&fixture.repo, "task", "archive/2026/10/task").unwrap();
    }

    #[test]
    fn root_rule_tied_to_only_old_location_is_refused_before_move() {
        let fixture = Fixture::new();
        fixture.marker("task/vendor");
        fixture.write(".gitignore", "/task/vendor/\n");
        validate(&fixture.repo, "task").unwrap();
        let error = validate_move(&fixture.repo, "task", "archive/2026/10/task")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("would leave nested Git repository"),
            "{error}"
        );
        assert!(fixture.repo.root.join("task/vendor/.git").is_dir());
        assert!(!fixture.repo.root.join("archive").exists());
    }

    #[test]
    fn existing_destination_negation_is_considered() {
        let fixture = Fixture::new();
        fixture.marker("task/vendor");
        fixture.write(".gitignore", "vendor/\n");
        fixture.write("archive/.gitignore", "!vendor/\n");
        assert!(validate_move(&fixture.repo, "task", "archive/task").is_err());
    }

    #[test]
    fn global_and_info_exclude_rules_are_not_shared_boundaries() {
        let fixture = Fixture::new();
        fixture.marker("task/vendor");
        fixture.write(".git/info/exclude", "/task/vendor/\n");
        let error = validate(&fixture.repo, "task").unwrap_err().to_string();
        assert!(error.contains("machine-local ignore rule"), "{error}");
        fixture.write(".git/info/exclude", "");
        let global = fixture._temp.path().join("global-ignore");
        fs::write(&global, "vendor/\n").unwrap();
        git(
            &fixture.repo.root,
            &["config", "core.excludesFile", global.to_str().unwrap()],
        );
        assert!(validate(&fixture.repo, "task").is_err());
        fixture.write("task/.gitignore", "vendor/\n");
        validate_move(&fixture.repo, "task", "archive/task").unwrap();
    }

    #[test]
    fn tracked_gitlink_is_rejected_even_with_ignore_rule() {
        let fixture = Fixture::new();
        fixture.marker("task/vendor");
        fixture.write("task/.gitignore", "/vendor/\n");
        let oid = git(&fixture.repo.root, &["rev-parse", "HEAD"]);
        git(
            &fixture.repo.root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{oid},task/vendor"),
            ],
        );
        let error = validate(&fixture.repo, "task").unwrap_err().to_string();
        assert!(
            error.contains("is tracked by the outer repository"),
            "{error}"
        );
    }

    #[test]
    fn tracked_regular_files_inside_nested_repository_are_rejected() {
        let fixture = Fixture::new();
        fixture.write("task/vendor/file.txt", "tracked\n");
        git(&fixture.repo.root, &["add", "task/vendor/file.txt"]);
        fixture.marker("task/vendor");
        fixture.write("task/.gitignore", "/vendor/\n");
        assert!(validate(&fixture.repo, "task").is_err());
    }

    #[test]
    fn zero_byte_cache_git_file_does_not_establish_repository() {
        let fixture = Fixture::new();
        fixture.write("task/cache/.git", []);
        fixture.write("task/cache/plain", "ordinary cache\n");
        assert!(roots(&fixture.repo, "task").unwrap().is_empty());
        validate_move(&fixture.repo, "task", "archive/task").unwrap();
    }

    #[test]
    fn ordinary_directory_names_are_not_subject_to_git_boundary_path_policy() {
        let fixture = Fixture::new();
        fixture.write("task/prior\nrun/.git", []);
        fixture.write("task/prior\nrun/results", "ordinary payload\n");
        fixture.write("task/plain\tcache/item", "more ordinary payload\n");
        assert!(roots(&fixture.repo, "task").unwrap().is_empty());
        validate_move(&fixture.repo, "task", "archive/task").unwrap();
        assert_eq!(
            fs::read(fixture.repo.root.join("task/prior\nrun/results")).unwrap(),
            b"ordinary payload\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn shared_ignored_untracked_runtime_tree_is_not_inspected() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new();
        fixture.write("task/.gitignore", ".venv/\n.chat-sync-state/\n");
        fixture.write("task/.venv/private", b"retained environment bytes\n");
        fixture.write("task/.chat-sync-state/private", b"retained runtime state\n");
        let directories = [
            fixture.repo.root.join("task/.venv"),
            fixture.repo.root.join("task/.chat-sync-state"),
        ];
        let permissions = directories
            .iter()
            .map(|path| fs::metadata(path).unwrap().permissions())
            .collect::<Vec<_>>();
        for path in &directories {
            fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        }
        let discovered = roots(&fixture.repo, "task");
        let validated = validate_move(&fixture.repo, "task", "archive/task");
        for (path, permissions) in directories.iter().zip(permissions) {
            fs::set_permissions(path, permissions).unwrap();
        }
        assert!(discovered.unwrap().is_empty());
        validated.unwrap();
        assert_eq!(
            fs::read(fixture.repo.root.join("task/.venv/private")).unwrap(),
            b"retained environment bytes\n"
        );
    }

    #[test]
    fn ordinary_ignored_cache_does_not_gain_a_destination_ignore_gate() {
        let fixture = Fixture::new();
        fixture.write(".gitignore", "/task/cache/\n");
        fixture.write("task/cache/old-run", "historical ordinary cache\n");
        assert!(roots(&fixture.repo, "task").unwrap().is_empty());
        validate_move(&fixture.repo, "task", "archive/task").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_machine_local_ignored_caches_remain_opaque_without_destination_gates() {
        use std::os::unix::fs::PermissionsExt;

        for mechanism in ["info", "global"] {
            let fixture = Fixture::new();
            fixture.write("task/cache/private", b"ordinary retained cache\n");
            if mechanism == "info" {
                fixture.write(".git/info/exclude", "/task/cache/\n");
            } else {
                let global = fixture._temp.path().join("global-ignore");
                fs::write(&global, "/task/cache/\n").unwrap();
                git(
                    &fixture.repo.root,
                    &["config", "core.excludesFile", global.to_str().unwrap()],
                );
            }
            let cache = fixture.repo.root.join("task/cache");
            let permissions = fs::metadata(&cache).unwrap().permissions();
            fs::set_permissions(&cache, fs::Permissions::from_mode(0o000)).unwrap();
            let discovered = roots(&fixture.repo, "task");
            let validated = validate_move(&fixture.repo, "task", "archive/task");
            fs::set_permissions(&cache, permissions).unwrap();
            assert!(discovered.unwrap().is_empty(), "{mechanism}");
            validated.unwrap();
            assert_eq!(
                fs::read(cache.join("private")).unwrap(),
                b"ordinary retained cache\n"
            );
        }
    }

    #[test]
    fn tracked_nested_files_cannot_hide_inside_an_ignored_parent_tree() {
        let fixture = Fixture::new();
        fixture.write("task/cache/nested/file", "tracked nested content\n");
        git(&fixture.repo.root, &["add", "task/cache/nested/file"]);
        fixture.marker("task/cache/nested");
        fixture.write("task/.gitignore", "/cache/\n");
        assert_eq!(roots(&fixture.repo, "task").unwrap(), ["task/cache/nested"]);
        let error = validate(&fixture.repo, "task").unwrap_err().to_string();
        assert!(
            error.contains("is tracked by the outer repository"),
            "{error}"
        );
    }

    #[test]
    fn ignored_parent_tree_cannot_hide_an_outer_gitlink() {
        let fixture = Fixture::new();
        fixture.marker("task/cache/nested");
        fixture.write("task/.gitignore", "/cache/\n");
        let oid = git(&fixture.repo.root, &["rev-parse", "HEAD"]);
        git(
            &fixture.repo.root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{oid},task/cache/nested"),
            ],
        );
        assert!(validate(&fixture.repo, "task").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unrelated_tracked_non_utf8_filename_does_not_block_archive_boundaries() {
        let fixture = Fixture::new();
        // Construct the tracked entry in Git itself: APFS does not allow
        // non-UTF-8 worktree filenames, while a Git index can still carry one.
        let payload = b"retained bytes\n";
        let object = fixture
            .repo
            .run_bytes(["hash-object", "-w", "--stdin"], Some(payload))
            .unwrap();
        let oid = std::str::from_utf8(&object.stdout).unwrap().trim();
        let mut entry = format!("100644 {oid}\t").into_bytes();
        entry.extend_from_slice(b"task/ordinary-\xff-payload\0");
        fixture
            .repo
            .run_bytes(["update-index", "-z", "--index-info"], Some(&entry))
            .unwrap();
        let before = fixture
            .repo
            .run_bytes(["ls-files", "-s", "-z"], None)
            .unwrap();
        assert!(roots(&fixture.repo, "task").unwrap().is_empty());
        validate_move(&fixture.repo, "task", "archive/task").unwrap();
        assert_eq!(
            fixture
                .repo
                .run_bytes(["ls-files", "-s", "-z"], None)
                .unwrap()
                .stdout,
            before.stdout
        );
        assert_eq!(
            fixture
                .repo
                .run_bytes(["cat-file", "blob", oid], None)
                .unwrap()
                .stdout,
            payload
        );
    }

    #[test]
    fn nonempty_git_pointer_is_not_parsed_or_followed() {
        let fixture = Fixture::new();
        fixture.write("task/vendor/.git", "gitdir: /missing/external/admin\n");
        fixture.write("task/.gitignore", "/vendor/\n");
        validate_move(&fixture.repo, "task", "archive/task").unwrap();
        assert_eq!(roots(&fixture.repo, "task").unwrap(), ["task/vendor"]);
        assert_eq!(
            fs::read(fixture.repo.root.join("task/vendor/.git")).unwrap(),
            b"gitdir: /missing/external/admin\n"
        );
    }

    #[test]
    fn recognizable_bare_repository_requires_ignored_root() {
        let fixture = Fixture::new();
        git(&fixture.repo.root, &["init", "--bare", "task/cache.git"]);
        assert_eq!(roots(&fixture.repo, "task").unwrap(), ["task/cache.git"]);
        assert!(validate(&fixture.repo, "task").is_err());
        fixture.write("task/.gitignore", "/cache.git/\n");
        validate_move(&fixture.repo, "task", "archive/task").unwrap();
    }

    #[test]
    fn ignored_external_worktree_moves_without_rewriting_any_git_bytes() {
        let fixture = Fixture::new();
        let external = fixture._temp.path().join("external");
        initialize(&external);
        let checkout = fixture.repo.root.join("task/vendor");
        git(
            &external,
            &["worktree", "add", "--detach", checkout.to_str().unwrap()],
        );
        let admin = std::path::PathBuf::from(git(&checkout, &["rev-parse", "--absolute-git-dir"]));
        let backlink_path = admin.join("gitdir");
        let backlink = fs::read(&backlink_path).unwrap();
        let pointer = fs::read(checkout.join(".git")).unwrap();
        fixture.write("task/.gitignore", "/vendor/\n");
        validate_move(&fixture.repo, "task", "archive/task").unwrap();
        let source = fixture.repo.root.join("task");
        let destination = fixture.repo.root.join("archive/task");
        let plan = crate::relocation::RelocationPlan::opaque(&source, &destination).unwrap();
        assert_eq!(
            serde_json::to_value(&plan).unwrap()["references"],
            serde_json::json!([]),
            "an opaque move must never journal payload rewrites",
        );
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::rename(&source, &destination).unwrap();
        plan.apply().unwrap();
        plan.apply().unwrap();
        assert_eq!(fs::read(destination.join("vendor/.git")).unwrap(), pointer);
        assert_eq!(fs::read(&backlink_path).unwrap(), backlink);
        plan.restore().unwrap();
        fs::rename(&destination, &source).unwrap();
        plan.restore().unwrap();
        assert_eq!(fs::read(source.join("vendor/.git")).unwrap(), pointer);
        assert_eq!(fs::read(&backlink_path).unwrap(), backlink);
    }
}

/// The boundaries of nested repositories have to be found and judged the
/// same whether `git check-ignore` or the Git library names the rules.
#[cfg(all(test, unix))]
mod ignore_backend_tests {
    use super::*;
    use crate::git::twin;
    use std::fmt::Debug;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    const FOLDED_ESCAPE: &str = "an escape while case is folded";
    const FOLDED_CLASS: &str = "a class while case is folded";

    struct Fixture {
        _temp: tempfile::TempDir,
        repo: GitRepo,
        /// The file `core.excludesFile` names in the repository's own
        /// configuration.
        user: PathBuf,
    }

    impl Fixture {
        fn new(format: &str, fold: bool) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let directory = temp.path().canonicalize().unwrap();
            let root = directory.join("outer");
            fs::create_dir(&root).unwrap();
            let repo = GitRepo::at(root);
            let object_format = format!("--object-format={format}");
            repo.run(["init", "-q", "-b", "main", &object_format])
                .unwrap();
            let user = directory.join("user.ignore");
            fs::write(&user, "").unwrap();
            for (key, value) in [
                ("user.name", "Nested Git Test"),
                ("user.email", "test@example.invalid"),
                ("commit.gpgsign", "false"),
                ("core.ignoreCase", if fold { "true" } else { "false" }),
                ("core.excludesFile", user.to_str().unwrap()),
            ] {
                repo.run(["config", key, value]).unwrap();
            }
            let fixture = Self {
                _temp: temp,
                repo,
                user,
            };
            fixture.write("README.md", "fixture\n");
            fixture.repo.run(["add", "README.md"]).unwrap();
            fixture.repo.run(["commit", "-q", "-m", "Initial"]).unwrap();
            fixture
        }

        fn write(&self, path: &str, bytes: impl AsRef<[u8]>) {
            let absolute = self.repo.root.join(path);
            fs::create_dir_all(absolute.parent().unwrap()).unwrap();
            fs::write(absolute, bytes).unwrap();
        }

        fn marker(&self, directory: &str) {
            fs::create_dir_all(self.repo.root.join(directory).join(".git")).unwrap();
        }

        /// What both backends give for `query`, an error as its text.
        /// `route` is what the library says to every ignore query: `None`
        /// when it answers.
        fn both<T: PartialEq + Debug>(
            &self,
            route: Option<&'static str>,
            query: impl Fn(&GitRepo) -> Result<T>,
        ) -> std::result::Result<T, String> {
            let (git, library, asked) =
                twin::both(|| query(&self.repo).map_err(|error| error.to_string()));
            let at = self.repo.root.display();
            assert_eq!(library, git, "the backends disagree at {at}");
            assert!(
                !asked.is_empty() && asked.iter().all(|asked| *asked == route),
                "expected {route:?} at {at}, found {asked:?}"
            );
            library
        }
    }

    fn each(body: impl Fn(&Fixture, bool)) {
        for format in ["sha1", "sha256"] {
            for fold in [false, true] {
                body(&Fixture::new(format, fold), fold);
            }
        }
    }

    fn set(directories: &[&str]) -> BTreeSet<Vec<u8>> {
        (directories.iter())
            .map(|directory| directory.as_bytes().to_vec())
            .collect()
    }

    #[test]
    fn ignored_directories_are_opaque_under_both_backends() {
        if !twin::alone!() {
            return;
        }
        each(|fixture, _| {
            fixture.write(
                "task/.gitignore",
                "/cache/\n/vendor/\n*.log\n!kept/\n/twice/\n!/twice/\n",
            );
            fixture.write(".gitignore", "/task/deep/\n");
            // A repository below an ignored directory is not looked for.
            fixture.marker("task/cache/inner");
            fixture.write("task/cache/inner/file", "payload\n");
            fixture.marker("task/vendor");
            fixture.write("task/vendor/file", "payload\n");
            // Listed as ignored, but decided by a negated rule or by none.
            fixture.write("task/kept/a.log", "log\n");
            fixture.write("task/logs/b.log", "log\n");
            fixture.write("task/twice/file", "included again\n");
            fixture.write("task/deep/below/file", "below an ignored directory\n");
            fixture.write("task/plain/file", "content\n");
            let opaque = fixture.both(None, |repo| opaque_ignored_directories(repo, "task"));
            assert_eq!(
                opaque.unwrap(),
                set(&["task/cache", "task/deep", "task/vendor"])
            );
            // Asked below an ignored directory, `git` lists that one.
            let below = fixture.both(None, |repo| {
                opaque_ignored_directories(repo, "task/deep/below")
            });
            assert_eq!(below.unwrap(), set(&["task/deep"]));
            let found = fixture.both(None, |repo| roots(repo, "task"));
            assert_eq!(found.unwrap(), ["task/vendor"]);
            fixture.both(None, |repo| validate(repo, "task")).unwrap();
        });
    }

    #[test]
    fn names_that_are_not_text_or_look_like_patterns_are_judged_alike() {
        if !twin::alone!() {
            return;
        }
        each(|fixture, fold| {
            for root in ["task/[literal]", "task/back\\slash", "task/with space"] {
                fixture.marker(root);
            }
            fixture.write("task/.gitignore", "/[[]literal]/\n/with space/\n");
            let opaque = fixture.both(None, |repo| opaque_ignored_directories(repo, "task"));
            assert_eq!(opaque.unwrap(), set(&["task/[literal]", "task/with space"]));
            let refusal = fixture.both(None, |repo| validate(repo, "task"));
            assert_eq!(
                refusal.unwrap_err(),
                "nested Git repository \"task/back\\\\slash\" must be ignored as an entire directory by a shared .gitignore before archiving"
            );
            // An escaped byte that is no capital letter is the library's
            // to read whether case is folded or not.
            fixture.write("task/.gitignore", "/back\\\\slash/\n/with space/\n");
            let refusal = fixture.both(None, |repo| validate(repo, "task"));
            assert!(refusal.unwrap_err().contains("task/[literal]"));
            fixture.write(
                "task/.gitignore",
                "/[[]literal]/\n/back\\\\slash/\n/with space/\n",
            );
            fixture.both(None, |repo| validate(repo, "task")).unwrap();
            let found = fixture.both(None, |repo| roots(repo, "task"));
            assert_eq!(
                found.unwrap(),
                ["task/[literal]", "task/back\\slash", "task/with space"]
            );
            // So is a class that holds a letter in both cases; one with
            // a capital alone is not where case is folded.
            fixture.marker("both/desktop");
            fixture.marker("both/Desktop.d");
            fixture.write("both/.gitignore", "/[Dd]esktop/\n/[Dd]esktop.[!Dd]/\n");
            let opaque = fixture.both(None, |repo| opaque_ignored_directories(repo, "both"));
            assert_eq!(opaque.unwrap(), set(&["both/desktop"]));
            let escape = fold.then_some(FOLDED_ESCAPE);
            fixture.write("both/.gitignore", "/[Dd]esktop/\n/\\Desktop.d/\n");
            let opaque = fixture.both(escape, |repo| opaque_ignored_directories(repo, "both"));
            match fold {
                // `git` holds the lowered name against the escaped capital.
                true => assert_eq!(opaque.unwrap(), set(&["both/desktop"])),
                false => assert_eq!(opaque.unwrap(), set(&["both/Desktop.d", "both/desktop"])),
            }
            let class = fold.then_some(FOLDED_CLASS);
            fixture.marker("classes/desktop");
            fixture.marker("classes/Other");
            fixture.write("classes/.gitignore", "/[Dd]esktop/\n/[O]ther/\n");
            let opaque = fixture.both(class, |repo| opaque_ignored_directories(repo, "classes"));
            let judged = fixture.both(class, |repo| validate(repo, "classes"));
            if fold {
                // `git` lowers the name and holds it against the capital
                // letter of the class as it stands.
                assert_eq!(opaque.unwrap(), set(&["classes/desktop"]));
                assert!(judged.unwrap_err().contains("classes/Other"));
            } else {
                assert_eq!(opaque.unwrap(), set(&["classes/Other", "classes/desktop"]));
                judged.unwrap();
            }

            // A directory name that is not UTF-8, where the file system
            // takes one.
            let odd = fixture
                .repo
                .root
                .join("other")
                .join(Path::new(std::ffi::OsStr::from_bytes(b"cach\xe9")));
            if fs::create_dir_all(&odd).is_ok() {
                fs::write(odd.join("file"), "payload\n").unwrap();
                fixture.write("other/tmp/file", "payload\n");
                fixture.write("other/.gitignore", b"/cach\xe9/\n/tmp/\n");
                let opaque = fixture.both(None, |repo| opaque_ignored_directories(repo, "other"));
                let mut expected = set(&["other/tmp"]);
                expected.insert(b"other/cach\xe9".to_vec());
                assert_eq!(opaque.unwrap(), expected);
            }
        });
    }

    #[test]
    fn a_nested_repository_is_judged_by_the_rule_that_hides_it_alike() {
        if !twin::alone!() {
            return;
        }
        each(|fixture, fold| {
            let user = fixture.user.to_str().unwrap();
            fixture.write(".gitignore", "shared/\nback/\n/task/deep/\n");
            fixture.write("task/.gitignore", "/own/\n!back/\n");
            fixture.write(".git/info/exclude", "/task/local/\n");
            fs::write(&fixture.user, "/task/user/\n/task/Upper/\n").unwrap();
            let judged = |root: &str| {
                fixture.marker(root);
                let roots = [root.to_owned()];
                fixture.both(None, |repo| validate_roots(repo, &roots))
            };
            let unignored = |root: &str| {
                format!(
                    "nested Git repository {root:?} must be ignored as an entire directory by a shared .gitignore before archiving"
                )
            };
            let local = |root: &str, source: &str| {
                format!(
                    "nested Git repository {root:?} is excluded only by a machine-local ignore rule in {source}; carry the rule in a repository or task .gitignore before archiving"
                )
            };
            assert_eq!(judged("task/shared"), Ok(()));
            assert_eq!(judged("task/own"), Ok(()));
            // Through the rule that hides a parent.
            assert_eq!(judged("task/deep/below"), Ok(()));
            assert_eq!(
                judged("task/local"),
                Err(local("task/local", ".git/info/exclude"))
            );
            assert_eq!(judged("task/user"), Err(local("task/user", user)));
            assert_eq!(judged("task/none"), Err(unignored("task/none")));
            assert_eq!(judged("task/back"), Err(unignored("task/back")));
            // The rule of the user is spelled otherwise than the directory.
            assert_eq!(
                judged("task/upper"),
                match fold {
                    true => Err(local("task/upper", user)),
                    false => Err(unignored("task/upper")),
                }
            );
            // All of them at once: the first that fails is named.
            let all = ["task/shared", "task/own", "task/user", "task/local"].map(str::to_owned);
            assert_eq!(
                fixture.both(None, |repo| validate_roots(repo, &all)),
                Err(local("task/user", user))
            );
        });
    }
}
