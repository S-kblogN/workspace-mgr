//! Commits as `git commit-tree` writes them, identities as `git var` gives
//! them, and messages as `git show -s --format=%B` prints them.

use std::time::SystemTime;

use super::objects::absent;
use super::written::{Form, Twin, compare_written};
use super::*;
use crate::git::Role;

const CASE: &str = "WORKSPACE_MGR_TEST_IDENTITY_CASE";

const DATED: [(&str, &str); 2] = [
    ("GIT_AUTHOR_DATE", "@1600000000 +0100"),
    ("GIT_COMMITTER_DATE", "1700000000 -0230"),
];

type Variables = Vec<(&'static str, &'static str)>;

/// Each case of the environment and the configuration: its name and its
/// variables. The configuration of a case is set by [`prepare`].
fn cases() -> Vec<(&'static str, Variables)> {
    let dated = |more: &[(&'static str, &'static str)]| {
        let mut variables = DATED.to_vec();
        variables.extend_from_slice(more);
        variables
    };
    vec![
        ("configured", vec![]),
        ("configured-dated", dated(&[])),
        (
            "environment",
            dated(&[
                ("GIT_AUTHOR_NAME", " Env, Author "),
                ("GIT_AUTHOR_EMAIL", "<env@example.invalid>"),
                ("GIT_COMMITTER_NAME", "A<B>C\tD\nE"),
                ("GIT_COMMITTER_EMAIL", "c@example.invalid"),
            ]),
        ),
        (
            "empty-email",
            dated(&[("GIT_AUTHOR_EMAIL", ""), ("GIT_COMMITTER_EMAIL", "")]),
        ),
        ("empty-name", dated(&[("GIT_AUTHOR_NAME", "")])),
        ("crud-name", dated(&[("GIT_COMMITTER_NAME", " ;<>, ")])),
        (
            "unicode",
            dated(&[
                ("GIT_AUTHOR_NAME", "\u{a0}A\u{3000}"),
                ("GIT_COMMITTER_NAME", "\u{fffe}"),
                ("GIT_COMMITTER_EMAIL", "\u{2028}e@x"),
            ]),
        ),
        (
            "odd-dates",
            vec![
                ("GIT_AUTHOR_DATE", "@5 +0099"),
                ("GIT_COMMITTER_DATE", "@1700000000 -0000"),
            ],
        ),
        (
            "other-date",
            vec![
                ("GIT_AUTHOR_DATE", "2020-02-02 10:00:00 +0100"),
                ("GIT_COMMITTER_DATE", "@1700000000 +0000"),
            ],
        ),
        (
            "empty-dates",
            vec![("GIT_AUTHOR_DATE", ""), ("GIT_COMMITTER_DATE", "")],
        ),
        ("zone", vec![("TZ", "America/New_York")]),
        ("rule", vec![("TZ", "EST5EDT,M3.2.0,M11.1.0")]),
        ("author-config", dated(&[])),
        ("config-only", vec![("EMAIL", UNSET)]),
        ("config-only-author", dated(&[("EMAIL", UNSET)])),
        ("mail-variable", dated(&[("EMAIL", "mail@example.invalid")])),
        ("guessed", vec![("EMAIL", UNSET)]),
        ("guessed-name", dated(&[])),
        ("no-value", dated(&[])),
        ("encoding", dated(&[])),
        ("utf8-encoding", dated(&[])),
        ("signing", dated(&[])),
    ]
}

/// The configuration of `case`.
fn prepare(repo: &GitRepo, case: &str) {
    let set = |key: &str, value: &str| {
        git(repo, ["config", key, value]);
    };
    let unset = |key: &str| {
        repo.run_unchecked(["config", "--unset-all", key]).unwrap();
    };
    match case {
        "author-config" => {
            set("author.name", "Config Author");
            set("author.email", "author@example.invalid");
            set("committer.email", "");
        }
        "config-only" => {
            set("user.useConfigOnly", "true");
            unset("user.email");
        }
        "config-only-author" => {
            set("user.useConfigOnly", "true");
            unset("user.email");
            set("author.email", "a@example.invalid");
        }
        "mail-variable" | "guessed" => unset("user.email"),
        "guessed-name" => unset("user.name"),
        "no-value" => append(repo, "[committer]\n\tname\n"),
        "encoding" => set("i18n.commitEncoding", "ISO-8859-1"),
        "utf8-encoding" => set("i18n.commitEncoding", "utf8"),
        "signing" => {
            set("commit.gpgSign", "true");
            set("gpg.program", "false");
        }
        _ => {}
    }
}

/// What the program has to answer for the identity of `role` in `case`.
fn expected(case: &str, role: Role) -> Expect {
    match (case, role) {
        ("guessed" | "guessed-name", _) | ("other-date", Role::Author) => Expect::Unsupported,
        _ => Expect::Same,
    }
}

