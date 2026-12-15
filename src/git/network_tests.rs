//! What the helpers that read from a remote make of each way a remote can
//! fail, against the listeners and stand-ins of [`super::network_faults`].
//! Every helper stays on `git`; these tests pin the classes its callers see:
//! answered, answered empty, failed with Git's words, stopped at its bound.
//! Every helper has a bound: a listing must finish within its limit, a fetch
//! must keep reporting progress.
//!
//! Each test runs in a process of its own, whose Git finds no proxy, agent,
//! askpass, credential helper, terminal prompt or configuration of whoever
//! runs the suite.

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::network_faults::{
    Listener, SSH_FAILURES, cut_upload_pack, end, environment, failing_ssh, hanging, quoted,
    recorded, refused_port, slow_upload_pack, wrong_password_helper,
};
use super::tests::{UNSET, rerun_apart_with};
use super::{GitRepo, SharedListing, fetch_bound, listing_bound, set_network_limits};
use crate::error::{Error, Result};
use crate::process::Bound;

const MAIN: [&str; 1] = ["refs/heads/main"];
const MIRROR: [&str; 1] = ["+refs/heads/*:refs/test-mirror/*"];
/// A commit this repository does not have, for `fetch_branch_objects`.
const ABSENT: &str = "1111111111111111111111111111111111111111";
/// The limits of the reads in the tests that shorten them.
const LIMIT: Duration = Duration::from_millis(400);
/// What stopping may take beyond the limit: two seconds for the child to end
/// when asked and five for its output (`process.rs`), with room for a loaded
/// machine.
const STOPPING: Duration = Duration::from_secs(7);

fn apart_at(here: &str, more: &[(&'static str, &'static str)]) -> bool {
    let (module, name) = here
        .strip_suffix("::here")
        .and_then(|test| test.rsplit_once("::"))
        .unwrap();
    let mut variables = environment(UNSET);
    variables.extend_from_slice(more);
    rerun_apart_with(module, name, &[&variables])
}

/// True in the process the test was started in once more, with the
/// environment of [`environment`] and the variables given on top of it.
macro_rules! apart {
    ($($more:expr),*) => {{
        fn here() {}
        apart_at(std::any::type_name_of_val(&here), &[$($more),*])
    }};
}

fn init(root: &Path, bare: bool) -> GitRepo {
    fs::create_dir(root).unwrap();
    let repo = GitRepo::at(root);
    let mut init = vec!["init", "-q", "-b", "main"];
    if bare {
        init.push("--bare");
    }
    repo.run(init).unwrap();
    repo.run(["config", "user.name", "Network fixture"])
        .unwrap();
    repo.run(["config", "user.email", "fixture@example.invalid"])
        .unwrap();
    // An empty value ends the list of helpers of any other configuration.
    repo.run(["config", "credential.helper", ""]).unwrap();
    // A fetch that changes a ref starts Git's automatic maintenance, which
    // may run on after the fetch has returned and hold
    // `objects/maintenance.lock` while a test looks at what the fetch left.
    repo.run(["config", "maintenance.auto", "false"]).unwrap();
    repo.run(["config", "gc.auto", "0"]).unwrap();
    repo
}

/// A repository that has fetched nothing, and the remotes a test gives it.
struct Stage {
    directory: tempfile::TempDir,
    repo: GitRepo,
    remotes: Cell<usize>,
}

impl Stage {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let repo = init(&directory.path().join("repo"), false);
        Self {
            directory,
            repo,
            remotes: Cell::new(0),
        }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    /// A new remote of the repository with this URL; its name.
    fn remote(&self, url: &str) -> String {
        self.remotes.set(self.remotes.get() + 1);
        let name = format!("r{}", self.remotes.get());
        self.repo.run(["remote", "add", &name, url]).unwrap();
        name
    }

    /// A bare repository `name` whose `main` holds the files given; its
    /// path and the commit.
    fn bare(&self, name: &str, files: &[(String, Vec<u8>)]) -> (String, String) {
        let bare = self.at(name);
        init(&bare, true);
        let bare = bare.to_str().unwrap().to_owned();
        if files.is_empty() {
            return (bare, String::new());
        }
        let writer = init(&self.at(&format!("{name}.writer")), false);
        for (file, content) in files {
            fs::write(writer.root.join(file), content).unwrap();
        }
        writer.run(["add", "-A"]).unwrap();
        writer.run(["commit", "-qm", "one"]).unwrap();
        writer.run(["push", "-q", &bare, "main"]).unwrap();
        let main = writer.run(["rev-parse", "main"]).unwrap().stdout;
        (bare, main.trim().to_owned())
    }

    fn healthy(&self) -> (String, String) {
        self.bare("healthy.git", &[("file".to_owned(), b"one\n".to_vec())])
    }

    fn git_dir(&self) -> PathBuf {
        self.repo.root.join(".git")
    }

    fn refs(&self, namespace: &str) -> String {
        self.repo.run(["for-each-ref", namespace]).unwrap().stdout
    }

