//! Ref reads: the id of a ref, the target of a symbolic ref and the
//! current branch.

use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

const LIBRARY: Expect = Expect::Same;

/// What the program and `git` have to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Want {
    Some(String),
    None,
    Fails,
    /// Whatever `git` says.
    Same,
}

fn some(value: &str) -> Want {
    Want::Some(value.to_owned())
}

/// Collects every case that fails, so that one run shows them all.
#[derive(Default)]
struct Cases {
    failed: Vec<String>,
}

impl Cases {
    fn check(
        &mut self,
        at: &str,
        repo: &GitRepo,
        expect: Expect,
        want: &Want,
        query: impl Fn(&dyn Queries) -> Result<Option<String>>,
    ) {
        let run = std::panic::AssertUnwindSafe(|| agree(repo, expect, &query));
        let failure = match std::panic::catch_unwind(run) {
            Err(panic) => Some(
                panic
                    .downcast_ref::<String>()
                    .cloned()
                    .unwrap_or_else(|| "the comparison panicked".to_owned()),
            ),
            Ok(answer) => {
                let met = match (want, &answer) {
                    (Want::Some(value), Ok(Some(answer))) => value == answer,
                    (Want::None, Ok(None)) | (Want::Fails, Err(_)) | (Want::Same, _) => true,
                    // An answer of the program's own, where the file is
                    // not one `git` writes: `want` is what `git` gives.
                    _ => expect == Expect::Own,
                };
                (!met).then(|| format!("wanted {want:?}, found {answer:?}"))
            }
        };
        if let Some(failure) = failure {
            self.failed.push(format!("{at}: {failure}"));
        }
    }

    fn id(&mut self, at: &str, repo: &GitRepo, name: &str, expect: Expect, want: &Want) {
        let at = format!("{at} optional_oid {name:?}");
        self.check(&at, repo, expect, want, |repo| repo.optional_oid(name));
    }

    fn target(&mut self, at: &str, repo: &GitRepo, name: &str, expect: Expect, want: &Want) {
        let at = format!("{at} symbolic_target {name:?}");
        self.check(&at, repo, expect, want, |repo| repo.symbolic_target(name));
    }

    fn branch(&mut self, at: &str, repo: &GitRepo, expect: Expect, want: &Want) {
        let at = format!("{at} current_branch");
        self.check(&at, repo, expect, want, |repo| repo.current_branch());
    }

    fn done(self) {
        assert!(
            self.failed.is_empty(),
            "{} cases failed:\n{}",
            self.failed.len(),
            self.failed.join("\n")
        );
    }
}

/// Runs the test in a process without `GIT_` variables, where the routes
/// are the ones the test names. True in that process.
fn apart(name: &str) -> bool {
    rerun_apart_with(module_path!(), name, &[&[]])
}

fn git_dir(repo: &GitRepo) -> PathBuf {
    let path = PathBuf::from(git(repo, ["rev-parse", "--git-dir"]));
    if path.is_absolute() {
        path
    } else {
        repo.root.join(path)
    }
}

/// Writes a ref file as it is, also one no Git command would write.
fn write_ref(directory: &Path, name: &str, content: &[u8]) {
    let path = directory.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn line(id: &str) -> Vec<u8> {
    format!("{id}\n").into_bytes()
}

/// An id no object has, of the length of `like`.
fn absent(like: &str) -> String {
    "1234567890".repeat(7)[..like.len()].to_owned()
}

fn exists(repo: &GitRepo, name: &str) -> bool {
    repo.run_unchecked(["rev-parse", "--verify", "--quiet", name])
        .unwrap()
        .success()
}

fn is_root() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|output| output.stdout == b"0\n")
}

#[test]
fn refs_agree_in_every_shape() {
    if !apart("refs_agree_in_every_shape") {
        return;
    }
    let mut cases = Cases::default();
    for format in FORMATS {
        let lab = Lab::new(format);
        for shape in lab.shapes() {
            let at = format!("{format} {}", shape.name);
            let repo = &shape.repo;
            let everything = matches!(
                shape.name,
                "loose"
                    | "packed"
                    | "loose-over-packed"
                    | "linked"
                    | "separate-git-dir"
                    | "alternates"
            );
            let over = shape.name == "loose-over-packed";
            let ids = [
                ("HEAD", "merge"),
                ("refs/heads/main", "merge"),
                ("refs/heads/side", if over { "third" } else { "side" }),
                ("refs/heads/unrelated", "unrelated"),
                ("refs/heads/sym", "merge"),
                ("refs/heads/sym2", "merge"),
                ("refs/tags/v1", "v1"),
                ("refs/tags/v2", "v2"),
                ("refs/tags/tree-tag", "tree-tag"),
                ("refs/tags/blob-tag", "blob-tag"),
            ];
            for (name, object) in ids {
                let (expect, want) = match shape.expect {
                    LIBRARY if everything => (LIBRARY, some(lab.id(object))),
                    LIBRARY if exists(repo, name) => (LIBRARY, Want::Same),
                    LIBRARY => (Expect::Own, Want::None),
                    git => (git, Want::Same),
                };
                cases.id(&at, repo, name, expect, &want);
            }
            let fresh = match shape.expect {
                LIBRARY if over => (LIBRARY, some(lab.id("second"))),
                LIBRARY => (Expect::Own, Want::None),
                git => (git, Want::Same),
            };
            cases.id(&at, repo, "refs/heads/fresh", fresh.0, &fresh.1);

            let known = |want: Want| match shape.expect {
                LIBRARY if everything => want,
                _ => Want::Same,
            };
            let main = known(some("refs/heads/main"));
            for name in ["refs/heads/sym", "refs/heads/sym2"] {
                cases.target(&at, repo, name, shape.expect, &main);
            }
            for name in ["refs/heads/main", "refs/tags/v1", "refs/heads/absent"] {
                cases.target(&at, repo, name, shape.expect, &known(Want::None));
            }
            let head = match shape.name {
                "linked" => Want::None,
                _ => some("refs/heads/main"),
            };
            cases.target(&at, repo, "HEAD", shape.expect, &known(head));
            let branch = match shape.name {
                "linked" => Want::None,
                _ => some("main"),
            };
            cases.branch(&at, repo, shape.expect, &known(branch));
        }
    }
    cases.done();
}

