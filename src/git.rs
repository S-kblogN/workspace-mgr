use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::error::{Error, IoContext, Result};
use crate::process::{
    ByteOutput, CommandOutput, run_bytes, run_unchecked, run_with, run_within, stream,
};

#[cfg(test)]
mod backend_tests;
mod facts;
mod library;
#[cfg(all(test, unix))]
mod network_faults;
#[cfg(all(test, unix))]
mod network_tests;

#[derive(Debug, Clone)]
pub struct GitRepo {
    pub root: PathBuf,
    // Keeps construction inside this module, where the backend lives.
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

/// One checkout from Git's worktree listing. `branch` is the name below
/// `refs/heads/`, and is absent for a detached or bare entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub bare: bool,
}

const WORKTREES_NOT_UTF8: &str = "Git worktree paths are not UTF-8";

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

/// Which changed paths a comparison keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Changed<'a> {
    All,
    /// Paths Git's pathspec `*<suffix>` selects, for each suffix.
    Ending(&'a [&'a str]),
    /// Paths Git's pathspec `:(glob)**/<name>` selects.
    Named(&'a str),
}

impl Changed<'_> {
    fn pathspecs(self) -> Vec<String> {
        match self {
            Self::All => Vec::new(),
            Self::Ending(suffixes) => suffixes.iter().map(|suffix| format!("*{suffix}")).collect(),
            Self::Named(name) => vec![format!(":(glob)**/{name}")],
        }
    }
}

/// A revision given to [`GitRepo::new_objects`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Start<'a> {
    Commit(&'a str),
    Tree(&'a str),
    /// The root tree of a commit.
    TreeOf(&'a str),
}

impl Start<'_> {
    fn revision(self) -> String {
        match self {
            Self::Commit(oid) | Self::Tree(oid) => oid.to_owned(),
            Self::TreeOf(commit) => format!("{commit}^{{tree}}"),
        }
    }
}

/// One line of an object listing. A commit has no name; a root tree has
/// the empty one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListedObject {
    pub oid: String,
    pub name: Option<String>,
}

/// The rule that decides a path, as `git check-ignore -v` names it.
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

/// Whether Git's refusal to find a top level says there is no repository
/// here, as opposed to one it cannot open.
///
/// Git runs with LC_MESSAGES=C, so these texts do not depend on the user's
/// language. A `.git` file whose directory is gone or is not a repository is
/// "not a git repository" in Git 2.54 and "gitfile does not point to a valid
/// repository" in Git 2.56: the same condition, reworded.
fn says_no_repository(stderr: &str) -> bool {
    [
        "not a git repository",
        "must be run in a work tree",
        "gitfile does not point to a valid repository",
    ]
    .iter()
    .any(|marker| stderr.contains(marker))
}

/// The queries that have a body in the Git library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Helper {
    NameValidation,
    ObjectTypes,
    Blobs,
    UnreplacedObject,
    OptionalOid,
    SymbolicTarget,
    CurrentBranch,
    TreeEntries,
    FileIds,
    ListTree,
    Peel,
    IsAncestor,
    MergeBase,
    Directories,
    Discover,
    ConfigRead,
    ObjectId,
    ObjectWrite,
    RefUpdate,
    RemoteUrls,
    ChangedPaths,
    TreeChanges,
    NewObjects,
    HistoryChanges,
    IgnoreRules,
    #[cfg(test)]
    Probe,
}

/// The queries the library answers by default. One that is not listed has a
/// library body that only the tests run.
const MOVED: &[Helper] = &[
    Helper::NameValidation,
    Helper::ObjectTypes,
    Helper::Blobs,
    Helper::UnreplacedObject,
    Helper::OptionalOid,
    Helper::SymbolicTarget,
    Helper::CurrentBranch,
    Helper::TreeEntries,
    Helper::FileIds,
    Helper::ListTree,
    Helper::Peel,
    Helper::IsAncestor,
    Helper::MergeBase,
    Helper::Directories,
    Helper::Discover,
    Helper::ConfigRead,
    Helper::ObjectId,
    Helper::ObjectWrite,
    Helper::RemoteUrls,
    Helper::RefUpdate,
    Helper::TreeChanges,
    Helper::ChangedPaths,
    Helper::HistoryChanges,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    /// Every query runs `git`.
    Subprocess,
    Default,
    /// Every query that has a library body asks the library first.
    #[cfg(any(test, feature = "test-storage"))]
    Library,
}

/// Lets a user whom a difference between the library and `git` stops keep
/// working: `git` sends every query to the `git` executable.
const BACKEND_VARIABLE: &str = "WORKSPACE_MGR_GIT_BACKEND";

impl Choice {
    fn parse(value: Option<&std::ffi::OsStr>) -> std::result::Result<Self, String> {
        match value.map(std::ffi::OsStr::to_str) {
            None | Some(Some("" | "auto")) => Ok(Self::Default),
            Some(Some("git")) => Ok(Self::Subprocess),
            #[cfg(any(test, feature = "test-storage"))]
            Some(Some("library")) => Ok(Self::Library),
            Some(_) => Err(format!(
                "{BACKEND_VARIABLE} must be `git` or `auto`, found {:?}",
                value.unwrap_or_default()
            )),
        }
    }

    fn current() -> Result<Self> {
        #[cfg(test)]
        if let Some(forced) = FORCED.get() {
            return Ok(forced);
        }
        static CONFIGURED: OnceLock<std::result::Result<Choice, String>> = OnceLock::new();
        CONFIGURED
            .get_or_init(|| Self::parse(std::env::var_os(BACKEND_VARIABLE).as_deref()))
            .clone()
            .map_err(Error::message)
    }

    /// Why the library is not asked for `helper`, when it is not.
    fn excludes(self, helper: Helper) -> Option<&'static str> {
        match self {
            Self::Subprocess => Some("the git backend is chosen"),
            Self::Default if MOVED.contains(&helper) => None,
            Self::Default => Some("the query has not moved"),
            #[cfg(any(test, feature = "test-storage"))]
            Self::Library => None,
        }
    }
}

const GIT_REFUSES: &str = "git does not start with this configuration";

/// What tells one file in one state from every other without reading it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FileState {
    length: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(not(unix))]
    path: PathBuf,
}

impl FileState {
    /// `Some(None)` for a file that does not exist, `None` when that
    /// cannot be told.
    fn of(file: &Path) -> Option<Option<Self>> {
        let found = match fs::metadata(file) {
            Ok(found) => found,
            // A file below something that is not a directory does not
            // exist either, as for `git`.
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Some(None);
            }
            Err(_) => return None,
        };
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            (found.dev(), found.ino(), found.ctime(), found.ctime_nsec())
        };
        Some(Some(Self {
            length: found.len(),
            modified: found.modified().ok(),
            #[cfg(unix)]
            identity,
            #[cfg(not(unix))]
            path: file.to_path_buf(),
        }))
    }

    /// Whether the file was last written and last changed at `moment` or
    /// before.
    fn unchanged_since(&self, moment: std::time::SystemTime) -> bool {
        #[cfg(unix)]
        let changed = {
            let (_, _, seconds, nanoseconds) = self.identity;
            match (u64::try_from(seconds), u32::try_from(nanoseconds)) {
                (Ok(seconds), Ok(nanoseconds)) => std::time::UNIX_EPOCH
                    .checked_add(std::time::Duration::new(seconds, nanoseconds)),
                _ => None,
            }
        };
        #[cfg(not(unix))]
        let changed = self.modified;
        matches!((self.modified, changed), (Some(modified), Some(changed))
            if modified <= moment && changed <= moment)
    }
}

const UNREAD_INDEX: &str = "git has not read this index";
const SPLIT_INDEX: &str = "a split index";
const UNTOLD_INDEX: &str = "the state of the index cannot be told";

/// The index of a checkout as it was found; a file that is not there is a
/// state like any other.
struct IndexState {
    file: PathBuf,
    state: Option<FileState>,
}

type IndexStates = HashMap<PathBuf, std::collections::HashSet<Option<FileState>>>;

impl IndexState {
    /// The states in which `git` has read each index in this process.
    fn read_by_git() -> &'static Mutex<IndexStates> {
        static READ: OnceLock<Mutex<IndexStates>> = OnceLock::new();
        READ.get_or_init(Mutex::default)
    }

    /// A split index is read from a second file as well, which is not
    /// watched; its state is never taken.
    fn of(git_dir: &Path) -> library::Answer<Self> {
        let file = git_dir.join("index");
        let Some(state) = FileState::of(&file) else {
            return Err(library::Doubt(UNTOLD_INDEX));
        };
        let Ok(entries) = fs::read_dir(git_dir) else {
            return Err(library::Doubt(UNTOLD_INDEX));
        };
        for entry in entries {
            match entry {
                Ok(entry)
                    if !entry
                        .file_name()
                        .as_encoded_bytes()
                        .starts_with(b"sharedindex.") => {}
                Ok(_) => return Err(library::Doubt(SPLIT_INDEX)),
                Err(_) => return Err(library::Doubt(UNTOLD_INDEX)),
            }
        }
        Ok(Self { file, state })
    }

    fn was_read(&self) -> bool {
        Self::read_by_git().lock().is_ok_and(|read| {
            read.get(&self.file)
                .is_some_and(|states| states.contains(&self.state))
        })
    }

    fn remember(self) {
        if let Ok(mut read) = Self::read_by_git().lock() {
            read.entry(self.file).or_default().insert(self.state);
        }
    }
}

/// The configuration files of the user and of the system that `git` reads
/// in their usual places.
fn user_config_files() -> Vec<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let home = set("HOME").map(PathBuf::from);
    let mut files = vec![PathBuf::from("/etc/gitconfig")];
    match (set("XDG_CONFIG_HOME"), &home) {
        (Some(base), _) => files.push(PathBuf::from(base).join("git/config")),
        (None, Some(home)) => files.push(home.join(".config/git/config")),
        (None, None) => {}
    }
    files.extend(home.map(|home| home.join(".gitconfig")));
    files
}

/// How `git config` is to read a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigForm {
    /// `--get`: the value as it stands.
    Text,
    /// `--bool`: `true` or `false`.
    Bool,
    /// `--path --get`: a path, with `~` expanded.
    Path,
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

/// Who answered a query; for `git`, the library's reason to stand back.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Library,
    Subprocess(&'static str),
}