    fn files(&self) -> Vec<PathBuf> {
        fn walk(directory: &Path, found: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                } else {
                    found.push(path);
                }
            }
        }
        let mut found = Vec::new();
        walk(&self.git_dir(), &mut found);
        found
    }

    /// Nothing of a failed or stopped command is left for a later Git
    /// command to trip over, and no ref of `remote` came into being.
    fn left_nothing(&self, remote: &str) {
        let files = self.files();
        for file in &files {
            let extension = file.extension().and_then(|extension| extension.to_str());
            assert!(!matches!(extension, Some("lock" | "keep")), "{file:?}");
            if extension == Some("pack") {
                assert!(file.with_extension("idx").exists(), "{file:?}");
            }
        }
        assert_eq!(self.refs(&format!("refs/remotes/{remote}")), "");
        assert_eq!(self.refs("refs/test-mirror"), "");
        self.repo.run(["fsck", "--connectivity-only"]).unwrap();
    }

    /// Every helper that reads from a remote, with the bound it is stopped
    /// at and its call, which gives the answer as text.
    fn helpers<'a>(&'a self, remote: &'a str) -> Vec<Helper<'a>> {
        fn shown<T: std::fmt::Debug>(result: Result<T>) -> Result<String> {
            result.map(|answer| format!("{answer:?}"))
        }
        let repo = &self.repo;
        let (listing, fetch) = (Read::Listing, Read::Fetch);
        vec![
            (
                "remote_refs",
                listing,
                Box::new(move || shown(repo.remote_refs(remote, &MAIN))),
            ),
            (
                "remote_refs_with_shared",
                listing,
                Box::new(move || shown(repo.remote_refs_with_shared(remote, "main", &[]))),
            ),
            (
                "remote_refs_bytes",
                listing,
                Box::new(move || shown(repo.remote_refs_bytes(remote, &MAIN))),
            ),
            (
                "remote_heads",
                listing,
                Box::new(move || shown(repo.remote_heads(remote))),
            ),
            (
                "remote_default_branch",
                listing,
                Box::new(move || shown(repo.remote_default_branch(remote))),
            ),
            (
                "remote_branch_oid",
                listing,
                Box::new(move || shown(repo.remote_branch_oid(remote, "main", "main"))),
            ),
            (
                "fetch_branch",
                fetch,
                Box::new(move || shown(repo.fetch_branch(remote, "main"))),
            ),
            (
                "fetch_branch_objects",
                fetch,
                Box::new(move || shown(repo.fetch_branch_objects(remote, "main", ABSENT))),
            ),
            (
                "fetch_objects",
                fetch,
                Box::new(move || shown(repo.fetch_objects(remote, "refs/heads/main"))),
            ),
            (
                "fetch_mirror",
                fetch,
                Box::new(move || shown(repo.fetch_mirror(remote, &MIRROR))),
            ),
        ]
    }

    /// Every helper, with its answer as text.
    fn ask(&self, remote: &str) -> Vec<(&'static str, Result<String>)> {
        self.helpers(remote)
            .into_iter()
            .map(|(helper, _, call)| (helper, call()))
            .collect()
    }

    /// Every helper fails against `remote` with Git's exit code 128 and
    /// words that hold one fragment of each group; none answers, least of
    /// all with "no such ref"; the failure counts as an unreachable remote;
    /// and nothing is left behind.
    fn fails_everywhere(&self, remote: &str, fragments: &[&[&str]]) {
        let holds = |helper: &str, detail: &str| {
            for group in fragments {
                assert!(
                    group.iter().any(|fragment| detail.contains(fragment)),
                    "{helper}: {group:?} not in {detail:?}"
                );
            }
        };
        let answers = self.ask(remote);
        assert_eq!(answers.len(), COMMANDS);
        for (helper, answer) in answers {
            let error = match answer {
                Ok(answer) => panic!("{helper} answered {answer} where the remote did not"),
                Err(error) => error,
            };
            match &error {
                Error::Command {
                    command,
                    code,
                    detail,
                } => {
                    assert_eq!(
                        (command.as_str(), *code),
                        ("git", 128),
                        "{helper}: {detail}"
                    );
                    holds(helper, detail);
                }
                other => panic!("{helper}: {other:?}"),
            }
            assert!(!error.is_local_ref_lock(), "{helper}: {error:?}");
            match error.remote_unreachable() {
                Error::Transient {
                    detail,
                    unanswered: false,
                } => holds(helper, &detail),
                other => panic!("{helper}: {other:?}"),
            }
        }
        self.left_nothing(remote);
    }

    /// Every helper is stopped at its bound against `remote`: a listing
    /// [`LIMIT`] after it began, a fetch once it has reported nothing for
    /// as long. Each failure counts as an unreachable remote, and nothing is
    /// left. `after` runs when a call has returned.
    fn stops_everywhere(&self, remote: &str, or_unfinished: bool, after: impl Fn()) {
        set_network_limits(LIMIT, LIMIT);
        let helpers = self.helpers(remote);
        assert_eq!(helpers.len(), COMMANDS);
        for (helper, read, call) in helpers {
            let started = Instant::now();
            let result = call();
            let elapsed = started.elapsed();
            after();
            let error = match result {
                Ok(answer) => panic!("{helper} answered {answer} where the remote did not"),
                Err(error) => error,
            };
            let (subcommand, bound) = match read {
                Read::Listing => ("git ls-remote", Bound::Total(LIMIT)),
                Read::Fetch => ("git fetch", Bound::Quiet(LIMIT)),
            };
            match &error {
                Error::Stopped {
                    command,
                    bound: stopped,
                    ..
                } => assert_eq!(
                    (command.as_str(), *stopped),
                    (subcommand, bound),
                    "{helper}"
                ),
                Error::Unfinished { command, .. } if or_unfinished => {
                    assert_eq!(command, subcommand, "{helper}");
                }
                other => panic!("{helper}: {other:?}"),
            }
            assert!(
                elapsed >= LIMIT && elapsed < LIMIT + STOPPING,
                "{helper}: {elapsed:?}"
            );
            assert!(
                matches!(
                    error.remote_unreachable(),
                    Error::Transient {
                        unanswered: false,
                        ..
                    }
                ),
                "{helper}"
            );
        }
        self.left_nothing(remote);
    }
}

