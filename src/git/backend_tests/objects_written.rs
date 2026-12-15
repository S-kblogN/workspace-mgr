//! Object ids computed and loose objects written in the process, against
//! `git hash-object`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use super::environment::{Stage, Variables, staged_in};
use super::objects::{has, keep, write_blob};
use super::written::{Form, Twin, agree_written, snapshot};
use super::*;
use crate::archive_git_control;

const IDENT: &str = "workspace-mgr <archive-control@workspace-mgr.invalid> 0 +0000";

fn stored(repo: &GitRepo, kind: &str, id: &str) -> Vec<u8> {
    repo.run_bytes(["--no-replace-objects", "cat-file", kind, id], None)
        .unwrap()
        .stdout
}

/// A pair of new repositories, which hold nothing `git fsck` objects to.
fn fresh(format: &str) -> (tempfile::TempDir, Twin) {
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path().canonicalize().unwrap();
    let source = init(&base.join("source"), format);
    let twin = Twin::copy(&source.root, &base.join("twin"), Form::Loose);
    (directory, twin)
}

fn hex_length(format: &str) -> usize {
    if format == "sha1" { 40 } else { 64 }
}

fn tree_of(entries: &[(&str, &str, &str)]) -> Vec<u8> {
    let mut tree = Vec::new();
    for (mode, name, id) in entries {
        tree.extend(format!("{mode} {name}\0").as_bytes());
        tree.extend(raw_id(id));
    }
    tree
}

fn commit_of(tree: &str, author: &str, committer: &str, message: &str) -> Vec<u8> {
    format!("tree {tree}\nauthor {author}\ncommitter {committer}\n\n{message}").into_bytes()
}

/// Bytes that are the same in every run.
fn scrambled(length: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[3]
        })
        .collect()
}

/// Objects `git` takes as they are, by kind. The trees name the blob
/// `small` and the commits the tree `tree`, so that the links hold once
/// all are written.
fn inputs(repo: &GitRepo) -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let small = b"content\n".to_vec();
    let blob = git_fed(repo, &["hash-object", "--stdin"], &small);
    let tree = tree_of(&[("100644", archive_git_control::FILE_NAME, &blob)]);
    let tree_id = git_fed(repo, &["hash-object", "-t", "tree", "--stdin"], &tree);
    let line = "a line of text that is repeated to make a large blob\n";
    let large = line.repeat(4 * 1024 * 1024 / line.len() + 1);
    let other_author = "A. B-c d_9 <a.b-c_d@e> 999999999999 -1200";
    let other_committer = "x <y> 1700000000 +0545";
    let odd = "\n\ntree x\nparent y\r\n\u{e4} no end";
    vec![
        ("empty", "blob", Vec::new()),
        ("small", "blob", small),
        ("crlf", "blob", b"one\r\ntwo\r\n\rthree\n".to_vec()),
        ("binary", "blob", b"\x00binary\xff\x00\n\x00".to_vec()),
        ("random", "blob", scrambled(300_000)),
        ("text", "blob", large.into_bytes()),
        ("tree", "tree", tree),
        (
            "plain names",
            "tree",
            tree_of(&[("100644", "A.b_c-d.9", &blob)]),
        ),
        (
            "commit",
            "commit",
            commit_of(&tree_id, IDENT, IDENT, "archive control envelope\n"),
        ),
        (
            "other idents",
            "commit",
            commit_of(&tree_id, other_author, other_committer, ""),
        ),
        (
            "odd message",
            "commit",
            commit_of(&tree_id, IDENT, IDENT, odd),
        ),
    ]
}

fn count(repo: &GitRepo) -> String {
    git(repo, ["count-objects", "-v"])
}

