//! The setups the program does not read in-process: each query that would
//! need one fails with an error that names the setup, and `git` is not run
//! in its place.

use super::*;
use crate::git::{Changed, Expected, Start};

/// The error of a query the program refuses for its setup.
fn refusal<T: Debug>(result: Result<T>) -> String {
    let error = result.expect_err("the setup is refused").to_string();
    assert!(error.contains(UNSUPPORTED), "{error}");
    error
}

fn every_query_is_refused(repo: &GitRepo, names: &str) {
    let all = [
        refusal(repo.optional_oid("refs/heads/main")),
        refusal(repo.current_branch()),
        refusal(repo.object_format()),
        refusal(repo.list_tree("refs/heads/main", &[], false, false)),
        refusal(repo.write_blob(b"content\n")),
        refusal(repo.config_read(ConfigForm::Text, "user.name")),
    ];
    for error in all {
        assert!(error.contains(names), "{error}");
    }
}

#[test]
fn refs_in_a_reftable_are_refused() {
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    // A Git without the reftable backend cannot make one.
    let Some(repo) = lab.reftable() else {
        return;
    };
    assert_eq!(git(&repo, ["rev-parse", "refs/heads/main"]).len(), 40);
    every_query_is_refused(&repo, "refs stored in a reftable");
}

#[test]
fn an_unknown_extension_and_a_later_format_are_refused() {
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let unknown = lab.unknown_extension();
    every_query_is_refused(&unknown, "the repository extension `workspacemgrunknown`");
    // A format the library itself does not open.
    let later = lab.copy("later");
    git(&later, ["config", "core.repositoryformatversion", "2"]);
    let error = later.optional_oid("refs/heads/main").unwrap_err();
    let error = error.to_string();
    assert!(error.contains("cannot open the Git repository"), "{error}");
    later.write_blob(b"content\n").unwrap_err();
}

/// A grafts file changes the history and nothing else: what walks the
/// history is refused, what reads objects and refs is answered.
#[test]
fn a_grafts_file_is_refused_where_history_is_walked() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.grafted("grafted");
        let (first, merge) = (lab.id("first"), lab.id("merge"));
        let walks = [
            refusal(repo.is_ancestor(first, merge)),
            refusal(repo.merge_bases(first, merge)),
            refusal(repo.range(&[merge], &[first])),
            refusal(repo.history_commits(merge, first, Changed::All)),
            refusal(repo.new_objects(&[Start::Commit(merge)], &[Start::Commit(first)])),
        ];
        for error in walks {
            assert!(error.contains("a grafts file"), "{error}");
        }
        agree(&repo, Expect::Same, |repo| {
            repo.optional_oid("refs/heads/main")
        })
        .unwrap();
        agree(&repo, Expect::Same, |repo| {
            repo.list_tree(merge, &[], false, false)
        })
        .unwrap();
        agree(&repo, Expect::Same, |repo| {
            repo.tree_changes(first, merge, Changed::All)
        })
        .unwrap();
    }
}

/// In a partial clone `git` would fetch an object that is not stored; the
/// program contacts no remote and says what is missing.
#[test]
fn an_object_a_partial_clone_lacks_is_refused() {
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let repo = lab.copy("partial");
    git(&repo, ["config", "remote.origin.url", "/nowhere"]);
    git(&repo, ["config", "remote.origin.promisor", "true"]);
    let blob = lab.id("blob");
    let file = repo
        .root
        .join(".git/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    fs::remove_file(file).unwrap();
    let error = refusal(repo.read_blobs(&[blob.to_owned()]));
    assert!(error.contains("is a partial clone"), "{error}");
    assert!(error.contains(blob), "{error}");
    // What is stored is read as in any repository.
    agree(&repo, Expect::Same, |repo| {
        repo.list_tree(lab.id("merge"), &[], false, false)
    })
    .unwrap();
    // Without the promisor remote the same object is just missing.
    git(&repo, ["config", "--unset", "remote.origin.promisor"]);
    let error = repo.read_blobs(&[blob.to_owned()]).unwrap_err().to_string();
    assert!(!error.contains(UNSUPPORTED), "{error}");
}

/// `git` runs the reference-transaction hook for each update of a ref, and
/// the hook may refuse it; the program runs no hooks and leaves the ref as
/// it is.
#[cfg(unix)]
#[test]
fn a_reference_transaction_hook_refuses_the_update_of_a_ref() {
    use std::os::unix::fs::PermissionsExt;
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let (first, merge) = (lab.id("first"), lab.id("merge"));
    let update = |repo: &GitRepo| {
        let error = refusal(repo.update_ref("refs/heads/main", first, Expected::Any, None));
        assert!(error.contains("a reference-transaction hook"), "{error}");
        let main = repo.optional_oid("refs/heads/main").unwrap();
        assert_eq!(main.as_deref(), Some(merge));
    };

    let by_file = lab.copy("hook-file");
    let hooks = by_file.root.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("reference-transaction");
    fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    // A file that cannot run is no hook.
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o644)).unwrap();
    by_file
        .update_ref("refs/heads/other", first, Expected::Absent, None)
        .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    update(&by_file);

    let configured = lab.copy("hook-configured");
    git(&configured, ["config", "hook.audit.command", "true"]);
    git(
        &configured,
        ["config", "hook.audit.event", "reference-transaction"],
    );
    update(&configured);
}

