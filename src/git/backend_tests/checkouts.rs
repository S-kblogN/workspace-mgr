//! `git checkout-index --force --stdin -z` by the program and by `git`,
//! each on a copy of the same repository: what the work tree then holds,
//! which files were kept and which written, and whether the command
//! failed, setup by setup.

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, SystemTime};

use super::*;

const PRIVATE: &str = ".git/private-index";

fn file(repo: &GitRepo, path: &str, content: &[u8]) {
    let place = repo.root.join(path);
    fs::create_dir_all(place.parent().unwrap()).unwrap();
    fs::write(place, content).unwrap();
}

/// Gives the file at `path` the time of modification `when`.
fn timed(path: &Path, when: SystemTime) {
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(when).unwrap();
}

/// A repository at `directory` with `settings`, a commit of `files` and an
/// index that knows them, written a while after them so that none is
/// racy, unless `settings` says otherwise.
fn based(directory: &Path, format: &str, settings: &str, files: &[(&str, &[u8])]) -> GitRepo {
    let repo = init(directory, format);
    append(&repo, settings);
    git(&repo, ["config", "core.checkStat", "minimal"]);
    let past = SystemTime::now() - Duration::from_secs(100);
    for (path, content) in files {
        file(&repo, path, content);
        timed(&repo.root.join(path), past);
    }
    git(&repo, ["add", "-A"]);
    git(&repo, ["commit", "-q", "--allow-empty", "-m", "base"]);
    repo
}

/// What both sides leave in the work tree, and whether they failed.
fn checked_out(
    repo: &GitRepo,
    index: Option<&str>,
    paths: &[&str],
    prefix: Option<&str>,
    ignore_skip_worktree: bool,
) -> (Vec<String>, bool) {
    let paths: Vec<Vec<u8>> = paths.iter().map(|path| path.as_bytes().to_vec()).collect();
    agree(repo, Expect::Same, |side| {
        side.checkout_index(
            index.map(Path::new),
            &paths,
            prefix.map(Path::new),
            ignore_skip_worktree,
        )
    })
    .unwrap()
}

fn line<'a>(lines: &'a [String], start: &str) -> &'a str {
    lines
        .iter()
        .find(|line| line.starts_with(start))
        .unwrap_or_else(|| panic!("no {start:?} in {lines:?}"))
}

