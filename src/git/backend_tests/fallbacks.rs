//! Repositories and settings `git` treats in a way of its own that the
//! library does not follow: each has to end at `git`, with its answer.

use super::objects::{keep, owned, write_blob};
use super::*;

const GIT_REFUSES: &str = "git does not start with this configuration";
const EXTENSION: &str = "repository extension";

type Found<T> = std::result::Result<T, String>;

/// What the queries that read objects, trees and history answer about one
/// commit and one blob, each through both backends.
#[derive(Debug)]
struct Reads {
    has_commit: Found<bool>,
    kinds: Found<BTreeMap<String, Option<String>>>,
    blobs: Found<BTreeMap<String, Vec<u8>>>,
    stored: Found<(String, Vec<u8>)>,
    tree: Found<Vec<Option<(String, String)>>>,
    commit: Found<Vec<Option<(String, String)>>>,
    descends: Found<bool>,
    base: Found<Option<String>>,
    listing: Found<usize>,
    entries: Found<usize>,
    files: Found<usize>,
}

fn reads(repo: &GitRepo, expect: Expect, name: &str, commit: &str, blob: &str) -> Reads {
    let ids = owned(&[commit, blob]);
    let blobs = owned(&[blob]);
    let names = owned(&[name]);
    let paths = owned(&["d/nested/deep/leaf.txt", "d", "absent"]);
    let none: Vec<String> = Vec::new();
    Reads {
        has_commit: agree(repo, expect, |repo| repo.has_commit(commit)),
        kinds: agree(repo, expect, |repo| repo.object_types(&ids)),
        blobs: agree(repo, expect, |repo| repo.read_blobs(&blobs)),
        stored: agree(repo, expect, |repo| repo.unreplaced_object(commit)),
        tree: agree(repo, expect, |repo| repo.peel(&names, true)),
        commit: agree(repo, expect, |repo| repo.peel(&names, false)),
        descends: agree(repo, expect, |repo| repo.is_ancestor(name, name)),
        base: agree(repo, expect, |repo| repo.merge_base(name, name)),
        listing: agree(repo, expect, |repo| {
            let listed = repo.list_tree(name, &none, false, false)?;
            Ok(listed.len())
        }),
        entries: agree(repo, expect, |repo| {
            Ok(repo.tree_entries(name, &paths)?.len())
        }),
        files: agree(repo, expect, |repo| Ok(repo.blob_ids(name, &paths)?.len())),
    }
}

/// `git` follows a chain of alternates through a few stores and takes an
/// object beyond them for missing; the library follows the whole chain.
#[test]
fn a_chain_of_alternates_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        for hops in [1, 2, 6, 7] {
            let directory = tempfile::tempdir().unwrap();
            let base = directory.path().canonicalize().unwrap();
            let stores: Vec<GitRepo> = (0..=hops)
                .map(|store| init(&base.join(format!("store-{store}")), format))
                .collect();
            for pair in stores.windows(2) {
                let lender = pair[1].root.join(".git/objects");
                let alternates = pair[0].root.join(".git/objects/info/alternates");
                fs::write(alternates, format!("{}\n", text(&lender))).unwrap();
            }
            // Only the last store holds them.
            let last = &stores[hops];
            let blob = write_blob(last, b"far away\n");
            let listing = format!("100644 blob {blob}\tfar.txt\n");
            let tree = git_fed(last, &["mktree"], listing.as_bytes());
            let far = git_fed(last, &["commit-tree", &tree, "-m", "far"], b"");
            // `git update-ref` refuses an object it does not find.
            let borrower = &stores[0];
            let branch = borrower.root.join(".git/refs/heads/far");
            fs::write(branch, format!("{far}\n")).unwrap();

            let expect = match hops {
                1 => Expect::Library,
                _ => Expect::Git("nested alternates"),
            };
            let at = format!("{format}, {hops} stores away");
            let found = reads(borrower, expect, "refs/heads/far", &far, &blob);
            let reached = hops < 7;
            assert_eq!(found.has_commit, Ok(reached), "{at}");
            assert_eq!(found.blobs.is_ok(), reached, "{at}: {found:?}");
            assert_eq!(found.stored.is_ok(), reached, "{at}: {found:?}");
            assert_eq!(found.descends.is_ok(), reached, "{at}: {found:?}");
            assert_eq!(found.listing.is_ok(), reached, "{at}: {found:?}");
            let kinds = found.kinds.unwrap();
            assert_eq!(kinds[&far].is_some(), reached, "{at}");
            assert_eq!(kinds[&blob].is_some(), reached, "{at}");
            if reached {
                assert_eq!(found.tree, Ok(vec![Some((tree, "tree".to_owned()))]));
                assert_eq!(found.base, Ok(Some(far)), "{at}");
            } else {
                assert_eq!(found.tree, Ok(vec![None]), "{at}");
            }
        }
    }
}