/// Every state a ref can be in, in a repository whose first refs are
/// packed. The names say what the file holds.
#[test]
fn every_state_of_a_ref_reads_as_git_reads_it() {
    if !apart("every_state_of_a_ref_reads_as_git_reads_it") {
        return;
    }
    let mut cases = Cases::default();
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = &lab.copy("states");
        let (first, second, merge) = (lab.id("first"), lab.id("second"), lab.id("merge"));
        let zeros = "0".repeat(first.len());
        let missing = absent(first);
        let update = |name: &str, id: &str| {
            git(repo, ["update-ref", name, id]);
        };
        let symbolic = |name: &str, target: &str| {
            git(repo, ["symbolic-ref", name, target]);
        };

        for name in ["packed-only", "over", "gone", "\u{e4}"] {
            update(&format!("refs/heads/{name}"), first);
        }
        update("refs/remotes/x/main", second);
        symbolic("refs/remotes/x/HEAD", "refs/remotes/x/main");
        update("refs/refs/heads/packed-dwim", first);
        git(repo, ["pack-refs", "--all", "--prune"]);
        assert!(!repo.root.join(".git/refs/heads/main").exists());
        update("refs/heads/over", second);
        git(repo, ["update-ref", "-d", "refs/heads/gone"]);
        update("refs/heads/direct", first);
        let tag = ["tag", "-a", "--no-sign", "-m", "loose"];
        repo.run(tag.into_iter().chain(["loose-tag", first]))
            .unwrap();
        repo.run(
            tag.into_iter()
                .chain(["loose-tag-of-tag", "refs/tags/loose-tag"]),
        )
        .unwrap();
        let loose_tag = git(repo, ["rev-parse", "refs/tags/loose-tag"]);
        let loose_tag_of_tag = git(repo, ["rev-parse", "refs/tags/loose-tag-of-tag"]);
        assert_ne!(loose_tag, first);
        update("refs/refs/heads/dwim-1", first);
        update("refs/tags/refs/heads/dwim-2", first);
        update("refs/heads/refs/heads/dwim-3", first);
        update("refs/remotes/refs/heads/dwim-4", first);
        update("refs/remotes/refs/heads/dwim-5/HEAD", first);
        update("refs/tags/refs/heads/direct", second);
        // Git warns about a longer name it cannot read and answers.
        write_ref(
            &repo.root.join(".git"),
            "refs/tags/refs/heads/over",
            b"garbage\n",
        );

        let directory = repo.root.join(".git");
        let write = |name: &str, content: &[u8]| {
            write_ref(&directory, &format!("refs/heads/{name}"), content);
        };
        let short = &first[..first.len() - 1];
        let upper = first.to_ascii_uppercase();
        write("missing-object", &line(&missing));
        write("zeros", &line(&zeros));
        write("no-newline", first.as_bytes());
        write("trailing-space", format!("{first} \n").as_bytes());
        write("upper", &line(&upper));
        write("spaced-junk", format!("{first} junk\n").as_bytes());
        write("tabbed-junk", format!("{first}\tjunk").as_bytes());
        write("two-lines", format!("{first}\n{second}\n").as_bytes());
        write("glued-junk", format!("{first}junk\n").as_bytes());
        write("glued-hex", format!("{first}ab\n").as_bytes());
        write("nul", format!("{first}\0\n").as_bytes());
        write("garbage", b"garbage\n");
        write("empty", b"");
        write("short", &line(short));
        write("other-format", &line(&"a".repeat(104 - first.len())));
        write("dangling", b"ref: refs/heads/nope\n");
        write("loop-a", b"ref: refs/heads/loop-b\n");
        write("loop-b", b"ref: refs/heads/loop-a\n");
        write("self", b"ref: refs/heads/self\n");
        write("to-broken", b"ref: refs/heads/garbage\n");
        for (chain, hops) in [("four", 4), ("five", 5)] {
            for hop in 0..hops {
                let next = format!("ref: refs/heads/{chain}-{}\n", hop + 1);
                write(&format!("{chain}-{hop}"), next.as_bytes());
            }
            write(&format!("{chain}-{hops}"), &line(second));
        }
        write("no-space", b"ref:refs/heads/main\n");
        write("two-spaces", b"ref:  refs/heads/main\n");
        write("space-after", b"ref: refs/heads/main \n");
        write("carriage-return", b"ref: refs/heads/main\r\n");
        write("symbolic-no-newline", b"ref: refs/heads/main");
        write("symbolic-junk", b"ref: refs/heads/main\njunk\n");
        write("to-head", b"ref: HEAD\n");
        write("to-other", b"ref: ORIG_HEAD\n");
        write("to-invalid", b"ref: refs/heads/a..b\n");
        write("to-directory", b"ref: refs/heads\n");
        write("to-packed-only", b"ref: refs/heads/packed-only\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            let heads = directory.join("refs/heads");
            symlink("direct", heads.join("link-to-file")).unwrap();
            symlink("refs/heads/direct", heads.join("link-like-a-ref")).unwrap();
            write("unreadable", &line(first));
            let mode = fs::Permissions::from_mode(0o000);
            fs::set_permissions(heads.join("unreadable"), mode).unwrap();
        }

        let at = format!("{format} states");
        let broken = Expect::Own;
        let no_ref = Expect::Own;
        let not_a_ref = Expect::Own;
        let deep = Expect::Same;
        // On a disk that ignores case a loose ref answers to any spelling.
        let folds = directory.join("refs/heads/DIRECT").exists();
        let folded = |want: Want| {
            if folds {
                (LIBRARY, want)
            } else {
                (no_ref, Want::None)
            }
        };
        let other_case = folded(some(first));

        // (name, who answers `optional_oid`, its answer, who answers
        // `symbolic_target`, its answer)
        let none = Want::None;
        let fails = Want::Fails;
        let main = some("refs/heads/main");
        let states: Vec<(&str, Expect, Want, Expect, Want)> = vec![
            ("HEAD", LIBRARY, some(merge), LIBRARY, main.clone()),
            (
                "refs/heads/direct",
                LIBRARY,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/main",
                LIBRARY,
                some(merge),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/sym",
                LIBRARY,
                some(merge),
                LIBRARY,
                main.clone(),
            ),
            (
                "refs/heads/sym2",
                LIBRARY,
                some(merge),
                LIBRARY,
                main.clone(),
            ),
            (
                "refs/heads/packed-only",
                LIBRARY,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/over",
                LIBRARY,
                some(second),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/gone",
                no_ref,
                none.clone(),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/\u{e4}",
                LIBRARY,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/tags/v1",
                LIBRARY,
                some(lab.id("v1")),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/tags/v2",
                LIBRARY,
                some(lab.id("v2")),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/tags/loose-tag",
                LIBRARY,
                some(&loose_tag),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/tags/loose-tag-of-tag",
                LIBRARY,
                some(&loose_tag_of_tag),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/remotes/x/HEAD",
                LIBRARY,
                some(second),
                LIBRARY,
                some("refs/remotes/x/main"),
            ),
            (
                "refs/heads/missing-object",
                LIBRARY,
                some(&missing),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/zeros",
                LIBRARY,
                some(&zeros),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/no-newline",
                LIBRARY,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/trailing-space",
                LIBRARY,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/upper",
                LIBRARY,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/spaced-junk",
                LIBRARY,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/tabbed-junk",
                LIBRARY,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/two-lines",
                LIBRARY,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/glued-junk",
                broken,
                fails.clone(),
                broken,
                fails.clone(),
            ),
            (
                "refs/heads/glued-hex",
                broken,
                fails.clone(),
                broken,
                fails.clone(),
            ),
            ("refs/heads/nul", broken, Want::Same, broken, Want::Same),
            (
                "refs/heads/garbage",
                broken,
                fails.clone(),
                broken,
                fails.clone(),
            ),
            (
                "refs/heads/empty",
                broken,
                fails.clone(),
                broken,
                fails.clone(),
            ),
            (
                "refs/heads/short",
                broken,
                fails.clone(),
                broken,
                fails.clone(),
            ),
            (
                "refs/heads/other-format",
                broken,
                fails.clone(),
                broken,
                fails.clone(),
            ),
            (
                "refs/heads/absent",
                no_ref,
                none.clone(),
                LIBRARY,
                none.clone(),
            ),
            ("refs/heads", no_ref, none.clone(), LIBRARY, none.clone()),
            (
                "refs/heads/direct/below",
                broken,
                none.clone(),
                broken,
                Want::Same,
            ),
            (
                "refs/heads/dangling",
                no_ref,
                fails.clone(),
                LIBRARY,
                some("refs/heads/nope"),
            ),
            (
                "refs/heads/loop-a",
                deep,
                fails.clone(),
                deep,
                fails.clone(),
            ),
            ("refs/heads/self", deep, fails.clone(), deep, fails.clone()),
            (
                "refs/heads/to-broken",
                broken,
                fails.clone(),
                broken,
                fails.clone(),
            ),
            (
                "refs/heads/four-0",
                LIBRARY,
                some(second),
                LIBRARY,
                some("refs/heads/four-4"),
            ),
            (
                "refs/heads/five-0",
                deep,
                fails.clone(),
                deep,
                fails.clone(),
            ),
            (
                "refs/heads/five-1",
                LIBRARY,
                some(second),
                LIBRARY,
                some("refs/heads/five-5"),
            ),
            (
                "refs/heads/no-space",
                broken,
                some(merge),
                broken,
                main.clone(),
            ),
            (
                "refs/heads/two-spaces",
                not_a_ref,
                some(merge),
                not_a_ref,
                main.clone(),
            ),
            (
                "refs/heads/space-after",
                not_a_ref,
                some(merge),
                not_a_ref,
                main.clone(),
            ),
            (
                "refs/heads/carriage-return",
                not_a_ref,
                some(merge),
                not_a_ref,
                main.clone(),
            ),
            (
                "refs/heads/symbolic-no-newline",
                LIBRARY,
                some(merge),
                LIBRARY,
                main.clone(),
            ),
            (
                "refs/heads/symbolic-junk",
                not_a_ref,
                Want::Same,
                not_a_ref,
                Want::Same,
            ),
            (
                "refs/heads/to-head",
                LIBRARY,
                some(merge),
                LIBRARY,
                main.clone(),
            ),
            (
                "refs/heads/to-other",
                not_a_ref,
                Want::Same,
                not_a_ref,
                Want::Same,
            ),
            (
                "refs/heads/to-invalid",
                not_a_ref,
                fails.clone(),
                not_a_ref,
                fails.clone(),
            ),
            (
                "refs/heads/to-directory",
                no_ref,
                fails.clone(),
                LIBRARY,
                some("refs/heads"),
            ),
            (
                "refs/heads/to-packed-only",
                LIBRARY,
                some(first),
                LIBRARY,
                some("refs/heads/packed-only"),
            ),
            // Git resolves each of these to another ref of a longer name.
            (
                "refs/heads/dwim-1",
                no_ref,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/dwim-2",
                no_ref,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/dwim-3",
                no_ref,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/dwim-4",
                no_ref,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/dwim-5",
                no_ref,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/packed-dwim",
                no_ref,
                some(first),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/a..b",
                not_a_ref,
                none.clone(),
                not_a_ref,
                Want::Same,
            ),
            (
                "refs/heads/",
                not_a_ref,
                none.clone(),
                not_a_ref,
                Want::Same,
            ),
            (
                "refs/heads/x.lock",
                not_a_ref,
                none.clone(),
                not_a_ref,
                Want::Same,
            ),
            (
                "refs/heads/main^{commit}",
                not_a_ref,
                some(merge),
                not_a_ref,
                Want::Same,
            ),
            (
                "refs/heads/main~1",
                not_a_ref,
                Want::Same,
                not_a_ref,
                Want::Same,
            ),
            (
                "refs/heads/main@{0}",
                not_a_ref,
                Want::Same,
                not_a_ref,
                Want::Same,
            ),
            (
                "refs/tags/v2^{}",
                not_a_ref,
                some(first),
                not_a_ref,
                Want::Same,
            ),
            (
                "refs/heads/a\u{308}",
                Expect::Own,
                Want::Same,
                Expect::Own,
                Want::Same,
            ),
            (
                "refs/heads/DIRECT",
                other_case.0,
                other_case.1.clone(),
                LIBRARY,
                none.clone(),
            ),
            (
                "refs/heads/PACKED-ONLY",
                no_ref,
                none.clone(),
                LIBRARY,
                none.clone(),
            ),
        ];
        for (name, id_route, id, target_route, target) in &states {
            cases.id(&at, repo, name, *id_route, id);
            cases.target(&at, repo, name, *target_route, target);
        }
        #[cfg(unix)]
        {
            for name in ["refs/heads/link-to-file", "refs/heads/link-like-a-ref"] {
                cases.id(&at, repo, name, broken, &Want::Same);
                cases.target(&at, repo, name, broken, &Want::Same);
            }
            if !is_root() {
                let name = "refs/heads/unreadable";
                cases.id(&at, repo, name, broken, &Want::Same);
                cases.target(&at, repo, name, broken, &fails);
            }
        }
        for name in ["main", "heads/main", "", "ORIG_HEAD", "HEAD~1", "@"] {
            let message = format!("cannot resolve {name:?}: expected HEAD or a full ref name");
            let refused = agree(repo, Expect::Own, |repo| repo.optional_oid(name));
            assert_eq!(refused, Err(message));
            cases.target(&at, repo, name, not_a_ref, &Want::Same);
        }
    }
    cases.done();
}