#[test]
fn ids_are_computed_as_git_hashes() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let before = count(&lab.repo);
        for (name, kind, bytes) in inputs(&lab.repo) {
            let at = format!("{format} {name}");
            let id = agree(&lab.repo, Expect::Same, |repo| {
                repo.hash_object(kind, &bytes, false)
            })
            .unwrap();
            assert_eq!(id.len(), hex_length(format), "{at}");
            // Nothing was stored, unless the fixture holds the object.
            assert_eq!(count(&lab.repo), before, "{at}");
            assert_eq!(has(&lab.repo, &id), name == "small", "{at}");
            if (format, name) == ("sha1", "empty") {
                assert_eq!(id, "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
            }
        }
        let body = "{\"receipt\":true}";
        let ids = agree(&lab.repo, Expect::Same, |repo| {
            archive_git_control::object_ids(repo.root(), body, false)
        })
        .unwrap();
        assert!(!has(&lab.repo, &ids.commit) && !has(&lab.repo, &ids.legacy_blob));
        assert_eq!(count(&lab.repo), before);

        for shape in lab.shapes() {
            let id = agree(&shape.repo, shape.unreplaced, |repo| {
                repo.hash_object("blob", b"content\n", false)
            });
            if objects::usable(&shape.repo) {
                assert_eq!(id.as_deref(), Ok(lab.id("blob")), "{format} {}", shape.name);
            }
        }
    }
}

fn fsck(repo: &GitRepo) {
    let checked = repo.run_unchecked(["fsck", "--strict", "--no-dangling"]);
    let checked = checked.unwrap();
    assert!(checked.success(), "{}", checked.stderr);
    // A repository without a ref is worth a notice to `git`.
    let said = format!("{}{}", checked.stdout, untraced(&checked.stderr));
    let complaints: Vec<_> = said
        .lines()
        .filter(|line| !line.starts_with("notice: "))
        .collect();
    assert!(complaints.is_empty(), "{complaints:?}");
}

#[test]
fn objects_are_written_as_git_writes_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, twin) = fresh(format);
        for (name, kind, bytes) in inputs(&twin.git) {
            let at = format!("{format} {name}");
            let id = agree_written(&twin, Expect::Same, |repo| {
                repo.hash_object(kind, &bytes, true)
            })
            .unwrap_or_else(|error| panic!("{at}: {error}"));
            for repo in twin.both() {
                assert_eq!(stored(repo, kind, &id), bytes, "{at}");
            }
            let predicted = Oracle(&twin.git).hash_object(kind, &bytes, false);
            assert_eq!(predicted.unwrap(), id, "{at}");
        }
        let through_blob = agree_written(&twin, Expect::Same, |repo| {
            repo.write_blob(b"written as a configuration file\n")
        })
        .unwrap();
        for repo in twin.both() {
            let found = stored(repo, "blob", &through_blob);
            assert_eq!(found, b"written as a configuration file\n");
        }

        let body = format!("{{\"receipt\":\"{}\"}}", "x".repeat(100_000));
        let ids = agree_written(&twin, Expect::Same, |repo| {
            archive_git_control::object_ids(repo.root(), &body, true)
        })
        .unwrap();
        for repo in twin.both() {
            let read = archive_git_control::read_body(&repo.root, &ids.commit);
            assert_eq!(read.unwrap(), body);
            let listed = git(repo, ["ls-tree", &ids.commit]);
            let name = archive_git_control::FILE_NAME;
            assert_eq!(listed, format!("100644 blob {}\t{name}", ids.legacy_blob));
        }
        for repo in twin.both() {
            fsck(repo);
        }
    }
}

/// Written again, an envelope is the same three objects.
#[test]
fn an_envelope_is_written_once_and_found_again() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, twin) = fresh(format);
        for body in ["{}", "", "\u{e4}\r\n\u{0}"] {
            let ids = agree_written(&twin, Expect::Same, |repo| {
                archive_git_control::object_ids(repo.root(), body, true)
            })
            .unwrap();
            let again = agree_written(&twin, Expect::Same, |repo| {
                archive_git_control::object_ids(repo.root(), body, true)
            });
            assert_eq!(again, Ok(ids));
        }
        for repo in twin.both() {
            fsck(repo);
        }
    }
}