/// `git` runs the post-index-change hook after each write of an index, a
/// private one as well; the program runs no hooks and writes no index.
#[cfg(unix)]
#[test]
fn a_post_index_change_hook_refuses_the_write_of_an_index() {
    use std::os::unix::fs::PermissionsExt;
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let write = |repo: &GitRepo| {
        let index = repo.root.join(".git/private-index");
        let error = refusal(repo.read_tree_into(&index, "HEAD"));
        assert!(error.contains("a post-index-change hook"), "{error}");
        assert!(!index.exists());
    };

    let by_file = lab.copy("index-hook-file");
    let hooks = by_file.root.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("post-index-change");
    fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    // A file that cannot run is no hook.
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o644)).unwrap();
    let index = by_file.root.join(".git/other-index");
    by_file.read_tree_into(&index, "HEAD").unwrap();
    assert!(index.is_file());
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    write(&by_file);

    let configured = lab.copy("index-hook-configured");
    git(&configured, ["config", "hook.audit.command", "true"]);
    git(
        &configured,
        ["config", "hook.audit.event", "post-index-change"],
    );
    write(&configured);
}

/// A split index keeps its shared part in a file of its own, which a write
/// of the whole index would not keep: such an index is read, and not
/// written. A private index beside it is written.
#[test]
fn a_split_index_refuses_its_write() {
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let repo = lab.copy("split-index-write");
    git(&repo, ["update-index", "--split-index"]);
    let index = repo.root.join(".git/index");
    let before = fs::read(&index).unwrap();
    let blob = repo.write_blob(b"new\n").unwrap();
    let main = Path::new(".git/index");
    for error in [
        refusal(repo.reset_index("HEAD")),
        refusal(repo.stage_entry(main, "100644", &blob, "new.txt")),
        refusal(repo.write_tree(main)),
    ] {
        assert!(error.contains("a split index"), "{error}");
    }
    assert_eq!(fs::read(&index).unwrap(), before);
    let all = [".".to_owned()];
    assert_eq!(
        repo.staged_entries(None, &all).unwrap().len(),
        git(&repo, ["ls-files", "--stage"]).lines().count()
    );
    let private = Path::new(".git/private-index");
    repo.read_tree_into(private, "HEAD").unwrap();
    repo.stage_entry(private, "100644", &blob, "new.txt")
        .unwrap();
    let written = repo.write_tree(private).unwrap();
    let entries = git(&repo, ["ls-tree", "-r", "--name-only", &written]);
    assert!(entries.lines().any(|line| line == "new.txt"), "{entries}");
}

/// A path of the work tree whose whole path is longer than the system
/// takes, while its path from the root of the work tree is not: `git`
/// reads it from the root, the program refuses it rather than take it for
/// absent.
#[test]
fn a_path_longer_than_the_system_takes_is_refused() {
    use crate::git::library::{IgnoredFiles, StatusRequest, UntrackedFiles};
    if !alone!() {
        return;
    }
    let limit = if cfg!(target_os = "macos") {
        1024
    } else {
        4096
    };
    let directory = tempfile::tempdir().unwrap();
    let mut root = directory.path().canonicalize().unwrap();
    while root.as_os_str().len() < limit - 300 {
        let room = limit - 300 - root.as_os_str().len();
        root.push("r".repeat(room.clamp(1, 200)));
    }
    fs::create_dir_all(&root).unwrap();
    let repo = GitRepo::init_with_ref_files(&root);
    let blob = repo.write_blob(b"content\n").unwrap();
    let long = format!("{}/{}/file.txt", "a".repeat(150), "b".repeat(150));
    git(
        &repo,
        [
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},{long}"),
        ],
    );
    git(&repo, ["checkout-index", "--all"]);
    assert_eq!(git(&repo, ["status", "--porcelain"]), format!("A  {long}"));
    assert!(fs::symlink_metadata(root.join(&long)).is_err());
    let request = StatusRequest {
        untracked: Some(UntrackedFiles::All),
        ignored: IgnoredFiles::No,
        renames: false,
        nul: false,
    };
    for error in [
        refusal(repo.status(None, request, &[])),
        refusal(repo.add_all(Path::new(".git/index"), std::slice::from_ref(&long))),
    ] {
        assert!(
            error.contains("longer from the root of the file system"),
            "{error}"
        );
    }
    // Untracked below a directory of that length.
    git(&repo, ["rm", "-q", "--cached", &long]);
    let error = refusal(repo.visible_paths(&[]));
    assert!(
        error.contains("longer from the root of the file system"),
        "{error}"
    );

    // Where a leading directory short enough to look at is missing, or is
    // a file, the path is as absent as `git` finds it.
    git(
        &repo,
        [
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},{long}"),
        ],
    );
    let leading = root.join("a".repeat(150));
    fs::remove_dir_all(&leading).unwrap();
    let status = agree(&repo, Expect::Same, |side| side.status(None, request, &[])).unwrap();
    assert_eq!(String::from_utf8(status).unwrap(), format!("AD {long}\n"));
    fs::write(&leading, "a file\n").unwrap();
    let status = agree(&repo, Expect::Same, |side| side.status(None, request, &[])).unwrap();
    let status = String::from_utf8(status).unwrap();
    assert!(status.starts_with(&format!("AD {long}\n")), "{status}");
}