/// The packed-refs file of a repository with the branches `a`, `b`, `c`
/// and `zz` packed and the branch `loose` not.
fn packed_branches(lab: &Lab, name: &str) -> (GitRepo, PathBuf, String) {
    let repo = lab.copy(name);
    for branch in ["a", "b", "c", "zz"] {
        git(
            &repo,
            [
                "update-ref",
                &format!("refs/heads/{branch}"),
                lab.id("first"),
            ],
        );
    }
    git(&repo, ["pack-refs", "--all", "--prune"]);
    git(&repo, ["update-ref", "refs/heads/loose", lab.id("second")]);
    let file = repo.root.join(".git/packed-refs");
    let content = fs::read_to_string(&file).unwrap();
    assert!(content.starts_with("# pack-refs with:") && content.contains("\n^"));
    (repo, file, content)
}

/// The records of a packed-refs file, each with its peeled line, in
/// descending order of the names.
fn descending(records: &str) -> String {
    let mut groups: Vec<String> = Vec::new();
    for line in records.lines() {
        match groups.last_mut() {
            Some(group) if line.starts_with('^') => *group += &format!("{line}\n"),
            _ => groups.push(format!("{line}\n")),
        }
    }
    groups.reverse();
    groups.concat()
}

#[test]
fn a_packed_refs_file_git_did_not_write_is_read_in_process() {
    if !apart("a_packed_refs_file_git_did_not_write_is_read_in_process") {
        return;
    }
    type Change = fn(&str) -> String;
    let damaged: [(&str, Change); 13] = [
        ("header-cut-short", |text| {
            format!("# pack-refs with:\n{}", text.split_once('\n').unwrap().1)
        }),
        ("garbage-line", |text| {
            text.replacen(" refs/heads/b\n", " refs/heads/b\ngarbage here\n", 1)
        }),
        ("short-id", |text| {
            let at = text.find(" refs/heads/b\n").unwrap();
            format!("{}{}", &text[..at - 5], &text[at..])
        }),
        ("truncated-last-line", |text| {
            text[..text.len() - 8].to_owned()
        }),
        ("no-final-newline", |text| text.trim_end().to_owned()),
        ("crlf", |text| text.replace('\n', "\r\n")),
        ("upper-case-id", |text| {
            let at = text.find(" refs/heads/b\n").unwrap();
            let start = text[..at].rfind('\n').unwrap() + 1;
            format!(
                "{}{}{}",
                &text[..start],
                text[start..at].to_ascii_uppercase(),
                &text[at..]
            )
        }),
        ("peeled-line-first", |text| {
            let (header, records) = text.split_once('\n').unwrap();
            let peeled = records.lines().find(|line| line.starts_with('^')).unwrap();
            format!("{header}\n{peeled}\n{records}")
        }),
        ("two-peeled-lines", |text| {
            let peeled = text.lines().find(|line| line.starts_with('^')).unwrap();
            text.replacen(&format!("{peeled}\n"), &format!("{peeled}\n{peeled}\n"), 1)
        }),
        ("second-header", |text| {
            let (header, records) = text.split_once('\n').unwrap();
            format!("{header}\n{header}\n{records}")
        }),
        ("duplicate", |text| {
            let record = text
                .lines()
                .find(|line| line.ends_with(" refs/heads/b"))
                .unwrap();
            text.replacen(&format!("{record}\n"), &format!("{record}\n{record}\n"), 1)
        }),
        ("unsorted-with-header", |text| {
            let (header, records) = text.split_once('\n').unwrap();
            format!("{header}\n{}", descending(records))
        }),
        ("unsorted-without-header", |text| {
            let (_, records) = text.split_once('\n').unwrap();
            descending(records)
        }),
    ];
    let sound: [(&str, Change); 3] = [
        ("as-written", str::to_owned),
        ("without-header", |text| {
            text.split_once('\n').unwrap().1.to_owned()
        }),
        ("header-without-traits", |text| {
            format!("# pack-refs with: \n{}", text.split_once('\n').unwrap().1)
        }),
    ];
    let mut cases = Cases::default();
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, second) = (lab.id("first"), lab.id("second"));
        for (name, change) in damaged {
            // The library reads the header when it opens the repository.
            let doubt = Expect::Own;
            let (repo, file, content) = packed_branches(&lab, name);
            fs::write(&file, change(&content)).unwrap();
            let at = format!("{format} {name}");
            // Git reads the file for nearly every question about a ref,
            // also when a loose ref answers it.
            for branch in ["a", "b", "c", "zz", "absent", "loose", "sym"] {
                let branch = format!("refs/heads/{branch}");
                cases.id(&at, &repo, &branch, doubt, &Want::Same);
                cases.target(&at, &repo, &branch, doubt, &Want::Same);
            }
            cases.branch(&at, &repo, doubt, &Want::Same);
        }
        for (name, change) in sound {
            let (repo, file, content) = packed_branches(&lab, name);
            fs::write(&file, change(&content)).unwrap();
            let at = format!("{format} {name}");
            for branch in ["a", "b", "c", "zz"] {
                let branch = format!("refs/heads/{branch}");
                cases.id(&at, &repo, &branch, LIBRARY, &some(first));
            }
            cases.id(&at, &repo, "refs/tags/v2", LIBRARY, &some(lab.id("v2")));
            cases.id(
                &at,
                &repo,
                "refs/heads/sym2",
                LIBRARY,
                &some(lab.id("merge")),
            );
            cases.id(&at, &repo, "refs/heads/loose", LIBRARY, &some(second));
            cases.id(&at, &repo, "refs/heads/absent", Expect::Own, &Want::None);
            cases.branch(&at, &repo, LIBRARY, &some("main"));
        }
        for (name, content) in [
            ("empty", ""),
            (
                "only-a-header",
                "# pack-refs with: peeled fully-peeled sorted \n",
            ),
        ] {
            let repo = lab.copy(name);
            fs::write(repo.root.join(".git/packed-refs"), content).unwrap();
            let at = format!("{format} {name}");
            cases.id(
                &at,
                &repo,
                "refs/heads/main",
                LIBRARY,
                &some(lab.id("merge")),
            );
            cases.id(&at, &repo, "refs/heads/absent", Expect::Own, &Want::None);
            cases.branch(&at, &repo, LIBRARY, &some("main"));
        }
    }
    cases.done();
}

