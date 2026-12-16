use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use std::time::Duration;

use crate::error::{Error, Result};
#[cfg(test)]
use crate::process::run_bytes;
use crate::process::{Bound, ByteOutput, CommandOutput, run_with, run_within, stream};

#[cfg(test)]
mod backend_tests;
mod facts;
mod library;

pub(crate) use library::{
    IgnoredFiles, StatusRequest, TemporaryFile, TemporaryPath, UntrackedFiles,
    remove_temporary_files_on_termination,
};
#[cfg(all(test, unix))]
mod network_faults;
#[cfg(all(test, unix))]
mod network_tests;

#[derive(Debug, Clone)]
pub struct GitRepo {
    pub root: PathBuf,
    // Keeps construction inside this module.
    _backend: (),
}

/// One ref from a listing. `peeled` is the object an annotated tag finally
/// names, and is filled only when the listing was asked to peel tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RefEntry {
    pub name: String,
    pub oid: String,
    pub symbolic_target: Option<String>,
    pub peeled: Option<String>,
}

/// A ref listing of a remote that holds the shared branch, from
/// [`GitRepo::remote_refs_with_shared`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SharedListing {
    /// Where the shared branch of the remote is.
    pub tip: String,
    /// The other rows, as `git ls-remote` printed them; the caller checks
    /// their names.
    pub rows: String,
}

/// The error for an answer of `remote` to `request` that does not hold the
/// shared branch `shared`. Every remote the program works with has that
/// branch, and Git reads some failed answers as a remote without refs, an
/// HTTP answer `200` without a body among them, so such an answer proves no
/// ref absent and is not used. It may differ when repeated and leaves
/// nothing pending.
pub(crate) fn no_shared_branch(remote: &str, shared: &str, request: &str) -> Error {
    Error::Transient {
        detail: format!(
            "Git remote {remote:?} answered {request} without the shared branch {shared:?}, which it must have; Git reads some failed answers, an HTTP answer 200 without a body among them, as a remote without refs, so the answer was not used. Check that the remote has {shared:?} and answers, then retry"
        ),
        unanswered: false,
    }
}

/// How long a ref listing (`git ls-remote`) may take. A listing takes a
/// few seconds; a connection that hangs is otherwise given up on only when
/// the operating system gives up on it, and a peer that accepts and says
/// nothing is waited for as long as it keeps the connection.
const LISTING_LIMIT: Duration = Duration::from_secs(60);
/// How long a fetch may go without Git reporting progress. A fetch that has
/// much to transfer can run for many minutes, and one that is stopped
/// starts again from nothing, so a fetch has no limit on its whole length:
/// it is stopped once it has reported nothing for this long, whether its
/// remote went silent before the transfer or inside it.
const FETCH_QUIET_LIMIT: Duration = Duration::from_secs(60);

/// Test builds may shorten the limits of the reads from a remote, to this
/// many milliseconds, for tests of the compiled program; they can never
/// lengthen them. Release builds ignore it.
pub const NETWORK_LIMIT_OVERRIDE_ENV: &str = "WORKSPACE_MGR_TEST_GIT_NETWORK_LIMIT_MS";

#[cfg(test)]
thread_local! {
    /// (listing limit, fetch limit) of the reads from a remote this thread
    /// makes, where a test shortened them.
    static TEST_NETWORK_LIMITS: std::cell::Cell<Option<(Duration, Duration)>> = const {
        std::cell::Cell::new(None)
    };
}

/// Shortens, for the reads from a remote this thread makes, the limit of a
/// ref listing and the time a fetch may go without progress.
#[cfg(test)]
pub(crate) fn set_network_limits(listing: Duration, fetch: Duration) {
    TEST_NETWORK_LIMITS.set(Some((listing, fetch)));
}

/// Gives this thread's reads from a remote the limits of a real run again.
#[cfg(test)]
pub(crate) fn reset_network_limits() {
    TEST_NETWORK_LIMITS.set(None);
}

fn network_limits() -> (Duration, Duration) {
    #[cfg(test)]
    if let Some(limits) = TEST_NETWORK_LIMITS.get() {
        return limits;
    }
    limits_from_override(std::env::var(NETWORK_LIMIT_OVERRIDE_ENV).ok().as_deref())
}

fn limits_from_override(value: Option<&str>) -> (Duration, Duration) {
    #[cfg(feature = "test-storage")]
    if let Some(lowered) = value.and_then(|value| value.trim().parse::<u64>().ok()) {
        let lowered = Duration::from_millis(lowered);
        return (LISTING_LIMIT.min(lowered), FETCH_QUIET_LIMIT.min(lowered));
    }
    #[cfg(not(feature = "test-storage"))]
    let _ = value;
    (LISTING_LIMIT, FETCH_QUIET_LIMIT)
}

/// What ends a ref listing that has not finished: [`LISTING_LIMIT`] on its
/// whole length.
pub(crate) fn listing_bound() -> Bound {
    Bound::Total(network_limits().0)
}

/// What ends a fetch that has not finished: [`FETCH_QUIET_LIMIT`] without
/// progress.
pub(crate) fn fetch_bound() -> Bound {
    Bound::Quiet(network_limits().1)
}

/// A failed or stopped fetch, without the lines in which Git lists the refs
/// it created, updated, deleted or found current: a first fetch of many
/// refs lists thousands, and none of them says why the fetch failed. A ref
/// Git could not update (`!`) stays listed, and so does every other line. A
/// detail of nothing but such lines is kept whole.
fn without_updated_refs(error: Error) -> Error {
    let trimmed = |detail: String| {
        let kept = detail
            .lines()
            .filter(|line| !updated_ref(line))
            .collect::<Vec<_>>();
        if kept.is_empty() {
            detail
        } else {
            kept.join("\n")
        }
    };
    match error {
        Error::Command {
            command,
            code,
            detail,
        } => Error::Command {
            command,
            code,
            detail: trimmed(detail),
        },
        Error::Stopped {
            command,
            bound,
            detail,
        } => Error::Stopped {
            command,
            bound,
            detail: trimmed(detail),
        },
        Error::Unfinished {
            command,
            status,
            detail,
        } => Error::Unfinished {
            command,
            status,
            detail: trimmed(detail),
        },
        other => other,
    }
}

/// A line in which `git fetch` reports a ref: ` <flag> <summary> <from> ->
/// <to>`, where the flag of a ref it created, updated, deleted or found
/// current is one of ` +-t*=`. The flag `!` of a ref it could not update is
/// not one of them.
fn updated_ref(line: &str) -> bool {
    let bytes = line.as_bytes();
    bytes.len() > 3
        && bytes[0] == b' '
        && matches!(bytes[1], b' ' | b'+' | b'-' | b't' | b'*' | b'=')
        && bytes[2] == b' '
        && line.contains(" -> ")
}

/// Whether `git ls-remote` lists the ref `name` for `pattern`: Git matches
/// a pattern against the whole name or against a part of it that starts
/// after a `/`. `pattern` is a ref name, or a ref name ending in `/*`.
fn listed_for(name: &str, pattern: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix) || name.contains(&format!("/{prefix}")),
        None => name == pattern || name.ends_with(&format!("/{pattern}")),
    }
}

/// One checkout from Git's worktree listing. `branch` is the name below
/// `refs/heads/`, and is absent for a detached or bare entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub bare: bool,
}

const WORKTREES_NOT_UTF8: &str = "Git worktree paths are not UTF-8";

/// One entry of an index as `git ls-files --stage` lists it. The path is
/// kept as bytes so each caller keeps its own rule for names that are not
/// UTF-8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedEntry {
    /// The mode in octal, as `100644`.
    pub mode: String,
    pub oid: String,
    /// 0, or 1 to 3 for the sides of an unresolved merge.
    pub stage: u8,
    pub path: Vec<u8>,
}

impl StagedEntry {
    pub fn path_lossy(&self) -> String {
        String::from_utf8_lossy(&self.path).into_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreeEntry {
    pub mode: String,
    pub kind: String,
    pub oid: String,
}

/// One entry of a recursive tree listing. The path is kept as bytes so each
/// caller keeps its own rule for names that are not UTF-8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreeRecord {
    pub path: Vec<u8>,
    pub mode: String,
    pub kind: String,
    pub oid: String,
    pub size: Option<u64>,
}

impl TreeRecord {
    pub fn path_lossy(&self) -> String {
        String::from_utf8_lossy(&self.path).into_owned()
    }

    pub fn path_utf8(&self) -> Option<&str> {
        std::str::from_utf8(&self.path).ok()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObjectSize {
    pub oid: String,
    pub kind: String,
    pub size: u64,
    /// Compressed size in the local object store.
    pub disk_size: u64,
}

/// One record of a raw tree comparison, as `git diff-tree -z --raw` prints
/// it. The path is decoded lossily.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreeChange {
    pub old_mode: String,
    pub new_mode: String,
    /// Full hex, all zeros for an absent side.
    pub old_oid: String,
    pub new_oid: String,
    pub status: char,
    pub path: String,
}

/// A commit `git log --raw` shows, with the records it prints below it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoggedCommit {
    pub commit: String,
    pub changes: Vec<TreeChange>,
    /// The path of each change as stored, which `changes` gives lossily.
    pub paths: Vec<Vec<u8>>,
}

/// Which changed paths a comparison keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Changed<'a> {
    All,
    /// Paths Git's pathspec `*<suffix>` selects, for each suffix.
    Ending(&'a [&'a str]),
    /// Paths Git's pathspec `:(glob)**/<name>` selects.
    Named(&'a str),
    /// The path and every path below it, as Git's pathspec
    /// `:(literal)<path>` selects them.
    Literal(&'a str),
}

/// A revision given to [`GitRepo::new_objects`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Start<'a> {
    Commit(&'a str),
    Tree(&'a str),
    /// The root tree of a commit.
    TreeOf(&'a str),
}

/// One line of an object listing. A commit has no name; a root tree has
/// the empty one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListedObject {
    pub oid: String,
    pub name: Option<String>,
}

/// The rule that decides a path, named as `git check-ignore -v` names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecidingRule {
    /// The file the rule is in, as Git prints it.
    pub source: Vec<u8>,
    /// Counted from 1.
    pub line: usize,
    /// With its `!` and its trailing `/`.
    pub pattern: Vec<u8>,
}

impl DecidingRule {
    /// A negated rule decides that the path is not ignored.
    pub(crate) fn negated(&self) -> bool {
        self.pattern.starts_with(b"!")
    }
}

/// How `git config` is to read a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigForm {
    /// `--get`: the value as it stands.
    Text,
    /// `--bool`: `true` or `false`.
    Bool,
}

/// Whose identity a commit names: its author's or its committer's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Author,
    Committer,
}

/// What a ref has to hold for an update to take place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Expected<'a> {
    /// Whatever it holds, or nothing.
    Any,
    /// The ref does not exist.
    Absent,
    /// This object id.
    Value(&'a str),
}

/// For the tests of the callers of the in-process queries.
#[cfg(test)]
pub(crate) mod twin {
    /// [`super::backend_tests::alone_at`] for a test outside this module.
    pub(crate) fn alone_at(here: &str) -> bool {
        super::backend_tests::alone_at(here, &[])
    }

    macro_rules! alone {
        () => {{
            fn here() {}
            $crate::git::twin::alone_at(std::any::type_name_of_val(&here))
        }};
    }
    pub(crate) use alone;
}

/// For the tests of the callers of the helpers that read from a remote: a
/// remote of which every answer, or the answers a test picks, are read by
/// Git as "this remote has no refs".
#[cfg(all(test, unix))]
pub(crate) mod empty_answer {
    use super::GitRepo;
    use super::network_faults::{Listener, environment};
    use super::tests::{UNSET, rerun_apart_with};

    /// Runs the test it is called in once more in a process of its own,
    /// whose Git finds no proxy, agent, credential helper, prompt or
    /// configuration of whoever runs the suite, and which has the
    /// variables of `more` as well; true in that process.
    pub(crate) fn apart_at(here: &str, more: &[(&str, &str)]) -> bool {
        let (module, name) = here
            .strip_suffix("::here")
            .and_then(|test| test.rsplit_once("::"))
            .unwrap();
        let mut variables: Vec<(&str, &str)> = environment(UNSET);
        variables.extend_from_slice(more);
        rerun_apart_with(module, name, &[&variables])
    }

    macro_rules! apart {
        ($($more:expr),*) => {{
            fn here() {}
            $crate::git::empty_answer::apart_at(std::any::type_name_of_val(&here), &[$($more),*])
        }};
    }
    pub(crate) use apart;

    /// An HTTP server on 127.0.0.1 that stands for a remote of the test.
    /// It lives until the value is dropped.
    pub(crate) struct Remote {
        server: Listener,
        listings: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    }

    /// False when this Git cannot speak HTTP at all, which a test then has
    /// nothing to say about; on CI that is a failure.
    fn speaks_http(repo: &GitRepo) -> bool {
        let programs = repo.run(["--exec-path"]).unwrap().stdout;
        let helper = std::path::Path::new(programs.trim()).join("git-remote-http");
        if !helper.exists() {
            assert!(
                std::env::var_os("CI").is_none(),
                "{helper:?} is missing: the HTTP cases cannot run"
            );
            eprintln!("skipped: {helper:?} is missing, so this Git cannot speak HTTP");
            return false;
        }
        // An empty value ends the list of helpers of any other
        // configuration.
        repo.run(["config", "credential.helper", ""]).unwrap();
        true
    }

    impl Remote {
        /// Answers every request with `200`, a content type that is not the
        /// smart one and no body, which Git takes for the listing of a
        /// remote without refs.
        pub(crate) fn empty(repo: &GitRepo) -> Option<Self> {
            speaks_http(repo).then(|| Self {
                server: Listener::http("200 OK", &[("Content-Type", "text/plain")], b""),
                listings: None,
            })
        }

        /// Serves the bare repository at `bare` as a plain file server
        /// does, except that the listings of refs for which `empty` says
        /// true (asked with their number, from 1) are answered like
        /// [`Self::empty`]: one answer comes from something in between,
        /// the others from the remote.
        pub(crate) fn serving(
            repo: &GitRepo,
            bare: &std::path::Path,
            empty: impl Fn(usize) -> bool + Send + 'static,
        ) -> Option<Self> {
            speaks_http(repo).then(|| {
                let (server, listings) = Listener::serving(bare, empty);
                Self {
                    server,
                    listings: Some(listings),
                }
            })
        }

        pub(crate) fn url(&self) -> String {
            format!("http://127.0.0.1:{}/x.git", self.server.port)
        }

        /// Makes this server the one fetch and push destination of `remote`
        /// and says what the destination was.
        pub(crate) fn answer_for(&self, repo: &GitRepo, remote: &str) -> String {
            let healthy = repo.run(["remote", "get-url", remote]).unwrap().stdout;
            repo.run(["remote", "set-url", remote, &self.url()])
                .unwrap();
            healthy.trim().to_owned()
        }

        /// How many requests the server has answered.
        pub(crate) fn served(&self) -> usize {
            self.server.served()
        }

        /// How many listings of refs a [`Self::serving`] server was asked
        /// for.
        pub(crate) fn listings(&self) -> usize {
            self.listings.as_ref().map_or(0, |listings| {
                listings.load(std::sync::atomic::Ordering::SeqCst)
            })
        }
    }
}

