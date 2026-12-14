//! The commands that write refs and objects, run once with every query sent
//! to `git` and once with the Git library asked first: what they print and
//! what they leave in the repositories has to be the same.

#![cfg(all(unix, feature = "test-storage"))]

mod common;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::binary_command;
use sha2::{Digest, Sha256};

/// `library` asks the library first for every query it has a body for,
/// `auto` is what a user gets.
const BACKENDS: [&str; 3] = ["git", "library", "auto"];
/// The `git` process that stores an object given on its input.
const STORED: [&str; 3] = ["hash-object", "-w", "--stdin"];
/// For the longer scenarios.
const TWO: [&str; 2] = ["git", "library"];
/// The date of every commit the fixtures make, far from the time of a run.
const FIXED: &str = "1700000000 +0000";

#[derive(Clone, Copy, PartialEq)]
enum Home {
    /// No configuration of a user; the identity comes from the environment.
    Empty,
    /// A user's configuration with settings the library leaves to `git`.
    Foreign,
}

/// One run of a scenario. Every run works below the same path, so nothing
/// that holds a path differs between the runs.
struct Run {
    base: PathBuf,
    root: PathBuf,
    backend: &'static str,
    format: &'static str,
    home: Home,
    started: u64,
    said: RefCell<Vec<String>>,
}

impl Run {
    fn environment(&self, command: &mut Command) {
        for (name, _) in std::env::vars_os() {
            let inherited = name.to_string_lossy();
            if inherited.starts_with("GIT_") || inherited == "WORKSPACE_MGR_GIT_BACKEND" {
                command.env_remove(&name);
            }
        }
        let home = match self.home {
            Home::Empty => self.base.join("home-empty"),
            Home::Foreign => self.base.join("home-foreign"),
        };
        command
            .env("XDG_CONFIG_HOME", home.join("none"))
            .env("HOME", home)
            .env("TZ", "UTC")
            .env("LC_ALL", "C");
        if self.home == Home::Empty {
            command
                .env("GIT_AUTHOR_NAME", "Twin Author")
                .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
                .env("GIT_COMMITTER_NAME", "Twin Committer")
                .env("GIT_COMMITTER_EMAIL", "committer@example.invalid");
        }
    }

    fn git_output(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut command = Command::new("git");
        self.environment(&mut command);
        command
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_DATE", FIXED)
            .env("GIT_COMMITTER_DATE", FIXED)
            .output()
            .expect("run git")
    }