/// A checkout with its own `HEAD`: the main one or a linked one.
struct Checkout {
    repo: GitRepo,
    /// Where its `HEAD` is.
    own: PathBuf,
    /// Where the refs of the repository are.
    common: PathBuf,
}

fn checkouts(lab: &Lab, name: &str) -> [Checkout; 2] {
    let main = lab.copy(&format!("{name}-main"));
    let linked = lab.path(&format!("{name}-linked"));
    let add = ["worktree", "add", "-q", "--no-checkout", "-b", "other"];
    main.run(add.into_iter().chain([text(&linked), "side"]))
        .unwrap();
    let linked = GitRepo::at(linked);
    let common = main.root.join(".git");
    let own = git_dir(&linked);
    assert_ne!(own, common);
    [
        Checkout {
            repo: main,
            own: common.clone(),
            common: common.clone(),
        },
        Checkout {
            repo: linked,
            own,
            common,
        },
    ]
}

#[test]
fn the_current_branch_reads_as_git_reads_it() {
    if !apart("the_current_branch_reads_as_git_reads_it") {
        return;
    }
    let ambiguous = Expect::Own;
    let mut cases = Cases::default();
    for format in FORMATS {
        let lab = Lab::new(format);
        let first = lab.id("first");
        let mut number = 0;
        // `arrange` gets the checkout and the name of its branch.
        let mut case = |label: &str,
                        expect: Expect,
                        want: fn(&str) -> Want,
                        arrange: &dyn Fn(&Checkout, &str)| {
            number += 1;
            let pair = checkouts(&lab, &format!("head-{number}"));
            for (checkout, kind, branch) in
                [(&pair[0], "main", "main"), (&pair[1], "linked", "other")]
            {
                arrange(checkout, branch);
                let at = format!("{format} {kind} checkout, {label}");
                cases.branch(&at, &checkout.repo, expect, &want(branch));
            }
        };
        let update = |checkout: &Checkout, name: &str| {
            git(&checkout.repo, ["update-ref", name, first]);
        };
        let head = |checkout: &Checkout, content: &str| {
            fs::write(checkout.own.join("HEAD"), content).unwrap();
        };

        case("on a branch", LIBRARY, some, &|_, _| {});
        case("on a packed branch", LIBRARY, some, &|checkout, _| {
            git(&checkout.repo, ["pack-refs", "--all", "--prune"]);
        });
        case(
            "on a branch with a slash",
            LIBRARY,
            |_| some("feature/x"),
            &|checkout, _| {
                update(checkout, "refs/heads/feature/x");
                git(
                    &checkout.repo,
                    ["symbolic-ref", "HEAD", "refs/heads/feature/x"],
                );
            },
        );
        case("unborn", LIBRARY, |_| some("unborn"), &|checkout, _| {
            git(
                &checkout.repo,
                ["symbolic-ref", "HEAD", "refs/heads/unborn"],
            );
        });
        case("detached", LIBRARY, |_| Want::None, &|checkout, _| {
            git(&checkout.repo, ["update-ref", "--no-deref", "HEAD", first]);
        });
        case(
            "through a symbolic ref",
            LIBRARY,
            |_| some("main"),
            &|checkout, _| {
                git(&checkout.repo, ["symbolic-ref", "HEAD", "refs/heads/sym2"]);
            },
        );
        case("without a line end", LIBRARY, some, &|checkout, branch| {
            head(checkout, &format!("ref: refs/heads/{branch}"));
        });
        case("on a tag", Expect::Own, |_| Want::Same, &|checkout, _| {
            head(checkout, "ref: refs/tags/v1\n");
        });
        case(
            "on a remote branch",
            Expect::Own,
            |_| Want::Same,
            &|checkout, _| {
                head(checkout, "ref: refs/remotes/o/absent\n");
            },
        );
        case(
            "on a dangling chain",
            LIBRARY,
            |_| some("nope"),
            &|checkout, _| {
                write_ref(
                    &checkout.common,
                    "refs/heads/dangling",
                    b"ref: refs/heads/nope\n",
                );
                head(checkout, "ref: refs/heads/dangling\n");
            },
        );
        case(
            "in a loop",
            Expect::Same,
            |_| Want::Fails,
            &|checkout, _| {
                write_ref(&checkout.common, "refs/heads/loop", b"ref: HEAD\n");
                head(checkout, "ref: refs/heads/loop\n");
            },
        );
        case(
            "a tag of the name",
            ambiguous,
            |_| Want::Same,
            &|checkout, branch| {
                update(checkout, &format!("refs/tags/{branch}"));
            },
        );
        case(
            "a packed tag of the name",
            ambiguous,
            |_| Want::Same,
            &|checkout, branch| {
                update(checkout, &format!("refs/tags/{branch}"));
                git(&checkout.repo, ["pack-refs", "--all", "--prune"]);
            },
        );
        case(
            "a ref of the name",
            ambiguous,
            |_| Want::Same,
            &|checkout, branch| {
                update(checkout, &format!("refs/{branch}"));
            },
        );
        case(
            "a remote of the name",
            ambiguous,
            some,
            &|checkout, branch| {
                update(checkout, &format!("refs/remotes/{branch}"));
            },
        );
        case(
            "a remote HEAD of the name",
            ambiguous,
            some,
            &|checkout, branch| {
                update(checkout, &format!("refs/remotes/{branch}/HEAD"));
            },
        );
        case(
            "a remote branch below the name",
            LIBRARY,
            some,
            &|checkout, branch| {
                update(checkout, &format!("refs/remotes/{branch}/topic"));
            },
        );
        case(
            "a file of the name in the checkout's directory",
            ambiguous,
            |_| Want::Same,
            &|checkout, branch| {
                fs::write(checkout.own.join(branch), line(first)).unwrap();
            },
        );
        case(
            "a file of the name in the repository's directory",
            ambiguous,
            |_| Want::Same,
            &|checkout, branch| {
                fs::write(checkout.common.join(branch), line(first)).unwrap();
            },
        );
        case(
            "a broken tag of the name",
            Expect::Own,
            |_| Want::Same,
            &|checkout, branch| {
                write_ref(
                    &checkout.common,
                    &format!("refs/tags/{branch}"),
                    b"garbage\n",
                );
            },
        );
        case(
            "a dangling tag of the name",
            ambiguous,
            |_| Want::Same,
            &|checkout, branch| {
                let dangling = b"ref: refs/heads/nope\n";
                write_ref(&checkout.common, &format!("refs/tags/{branch}"), dangling);
            },
        );

        // With a `HEAD` that is no ref Git does not see a repository.
        let pair = checkouts(&lab, "garbage");
        for (checkout, kind) in [(&pair[0], "main"), (&pair[1], "linked")] {
            head(checkout, "garbage\n");
            let at = format!("{format} {kind} checkout, garbage");
            cases.branch(&at, &checkout.repo, Expect::Own, &Want::Fails);
        }
    }
    cases.done();
}

