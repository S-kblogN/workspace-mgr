//! The entries of an index, as `git ls-files --stage` lists them, and the
//! checkouts of a repository, as `git worktree list --porcelain` lists
//! them.

use super::environment::{Variables, staged_in};
use super::*;
use crate::git::Worktree;
use crate::process::run_bytes;

/// Pathspecs as the callers pass them, and the magic `git` reads in them.
const PATHSPECS: &[&[&str]] = &[
    &[],
    &["."],
    &["d"],
    &["d/"],
    &["d2"],
    &["d/sub"],
    &["d/f.txt/"],
    &["*.txt"],
    &["star*.txt"],
    &[":(literal)star*.txt"],
    &[":(glob)**/g.txt"],
    &[":(glob)*.txt"],
    &[":(icase)A.TXT"],
    &[":(exclude)d", "."],
    &[":!d", ":^d2"],
    &[
        ":(top,exclude,glob)d/[s]ub",
        ":(top,exclude,glob)d/[s]ub/**",
    ],
    &[".workspace-mgr/local"],
    &[".workspace-mgr/local/"],
    &["mod"],
    &["mod/"],
    &["colon"],
    &[":colon/x.txt"],
    &["with space.txt"],
    &["a.txt", "run.sh", "absent"],
    &["absent"],
    &["conflict.txt"],
    &["later.txt"],
];

fn owned(pathspecs: &[&str]) -> Vec<String> {
    pathspecs
        .iter()
        .map(|pathspec| (*pathspec).to_owned())
        .collect()
}

/// Every case of [`PATHSPECS`], read with magic and literally.
fn listed_alike(repo: &GitRepo, index: Option<&Path>) {
    for pathspecs in PATHSPECS {
        for literal in [false, true] {
            agree(repo, Expect::Same, |repo| {
                repo.staged_entries(index, &owned(pathspecs), literal)
            })
            .unwrap();
        }
    }
}

/// An empty list of pathspecs selects no entry, where `git` would list
/// every one: the callers pass the paths they found, and none means none.
#[test]
fn no_pathspec_selects_no_entry() {
    if !alone!() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let repo = init(&directory.path().canonicalize().unwrap(), "sha1");
    populate(&repo);
    assert!(!repo.all_staged_entries(None).unwrap().is_empty());
    assert!(repo.staged_entries(None, &[]).unwrap().is_empty());
    assert!(repo.staged_entries_literally(None, &[]).unwrap().is_empty());
    assert!(repo.staged_paths(None, &[]).unwrap().is_empty());
}

fn blob(repo: &GitRepo, content: &[u8]) -> String {
    git_fed(repo, &["hash-object", "-w", "--stdin"], content)
}

/// Puts an entry into the index through the index protocol, so no name has
/// to exist in the file system and a name that is not UTF-8 works on every
/// platform.
fn add_entry(repo: &GitRepo, mode: &str, oid: &str, path: &[u8]) {
    let mut input = format!("{mode} {oid}\t").into_bytes();
    input.extend(path);
    input.push(0);
    git_fed(repo, &["update-index", "-z", "--index-info"], &input);
}

/// Nested directories, the siblings `d` and `d2`, an executable, a symbolic
/// link, a gitlink, names with magic or blanks, a name that is not UTF-8 and
/// tracked private state, committed; then a second commit with `later.txt`.
/// The two commits.
fn populate(repo: &GitRepo) -> (String, String) {
    let files: [(&[u8], &str, &[u8]); 15] = [
        (b"a.txt", "100644", b"a\n"),
        (b"d/f.txt", "100644", b"nested\n"),
        (b"d/sub/g.txt", "100644", b"deeper\n"),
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
        (b".workspace-mgr/local/state.json", "100644", b"{}\n"),
        (b".workspace-mgr/localized.txt", "100644", b"near\n"),
    ];
    for (path, mode, content) in files {
        let oid = blob(repo, content);
        add_entry(repo, mode, &oid, path);
    }
    // A gitlink names a commit that need not be stored.
    let named = blob(repo, b"stand-in");
    add_entry(repo, "160000", &named, b"mod");
    git(repo, ["commit", "-q", "-m", "first"]);
    let first = git(repo, ["rev-parse", "HEAD"]);
    let later = blob(repo, b"later\n");
    add_entry(repo, "100644", &later, b"later.txt");
    git(repo, ["commit", "-q", "-m", "second"]);
    (first, git(repo, ["rev-parse", "HEAD"]))
}