#[cfg(test)]
thread_local! {
    static FORCED: std::cell::Cell<Option<Choice>> = const { std::cell::Cell::new(None) };
    static ROUTES: std::cell::RefCell<Option<Vec<(Helper, Route)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Run once on the file of an object the library wrote, before the
    /// reading that confirms it.
    static AFTER_OBJECT_WRITE: std::cell::Cell<Option<fn(&Path)>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// The most trees an object listing of this thread reads, for a test
    /// that passes the bound with few trees.
    static LISTED_TREES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// The most trees a comparison of this thread reads before it asks how
    /// they are stored, for a test that passes the bound with few trees.
    static COMPARED_TREES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// How many commits the last range walk of this thread read.
    static COMMITS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn after_object_write(file: &Path) {
    if let Some(spoil) = AFTER_OBJECT_WRITE.take() {
        spoil(file);
    }
}

#[cfg(test)]
thread_local! {
    /// Run once with the root while the library holds the locks of a ref
    /// update, before it looks at the ref again.
    static AFTER_REF_LOCKS: std::cell::Cell<Option<fn(&Path)>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn after_ref_locks(root: &Path) {
    if let Some(meddle) = AFTER_REF_LOCKS.take() {
        meddle(root);
    }
}

#[cfg(test)]
type RefUpdateHook = std::cell::RefCell<Option<Box<dyn FnOnce(&Path)>>>;

#[cfg(test)]
thread_local! {
    /// Run once with the root when the library has looked at everything
    /// and is about to take the locks of a ref update.
    static BEFORE_REF_LOCKS: RefUpdateHook = const { std::cell::RefCell::new(None) };
    /// Run once with the root while the library holds the locks of a ref
    /// update and has found nothing against writing it.
    static BEFORE_REF_COMMIT: RefUpdateHook = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn before_ref_locks(root: &Path) {
    if let Some(meddle) = BEFORE_REF_LOCKS.take() {
        meddle(root);
    }
}

#[cfg(test)]
fn before_ref_commit(root: &Path) {
    if let Some(pause) = BEFORE_REF_COMMIT.take() {
        pause(root);
    }
}

/// Runs `body` with `choice` in place of the environment's, on this thread.
#[cfg(test)]
fn with_backend<T>(choice: Choice, body: impl FnOnce() -> T) -> T {
    let previous = FORCED.replace(Some(choice));
    let value = body();
    FORCED.set(previous);
    value
}

/// The value of `body` and the route of each query it made on this thread.
#[cfg(test)]
fn routes<T>(body: impl FnOnce() -> T) -> (T, Vec<(Helper, Route)>) {
    let previous = ROUTES.replace(Some(Vec::new()));
    let value = body();
    let taken = ROUTES.replace(previous).unwrap_or_default();
    (value, taken)
}

#[cfg(test)]
fn record(helper: Helper, route: Route) {
    ROUTES.with_borrow_mut(|routes| {
        if let Some(routes) = routes {
            routes.push((helper, route));
        }
    });
}

/// For the tests of the callers of [`GitRepo::ignore_rules`]: what a caller
/// gives has to be the same whoever answers.
#[cfg(test)]
pub(crate) mod twin {
    use super::{Choice, Helper, Route, routes, with_backend};

    /// [`super::backend_tests::alone_at`] for a test outside this module.
    pub(crate) fn alone_at(here: &str) -> bool {
        super::backend_tests::alone_at(here)
    }

    macro_rules! alone {
        () => {{
            fn here() {}
            $crate::git::twin::alone_at(std::any::type_name_of_val(&here))
        }};
    }
    pub(crate) use alone;

    /// What `body` gives with every query sent to `git` and what it gives
    /// with the library asked first, and for each ignore query of the
    /// second run the reason the library left it to `git`, if it did.
    pub(crate) fn both<T>(body: impl Fn() -> T) -> (T, T, Vec<Option<&'static str>>) {
        let git = with_backend(Choice::Subprocess, &body);
        let (library, taken) = routes(|| with_backend(Choice::Library, &body));
        let asked = taken
            .into_iter()
            .filter(|(helper, _)| *helper == Helper::IgnoreRules)
            .map(|(_, route)| match route {
                Route::Library => None,
                Route::Subprocess(reason) => Some(reason),
            })
            .collect();
        (git, library, asked)
    }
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
        // The library knows a top level when it opens one. Where Git
        // would search upwards or refuse, Git does.
        let found = Self::at(&candidate);
        found.decide(
            Helper::Discover,
            || {
                library::is_top_level(&candidate)?;
                // No object is read, so replace refs do not matter.
                let repo = library::Repo::open(&candidate, library::Purpose::Unreplaced)?;
                found.git_starts(&repo)?;
                Ok(found.clone())
            },
            || Self::discover_git(&candidate),
        )
    }

    fn discover_git(candidate: &Path) -> Result<Self> {
        let output = run_unchecked(
            "git",
            [
                "-C",
                &candidate.to_string_lossy(),
                "rev-parse",
                "--show-toplevel",
            ],
            candidate,
        )?;
        if output.success() {
            return Ok(Self::at(output.stdout.trim()));
        }
        Err(Error::message(if says_no_repository(&output.stderr) {
            format!("not inside a Git repository: {}", candidate.display())
        } else {
            format!(
                "cannot open the Git repository at {}: {}",
                candidate.display(),
                output.stderr.trim()
            )
        }))
    }

    /// The checkouts of this repository in Git's order, the primary one first.
    pub(crate) fn worktrees(&self) -> Result<Vec<Worktree>> {
        let output = self.run_bytes(["worktree", "list", "--porcelain", "-z"], None)?;
        parse_worktrees(output.stdout, WORKTREES_NOT_UTF8)
    }

    /// The first checkout Git lists for a Git directory that is known only by
    /// its own path.
    fn primary_worktree_of(git_dir: &Path) -> Result<Option<PathBuf>> {
        let output = run_bytes(
            "git",
            [
                "--git-dir",
                &git_dir.to_string_lossy(),
                "worktree",
                "list",
                "--porcelain",
                "-z",
            ],
            git_dir,
            &BTreeMap::new(),
            None,
            true,
        )?;
        Ok(
            parse_worktrees(output.stdout, "primary checkout path is not UTF-8")?
                .into_iter()
                .next()
                .map(|worktree| worktree.path),
        )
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
                    Err(_) => {
                        let configured = run_unchecked(
                            "git",
                            [
                                "--git-dir",
                                &git_directory.to_string_lossy(),
                                "config",
                                "--path",
                                "--get",
                                "core.worktree",
                            ],
                            git_directory,
                        )?;
                        if !configured.success() || configured.stdout.trim().is_empty() {
                            return Err(Error::message(
                                "workspace-mgr cannot locate the primary checkout of a separate Git directory; configure Git core.worktree with the absolute primary checkout path",
                            ));
                        }
                        let configured = PathBuf::from(configured.stdout.trim());
                        let root = if configured.is_absolute() {
                            configured
                        } else {
                            git_directory.join(configured)
                        };
                        Self::discover(&root)?
                    }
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

    /// Answers `helper` from the library when the backend choice allows it
    /// and the library is sure, and from `git` otherwise. A doubt is not an
    /// answer: every error, and every absent ref or object, is the one `git`
    /// gives. A new helper keeps its `git` body, gets a comparison test on
    /// equal repositories, and enters `MOVED` last. One that compares trees
    /// or walks history is a port of Git's own rules with a bound on what
    /// it reads, doubts before it answers anything, is compared with `git`
    /// on random trees and histories, and enters `MOVED` only when it is
    /// measured to be faster. One that reads rule files of the work tree
    /// scans their bytes for the shapes the library reads differently,
    /// doubts on each, and never reads an index.
    fn decide<T>(
        &self,
        helper: Helper,
        library: impl FnOnce() -> library::Answer<T>,
        subprocess: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let answer = match Choice::current()?.excludes(helper) {
            Some(reason) => Err(library::Doubt(reason)),
            None => library(),
        };
        match answer {
            Ok(value) => {
                #[cfg(test)]
                record(helper, Route::Library);
                Ok(value)
            }
            Err(doubt) => {
                #[cfg(test)]
                record(helper, Route::Subprocess(doubt.0));
                #[cfg(not(test))]
                let _ = doubt;
                subprocess()
            }
        }
    }

    /// [`Self::decide`] for a query that reads the repository, which the
    /// library opens for this call alone.
    fn route<T>(
        &self,
        helper: Helper,
        purpose: library::Purpose,
        library: impl FnOnce(&library::Repo) -> library::Answer<T>,
        subprocess: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.decide(
            helper,
            || {
                let repo = library::Repo::open(&self.root, purpose)?;
                let answer = library(&repo)?;
                self.git_starts(&repo)?;
                repo.no_replace_refs()?;
                Ok(answer)
            },
            subprocess,
        )
    }

    /// Whether `git` starts in the repository the library has opened, to be
    /// asked before an answer of the library leaves: `git` refuses to run
    /// with a configuration value it cannot read, from whichever file, and
    /// the library reads few of them. `git` is asked once for each state of
    /// the configuration files and again when one of them changes.
    fn git_starts(&self, repo: &library::Repo) -> library::Answer<()> {
        type State = Vec<Option<FileState>>;
        static TAKEN: OnceLock<Mutex<std::collections::HashSet<State>>> = OnceLock::new();

        let mut files = repo.config_files();
        files.extend(user_config_files());
        let state: Option<State> = files.iter().map(|file| FileState::of(file)).collect();
        let taken = TAKEN.get_or_init(Mutex::default);
        let known = |state: &State| taken.lock().is_ok_and(|taken| taken.contains(state));
        if state.as_ref().is_some_and(known) {
            return Ok(());
        }
        // The empty tree exists in every repository, so only what `git`
        // makes of its configuration decides. Parsing a tree reads the
        // settings `git` looks at late as well.
        let empty_tree = match repo.hex_length() {
            40 => "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            _ => "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321",
        };
        let tree = format!("{empty_tree}^{{tree}}");
        match self.run_unchecked(["rev-parse", "--verify", "-q", &tree]) {
            Ok(output) if output.success() && output.stdout.trim() == empty_tree => {}
            _ => return Err(library::Doubt(GIT_REFUSES)),
        }
        if let (Some(state), Ok(mut taken)) = (state, taken.lock()) {
            taken.insert(state);
        }
        Ok(())
    }

    /// [`Self::route`] for a query that is answered from `git`'s own
    /// listing of its configuration.
    fn route_facts<T>(
        &self,
        helper: Helper,
        purpose: library::Purpose,
        library: impl FnOnce(&library::Repo, &facts::Facts) -> library::Answer<T>,
        subprocess: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.decide(
            helper,
            || {
                let repo = library::Repo::open(&self.root, purpose)?;
                let facts = self.facts(&repo)?;
                let answer = library(&repo, &facts)?;
                self.git_starts(&repo)?;
                repo.no_replace_refs()?;
                Ok(answer)
            },
            subprocess,
        )
    }

    /// [`Self::decide`] for a write. The library either does all of it or
    /// has a doubt before its first byte, and then `git` does all of it;
    /// so everything that can doubt is asked before `library` runs. What
    /// the library began and could not finish is an error made by `failed`,
    /// and `git` is not run after it. A body added here must return a
    /// doubt only while it has written nothing, and `Outcome::Failed` from
    /// then on.
    fn route_write<T>(
        &self,
        helper: Helper,
        purpose: library::Purpose,
        library: impl FnOnce(&library::Repo, &facts::Facts) -> library::Answer<library::Outcome<T>>,
        failed: impl FnOnce(String) -> Error,
        subprocess: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.decide(
            helper,
            || {
                let repo = library::Repo::open(&self.root, purpose)?;
                self.git_starts(&repo)?;
                repo.no_replace_refs()?;
                let facts = self.facts(&repo)?;
                Ok(match library(&repo, &facts)? {
                    library::Outcome::Done(value) => Ok(value),
                    library::Outcome::Failed(text) => Err(failed(text)),
                })
            },
            || Ok(subprocess()),
        )?
    }

    /// `git`'s listing of its configuration for the repository the library
    /// has opened. `git` is asked once for each state of the configuration
    /// files and again when one of them changes.
    fn facts(&self, repo: &library::Repo) -> library::Answer<Arc<facts::Facts>> {
        type Watched = Vec<(PathBuf, Option<FileState>)>;
        type Kept = HashMap<PathBuf, (Watched, library::Answer<Arc<facts::Facts>>)>;
        static KEPT: OnceLock<Mutex<Kept>> = OnceLock::new();

        let mut files = repo.config_files();
        files.extend(user_config_files());
        // Taken before `git` reads the files: a change in between leaves
        // the old state here, and the next call asks again.
        let fixed: Option<Watched> = files
            .iter()
            .map(|file| Some((file.clone(), FileState::of(file)?)))
            .collect();
        let kept = KEPT.get_or_init(Mutex::default);
        if let (Some(fixed), Ok(kept)) = (&fixed, kept.lock())
            && let Some((watched, facts)) = kept.get(&self.root)
            && watched.starts_with(fixed)
            && watched[fixed.len()..]
                .iter()
                .all(|(file, state)| FileState::of(file).as_ref() == Some(state))
        {
            return facts.clone();
        }
        let asked = std::time::SystemTime::now();
        let facts = match facts::Facts::ask(&self.root) {
            Ok(facts) => Arc::new(facts),
            Err(doubt) => {
                // Kept as well, or every call would ask `git` for the
                // listing and then for the answer. What made the listing
                // unusable is in one of the fixed files or reached from
                // them; a doubt kept for too long only sends calls to
                // `git`.
                if let (Some(fixed), Ok(mut kept)) = (fixed, kept.lock()) {
                    kept.insert(self.root.clone(), (fixed, Err(doubt)));
                }
                return Err(doubt);
            }
        };
        // A file `git` found by itself is looked at only now. That it was
        // in this state when `git` read it is known when it has not been
        // touched for longer than a file system's clock is coarse.
        let settled = asked.checked_sub(std::time::Duration::from_secs(2));
        let real = |file: &Path| file.canonicalize().ok();
        let known: Vec<PathBuf> = files.iter().filter_map(|file| real(file)).collect();
        let watched = fixed.zip(settled).and_then(|(mut watched, settled)| {
            for origin in facts.origins() {
                if known.contains(&real(&origin)?) {
                    continue;
                }
                let state = FileState::of(&origin)??;
                if !state.unchanged_since(settled) {
                    return None;
                }
                watched.push((origin, Some(state)));
            }
            Some(watched)
        });
        if let Ok(mut kept) = kept.lock() {
            match watched {
                Some(watched) => kept.insert(self.root.clone(), (watched, Ok(Arc::clone(&facts)))),
                None => kept.remove(&self.root),
            };
        }
        Ok(facts)
    }

    /// What `git config` prints for `key` read as `form`, with its exit
    /// code: 1 for a key that is not set.
    pub(crate) fn config_read(&self, form: ConfigForm, key: &str) -> Result<CommandOutput> {
        self.route_facts(
            Helper::ConfigRead,
            // No object is read, so replace refs change nothing.
            library::Purpose::Unreplaced,
            |_, facts| {
                let found = match form {
                    ConfigForm::Text => facts.text(key)?,
                    ConfigForm::Bool => facts.boolean(key)?.map(|value| value.to_string()),
                    ConfigForm::Path => facts.path(key)?,
                };
                Ok(CommandOutput {
                    code: i32::from(found.is_none()),
                    stdout: found.map(|value| value + "\n").unwrap_or_default(),
                    stderr: String::new(),
                })
            },
            || self.config_read_git(form, key),
        )
    }

    /// What `git remote get-url [--push] [--all] <remote>` prints: the
    /// URLs `git` fetches from or pushes to, a line each, the first only
    /// without `all`.
    pub(crate) fn remote_urls(&self, remote: &str, push: bool, all: bool) -> Result<CommandOutput> {
        self.route_facts(
            Helper::RemoteUrls,
            // No object is read, so replace refs change nothing.
            library::Purpose::Unreplaced,
            |repo, facts| {
                Ok(CommandOutput {
                    code: 0,
                    stdout: Self::remote_urls_printed(repo, facts, remote, push, all)?,
                    stderr: String::new(),
                })
            },
            || self.run(Self::remote_urls_args(remote, push, all)),
        )
    }

    /// [`Self::remote_urls`] as the bytes `git` writes, run where the
    /// checkout is.
    pub(crate) fn remote_urls_bytes(&self, remote: &str, push: bool, all: bool) -> Result<Vec<u8>> {
        self.route_facts(
            Helper::RemoteUrls,
            library::Purpose::Unreplaced,
            |repo, facts| {
                Self::remote_urls_printed(repo, facts, remote, push, all).map(String::into_bytes)
            },
            || {
                let args = Self::remote_urls_args(remote, push, all);
                Ok(run_bytes("git", args, &self.root, &BTreeMap::new(), None, true)?.stdout)
            },
        )
    }

    fn remote_urls_args(remote: &str, push: bool, all: bool) -> Vec<&str> {
        let mut args = vec!["remote", "get-url"];
        if push {
            args.push("--push");
        }
        if all {
            args.push("--all");
        }
        args.push(remote);
        args
    }

    fn remote_urls_printed(
        repo: &library::Repo,
        facts: &facts::Facts,
        remote: &str,
        push: bool,
        all: bool,
    ) -> library::Answer<String> {
        let urls = facts.remote_urls(remote, push, repo.common_dir())?;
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
        if write {
            self.route_write(
                Helper::ObjectWrite,
                library::Purpose::Unreplaced,
                |repo, facts| repo.write_object(kind, bytes, facts),
                Error::message,
                || self.hash_object_git(kind, bytes, true),
            )
        } else {
            self.route(
                Helper::ObjectId,
                library::Purpose::Unreplaced,
                |repo| repo.object_id(kind, bytes),
                || self.hash_object_git(kind, bytes, false),
            )
        }
    }

    fn hash_object_git(&self, kind: &str, bytes: &[u8], write: bool) -> Result<String> {
        let mut args = vec![
            "--no-replace-objects",
            "hash-object",
            "--no-filters",
            "-t",
            kind,
        ];
        if write {
            args.push("-w");
        }
        args.push("--stdin");
        let output = run_bytes("git", args, &self.root, &BTreeMap::new(), Some(bytes), true)?;
        Ok(String::from_utf8(output.stdout)
            .map_err(|_| Error::message("archive Git control hash is not UTF-8"))?
            .trim()
            .to_owned())
    }

    /// Stores `bytes` as a blob and gives its id.
    pub(crate) fn write_blob(&self, bytes: &[u8]) -> Result<String> {
        self.route_write(
            Helper::ObjectWrite,
            library::Purpose::Unreplaced,
            |repo, facts| repo.write_object("blob", bytes, facts),
            Error::message,
            || self.write_blob_git(bytes),
        )
    }

    fn write_blob_git(&self, bytes: &[u8]) -> Result<String> {
        let output = self.run_bytes(["hash-object", "-w", "--stdin"], Some(bytes))?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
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
        self.route_write(
            Helper::RefUpdate,
            library::Purpose::Replaced,
            |repo, facts| repo.update_ref(name, new, expected, message, facts),
            // The class and the exit code `git` gives a ref it could not
            // write, so callers tell it as before.
            |text| Error::Command {
                command: "git".to_owned(),
                code: 128,
                detail: format!("fatal: update_ref failed for ref '{name}': {text}"),
            },
            || self.update_ref_git(name, new, expected, message),
        )
    }

    fn update_ref_git(
        &self,
        name: &str,
        new: &str,
        expected: Expected<'_>,
        message: Option<&str>,
    ) -> Result<()> {
        let mut args = vec!["update-ref"];
        if let Some(message) = message {
            args.extend(["-m", message]);
        }
        args.extend([name, new]);
        // Forty digits in every object format: where ids are longer `git`
        // refuses the value, as it always did for these callers.
        let absent = "0".repeat(40);
        match expected {
            Expected::Any => {}
            Expected::Absent => args.push(&absent),
            Expected::Value(old) => args.push(old),
        }
        self.run(args).map(drop)
    }

    fn config_read_git(&self, form: ConfigForm, key: &str) -> Result<CommandOutput> {
        match form {
            ConfigForm::Text => self.run_unchecked(["config", "--get", key]),
            ConfigForm::Bool => self.run_unchecked(["config", "--bool", key]),
            ConfigForm::Path => self.run_unchecked(["config", "--path", "--get", key]),
        }
    }

    #[cfg(test)]
    fn object_format(&self, purpose: library::Purpose) -> Result<String> {
        self.route(
            Helper::Probe,
            purpose,
            |repo| repo.object_format().map(str::to_owned),
            || {
                let output = self.run(["rev-parse", "--show-object-format"])?;
                Ok(output.stdout.trim().to_owned())
            },
        )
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

    /// Like [`Self::run`] for a command that talks to a remote: it is stopped
    /// when it has not finished within `limit`, and the failure names only
    /// the Git subcommand, the first argument.
    pub fn run_within<I, S>(&self, limit: std::time::Duration, args: I) -> Result<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut full = vec!["-C".to_owned(), self.root.to_string_lossy().into_owned()];
        full.extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        let name = format!("git {}", full.get(2).map_or("", String::as_str));
        run_within("git", &full, &self.root, limit, name.trim_end())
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
        let mut full = vec!["-C".to_owned(), self.root.to_string_lossy().into_owned()];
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
        // The library knows the entries of a tree it has read, and so the
        // paths that tree does not have.
        self.route(
            Helper::TreeEntries,
            library::Purpose::Replaced,
            |repo| repo.tree_entries(revision, paths),
            || self.tree_entries_git(revision, paths),
        )
    }

    fn tree_entries_git(
        &self,
        revision: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, TreeEntry>> {
        let requested = paths.iter().map(String::as_str).collect::<BTreeSet<_>>();
        let literal = paths
            .iter()
            .map(|path| format!(":(literal){path}"))
            .collect::<Vec<_>>();
        let mut found = BTreeMap::new();
        for batch in pathspec_batches(&literal) {
            // Without `-r` Git descends only as far as a requested path
            // needs. `-t` keeps a requested tree that Git descends into
            // because a path below it was requested too.
            let mut args = vec!["ls-tree", "-t", "-z", revision, "--"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            args.extend(batch.iter().cloned());
            let output = self.run_bytes(args, None)?;
            for record in output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|r| !r.is_empty())
            {
                let Some(separator) = record.iter().position(|byte| *byte == b'\t') else {
                    return Err(Error::message("unexpected Git tree entry"));
                };
                let Ok(path) = std::str::from_utf8(&record[separator + 1..]) else {
                    continue;
                };
                if !requested.contains(path) {
                    continue;
                }
                let attributes = std::str::from_utf8(&record[..separator])
                    .map_err(|_| Error::message("Git tree attributes are not UTF-8"))?;
                let fields = attributes.split(' ').collect::<Vec<_>>();
                let [mode, kind, oid] = fields.as_slice() else {
                    return Err(Error::message("unexpected Git tree attributes"));
                };
                found.insert(
                    path.to_owned(),
                    TreeEntry {
                        mode: (*mode).to_owned(),
                        kind: (*kind).to_owned(),
                        oid: (*oid).to_owned(),
                    },
                );
            }
        }
        Ok(found)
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
    /// asked for, and only for blobs that Git can read from the object store.
    pub(crate) fn list_tree(
        &self,
        revision: &str,
        under: &[String],
        with_trees: bool,
        with_sizes: bool,
    ) -> Result<Vec<TreeRecord>> {
        // Prefixes that need more than one `git` call are listed call by
        // call, and that order is the one of the `git` body.
        let one_call = under.is_empty() || {
            let literal = under
                .iter()
                .map(|path| format!(":(literal){path}"))
                .collect::<Vec<_>>();
            pathspec_batches(&literal).len() == 1
        };
        self.decide(
            Helper::ListTree,
            || {
                if !one_call {
                    return Err(library::Doubt("more prefixes than one git call takes"));
                }
                // The size of a blob is in its header, which `git` reads
                // alone; the library would read and hash every blob whole.
                if with_sizes {
                    return Err(library::Doubt("sizes are read by git"));
                }
                let repo = library::Repo::open(&self.root, library::Purpose::Replaced)?;
                let listed = repo.list_tree(revision, under, with_trees)?;
                self.git_starts(&repo)?;
                repo.no_replace_refs()?;
                Ok(listed)
            },
            || self.list_tree_git(revision, under, with_trees, with_sizes),
        )
    }

    fn list_tree_git(
        &self,
        revision: &str,
        under: &[String],
        with_trees: bool,
        with_sizes: bool,
    ) -> Result<Vec<TreeRecord>> {
        let mut options = vec!["ls-tree".to_owned(), "-r".to_owned()];
        if with_trees {
            options.push("-t".to_owned());
        }
        if with_sizes {
            options.push("-l".to_owned());
        }
        options.extend(["-z".to_owned(), revision.to_owned(), "--".to_owned()]);
        let literal = under
            .iter()
            .map(|path| format!(":(literal){path}"))
            .collect::<Vec<_>>();
        let batches = if literal.is_empty() {
            vec![&literal[..]]
        } else {
            pathspec_batches(&literal)
        };
        // Git lists a path once per call; only separate calls can repeat it.
        let mut seen = (batches.len() > 1).then(BTreeSet::new);
        let mut records = Vec::new();
        for batch in batches {
            let mut args = options.clone();
            args.extend(batch.iter().cloned());
            let output = self.run_bytes(args, None)?;
            for raw in output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|raw| !raw.is_empty())
            {
                let record = parse_tree_record(raw, with_sizes)?;
                if seen
                    .as_mut()
                    .is_none_or(|seen| seen.insert(record.path.clone()))
                {
                    records.push(record);
                }
            }
        }
        Ok(records)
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
        // The library knows what an object it has read names. That there
        // is no such object is for `git` to say, for all revisions at once.
        self.route(
            Helper::Peel,
            library::Purpose::Replaced,
            |repo| repo.peel(revisions, to_tree),
            || self.peel_git(revisions, to_tree),
        )
    }

    fn peel_git(
        &self,
        revisions: &[String],
        to_tree: bool,
    ) -> Result<Vec<Option<(String, String)>>> {
        if revisions.is_empty() {
            return Ok(Vec::new());
        }
        let suffix = if to_tree { "^{tree}" } else { "^{}" };
        let mut input = String::new();
        for revision in revisions {
            // The batch protocol is one request per line, and Git answers a
            // request containing a space with a record of another shape.
            if revision.is_empty() || revision.chars().any(char::is_whitespace) {
                return Err(Error::message(format!("invalid Git revision {revision:?}")));
            }
            input.push_str(revision);
            input.push_str(suffix);
            input.push('\n');
        }
        let output = self.run_bytes(
            ["cat-file", "--batch-check=%(objectname) %(objecttype)"],
            Some(input.as_bytes()),
        )?;
        let text = std::str::from_utf8(&output.stdout)
            .map_err(|_| Error::message("Git object types are not UTF-8"))?;
        let records = text.lines().collect::<Vec<_>>();
        if records.len() != revisions.len() {
            return Err(Error::message(
                "Git object type batch omitted requested revisions",
            ));
        }
        revisions
            .iter()
            .zip(records)
            .map(|(revision, record)| {
                if record == format!("{revision}{suffix} missing") {
                    return Ok(None);
                }
                match record.split_once(' ') {
                    Some((oid, kind @ ("blob" | "tree" | "commit" | "tag"))) if is_oid(oid) => {
                        Ok(Some((oid.to_owned(), kind.to_owned())))
                    }
                    _ => Err(Error::message(format!(
                        "unexpected Git object type entry {record:?}"
                    ))),
                }
            })
            .collect()
    }

    /// Size and packed size of each object, one answer per requested ID in
    /// order. A missing object is an error.
    pub(crate) fn object_sizes(&self, oids: &[String]) -> Result<Vec<ObjectSize>> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        let mut input = String::new();
        for oid in oids {
            if !is_oid(oid) {
                return Err(Error::message(format!("invalid Git object ID {oid:?}")));
            }
            input.push_str(oid);
            input.push('\n');
        }
        // This stays on the Git executable for good: the on-disk size is
        // defined by how Git packed the object.
        let output = self.run_bytes(
            [
                "cat-file",
                "--batch-check=%(objectname) %(objecttype) %(objectsize) %(objectsize:disk)",
            ],
            Some(input.as_bytes()),
        )?;
        let text = String::from_utf8_lossy(&output.stdout);
        let records = text.lines().collect::<Vec<_>>();
        if records.len() != oids.len() {
            return Err(Error::message(
                "Git object size batch omitted requested objects",
            ));
        }
        oids.iter()
            .zip(records)
            .map(|(expected, line)| {
                let fields = line.split_whitespace().collect::<Vec<_>>();
                match fields.as_slice() {
                    [oid, kind, size, disk_size] if expected.eq_ignore_ascii_case(oid) => {
                        let parse = |value: &str| {
                            value.parse::<u64>().map_err(|_| {
                                Error::message(format!("unexpected Git object size in {line:?}"))
                            })
                        };
                        Ok(ObjectSize {
                            oid: (*oid).to_owned(),
                            kind: (*kind).to_owned(),
                            size: parse(size)?,
                            disk_size: parse(disk_size)?,
                        })
                    }
                    [oid, "missing"] => Err(Error::message(format!(
                        "Git object {oid} is missing locally"
                    ))),
                    _ => Err(Error::message(format!(
                        "unexpected Git object size entry {line:?}"
                    ))),
                }
            })
            .collect()
    }

    /// The kind and raw body of the object stored under this ID itself,
    /// ignoring replace refs.
    pub(crate) fn unreplaced_object(&self, oid: &str) -> Result<(String, Vec<u8>)> {
        if !is_oid(oid) {
            return Err(Error::message(format!("invalid Git object ID {oid:?}")));
        }
        self.route(
            Helper::UnreplacedObject,
            library::Purpose::Unreplaced,
            |repo| {
                let (kind, body) = repo.object(oid)?;
                Ok((kind.to_owned(), body))
            },
            || self.unreplaced_object_git(oid),
        )
    }

    fn unreplaced_object_git(&self, oid: &str) -> Result<(String, Vec<u8>)> {
        if !is_oid(oid) {
            return Err(Error::message(format!("invalid Git object ID {oid:?}")));
        }
        // One batch record answers kind and body together; the body equals
        // what `cat-file <kind> <oid>` prints.
        let output = self
            .run_bytes(
                ["--no-replace-objects", "cat-file", "--batch"],
                Some(format!("{oid}\n").as_bytes()),
            )?
            .stdout;
        let malformed = || Error::message(format!("unexpected Git object record for {oid}"));
        let end = output
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or_else(malformed)?;
        let header = std::str::from_utf8(&output[..end]).map_err(|_| malformed())?;
        let fields = header.split(' ').collect::<Vec<_>>();
        let (kind, size) = match fields.as_slice() {
            [_, "missing"] => {
                return Err(Error::message(format!(
                    "Git object {oid} is missing locally"
                )));
            }
            [found, kind @ ("blob" | "tree" | "commit" | "tag"), size]
                if found.eq_ignore_ascii_case(oid) =>
            {
                (*kind, size.parse::<usize>().map_err(|_| malformed())?)
            }
            _ => return Err(malformed()),
        };
        let body = &output[end + 1..];
        if body.len() != size + 1 || body[size] != b'\n' {
            return Err(malformed());
        }
        Ok((kind.to_owned(), body[..size].to_vec()))
    }

    /// Hashes files using their own paths for attributes and clean filters.
    /// Literal argv avoids the line-based stdin-paths filename protocol.
    pub(crate) fn filtered_worktree_hashes(
        &self,
        paths: &[String],
    ) -> Result<BTreeMap<String, String>> {
        let mut found = BTreeMap::new();
        for batch in pathspec_batches(paths) {
            let mut args = vec![
                "hash-object".to_owned(),
                "--filters".to_owned(),
                "--".to_owned(),
            ];
            args.extend(batch.iter().cloned());
            let output = self.run_bytes(args, None)?;
            let hashes = std::str::from_utf8(&output.stdout)
                .map_err(|_| Error::message("Git working-tree hashes are not UTF-8"))?
                .lines()
                .collect::<Vec<_>>();
            if hashes.len() != batch.len() {
                return Err(Error::message(
                    "Git working-tree hash batch omitted requested paths",
                ));
            }
            for (path, hash) in batch.iter().zip(hashes) {
                if !matches!(hash.len(), 40 | 64)
                    || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(Error::message(
                        "Git working-tree hash batch returned an invalid object ID",
                    ));
                }
                found.insert(path.clone(), hash.to_owned());
            }
        }
        Ok(found)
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
            self.route(
                Helper::FileIds,
                library::Purpose::Replaced,
                |repo| repo.file_ids(revision, paths, regular_only, blobs_only),
                || self.file_ids_git(revision, paths, regular_only, blobs_only),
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

    /// The tree listing behind [`Self::file_ids`].
    fn file_ids_git(
        &self,
        revision: &str,
        paths: &[String],
        regular_only: bool,
        blobs_only: bool,
    ) -> Result<BTreeMap<String, Option<String>>> {
        let mut found = paths
            .iter()
            .map(|path| (path.clone(), None))
            .collect::<BTreeMap<_, _>>();
        let literal = paths
            .iter()
            .map(|path| format!(":(literal){path}"))
            .collect::<Vec<_>>();
        for batch in pathspec_batches(&literal) {
            let mut args = vec!["ls-tree", "-r", "-t", "-z", revision, "--"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            args.extend(batch.iter().cloned());
            let output = self.run_bytes(args, None)?;
            for record in output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|r| !r.is_empty())
            {
                let Some(separator) = record.iter().position(|byte| *byte == b'\t') else {
                    return Err(Error::message("unexpected Git tree entry"));
                };
                let attributes = std::str::from_utf8(&record[..separator])
                    .map_err(|_| Error::message("Git tree attributes are not UTF-8"))?;
                let Ok(path) = std::str::from_utf8(&record[separator + 1..]) else {
                    // A descendant that was not requested can use arbitrary
                    // Git filename bytes without breaking a UTF-8 selection.
                    continue;
                };
                let fields = attributes.split(' ').collect::<Vec<_>>();
                let [mode, kind, oid] = fields.as_slice() else {
                    return Err(Error::message("unexpected Git tree attributes"));
                };
                if (!blobs_only || *kind == "blob")
                    && (!regular_only || matches!(*mode, "100644" | "100755"))
                    && let Some(value) = found.get_mut(path)
                {
                    *value = Some((*oid).to_owned());
                }
            }
        }
        Ok(found)
    }

    /// Checks every unique object with the same existence/type semantics as
    /// individual `cat-file -e`/`-t` calls, including broken tree references.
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
        // The library knows the kind of an object it has read. That an
        // object is missing is for `git` to say, for all of them at once.
        self.route(
            Helper::ObjectTypes,
            library::Purpose::Replaced,
            |repo| {
                unique
                    .iter()
                    .map(|oid| Ok(((*oid).clone(), Some(repo.object_kind(oid)?.to_owned()))))
                    .collect()
            },
            || self.object_types_git(oids),
        )
    }

    fn object_types_git(&self, oids: &[String]) -> Result<BTreeMap<String, Option<String>>> {
        let unique = oids.iter().collect::<BTreeSet<_>>();
        if unique.is_empty() {
            return Ok(BTreeMap::new());
        }
        for oid in &unique {
            if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(Error::message(format!("invalid Git object ID {oid:?}")));
            }
        }
        let input = unique
            .iter()
            .map(|oid| format!("{oid}\n"))
            .collect::<String>();
        let output = self.run_bytes(
            ["cat-file", "--batch-check=%(objectname) %(objecttype)"],
            Some(input.as_bytes()),
        )?;
        let text = std::str::from_utf8(&output.stdout)
            .map_err(|_| Error::message("Git object types are not UTF-8"))?;
        let records = text.lines().collect::<Vec<_>>();
        if records.len() != unique.len() {
            return Err(Error::message(
                "Git object type batch omitted requested objects",
            ));
        }
        unique
            .into_iter()
            .zip(records)
            .map(|(expected, record)| {
                let (oid, kind) = record
                    .split_once(' ')
                    .ok_or_else(|| Error::message("unexpected Git object type entry"))?;
                if !expected.eq_ignore_ascii_case(oid) {
                    return Err(Error::message(
                        "Git object type batch returned an unexpected object",
                    ));
                }
                let kind = match kind {
                    "blob" | "tree" | "commit" | "tag" => Some(kind.to_owned()),
                    "missing" => None,
                    _ => return Err(Error::message("unexpected Git object type")),
                };
                Ok((expected.clone(), kind))
            })
            .collect()
    }

    /// Reads all requested blobs with one child process, retaining binary bytes.
    /// Only full object IDs enter the batch protocol, so arbitrary filenames do
    /// not affect framing. Missing objects and non-blobs fail the whole read.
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
        // The library delivers blobs until one it cannot vouch for; `git`
        // then reads that one and the rest, so that a missing object or one
        // of another kind is reported in its words and no blob comes twice.
        let mut visited = 0;
        let answered = self.route(
            Helper::Blobs,
            library::Purpose::Replaced,
            |repo| {
                // Before a blob is handed over, not after the last one.
                self.git_starts(repo)?;
                repo.visit_blobs(&oids, &mut visited, &mut visit).map(Some)
            },
            || Ok(None),
        )?;
        match answered {
            Some(result) => result,
            None => self.visit_blobs_git(&oids[visited..], visit),
        }
    }

    /// `oids` are unique, valid and not empty.
    fn visit_blobs_git(
        &self,
        oids: &[&String],
        mut visit: impl FnMut(&str, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let input = oids
            .iter()
            .map(|oid| format!("{oid}\n"))
            .collect::<String>();
        let mut decoder = BlobBatchDecoder::new(oids);
        self.stream(["cat-file", "--batch"], Some(input.as_bytes()), |chunk| {
            decoder.feed(chunk, &mut visit)
        })?;
        decoder.finish()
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

    pub fn visible_paths(&self, scopes: &[String]) -> Result<Vec<String>> {
        let mut args = vec![
            "ls-files".to_owned(),
            "--cached".to_owned(),
            "--others".to_owned(),
            "--exclude-standard".to_owned(),
            "-z".to_owned(),
            "--".to_owned(),
        ];
        if scopes.is_empty() {
            args.push(".".to_owned());
        } else {
            args.extend(scopes.iter().cloned());
        }
        let mut paths = Vec::new();
        for path in self
            .run(args)?
            .stdout
            .split('\0')
            .filter(|path| !path.is_empty())
        {
            // Private state stays outside content discovery even before an
            // upgraded checkout regenerates the root ignore rules.
            if Path::new(path).starts_with(crate::local_state::LOCAL_STATE_PATH) {
                continue;
            }
            match fs::symlink_metadata(self.root.join(path)) {
                Ok(_) => paths.push(path.to_owned()),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) => {}
                Err(source) => {
                    return Err(Error::Io {
                        path: self.root.join(path),
                        source,
                    });
                }
            }
        }
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    pub fn common_dir(&self) -> Result<PathBuf> {
        self.directories(|(_, common_dir)| common_dir, || self.common_dir_git())
    }

    fn common_dir_git(&self) -> Result<PathBuf> {
        let raw = self.run(["rev-parse", "--git-common-dir"])?.stdout;
        let path = PathBuf::from(raw.trim());
        if path.is_absolute() {
            Ok(path)
        } else {
            Ok(self.root.join(path))
        }
    }

    pub fn git_dir(&self) -> Result<PathBuf> {
        self.directories(|(git_dir, _)| git_dir, || self.git_dir_git())
    }

    fn git_dir_git(&self) -> Result<PathBuf> {
        let raw = self.run(["rev-parse", "--git-dir"])?.stdout;
        let path = PathBuf::from(raw.trim());
        if path.is_absolute() {
            Ok(path)
        } else {
            Ok(self.root.join(path))
        }
    }

    fn directories(
        &self,
        choose: impl FnOnce((PathBuf, PathBuf)) -> PathBuf,
        subprocess: impl FnOnce() -> Result<PathBuf>,
    ) -> Result<PathBuf> {
        self.route(
            Helper::Directories,
            // No object is read, so replace refs do not matter.
            library::Purpose::Unreplaced,
            |repo| repo.directories().map(choose),
            subprocess,
        )
    }

    pub fn branch_worktrees(&self, branch: &str) -> Result<Vec<PathBuf>> {
        Ok(self
            .worktrees()?
            .into_iter()
            .filter(|worktree| worktree.branch.as_deref() == Some(branch))
            .map(|worktree| worktree.path)
            .collect())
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

    pub fn current_branch(&self) -> Result<Option<String>> {
        self.route(
            Helper::CurrentBranch,
            library::Purpose::Replaced,
            library::Repo::current_branch,
            || self.current_branch_git(),
        )
    }

    fn current_branch_git(&self) -> Result<Option<String>> {
        let output = self.run_unchecked(["symbolic-ref", "--quiet", "--short", "HEAD"])?;
        match output.code {
            0 => Ok(Some(output.stdout.trim().to_owned())),
            1 => Ok(None),
            _ => Err(Error::message(command_detail(
                &output.stderr,
                "failed to read current branch",
            ))),
        }
    }

    /// The object id `reference` (`HEAD` or a full `refs/...` name) points
    /// to: a tag ref gives the tag object, and the object is not looked up.
    /// `None` means the ref does not exist; a ref Git cannot read is an error.
    pub fn optional_oid(&self, reference: &str) -> Result<Option<String>> {
        if reference != "HEAD" && !reference.starts_with("refs/") {
            return Err(Error::message(format!(
                "cannot resolve {reference:?}: expected HEAD or a full ref name"
            )));
        }
        // The library knows the id of a ref it has read. That a ref does
        // not exist is for `git` to say.
        self.route(
            Helper::OptionalOid,
            library::Purpose::Replaced,
            |repo| repo.ref_id(reference).map(Some),
            || self.optional_oid_git(reference),
        )
    }

    fn optional_oid_git(&self, reference: &str) -> Result<Option<String>> {
        if reference != "HEAD" && !reference.starts_with("refs/") {
            return Err(Error::message(format!(
                "cannot resolve {reference:?}: expected HEAD or a full ref name"
            )));
        }
        let output = self.run_unchecked(["rev-parse", "--verify", "--quiet", reference])?;
        match output.code {
            0 => Ok(Some(output.stdout.trim().to_owned())),
            // Git also exits 1 for a ref it found and could not use, and
            // says so only in a warning. Other text on stderr (a config
            // deprecation, `GIT_TRACE`) says nothing about the ref.
            1 => match skipped_ref_warning(&output.stderr) {
                Some(warning) => Err(Error::message(format!(
                    "failed to resolve {reference}: {warning}"
                ))),
                None => Ok(None),
            },
            _ => Err(Error::message(command_detail(
                &output.stderr,
                &format!("failed to resolve {reference}"),
            ))),
        }
    }

    /// The full name of the ref that the symbolic ref `reference` points to,
    /// whether or not that target exists. `None` means `reference` is a plain
    /// ref or does not exist.
    pub fn symbolic_target(&self, reference: &str) -> Result<Option<String>> {
        self.route(
            Helper::SymbolicTarget,
            library::Purpose::Replaced,
            |repo| repo.symbolic_target(reference),
            || self.symbolic_target_git(reference),
        )
    }

    fn symbolic_target_git(&self, reference: &str) -> Result<Option<String>> {
        let output = self.run_unchecked(["symbolic-ref", "--quiet", reference])?;
        match output.code {
            0 => Ok(Some(output.stdout.trim().to_owned())),
            1 => Ok(None),
            _ => Err(Error::message(command_detail(
                &output.stderr,
                &format!("failed to read symbolic ref {reference}"),
            ))),
        }
    }

    /// The refs below `prefix`, which matches whole path components, in
    /// Git's order. A ref that Git skips because it cannot read it fails the
    /// listing: callers treat a ref that is not listed as one that does not
    /// exist.
    // This runs `git`: the library takes its view of the packed refs before
    // it walks the loose ones, so a ref packed in between would be left out.
    pub(crate) fn refs_under(&self, prefix: &str, peel_tags: bool) -> Result<Vec<RefEntry>> {
        let mut format = "--format=%(refname)%00%(objectname)%00%(symref)".to_owned();
        if peel_tags {
            format.push_str("%00%(*objectname)");
        }
        let output = self.run_unchecked(["for-each-ref", &format, prefix])?;
        if !output.success() {
            return Err(Error::message(command_detail(
                &output.stderr,
                &format!("failed to list refs under {prefix}"),
            )));
        }
        if let Some(skipped) = skipped_ref_warning(&output.stderr) {
            return Err(Error::message(format!(
                "failed to list refs under {prefix}: {skipped}"
            )));
        }
        let expected = if peel_tags { 4 } else { 3 };
        let optional = |field: &str| (!field.is_empty()).then(|| field.to_owned());
        output
            .stdout
            .lines()
            .map(|line| {
                let fields = line.split('\0').collect::<Vec<_>>();
                if fields.len() != expected || !is_oid(fields[1]) {
                    return Err(Error::message(format!(
                        "invalid ref listing under {prefix}"
                    )));
                }
                let peeled = fields.get(3).copied().and_then(optional);
                if peeled.as_deref().is_some_and(|oid| !is_oid(oid)) {
                    return Err(Error::message(format!(
                        "invalid ref listing under {prefix}"
                    )));
                }
                Ok(RefEntry {
                    name: fields[0].to_owned(),
                    oid: fields[1].to_owned(),
                    symbolic_target: optional(fields[2]),
                    peeled,
                })
            })
            .collect()
    }

    /// Whether commit `ancestor` is reachable from commit `descendant`; a
    /// commit is its own ancestor.
    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        self.route(
            Helper::IsAncestor,
            library::Purpose::Replaced,
            |repo| repo.is_ancestor(ancestor, descendant),
            || self.is_ancestor_git(ancestor, descendant),
        )
    }

    fn is_ancestor_git(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        let output = self.run_unchecked(["merge-base", "--is-ancestor", ancestor, descendant])?;
        match output.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(Error::message(command_detail(
                &output.stderr,
                &format!("cannot compare {ancestor} with {descendant}"),
            ))),
        }
    }

    /// A best common ancestor of two commits; `None` when their histories
    /// are unrelated.
    pub fn merge_base(&self, one: &str, two: &str) -> Result<Option<String>> {
        self.route(
            Helper::MergeBase,
            library::Purpose::Replaced,
            |repo| repo.merge_base(one, two),
            || self.merge_base_git(one, two),
        )
    }

    fn merge_base_git(&self, one: &str, two: &str) -> Result<Option<String>> {
        let output = self.run_unchecked(["merge-base", one, two])?;
        match output.code {
            0 => Ok(Some(output.stdout.trim().to_owned())),
            1 => Ok(None),
            _ => Err(Error::message(command_detail(
                &output.stderr,
                &format!("cannot find a common ancestor of {one} and {two}"),
            ))),
        }
    }

    /// The paths that differ between two trees, sorted. A rename is its two
    /// paths.
    pub(crate) fn changed_paths(&self, old: &str, new: &str) -> Result<Vec<String>> {
        self.route_facts(
            Helper::ChangedPaths,
            library::Purpose::Replaced,
            |repo, facts| repo.changed_paths(facts, old, new),
            || self.changed_paths_git(old, new),
        )
    }

    fn changed_paths_git(&self, old: &str, new: &str) -> Result<Vec<String>> {
        let output = self.run(changed_paths_args(old, new))?;
        let mut paths: Vec<String> = output
            .stdout
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        paths.sort();
        Ok(paths)
    }

    /// The entries that differ between two trees, in Git's order, without
    /// rename detection.
    pub(crate) fn tree_changes(
        &self,
        old: &str,
        new: &str,
        keep: Changed<'_>,
    ) -> Result<Vec<TreeChange>> {
        // `git diff-tree` reads the index before it compares and fails on
        // one it cannot read, and the library does not judge an index. So
        // it answers only while the index is in a state in which `git` has
        // made this comparison in this process; else `git` makes it, which
        // is the proof for the next call.
        let seen = std::cell::Cell::new(None);
        self.route_facts(
            Helper::TreeChanges,
            library::Purpose::Replaced,
            |repo, facts| {
                let state = IndexState::of(repo.git_dir())?;
                let read = state.was_read();
                seen.set(Some(state));
                if !read {
                    return Err(library::Doubt(UNREAD_INDEX));
                }
                repo.tree_changes(facts, old, new, keep)
            },
            || {
                let changes = self.tree_changes_git(old, new, keep)?;
                if let Some(state) = seen.take() {
                    state.remember();
                }
                Ok(changes)
            },
        )
    }

    fn tree_changes_git(&self, old: &str, new: &str, keep: Changed<'_>) -> Result<Vec<TreeChange>> {
        let output = self.run_bytes(tree_changes_args(old, new, keep), None)?;
        parse_raw_changes(&String::from_utf8_lossy(&output.stdout))
    }

    /// The objects reachable from `wanted` and not from `known`, as
    /// `git rev-list --objects` lists them: commits first, then trees and
    /// blobs under the name they are first met with.
    pub(crate) fn new_objects(
        &self,
        wanted: &[Start<'_>],
        known: &[Start<'_>],
    ) -> Result<Vec<ListedObject>> {
        self.route_facts(
            Helper::NewObjects,
            library::Purpose::Replaced,
            |repo, facts| repo.new_objects(facts, wanted, known),
            || self.new_objects_git(wanted, known),
        )
    }

    fn new_objects_git(
        &self,
        wanted: &[Start<'_>],
        known: &[Start<'_>],
    ) -> Result<Vec<ListedObject>> {
        let output = self.run_bytes(new_objects_args(wanted, known), None)?;
        let text = String::from_utf8_lossy(&output.stdout);
        let mut objects = Vec::new();
        for line in text.split('\n').filter(|line| !line.is_empty()) {
            let (oid, name) = match line.split_once(' ') {
                Some((oid, name)) => (oid, Some(name.to_owned())),
                None => (line, None),
            };
            if !is_object_id(oid) {
                return Err(Error::message(format!(
                    "unexpected Git object listing entry {line:?}"
                )));
            }
            objects.push(ListedObject {
                oid: oid.to_owned(),
                name,
            });
        }
        Ok(objects)
    }

    /// The commits reachable from `wanted` and not from `excluded`, in
    /// the order of `git rev-list`: the walk below `new_objects`, alone.
    #[cfg(test)]
    fn range(&self, wanted: &[&str], excluded: &[&str]) -> Result<Vec<String>> {
        self.route_facts(
            Helper::Probe,
            library::Purpose::Replaced,
            |repo, facts| repo.range(facts, wanted, excluded),
            || {
                let mut args = vec!["rev-list"];
                args.extend(wanted);
                args.push("--not");
                args.extend(excluded);
                let output = self.run(args)?;
                Ok(output.stdout.lines().map(str::to_owned).collect())
            },
        )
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
        self.route_facts(
            Helper::HistoryChanges,
            library::Purpose::Replaced,
            |repo, facts| repo.history_changes(facts, tip, base, keep),
            || self.history_changes_git(tip, base, keep),
        )
    }

    fn history_changes_git(
        &self,
        tip: &str,
        base: &str,
        keep: Changed<'_>,
    ) -> Result<Vec<(String, Vec<TreeChange>)>> {
        let output = self.run_bytes(history_changes_args(tip, base, keep), None)?;
        parse_raw_groups(&String::from_utf8_lossy(&output.stdout))
    }

    /// The paths that differ between two commits, one per line as
    /// `git diff --name-only` prints them. Stays on `git`: it detects
    /// renames and quotes paths there, and the answer decides whether a
    /// branch is moved back.
    pub(crate) fn changed_path_lines(&self, baseline: &str, current: &str) -> Result<String> {
        Ok(self.run(["diff", "--name-only", baseline, current])?.stdout)
    }

    /// Whether two commits differ at or below one of `paths`. Stays on
    /// `git` for the reasons of [`Self::changed_path_lines`].
    pub(crate) fn changes_within(
        &self,
        baseline: &str,
        current: &str,
        paths: &[&str],
    ) -> Result<bool> {
        let mut args = vec!["diff", "--name-only", baseline, current, "--"];
        args.extend_from_slice(paths);
        Ok(!self.run(args)?.stdout.is_empty())
    }

    /// Every change to a task manifest in the history of every ref, as
    /// NUL-separated raw records. Stays on `git`: the walk covers all refs
    /// and Git's history simplification decides which commits it shows.
    pub(crate) fn manifest_history(&self) -> Result<Vec<u8>> {
        Ok(self
            .run_bytes(
                [
                    "log",
                    "--all",
                    "--format=",
                    "--raw",
                    "--no-abbrev",
                    "--no-renames",
                    "-z",
                    "--",
                    "**/.workspace-mgr-task.toml",
                ],
                None,
            )?
            .stdout)
    }

    /// Whether any commit of any ref touched the literal `path`. Stays on
    /// `git`: the same walk as [`Self::manifest_history`], and "never" is
    /// the answer that permits, so it must be Git's.
    pub(crate) fn ever_recorded(&self, path: &str) -> Result<bool> {
        let recorded = self.run([
            "--literal-pathspecs",
            "log",
            "--all",
            "-1",
            "--format=%H",
            "--",
            path,
        ])?;
        Ok(!recorded.stdout.trim().is_empty())
    }

    /// The message of a commit. Stays on `git`: `%B` follows Git's rules
    /// for the output encoding.
    pub(crate) fn commit_message(&self, oid: &str) -> Result<String> {
        Ok(self.run(["show", "-s", "--format=%B", oid])?.stdout)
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
        self.route_facts(
            Helper::IgnoreRules,
            // No object is read; a repository with replace refs stays
            // with `git` all the same.
            library::Purpose::Replaced,
            |repo, facts| {
                let (home, xdg) = (
                    std::env::var_os("HOME"),
                    std::env::var_os("XDG_CONFIG_HOME"),
                );
                let settings = facts.ignore_settings(home.as_deref(), xdg.as_deref())?;
                let rules = repo.ignore_rules(&settings, paths)?;
                let named = |(source, line, pattern)| DecidingRule {
                    source,
                    line,
                    pattern,
                };
                Ok(rules.into_iter().map(|rule| rule.map(named)).collect())
            },
            || self.ignore_rules_git(paths, failure),
        )
    }

    fn ignore_rules_git(
        &self,
        paths: &[&[u8]],
        failure: &str,
    ) -> Result<Vec<Option<DecidingRule>>> {
        let Some(query) = ignore_query(paths, failure)? else {
            return Ok(Vec::new());
        };
        let args = vec!["-C".to_owned(), self.root.to_string_lossy().into_owned()];
        deciding_rules(args, &self.root, paths, &query, failure)
    }

    /// [`Self::ignore_rules`] for a directory that stands in for the work
    /// tree, with this repository's `info/exclude` and configuration. Stays
    /// on `git`: the stand-in has no `.git`, Git prints `info/exclude` under
    /// an absolute name of its own there, and a relative `core.excludesFile`
    /// is read below the stand-in.
    pub(crate) fn shadow_ignore_rules(
        &self,
        work_tree: &Path,
        paths: &[&[u8]],
        failure: &str,
    ) -> Result<Vec<Option<DecidingRule>>> {
        let Some(query) = ignore_query(paths, failure)? else {
            return Ok(Vec::new());
        };
        let git_dir = self.git_dir()?;
        let git_dir = git_dir.canonicalize().at(&git_dir)?;
        let work_tree_text = work_tree.to_string_lossy().into_owned();
        let args = vec![
            "-C".to_owned(),
            work_tree_text.clone(),
            "--git-dir".to_owned(),
            git_dir.to_string_lossy().into_owned(),
            "--work-tree".to_owned(),
            work_tree_text,
        ];
        deciding_rules(args, work_tree, paths, &query, failure)
    }

    /// The paths among `paths` that the ignore rules hide in a directory
    /// standing in for the work tree, where `core.excludesFile` names the
    /// file it names in this checkout. Stays on `git` for the reasons of
    /// [`Self::shadow_ignore_rules`]. An answer that hides something always
    /// names at least one path.
    pub(crate) fn shadow_ignored(&self, work_tree: &Path, paths: &[String]) -> Result<Vec<String>> {
        let mut input = paths.join("\0");
        input.push('\0');
        let git_dir = self.git_dir()?;
        let git_dir = git_dir.canonicalize().at(&git_dir)?;
        let mut args = vec![
            "--git-dir".to_owned(),
            git_dir.to_string_lossy().into_owned(),
            "--work-tree".to_owned(),
            work_tree.to_string_lossy().into_owned(),
        ];
        let excludes = self.config_read(ConfigForm::Path, "core.excludesFile")?;
        if excludes.success() && !excludes.stdout.trim().is_empty() {
            let configured = Path::new(excludes.stdout.trim());
            let absolute = if configured.is_absolute() {
                configured.to_path_buf()
            } else {
                self.root.join(configured)
            };
            args.extend([
                "-c".to_owned(),
                format!("core.excludesFile={}", absolute.display()),
            ]);
        }
        args.extend(["check-ignore", "--no-index", "-z", "--stdin"].map(str::to_owned));
        let output = run_with(
            "git",
            args,
            work_tree,
            &BTreeMap::new(),
            Some(&input),
            false,
        )?;
        match output.code {
            0 => {
                let printed = output.stdout.trim_end_matches('\0');
                if printed.is_empty() {
                    return Err(Error::message(
                        "Git reported ignored paths without naming one",
                    ));
                }
                Ok(printed.split('\0').map(str::to_owned).collect())
            }
            1 => Ok(Vec::new()),
            _ => Err(Error::message(format!(
                "cannot validate Git ignore rules: {}",
                output.stderr.trim()
            ))),
        }
    }

    /// Whether the ignore rules hide `path`, tracked or not. Stays on `git`:
    /// one process per import, and it guards private state. A Git failure
    /// reads as "not hidden", which is the answer that refuses.
    pub(crate) fn ignores_unindexed(&self, path: &str) -> Result<bool> {
        Ok(self
            .run_unchecked(["check-ignore", "--no-index", path])?
            .success())
    }

    /// Whether `path` is untracked and hidden by the ignore rules. Stays on
    /// `git`: the answer depends on the index. A Git failure reads as "not
    /// hidden", which is the answer the diagnosis reports as an error.
    pub(crate) fn ignores_untracked(&self, path: &str) -> Result<bool> {
        Ok(self
            .run_unchecked(["check-ignore", "--quiet", "--", path])?
            .code
            == 0)
    }

    /// The `filter` attribute of `path`: a filter name, `set`, `unset` or
    /// `unspecified`. Stays on `git`: attributes come from the work tree,
    /// the index and the installation's own attributes file.
    pub(crate) fn filter_attribute(&self, path: &str) -> Result<String> {
        let attributes = self.run(["check-attr", "-z", "filter", "--", path])?;
        Ok(attributes
            .stdout
            .split('\0')
            .nth(2)
            .unwrap_or("unspecified")
            .to_owned())
    }

    pub fn fetch_branch(&self, remote: &str, branch: &str) -> Result<String> {
        self.fetch_branch_within(None, remote, branch)
    }

    /// [`Self::fetch_branch`], stopped when a `limit` is given and the fetch
    /// has not finished within it.
    pub fn fetch_branch_within(
        &self,
        limit: Option<std::time::Duration>,
        remote: &str,
        branch: &str,
    ) -> Result<String> {
        let remote_ref = format!("refs/remotes/{remote}/{branch}");
        let refspec = format!("+refs/heads/{branch}:{remote_ref}");
        let fetch = [
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            remote,
            &refspec,
        ];
        match limit {
            Some(limit) => self.run_within(limit, fetch)?,
            None => self.run(fetch)?,
        };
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
    /// object is missing.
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
    /// `FETCH_HEAD`. Stays on `git`, as every command that talks to a remote
    /// does.
    pub(crate) fn fetch_objects(&self, remote: &str, reference: &str) -> Result<()> {
        self.run([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--refmap=",
            remote,
            reference,
        ])?;
        Ok(())
    }

    /// Makes the local refs that `refspecs` name an exact copy of what
    /// `remote` has: a ref the remote no longer has is deleted. Stopped when
    /// a `limit` is given and the fetch has not finished within it. Stays on
    /// `git`.
    pub(crate) fn fetch_mirror(
        &self,
        limit: Option<std::time::Duration>,
        remote: &str,
        refspecs: &[&str],
    ) -> Result<()> {
        let mut fetch = vec![
            "fetch",
            "--quiet",
            "--prune",
            "--no-tags",
            "--no-write-fetch-head",
            remote,
        ];
        fetch.extend_from_slice(refspecs);
        match limit {
            Some(limit) => self.run_within(limit, fetch)?,
            None => self.run(fetch)?,
        };
        Ok(())
    }

    fn remote_refs_args<'a>(remote: &'a str, patterns: &[&'a str]) -> Vec<&'a str> {
        let mut args = vec!["ls-remote", "--refs", "--", remote];
        args.extend_from_slice(patterns);
        args
    }

    /// The refs of `remote` that match `patterns`, as `git ls-remote --refs`
    /// prints them: no `HEAD`, no peeled tags, and nothing when none
    /// matches. Git also lists a ref that merely ends in a pattern, so the
    /// caller checks the names. Stopped when a `limit` is given and the
    /// remote has not answered within it. Stays on `git`.
    pub(crate) fn remote_refs(
        &self,
        limit: Option<std::time::Duration>,
        remote: &str,
        patterns: &[&str],
    ) -> Result<String> {
        let args = Self::remote_refs_args(remote, patterns);
        let output = match limit {
            Some(limit) => self.run_within(limit, args)?,
            None => self.run(args)?,
        };
        Ok(output.stdout)
    }

    /// [`Self::remote_refs`] as the bytes `git` writes, for a caller that
    /// compares the whole answer. Stays on `git`.
    pub(crate) fn remote_refs_bytes(&self, remote: &str, patterns: &[&str]) -> Result<Vec<u8>> {
        Ok(self
            .run_bytes(Self::remote_refs_args(remote, patterns), None)?
            .stdout)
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

    /// Every branch of `remote` as `git ls-remote --heads` prints it. Stays
    /// on `git`.
    pub(crate) fn remote_heads(&self, remote: &str) -> Result<String> {
        // `--branches` is unknown to the oldest Git that is supported.
        Ok(self.run(["ls-remote", "--heads", remote])?.stdout)
    }

    /// The branch the `HEAD` of `remote` names, `None` when the remote does
    /// not say: it is empty, or its `HEAD` is detached. Stays on `git`.
    pub(crate) fn remote_default_branch(&self, remote: &str) -> Result<Option<String>> {
        let output = self.run(["ls-remote", "--symref", remote, "HEAD"])?;
        Ok(output.stdout.lines().find_map(|line| {
            line.strip_prefix("ref: refs/heads/")
                .and_then(|rest| rest.strip_suffix("\tHEAD"))
                .map(ToOwned::to_owned)
        }))
    }

    pub fn remote_branch_oid(&self, remote: &str, branch: &str) -> Result<Option<String>> {
        let reference = format!("refs/heads/{branch}");
        let output = self.run(["ls-remote", "--heads", remote, &reference])?;
        let lines: Vec<&str> = output
            .stdout
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        if lines.is_empty() {
            return Ok(None);
        }
        if lines.len() != 1 {
            return Err(Error::message(format!(
                "remote returned multiple matches for {reference}"
            )));
        }
        let mut parts = lines[0].split_whitespace();
        let oid = parts.next().unwrap_or_default();
        let actual = parts.next().unwrap_or_default();
        if actual != reference {
            return Err(Error::message(format!("unexpected remote ref {actual:?}")));
        }
        Ok(Some(oid.to_owned()))
    }

    pub fn ensure_branch_not_checked_out(&self, branch: &str) -> Result<()> {
        if !self.branch_worktrees(branch)?.is_empty() {
            return Err(Error::message(format!(
                "target branch {branch:?} is checked out in a worktree"
            )));
        }
        Ok(())
    }

    /// Git checks a name without a repository, but it does enter the
    /// directory, and takes no NUL in an argument.
    fn name_needs_git(&self, name: &str) -> library::Answer<()> {
        if name.contains('\0') {
            Err(library::Doubt("NUL in the name"))
        } else if !self.root.is_dir() {
            Err(library::Doubt("the root is not a directory"))
        } else {
            Ok(())
        }
    }

    /// Whether `branch` is a name Git accepts below `refs/heads/`.
    pub fn is_valid_branch(&self, branch: &str) -> Result<bool> {
        self.decide(
            Helper::NameValidation,
            || {
                self.name_needs_git(branch)?;
                Ok(library::valid_ref_name(&format!("refs/heads/{branch}")))
            },
            || self.is_valid_branch_git(branch),
        )
    }

    fn is_valid_branch_git(&self, branch: &str) -> Result<bool> {
        let output = self.run_unchecked(["check-ref-format", &format!("refs/heads/{branch}")])?;
        match output.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(Error::message(command_detail(
                &output.stderr,
                &format!("failed to check the branch name {branch:?}"),
            ))),
        }
    }

    pub fn validate_branch(&self, branch: &str) -> Result<()> {
        self.decide(
            Helper::NameValidation,
            || {
                self.name_needs_git(branch)?;
                if library::valid_ref_name(&format!("refs/heads/{branch}")) {
                    Ok(())
                } else {
                    // The error for a bad name stays the one Git's exit gives.
                    Err(library::Doubt("the name is not valid"))
                }
            },
            || self.validate_branch_git(branch),
        )
    }

    fn validate_branch_git(&self, branch: &str) -> Result<()> {
        self.run(["check-ref-format", &format!("refs/heads/{branch}")])?;
        Ok(())
    }

    pub fn validate_remote_name(&self, remote: &str) -> Result<()> {
        refuse_unsafe_remote_name(remote)?;
        self.decide(
            Helper::NameValidation,
            || {
                self.name_needs_git(remote)?;
                let probe = format!("refs/remotes/{remote}/workspace-mgr-probe");
                Ok(if library::valid_ref_name(&probe) {
                    Ok(())
                } else {
                    Err(invalid_remote_name(remote))
                })
            },
            || Ok(self.validate_remote_name_git(remote)),
        )?
    }

    fn validate_remote_name_git(&self, remote: &str) -> Result<()> {
        refuse_unsafe_remote_name(remote)?;
        let probe = format!("refs/remotes/{remote}/workspace-mgr-probe");
        let checked = self.run_unchecked(["check-ref-format", &probe])?;
        if !checked.success() {
            return Err(invalid_remote_name(remote));
        }
        Ok(())
    }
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

/// Asks `git check-ignore` for the deciding rule of every path. `args` are
/// the options before the subcommand. `--no-index` keeps the index out of
/// the answer, and `--non-matching` makes Git print one record per path, so a
/// short answer is seen.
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

/// Bounds the argument payload on all supported platforms. Input protocols are
/// used for content and index edits; `ls-tree` accepts pathspec arguments only.
const PATHSPEC_ARGUMENT_BYTES: usize = 96 * 1024;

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

struct BlobBatchDecoder {
    expected: Vec<String>,
    position: usize,
    buffer: Vec<u8>,
    pending: Option<(String, usize)>,
}

impl BlobBatchDecoder {
    fn new(oids: &[&String]) -> Self {
        Self {
            expected: oids.iter().map(|oid| (*oid).clone()).collect(),
            position: 0,
            buffer: Vec::new(),
            pending: None,
        }
    }

    fn feed(
        &mut self,
        chunk: &[u8],
        visit: &mut impl FnMut(&str, &[u8]) -> Result<()>,
    ) -> Result<()> {
        self.buffer.extend_from_slice(chunk);
        loop {
            if self.pending.is_none() {
                let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') else {
                    if self.buffer.len() > 256 {
                        return Err(Error::message("Git blob batch header is too long"));
                    }
                    return Ok(());
                };
                let header = std::str::from_utf8(&self.buffer[..end])
                    .map_err(|_| Error::message("Git blob batch header is not UTF-8"))?;
                let fields = header.split(' ').collect::<Vec<_>>();
                let (oid, size) = match fields.as_slice() {
                    [oid, "blob", size] => {
                        let size = size.parse::<usize>().map_err(|_| {
                            Error::message(format!("unexpected Git blob header {header:?}"))
                        })?;
                        ((*oid).to_owned(), size)
                    }
                    [oid, "missing"] => {
                        return Err(Error::message(format!(
                            "Git object {oid} is missing locally"
                        )));
                    }
                    _ => {
                        return Err(Error::message(format!(
                            "unexpected Git blob header {header:?}"
                        )));
                    }
                };
                if !self
                    .expected
                    .get(self.position)
                    .is_some_and(|expected| expected.eq_ignore_ascii_case(&oid))
                {
                    return Err(Error::message(
                        "Git blob batch returned an unexpected object",
                    ));
                }
                self.buffer.drain(..=end);
                self.pending = Some((oid, size));
            }
            let (oid, size) = self.pending.as_ref().expect("decoded header");
            let end = size
                .checked_add(1)
                .ok_or_else(|| Error::message("Git blob is too large to inspect"))?;
            if self.buffer.len() < end {
                return Ok(());
            }
            if self.buffer[*size] != b'\n' {
                return Err(Error::message(
                    "Git blob batch has an invalid content terminator",
                ));
            }
            visit(oid, &self.buffer[..*size])?;
            self.buffer.drain(..end);
            self.pending = None;
            self.position += 1;
        }
    }

    fn finish(self) -> Result<()> {
        if self.pending.is_some() || !self.buffer.is_empty() {
            return Err(Error::message("Git blob stream ended mid-record"));
        }
        if self.position != self.expected.len() {
            return Err(Error::message("Git blob stream omitted requested objects"));
        }
        Ok(())
    }
}

fn is_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn changed_paths_args(old: &str, new: &str) -> Vec<String> {
    ["diff", "--name-only", "--no-renames", "-z", old, new, "--"]
        .map(str::to_owned)
        .to_vec()
}

fn tree_changes_args(old: &str, new: &str, keep: Changed<'_>) -> Vec<String> {
    let mut args = [
        "diff-tree",
        "-r",
        "-z",
        "--no-color",
        "--no-renames",
        old,
        new,
    ]
    .map(str::to_owned)
    .to_vec();
    let pathspecs = keep.pathspecs();
    if !pathspecs.is_empty() {
        args.push("--".to_owned());
        args.extend(pathspecs);
    }
    args
}

fn new_objects_args(wanted: &[Start<'_>], known: &[Start<'_>]) -> Vec<String> {
    let mut args = vec!["rev-list".to_owned(), "--objects".to_owned()];
    args.extend(wanted.iter().map(|start| start.revision()));
    args.push("--not".to_owned());
    args.extend(known.iter().map(|start| start.revision()));
    args
}

fn history_changes_args(tip: &str, base: &str, keep: Changed<'_>) -> Vec<String> {
    let mut args = [
        "log",
        "--reverse",
        "--full-history",
        "--no-color",
        "--raw",
        "-z",
        "--no-renames",
        "--no-abbrev",
        "--format=%H",
        tip,
        "--not",
        base,
        "--",
    ]
    .map(str::to_owned)
    .to_vec();
    args.extend(keep.pathspecs());
    args
}

fn is_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Parses `-z --raw` output, skipping the commit IDs that `log` interleaves.
fn parse_raw_changes(output: &str) -> Result<Vec<TreeChange>> {
    let groups = parse_raw_groups(output)?;
    Ok(groups
        .into_iter()
        .flat_map(|(_, changes)| changes)
        .collect())
}

/// Parses `-z --raw` output into one group per commit ID that `log`
/// interleaves, each after that line of `log`. Output without commit IDs,
/// such as `diff-tree`, forms one group after an empty line.
fn parse_raw_groups(output: &str) -> Result<Vec<(String, Vec<TreeChange>)>> {
    let mut tokens = output.split('\0');
    let mut commits: Vec<(String, Vec<TreeChange>)> = Vec::new();
    while let Some(token) = tokens.next() {
        let token = token.trim_start_matches('\n');
        let Some(meta) = token.strip_prefix(':') else {
            if !token.is_empty() {
                commits.push((token.to_owned(), Vec::new()));
            }
            continue;
        };
        let fields = meta.split(' ').collect::<Vec<_>>();
        let [old_mode, new_mode, old_oid, new_oid, status] = fields.as_slice() else {
            return Err(Error::message(format!(
                "unexpected Git change record {meta:?}"
            )));
        };
        let path = tokens
            .next()
            .ok_or_else(|| Error::message("Git change record is missing its path"))?;
        let change = TreeChange {
            old_mode: (*old_mode).to_owned(),
            new_mode: (*new_mode).to_owned(),
            old_oid: (*old_oid).to_owned(),
            new_oid: (*new_oid).to_owned(),
            status: status.chars().next().unwrap_or('M'),
            path: path.to_owned(),
        };
        match commits.last_mut() {
            Some((_, changes)) => changes.push(change),
            None => commits.push((String::new(), vec![change])),
        }
    }
    Ok(commits)
}

fn command_detail(stderr: &str, fallback: &str) -> String {
    let detail = stderr.trim();
    if detail.is_empty() {
        fallback.to_owned()
    } else {
        detail.to_owned()
    }
}

/// The line in which Git says that it left out a ref it could not use
/// (`ignoring broken ref`, `ignoring dangling symref`, `ignoring ref with
/// broken name`). The wording is stable because Git runs with `LC_MESSAGES=C`.
fn skipped_ref_warning(stderr: &str) -> Option<&str> {
    stderr
        .lines()
        .find(|line| line.starts_with("warning: ignoring "))
}

/// Read one `ls-tree` record: `<mode> <kind> <oid>[ <size>]\t<path>`. With
/// sizes the column is padded, is `-` for trees and gitlinks, and is `BAD`
/// for a blob Git cannot read from the object store.
fn parse_tree_record(raw: &[u8], with_sizes: bool) -> Result<TreeRecord> {
    let malformed = || Error::message("unexpected Git tree entry");
    let separator = raw
        .iter()
        .position(|byte| *byte == b'\t')
        .ok_or_else(malformed)?;
    let header = std::str::from_utf8(&raw[..separator]).map_err(|_| malformed())?;
    let fields = header.split_ascii_whitespace().collect::<Vec<_>>();
    let (mode, kind, oid, size) = match (fields.as_slice(), with_sizes) {
        ([mode, kind, oid], false) => (mode, kind, oid, None),
        ([mode, kind, oid, "-" | "BAD"], true) => (mode, kind, oid, None),
        ([mode, kind, oid, size], true) => (
            mode,
            kind,
            oid,
            Some(size.parse().map_err(|_| malformed())?),
        ),
        _ => return Err(malformed()),
    };
    if !is_oid(oid) {
        return Err(malformed());
    }
    Ok(TreeRecord {
        path: raw[separator + 1..].to_vec(),
        mode: (*mode).to_owned(),
        kind: (*kind).to_owned(),
        oid: (*oid).to_owned(),
        size,
    })
}

/// Read `worktree list --porcelain -z`: blocks end with an empty field, and a
/// block without a path is not a checkout.
fn parse_worktrees(stdout: Vec<u8>, not_utf8: &str) -> Result<Vec<Worktree>> {
    let listing = String::from_utf8(stdout).map_err(|_| Error::message(not_utf8))?;
    Ok(listing
        .split("\0\0")
        .filter_map(|block| {
            let fields = block.split('\0').collect::<Vec<_>>();
            let path = fields
                .iter()
                .find_map(|field| field.strip_prefix("worktree "))?;
            Some(Worktree {
                path: PathBuf::from(path),
                branch: fields
                    .iter()
                    .find_map(|field| field.strip_prefix("branch refs/heads/"))
                    .map(str::to_owned),
                bare: fields.contains(&"bare"),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn raw_change_records_skip_interleaved_commit_ids() {
        let zero = "0".repeat(40);
        let one = "1".repeat(40);
        let two = "2".repeat(40);
        let output = format!(
            "{one}\0\n:000000 100644 {zero} {two} A\0T/a b.dvc\0:100644 000000 {two} {zero} D\0T/c.dvc\0{two}\0\n:100644 100644 {one} {two} M\0:odd/path.dvc\0"
        );
        let changes = parse_raw_changes(&output).unwrap();
        assert_eq!(changes.len(), 3);
        assert_eq!(
            changes[0],
            TreeChange {
                old_mode: "000000".to_owned(),
                new_mode: "100644".to_owned(),
                old_oid: zero.clone(),
                new_oid: two.clone(),
                status: 'A',
                path: "T/a b.dvc".to_owned(),
            }
        );
        assert_eq!(changes[1].status, 'D');
        assert_eq!(changes[1].old_oid, two);
        assert_eq!(changes[1].new_mode, "000000");
        assert_eq!(changes[1].new_oid, zero);
        assert_eq!(changes[2].path, ":odd/path.dvc");
        let commits = parse_raw_groups(&output).unwrap();
        let paths = |changes: &[TreeChange]| -> Vec<String> {
            changes.iter().map(|change| change.path.clone()).collect()
        };
        assert_eq!(
            commits
                .iter()
                .map(|(commit, changes)| (commit.as_str(), paths(changes)))
                .collect::<Vec<_>>(),
            vec![
                (
                    one.as_str(),
                    vec!["T/a b.dvc".to_owned(), "T/c.dvc".to_owned()]
                ),
                (two.as_str(), vec![":odd/path.dvc".to_owned()])
            ]
        );
        let diff = format!(
            ":100644 100644 {one} {two} M\0T/a.dvc\0:100644 000000 {two} {zero} D\0T/b.dvc\0"
        );
        let groups = parse_raw_groups(&diff).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!((groups[0].0.as_str(), groups[0].1.len()), ("", 2));
        assert!(parse_raw_groups("").unwrap().is_empty());
        assert!(parse_raw_changes(":100644 100644 x\0path\0").is_err());
        assert!(parse_raw_changes(&format!(":100644 100644 {one} {two} M")).is_err());
    }

    /// Where the trees are loose files the library lists the objects of
    /// a large tree slower than `git rev-list` does, and nothing bounds
    /// that case.
    #[test]
    fn the_listing_of_new_objects_stays_with_git_by_default() {
        assert!(!MOVED.contains(&Helper::NewObjects));
    }

    #[test]
    fn changed_paths_asks_git_for_names_without_renames() {
        assert_eq!(
            changed_paths_args("old", "new"),
            [
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                "old",
                "new",
                "--"
            ]
        );
    }

    #[test]
    fn tree_changes_asks_git_for_raw_records_of_each_selection() {
        let head = [
            "diff-tree",
            "-r",
            "-z",
            "--no-color",
            "--no-renames",
            "old",
            "new",
        ];
        assert_eq!(tree_changes_args("old", "new", Changed::All), head);
        assert_eq!(
            tree_changes_args("old", "new", Changed::Ending(&[".dvc", ".wm-storage.json"])),
            [&head[..], &["--", "*.dvc", "*.wm-storage.json"]].concat()
        );
        assert_eq!(
            tree_changes_args("old", "new", Changed::Named(".workspace-mgr-archive.json")),
            [&head[..], &["--", ":(glob)**/.workspace-mgr-archive.json"]].concat()
        );
    }

    #[test]
    fn new_objects_asks_git_for_each_form_of_start_in_the_given_order() {
        assert_eq!(
            new_objects_args(
                &[Start::Commit("target")],
                &[Start::Commit("base"), Start::TreeOf("base")]
            ),
            [
                "rev-list",
                "--objects",
                "target",
                "--not",
                "base",
                "base^{tree}"
            ]
        );
        assert_eq!(
            new_objects_args(
                &[Start::Tree("projected")],
                &[
                    Start::TreeOf("target"),
                    Start::Commit("base"),
                    Start::TreeOf("base")
                ]
            ),
            [
                "rev-list",
                "--objects",
                "projected",
                "--not",
                "target^{tree}",
                "base",
                "base^{tree}"
            ]
        );
        assert_eq!(
            new_objects_args(&[], &[]),
            ["rev-list", "--objects", "--not"]
        );
    }

    #[test]
    fn history_changes_asks_git_for_the_full_history_of_each_selection() {
        let head = [
            "log",
            "--reverse",
            "--full-history",
            "--no-color",
            "--raw",
            "-z",
            "--no-renames",
            "--no-abbrev",
            "--format=%H",
            "tip",
            "--not",
            "base",
            "--",
        ];
        assert_eq!(
            history_changes_args(
                "tip",
                "base",
                Changed::Ending(&[".dvc", ".wm-storage.json"])
            ),
            [&head[..], &["*.dvc", "*.wm-storage.json"]].concat()
        );
        assert_eq!(
            history_changes_args("tip", "base", Changed::Named("name")),
            [&head[..], &[":(glob)**/name"]].concat()
        );
        assert_eq!(history_changes_args("tip", "base", Changed::All), head);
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
                .contains("unexpected Git blob header")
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
    fn blob_batch_decoder_rejects_malformed_truncated_or_extra_records() {
        let oid = "a".repeat(40);
        for raw in [
            format!("{oid} tree 0\n\n"),
            format!("{oid} missing\n"),
            format!("{} blob 0\n\n", "b".repeat(40)),
            format!("{oid} blob nope\n"),
            format!("{oid} blob 2\nab!"),
            format!("{oid} blob 2\na"),
            format!("{oid} blob 0\n\n{oid} blob 0\n\n"),
            String::new(),
        ] {
            let mut decoder = BlobBatchDecoder::new(&[&oid]);
            let result = decoder
                .feed(raw.as_bytes(), &mut |_, _| Ok(()))
                .and_then(|()| decoder.finish());
            assert!(result.is_err(), "accepted malformed reply {raw:?}");
        }
        let mut decoder = BlobBatchDecoder::new(&[&oid]);
        let raw = format!("{oid} blob 4\n");
        let mut seen = Vec::new();
        for chunk in [raw.as_bytes(), &[0, b'\n', 255], &[1, b'\n']] {
            decoder
                .feed(chunk, &mut |_, content| {
                    seen.push(content.to_vec());
                    Ok(())
                })
                .unwrap();
        }
        decoder.finish().unwrap();
        assert_eq!(seen, [vec![0, b'\n', 255, 1]]);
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

    /// [`rerun_with`] in processes that inherit no `GIT_` variable and no
    /// backend choice and find no configuration of a user, so the outcome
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
                    if inherited.starts_with("GIT_") || inherited == BACKEND_VARIABLE {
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
                    ("refs/heads/garbage", "ignoring broken ref"),
                    ("refs/heads/dangling", "ignoring dangling symref"),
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
                for (reference, warning) in [
                    (
                        "refs/heads/garbage",
                        "warning: ignoring broken ref refs/heads/garbage",
                    ),
                    (
                        "refs/heads/dangling",
                        "warning: ignoring dangling symref refs/heads/dangling",
                    ),
                ] {
                    assert_eq!(
                        repo.optional_oid(reference).unwrap_err().to_string(),
                        format!("failed to resolve {reference}: {warning}")
                    );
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
                assert!(error.contains("warning: ignoring "), "{error}");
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
                        assert_eq!(
                            repo.refs_under(prefix, peel_tags).unwrap(),
                            listed(repo, prefix, peel_tags),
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
                // Git peels a tag of a tag to the commit; releases before
                // that change stop at the inner tag.
                let nested = tags[1].peeled.as_ref().unwrap();
                assert!(
                    nested == &fixture.second || nested == &fixture.v1,
                    "{nested}"
                );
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
                    (first, second, Some(true), Some(Some(first))),
                    (second, first, Some(false), Some(Some(first))),
                    (second, second, Some(true), Some(Some(second))),
                    (orphan, second, Some(false), Some(None)),
                    (second, orphan, Some(false), Some(None)),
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
                    let merge_base = repo.merge_base(one, two);
                    assert_eq!(merge_base.as_ref().ok().map(Option::as_ref), base, "{case}");
                    assert_eq!(
                        merge_base.as_ref().ok().cloned(),
                        answer(repo, &["merge-base", one, two]),
                        "{case}"
                    );
                    if ancestor.is_none() {
                        let stderr = repo
                            .run_unchecked(["merge-base", "--is-ancestor", one, two])
                            .unwrap()
                            .stderr;
                        assert_eq!(
                            untraced(&is_ancestor.unwrap_err().to_string()),
                            untraced(stderr.trim())
                        );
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

            // Two absent prefixes long enough to split the request into
            // separate Git calls, each of which lists `d/sub/g.txt`.
            let filler = |name: &str| format!("{name}/{}", "x".repeat(60 * 1024));
            let split = vec![
                "d".to_owned(),
                filler("one"),
                filler("two"),
                "d/sub".to_owned(),
                "a.txt".to_owned(),
            ];
            let literal = split
                .iter()
                .map(|path| format!(":(literal){path}"))
                .collect::<Vec<_>>();
            assert!(pathspec_batches(&literal).len() > 1);
            assert_eq!(
                names(&repo.list_tree("HEAD", &split, false, false).unwrap()),
                ["d/f.txt", "d/sub/g.txt", "a.txt"]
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
        fn malformed_tree_records_are_refused() {
            let oid = "a".repeat(40);
            let record = |text: &str, sizes| parse_tree_record(text.as_bytes(), sizes);
            assert!(record(&format!("100644 blob {oid}\tname"), false).is_ok());
            assert_eq!(
                record(&format!("100644 blob {oid}      12\tname"), true)
                    .unwrap()
                    .size,
                Some(12)
            );
            assert_eq!(
                record(&format!("100644 blob {oid}     BAD\tname"), true)
                    .unwrap()
                    .size,
                None
            );
            for (text, sizes) in [
                (format!("100644 blob {oid} name"), false),
                (format!("100644 blob {oid}\tname"), true),
                (format!("100644 blob {oid} 12\tname"), false),
                (format!("100644 blob {oid} twelve\tname"), true),
                (format!("100644 blob {oid} bad\tname"), true),
                (format!("100644 blob {oid} BAD\tname"), false),
                ("100644 blob short\tname".to_owned(), false),
                (format!("blob {oid}\tname"), false),
            ] {
                assert!(record(&text, sizes).is_err(), "{text:?}");
            }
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

        /// The wordings of every Git release, whichever one runs the tests.
        #[test]
        fn no_repository_is_read_from_each_wording_git_has_used() {
            for absent in [
                "fatal: not a git repository (or any of the parent directories): .git",
                "fatal: not a git repository: (null)",
                "fatal: not a git repository: /base/orphaned/.git",
                "fatal: gitfile does not point to a valid repository: /base/orphaned/.git",
                "fatal: this operation must be run in a work tree",
            ] {
                assert!(says_no_repository(absent), "{absent}");
            }
            for broken in [
                "fatal: invalid gitfile format: /base/garbage/.git",
                "fatal: no path in gitfile: /base/garbage/.git",
                "fatal: error opening '/base/locked/.git': Permission denied",
                "fatal: Expected git repo version <= 1, found 99",
                "",
            ] {
                assert!(!says_no_repository(broken), "{broken}");
            }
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
                assert!(!output.stderr.trim().is_empty());
                assert_eq!(
                    untraced(&GitRepo::discover(broken).unwrap_err().to_string()),
                    untraced(&format!(
                        "cannot open the Git repository at {}: {}",
                        broken.display(),
                        output.stderr.trim()
                    ))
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
            assert_eq!(
                parse_worktrees(b"worktree /a\xff\0bare\0\0".to_vec(), WORKTREES_NOT_UTF8)
                    .unwrap_err()
                    .to_string(),
                "Git worktree paths are not UTF-8"
            );
            assert_eq!(
                parse_worktrees(b"HEAD 0\0detached\0\0".to_vec(), WORKTREES_NOT_UTF8).unwrap(),
                []
            );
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
        fn ignore_rules_reports_a_refusal_of_git_as_an_error() {
            for format in FORMATS {
                let stage = Stage::with_rules(format);
                let failure = "cannot resolve the rules";
                let refused = |paths: &[&[u8]]| {
                    let error = stage
                        .repo
                        .ignore_rules(paths, failure)
                        .expect_err("git refuses")
                        .to_string();
                    let reason = error
                        .strip_prefix("cannot resolve the rules: ")
                        .unwrap_or_else(|| panic!("{error}"));
                    assert!(reason.starts_with("fatal: "), "{error}");
                    error
                };
                let outside = refused(&[b"a.log", b"../x"]);
                assert!(outside.contains("is outside repository"), "{outside}");
                #[cfg(unix)]
                {
                    fs::create_dir(stage.repo.root.join("real")).unwrap();
                    std::os::unix::fs::symlink("real", stage.repo.root.join("link")).unwrap();
                    let beyond = refused(&[b"link/x", b"a.log"]);
                    assert!(beyond.contains("beyond a symbolic link"), "{beyond}");
                    // The link itself is a path like any other.
                    assert_eq!(stage.rules(&[b"link"]), [None]);
                }
                let exclude = stage.repo.root.join(".git/info/exclude");
                fs::remove_file(&exclude).unwrap();
                fs::create_dir(&exclude).unwrap();
                refused(&[b"plain.txt"]);
                refused(&[b"a.log"]);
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
                assert!(error.starts_with("cannot ask: fatal: "), "{error}");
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
                    error.starts_with("cannot validate Git ignore rules: fatal: "),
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

                let exclude = stage.repo.root.join(".git/info/exclude");
                fs::remove_file(&exclude).unwrap();
                fs::create_dir(&exclude).unwrap();
                let raw = stage
                    .repo
                    .run_unchecked(["check-ignore", "--no-index", "other.log"])
                    .unwrap();
                assert_eq!(raw.code, 128, "{raw:?}");
                assert!(!stage.repo.ignores_unindexed("other.log").unwrap());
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
        use std::time::Duration;

        const FORMATS: [&str; 2] = ["sha1", "sha256"];
        /// More than any answer of a local remote takes on a loaded machine.
        const AMPLE: Duration = Duration::from_secs(120);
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
                            outcome(repo.remote_refs(None, remote, patterns)),
                            expected,
                            "{case}"
                        );
                        assert_eq!(
                            outcome(repo.remote_refs(Some(AMPLE), remote, patterns)),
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
                assert_eq!(
                    repo.remote_refs(None, "origin", &["refs/tags/v1"]).unwrap(),
                    v1
                );
                assert_eq!(
                    repo.remote_refs(None, "origin", &["refs/heads/absent"])
                        .unwrap(),
                    ""
                );
                assert_eq!(
                    repo.remote_refs(None, "origin", &["refs/heads/main"])
                        .unwrap(),
                    format!("{main}\trefs/heads/main\n{main}\trefs/heads/x/refs/heads/main\n")
                );
                let tags = repo.remote_refs(None, "origin", &["refs/tags/*"]).unwrap();
                let tags = GitRepo::ref_rows(&tags, "invalid")
                    .collect::<Result<Vec<_>>>()
                    .unwrap();
                assert_eq!(tags.len(), 2, "{tags:?}");
                assert_eq!(tags[0], (main.as_str(), "refs/tags/v1"));
                assert_eq!(tags[1].1, "refs/tags/v2");
                assert_eq!(repo.remote_refs(None, "empty", &[]).unwrap(), "");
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
                for limit in [None, Some(AMPLE)] {
                    let case = format!("{format} {limit:?}");
                    let stage = Stage::new(format);
                    let repo = &stage.repo;
                    let origin = stage.origin();
                    repo.fetch_mirror(limit, "origin", &MIRROR).unwrap();
                    let copied = mirrored(repo, "refs/mirror");
                    assert_eq!(copied, mirrored(&origin, "refs"), "{case}");
                    assert_eq!(copied.lines().count(), 4, "{case}: {copied}");
                    // Git also updates the tracking refs of the branches,
                    // as the fetch refspec of the remote has it.
                    assert_eq!(stage.refs().lines().count(), 6, "{case}");
                    stage.wrote_no_fetch_head();

                    origin.run(["update-ref", "-d", "refs/tags/v2"]).unwrap();
                    origin
                        .run(["update-ref", "-d", "refs/heads/x/refs/heads/main"])
                        .unwrap();
                    repo.fetch_mirror(limit, "origin", &MIRROR).unwrap();
                    let copied = mirrored(repo, "refs/mirror");
                    assert_eq!(copied, mirrored(&origin, "refs"), "{case}");
                    assert_eq!(
                        copied,
                        format!("{0} heads/main\n{0} tags/v1\n", stage.main),
                        "{case}"
                    );

                    // A pattern that matches nothing on a remote that has
                    // refs is no failure.
                    let before = stage.refs();
                    let notes = ["+refs/notes/*:refs/mirror-notes/*"];
                    repo.fetch_mirror(limit, "origin", &notes).unwrap();
                    assert_eq!(stage.refs(), before, "{case}");
                    stage.wrote_no_fetch_head();
                }
            }
        }

        #[test]
        fn fetch_mirror_ends_as_the_argument_list_of_its_callers_did() {
            if !alone!() {
                return;
            }
            for format in FORMATS {
                for limit in [None, Some(AMPLE)] {
                    let stage = Stage::new(format);
                    let repo = &stage.repo;
                    repo.fetch_mirror(limit, "origin", &MIRROR).unwrap();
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
                            outcome(repo.fetch_mirror(limit, remote, &MIRROR)),
                            expected,
                            "{format} {limit:?} {remote}"
                        );
                        assert_eq!(mirrored(repo, "refs/mirror"), filled);
                    }
                    // A remote that answers without a ref leaves no copy.
                    repo.fetch_mirror(limit, "empty", &MIRROR).unwrap();
                    assert_eq!(mirrored(repo, "refs/mirror"), "", "{format} {limit:?}");
                    stage.wrote_no_fetch_head();
                }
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
            let script = script.to_str().unwrap();
            stage
                .repo
                .run(["config", "remote.origin.uploadpack", script])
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
        fn a_remote_that_never_answers_is_stopped_at_the_limit() {
            if !alone!() {
                return;
            }
            let short = Duration::from_millis(1500);
            let stage = Stage::new("sha1");
            let repo = &stage.repo;
            repo.fetch_mirror(None, "origin", &MIRROR).unwrap();
            let filled = stage.refs();
            let pids = hang(&stage);
            let listing = repo.remote_refs(Some(short), "origin", &["refs/heads/main"]);
            let fetch = repo.fetch_mirror(Some(short), "origin", &MIRROR);
            let started = end(&pids);
            match listing {
                Err(Error::Stopped {
                    command, seconds, ..
                }) => assert_eq!((command.as_str(), seconds), ("git ls-remote", 1)),
                other => panic!("{other:?}"),
            }
            match fetch {
                Err(Error::Stopped {
                    command, seconds, ..
                }) => assert_eq!((command.as_str(), seconds), ("git fetch", 1)),
                other => panic!("{other:?}"),
            }
            // A stand-in that a loaded machine had not started yet never is.
            assert!(started <= 2);
            assert_eq!(stage.refs(), filled);
            stage.wrote_no_fetch_head();
        }
    }

    /// Worker threads share one `GitRepo` and clone it freely.
    #[test]
    fn a_repository_handle_can_be_shared_between_threads() {
        fn shared<T: Clone + Send + Sync>() {}
        shared::<GitRepo>();
    }

    /// Local read-only Git queries live behind `GitRepo`, so the backend can
    /// change in this file alone, and so do the commands that read from a
    /// remote, which all stay on `git`. This scan fails when production code
    /// in another file names one of those commands again. Pushes are not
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
            // Reads a private index, not the object store.
            (
                "storage.rs",
                "\"rev-parse\"",
                "[\"rev-parse\", &format!(\":{}\", entry.path)]",
            ),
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
            for (position, (number, line)) in lines.iter().enumerate() {
                for query in QUERIES.iter().chain(NETWORK_READS) {
                    let allowed = ALLOWED.iter().any(|(allowed, name, call)| {
                        *allowed == file && name == query && line.contains(call)
                    });
                    if line.contains(query) && !allowed {
                        found.push(format!("src/{file}:{number}: {query}"));
                    }
                }
                let listing = line.contains("\"worktree\"")
                    && (line.contains("\"list\"")
                        || lines
                            .get(position + 1)
                            .is_some_and(|(_, next)| next.contains("\"list\"")));
                if listing {
                    found.push(format!("src/{file}:{number}: \"worktree\" \"list\""));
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
            assert_eq!(features, ["sha1", "sha256", "revision"]);
            assert!(plain, "gix is built without its default features");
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

        /// The library's types stay in one file, tests included, so the
        /// library can be replaced or dropped there.
        #[test]
        fn the_git_library_is_named_in_one_file_only() {
            let directory = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
            let mut files = Vec::new();
            sources(directory, &mut files);
            assert!(
                files.len() > 50,
                "scanned only {} source files",
                files.len()
            );
            let library = directory.join("git/library.rs");
            assert!(files.contains(&library));
            let named = concat!("gix", "::");
            let found: Vec<_> = files
                .iter()
                .filter(|path| **path != library)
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
            let library = concat!(env!("CARGO_MANIFEST_DIR"), "/src/git/library.rs");
            let source = fs::read_to_string(library).unwrap();
            for kept in [
                concat!("ThreadSafe", "Repository"),
                concat!("into", "_sync"),
                concat!("thread", "_local!"),
            ] {
                assert!(!source.contains(kept), "{kept} in {library}");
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
                    "src/storage.rs:4: \"worktree\" \"list\"",
                    "src/storage.rs:12: \"merge-base\"",
                    "src/storage.rs:27: \"show\"",
                    "src/storage.rs:39: \"for-each-ref\"",
                    "src/storage.rs:46: \"rev-parse\"",
                    "src/storage.rs:47: \"show\"",
                    "src/storage.rs:48: \"diff-tree\"",
                    "src/storage.rs:49: \"rev-list\"",
                    "src/storage.rs:50: \"log\"",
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