/// What a helper reads from a remote, which decides its bound.
#[derive(Clone, Copy)]
enum Read {
    Listing,
    Fetch,
}

type Helper<'a> = (&'static str, Read, Box<dyn Fn() -> Result<String> + 'a>);

/// How many Git commands [`Stage::ask`] runs, one for each helper.
const COMMANDS: usize = 10;

/// False when this Git cannot speak HTTP at all, which a test then has
/// nothing to say about; on CI that is a failure, not a reason to skip.
fn speaks_http(stage: &Stage) -> bool {
    let programs = stage.repo.run(["--exec-path"]).unwrap().stdout;
    let helper = Path::new(programs.trim()).join("git-remote-http");
    if helper.exists() {
        return true;
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "{helper:?} is missing: the HTTP cases cannot run"
    );
    eprintln!("skipped: {helper:?} is missing, so this Git cannot speak HTTP");
    false
}

fn url(scheme: &str, port: u16) -> String {
    format!("{scheme}://127.0.0.1:{port}/x.git")
}

/// One fault row for an HTTP server that answers every request alike.
fn http_fails(status_line: &str, headers: &[(&str, &str)], body: &[u8], fragment: &str) {
    let stage = Stage::new();
    if !speaks_http(&stage) {
        return;
    }
    let server = Listener::http(status_line, headers, body);
    let remote = stage.remote(&url("http", server.port));
    stage.fails_everywhere(&remote, &[&[fragment]]);
    assert!(server.served() >= COMMANDS, "{}", server.served());
}

#[test]
fn a_refused_git_port_is_a_failed_command() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    let refused = refused_port();
    let remote = stage.remote(&url("git", refused.port));
    stage.fails_everywhere(&remote, &[&["unable to connect"]]);
}

/// The one row without a single class. Git speaks first on this transport,
/// and what it meets depends on how far it had got when the peer closed: a
/// reset or an end of the stream while it reads (exit 128, one of three
/// sentences), a refused write in a fetch (exit 128), or a refused write in
/// a listing, which ends that Git by `SIGPIPE`. The last is
/// [`Error::Terminated`], which no caller repeats or counts as an
/// unreachable remote today. No outcome is an answer.
#[test]
fn a_git_peer_that_closes_at_once_is_a_failed_command_or_a_broken_pipe() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    let peer = Listener::closing();
    let remote = stage.remote(&url("git", peer.port));
    let gone = [
        "read error",
        "hung up",
        "Could not read from remote repository",
        "packet write failed",
    ];
    for (helper, answer) in stage.ask(&remote) {
        let error = match answer {
            Ok(answer) => panic!("{helper} answered {answer} where the remote did not"),
            Err(error) => error,
        };
        assert!(!error.is_local_ref_lock(), "{helper}: {error:?}");
        match &error {
            Error::Command {
                code: 128, detail, ..
            } => {
                assert!(
                    gone.iter().any(|fragment| detail.contains(fragment)),
                    "{helper}: {detail:?}"
                );
                let told = error.remote_unreachable();
                assert!(told.is_transient() && !told.is_unanswered(), "{told:?}");
            }
            Error::Terminated { status, .. } => {
                assert!(status.contains("SIGPIPE"), "{helper}: {status}");
                let told = error.remote_unreachable();
                assert!(matches!(told, Error::Terminated { .. }), "{told:?}");
            }
            other => panic!("{helper}: {other:?}"),
        }
    }
    stage.left_nothing(&remote);
    assert!(peer.served() >= COMMANDS, "{}", peer.served());
}

#[test]
fn a_git_peer_that_answers_with_something_else_is_a_failed_command() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    let peer = Listener::garbage();
    let remote = stage.remote(&url("git", peer.port));
    stage.fails_everywhere(&remote, &[&["protocol error"]]);
    assert!(peer.served() >= COMMANDS, "{}", peer.served());
}