/// A ref file that is a symbolic link to a name below `refs/`, as
/// `core.preferSymlinkRefs` writes one: `git` reads it as a symbolic ref,
/// the library would follow the link.
#[test]
fn a_ref_that_is_a_link_to_a_ref_name_is_refused() {
    use std::os::unix::fs::symlink;
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let repo = lab.copy("linked-refs");
    let git_dir = repo.root.join(".git");
    symlink("refs/heads/main", git_dir.join("refs/heads/alias")).unwrap();
    assert_eq!(
        git(&repo, ["symbolic-ref", "refs/heads/alias"]),
        "refs/heads/main"
    );
    for error in [
        refusal(repo.optional_oid("refs/heads/alias")),
        refusal(repo.symbolic_target("refs/heads/alias")),
    ] {
        assert!(
            error.contains("is a symbolic link to refs/heads/main"),
            "{error}"
        );
    }
    // Every other ref is read as usual.
    assert_eq!(
        repo.optional_oid("refs/heads/main").unwrap().as_deref(),
        Some(lab.id("merge"))
    );

    fs::remove_file(git_dir.join("HEAD")).unwrap();
    symlink("refs/heads/main", git_dir.join("HEAD")).unwrap();
    assert_eq!(git(&repo, ["symbolic-ref", "HEAD"]), "refs/heads/main");
    for error in [
        refusal(repo.current_branch()),
        refusal(repo.optional_oid("HEAD")),
    ] {
        assert!(
            error.contains("the Git ref HEAD is a symbolic link"),
            "{error}"
        );
    }
}

/// An excludes file that `git` finds from the system or reads by its
/// release, and a work tree elsewhere than the checkout, for ignore rules.
#[test]
fn ignore_settings_git_reads_otherwise_are_refused() {
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    for (value, says) in [
        ("~workspace-mgr-nobody/gl", "in the home of another user"),
        ("%(prefix)/workspace-mgr-nothing", "the configured path"),
        (":(optional)/workspace-mgr-nothing", "the configured path"),
    ] {
        let repo = lab.copy(&format!("excludes-{}", value.len()));
        git(&repo, ["config", "core.excludesFile", value]);
        let error = refusal(repo.ignore_rules(&[b"a"], "cannot ask"));
        assert!(error.contains(says), "{value}: {error}");
    }

    let repo = lab.copy("worktree-elsewhere");
    let elsewhere = repo.root.parent().unwrap().join("worktree-elsewhere-tree");
    fs::create_dir_all(&elsewhere).unwrap();
    git(&repo, ["config", "core.worktree", text(&elsewhere)]);
    let error = refusal(repo.ignore_rules(&[b"a"], "cannot ask"));
    assert!(error.contains("another work tree"), "{error}");
}

/// A remote that only a file from before the configuration defines.
#[test]
fn a_remote_of_a_legacy_file_is_refused() {
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let repo = lab.copy("legacy-remote");
    let remotes = repo.root.join(".git/remotes");
    fs::create_dir_all(&remotes).unwrap();
    fs::write(remotes.join("old"), "URL: https://e.invalid/old\n").unwrap();
    let error = refusal(repo.remote_urls("old", false, false));
    assert!(error.contains("legacy file"), "{error}");
    // A remote of the configuration is read beside it.
    git(&repo, ["config", "remote.new.url", "https://e.invalid/new"]);
    let new = repo.remote_urls("new", false, false).unwrap();
    assert_eq!(new.stdout, "https://e.invalid/new\n");
}