fn write(repo: &GitRepo, path: &str, content: &str) {
    let file = repo.root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, content).unwrap();
}

/// A repository whose Git directory is apart from its work tree.
fn separate(base: &Path, format: &str) -> GitRepo {
    let root = base.join("separate");
    fs::create_dir_all(&root).unwrap();
    let object_format = format!("--object-format={format}");
    let git_dir = base.join("separate.git");
    let repo = GitRepo::at(&root);
    with_ref_files(
        &repo,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &object_format,
            "--separate-git-dir",
            text(&git_dir),
        ],
    );
    settle(&repo);
    repo
}

#[test]
fn every_shape_of_an_index_is_listed_as_git_lists_it() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let repo = init(&base.join("repo"), format);
        let (first, second) = populate(&repo);
        listed_alike(&repo, None);

        // An index written anew since it was last read is read anew.
        let new = blob(&repo, b"new\n");
        add_entry(&repo, "100644", &new, b"new.txt");
        listed_alike(&repo, None);

        // Flags of entries, which the listing does not show.
        git(&repo, ["update-index", "--skip-worktree", "a.txt"]);
        git(&repo, ["update-index", "--assume-unchanged", "d/f.txt"]);
        write(&repo, "intent.txt", "intent\n");
        git(&repo, ["add", "-N", "intent.txt"]);
        listed_alike(&repo, None);

        // The sides of an unresolved merge, each in its stage.
        let mut sides = Vec::new();
        for (number, content) in [(1, "base\n"), (2, "ours\n"), (3, "theirs\n")] {
            let oid = blob(&repo, content.as_bytes());
            sides.extend(format!("100644 {oid} {number}\tconflict.txt\0").into_bytes());
        }
        git_fed(&repo, &["update-index", "-z", "--index-info"], &sides);
        listed_alike(&repo, None);
        git(&repo, ["update-index", "--force-remove", "conflict.txt"]);

        // Index format 4, whose paths are compressed.
        git(&repo, ["update-index", "--index-version", "4"]);
        listed_alike(&repo, None);
        git(&repo, ["update-index", "--index-version", "2"]);

        // A split index, with an entry added and one taken out since the
        // shared part was written.
        git(&repo, ["update-index", "--split-index"]);
        let split = blob(&repo, b"split\n");
        add_entry(&repo, "100644", &split, b"split.txt");
        git(&repo, ["update-index", "--force-remove", "empty"]);
        listed_alike(&repo, None);
        git(&repo, ["update-index", "--no-split-index"]);

        // An index without a checksum, which Git 2.40 and later writes
        // with `index.skipHash`, is read anew each time.
        git(&repo, ["config", "index.skipHash", "true"]);
        for content in [b"one\n", b"two\n"] {
            let oid = blob(&repo, content);
            add_entry(&repo, "100644", &oid, b"unhashed.txt");
            listed_alike(&repo, None);
        }
        git(&repo, ["config", "--unset", "index.skipHash"]);

        // A private index by its path, read anew once it changed, and one
        // that is not there, which lists nothing.
        let private = base.join("private-index");
        repo.run_with_index(&private, ["read-tree", &first], None, true)
            .unwrap();
        listed_alike(&repo, Some(&private));
        repo.run_with_index(&private, ["read-tree", &second], None, true)
            .unwrap();
        listed_alike(&repo, Some(&private));
        listed_alike(&repo, Some(&base.join("absent-index")));

        // With `core.splitIndex`, `git` keeps the shared part of a split
        // index in the Git directory, away from a private index; the
        // program has `git` write a private index whole all the same.
        git(&repo, ["config", "core.splitIndex", "true"]);
        write(&repo, "private.txt", "private\n");
        let writes: [&[&str]; 3] = [
            &["add", "-A", "--", "private.txt"],
            &["update-index", "--force-remove", "a.txt"],
            &["write-tree"],
        ];
        for args in writes {
            repo.run_with_index(&private, args, None, true).unwrap();
            listed_alike(&repo, Some(&private));
        }
        git(&repo, ["config", "--unset", "core.splitIndex"]);

        // The index of a linked checkout, before it has one and after,
        // beside the one of the primary checkout.
        let linked = base.join("linked");
        git(
            &repo,
            [
                "worktree",
                "add",
                "-q",
                "--no-checkout",
                "--detach",
                text(&linked),
                "HEAD",
            ],
        );
        let linked = GitRepo::at(&linked);
        listed_alike(&linked, None);
        git(&linked, ["read-tree", "HEAD"]);
        let only = blob(&linked, b"linked\n");
        add_entry(&linked, "100644", &only, b"only-linked.txt");
        listed_alike(&linked, None);
        listed_alike(&repo, None);

        let separate = separate(&base, format);
        populate(&separate);
        listed_alike(&separate, None);
    }
}