#[test]
fn a_refused_http_port_is_a_failed_command() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    if !speaks_http(&stage) {
        return;
    }
    let refused = refused_port();
    let remote = stage.remote(&url("http", refused.port));
    // The rest of the sentence is curl's.
    stage.fails_everywhere(&remote, &[&["unable to access"]]);
}

#[test]
fn an_http_page_that_is_no_repository_is_a_failed_command() {
    if !apart!() {
        return;
    }
    http_fails(
        "200 OK",
        &[("Content-Type", "text/html")],
        b"<html>login</html>\n",
        "is this a git repository?",
    );
}

#[test]
fn an_http_answer_of_the_right_type_that_is_no_listing_is_a_failed_command() {
    if !apart!() {
        return;
    }
    http_fails(
        "200 OK",
        &[(
            "Content-Type",
            "application/x-git-upload-pack-advertisement",
        )],
        b"garbage\n",
        "protocol error",
    );
}

#[test]
fn an_http_remote_that_wants_a_password_nobody_gives_is_a_failed_command() {
    if !apart!() {
        return;
    }
    http_fails(
        "401 Unauthorized",
        &[("WWW-Authenticate", "Basic realm=\"t\"")],
        b"",
        "terminal prompts disabled",
    );
}

/// The helper is asked once and told once that its answer was refused, and
/// nobody is asked on a terminal although nothing forbids that here.
#[test]
fn an_http_remote_that_refuses_the_password_of_the_helper_is_a_failed_command() {
    if !apart!(("GIT_TERMINAL_PROMPT", UNSET)) {
        return;
    }
    assert!(std::env::var_os("GIT_TERMINAL_PROMPT").is_none());
    let stage = Stage::new();
    if !speaks_http(&stage) {
        return;
    }
    let log = stage.at("helper.log");
    let helper = wrong_password_helper(stage.directory.path(), &log);
    stage
        .repo
        .run([
            "config",
            "--add",
            "credential.helper",
            &format!("!{}", quoted(&helper)),
        ])
        .unwrap();
    let server = Listener::http(
        "401 Unauthorized",
        &[("WWW-Authenticate", "Basic realm=\"t\"")],
        b"",
    );
    let remote = stage.remote(&url("http", server.port));
    stage.fails_everywhere(&remote, &[&["Authentication failed"]]);
    let log = fs::read_to_string(log).unwrap();
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        ["get", "erase"].repeat(COMMANDS)
    );
    assert!(server.served() >= 2 * COMMANDS, "{}", server.served());
}

#[test]
fn an_http_remote_that_forbids_is_a_failed_command() {
    if !apart!() {
        return;
    }
    http_fails(
        "403 Forbidden",
        &[],
        b"",
        "The requested URL returned error: 403",
    );
}

#[test]
fn an_http_remote_that_fails_inside_is_a_failed_command() {
    if !apart!() {
        return;
    }
    http_fails(
        "500 Internal Server Error",
        &[],
        b"",
        "The requested URL returned error: 500",
    );
}

#[test]
fn an_http_remote_that_does_not_exist_is_a_failed_command() {
    if !apart!() {
        return;
    }
    http_fails("404 Not Found", &[], b"", "not found");
}

/// A TLS failure that needs no certificate: the peer closes before the
/// handshake.
#[test]
fn an_https_peer_that_closes_at_once_is_a_failed_command() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    if !speaks_http(&stage) {
        return;
    }
    let peer = Listener::closing();
    let remote = stage.remote(&url("https", peer.port));
    stage.fails_everywhere(&remote, &[&["unable to access"]]);
    assert!(peer.served() >= COMMANDS, "{}", peer.served());
}

#[test]
fn a_path_that_does_not_exist_is_a_failed_command() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    let remote = stage.remote(stage.at("nowhere.git").to_str().unwrap());
    stage.fails_everywhere(
        &remote,
        &[
            &["does not appear to be a git repository"],
            &["Could not read from remote repository"],
        ],
    );
}

/// Denied key, unknown host key, refused port, missing repository: each is
/// the sentence `ssh` printed, followed by Git's own.
#[test]
fn an_ssh_that_fails_is_a_failed_command_with_its_own_words() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    for (name, line, status) in SSH_FAILURES {
        let ssh = failing_ssh(stage.directory.path(), name, line, status);
        stage
            .repo
            .run(["config", "core.sshCommand", &quoted(&ssh)])
            .unwrap();
        let remote = stage.remote("ssh://git@127.0.0.1/x.git");
        stage.fails_everywhere(
            &remote,
            &[&[line], &["Could not read from remote repository"]],
        );
    }
}

