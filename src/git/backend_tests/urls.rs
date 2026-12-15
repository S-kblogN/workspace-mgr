//! The URLs of a remote as the library makes them from `git`'s listing of
//! its configuration, against what `git remote get-url` prints. The answers
//! decide where archives are looked for and one of them names a ref
//! namespace, so they are compared byte for byte.

use sha2::{Digest, Sha256};

use super::environment::{Stage, Variables, staged_in};
use super::*;
use crate::error::Error;

/// `--push` and `--all`, in every combination.
const FORMS: [(bool, bool); 4] = [(false, false), (false, true), (true, false), (true, true)];

/// Exit code, standard output and standard error of a `git remote get-url`.
type Printed = (i32, String, String);

/// One template repository and the user's configuration file of this
/// process. Every case gets a copy of the template in a directory of its
/// own, so no answer kept for an earlier case can serve it.
struct Ground {
    directory: tempfile::TempDir,
    template: GitRepo,
    copies: std::cell::Cell<usize>,
}

impl Ground {
    fn new(format: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let template = init(&base.join("template"), format);
        Self {
            directory,
            template,
            copies: std::cell::Cell::new(0),
        }
    }

    /// The file is replaced and removed, so it must not be the one of
    /// whoever runs the tests: a body run in place would find that home.
    fn user_file() -> PathBuf {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert!(
            home.join(TEST_HOME).is_file(),
            "these tests replace $HOME/.gitconfig and run only in the home the harness made"
        );
        home.join(".gitconfig")
    }

    /// Replaces the user's file as an editor does, so that it is another
    /// file however fast the cases follow each other.
    fn set_global(&self, content: &str) {
        let file = Self::user_file();
        if content.is_empty() {
            let _ = fs::remove_file(&file);
        } else {
            let next = file.with_extension("next");
            fs::write(&next, content).unwrap();
            fs::rename(&next, &file).unwrap();
        }
    }

    fn repo(&self, local: &[u8], global: &str) -> GitRepo {
        let number = self.copies.get();
        self.copies.set(number + 1);
        let base = self.directory.path().canonicalize().unwrap();
        let root = base.join(format!("case-{number}"));
        copy_tree(&self.template.root, &root);
        let config = root.join(".git/config");
        let mut content = fs::read(&config).unwrap();
        content.extend_from_slice(local);
        fs::write(&config, content).unwrap();
        self.set_global(global);
        GitRepo::at(root)
    }
}

fn printed(repo: &GitRepo, expect: Expect, remote: &str, push: bool, all: bool) -> Found {
    agree(repo, expect, |repo| {
        let output = repo.remote_urls(remote, push, all)?;
        // A warning `git` prints beside the URLs is not compared.
        Ok((output.code, output.stdout, String::new()))
    })
}

type Found = std::result::Result<Printed, String>;

#[derive(Clone, Copy)]
enum Want {
    /// The fetch URLs and the push URLs.
    Urls(&'static [&'static str], &'static [&'static str]),
    /// The exit code and a part of what `git` says.
    Refused(i32, &'static str),
}

struct Case {
    label: &'static str,
    local: &'static str,
    global: &'static str,
    remote: &'static str,
    /// Files below the root, with their content.
    files: &'static [(&'static str, &'static str)],
    route: Expect,
    want: Want,
}

fn lines(urls: &[&str], all: bool) -> String {
    let shown = if all { urls.len() } else { 1 };
    urls.iter()
        .take(shown)
        .map(|url| format!("{url}\n"))
        .collect()
}

/// Asks for the four forms and holds each against the URLs expected, and
/// against `git` where the route says the two agree.
fn check_urls(
    repo: &GitRepo,
    route: Expect,
    remote: &str,
    fetch: &[&str],
    push: &[&str],
    label: &str,
) {
    for (pushed, all) in FORMS {
        let found = printed(repo, route, remote, pushed, all);
        let bytes = agree(repo, route, |repo| {
            repo.remote_urls_bytes(remote, pushed, all)
        });
        if matches!(route, Expect::Unsupported | Expect::Refused) {
            assert!(found.unwrap_err().contains(UNSUPPORTED), "{label}");
            assert!(bytes.unwrap_err().contains(UNSUPPORTED), "{label}");
            continue;
        }
        let (code, stdout, _) = found.unwrap_or_else(|error| panic!("{label}: {error}"));
        let urls = if pushed { push } else { fetch };
        let wanted = lines(urls, all);
        assert_eq!(
            (code, stdout),
            (0, wanted.clone()),
            "{label} {pushed} {all}"
        );
        assert_eq!(bytes.unwrap(), wanted.into_bytes(), "{label}");
    }
}

/// Asks for the four forms, which the program refuses as `git` does, in
/// `git`'s words; where the route says so `git` exits with `code`.
fn check_refused(repo: &GitRepo, route: Expect, remote: &str, code: i32, said: &str, label: &str) {
    let own_words = said.strip_prefix("error: ").unwrap_or(said);
    for (pushed, all) in FORMS {
        let error = printed(repo, route, remote, pushed, all).unwrap_err();
        assert!(error.contains(own_words), "{label}: {error}");
        if route == Expect::Same {
            let git = Oracle(repo).remote_urls(remote, pushed, all);
            let git = git.unwrap_err().to_string();
            let exit = format!("exit code {code}:");
            assert!(git.contains(&exit) && git.contains(said), "{label}: {git}");
        }
        let bytes = agree(repo, route, |repo| {
            repo.remote_urls_bytes(remote, pushed, all)
        });
        assert!(bytes.unwrap_err().contains(own_words), "{label}");
    }
}