#[test]
fn a_sparse_index_is_listed_in_full_as_git_lists_it() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let directory = tempfile::tempdir().unwrap();
        let repo = init(&directory.path().canonicalize().unwrap(), format);
        for path in ["in/a.txt", "out/b.txt", "out/deep/c.txt", "top.txt"] {
            write(&repo, path, path);
        }
        git(&repo, ["add", "-A"]);
        git(&repo, ["commit", "-q", "-m", "tree"]);
        git(
            &repo,
            ["sparse-checkout", "set", "--cone", "--sparse-index", "in"],
        );
        let raw = fs::read(repo.root.join(".git/index")).unwrap();
        assert!(
            raw.windows(4).any(|window| window == b"sdir"),
            "the index is sparse"
        );
        let cases: [&[&str]; 6] = [
            &[],
            &["out"],
            &["out/"],
            &["out/deep/c.txt"],
            &["in", "top.txt"],
            &["*.txt"],
        ];
        for pathspecs in cases {
            for literal in [false, true] {
                agree(&repo, Expect::Same, |repo| {
                    repo.staged_entries(None, &owned(pathspecs), literal)
                })
                .unwrap();
            }
        }
    }
}

/// The checkouts of `repo`, which `git` lists alike, and the primary one
/// of its Git directory known by its path alone, as `git --git-dir` names
/// it.
fn checkouts_alike(repo: &GitRepo) -> Vec<Worktree> {
    let listed = agree(repo, Expect::Same, |repo| repo.worktrees()).unwrap();
    let git_dir = repo.git_dir().unwrap();
    let printed = run_bytes(
        "git",
        [
            "--git-dir",
            text(&git_dir),
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ],
        &git_dir,
        &BTreeMap::new(),
        None,
        true,
    )
    .unwrap()
    .stdout;
    let printed = String::from_utf8(printed).unwrap();
    let primary = printed
        .split('\0')
        .next()
        .and_then(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from);
    assert_eq!(GitRepo::primary_worktree_of(&git_dir).unwrap(), primary);
    listed
}