#[test]
fn a_healthy_remote_answers_with_the_ref_or_with_nothing() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    let (path, main) = stage.healthy();
    let repo = &stage.repo;
    for url in [path.clone(), format!("file://{path}")] {
        let remote = stage.remote(&url);
        let row = format!("{main}\trefs/heads/main\n");
        assert_eq!(repo.remote_refs(&remote, &MAIN).unwrap(), row);
        assert_eq!(
            repo.remote_refs_bytes(&remote, &MAIN).unwrap(),
            row.as_bytes()
        );
        assert_eq!(repo.remote_heads(&remote).unwrap(), row);
        assert_eq!(
            repo.remote_default_branch(&remote).unwrap().as_deref(),
            Some("main")
        );
        assert_eq!(
            repo.remote_branch_oid(&remote, "main", "main")
                .unwrap()
                .as_deref(),
            Some(main.as_str())
        );
        let shared = SharedListing {
            tip: main.clone(),
            rows: String::new(),
        };
        assert_eq!(
            repo.remote_refs_with_shared(&remote, "main", &[]).unwrap(),
            shared
        );
        // The shared branch among the patterns as well is one row: Git
        // lists a ref once, whatever number of patterns it matches.
        assert_eq!(
            repo.remote_refs_with_shared(&remote, "main", &MAIN)
                .unwrap(),
            shared
        );

        let absent = ["refs/heads/absent"];
        assert_eq!(repo.remote_refs(&remote, &absent).unwrap(), "");
        assert_eq!(repo.remote_refs_bytes(&remote, &absent).unwrap(), b"");
        assert_eq!(
            repo.remote_branch_oid(&remote, "absent", "main").unwrap(),
            None
        );
        assert_eq!(
            repo.remote_refs_with_shared(&remote, "main", &absent)
                .unwrap(),
            shared
        );
        // A remote without the shared branch has answered, but its answer
        // is refused as one that holds no refs would be.
        no_shared_branch(repo.remote_branch_oid(&remote, "main", "absent"), "absent");
        no_shared_branch(
            repo.remote_refs_with_shared(&remote, "absent", &MAIN),
            "absent",
        );
        match repo.fetch_branch(&remote, "absent") {
            Err(Error::Command {
                code: 128, detail, ..
            }) => assert!(detail.contains("couldn't find remote ref"), "{detail}"),
            other => panic!("{other:?}"),
        }

        repo.fetch_objects(&remote, "refs/heads/main").unwrap();
        assert_eq!(stage.refs(&format!("refs/remotes/{remote}")), "");
        assert_eq!(repo.fetch_branch(&remote, "main").unwrap(), main);
        repo.fetch_branch_objects(&remote, "main", &main).unwrap();
        repo.fetch_mirror(&remote, &MIRROR).unwrap();
        assert_eq!(
            stage.refs("refs/test-mirror"),
            format!("{main} commit\trefs/test-mirror/main\n")
        );
        repo.run(["update-ref", "-d", "refs/test-mirror/main"])
            .unwrap();
    }
}

// Git lists every ref whose name ends in a pattern asked for. A listing
// with the shared branch shows branches and tags alone, and leaves out a
// row that Git lists only because its name ends in the shared branch's; a
// row that ends in a pattern of the caller stays the caller's to refuse.
#[test]
fn a_listing_with_the_shared_branch_shows_no_ref_that_merely_ends_in_its_name() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    let (path, main) = stage.healthy();
    let bare = GitRepo::at(Path::new(&path));
    for reference in [
        "refs/original/refs/heads/main",
        "refs/original/refs/heads/task",
        "refs/heads/old/refs/heads/main",
        "refs/tags/old/refs/heads/main",
    ] {
        bare.run(["update-ref", reference, &main]).unwrap();
    }
    let repo = &stage.repo;
    let remote = stage.remote(&path);
    // The plain listing shows each ref that ends in the name.
    assert_eq!(repo.remote_refs(&remote, &MAIN).unwrap().lines().count(), 4);
    let shared = SharedListing {
        tip: main.clone(),
        rows: String::new(),
    };
    assert_eq!(
        repo.remote_refs_with_shared(&remote, "main", &[]).unwrap(),
        shared
    );
    assert_eq!(
        repo.remote_refs_with_shared(
            &remote,
            "main",
            &["refs/tags/workspace-mgr/archive-registry/*"]
        )
        .unwrap(),
        shared
    );
    assert_eq!(
        repo.remote_branch_oid(&remote, "task", "main").unwrap(),
        None
    );
    // A branch asked for is a row even when its name ends in the shared
    // branch's.
    assert_eq!(
        repo.remote_branch_oid(&remote, "old/refs/heads/main", "main")
            .unwrap()
            .as_deref(),
        Some(main.as_str())
    );
    // A branch whose name merely ends in the one asked for is refused, as
    // it always was.
    bare.run(["update-ref", "refs/heads/old/refs/heads/task", &main])
        .unwrap();
    let error = repo
        .remote_branch_oid(&remote, "task", "main")
        .unwrap_err()
        .to_string();
    assert!(error.contains("unexpected remote ref"), "{error}");
    // Nothing but branches and tags is asked for.
    let error = repo
        .remote_refs_with_shared(&remote, "main", &["refs/original/*"])
        .unwrap_err()
        .to_string();
    assert!(error.contains("branches and tags only"), "{error}");
}

