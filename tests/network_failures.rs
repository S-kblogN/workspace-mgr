//! The compiled binary against remotes that fail: whatever the cause, the
//! command ends with status 2 and Git's own sentence, and neither the
//! checkout nor the remote has changed. The remotes are the listeners and
//! stand-ins the unit tests of `src/git/network_tests.rs` use, on 127.0.0.1.
#![cfg(unix)]

mod common;
#[allow(dead_code)]
#[path = "../src/git/network_faults.rs"]
mod network_faults;

use std::any::Any;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
#[cfg(feature = "test-storage")]
use std::time::{Duration, Instant};

use common::*;
use network_faults::{Listener, SSH_FAILURES, failing_ssh, quoted, refused_port};

const TASK: &str = "20260829-170100-network";
/// What `Error::Command` prints for a Git that exited with 128.
const GIT_FAILED: &str = "workspace-mgr: git failed with exit code 128: ";

/// A managed checkout whose task has unpublished content and whose shared
/// branch is one commit behind the remote, so that each command has work it
/// can only do through the remote.
struct Checkout {
    git: GitFixture,
    home: PathBuf,
}

impl Checkout {
    fn new() -> Self {
        let git = GitFixture::new();
        workspace(&git.seed, ["manage"]);
        git.commit_seed("Add workspace policy");
        git.clone_shared();
        workspace(
            &git.shared,
            [
                "task",
                "create",
                "network",
                "--title",
                "Network",
                "--purpose",
                "Meet remotes that fail.",
                "--timestamp",
                "20260829-170100",
            ],
        );
        document_task(&git.shared.join(TASK));
        std::fs::write(git.shared.join(TASK).join("result.txt"), "a change\n").unwrap();
        std::fs::write(git.seed.join("README.md"), "base\nmore\n").unwrap();
        git.commit_seed("Advance main");
        // Ends the list of credential helpers of any other configuration.
        common::git(&git.shared, ["config", "credential.helper", ""]);
        let home = git.root.join("home");
        std::fs::create_dir(&home).unwrap();
        Self { git, home }
    }

    fn task(&self) -> PathBuf {
        self.git.shared.join(TASK)
    }

    /// The command with the environment of someone who has no Git
    /// configuration, proxy, agent or terminal to be asked on.
    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = binary_command();
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                command.env_remove(name);
            }
        }
        for name in [
            "http_proxy",
            "https_proxy",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "all_proxy",
            "ALL_PROXY",
            "SSH_ASKPASS",
            "SSH_AUTH_SOCK",
        ] {
            command.env_remove(name);
        }
        command
            .args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("xdg"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
            // The sentences asserted are Git's English ones.
            .env("LC_ALL", "C")
            .env("WORKSPACE_MGR_FORMAT", "json")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, verb: Verb) -> Output {
        let (cwd, args) = verb.invocation(self);
        self.command(&cwd, args)
            .output()
            .expect("run workspace-mgr")
    }

    /// Points `origin`, for fetches and pushes alike, at `url`, reached
    /// through `ssh` when one is given.
    fn point_origin(&self, url: &str, ssh: Option<&Path>) {
        let shared = &self.git.shared;
        common::git(shared, ["remote", "set-url", "origin", url]);
        let _ = git_unchecked(shared, ["config", "--unset-all", "core.sshCommand"]);
        if let Some(ssh) = ssh {
            common::git(shared, ["config", "core.sshCommand", &quoted(ssh)]);
        }
    }

    /// Everything a failed command must leave as it was: the refs, the
    /// work tree and the index, `HEAD`, and the refs of the remote, which
    /// is still on disk whatever `origin` points at.
    fn state(&self) -> String {
        let text =
            |repo: &Path, args: &[&str]| String::from_utf8(common::git(repo, args).stdout).unwrap();
        let shared = &self.git.shared;
        format!(
            "refs:\n{}status:\n{}head: {} {}remote:\n{}",
            text(shared, &["for-each-ref"]),
            text(shared, &["status", "--porcelain", "--untracked-files=all"]),
            text(shared, &["symbolic-ref", "HEAD"]).trim(),
            text(shared, &["rev-parse", "HEAD"]),
            text(&self.git.remote, &["for-each-ref"]),
        )
    }
}

#[derive(Clone, Copy, Debug)]
enum Verb {
    Refresh,
    Plan,
    Publish,
}

impl Verb {
    fn invocation(self, checkout: &Checkout) -> (PathBuf, &'static [&'static str]) {
        match self {
            Self::Refresh => (checkout.git.shared.clone(), &["refresh"]),
            Self::Plan => (checkout.task(), &["plan"]),
            Self::Publish => (checkout.task(), &["publish", "-m", "Publish the task"]),
        }
    }
}