/// `git` reads its configuration before every command and refuses to run
/// with a value it cannot read; the library reads few of the keys. Which
/// values a `git` refuses depends on its version, so `git` is asked.
#[test]
fn a_configuration_value_git_refuses_is_left_to_git() {
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let (merge, blob) = (lab.id("merge"), lab.id("blob"));
    let mut refused = Vec::new();
    for (name, settings) in [
        ("filemode", "[core]\n\tfilemode = maybe\n"),
        ("symlinks", "[core]\n\tsymlinks = maybe\n"),
        ("autocrlf", "[core]\n\tautocrlf = xyz\n"),
        ("trustctime", "[core]\n\ttrustctime = maybe\n"),
        ("quotepath", "[core]\n\tquotepath = maybe\n"),
        ("safecrlf", "[core]\n\tsafecrlf = bogus\n"),
        ("packed-git-limit", "[core]\n\tpackedGitLimit = x\n"),
        ("packed-git-window", "[core]\n\tpackedGitWindowSize = x\n"),
        ("commit-graph", "[core]\n\tcommitGraph = maybe\n"),
        ("editor", "[core]\n\teditor\n"),
        ("comment-char", "[core]\n\tcommentChar =\n"),
        ("user-name", "[user]\n\tname\n"),
        ("author-name", "[author]\n\tname\n"),
        ("encoding", "[i18n]\n\tcommitEncoding\n"),
        ("push-default", "[push]\n\tdefault = bogus\n"),
        ("rebase", "[branch]\n\tautosetuprebase = bogus\n"),
        ("pack-size", "[pack]\n\tpackSizeLimit = x\n"),
        ("advice", "[advice]\n\tdetachedHead = maybe\n"),
        // Values `git` takes: nothing here may send a query away.
        (
            "fine",
            "[core]\n\tfilemode = false\n[user]\n\tname = Somebody\n",
        ),
        ("unread", "[workspace-mgr]\n\tunknown = maybe\n"),
    ] {
        let repo = lab.copy(name);
        append(&repo, settings);
        // The question the queries ask `git` before the library answers.
        let empty_tree = format!("{}^{{tree}}", lab.id("empty-tree"));
        let starts = repo
            .run_unchecked(["rev-parse", "--verify", "-q", &empty_tree])
            .unwrap()
            .success();
        let expect = if starts {
            Expect::Library
        } else {
            refused.push(name);
            Expect::Git(GIT_REFUSES)
        };
        let found = reads(&repo, expect, "refs/heads/main", merge, blob);
        let main = agree(&repo, expect, |repo| repo.optional_oid("refs/heads/main"));
        // `git` reads some of the values only where it needs them, so what
        // fails is certain only for a value every command reads.
        if starts || ["filemode", "symlinks", "user-name"].contains(&name) {
            assert_eq!(found.has_commit.is_ok(), starts, "{name}: {found:?}");
            assert_eq!(found.kinds.is_ok(), starts, "{name}: {found:?}");
            assert_eq!(found.descends.is_ok(), starts, "{name}: {found:?}");
            assert_eq!(found.listing.is_ok(), starts, "{name}: {found:?}");
            assert_eq!(main.is_ok(), starts, "{name}: {main:?}");
        }
        let _ = agree(&repo, expect, GitRepo::current_branch);
        let _ = agree(&repo, expect, GitRepo::common_dir);
        let _ = agree(&repo, expect, |repo| {
            GitRepo::discover(&repo.root).map(|found| found.root)
        });
    }
    for name in ["filemode", "symlinks", "user-name"] {
        assert!(refused.contains(&name), "{refused:?}");
    }

    // A value that `git` refuses only when it parses a commit: whether it
    // starts says nothing, so the library looks for this one itself.
    let late = Expect::Git("a hooks path git may refuse");
    for (name, settings) in [
        ("hooks-path", "[core]\n\thooksPath\n"),
        (
            "hooks-path-twice",
            "[core]\n\tHOOKSPATH\n\thookspath = hooks\n",
        ),
    ] {
        let repo = lab.copy(name);
        append(&repo, settings);
        reads(&repo, late, "refs/heads/main", merge, blob);
        let _ = agree(&repo, late, |repo| repo.optional_oid("refs/heads/main"));
    }
    let repo = lab.copy("hooks-path-set");
    append(&repo, "[core]\n\thooksPath = hooks\n");
    let found = reads(&repo, Expect::Library, "refs/heads/main", merge, blob);
    assert_eq!(found.has_commit, Ok(true));
    assert!(!refused.contains(&"fine") && !refused.contains(&"unread"));
}