/// `HEAD` and three hierarchies of refs belong to a checkout; a linked
/// checkout and the main one each see their own.
#[test]
fn refs_of_a_checkout_are_read_from_that_checkout() {
    if !apart("refs_of_a_checkout_are_read_from_that_checkout") {
        return;
    }
    let mut cases = Cases::default();
    for format in FORMATS {
        let lab = Lab::new(format);
        let pair = checkouts(&lab, "own");
        let ids = [lab.id("first"), lab.id("second")];
        let heads = [lab.id("merge"), lab.id("side")];
        let own = ["refs/worktree/x", "refs/bisect/x", "refs/rewritten/x"];
        for (checkout, id) in pair.iter().zip(ids) {
            for name in own {
                git(&checkout.repo, ["update-ref", name, id]);
                assert!(checkout.own.join(name).is_file());
            }
        }
        git(
            &pair[1].repo,
            ["update-ref", "refs/worktree/linked-only", ids[1]],
        );
        git(&pair[1].repo, ["update-ref", "refs/heads/shared", ids[1]]);
        for (index, checkout) in pair.iter().enumerate() {
            let at = format!("{format} checkout {index}");
            let repo = &checkout.repo;
            for name in own {
                cases.id(&at, repo, name, LIBRARY, &some(ids[index]));
                cases.target(&at, repo, name, LIBRARY, &Want::None);
            }
            cases.id(&at, repo, "HEAD", LIBRARY, &some(heads[index]));
            cases.id(&at, repo, "refs/heads/shared", LIBRARY, &some(ids[1]));
            let (expect, want) = match index {
                0 => (Expect::Own, Want::None),
                _ => (LIBRARY, some(ids[1])),
            };
            cases.id(&at, repo, "refs/worktree/linked-only", expect, &want);
            let branch = ["main", "other"][index];
            let head = format!("refs/heads/{branch}");
            cases.target(&at, repo, "HEAD", LIBRARY, &some(&head));
            cases.branch(&at, repo, LIBRARY, &some(branch));
        }
        // Packed, these names are found by Git from every checkout.
        git(&pair[0].repo, ["pack-refs", "--all", "--prune"]);
        let packed = pair[0].common.join("packed-refs");
        let mut content = fs::read_to_string(&packed).unwrap();
        content.push_str(&format!("{} refs/worktree/packed\n", ids[0]));
        fs::write(&packed, content).unwrap();
        for (index, checkout) in pair.iter().enumerate() {
            let at = format!("{format} checkout {index}, packed");
            let name = "refs/worktree/packed";
            let doubt = Expect::Own;
            cases.id(&at, &checkout.repo, name, doubt, &Want::Same);
            cases.id(
                &at,
                &checkout.repo,
                "refs/heads/shared",
                LIBRARY,
                &some(ids[1]),
            );
        }
    }
    cases.done();
}