#[test]
fn paths_are_checked_out_as_git_checks_them_out() {
    if !alone!() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();

        // Kept, changed, removed and blocked files, a leading directory
        // that is a file or a link, a mode, paths the index lacks.
        let repo = based(
            &root.join("plain"),
            format,
            "",
            &[
                ("same.txt", b"same\n"),
                ("changed.txt", b"before\n"),
                ("gone.txt", b"gone\n"),
                ("run.sh", b"#!/bin/sh\n"),
                ("blocked/file", b"blocked\n"),
                ("lead/inner.txt", b"inner\n"),
                ("linked/inner.txt", b"linked\n"),
                ("deep/er/x", b"x\n"),
            ],
        );
        let run = repo.root.join("run.sh");
        fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
        git(&repo, ["add", "run.sh"]);
        fs::set_permissions(&run, fs::Permissions::from_mode(0o644)).unwrap();
        file(&repo, "changed.txt", b"after, longer\n");
        fs::remove_file(repo.root.join("gone.txt")).unwrap();
        fs::remove_file(repo.root.join("blocked/file")).unwrap();
        file(&repo, "blocked/file/below", b"in the way\n");
        fs::remove_dir_all(repo.root.join("lead")).unwrap();
        file(&repo, "lead", b"a file where a directory was\n");
        fs::remove_dir_all(repo.root.join("linked")).unwrap();
        file(&repo, "elsewhere/inner.txt", b"elsewhere\n");
        std::os::unix::fs::symlink("elsewhere", repo.root.join("linked")).unwrap();
        fs::remove_dir_all(repo.root.join("deep")).unwrap();
        let all = [
            "same.txt",
            "changed.txt",
            "gone.txt",
            "run.sh",
            "blocked/file",
            "lead/inner.txt",
            "linked/inner.txt",
            "deep/er/x",
        ];
        let (lines, failed) = checked_out(&repo, None, &all, None, false);
        assert!(!failed, "{lines:?}");
        assert!(line(&lines, "f same.txt").contains(" kept "), "{lines:?}");
        assert!(
            line(&lines, "f changed.txt").contains(" written before"),
            "{lines:?}"
        );
        assert!(
            line(&lines, "f run.sh").starts_with("f run.sh x written"),
            "{lines:?}"
        );
        assert!(
            line(&lines, "f elsewhere/inner.txt").contains("elsewhere"),
            "{lines:?}"
        );
        let (lines, failed) = checked_out(
            &repo,
            None,
            &["nothing", "same.txt", "deep/er"],
            None,
            false,
        );
        assert!(
            failed && line(&lines, "f same.txt").contains(" kept "),
            "{lines:?}"
        );

        // Below a prefix, which may not exist yet, and over what stands
        // there.
        file(&repo, "out/base/same.txt/x", b"in the way\n");
        let (lines, failed) = checked_out(&repo, None, &all, Some("out/base"), false);
        assert!(
            !failed && line(&lines, "f out/base/same.txt").contains("same"),
            "{lines:?}"
        );
        let (_, failed) = checked_out(&repo, None, &["same.txt"], Some("new/prefix"), false);
        assert!(!failed);

        // Unresolved paths, entries marked to skip the work tree or added
        // with intent, a submodule, the private index.
        let blob = git_fed(&repo, &["hash-object", "-w", "--stdin"], b"side\n");
        let commit = git(&repo, ["rev-parse", "HEAD"]);
        let mut input = String::new();
        for stage in [1, 2, 3] {
            input += &format!("100644 {blob} {stage}\tunmerged\n");
        }
        input += &format!("160000 {commit} 0\tmodule\n");
        input += &format!("160000 {commit} 0\tmodule-dir\n");
        git_fed(&repo, &["update-index", "--index-info"], input.as_bytes());
        fs::create_dir(repo.root.join("module-dir")).unwrap();
        file(&repo, "module-dir/kept", b"kept\n");
        git(&repo, ["update-index", "--skip-worktree", "same.txt"]);
        file(&repo, "intent.txt", b"intent\n");
        git(&repo, ["add", "-N", "intent.txt"]);
        let named = ["unmerged", "module", "module-dir", "same.txt", "intent.txt"];
        let (lines, failed) = checked_out(&repo, None, &named, None, false);
        assert!(
            failed && line(&lines, "d module").starts_with("d module"),
            "{lines:?}"
        );
        let (lines, failed) = checked_out(&repo, None, &named[3..], None, true);
        assert!(
            !failed && line(&lines, "f intent.txt").ends_with("written "),
            "{lines:?}"
        );
        git(
            &repo,
            ["read-tree", &format!("--index-output={PRIVATE}"), "HEAD"],
        );
        let (lines, failed) = checked_out(&repo, Some(PRIVATE), &all, Some("base"), false);
        assert!(
            !failed && line(&lines, "f base/gone.txt").contains("gone"),
            "{lines:?}"
        );

        // A file changed within the second the index was written, with
        // the size and time the index has: only its content tells.
        let repo = based(&root.join("racy"), format, "", &[("r.txt", b"aaaa\n")]);
        let now = SystemTime::now();
        file(&repo, "r.txt", b"bbbb\n");
        timed(&repo.root.join("r.txt"), now);
        git(&repo, ["add", "r.txt"]);
        file(&repo, "r.txt", b"cccc\n");
        timed(&repo.root.join("r.txt"), now);
        timed(&repo.root.join(".git/index"), now);
        let (lines, _) = checked_out(&repo, None, &["r.txt"], None, false);
        assert!(line(&lines, "f r.txt").contains(" written "), "{lines:?}");
    }
}

#[test]
fn content_is_converted_as_git_converts_it() {
    if !alone!() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let idents: &[u8] = b"$Id$ $$Id$ $Id:abc def$ $Id: a b $ $Id: x $ $Id:x\nnext$ $Id\0$\n";
        let crlf: &[u8] = b"one\ntwo\r\nlone\rend\n";
        let repo = based(
            &root.join("filters"),
            format,
            "[filter \"up\"]\n\tsmudge = tr a-z A-Z\n\
             [filter \"fails\"]\n\tsmudge = false\n",
            &[
                (
                    ".gitattributes",
                    b"*.crlf text eol=crlf\n*.auto text=auto eol=crlf\n*.id ident\n\
                      *.idauto ident text=auto\n*.up filter=up\n*.fails filter=fails\n\
                      *.bare filter=bare\n*.bareauto filter=bare text=auto\n",
                ),
                ("a.crlf", crlf),
                ("a.auto", crlf),
                ("b.auto", b"one\ntwo\n"),
                ("c.auto", b"binary\0one\n"),
                ("a.id", idents),
                ("a.idauto", idents),
                ("a.up", b"lower\n"),
                ("a.fails", b"kept as it is\n"),
                ("a.bare", b"streamed\n"),
                ("link", b"target"),
            ],
        );
        // A required driver without commands, which `git add` could not
        // have run.
        append(&repo, "[filter \"bare\"]\n\trequired = true\n");
        let names = [
            "a.crlf", "a.auto", "b.auto", "c.auto", "a.id", "a.idauto", "a.up", "a.fails", "a.bare",
        ];
        for name in names {
            fs::remove_file(repo.root.join(name)).unwrap();
        }
        let (lines, failed) = checked_out(&repo, None, &names, None, false);
        assert!(!failed, "{lines:?}");
        assert!(line(&lines, "f a.up").ends_with("LOWER\\n"), "{lines:?}");
        assert!(
            line(&lines, "f a.fails").ends_with("kept as it is\\n"),
            "{lines:?}"
        );
        assert!(
            line(&lines, "f b.auto").ends_with("one\\r\\ntwo\\r\\n"),
            "{lines:?}"
        );
        // A required driver without commands fails where `git` converts
        // in memory.
        let (_, failed) = checked_out(&repo, None, &["a.crlf", "a.bareauto"], None, false);
        assert!(failed);

        // A link where links are files.
        let repo = based(&root.join("links"), format, "", &[]);
        std::os::unix::fs::symlink("some/target", repo.root.join("link")).unwrap();
        git(&repo, ["add", "link"]);
        git(&repo, ["config", "core.symlinks", "false"]);
        fs::remove_file(repo.root.join("link")).unwrap();
        let (lines, _) = checked_out(&repo, None, &["link"], None, false);
        assert!(line(&lines, "f link").ends_with("some/target"), "{lines:?}");
        git(&repo, ["config", "core.symlinks", "true"]);
        let (lines, _) = checked_out(&repo, None, &["link"], None, false);
        assert!(line(&lines, "l link").ends_with("some/target"), "{lines:?}");
    }
}