impl GitRepo {
    /// A handle for the checkout at `root`, which is not inspected.
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            _backend: (),
        }
    }

    pub fn discover(path: &Path) -> Result<Self> {
        let candidate = path.canonicalize().map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })?;
        match library::top_level(&candidate)? {
            Some(top) => Ok(Self::at(top)),
            None => Err(Error::message(format!(
                "not inside a Git repository: {}",
                candidate.display()
            ))),
        }
    }

    /// The checkouts of this repository in Git's order, the primary one first,
    /// as `git worktree list` lists them.
    pub(crate) fn worktrees(&self) -> Result<Vec<Worktree>> {
        let listed = self.library(library::Purpose::Unreplaced)?.worktrees()?;
        if listed
            .iter()
            .any(|worktree| worktree.path.to_str().is_none())
        {
            return Err(Error::message(WORKTREES_NOT_UTF8));
        }
        Ok(listed)
    }

    /// The first checkout Git lists for a Git directory that is known only by
    /// its own path.
    fn primary_worktree_of(git_dir: &Path) -> Result<Option<PathBuf>> {
        let primary = library::Repo::open_git_dir(git_dir)?.primary_worktree_path()?;
        if primary.to_str().is_none() {
            return Err(Error::message("primary checkout path is not UTF-8"));
        }
        Ok(Some(primary))
    }

    /// Every entry of the checkout's index, or of the private index `index`,
    /// as `git ls-files --stage -z` lists them.
    pub(crate) fn all_staged_entries(&self, index: Option<&Path>) -> Result<Vec<StagedEntry>> {
        // A sparse index is listed in full, from trees read as `git` reads
        // them.
        self.library(library::Purpose::Replaced)?
            .index_entries(index, &[], false)
    }

    /// The entries of the checkout's index, or of the private index `index`,
    /// that `pathspecs` select, as `git ls-files --stage -z -- <pathspecs>`
    /// lists them. No pathspec selects nothing, where `git` would list every
    /// entry: [`Self::all_staged_entries`] lists them all.
    pub(crate) fn staged_entries(
        &self,
        index: Option<&Path>,
        pathspecs: &[String],
    ) -> Result<Vec<StagedEntry>> {
        if pathspecs.is_empty() {
            return Ok(Vec::new());
        }
        self.library(library::Purpose::Replaced)?
            .index_entries(index, pathspecs, false)
    }

    /// [`Self::staged_entries`] with every pathspec read literally, as
    /// `git --literal-pathspecs ls-files` reads them.
    pub(crate) fn staged_entries_literally(
        &self,
        index: Option<&Path>,
        pathspecs: &[String],
    ) -> Result<Vec<StagedEntry>> {
        if pathspecs.is_empty() {
            return Ok(Vec::new());
        }
        self.library(library::Purpose::Replaced)?
            .index_entries(index, pathspecs, true)
    }

    /// The paths of [`Self::staged_entries`], each once even where an
    /// unresolved merge has several stages of it, in index order.
    pub(crate) fn staged_paths(
        &self,
        index: Option<&Path>,
        pathspecs: &[String],
    ) -> Result<Vec<Vec<u8>>> {
        let mut paths: Vec<Vec<u8>> = Vec::new();
        for entry in self.staged_entries(index, pathspecs)? {
            if paths.last() != Some(&entry.path) {
                paths.push(entry.path);
            }
        }
        Ok(paths)
    }

    /// `git read-tree <tree>` into the private index file `index`: the
    /// entries of the tree, which know nothing about the work tree, and the
    /// tree's cache of trees. What the file held before goes.
    pub(crate) fn read_tree_into(&self, index: &Path, tree: &str) -> Result<()> {
        self.library(library::Purpose::Replaced)?
            .read_tree_into(&self.root.join(index), tree)
    }

    /// `git read-tree --reset <tree>` on the index of the checkout: the
    /// entries of the tree, those equal to the index's keeping what Git
    /// knows about their files.
    pub(crate) fn reset_index(&self, tree: &str) -> Result<()> {
        self.library(library::Purpose::Replaced)?.reset_index(tree)
    }

    /// `git update-index --add --cacheinfo <mode>,<oid>,<path>` on the
    /// private index file `index`.
    pub(crate) fn stage_entry(
        &self,
        index: &Path,
        mode: &str,
        oid: &str,
        path: &str,
    ) -> Result<()> {
        self.library(library::Purpose::Unreplaced)?.stage_entry(
            &self.root.join(index),
            mode,
            oid,
            path,
        )
    }

    /// `git add -A --pathspec-from-file=- --pathspec-file-nul` on the
    /// private index file `index`: the paths `pathspecs` select, every one
    /// where there is none, as the work tree has them.
    pub(crate) fn add_all(&self, index: &Path, pathspecs: &[String]) -> Result<()> {
        self.library(library::Purpose::Replaced)?
            .add_all(&self.root.join(index), index, pathspecs)
    }

    /// `git worktree add --quiet --detach --no-checkout <path> <commit>`: a
    /// linked checkout at `path` registered with `commit`, which is the full
    /// id of an object, detached as its `HEAD`, and none of its files
    /// written.
    pub(crate) fn add_worktree(&self, path: &Path, commit: &str) -> Result<()> {
        self.library(library::Purpose::Replaced)?
            .add_worktree(path, commit)
    }

    /// `git worktree remove --force --force <path>`: the linked checkout at
    /// `path` and its registration go, whatever the checkout holds.
    pub(crate) fn remove_worktree(&self, path: &Path) -> Result<()> {
        self.library(library::Purpose::Unreplaced)?
            .remove_worktree(path)
    }

    /// `git worktree prune`: the registrations of linked checkouts that are
    /// gone, or that name a checkout another names too, go.
    pub(crate) fn prune_worktrees(&self) -> Result<()> {
        self.library(library::Purpose::Unreplaced)?
            .prune_worktrees()
    }

    /// `git checkout-index --force --stdin -z` of `paths`, as the index
    /// names them, from the checkout's index or the private index file
    /// `index`: written to the work tree, or below `prefix` for
    /// `--prefix=<prefix>/`, through the filters their attributes name;
    /// entries marked to skip the work tree are written only with
    /// `ignore_skip_worktree`, as `--ignore-skip-worktree-bits` asks.
    pub(crate) fn checkout_index(
        &self,
        index: Option<&Path>,
        paths: &[Vec<u8>],
        prefix: Option<&Path>,
        ignore_skip_worktree: bool,
    ) -> Result<()> {
        let file = index.map(|index| self.root.join(index));
        self.library(library::Purpose::Replaced)?.checkout_index(
            file.as_deref(),
            index,
            paths,
            prefix,
            ignore_skip_worktree,
        )
    }

    /// `git update-index --force-remove -z --stdin` of `paths` on the
    /// private index file `index`: every stage of each path goes.
    pub(crate) fn unstage(&self, index: &Path, paths: &[&str]) -> Result<()> {
        self.library(library::Purpose::Unreplaced)?
            .unstage(&self.root.join(index), paths)
    }

    /// `git write-tree` of the private index file `index`: the tree of its
    /// entries, written with the trees below it.
    pub(crate) fn write_tree(&self, index: &Path) -> Result<String> {
        self.library(library::Purpose::Unreplaced)?
            .write_tree(&self.root.join(index))
    }

    /// The paths at which the checkout's index, or the private index file
    /// `index`, differs from the tree of `base` (of `HEAD` without one), as
    /// `git diff --cached --name-only --no-renames -z [<base>] --
    /// <pathspecs>` lists them; every path where no pathspec is given.
    pub(crate) fn staged_changes(
        &self,
        index: Option<&Path>,
        base: Option<&str>,
        pathspecs: &[String],
    ) -> Result<Vec<Vec<u8>>> {
        self.library(library::Purpose::Replaced)?
            .staged_changes(index, base, pathspecs)
    }

    /// Whether the checkout's index differs from `HEAD` at a path
    /// `pathspecs` select (at any path without one), which `git diff
    /// --cached --quiet -- <pathspecs>` answers with its exit code.
    pub(crate) fn has_staged_changes(&self, pathspecs: &[String]) -> Result<bool> {
        Ok(!self.staged_changes(None, None, pathspecs)?.is_empty())
    }

    /// `git diff --cached --check <base>` of the private index file
    /// `index`: an error that holds Git's report where what the index adds
    /// to the tree of `base` has whitespace errors or conflict markers.
    pub(crate) fn check_staged(&self, index: &Path, base: &str) -> Result<()> {
        let report = self
            .library(library::Purpose::Replaced)?
            .staged_check(Some(index), base)?;
        if report.is_empty() {
            return Ok(());
        }
        Err(Error::message(format!(
            "the staged changes add whitespace errors or conflict markers, as `git diff --check` \
             reports them:\n{}",
            report.trim_end()
        )))
    }

    /// The paths the private index file `index` adds to the tree of
    /// `base`, a renamed file not counted, as `git diff --cached
    /// --name-only --find-renames --diff-filter=A -z <base>` lists them.
    pub(crate) fn added_paths(&self, index: &Path, base: &str) -> Result<Vec<String>> {
        Ok(self
            .library(library::Purpose::Replaced)?
            .staged_additions(Some(index), base)?
            .iter()
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect())
    }

    /// `git reset -q <tree> -- <pathspecs>` on the checkout's index: the
    /// entries the pathspecs select become the tree's.
    pub(crate) fn reset_paths(&self, tree: &str, pathspecs: &[String]) -> Result<()> {
        self.library(library::Purpose::Replaced)?
            .reset_paths(None, tree, pathspecs, false)
    }

    /// `git restore --source <tree> --staged -- <pathspecs>` on the private
    /// index file `index`, which fails for a pathspec that selects nothing.
    pub(crate) fn restore_staged(
        &self,
        index: &Path,
        tree: &str,
        pathspecs: &[String],
    ) -> Result<()> {
        self.library(library::Purpose::Replaced)?
            .reset_paths(Some(index), tree, pathspecs, true)
    }

    pub fn discover_for_manifest(path: &Path) -> Result<Self> {
        let absolute = crate::local_state::absolute_path(path)?;
        let parent = absolute
            .parent()
            .ok_or_else(|| Error::message("manifest path has no parent"))?;
        let infrastructure = absolute.file_name().and_then(|name| name.to_str())
            == Some(crate::manifest::INFRASTRUCTURE_TASK_MANIFEST_FILE)
            || (absolute.file_name().and_then(|name| name.to_str()) == Some("task.toml")
                && parent.file_name().and_then(|name| name.to_str()) == Some("workspace-mgr"));
        let repo = match Self::discover(parent) {
            Ok(repo) => repo,
            Err(error) if infrastructure => {
                let git_directory =
                    if absolute.file_name().and_then(|name| name.to_str()) == Some("task.toml") {
                        parent.parent()
                    } else {
                        parent
                            .parent()
                            .filter(|directory| {
                                directory.file_name().and_then(|name| name.to_str())
                                    == Some("infrastructure-tasks")
                            })
                            .and_then(Path::parent)
                            .filter(|directory| {
                                directory.file_name().and_then(|name| name.to_str())
                                    == Some("workspace-mgr")
                            })
                            .and_then(Path::parent)
                    }
                    .ok_or_else(|| {
                        Error::message(format!(
                            "infrastructure manifest is outside private task state: {error}"
                        ))
                    })?;
                let root = Self::primary_worktree_of(git_directory)?.ok_or_else(|| {
                    Error::message("infrastructure manifest requires a primary checkout")
                })?;
                match Self::discover(&root) {
                    Ok(repo) => repo,
                    Err(_) => Self::discover(&Self::configured_work_tree(git_directory)?)?,
                }
            }
            Err(error) => return Err(error),
        };
        let repo = if infrastructure {
            repo.infrastructure_checkout()?
        } else {
            repo
        };
        repo.resolve_manifest_path(&absolute)?;
        Ok(repo)
    }

    /// Select the unique usable configured base checkout for infrastructure
    /// operations, even when the private manifest lives in the primary checkout.
    fn infrastructure_checkout(&self) -> Result<Self> {
        let common = self
            .common_dir()?
            .canonicalize()
            .map_err(|source| Error::Io {
                path: self.root.clone(),
                source,
            })?;
        let mut shared = Vec::new();
        let mut unavailable = Vec::new();
        for worktree in self.worktrees()? {
            let checkout = worktree.path;
            let Some(branch) = worktree.branch else {
                continue;
            };
            let checkout = if checkout.canonicalize().ok().as_ref() == Some(&common) {
                crate::local_state::directory_unmigrated(self)?
                    .parent()
                    .and_then(Path::parent)
                    .ok_or_else(|| Error::message("local state has no primary checkout"))?
                    .to_path_buf()
            } else {
                checkout
            };
            let repo = match Self::discover(&checkout) {
                Ok(repo) => repo,
                Err(error) => {
                    unavailable.push(error.to_string());
                    continue;
                }
            };
            let config = match crate::config::Config::load_compatible(&repo) {
                Ok(config) => config,
                Err(error) => {
                    unavailable.push(error.to_string());
                    continue;
                }
            };
            let actual_common = match repo.common_dir().and_then(|directory| {
                directory.canonicalize().map_err(|source| Error::Io {
                    path: directory,
                    source,
                })
            }) {
                Ok(directory) => directory,
                Err(error) => {
                    unavailable.push(error.to_string());
                    continue;
                }
            };
            if branch == config.git.branch && actual_common == common {
                shared.push(repo);
            }
        }
        if shared.len() != 1 {
            let details = if shared.is_empty() && !unavailable.is_empty() {
                format!("; unavailable checkouts: {}", unavailable.join("; "))
            } else {
                String::new()
            };
            return Err(Error::message(format!(
                "infrastructure manifest requires exactly one valid shared checkout on the configured base branch{details}"
            )));
        }
        Ok(shared.remove(0))
    }

    pub fn local_state_dir(&self) -> Result<PathBuf> {
        crate::local_state::directory(self)
    }

    pub fn resolve_manifest_path(&self, path: &Path) -> Result<PathBuf> {
        let absolute = crate::local_state::absolute_path(path)?;
        let private_manifest = absolute.file_name().and_then(|name| name.to_str())
            == Some(crate::manifest::INFRASTRUCTURE_TASK_MANIFEST_FILE)
            || (absolute.file_name().and_then(|name| name.to_str()) == Some("task.toml")
                && absolute
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str())
                    == Some("workspace-mgr"));
        if !private_manifest {
            return absolute.canonicalize().map_err(|source| Error::Io {
                path: absolute,
                source,
            });
        }
        let common = self
            .common_dir()?
            .canonicalize()
            .map_err(|source| Error::Io {
                path: self.root.clone(),
                source,
            })?;
        let old_root = common.join("workspace-mgr");
        let legacy_task = absolute.file_name().and_then(|name| name.to_str()) == Some("task.toml")
            && absolute
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                == Some("workspace-mgr")
            && absolute.starts_with(&common);
        let resolved = if legacy_task {
            let local = self.local_state_dir()?;
            crate::local_state::legacy_manifest_target(&local, &common, &absolute)?
        } else if let Ok(relative) = absolute.strip_prefix(&old_root) {
            self.local_state_dir()?.join(relative)
        } else {
            absolute
        };
        resolved.canonicalize().map_err(|source| Error::Io {
            path: resolved,
            source,
        })
    }

    /// The checkout opened by the Git library for one in-process query.
    /// Every query that is answered in-process has that one body: it never
    /// runs `git`, and a query that runs `git` never asks the library.
    fn library(&self, purpose: library::Purpose) -> Result<library::Repo> {
        library::Repo::open(&self.root, purpose)
    }

    /// What `git config` prints for `key` read as `form`, with its exit
    /// code: 1 for a key that is not set.
    pub(crate) fn config_read(&self, form: ConfigForm, key: &str) -> Result<CommandOutput> {
        // No object is read, so replace refs change nothing.
        let repo = self.library(library::Purpose::Unreplaced)?;
        let facts = repo.facts();
        let found = match form {
            ConfigForm::Text => facts.text(key),
            ConfigForm::Bool => facts
                .boolean(key)
                .map(|value| value.map(|value| value.to_string())),
        };
        Ok(match found {
            Ok(found) => CommandOutput {
                code: i32::from(found.is_none()),
                stdout: found.map(|value| value + "\n").unwrap_or_default(),
                stderr: String::new(),
            },
            // A setup the program does not read fails the read; it is
            // never printed as a key that is not set.
            Err(refusal) if refusal.starts_with(library::UNSUPPORTED) => {
                return Err(Error::message(refusal));
            }
            // A name that is no key, or a value of another form.
            Err(refusal) => CommandOutput {
                code: if refusal.starts_with("fatal:") {
                    128
                } else {
                    1
                },
                stdout: String::new(),
                stderr: refusal,
            },
        })
    }

    /// What `git remote get-url [--push] [--all] <remote>` prints: the
    /// URLs `git` fetches from or pushes to, a line each, the first only
    /// without `all`.
    pub(crate) fn remote_urls(&self, remote: &str, push: bool, all: bool) -> Result<CommandOutput> {
        Ok(CommandOutput {
            code: 0,
            stdout: self.remote_urls_printed(remote, push, all)?,
            stderr: String::new(),
        })
    }

    /// [`Self::remote_urls`] as bytes.
    pub(crate) fn remote_urls_bytes(&self, remote: &str, push: bool, all: bool) -> Result<Vec<u8>> {
        self.remote_urls_printed(remote, push, all)
            .map(String::into_bytes)
    }

    fn remote_urls_printed(&self, remote: &str, push: bool, all: bool) -> Result<String> {
        // No object is read, so replace refs change nothing.
        let repo = self.library(library::Purpose::Unreplaced)?;
        let urls = repo.facts().remote_urls(remote, push, repo.common_dir())?;
        let printed = if all { urls.len() } else { 1 };
        Ok(urls
            .iter()
            .take(printed)
            .map(|url| format!("{url}\n"))
            .collect())
    }

    /// The id of `bytes` as an object of `kind`, which is stored when
    /// `write` is set: no filter, no index, replace refs ignored.
    pub(crate) fn hash_object(&self, kind: &str, bytes: &[u8], write: bool) -> Result<String> {
        let repo = self.library(library::Purpose::Unreplaced)?;
        match write {
            true => repo.write_object(kind, bytes),
            false => repo.object_id(kind, bytes),
        }
    }

    /// Stores `bytes` as a blob and gives its id.
    pub(crate) fn write_blob(&self, bytes: &[u8]) -> Result<String> {
        self.library(library::Purpose::Unreplaced)?
            .write_object("blob", bytes)
    }

    /// Sets the ref `name` to the object `new` when it holds what is
    /// `expected`, with `message` in its reflog.
    pub(crate) fn update_ref(
        &self,
        name: &str,
        new: &str,
        expected: Expected<'_>,
        message: Option<&str>,
    ) -> Result<()> {
        self.library(library::Purpose::Replaced)?
            .update_ref(name, new, expected, message)
    }

    #[cfg(test)]
    fn object_format(&self) -> Result<String> {
        let repo = self.library(library::Purpose::Unreplaced)?;
        Ok(repo.object_format().to_owned())
    }

    pub fn run<I, S>(&self, args: I) -> Result<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut full = vec!["-C".to_owned(), self.root.to_string_lossy().into_owned()];
        full.extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        run_with("git", full, &self.root, &BTreeMap::new(), None, true)
    }

    /// Runs `git <options> <subcommand> <args>`, a read from a remote, until
    /// `bound` stops it. The failure names only the Git subcommand: the
    /// arguments may hold a URL.
    fn ask_remote(
        &self,
        bound: Bound,
        options: &[&str],
        subcommand: &str,
        args: &[&str],
    ) -> Result<ByteOutput> {
        let root = self.root.to_string_lossy();
        let mut full = vec!["-C", root.as_ref()];
        full.extend_from_slice(options);
        full.push(subcommand);
        full.extend_from_slice(args);
        let name = format!("git {subcommand}");
        run_within("git", &full, &self.root, bound, &name)
    }

    /// `git ls-remote <args>`, stopped when it has not finished within
    /// [`listing_bound`].
    fn list_remote(&self, args: &[&str]) -> Result<ByteOutput> {
        self.ask_remote(listing_bound(), &[], "ls-remote", args)
    }

    /// `git fetch <args>`, stopped when it has reported no progress for
    /// [`fetch_bound`]. Git is asked to report its progress, and the
    /// remote's, even though nobody reads it: that is how a fetch that
    /// transfers a lot is told from one whose remote stopped answering.
    /// `--quiet` would leave a fetch nothing to report while its pack
    /// arrives, and so would a pack of fewer objects than
    /// `fetch.unpackLimit`: Git unpacks such a pack into loose objects and
    /// says nothing on a pipe until it has all of it, however large it is.
    /// With that limit at 1 for this command, every pack is kept as a pack,
    /// as Git keeps a larger one, and reported as it arrives. The setting
    /// also reaches the `fetch-pack` that `git-remote-http` runs for the
    /// protocols before version 2, which `--keep` does not. It decides how a
    /// fetched pack is stored and nothing else: no setting of the transport
    /// or of the credentials is set or changed. A failure leaves out the
    /// lines that list the refs Git updated ([`without_updated_refs`]).
    fn fetch_from(&self, args: &[&str]) -> Result<()> {
        let mut fetch = vec!["--progress"];
        fetch.extend_from_slice(args);
        self.ask_remote(
            fetch_bound(),
            &["-c", "fetch.unpackLimit=1"],
            "fetch",
            &fetch,
        )
        .map(drop)
        .map_err(without_updated_refs)
    }

    pub fn run_unchecked<I, S>(&self, args: I) -> Result<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut full = vec!["-C".to_owned(), self.root.to_string_lossy().into_owned()];
        full.extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        run_with("git", full, &self.root, &BTreeMap::new(), None, false)
    }

    /// Only the comparisons with `git` read its output as bytes.
    #[cfg(test)]
    pub fn run_bytes<I, S>(&self, args: I, input: Option<&[u8]>) -> Result<ByteOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut full = vec!["-C".to_owned(), self.root.to_string_lossy().into_owned()];
        full.extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        run_bytes("git", full, &self.root, &BTreeMap::new(), input, true)
    }

    pub fn stream<I, S, F>(&self, args: I, input: Option<&[u8]>, on_stdout: F) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
        F: FnMut(&[u8]) -> Result<()>,
    {
        let mut full = vec!["-C".to_owned(), self.root.to_string_lossy().into_owned()];
        full.extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        stream(
            "git",
            full,
            &self.root,
            &BTreeMap::new(),
            input,
            true,
            on_stdout,
        )?;
        Ok(())
    }

    /// Runs `git` on the private index at `index`, for the tests that set
    /// up or check a private index. It writes the index whole whatever
    /// `core.splitIndex` says: `git` would keep the shared part of a split
    /// one in the Git directory, away from the index, where the library
    /// that lists the index does not look for it.
    #[cfg(test)]
    pub fn run_with_index<I, S>(
        &self,
        index: &Path,
        args: I,
        input: Option<&str>,
        check: bool,
    ) -> Result<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut full = vec![
            "-C".to_owned(),
            self.root.to_string_lossy().into_owned(),
            "-c".to_owned(),
            "core.splitIndex=false".to_owned(),
        ];
        full.extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        let env = BTreeMap::from([(
            "GIT_INDEX_FILE".to_owned(),
            index.to_string_lossy().into_owned(),
        )]);
        run_with("git", full, &self.root, &env, input, check)
    }

    /// Resolves literal repository paths without putting filenames into the
    /// line-delimited `cat-file` protocol. Each invocation is a fresh snapshot.
    pub fn blob_ids(
        &self,
        revision: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, Option<String>>> {
        self.file_ids(revision, paths, false, true, true)
    }

    /// Reads exact literal entries, including trees and symlinks, in bounded
    /// batches. NUL framing keeps Git's filename quoting out of comparisons.
    /// A revision that is not a tree-ish is an error; an absent path is omitted.
    pub(crate) fn tree_entries(
        &self,
        revision: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, TreeEntry>> {
        if paths.is_empty() {
            return Ok(BTreeMap::new());
        }
        self.library(library::Purpose::Replaced)?
            .tree_entries(revision, paths)
    }

    /// The entry at one literal path, or `None` when the tree has no such path.
    pub(crate) fn tree_entry(&self, revision: &str, path: &str) -> Result<Option<TreeEntry>> {
        Ok(self
            .tree_entries(revision, &[path.to_owned()])?
            .remove(path))
    }

    /// Whether the commit is in the object store. An object of another kind
    /// under the same ID is an error, not an absent commit.
    pub(crate) fn has_commit(&self, oid: &str) -> Result<bool> {
        let oid = oid.to_owned();
        match self
            .object_types(std::slice::from_ref(&oid))?
            .remove(&oid)
            .flatten()
            .as_deref()
        {
            Some("commit") => Ok(true),
            None => Ok(false),
            Some(kind) => Err(Error::message(format!(
                "Git object {oid} is a {kind}, not a commit"
            ))),
        }
    }

    /// The content `git show <revision>:<path>` prints for a file or symlink,
    /// or `None` when the tree has no such path.
    pub(crate) fn file_bytes_at(&self, revision: &str, path: &str) -> Result<Option<Vec<u8>>> {
        let Some(entry) = self.tree_entry(revision, path)? else {
            return Ok(None);
        };
        if entry.kind != "blob" {
            return Err(Error::message(format!("{revision}:{path} is not a file")));
        }
        self.blob_bytes(&entry.oid).map(Some)
    }

    pub(crate) fn file_text_at(&self, revision: &str, path: &str) -> Result<Option<String>> {
        Ok(self
            .file_bytes_at(revision, path)?
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
    }

    pub(crate) fn blob_text(&self, oid: &str) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.blob_bytes(oid)?).into_owned())
    }

    fn blob_bytes(&self, oid: &str) -> Result<Vec<u8>> {
        let oid = oid.to_owned();
        self.read_blobs(std::slice::from_ref(&oid))?
            .remove(&oid)
            .ok_or_else(|| Error::message(format!("Git blob {oid} was absent from batch output")))
    }

    /// Lists every entry below a revision's tree, or below the given literal
    /// path prefixes, in Git's order. A prefix matches whole path components,
    /// and a file path lists that file. `size` is filled only when sizes were
    /// asked for, and only for blobs that are in the object store.
    pub(crate) fn list_tree(
        &self,
        revision: &str,
        under: &[String],
        with_trees: bool,
        with_sizes: bool,
    ) -> Result<Vec<TreeRecord>> {
        self.library(library::Purpose::Replaced)?
            .list_tree(revision, under, with_trees, with_sizes)
    }

    /// Resolves each revision to the object it finally names (`to_tree`: to
    /// its tree), following annotated tags. One answer per input, in order:
    /// the object ID and kind, or `None` when Git finds no such object.
    pub(crate) fn peel(
        &self,
        revisions: &[String],
        to_tree: bool,
    ) -> Result<Vec<Option<(String, String)>>> {
        if revisions.is_empty() {
            return Ok(Vec::new());
        }
        for revision in revisions {
            if revision.is_empty() || revision.chars().any(char::is_whitespace) {
                return Err(Error::message(format!("invalid Git revision {revision:?}")));
            }
        }
        self.library(library::Purpose::Replaced)?
            .peel(revisions, to_tree)
    }

    /// Size and packed size of each object, one answer per requested ID in
    /// order, as `git cat-file --batch-check` gives them. A missing object
    /// is an error.
    pub(crate) fn object_sizes(&self, oids: &[String]) -> Result<Vec<ObjectSize>> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        for oid in oids {
            if !is_oid(oid) {
                return Err(Error::message(format!("invalid Git object ID {oid:?}")));
            }
        }
        // Replace refs are followed here as `git` follows them.
        self.library(library::Purpose::Unreplaced)?
            .object_sizes(oids)
    }

    /// The kind and raw body of the object stored under this ID itself,
    /// ignoring replace refs.
    pub(crate) fn unreplaced_object(&self, oid: &str) -> Result<(String, Vec<u8>)> {
        if !is_oid(oid) {
            return Err(Error::message(format!("invalid Git object ID {oid:?}")));
        }
        let repo = self.library(library::Purpose::Unreplaced)?;
        let (kind, body) = repo.object(oid)?;
        Ok((kind.to_owned(), body))
    }

    /// What `git status --short` (`-z` where `request` asks) prints with
    /// the index file `index` (from the root; the checkout's own where there
    /// is none) for the paths `pathspecs` select. Never the branch header
    /// or the colors the user's settings may add to `--short`: the list is
    /// read for changes.
    pub(crate) fn status(
        &self,
        index: Option<&Path>,
        request: StatusRequest,
        pathspecs: &[String],
    ) -> Result<Vec<u8>> {
        self.library(library::Purpose::Replaced)?
            .status(index, &request, pathspecs)
    }

    /// The ids `git hash-object --filters` gives the files of the work tree
    /// at `paths`, which are paths from the root: of their content as the
    /// repository would store it, through the clean filters and the
    /// conversions their attributes name.
    pub(crate) fn filtered_worktree_hashes(
        &self,
        paths: &[String],
    ) -> Result<BTreeMap<String, String>> {
        if paths.is_empty() {
            return Ok(BTreeMap::new());
        }
        let names = paths.iter().map(String::as_bytes).collect::<Vec<_>>();
        // Attribute files of the index are read through replace refs, as
        // `git` reads them.
        let ids = self
            .library(library::Purpose::Replaced)?
            .worktree_hashes(&names)?;
        Ok(paths.iter().cloned().zip(ids).collect())
    }

    pub fn existing_paths(&self, revision: &str, paths: &[String]) -> Result<BTreeSet<String>> {
        Ok(self
            .file_ids(revision, paths, false, true, false)?
            .into_iter()
            .filter_map(|(path, oid)| oid.map(|_| path))
            .collect())
    }

    fn file_ids(
        &self,
        revision: &str,
        paths: &[String],
        regular_only: bool,
        verify_existence: bool,
        blobs_only: bool,
    ) -> Result<BTreeMap<String, Option<String>>> {
        let mut found = if paths.is_empty() {
            BTreeMap::new()
        } else {
            self.library(library::Purpose::Replaced)?.file_ids(
                revision,
                paths,
                regular_only,
                blobs_only,
            )?
        };
        if verify_existence {
            let objects =
                self.object_types(&found.values().filter_map(Clone::clone).collect::<Vec<_>>())?;
            for oid in found.values_mut() {
                if oid.as_ref().is_some_and(|oid| {
                    let kind = objects.get(oid).and_then(Option::as_deref);
                    kind.is_none() || (blobs_only && kind != Some("blob"))
                }) {
                    *oid = None;
                }
            }
        }
        Ok(found)
    }

    /// The kind of every unique object, `None` for one that is not stored.
    pub fn object_types(&self, oids: &[String]) -> Result<BTreeMap<String, Option<String>>> {
        let unique = oids.iter().collect::<BTreeSet<_>>();
        if unique.is_empty() {
            return Ok(BTreeMap::new());
        }
        for oid in &unique {
            if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(Error::message(format!("invalid Git object ID {oid:?}")));
            }
        }
        let repo = self.library(library::Purpose::Replaced)?;
        unique
            .into_iter()
            .map(|oid| Ok((oid.clone(), repo.object_kind(oid)?.map(str::to_owned))))
            .collect()
    }

    /// Hands every requested blob to `visit`, once and in order, with its
    /// bytes as stored. A missing object and one that is no blob fail the
    /// read at that object.
    pub fn visit_blobs(
        &self,
        oids: &[String],
        mut visit: impl FnMut(&str, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut seen = BTreeSet::new();
        let oids = oids
            .iter()
            .filter(|oid| seen.insert(*oid))
            .collect::<Vec<_>>();
        if oids.is_empty() {
            return Ok(());
        }
        for oid in &oids {
            if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(Error::message(format!(
                    "invalid Git blob object ID {oid:?}"
                )));
            }
        }
        self.library(library::Purpose::Replaced)?
            .visit_blobs(&oids, &mut visit)
    }

    pub fn read_blobs(&self, oids: &[String]) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut contents = BTreeMap::new();
        self.visit_blobs(oids, |oid, content| {
            contents.insert(oid.to_owned(), content.to_vec());
            Ok(())
        })?;
        Ok(contents)
    }

    /// Equivalent to individual `git show <revision>:<path>` blob reads, with
    /// bounded path arguments and one batched content read for unique objects.
    pub fn show_files(&self, revision: &str, paths: &[String]) -> Result<BTreeMap<String, String>> {
        self.show_file_blobs(revision, paths, false)
    }

    pub fn show_regular_files(
        &self,
        revision: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, String>> {
        self.show_file_blobs(revision, paths, true)
    }

    fn show_file_blobs(
        &self,
        revision: &str,
        paths: &[String],
        regular_only: bool,
    ) -> Result<BTreeMap<String, String>> {
        // The content batch below verifies object existence and type itself.
        let ids = self.file_ids(revision, paths, regular_only, false, true)?;
        let oids = ids.values().filter_map(Clone::clone).collect::<Vec<_>>();
        for (path, oid) in &ids {
            if oid.is_none() {
                return Err(Error::message(format!(
                    "Git blob {revision}:{path} is missing"
                )));
            }
        }
        let contents = self.read_blobs(&oids)?;
        ids.into_iter()
            .map(|(path, oid)| {
                let oid = oid.expect("validated blob identity");
                let content = contents.get(&oid).ok_or_else(|| {
                    Error::message(format!("Git blob {oid} was absent from batch output"))
                })?;
                Ok((path, String::from_utf8_lossy(content).into_owned()))
            })
            .collect()
    }

    /// The files of the work tree inside `scopes` that Git tracks in the
    /// shared index or would add (`git ls-files --cached --others
    /// --exclude-standard`), present on disk, sorted, without the private
    /// state of the program. While the command keeps listings
    /// ([`Self::keep_listings`]), the answer is kept for the same scopes
    /// until a write into a work tree is announced, and only the presence
    /// of each path is looked up again.
    pub fn visible_paths(&self, scopes: &[String]) -> Result<Vec<String>> {
        let listed = self.listed_paths(scopes)?;
        present_paths(
            &self.root,
            &listed.iter().map(String::as_str).collect::<Vec<_>>(),
        )
    }

    /// The listing of [`Self::visible_paths`] before the presence check:
    /// the kept one, or a new one that is kept.
    fn listed_paths(&self, scopes: &[String]) -> Result<std::sync::Arc<Vec<String>>> {
        let writes = {
            let kept = KEPT_LISTINGS.lock().expect("kept listings");
            if kept.writing == 0
                && let Some(found) = kept
                    .roots
                    .get(&self.root)
                    .and_then(|root| root.listings.get(scopes))
            {
                return Ok(found.clone());
            }
            kept.writes
        };
        let listed = std::sync::Arc::new(self.list_visible_paths(scopes)?);
        let mut kept = KEPT_LISTINGS.lock().expect("kept listings");
        // A write announced while the work tree was listed may have changed
        // what the listing saw.
        if kept.writing == 0
            && kept.writes == writes
            && let Some(root) = kept.roots.get_mut(&self.root)
        {
            root.listings.insert(scopes.to_vec(), listed.clone());
        }
        Ok(listed)
    }

    /// Whether the listings kept in this repository still hold as far as
    /// `found` shows: `found` are paths inside `scopes` that were read from
    /// the work tree since, such as those a staging changed, and each that
    /// is on disk must be named by every listing kept for `scopes` or for
    /// scopes that hold all of them. A file that appeared after such a
    /// listing fails this; then everything kept is dropped, as after an
    /// announced write, and the change is counted among the writes
    /// ([`work_tree_writes`]). A listing kept for other scopes cannot be
    /// told apart from one that misses such a file, and is dropped. With
    /// nothing kept there is nothing to hold.
    pub(crate) fn kept_listing_holds(&self, scopes: &[String], found: &[String]) -> Result<bool> {
        let listings = {
            let mut kept = KEPT_LISTINGS.lock().expect("kept listings");
            let Some(root) = kept.roots.get_mut(&self.root) else {
                return Ok(true);
            };
            // No scopes stand for the whole work tree.
            root.listings.retain(|listed, _| {
                listed.is_empty()
                    || (!scopes.is_empty() && scopes.iter().all(|scope| listed.contains(scope)))
            });
            root.listings.values().cloned().collect::<Vec<_>>()
        };
        let unlisted = found
            .iter()
            .filter(|path| {
                listings
                    .iter()
                    .any(|listed| listed.binary_search(path).is_err())
            })
            .map(String::as_str)
            .collect::<Vec<_>>();
        if present_paths(&self.root, &unlisted)?.is_empty() {
            return Ok(true);
        }
        KEPT_LISTINGS.lock().expect("kept listings").written();
        Ok(false)
    }

    /// Drops the listings kept in this repository without counting a
    /// write, so that the next listing of each set of scopes is Git's
    /// answer of that moment, while what was staged or read before stays
    /// as good as it was.
    pub(crate) fn forget_listings(&self) {
        let mut kept = KEPT_LISTINGS.lock().expect("kept listings");
        if let Some(root) = kept.roots.get_mut(&self.root) {
            root.listings.clear();
        }
    }

    /// Keeps the listings of [`Self::visible_paths`] in this repository
    /// until the value returned is dropped. A command holds it while it
    /// reads the same scopes again and again; every write it makes into the
    /// work tree in the meantime must be announced with
    /// [`WorkTreeWrite::start`], which drops what is kept.
    pub(crate) fn keep_listings(&self) -> KeptListings {
        let mut kept = KEPT_LISTINGS.lock().expect("kept listings");
        kept.roots.entry(self.root.clone()).or_default().holders += 1;
        KeptListings {
            root: self.root.clone(),
        }
    }

    /// `git ls-files --cached --others --exclude-standard -z -- <scopes>`,
    /// answered in the process.
    fn list_visible_paths(&self, scopes: &[String]) -> Result<Vec<String>> {
        let everything = [".".to_owned()];
        let pathspecs = match scopes.is_empty() {
            true => &everything[..],
            false => scopes,
        };
        let listing = library::Untracked {
            cached: true,
            others: true,
            ..Default::default()
        };
        // No object is read, so replace refs do not matter.
        let listed = self
            .library(library::Purpose::Unreplaced)?
            .ls_files(None, listing, pathspecs)?;
        let mut paths = listed
            .into_iter()
            .map(|path| {
                String::from_utf8(path)
                    .map_err(|_| Error::message("Git listed a path that is not UTF-8"))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            // Private state stays outside content discovery even before an
            // upgraded checkout regenerates the root ignore rules.
            .filter(|path| !Path::new(path).starts_with(crate::local_state::LOCAL_STATE_PATH))
            .collect::<Vec<_>>();
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    /// The untracked paths the ignore rules hide, an untracked directory
    /// as one entry with a slash at its end, as `git ls-files --others
    /// --ignored --exclude-standard --directory -z -- <pathspecs>` lists
    /// them.
    pub(crate) fn ignored_untracked_paths(&self, pathspecs: &[String]) -> Result<Vec<Vec<u8>>> {
        let listing = library::Untracked {
            others: true,
            ignored: true,
            directory: true,
            ..Default::default()
        };
        // No object is read.
        self.library(library::Purpose::Unreplaced)?
            .ls_files(None, listing, pathspecs)
    }

    pub fn common_dir(&self) -> Result<PathBuf> {
        // No object is read, so replace refs do not matter.
        let repo = self.library(library::Purpose::Unreplaced)?;
        Ok(repo.directories()?.1)
    }

    pub fn git_dir(&self) -> Result<PathBuf> {
        let repo = self.library(library::Purpose::Unreplaced)?;
        Ok(repo.directories()?.0)
    }

    /// [`Self::git_dir`] and [`Self::common_dir`] from one opening.
    pub fn directories(&self) -> Result<(PathBuf, PathBuf)> {
        self.library(library::Purpose::Unreplaced)?.directories()
    }

    pub fn branch_worktrees(&self, branch: &str) -> Result<Vec<PathBuf>> {
        Ok(self
            .worktrees()?
            .into_iter()
            .filter(|worktree| worktree.branch.as_deref() == Some(branch))
            .map(|worktree| worktree.path)
            .collect())
    }

    /// Gives the remote `origin` of this checkout its shared branch `main`,
    /// as every remote of a checkout has: an empty commit on the branch the
    /// checkout is on, pushed. A listing that can decide that a ref is
    /// absent refuses an answer without the shared branch.
    #[cfg(test)]
    pub(crate) fn push_shared_branch(&self) {
        self.run([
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
            "shared",
        ])
        .unwrap();
        self.run(["push", "-q", "origin", "HEAD:refs/heads/main"])
            .unwrap();
    }

    /// A new SHA-1 repository on `main` that keeps its refs as files,
    /// whatever Git's defaults are: fixtures write ref files by hand to get
    /// refs that no Git command agrees to create.
    #[cfg(test)]
    pub(crate) fn init_with_ref_files(root: &Path) -> Self {
        let repo = Self::at(root);
        let init = ["init", "-q", "-b", "main", "--object-format=sha1"];
        // Before `--ref-format` (Git 2.45) files were the only format.
        let chosen = repo
            .run_unchecked(init.into_iter().chain(["--ref-format=files"]))
            .unwrap();
        if !chosen.success() {
            repo.run(init).unwrap();
        }
        repo
    }

    /// The branch `HEAD` names; `None` when `HEAD` is detached.
    pub fn current_branch(&self) -> Result<Option<String>> {
        self.library(library::Purpose::Replaced)?.current_branch()
    }

    /// The object id `reference` (`HEAD` or a full `refs/...` name) points
    /// to: a tag ref gives the tag object, and the object is not looked up.
    /// `None` means the ref does not exist; a ref that cannot be read is an
    /// error.
    pub fn optional_oid(&self, reference: &str) -> Result<Option<String>> {
        full_ref_name(reference)?;
        self.library(library::Purpose::Replaced)?.ref_id(reference)
    }

    /// The full name of the ref that the symbolic ref `reference` (`HEAD`
    /// or a full `refs/...` name) points to, whether or not that target
    /// exists. `None` means `reference` is a plain ref or does not exist.
    pub fn symbolic_target(&self, reference: &str) -> Result<Option<String>> {
        full_ref_name(reference)?;
        self.library(library::Purpose::Replaced)?
            .symbolic_target(reference)
    }

    /// The refs below `prefix`, which matches whole path components, in
    /// Git's order. A ref that Git skips because it cannot read it fails the
    /// listing: callers treat a ref that is not listed as one that does not
    /// exist. Every loose ref is read before `packed-refs`, as `git` reads
    /// them, so that a ref packed meanwhile is not left out.
    pub(crate) fn refs_under(&self, prefix: &str, peel_tags: bool) -> Result<Vec<RefEntry>> {
        self.library(library::Purpose::Replaced)?
            .refs_under(prefix, peel_tags)
    }

    /// Deletes the ref `name` where it holds `expected`, as `git update-ref
    /// --no-deref -d <name> <expected>` does. A symbolic ref and the branch
    /// `HEAD` names are refused.
    pub(crate) fn delete_ref(&self, name: &str, expected: &str) -> Result<()> {
        self.library(library::Purpose::Replaced)?
            .delete_ref(name, expected)
    }

    /// Whether commit `ancestor` is reachable from commit `descendant`; a
    /// commit is its own ancestor.
    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        self.library(library::Purpose::Replaced)?
            .is_ancestor(ancestor, descendant)
    }

    /// The best common ancestors of two commits, sorted by id: what
    /// `git merge-base --all` prints; none when their histories are
    /// unrelated.
    pub fn merge_bases(&self, one: &str, two: &str) -> Result<Vec<String>> {
        self.library(library::Purpose::Replaced)?
            .merge_bases(one, two)
    }

    /// The paths that differ between two trees, sorted. A rename is its two
    /// paths.
    pub(crate) fn changed_paths(&self, old: &str, new: &str) -> Result<Vec<String>> {
        self.library(library::Purpose::Replaced)?
            .changed_paths(old, new)
    }

    /// The entries that differ between two trees, in Git's order, without
    /// rename detection.
    pub(crate) fn tree_changes(
        &self,
        old: &str,
        new: &str,
        keep: Changed<'_>,
    ) -> Result<Vec<TreeChange>> {
        self.library(library::Purpose::Replaced)?
            .tree_changes(old, new, keep)
    }

    /// The objects reachable from `wanted` and not from `known`, as
    /// `git rev-list --objects` lists them: commits first, then trees and
    /// blobs under the name they are first met with.
    pub(crate) fn new_objects(
        &self,
        wanted: &[Start<'_>],
        known: &[Start<'_>],
    ) -> Result<Vec<ListedObject>> {
        self.library(library::Purpose::Replaced)?
            .new_objects(wanted, known)
    }

    /// The commits reachable from `wanted` and not from `excluded`, in
    /// the order of `git rev-list`: the walk below `new_objects`, alone.
    #[cfg(test)]
    fn range(&self, wanted: &[&str], excluded: &[&str]) -> Result<Vec<String>> {
        self.library(library::Purpose::Replaced)?
            .range(wanted, excluded)
    }

    /// What each commit that is reachable from `tip` and not from `base`
    /// changed among the kept paths, oldest commit first. Commits that
    /// changed none of them are left out; a merge has an empty group.
    pub(crate) fn history_changes(
        &self,
        tip: &str,
        base: &str,
        keep: Changed<'_>,
    ) -> Result<Vec<Vec<TreeChange>>> {
        let commits = self.history_commits(tip, base, keep)?;
        Ok(commits.into_iter().map(|(_, changes)| changes).collect())
    }

    /// [`Self::history_changes`] with the id of the commit before each
    /// group.
    fn history_commits(
        &self,
        tip: &str,
        base: &str,
        keep: Changed<'_>,
    ) -> Result<Vec<(String, Vec<TreeChange>)>> {
        self.library(library::Purpose::Replaced)?
            .history_changes(tip, base, keep)
    }

    /// The paths that differ between two commits, one per line as
    /// `git diff --name-only` prints them: renames detected as
    /// `diff.renames` says, a rename by its new path alone, and paths
    /// quoted as `core.quotePath` says. The answer decides whether a
    /// branch is moved back.
    pub(crate) fn changed_path_lines(&self, baseline: &str, current: &str) -> Result<String> {
        let lines = self
            .library(library::Purpose::Replaced)?
            .changed_path_lines(baseline, current)?;
        Ok(String::from_utf8_lossy(&lines).into_owned())
    }

    /// Whether two commits differ at or below one of `paths`, each of
    /// which is a literal path: a path differs when the entries the two
    /// trees have there do.
    pub(crate) fn changes_within(
        &self,
        baseline: &str,
        current: &str,
        paths: &[&str],
    ) -> Result<bool> {
        self.library(library::Purpose::Replaced)?
            .differs_within(baseline, current, paths)
    }

    /// The commits `git log --all --raw --no-renames -- <keep>` shows,
    /// latest first, each with the records it prints below it: none for a
    /// merge, and none for a commit without parents where `log.showRoot`
    /// is false. Git's simplification of history decides which commits are
    /// shown: one that changed none of the kept paths against a parent is
    /// not, and the walk goes on through that parent alone.
    pub(crate) fn logged_commits(&self, keep: Changed<'_>) -> Result<Vec<LoggedCommit>> {
        let repo = self.library(library::Purpose::Replaced)?;
        Ok(repo
            .logged(keep, false)?
            .into_iter()
            .map(|shown| LoggedCommit {
                commit: shown.commit.to_hex().to_string(),
                changes: shown.records,
                paths: shown.paths,
            })
            .collect())
    }

    /// Whether `git --literal-pathspecs log --all -1 -- <path>` shows a
    /// commit: whether the walk of [`Self::logged_commits`] finds one that
    /// changed the path or what is below it. "Never" is the answer that
    /// permits, so it is Git's: the same simplification of history, and
    /// with `log.follow` the walk `git` makes then.
    pub(crate) fn ever_recorded(&self, path: &str) -> Result<bool> {
        let repo = self.library(library::Purpose::Replaced)?;
        Ok(!repo.logged(Changed::Literal(path), true)?.is_empty())
    }

    /// The message of a commit as `git show -s --format=%B` prints it.
    pub(crate) fn commit_message(&self, oid: &str) -> Result<String> {
        let message = self
            .library(library::Purpose::Replaced)?
            .commit_message(oid)?;
        Ok(String::from_utf8_lossy(&message).into_owned())
    }

    /// The identity `git var GIT_AUTHOR_IDENT` or `GIT_COMMITTER_IDENT`
    /// prints, dated now, or `git`'s reason to give none.
    pub(crate) fn identity(&self, role: Role) -> Result<std::result::Result<String, String>> {
        // No object is read.
        let repo = self.library(library::Purpose::Unreplaced)?;
        Ok(repo
            .identity_now(role)?
            .map(|identity| String::from_utf8_lossy(&identity).into_owned()))
    }

    /// Writes the commit `git commit-tree <tree> -p <parent>...` writes for
    /// `message` and gives its id.
    pub(crate) fn commit_tree(
        &self,
        tree: &str,
        parents: &[&str],
        message: &str,
    ) -> Result<String> {
        self.library(library::Purpose::Replaced)?
            .commit_tree(tree, parents, message.as_bytes())
    }

    /// The names of the remotes, as `git remote` lists them.
    pub(crate) fn remote_names(&self) -> Result<Vec<String>> {
        // No object is read.
        let repo = self.library(library::Purpose::Unreplaced)?;
        Ok(repo
            .facts()
            .remote_names()
            .into_iter()
            .map(|name| String::from_utf8_lossy(&name).into_owned())
            .collect())
    }

    /// For each path, in order, the rule that decides it in this checkout,
    /// the index left aside. A path no rule matches gives `None`; a negated
    /// rule that re-includes a path is a rule like any other.
    pub(crate) fn ignore_rules(
        &self,
        paths: &[&[u8]],
        failure: &str,
    ) -> Result<Vec<Option<DecidingRule>>> {
        if ignore_query(paths, failure)?.is_none() {
            return Ok(Vec::new());
        }
        let refused = |error: Error| Error::message(format!("{failure}: {error}"));
        // No object is read, so replace refs change nothing.
        let repo = self
            .library(library::Purpose::Unreplaced)
            .map_err(refused)?;
        let settings = self.ignore_settings(&repo).map_err(refused)?;
        let rules = repo.ignore_rules(&settings, paths).map_err(refused)?;
        let named = |(source, line, pattern)| DecidingRule {
            source,
            line,
            pattern,
        };
        Ok(rules.into_iter().map(|rule| rule.map(named)).collect())
    }

    /// [`Self::ignore_rules`] for a directory that stands in for the work
    /// tree, with this repository's `info/exclude` and configuration, as
    /// `git -C <work_tree> --git-dir <real Git directory> --work-tree
    /// <work_tree> check-ignore -v --non-matching --no-index` names them:
    /// `info/exclude` under the real path of the common directory, and a
    /// relative `core.excludesFile` read below the stand-in.
    pub(crate) fn shadow_ignore_rules(
        &self,
        work_tree: &Path,
        paths: &[&[u8]],
        failure: &str,
    ) -> Result<Vec<Option<DecidingRule>>> {
        if ignore_query(paths, failure)?.is_none() {
            return Ok(Vec::new());
        }
        let refused = |error: Error| Error::message(format!("{failure}: {error}"));
        let rules = self
            .stand_in_rules(work_tree, work_tree, paths)
            .map_err(refused)?;
        let named = |(source, line, pattern)| DecidingRule {
            source,
            line,
            pattern,
        };
        Ok(rules.into_iter().map(|rule| rule.map(named)).collect())
    }

    /// The rules that decide `paths` in `work_tree`, standing in for the
    /// work tree, with a relative `core.excludesFile` read below
    /// `global_from`.
    fn stand_in_rules(
        &self,
        work_tree: &Path,
        global_from: &Path,
        paths: &[&[u8]],
    ) -> Result<Vec<Option<library::IgnoreRule>>> {
        // No object is read, so replace refs change nothing.
        let repo = self.library(library::Purpose::Unreplaced)?;
        let settings = self.ignore_settings(&repo)?;
        repo.stand_in_ignore_rules(&settings, work_tree, global_from, paths)
    }

    /// The settings the ignore rules are read with, refused where the
    /// folding of case would differ from `git`'s.
    fn ignore_settings(&self, repo: &library::Repo) -> Result<facts::IgnoreSettings> {
        let (home, xdg) = (
            std::env::var_os("HOME"),
            std::env::var_os("XDG_CONFIG_HOME"),
        );
        let settings = repo
            .facts()
            .ignore_settings(home.as_deref(), xdg.as_deref())?;
        let character_type = crate::process::git_character_type();
        let character_type = character_type
            .as_deref()
            .map(std::ffi::OsStr::as_encoded_bytes);
        library::character_type_refusal(settings.fold, character_type)?;
        Ok(settings)
    }

    /// The paths among `paths` that the ignore rules hide in a directory
    /// standing in for the work tree, where `core.excludesFile` names the
    /// file it names in this checkout, as `git --git-dir <real Git
    /// directory> --work-tree <work_tree> -c core.excludesFile=<absolute>
    /// check-ignore --no-index` lists them. An answer that hides something
    /// always names at least one path.
    pub(crate) fn shadow_ignored(&self, work_tree: &Path, paths: &[String]) -> Result<Vec<String>> {
        let refused =
            |error: Error| Error::message(format!("cannot validate Git ignore rules: {error}"));
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let queried = paths.iter().map(String::as_bytes).collect::<Vec<_>>();
        let rules = self
            .stand_in_rules(work_tree, &self.root, &queried)
            .map_err(refused)?;
        Ok(paths
            .iter()
            .zip(rules)
            .filter(|(_, rule)| {
                rule.as_ref()
                    .is_some_and(|(_, _, pattern)| !pattern.starts_with(b"!"))
            })
            .map(|(path, _)| path.clone())
            .collect())
    }

    /// Whether the ignore rules hide `path`, tracked or not: a rule decides
    /// it and that rule is not negated. A query that cannot be answered
    /// reads as "not hidden", which is the answer that refuses.
    pub(crate) fn ignores_unindexed(&self, path: &str) -> Result<bool> {
        let rules = self.ignore_rules(&[path.as_bytes()], "cannot read the ignore rules");
        Ok(matches!(
            rules.as_deref(),
            Ok([Some(rule)]) if !rule.negated()
        ))
    }

    /// Whether `path` is untracked and hidden by the ignore rules, as `git
    /// check-ignore --quiet -- <path>` answers. What `git` would refuse,
    /// such as an index it cannot read, reads as "not hidden", which is the
    /// answer the diagnosis reports as an error; a setup the program does
    /// not handle is refused.
    pub(crate) fn ignores_untracked(&self, path: &str) -> Result<bool> {
        let answer = self.library(library::Purpose::Unreplaced).and_then(|repo| {
            let settings = self.ignore_settings(&repo)?;
            repo.ignores_untracked(&settings, path.as_bytes())
        });
        match answer {
            Ok(answer) => Ok(answer.unwrap_or(false)),
            Err(error) if error.to_string().contains(library::UNSUPPORTED) => Err(error),
            Err(_) => Ok(false),
        }
    }

    /// What `git check-attr filter -- <path>` says of `path`: the value of
    /// the attribute, or `set`, `unset` or `unspecified`.
    pub(crate) fn filter_attribute(&self, path: &str) -> Result<String> {
        self.library(library::Purpose::Replaced)?
            .filter_attribute(path)
    }

    /// Fetches `branch` of `remote` into `refs/remotes/<remote>/<branch>`
    /// and gives where it is. Stopped when Git has reported no progress for
    /// [`fetch_bound`]. Stays on `git`, as every read from a remote does.
    pub fn fetch_branch(&self, remote: &str, branch: &str) -> Result<String> {
        let remote_ref = format!("refs/remotes/{remote}/{branch}");
        let refspec = format!("+refs/heads/{branch}:{remote_ref}");
        self.fetch_from(&["--no-tags", "--no-write-fetch-head", remote, &refspec])?;
        self.optional_oid(&remote_ref)?
            .ok_or_else(|| Error::message(format!("fetch did not create {remote_ref}")))
    }

    /// Refuses an operation that changes the task namespace (creation,
    /// adoption, rename, archive) while the local shared branch differs from
    /// the revision just fetched from the remote. Such an operation decided
    /// from a stale checkout can collide with tasks that already exist
    /// upstream; changing an existing task's content needs no such check.
    pub fn require_synchronized(
        &self,
        remote: &str,
        branch: &str,
        fetched_oid: &str,
        operation: &str,
    ) -> Result<()> {
        let local = self.optional_oid(&format!("refs/heads/{branch}"))?;
        if local.as_deref() == Some(fetched_oid) {
            return Ok(());
        }
        Err(Error::message(format!(
            "{operation} requires a synchronized shared checkout: local {branch} is at {} but {remote}/{branch} is at {fetched_oid}; run `workspace-mgr refresh` in the shared checkout on {branch} first",
            local.as_deref().unwrap_or("no revision")
        )))
    }

    /// Makes the commit `oid` that `remote`'s `branch` pointed to available
    /// locally without updating any ref, fetching the branch only when the
    /// object is missing; the fetch is bounded as [`Self::fetch_objects`]
    /// is.
    pub fn fetch_branch_objects(&self, remote: &str, branch: &str, oid: &str) -> Result<()> {
        if self.has_commit(oid)? {
            return Ok(());
        }
        self.fetch_objects(remote, &format!("refs/heads/{branch}"))?;
        if self.has_commit(oid)? {
            return Ok(());
        }
        Err(Error::message(format!(
            "{remote}/{branch} changed while it was being inspected; retry"
        )))
    }

    /// Fetches what `reference` names on `remote` and writes no ref and no
    /// `FETCH_HEAD`. Stopped when Git has reported no progress for
    /// [`fetch_bound`]. Stays on `git`, as every command that talks to a
    /// remote does.
    pub(crate) fn fetch_objects(&self, remote: &str, reference: &str) -> Result<()> {
        self.fetch_from(&[
            "--no-tags",
            "--no-write-fetch-head",
            "--refmap=",
            remote,
            reference,
        ])
    }

    /// Makes the local refs that `refspecs` name an exact copy of what
    /// `remote` has: a ref the remote no longer has is deleted. Stopped when
    /// Git has reported no progress for [`fetch_bound`]. Stays on `git`.
    pub(crate) fn fetch_mirror(&self, remote: &str, refspecs: &[&str]) -> Result<()> {
        let mut fetch = vec!["--prune", "--no-tags", "--no-write-fetch-head", remote];
        fetch.extend_from_slice(refspecs);
        self.fetch_from(&fetch)
    }

    fn remote_refs_args<'a>(remote: &'a str, patterns: &[&'a str]) -> Vec<&'a str> {
        let mut args = vec!["--refs", "--", remote];
        args.extend_from_slice(patterns);
        args
    }

    /// The refs of `remote` that match `patterns`, as `git ls-remote --refs`
    /// prints them: no `HEAD`, no peeled tags, and nothing when none
    /// matches. Git also lists a ref that merely ends in a pattern, so the
    /// caller checks the names. Stopped when it has not finished within
    /// [`listing_bound`], as every listing is. Stays on `git`.
    pub(crate) fn remote_refs(&self, remote: &str, patterns: &[&str]) -> Result<String> {
        self.remote_refs_bytes(remote, patterns)
            .map(|listing| String::from_utf8_lossy(&listing).into_owned())
    }

    /// [`Self::remote_refs`] as the bytes `git` writes, for a caller that
    /// compares the whole answer. Stays on `git`.
    pub(crate) fn remote_refs_bytes(&self, remote: &str, patterns: &[&str]) -> Result<Vec<u8>> {
        Ok(self
            .list_remote(&Self::remote_refs_args(remote, patterns))?
            .stdout)
    }

    /// The branches and tags of `remote` that match `patterns`, listed
    /// together with the shared branch `refs/heads/<shared>`, whose row is
    /// taken out. An answer without that row is the error
    /// [`no_shared_branch`], never a listing in which nothing matched: Git
    /// reads some failed answers as a remote without refs, and a ref that
    /// such an answer leaves out would look absent.
    ///
    /// A pattern is a branch or a tag, or ends in `/*` below `refs/heads/`
    /// or `refs/tags/`. Only branches (`--heads`) and, when a tag is asked
    /// for, tags (`--tags`) are listed, so the remote is asked for those
    /// alone and a ref elsewhere (`refs/original/`, `refs/pull/`) is never a
    /// row. Git lists every ref whose name ends in a pattern: a row listed
    /// only because its name ends in the shared branch's is left out, and
    /// every other row is the caller's to check. Stopped when it has not
    /// finished within [`listing_bound`]. Stays on `git`.
    pub(crate) fn remote_refs_with_shared(
        &self,
        remote: &str,
        shared: &str,
        patterns: &[&str],
    ) -> Result<SharedListing> {
        let branch = format!("refs/heads/{shared}");
        for pattern in patterns {
            let name = pattern.strip_suffix("/*").unwrap_or(pattern);
            if name.contains('*')
                || !["refs/heads/", "refs/tags/"]
                    .iter()
                    .any(|place| name.starts_with(place))
            {
                return Err(Error::message(format!(
                    "a listing with the shared branch lists branches and tags only, not {pattern:?}"
                )));
            }
        }
        let mut args = vec!["--heads"];
        if patterns
            .iter()
            .any(|pattern| pattern.starts_with("refs/tags/"))
        {
            args.push("--tags");
        }
        args.extend(["--refs", "--", remote, branch.as_str()]);
        args.extend_from_slice(patterns);
        let output = self.list_remote(&args)?;
        let listing = String::from_utf8_lossy(&output.stdout);
        let mut tip = None;
        let mut rows = String::new();
        for line in listing.split_inclusive('\n') {
            match line.trim_end_matches('\n').split_once('\t') {
                Some((oid, name)) if name == branch => {
                    if !is_oid(oid) || tip.replace(oid.to_owned()).is_some() {
                        return Err(Error::message(format!(
                            "Git remote {remote:?} answered an invalid or repeated row for {branch}"
                        )));
                    }
                }
                // Listed for the shared branch, which it is not.
                Some((_, name))
                    if listed_for(name, &branch)
                        && !patterns.iter().any(|pattern| listed_for(name, pattern)) => {}
                _ => rows.push_str(line),
            }
        }
        let tip = tip.ok_or_else(|| no_shared_branch(remote, shared, "a listing of its refs"))?;
        Ok(SharedListing { tip, rows })
    }

    /// The rows `<oid>\t<name>` of a ref listing, one at a time; a line
    /// without a tab is the error `invalid`. Neither field is checked: each
    /// caller knows what it asked for.
    pub(crate) fn ref_rows<'a>(
        listing: &'a str,
        invalid: &'a str,
    ) -> impl Iterator<Item = Result<(&'a str, &'a str)>> + 'a {
        listing
            .lines()
            .map(move |line| line.split_once('\t').ok_or_else(|| Error::message(invalid)))
    }

    /// Every branch of `remote` as `git ls-remote --heads` prints it.
    /// Stopped when it has not finished within [`listing_bound`]. Stays on
    /// `git`.
    pub(crate) fn remote_heads(&self, remote: &str) -> Result<String> {
        // `--branches` is unknown to the oldest Git that is supported.
        let output = self.list_remote(&["--heads", remote])?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// The branch the `HEAD` of `remote` names, `None` when the remote does
    /// not say: it is empty, or its `HEAD` is detached. Stopped when it has
    /// not finished within [`listing_bound`]. Stays on `git`.
    pub(crate) fn remote_default_branch(&self, remote: &str) -> Result<Option<String>> {
        let output = self.list_remote(&["--symref", remote, "HEAD"])?;
        let listing = String::from_utf8_lossy(&output.stdout);
        Ok(listing.lines().find_map(|line| {
            line.strip_prefix("ref: refs/heads/")
                .and_then(|rest| rest.strip_suffix("\tHEAD"))
                .map(ToOwned::to_owned)
        }))
    }

    /// Where `branch` of `remote` is, `None` when the remote has no such
    /// branch. The same listing asks for the shared branch `shared`, and an
    /// answer without it is an error, never "no such branch" (see
    /// [`Self::remote_refs_with_shared`]), and the listing is bounded as
    /// that one is. Stays on `git`.
    pub fn remote_branch_oid(
        &self,
        remote: &str,
        branch: &str,
        shared: &str,
    ) -> Result<Option<String>> {
        let reference = format!("refs/heads/{branch}");
        let listing = self.remote_refs_with_shared(remote, shared, &[&reference])?;
        let mut found = None;
        for row in Self::ref_rows(&listing.rows, "invalid remote branch listing") {
            // Git also lists a branch whose name merely ends in this one's.
            let (oid, name) = row?;
            if name != reference {
                return Err(Error::message(format!("unexpected remote ref {name:?}")));
            }
            if !is_oid(oid) || found.replace(oid.to_owned()).is_some() {
                return Err(Error::message(format!(
                    "remote returned multiple or invalid matches for {reference}"
                )));
            }
        }
        Ok(match branch == shared {
            true => Some(listing.tip),
            false => found,
        })
    }

    pub fn ensure_branch_not_checked_out(&self, branch: &str) -> Result<()> {
        if !self.branch_worktrees(branch)?.is_empty() {
            return Err(Error::message(format!(
                "target branch {branch:?} is checked out in a worktree"
            )));
        }
        Ok(())
    }

    /// Whether `branch` is a name Git accepts below `refs/heads/`.
    pub fn is_valid_branch(&self, branch: &str) -> Result<bool> {
        Ok(library::valid_ref_name(&format!("refs/heads/{branch}")))
    }

    pub fn validate_branch(&self, branch: &str) -> Result<()> {
        match library::valid_ref_name(&format!("refs/heads/{branch}")) {
            true => Ok(()),
            false => Err(Error::message(format!(
                "{branch:?} is not a valid Git branch name"
            ))),
        }
    }

    /// The primary checkout that `core.worktree` of the Git directory
    /// `git_dir` names, as `git` finds it: in the configuration file of
    /// that directory alone, relative to the directory unless absolute.
    /// A separate Git directory records no other way back to its checkout.
    pub fn configured_work_tree(git_dir: &Path) -> Result<PathBuf> {
        let configured = library::Repo::own_configured_path(git_dir, "core.worktree")?;
        let Some(configured) = configured.filter(|path| !path.as_os_str().is_empty()) else {
            return Err(Error::message(
                "workspace-mgr cannot locate the primary checkout of a separate Git directory; configure Git core.worktree with the absolute primary checkout path",
            ));
        };
        Ok(match configured.is_absolute() {
            true => configured,
            false => git_dir.join(configured),
        })
    }

    pub fn validate_remote_name(&self, remote: &str) -> Result<()> {
        refuse_unsafe_remote_name(remote)?;
        let probe = format!("refs/remotes/{remote}/workspace-mgr-probe");
        match library::valid_ref_name(&probe) {
            true => Ok(()),
            false => Err(invalid_remote_name(remote)),
        }
    }
}

/// Refuses a name that is neither `HEAD` nor a valid full ref name: `git`
/// would read it as a revision or by its rules of abbreviation, or fail.
fn full_ref_name(reference: &str) -> Result<()> {
    let full = reference.starts_with("refs/") && library::valid_ref_name(reference);
    if reference != "HEAD" && !full {
        return Err(Error::message(format!(
            "cannot resolve {reference:?}: expected HEAD or a full ref name"
        )));
    }
    Ok(())
}

fn refuse_unsafe_remote_name(remote: &str) -> Result<()> {
    if remote.starts_with('-') || remote.chars().any(char::is_whitespace) {
        return Err(Error::message(format!(
            "unsafe Git remote name {remote:?}; configure a named remote"
        )));
    }
    Ok(())
}

fn invalid_remote_name(remote: &str) -> Error {
    Error::message(format!(
        "invalid Git remote name {remote:?}; configure a named remote"
    ))
}

/// The standard input that asks `git check-ignore --stdin -z` about `paths`,
/// or `None` when there is nothing to ask.
fn ignore_query(paths: &[&[u8]], failure: &str) -> Result<Option<Vec<u8>>> {
    if paths.is_empty() {
        return Ok(None);
    }
    let mut query = Vec::new();
    for path in paths {
        if path.contains(&0) {
            return Err(Error::message(format!(
                "{failure}: a path holds a NUL byte"
            )));
        }
        query.extend_from_slice(path);
        query.push(0);
    }
    Ok(Some(query))
}

/// Asks `git check-ignore` for the deciding rule of every path, for the
/// tests that compare the program with `git`. `args` are the options before
/// the subcommand. `--no-index` keeps the index out of the answer, and
/// `--non-matching` makes Git print one record per path, so a short answer
/// is seen.
#[cfg(test)]
fn deciding_rules(
    mut args: Vec<String>,
    cwd: &Path,
    paths: &[&[u8]],
    query: &[u8],
    failure: &str,
) -> Result<Vec<Option<DecidingRule>>> {
    args.extend(
        [
            "check-ignore",
            "-v",
            "-z",
            "--non-matching",
            "--no-index",
            "--stdin",
        ]
        .map(str::to_owned),
    );
    let refused = |detail: &str| Error::message(format!("{failure}: {detail}"));
    let output = match run_bytes("git", args, cwd, &BTreeMap::new(), Some(query), false) {
        // `git` refused before it had read the query. Whether the query
        // was written by then is a matter of timing, so the refusal reads
        // the same either way.
        Err(Error::Command { detail, .. }) => return Err(refused(&detail)),
        output => output?,
    };
    // 0: some rule matched; 1: none did.
    if !matches!(output.code, 0 | 1) {
        return Err(refused(output.stderr.trim()));
    }
    parse_deciding_rules(&output.stdout, paths)
}

#[cfg(test)]
fn parse_deciding_rules(stdout: &[u8], paths: &[&[u8]]) -> Result<Vec<Option<DecidingRule>>> {
    let incomplete = || Error::message("Git returned an incomplete ignore inventory");
    let fields = stdout.split(|byte| *byte == 0).collect::<Vec<_>>();
    let (records, tail) = fields.as_chunks::<4>();
    if records.len() != paths.len() || tail.len() != 1 || !tail[0].is_empty() {
        return Err(incomplete());
    }
    let mut rules = Vec::with_capacity(paths.len());
    for ([source, line, pattern, path], asked) in records.iter().zip(paths) {
        if path != asked {
            return Err(Error::message("Git returned a mismatched ignore path"));
        }
        if source.is_empty() {
            rules.push(None);
            continue;
        }
        let line = std::str::from_utf8(line)
            .ok()
            .and_then(|line| line.parse().ok())
            .ok_or_else(incomplete)?;
        rules.push(Some(DecidingRule {
            source: source.to_vec(),
            line,
            pattern: pattern.to_vec(),
        }));
    }
    Ok(rules)
}

/// Bounds the argument payload of the `git` the tests compare with on all
/// supported platforms.
#[cfg(test)]
const PATHSPEC_ARGUMENT_BYTES: usize = 96 * 1024;

/// Splits pathspec arguments into lists that fit one command line of the
/// `git` the tests compare with.
#[cfg(test)]
pub(crate) fn pathspec_batches(paths: &[String]) -> Vec<&[String]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut bytes = 0;
    for (position, path) in paths.iter().enumerate() {
        let cost = path.len() + 1;
        if position > start && bytes + cost > PATHSPEC_ARGUMENT_BYTES {
            batches.push(&paths[start..position]);
            start = position;
            bytes = 0;
        }
        bytes += cost;
    }
    if start < paths.len() {
        batches.push(&paths[start..]);
    }
    batches
}

/// The work-tree listings that commands keep ([`GitRepo::keep_listings`]),
/// and the writes into a work tree that the program announced.
static KEPT_LISTINGS: std::sync::Mutex<Listings> = std::sync::Mutex::new(Listings {
    roots: BTreeMap::new(),
    writing: 0,
    writes: 0,
});

struct Listings {
    roots: BTreeMap<PathBuf, KeptRoot>,
    /// How many announced writes are under way; nothing is kept or given
    /// from what is kept meanwhile.
    writing: usize,
    /// How many writes were announced in this process, each counted when
    /// it starts and again when it ends.
    writes: u64,
}

#[derive(Default)]
struct KeptRoot {
    holders: usize,
    /// The listings by scopes, sorted, before the presence check.
    listings: BTreeMap<Vec<String>, std::sync::Arc<Vec<String>>>,
}

impl Listings {
    fn written(&mut self) {
        self.writes += 1;
        for root in self.roots.values_mut() {
            root.listings.clear();
        }
    }
}

/// Keeps work-tree listings of a repository while it lives; see
/// [`GitRepo::keep_listings`].
#[must_use = "listings are kept only while this value lives"]
pub(crate) struct KeptListings {
    root: PathBuf,
}

impl Drop for KeptListings {
    fn drop(&mut self) {
        let mut kept = KEPT_LISTINGS.lock().expect("kept listings");
        if let Some(root) = kept.roots.get_mut(&self.root) {
            root.holders -= 1;
            if root.holders == 0 {
                kept.roots.remove(&self.root);
            }
        }
    }
}

/// A write of the program into a work tree: a file, an ignore rule or the
/// shared index. From its start to its end no work-tree listing is kept or
/// given from what was kept, and what was kept before is dropped, in every
/// repository, so a listing taken afterwards sees what was written.
#[must_use = "the write is announced as ended when this value is dropped"]
pub(crate) struct WorkTreeWrite(());

impl WorkTreeWrite {
    pub(crate) fn start() -> Self {
        let mut kept = KEPT_LISTINGS.lock().expect("kept listings");
        kept.writing += 1;
        kept.written();
        Self(())
    }
}

impl Drop for WorkTreeWrite {
    fn drop(&mut self) {
        let mut kept = KEPT_LISTINGS.lock().expect("kept listings");
        kept.writing -= 1;
        kept.written();
    }
}

/// How many writes into a work tree the program announced so far
/// ([`WorkTreeWrite`]), each counted when it starts and again when it
/// ends. Two equal readings taken outside any write enclose no write of
/// the program.
pub(crate) fn work_tree_writes() -> u64 {
    KEPT_LISTINGS.lock().expect("kept listings").writes
}

/// The paths below `root` that are there, in the order given: a path whose
/// file or a directory on the way to it is missing is left out, and any
/// other failure to look is an error. A long listing is looked at by several
/// threads, each taking its own part.
fn present_paths(root: &Path, paths: &[&str]) -> Result<Vec<String>> {
    fn look(root: &Path, paths: &[&str]) -> Result<Vec<String>> {
        let mut present = Vec::with_capacity(paths.len());
        for path in paths {
            match fs::symlink_metadata(root.join(path)) {
                Ok(_) => present.push((*path).to_owned()),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) => {}
                Err(source) => {
                    return Err(Error::Io {
                        path: root.join(path),
                        source,
                    });
                }
            }
        }
        Ok(present)
    }
    /// Below this many paths one thread is as fast.
    const PER_THREAD: usize = 2048;
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(8)
        .min(paths.len().div_ceil(PER_THREAD));
    if threads <= 1 {
        return look(root, paths);
    }
    let part = paths.len().div_ceil(threads);
    std::thread::scope(|scope| {
        // A part whose thread the system does not start is looked at here.
        let looking = paths
            .chunks(part)
            .map(|chunk| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || look(root, chunk))
                    .map_err(|_| chunk)
            })
            .collect::<Vec<_>>();
        let mut present = Vec::with_capacity(paths.len());
        for thread in looking {
            present.extend(match thread {
                Ok(thread) => thread.join().expect("a path lookup thread panicked")?,
                Err(chunk) => look(root, chunk)?,
            });
        }
        Ok(present)
    })
}