fn refs_in_a_namespace() {
    let lab = Lab::new("sha1");
    let repo = &lab.repo;
    let inside = "refs/namespaces/space/refs/heads/inside";
    git(repo, ["update-ref", "--no-deref", inside, lab.id("first")]);
    let doubt = Expect::Own;
    let id = |name: &str| agree(repo, doubt, |repo| repo.optional_oid(name));
    // Git reads refs by their full names whatever the namespace is.
    assert_eq!(id(inside), Ok(Some(lab.id("first").to_owned())));
    assert_eq!(id("refs/heads/main"), Ok(Some(lab.id("merge").to_owned())));
    assert_eq!(id("refs/heads/inside"), Ok(None));
    let target = agree(repo, doubt, |repo| repo.symbolic_target("refs/heads/sym"));
    assert_eq!(target, Ok(Some("refs/heads/main".to_owned())));
    let branch = agree(repo, doubt, |repo| repo.current_branch());
    assert_eq!(branch, Ok(Some("main".to_owned())));
}

#[test]
fn a_namespace_sends_ref_reads_to_git() {
    let name = "a_namespace_sends_ref_reads_to_git";
    let environments: [&[(&str, &str)]; 1] = [&[("GIT_NAMESPACE", "space")]];
    if rerun_apart_with(module_path!(), name, &environments) {
        refs_in_a_namespace();
    }
}