#[test]
fn every_shape_of_a_repository_lists_its_checkouts_as_git_does() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let repo = init(&base.join("repo"), format);
        git(&repo, ["commit", "-q", "--allow-empty", "-m", "first"]);
        checkouts_alike(&repo);

        // Linked checkouts on a branch, detached and gone, named so that
        // their order depends on case.
        let add = |name: &str, branch: Option<&str>| {
            let path = base.join(name);
            match branch {
                Some(branch) => git(
                    &repo,
                    ["worktree", "add", "-q", "-b", branch, text(&path), "main"],
                ),
                None => git(
                    &repo,
                    ["worktree", "add", "-q", "--detach", text(&path), "main"],
                ),
            };
        };
        add("Upper", Some("upper"));
        add("lower", None);
        add("gone", Some("gone"));
        fs::remove_dir_all(base.join("gone")).unwrap();
        let lower = GitRepo::at(base.join("lower"));
        for fold in ["true", "false"] {
            git(&repo, ["config", "core.ignoreCase", fold]);
            checkouts_alike(&repo);
            checkouts_alike(&lower);
        }

        // A checkout whose `gitdir` record is missing or empty is not
        // listed, nor is a stray file in the registry.
        let registry = repo.root.join(".git/worktrees");
        for (name, record) in [("unrecorded", None), ("empty", Some(""))] {
            add(name, None);
            let file = registry.join(name).join("gitdir");
            match record {
                Some(record) => fs::write(file, record).unwrap(),
                None => fs::remove_file(file).unwrap(),
            }
        }
        fs::write(registry.join("stray"), "").unwrap();
        checkouts_alike(&repo);

        // An unborn branch, and a `HEAD` that names another symbolic ref.
        git(&lower, ["checkout", "-q", "--orphan", "unborn"]);
        git(
            &repo,
            ["symbolic-ref", "refs/heads/alias", "refs/heads/upper"],
        );
        fs::write(registry.join("Upper/HEAD"), "ref: refs/heads/alias\n").unwrap();
        let listed = checkouts_alike(&repo);
        assert!(
            listed
                .iter()
                .any(|tree| tree.branch.as_deref() == Some("unborn"))
        );

        // A branch `git` does not resolve leaves a checkout listed without
        // one: an empty ref file, a loop of symbolic refs, and more refs
        // than `git` reads, `HEAD` the first of five. A directory or a file
        // in the way of a ref leaves a branch yet to be born, and a ref
        // that is a symbolic link to a name below `refs/` names that ref.
        let refs = repo.root.join(".git/refs/heads");
        let head = registry.join("Upper/HEAD");
        let tip = git(&repo, ["rev-parse", "main"]);
        let files = [
            ("empty", String::new()),
            ("loop-a", "ref: refs/heads/loop-b\n".to_owned()),
            ("loop-b", "ref: refs/heads/loop-a\n".to_owned()),
            ("four-1", "ref: refs/heads/four-2\n".to_owned()),
            ("four-2", "ref: refs/heads/four-3\n".to_owned()),
            ("four-3", "ref: refs/heads/four-4\n".to_owned()),
            ("four-4", format!("{tip}\n")),
            ("five-1", "ref: refs/heads/five-2\n".to_owned()),
            ("five-2", "ref: refs/heads/five-3\n".to_owned()),
            ("five-3", "ref: refs/heads/five-4\n".to_owned()),
            ("five-4", "ref: refs/heads/five-5\n".to_owned()),
            ("five-5", format!("{tip}\n")),
            ("in-the-way/below", format!("{tip}\n")),
        ];
        for (name, content) in &files {
            let path = refs.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let upper = |listed: &[Worktree]| {
            let found = listed.iter().find(|tree| tree.path == base.join("Upper"));
            found.unwrap().branch.clone()
        };
        for (target, branch) in [
            ("empty", None),
            ("loop-a", None),
            ("four-1", Some("four-4")),
            ("five-1", None),
            ("in-the-way", Some("in-the-way")),
            ("upper/below", Some("upper/below")),
        ] {
            fs::write(&head, format!("ref: refs/heads/{target}\n")).unwrap();
            let listed = checkouts_alike(&repo);
            assert_eq!(upper(&listed).as_deref(), branch, "{target}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("refs/heads/upper", refs.join("linked")).unwrap();
            fs::write(&head, "ref: refs/heads/linked\n").unwrap();
            assert_eq!(upper(&checkouts_alike(&repo)).as_deref(), Some("upper"));
            fs::remove_file(refs.join("linked")).unwrap();
            // A `HEAD` that is a symbolic link: to a name below `refs/`,
            // and to a file `git` reads.
            let elsewhere = base.join("head-elsewhere");
            fs::write(&elsewhere, "ref: refs/heads/upper\n").unwrap();
            for target in [Path::new("refs/heads/upper"), elsewhere.as_path()] {
                fs::remove_file(&head).unwrap();
                symlink(target, &head).unwrap();
                assert_eq!(upper(&checkouts_alike(&repo)).as_deref(), Some("upper"));
            }
            fs::remove_file(&head).unwrap();
        }
        for (name, _) in &files {
            fs::remove_file(refs.join(name)).unwrap();
        }
        fs::remove_dir(refs.join("in-the-way")).unwrap();
        fs::write(&head, "ref: refs/heads/alias\n").unwrap();

        // Paths recorded from the registry, which Git 2.48 and later write
        // with `--relative-paths` and resolve; from those versions on, a
        // record of blanks names the checkout's own directory there.
        let relative = base.join("relative");
        let added = repo
            .run_unchecked([
                "worktree",
                "add",
                "-q",
                "--relative-paths",
                "--detach",
                text(&relative),
                "main",
            ])
            .unwrap();
        if added.success() {
            let recorded = fs::read_to_string(registry.join("relative/gitdir")).unwrap();
            assert!(!Path::new(recorded.trim()).is_absolute(), "{recorded}");
            let listed = checkouts_alike(&repo);
            assert!(listed.iter().any(|tree| tree.path == relative));
            checkouts_alike(&GitRepo::at(&relative));
            add("blank", None);
            fs::write(registry.join("blank/gitdir"), "\n").unwrap();
            let listed = checkouts_alike(&repo);
            let blank = registry.join("blank");
            assert!(listed.iter().any(|tree| tree.path == blank));
        }

        // `git` names the Git directory of a separate one as its primary
        // checkout.
        let separate = separate(&base, format);
        let listed = checkouts_alike(&separate);
        assert_eq!(listed[0].path, base.join("separate.git"));

        // A bare repository, alone and with a linked checkout.
        let bare = base.join("bare.git");
        with_ref_files(
            &repo,
            &["clone", "-q", "--bare", text(&repo.root), text(&bare)],
        );
        let bare = GitRepo::at(&bare);
        assert!(checkouts_alike(&bare)[0].bare);
        let of_bare = base.join("of-bare");
        git(
            &bare,
            ["worktree", "add", "-q", "--detach", text(&of_bare), "main"],
        );
        checkouts_alike(&bare);
        checkouts_alike(&GitRepo::at(&of_bare));
    }
}