pub(crate) fn is_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::run_unchecked;

    fn fixture() -> (tempfile::TempDir, GitRepo) {
        let directory = tempfile::tempdir().unwrap();
        let repo = GitRepo::at(directory.path().to_path_buf());
        repo.run(["init", "-q", "-b", "main"]).unwrap();
        repo.run(["config", "user.name", "Batch fixture"]).unwrap();
        repo.run(["config", "user.email", "fixture@example.invalid"])
            .unwrap();
        (directory, repo)
    }

    fn commit(repo: &GitRepo) {
        repo.run(["add", "-A"]).unwrap();
        repo.run(["commit", "-qm", "fixture"]).unwrap();
    }

    #[test]
    fn batch_reads_keep_literal_unusual_paths_and_binary_blob_bytes() {
        let (_directory, repo) = fixture();
        let names = [
            "line\nbreak",
            "tab\tfile",
            "literal[?]*",
            "colon:file",
            "back\\slash",
            "empty",
        ];
        for name in names {
            fs::write(
                repo.root.join(name),
                if name == "empty" {
                    &b""[..]
                } else {
                    name.as_bytes()
                },
            )
            .unwrap();
        }
        fs::create_dir(repo.root.join("directory")).unwrap();
        fs::write(repo.root.join("directory/binary"), [0, 255, b'\n', 1]).unwrap();
        commit(&repo);
        let mut paths = names
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>();
        paths.push("directory/binary".to_owned());
        paths.push("literal[?]*".to_owned());
        let ids = repo.blob_ids("HEAD", &paths).unwrap();
        assert_eq!(ids.len(), 7);
        let contents = repo
            .read_blobs(&ids.values().filter_map(Clone::clone).collect::<Vec<_>>())
            .unwrap();
        assert_eq!(
            contents[ids["directory/binary"].as_ref().unwrap()],
            [0, 255, b'\n', 1]
        );
        let text = repo.show_files("HEAD", &paths).unwrap();
        for name in names {
            assert_eq!(text[name], if name == "empty" { "" } else { name });
        }
        assert!(
            repo.show_files("HEAD", &["absent".to_owned()])
                .unwrap_err()
                .to_string()
                .contains("missing")
        );
        assert!(repo.show_files("HEAD", &["directory".to_owned()]).is_err());
        assert!(
            repo.show_files("does-not-exist", &["empty".to_owned()])
                .is_err()
        );
    }

    #[test]
    fn batched_path_reads_are_fresh_after_a_new_commit() {
        let (_directory, repo) = fixture();
        fs::write(repo.root.join("file"), "before").unwrap();
        commit(&repo);
        let old = repo.optional_oid("HEAD").unwrap().unwrap();
        let paths = ["file".to_owned()];
        assert_eq!(repo.show_files("HEAD", &paths).unwrap()["file"], "before");
        fs::write(repo.root.join("file"), "after").unwrap();
        commit(&repo);
        assert_eq!(repo.show_files("HEAD", &paths).unwrap()["file"], "after");
        assert_eq!(repo.show_files(&old, &paths).unwrap()["file"], "before");
    }

    #[cfg(unix)]
    #[test]
    fn regular_file_batch_rejects_a_symlink_blob() {
        let (_directory, repo) = fixture();
        fs::write(repo.root.join("regular"), "content").unwrap();
        std::os::unix::fs::symlink("regular", repo.root.join("link")).unwrap();
        commit(&repo);
        let paths = ["regular".to_owned(), "link".to_owned()];
        assert_eq!(repo.show_files("HEAD", &paths).unwrap()["link"], "regular");
        assert!(repo.show_regular_files("HEAD", &paths).is_err());
    }

    #[test]
    fn missing_non_blob_and_invalid_batch_objects_are_rejected() {
        let (_directory, repo) = fixture();
        fs::write(repo.root.join("file"), "content").unwrap();
        commit(&repo);
        let commit = repo.optional_oid("HEAD").unwrap().unwrap();
        assert!(
            repo.read_blobs(&[commit])
                .unwrap_err()
                .to_string()
                .contains("is a commit, not a blob")
        );
        assert!(
            repo.read_blobs(&["0".repeat(40)])
                .unwrap_err()
                .to_string()
                .contains("missing locally")
        );
        assert!(
            repo.read_blobs(&["HEAD\nHEAD".to_owned()])
                .unwrap_err()
                .to_string()
                .contains("invalid Git blob object ID")
        );
    }

    #[test]
    fn path_batches_preserve_missing_object_checks_from_cat_file() {
        let (_directory, repo) = fixture();
        fs::create_dir(repo.root.join("directory")).unwrap();
        fs::write(
            repo.root.join("directory/file"),
            "unique broken fixture blob",
        )
        .unwrap();
        commit(&repo);
        let paths = ["directory/file".to_owned(), "directory".to_owned()];
        let id = repo.blob_ids("HEAD", &paths).unwrap()["directory/file"]
            .clone()
            .unwrap();
        let objects = repo.git_dir().unwrap().join("objects");
        fs::remove_file(objects.join(&id[..2]).join(&id[2..])).unwrap();
        assert_eq!(
            repo.blob_ids("HEAD", &paths).unwrap()["directory/file"],
            None
        );
        assert_eq!(
            repo.existing_paths("HEAD", &paths).unwrap(),
            BTreeSet::from(["directory".to_owned()])
        );
        assert!(
            repo.show_files("HEAD", &["directory/file".to_owned()])
                .unwrap_err()
                .to_string()
                .contains("missing locally")
        );
    }

    #[test]
    fn batch_read_stream_handles_many_objects_and_large_binary_content() {
        let (_directory, repo) = fixture();
        let large = (0..2 * 1024 * 1024)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        let mut paths = Vec::new();
        for index in 0..1_000 {
            let content = format!("small blob {index}");
            let path = format!("small-{index}");
            fs::write(repo.root.join(&path), content).unwrap();
            paths.push(path);
        }
        fs::write(repo.root.join("large"), &large).unwrap();
        paths.push("large".to_owned());
        commit(&repo);
        let ids = repo.blob_ids("HEAD", &paths).unwrap();
        let mut objects = ids.values().filter_map(Clone::clone).collect::<Vec<_>>();
        let large_id = ids["large"].clone().unwrap();
        objects.push(large_id.clone());
        let mut visited = 0;
        repo.visit_blobs(&objects, |oid, content| {
            visited += 1;
            if oid == large_id {
                assert_eq!(content, large);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(visited, 1_001);
    }

    #[test]
    fn kept_listings_are_given_again_until_a_write_is_announced() {
        // What is kept belongs to the process: no other test may announce
        // a write meanwhile.
        if !twin::alone!() {
            return;
        }
        let (_directory, repo) = fixture();
        fs::write(repo.root.join("tracked"), "tracked").unwrap();
        commit(&repo);
        fs::create_dir(repo.root.join("scope")).unwrap();
        fs::write(repo.root.join("scope/untracked"), "untracked").unwrap();
        fs::write(repo.root.join("removed"), "removed").unwrap();
        let all = Vec::new();
        let scope = vec!["scope".to_owned()];
        let kept = repo.keep_listings();
        assert_eq!(
            repo.visible_paths(&all).unwrap(),
            ["removed", "scope/untracked", "tracked"]
        );
        assert_eq!(repo.visible_paths(&scope).unwrap(), ["scope/untracked"]);
        // Unannounced, a new file is not seen; a file that is gone is.
        fs::write(repo.root.join("scope/added"), "added").unwrap();
        fs::remove_file(repo.root.join("removed")).unwrap();
        assert_eq!(
            repo.visible_paths(&all).unwrap(),
            ["scope/untracked", "tracked"]
        );
        assert_eq!(repo.visible_paths(&scope).unwrap(), ["scope/untracked"]);
        let before = work_tree_writes();
        let write = WorkTreeWrite::start();
        // During a write every listing is new and none is kept.
        assert_eq!(
            repo.visible_paths(&scope).unwrap(),
            ["scope/added", "scope/untracked"]
        );
        fs::write(repo.root.join("scope/during"), "during").unwrap();
        assert_eq!(
            repo.visible_paths(&scope).unwrap(),
            ["scope/added", "scope/during", "scope/untracked"]
        );
        drop(write);
        assert_eq!(work_tree_writes(), before + 2);
        assert_eq!(
            repo.visible_paths(&all).unwrap(),
            ["scope/added", "scope/during", "scope/untracked", "tracked"]
        );
        // After the write, what is listed is kept again.
        assert_eq!(repo.visible_paths(&scope).unwrap().len(), 3);
        fs::write(repo.root.join("scope/later"), "later").unwrap();
        assert_eq!(repo.visible_paths(&scope).unwrap().len(), 3);
        // Forgotten, it is listed anew, without a write counted, and kept.
        let writes = work_tree_writes();
        repo.forget_listings();
        assert_eq!(repo.visible_paths(&scope).unwrap().len(), 4);
        assert_eq!(work_tree_writes(), writes);
        fs::write(repo.root.join("scope/forgotten"), "forgotten").unwrap();
        assert_eq!(repo.visible_paths(&scope).unwrap().len(), 4);
        // Without a holder, nothing is kept.
        drop(kept);
        assert_eq!(repo.visible_paths(&scope).unwrap().len(), 5);
        fs::write(repo.root.join("scope/unkept"), "unkept").unwrap();
        assert_eq!(repo.visible_paths(&scope).unwrap().len(), 6);
    }

    #[test]
    fn a_kept_listing_without_a_file_that_appeared_is_dropped() {
        // As above, alone in its process.
        if !twin::alone!() {
            return;
        }
        let (_directory, repo) = fixture();
        fs::create_dir_all(repo.root.join("scope/inner")).unwrap();
        fs::write(repo.root.join("scope/listed"), "listed").unwrap();
        let all = Vec::new();
        let scopes = vec!["scope".to_owned()];
        let wider = vec!["scope".to_owned(), "scope.record".to_owned()];
        let inner = vec!["scope/inner".to_owned()];
        let found = vec!["scope/appeared".to_owned(), "scope/listed".to_owned()];
        // With nothing kept there is nothing to hold.
        assert!(repo.kept_listing_holds(&scopes, &found).unwrap());
        let _kept = repo.keep_listings();
        assert_eq!(repo.visible_paths(&wider).unwrap(), ["scope/listed"]);
        assert!(repo.visible_paths(&inner).unwrap().is_empty());
        fs::write(repo.root.join("scope/inner/unseen"), "unseen").unwrap();
        // A path that is not on disk leaves the listing of wider scopes as
        // it is; the one of narrower scopes cannot be checked and is gone.
        assert!(repo.kept_listing_holds(&scopes, &found).unwrap());
        assert_eq!(repo.visible_paths(&wider).unwrap(), ["scope/listed"]);
        assert_eq!(repo.visible_paths(&inner).unwrap(), ["scope/inner/unseen"]);
        // A file that appeared after the listing of the wider scopes, and
        // before the first of the scopes themselves.
        fs::write(repo.root.join("scope/appeared"), "appeared").unwrap();
        let now = ["scope/appeared", "scope/inner/unseen", "scope/listed"];
        assert_eq!(repo.visible_paths(&scopes).unwrap(), now);
        let before = work_tree_writes();
        assert!(!repo.kept_listing_holds(&scopes, &found).unwrap());
        assert_eq!(work_tree_writes(), before + 1);
        assert_eq!(repo.visible_paths(&wider).unwrap(), now);
        assert_eq!(repo.visible_paths(&scopes).unwrap(), now);
        assert!(repo.kept_listing_holds(&scopes, &found).unwrap());
        // For the whole work tree, only a listing of the whole is checked.
        fs::write(repo.root.join("scope/late"), "late").unwrap();
        assert_eq!(repo.visible_paths(&scopes).unwrap(), now);
        assert!(repo.kept_listing_holds(&all, &[]).unwrap());
        assert_eq!(repo.visible_paths(&scopes).unwrap().len(), 4);
    }

    /// Runs the test `module::name` once more in a process of its own for
    /// each environment, so that the Git processes of that run inherit it;
    /// the variables cannot be set here, where other tests run in parallel.
    /// True in such a process: the caller then runs its body.
    pub(super) fn rerun_with(module: &str, name: &str, environments: &[&[(&str, &str)]]) -> bool {
        rerun(module, name, environments, false, MARK)
    }

    const MARK: &str = "WORKSPACE_MGR_TEST_RERUN";

    /// The value of a variable that a rerun is to be started without.
    pub(super) const UNSET: &str = "\0unset";

    /// The file that tells a home made by [`rerun_apart_with`] from the
    /// home of whoever runs the tests.
    pub(super) const TEST_HOME: &str = ".workspace-mgr-test-home";

    /// [`rerun_with`] in processes that inherit no `GIT_` variable and
    /// find no configuration of a user, so the outcome
    /// does not depend on who runs the tests. The configuration of the
    /// system stays: only a `GIT_` variable would hide it.
    pub(super) fn rerun_apart_with(
        module: &str,
        name: &str,
        environments: &[&[(&str, &str)]],
    ) -> bool {
        rerun(module, name, environments, true, MARK)
    }

    /// [`rerun_apart_with`] for a test that already runs in such a process
    /// and starts further ones: those are told from it by `mark`.
    pub(super) fn rerun_apart_marked(
        module: &str,
        name: &str,
        environments: &[&[(&str, &str)]],
        mark: &str,
    ) -> bool {
        rerun(module, name, environments, true, mark)
    }

    fn rerun(
        module: &str,
        name: &str,
        environments: &[&[(&str, &str)]],
        apart: bool,
        mark: &str,
    ) -> bool {
        if std::env::var_os(mark).is_some() {
            return true;
        }
        let (_, module) = module.split_once("::").unwrap();
        for environment in environments {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            let test = format!("{module}::{name}");
            // The caller may be a test that runs only on request.
            command.args(["--exact", &test, "--nocapture", "--include-ignored"]);
            let home = tempfile::tempdir().unwrap();
            if apart {
                for (variable, _) in std::env::vars_os() {
                    let inherited = variable.to_string_lossy();
                    if inherited.starts_with("GIT_") {
                        command.env_remove(&variable);
                    }
                }
                command.env("HOME", home.path());
                command.env("XDG_CONFIG_HOME", home.path().join("none"));
                // The zone of the machine may be one the library does not
                // vouch for, and then `git` would make every ref update.
                command.env("TZ", "UTC");
                fs::write(home.path().join(TEST_HOME), "").unwrap();
            }
            command.env(mark, "1").envs(environment.iter().copied());
            for (variable, value) in environment.iter() {
                if *value == UNSET {
                    command.env_remove(variable);
                }
            }
            let output = command.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{environment:?}\n{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        false
    }

    /// Git's output without the lines `GIT_TRACE` adds, which carry the time.
    pub(super) fn untraced(text: &str) -> String {
        text.lines()
            .filter(|line| !line.contains(" trace: "))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The ref and ancestry helpers against the Git commands they stand for.
    mod refs {
        use super::*;

        const ABSENT_OID: &str = "1234567890123456789012345678901234567890";

        struct Fixture {
            _directory: tempfile::TempDir,
            repo: GitRepo,
            linked: GitRepo,
            first: String,
            second: String,
            orphan: String,
            v1: String,
            v2: String,
            blob: String,
        }

        impl Fixture {
            /// The main checkout and a linked one, which share every ref.
            fn checkouts(&self) -> [&GitRepo; 2] {
                [&self.repo, &self.linked]
            }
        }

        fn text(repo: &GitRepo, args: &[&str]) -> String {
            repo.run(args).unwrap().stdout.trim().to_owned()
        }

        fn init(root: &Path) -> GitRepo {
            fs::create_dir_all(root).unwrap();
            let repo = GitRepo::init_with_ref_files(root);
            for (key, value) in [
                ("user.name", "Ref fixture"),
                ("user.email", "fixture@example.invalid"),
                ("commit.gpgsign", "false"),
                ("tag.gpgsign", "false"),
            ] {
                repo.run(["config", key, value]).unwrap();
            }
            repo
        }

        /// Two commits on `main`, an unrelated `orphan` branch, the annotated
        /// tag `v1`, the tag `v2` of that tag, the symbolic ref
        /// `refs/heads/sym` and a linked checkout.
        fn fixture() -> Fixture {
            let directory = tempfile::tempdir().unwrap();
            let repo = init(&directory.path().join("repo"));
            repo.run(["commit", "-q", "--allow-empty", "-m", "first"])
                .unwrap();
            let first = text(&repo, &["rev-parse", "HEAD"]);
            repo.run(["commit", "-q", "--allow-empty", "-m", "second"])
                .unwrap();
            let second = text(&repo, &["rev-parse", "HEAD"]);
            let tree = text(&repo, &["rev-parse", "HEAD^{tree}"]);
            let orphan = text(&repo, &["commit-tree", &tree, "-m", "orphan"]);
            repo.run(["update-ref", "refs/heads/orphan", &orphan])
                .unwrap();
            repo.run(["tag", "-a", "-m", "v1", "v1", &second]).unwrap();
            repo.run(["tag", "-a", "-m", "v2", "v2", "v1"]).unwrap();
            repo.run(["symbolic-ref", "refs/heads/sym", "refs/heads/main"])
                .unwrap();
            let blob = String::from_utf8(
                repo.run_bytes(["hash-object", "-w", "--stdin"], Some(b"blob"))
                    .unwrap()
                    .stdout,
            )
            .unwrap()
            .trim()
            .to_owned();
            let linked = directory.path().join("linked");
            repo.run([
                "worktree",
                "add",
                "-q",
                "--detach",
                &linked.to_string_lossy(),
                "main",
            ])
            .unwrap();
            Fixture {
                v1: text(&repo, &["rev-parse", "refs/tags/v1"]),
                v2: text(&repo, &["rev-parse", "refs/tags/v2"]),
                linked: GitRepo::at(linked),
                repo,
                first,
                second,
                orphan,
                blob,
                _directory: directory,
            }
        }

        fn write_ref(repo: &GitRepo, name: &str, content: &str) {
            let path = repo.root.join(".git").join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        fn garbage_ref(repo: &GitRepo, name: &str) {
            write_ref(repo, name, "not an object id\n");
        }

        fn dangling_symref(repo: &GitRepo) {
            repo.run(["symbolic-ref", "refs/heads/dangling", "refs/heads/nowhere"])
                .unwrap();
        }

        /// What exit codes 0 and 1 of a Git query mean; any other is an error.
        fn answer(repo: &GitRepo, args: &[&str]) -> Option<Option<String>> {
            let output = repo.run_unchecked(args).unwrap();
            match output.code {
                0 => Some(Some(output.stdout.trim().to_owned())),
                1 => Some(None),
                _ => None,
            }
        }

        fn listed(repo: &GitRepo, prefix: &str, peel_tags: bool) -> Vec<RefEntry> {
            let column = |field: &str| {
                let output = repo
                    .run(["for-each-ref", &format!("--format={field}"), prefix])
                    .unwrap()
                    .stdout;
                output.lines().map(str::to_owned).collect::<Vec<_>>()
            };
            let optional = |value: &String| (!value.is_empty()).then(|| value.clone());
            let names = column("%(refname)");
            let oids = column("%(objectname)");
            let targets = column("%(symref)");
            let peeled = column("%(*objectname)");
            assert_eq!(names.len(), oids.len());
            names
                .iter()
                .enumerate()
                .map(|(index, name)| RefEntry {
                    name: name.clone(),
                    oid: oids[index].clone(),
                    symbolic_target: targets.get(index).and_then(optional),
                    peeled: peeled.get(index).filter(|_| peel_tags).and_then(optional),
                })
                .collect()
        }

        #[test]
        fn optional_oid_agrees_with_rev_parse() {
            let fixture = fixture();
            write_ref(&fixture.repo, "refs/heads/missing-object", ABSENT_OID);
            for repo in fixture.checkouts() {
                for (reference, expected) in [
                    ("HEAD", Some(&fixture.second)),
                    ("refs/heads/main", Some(&fixture.second)),
                    ("refs/heads/sym", Some(&fixture.second)),
                    ("refs/heads/orphan", Some(&fixture.orphan)),
                    ("refs/tags/v1", Some(&fixture.v1)),
                    ("refs/tags/v2", Some(&fixture.v2)),
                    ("refs/heads/missing-object", Some(&ABSENT_OID.to_owned())),
                    ("refs/heads/absent", None),
                    ("refs/heads", None),
                ] {
                    let found = repo.optional_oid(reference).unwrap();
                    assert_eq!(found.as_ref(), expected, "{reference}");
                    assert_eq!(
                        Some(found),
                        answer(repo, &["rev-parse", "--verify", "--quiet", reference]),
                        "{reference}"
                    );
                }
            }
            assert_ne!(fixture.v1, fixture.second);
        }

        #[test]
        fn optional_oid_reads_an_unborn_head_as_absent() {
            let directory = tempfile::tempdir().unwrap();
            let repo = init(directory.path());
            assert_eq!(repo.optional_oid("HEAD").unwrap(), None);
            assert_eq!(repo.optional_oid("refs/heads/main").unwrap(), None);
            assert_eq!(
                answer(&repo, &["rev-parse", "--verify", "--quiet", "HEAD"]),
                Some(None)
            );
        }

        #[test]
        fn optional_oid_fails_for_a_ref_git_cannot_use() {
            let fixture = fixture();
            garbage_ref(&fixture.repo, "refs/heads/garbage");
            dangling_symref(&fixture.repo);
            for repo in fixture.checkouts() {
                for (reference, warning) in [
                    ("refs/heads/garbage", "cannot read the Git ref"),
                    ("refs/heads/dangling", "a dangling symbolic ref"),
                ] {
                    // Git itself answers as for a ref that does not exist.
                    let output = repo
                        .run_unchecked(["rev-parse", "--verify", "--quiet", reference])
                        .unwrap();
                    assert_eq!(output.code, 1, "{reference}");
                    let error = repo.optional_oid(reference).unwrap_err().to_string();
                    assert!(error.contains(warning), "{error}");
                    assert!(error.contains(reference), "{error}");
                }
                assert_eq!(repo.optional_oid("refs/heads/absent").unwrap(), None);
            }
        }

        #[test]
        fn optional_oid_refuses_a_short_name_without_asking_git() {
            let fixture = fixture();
            // A checkout that does not exist: any Git process would fail in
            // another way.
            let nowhere = GitRepo::at(fixture.repo.root.join("absent"));
            for reference in ["main", "v1", "heads/main", "HEAD^", "refs", ""] {
                for repo in [&fixture.repo, &nowhere] {
                    let error = repo.optional_oid(reference).unwrap_err().to_string();
                    assert!(
                        error.contains("expected HEAD or a full ref name"),
                        "{error}"
                    );
                }
            }
        }

        /// An absent ref and an unborn `HEAD` are absent, and the two kinds
        /// of ref Git warns about are errors, whatever else is on stderr.
        fn absent_and_unusable_refs(expect_stderr: bool) {
            let fixture = fixture();
            let unborn = init(&fixture._directory.path().join("unborn"));
            for (repo, reference) in [
                (&fixture.repo, "refs/heads/absent"),
                (&fixture.linked, "refs/heads/absent"),
                (&unborn, "HEAD"),
                (&unborn, "refs/heads/main"),
            ] {
                let raw = repo
                    .run_unchecked(["rev-parse", "--verify", "--quiet", reference])
                    .unwrap();
                assert_eq!(raw.code, 1, "{reference}");
                if expect_stderr {
                    assert!(!raw.stderr.trim().is_empty(), "{reference}");
                }
                assert_eq!(repo.optional_oid(reference).unwrap(), None, "{reference}");
            }
            dangling_symref(&fixture.repo);
            garbage_ref(&fixture.repo, "refs/heads/garbage");
            for repo in fixture.checkouts() {
                for reference in ["refs/heads/garbage", "refs/heads/dangling"] {
                    let error = repo.optional_oid(reference).unwrap_err().to_string();
                    assert!(error.contains(reference), "{error}");
                }
            }
        }

        #[test]
        fn optional_oid_reads_an_absent_ref_as_absent_when_git_warns_about_its_config() {
            let fixture = fixture();
            // Deprecated since Git 2.36: every command warns about it.
            fixture
                .repo
                .run(["config", "core.fsyncObjectFiles", "true"])
                .unwrap();
            assert_eq!(
                fixture.repo.optional_oid("refs/heads/absent").unwrap(),
                None
            );
            garbage_ref(&fixture.repo, "refs/heads/garbage");
            dangling_symref(&fixture.repo);
            for reference in ["refs/heads/garbage", "refs/heads/dangling"] {
                let error = fixture.repo.optional_oid(reference).unwrap_err();
                let error = error.to_string();
                assert!(error.contains(reference), "{error}");
                assert!(!error.contains("fsyncObjectFiles"), "{error}");
            }
        }

        #[test]
        fn optional_oid_reads_an_absent_ref_as_absent_when_git_traces() {
            let name = "optional_oid_reads_an_absent_ref_as_absent_when_git_traces";
            if rerun_with(module_path!(), name, &[&[("GIT_TRACE", "1")]]) {
                absent_and_unusable_refs(std::env::var_os("GIT_TRACE").is_some());
            }
        }

        #[test]
        fn absent_and_unusable_refs_are_told_apart() {
            absent_and_unusable_refs(false);
        }

        #[test]
        fn current_branch_agrees_with_symbolic_ref() {
            let fixture = fixture();
            let unborn = init(&fixture._directory.path().join("unborn"));
            unborn
                .run(["symbolic-ref", "HEAD", "refs/heads/not-yet"])
                .unwrap();
            for (repo, expected) in [
                (&fixture.repo, Some("main")),
                (&unborn, Some("not-yet")),
                (&fixture.linked, None),
            ] {
                let found = repo.current_branch().unwrap();
                assert_eq!(found.as_deref(), expected);
                assert_eq!(
                    Some(found),
                    answer(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
                );
            }
            // Git does not take a directory with such a HEAD for a repository.
            let unreadable = init(&fixture._directory.path().join("unreadable"));
            fs::write(unreadable.root.join(".git/HEAD"), "garbage\n").unwrap();
            assert_eq!(
                answer(&unreadable, &["symbolic-ref", "--quiet", "--short", "HEAD"]),
                None
            );
            assert!(unreadable.current_branch().is_err());
        }

        #[test]
        fn symbolic_target_agrees_with_symbolic_ref() {
            let fixture = fixture();
            dangling_symref(&fixture.repo);
            garbage_ref(&fixture.repo, "refs/heads/garbage");
            for repo in fixture.checkouts() {
                for (reference, expected) in [
                    ("refs/heads/sym", Some("refs/heads/main")),
                    ("refs/heads/dangling", Some("refs/heads/nowhere")),
                    ("refs/heads/main", None),
                    ("refs/tags/v1", None),
                    ("refs/heads/absent", None),
                ] {
                    let found = repo.symbolic_target(reference).unwrap();
                    assert_eq!(found.as_deref(), expected, "{reference}");
                    assert_eq!(
                        Some(found),
                        answer(repo, &["symbolic-ref", "--quiet", reference]),
                        "{reference}"
                    );
                }
                assert_eq!(
                    answer(repo, &["symbolic-ref", "--quiet", "refs/heads/garbage"]),
                    None
                );
                let error = repo
                    .symbolic_target("refs/heads/garbage")
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("refs/heads/garbage"), "{error}");
            }
            let main = fixture.repo.symbolic_target("HEAD").unwrap();
            assert_eq!(main.as_deref(), Some("refs/heads/main"));
            assert_eq!(fixture.linked.symbolic_target("HEAD").unwrap(), None);
        }

        #[test]
        fn refs_under_agrees_with_for_each_ref() {
            let fixture = fixture();
            for repo in fixture.checkouts() {
                for peel_tags in [false, true] {
                    for prefix in [
                        "refs/heads/",
                        "refs/heads",
                        "refs/tags",
                        "refs/",
                        "refs/hea",
                    ] {
                        // Before Git 2.44, `%(*objectname)` peels a tag of a
                        // tag one level only.
                        let compared = |mut listed: Vec<RefEntry>| {
                            if peel_tags && !super::super::backend_tests::git_at_least(2, 44) {
                                listed.retain(|entry| entry.name != "refs/tags/v2");
                            }
                            listed
                        };
                        assert_eq!(
                            compared(repo.refs_under(prefix, peel_tags).unwrap()),
                            compared(listed(repo, prefix, peel_tags)),
                            "{prefix}"
                        );
                    }
                }
                assert_eq!(repo.refs_under("refs/hea", true).unwrap(), Vec::new());
                let entry = |name: &str, oid: &String, target: Option<&str>| RefEntry {
                    name: name.to_owned(),
                    oid: oid.clone(),
                    symbolic_target: target.map(str::to_owned),
                    peeled: None,
                };
                assert_eq!(
                    repo.refs_under("refs/heads/", true).unwrap(),
                    [
                        entry("refs/heads/main", &fixture.second, None),
                        entry("refs/heads/orphan", &fixture.orphan, None),
                        entry("refs/heads/sym", &fixture.second, Some("refs/heads/main")),
                    ]
                );
                let tags = repo.refs_under("refs/tags", true).unwrap();
                assert_eq!(tags.len(), 2);
                assert_eq!(
                    (tags[0].name.as_str(), &tags[0].oid),
                    ("refs/tags/v1", &fixture.v1)
                );
                assert_eq!(
                    (tags[1].name.as_str(), &tags[1].oid),
                    ("refs/tags/v2", &fixture.v2)
                );
                assert_eq!(tags[0].peeled.as_ref(), Some(&fixture.second));
                // A tag of a tag is peeled to the commit, as Git 2.44 and
                // later peel it.
                assert_eq!(tags[1].peeled.as_ref(), Some(&fixture.second));
                assert!(
                    repo.refs_under("refs/tags", false)
                        .unwrap()
                        .iter()
                        .all(|tag| tag.peeled.is_none())
                );
            }
        }

        #[test]
        fn refs_under_leaves_out_a_dangling_symref_as_git_does() {
            let fixture = fixture();
            let before = fixture.repo.refs_under("refs/heads/", false).unwrap();
            dangling_symref(&fixture.repo);
            for repo in fixture.checkouts() {
                assert_eq!(repo.refs_under("refs/heads/", false).unwrap(), before);
                assert_eq!(listed(repo, "refs/heads/", false), before);
            }
        }

        #[test]
        fn refs_under_fails_when_git_skips_a_broken_ref() {
            let fixture = fixture();
            let namespace = "refs/workspace-mgr/s3-protection/remote";
            let kept = format!("{namespace}/heads/main");
            fixture
                .repo
                .run(["update-ref", &kept, &fixture.second])
                .unwrap();
            let broken = format!("{namespace}/tags/broken");
            garbage_ref(&fixture.repo, &broken);
            for repo in fixture.checkouts() {
                // Git lists the readable ref and exits 0.
                let output = repo
                    .run_unchecked(["for-each-ref", "--format=%(refname)", namespace])
                    .unwrap();
                assert_eq!((output.code, output.stdout.trim()), (0, kept.as_str()));
                for peel_tags in [false, true] {
                    let error = repo
                        .refs_under(namespace, peel_tags)
                        .unwrap_err()
                        .to_string();
                    assert!(error.contains("ignoring broken ref"), "{error}");
                    assert!(error.contains(&broken), "{error}");
                }
                // Another namespace is not affected.
                assert_eq!(repo.refs_under("refs/heads/", false).unwrap().len(), 3);
            }
        }

        #[test]
        fn refs_under_fails_for_a_ref_to_a_missing_object() {
            let fixture = fixture();
            write_ref(&fixture.repo, "refs/tags/missing-object", ABSENT_OID);
            for repo in fixture.checkouts() {
                assert!(
                    !repo
                        .run_unchecked(["for-each-ref", "--format=%(*objectname)", "refs/tags"])
                        .unwrap()
                        .success()
                );
                let error = repo.refs_under("refs/tags", true).unwrap_err().to_string();
                assert!(error.contains("refs/tags/missing-object"), "{error}");
            }
        }

        #[test]
        fn ancestry_agrees_with_merge_base() {
            let fixture = fixture();
            let (first, second, orphan) = (&fixture.first, &fixture.second, &fixture.orphan);
            for repo in fixture.checkouts() {
                for (one, two, ancestor, base) in [
                    (first, second, Some(true), Some(vec![first.clone()])),
                    (second, first, Some(false), Some(vec![first.clone()])),
                    (second, second, Some(true), Some(vec![second.clone()])),
                    (orphan, second, Some(false), Some(Vec::new())),
                    (second, orphan, Some(false), Some(Vec::new())),
                    (&ABSENT_OID.to_owned(), second, None, None),
                    (second, &ABSENT_OID.to_owned(), None, None),
                    (&fixture.blob, second, None, None),
                    (second, &fixture.blob, None, None),
                    (&"refs/heads/absent".to_owned(), second, None, None),
                ] {
                    let case = format!("{one} {two}");
                    let is_ancestor = repo.is_ancestor(one, two);
                    assert_eq!(is_ancestor.as_ref().ok().copied(), ancestor, "{case}");
                    assert_eq!(
                        is_ancestor.as_ref().ok().copied(),
                        answer(repo, &["merge-base", "--is-ancestor", one, two])
                            .map(|answer| answer.is_some()),
                        "{case}"
                    );
                    let merge_bases = repo.merge_bases(one, two);
                    assert_eq!(merge_bases.as_ref().ok(), base.as_ref(), "{case}");
                    let by_git = answer(repo, &["merge-base", "--all", one, two]);
                    let by_git = by_git.map(|printed| {
                        let mut bases: Vec<String> = printed.map_or_else(Vec::new, |printed| {
                            printed.lines().map(ToOwned::to_owned).collect()
                        });
                        bases.sort();
                        bases
                    });
                    assert_eq!(merge_bases.as_ref().ok(), by_git.as_ref(), "{case}");
                    if ancestor.is_none() {
                        let stderr = repo
                            .run_unchecked(["merge-base", "--is-ancestor", one, two])
                            .unwrap()
                            .stderr;
                        assert!(!is_ancestor.unwrap_err().to_string().is_empty());
                        assert!(!untraced(&stderr).is_empty());
                    }
                }
                assert!(repo.is_ancestor("refs/tags/v2", "refs/heads/sym").unwrap());
            }
        }

        #[test]
        fn is_valid_branch_agrees_with_check_ref_format() {
            let fixture = fixture();
            for (branch, expected) in [
                ("main", true),
                ("task/one", true),
                ("-dash", true),
                ("HEAD", true),
                ("a.b", true),
                ("a{b", true),
                ("@", true),
                ("a..b", false),
                ("a.lock", false),
                ("a.lock/b", false),
                ("a/", false),
                ("a//b", false),
                ("/a", false),
                ("a b", false),
                ("a~b", false),
                ("a^b", false),
                ("a:b", false),
                ("a?b", false),
                ("a*b", false),
                ("a[b", false),
                ("a\\b", false),
                (".a", false),
                ("a/.b", false),
                ("a.", false),
                ("a@{b", false),
                ("", false),
                ("a\u{1}b", false),
                ("a\u{7f}b", false),
            ] {
                let reference = format!("refs/heads/{branch}");
                let raw = answer(&fixture.repo, &["check-ref-format", &reference])
                    .map(|answer| answer.is_some());
                let valid = fixture.repo.is_valid_branch(branch).unwrap();
                assert_eq!(Some(valid), raw, "{branch:?}");
                assert_eq!(valid, expected, "{branch:?}");
                assert_eq!(
                    fixture.repo.validate_branch(branch).is_ok(),
                    valid,
                    "{branch:?}"
                );
            }
        }
    }

    /// Discovery, repository paths and the worktree listing against the Git
    /// commands they stand for.
    mod objects {
        use super::*;

        const ABSENT_OID: &str = "1234567890123456789012345678901234567890";
        const INVALID_UTF8: &[u8] = b"caf\xe9 \xff\xfe\n";

        struct Fixture {
            _directory: tempfile::TempDir,
            repo: GitRepo,
            first: String,
            second: String,
            tree: String,
            tag: String,
            file: String,
            doomed: String,
        }

        /// Files that `git show` prints: path, mode and content.
        const FILES: &[(&str, &str, &[u8])] = &[
            ("a.txt", "100644", b"alpha\n"),
            ("d/f.txt", "100644", b"nested\n"),
            ("d/e/g.txt", "100644", b"deeper\n"),
            ("run.sh", "100755", b"#!/bin/sh\n"),
            ("link", "120000", b"d/f.txt"),
            ("crlf.txt", "100644", b"one\r\ntwo\r\n"),
            ("invalid.bin", "100644", INVALID_UTF8),
            ("with space.txt", "100644", b"space\n"),
            ("star*.txt", "100644", b"star\n"),
            (":colon", "100644", b"colon\n"),
        ];

        fn text(repo: &GitRepo, args: &[&str]) -> String {
            repo.run(args).unwrap().stdout.trim().to_owned()
        }

        fn stage(repo: &GitRepo, mode: &str, path: &str, content: &[u8]) -> String {
            let oid = String::from_utf8(
                repo.run_bytes(["hash-object", "-w", "--stdin"], Some(content))
                    .unwrap()
                    .stdout,
            )
            .unwrap()
            .trim()
            .to_owned();
            entry(repo, mode, path, &oid);
            oid
        }

        fn entry(repo: &GitRepo, mode: &str, path: &str, oid: &str) {
            repo.run([
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("{mode},{oid},{path}"),
            ])
            .unwrap();
        }

        /// A first commit with `FILES`, the gitlink `sub` and `gone.txt`,
        /// whose blob is then removed from the object store; a second commit
        /// adding `later.txt`; the annotated tag `v1` of the first commit.
        fn fixture() -> Fixture {
            let directory = tempfile::tempdir().unwrap();
            let repo = GitRepo::at(directory.path().to_path_buf());
            repo.run(["init", "-q", "-b", "main", "--object-format=sha1"])
                .unwrap();
            for (key, value) in [
                ("user.name", "Object fixture"),
                ("user.email", "fixture@example.invalid"),
                ("commit.gpgsign", "false"),
                ("tag.gpgsign", "false"),
                ("gc.auto", "0"),
            ] {
                repo.run(["config", key, value]).unwrap();
            }
            let mut file = String::new();
            for (path, mode, content) in FILES {
                let oid = stage(&repo, mode, path, content);
                if *path == "a.txt" {
                    file = oid;
                }
            }
            let doomed = stage(&repo, "100644", "gone.txt", b"doomed\n");
            entry(&repo, "160000", "sub", ABSENT_OID);
            repo.run(["commit", "-q", "-m", "first"]).unwrap();
            let first = text(&repo, &["rev-parse", "HEAD"]);
            repo.run(["tag", "-a", "-m", "v1", "v1", &first]).unwrap();
            stage(&repo, "100644", "later.txt", b"later\n");
            repo.run(["commit", "-q", "-m", "second"]).unwrap();
            fs::remove_file(
                repo.root
                    .join(".git/objects")
                    .join(&doomed[..2])
                    .join(&doomed[2..]),
            )
            .unwrap();
            Fixture {
                second: text(&repo, &["rev-parse", "HEAD"]),
                tree: text(&repo, &["rev-parse", "HEAD^{tree}"]),
                tag: text(&repo, &["rev-parse", "refs/tags/v1"]),
                _directory: directory,
                repo,
                first,
                file,
                doomed,
            }
        }

        /// What `tree_entries` ran before: a recursive listing with parent
        /// trees, reduced to the requested paths.
        fn recursive(
            repo: &GitRepo,
            revision: &str,
            paths: &[&str],
        ) -> BTreeMap<String, TreeEntry> {
            let mut args = vec![
                "ls-tree".to_owned(),
                "-r".to_owned(),
                "-t".to_owned(),
                "-z".to_owned(),
                revision.to_owned(),
                "--".to_owned(),
            ];
            args.extend(paths.iter().map(|path| format!(":(literal){path}")));
            let output = repo.run_bytes(args, None).unwrap().stdout;
            output
                .split(|byte| *byte == 0)
                .filter(|record| !record.is_empty())
                .filter_map(|record| {
                    let record = std::str::from_utf8(record).unwrap();
                    let (attributes, path) = record.split_once('\t').unwrap();
                    let fields = attributes.split(' ').collect::<Vec<_>>();
                    paths.contains(&path).then(|| {
                        (
                            path.to_owned(),
                            TreeEntry {
                                mode: fields[0].to_owned(),
                                kind: fields[1].to_owned(),
                                oid: fields[2].to_owned(),
                            },
                        )
                    })
                })
                .collect()
        }

        fn owned(paths: &[&str]) -> Vec<String> {
            paths.iter().map(|path| (*path).to_owned()).collect()
        }

        #[test]
        fn tree_entries_without_recursion_equal_the_recursive_listing() {
            let fixture = fixture();
            let repo = &fixture.repo;
            let paths = [
                "a.txt",
                "d",
                "d/f.txt",
                "d/e",
                "d/e/g.txt",
                "d/",
                "absent",
                "d/f.txt/x",
                "*.txt",
                "star*.txt",
                ":colon",
                "with space.txt",
                "link",
                "sub",
                "gone.txt",
            ];
            for revision in [&fixture.first, &fixture.second, "v1", "HEAD"] {
                for path in paths {
                    assert_eq!(
                        repo.tree_entries(revision, &owned(&[path])).unwrap(),
                        recursive(repo, revision, &[path]),
                        "{revision}:{path}"
                    );
                }
                assert_eq!(
                    repo.tree_entries(revision, &owned(&paths)).unwrap(),
                    recursive(repo, revision, &paths)
                );
            }
            let found = repo.tree_entries("HEAD", &owned(&paths)).unwrap();
            assert_eq!(
                found.keys().map(String::as_str).collect::<Vec<_>>(),
                [
                    ":colon",
                    "a.txt",
                    "d",
                    "d/e",
                    "d/e/g.txt",
                    "d/f.txt",
                    "gone.txt",
                    "link",
                    "star*.txt",
                    "sub",
                    "with space.txt"
                ]
            );
            for pair in [
                ["d", "d/f.txt"],
                ["d/f.txt", "d"],
                ["d", "d/"],
                ["d", "d/absent"],
                ["d", "d/e/g.txt"],
                ["d/e", "d/f.txt"],
                ["d/e/g.txt", "d/e"],
            ] {
                assert_eq!(
                    repo.tree_entries("HEAD", &owned(&pair)).unwrap(),
                    recursive(repo, "HEAD", &pair),
                    "{pair:?}"
                );
            }
            assert_eq!(found["d"].kind, "tree");
            assert_eq!(found["sub"].kind, "commit");
            assert_eq!(found["sub"].mode, "160000");
            assert_eq!(found["link"].mode, "120000");
        }

        #[test]
        fn tree_entry_agrees_with_rev_parse_and_cat_file() {
            let fixture = fixture();
            let repo = &fixture.repo;
            let present = FILES
                .iter()
                .map(|(path, _, _)| *path)
                .chain(["d"])
                .collect::<Vec<_>>();
            for revision in [&fixture.first, "v1", "HEAD"] {
                for path in &present {
                    let object = format!("{revision}:{path}");
                    let oid = repo
                        .run_unchecked(["rev-parse", "--verify", "--quiet", &object])
                        .unwrap();
                    assert!(oid.success(), "{object}");
                    assert_eq!(
                        repo.run_unchecked(["cat-file", "-e", &object])
                            .unwrap()
                            .code,
                        0,
                        "{object}"
                    );
                    assert_eq!(
                        repo.tree_entry(revision, path).unwrap().unwrap().oid,
                        oid.stdout.trim(),
                        "{object}"
                    );
                }
                for path in ["absent", "d/absent", "a.txt/x", "d/"] {
                    let object = format!("{revision}:{path}");
                    assert_eq!(repo.tree_entry(revision, path).unwrap(), None, "{object}");
                    if path != "d/" {
                        assert_ne!(
                            repo.run_unchecked(["cat-file", "-e", &object])
                                .unwrap()
                                .code,
                            0,
                            "{object}"
                        );
                    }
                }
            }
            assert_eq!(repo.tree_entry(&fixture.first, "later.txt").unwrap(), None);
            assert!(
                repo.tree_entry(&fixture.second, "later.txt")
                    .unwrap()
                    .is_some()
            );
        }

        /// `cat-file -e` reads this as exit 1; the entry is in the tree, so
        /// a caller asking whether the path is published must hear yes.
        #[test]
        fn tree_entry_reports_an_entry_whose_object_is_missing() {
            let fixture = fixture();
            let repo = &fixture.repo;
            assert_eq!(
                repo.run_unchecked(["cat-file", "-e", "HEAD:gone.txt"])
                    .unwrap()
                    .code,
                1
            );
            assert_eq!(
                repo.tree_entry("HEAD", "gone.txt").unwrap().unwrap().oid,
                fixture.doomed
            );
        }

        #[test]
        fn tree_entry_fails_for_a_revision_git_cannot_read_as_a_tree() {
            let fixture = fixture();
            let repo = &fixture.repo;
            for revision in ["refs/heads/absent", "absent", ABSENT_OID, &fixture.file] {
                for path in ["a.txt", "absent"] {
                    assert_ne!(
                        repo.run_unchecked(["ls-tree", revision, "--", path])
                            .unwrap()
                            .code,
                        0
                    );
                    assert!(repo.tree_entry(revision, path).is_err(), "{revision}");
                    assert!(repo.file_bytes_at(revision, path).is_err(), "{revision}");
                    assert!(repo.file_text_at(revision, path).is_err(), "{revision}");
                }
            }
        }

        #[test]
        fn has_commit_agrees_with_cat_file() {
            let fixture = fixture();
            let repo = &fixture.repo;
            for oid in [&fixture.first, &fixture.second] {
                assert_eq!(
                    repo.run_unchecked(["cat-file", "-e", &format!("{oid}^{{commit}}")])
                        .unwrap()
                        .code,
                    0
                );
                assert!(repo.has_commit(oid).unwrap());
            }
            for oid in [ABSENT_OID, &fixture.doomed] {
                assert_eq!(repo.run_unchecked(["cat-file", "-e", oid]).unwrap().code, 1);
                assert!(!repo.has_commit(oid).unwrap());
            }
            for (oid, kind) in [
                (&fixture.file, "blob"),
                (&fixture.tree, "tree"),
                (&fixture.tag, "tag"),
            ] {
                assert_eq!(text(repo, &["cat-file", "-t", oid]), kind);
                assert_eq!(
                    repo.has_commit(oid).unwrap_err().to_string(),
                    format!("Git object {oid} is a {kind}, not a commit")
                );
            }
            for garbage in ["", "HEAD", "v1", "1234", "refs/heads/main"] {
                assert!(repo.has_commit(garbage).is_err(), "{garbage:?}");
            }
        }

        #[test]
        fn file_content_agrees_with_git_show() {
            let fixture = fixture();
            let repo = &fixture.repo;
            for revision in [&fixture.first, &fixture.second, "v1", "HEAD"] {
                for (path, _, content) in FILES {
                    let object = format!("{revision}:{path}");
                    let shown = repo.run_bytes(["show", &object], None).unwrap().stdout;
                    assert_eq!(&shown, content, "{object}");
                    assert_eq!(
                        repo.file_bytes_at(revision, path).unwrap().unwrap(),
                        shown,
                        "{object}"
                    );
                    assert_eq!(
                        repo.file_text_at(revision, path).unwrap().unwrap(),
                        repo.run(["show", &object]).unwrap().stdout,
                        "{object}"
                    );
                }
                for path in ["absent", "d/absent", "a.txt/x"] {
                    let object = format!("{revision}:{path}");
                    assert!(!repo.run_unchecked(["show", &object]).unwrap().success());
                    assert_eq!(repo.file_bytes_at(revision, path).unwrap(), None);
                    assert_eq!(repo.file_text_at(revision, path).unwrap(), None);
                }
            }
            assert_eq!(
                repo.file_text_at("HEAD", "invalid.bin").unwrap().unwrap(),
                "caf\u{fffd} \u{fffd}\u{fffd}\n"
            );
        }

        /// `cat-file -e <revision>:<path>` takes no pathspec, so it is the
        /// same in every pathspec mode.
        fn paths_agree_with_cat_file() {
            let fixture = fixture();
            let repo = &fixture.repo;
            let revision = &fixture.first;
            let exists = |path: &str| {
                let output = repo
                    .run_unchecked(["cat-file", "-e", &format!("{revision}:{path}")])
                    .unwrap();
                assert!(matches!(output.code, 0 | 1 | 128), "{path}: {output:?}");
                output.success()
            };
            let paths = [
                "a.txt",
                "d",
                "d/f.txt",
                "d/e/g.txt",
                "link",
                "star*.txt",
                ":colon",
                "A.TXT",
                "D/F.txt",
                "star",
                "absent",
                "d/absent",
            ];
            for path in paths {
                let present = exists(path);
                assert_eq!(
                    present,
                    !path.contains("absent") && !path.contains(['A', 'D', 'F']) && path != "star"
                );
                let entry = repo.tree_entry(revision, path).unwrap();
                assert_eq!(entry.is_some(), present, "{path}");
                let listed = repo
                    .list_tree(revision, &[path.to_owned()], false, false)
                    .unwrap();
                assert_eq!(!listed.is_empty(), present, "{path}");
                if entry.is_none_or(|entry| entry.kind == "blob") {
                    let shown = present.then(|| {
                        repo.run_bytes(["show", &format!("{revision}:{path}")], None)
                            .unwrap()
                            .stdout
                    });
                    assert_eq!(repo.file_bytes_at(revision, path).unwrap(), shown, "{path}");
                }
            }
            let checked = owned(&[&paths[..], &["gone.txt", "sub"]].concat());
            assert_eq!(
                repo.existing_paths(revision, &checked).unwrap(),
                checked
                    .iter()
                    .filter(|path| exists(path))
                    .cloned()
                    .collect::<BTreeSet<_>>()
            );
        }

        #[test]
        fn paths_at_a_revision_agree_with_cat_file() {
            paths_agree_with_cat_file();
        }

        /// Git exports these to the hooks and aliases of
        /// `git --literal-pathspecs` and its siblings.
        #[test]
        fn paths_at_a_revision_agree_with_cat_file_in_every_pathspec_mode() {
            let name = "paths_at_a_revision_agree_with_cat_file_in_every_pathspec_mode";
            let modes = [
                "GIT_LITERAL_PATHSPECS",
                "GIT_ICASE_PATHSPECS",
                "GIT_GLOB_PATHSPECS",
                "GIT_NOGLOB_PATHSPECS",
            ];
            let environments = modes.map(|mode| [(mode, "1")]);
            let environments = environments.each_ref().map(|mode| &mode[..]);
            if rerun_with(module_path!(), name, &environments) {
                assert!(modes.iter().any(|mode| std::env::var_os(mode).is_some()));
                paths_agree_with_cat_file();
            }
        }

        /// `git show` prints a listing for a directory and fails for a
        /// gitlink; neither is the content of a file.
        #[test]
        fn file_content_refuses_a_directory_and_a_gitlink() {
            let fixture = fixture();
            let repo = &fixture.repo;
            for path in ["d", "sub"] {
                assert_eq!(
                    repo.file_bytes_at("HEAD", path).unwrap_err().to_string(),
                    format!("HEAD:{path} is not a file")
                );
                assert!(repo.file_text_at("HEAD", path).is_err());
            }
        }

        #[test]
        fn file_content_fails_when_the_blob_is_not_in_the_object_store() {
            let fixture = fixture();
            let repo = &fixture.repo;
            assert!(
                !repo
                    .run_unchecked(["show", "HEAD:gone.txt"])
                    .unwrap()
                    .success()
            );
            assert!(repo.file_bytes_at("HEAD", "gone.txt").is_err());
            assert!(repo.file_text_at("HEAD", "gone.txt").is_err());
        }

        #[test]
        fn blob_text_agrees_with_cat_file() {
            let fixture = fixture();
            let repo = &fixture.repo;
            for (path, _, _) in FILES {
                let oid = repo.tree_entry("HEAD", path).unwrap().unwrap().oid;
                assert_eq!(
                    repo.blob_text(&oid).unwrap(),
                    repo.run(["cat-file", "blob", &oid]).unwrap().stdout,
                    "{path}"
                );
            }
            for oid in [ABSENT_OID, &fixture.doomed, &fixture.tree, &fixture.first] {
                assert!(
                    !repo
                        .run_unchecked(["cat-file", "blob", oid])
                        .unwrap()
                        .success()
                );
                assert!(repo.blob_text(oid).is_err(), "{oid}");
            }
            assert!(repo.blob_text("HEAD").is_err());
        }
    }

    mod listings {
        use super::*;

        const ABSENT_OID: &str = "1111111111111111111111111111111111111111";

        struct Fixture {
            _directory: tempfile::TempDir,
            repo: GitRepo,
            first: String,
            second: String,
            blob: String,
        }

        fn text(repo: &GitRepo, args: &[&str]) -> String {
            repo.run(args).unwrap().stdout.trim().to_owned()
        }

        fn init(format: &str) -> (tempfile::TempDir, GitRepo) {
            let directory = tempfile::tempdir().unwrap();
            let repo = GitRepo::at(directory.path().to_path_buf());
            repo.run([
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={format}"),
            ])
            .unwrap();
            for (key, value) in [
                ("user.name", "Listing fixture"),
                ("user.email", "fixture@example.invalid"),
                ("commit.gpgsign", "false"),
                ("tag.gpgsign", "false"),
                ("gc.auto", "0"),
            ] {
                repo.run(["config", key, value]).unwrap();
            }
            (directory, repo)
        }

        fn blob(repo: &GitRepo, content: &[u8]) -> String {
            String::from_utf8(
                repo.run_bytes(["hash-object", "-w", "--stdin"], Some(content))
                    .unwrap()
                    .stdout,
            )
            .unwrap()
            .trim()
            .to_owned()
        }

        /// Stages through the index protocol, so no name has to exist in the
        /// file system and a name that is not UTF-8 works on every platform.
        fn stage(repo: &GitRepo, mode: &str, oid: &str, path: &[u8]) {
            let mut input = format!("{mode} {oid}\t").into_bytes();
            input.extend(path);
            input.push(0);
            repo.run_bytes(["update-index", "-z", "--index-info"], Some(&input))
                .unwrap();
        }

        /// A commit with nested directories, the siblings `d` and `d2`, an
        /// executable, a symlink, a gitlink, odd names and a name that is not
        /// UTF-8; then a second commit adding `later.txt`.
        fn fixture() -> Fixture {
            let (directory, repo) = init("sha1");
            let files: [(&[u8], &str, &[u8]); 13] = [
                (b"a.txt", "100644", b"a\n"),
                (b"d/f.txt", "100644", b"nested\n"),
                (b"d/sub/g.txt", "100644", b"deeper, and longer\n"),
                (b"d2/h.txt", "100644", b"sibling\n"),
                (b"run.sh", "100755", b"#!/bin/sh\n"),
                (b"link", "120000", b"d/f.txt"),
                (b"with space.txt", "100644", b"space\n"),
                (b"star*.txt", "100644", b"star\n"),
                (b"starry.txt", "100644", b"starry\n"),
                (b":colon/x.txt", "100644", b"magic\n"),
                (b"colon/y.txt", "100644", b"plain\n"),
                (b"bad\xff.bin", "100644", b"\x00\xff"),
                (b"empty", "100644", b""),
            ];
            let mut first_blob = String::new();
            for (path, mode, content) in files {
                let oid = blob(&repo, content);
                stage(&repo, mode, &oid, path);
                if path == b"a.txt" {
                    first_blob = oid;
                }
            }
            stage(&repo, "160000", ABSENT_OID, b"mod");
            repo.run(["commit", "-q", "-m", "first"]).unwrap();
            let first = text(&repo, &["rev-parse", "HEAD"]);
            let later = blob(&repo, b"later\n");
            stage(&repo, "100644", &later, b"later.txt");
            repo.run(["commit", "-q", "-m", "second"]).unwrap();
            Fixture {
                second: text(&repo, &["rev-parse", "HEAD"]),
                _directory: directory,
                repo,
                first,
                blob: first_blob,
            }
        }

        fn owned(values: &[&str]) -> Vec<String> {
            values.iter().map(|value| (*value).to_owned()).collect()
        }

        /// The records of a raw `ls-tree -z` call with the given options.
        fn raw(
            repo: &GitRepo,
            options: &[&str],
            revision: &str,
            paths: &[&str],
        ) -> Vec<TreeRecord> {
            let mut args = vec!["ls-tree"];
            args.extend(options);
            args.extend(["-z", revision, "--"]);
            args.extend(paths);
            let output = repo.run_bytes(args, None).unwrap().stdout;
            output
                .split(|byte| *byte == 0)
                .filter(|record| !record.is_empty())
                .map(|record| {
                    let tab = record.iter().position(|byte| *byte == b'\t').unwrap();
                    let header = String::from_utf8(record[..tab].to_vec()).unwrap();
                    let fields = header.split_whitespace().collect::<Vec<_>>();
                    TreeRecord {
                        path: record[tab + 1..].to_vec(),
                        mode: fields[0].to_owned(),
                        kind: fields[1].to_owned(),
                        oid: fields[2].to_owned(),
                        size: fields.get(3).and_then(|size| size.parse().ok()),
                    }
                })
                .collect()
        }

        fn names(records: &[TreeRecord]) -> Vec<String> {
            records.iter().map(TreeRecord::path_lossy).collect()
        }

        #[test]
        fn whole_tree_listing_equals_recursive_ls_tree() {
            let fixture = fixture();
            let repo = &fixture.repo;
            for revision in [fixture.first.as_str(), "HEAD", "HEAD^{tree}"] {
                for (with_trees, with_sizes, options) in [
                    (false, false, &["-r"][..]),
                    (true, false, &["-r", "-t"][..]),
                    (false, true, &["-r", "-l"][..]),
                    (true, true, &["-r", "-t", "-l"][..]),
                ] {
                    let listed = repo
                        .list_tree(revision, &[], with_trees, with_sizes)
                        .unwrap();
                    assert_eq!(listed, raw(repo, options, revision, &[]), "{options:?}");
                    assert_eq!(listed, raw(repo, options, revision, &["."]), "{options:?}");
                }
            }
            let plain = repo.list_tree(&fixture.first, &[], false, false).unwrap();
            assert_eq!(plain.len(), 14);
            assert!(plain.iter().all(|record| record.size.is_none()));
            let invalid = plain
                .iter()
                .find(|record| record.path == b"bad\xff.bin")
                .unwrap();
            assert_eq!(invalid.path_utf8(), None);
            assert_eq!(invalid.path_lossy(), "bad\u{fffd}.bin");

            let sized = repo.list_tree(&fixture.first, &[], true, true).unwrap();
            let entry = |path: &str| {
                sized
                    .iter()
                    .find(|record| record.path_utf8() == Some(path))
                    .unwrap()
            };
            assert_eq!((entry("d").kind.as_str(), entry("d").size), ("tree", None));
            assert_eq!(
                (
                    entry("mod").mode.as_str(),
                    entry("mod").kind.as_str(),
                    entry("mod").size
                ),
                ("160000", "commit", None)
            );
            assert_eq!(entry("mod").oid, ABSENT_OID);
            assert_eq!(entry("d/sub/g.txt").size, Some(19));
            assert_eq!(entry("empty").size, Some(0));
            assert_eq!(entry("run.sh").mode, "100755");
            assert_eq!(entry("link").mode, "120000");
            assert_eq!(entry("a.txt").oid, fixture.blob);
        }

        #[test]
        fn prefixes_are_literal_and_match_whole_path_components() {
            let fixture = fixture();
            let repo = &fixture.repo;
            let under =
                |paths: &[&str]| repo.list_tree("HEAD", &owned(paths), false, false).unwrap();

            assert_eq!(under(&["d"]), raw(repo, &["-r"], "HEAD", &["d"]));
            assert_eq!(names(&under(&["d"])), ["d/f.txt", "d/sub/g.txt"]);
            assert_eq!(names(&under(&["d/sub"])), ["d/sub/g.txt"]);
            assert_eq!(names(&under(&["a.txt"])), ["a.txt"]);
            assert_eq!(names(&under(&["later.txt"])), ["later.txt"]);
            assert!(under(&["absent"]).is_empty());
            assert!(under(&["d/f.txt/below"]).is_empty());
            assert!(
                repo.list_tree(&fixture.first, &owned(&["later.txt"]), false, false)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(names(&under(&["with space.txt"])), ["with space.txt"]);

            // `ls-tree` never globs, so a plain pathspec gives the same here.
            assert_eq!(names(&under(&["star*.txt"])), ["star*.txt"]);
            assert_eq!(
                under(&["star*.txt"]),
                raw(repo, &["-r"], "HEAD", &["star*.txt"])
            );
            // It does read a leading colon as pathspec magic, which the
            // literal prefix must not.
            assert_eq!(names(&under(&[":colon"])), [":colon/x.txt"]);
            assert_eq!(
                names(&raw(repo, &["-r"], "HEAD", &[":colon"])),
                ["colon/y.txt"]
            );

            let trees = repo.list_tree("HEAD", &owned(&["d"]), true, true).unwrap();
            assert_eq!(trees, raw(repo, &["-r", "-t", "-l"], "HEAD", &["d"]));
            assert_eq!(names(&trees), ["d", "d/f.txt", "d/sub", "d/sub/g.txt"]);
        }

        #[test]
        fn overlapping_prefixes_list_each_path_once() {
            let fixture = fixture();
            let repo = &fixture.repo;
            let overlapping = repo
                .list_tree("HEAD", &owned(&["d", "d/sub", "d"]), false, false)
                .unwrap();
            assert_eq!(names(&overlapping), ["d/f.txt", "d/sub/g.txt"]);

            // Long absent prefixes beside ones that overlap list each path
            // once.
            let filler = |name: &str| format!("{name}/{}", "x".repeat(60 * 1024));
            let split = vec![
                "d".to_owned(),
                filler("one"),
                filler("two"),
                "d/sub".to_owned(),
                "a.txt".to_owned(),
            ];
            assert_eq!(
                names(&repo.list_tree("HEAD", &split, false, false).unwrap()),
                ["a.txt", "d/f.txt", "d/sub/g.txt"]
            );
        }

        #[test]
        fn listing_fails_for_a_revision_git_cannot_read_as_a_tree() {
            let fixture = fixture();
            let repo = &fixture.repo;
            for revision in [fixture.blob.as_str(), "refs/heads/absent", ABSENT_OID] {
                assert!(
                    repo.run_unchecked(["ls-tree", "-r", "-z", revision, "--"])
                        .unwrap()
                        .code
                        != 0
                );
                assert!(repo.list_tree(revision, &[], false, false).is_err());
                assert!(
                    repo.list_tree(revision, &owned(&["d"]), true, true)
                        .is_err()
                );
            }
        }

        /// As before the helper existed: the callers that ask for sizes skip
        /// a blob without one instead of failing the command.
        #[test]
        fn list_tree_has_no_size_for_a_blob_git_cannot_read() {
            let fixture = fixture();
            let repo = &fixture.repo;
            let doomed = blob(repo, b"doomed\n");
            stage(repo, "100644", &doomed, b"d/doomed.txt");
            repo.run(["commit", "-q", "-m", "doomed"]).unwrap();
            fs::remove_file(
                repo.root
                    .join(".git/objects")
                    .join(&doomed[..2])
                    .join(&doomed[2..]),
            )
            .unwrap();
            let output = repo
                .run(["ls-tree", "-r", "-l", "HEAD", "--", "d/doomed.txt"])
                .unwrap();
            assert_eq!(
                output.stdout.split_whitespace().collect::<Vec<_>>(),
                ["100644", "blob", &doomed, "BAD", "d/doomed.txt"]
            );
            let records = repo.list_tree("HEAD", &owned(&["d"]), false, true).unwrap();
            let sizes = records
                .iter()
                .map(|record| (record.path_lossy(), record.size))
                .collect::<BTreeMap<_, _>>();
            assert_eq!(sizes["d/doomed.txt"], None);
            assert!(sizes.len() > 1);
            assert!(
                sizes
                    .iter()
                    .all(|(path, size)| path == "d/doomed.txt" || size.is_some()),
                "{sizes:?}"
            );
            assert_eq!(records, raw(repo, &["-r", "-l"], "HEAD", &[":(literal)d"]));
        }

        #[test]
        fn peel_agrees_with_rev_parse_and_cat_file() {
            let fixture = fixture();
            let repo = &fixture.repo;
            repo.run(["tag", "-a", "-m", "v1", "v1", &fixture.first])
                .unwrap();
            repo.run(["tag", "-a", "-m", "v2", "v2", "refs/tags/v1"])
                .unwrap();
            let tag = text(repo, &["rev-parse", "refs/tags/v1"]);
            let nested = text(repo, &["rev-parse", "refs/tags/v2"]);
            assert_eq!(text(repo, &["cat-file", "-t", &nested]), "tag");
            let tree = text(repo, &["rev-parse", "HEAD^{tree}"]);
            let revisions = vec![
                fixture.second.clone(),
                tree.clone(),
                fixture.blob.clone(),
                tag.clone(),
                nested.clone(),
                ABSENT_OID.to_owned(),
                "refs/tags/v2".to_owned(),
                "refs/heads/absent".to_owned(),
            ];

            let peeled = repo.peel(&revisions, false).unwrap();
            for (revision, answer) in revisions.iter().zip(&peeled) {
                let expression = format!("{revision}^{{}}");
                let raw = repo
                    .run_unchecked(["rev-parse", "--verify", "--quiet", &expression])
                    .unwrap();
                match answer {
                    Some((oid, kind)) => {
                        assert_eq!(raw.stdout.trim(), oid, "{revision}");
                        assert_eq!(&text(repo, &["cat-file", "-t", oid]), kind, "{revision}");
                    }
                    None => assert_ne!(raw.code, 0, "{revision}"),
                }
            }
            let some = |oid: &str, kind: &str| Some((oid.to_owned(), kind.to_owned()));
            assert_eq!(
                peeled,
                [
                    some(&fixture.second, "commit"),
                    some(&tree, "tree"),
                    some(&fixture.blob, "blob"),
                    some(&fixture.first, "commit"),
                    some(&fixture.first, "commit"),
                    None,
                    some(&fixture.first, "commit"),
                    None,
                ]
            );

            let first_tree = text(repo, &["rev-parse", &format!("{}^{{tree}}", fixture.first)]);
            assert_ne!(first_tree, tree);
            assert_eq!(
                text(repo, &["rev-parse", &format!("{nested}^{{tree}}")]),
                first_tree
            );
            assert_eq!(
                repo.peel(&revisions, true).unwrap(),
                [
                    some(&tree, "tree"),
                    some(&tree, "tree"),
                    None,
                    some(&first_tree, "tree"),
                    some(&first_tree, "tree"),
                    None,
                    some(&first_tree, "tree"),
                    None,
                ]
            );
        }

        #[test]
        fn peel_refuses_input_that_would_break_the_batch_protocol() {
            let fixture = fixture();
            let repo = &fixture.repo;
            assert!(repo.peel(&[], false).unwrap().is_empty());
            for revision in ["HEAD\nHEAD", "HEAD ", "HEAD\tx", ""] {
                assert!(
                    repo.peel(&["HEAD".to_owned(), revision.to_owned()], false)
                        .is_err(),
                    "{revision:?}"
                );
            }
        }

        #[test]
        fn object_sizes_agree_with_batch_check_for_loose_and_packed_objects() {
            let fixture = fixture();
            let repo = &fixture.repo;
            repo.run(["gc", "-q"]).unwrap();
            let loose = blob(repo, &b"loose ".repeat(2000));
            let tree = text(repo, &["rev-parse", "HEAD^{tree}"]);
            assert!(
                !repo
                    .root
                    .join(".git/objects")
                    .join(&fixture.blob[..2])
                    .join(&fixture.blob[2..])
                    .exists()
            );
            let oids = vec![
                loose.clone(),
                fixture.blob.clone(),
                fixture.second.clone(),
                tree,
                loose.clone(),
            ];
            let sizes = repo.object_sizes(&oids).unwrap();
            assert_eq!(sizes.len(), oids.len());
            for (oid, size) in oids.iter().zip(&sizes) {
                let line = String::from_utf8(
                    repo.run_bytes(
                        [
                            "cat-file",
                            "--batch-check=%(objectname) %(objecttype) %(objectsize) %(objectsize:disk)",
                        ],
                        Some(format!("{oid}\n").as_bytes()),
                    )
                    .unwrap()
                    .stdout,
                )
                .unwrap();
                assert_eq!(
                    format!(
                        "{} {} {} {}\n",
                        size.oid, size.kind, size.size, size.disk_size
                    ),
                    line
                );
                assert_eq!(&size.oid, oid);
            }
            assert_eq!((sizes[0].kind.as_str(), sizes[0].size), ("blob", 12000));
            assert!(sizes[0].disk_size < sizes[0].size);
            assert_eq!((sizes[1].kind.as_str(), sizes[1].size), ("blob", 2));
            assert_eq!(sizes[2].kind, "commit");
            assert_eq!(sizes[3].kind, "tree");

            assert!(repo.object_sizes(&[]).unwrap().is_empty());
            let missing = repo
                .object_sizes(&[fixture.blob.clone(), ABSENT_OID.to_owned()])
                .unwrap_err()
                .to_string();
            assert_eq!(
                missing,
                format!("Git object {ABSENT_OID} is missing locally")
            );
            assert!(repo.object_sizes(&["HEAD".to_owned()]).is_err());
        }

        #[test]
        fn unreplaced_object_ignores_replace_refs_in_both_object_formats() {
            for format in ["sha1", "sha256"] {
                let (_directory, repo) = init(format);
                let content = blob(&repo, b"one\n\x00\xff");
                stage(&repo, "100644", &content, b"file");
                repo.run(["commit", "-q", "-m", "one"]).unwrap();
                let one = text(&repo, &["rev-parse", "HEAD"]);
                let other = blob(&repo, b"two\n");
                stage(&repo, "100644", &other, b"file");
                repo.run(["commit", "-q", "-m", "two"]).unwrap();
                let two = text(&repo, &["rev-parse", "HEAD"]);
                let tree = text(&repo, &["rev-parse", "HEAD^{tree}"]);
                repo.run(["replace", &two, &one]).unwrap();
                repo.run(["replace", &other, &content]).unwrap();

                let stored = |kind: &str, oid: &str| {
                    repo.run_bytes(["--no-replace-objects", "cat-file", kind, oid], None)
                        .unwrap()
                        .stdout
                };
                let replaced = |kind: &str, oid: &str| {
                    repo.run_bytes(["cat-file", kind, oid], None)
                        .unwrap()
                        .stdout
                };
                assert_eq!(replaced("commit", &two), stored("commit", &one));
                assert_ne!(replaced("commit", &two), stored("commit", &two));
                assert_eq!(replaced("blob", &other), stored("blob", &content));

                for (kind, oid) in [
                    ("commit", &two),
                    ("commit", &one),
                    ("tree", &tree),
                    ("blob", &other),
                    ("blob", &content),
                ] {
                    let (found, body) = repo.unreplaced_object(oid).unwrap();
                    assert_eq!(found, kind, "{format} {oid}");
                    assert_eq!(body, stored(kind, oid), "{format} {oid}");
                    assert_eq!(
                        format!("{found}\n").into_bytes(),
                        stored("-t", oid),
                        "{format} {oid}"
                    );
                }
                assert_eq!(repo.unreplaced_object(&other).unwrap().1, b"two\n");
                repo.run(["tag", "-a", "-m", "v1", "v1", &one]).unwrap();
                let tag = text(&repo, &["rev-parse", "refs/tags/v1"]);
                assert_eq!(
                    repo.unreplaced_object(&tag).unwrap(),
                    ("tag".to_owned(), stored("tag", &tag))
                );

                let absent = "1".repeat(one.len());
                assert!(
                    repo.run_unchecked(["--no-replace-objects", "cat-file", "-t", &absent])
                        .unwrap()
                        .code
                        != 0
                );
                assert_eq!(
                    repo.unreplaced_object(&absent).unwrap_err().to_string(),
                    format!("Git object {absent} is missing locally")
                );
                assert!(repo.unreplaced_object("HEAD").is_err());
                assert!(repo.unreplaced_object(&one[..12]).is_err());
            }
        }
    }

    mod checkouts {
        use super::*;

        fn init(root: &Path) -> GitRepo {
            fs::create_dir_all(root).unwrap();
            let repo = GitRepo::at(root);
            repo.run(["init", "-q", "-b", "main"]).unwrap();
            for (key, value) in [
                ("user.name", "Checkout fixture"),
                ("user.email", "fixture@example.invalid"),
                ("commit.gpgsign", "false"),
            ] {
                repo.run(["config", key, value]).unwrap();
            }
            repo.run(["commit", "-q", "--allow-empty", "-m", "first"])
                .unwrap();
            repo
        }

        /// A temporary directory under the spelling Git prints for it.
        fn directory() -> (tempfile::TempDir, PathBuf) {
            let directory = tempfile::tempdir().unwrap();
            let real = directory.path().canonicalize().unwrap();
            (directory, real)
        }

        fn raw(root: &Path, args: &[&str]) -> CommandOutput {
            let mut full = vec!["-C".to_owned(), root.to_string_lossy().into_owned()];
            full.extend(args.iter().map(|arg| (*arg).to_owned()));
            run_unchecked("git", full, root).unwrap()
        }

        fn add_worktree(repo: &GitRepo, path: &Path, branch: Option<&str>) {
            let path = path.to_string_lossy().into_owned();
            let mut args = vec!["worktree", "add", "-q"];
            match branch {
                Some(branch) => args.extend(["-b", branch, &path]),
                None => args.extend(["--detach", &path]),
            }
            args.push("main");
            repo.run(args).unwrap();
        }

        /// The listing read field by field, without the helper's parser.
        fn raw_worktrees(repo: &GitRepo) -> Vec<Worktree> {
            let stdout = repo
                .run_bytes(["worktree", "list", "--porcelain", "-z"], None)
                .unwrap()
                .stdout;
            let mut listed = Vec::new();
            for field in stdout.split(|byte| *byte == 0) {
                let field = std::str::from_utf8(field).unwrap();
                if let Some(path) = field.strip_prefix("worktree ") {
                    listed.push(Worktree {
                        path: PathBuf::from(path),
                        branch: None,
                        bare: false,
                    });
                } else if let Some(branch) = field.strip_prefix("branch refs/heads/") {
                    listed.last_mut().unwrap().branch = Some(branch.to_owned());
                } else if field == "bare" {
                    listed.last_mut().unwrap().bare = true;
                }
            }
            listed
        }

        #[test]
        fn discover_tells_no_repository_from_one_that_cannot_be_opened() {
            let (_guard, base) = directory();

            let plain = base.join("plain");
            fs::create_dir(&plain).unwrap();
            let bare = base.join("bare.git");
            GitRepo::at(&base)
                .run(["init", "-q", "--bare", "-b", "main", "bare.git"])
                .unwrap();
            // A `.git` file whose directory is gone is no repository either,
            // in whichever of its two wordings this Git uses.
            let orphaned = base.join("orphaned");
            fs::create_dir(&orphaned).unwrap();
            fs::write(
                orphaned.join(".git"),
                format!("gitdir: {}\n", base.join("gone/.git/worktrees/x").display()),
            )
            .unwrap();
            for absent in [&plain, &bare, &orphaned] {
                assert!(!raw(absent, &["rev-parse", "--show-toplevel"]).success());
                assert_eq!(
                    GitRepo::discover(absent).unwrap_err().to_string(),
                    format!("not inside a Git repository: {}", absent.display())
                );
            }

            let garbage = base.join("garbage");
            fs::create_dir(&garbage).unwrap();
            fs::write(garbage.join(".git"), "garbage\n").unwrap();
            let unsupported = init(&base.join("unsupported"));
            unsupported
                .run(["config", "core.repositoryformatversion", "99"])
                .unwrap();
            for broken in [&garbage, &unsupported.root] {
                let output = raw(broken, &["rev-parse", "--show-toplevel"]);
                assert!(!output.success());
                let error = GitRepo::discover(broken).unwrap_err().to_string();
                assert!(
                    error.contains("cannot open the Git repository at")
                        || error.contains("unsupported Git setup: repository format version 99"),
                    "{error}"
                );
            }
        }

        #[test]
        fn discover_returns_the_top_level_git_prints() {
            let (_guard, base) = directory();
            let repo = init(&base.join("repo"));
            let nested = repo.root.join("a/b");
            fs::create_dir_all(&nested).unwrap();
            let mut inside = vec![repo.root.clone(), nested];
            #[cfg(unix)]
            {
                let link = base.join("link");
                std::os::unix::fs::symlink(&repo.root, &link).unwrap();
                inside.push(link.clone());
                inside.push(link.join("a"));
            }
            for path in inside {
                let found = GitRepo::discover(&path).unwrap().root;
                assert_eq!(found, repo.root, "{}", path.display());
                assert_eq!(
                    found.to_string_lossy(),
                    raw(&path, &["rev-parse", "--show-toplevel"]).stdout.trim()
                );
            }
        }

        #[test]
        fn repository_directories_match_rev_parse_in_main_and_linked_checkouts() {
            let (_guard, base) = directory();
            let repo = init(&base.join("repo"));
            let linked = GitRepo::at(base.join("linked"));
            add_worktree(&repo, &linked.root, None);

            assert_eq!(repo.git_dir().unwrap(), repo.root.join(".git"));
            assert_eq!(repo.common_dir().unwrap(), repo.root.join(".git"));
            assert_eq!(
                linked.git_dir().unwrap(),
                repo.root.join(".git/worktrees/linked")
            );
            assert_eq!(linked.common_dir().unwrap(), repo.root.join(".git"));
            for checkout in [&repo, &linked] {
                for (flag, found) in [
                    ("--git-dir", checkout.git_dir().unwrap()),
                    ("--git-common-dir", checkout.common_dir().unwrap()),
                ] {
                    let printed = raw(&checkout.root, &["rev-parse", flag]);
                    assert_eq!(found, checkout.root.join(printed.stdout.trim()), "{flag}");
                }
            }
        }

        #[test]
        fn worktrees_match_the_porcelain_listing() {
            let (_guard, base) = directory();
            let repo = init(&base.join("repo"));
            let detached = base.join("detached");
            let branched = base.join("on branch (é) 'x'");
            let deleted = base.join("deleted");
            add_worktree(&repo, &detached, None);
            add_worktree(&repo, &branched, Some("topic"));
            add_worktree(&repo, &deleted, Some("gone"));
            fs::remove_dir_all(&deleted).unwrap();

            let listed = repo.worktrees().unwrap();
            assert_eq!(listed, raw_worktrees(&repo));
            assert_eq!(
                listed[0],
                Worktree {
                    path: repo.root.clone(),
                    branch: Some("main".to_owned()),
                    bare: false,
                }
            );
            let mut linked = listed[1..].to_vec();
            linked.sort_by(|left, right| left.path.cmp(&right.path));
            let mut expected = [
                (detached.clone(), None),
                (branched.clone(), Some("topic")),
                (deleted.clone(), Some("gone")),
            ]
            .map(|(path, branch)| Worktree {
                path,
                branch: branch.map(str::to_owned),
                bare: false,
            });
            expected.sort_by(|left, right| left.path.cmp(&right.path));
            assert_eq!(linked, expected);
            assert_eq!(GitRepo::at(&branched).worktrees().unwrap(), listed);

            assert_eq!(repo.branch_worktrees("topic").unwrap(), [branched]);
            assert_eq!(repo.branch_worktrees("gone").unwrap(), [deleted]);
            assert_eq!(
                repo.branch_worktrees("main").unwrap(),
                std::slice::from_ref(&repo.root)
            );
            assert!(repo.branch_worktrees("absent").unwrap().is_empty());
            assert!(repo.branch_worktrees("top").unwrap().is_empty());
            assert!(repo.ensure_branch_not_checked_out("absent").is_ok());
            assert!(repo.ensure_branch_not_checked_out("gone").is_err());

            assert_eq!(
                GitRepo::primary_worktree_of(&repo.root.join(".git")).unwrap(),
                Some(repo.root.clone())
            );
        }

        #[test]
        fn worktrees_of_a_bare_repository_list_it_as_bare() {
            let (_guard, base) = directory();
            GitRepo::at(&base)
                .run(["init", "-q", "--bare", "-b", "main", "bare.git"])
                .unwrap();
            let bare = GitRepo::at(base.join("bare.git"));
            let listed = bare.worktrees().unwrap();
            assert_eq!(listed, raw_worktrees(&bare));
            assert_eq!(
                listed,
                [Worktree {
                    path: bare.root.clone(),
                    branch: None,
                    bare: true,
                }]
            );
        }

        #[test]
        fn worktree_listing_errors_are_not_an_empty_listing() {
            let (_guard, base) = directory();
            assert!(GitRepo::at(&base).worktrees().is_err());
            assert!(GitRepo::at(&base).branch_worktrees("main").is_err());
            assert!(GitRepo::primary_worktree_of(&base).is_err());
        }
    }

    /// The ignore and attribute helpers against the argv each call site
    /// used before it had a helper.
    mod ignores {
        use super::*;

        const FORMATS: [&str; 2] = ["sha1", "sha256"];

        /// A repository whose answers cannot depend on the user's own
        /// configuration: the case rule and the global files are set here.
        struct Stage {
            directory: tempfile::TempDir,
            repo: GitRepo,
        }

        impl Stage {
            fn new(format: &str) -> Self {
                let directory = tempfile::tempdir().unwrap();
                let root = directory.path().join("repo");
                fs::create_dir(&root).unwrap();
                let repo = GitRepo::at(root);
                let object_format = format!("--object-format={format}");
                repo.run(["init", "-q", "-b", "main", &object_format])
                    .unwrap();
                repo.run(["config", "user.name", "Ignore fixture"]).unwrap();
                repo.run(["config", "user.email", "fixture@example.invalid"])
                    .unwrap();
                repo.run(["config", "core.ignoreCase", "false"]).unwrap();
                let stage = Self { directory, repo };
                stage.write_outside("global-ignore", b"*.global\n");
                stage.write_outside("global-attributes", b"");
                stage.configure("core.excludesFile", &stage.outside("global-ignore"));
                stage.configure("core.attributesFile", &stage.outside("global-attributes"));
                stage
            }

            fn outside(&self, name: &str) -> String {
                self.directory
                    .path()
                    .join(name)
                    .to_str()
                    .unwrap()
                    .to_owned()
            }

            fn write_outside(&self, name: &str, bytes: &[u8]) {
                fs::write(self.directory.path().join(name), bytes).unwrap();
            }

            fn configure(&self, key: &str, value: &str) {
                self.repo.run(["config", key, value]).unwrap();
            }

            fn write(&self, path: &str, bytes: &[u8]) {
                let file = self.repo.root.join(path);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, bytes).unwrap();
            }

            /// Three sources below the root, beside the global file.
            fn with_rules(format: &str) -> Self {
                let stage = Self::new(format);
                stage.write(
                    ".gitignore",
                    b"*.log\n!keep.log\nbuild/\ncaf\xe9*\n# a comment\n\ntrail.txt  \n",
                );
                stage.write("sub/.gitignore", b"local.tmp\n!*.log\n");
                stage.write(".git/info/exclude", b"excluded.txt\n");
                stage
            }

            fn rules(&self, paths: &[&[u8]]) -> Vec<Option<DecidingRule>> {
                self.repo.ignore_rules(paths, "cannot ask").unwrap()
            }
        }

        fn rule(source: &[u8], line: usize, pattern: &[u8]) -> Option<DecidingRule> {
            Some(DecidingRule {
                source: source.to_vec(),
                line,
                pattern: pattern.to_vec(),
            })
        }

        fn query(paths: &[&[u8]]) -> Vec<u8> {
            let mut query = Vec::new();
            for path in paths {
                query.extend_from_slice(path);
                query.push(0);
            }
            query
        }

        /// The exit status and the records of a `check-ignore -v -z` that
        /// prints matching paths only.
        fn matching(output: &ByteOutput) -> (i32, Vec<(Vec<u8>, DecidingRule)>) {
            let fields = output.stdout.split(|byte| *byte == 0).collect::<Vec<_>>();
            let (records, tail) = fields.as_chunks::<4>();
            assert_eq!(tail, [b""], "{output:?}");
            let records = records
                .iter()
                .map(|[source, line, pattern, path]| {
                    let line = std::str::from_utf8(line).unwrap().parse().unwrap();
                    (path.to_vec(), rule(source, line, pattern).unwrap())
                })
                .collect();
            (output.code, records)
        }

        /// What the helper's answer says in the same terms.
        fn decided(
            paths: &[&[u8]],
            rules: Vec<Option<DecidingRule>>,
        ) -> (i32, Vec<(Vec<u8>, DecidingRule)>) {
            assert_eq!(paths.len(), rules.len());
            let records = paths
                .iter()
                .zip(rules)
                .filter_map(|(path, rule)| Some((path.to_vec(), rule?)))
                .collect::<Vec<_>>();
            (i32::from(records.is_empty()), records)
        }

        #[test]
        fn ignore_rules_names_the_deciding_rule_of_each_path_in_order() {
            for format in FORMATS {
                let stage = Stage::with_rules(format);
                let global = stage.outside("global-ignore");
                let paths: [&[u8]; 14] = [
                    b"a.log",
                    b"keep.log",
                    b"plain.txt",
                    b"build/",
                    b"build",
                    b"build/inner.txt",
                    b"caf\xe9-au-lait",
                    b"sub/local.tmp",
                    b"sub/a.log",
                    b"excluded.txt",
                    b"deep/x.global",
                    b"trail.txt",
                    b"A.LOG",
                    b"\xff\xfe.txt",
                ];
                let rules = stage.rules(&paths);
                assert_eq!(
                    rules,
                    [
                        rule(b".gitignore", 1, b"*.log"),
                        rule(b".gitignore", 2, b"!keep.log"),
                        None,
                        rule(b".gitignore", 3, b"build/"),
                        None,
                        rule(b".gitignore", 3, b"build/"),
                        rule(b".gitignore", 4, b"caf\xe9*"),
                        rule(b"sub/.gitignore", 1, b"local.tmp"),
                        rule(b"sub/.gitignore", 2, b"!*.log"),
                        rule(b".git/info/exclude", 1, b"excluded.txt"),
                        rule(global.as_bytes(), 1, b"*.global"),
                        rule(b".gitignore", 7, b"trail.txt"),
                        None,
                        None,
                    ],
                    "{format}"
                );
                let negated = rules
                    .iter()
                    .map(|rule| rule.as_ref().map(DecidingRule::negated))
                    .collect::<Vec<_>>();
                assert_eq!(negated[..3], [Some(false), Some(true), None]);
                assert_eq!(negated[8], Some(true));

                stage.configure("core.ignoreCase", "true");
                assert_eq!(stage.rules(&[b"A.LOG"]), [rule(b".gitignore", 1, b"*.log")]);
            }
        }

        #[test]
        fn ignore_rules_keeps_the_order_of_many_paths_and_asks_nothing_for_none() {
            for format in FORMATS {
                let stage = Stage::with_rules(format);
                let names = (0..300)
                    .map(|index| {
                        let extension = ["log", "txt", "global"][index % 3];
                        // Not sorted, so an answer in another order shows.
                        format!("d{}/f{index}.{extension}", 299 - index)
                    })
                    .collect::<Vec<_>>();
                let paths = names.iter().map(String::as_bytes).collect::<Vec<_>>();
                let rules = stage.rules(&paths);
                assert_eq!(rules.len(), 300);
                for (index, rule) in rules.iter().enumerate() {
                    let pattern = rule.as_ref().map(|rule| rule.pattern.as_slice());
                    let expected: Option<&[u8]> =
                        [Some(&b"*.log"[..]), None, Some(b"*.global")][index % 3];
                    assert_eq!(pattern, expected, "{format} {}", names[index]);
                }
            }
            // No repository is needed when nothing is asked.
            let nowhere = GitRepo::at("/nonexistent/workspace-mgr-ignore-rules");
            assert_eq!(nowhere.ignore_rules(&[], "cannot ask").unwrap(), []);
            let error = nowhere
                .ignore_rules(&[b"a", b"b\0c"], "cannot ask")
                .unwrap_err()
                .to_string();
            assert_eq!(error, "cannot ask: a path holds a NUL byte");
        }

        /// The call sites used to ask without `--non-matching`, and one of
        /// them with a private index in `GIT_INDEX_FILE`.
        #[test]
        fn ignore_rules_agrees_with_the_argv_its_callers_used_before() {
            for format in FORMATS {
                let stage = Stage::with_rules(format);
                stage.write("a.log", b"tracked\n");
                stage.write("garbage-index", b"not an index\n");
                let private = stage.outside("private-index");
                stage
                    .repo
                    .run_with_index(Path::new(&private), ["add", "-f", "a.log"], None, true)
                    .unwrap();
                let some: Vec<&[u8]> = vec![
                    b"a.log",
                    b"plain.txt",
                    b"keep.log",
                    b"build/",
                    b"caf\xe9x",
                    b"sub/local.tmp",
                    b"excluded.txt",
                    b"x.global",
                ];
                let none: Vec<&[u8]> = vec![b"plain.txt", b"sub/other.txt", b"build"];
                let garbage = stage.repo.root.join("garbage-index");
                let indexes = [
                    None,
                    Some(garbage.to_str().unwrap()),
                    Some(private.as_str()),
                ];
                for paths in [&some, &none] {
                    let helper = decided(paths, stage.rules(paths));
                    assert_eq!(helper.0 == 1, std::ptr::eq(paths, &none));
                    for index in indexes {
                        let mut environment = BTreeMap::new();
                        if let Some(index) = index {
                            environment.insert("GIT_INDEX_FILE".to_owned(), index.to_owned());
                        }
                        let before = run_bytes(
                            "git",
                            [
                                "-C",
                                stage.repo.root.to_str().unwrap(),
                                "check-ignore",
                                "-v",
                                "-z",
                                "--no-index",
                                "--stdin",
                            ],
                            &stage.repo.root,
                            &environment,
                            Some(&query(paths)),
                            false,
                        )
                        .unwrap();
                        assert_eq!(matching(&before), helper, "{format} {index:?}");
                    }
                }
            }
        }

        #[test]
        fn ignore_rules_reports_a_refused_query_as_an_error() {
            for format in FORMATS {
                let stage = Stage::with_rules(format);
                let failure = "cannot resolve the rules";
                let refused = |paths: &[&[u8]]| {
                    let error = stage
                        .repo
                        .ignore_rules(paths, failure)
                        .expect_err("the query is refused")
                        .to_string();
                    assert!(error.starts_with("cannot resolve the rules: "), "{error}");
                    error
                };
                let outside = refused(&[b"a.log", b"../x"]);
                assert!(outside.contains("is not a plain path"), "{outside}");
                #[cfg(unix)]
                {
                    fs::create_dir(stage.repo.root.join("real")).unwrap();
                    std::os::unix::fs::symlink("real", stage.repo.root.join("link")).unwrap();
                    let beyond = refused(&[b"link/x", b"a.log"]);
                    assert!(beyond.contains("beyond a symbolic link"), "{beyond}");
                    // The link itself is a path like any other.
                    assert_eq!(stage.rules(&[b"link"]), [None]);
                }
            }
        }

        #[test]
        fn a_short_or_reordered_ignore_inventory_is_an_error() {
            let paths: [&[u8]; 2] = [b"a.log", b"b"];
            let parsed = |stdout: &[u8]| {
                parse_deciding_rules(stdout, &paths).map_err(|error| error.to_string())
            };
            assert_eq!(
                parsed(b".gitignore\x001\0*.log\0a.log\0\0\0\0b\0"),
                Ok(vec![rule(b".gitignore", 1, b"*.log"), None])
            );
            let incomplete = Err("Git returned an incomplete ignore inventory".to_owned());
            for stdout in [
                &b""[..],
                b".gitignore\x001\0*.log\0a.log\0",
                b".gitignore\x001\0*.log\0a.log\0\0\0\0b",
                b".gitignore\x001\0*.log\0a.log\0\0\0\0b\0\0",
                b".gitignore\x001\0*.log\0a.log\0\0\0\0b\0\0\0\0c\0",
                b".gitignore\0one\0*.log\0a.log\0\0\0\0b\0",
                b".gitignore\0\0*.log\0a.log\0\0\0\0b\0",
                b".gitignore\0-1\0*.log\0a.log\0\0\0\0b\0",
            ] {
                assert_eq!(parsed(stdout), incomplete, "{stdout:?}");
            }
            let mismatched = Err("Git returned a mismatched ignore path".to_owned());
            assert_eq!(
                parsed(b"\0\0\0b\0.gitignore\x001\0*.log\0a.log\0"),
                mismatched
            );
            assert_eq!(
                parsed(b".gitignore\x001\0*.log\0a.log\0\0\0\0b/\0"),
                mismatched
            );
        }

        /// A directory standing in for the work tree, with rules of its own
        /// beside files of the same relative names in the real checkout.
        fn shadow(stage: &Stage) -> tempfile::TempDir {
            let shadow = tempfile::tempdir().unwrap();
            fs::write(shadow.path().join(".gitignore"), "*.tmp\n!keep.tmp\n").unwrap();
            fs::write(shadow.path().join("relative-ignore"), "*.shadow\n").unwrap();
            stage.write("relative-ignore", b"*.real\n");
            stage.write(".gitignore", b"*.only-real\n");
            stage.write(".git/info/exclude", b"excluded.txt\n");
            shadow
        }

        const SHADOW_PATHS: [&str; 9] = [
            "a.tmp",
            "keep.tmp",
            "plain.txt",
            "x.shadow",
            "x.real",
            "x.global",
            "x.only-real",
            "excluded.txt",
            "sub/deep.tmp",
        ];

        /// The three states of `core.excludesFile` the shadow forms meet.
        fn excludes_settings(stage: &Stage) -> [Option<String>; 3] {
            [
                Some(stage.outside("global-ignore")),
                Some("relative-ignore".to_owned()),
                None,
            ]
        }

        fn set_excludes(stage: &Stage, setting: Option<&str>) {
            match setting {
                Some(value) => stage.configure("core.excludesFile", value),
                None => {
                    stage
                        .repo
                        .run(["config", "--unset", "core.excludesFile"])
                        .unwrap();
                }
            }
        }

        /// Runs a shadow test in a home without an ignore file and in one
        /// whose file matches the names of the fixture, as the file of
        /// whoever runs the tests may; true in those two processes.
        fn in_both_homes(name: &str) -> bool {
            if std::env::var_os(MARK).is_some() {
                return true;
            }
            let greedy = tempfile::tempdir().unwrap();
            let file = greedy.path().join(".config/git/ignore");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "*.txt\n*.only-real\n").unwrap();
            let greedy = [
                ("HOME", greedy.path().to_str().unwrap()),
                ("XDG_CONFIG_HOME", UNSET),
            ];
            rerun_apart_with(module_path!(), name, &[&[], &greedy])
        }

        /// Whether no file of a user can decide a path: the excludes file
        /// is set, or the home is an empty one of [`rerun_apart_with`].
        fn no_user_file(setting: Option<&str>) -> bool {
            setting.is_some()
                || std::env::var_os("HOME")
                    .is_some_and(|home| Path::new(&home).join(TEST_HOME).exists())
        }

        fn pattern_of(rule: &Option<DecidingRule>) -> Option<&[u8]> {
            rule.as_ref().map(|rule| rule.pattern.as_slice())
        }

        #[test]
        fn shadow_ignore_rules_asks_as_the_move_validation_did() {
            if !in_both_homes("shadow_ignore_rules_asks_as_the_move_validation_did") {
                return;
            }
            for format in FORMATS {
                let stage = Stage::new(format);
                let shadow = shadow(&stage);
                let paths = SHADOW_PATHS.map(str::as_bytes);
                let git_dir = stage.repo.git_dir().unwrap().canonicalize().unwrap();
                for setting in excludes_settings(&stage) {
                    set_excludes(&stage, setting.as_deref());
                    let rules = stage
                        .repo
                        .shadow_ignore_rules(shadow.path(), &paths, "cannot ask")
                        .unwrap();
                    let work_tree = shadow.path().to_str().unwrap();
                    let before = run_bytes(
                        "git",
                        [
                            "-C",
                            work_tree,
                            "--git-dir",
                            git_dir.to_str().unwrap(),
                            "--work-tree",
                            work_tree,
                            "check-ignore",
                            "-v",
                            "-z",
                            "--non-matching",
                            "--no-index",
                            "--stdin",
                        ],
                        shadow.path(),
                        &BTreeMap::new(),
                        Some(&query(&paths)),
                        false,
                    )
                    .unwrap();
                    assert_eq!(before.code, 0, "{before:?}");
                    assert_eq!(
                        parse_deciding_rules(&before.stdout, &paths).unwrap(),
                        rules,
                        "{format} {setting:?}"
                    );

                    // The rules of the shadow and of the shared exclude file
                    // decide, and the real checkout's own ignore file does not.
                    assert_eq!(rules[0], rule(b".gitignore", 1, b"*.tmp"));
                    assert_eq!(rules[1], rule(b".gitignore", 2, b"!keep.tmp"));
                    if no_user_file(setting.as_deref()) {
                        assert_eq!(rules[2], None);
                        assert_eq!(rules[6], None);
                    }
                    assert_eq!(pattern_of(&rules[7]), Some(&b"excluded.txt"[..]));
                    assert_eq!(rules[8], rule(b".gitignore", 1, b"*.tmp"));
                    match setting.as_deref() {
                        Some("relative-ignore") => {
                            // Read below the shadow, where Git runs.
                            assert_eq!(rules[3], rule(b"relative-ignore", 1, b"*.shadow"));
                            assert_eq!(rules[4], None);
                            assert_eq!(rules[5], None);
                        }
                        Some(global) => {
                            assert_eq!(rules[3], None);
                            assert_eq!(rules[4], None);
                            assert_eq!(rules[5], rule(global.as_bytes(), 1, b"*.global"));
                        }
                        // The user's own default file may decide anything else.
                        None => {}
                    }
                }
                assert_eq!(
                    stage
                        .repo
                        .shadow_ignore_rules(shadow.path(), &[], "cannot ask")
                        .unwrap(),
                    []
                );
                let error = stage
                    .repo
                    .shadow_ignore_rules(shadow.path(), &[b"../x"], "cannot ask")
                    .unwrap_err()
                    .to_string();
                // A path outside the stand-in is refused as `git` refuses it.
                assert!(
                    error.starts_with("cannot ask: ") && error.contains("../x"),
                    "{error}"
                );
            }
        }

        #[test]
        fn shadow_ignored_asks_as_the_storage_validation_did() {
            if !in_both_homes("shadow_ignored_asks_as_the_storage_validation_did") {
                return;
            }
            for format in FORMATS {
                let stage = Stage::new(format);
                let shadow = shadow(&stage);
                let paths = SHADOW_PATHS.map(str::to_owned);
                let git_dir = stage.repo.git_dir().unwrap().canonicalize().unwrap();
                for setting in excludes_settings(&stage) {
                    set_excludes(&stage, setting.as_deref());
                    for asked in [&paths[..], &paths[1..3]] {
                        let ignored = stage.repo.shadow_ignored(shadow.path(), asked).unwrap();

                        let mut args = vec![
                            "--git-dir".to_owned(),
                            git_dir.to_str().unwrap().to_owned(),
                            "--work-tree".to_owned(),
                            shadow.path().to_str().unwrap().to_owned(),
                        ];
                        let configured = stage
                            .repo
                            .run_unchecked(["config", "--path", "--get", "core.excludesFile"])
                            .unwrap();
                        if configured.success() && !configured.stdout.trim().is_empty() {
                            let absolute = stage.repo.root.join(configured.stdout.trim());
                            args.extend([
                                "-c".to_owned(),
                                format!("core.excludesFile={}", absolute.display()),
                            ]);
                        }
                        args.extend(
                            ["check-ignore", "--no-index", "-z", "--stdin"].map(str::to_owned),
                        );
                        let mut input = asked.join("\0");
                        input.push('\0');
                        let before = run_with(
                            "git",
                            args,
                            shadow.path(),
                            &BTreeMap::new(),
                            Some(&input),
                            false,
                        )
                        .unwrap();
                        let whole = asked.len() == paths.len();
                        let ours = no_user_file(setting.as_deref());
                        if ours || whole {
                            assert_eq!(before.code, i32::from(!whole), "{before:?}");
                        }
                        assert_eq!(ignored.is_empty(), before.code == 1);
                        // The refusal shows the paths joined like this.
                        assert_eq!(
                            ignored.join(", "),
                            before.stdout.trim_end_matches('\0').replace('\0', ", "),
                            "{format} {setting:?}"
                        );
                        if !whole {
                            continue;
                        }
                        let named = |path: &str| ignored.iter().any(|ignored| ignored == path);
                        assert!(named("a.tmp") && named("excluded.txt") && named("sub/deep.tmp"));
                        assert!(!named("keep.tmp"));
                        if ours {
                            assert!(!named("plain.txt") && !named("x.only-real"));
                        }
                        match setting.as_deref() {
                            Some("relative-ignore") => {
                                // Read below the real checkout, unlike the
                                // form above.
                                assert!(named("x.real"));
                                assert!(!named("x.shadow") && !named("x.global"));
                            }
                            Some(_) => {
                                assert!(named("x.global"));
                                assert!(!named("x.shadow") && !named("x.real"));
                            }
                            None => {}
                        }
                    }
                }
                let error = stage
                    .repo
                    .shadow_ignored(shadow.path(), &["../x".to_owned()])
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.starts_with("cannot validate Git ignore rules: ")
                        && error.contains("../x"),
                    "{error}"
                );
            }
        }

        #[test]
        fn ignores_unindexed_leaves_the_index_aside_and_reads_a_failure_as_no() {
            for format in FORMATS {
                let stage = Stage::with_rules(format);
                stage.write("a.log", b"tracked\n");
                stage.repo.run(["add", "-f", "a.log"]).unwrap();
                assert!(stage.repo.ignores_unindexed("a.log").unwrap());
                assert!(stage.repo.ignores_unindexed("other.log").unwrap());
                assert!(stage.repo.ignores_unindexed("build/inner").unwrap());
                assert!(!stage.repo.ignores_unindexed("keep.log").unwrap());
                assert!(!stage.repo.ignores_unindexed("plain.txt").unwrap());

                // A query that cannot be answered reads as no.
                assert!(!stage.repo.ignores_unindexed("../other.log").unwrap());
            }
        }

        #[test]
        fn ignores_untracked_follows_the_index_and_reads_a_failure_as_no() {
            for format in FORMATS {
                let stage = Stage::with_rules(format);
                stage.write("a.log", b"tracked\n");
                stage.repo.run(["add", "-f", "a.log"]).unwrap();
                assert!(stage.repo.ignores_untracked("other.log").unwrap());
                assert!(!stage.repo.ignores_untracked("plain.txt").unwrap());
                assert!(!stage.repo.ignores_untracked("keep.log").unwrap());
                // Tracked, so not reported although a rule matches.
                assert!(!stage.repo.ignores_untracked("a.log").unwrap());

                stage.write(".git/index", b"not an index\n");
                let raw = stage
                    .repo
                    .run_unchecked(["check-ignore", "--quiet", "--", "other.log"])
                    .unwrap();
                assert_eq!(raw.code, 128, "{raw:?}");
                assert!(!stage.repo.ignores_untracked("other.log").unwrap());
            }
        }

        #[test]
        fn filter_attribute_names_each_state_of_the_attribute() {
            for format in FORMATS {
                let stage = Stage::new(format);
                stage.write(
                    ".gitattributes",
                    b"*.wm-lfs filter=lfs\n*.wm-set filter\n*.wm-unset -filter\n*.wm-reset filter=lfs\n*.wm-reset !filter\n",
                );
                stage.write("sub/.gitattributes", b"*.wm-lfs filter=other\n");
                for (path, expected) in [
                    ("payload.wm-lfs", "lfs"),
                    ("sub/payload.wm-lfs", "other"),
                    ("payload.wm-set", "set"),
                    ("payload.wm-unset", "unset"),
                    ("payload.wm-reset", "unspecified"),
                    ("payload.wm-plain", "unspecified"),
                    ("a name\nwith a line.wm-lfs", "lfs"),
                ] {
                    assert_eq!(
                        stage.repo.filter_attribute(path).unwrap(),
                        expected,
                        "{format} {path:?}"
                    );
                }
                let error = stage
                    .repo
                    .filter_attribute("../outside.wm-lfs")
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("is outside repository"), "{error}");
            }
        }
    }

    /// The helpers that read from a remote against the argument lists their
    /// callers passed before, on remotes that are local paths.
    #[cfg(unix)]
    mod network {
        use super::super::twin::alone;
        use super::*;

        const FORMATS: [&str; 2] = ["sha1", "sha256"];
        const REMOTES: [&str; 4] = ["origin", "empty", "missing", "nowhere"];

        /// A reader with three remotes: `origin`, filled by a writer,
        /// `empty`, and `missing`, whose path does not exist. No remote is
        /// called `nowhere`. The reader has fetched nothing.
        struct Stage {
            directory: tempfile::TempDir,
            repo: GitRepo,
            main: String,
        }

        fn init(root: &Path, format: &str, bare: bool) -> GitRepo {
            fs::create_dir(root).unwrap();
            let repo = GitRepo::at(root);
            let object_format = format!("--object-format={format}");
            let mut init = vec!["init", "-q", "-b", "main", &object_format];
            if bare {
                init.push("--bare");
            }
            repo.run(init).unwrap();
            repo.run(["config", "user.name", "Network fixture"])
                .unwrap();
            repo.run(["config", "user.email", "fixture@example.invalid"])
                .unwrap();
            repo
        }

        impl Stage {
            fn new(format: &str) -> Self {
                let directory = tempfile::tempdir().unwrap();
                let at = |name: &str| directory.path().join(name);
                init(&at("origin.git"), format, true);
                init(&at("empty.git"), format, true);
                let writer = init(&at("writer"), format, false);
                let repo = init(&at("repo"), format, false);
                for remote in ["origin", "empty", "missing"] {
                    let path = at(&format!("{remote}.git"));
                    let path = path.to_str().unwrap();
                    repo.run(["remote", "add", remote, path]).unwrap();
                    writer.run(["remote", "add", remote, path]).unwrap();
                }
                fs::write(writer.root.join("file"), "one\n").unwrap();
                writer.run(["add", "-A"]).unwrap();
                writer.run(["commit", "-qm", "one"]).unwrap();
                writer.run(["tag", "v1"]).unwrap();
                writer.run(["tag", "-am", "two", "v2"]).unwrap();
                writer
                    .run([
                        "push",
                        "-q",
                        "origin",
                        "main",
                        "main:refs/heads/x/refs/heads/main",
                        "v1",
                        "v2",
                    ])
                    .unwrap();
                let main = writer.run(["rev-parse", "main"]).unwrap().stdout;
                Self {
                    directory,
                    repo,
                    main: main.trim().to_owned(),
                }
            }

            fn origin(&self) -> GitRepo {
                GitRepo::at(self.directory.path().join("origin.git"))
            }

            fn refs(&self) -> String {
                self.repo.run(["for-each-ref"]).unwrap().stdout
            }

            fn wrote_no_fetch_head(&self) {
                assert!(!self.repo.root.join(".git/FETCH_HEAD").exists());
            }
        }

        /// What a caller can tell apart: the answer, or Git's exit code and
        /// its words.
        fn outcome<T>(result: Result<T>) -> std::result::Result<T, (i32, String)> {
            match result {
                Ok(answer) => Ok(answer),
                Err(Error::Command {
                    command,
                    code,
                    detail,
                }) => {
                    assert_eq!(command, "git");
                    Err((code, detail))
                }
                Err(other) => panic!("{other:?}"),
            }
        }

        fn failed_to_read<T: std::fmt::Debug>(
            remote: &str,
            result: &std::result::Result<T, (i32, String)>,
        ) {
            match (remote, result) {
                ("origin" | "empty", Ok(_)) => {}
                ("missing" | "nowhere", Err((128, detail))) => {
                    assert!(
                        detail.contains("does not appear to be a git repository"),
                        "{detail}"
                    );
                }
                other => panic!("{other:?}"),
            }
        }

        /// The exit code and both outputs, byte for byte.
        fn unchecked<'a>(
            repo: &'a GitRepo,
            args: impl Iterator<Item = &'a str>,
        ) -> (i32, Vec<u8>, String) {
            let root = repo.root.to_str().unwrap();
            let args = ["-C", root].into_iter().chain(args);
            let output = run_bytes("git", args, &repo.root, &BTreeMap::new(), None, false).unwrap();
            (output.code, output.stdout, output.stderr)
        }

        const PATTERNS: [&[&str]; 6] = [
            &["refs/tags/v1"],
            &["refs/heads/absent"],
            // Also the end of `refs/heads/x/refs/heads/main`.
            &["refs/heads/main"],
            &["refs/tags/*"],
            &["refs/heads/main", "refs/tags/*"],
            &[],
        ];

        #[test]
        fn remote_refs_answers_as_the_argument_lists_of_its_callers_did() {
            if !alone!() {
                return;
            }
            for format in FORMATS {
                let stage = Stage::new(format);
                let repo = &stage.repo;
                for remote in REMOTES {
                    for patterns in PATTERNS {
                        let case = format!("{format} {remote} {patterns:?}");
                        let dashed = ["ls-remote", "--refs", "--", remote]
                            .into_iter()
                            .chain(patterns.iter().copied());
                        let plain = ["ls-remote", "--refs", remote]
                            .into_iter()
                            .chain(patterns.iter().copied());
                        let expected =
                            outcome(repo.run(dashed.clone()).map(|output| output.stdout));
                        failed_to_read(remote, &expected);
                        assert_eq!(
                            outcome(repo.remote_refs(remote, patterns)),
                            expected,
                            "{case}"
                        );
                        // Three callers had no `--` before the remote.
                        assert_eq!(
                            outcome(repo.run(plain.clone()).map(|output| output.stdout)),
                            expected,
                            "{case}"
                        );
                        assert_eq!(unchecked(repo, dashed), unchecked(repo, plain), "{case}");
                    }
                }
                let main = &stage.main;
                let v1 = format!("{main}\trefs/tags/v1\n");
                assert_eq!(repo.remote_refs("origin", &["refs/tags/v1"]).unwrap(), v1);
                assert_eq!(
                    repo.remote_refs("origin", &["refs/heads/absent"]).unwrap(),
                    ""
                );
                assert_eq!(
                    repo.remote_refs("origin", &["refs/heads/main"]).unwrap(),
                    format!("{main}\trefs/heads/main\n{main}\trefs/heads/x/refs/heads/main\n")
                );
                let tags = repo.remote_refs("origin", &["refs/tags/*"]).unwrap();
                let tags = GitRepo::ref_rows(&tags, "invalid")
                    .collect::<Result<Vec<_>>>()
                    .unwrap();
                assert_eq!(tags.len(), 2, "{tags:?}");
                assert_eq!(tags[0], (main.as_str(), "refs/tags/v1"));
                assert_eq!(tags[1].1, "refs/tags/v2");
                assert_eq!(repo.remote_refs("empty", &[]).unwrap(), "");
            }
        }

        #[test]
        fn remote_refs_bytes_are_the_bytes_of_the_call_without_a_directory_option() {
            if !alone!() {
                return;
            }
            for format in FORMATS {
                let stage = Stage::new(format);
                let repo = &stage.repo;
                for remote in REMOTES {
                    for patterns in PATTERNS {
                        let old = ["ls-remote", "--refs", "--", remote]
                            .into_iter()
                            .chain(patterns.iter().copied());
                        let expected = outcome(
                            run_bytes("git", old, &repo.root, &BTreeMap::new(), None, true)
                                .map(|output| output.stdout),
                        );
                        failed_to_read(remote, &expected);
                        assert_eq!(
                            outcome(repo.remote_refs_bytes(remote, patterns)),
                            expected,
                            "{format} {remote} {patterns:?}"
                        );
                    }
                }
                assert_eq!(
                    repo.remote_refs_bytes("origin", &["refs/tags/v1"]).unwrap(),
                    format!("{}\trefs/tags/v1\n", stage.main).into_bytes()
                );
            }
        }

        #[test]
        fn ref_rows_splits_at_the_tab_and_checks_nothing_else() {
            let rows = |listing| {
                GitRepo::ref_rows(listing, "invalid listing")
                    .map(|row| row.map_err(|error| error.to_string()))
                    .collect::<Vec<_>>()
            };
            assert_eq!(rows(""), []);
            assert_eq!(
                rows("abc\trefs/heads/main\n\tname\nnot an oid\ta\tb\n"),
                [
                    Ok(("abc", "refs/heads/main")),
                    Ok(("", "name")),
                    Ok(("not an oid", "a\tb"))
                ]
            );
            // A caller refuses the first row it does not accept, so a row
            // before a line without a tab is seen before that line.
            assert_eq!(
                rows("a\tb\nno tab\n\nc\td"),
                [
                    Ok(("a", "b")),
                    Err("invalid listing".to_owned()),
                    Err("invalid listing".to_owned()),
                    Ok(("c", "d"))
                ]
            );
        }

        #[test]
        fn remote_heads_lists_as_ls_remote_heads_does() {
            if !alone!() {
                return;
            }
            for format in FORMATS {
                let stage = Stage::new(format);
                let repo = &stage.repo;
                for remote in REMOTES {
                    let expected = outcome(
                        repo.run(["ls-remote", "--heads", remote])
                            .map(|output| output.stdout),
                    );
                    failed_to_read(remote, &expected);
                    assert_eq!(
                        outcome(repo.remote_heads(remote)),
                        expected,
                        "{format} {remote}"
                    );
                }
                let main = &stage.main;
                assert_eq!(
                    repo.remote_heads("origin").unwrap(),
                    format!("{main}\trefs/heads/main\n{main}\trefs/heads/x/refs/heads/main\n")
                );
                assert_eq!(repo.remote_heads("empty").unwrap(), "");
            }
        }

        fn old_default(repo: &GitRepo, remote: &str) -> Result<Option<String>> {
            let output = repo.run(["ls-remote", "--symref", remote, "HEAD"])?;
            Ok(output.stdout.lines().find_map(|line| {
                line.strip_prefix("ref: refs/heads/")
                    .and_then(|rest| rest.strip_suffix("\tHEAD"))
                    .map(ToOwned::to_owned)
            }))
        }

        #[test]
        fn remote_default_branch_is_the_branch_the_remote_head_names() {
            if !alone!() {
                return;
            }
            for format in FORMATS {
                let stage = Stage::new(format);
                let repo = &stage.repo;
                let agreed = |remote: &str| {
                    let expected = outcome(old_default(repo, remote));
                    failed_to_read(remote, &expected);
                    let found = outcome(repo.remote_default_branch(remote));
                    assert_eq!(found, expected, "{format} {remote}");
                    found
                };
                assert_eq!(agreed("origin"), Ok(Some("main".to_owned())));
                assert_eq!(agreed("empty"), Ok(None));
                assert!(agreed("missing").is_err());
                assert!(agreed("nowhere").is_err());
                let origin = stage.origin();
                origin
                    .run(["symbolic-ref", "HEAD", "refs/heads/x/refs/heads/main"])
                    .unwrap();
                assert_eq!(agreed("origin"), Ok(Some("x/refs/heads/main".to_owned())));
                origin
                    .run(["update-ref", "--no-deref", "HEAD", &stage.main])
                    .unwrap();
                let listing = repo.run(["ls-remote", "--symref", "origin", "HEAD"]);
                assert_eq!(listing.unwrap().stdout, format!("{}\tHEAD\n", stage.main));
                assert_eq!(agreed("origin"), Ok(None));
            }
        }

        #[test]
        fn fetch_objects_brings_the_objects_and_writes_no_ref() {
            if !alone!() {
                return;
            }
            for format in FORMATS {
                let stage = Stage::new(format);
                let repo = &stage.repo;
                let before = stage.refs();
                assert!(!repo.has_commit(&stage.main).unwrap());
                repo.fetch_objects("origin", "refs/heads/main").unwrap();
                assert!(repo.has_commit(&stage.main).unwrap());
                assert_eq!(stage.refs(), before);
                assert_eq!(before, "");
                stage.wrote_no_fetch_head();

                for (remote, reference) in [
                    ("origin", "refs/heads/absent"),
                    ("empty", "refs/heads/main"),
                    ("missing", "refs/heads/main"),
                    ("nowhere", "refs/heads/main"),
                ] {
                    let old = repo.run([
                        "fetch",
                        "--quiet",
                        "--no-tags",
                        "--no-write-fetch-head",
                        "--refmap=",
                        remote,
                        reference,
                    ]);
                    let expected = outcome(old.map(drop));
                    let (code, detail) = expected.clone().unwrap_err();
                    assert_eq!(code, 128, "{format} {remote}: {detail}");
                    assert_eq!(
                        outcome(repo.fetch_objects(remote, reference)),
                        expected,
                        "{format} {remote}"
                    );
                }
                assert_eq!(stage.refs(), before);
                stage.wrote_no_fetch_head();

                // The caller that names a branch goes the same way.
                let stage = Stage::new(format);
                let repo = &stage.repo;
                repo.fetch_branch_objects("origin", "main", &stage.main)
                    .unwrap();
                assert!(repo.has_commit(&stage.main).unwrap());
                assert_eq!(stage.refs(), "");
                stage.wrote_no_fetch_head();
            }
        }

        const MIRROR: [&str; 2] = [
            "+refs/heads/*:refs/mirror/heads/*",
            "+refs/tags/*:refs/mirror/tags/*",
        ];

        fn mirrored(repo: &GitRepo, prefix: &str) -> String {
            let format = format!("--format=%(objectname) %(refname:lstrip={})", {
                prefix.split('/').count()
            });
            let prefix = format!("{prefix}/");
            repo.run(["for-each-ref", &format, &prefix]).unwrap().stdout
        }

        #[test]
        fn fetch_mirror_copies_the_refs_and_deletes_those_the_remote_dropped() {
            if !alone!() {
                return;
            }
            for format in FORMATS {
                let case = format;
                let stage = Stage::new(format);
                let repo = &stage.repo;
                let origin = stage.origin();
                repo.fetch_mirror("origin", &MIRROR).unwrap();
                let copied = mirrored(repo, "refs/mirror");
                assert_eq!(copied, mirrored(&origin, "refs"), "{case}");
                assert_eq!(copied.lines().count(), 4, "{case}: {copied}");
                // Git also updates the tracking refs of the branches, as the
                // fetch refspec of the remote has it.
                assert_eq!(stage.refs().lines().count(), 6, "{case}");
                stage.wrote_no_fetch_head();

                origin.run(["update-ref", "-d", "refs/tags/v2"]).unwrap();
                origin
                    .run(["update-ref", "-d", "refs/heads/x/refs/heads/main"])
                    .unwrap();
                repo.fetch_mirror("origin", &MIRROR).unwrap();
                let copied = mirrored(repo, "refs/mirror");
                assert_eq!(copied, mirrored(&origin, "refs"), "{case}");
                assert_eq!(
                    copied,
                    format!("{0} heads/main\n{0} tags/v1\n", stage.main),
                    "{case}"
                );

                // A pattern that matches nothing on a remote that has refs
                // is no failure.
                let before = stage.refs();
                let notes = ["+refs/notes/*:refs/mirror-notes/*"];
                repo.fetch_mirror("origin", &notes).unwrap();
                assert_eq!(stage.refs(), before, "{case}");
                stage.wrote_no_fetch_head();
            }
        }

        #[test]
        fn fetch_mirror_ends_as_the_argument_list_of_its_callers_did() {
            if !alone!() {
                return;
            }
            for format in FORMATS {
                let stage = Stage::new(format);
                let repo = &stage.repo;
                repo.fetch_mirror("origin", &MIRROR).unwrap();
                let filled = mirrored(repo, "refs/mirror");
                assert_eq!(filled.lines().count(), 4);
                for remote in ["missing", "nowhere"] {
                    let old = repo.run(
                        [
                            "fetch",
                            "--quiet",
                            "--prune",
                            "--no-tags",
                            "--no-write-fetch-head",
                            remote,
                        ]
                        .into_iter()
                        .chain(MIRROR),
                    );
                    let expected = outcome(old.map(drop));
                    failed_to_read(remote, &expected);
                    assert!(expected.is_err());
                    assert_eq!(
                        outcome(repo.fetch_mirror(remote, &MIRROR)),
                        expected,
                        "{format} {remote}"
                    );
                    assert_eq!(mirrored(repo, "refs/mirror"), filled);
                }
                // A remote that answers without a ref leaves no copy.
                repo.fetch_mirror("empty", &MIRROR).unwrap();
                assert_eq!(mirrored(repo, "refs/mirror"), "", "{format}");
                stage.wrote_no_fetch_head();
            }
        }

        /// Makes `origin` a remote that never answers. Each stand-in writes
        /// its process id to the file returned, so that it can be ended.
        fn hang(stage: &Stage) -> PathBuf {
            use std::os::unix::fs::PermissionsExt;
            let pids = stage.directory.path().join("hung-pids");
            let script = stage.directory.path().join("hung-upload-pack");
            fs::write(
                &script,
                format!(
                    "#!/bin/sh\necho $$ >> '{}'\nexec sleep 30\n",
                    pids.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            let script = crate::git::network_faults::quoted(&script);
            stage
                .repo
                .run(["config", "remote.origin.uploadpack", &script])
                .unwrap();
            pids
        }

        fn end(pids: &Path) -> usize {
            let pids = fs::read_to_string(pids).unwrap_or_default();
            for pid in pids.lines() {
                assert!(pid.bytes().all(|byte| byte.is_ascii_digit()), "{pid}");
                let _ = std::process::Command::new("kill").arg(pid).output();
            }
            pids.lines().count()
        }

        #[test]
        fn a_remote_that_never_answers_is_stopped_at_the_bound() {
            if !alone!() {
                return;
            }
            let short = Duration::from_millis(1500);
            let stage = Stage::new("sha1");
            let repo = &stage.repo;
            repo.fetch_mirror("origin", &MIRROR).unwrap();
            let filled = stage.refs();
            let pids = hang(&stage);
            set_network_limits(short, short);
            let listing = repo.remote_refs("origin", &["refs/heads/main"]);
            let fetch = repo.fetch_mirror("origin", &MIRROR);
            let started = end(&pids);
            match listing {
                Err(Error::Stopped { command, bound, .. }) => assert_eq!(
                    (command.as_str(), bound),
                    ("git ls-remote", Bound::Total(short))
                ),
                other => panic!("{other:?}"),
            }
            match fetch {
                Err(Error::Stopped { command, bound, .. }) => assert_eq!(
                    (command.as_str(), bound),
                    ("git fetch", Bound::Quiet(short))
                ),
                other => panic!("{other:?}"),
            }
            // A stand-in that a loaded machine had not started yet never is.
            assert!(started <= 2);
            assert_eq!(stage.refs(), filled);
            stage.wrote_no_fetch_head();
        }
    }

    /// A failed or stopped fetch shows what went wrong without the list of
    /// the refs it did update, and a ref it could not update stays named,
    /// so that a locked local ref is still told apart.
    #[test]
    fn a_failed_fetch_leaves_out_the_refs_it_updated() {
        let lock = "error: cannot lock ref 'refs/remotes/origin/x': Unable to create '/r/.git/refs/remotes/origin/x.lock': File exists.";
        let rejected = " ! [new branch]      x          -> origin/x  (unable to update local ref)";
        let said = [
            "remote: Enumerating objects: 3, done.",
            "From /r/remote",
            " * [new branch]      main       -> origin/main",
            "   1234567..89abcde  next       -> origin/next",
            " + 1234567...89abcde topic      -> origin/topic  (forced update)",
            " - [deleted]         (none)     -> origin/gone",
            " t [tag update]      v1         -> v1",
            " = [up to date]      stable     -> origin/stable",
            lock,
            rejected,
            "error: some local refs could not be updated",
        ]
        .join("\n");
        let left = [
            "remote: Enumerating objects: 3, done.",
            "From /r/remote",
            lock,
            rejected,
            "error: some local refs could not be updated",
        ]
        .join("\n");
        let failed = without_updated_refs(Error::Command {
            command: "git".to_owned(),
            code: 1,
            detail: said.clone(),
        });
        assert!(failed.is_local_ref_lock(), "{failed:?}");
        assert!(
            matches!(&failed, Error::Command { detail, .. } if *detail == left),
            "{failed:?}"
        );
        let stopped = without_updated_refs(Error::Stopped {
            command: "git fetch".to_owned(),
            bound: Bound::Quiet(Duration::from_secs(60)),
            detail: said,
        });
        assert!(
            matches!(&stopped, Error::Stopped { detail, .. } if *detail == left),
            "{stopped:?}"
        );
        let only = " * [new branch]      main       -> origin/main".to_owned();
        let whole = without_updated_refs(Error::Unfinished {
            command: "git fetch".to_owned(),
            status: "exit status: 0".to_owned(),
            detail: only.clone(),
        });
        assert!(
            matches!(&whole, Error::Unfinished { detail, .. } if *detail == only),
            "{whole:?}"
        );
    }

    /// A test build may shorten the limits of the reads from a remote for a
    /// test of the compiled program, never lengthen them.
    #[cfg(feature = "test-storage")]
    #[test]
    fn a_test_build_may_shorten_the_network_limits_only() {
        let ms = Duration::from_millis;
        assert_eq!(
            limits_from_override(None),
            (LISTING_LIMIT, FETCH_QUIET_LIMIT)
        );
        assert_eq!(limits_from_override(Some("1500")), (ms(1500), ms(1500)));
        assert_eq!(limits_from_override(Some(" 250\n")), (ms(250), ms(250)));
        assert_eq!(
            limits_from_override(Some("3600000")),
            (LISTING_LIMIT, FETCH_QUIET_LIMIT)
        );
        assert_eq!(
            limits_from_override(Some("soon")),
            (LISTING_LIMIT, FETCH_QUIET_LIMIT)
        );
    }

    #[cfg(not(feature = "test-storage"))]
    #[test]
    fn production_build_ignores_git_network_limit_override() {
        assert_eq!(
            limits_from_override(Some("1")),
            (Duration::from_secs(60), Duration::from_secs(60))
        );
    }

    /// Worker threads share one `GitRepo` and clone it freely.
    #[test]
    fn a_repository_handle_can_be_shared_between_threads() {
        fn shared<T: Clone + Send + Sync>() {}
        shared::<GitRepo>();
    }

    /// Local Git operations live behind `GitRepo`, so how one is done is
    /// decided in this file alone, and so do the commands that read from a
    /// remote, which all run `git`. This scan fails when production code in
    /// another file names one of those commands again. Pushes are not
    /// scanned.
    mod boundary {
        use std::fs;
        use std::path::Path;

        const QUERIES: &[&str] = &[
            "\"cat-file\"",
            "\"ls-tree\"",
            "\"rev-parse\"",
            "\"symbolic-ref\"",
            "\"merge-base\"",
            "\"for-each-ref\"",
            "\"check-ref-format\"",
            "\"--show-toplevel\"",
            "\"--git-common-dir\"",
            "\"show\"",
            "\"diff-tree\"",
            "\"rev-list\"",
            "\"log\"",
            "\"check-ignore\"",
            "\"check-attr\"",
            "\"commit-tree\"",
            "\"update-ref\"",
            "\"var\"",
            "\"read-tree\"",
            "\"update-index\"",
            "\"write-tree\"",
            "\"diff\"",
            "\"restore\"",
            "\"reset\"",
            "\"ls-files\"",
            "\"hash-object\"",
            "\"checkout-index\"",
            "\"worktree\"",
            // `git status` and `git add` by an option only they take: the
            // words themselves name report fields and storage actions.
            "\"--porcelain=v1\"",
            "\"--untracked-files=all\"",
            "\"--pathspec-from-file=-\"",
        ];

        /// The commands that read from a remote. They all stay on `git`;
        /// here they keep one argument list, one runner and one place where
        /// the decision is written down.
        const NETWORK_READS: &[&str] = &["\"ls-remote\"", "\"fetch\""];

        /// File, query, and the text of the one call that may use it there.
        const ALLOWED: &[(&str, &str, &str)] = &[
            // The name of a storage transfer, not a Git command.
            (
                "native_engine.rs",
                "\"fetch\"",
                "Self::Fetch { pointers } => (\"fetch\", pointers.clone())",
            ),
            // What a report says is done, not Git commands.
            (
                "discard.rs",
                "\"restore\"",
                "action: \"restore\".to_owned()",
            ),
            ("storage.rs", "\"reset\"", "operation: \"reset\".to_owned()"),
        ];

        fn is_test_only(attribute: &str) -> bool {
            attribute.strip_prefix("#[cfg(").is_some_and(|condition| {
                // Read as production code: that can only report too much.
                !condition.contains("not(")
                    && condition
                        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '"')
                        .any(|word| word == "test")
            })
        }

        /// The numbered lines that are not inside an item compiled for tests
        /// only. It relies on rustfmt: an item that opens a block ends at the
        /// closing line with the attribute's indentation, any other item at
        /// the first line that ends a statement.
        fn production_lines(source: &str) -> Vec<(usize, &str)> {
            let mut kept = Vec::new();
            let mut lines = source.lines().enumerate();
            while let Some((index, line)) = lines.next() {
                let text = line.trim_start();
                if !is_test_only(text) {
                    kept.push((index + 1, line));
                    continue;
                }
                let indent = line.len() - text.len();
                let mut opened = false;
                for (_, next) in lines.by_ref() {
                    let body = next.trim_start();
                    if body.starts_with("#[") || body.starts_with("//") {
                        continue;
                    }
                    if opened {
                        if next.len() - body.len() == indent
                            && body.starts_with(['}', ')', ']'])
                            && body.ends_with(['}', ';', ','])
                        {
                            break;
                        }
                    } else if body.ends_with([';', ',', '}']) {
                        break;
                    } else {
                        opened = body.ends_with(['{', '(', '[']);
                    }
                }
            }
            kept
        }

        fn violations(file: &str, source: &str) -> Vec<String> {
            let lines = production_lines(source);
            let mut found = Vec::new();
            for (number, line) in &lines {
                for query in QUERIES.iter().chain(NETWORK_READS) {
                    let allowed = ALLOWED.iter().any(|(allowed, name, call)| {
                        *allowed == file && name == query && line.contains(call)
                    });
                    if line.contains(query) && !allowed {
                        found.push(format!("src/{file}:{number}: {query}"));
                    }
                }
            }
            found
        }

        #[test]
        fn local_queries_and_remote_reads_stay_in_this_file() {
            let directory = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
            let mut found = Vec::new();
            let mut scanned = 0;
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                let file = path.file_name().unwrap().to_str().unwrap().to_owned();
                if !file.ends_with(".rs") || file == "git.rs" || file.ends_with("_tests.rs") {
                    continue;
                }
                scanned += 1;
                found.extend(violations(&file, &fs::read_to_string(&path).unwrap()));
            }
            assert!(scanned > 40, "scanned only {scanned} source files");
            found.sort();
            assert!(
                found.is_empty(),
                "local read-only Git queries or reads from a remote outside src/git.rs; add a typed helper to GitRepo:\n{}",
                found.join("\n")
            );
        }

        /// The runners of a repository that start `git` with the arguments
        /// given.
        const RUNNERS: &[&str] = &[
            "repo.run(",
            "repo.run_unchecked(",
            "repo.stream(",
            "self.run(",
            "self.run_unchecked(",
            "self.stream(",
        ];

        /// The production calls of [`RUNNERS`] that do not push: their file
        /// and runner. `cloud_usage` measures a pack as `git pack-objects`
        /// makes it, which stays with `git` by decision (docs/architecture.md).
        const NOT_PUSHES: &[(&str, &str)] = &[("cloud_usage.rs", "repo.stream(")];

        /// The calls of a runner in production code whose first text is no
        /// `push`, in a file of `src` or `src/git`: the remote is the reason
        /// for every `git` process the program starts, and reads from it
        /// run by [`GitRepo::ask_remote`] alone.
        fn runs_other_than_pushes(file: &str, source: &str) -> Vec<String> {
            let lines = production_lines(source);
            let mut found = Vec::new();
            for (at, (number, line)) in lines.iter().enumerate() {
                for runner in RUNNERS {
                    let Some(start) = line.find(runner) else {
                        continue;
                    };
                    let following = lines[at + 1..].iter().take(6).map(|(_, line)| *line);
                    let call: Vec<&str> =
                        std::iter::once(&line[start..]).chain(following).collect();
                    let first = call.join(" ").split('"').nth(1).map(str::to_owned);
                    let allowed =
                        first.as_deref() == Some("push") || NOT_PUSHES.contains(&(file, *runner));
                    if !allowed {
                        found.push(format!("{file}:{number}: {}", line.trim()));
                    }
                }
            }
            found
        }

        #[test]
        fn git_runs_for_pushes_and_reads_from_a_remote_alone() {
            let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
            let mut found = Vec::new();
            let mut scanned = 0;
            for directory in [
                root.to_path_buf(),
                root.join("git"),
                root.join("git/library"),
            ] {
                for entry in fs::read_dir(&directory).unwrap() {
                    let path = entry.unwrap().path();
                    let file = path.file_name().unwrap().to_str().unwrap().to_owned();
                    if !file.ends_with(".rs") || file.ends_with("_tests.rs") {
                        continue;
                    }
                    scanned += 1;
                    let source = fs::read_to_string(&path).unwrap();
                    found.extend(runs_other_than_pushes(&file, &source));
                }
            }
            assert!(scanned > 60, "scanned only {scanned} source files");
            assert!(
                found.is_empty(),
                "`git` started for other than the remote:\n{}",
                found.join("\n")
            );
            // The scan sees a call that spans lines.
            let local = "fn f() {\n    repo.run([\n        \"status\",\n    ]);\n}\n";
            assert_eq!(runs_other_than_pushes("x.rs", local).len(), 1);
            let push = "fn f() {\n    repo.run([\n        \"push\",\n    ]);\n}\n";
            assert!(runs_other_than_pushes("x.rs", push).is_empty());
        }

        /// What the manifest says about `gix`: its features in order, and
        /// whether the default ones are off. Reads the line of the
        /// repository and the table `cargo package` rewrites it into.
        fn library_features(manifest: &str) -> (Vec<String>, bool) {
            let text = match manifest.split_once("\n[dependencies.gix]\n") {
                Some((_, table)) => table.split("\n[").next().unwrap().to_owned(),
                None => manifest
                    .lines()
                    .find(|line| line.starts_with("gix = "))
                    .expect("Cargo.toml names gix")
                    .to_owned(),
            };
            let list = text.split_once("features = [").expect("gix has features").1;
            let features = list
                .split_once(']')
                .unwrap()
                .0
                .split(',')
                .map(|feature| feature.trim().trim_matches('"').to_owned())
                .filter(|feature| !feature.is_empty())
                .collect();
            (features, text.contains("default-features = false"))
        }

        // Reads from a remote stay on `git` (docs/architecture.md, "Network
        // operations stay with git"). A feature of the library that brings
        // its network client would show here before it shows anywhere else.
        #[test]
        fn the_git_library_is_built_without_its_network_client() {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"));
            let lock = fs::read_to_string(root.join("Cargo.lock")).unwrap();
            assert!(lock.contains("name = \"gix\"\n"), "Cargo.lock names gix");
            for package in [
                "gix-credentials",
                "gix-prompt",
                "gix-negotiate",
                "curl-sys",
                "reqwest",
                "aws-lc-sys",
                "openssl-sys",
            ] {
                assert!(
                    !lock.contains(&format!("name = \"{package}\"\n")),
                    "Cargo.lock holds {package}: a network client of the Git library came in"
                );
            }
            let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
            let (features, plain) = library_features(&manifest);
            // `interrupt` brings the handler that removes lock and temporary
            // files on a termination signal (`signal-hook`), and no client.
            assert_eq!(features, ["sha1", "sha256", "revision", "interrupt"]);
            assert!(plain, "gix is built without its default features");
            // The crates below `gix` that hold its clients are in
            // `Cargo.lock` already, without them; they must not be named
            // directly, where their client features could be switched on.
            for package in ["gix-transport", "gix-protocol", "gix-packetline", "gix-url"] {
                let named = manifest.lines().any(|line| {
                    let line = line.trim_start();
                    line.starts_with(&format!("{package} "))
                        || line.starts_with(&format!("{package}="))
                        || line.contains(&format!("dependencies.{package}]"))
                });
                assert!(!named, "Cargo.toml names {package}");
            }
        }

        #[test]
        fn the_features_of_the_library_are_read_from_both_manifest_forms() {
            let line = "[dependencies]\ngix = { version = \"=1\", default-features = false, features = [\"sha1\", \"x\"] }\ngix-ignore = { version = \"=1\" }\n";
            assert_eq!(
                library_features(line),
                (vec!["sha1".to_owned(), "x".to_owned()], true)
            );
            let table = "[dependencies.clap]\nfeatures = [\"derive\"]\n\n[dependencies.gix]\nversion = \"=1\"\nfeatures = [\n    \"sha1\",\n    \"blocking-network-client\",\n]\n\n[dependencies.gix-ignore]\ndefault-features = false\n";
            assert_eq!(
                library_features(table),
                (
                    vec!["sha1".to_owned(), "blocking-network-client".to_owned()],
                    false
                )
            );
        }

        fn sources(directory: &Path, found: &mut Vec<std::path::PathBuf>) {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    sources(&path, found);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    found.push(path);
                }
            }
        }

        /// The library's types stay in the file of the queries and the one
        /// of the configuration, tests included, so the library can be
        /// replaced there.
        #[test]
        fn the_git_library_is_named_in_its_own_files_only() {
            let directory = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
            let mut files = Vec::new();
            sources(directory, &mut files);
            assert!(
                files.len() > 50,
                "scanned only {} source files",
                files.len()
            );
            let library = directory.join("git/library.rs");
            let parts = directory.join("git/library");
            let facts = directory.join("git/facts.rs");
            assert!(files.contains(&library) && files.contains(&facts));
            let named = concat!("gix", "::");
            let found: Vec<_> = files
                .iter()
                .filter(|path| **path != library && **path != facts)
                .filter(|path| !path.starts_with(&parts))
                .filter(|path| fs::read_to_string(path).unwrap().contains(named))
                .collect();
            assert!(found.is_empty(), "{named} outside {library:?}: {found:?}");
            assert!(fs::read_to_string(&library).unwrap().contains(named));
        }

        /// A repository handle lives for one call on one thread: a kept or
        /// shared one could answer from what it read before a Git process
        /// wrote.
        #[test]
        fn the_git_library_keeps_no_repository() {
            let directory = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src/git"));
            let mut files = vec![directory.join("library.rs")];
            sources(&directory.join("library"), &mut files);
            assert!(files.len() > 3, "{files:?}");
            for library in files {
                let source = fs::read_to_string(&library).unwrap();
                for kept in [
                    concat!("ThreadSafe", "Repository"),
                    concat!("into", "_sync"),
                    concat!("thread", "_local!"),
                ] {
                    assert!(!source.contains(kept), "{kept} in {library:?}");
                }
            }
        }

        #[test]
        fn scan_reports_production_code_and_skips_test_items() {
            let source = [
                "fn production(repo: &GitRepo) {",
                "    repo.run([\"cat-file\", \"-e\", \"HEAD\"]);",
                "    repo.run([",
                "        \"worktree\",",
                "        \"list\",",
                "    ]);",
                "    repo.run([\"worktree\", \"prune\"]);",
                "    repo.run([\"rev-parse\", &format!(\":{}\", entry.path)]);",
                "    #[cfg(test)]",
                "    repo.run([\"ls-tree\", \"HEAD\"]);",
                "    #[cfg(feature = \"test-storage\")]",
                "    repo.run([\"merge-base\", \"a\", \"b\"]);",
                "}",
                "",
                "#[cfg(test)]",
                "fn helper(",
                "    repo: &GitRepo,",
                ") -> bool {",
                "    repo.run([\"symbolic-ref\", \"HEAD\"]);",
                "}",
                "",
                "#[cfg(all(test, unix))]",
                "#[path = \"x_tests.rs\"]",
                "mod x_tests;",
                "",
                "fn later(repo: &GitRepo) {",
                "    repo.run([\"show\", \"HEAD:path\"]);",
                "}",
                "",
                "#[cfg(test)]",
                "mod tests {",
                "    fn head() {",
                "        repo.run([\"rev-parse\", \"HEAD\"]);",
                "    }",
                "}",
                "",
                "#[cfg(not(test))]",
                "fn shipped(repo: &GitRepo) {",
                "    repo.run([\"for-each-ref\"]);",
                "}",
                "",
                "#[cfg(test)]",
                "impl Empty {}",
                "",
                "fn after_an_empty_item(repo: &GitRepo) {",
                "    repo.run([\"rev-parse\", \"--verify\", \"--quiet\", name]);",
                "    repo.run([\"show\", \"-s\", \"--format=%B\", oid]);",
                "    repo.run([\"diff-tree\", \"-r\", old, new]);",
                "    repo.run([\"rev-list\", \"--objects\", tip]);",
                "    repo.run([\"log\", \"--all\"]);",
                "    repo.run([\"diff\", \"--cached\", \"--quiet\"]);",
                "}",
                "",
                "fn network(repo: &GitRepo) {",
                "    repo.run([\"ls-remote\", \"--refs\", remote]);",
                "    repo.run([\"fetch\", \"--quiet\", remote]);",
                "    #[cfg(test)]",
                "    repo.run([\"ls-remote\", remote]);",
                "    repo.run([\"push\", remote]);",
                "    Self::Fetch { pointers } => (\"fetch\", pointers.clone()),",
                "}",
            ]
            .join("\n");
            assert_eq!(
                violations("storage.rs", &source),
                [
                    "src/storage.rs:2: \"cat-file\"",
                    "src/storage.rs:4: \"worktree\"",
                    "src/storage.rs:7: \"worktree\"",
                    "src/storage.rs:8: \"rev-parse\"",
                    "src/storage.rs:12: \"merge-base\"",
                    "src/storage.rs:27: \"show\"",
                    "src/storage.rs:39: \"for-each-ref\"",
                    "src/storage.rs:46: \"rev-parse\"",
                    "src/storage.rs:47: \"show\"",
                    "src/storage.rs:48: \"diff-tree\"",
                    "src/storage.rs:49: \"rev-list\"",
                    "src/storage.rs:50: \"log\"",
                    "src/storage.rs:51: \"diff\"",
                    "src/storage.rs:55: \"ls-remote\"",
                    "src/storage.rs:56: \"fetch\"",
                    "src/storage.rs:60: \"fetch\"",
                ]
            );
            let engine = violations("native_engine.rs", &source);
            assert!(engine.contains(&"src/native_engine.rs:56: \"fetch\"".to_owned()));
            assert!(!engine.contains(&"src/native_engine.rs:60: \"fetch\"".to_owned()));
            let elsewhere = violations("transaction.rs", &source);
            assert!(elsewhere.contains(&"src/transaction.rs:47: \"show\"".to_owned()));
            assert!(elsewhere.contains(&"src/transaction.rs:27: \"show\"".to_owned()));
            assert!(elsewhere.contains(&"src/transaction.rs:8: \"rev-parse\"".to_owned()));
            assert!(
                violations("other.rs", &source)
                    .contains(&"src/other.rs:8: \"rev-parse\"".to_owned())
            );
        }
    }
}