/// The probed cases with an empty URL, which clears the list since Git
/// 2.46 and is a URL of its own before: refused, as no `git` is asked
/// which release it is.
const EMPTIED: [&str; 3] = [
    "empty url value resets the list",
    "empty url value last",
    "remote.o.pushurl empty resets",
];

fn check(ground: &Ground, case: &Case) {
    let route = match EMPTIED.contains(&case.label) {
        true => Expect::Unsupported,
        false => case.route,
    };
    let case = &Case { route, ..*case };
    let repo = ground.repo(case.local.as_bytes(), case.global);
    for (file, content) in case.files {
        let path = repo.root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    match case.want {
        Want::Urls(fetch, push) => {
            check_urls(&repo, case.route, case.remote, fetch, push, case.label);
        }
        Want::Refused(code, said) => {
            check_refused(&repo, case.route, case.remote, code, said, case.label);
        }
    }
}

// The cases `git` 2.54 was probed with, and what it printed for each.
#[rustfmt::skip]
const CASES: &[Case] = &[
    Case { label: "plain https", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o/r.git"], &["https://example.invalid/o/r.git"]) },
    Case { label: "scp-like", local: "[remote \"o\"]\n\turl = git@example.invalid:o/r.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["git@example.invalid:o/r.git"], &["git@example.invalid:o/r.git"]) },
    Case { label: "ssh with default port", local: "[remote \"o\"]\n\turl = ssh://git@example.invalid:22/o/r.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://git@example.invalid:22/o/r.git"], &["ssh://git@example.invalid:22/o/r.git"]) },
    Case { label: "upper-case scheme and host", local: "[remote \"o\"]\n\turl = HTTPS://Example.INVALID/O/R.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["HTTPS://Example.INVALID/O/R.git"], &["HTTPS://Example.INVALID/O/R.git"]) },
    Case { label: "trailing slash", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o/r/"], &["https://example.invalid/o/r/"]) },
    Case { label: "no path", local: "[remote \"o\"]\n\turl = https://example.invalid\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid"], &["https://example.invalid"]) },
    Case { label: "file url", local: "[remote \"o\"]\n\turl = file:///tmp/some/repo.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["file:///tmp/some/repo.git"], &["file:///tmp/some/repo.git"]) },
    Case { label: "absolute path", local: "[remote \"o\"]\n\turl = /tmp/some/repo.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["/tmp/some/repo.git"], &["/tmp/some/repo.git"]) },
    Case { label: "relative path", local: "[remote \"o\"]\n\turl = ../sibling/repo\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["../sibling/repo"], &["../sibling/repo"]) },
    Case { label: "path with spaces", local: "[remote \"o\"]\n\turl = \"/tmp/with space/repo\"\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["/tmp/with space/repo"], &["/tmp/with space/repo"]) },
    Case { label: "user and password", local: "[remote \"o\"]\n\turl = https://user:pa55@example.invalid/o/r.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://user:pa55@example.invalid/o/r.git"], &["https://user:pa55@example.invalid/o/r.git"]) },
    Case { label: "percent encoding", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r%20x%2Fy.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o/r%20x%2Fy.git"], &["https://example.invalid/o/r%20x%2Fy.git"]) },
    Case { label: "unicode path", local: "[remote \"o\"]\n\turl = https://example.invalid/o/répô.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o/répô.git"], &["https://example.invalid/o/répô.git"]) },
    Case { label: "query and fragment", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git?x=1#frag\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o/r.git?x=1"], &["https://example.invalid/o/r.git?x=1"]) },
    Case { label: "ipv6 host with port", local: "[remote \"o\"]\n\turl = ssh://git@[::1]:2222/o/r.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://git@[::1]:2222/o/r.git"], &["ssh://git@[::1]:2222/o/r.git"]) },
    Case { label: "tilde path", local: "[remote \"o\"]\n\turl = ~/repos/r.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["~/repos/r.git"], &["~/repos/r.git"]) },
    Case { label: "ssh with ~user path", local: "[remote \"o\"]\n\turl = ssh://example.invalid/~user/r.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://example.invalid/~user/r.git"], &["ssh://example.invalid/~user/r.git"]) },
    Case { label: "windows-like path", local: "[remote \"o\"]\n\turl = C:/repos/r.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["C:/repos/r.git"], &["C:/repos/r.git"]) },
    Case { label: "git protocol", local: "[remote \"o\"]\n\turl = git://example.invalid/o/r.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["git://example.invalid/o/r.git"], &["git://example.invalid/o/r.git"]) },
    Case { label: "ext transport", local: "[remote \"o\"]\n\turl = \"ext::ssh -p 2222 example.invalid %S /o/r\"\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ext::ssh -p 2222 example.invalid %S /o/r"], &["ext::ssh -p 2222 example.invalid %S /o/r"]) },
    Case { label: "double slashes and dot segments", local: "[remote \"o\"]\n\turl = https://example.invalid//o/./r/../r.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid//o/./r/../r.git"], &["https://example.invalid//o/./r/../r.git"]) },
    Case { label: "empty user@", local: "[remote \"o\"]\n\turl = ssh://@example.invalid/o/r.git\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://@example.invalid/o/r.git"], &["ssh://@example.invalid/o/r.git"]) },
    Case { label: "two urls", local: "[remote \"o\"]\n\turl = https://a.invalid/r\n\turl = https://b.invalid/r\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://a.invalid/r", "https://b.invalid/r"], &["https://a.invalid/r", "https://b.invalid/r"]) },
    Case { label: "url and pushurl", local: "[remote \"o\"]\n\turl = https://a.invalid/r\n\tpushurl = ssh://git@a.invalid/r\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://a.invalid/r"], &["ssh://git@a.invalid/r"]) },
    Case { label: "url and two pushurls", local: "[remote \"o\"]\n\turl = https://a.invalid/r\n\tpushurl = ssh://git@a.invalid/r\n\tpushurl = ssh://git@b.invalid/r\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://a.invalid/r"], &["ssh://git@a.invalid/r", "ssh://git@b.invalid/r"]) },
    Case { label: "only pushurl", local: "[remote \"o\"]\n\tpushurl = ssh://git@a.invalid/r\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["o"], &["ssh://git@a.invalid/r"]) },
    Case { label: "section with only fetch refspec", local: "[remote \"o\"]\n\tfetch = +refs/heads/*:refs/remotes/o/*\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["o"], &["o"]) },
    Case { label: "no such remote", local: "", global: "", remote: "absent", files: &[], route: Expect::Same, want: Want::Refused(2, "error: No such remote 'absent'") },
    Case { label: "name is itself a url", local: "", global: "", remote: "https://example.invalid/o/r.git", files: &[], route: Expect::Same, want: Want::Refused(2, "error: No such remote 'https://example.invalid/o/r.git'") },
    Case { label: "name with dots", local: "[remote \"my.remote\"]\n\turl = https://a.invalid/r\n", global: "", remote: "my.remote", files: &[], route: Expect::Same, want: Want::Urls(&["https://a.invalid/r"], &["https://a.invalid/r"]) },
    Case { label: "name differs in case", local: "[remote \"Origin\"]\n\turl = https://a.invalid/r\n", global: "", remote: "origin", files: &[], route: Expect::Same, want: Want::Refused(2, "error: No such remote 'origin'") },
    Case { label: "empty url value resets the list", local: "[remote \"o\"]\n\turl = https://a.invalid/r\n\turl =\n\turl = https://b.invalid/r\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://b.invalid/r"], &["https://b.invalid/r"]) },
    Case { label: "empty url value last", local: "[remote \"o\"]\n\turl = https://a.invalid/r\n\turl =\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["o"], &["o"]) },
    Case { label: "value-less url key", local: "[remote \"o\"]\n\turl\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Refused(128, "error: missing value for 'remote.o.url'") },
    Case { label: "url in global and local", local: "[remote \"o\"]\n\turl = https://local.invalid/r\n", global: "[remote \"o\"]\n\turl = https://global.invalid/r\n", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://global.invalid/r", "https://local.invalid/r"], &["https://global.invalid/r", "https://local.invalid/r"]) },
    Case { label: "insteadOf local", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n[url \"ssh://git@example.invalid/\"]\n\tinsteadOf = https://example.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://git@example.invalid/o/r.git"], &["ssh://git@example.invalid/o/r.git"]) },
    Case { label: "insteadOf global", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n", global: "[url \"ssh://git@example.invalid/\"]\n\tinsteadOf = https://example.invalid/\n", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://git@example.invalid/o/r.git"], &["ssh://git@example.invalid/o/r.git"]) },
    Case { label: "longest insteadOf wins", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n[url \"ssh://short/\"]\n\tinsteadOf = https://example.invalid/\n[url \"ssh://long/\"]\n\tinsteadOf = https://example.invalid/o/\n[url \"ssh://shorter/\"]\n\tinsteadOf = https://\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://long/r.git"], &["ssh://long/r.git"]) },
    Case { label: "equal-length insteadOf: first section wins", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n[url \"ssh://first/\"]\n\tinsteadOf = https://example.invalid/\n[url \"ssh://second/\"]\n\tinsteadOf = https://example.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://first/o/r.git"], &["ssh://first/o/r.git"]) },
    Case { label: "equal-length, global vs local", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n[url \"ssh://local/\"]\n\tinsteadOf = https://example.invalid/\n", global: "[url \"ssh://global/\"]\n\tinsteadOf = https://example.invalid/\n", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://global/o/r.git"], &["ssh://global/o/r.git"]) },
    Case { label: "insteadOf is not applied twice", local: "[remote \"o\"]\n\turl = aa://x/r\n[url \"bb://\"]\n\tinsteadOf = aa://\n[url \"cc://\"]\n\tinsteadOf = bb://\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["bb://x/r"], &["bb://x/r"]) },
    Case { label: "insteadOf equals the whole url", local: "[remote \"o\"]\n\turl = gh:\n[url \"https://example.invalid/\"]\n\tinsteadOf = gh:\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/"], &["https://example.invalid/"]) },
    Case { label: "insteadOf shorthand prefix", local: "[remote \"o\"]\n\turl = gh:o/r\n[url \"https://example.invalid/\"]\n\tinsteadOf = gh:\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o/r"], &["https://example.invalid/o/r"]) },
    Case { label: "insteadOf is case-sensitive", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n[url \"ssh://x/\"]\n\tinsteadOf = HTTPS://EXAMPLE.INVALID/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o/r.git"], &["https://example.invalid/o/r.git"]) },
    Case { label: "insteadOf with empty value", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n[url \"ssh://x/\"]\n\tinsteadOf =\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://x/https://example.invalid/o/r.git"], &["ssh://x/https://example.invalid/o/r.git"]) },
    Case { label: "insteadOf rewrites scp-like to https", local: "[remote \"o\"]\n\turl = git@example.invalid:o/r.git\n[url \"https://example.invalid/\"]\n\tinsteadOf = git@example.invalid:\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o/r.git"], &["https://example.invalid/o/r.git"]) },
    Case { label: "insteadOf rewrites to a local path", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n[url \"/srv/mirror/\"]\n\tinsteadOf = https://example.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["/srv/mirror/o/r.git"], &["/srv/mirror/o/r.git"]) },
    Case { label: "insteadOf result with upper-case host", local: "[remote \"o\"]\n\turl = x:o/r\n[url \"HTTPS://Example.INVALID:443/\"]\n\tinsteadOf = x:\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["HTTPS://Example.INVALID:443/o/r"], &["HTTPS://Example.INVALID:443/o/r"]) },
    Case { label: "two insteadOf values in one section", local: "[remote \"o\"]\n\turl = git://example.invalid/o/r\n[url \"https://example.invalid/\"]\n\tinsteadOf = git://example.invalid/\n\tinsteadOf = ssh://example.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o/r"], &["https://example.invalid/o/r"]) },
    Case { label: "pushInsteadOf, no pushurl", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n[url \"ssh://git@example.invalid/\"]\n\tpushInsteadOf = https://example.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o/r.git"], &["ssh://git@example.invalid/o/r.git"]) },
    Case { label: "pushInsteadOf with explicit pushurl", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n\tpushurl = https://example.invalid/p.git\n[url \"ssh://git@example.invalid/\"]\n\tpushInsteadOf = https://example.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o/r.git"], &["https://example.invalid/p.git"]) },
    Case { label: "pushurl rewritten by insteadOf", local: "[remote \"o\"]\n\turl = https://a.invalid/r\n\tpushurl = https://example.invalid/p.git\n[url \"ssh://git@example.invalid/\"]\n\tinsteadOf = https://example.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://a.invalid/r"], &["ssh://git@example.invalid/p.git"]) },
    Case { label: "insteadOf and pushInsteadOf both match", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n[url \"ssh://fetch/\"]\n\tinsteadOf = https://example.invalid/\n[url \"ssh://push/\"]\n\tpushInsteadOf = https://example.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://fetch/o/r.git"], &["ssh://push/o/r.git"]) },
    Case { label: "only insteadOf matches, pushInsteadOf elsewhere", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n[url \"ssh://fetch/\"]\n\tinsteadOf = https://example.invalid/\n[url \"ssh://push/\"]\n\tpushInsteadOf = https://other.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://fetch/o/r.git"], &["ssh://fetch/o/r.git"]) },
    Case { label: "two urls, pushInsteadOf matches one", local: "[remote \"o\"]\n\turl = https://a.invalid/r\n\turl = https://b.invalid/r\n[url \"ssh://push/\"]\n\tpushInsteadOf = https://b.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://a.invalid/r", "https://b.invalid/r"], &["ssh://push/r"]) },
    Case { label: "two urls, pushInsteadOf matches one, insteadOf the other", local: "[remote \"o\"]\n\turl = https://a.invalid/r\n\turl = https://b.invalid/r\n[url \"ssh://push/\"]\n\tpushInsteadOf = https://b.invalid/\n[url \"ssh://fetch/\"]\n\tinsteadOf = https://a.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://fetch/r", "https://b.invalid/r"], &["ssh://push/r"]) },
    Case { label: "longest pushInsteadOf wins", local: "[remote \"o\"]\n\turl = https://example.invalid/o/r.git\n[url \"ssh://short/\"]\n\tpushInsteadOf = https://example.invalid/\n[url \"ssh://long/\"]\n\tpushInsteadOf = https://example.invalid/o/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o/r.git"], &["ssh://long/r.git"]) },
    Case { label: "legacy .git/remotes file", local: "", global: "", remote: "o", files: &[(".git/remotes/o", "URL: https://legacy.invalid/r\nPull: refs/heads/main:refs/remotes/o/main\n")], route: Expect::Unsupported, want: Want::Urls(&["https://legacy.invalid/r"], &["https://legacy.invalid/r"]) },
    Case { label: "legacy .git/branches file", local: "", global: "", remote: "o", files: &[(".git/branches/o", "https://legacy.invalid/r#main\n")], route: Expect::Unsupported, want: Want::Urls(&["https://legacy.invalid/r"], &["https://legacy.invalid/r"]) },
    Case { label: "url with a trailing space in quotes", local: "[remote \"o\"]\n\turl = \"https://example.invalid/o/r.git \"\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o/r.git "], &["https://example.invalid/o/r.git "]) },
    Case { label: "url with backslash", local: "[remote \"o\"]\n\turl = \"https://example.invalid/o\\\\r.git\"\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://example.invalid/o\\r.git"], &["https://example.invalid/o\\r.git"]) },
    Case { label: "remote.pushDefault and branch remotes do not matter", local: "[remote \"o\"]\n\turl = https://a.invalid/r\n[remote]\n\tpushDefault = other\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://a.invalid/r"], &["https://a.invalid/r"]) },
    Case { label: "remote.o.pushurl empty resets", local: "[remote \"o\"]\n\turl = https://a.invalid/r\n\tpushurl = ssh://x/r\n[remote \"o\"]\n\tpushurl =\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://a.invalid/r"], &["https://a.invalid/r"]) },
];

