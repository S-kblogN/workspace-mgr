//! `git add -A` of the paths of scopes into a private index, by the
//! program and by `git`: what each leaves in the index and whether it
//! fails, setup by setup.

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, SystemTime};

use super::index_writes::Decoded;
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

/// A repository at `directory` with a commit of `files` and a private index
/// read from it.
fn based(directory: &Path, format: &str, files: &[(&str, &[u8])]) -> GitRepo {
    let repo = init(directory, format);
    for (path, content) in files {
        file(&repo, path, content);
    }
    git(&repo, ["add", "-A"]);
    git(&repo, ["commit", "-q", "--allow-empty", "-m", "base"]);
    private(&repo, &["read-tree", "HEAD"], None);
    repo
}

/// Runs `git` on the private index.
fn private(repo: &GitRepo, args: &[&str], input: Option<&[u8]>) {
    let mut environment = BTreeMap::new();
    let index = repo.root.join(PRIVATE).display().to_string();
    environment.insert("GIT_INDEX_FILE".to_owned(), index);
    crate::process::run_bytes("git", args, &repo.root, &environment, input, true).unwrap();
}

/// What both sides leave in the private index, and whether they failed.
fn added(repo: &GitRepo, pathspecs: &[&str]) -> (Vec<String>, bool) {
    let pathspecs: Vec<String> = pathspecs
        .iter()
        .map(|pathspec| pathspec.to_string())
        .collect();
    let (index, failed): (Option<Decoded>, bool) = agree(repo, Expect::Same, |side| {
        side.add_all(Path::new(PRIVATE), &pathspecs)
    })
    .unwrap();
    (index.map(|index| index.entries).unwrap_or_default(), failed)
}

fn holds(entries: &[String], path: &str) -> bool {
    let quoted = format!("{path:?}");
    entries.iter().any(|entry| entry.ends_with(&quoted))
}