#[test]
fn objects_are_written_in_every_form_of_repository() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        for (name, form) in [
            ("loose", Form::Loose),
            ("packed", Form::Packed),
            ("linked", Form::Linked),
            ("main-of-linked", Form::MainOfLinked),
            ("detached", Form::Detached),
            ("separate-git-dir", Form::SeparateGitDir),
            ("alternates", Form::Alternates),
        ] {
            let twin = Twin::of(&lab, &format!("twin-{name}"), form);
            let content = format!("new in {name}\n");
            let id = agree_written(&twin, Expect::Same, |repo| {
                repo.write_blob(content.as_bytes())
            })
            .unwrap_or_else(|error| panic!("{format} {name}: {error}"));
            for repo in twin.both() {
                assert_eq!(stored(repo, "blob", &id), content.as_bytes());
                // The object is in the repository's own store.
                let common = git(
                    repo,
                    ["rev-parse", "--path-format=absolute", "--git-common-dir"],
                );
                let file = Path::new(&common)
                    .join("objects")
                    .join(&id[..2])
                    .join(&id[2..]);
                assert!(file.is_file(), "{format} {name}");
            }
        }
    }
}

#[test]
fn a_shared_repository_gets_the_modes_git_gives() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        for shared in [None, Some("group"), Some("0664"), Some("all"), Some("0600")] {
            let (_directory, twin) = fresh(format);
            if let Some(shared) = shared {
                for repo in twin.both() {
                    git(repo, ["config", "core.sharedRepository", shared]);
                }
            }
            let at = format!("{format} {shared:?}");
            // `agree_written` compares the mode of each new file and of
            // the directory it is in.
            let id = agree_written(&twin, Expect::Same, |repo| {
                repo.hash_object("blob", b"shared\n", true)
            })
            .unwrap_or_else(|error| panic!("{at}: {error}"));
            let state = snapshot(&twin.library).state;
            let directory = format!("common/objects/{}/", &id[..2]);
            let file = format!("common/objects/{}/{}", &id[..2], &id[2..]);
            assert!(state.contains_key(&directory), "{at}: {state:?}");
            assert!(state.contains_key(&file), "{at}: {state:?}");
        }
    }
}

/// `git` writes a blob above a size it is configured with into a pack; the
/// library stays far below the default of that size.
#[test]
fn a_large_object_is_read_in_process() {
    if !alone!() {
        return;
    }
    const LIMIT: usize = 32 * 1024 * 1024;
    let mut content = b"0123456789abcdef".repeat(LIMIT / 16);
    for format in FORMATS {
        let (_directory, twin) = fresh(format);
        content.truncate(LIMIT);
        let largest = agree_written(&twin, Expect::Same, |repo| repo.write_blob(&content));
        content.push(b'\n');
        let doubt = Expect::Same;
        let larger = agree_written(&twin, doubt, |repo| repo.write_blob(&content));
        assert!(largest.is_ok() && larger.is_ok() && largest != larger);
        let named = agree_written(&twin, Expect::Same, |repo| {
            repo.hash_object("blob", &content, false)
        });
        assert_eq!(named, larger);
    }
}

fn object_file(repo: &GitRepo, id: &str) -> PathBuf {
    repo.root.join(".git/objects").join(&id[..2]).join(&id[2..])
}

fn set_back(file: &Path) -> SystemTime {
    let day = Duration::from_secs(24 * 60 * 60);
    let before = SystemTime::now() - day;
    let handle = fs::File::open(file).unwrap();
    handle.set_modified(before).unwrap();
    before
}

fn modified(file: &Path) -> SystemTime {
    fs::metadata(file).unwrap().modified().unwrap()
}

#[cfg(unix)]
fn inode(file: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(file).unwrap().ino()
}

#[cfg(not(unix))]
fn inode(_: &Path) -> u64 {
    0
}