// What the probe left out.
#[rustfmt::skip]
const MORE: &[Case] = &[
    Case { label: "one prefix for two bases, A before B", local: "[remote \"o\"]\n\turl = https://e.invalid/o/r\n[url \"ssh://a/\"]\n\tinsteadOf = https://e.invalid/\n[url \"ssh://b/\"]\n\tinsteadOf = https://e.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://a/o/r"], &["ssh://a/o/r"]) },
    Case { label: "one prefix for two bases, B, A and B again", local: "[remote \"o\"]\n\turl = https://e.invalid/o/r\n[url \"ssh://b/\"]\n\tinsteadOf = https://e.invalid/\n[url \"ssh://a/\"]\n\tinsteadOf = https://e.invalid/\n[url \"ssh://b/\"]\n\tinsteadOf = https://e.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://b/o/r"], &["ssh://b/o/r"]) },
    Case { label: "one prefix for two bases as push rules", local: "[remote \"o\"]\n\turl = https://e.invalid/o/r\n[url \"ssh://a/\"]\n\tpushInsteadOf = https://e.invalid/\n[url \"ssh://b/\"]\n\tpushInsteadOf = https://e.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://e.invalid/o/r"], &["ssh://a/o/r"]) },
    Case { label: "one prefix twice for one base", local: "[remote \"o\"]\n\turl = https://e.invalid/o/r\n[url \"ssh://a/\"]\n\tinsteadOf = https://e.invalid/\n[url \"ssh://c/\"]\n\tinsteadOf = https://other.invalid/\n[url \"ssh://a/\"]\n\tinsteadOf = https://e.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://a/o/r"], &["ssh://a/o/r"]) },
    Case { label: "one prefix for one base as fetch rule and another as push rule", local: "[remote \"o\"]\n\turl = https://e.invalid/o/r\n[url \"ssh://a/\"]\n\tinsteadOf = https://e.invalid/\n[url \"ssh://b/\"]\n\tpushInsteadOf = https://e.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["ssh://a/o/r"], &["ssh://b/o/r"]) },
    Case { label: "remote in the user's file, rule in the repository", local: "[url \"ssh://git@e.invalid/\"]\n\tinsteadOf = https://e.invalid/\n", global: "[remote \"o\"]\n\turl = https://e.invalid/o/r\n", remote: "o", files: &[], route: Expect::Same, want: Want::Refused(2, "No such remote 'o'") },
    Case { label: "remote in the user's file, another key of it in the repository", local: "[remote \"o\"]\n\tgh-resolved = base\n", global: "[remote \"o\"]\n\turl = https://e.invalid/o/r\n\tpushurl = https://e.invalid/o/p\n", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://e.invalid/o/r"], &["https://e.invalid/o/p"]) },
    Case { label: "remote in the user's file, a longer name in the repository", local: "[remote \"o.x\"]\n\turl = https://e.invalid/x\n", global: "[remote \"o\"]\n\turl = https://e.invalid/o/r\n", remote: "o", files: &[], route: Expect::Same, want: Want::Refused(2, "No such remote 'o'") },
    Case { label: "a push rule is not followed by a fetch rule", local: "[remote \"o\"]\n\turl = aa://x/r\n[url \"bb://\"]\n\tpushInsteadOf = aa://\n[url \"cc://\"]\n\tinsteadOf = bb://\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["aa://x/r"], &["bb://x/r"]) },
    Case { label: "push rule and push URLs for two of three remotes", local: "[remote \"o\"]\n\turl = https://e.invalid/o\n[remote \"p\"]\n\turl = https://e.invalid/p\n\tpushurl = https://e.invalid/pp\n[url \"ssh://push/\"]\n\tpushInsteadOf = https://e.invalid/\n", global: "", remote: "p", files: &[], route: Expect::Same, want: Want::Urls(&["https://e.invalid/p"], &["https://e.invalid/pp"]) },
    Case { label: "name with a slash", local: "[remote \"team/up.stream\"]\n\turl = https://e.invalid/o/r\n", global: "", remote: "team/up.stream", files: &[], route: Expect::Same, want: Want::Urls(&["https://e.invalid/o/r"], &["https://e.invalid/o/r"]) },
    Case { label: "name in upper case", local: "[remote \"Origin\"]\n\turl = https://e.invalid/upper\n[remote \"origin\"]\n\turl = https://e.invalid/lower\n", global: "", remote: "Origin", files: &[], route: Expect::Same, want: Want::Urls(&["https://e.invalid/upper"], &["https://e.invalid/upper"]) },
    Case { label: "name with dots and a dash", local: "[remote \"a.b-c.url\"]\n\turl = https://e.invalid/o/r\n", global: "", remote: "a.b-c.url", files: &[], route: Expect::Same, want: Want::Urls(&["https://e.invalid/o/r"], &["https://e.invalid/o/r"]) },
    Case { label: "name that is the start of another", local: "[remote \"o\"]\n\turl = https://e.invalid/o\n[remote \"o.url\"]\n\turl = https://e.invalid/other\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://e.invalid/o"], &["https://e.invalid/o"]) },
    Case { label: "section header without quotes", local: "[remote.Old]\n\turl = https://e.invalid/o\n", global: "", remote: "old", files: &[], route: Expect::Same, want: Want::Urls(&["https://e.invalid/o"], &["https://e.invalid/o"]) },
    Case { label: "name with a space", local: "[remote \"my remote\"]\n\turl = https://e.invalid/o\n", global: "", remote: "my remote", files: &[], route: Expect::Same, want: Want::Urls(&["https://e.invalid/o"], &["https://e.invalid/o"]) },
    Case { label: "a tab in a URL", local: "[remote \"o\"]\n\turl = \"https://e.invalid/a\\tb\"\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://e.invalid/a\tb"], &["https://e.invalid/a\tb"]) },
    Case { label: "a rule without a base", local: "[remote \"o\"]\n\turl = https://e.invalid/o\n[url \"\"]\n\tinsteadOf = https://e.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["o"], &["o"]) },
    Case { label: "a rule in a section without a name", local: "[remote \"o\"]\n\turl = https://e.invalid/o\n[url]\n\tinsteadOf = https://e.invalid/\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Urls(&["https://e.invalid/o"], &["https://e.invalid/o"]) },
    Case { label: "a rule without a value", local: "[remote \"o\"]\n\turl = https://e.invalid/o\n[url \"zz://\"]\n\tinsteadOf\n", global: "", remote: "o", files: &[], route: Expect::Same, want: Want::Refused(128, "missing value for 'url.zz://.insteadof'") },
    Case { label: "an old remote file beside the configured remote", local: "[remote \"o\"]\n\turl = https://e.invalid/o\n", global: "", remote: "o", files: &[(".git/remotes/o", "URL: https://legacy.invalid/r\n")], route: Expect::Same, want: Want::Urls(&["https://e.invalid/o"], &["https://e.invalid/o"]) },
    Case { label: "an old branches file beside the configured remote", local: "[remote \"o\"]\n\turl = https://e.invalid/o\n", global: "", remote: "o", files: &[(".git/branches/o", "https://legacy.invalid/r#main\n")], route: Expect::Same, want: Want::Urls(&["https://e.invalid/o"], &["https://e.invalid/o"]) },
    Case { label: "an old remote file of another name", local: "[remote \"o\"]\n\turl = https://e.invalid/o\n", global: "", remote: "o", files: &[(".git/remotes/p", "URL: https://legacy.invalid/r\n")], route: Expect::Same, want: Want::Urls(&["https://e.invalid/o"], &["https://e.invalid/o"]) },
];

#[test]
fn the_probed_cases_are_answered_as_git_answers_them() {
    if !alone!() {
        return;
    }
    assert_eq!(CASES.len(), 63);
    for format in FORMATS {
        let ground = Ground::new(format);
        for case in CASES.iter().chain(MORE) {
            check(&ground, case);
        }
    }
}

/// The two probed cases that set a value through the environment, which
/// the library never reads.
#[test]
fn urls_set_in_the_environment_are_read_in_process() {
    if !alone!() {
        return;
    }
    let name = "urls_set_in_the_environment_are_read_in_process";
    let cases: [(&str, Variables); 2] = [
        ("url", |_| {
            vec![
                ("GIT_CONFIG_COUNT", "1".to_owned()),
                ("GIT_CONFIG_KEY_0", "remote.o.url".to_owned()),
                ("GIT_CONFIG_VALUE_0", "https://env.invalid/r".to_owned()),
            ]
        }),
        ("rule", |_| {
            vec![
                ("GIT_CONFIG_COUNT", "1".to_owned()),
                ("GIT_CONFIG_KEY_0", "url.ssh://env/.insteadOf".to_owned()),
                ("GIT_CONFIG_VALUE_0", "https://a.invalid/".to_owned()),
            ]
        }),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    let (_directory, repo) = scratch(&stage);
    git(&repo, ["remote", "add", "o", "https://a.invalid/r"]);
    let route = Expect::Same;
    let urls: &[&str] = match case.as_str() {
        "url" => &["https://a.invalid/r", "https://env.invalid/r"],
        "rule" => &["ssh://env/r"],
        _ => unreachable!(),
    };
    check_urls(&repo, route, "o", urls, urls, &case);
}

fn scratch(stage: &Stage) -> (tempfile::TempDir, GitRepo) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap().join("repo");
    copy_tree(&stage.base.join("loose"), &root);
    (directory, GitRepo::at(root))
}

#[test]
fn urls_git_prints_as_they_stand_are_printed_as_they_stand() {
    if !alone!() {
        return;
    }
    let long = format!("https://e.invalid/{}", "long-path/".repeat(1000));
    assert!(long.len() > 10_000);
    for format in FORMATS {
        let ground = Ground::new(format);
        let remote = |urls: &[&str]| -> Vec<u8> {
            let mut section = b"[remote \"o\"]\n".to_vec();
            for url in urls {
                section.extend_from_slice(format!("\turl = \"{url}\"\n").as_bytes());
            }
            section
        };
        let library = Expect::Same;
        for url in [
            long.as_str(),
            "HTTPS://Example.INVALID:8443",
            "https://e.invalid/\u{4ed3}\u{5e93}/\u{e9}.git",
            "ssh://git@[2001:db8::1]:2222/o/r.git",
            "git@e.invalid:o/r.git",
            "ext::ssh -p 2222 e.invalid %S /o/r",
            "C:\\\\repos\\\\r.git",
            "https://e.invalid/o/r.git  ",
            "  https://e.invalid/o/r.git",
            "/srv/git/with space/and#hash;semi",
            "./relative",
            "x",
        ] {
            let repo = ground.repo(&remote(&[url]), "");
            let shown = url.replace("\\\\", "\\");
            check_urls(&repo, library, "o", &[&shown], &[&shown], url);
        }
        // A rule takes these apart and puts them together again.
        let rules = "[url \"SSH://Git@E.INVALID/\u{e9}/\"]\n\tinsteadOf = \"x y:\"\n";
        let repo = ground.repo(&remote(&["x y:o/r  ", &long]), rules);
        let rewritten = "SSH://Git@E.INVALID/\u{e9}/o/r  ";
        let urls = [rewritten, long.as_str()];
        check_urls(&repo, library, "o", &urls, &urls, "rewritten");

        // Bytes that are no text are printed as the replacement character.
        let repo = ground.repo(b"[remote \"o\"]\n\turl = https://e.invalid/\xff\xfe\n", "");
        for (push, all) in FORMS {
            let (code, stdout, _) = printed(&repo, Expect::Own, "o", push, all).unwrap();
            assert_eq!(code, 0);
            assert!(stdout.starts_with("https://e.invalid/"), "{stdout:?}");
        }
        let rule = b"[remote \"o\"]\n\turl = https://e.invalid/o\n[url \"zz://\xff/\"]\n\tinsteadOf = other:\n";
        let repo = ground.repo(rule, "");
        let url = ["https://e.invalid/o"];
        check_urls(&repo, Expect::Same, "o", &url, &url, "rule");

        // Names `git` takes for an option or refuses in its own words.
        let repo = ground.repo(&remote(&["https://e.invalid/o"]), "");
        for name in ["", "-o", "--all", "/o", "o:x", "o o", "o\n", "\u{e9}"] {
            for (push, all) in FORMS {
                printed(&repo, Expect::Own, name, push, all).unwrap_err();
            }
        }
        for name in [".", "..", "o/", "o/..", "O", "origin"] {
            for (push, all) in FORMS {
                let error = printed(&repo, Expect::Same, name, push, all).unwrap_err();
                assert!(error.contains("No such remote"), "{error}");
            }
        }
    }
}

#[test]
fn a_linked_checkout_reads_the_remotes_of_its_repository() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let ground = Ground::new(format);
        let main = ground.repo(b"[remote \"o\"]\n\turl = https://e.invalid/o\n", "");
        git(&main, ["commit", "-q", "--allow-empty", "-m", "first"]);
        let root = main.root.with_extension("linked");
        git(&main, ["worktree", "add", "-q", "-b", "other", text(&root)]);
        let linked = GitRepo::at(&root);
        let url: &[&str] = &["https://e.invalid/o"];
        check_urls(&linked, Expect::Same, "o", url, url, "linked");
        check_urls(&main, Expect::Same, "o", url, url, "main");

        let legacy = main.root.join(".git/remotes/o");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, "URL: https://legacy.invalid/r\n").unwrap();
        check_urls(&linked, Expect::Same, "o", url, url, "linked, old file");
        git(&main, ["remote", "remove", "o"]);
        let route = Expect::Same;
        for (pushed, all) in FORMS {
            printed(&linked, Expect::Unsupported, "o", pushed, all).unwrap_err();
        }
        // A dangling link is a file `git` may read as well.
        fs::remove_file(&legacy).unwrap();
        #[cfg(unix)]
        {
            git(&main, ["remote", "add", "o", "https://e.invalid/o"]);
            std::os::unix::fs::symlink("nowhere", &legacy).unwrap();
            check_urls(&linked, route, "o", url, url, "linked, dangling link");
        }
    }
}