/// The attribute files are read as `git` reads them while it writes them:
/// the root's once, when the first file is converted, and a directory's
/// again only when a path outside it came between; a file the command
/// replaces is read once the old one is gone.
#[test]
fn attribute_files_count_from_when_they_are_read() {
    if !alone!() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let repo = based(
            &root.join("timing"),
            format,
            "",
            &[
                (".gitattributes", b"*.txt text eol=crlf\n"),
                ("a.txt", b"a\nb\n"),
                ("sub/.gitattributes", b"*.txt text eol=crlf\n"),
                ("sub/x.txt", b"x\ny\n"),
                ("sub/y.txt", b"y\nz\n"),
                ("other/z.txt", b"z\n"),
            ],
        );
        file(&repo, ".gitattributes", b"*.txt -text\n");
        file(&repo, "sub/.gitattributes", b"*.txt -text\n");
        for name in [
            "a.txt",
            "sub/x.txt",
            "sub/y.txt",
            "sub/w.txt",
            "other/z.txt",
        ] {
            let _ = fs::remove_file(repo.root.join(name));
        }
        file(&repo, "sub/w.txt", b"w\nv\n");
        git(&repo, ["add", "sub/w.txt"]);
        fs::remove_file(repo.root.join("sub/w.txt")).unwrap();
        let order = [
            "a.txt",
            ".gitattributes",
            "sub/x.txt",
            "sub/.gitattributes",
            "sub/y.txt",
            "other/z.txt",
            "sub/w.txt",
        ];
        let (lines, _) = checked_out(&repo, None, &order, None, false);
        assert!(line(&lines, "f a.txt").ends_with("a\\nb\\n"), "{lines:?}");
        assert!(
            line(&lines, "f sub/x.txt").ends_with("x\\ny\\n"),
            "{lines:?}"
        );
        assert!(
            line(&lines, "f sub/y.txt").ends_with("y\\nz\\n"),
            "{lines:?}"
        );
        assert!(
            line(&lines, "f sub/w.txt").ends_with("w\\r\\nv\\r\\n"),
            "{lines:?}"
        );
        // An attribute file the command replaces is read only after the
        // old one is gone: from the index.
        let (lines, _) = checked_out(&repo, None, &[".gitattributes", "a.txt"], None, false);
        assert!(
            line(&lines, "f a.txt").ends_with("a\\r\\nb\\r\\n"),
            "{lines:?}"
        );
        // Without the work tree's file the index's counts.
        fs::remove_file(repo.root.join(".gitattributes")).unwrap();
        let (lines, _) = checked_out(&repo, None, &["a.txt"], None, false);
        assert!(
            line(&lines, "f a.txt").ends_with("a\\r\\nb\\r\\n"),
            "{lines:?}"
        );
    }
}