/// `git` is asked again whether it starts when a configuration file has
/// changed since it was asked.
#[test]
fn a_configuration_changed_between_reads_is_seen() {
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha256");
    let repo = lab.copy("changing");
    let config = repo.root.join(".git/config");
    let sound = fs::read(&config).unwrap();
    let main = |expect: Expect| agree(&repo, expect, |repo| repo.optional_oid("refs/heads/main"));
    let merge = Ok(Some(lab.id("merge").to_owned()));
    for _ in 0..3 {
        assert_eq!(main(Expect::Library), merge);
        append(&repo, "[core]\n\tfilemode = maybe\n");
        main(Expect::Git(GIT_REFUSES)).unwrap_err();
        main(Expect::Git(GIT_REFUSES)).unwrap_err();
        fs::write(&config, &sound).unwrap();
    }
    assert_eq!(main(Expect::Library), merge);
}

/// With `core.maxTreeDepth` `git` refuses a tree the library would walk.
/// A `git` that does not know the key yet lists the tree.
#[test]
fn a_tree_depth_limit_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let limit = Expect::Git("tree depth limit");
        for (name, settings) in [
            ("shallow-limit", "[core]\n\tmaxTreeDepth = 2\n"),
            ("other-case", "[CORE]\n\tMAXTREEDEPTH = 1\n"),
            ("wide-limit", "[core]\n\tmaxTreeDepth = 100000\n"),
        ] {
            let repo = lab.copy(name);
            append(&repo, settings);
            let refused = !repo
                .run_unchecked(["ls-tree", "-r", "refs/heads/main"])
                .unwrap()
                .success();
            let main = "refs/heads/main";
            for (with_trees, with_sizes) in [(false, false), (true, false), (true, true)] {
                let expect = match with_sizes {
                    true => Expect::Git("sizes are read by git"),
                    false => limit,
                };
                let under = owned(&["d"]);
                for under in [&under[..0], &under[..]] {
                    let listed = agree(&repo, expect, |repo| {
                        repo.list_tree(main, under, with_trees, with_sizes)
                    });
                    assert_eq!(listed.is_err(), refused, "{format} {name}: {listed:?}");
                }
            }
            let paths = owned(&["d/nested/deep/leaf.txt", "d", "top.txt"]);
            let files = agree(&repo, limit, |repo| repo.blob_ids(main, &paths));
            assert_eq!(files.is_err(), refused, "{format} {name}: {files:?}");
            let existing = agree(&repo, limit, |repo| repo.existing_paths(main, &paths));
            assert_eq!(existing.is_err(), refused, "{format} {name}: {existing:?}");
            let _ = agree(&repo, limit, |repo| repo.tree_entries(main, &paths));
            // Every other read goes the same way: the setting is the
            // repository's, not the question's.
            let id = agree(&repo, limit, |repo| repo.optional_oid(main));
            assert_eq!(id, Ok(Some(lab.id("merge").to_owned())), "{format} {name}");
        }
    }
}