/// A small generator with a seed that a failure prints.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % sides
    }

    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.roll(of.len())]
    }
}

const PREFIXES: [&str; 8] = [
    "https://a.invalid/",
    "https://a.invalid/o/",
    "https://b.invalid/",
    "ssh://git@a.invalid/",
    "git@a.invalid:",
    "gh:",
    "https://",
    "/srv/",
];

/// The repository's file and the user's file of one generated
/// configuration, and its remotes.
fn generated(dice: &mut Dice) -> (String, String, Vec<&'static str>) {
    let mut files = [String::new(), String::new()];
    let remotes: Vec<&str> = ["o", "p", "q"][..1 + dice.roll(3)].to_vec();
    for remote in &remotes {
        let file = &mut files[usize::from(dice.roll(6) == 0)];
        file.push_str(&format!("[remote \"{remote}\"]\n"));
        for _ in 0..[0, 1, 1, 1, 2, 2, 3][dice.roll(7)] {
            let (prefix, rest) = (dice.pick(&PREFIXES), dice.pick(&["r.git", "o/r", ""]));
            file.push_str(&format!("\turl = {prefix}{rest}\n"));
        }
        for _ in 0..[0, 0, 0, 1, 2, 3][dice.roll(6)] {
            let (prefix, rest) = (dice.pick(&PREFIXES), dice.pick(&["p.git", "o/p"]));
            file.push_str(&format!("\tpushurl = {prefix}{rest}\n"));
        }
    }
    for _ in 0..dice.roll(7) {
        let kind = dice.pick(&["insteadOf", "insteadOf", "pushInsteadOf"]);
        let base = dice.pick(&["ssh://one/", "ssh://two/", "https://a.invalid/", "gh:"]);
        let prefix = dice.pick(&PREFIXES);
        let file = &mut files[dice.roll(2)];
        file.push_str(&format!("[url \"{base}\"]\n\t{kind} = {prefix}\n"));
    }
    let [local, global] = files;
    (local, global, remotes)
}