/// One way for a remote to fail: the URL to reach it by, the stand-in for
/// `ssh` if it is reached through one, a part of Git's sentence for each
/// group that must be found, the listener if there is one, and whatever
/// else has to live as long as the fault.
struct Fault {
    name: &'static str,
    url: String,
    ssh: Option<PathBuf>,
    sentence: Vec<&'static [&'static str]>,
    listener: Option<Listener>,
    _alive: Box<dyn Any>,
}

fn url(scheme: &str, port: u16) -> String {
    format!("{scheme}://127.0.0.1:{port}/x.git")
}

fn listening(
    name: &'static str,
    scheme: &str,
    listener: Listener,
    sentence: &'static [&'static str],
) -> Fault {
    Fault {
        name,
        url: url(scheme, listener.port),
        ssh: None,
        sentence: vec![sentence],
        listener: Some(listener),
        _alive: Box::new(()),
    }
}

fn answering(
    name: &'static str,
    status_line: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    sentence: &'static [&'static str],
) -> Fault {
    listening(
        name,
        "http",
        Listener::http(status_line, headers, body),
        sentence,
    )
}

/// False when this Git cannot speak HTTP at all; on CI that is a failure,
/// not a reason to skip.
fn speaks_http(checkout: &Checkout) -> bool {
    let programs = common::git(&checkout.git.shared, ["--exec-path"]).stdout;
    let helper = Path::new(String::from_utf8(programs).unwrap().trim()).join("git-remote-http");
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

/// Every fault a command is run against. No row needs a name lookup, a real
/// `ssh` or a server program.
fn faults(checkout: &Checkout) -> Vec<Fault> {
    let root = &checkout.git.root;
    let refused = refused_port();
    let mut faults = vec![
        Fault {
            name: "git:// refused port",
            url: url("git", refused.port),
            ssh: None,
            sentence: vec![&["unable to connect"]],
            listener: None,
            _alive: Box::new(refused),
        },
        listening(
            "git:// answer that is no pkt-line",
            "git",
            Listener::garbage(),
            &["protocol error"],
        ),
        Fault {
            name: "path that does not exist",
            url: root.join("nowhere.git").to_str().unwrap().to_owned(),
            ssh: None,
            sentence: vec![
                &["does not appear to be a git repository"],
                &["Could not read from remote repository"],
            ],
            listener: None,
            _alive: Box::new(()),
        },
    ];
    for (name, line, status) in SSH_FAILURES {
        let sentence: &'static [&'static str] = match name {
            "ssh-denied" => &["Permission denied (publickey)."],
            "ssh-host-key" => &["Host key verification failed."],
            _ => continue,
        };
        faults.push(Fault {
            name,
            url: "ssh://git@127.0.0.1/x.git".to_owned(),
            ssh: Some(failing_ssh(root, name, line, status)),
            sentence: vec![sentence, &["Could not read from remote repository"]],
            listener: None,
            _alive: Box::new(()),
        });
    }
    if speaks_http(checkout) {
        faults.extend([
            answering("http 404", "404 Not Found", &[], b"", &["not found"]),
            answering(
                "http 401 without a credential helper",
                "401 Unauthorized",
                &[("WWW-Authenticate", "Basic realm=\"t\"")],
                b"",
                &["terminal prompts disabled"],
            ),
            answering(
                "http 500",
                "500 Internal Server Error",
                &[],
                b"",
                &["The requested URL returned error: 500"],
            ),
            answering(
                "http 200 html page",
                "200 OK",
                &[("Content-Type", "text/html")],
                b"<html>login</html>\n",
                &["is this a git repository?"],
            ),
            listening(
                "https to a listener that closes",
                "https",
                Listener::closing(),
                &["unable to access"],
            ),
        ]);
    }
    faults
}

/// The command failed with status 2 and Git's sentence, said nothing on
/// standard output, and left `before` as it was.
fn failed_unchanged(checkout: &Checkout, context: &str, output: &Output, before: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(2),
        "{context}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stderr.starts_with(GIT_FAILED), "{context}: {stderr}");
    assert_eq!(stdout, "", "{context}: {stderr}");
    assert_eq!(checkout.state(), before, "{context}: {stderr}");
}