/// The variables that `git` hands to a hook, as a program that a hook
/// starts finds them: the primary checkout of a Git directory named by its
/// path gives way to neither `GIT_DIR` nor `GIT_WORK_TREE`, as with `git
/// --git-dir`.
#[test]
fn what_a_hook_is_handed_moves_nothing_git_would_not_move() {
    if !alone!() {
        return;
    }
    let name = "what_a_hook_is_handed_moves_nothing_git_would_not_move";
    let cases: [(&str, Variables); 3] = [
        ("relative", |_| vec![("GIT_DIR", ".git".to_owned())]),
        ("elsewhere", |stage| {
            vec![
                ("GIT_DIR", stage.path("other/.git")),
                ("GIT_WORK_TREE", stage.path("plain")),
            ]
        }),
        ("tree", |stage| vec![("GIT_WORK_TREE", stage.path("plain"))]),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    let loose = stage.repo("loose");
    let git_dir = loose.root.join(".git");
    let printed = run_bytes(
        "git",
        [
            "--git-dir",
            text(&git_dir),
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ],
        &git_dir,
        &BTreeMap::new(),
        None,
        true,
    )
    .unwrap()
    .stdout;
    let printed = String::from_utf8(printed).unwrap();
    let primary = printed
        .split('\0')
        .next()
        .and_then(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from);
    assert_eq!(primary.as_deref(), Some(loose.root.as_path()), "{case}");
    assert_eq!(
        GitRepo::primary_worktree_of(&git_dir).unwrap(),
        primary,
        "{case}"
    );
}