/// The program and `git` on one generated configuration; how many questions the
/// library answered, and how many there were.
fn differ(ground: &Ground, seed: u64) -> (usize, usize) {
    let (local, global, remotes) = generated(&mut Dice(seed));
    let at = format!("seed {seed}:\n{local}--- user's file:\n{global}");
    let repo = ground.repo(local.as_bytes(), &global);
    let (mut by_library, mut asked) = (0, 0);
    for remote in remotes {
        for (push, all) in FORMS {
            let ask = |repo: &dyn Queries| {
                let found = repo.remote_urls(remote, push, all);
                let found = found.map(|output| (output.code, output.stdout));
                found.map_err(|error| untraced(&error.to_string()))
            };
            let (library, git) = (ask(&repo), ask(&Oracle(&repo)));
            match (&library, &git) {
                (Err(_), Err(_)) => {}
                _ => assert_eq!(library, git, "{remote} {push} {all}, {at}"),
            }
            asked += 1;
            by_library += usize::from(library.is_ok());
        }
    }
    (by_library, asked)
}

#[test]
fn generated_configurations_are_answered_alike() {
    if !alone!() {
        return;
    }
    let (mut by_library, mut asked) = (0, 0);
    for (format, seeds) in FORMATS.iter().zip([1..=150, 1001..=1150]) {
        let ground = Ground::new(format);
        for seed in seeds {
            let (library, all) = differ(&ground, seed);
            by_library += library;
            asked += all;
        }
    }
    // Otherwise the comparison would be `git` against `git`.
    assert!(
        asked > 1200 && by_library * 2 > asked,
        "{by_library} of {asked}"
    );
}