/// `answer` is the refusal of an answer without the shared branch `shared`:
/// an error that may differ when repeated, and no listing in which nothing
/// matched.
fn no_shared_branch<T: std::fmt::Debug>(answer: Result<T>, shared: &str) {
    match answer {
        Err(Error::Transient {
            detail,
            unanswered: false,
        }) => assert!(
            detail.contains(&format!(
                "answered a listing of its refs without the shared branch {shared:?}"
            )),
            "{detail}"
        ),
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_empty_remote_answers_a_plain_listing_with_nothing_and_fails_a_fetch_or_a_shared_listing() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    let (path, _) = stage.bare("empty.git", &[]);
    let repo = &stage.repo;
    for url in [path.clone(), format!("file://{path}")] {
        let remote = stage.remote(&url);
        assert_eq!(repo.remote_refs(&remote, &MAIN).unwrap(), "");
        assert_eq!(repo.remote_refs_bytes(&remote, &MAIN).unwrap(), b"");
        assert_eq!(repo.remote_heads(&remote).unwrap(), "");
        assert_eq!(repo.remote_default_branch(&remote).unwrap(), None);
        no_shared_branch(repo.remote_branch_oid(&remote, "main", "main"), "main");
        no_shared_branch(repo.remote_branch_oid(&remote, "task", "main"), "main");
        no_shared_branch(repo.remote_refs_with_shared(&remote, "main", &[]), "main");
        for fetch in [
            repo.fetch_branch(&remote, "main").map(drop),
            repo.fetch_objects(&remote, "refs/heads/main"),
        ] {
            match fetch {
                Err(Error::Command {
                    code: 128, detail, ..
                }) => assert!(detail.contains("couldn't find remote ref"), "{detail}"),
                other => panic!("{other:?}"),
            }
        }
        repo.fetch_mirror(&remote, &MIRROR).unwrap();
        stage.left_nothing(&remote);
    }
}

// Git reads an empty 200 that is not a smart answer as the `info/refs` of a
// dumb server without refs, so a broken intermediary looks like an empty
// remote. The plain listings and the pruning fetch take it as such; the
// callers whose decision rests on an absence require the shared branch in
// the answer as well, and refuse it. See docs/architecture.md.
#[test]
fn an_empty_http_200_is_read_by_git_as_a_remote_without_refs() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    if !speaks_http(&stage) {
        return;
    }
    let (path, main) = stage.healthy();
    let healthy = stage.remote(&path);
    let server = Listener::http("200 OK", &[("Content-Type", "text/plain")], b"");
    let remote = stage.remote(&url("http", server.port));
    let repo = &stage.repo;

    assert_eq!(repo.remote_refs(&remote, &MAIN).unwrap(), "");
    assert_eq!(
        repo.remote_refs_bytes(&remote, &MAIN).unwrap(),
        Vec::<u8>::new()
    );
    assert_eq!(repo.remote_heads(&remote).unwrap(), "");
    assert_eq!(repo.remote_default_branch(&remote).unwrap(), None);
    no_shared_branch(repo.remote_branch_oid(&remote, "main", "main"), "main");
    no_shared_branch(repo.remote_branch_oid(&remote, "task", "main"), "main");
    no_shared_branch(repo.remote_refs_with_shared(&remote, "main", &[]), "main");
    for fetch in [
        repo.fetch_branch(&remote, "main").map(drop),
        repo.fetch_objects(&remote, "refs/heads/main"),
    ] {
        match fetch {
            Err(Error::Command {
                code: 128, detail, ..
            }) => assert!(detail.contains("couldn't find remote ref"), "{detail}"),
            other => panic!("{other:?}"),
        }
    }

    repo.fetch_mirror(&healthy, &MIRROR).unwrap();
    assert_eq!(
        stage.refs("refs/test-mirror"),
        format!("{main} commit\trefs/test-mirror/main\n")
    );
    repo.fetch_mirror(&remote, &MIRROR).unwrap();
    assert_eq!(stage.refs("refs/test-mirror"), "");
    assert!(server.served() >= COMMANDS, "{}", server.served());
    stage.left_nothing(&remote);
}

// The same reading of a page that is one line without an end: Git checks a
// line of a dumb listing only when it ends, so the page counts as no refs,
// where the same page with a newline is refused. A listing with the shared
// branch refuses it as well.
#[test]
fn an_http_200_page_of_one_unended_line_is_read_by_git_as_a_remote_without_refs() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    if !speaks_http(&stage) {
        return;
    }
    let page = b"<html>login</html>";
    let server = Listener::http("200 OK", &[("Content-Type", "text/html")], page);
    let remote = stage.remote(&url("http", server.port));
    let repo = &stage.repo;
    assert_eq!(repo.remote_refs(&remote, &MAIN).unwrap(), "");
    assert_eq!(repo.remote_refs_bytes(&remote, &MAIN).unwrap(), b"");
    assert_eq!(repo.remote_heads(&remote).unwrap(), "");
    assert_eq!(repo.remote_default_branch(&remote).unwrap(), None);
    no_shared_branch(repo.remote_branch_oid(&remote, "task", "main"), "main");
    no_shared_branch(repo.remote_refs_with_shared(&remote, "main", &[]), "main");
    repo.fetch_mirror(&remote, &MIRROR).unwrap();
    assert!(repo.fetch_branch(&remote, "main").is_err());
    stage.left_nothing(&remote);
}