/// With `extensions.worktreeConfig` a second file configures a checkout,
/// and what it says about the work tree `git` and the library read
/// differently.
#[test]
fn a_configuration_of_the_checkout_is_left_to_git() {
    if !alone!() {
        return;
    }
    let extension = Expect::Git(EXTENSION);
    let top = |repo: &GitRepo, expect: Expect| {
        agree(repo, expect, |repo| {
            GitRepo::discover(&repo.root).map(|found| found.root)
        })
    };
    let directories = |repo: &GitRepo, expect: Expect| {
        agree(repo, expect, |repo| {
            Ok((repo.git_dir()?, repo.common_dir()?))
        })
    };
    for format in FORMATS {
        let lab = Lab::new(format);
        let merge = Ok(Some(lab.id("merge").to_owned()));
        let main = |repo: &GitRepo, expect: Expect| {
            agree(repo, expect, |repo| repo.optional_oid("refs/heads/main"))
        };

        let plain = lab.copy("without");
        let root = plain.root.canonicalize().unwrap();
        assert_eq!(top(&plain, Expect::Library), Ok(root));

        // The second file calls the checkout bare: `git` has no work tree.
        let bare = lab.copy("called-bare");
        git(&bare, ["config", "extensions.worktreeConfig", "true"]);
        git(&bare, ["config", "--worktree", "core.bare", "true"]);
        assert!(bare.root.join(".git/config.worktree").is_file());
        let error = top(&bare, extension).unwrap_err();
        assert!(
            error.starts_with("not inside a Git repository: "),
            "{error}"
        );
        directories(&bare, extension).unwrap();
        assert_eq!(main(&bare, extension), merge, "{format}");

        // A key that changes no read falls back too: the file is not read.
        let harmless = lab.copy("harmless");
        git(&harmless, ["config", "extensions.worktreeConfig", "true"]);
        git(&harmless, ["config", "--worktree", "gc.auto", "0"]);
        let root = harmless.root.canonicalize().unwrap();
        assert_eq!(top(&harmless, extension), Ok(root), "{format}");
        directories(&harmless, extension).unwrap();
        assert_eq!(main(&harmless, extension), merge, "{format}");

        // The library sees the work tree the second file names, and
        // stands back for that before it looks at the extensions.
        let elsewhere = format!("[core]\n\tworktree = {}\n", text(&lab.repo.root));
        let moved = Expect::Git("the work tree is not the root");
        for (name, settings, expect) in [
            ("elsewhere", elsewhere.as_str(), moved),
            (
                "including",
                "[include]\n\tpath = /nowhere/config\n",
                extension,
            ),
            (
                "extended",
                "[extensions]\n\tworkspaceMgrUnknown = true\n",
                extension,
            ),
        ] {
            let repo = lab.copy(name);
            git(&repo, ["config", "extensions.worktreeConfig", "true"]);
            fs::write(repo.root.join(".git/config.worktree"), settings).unwrap();
            let _ = top(&repo, expect);
            let _ = directories(&repo, expect);
            let _ = main(&repo, expect);
        }

        // A bare repository whose linked checkout was added before the
        // extension was set by hand, and one added after: `core.bare`
        // stays in the shared file.
        let store = lab.path("store.git");
        let parent = GitRepo::at(lab.directory.path());
        let clone = ["clone", "-q", "--bare", text(&lab.repo.root), text(&store)];
        with_ref_files(&parent, &clone);
        let store = GitRepo::at(store);
        let add = ["worktree", "add", "-q", "--no-checkout", "--detach"];
        let before = lab.path("added-before");
        let added = store.run_unchecked(add.into_iter().chain([text(&before), "main"]));
        // `safe.bareRepository` of the system may forbid it.
        if !added.unwrap().success() {
            continue;
        }
        let before = GitRepo::at(before);
        let root = before.root.canonicalize().unwrap();
        assert_eq!(top(&before, Expect::Library), Ok(root), "{format}");
        let set = ["config", "extensions.worktreeConfig", "true"];
        git(&before, set);
        let after = lab.path("added-after");
        store
            .run(add.into_iter().chain([text(&after), "main"]))
            .unwrap();
        for linked in [before, GitRepo::at(after)] {
            let _ = top(&linked, extension);
            directories(&linked, extension).unwrap();
            assert_eq!(main(&linked, extension), merge, "{format}");
        }
    }
}

/// Every `git` gets the root as text, and finds no directory under a name
/// that is not text. Not every file system takes such a name.
#[cfg(unix)]
#[test]
fn a_root_that_is_not_text_is_left_to_git() {
    use std::os::unix::ffi::OsStrExt;

    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let plain = lab.copy("to-rename");
    let root = lab
        .path("r")
        .with_file_name(std::ffi::OsStr::from_bytes(b"r\xff"));
    if fs::rename(&plain.root, &root).is_err() {
        return;
    }
    let repo = GitRepo::at(root);
    let doubt = Expect::Git("the root is not text");
    let (merge, blob) = (lab.id("merge"), lab.id("blob"));
    let found = reads(&repo, doubt, "refs/heads/main", merge, blob);
    for failed in [
        found.has_commit.is_err(),
        found.kinds.is_err(),
        found.blobs.is_err(),
        found.stored.is_err(),
        found.tree.is_err(),
        found.descends.is_err(),
        found.listing.is_err(),
        found.entries.is_err(),
        found.files.is_err(),
    ] {
        assert!(failed, "{found:?}");
    }
    agree(&repo, doubt, |repo| repo.optional_oid("HEAD")).unwrap_err();
    agree(&repo, doubt, GitRepo::current_branch).unwrap_err();
    agree(&repo, doubt, GitRepo::common_dir).unwrap_err();
}