    /// Runs `git` for the fixture, with the fixed date.
    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let output = self.git_output(cwd, args);
        assert!(
            output.status.success(),
            "git {args:?} failed in {}\n{}",
            cwd.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn command(&self, cwd: &Path, args: &[&str], more: &[(&str, &str)]) -> Output {
        let mut command = binary_command();
        self.environment(&mut command);
        if self.backend != "auto" {
            command.env("WORKSPACE_MGR_GIT_BACKEND", self.backend);
        }
        command
            .args(args)
            .current_dir(cwd)
            .env("WORKSPACE_MGR_FORMAT", "json")
            .env("GIT_TRACE2_EVENT", self.trace(self.said.borrow().len()))
            .envs(more.iter().copied())
            .output()
            .expect("run workspace-mgr")
    }

    /// Runs workspace-mgr with the backend of this run and notes what it
    /// printed and how it ended.
    fn workspace_with(&self, cwd: &Path, args: &[&str], more: &[(&str, &str)]) -> Output {
        let output = self.command(cwd, args, more);
        self.said.borrow_mut().push(format!(
            "{args:?}\nexit {:?}\nstdout:\n{}stderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
        output
    }

    fn workspace(&self, cwd: &Path, args: &[&str]) -> serde_json::Value {
        let output = self.workspace_with(cwd, args, &[]);
        assert!(
            output.status.success(),
            "{} run: {args:?} failed\n{}",
            self.backend,
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("JSON output")
    }

    /// A command that has to be refused; its error text.
    fn refused(&self, cwd: &Path, args: &[&str], more: &[(&str, &str)]) -> String {
        let output = self.workspace_with(cwd, args, more);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{} run: {args:?}\n{}",
            self.backend,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// Where Git notes the processes one command of this run starts.
    fn trace(&self, step: usize) -> PathBuf {
        self.base.join(format!("trace-{}-{step:02}", self.backend))
    }

    fn init(&self, name: &str, bare: bool) -> PathBuf {
        let path = self.path(name);
        let format = format!("--object-format={}", self.format);
        let mut args = vec!["init", "-q", "-b", "main", &format];
        if bare {
            args.push("--bare");
        }
        args.push(path.to_str().unwrap());
        self.git(&self.root, &args);
        path
    }

    fn settle(&self, repo: &Path) {
        for (key, value) in [
            ("commit.gpgsign", "false"),
            ("gc.auto", "0"),
            ("maintenance.auto", "false"),
        ] {
            self.git(repo, &["config", key, value]);
        }
    }

    /// A bare `remote.git`, a `seed` checkout that pushed one commit to
    /// it, and after [`Self::clone_shared`] the checkout `shared`.
    fn fixture(&self) -> (PathBuf, PathBuf) {
        let remote = self.init("remote.git", true);
        let seed = self.init("seed", false);
        self.settle(&seed);
        std::fs::write(seed.join("README.md"), "base\n").unwrap();
        self.git(&seed, &["add", "README.md"]);
        self.git(&seed, &["commit", "-q", "-m", "Initial main"]);
        self.git(
            &seed,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        self.git(&seed, &["push", "-q", "-u", "origin", "main"]);
        (remote, seed)
    }

    fn commit_seed(&self, message: &str) {
        let seed = self.path("seed");
        self.git(&seed, &["add", "-A"]);
        self.git(&seed, &["commit", "-q", "-m", message]);
        self.git(&seed, &["push", "-q", "origin", "main"]);
    }

    fn clone_shared(&self) -> PathBuf {
        let shared = self.path("shared");
        let remote = self.path("remote.git");
        self.git(
            &self.root,
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                shared.to_str().unwrap(),
            ],
        );
        self.settle(&shared);
        shared
    }

    /// A managed repository with its shared checkout.
    fn managed(&self) -> PathBuf {
        let (_, seed) = self.fixture();
        self.workspace(&seed, &["manage"]);
        self.commit_seed("Add workspace policy");
        self.clone_shared()
    }

    /// The commits this run made at the time it ran, each under a name
    /// that does not depend on that time: its tree, its parents by such
    /// names, who made it and its message.
    fn commits(&self, repo: &Path) -> BTreeMap<String, String> {
        let listed = self.git(repo, &["cat-file", "--batch-all-objects", "--batch-check"]);
        let ids: Vec<&str> = listed
            .lines()
            .filter(|line| line.contains(" commit "))
            .filter_map(|line| line.split(' ').next())
            .collect();
        let mut raw = BTreeMap::new();
        for id in &ids {
            raw.insert(
                (*id).to_owned(),
                self.git(repo, &["cat-file", "commit", id]),
            );
        }
        let mut names = BTreeMap::new();
        for id in ids {
            self.name_commit(id, &raw, &mut names);
        }
        names.retain(|id, name| id != name);
        names
    }

    fn name_commit(
        &self,
        id: &str,
        raw: &BTreeMap<String, String>,
        names: &mut BTreeMap<String, String>,
    ) -> String {
        if let Some(name) = names.get(id) {
            return name.clone();
        }
        let Some(text) = raw.get(id) else {
            return id.to_owned();
        };
        let (head, message) = text.split_once("\n\n").unwrap_or((text, ""));
        let mut timed = false;
        let mut stable = String::new();
        for line in head.lines() {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "parent" => {
                    stable.push_str(&format!("parent {}\n", self.name_commit(value, raw, names)))
                }
                "author" | "committer" => {
                    let mut parts = value.rsplitn(3, ' ');
                    let zone = parts.next().unwrap_or_default();
                    let seconds: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    let who = parts.next().unwrap_or_default();
                    if seconds >= self.started {
                        timed = true;
                        stable.push_str(&format!("{key} {who} T {zone}\n"));
                    } else {
                        stable.push_str(&format!("{line}\n"));
                    }
                }
                _ => stable.push_str(&format!("{line}\n")),
            }
        }
        let depends = timed || stable.contains("parent commit-");
        let name = if depends {
            let mut message = message.to_owned();
            for (other, name) in names.iter() {
                message = message.replace(other, name);
            }
            let digest = Sha256::digest(format!("{stable}\n{message}").as_bytes());
            let hex: String = digest
                .iter()
                .take(8)
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("commit-{hex}")
        } else {
            id.to_owned()
        };
        names.insert(id.to_owned(), name.clone());
        name
    }

    /// The seconds of a reflog line written during this run, replaced.
    fn untimed(&self, line: &str) -> String {
        let (head, message) = match line.split_once('\t') {
            Some((head, message)) => (head, Some(message)),
            None => (line, None),
        };
        let mut parts: Vec<&str> = head.rsplitn(3, ' ').collect();
        parts.reverse();
        let head = match parts.as_slice() {
            [who, seconds, zone]
                if seconds
                    .parse::<u64>()
                    .is_ok_and(|seconds| seconds >= self.started) =>
            {
                format!("{who} T {zone}")
            }
            _ => head.to_owned(),
        };
        match message {
            Some(message) => format!("{head}\t{message}"),
            None => head,
        }
    }

    fn files_below(directory: &Path, found: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                Self::files_below(&path, found);
            } else {
                found.push(path);
            }
        }
    }

    /// What the run left in one repository, by what it is.
    fn state_of(&self, name: &str, state: &mut BTreeMap<String, String>) {
        let repo = self.path(name);
        if !repo.exists() {
            return;
        }
        let git_dir = PathBuf::from(self.git(&repo, &["rev-parse", "--absolute-git-dir"]).trim());
        let commits = self.commits(&repo);
        let stable = |text: &str| {
            let mut text = text.to_owned();
            for (id, name) in &commits {
                text = text.replace(id, name);
            }
            text
        };
        let mut note = |key: &str, value: String| {
            state.insert(format!("{name}: {key}"), stable(&value));
        };
        note(
            "refs",
            self.git(
                &repo,
                &[
                    "for-each-ref",
                    "--format=%(refname) %(objectname) %(objecttype) %(symref)",
                ],
            ),
        );
        let mut objects: Vec<String> =
            stable(&self.git(&repo, &["cat-file", "--batch-all-objects", "--batch-check"]))
                .lines()
                .map(|line| match line.split_once(" commit ") {
                    // The size of a commit depends on the digits of its time.
                    Some((commit, _)) if commit.starts_with("commit-") => {
                        format!("{commit} commit")
                    }
                    _ => line.to_owned(),
                })
                .collect();
        objects.sort();
        note("objects", objects.join("\n"));
        for (id, commit) in &commits {
            let tree = self.git(&repo, &["rev-parse", &format!("{id}^{{tree}}")]);
            let message = self.git(
                &repo,
                &["log", "-1", "--format=%an <%ae>%n%cn <%ce>%n%B", id],
            );
            note(commit, format!("tree {tree}{message}"));
        }
        let mut files = Vec::new();
        Self::files_below(&git_dir, &mut files);
        files.sort();
        let mut left = Vec::new();
        for file in files {
            let inside = file
                .strip_prefix(&git_dir)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let last = file.file_name().unwrap().to_string_lossy().into_owned();
            let object_scrap = inside.starts_with("objects/")
                && (last.starts_with(".tmp") || last.starts_with("tmp_"));
            if last.ends_with(".lock") || object_scrap {
                left.push(inside);
            } else if inside == "packed-refs"
                || inside == "HEAD"
                || inside.ends_with("/HEAD") && inside.starts_with("worktrees/")
            {
                note(
                    &inside,
                    String::from_utf8_lossy(&std::fs::read(&file).unwrap()).into_owned(),
                );
            } else if inside.starts_with("logs/") || inside.contains("/logs/") {
                let lines: Vec<String> = String::from_utf8_lossy(&std::fs::read(&file).unwrap())
                    .lines()
                    .map(|line| self.untimed(line))
                    .collect();
                note(&inside, lines.join("\n"));
            }
        }
        note("left over", left.join("\n"));
        if self
            .git(&repo, &["rev-parse", "--is-bare-repository"])
            .trim()
            == "false"
        {
            note("index", self.git(&repo, &["ls-files", "--stage"]));
            note("status", self.git(&repo, &["status", "--porcelain"]));
        }
    }

    /// Everything that is compared between the runs.
    fn state(&self) -> BTreeMap<String, String> {
        let mut state = BTreeMap::new();
        let mut names: Vec<String> = std::fs::read_dir(&self.root)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry.path().join("HEAD").exists() || entry.path().join(".git").exists()
            })
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        let mut every = BTreeMap::new();
        for name in &names {
            self.state_of(name, &mut state);
            every.extend(self.commits(&self.path(name)));
        }
        for (step, said) in self.said.borrow().iter().enumerate() {
            let mut said = said.clone();
            for (id, name) in &every {
                said = said.replace(id, name);
            }
            state.insert(format!("command {step:02}"), said);
        }
        state
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn foreign_home(home: &Path) {
    let hooks = home.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(home.join("more.config"), "[core]\n\tabbrev = 12\n").unwrap();
    std::fs::write(
        home.join(".gitconfig"),
        format!(
            "[core]\n\thooksPath = {}\n\tlogAllRefUpdates = false\n\tfsync = all\n\
             [url \"x\"]\n\tinsteadOf = y\n\
             [user]\n\tname = \"  Spaced Name  \"\n\temail = spaced@example.invalid\n\
             [includeIf \"gitdir:/\"]\n\tpath = more.config\n",
            hooks.display()
        ),
    )
    .unwrap();
}

/// Runs `scenario` once per backend choice and asserts that the runs said
/// and left the same. Gives the state of the `git` run.
fn compare(format: &'static str, home: Home, scenario: impl Fn(&Run)) -> Compared {
    compare_under(&BACKENDS, format, home, scenario)
}

/// [`compare`] for the backend choices named, the first of which is `git`.
fn compare_under(
    backends: &[&'static str],
    format: &'static str,
    home: Home,
    scenario: impl Fn(&Run),
) -> Compared {
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path().canonicalize().unwrap();
    std::fs::create_dir(base.join("home-empty")).unwrap();
    foreign_home(&base.join("home-foreign"));
    let mut states = Vec::new();
    let mut started = Vec::new();
    for backend in backends.iter().copied() {
        let root = base.join("w");
        std::fs::create_dir(&root).unwrap();
        let run = Run {
            base: base.clone(),
            root: root.clone(),
            backend,
            format,
            home,
            started: now(),
            said: RefCell::default(),
        };
        scenario(&run);
        states.push(run.state());
        let steps = run.said.borrow().len();
        let commands = (0..steps).map(|step| started_by(&run.trace(step)));
        started.push((backend, commands.collect()));
        // The next run works below the same path.
        std::fs::rename(&root, base.join(format!("done-{backend}"))).unwrap();
    }
    let git = states.remove(0);
    for (backend, state) in backends[1..].iter().zip(states) {
        let keys: std::collections::BTreeSet<&String> = git.keys().chain(state.keys()).collect();
        let differing: Vec<String> = keys
            .into_iter()
            .filter(|key| git.get(*key) != state.get(*key))
            .map(|key| {
                format!(
                    "== {key}\n-- git\n{}\n-- {backend}\n{}",
                    git.get(key).map_or("(none)", String::as_str),
                    state.get(key).map_or("(none)", String::as_str)
                )
            })
            .collect();
        assert!(
            differing.is_empty(),
            "the {backend} run differs from the git run:\n{}",
            differing.join("\n")
        );
    }
    for (key, value) in &git {
        if key.ends_with(": left over") {
            assert_eq!(value, "", "{key}");
        }
    }
    Compared {
        state: git,
        started,
    }
}

/// The arguments of the `git` processes one command started.
type Started = Vec<Vec<String>>;

/// What the runs agreed on, and the `git` processes each command of each
/// run started.
struct Compared {
    state: BTreeMap<String, String>,
    started: Vec<(&'static str, Vec<Started>)>,
}

impl Compared {
    /// How many `git` processes of each run had all of `words` among
    /// their arguments, in the order the runs were made.
    fn counts(&self, words: &[&str]) -> Vec<usize> {
        let each = self.each(words);
        each.iter().map(|run| run.iter().sum()).collect()
    }

    /// [`Self::counts`] for every command of each run.
    fn each(&self, words: &[&str]) -> Vec<Vec<usize>> {
        let asked =
            |argv: &&Vec<String>| words.iter().all(|word| argv.contains(&(*word).to_owned()));
        let count = |started: &Started| started.iter().filter(asked).count();
        self.started
            .iter()
            .map(|(_, commands)| commands.iter().map(count).collect())
            .collect()
    }

    /// The `git` processes each command of the run `backend` started, by
    /// subcommand.
    fn by_subcommand(&self, backend: &str) -> Vec<BTreeMap<String, usize>> {
        let (_, commands) = (self.started.iter())
            .find(|(name, _)| *name == backend)
            .unwrap();
        let count = |started: &Started| {
            let mut counts = BTreeMap::new();
            for argv in started {
                *counts.entry(subcommand(argv)).or_insert(0) += 1;
            }
            counts
        };
        commands.iter().map(count).collect()
    }

    /// How many processes of each command of the run `backend` are of
    /// `kind`.
    fn walks(&self, backend: &str, kind: Walk) -> Vec<usize> {
        let (_, commands) = (self.started.iter())
            .find(|(name, _)| *name == backend)
            .unwrap();
        let has = |argv: &[String], word: &str| argv.iter().any(|arg| arg == word);
        let is = |argv: &&Vec<String>| match kind {
            Walk::DiffTree => has(argv, "diff-tree"),
            Walk::Names => has(argv, "diff") && has(argv, "--no-renames") && !has(argv, "--cached"),
            Walk::Listing => has(argv, "rev-list") && !has(argv, "--stdin"),
            Walk::Transfer => has(argv, "rev-list") && has(argv, "--stdin"),
            Walk::History => has(argv, "log") && has(argv, "--raw"),
        };
        let count = |started: &Started| started.iter().filter(is).count();
        commands.iter().map(count).collect()
    }

    /// Asserts which processes compared trees, listed objects and showed
    /// histories in every command of every run: under `git` those given,
    /// with the library asked first one `diff-tree` in a command that
    /// compares trees and no other but the comparisons of names in
    /// `left`, and by default what the helpers that moved take away.
    fn assert_walks(&self, git: [&[usize]; 4], left: &[usize]) {
        let [diff_tree, names, listing, history] = git;
        let first = |counts: &[usize]| counts.iter().map(|count| (*count).min(1)).collect();
        let none = vec![0; diff_tree.len()];
        let moved = |moved: bool, by_library: &Vec<usize>, by_git: &[usize]| match moved {
            true => by_library.clone(),
            false => by_git.to_vec(),
        };
        let transfers = self.walks("git", Walk::Transfer);
        for (backend, _) in &self.started {
            let expected: [Vec<usize>; 4] = match *backend {
                "git" => git.map(<[usize]>::to_vec),
                "library" => [first(diff_tree), left.to_vec(), none.clone(), none.clone()],
                _ => [
                    moved(DEFAULT_COMPARES_TREES, &first(diff_tree), diff_tree),
                    moved(DEFAULT_NAMES_PATHS, &left.to_vec(), names),
                    moved(DEFAULT_LISTS_OBJECTS, &none, listing),
                    moved(DEFAULT_SHOWS_HISTORIES, &none, history),
                ],
            };
            let found = [Walk::DiffTree, Walk::Names, Walk::Listing, Walk::History]
                .map(|kind| self.walks(backend, kind));
            assert_eq!(found, expected, "{backend}");
            // What `git fetch` and `git push` start themselves.
            assert_eq!(self.walks(backend, Walk::Transfer), transfers, "{backend}");
        }
    }
}

/// The helpers of comparisons and histories the library answers for a
/// user who chose no backend.
const DEFAULT_COMPARES_TREES: bool = true;
const DEFAULT_NAMES_PATHS: bool = true;
const DEFAULT_SHOWS_HISTORIES: bool = true;
const DEFAULT_LISTS_OBJECTS: bool = true;
/// Whether the library names the rule that decides a path for such a user.
/// It does, under the root ignore file of the product as well, whether
/// case is folded or not.
const DEFAULT_RESOLVES_RULES: bool = true;

/// The `git` processes behind the comparisons, the listings and the
/// histories.
#[derive(Clone, Copy)]
enum Walk {
    /// `tree_changes`.
    DiffTree,
    /// `changed_paths`.
    Names,
    /// `new_objects`.
    Listing,
    /// The `rev-list` a fetch or a push starts by itself.
    Transfer,
    /// `history_changes`.
    History,
}

/// The subcommand of a `git` process, `config --list` apart from the other
/// uses of `config`.
fn subcommand(argv: &[String]) -> String {
    let mut words = argv.iter().skip(1);
    let mut name = "?";
    while let Some(word) = words.next() {
        if ["-C", "-c", "--git-dir", "--work-tree"].contains(&word.as_str()) {
            words.next();
        } else if !word.starts_with('-') {
            name = word;
            break;
        }
    }
    // What `git` starts itself is named by its program.
    let program = argv.first().map_or("", |program| program.as_str());
    let program = program.rsplit('/').next().unwrap_or(program);
    match (program.strip_prefix("git-"), name) {
        (Some(helper), _) => helper.to_owned(),
        (None, "config") if argv.iter().any(|word| word == "--list") => "config --list".to_owned(),
        (None, name) => name.to_owned(),
    }
}

/// The arguments of every `git` process in the trace Git wrote.
fn started_by(trace: &Path) -> Started {
    std::fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["event"] == "start")
        .filter_map(|event| {
            let argv = event["argv"].as_array()?;
            Some(
                argv.iter()
                    .filter_map(|arg| arg.as_str().map(str::to_owned))
                    .collect(),
            )
        })
        .collect()
}

fn lines<'a>(state: &'a BTreeMap<String, String>, key: &str) -> Vec<&'a str> {
    state
        .get(key)
        .unwrap_or_else(|| panic!("no {key} in {:?}", state.keys()))
        .lines()
        .collect()
}

const TASK: &str = "20260829-170100-twin-task";

/// A repository managed with a store, and its shared checkout.
fn managed_with_a_store(run: &Run) -> PathBuf {
    let (_, seed) = run.fixture();
    let store = run.path("native-storage");
    run.workspace(&seed, &["manage", "--s3-url", store.to_str().unwrap()]);
    run.commit_seed("Add workspace policy with a store");
    run.clone_shared()
}

fn store_file(run: &Run, task: &Path, name: &str, content: &[u8]) {
    std::fs::write(task.join(name), content).unwrap();
    let path = format!("{TASK}/{name}");
    let reason = "Keep this result in the store";
    run.workspace(
        task,
        &["storage", "set", &path, "--to", "s3", "--reason", reason],
    );
}

/// How many versions the cloud-usage figures of a command count for each
/// contributor.
fn versions(said: &serde_json::Value) -> Vec<u64> {
    let contributors = said["cloud_usage"]["contributors"].as_array().unwrap();
    let versions = |contributor: &serde_json::Value| contributor["versions"].as_u64().unwrap();
    contributors.iter().map(versions).collect()
}

/// A task with stored files: planned, published, published again with
/// one pointer changed, one added and one removed, and planned again.
fn publish_stored_results(run: &Run) {
    let shared = managed_with_a_store(run);
    let task = create_task(run, &shared);
    std::fs::write(task.join("record.md"), "# Record\n\nStored results.\n").unwrap();
    store_file(run, &task, "model.bin", b"the first model\0\r\n");
    store_file(run, &task, "table.bin", b"a table\0");
    let planned = run.workspace(&task, &["plan"]);
    assert_eq!(
        planned["cloud_usage"]["status"], "within_limit",
        "{planned}"
    );
    let first = run.workspace(&task, &["publish", "-m", "Publish stored results"]);
    assert_eq!(first["status"], "pushed");
    assert!(versions(&first).iter().all(|versions| *versions == 1));

    store_file(
        run,
        &task,
        "model.bin",
        b"the second model, which is longer\0\r\n",
    );
    store_file(run, &task, "more.bin", b"one more\0");
    std::fs::write(task.join("notes.txt"), "plain\n").unwrap();
    run.workspace(&task, &["plan"]);
    let second = run.workspace(&task, &["publish", "-m", "Publish them again"]);
    assert_eq!(second["status"], "pushed");
    // The pointer that changed counts with its history.
    assert!(versions(&second).contains(&2), "{second}");
    let after = run.workspace(&task, &["plan"]);
    assert_eq!(after["status"], "no_changes");
    assert_eq!(after["cloud_usage"]["status"], "within_limit", "{after}");
}

#[test]
fn stored_results_are_planned_and_published_twice_alike() {
    let compared = compare("sha1", Home::Empty, publish_stored_results);
    // The history of the pointers is shown once the branch is pushed:
    // once by a plan and twice by a publication.
    compared.assert_walks(
        [
            &[0, 0, 0, 0, 2, 4, 0, 0, 2, 4, 2],
            &[0; 11],
            &[0, 0, 0, 0, 1, 2, 0, 0, 2, 4, 2],
            &[0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 1],
        ],
        &[0; 11],
    );
}

/// A task branch that holds a merge: the base branch merged into it by
/// somebody else, fetched by a refresh, and published over.
fn publish_over_a_merge(run: &Run) {
    let shared = managed_with_a_store(run);
    let seed = run.path("seed");
    let task = create_task(run, &shared);
    std::fs::write(task.join("record.md"), "# Record\n\nBefore the merge.\n").unwrap();
    store_file(run, &task, "model.bin", b"the first model\0\r\n");
    let first = run.workspace(&task, &["publish", "-m", "Publish before the merge"]);
    assert_eq!(first["status"], "pushed");

    std::fs::write(seed.join("plain.txt"), "plain\n").unwrap();
    run.commit_seed("Add a plain file");
    run.git(&seed, &["fetch", "-q", "origin"]);
    run.git(
        &seed,
        &["checkout", "-q", "-b", "merging", "origin/codex/twin-task"],
    );
    let trailer = format!("Workspace-Task: {TASK}");
    let merge = ["merge", "-q", "--no-ff", "-m", "Merge main", "-m", &trailer];
    run.git(&seed, &[&merge[..], &["main"]].concat());
    run.git(&seed, &["push", "-q", "origin", "merging:codex/twin-task"]);
    run.git(&seed, &["checkout", "-q", "main"]);

    let refreshed = run.workspace(&shared, &["refresh"]);
    assert_eq!(refreshed["status"], "updated", "{refreshed}");
    store_file(run, &task, "model.bin", b"the second model\0\r\n");
    run.workspace(&task, &["plan"]);
    let second = run.workspace(&task, &["publish", "-m", "Publish after the merge"]);
    assert_eq!(second["status"], "pushed");
    assert!(versions(&second).contains(&2), "{second}");
}

#[test]
fn a_task_branch_with_a_merge_is_published_alike() {
    let compared = compare("sha1", Home::Empty, publish_over_a_merge);
    // The refresh names the paths the merge of the base branch changed.
    compared.assert_walks(
        [
            &[0, 0, 0, 4, 0, 0, 2, 4],
            &[0, 0, 0, 0, 1, 0, 0, 0],
            &[0, 0, 0, 2, 0, 0, 2, 4],
            &[0, 0, 0, 0, 0, 0, 1, 2],
        ],
        &[0; 8],
    );
}

/// A base tree with a submodule entry, which a later commit of the base
/// branch moves: a refresh over that commit and two publications.
fn publish_beside_a_submodule(run: &Run) {
    let (_, seed) = run.fixture();
    run.workspace(&seed, &["manage"]);
    let base = run.git(&seed, &["rev-parse", "HEAD"]);
    let entry = format!("160000,{},vendored", base.trim());
    // With its directory there, `git add -A` keeps the entry.
    std::fs::create_dir(seed.join("vendored")).unwrap();
    run.git(&seed, &["update-index", "--add", "--cacheinfo", &entry]);
    run.commit_seed("Add workspace policy and a submodule");
    let shared = run.clone_shared();

    std::fs::write(seed.join("plain.txt"), "plain\n").unwrap();
    let moved = run.git(&seed, &["rev-parse", "HEAD"]);
    let entry = format!("160000,{},vendored", moved.trim());
    run.git(&seed, &["update-index", "--cacheinfo", &entry]);
    run.commit_seed("Move the submodule");
    let refreshed = run.workspace(&shared, &["refresh"]);
    assert_eq!(refreshed["status"], "updated", "{refreshed}");

    let task = create_task(run, &shared);
    std::fs::write(task.join("record.md"), "# Record\n\nBeside a submodule.\n").unwrap();
    let first = run.workspace(&task, &["publish", "-m", "Publish beside a submodule"]);
    assert_eq!(first["status"], "pushed");
    std::fs::write(task.join("result.txt"), "two\n").unwrap();
    let second = run.workspace(&task, &["publish", "-m", "Publish it again"]);
    assert_eq!(second["status"], "pushed");
}

#[test]
fn a_base_tree_with_a_submodule_is_refreshed_and_published_over_alike() {
    let compared = compare("sha1", Home::Empty, publish_beside_a_submodule);
    // The refresh over the submodule that moved names its paths with
    // `git`, which may hide that entry; the task's own comparisons do
    // not reach it.
    compared.assert_walks(
        [
            &[0, 0, 0, 4, 4],
            &[0, 1, 0, 0, 0],
            &[0, 0, 0, 2, 4],
            &[0, 0, 0, 0, 2],
        ],
        &[0, 1, 0, 0, 0],
    );
}

fn create_task(run: &Run, shared: &Path) -> PathBuf {
    run.workspace(
        shared,
        &[
            "task",
            "create",
            "twin-task",
            "--title",
            "Twin task",
            "--purpose",
            "Compare the backends.",
            "--timestamp",
            "20260829-170100",
        ],
    );
    shared.join(TASK)
}

fn publish_twice(run: &Run) {
    let shared = run.managed();
    let task = create_task(run, &shared);
    std::fs::write(task.join("record.md"), "# Record\n\nFirst result.\n").unwrap();
    std::fs::write(task.join("result.txt"), "one\n").unwrap();
    let first = run.workspace(&task, &["publish", "-m", "Publish the task"]);
    assert_eq!(first["status"], "pushed");
    std::fs::write(task.join("result.txt"), "two\n").unwrap();
    let second = run.workspace(&task, &["publish", "-m", "Publish it again"]);
    assert_eq!(second["status"], "pushed");
    assert_eq!(run.workspace(&task, &["plan"])["status"], "no_changes");
}

#[test]
fn a_task_is_created_and_published_twice_alike() {
    let compared = compare("sha1", Home::Empty, publish_twice);
    let state = &compared.state;
    // Created, then moved by each publication.
    let branch = lines(state, "shared: logs/refs/heads/codex/twin-task");
    assert_eq!(branch.len(), 3, "{branch:?}");
    assert!(branch[0].ends_with(&format!("\tworkspace-mgr task create {TASK}")));
    assert!(branch[1].contains("Twin Committer <committer@example.invalid> T +0000"));
    assert!(branch[2].ends_with(&format!("\tworkspace-mgr publish for {TASK}")));
    // The push itself moved the ref the publication then records, so
    // recording it writes the value that is there and notes nothing.
    let pushed = lines(state, "shared: logs/refs/remotes/origin/codex/twin-task");
    assert_eq!(pushed.len(), 2, "{pushed:?}");
    assert!(pushed.iter().all(|line| line.ends_with("\tupdate by push")));
    // One update for the new branch and two for each publication.
    assert_eq!(compared.counts(&["update-ref"]), [5, 0, 0]);
    compared.assert_walks(
        [
            &[0, 0, 4, 4, 2],
            &[0; 5],
            &[0, 0, 2, 4, 2],
            &[0, 0, 0, 2, 1],
        ],
        &[0; 5],
    );
}

fn publish_infrastructure(run: &Run) {
    let shared = run.managed();
    let created = run.workspace(
        &shared,
        &[
            "task",
            "create",
            "shared-policy",
            "--kind",
            "infrastructure",
            "--title",
            "Shared policy",
            "--purpose",
            "Update one repository-wide policy file.",
            "--scope",
            "shared-policy.md",
            "--scope-note",
            "The user requested this repository-wide policy change.",
        ],
    );
    let manifest = created["manifest"].as_str().unwrap().to_owned();
    std::fs::write(shared.join("shared-policy.md"), "shared policy\n").unwrap();
    let publish = [
        "publish",
        "--manifest",
        &manifest,
        "-m",
        "Publish shared policy",
    ];
    assert_eq!(run.workspace(&shared, &publish)["status"], "pushed");
    std::fs::remove_file(shared.join("shared-policy.md")).unwrap();
    let remove = [
        "publish",
        "--manifest",
        &manifest,
        "-m",
        "Remove shared policy",
    ];
    assert_eq!(run.workspace(&shared, &remove)["status"], "pushed");
}

#[test]
fn an_infrastructure_task_is_published_from_the_shared_checkout_alike() {
    let compared = compare_under(&TWO, "sha1", Home::Empty, publish_infrastructure);
    let state = &compared.state;
    let branch = lines(state, "shared: logs/refs/heads/codex/infra-shared-policy");
    assert_eq!(branch.len(), 3, "{branch:?}");
    // The shared checkout stays on its branch, which no publication moves.
    assert_eq!(lines(state, "shared: logs/HEAD").len(), 1);
    assert_eq!(compared.counts(&["update-ref"]), [5, 0]);
}

/// A task published from a linked work tree, which has to be on another
/// branch than the task's: workspace-mgr publishes to no branch that is
/// checked out.
fn publish_from_a_linked_work_tree(run: &Run) {
    let shared = run.managed();
    let task = create_task(run, &shared);
    let linked = run.path("linked");
    let add = [
        "worktree",
        "add",
        "-q",
        "--detach",
        linked.to_str().unwrap(),
    ];
    run.git(&shared, &add);
    let checked_out = run.path("checked-out");
    let add = [
        "worktree",
        "add",
        "-q",
        checked_out.to_str().unwrap(),
        "codex/twin-task",
    ];
    run.git(&shared, &add);
    let refusal = run.refused(
        &task,
        &["publish", "-m", "Publish to a checked-out branch"],
        &[],
    );
    assert!(
        refusal.contains("is checked out in a worktree"),
        "{refusal}"
    );
    run.git(
        &shared,
        &["worktree", "remove", checked_out.to_str().unwrap()],
    );
    std::fs::rename(&task, linked.join(TASK)).unwrap();
    let task = linked.join(TASK);
    std::fs::write(
        task.join("record.md"),
        "# Record\n\nFrom a linked work tree.\n",
    )
    .unwrap();
    let elsewhere = [
        "--allow-non-shared-head",
        "--scope-note",
        "The user asked for a publication from this work tree.",
    ];
    let publish = |message| [&["publish", "-m", message][..], &elsewhere[..]].concat();
    run.workspace(&task, &publish("Publish from a linked work tree"));
    std::fs::write(task.join("result.txt"), "again\n").unwrap();
    run.workspace(&task, &publish("Publish from there again"));
}

#[test]
fn a_task_is_published_from_a_linked_work_tree_alike() {
    let compared = compare_under(&TWO, "sha1", Home::Empty, publish_from_a_linked_work_tree);
    let state = &compared.state;
    // The work tree's own `HEAD` names no branch and is not moved.
    assert_eq!(lines(state, "shared: worktrees/linked/logs/HEAD").len(), 1);
    let branch = lines(state, "shared: logs/refs/heads/codex/twin-task");
    assert_eq!(branch.len(), 3, "{branch:?}");
    assert!(branch[2].ends_with(&format!("\tworkspace-mgr publish for {TASK}")));
    assert_eq!(compared.counts(&["update-ref"]), [5, 0]);
}

/// A refresh that moves the branch the checkout is on, one that fails after
/// it moved the branch and puts it back, and the retry.
fn refresh_and_roll_back(run: &Run) {
    let (remote, seed) = run.fixture();
    run.workspace(&seed, &["manage"]);
    run.commit_seed("Manage a Git-only repository");
    let shared = run.clone_shared();

    std::fs::write(seed.join("plain.txt"), "plain\n").unwrap();
    run.commit_seed("Add a plain file");
    assert_eq!(run.workspace(&shared, &["refresh"])["status"], "updated");

    let created = run.workspace(
        &seed,
        &[
            "task",
            "create",
            "enable-storage",
            "--kind",
            "infrastructure",
            "--title",
            "Enable native storage",
            "--purpose",
            "Introduce native storage to an existing Git-only repository",
            "--scope",
            ".workspace-mgr.toml",
            "--scope",
            "assets",
            "--scope-note",
            "The user requested storage configuration and its first retained asset",
        ],
    );
    let manifest = created["manifest"].as_str().unwrap().to_owned();
    let storage = run.path("native-storage");
    run.workspace(&seed, &["manage", "--s3-url", storage.to_str().unwrap()]);
    std::fs::create_dir(seed.join("assets")).unwrap();
    std::fs::write(seed.join("assets/model.bin"), b"the first asset\0\r\n").unwrap();
    run.workspace(
        &seed,
        &[
            "storage",
            "set",
            "assets/model.bin",
            "--manifest",
            &manifest,
            "--to",
            "s3",
            "--reason",
            "Keep this opaque asset in native storage",
        ],
    );
    let published = run.workspace(
        &seed,
        &[
            "publish",
            "--manifest",
            &manifest,
            "-m",
            "Enable native storage",
        ],
    );
    let incoming = published["commit_oid"].as_str().unwrap();
    run.git(&remote, &["update-ref", "refs/heads/main", incoming]);

    let hook = run.path("fail-hydration");
    std::fs::write(
        &hook,
        "#!/bin/sh\nif [ \"$1\" = checkout ]; then\n  echo 'forced hydration failure' >&2\n  exit 9\nfi\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hooked = [("WORKSPACE_MGR_TEST_STORAGE_HOOK", hook.to_str().unwrap())];
    let refusal = run.refused(&shared, &["refresh"], &hooked);
    assert!(refusal.contains("rolled back"), "{refusal}");
    assert_eq!(run.workspace(&shared, &["refresh"])["status"], "updated");
}

#[test]
fn a_refresh_moves_the_branch_and_rolls_it_back_alike() {
    let compared = compare("sha1", Home::Empty, refresh_and_roll_back);
    let state = &compared.state;
    let head = lines(state, "shared: logs/HEAD");
    let branch = lines(state, "shared: logs/refs/heads/main");
    let told: Vec<&str> = head
        .iter()
        .map(|line| line.split_once('\t').map_or("", |(_, message)| message))
        .collect();
    assert_eq!(
        told[1..],
        [
            "workspace-mgr refresh from origin/main",
            "workspace-mgr refresh from origin/main",
            "workspace-mgr refresh rollback",
            "workspace-mgr refresh from origin/main",
        ],
        "{head:?}"
    );
    // `git` notes an update of the branch `HEAD` names in both reflogs.
    assert_eq!(head[1..], branch[1..]);
    // Four by the refreshes, three by the task that made the commit.
    assert_eq!(compared.counts(&["update-ref"]), [7, 0, 0]);
    assert_eq!(compared.counts(&STORED), [3, 0, 0]);
    assert_eq!(compared.counts(&["remote", "get-url"]), [2, 0, 0]);
    // Each refresh names the paths that changed; the one that is rolled
    // back names them too.
    compared.assert_walks(
        [
            &[0, 0, 0, 0, 0, 4, 0, 0],
            &[0, 1, 0, 0, 0, 0, 1, 1],
            &[0, 0, 0, 0, 0, 2, 0, 0],
            &[0; 8],
        ],
        &[0; 8],
    );
}

const SOURCE: &str = "20260712-120000-completed";

/// A completed task that is merged into the base branch, the shared
/// checkout, an infrastructure task that may archive it, and a hosting
/// answer that says so. The completed task carries `rules` as its own
/// ignore file.
struct Completed {
    remote: PathBuf,
    shared: PathBuf,
    manifest: String,
    gh: PathBuf,
}

fn completed_task(run: &Run, rules: &str) -> Completed {
    let (remote, seed) = run.fixture();
    run.workspace(&seed, &["manage"]);
    run.commit_seed("Initialize");
    run.git(&seed, &["switch", "-q", "-c", "codex/completed"]);
    let task = seed.join(SOURCE);
    std::fs::create_dir(&task).unwrap();
    std::fs::write(
        task.join(".workspace-mgr-task.toml"),
        format!(
            "schema_version = 2\nkind = \"deliverable\"\nid = \"{SOURCE}\"\nslug = \"completed\"\n\
             path = \"{SOURCE}\"\nbranch = \"codex/completed\"\ntitle = \"Completed task\"\n\
             purpose = \"Retain results\"\nadditional_scopes = []\n"
        ),
    )
    .unwrap();
    std::fs::write(task.join("README.md"), "# Completed\n").unwrap();
    std::fs::write(task.join("record.md"), "Retained the results.\n").unwrap();
    std::fs::write(task.join("result.md"), "original result\n").unwrap();
    if !rules.is_empty() {
        std::fs::write(task.join(".gitignore"), rules).unwrap();
    }
    run.git(&seed, &["add", SOURCE]);
    run.git(&seed, &["commit", "-q", "-m", "Complete task"]);
    let head = run.git(&seed, &["rev-parse", "HEAD"]).trim().to_owned();
    run.git(&seed, &["push", "-q", "origin", "codex/completed"]);
    run.git(&seed, &["switch", "-q", "main"]);
    run.git(&seed, &["merge", "-q", "--squash", "codex/completed"]);
    run.git(&seed, &["commit", "-q", "-m", "Merge completed task"]);
    let merge = run.git(&seed, &["rev-parse", "HEAD"]).trim().to_owned();
    run.git(&seed, &["push", "-q", "origin", "main"]);
    let shared = run.clone_shared();
    let rows = serde_json::json!([{
        "number": 1, "url": "https://example.invalid/owner/repo/pull/1", "state": "MERGED",
        "mergedAt": "2026-07-12T20:00:00Z", "mergeCommit": {"oid": merge},
        "headRefName": "codex/completed", "headRefOid": head, "baseRefName": "main",
        "isCrossRepository": false
    }]);
    let gh = run.path("fake-gh");
    std::fs::write(
        &gh,
        format!("#!/usr/bin/env python3\nprint({:?})\n", rows.to_string()),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let created = run.workspace(
        &shared,
        &[
            "task",
            "create",
            "archive-test",
            "--kind",
            "infrastructure",
            "--title",
            "Archive tasks",
            "--purpose",
            "Test cancel",
            "--scope",
            SOURCE,
            "--scope",
            "2026/07/20260712-120000-completed",
            "--scope",
            "README.md",
            "--scope-note",
            "User requested archive and scoped infrastructure edit",
        ],
    );
    let manifest = created["manifest"].as_str().unwrap().to_owned();
    Completed {
        remote,
        shared,
        manifest,
        gh,
    }
}

/// An archive whose push the remote rejects is cancelled: the task branch
/// is put back, once to the commit it had and once by a new commit.
fn cancel_an_archive(run: &Run) {
    let Completed {
        remote,
        shared,
        manifest,
        gh,
    } = completed_task(run, "");
    let with_gh = [("WORKSPACE_MGR_TEST_GH", gh.to_str().unwrap())];
    let archive = ["archive", SOURCE, "--manifest", &manifest];
    let cancel = ["archive", SOURCE, "--manifest", &manifest, "--cancel"];
    let publish = [
        "publish",
        "--manifest",
        &manifest,
        "-m",
        "Archive completed task",
    ];
    let hook = remote.join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Only the archive is in the rejected commit: the branch goes back to
    // the commit it had.
    assert!(
        run.workspace_with(&shared, &archive, &with_gh)
            .status
            .success()
    );
    let rejected = run.refused(&shared, &publish, &with_gh);
    assert!(rejected.contains("failed to push"), "{rejected}");
    assert!(
        run.workspace_with(&shared, &cancel, &with_gh)
            .status
            .success()
    );

    // Other work is in the rejected commit too: a new commit takes the
    // archive out of it.
    assert!(
        run.workspace_with(&shared, &archive, &with_gh)
            .status
            .success()
    );
    std::fs::write(shared.join("README.md"), "other approved work\n").unwrap();
    let rejected = run.refused(&shared, &publish, &with_gh);
    assert!(rejected.contains("failed to push"), "{rejected}");
    assert!(
        run.workspace_with(&shared, &cancel, &with_gh)
            .status
            .success()
    );
}

#[test]
fn a_cancelled_archive_puts_the_branch_back_alike() {
    let compared = compare_under(&TWO, "sha1", Home::Empty, cancel_an_archive);
    let state = &compared.state;
    let branch = lines(state, "shared: logs/refs/heads/codex/infra-archive-test");
    // Created, published, put back, published, undone by a new commit; a
    // restoring update has no message.
    assert_eq!(branch.len(), 5, "{branch:?}");
    assert!(
        !branch[2].contains('\t') && !branch[4].contains('\t'),
        "{branch:?}"
    );
    assert_eq!(compared.counts(&["update-ref"]), [5, 0]);
    assert_eq!(compared.counts(&STORED), [6, 0]);
}

/// The task directory cannot be made, after the branch was: the branch is
/// removed again, by `git` whatever the backend.
fn fail_after_the_branch(run: &Run) {
    let shared = run.managed();
    // The first task leaves what every later command needs below the
    // checkout.
    run.workspace(
        &shared,
        &[
            "task",
            "create",
            "earlier",
            "--title",
            "Earlier task",
            "--purpose",
            "Come first.",
            "--timestamp",
            "20260829-170000",
        ],
    );
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o555)).unwrap();
    let output = run.workspace_with(
        &shared,
        &[
            "task",
            "create",
            "twin-task",
            "--title",
            "Twin task",
            "--purpose",
            "Compare the backends.",
            "--timestamp",
            "20260829-170100",
        ],
        &[],
    );
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn a_task_creation_that_fails_removes_its_branch_alike() {
    let compared = compare("sha1", Home::Empty, fail_after_the_branch);
    let state = &compared.state;
    let said = &state["command 02"];
    assert!(
        said.contains(TASK) && said.contains("ermission denied"),
        "{said}"
    );
    assert!(
        !state["shared: refs"].contains("codex/twin-task"),
        "{state:?}"
    );
    assert!(!state.contains_key("shared: logs/refs/heads/codex/twin-task"));
    // The branch that failed is made by the library and removed by `git`.
    assert_eq!(compared.counts(&["update-ref"]), [3, 1, 1]);
    assert_eq!(compared.counts(&["update-ref", "-d"]), [1, 1, 1]);
}

/// Where object ids have 64 digits `git` refuses the 40 zeros that stand
/// for "no such branch", as it did before the library was asked.
fn create_with_long_ids(run: &Run) {
    let shared = run.managed();
    let output = run.workspace_with(
        &shared,
        &[
            "task",
            "create",
            "twin-task",
            "--title",
            "Twin task",
            "--purpose",
            "Compare the backends.",
            "--timestamp",
            "20260829-170100",
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn a_task_creation_fails_alike_where_ids_are_longer() {
    let compared = compare("sha256", Home::Empty, create_with_long_ids);
    let state = &compared.state;
    let said = &state["command 01"];
    assert!(
        said.contains("0000000000000000000000000000000000000000"),
        "{said}"
    );
    assert!(!state["shared: refs"].contains("codex/twin-task"));
    assert_eq!(compared.counts(&["update-ref"]), [1, 1, 1]);
}

/// With the settings of [`foreign_home`] the library leaves every write to
/// `git`, so the runs have to agree.
#[test]
fn a_user_configuration_the_library_leaves_to_git_changes_nothing() {
    let compared = compare("sha1", Home::Foreign, publish_twice);
    let state = &compared.state;
    // The user turned the reflogs off, and `git` strips the name.
    assert!(!state.contains_key("shared: logs/refs/heads/codex/twin-task"));
    let commit = state
        .iter()
        .find(|(key, _)| key.starts_with("shared: commit-"))
        .map(|(_, value)| value.clone())
        .unwrap();
    assert_eq!(compared.counts(&["update-ref"]), [5, 5, 5]);
    assert!(
        commit.contains("\nSpaced Name <spaced@example.invalid>\n"),
        "{commit}"
    );
    let compared = compare_under(&TWO, "sha1", Home::Foreign, refresh_and_roll_back);
    assert_eq!(compared.counts(&["update-ref"]), [7, 7]);
}

const RECORDING_HOOK: &str = "#!/bin/sh\n\
    { echo \"$1\"; cat; } >> \"$(git rev-parse --git-common-dir)/hook-record\"\n";

fn hook_record(run: &Run) -> String {
    let record = run.path("shared/.git/hook-record");
    let record = std::fs::read_to_string(record).unwrap_or_default();
    let commits = run.commits(&run.path("shared"));
    commits
        .iter()
        .fold(record, |record, (id, name)| record.replace(id, name))
}

/// `git` runs the `reference-transaction` hook for every ref it updates, so
/// a publication runs it whatever the backend.
fn publish_with_a_hook(run: &Run) {
    let shared = run.managed();
    let task = create_task(run, &shared);
    let hook = shared.join(".git/hooks/reference-transaction");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, RECORDING_HOOK).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(task.join("record.md"), "# Record\n\nWith a hook.\n").unwrap();
    run.workspace(&task, &["publish", "-m", "Publish with a hook"]);
    let record = hook_record(run);
    let all: Vec<&str> = record.lines().collect();
    let told = |phase: &str, name: &str| {
        all.windows(2)
            .any(|pair| pair[0] == phase && pair[1].ends_with(&format!(" {name}")))
    };
    for name in [
        "refs/heads/codex/twin-task",
        "refs/remotes/origin/codex/twin-task",
    ] {
        assert!(told("prepared", name), "{}: {record}", run.backend);
        assert!(told("committed", name), "{}: {record}", run.backend);
    }
    run.said.borrow_mut().push(format!("hook record\n{record}"));
}

#[test]
fn a_publication_runs_the_reference_transaction_hook_alike() {
    let compared = compare("sha1", Home::Empty, publish_with_a_hook);
    // The branch was made before there was a hook.
    assert_eq!(compared.counts(&["update-ref"]), [3, 2, 2]);
}

/// A lock somebody left on the task branch: the refusal is the one of `git`.
fn publish_under_a_lock(run: &Run) {
    let shared = run.managed();
    let task = create_task(run, &shared);
    std::fs::write(task.join("record.md"), "# Record\n\nUnder a lock.\n").unwrap();
    let lock = shared.join(".git/refs/heads/codex/twin-task.lock");
    std::fs::write(&lock, "").unwrap();
    let refusal = run.refused(&task, &["publish", "-m", "Publish under a lock"], &[]);
    assert!(
        refusal.contains("cannot lock ref 'refs/heads/codex/twin-task'")
            && refusal.contains("twin-task.lock': File exists"),
        "{}: {refusal}",
        run.backend
    );
    std::fs::remove_file(&lock).unwrap();
    run.workspace(&task, &["publish", "-m", "Publish without the lock"]);
}

#[test]
fn a_publication_under_a_stale_lock_is_refused_as_git_refuses_it() {
    let compared = compare("sha1", Home::Empty, publish_under_a_lock);
    // Only the refused update is left to `git`.
    assert_eq!(compared.counts(&["update-ref"]), [4, 1, 1]);
}

fn ignored_content(run: &Run, shared: &Path) {
    let task = create_task(run, shared);
    std::fs::write(task.join("record.md"), "# Record\n\nA result.\n").unwrap();
    std::fs::write(task.join(".gitignore"), "*.log\n").unwrap();
    std::fs::write(task.join("debug.log"), "hidden by the task's own rule\n").unwrap();
    let planned = run.workspace(&task, &["plan"]);
    assert_eq!(planned["ignored_entries"], 1, "{planned}");
}

fn plan_with_ignored_content(run: &Run) {
    let shared = run.managed();
    // Whatever `git init` found the file system to do.
    run.git(&shared, &["config", "core.ignoreCase", "false"]);
    ignored_content(run, &shared);
}

fn plan_with_ignored_content_as_cloned(run: &Run) {
    let shared = run.managed();
    ignored_content(run, &shared);
}

fn plan_with_ignored_content_and_folded_case(run: &Run) {
    let shared = run.managed();
    // What `git init` finds on macOS and on Windows, set here so that the
    // file system of the tests does not decide.
    run.git(&shared, &["config", "core.ignoreCase", "true"]);
    ignored_content(run, &shared);
}

/// Whether `git init` finds that the file system of the tests folds case.
fn folds_case() -> bool {
    let directory = tempfile::tempdir().unwrap();
    let init = Command::new("git")
        .args(["init", "-q"])
        .arg(directory.path())
        .output()
        .unwrap();
    assert!(init.status.success());
    let config = std::fs::read_to_string(directory.path().join(".git/config")).unwrap();
    config.to_lowercase().contains("ignorecase = true")
}

/// The `git` process that names the deciding rule of each path it reads.
const RULES: [&str; 2] = ["check-ignore", "--stdin"];

/// The rule that hides a file of a task is named by `git check-ignore`
/// where `git` is chosen, and by the library otherwise: by default, and in
/// a checkout as `manage` leaves it on a file system that folds case.
#[test]
fn a_plan_over_ignored_content_names_the_rule_alike() {
    let moved = usize::from(!DEFAULT_RESOLVES_RULES);
    let compared = compare("sha1", Home::Empty, plan_with_ignored_content);
    // `manage`, the creation of the task, then the plan.
    assert_eq!(compared.each(&RULES), [[0, 0, 1], [0, 0, 0], [0, 0, moved]]);
    // The question `manage` asks about its private state stays with `git`.
    assert_eq!(compared.counts(&["check-ignore"]), [2, 1, 1 + moved]);
    // The root ignore file of the product holds a class with a capital
    // letter and escaped number signs; the library reads both as `git`
    // does where case is folded, which is what `git init` finds on macOS
    // and what the second scenario sets on any machine.
    println!("as cloned, core.ignoreCase is {}", folds_case());
    for scenario in [
        plan_with_ignored_content_as_cloned,
        plan_with_ignored_content_and_folded_case,
    ] {
        let compared = compare("sha1", Home::Empty, scenario);
        assert_eq!(compared.counts(&RULES), [1, 0, moved]);
        assert_eq!(compared.counts(&["check-ignore"]), [2, 1, 1 + moved]);
    }
}

/// What a scenario puts into the scopes of its task for ignore rules to
/// hide.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Hidden {
    Nothing,
    /// Hidden content, in a checkout as `git clone` made it.
    AsCloned,
    /// Hidden content, in a checkout whose `core.ignoreCase` is false.
    Unfolded,
    /// Hidden content, in a checkout whose `core.ignoreCase` is true.
    Folded,
}

const HIDDEN: [Hidden; 4] = [
    Hidden::Nothing,
    Hidden::AsCloned,
    Hidden::Unfolded,
    Hidden::Folded,
];
/// The ignore file a task carries in the scenarios with hidden content.
const TASK_RULES: &str = "*.log\n/vendor/\n";

/// A file the task's own rule hides, one a root rule of the product hides,
/// and a directory of by-products that no rule names as a directory.
fn hide_content(task: &Path) {
    std::fs::write(task.join("debug.log"), "hidden by the task's own rule\n").unwrap();
    std::fs::write(task.join(".DS_Store"), "hidden by a root rule\n").unwrap();
    std::fs::create_dir(task.join("logs")).unwrap();
    for name in ["logs/one.log", "logs/two.log"] {
        std::fs::write(task.join(name), "a by-product\n").unwrap();
    }
}

/// A nested repository below a directory the task's own rule hides.
fn nest_a_repository(task: &Path) {
    std::fs::create_dir_all(task.join("vendor/.git")).unwrap();
    std::fs::write(task.join("vendor/local-content"), "opaque payload\n").unwrap();
}

/// Sets `core.ignoreCase` where the scenario does not leave it as `git
/// clone` found it.
fn fold_case(run: &Run, shared: &Path, hidden: Hidden) {
    let fold = match hidden {
        Hidden::Nothing | Hidden::AsCloned => return,
        Hidden::Unfolded => "false",
        Hidden::Folded => "true",
    };
    run.git(shared, &["config", "core.ignoreCase", fold]);
}

const FLOWS: [&str; 7] = [
    "manage",
    "task create",
    "plan",
    "first publish",
    "second publish",
    "refresh",
    "task rename",
];

/// The commands of [`FLOWS`] in their order.
fn work_through_a_task(run: &Run, hidden: Hidden) {
    let shared = run.managed();
    fold_case(run, &shared, hidden);
    let task = create_task(run, &shared);
    std::fs::write(task.join("record.md"), "# Record\n\nFirst result.\n").unwrap();
    std::fs::write(task.join("result.txt"), "one\n").unwrap();
    if hidden != Hidden::Nothing {
        std::fs::write(task.join(".gitignore"), TASK_RULES).unwrap();
        hide_content(&task);
    }
    let planned = run.workspace(&task, &["plan"]);
    let entries = if hidden == Hidden::Nothing { 0 } else { 3 };
    assert_eq!(planned["ignored_entries"], entries, "{planned}");
    let first = run.workspace(&task, &["publish", "-m", "Publish the task"]);
    assert_eq!(first["status"], "pushed");
    std::fs::write(task.join("result.txt"), "two\n").unwrap();
    let second = run.workspace(&task, &["publish", "-m", "Publish it again"]);
    assert_eq!(second["status"], "pushed");

    std::fs::write(run.path("seed").join("plain.txt"), "plain\n").unwrap();
    run.commit_seed("Add a plain file");
    run.workspace(&shared, &["refresh"]);
    if hidden != Hidden::Nothing {
        nest_a_repository(&task);
    }
    run.workspace(&task, &["task", "rename", "moved"]);
    assert!(!task.exists());
}

const ARCHIVE_FLOWS: [&str; 4] = ["manage", "task create", "archive", "publish"];

/// A completed task is archived and the archive is published.
fn archive_a_task(run: &Run, hidden: Hidden) {
    let rules = match hidden {
        Hidden::Nothing => "",
        _ => TASK_RULES,
    };
    let Completed {
        shared,
        manifest,
        gh,
        ..
    } = completed_task(run, rules);
    fold_case(run, &shared, hidden);
    if hidden != Hidden::Nothing {
        hide_content(&shared.join(SOURCE));
        nest_a_repository(&shared.join(SOURCE));
    }
    let with_gh = [("WORKSPACE_MGR_TEST_GH", gh.to_str().unwrap())];
    let archive = ["archive", SOURCE, "--manifest", &manifest];
    let archived = run.workspace_with(&shared, &archive, &with_gh);
    assert!(
        archived.status.success(),
        "{}",
        String::from_utf8_lossy(&archived.stderr)
    );
    let publish = ["publish", "--manifest", &manifest, "-m", "Archive it"];
    let published = run.workspace_with(&shared, &publish, &with_gh);
    assert!(
        published.status.success(),
        "{}",
        String::from_utf8_lossy(&published.stderr)
    );
}

/// The subcommands a table of process counts shows apart.
const SHOWN: [&str; 5] = ["check-ignore", "status", "ls-files", "add", "config --list"];

/// Prints the `git` processes of every command of `flows` by subcommand
/// and asserts what does not depend on the machine: no command starts more
/// processes with the library than with every query sent to `git`, the
/// rules of a checkout itself are asked of `git` only where `git` is
/// chosen, and nothing depends on whether case is folded.
fn assert_flows(flows: &[&str], scenario: fn(&Run, Hidden)) {
    println!("as cloned, core.ignoreCase is {}", folds_case());
    let mut as_cloned = Vec::new();
    for hidden in HIDDEN {
        let compared = compare("sha1", Home::Empty, |run| scenario(run, hidden));
        let counted = BACKENDS.map(|backend| compared.by_subcommand(backend));
        // A question about a directory that stands in for the work tree
        // stays with `git`.
        let stood_in = compared.each(&["check-ignore", "--stdin", "--work-tree"]);
        assert!(stood_in.iter().all(|run| *run == stood_in[0]), "{hidden:?}");
        let rules = compared.each(&RULES);
        let asked = |backend: usize, step: usize| rules[backend][step] - stood_in[backend][step];
        for (step, flow) in flows.iter().enumerate() {
            let at = format!("{flow}, {hidden:?}");
            let mut line = format!("{flow:<15} {:<9}", format!("{hidden:?}"));
            for (backend, counted) in BACKENDS.iter().zip(&counted) {
                let total: usize = counted[step].values().sum();
                line += &format!(" | {backend:<7} {total:>3}");
                for shown in SHOWN {
                    let count = counted[step].get(shown).copied().unwrap_or(0);
                    line += &format!(" {count:>2}");
                }
            }
            println!("{line}");
            let total = |backend: usize| counted[backend][step].values().sum::<usize>();
            assert!(total(1) <= total(0) && total(2) <= total(0), "{at}");
            let by_git = asked(0, step);
            // Under the rules of the product and of the task the library
            // has no doubt, folded case or not.
            let by_library = 0;
            let by_default = match DEFAULT_RESOLVES_RULES {
                true => by_library,
                false => by_git,
            };
            assert_eq!(
                [asked(1, step), asked(2, step)],
                [by_library, by_default],
                "{at}"
            );
            if hidden == Hidden::Nothing {
                assert_eq!(by_git, 0, "{at}");
            }
        }
        let apart = |backend: usize| {
            let mut counted = counted[backend].clone();
            for step in &mut counted {
                step.remove("check-ignore");
            }
            counted
        };
        match hidden {
            Hidden::Nothing => {}
            Hidden::AsCloned => {
                // The scenario does ask for rules.
                let asked: usize = (0..flows.len()).map(|step| asked(0, step)).sum();
                assert!(asked >= 2, "{rules:?}");
                as_cloned = vec![apart(0), apart(1), apart(2)];
            }
            Hidden::Unfolded | Hidden::Folded => {
                assert_eq!(vec![apart(0), apart(1), apart(2)], as_cloned, "{hidden:?}");
            }
        }
    }
}

/// A measurement as much as a test: the commands of a task's life over
/// content that ignore rules hide, counted by `git` subcommand. Run with
/// `--nocapture` for the table: per backend choice the total, then the
/// subcommands of [`SHOWN`].
#[test]
fn commands_over_hidden_content_start_no_more_processes_than_with_git() {
    assert_flows(&FLOWS, work_through_a_task);
    assert_flows(&ARCHIVE_FLOWS, archive_a_task);
}