fn fails_against_every_fault(verb: Verb) {
    let checkout = Checkout::new();
    let before = checkout.state();
    let faults = faults(&checkout);
    for fault in &faults {
        let context = format!("{verb:?} against {}", fault.name);
        checkout.point_origin(&fault.url, fault.ssh.as_deref());
        let output = checkout.run(verb);
        failed_unchanged(&checkout, &context, &output, &before);
        let stderr = String::from_utf8_lossy(&output.stderr);
        for group in &fault.sentence {
            assert!(
                group.iter().any(|fragment| stderr.contains(fragment)),
                "{context}: {group:?} not in {stderr}"
            );
        }
        if let Some(listener) = &fault.listener {
            assert!(listener.served() >= 1, "{context}: nobody asked");
        }
    }
    drop(faults);

    // The same checkout against its remote again: the failures cost nothing.
    checkout.point_origin(checkout.git.remote.to_str().unwrap(), None);
    let output = checkout.run(verb);
    assert!(
        output.status.success(),
        "{verb:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_ne!(checkout.state(), before, "{verb:?}");
}

#[test]
fn refresh_fails_with_gits_sentence_and_changes_nothing_whatever_ails_the_remote() {
    fails_against_every_fault(Verb::Refresh);
}

#[test]
fn plan_fails_with_gits_sentence_and_changes_nothing_whatever_ails_the_remote() {
    fails_against_every_fault(Verb::Plan);
}

#[test]
fn publish_fails_with_gits_sentence_and_changes_nothing_whatever_ails_the_remote() {
    fails_against_every_fault(Verb::Publish);
}

/// Over HTTP Git reads an answer `200` without a body, whose content type is
/// not the smart one, as a remote without refs. Each command asks for the
/// shared branch by name first, so the empty answer is still a failure here.
#[test]
fn known_hazard_an_empty_http_answer_fails_refresh_plan_and_publish_as_a_missing_branch() {
    let checkout = Checkout::new();
    if !speaks_http(&checkout) {
        return;
    }
    let before = checkout.state();
    let server = Listener::http("200 OK", &[("Content-Type", "text/plain")], b"");
    checkout.point_origin(&url("http", server.port), None);
    for verb in [Verb::Refresh, Verb::Plan, Verb::Publish] {
        let context = format!("{verb:?} against an empty 200");
        let output = checkout.run(verb);
        failed_unchanged(&checkout, &context, &output, &before);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("couldn't find remote ref refs/heads/main"),
            "{context}: {stderr}"
        );
    }
    assert!(server.served() >= 3, "{}", server.served());
}

/// What a test build lowers both limits of Git's network reads to, and how
/// the stopped fetch is described.
#[cfg(feature = "test-storage")]
const LIMIT_MS: &str = "2000";
#[cfg(feature = "test-storage")]
const STOPPED: &str = "workspace-mgr: git fetch was stopped after 2 s without progress: ";
#[cfg(feature = "test-storage")]
const RETRY: &str = "\nThe Git remote did not answer in time; retry when it can be reached.\n";

/// Against a peer that accepts and then says nothing, the first fetch of
/// the command is stopped once Git has reported no progress for the limit:
/// the command ends with status 2, says that the remote did not answer in
/// time, and has changed nothing. The same checkout then works against its
/// remote. The limit is 60 s; a test build lowers it to 2 s, so an end long
/// before 60 s shows that the limit, and nothing else, stopped the fetch.
#[cfg(feature = "test-storage")]
fn stopped_at_the_limit_when_the_remote_falls_silent(verb: Verb) {
    let checkout = Checkout::new();
    let before = checkout.state();
    let peer = Listener::silent();
    checkout.point_origin(&url("git", peer.port), None);
    let (cwd, args) = verb.invocation(&checkout);
    let started = Instant::now();
    let mut child = checkout
        .command(&cwd, args)
        .env(GIT_NETWORK_LIMIT_ENV, LIMIT_MS)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start workspace-mgr");
    // A command that its limit does not stop is ended here, so that the
    // test fails instead of waiting for the peer.
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() >= Duration::from_secs(30) {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!(
                "{verb:?} against a silent remote was not stopped within 30 s\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let took = started.elapsed();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let context = format!("{verb:?} against a silent remote, ended after {took:?}");
    assert_eq!(
        output.status.code(),
        Some(2),
        "{context}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stderr.starts_with(STOPPED), "{context}: {stderr}");
    assert!(stderr.ends_with(RETRY), "{context}: {stderr}");
    assert_eq!(stdout, "", "{context}: {stderr}");
    assert_eq!(checkout.state(), before, "{context}: {stderr}");
    assert!(peer.served() >= 1, "{context}: nobody asked");
    assert!(took >= Duration::from_secs(2), "{context}: {stderr}");
    drop(peer);

    checkout.point_origin(checkout.git.remote.to_str().unwrap(), None);
    let output = checkout.run(verb);
    assert!(
        output.status.success(),
        "{verb:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_ne!(checkout.state(), before, "{verb:?}");
}

#[cfg(feature = "test-storage")]
#[test]
fn refresh_is_stopped_at_the_limit_when_the_remote_falls_silent() {
    stopped_at_the_limit_when_the_remote_falls_silent(Verb::Refresh);
}

#[cfg(feature = "test-storage")]
#[test]
fn plan_is_stopped_at_the_limit_when_the_remote_falls_silent() {
    stopped_at_the_limit_when_the_remote_falls_silent(Verb::Plan);
}

#[cfg(feature = "test-storage")]
#[test]
fn publish_is_stopped_at_the_limit_when_the_remote_falls_silent() {
    stopped_at_the_limit_when_the_remote_falls_silent(Verb::Publish);
}