/// `git` gives an object it is asked to write again the time of now.
#[test]
fn an_object_that_is_there_is_freshened_and_not_rewritten() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, twin) = fresh(format);
        let blob = twin.both().map(|repo| write_blob(repo, b"kept\n"));
        assert_eq!(blob[0], blob[1]);
        let tree = tree_of(&[("100644", "kept.txt", &blob[0])]);
        let tree_id = twin
            .both()
            .map(|repo| git_fed(repo, &["hash-object", "-w", "-t", "tree", "--stdin"], &tree));
        type Write<'a> = Box<dyn Fn(&dyn Queries) -> Result<String> + 'a>;
        let writes: [(&str, &str, Write); 3] = [
            (
                "hash_object",
                &blob[0],
                Box::new(|repo| repo.hash_object("blob", b"kept\n", true)),
            ),
            (
                "write_blob",
                &blob[0],
                Box::new(|repo| repo.write_blob(b"kept\n")),
            ),
            (
                "tree",
                &tree_id[0],
                Box::new(|repo| repo.hash_object("tree", &tree, true)),
            ),
        ];
        for (name, id, write) in writes {
            let at = format!("{format} {name}");
            let files = twin.both().map(|repo| object_file(repo, id));
            let old = files.each_ref().map(|file| set_back(file));
            let inodes = files.each_ref().map(|file| inode(file));
            let started = SystemTime::now() - Duration::from_secs(2);
            let written = agree_written(&twin, Expect::Same, &write);
            assert_eq!(written.as_deref(), Ok(id), "{at}");
            for (file, (old, inode_before)) in files.iter().zip(old.into_iter().zip(inodes)) {
                assert_eq!(inode(file), inode_before, "{at}");
                let now = modified(file);
                assert!(now > old + Duration::from_secs(60 * 60), "{at}");
                assert!(now >= started, "{at}: {now:?} {started:?}");
                assert!(now <= SystemTime::now() + Duration::from_secs(2), "{at}");
            }
        }
    }
}

#[test]
fn an_object_stored_elsewhere_is_read_in_process() {
    if !alone!() {
        return;
    }
    let elsewhere = Expect::Same;
    for format in FORMATS {
        let lab = Lab::new(format);
        let blob = lab.id("blob");

        let packed = Twin::of(&lab, "twin-packed", Form::Packed);
        for repo in packed.both() {
            assert!(!object_file(repo, blob).exists());
        }
        let written = agree_written(&packed, elsewhere, |repo| repo.write_blob(b"content\n"));
        assert_eq!(written.as_deref(), Ok(blob));
        let written = agree_written(&packed, elsewhere, |repo| {
            repo.hash_object("blob", b"content\n", true)
        });
        assert_eq!(written.as_deref(), Ok(blob));
        for repo in packed.both() {
            assert!(!object_file(repo, blob).exists(), "{format}");
        }
        // The id alone needs no look at the store.
        let id = agree_written(&packed, Expect::Same, |repo| {
            repo.hash_object("blob", b"content\n", false)
        });
        assert_eq!(id.as_deref(), Ok(blob));

        let borrowing = Twin::of(&lab, "borrowing", Form::Alternates);
        let lent = |repo: &GitRepo| {
            let lender = repo.root.parent().unwrap().join("lender.objects");
            lender.join(&blob[..2]).join(&blob[2..])
        };
        let old = borrowing.both().map(|repo| set_back(&lent(repo)));
        let written = agree_written(&borrowing, elsewhere, |repo| repo.write_blob(b"content\n"));
        assert_eq!(written.as_deref(), Ok(blob));
        for (repo, old) in borrowing.both().into_iter().zip(old) {
            assert!(!object_file(repo, blob).exists(), "{format}");
            // `git` freshens the file of the store it borrows from.
            assert!(modified(&lent(repo)) > old + Duration::from_secs(60 * 60));
        }

        // The same with a store `git clone --shared` set up, all packed.
        let lender = lab.copy("lender");
        git(&lender, ["gc", "-q", "--prune=now"]);
        let directory = lab.directory.path().join("shared");
        let clone = |name: &str| {
            let root = directory.join(name);
            fs::create_dir_all(&root).unwrap();
            let clone = ["clone", "-q", "--shared", "--no-checkout"];
            let arguments = clone.into_iter().chain([text(&lender.root), text(&root)]);
            with_ref_files(&GitRepo::at(&directory), &arguments.collect::<Vec<_>>());
            let repo = GitRepo::at(root);
            settle(&repo);
            repo
        };
        let shared = Twin {
            git: clone("by-git"),
            library: clone("by-library"),
        };
        let written = agree_written(&shared, elsewhere, |repo| repo.write_blob(b"content\n"));
        assert_eq!(written.as_deref(), Ok(blob));
        for repo in shared.both() {
            assert!(!object_file(repo, blob).exists(), "{format}");
        }
        let new = agree_written(&shared, Expect::Same, |repo| repo.write_blob(b"new\n"));
        for repo in shared.both() {
            assert!(object_file(repo, new.as_deref().unwrap()).is_file());
        }
    }
}