#[test]
fn scopes_are_added_as_git_adds_them() {
    if !alone!() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();

        // Changed, deleted, new and unchanged files, paths left out, the
        // program's own state.
        let repo = based(
            &root.join("plain"),
            format,
            &[
                ("t/a.txt", b"a\n"),
                ("t/gone.txt", b"g\n"),
                ("t/same.txt", b"s\n"),
                ("u/out.txt", b"o\n"),
            ],
        );
        file(&repo, "t/a.txt", b"changed\n");
        fs::remove_file(repo.root.join("t/gone.txt")).unwrap();
        file(&repo, "t/new.txt", b"new\n");
        file(&repo, "t/kept.bin", b"kept\n");
        file(&repo, "t/.workspace-mgr/local/state", b"nested state\n");
        file(&repo, ".workspace-mgr/local/state", b"local\n");
        file(&repo, "u/out.txt", b"outside\n");
        let (entries, failed) = added(
            &repo,
            &[
                ":(literal)t",
                ":(literal).workspace-mgr",
                ":(exclude,literal)t/kept.bin",
                ":(top,exclude,glob).workspace-mgr/[l]ocal",
                ":(top,exclude,glob).workspace-mgr/[l]ocal/**",
            ],
        );
        assert!(!failed);
        assert!(
            holds(&entries, "t/new.txt") && !holds(&entries, "t/gone.txt"),
            "{entries:?}"
        );
        assert!(!holds(&entries, "t/kept.bin"), "{entries:?}");
        assert!(
            !holds(&entries, ".workspace-mgr/local/state"),
            "{entries:?}"
        );
        // Only what the pathspecs name is looked at.
        let (again, failed) = added(&repo, &[":(literal)t/same.txt"]);
        assert!(!failed);
        assert_eq!(again.len(), 4, "{again:?}");

        // A hidden path a pathspec names: the rest is added and written,
        // and the command fails.
        let repo = based(
            &root.join("hidden"),
            format,
            &[(".gitignore", b"*.tmp\nbuild/\n")],
        );
        file(&repo, "x.tmp", b"x\n");
        file(&repo, "y.txt", b"y\n");
        file(&repo, "build/out.txt", b"o\n");
        let (entries, failed) = added(&repo, &[":(literal)x.tmp", ":(literal)y.txt"]);
        assert!(failed && holds(&entries, "y.txt"), "{entries:?}");
        let (_, failed) = added(&repo, &[":(literal)build/out.txt"]);
        assert!(failed);
        let (entries, failed) = added(&repo, &[":(literal)build", ":(literal)y.txt"]);
        assert!(failed && holds(&entries, "y.txt"), "{entries:?}");

        // Beyond a link, in a submodule, naming nothing.
        let repo = based(&root.join("refused"), format, &[("d/a", b"a\n")]);
        std::os::unix::fs::symlink("d", repo.root.join("link")).unwrap();
        let head = git(&repo, ["rev-parse", "HEAD"]);
        let gitlink = format!("160000,{head},sub");
        private(
            &repo,
            &["update-index", "--add", "--cacheinfo", &gitlink],
            None,
        );
        for pathspecs in [
            &[":(literal)link/a"][..],
            &[":(literal)nothing"],
            &[":(glob)no*"],
            &["no*"],
            &[":(literal)sub/x"],
            &[":(literal)sub/"],
            &[":(literal)sub"],
            &[":(literal)d", ":(exclude)nothing"],
        ] {
            added(&repo, pathspecs);
        }
        // Read from a file, a pathspec is not composed: decomposed, it
        // names no path the walk composed, yet the file is there.
        file(&repo, "\u{e9}.txt", b"e\n");
        let (_, failed) = added(&repo, &["e\u{301}.txt"]);
        assert!(!failed || !cfg!(target_os = "macos"));
        added(&repo, &["\u{e9}.txt"]);
        // A repository of its own in a scope.
        let nested = init(&repo.root.join("d/inner"), format);
        file(&nested, "f", b"f\n");
        let pathspecs = vec![":(literal)d".to_owned()];
        agree(&repo, Expect::Unsupported, |side| {
            side.add_all(Path::new(PRIVATE), &pathspecs)
        })
        .unwrap_err();

        // An attribute file the work tree lost: a path the index lists
        // before it still reads it from the index, and so does every path
        // read with it; a directory read again afterwards does not.
        let crlf: &[u8] = b"one\r\ntwo\r\n";
        let repo = based(
            &root.join("attributes"),
            format,
            &[
                (".gitattributes", b"*.top text\n"),
                ("t/.gitattributes", b"*.txt text\n"),
                ("t/-a.txt", crlf),
                ("t/b.txt", crlf),
                ("u/x.txt", crlf),
                ("w/.gitattributes", b"*.txt text\n"),
                ("w/b.txt", crlf),
                ("-first.top", crlf),
                ("z.top", crlf),
            ],
        );
        for path in [".gitattributes", "t/.gitattributes", "w/.gitattributes"] {
            fs::remove_file(repo.root.join(path)).unwrap();
        }
        let changed: &[u8] = b"one\r\nthree\r\n";
        for path in [
            "t/-a.txt",
            "t/b.txt",
            "u/x.txt",
            "w/b.txt",
            "-first.top",
            "z.top",
        ] {
            file(&repo, path, changed);
        }
        file(&repo, "t/c.txt", crlf);
        file(&repo, "w/c.txt", crlf);
        let (_, failed) = added(
            &repo,
            &[
                ":(literal)t",
                ":(literal)u",
                ":(literal)w",
                "*.top",
                ":(literal).gitattributes",
            ],
        );
        assert!(!failed);

        // Directories the work tree spells otherwise than the index.
        let repo = based(
            &root.join("case"),
            format,
            &[("Data/x", b"x\n"), ("Data/Deep/y", b"y\n")],
        );
        git(&repo, ["config", "core.ignoreCase", "true"]);
        fs::rename(repo.root.join("Data"), repo.root.join("tmp")).unwrap();
        fs::rename(repo.root.join("tmp"), repo.root.join("data")).unwrap();
        file(&repo, "data/new", b"n\n");
        file(&repo, "data/deep/new", b"n\n");
        file(&repo, "data/other/new", b"n\n");
        added(&repo, &[":(literal)data"]);

        // An entry left out that changed in the second the index was
        // written, its size and time kept: smudged where the index is
        // written, and only there.
        let repo = based(
            &root.join("racy"),
            format,
            &[("in.txt", b"in\n"), ("out.txt", b"abc\n")],
        );
        git(&repo, ["config", "core.trustctime", "false"]);
        let earlier = SystemTime::now() - Duration::from_secs(100);
        timed(&repo.root.join("in.txt"), earlier);
        private(&repo, &["add", "-A"], None);
        let out = repo.root.join("out.txt");
        let when = fs::metadata(&out).unwrap().modified().unwrap();
        fs::write(&out, b"xyz\n").unwrap();
        timed(&out, when);
        timed(&repo.root.join(PRIVATE), when);
        let size = |entries: &[String]| {
            let out = entries
                .iter()
                .find(|entry| entry.ends_with("\"out.txt\""))
                .unwrap();
            out.split(' ')
                .next()
                .unwrap()
                .rsplit(',')
                .next()
                .unwrap()
                .to_owned()
        };
        let (entries, failed) = added(&repo, &[":(literal)in.txt"]);
        assert!(!failed);
        assert_eq!(size(&entries), "4");
        file(&repo, "in.txt", b"changed\n");
        let (entries, _) = added(&repo, &[":(literal)in.txt"]);
        assert_eq!(size(&entries), "0");

        // Unresolved paths, intent to add, a directory where a file was, a
        // file in the way of a new one.
        let repo = based(
            &root.join("mixed"),
            format,
            &[("m/kept.txt", b"k\n"), ("m/dir", b"file\n"), ("f", b"f\n")],
        );
        let blob = git_fed(&repo, &["hash-object", "-w", "--stdin"], b"side\n");
        let mut input = Vec::new();
        for (stage, path) in [
            (1, "m/u1"),
            (2, "m/u1"),
            (3, "m/u1"),
            (2, "m/u2"),
            (3, "m/u2"),
        ] {
            input.extend_from_slice(format!("100644 {blob} {stage}\tm/{}", &path[2..]).as_bytes());
            input.push(0);
        }
        private(&repo, &["update-index", "-z", "--index-info"], Some(&input));
        // An exclusion that names an unresolved path: Git 2.39 leaves the
        // path as it is, newer Git drops only its first stage and resolves
        // it with the others.
        let pathspecs = vec![
            ":(literal)m".to_owned(),
            ":(exclude,literal)m/u2".to_owned(),
        ];
        agree(&repo, Expect::Unsupported, |side| {
            side.add_all(Path::new(PRIVATE), &pathspecs)
        })
        .unwrap_err();
        file(&repo, "m/u1", b"resolved\n");
        file(&repo, "m/ita.txt", b"intent\n");
        private(&repo, &["add", "-N", "--", "m/ita.txt"], None);
        fs::remove_file(repo.root.join("m/dir")).unwrap();
        file(&repo, "m/dir/inner.txt", b"inner\n");
        fs::remove_file(repo.root.join("f")).unwrap();
        file(&repo, "f/g", b"g\n");
        let (entries, failed) = added(&repo, &[":(literal)m", ":(literal)f/g"]);
        assert!(
            !failed && holds(&entries, "f/g") && !holds(&entries, "f"),
            "{entries:?}"
        );

        // The settings of the comparison and of the conversion.
        let repo = based(
            &root.join("settings"),
            format,
            &[("s/plain", b"p\n"), ("s/mixed.txt", b"a\nb\n")],
        );
        git(&repo, ["config", "core.fileMode", "false"]);
        git(&repo, ["config", "core.ignoreStat", "true"]);
        let plain = repo.root.join("s/plain");
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o755)).unwrap();
        file(&repo, "s/run", b"#!/bin/sh\n");
        fs::set_permissions(repo.root.join("s/run"), fs::Permissions::from_mode(0o755)).unwrap();
        added(&repo, &[":(literal)s"]);
        git(&repo, ["config", "core.autocrlf", "true"]);
        git(&repo, ["config", "core.safecrlf", "true"]);
        file(&repo, "s/mixed.txt", b"a\r\nb\n");
        let (_, failed) = added(&repo, &[":(literal)s"]);
        assert!(failed);
        git(&repo, ["config", "core.safecrlf", "false"]);
        git(&repo, ["config", "add.ignoreErrors", "true"]);
        file(&repo, "s/locked", b"locked\n");
        fs::set_permissions(
            repo.root.join("s/locked"),
            fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        file(&repo, "s/open", b"open\n");
        let (entries, failed) = added(&repo, &[":(literal)s"]);
        assert!(failed && holds(&entries, "s/open"), "{entries:?}");
        fs::set_permissions(
            repo.root.join("s/locked"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        // Links where the index has them and the work tree a file.
        let repo = based(&root.join("links"), format, &[("l/target", b"t\n")]);
        std::os::unix::fs::symlink("target", repo.root.join("l/link")).unwrap();
        added(&repo, &[":(literal)l"]);
        private(&repo, &["add", "-A"], None);
        git(&repo, ["config", "core.symlinks", "false"]);
        fs::remove_file(repo.root.join("l/link")).unwrap();
        file(&repo, "l/link", b"elsewhere");
        let (entries, _) = added(&repo, &[":(literal)l"]);
        let link = entries
            .iter()
            .find(|entry| entry.ends_with("\"l/link\""))
            .unwrap();
        let mode = link.split(' ').next().unwrap().split(',').nth(6).unwrap();
        assert_eq!(mode, (0o120000).to_string(), "{link}");
    }
}

/// `git` before 2.56 cuts what the pathspecs that do not exclude share
/// from every path of the work tree and from every exclusion, so that an
/// exclusion that does not share it names other paths; the program matches
/// each path with each pathspec as it is written, as Git 2.56 does.
#[test]
fn exclusions_name_what_they_are_written_for() {
    if !alone!() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let repo = based(&root.join("cut"), "sha1", &[("README", b"r\n")]);
    file(&repo, "projects/e-mgr/local/f", b"f\n");
    file(&repo, "projects/x/g", b"g\n");
    let pathspecs: Vec<String> = [
        ":(literal)projects/e-mgr",
        ":(literal)projects/x",
        ":(top,exclude,glob).workspace-mgr/[l]ocal",
        ":(top,exclude,glob).workspace-mgr/[l]ocal/**",
    ]
    .map(str::to_owned)
    .to_vec();
    let (program, failed) = agree(&repo, Expect::Own, |side| {
        side.add_all(Path::new(PRIVATE), &pathspecs)
    })
    .unwrap();
    assert!(!failed);
    let program = program.unwrap().entries;
    assert!(holds(&program, "projects/e-mgr/local/f"), "{program:?}");
    assert!(holds(&program, "projects/x/g"), "{program:?}");
    // `git` before 2.56 drops the path its cut exclusion `e-mgr/[l]ocal/**`
    // names.
    let (git, _) = Oracle(&repo)
        .add_all(Path::new(PRIVATE), &pathspecs)
        .unwrap();
    let git = git.unwrap().entries;
    let kept = git_at_least(2, 56);
    assert!(
        holds(&git, "projects/e-mgr/local/f") == kept && holds(&git, "projects/x/g"),
        "{git:?}"
    );
}

/// Files larger than `core.bigFileThreshold` that nothing converts are
/// hashed, and written, as they are read, as `git` streams them: changed
/// with the same size, unchanged, new and stored already, in a status, in
/// `git hash-object` and in `git add`.
#[test]
fn files_over_the_big_file_threshold_are_read_as_git_reads_them() {
    use crate::git::library::{IgnoredFiles, StatusRequest, UntrackedFiles};
    if !alone!() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let big = |byte: u8| vec![byte; 200_000];
        let repo = based(
            &root.join("big"),
            format,
            &[
                ("t/same.bin", &big(b's')),
                ("t/changed.bin", &big(b'c')),
                ("t/small.txt", b"small\n"),
            ],
        );
        git(&repo, ["config", "core.bigFileThreshold", "1k"]);
        let long_ago = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        // Long ago, so that the size and time of its entry no longer tell
        // the change; the index is refreshed before it.
        file(&repo, "t/changed.bin", &big(b'd'));
        file(&repo, "t/new.bin", &big(b'n'));
        file(&repo, "t/again.bin", &big(b's'));
        let request = StatusRequest {
            untracked: Some(UntrackedFiles::All),
            ignored: IgnoredFiles::No,
            renames: false,
            nul: false,
        };
        let status = agree(&repo, Expect::Same, |side| side.status(None, request, &[])).unwrap();
        let status = String::from_utf8(status).unwrap();
        assert!(status.contains(" M t/changed.bin"), "{status}");
        assert!(!status.contains("same.bin"), "{status}");
        timed(&repo.root.join("t/changed.bin"), long_ago);
        let paths = ["t/new.bin", "t/same.bin", "t/changed.bin", "t/small.txt"];
        let paths: Vec<String> = paths.iter().map(|path| path.to_string()).collect();
        let hashes = agree(&repo, Expect::Same, |side| side.worktree_hashes(&paths)).unwrap();
        assert_eq!(hashes[0], git(&repo, ["hash-object", "t/new.bin"]));
        let (entries, failed) = added(&repo, &[":(literal)t"]);
        assert!(!failed);
        assert!(
            holds(&entries, "t/new.bin") && holds(&entries, "t/again.bin"),
            "{entries:?}"
        );
        // What the program wrote is there whole.
        for id in [&hashes[0], &hashes[2]] {
            assert_eq!(git(&repo, ["cat-file", "-s", id]), "200000");
        }
    }
}