#[test]
fn a_git_peer_that_says_nothing_is_stopped_at_the_limit() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    let peer = Listener::silent();
    let remote = stage.remote(&url("git", peer.port));
    stage.stops_everywhere(&remote, false, || ());
    assert!(peer.served() >= 1, "no Git got as far as the peer");
}

#[test]
fn an_http_peer_that_says_nothing_is_stopped_at_the_limit() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    if !speaks_http(&stage) {
        return;
    }
    let peer = Listener::silent();
    let remote = stage.remote(&url("http", peer.port));
    stage.stops_everywhere(&remote, false, || ());
}

#[test]
fn an_https_peer_that_says_nothing_is_stopped_at_the_limit() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    if !speaks_http(&stage) {
        return;
    }
    let peer = Listener::silent();
    let remote = stage.remote(&url("https", peer.port));
    stage.stops_everywhere(&remote, false, || ());
}

#[test]
fn an_ssh_that_says_nothing_is_stopped_at_the_limit() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    let pids = stage.at("ssh-pids");
    let ssh = hanging(stage.directory.path(), "ssh-silent", &pids);
    stage
        .repo
        .run(["config", "core.sshCommand", &quoted(&ssh)])
        .unwrap();
    let remote = stage.remote("ssh://git@127.0.0.1/x.git");
    // Git waits for its `ssh`, so it is Git that is stopped; `Unfinished`
    // would be a Git that ended by itself and left the stand-in behind.
    stage.stops_everywhere(&remote, true, || {
        end(&pids);
    });
    end(&pids);
}

/// Every read has a bound, and these are the bounds of a real run: a
/// listing that has not finished after 60 s and a fetch that has reported
/// nothing for 60 s are stopped.
#[test]
fn every_read_from_a_remote_is_bounded() {
    assert_eq!(listing_bound(), Bound::Total(Duration::from_secs(60)));
    assert_eq!(fetch_bound(), Bound::Quiet(Duration::from_secs(60)));
}

/// Before its bound a silent peer is waited for, and a peer that goes away
/// ends the call as a failed command, as when it had answered with nothing.
#[test]
fn before_its_bound_a_silent_peer_is_waited_for_until_it_goes_away() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    let peer = Listener::silent();
    let remote = stage.remote(&url("git", peer.port));
    let (send, receive) = mpsc::channel();
    let repo = stage.repo.clone();
    let asked = remote.clone();
    let call = std::thread::spawn(move || {
        let _ = send.send(repo.remote_refs(&asked, &MAIN));
    });
    assert!(matches!(
        receive.recv_timeout(Duration::from_millis(1500)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    drop(peer);
    match receive.recv_timeout(Duration::from_secs(60)).unwrap() {
        Err(Error::Command { code: 128, .. }) => {}
        other => panic!("{other:?}"),
    }
    call.join().unwrap();
    stage.left_nothing(&remote);
}

/// Bytes that do not compress, the same in every run.
fn incompressible(length: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as u8
        })
        .collect()
}

/// A fetch whose pack stops arriving halfway is stopped once it has
/// reported nothing for its limit, and what it had received is no pack a
/// later command could read: at most a temporary file that `git gc`
/// removes. The failure shows what Git had reported, each meter in its last
/// state, although the stand-in still holds Git's error output.
#[test]
fn a_fetch_stopped_in_the_middle_of_a_pack_leaves_nothing_git_misreads() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    // A fetch keeps its pack as a pack (`fetch.unpackLimit` 1), written to
    // `objects/pack` as it arrives, however few objects it holds.
    let files = vec![("large".to_owned(), incompressible(512 * 1024))];
    let (path, main) = stage.bare("large.git", &files);
    let remote = stage.remote(&path);
    let repo = &stage.repo;
    let pid = stage.at("cut-pid");
    let cut = cut_upload_pack(stage.directory.path(), 200_000, &pid);
    let key = format!("remote.{remote}.uploadpack");
    repo.run(["config", &key, &quoted(&cut)]).unwrap();

    // Watches the pack directory while the fetch runs, so that the test
    // fails when the fetch was stopped before any of the pack was written.
    let packs = stage.git_dir().join("objects/pack");
    let watched = packs.clone();
    let (stop, stopped) = mpsc::channel::<()>();
    let watcher = std::thread::spawn(move || {
        let mut largest = 0_u64;
        loop {
            for entry in fs::read_dir(&watched).into_iter().flatten().flatten() {
                if entry.file_name().to_string_lossy().starts_with("tmp_pack_") {
                    let size = entry.metadata().map_or(0, |meta| meta.len());
                    largest = largest.max(size);
                }
            }
            if stopped.recv_timeout(Duration::from_millis(5)).is_ok() {
                return largest;
            }
        }
    });
    set_network_limits(Duration::from_secs(3), Duration::from_secs(3));
    let result = repo.fetch_branch(&remote, "main");
    stop.send(()).unwrap();
    let written = watcher.join().unwrap();
    assert!(written > 0, "the fetch was stopped before the pack began");
    // The stand-in records itself once it has passed on what it passes on,
    // or once Git is gone and takes no more.
    assert!(recorded(&pid, Duration::from_secs(60)));
    assert_eq!(end(&pid), 1);
    match result {
        Err(Error::Stopped { bound, detail, .. }) => {
            assert_eq!(bound, Bound::Quiet(Duration::from_secs(3)));
            assert!(detail.contains("remote: Enumerating objects"), "{detail}");
            assert!(!detail.contains('\r'), "{detail:?}");
        }
        Err(Error::Unfinished { .. }) => {}
        other => panic!("{other:?}"),
    }

    let temporary = |directory: &Path| {
        fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>()
    };
    for name in temporary(&packs) {
        assert!(
            name.starts_with("tmp_pack_") || name.starts_with("tmp_idx_"),
            "{name}"
        );
    }
    stage.left_nothing(&remote);
    repo.run(["gc", "--quiet", "--prune=now"]).unwrap();
    assert_eq!(temporary(&packs), Vec::<String>::new());

    repo.run(["config", "--unset", &key]).unwrap();
    assert_eq!(repo.fetch_branch(&remote, "main").unwrap(), main);
    assert_eq!(
        stage.refs(&format!("refs/remotes/{remote}")),
        format!("{main} commit\trefs/remotes/{remote}/main\n")
    );
}