/// The packs of a repository's own object directory.
fn pack_files(repo: &GitRepo) -> Vec<PathBuf> {
    let directory = repo.root.join(".git/objects/pack");
    let mut packs: Vec<PathBuf> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "pack")
        })
        .collect();
    packs.sort();
    packs
}

/// `git` gives the pack it finds an object in the time of now rather than
/// write the object again, and writes an object of a cruft pack anew, as a
/// loose object, since a cruft pack keeps the times of its objects apart.
#[test]
fn a_packed_object_is_freshened_or_written_as_git_does() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let blob = lab.id("blob");
        let packed = Twin::of(&lab, "freshened-pack", Form::Packed);
        let old = packed.both().map(|repo| {
            let packs = pack_files(repo);
            assert!(!packs.is_empty(), "{format}");
            packs.iter().map(|pack| set_back(pack)).max().unwrap()
        });
        let written = agree_written(&packed, Expect::Same, |repo| repo.write_blob(b"content\n"));
        assert_eq!(written.as_deref(), Ok(blob));
        for (repo, old) in packed.both().into_iter().zip(old) {
            assert!(!object_file(repo, blob).exists(), "{format}");
            let fresh = pack_files(repo)
                .iter()
                .filter(|pack| modified(pack) > old + Duration::from_secs(60 * 60))
                .count();
            assert_eq!(fresh, 1, "{format}");
        }

        let cruft = Twin::of(&lab, "cruft-pack", Form::Loose);
        let unreachable = cruft.both().map(|repo| {
            let id = git_fed(repo, &["hash-object", "-w", "--stdin"], b"unreachable\n");
            git(repo, ["repack", "--cruft", "-d", "-q"]);
            assert!(!object_file(repo, &id).exists(), "{format}");
            let mtimes = pack_files(repo)
                .iter()
                .filter(|pack| pack.with_extension("mtimes").is_file())
                .count();
            assert_eq!(mtimes, 1, "{format}");
            id
        });
        let written = agree_written(&cruft, Expect::Same, |repo| {
            repo.write_blob(b"unreachable\n")
        });
        assert_eq!(written.as_deref(), Ok(unreachable[0].as_str()));
        for (repo, id) in cruft.both().into_iter().zip(&unreachable) {
            assert!(object_file(repo, id).is_file(), "{format}");
        }
    }
}

fn written_and_named(twin: &Twin, expect: Expect, content: &[u8]) {
    let written = agree_written(twin, expect, |repo| repo.hash_object("blob", content, true));
    let through_blob = agree_written(twin, expect, |repo| repo.write_blob(content));
    assert_eq!(through_blob, written);
    // The id alone depends on no setting.
    let named = agree_written(twin, Expect::Same, |repo| {
        repo.hash_object("blob", content, false)
    });
    assert_eq!(named, written);
    assert!(written.is_ok(), "{written:?}");
}

fn scratch(stage: &Stage) -> (tempfile::TempDir, Twin) {
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path().canonicalize().unwrap();
    let twin = Twin::copy(&stage.base.join("loose"), &base.join("twin"), Form::Loose);
    (directory, twin)
}

fn home(stage: &Stage, name: &str, content: &str) -> String {
    let home = stage.base.join("home").join(name);
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(".gitconfig"), content).unwrap();
    text(&home).to_owned()
}

const SETTINGS: [(&str, &str); 5] = [
    ("core.fsync", "loose-object"),
    ("core.fsyncObjectFiles", "true"),
    ("core.fsyncMethod", "batch"),
    ("core.bigFileThreshold", "1"),
    ("core.sharedRepository", "group"),
];