/// The fetch URL with its line feed names the ref namespace of the archive
/// destination protection; a library that printed it another way would
/// look for the claims where none are.
#[test]
fn the_digest_of_the_fetch_url_is_the_one_git_gives() {
    if !alone!() {
        return;
    }
    let digest = |bytes: &[u8]| crate::hex::encode_lower(Sha256::digest(bytes));
    let rule = "[url \"ssh://git@e.invalid/\"]\n\tinsteadOf = https://e.invalid/\n";
    let configurations = [
        ("https://e.invalid/o/r.git", "", "https://e.invalid/o/r.git"),
        (
            "https://e.invalid/o/r.git",
            rule,
            "ssh://git@e.invalid/o/r.git",
        ),
        ("git@E.Invalid:o/r", "", "git@E.Invalid:o/r"),
        ("https://e.invalid/\u{e9}", "", "https://e.invalid/\u{e9}"),
        ("\"https://e.invalid/o \"", "", "https://e.invalid/o "),
    ];
    for format in FORMATS {
        let ground = Ground::new(format);
        for (url, global, shown) in configurations {
            let local = format!("[remote \"o\"]\n\turl = {url}\n");
            let repo = ground.repo(local.as_bytes(), global);
            let by_git = Oracle(&repo).remote_urls("o", false, true);
            let by_library = repo.remote_urls("o", false, true);
            let (by_git, by_library) = (by_git.unwrap().stdout, by_library.unwrap().stdout);
            let expected = digest(format!("{shown}\n").as_bytes());
            assert_eq!(digest(by_git.as_bytes()), expected, "{url}");
            assert_eq!(digest(by_library.as_bytes()), expected, "{url}");
            let push = repo.remote_urls("o", true, true);
            assert_eq!(push.unwrap().stdout, by_library);
        }
    }
}