/// An index large enough for `git` to look at its files in threads
/// (`preload_index`), with files changed, removed, unchanged and made
/// racy across it: a status and `git add` agree with and without
/// `core.preloadIndex`.
#[test]
fn a_large_index_is_compared_as_git_compares_it() {
    use crate::git::library::{IgnoredFiles, StatusRequest, UntrackedFiles};
    if !alone!() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let names: Vec<String> = (0..1600)
            .map(|at| format!("d{}/f{at}.txt", at % 37))
            .collect();
        let contents: Vec<Vec<u8>> = names
            .iter()
            .map(|name| format!("{name}\n").into_bytes())
            .collect();
        let files: Vec<(&str, &[u8])> = names
            .iter()
            .zip(&contents)
            .map(|(name, content)| (name.as_str(), content.as_slice()))
            .collect();
        let repo = based(&root.join("large"), format, &files);
        // Stat data written a while ago, then files changed with the same
        // size and time, removed, and replaced by directories.
        let past = SystemTime::now() - Duration::from_secs(1000);
        for name in &names {
            timed(&repo.root.join(name), past);
        }
        git(&repo, ["update-index", "--refresh"]);
        private(&repo, &["update-index", "--refresh"], None);
        for (at, name) in names.iter().enumerate() {
            let place = repo.root.join(name);
            match at % 97 {
                1 => {
                    fs::write(&place, name.to_uppercase()).unwrap();
                    timed(&place, past);
                }
                2 => fs::remove_file(&place).unwrap(),
                3 => {
                    fs::remove_file(&place).unwrap();
                    fs::create_dir(&place).unwrap();
                }
                4 => fs::write(&place, "longer than it was\n").unwrap(),
                _ => {}
            }
        }
        let request = StatusRequest {
            untracked: Some(UntrackedFiles::All),
            ignored: IgnoredFiles::No,
            renames: false,
            nul: false,
        };
        for preload in ["true", "false"] {
            git(&repo, ["config", "core.preloadIndex", preload]);
            let status =
                agree(&repo, Expect::Same, |side| side.status(None, request, &[])).unwrap();
            let status = String::from_utf8(status).unwrap();
            assert!(status.lines().count() > 40, "{status}");
            let pathspecs = [":(literal)d1", ":(glob)d2*/**"];
            let (entries, failed) = added(&repo, &pathspecs);
            assert!(!failed);
            assert!(entries.len() > 1000, "{}", entries.len());
        }

        // A bad value stops `git` whatever the size of the index.
        let small = based(&root.join("small"), format, &[("a.txt", b"a\n")]);
        git(&small, ["config", "core.preloadIndex", "maybe"]);
        let status = agree(&small, Expect::Same, |side| side.status(None, request, &[]));
        assert!(status.is_err(), "{status:?}");
    }
}