fn set_modified(file: &Path, time: std::time::SystemTime) {
    let handle = fs::File::options().write(true).open(file).unwrap();
    handle.set_modified(time).unwrap();
}

/// One `GitRepo`, and between its reads a `git` process that writes.
#[test]
fn ref_reads_see_what_git_wrote_since() {
    if !apart("ref_reads_see_what_git_wrote_since") {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = &lab.copy("fresh");
        let (a, b, c) = (lab.id("first"), lab.id("second"), lab.id("third"));
        let see = |name: &str, id: &str, step: &str| {
            let found = agree(repo, LIBRARY, |repo| repo.optional_oid(name));
            assert_eq!(found, Ok(Some(id.to_owned())), "{format} {step}");
        };
        let loose = |name: &str| repo.root.join(".git").join(name).is_file();
        let name = "refs/heads/new";
        let nothing = agree(repo, Expect::Own, |repo| repo.optional_oid(name));
        assert_eq!(nothing, Ok(None), "{format} at the start");

        git(repo, ["update-ref", name, a]);
        see(name, a, "new loose ref");
        git(repo, ["update-ref", name, b]);
        see(name, b, "moved");
        git(repo, ["pack-refs", "--all", "--prune"]);
        assert!(!loose(name));
        see(name, b, "packed for the first time");
        git(repo, ["update-ref", name, a]);
        assert!(loose(name));
        see(name, a, "loose over packed");
        git(repo, ["pack-refs", "--all", "--prune"]);
        assert!(!loose(name));
        see(name, a, "packed again");
        git(repo, ["update-ref", "-d", name]);
        let nothing = agree(repo, Expect::Own, |repo| repo.optional_oid(name));
        assert_eq!(nothing, Ok(None), "{format} deleted from the packed refs");

        // A reader that trusts the time of the file would keep the old value.
        let name = "refs/heads/timed";
        let packed = repo.root.join(".git/packed-refs");
        git(repo, ["update-ref", name, a]);
        git(repo, ["pack-refs", "--all", "--prune"]);
        let before = fs::metadata(&packed).unwrap().modified().unwrap();
        see(name, a, "before the rewrite");
        git(repo, ["update-ref", name, b]);
        git(repo, ["pack-refs", "--all", "--prune"]);
        set_modified(&packed, before);
        assert_eq!(fs::metadata(&packed).unwrap().modified().unwrap(), before);
        assert!(!loose(name));
        see(name, b, "packed refs rewritten with the old time");

        let target = |name: &str, target: &str, step: &str| {
            let found = agree(repo, LIBRARY, |repo| repo.symbolic_target(name));
            assert_eq!(found, Ok(Some(target.to_owned())), "{format} {step}");
        };
        let branch = |branch: &str, step: &str| {
            let found = agree(repo, LIBRARY, |repo| repo.current_branch());
            assert_eq!(found, Ok(Some(branch.to_owned())), "{format} {step}");
        };
        let name = "refs/heads/pointer";
        git(repo, ["symbolic-ref", name, "refs/heads/main"]);
        target(name, "refs/heads/main", "new symbolic ref");
        see(name, lab.id("merge"), "new symbolic ref");
        git(repo, ["symbolic-ref", name, "refs/heads/timed"]);
        target(name, "refs/heads/timed", "symbolic ref changed");
        see(name, b, "symbolic ref changed");
        branch("main", "at the start");
        git(repo, ["symbolic-ref", "HEAD", "refs/heads/timed"]);
        branch("timed", "HEAD changed");
        target("HEAD", "refs/heads/timed", "HEAD changed");
        git(repo, ["update-ref", "HEAD", c]);
        see("HEAD", c, "HEAD moved its packed branch");
        see("refs/heads/timed", c, "HEAD moved its packed branch");
        git(repo, ["update-ref", "--no-deref", "HEAD", a]);
        see("HEAD", a, "HEAD detached");
        let detached = agree(repo, LIBRARY, |repo| repo.current_branch());
        assert_eq!(detached, Ok(None), "{format} HEAD detached");
        git(repo, ["update-ref", "refs/tags/timed", a]);
        let ambiguous = agree(repo, LIBRARY, |repo| repo.current_branch());
        assert_eq!(ambiguous, Ok(None), "{format} a tag while detached");
        git(repo, ["symbolic-ref", "HEAD", "refs/heads/timed"]);
        let ambiguous = agree(repo, Expect::Own, |repo| repo.current_branch());
        // `git symbolic-ref --short` prints `heads/timed` beside a tag
        // of the name; the branch is `timed` all the same.
        assert_eq!(ambiguous, Ok(Some("timed".to_owned())), "{format} a tag");

        // A fetch writes the remote-tracking ref this process reads next.
        let other = lab.copy("fresh-source");
        let tracking = "refs/remotes/source/main";
        let refspec = format!("+refs/heads/main:{tracking}");
        let fetch = || git(repo, ["fetch", "-q", text(&other.root), &refspec]);
        fetch();
        see(tracking, lab.id("merge"), "fetched");
        let tree = lab.id("tree");
        let commit = ["commit-tree", tree, "-p", lab.id("merge"), "-m", "next"];
        let next = git_fed(&other, &commit, b"");
        git(&other, ["update-ref", "refs/heads/main", &next]);
        fetch();
        see(tracking, &next, "fetched again");
        let kinds = agree(repo, LIBRARY, |repo| {
            repo.object_types(std::slice::from_ref(&next))
        });
        assert_eq!(kinds.unwrap()[&next].as_deref(), Some("commit"), "{format}");
        git(&other, ["pack-refs", "--all", "--prune"]);
        git(repo, ["pack-refs", "--all", "--prune"]);
        fetch();
        see(tracking, &next, "fetched after packing");
    }
}