/// `git` reads the `shallow` file when it parses a commit, and fails on a
/// line that is no object id; the library reads the file for no query but
/// those about ancestry.
#[test]
fn a_shallow_file_git_cannot_read_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (merge, blob, first) = (lab.id("merge"), lab.id("blob"), lab.id("first"));
        let doubt = Expect::Git("a shallow file the library does not vouch for");
        for (name, content, fatal) in [
            ("garbage", "garbage\n".to_owned(), true),
            ("short", format!("{}\n", &first[..first.len() - 1]), true),
            ("unended", first.to_owned(), false),
            ("upper", format!("{}\n", first.to_uppercase()), false),
            ("blank", format!("{first}\n\n"), false),
            ("spaced", format!("{first} \n"), false),
        ] {
            let repo = lab.copy(name);
            fs::write(repo.root.join(".git/shallow"), content).unwrap();
            let found = reads(&repo, doubt, "refs/heads/main", merge, blob);
            if fatal {
                assert!(found.tree.is_err(), "{format} {name}: {found:?}");
                assert!(found.commit.is_err(), "{format} {name}: {found:?}");
                assert!(found.listing.is_err(), "{format} {name}: {found:?}");
                assert!(found.descends.is_err(), "{format} {name}: {found:?}");
            }
            let _ = agree(&repo, doubt, |repo| repo.optional_oid("HEAD"));
        }
        // A file of full ids is read alike: `git` ends the history there.
        let cut = lab.copy("cut");
        fs::write(cut.root.join(".git/shallow"), format!("{first}\n")).unwrap();
        let names = owned(&["refs/heads/main"]);
        let peeled = agree(&cut, Expect::Library, |repo| repo.peel(&names, false));
        assert_eq!(
            peeled,
            Ok(vec![Some((merge.to_owned(), "commit".to_owned()))])
        );
        let empty = lab.copy("empty");
        fs::write(empty.root.join(".git/shallow"), "").unwrap();
        let _ = agree(&empty, Expect::Library, |repo| repo.peel(&names, true));
    }
}

/// To say what kind an object has, the library reads and hashes all of
/// it, where `git` reads its header: a large one is left to `git`.
#[test]
fn the_kind_of_a_large_object_is_left_to_git() {
    if !alone!() {
        return;
    }
    const WHOLE: usize = 1024 * 1024;
    let lab = Lab::new("sha1");
    let repo = lab.copy("large");
    let large = write_blob(&repo, &vec![b'x'; WHOLE + 1]);
    let most = write_blob(&repo, &vec![b'y'; WHOLE]);
    let commit = keep(&repo, "large", &[large.clone(), most.clone()]);
    let blob = Some("blob".to_owned());
    let doubt = Expect::Git("the kind of a large object");
    for state in ["loose", "packed"] {
        if state == "packed" {
            git(&repo, ["gc", "-q", "--prune=now"]);
            let loose = repo.root.join(".git/objects").join(&large[..2]);
            assert!(!loose.join(&large[2..]).exists());
        }
        let ids = owned(&[&large]);
        let kinds = agree(&repo, doubt, |repo| repo.object_types(&ids)).unwrap();
        assert_eq!(kinds[&large], blob, "{state}");
        // One large object sends the batch it is in.
        let ids = owned(&[&most, &large, &commit]);
        let kinds = agree(&repo, doubt, |repo| repo.object_types(&ids)).unwrap();
        assert_eq!(kinds[&commit].as_deref(), Some("commit"), "{state}");
        let ids = owned(&[&most, &commit]);
        let kinds = agree(&repo, Expect::Library, |repo| repo.object_types(&ids)).unwrap();
        assert_eq!(kinds[&most], blob, "{state}");
        let found = agree(&repo, doubt, |repo| repo.has_commit(&large));
        found.unwrap_err();
        // The content is asked for, so the library reads it whole.
        let content = agree(&repo, Expect::Library, |repo| repo.read_blobs(&ids[..1]));
        assert_eq!(content.unwrap()[&most].len(), WHOLE, "{state}");
    }
}