/// A file is added as `git add` adds it, whatever the replace refs of its
/// blob say: `git` looks for the blob without them before it writes it. A
/// blob whose replacements come back to it is stored already, small or
/// streamed, and one that is not stored is written, though a tree replaces
/// it.
#[test]
fn blobs_are_looked_for_without_replace_refs() {
    if !alone!() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let directory = tempfile::tempdir().unwrap();
        let repo = based(directory.path(), format, &[("base.txt", b"base\n")]);
        let tree = git(&repo, ["rev-parse", "HEAD^{tree}"]);
        let blob = |content: &[u8]| git_fed(&repo, &["hash-object", "-w", "--stdin"], content);
        let replace = |from: &str, to: &str| {
            git(&repo, ["update-ref", &format!("refs/replace/{from}"), to]);
        };
        let (wide, wider) = (vec![b'w'; 64], vec![b'v'; 64]);
        for (one, two) in [
            (blob(b"one\n"), blob(b"two\n")),
            (blob(&wide), blob(&wider)),
        ] {
            replace(&one, &two);
            replace(&two, &one);
        }
        let fresh = git_fed(&repo, &["hash-object", "--stdin"], b"fresh\n");
        replace(&fresh, &tree);
        // The wide file is written as it is read.
        git(&repo, ["config", "core.bigFileThreshold", "32"]);
        file(&repo, "one.txt", b"one\n");
        file(&repo, "wide.txt", &wide);
        file(&repo, "fresh.txt", b"fresh\n");
        let paths = ["one.txt", "wide.txt", "fresh.txt"];
        let pathspecs = paths.map(|path| format!(":(literal){path}"));
        let pathspecs: Vec<&str> = pathspecs.iter().map(String::as_str).collect();
        let (entries, failed) = added(&repo, &pathspecs);
        assert!(!failed, "{format}: {entries:?}");
        for path in paths {
            assert!(holds(&entries, path), "{format} {path}: {entries:?}");
        }
    }
}