/// Where `git` syncs what it writes, or packs it, the library writes a
/// loose object of the same id all the same; how a shared repository is
/// set up is read from its own file only, as `git` reads it.
#[test]
fn settings_that_change_how_git_writes_an_object_are_read() {
    if !alone!() {
        return;
    }
    let name = "settings_that_change_how_git_writes_an_object_are_read";
    fn global(stage: &Stage, setting: usize) -> Vec<(&'static str, String)> {
        let (key, value) = SETTINGS[setting];
        let (section, variable) = key.split_once('.').unwrap();
        let content = format!("[{section}]\n\t{variable} = {value}\n");
        vec![("HOME", home(stage, variable, &content))]
    }
    let cases: [(&str, Variables); 6] = [
        ("local", |_| Vec::new()),
        ("0", |stage| global(stage, 0)),
        ("1", |stage| global(stage, 1)),
        ("2", |stage| global(stage, 2)),
        ("3", |stage| global(stage, 3)),
        ("4", |stage| global(stage, 4)),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    if case == "local" {
        let (_directory, twin) = scratch(&stage);
        written_and_named(&twin, Expect::Same, b"before any setting\n");
        for (setting, (key, value)) in SETTINGS.into_iter().enumerate() {
            let (_directory, twin) = scratch(&stage);
            for repo in twin.both() {
                git(repo, ["config", key, value]);
            }
            // The repository's own file says how it is shared, and the
            // library reads that as `git` does.
            let expect = match key {
                "core.sharedRepository" => Expect::Same,
                _ => Expect::Own,
            };
            written_and_named(&twin, expect, format!("local {setting}\n").as_bytes());
        }
    } else {
        let (_directory, twin) = scratch(&stage);
        written_and_named(&twin, Expect::Own, b"global\n");
    }
}

#[test]
fn another_object_directory_is_refused() {
    if !alone!() {
        return;
    }
    let name = "another_object_directory_is_refused";
    let cases: [(&str, Variables); 2] = [
        ("directory", |stage| {
            vec![("GIT_OBJECT_DIRECTORY", stage.path("other/.git/objects"))]
        }),
        ("alternate", |stage| {
            let objects = stage.path("other/.git/objects");
            vec![("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects)]
        }),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    // The program reads and writes the store of the repository alone.
    let (_directory, twin) = scratch(&stage);
    let content = format!("with {case}\n");
    let before = snapshot(&twin.library);
    for write in [true, false] {
        let refused = twin.library.hash_object("blob", content.as_bytes(), write);
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains(UNSUPPORTED), "{case}: {refused}");
    }
    twin.library.write_blob(content.as_bytes()).unwrap_err();
    assert!(snapshot(&twin.library) == before, "{case}");
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// What the library cannot write it does not begin, and the refusal is
/// the one of `git`.
#[cfg(unix)]
#[test]
fn a_store_that_cannot_be_written_refuses_the_write() {
    if !alone!() {
        return;
    }
    let running_as_root = std::process::Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|output| output.stdout == b"0\n");
    if running_as_root {
        return;
    }
    for format in FORMATS {
        let (_directory, twin) = fresh(format);
        let content = b"never stored\n";
        let id = Oracle(&twin.git)
            .hash_object("blob", content, false)
            .unwrap();
        let objects = |repo: &GitRepo| repo.root.join(".git/objects");

        for repo in twin.both() {
            set_mode(&objects(repo), 0o555);
        }
        let before = snapshot(&twin.library);
        let refused = agree_written(&twin, Expect::Same, |repo| {
            repo.hash_object("blob", content, true)
        });
        let through_blob = agree_written(&twin, Expect::Same, |repo| repo.write_blob(content));
        let after = snapshot(&twin.library);
        for repo in twin.both() {
            set_mode(&objects(repo), 0o755);
        }
        let refused = refused.unwrap_err();
        assert!(
            refused.contains("cannot write Git object"),
            "{format}: {refused}"
        );
        assert!(through_blob.is_err(), "{format}: {through_blob:?}");
        assert_eq!(after, before);
        assert!(!has(&twin.library, &id) && !has(&twin.git, &id));

        // The temporary file can be made, and cannot be moved to its place.
        for repo in twin.both() {
            let directory = objects(repo).join(&id[..2]);
            fs::create_dir(&directory).unwrap();
            set_mode(&directory, 0o555);
        }
        let before = snapshot(&twin.library);
        let refused = agree_written(&twin, Expect::Same, |repo| {
            repo.hash_object("blob", content, true)
        });
        let after = snapshot(&twin.library);
        for repo in twin.both() {
            set_mode(&objects(repo).join(&id[..2]), 0o755);
        }
        assert!(refused.is_err(), "{format}: {refused:?}");
        assert_eq!(after, before);
        assert!(!has(&twin.library, &id) && !has(&twin.git, &id));

        let written = agree_written(&twin, Expect::Same, |repo| {
            repo.hash_object("blob", content, true)
        });
        assert_eq!(written, Ok(id));
    }
}

/// Writers in this process beside a `git gc`: what a call returns is there
/// for `git` at once. The collection keeps what is younger than an hour, as
/// it has to for any writer: an object nothing refers to yet is safe from
/// it only by its age.
#[test]
fn concurrent_writers_and_a_collection_lose_nothing() {
    if !alone!() {
        return;
    }
    const ROUNDS: usize = 12;
    for format in FORMATS {
        let directory = tempfile::tempdir().unwrap();
        let repo = init(
            &directory.path().canonicalize().unwrap().join("repo"),
            format,
        );
        let reachable: Vec<String> = (0..40)
            .map(|blob| write_blob(&repo, format!("reachable {blob}\n").as_bytes()))
            .collect();
        keep(&repo, "main", &reachable);
        let done = AtomicBool::new(false);
        let answered = std::thread::scope(|scope| {
            let collector = scope.spawn(|| {
                let mut collections = 0;
                while !done.load(Ordering::Relaxed) {
                    let collected = repo.run_unchecked(["gc", "-q", "--prune=1.hour.ago"]);
                    assert!(collected.unwrap().success());
                    collections += 1;
                }
                collections
            });
            let writers: Vec<_> = (0..18)
                .map(|writer| {
                    let repo = &repo;
                    scope.spawn(move || {
                        let mut by_library = 0;
                        for round in 0..ROUNDS {
                            let content = match writer {
                                0..8 => format!("the same in round {round}\n"),
                                8..16 => format!("writer {writer} in round {round}\n"),
                                _ => format!("reachable {}\n", (writer + round) % 40),
                            };
                            let id = repo.hash_object("blob", content.as_bytes(), true);
                            let id = id.unwrap();
                            assert!(has(repo, &id), "writer {writer} round {round}: {id}");
                            let expected =
                                Oracle(repo).hash_object("blob", content.as_bytes(), false);
                            assert_eq!(expected.unwrap(), id);
                            by_library += 1;
                        }
                        by_library
                    })
                })
                .collect();
            let answered: usize = writers
                .into_iter()
                .map(|writer| writer.join().unwrap())
                .sum();
            done.store(true, Ordering::Relaxed);
            assert!(collector.join().unwrap() > 0);
            answered
        });
        assert!(answered > 0, "{format}: nothing was written");
        let state = snapshot(&repo).state;
        let left: Vec<_> = state
            .iter()
            .filter(|(_, what)| *what == "left over")
            .collect();
        assert!(left.is_empty(), "{format}: {left:?}");
        fsck(&repo);
    }
}

/// An object is written beside an index over several packs as `git`
/// writes it, and read back.
#[test]
fn an_object_is_written_beside_an_index_of_several_packs() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let twin = Twin::of(&lab, "indexed", Form::Packed);
        for repo in twin.both() {
            git(repo, ["multi-pack-index", "write"]);
        }
        let written = agree_written(&twin, Expect::Same, |repo| {
            repo.write_blob(b"beside an index of packs\n")
        });
        written.unwrap();
    }
}