/// A fetch has no limit on its whole length: one whose pack keeps arriving
/// runs past the time it may go without progress, as often as that time
/// fits into the transfer, and answers.
#[test]
fn a_fetch_that_keeps_reporting_progress_runs_past_its_limit() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    // One object of 3 MiB: fewer objects than `fetch.unpackLimit`, which
    // Git reports nothing about on a pipe unless it keeps their pack.
    let files = vec![("large".to_owned(), incompressible(3 * 1024 * 1024))];
    let (path, main) = stage.bare("slow.git", &files);
    let remote = stage.remote(&path);
    let repo = &stage.repo;
    // 16 KiB every 50 ms at most: the pack alone takes more than 9 s, and
    // Git reports what has arrived about once a second.
    let slow = slow_upload_pack(stage.directory.path(), 16 * 1024, "0.05");
    let key = format!("remote.{remote}.uploadpack");
    repo.run(["config", &key, &quoted(&slow)]).unwrap();
    let limit = Duration::from_secs(4);
    set_network_limits(limit, limit);
    let started = Instant::now();
    let fetched = repo.fetch_branch(&remote, "main");
    let elapsed = started.elapsed();
    assert_eq!(fetched.unwrap(), main);
    assert!(elapsed >= 2 * limit, "{elapsed:?}");
    assert_eq!(
        stage.refs(&format!("refs/remotes/{remote}")),
        format!("{main} commit\trefs/remotes/{remote}/main\n")
    );
    stage.left_nothing("none");
}

/// Over smart HTTP with a protocol before version 2, `git-remote-http`
/// makes the fetch with a `fetch-pack` of its own, which `--keep` does not
/// reach; the pack of one object is still reported as it arrives, and the
/// fetch runs past the time it may go without progress.
#[test]
fn a_fetch_over_http_that_keeps_reporting_progress_runs_past_its_limit() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    if !speaks_http(&stage) {
        return;
    }
    let files = vec![("large".to_owned(), incompressible(3 * 1024 * 1024))];
    let (path, main) = stage.bare("slow.git", &files);
    // 16 KiB every 50 ms at most: the pack alone takes more than 9 s.
    let server = Listener::smart(Path::new(&path), 16 * 1024, Duration::from_millis(50));
    let remote = stage.remote(&url("http", server.port));
    let repo = &stage.repo;
    repo.run(["config", "protocol.version", "0"]).unwrap();
    let limit = Duration::from_secs(4);
    set_network_limits(limit, limit);
    let started = Instant::now();
    let fetched = repo.fetch_branch(&remote, "main");
    let elapsed = started.elapsed();
    assert_eq!(fetched.unwrap(), main);
    assert!(elapsed >= 2 * limit, "{elapsed:?}");
    assert!(server.served() >= 2, "{}", server.served());
    assert_eq!(
        stage.refs(&format!("refs/remotes/{remote}")),
        format!("{main} commit\trefs/remotes/{remote}/main\n")
    );
    stage.left_nothing("none");
}

/// A fetch that reached the remote and could not lock a ref here is told
/// from an unreachable remote: repeating it cannot help.
#[test]
fn a_locked_local_ref_is_not_an_unreachable_remote() {
    if !apart!() {
        return;
    }
    let stage = Stage::new();
    let (path, _) = stage.healthy();
    let remote = stage.remote(&format!("file://{path}"));
    let refs = stage.git_dir().join("refs/remotes").join(&remote);
    fs::create_dir_all(&refs).unwrap();
    fs::write(refs.join("main.lock"), "").unwrap();
    let error = stage.repo.fetch_branch(&remote, "main").unwrap_err();
    assert!(matches!(error, Error::Command { .. }), "{error:?}");
    assert!(error.is_local_ref_lock(), "{error:?}");
    let told = error.remote_unreachable();
    assert!(matches!(told, Error::Message(_)), "{told:?}");
    assert_eq!(stage.refs(&format!("refs/remotes/{remote}")), "");
}