fn library_prints(repo: &GitRepo, remote: &str, push: bool) -> String {
    repo.remote_urls(remote, push, true).unwrap().stdout
}

#[test]
fn a_changed_configuration_is_read_again() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let ground = Ground::new(format);
        let repo = ground.repo(b"", "");
        git(&repo, ["remote", "add", "o", "https://e.invalid/one"]);
        assert_eq!(library_prints(&repo, "o", false), "https://e.invalid/one\n");
        git(&repo, ["remote", "set-url", "o", "https://e.invalid/two"]);
        assert_eq!(library_prints(&repo, "o", false), "https://e.invalid/two\n");
        assert_eq!(library_prints(&repo, "o", true), "https://e.invalid/two\n");
        git(
            &repo,
            ["remote", "set-url", "--push", "o", "https://e.invalid/push"],
        );
        assert_eq!(library_prints(&repo, "o", true), "https://e.invalid/push\n");
        assert_eq!(library_prints(&repo, "o", false), "https://e.invalid/two\n");
        git(
            &repo,
            ["remote", "set-url", "--add", "o", "https://e.invalid/three"],
        );
        let both = "https://e.invalid/two\nhttps://e.invalid/three\n";
        assert_eq!(library_prints(&repo, "o", false), both);

        // A rule that appears in the user's file between two reads.
        ground.set_global("[url \"ssh://git@e.invalid/\"]\n\tinsteadOf = https://e.invalid/\n");
        let both = "ssh://git@e.invalid/two\nssh://git@e.invalid/three\n";
        assert_eq!(library_prints(&repo, "o", false), both);
        assert_eq!(
            library_prints(&repo, "o", true),
            "ssh://git@e.invalid/push\n"
        );
        ground.set_global("");
        assert_eq!(library_prints(&repo, "o", true), "https://e.invalid/push\n");

        // A remote that is gone is refused as `git` refuses it, and is
        // never an empty answer.
        git(&repo, ["remote", "remove", "o"]);
        for (push, all) in FORMS {
            let found = repo.remote_urls("o", push, all);
            let Err(Error::Message(said)) = found else {
                panic!("{found:?}");
            };
            assert_eq!(said, "No such remote 'o'");
            let git = Oracle(&repo).remote_urls("o", push, all);
            let Err(Error::Command { code, detail, .. }) = git else {
                panic!("{git:?}");
            };
            assert_eq!(code, 2);
            assert!(detail.contains("No such remote 'o'"), "{detail}");
            let bytes = repo.remote_urls_bytes("o", push, all);
            assert!(matches!(bytes, Err(Error::Message(_))));
        }
    }
}