/// Whether the environment dates the identity of `role`.
fn dated(role: Role) -> bool {
    let variable = match role {
        Role::Author => "GIT_AUTHOR_DATE",
        Role::Committer => "GIT_COMMITTER_DATE",
    };
    std::env::var(variable).is_ok_and(|date| !date.is_empty())
}

/// An identity with its seconds replaced, and the seconds.
fn masked(identity: &str) -> (String, u64) {
    let fields: Vec<&str> = identity.rsplitn(3, ' ').collect();
    match fields.as_slice() {
        [zone, seconds, rest] => (format!("{rest} <now> {zone}"), seconds.parse().unwrap()),
        _ => panic!("{identity:?}"),
    }
}

fn seconds_now() -> u64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since.unwrap().as_secs()
}

#[test]
fn identities_and_commits_are_the_ones_git_makes() {
    let name = "identities_and_commits_are_the_ones_git_makes";
    let cases = cases();
    let environments: Vec<Vec<(&str, &str)>> = cases
        .iter()
        .map(|(case, variables)| {
            let mut environment = variables.clone();
            environment.push((CASE, case));
            environment
        })
        .collect();
    let borrowed: Vec<&[(&str, &str)]> = environments.iter().map(Vec::as_slice).collect();
    if !rerun_apart_with(module_path!(), name, &borrowed) {
        return;
    }
    let case = std::env::var(CASE).unwrap();
    for format in FORMATS {
        let at = format!("{case} {format}");
        let directory = tempfile::tempdir().unwrap();
        let base = init(&directory.path().join("base"), format);
        let tree = git_fed(&base, &["mktree"], b"");
        let blob = super::objects::write_blob(&base, b"content\n");
        let listing = format!("100644 blob {blob}\tfile\n");
        let full_tree = git_fed(&base, &["mktree"], listing.as_bytes());
        // Written as they are: the identity of the case may be none.
        let commit = |tree: &str, message: &str| {
            let person = "A <a@example.invalid> 1600000000 +0000";
            let body = format!("tree {tree}\nauthor {person}\ncommitter {person}\n\n{message}\n");
            literal_commit(&base, body.as_bytes())
        };
        let first = commit(&tree, "first");
        let second = commit(&full_tree, "second");
        prepare(&base, &case);

        for role in [Role::Author, Role::Committer] {
            let expect = expected(&case, role);
            let started = seconds_now();
            let found = agree(&base, expect, |repo| {
                let identity = repo.identity(role)?;
                Ok(match dated(role) {
                    true => identity,
                    false => identity.map(|identity| masked(&identity).0),
                })
            });
            if expect == Expect::Same && !dated(role) {
                // Now, as `git` would take it: between the start of the
                // comparison and the end of this read.
                if let Ok(Ok(identity)) = base.identity(role) {
                    let ended = seconds_now();
                    let seconds = masked(&identity).1;
                    assert!((started - 1..=ended).contains(&seconds), "{at}: {identity}");
                }
            }
            // A setting without a value fails both.
            let fails = case == "no-value" || expect != Expect::Same;
            assert_eq!(found.is_err(), fails, "{at} {role:?}: {found:?}");
        }
        if case == "no-value" {
            // No `git` command reads this repository any more.
            continue;
        }

        // Commits are compared where the environment dates them, so that
        // both write the same bytes.
        let twin = Twin::copy(&base.root, &directory.path().join("twin"), Form::Loose);
        if !(dated(Role::Author) && dated(Role::Committer)) {
            if case == "configured" {
                let id = twin.library.commit_tree(&tree, &[], "now\n").unwrap();
                let body = git(&twin.library, ["cat-file", "commit", &id]);
                let times: Vec<u64> = body
                    .lines()
                    .filter(|line| line.starts_with("author ") || line.starts_with("committer "))
                    .map(|line| masked(line).1)
                    .collect();
                assert!(times.len() == 2 && times[0] == times[1], "{at}: {body}");
            }
            continue;
        }
        let unsupported = [Role::Author, Role::Committer]
            .iter()
            .any(|role| expected(&case, *role) == Expect::Unsupported);
        if unsupported {
            let written = compare_written(&twin, |repo| repo.commit_tree(&tree, &[], "x\n"));
            written.routed(Expect::Unsupported);
            continue;
        }
        let writes: Vec<(&str, Vec<&str>, &str)> = vec![
            (&tree, vec![], "root\n"),
            (&full_tree, vec![&first], "one parent\n\nwith a body\n"),
            (
                &full_tree,
                vec![&first, &second, &first],
                "merge, no line end",
            ),
            (&tree, vec![&second], "odd \u{fffe} text\n"),
            (&tree, vec![&first], ""),
        ];
        for (tree, parents, message) in &writes {
            let written = compare_written(&twin, |repo| repo.commit_tree(tree, parents, message));
            let found = written.routed(Expect::Same).result;
            let fails = ["empty-name", "crud-name"].contains(&case.as_str());
            assert_eq!(found.is_err(), fails, "{at}: {found:?}");
        }
        let missing = absent(&tree);
        let refused: Vec<(&str, Vec<&str>, &str)> = vec![
            (&missing, vec![], "x\n"),
            (&first, vec![], "x\n"),
            (&tree, vec![&tree], "x\n"),
            (&tree, vec![&missing], "x\n"),
            (&tree, vec![], "nul \0 inside\n"),
        ];
        for (tree, parents, message) in &refused {
            let written = compare_written(&twin, |repo| repo.commit_tree(tree, parents, message));
            let found = written.routed(Expect::Same).result;
            assert!(found.is_err(), "{at}: {found:?}");
        }
    }
}