/// One handle shared by reader threads, each of which asks the library,
/// while `git` processes move the refs and pack them.
#[test]
fn threads_read_refs_through_one_handle_while_git_packs_them() {
    if !apart("threads_read_refs_through_one_handle_while_git_packs_them") {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = &lab.copy("threads");
        let values = [lab.id("first"), lab.id("second")];
        let names = [
            "refs/heads/t0",
            "refs/heads/t1",
            "refs/tags/t2",
            "refs/heads/pointer",
        ];
        for name in &names[..3] {
            git(repo, ["update-ref", name, values[0]]);
        }
        git(repo, ["symbolic-ref", names[3], names[0]]);
        let done = AtomicBool::new(false);

        let answered = std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for round in 1..=100 {
                    let value = values[round % 2];
                    let mut moves = String::new();
                    for name in &names[..3] {
                        moves.push_str(&format!("update {name} {value}\n"));
                    }
                    git_fed(repo, &["update-ref", "--stdin"], moves.as_bytes());
                    git(repo, ["pack-refs", "--all", "--prune"]);
                }
                done.store(true, Ordering::Relaxed);
            });
            let readers: Vec<_> = (0..8)
                .map(|reader| {
                    let done = &done;
                    scope.spawn(move || {
                        let mut call = reader;
                        while call < 200 || !done.load(Ordering::Relaxed) {
                            let name = names[call % names.len()];
                            let found = repo.optional_oid(name).unwrap().unwrap();
                            assert!(values.contains(&found.as_str()), "{name}: {found}");
                            let target = repo.symbolic_target(names[3]).unwrap();
                            assert_eq!(target.as_deref(), Some(names[0]));
                            call += 1;
                        }
                        call
                    })
                })
                .collect();
            writer.join().unwrap();
            let answered: Vec<_> = readers
                .into_iter()
                .map(|reader| reader.join().unwrap())
                .collect();
            for name in names {
                let last = agree(repo, LIBRARY, |repo| repo.optional_oid(name));
                assert_eq!(last, Ok(Some(values[0].to_owned())), "{format} {name}");
            }
            answered
        });
        println!("{format}: calls per thread: {answered:?}");
        for calls in answered {
            assert!(calls >= 200, "{format}: {calls}");
        }
    }
}