fn starts(trace: &Path) -> usize {
    let content = fs::read_to_string(trace).unwrap_or_default();
    let started = |line: &&str| line.contains("\"event\":\"start\"");
    content.lines().filter(started).count()
}

#[test]
fn reads_of_urls_start_no_git_process() {
    const TRACE: &str = "GIT_TRACE2_EVENT";
    const TRACED: &str = "WORKSPACE_MGR_TEST_TRACED";
    let name = "reads_of_urls_start_no_git_process";
    if std::env::var_os(TRACED).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let trace = directory.path().canonicalize().unwrap().join("trace");
        let environment: &[(&str, &str)] = &[(TRACE, text(&trace)), (TRACED, "1")];
        assert!(!rerun_apart_with(module_path!(), name, &[environment]));
        assert!(starts(&trace) > 1);
        return;
    }
    let trace = PathBuf::from(std::env::var_os(TRACE).unwrap());
    for format in FORMATS {
        let ground = Ground::new(format);
        let repo = ground.repo(b"[remote \"o\"]\n\turl = https://e.invalid/o\n", "");
        let before = starts(&trace);
        for _ in 0..3 {
            let fetch = library_prints(&repo, "o", false);
            assert_eq!(fetch, "https://e.invalid/o\n");
            assert_eq!(fetch, library_prints(&repo, "o", true));
            let bytes = repo.remote_urls_bytes("o", true, true);
            assert_eq!(bytes.unwrap(), fetch.into_bytes());
        }
        assert_eq!(starts(&trace), before, "{format}");

        // By `git`, each read is a process: the watch works.
        for push in [false, true] {
            Oracle(&repo).remote_urls("o", push, true).unwrap();
        }
        assert_eq!(starts(&trace) - before, 2, "{format}");
    }
}