/// An entry whose object is no blob is not written: `git` reports that it
/// cannot read the blob and goes on with the others.
#[test]
fn an_entry_of_no_blob_is_not_written() {
    if !alone!() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let repo = based(&root, format, "", &[("d/a.txt", b"a\n"), ("b.txt", b"b\n")]);
        let tree = git(&repo, ["rev-parse", "HEAD:d"]);
        let info = format!("100644 {tree}\tnot-a-blob.txt\n");
        crate::process::run_bytes(
            "git",
            ["update-index", "--index-info"],
            &repo.root,
            &BTreeMap::new(),
            Some(info.as_bytes()),
            true,
        )
        .unwrap();
        fs::remove_file(repo.root.join("b.txt")).unwrap();
        let paths = [b"not-a-blob.txt".to_vec(), b"b.txt".to_vec()];
        let (tree, failed) = agree(&repo, Expect::Same, |side| {
            side.checkout_index(None, &paths, None, false)
        })
        .unwrap();
        assert!(failed);
        assert!(tree.iter().any(|line| line.contains("b.txt")), "{tree:?}");
        assert!(
            !tree.iter().any(|line| line.contains("not-a-blob")),
            "{tree:?}"
        );
    }
}

/// A `.gitattributes` of the work tree that cannot be read, or that is a
/// symbolic link, is warned of, and the index's is read in its place.
#[test]
fn an_attributes_file_that_cannot_be_read_is_read_from_the_index() {
    if !alone!() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let repo = based(
        &root,
        "sha1",
        "",
        &[(".gitattributes", b"*.txt foo\n"), ("a.txt", b"a\n")],
    );
    let attributes = repo.root.join(".gitattributes");
    let index = Path::new(".git/index");
    let paths = [b"a.txt".to_vec()];
    let read = |repo: &GitRepo| {
        agree(repo, Expect::Same, |side| {
            side.attributes(index, &paths, &["foo", "bar"])
        })
        .unwrap()
    };
    fs::write(&attributes, "*.txt bar\n").unwrap();
    fs::set_permissions(&attributes, fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = read(&repo);
    fs::set_permissions(&attributes, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(unreadable[0][0], b"set", "{unreadable:?}");
    assert_eq!(unreadable[0][1], b"unspecified", "{unreadable:?}");
    fs::remove_file(&attributes).unwrap();
    fs::write(repo.root.join("elsewhere"), "*.txt bar\n").unwrap();
    std::os::unix::fs::symlink("elsewhere", &attributes).unwrap();
    let linked = read(&repo);
    assert_eq!(linked, unreadable);
}

/// Bytes that do not compress, the same for the same seed.
fn noise(seed: u64, length: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

/// Blobs larger than `core.bigFileThreshold` that go to the work tree as
/// they are stored are written as they are read, from their loose files or
/// from pack entries that are no deltas; a delta, a blob that a conversion
/// changes and a small blob are read whole. The work tree is the one `git`
/// writes either way.
#[test]
fn big_blobs_are_checked_out_as_git_checks_them_out() {
    use std::sync::atomic::Ordering;
    if !alone!() {
        return;
    }
    let streamed = || super::super::library::STREAMED.load(Ordering::SeqCst);
    for format in ["sha1", "sha256"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let big = noise(1, 40_000);
        let mut alike = big.clone();
        alike[20_000] ^= 1;
        let text = b"a line of text\n".repeat(1_000);
        let script = noise(2, 20_000);
        let repo = based(
            &root,
            format,
            "",
            &[
                (".gitattributes", b"*.crlf text eol=crlf\n"),
                ("big.bin", &big),
                ("d/alike.bin", &alike),
                ("text.crlf", &text),
                ("run.sh", &script),
                ("small.txt", b"small\n"),
            ],
        );
        git(&repo, ["update-index", "--chmod=+x", "run.sh"]);
        git(&repo, ["commit", "-q", "-m", "executable"]);
        git(&repo, ["config", "core.bigFileThreshold", "1k"]);
        let paths = ["big.bin", "d/alike.bin", "text.crlf", "run.sh", "small.txt"];
        // Each side checks out in a copy of the repository, without them.
        for path in paths {
            fs::remove_file(repo.root.join(path)).unwrap();
        }
        let checked = |at: &str| {
            let before = streamed();
            let (tree, failed) = checked_out(&repo, None, &paths, None, false);
            assert!(!failed, "{format} {at}");
            let script = line(&tree, "f run.sh ");
            assert!(script.starts_with("f run.sh x "), "{format} {at}");
            streamed() - before
        };

        // Loose, as `git add` stored them: the three big ones that nothing
        // converts stream.
        assert_eq!(checked("loose"), 3, "{format}");

        // Packed, where one of the two alike is a delta of the other.
        let args = [
            "-c",
            "core.bigFileThreshold=512m",
            "repack",
            "-a",
            "-d",
            "-q",
            "--window=10",
            "--depth=10",
        ];
        git(&repo, args);
        git(&repo, ["prune-packed"]);
        assert_eq!(checked("packed"), 2, "{format}");

        // Where the program does not look for the copies, as beside an
        // incremental multi-pack index, each blob is read whole.
        let chain = repo.root.join(".git/objects/pack/multi-pack-index.d");
        fs::create_dir(&chain).unwrap();
        assert_eq!(checked("unlocated"), 0, "{format}");
    }
}