/// A tree nested deeper than any checkout holds is refused, not walked.
#[test]
fn a_tree_nested_too_deeply_is_refused() {
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let mut tree = lab.id("legacy-tree").to_owned();
    for depth in 0..200 {
        let entry = format!("040000 tree {tree}\td\n");
        tree = git_fed(&lab.repo, &["mktree"], entry.as_bytes());
        // As deep as the library goes, the two agree.
        if depth == 120 {
            let listed = agree(&lab.repo, Expect::Same, |repo| {
                repo.list_tree(&tree, &[], false, false)
            });
            assert_eq!(listed.unwrap().len(), 1);
            agree(&lab.repo, Expect::Same, |repo| {
                repo.tree_changes(lab.id("empty-tree"), &tree, Changed::All)
            })
            .unwrap();
        }
    }
    let error = refusal(lab.repo.list_tree(&tree, &[], false, false));
    assert!(error.contains("a tree nested deeper than"), "{error}");
    let error = refusal(
        lab.repo
            .tree_changes(lab.id("empty-tree"), &tree, Changed::All),
    );
    assert!(error.contains("a tree nested deeper than"), "{error}");
}

/// A selection of changed paths is a list of plain suffixes or one plain
/// name; anything `git` would read as a pattern of its own is refused.
#[test]
fn a_selection_that_is_a_pattern_is_refused() {
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let (first, merge) = (lab.id("first"), lab.id("merge"));
    for keep in [
        Changed::Ending(&["*.dvc"]),
        Changed::Ending(&[".txt", "a?b"]),
        Changed::Ending(&[":(top).txt"]),
        Changed::Named("a/b"),
        Changed::Named("[ab]"),
    ] {
        let error = lab.repo.tree_changes(first, merge, keep).unwrap_err();
        let error = error.to_string();
        assert!(
            error.contains("unsupported selection of changed paths"),
            "{error}"
        );
        lab.repo.history_commits(merge, first, keep).unwrap_err();
    }
    agree(&lab.repo, Expect::Same, |repo| {
        repo.tree_changes(first, merge, Changed::Ending(&[".txt"]))
    })
    .unwrap();
}

/// `git diff --name-only <old> <new> -- <paths>` prints something exactly
/// when the trees differ below one of the paths.
#[test]
fn changes_within_paths_are_found_as_git_diff_finds_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let ids = ["first", "second", "third", "side", "merge", "unrelated"];
        let selections: [&[&str]; 8] = [
            &["d"],
            &["top.txt"],
            &["legacy"],
            &["legacy/legacy.txt"],
            &["d/nested", "bin"],
            &["absent"],
            &["module"],
            &["d/file.txt", "link"],
        ];
        let mut changed = 0;
        for old in ids {
            for new in ids {
                for paths in selections {
                    let found = agree(&lab.repo, Expect::Same, |repo| {
                        repo.changes_within(lab.id(old), lab.id(new), paths)
                    });
                    changed += usize::from(found.unwrap());
                }
            }
        }
        assert!(changed > 20, "{changed}");
        let gone = "1234567890".repeat(7)[..lab.id("first").len()].to_owned();
        agree(&lab.repo, Expect::Same, |repo| {
            repo.changes_within(&gone, lab.id("merge"), &["d"])
        })
        .unwrap_err();
    }
}

/// `git check-ignore --no-index <path>` for one path: ignored when a rule
/// decides it that is no negation, whatever the index holds.
#[cfg(unix)]
#[test]
fn one_path_is_ignored_as_check_ignore_without_the_index_says() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let directory = tempfile::tempdir().unwrap();
        let repo = init(&directory.path().canonicalize().unwrap().join("r"), format);
        fs::write(
            repo.root.join(".gitignore"),
            "*.log\n!keep.log\n/build/\ndeep/**/cache\n",
        )
        .unwrap();
        fs::create_dir_all(repo.root.join("build")).unwrap();
        fs::create_dir_all(repo.root.join("deep/a/b/cache")).unwrap();
        fs::write(repo.root.join("tracked.log"), "tracked\n").unwrap();
        git(&repo, ["add", "-f", "tracked.log"]);
        let mut ignored = 0;
        for path in [
            "a.log",
            "keep.log",
            "tracked.log",
            "plain.txt",
            "build",
            "build/inner/file",
            "deep/a/b/cache",
            "deep/a/b/cache/file",
            "deep/cache",
            "sub/dir/b.log",
            "sub/keep.log",
            "absent/deeper/still",
        ] {
            let found = agree(&repo, Expect::Same, |repo| repo.ignores_unindexed(path));
            ignored += usize::from(found.unwrap());
        }
        assert!(ignored >= 6, "{ignored}");
    }
}
