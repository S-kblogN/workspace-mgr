//! Object ids computed and loose objects written in the process, against
//! `git hash-object`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use super::environment::{Stage, Variables, staged_in};
use super::objects::{has, keep, write_blob};
use super::written::{Form, Twin, agree_written, snapshot};
use super::*;
use crate::archive_git_control;

const CHECKED_INPUT: &str = "an object git checks before it takes it";
const STORED_ELSEWHERE: &str = "the object is in a pack or in a borrowed store";
const UNWRITTEN: &str = "the library cannot write the object";
const SYNCED: &str = "files are synced by configuration";
const STORE: &str = "the object or ref store is configured";
const ENVIRONMENT: &str = "a Git environment variable is set";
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
            let id = agree(&lab.repo, Expect::Library, |repo| {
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
        let ids = agree(&lab.repo, Expect::Library, |repo| {
            archive_git_control::object_ids(&repo.root, body, false)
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
            let id = agree_written(&twin, Expect::Library, |repo| {
                repo.hash_object(kind, &bytes, true)
            })
            .unwrap_or_else(|error| panic!("{at}: {error}"));
            for repo in twin.both() {
                assert_eq!(stored(repo, kind, &id), bytes, "{at}");
            }
            let predicted = with_backend(Choice::Subprocess, || {
                twin.git.hash_object(kind, &bytes, false)
            });
            assert_eq!(predicted.unwrap(), id, "{at}");
        }
        let through_blob = agree_written(&twin, Expect::Library, |repo| {
            repo.write_blob(b"written as a configuration file\n")
        })
        .unwrap();
        for repo in twin.both() {
            let found = stored(repo, "blob", &through_blob);
            assert_eq!(found, b"written as a configuration file\n");
        }

        let body = format!("{{\"receipt\":\"{}\"}}", "x".repeat(100_000));
        let ids = agree_written(&twin, Expect::Library, |repo| {
            archive_git_control::object_ids(&repo.root, &body, true)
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
            let ids = agree_written(&twin, Expect::Library, |repo| {
                archive_git_control::object_ids(&repo.root, body, true)
            })
            .unwrap();
            let again = agree_written(&twin, Expect::Library, |repo| {
                archive_git_control::object_ids(&repo.root, body, true)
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
            let id = agree_written(&twin, Expect::Library, |repo| {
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
            let id = agree_written(&twin, Expect::Library, |repo| {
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
fn a_large_object_is_left_to_git() {
    if !alone!() {
        return;
    }
    const LIMIT: usize = 32 * 1024 * 1024;
    let mut content = b"0123456789abcdef".repeat(LIMIT / 16);
    for format in FORMATS {
        let (_directory, twin) = fresh(format);
        content.truncate(LIMIT);
        let largest = agree_written(&twin, Expect::Library, |repo| repo.write_blob(&content));
        content.push(b'\n');
        let doubt = Expect::Git("a large object to write");
        let larger = agree_written(&twin, doubt, |repo| repo.write_blob(&content));
        assert!(largest.is_ok() && larger.is_ok() && largest != larger);
        let named = agree_written(&twin, Expect::Library, |repo| {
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
        type Write<'a> = Box<dyn Fn(&GitRepo) -> Result<String> + 'a>;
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
            let written = agree_written(&twin, Expect::Library, &write);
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

/// `git` looks for the file of an object and not into it. What it then
/// says of a file that holds something else is not for the library to say.
#[test]
fn a_file_that_does_not_hold_the_object_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, twin) = fresh(format);
        let [id, _] = twin.both().map(|repo| write_blob(repo, b"kept\n"));
        let [other, _] = twin.both().map(|repo| write_blob(repo, b"another\n"));
        let replace = |content: &dyn Fn(&GitRepo) -> Vec<u8>| {
            for repo in twin.both() {
                let file = object_file(repo, &id);
                let content = content(repo);
                fs::remove_file(&file).unwrap();
                fs::write(&file, content).unwrap();
            }
        };
        replace(&|_| b"no object".to_vec());
        let doubt = Expect::Git("the library reported an error");
        let written = agree_written(&twin, doubt, |repo| repo.write_blob(b"kept\n"));
        assert_eq!(written.as_deref(), Ok(id.as_str()), "{format}");
        replace(&|repo| fs::read(object_file(repo, &other)).unwrap());
        let doubt = Expect::Git("a damaged loose object");
        let written = agree_written(&twin, doubt, |repo| repo.write_blob(b"kept\n"));
        assert_eq!(written.as_deref(), Ok(id.as_str()), "{format}");
    }
}

#[test]
fn an_object_stored_elsewhere_is_left_to_git() {
    if !alone!() {
        return;
    }
    let elsewhere = Expect::Git(STORED_ELSEWHERE);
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
        let id = agree_written(&packed, Expect::Library, |repo| {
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
        let new = agree_written(&shared, Expect::Library, |repo| repo.write_blob(b"new\n"));
        for repo in shared.both() {
            assert!(object_file(repo, new.as_deref().unwrap()).is_file());
        }
    }
}

/// `git` checks a tree and a commit before it hashes them; what it makes
/// of any but the one plain shape of each is its own answer.
#[test]
fn objects_git_would_check_are_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, twin) = fresh(format);
        let hex = hex_length(format);
        let id = "1234567890".repeat(7)[..hex].to_owned();
        let other = "a".repeat(if hex == 40 { 64 } else { 40 });
        let zero = "0".repeat(hex);
        let name = "file.txt";
        let mut two = tree_of(&[("100644", "a", &id)]);
        two.extend(tree_of(&[("100644", "b", &id)]));
        let mut trailing = tree_of(&[("100644", name, &id)]);
        trailing.push(b'\n');
        let commit = |text: String| text.into_bytes();
        let plain = String::from_utf8(commit_of(&id, IDENT, IDENT, "message\n")).unwrap();
        // Whether `git` refuses it, the kind and the bytes.
        let shapes: Vec<(&str, bool, &str, Vec<u8>)> = vec![
            ("no tree", true, "tree", b"not a tree".to_vec()),
            ("empty tree", false, "tree", Vec::new()),
            ("directory", false, "tree", tree_of(&[("40000", name, &id)])),
            (
                "padded mode",
                true,
                "tree",
                tree_of(&[("040000", name, &id)]),
            ),
            (
                "executable",
                false,
                "tree",
                tree_of(&[("100755", name, &id)]),
            ),
            ("link", false, "tree", tree_of(&[("120000", name, &id)])),
            ("two entries", false, "tree", two),
            ("trailing byte", true, "tree", trailing),
            ("slash", true, "tree", tree_of(&[("100644", "a/b", &id)])),
            ("dot", false, "tree", tree_of(&[("100644", ".hidden", &id)])),
            ("dot git", true, "tree", tree_of(&[("100644", ".git", &id)])),
            ("space", false, "tree", tree_of(&[("100644", "a b", &id)])),
            ("no name", true, "tree", tree_of(&[("100644", "", &id)])),
            ("zero id", true, "tree", tree_of(&[("100644", name, &zero)])),
            (
                "other length",
                true,
                "tree",
                tree_of(&[("100644", name, &other)]),
            ),
            (
                "parent",
                false,
                "commit",
                commit(plain.replacen('\n', &format!("\nparent {id}\n"), 1)),
            ),
            (
                "bad tree",
                true,
                "commit",
                commit(plain.replacen(&id, &id[1..], 1)),
            ),
            (
                "upper tree",
                false,
                "commit",
                commit(plain.replacen(&id, &id.replace('1', "A"), 1)),
            ),
            (
                "padded date",
                true,
                "commit",
                commit(plain.replace("> 0 +", "> 01 +")),
            ),
            (
                "no date",
                true,
                "commit",
                commit(plain.replace("> 0 +", ">  +")),
            ),
            (
                "short zone",
                true,
                "commit",
                commit(plain.replace("+0000", "+000")),
            ),
            (
                "angle",
                true,
                "commit",
                commit(plain.replace("workspace-mgr <", "work<space <")),
            ),
            (
                "no name",
                false,
                "commit",
                commit(plain.replace("workspace-mgr <", " <")),
            ),
            (
                "outer space",
                false,
                "commit",
                commit(plain.replace("workspace-mgr <", "ws  <")),
            ),
            (
                "no email",
                false,
                "commit",
                commit(plain.replace("archive-control@workspace-mgr.invalid", "")),
            ),
            (
                "no author",
                true,
                "commit",
                commit(plain.replace("author ", "auth ")),
            ),
            (
                "no blank line",
                false,
                "commit",
                commit(plain.replace("\n\n", "\n")),
            ),
            (
                "no committer",
                true,
                "commit",
                commit(plain.replacen("committer ", "committed ", 1)),
            ),
            (
                "encoding",
                false,
                "commit",
                commit(plain.replace("\n\n", "\nencoding latin1\n\n")),
            ),
            (
                "nul",
                true,
                "commit",
                commit(plain.replace("message", "mess\0age")),
            ),
            // The committer alone is not the plain one.
            (
                "committer angle",
                true,
                "commit",
                commit_of(&id, IDENT, &IDENT.replace("mgr <", "m<gr <"), "message\n"),
            ),
            (
                "committer outer space",
                false,
                "commit",
                commit_of(&id, IDENT, &IDENT.replace("mgr <", "mgr  <"), "message\n"),
            ),
            (
                "committer date",
                true,
                "commit",
                commit_of(&id, IDENT, &IDENT.replace("> 0 +", "> 01 +"), "message\n"),
            ),
            ("no commit", true, "commit", b"not a commit".to_vec()),
            ("tag", true, "tag", b"not a tag".to_vec()),
            ("bogus", true, "bogus", b"content\n".to_vec()),
            ("empty kind", true, "", b"content\n".to_vec()),
            ("upper kind", true, "Blob", b"content\n".to_vec()),
        ];
        // Since Git 2.40 `hash-object` checks an object as `fsck` does;
        // before, it took more. Whichever `git` it is, both leave it the
        // input and the same state.
        let checked = git_at_least(2, 40);
        let mut wrong = Vec::new();
        for (shape, refused, kind, bytes) in shapes {
            for write in [false, true] {
                let at = format!("{format} {shape} write={write}");
                let answer = agree_written(&twin, Expect::Git(CHECKED_INPUT), |repo| {
                    repo.hash_object(kind, &bytes, write)
                });
                if checked && answer.is_err() != refused {
                    wrong.push(format!("{at}: {answer:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}

fn written_and_named(twin: &Twin, expect: Expect, content: &[u8]) {
    let written = agree_written(twin, expect, |repo| repo.hash_object("blob", content, true));
    let through_blob = agree_written(twin, expect, |repo| repo.write_blob(content));
    assert_eq!(through_blob, written);
    // The id alone depends on no setting.
    let named = agree_written(twin, Expect::Library, |repo| {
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

const SETTINGS: [(&str, &str, &str); 5] = [
    ("core.fsync", "loose-object", SYNCED),
    ("core.fsyncObjectFiles", "true", SYNCED),
    ("core.fsyncMethod", "batch", SYNCED),
    ("core.bigFileThreshold", "1", STORE),
    ("core.sharedRepository", "group", STORE),
];

/// Where `git` syncs what it writes, or packs it, the library writes
/// nothing; and how a shared repository is set up is read from its own
/// file only.
#[test]
fn settings_that_change_a_write_leave_it_to_git() {
    if !alone!() {
        return;
    }
    let name = "settings_that_change_a_write_leave_it_to_git";
    fn global(stage: &Stage, setting: usize) -> Vec<(&'static str, String)> {
        let (key, value, _) = SETTINGS[setting];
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
        written_and_named(&twin, Expect::Library, b"before any setting\n");
        for (setting, (key, value, doubt)) in SETTINGS.into_iter().enumerate() {
            let (_directory, twin) = scratch(&stage);
            for repo in twin.both() {
                git(repo, ["config", key, value]);
            }
            // The repository's own file says how it is shared, and the
            // library reads that as `git` does.
            let expect = match key {
                "core.sharedRepository" => Expect::Library,
                _ => Expect::Git(doubt),
            };
            written_and_named(&twin, expect, format!("local {setting}\n").as_bytes());
        }
    } else {
        let (_, _, doubt) = SETTINGS[case.parse::<usize>().unwrap()];
        let (_directory, twin) = scratch(&stage);
        written_and_named(&twin, Expect::Git(doubt), b"global\n");
    }
}

#[test]
fn another_object_directory_leaves_the_write_to_git() {
    if !alone!() {
        return;
    }
    let name = "another_object_directory_leaves_the_write_to_git";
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
    let (_directory, twin) = scratch(&stage);
    let doubt = Expect::Git(ENVIRONMENT);
    let content = format!("with {case}\n");
    let written = agree_written(&twin, doubt, |repo| {
        repo.hash_object("blob", content.as_bytes(), true)
    });
    let through_blob = agree_written(&twin, doubt, |repo| repo.write_blob(content.as_bytes()));
    let named = agree_written(&twin, doubt, |repo| {
        repo.hash_object("blob", content.as_bytes(), false)
    });
    assert_eq!(through_blob, written);
    assert_eq!(named, written);
    let id = written.unwrap();
    for repo in twin.both() {
        // Where `git` put it is `git`'s matter; not twice, in any case.
        let own = object_file(repo, &id).is_file();
        assert_eq!(own, case == "alternate", "{case}");
    }
    // The blob of the other repository is borrowed, so `git` writes no copy.
    let borrowed = agree_written(&twin, doubt, |repo| repo.write_blob(b"only there\n"));
    assert_eq!(borrowed, Ok(stage.id("other-blob")));
    for repo in twin.both() {
        assert!(!object_file(repo, &stage.id("other-blob")).exists());
    }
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
fn a_store_that_cannot_be_written_gives_gits_error() {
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
        let id = with_backend(Choice::Subprocess, || {
            twin.git.hash_object("blob", content, false)
        })
        .unwrap();
        let objects = |repo: &GitRepo| repo.root.join(".git/objects");

        for repo in twin.both() {
            set_mode(&objects(repo), 0o555);
        }
        let before = snapshot(&twin.library);
        let refused = agree_written(&twin, Expect::Git(UNWRITTEN), |repo| {
            repo.hash_object("blob", content, true)
        });
        let through_blob = agree_written(&twin, Expect::Git(UNWRITTEN), |repo| {
            repo.write_blob(content)
        });
        let after = snapshot(&twin.library);
        for repo in twin.both() {
            set_mode(&objects(repo), 0o755);
        }
        let refused = refused.unwrap_err();
        assert!(
            refused.contains("insufficient permission"),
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
        let refused = agree_written(&twin, Expect::Git(UNWRITTEN), |repo| {
            repo.hash_object("blob", content, true)
        });
        let after = snapshot(&twin.library);
        for repo in twin.both() {
            set_mode(&objects(repo).join(&id[..2]), 0o755);
        }
        assert!(refused.is_err(), "{format}: {refused:?}");
        assert_eq!(after, before);
        assert!(!has(&twin.library, &id) && !has(&twin.git, &id));

        let written = agree_written(&twin, Expect::Library, |repo| {
            repo.hash_object("blob", content, true)
        });
        assert_eq!(written, Ok(id));
    }
}

/// An object the library reports as written has been read back; when that
/// fails the call fails, and `git` is not asked to write a second time.
#[test]
fn an_object_that_cannot_be_read_back_is_an_error() {
    if !alone!() {
        return;
    }
    type Spoil = fn(&Path);
    let spoilers: [(&str, Spoil); 2] = [
        ("removed", |file| fs::remove_file(file).unwrap()),
        ("damaged", |file| {
            fs::remove_file(file).unwrap();
            fs::write(file, b"no object").unwrap();
        }),
    ];
    for format in FORMATS {
        for (spoiler, spoil) in spoilers {
            let (_directory, twin) = fresh(format);
            let repo = &twin.library;
            let content = format!("spoiled: {spoiler}\n");
            let id = with_backend(Choice::Subprocess, || {
                repo.hash_object("blob", content.as_bytes(), false)
            })
            .unwrap();
            for through_blob in [false, true] {
                let _ = fs::remove_file(object_file(repo, &id));
                crate::git::AFTER_OBJECT_WRITE.set(Some(spoil));
                let (written, taken) = routes(|| {
                    with_backend(Choice::Library, || match through_blob {
                        true => repo.write_blob(content.as_bytes()),
                        false => repo.hash_object("blob", content.as_bytes(), true),
                    })
                });
                assert!(
                    crate::git::AFTER_OBJECT_WRITE.take().is_none(),
                    "the write did not run"
                );
                let error = written.unwrap_err().to_string();
                let expected =
                    format!("object {id} written by the Git library cannot be read back");
                assert_eq!(error, expected, "{format} {spoiler}");
                assert_eq!(taken, [(Helper::ObjectWrite, Route::Library)]);
            }
        }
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
                            let (id, taken) = routes(|| {
                                with_backend(Choice::Library, || {
                                    repo.hash_object("blob", content.as_bytes(), true)
                                })
                            });
                            let id = id.unwrap();
                            assert!(has(repo, &id), "writer {writer} round {round}: {id}");
                            let expected = with_backend(Choice::Subprocess, || {
                                repo.hash_object("blob", content.as_bytes(), false)
                            });
                            assert_eq!(expected.unwrap(), id);
                            by_library += taken
                                .iter()
                                .filter(|(_, route)| *route == Route::Library)
                                .count();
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
        // A pack that is being written sends a call to `git`; most are not.
        assert!(answered > 0, "{format}: the library wrote nothing");
        let state = snapshot(&repo).state;
        let left: Vec<_> = state
            .iter()
            .filter(|(_, what)| *what == "left over")
            .collect();
        assert!(left.is_empty(), "{format}: {left:?}");
        fsck(&repo);
    }
}

/// What would keep the library from reading an object back is looked for
/// before it writes: beside an index over several packs, which it does
/// not read, the write is the one of `git`.
#[test]
fn a_store_the_library_does_not_read_leaves_the_write_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let twin = Twin::of(&lab, "indexed", Form::Packed);
        for repo in twin.both() {
            git(repo, ["multi-pack-index", "write"]);
        }
        let written = agree_written(&twin, Expect::Git("multi-pack index"), |repo| {
            repo.write_blob(b"beside an index of packs\n")
        });
        written.unwrap();
    }
}