/// Writes `body` as a commit object as it is.
fn literal_commit(repo: &GitRepo, body: &[u8]) -> String {
    let literal = [
        "hash-object",
        "-t",
        "commit",
        "-w",
        "--stdin",
        "--literally",
    ];
    match repo.run_bytes(literal, Some(body)) {
        Ok(output) => String::from_utf8(output.stdout).unwrap().trim().to_owned(),
        Err(_) => git_fed(repo, &literal[..5], body),
    }
}

#[test]
fn commit_messages_are_printed_as_git_prints_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let commits = ["first", "second", "third", "side", "merge", "unrelated"];
        for shape in lab.shapes() {
            for name in commits {
                let id = lab.id(name);
                let _ = agree(&shape.repo, shape.expect, |repo| repo.commit_message(id));
            }
        }

        let repo = lab.copy("messages");
        let head = format!(
            "tree {}\nauthor A <a@x> 1600000000 +0000\ncommitter C <c@x> 1600000000 +0000\n",
            lab.id("tree")
        );
        let write = |header: &str, message: &[u8]| {
            let mut body = head.clone().into_bytes();
            body.extend_from_slice(header.as_bytes());
            body.push(b'\n');
            body.extend_from_slice(message);
            literal_commit(&repo, &body)
        };
        let plain = [
            write("", b"no line end"),
            write("", b""),
            write("", b"before\0after\n"),
            write("", b"crlf\r\nlines\r\n"),
            write("", "caf\u{e9}\n".as_bytes()),
            write("encoding utf8\n", b"named\n"),
        ];
        let latin = write("encoding ISO-8859-1\n", b"caf\xe9\n");
        let signature = "gpgsig -----BEGIN PGP SIGNATURE-----\n \n wsBcBAABCAAQ\n -----END PGP SIGNATURE-----\n";
        let signed = write(signature, b"signed\n");
        let merged_tag = format!(
            "mergetag object {}\n type commit\n tag v1\n tagger T <t@x> 1600000000 +0000\n \n v1\n",
            lab.id("first")
        );
        let merged = write(&merged_tag, b"merged\n");
        let check = |id: &str, expect: Expect| {
            let found = agree(&repo, expect, |repo| repo.commit_message(id));
            assert!(
                found.is_ok() || expect != Expect::Same,
                "{format} {id}: {found:?}"
            );
        };
        let set = |key: &str, value: &str| git(&repo, ["config", key, value]);
        let unset = |key: &str| {
            repo.run_unchecked(["config", "--unset-all", key]).unwrap();
        };

        for id in plain.iter().chain([&signed, &merged]) {
            check(id, Expect::Same);
        }
        // `git` reads a message in UTF-8 and prints it in the encoding of
        // its output: it converts where either is not UTF-8.
        check(&latin, Expect::Unsupported);
        for output in ["iso-8859-1", ""] {
            set("i18n.logOutputEncoding", output);
            check(&latin, Expect::Unsupported);
            check(&plain[0], Expect::Unsupported);
        }
        unset("i18n.logOutputEncoding");
        set("i18n.commitEncoding", "ISO-8859-1");
        check(&latin, Expect::Unsupported);
        check(&plain[0], Expect::Unsupported);
        set("i18n.commitEncoding", "UTF8");
        set("i18n.logOutputEncoding", "utf-8");
        for id in &plain {
            check(id, Expect::Same);
        }
        check(&latin, Expect::Unsupported);
        unset("i18n.commitEncoding");
        unset("i18n.logOutputEncoding");
        // The checks of signatures `git` would print with the message.
        set("log.showSignature", "true");
        check(&plain[0], Expect::Same);
        check(&signed, Expect::Unsupported);
        check(&merged, Expect::Unsupported);
    }
}
