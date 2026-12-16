//! Object reads: kinds, blob batches and objects as stored.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::error::Error;
use crate::git::Start;

const MISSING: &str = "the library does not find the object";
const OTHER_FORMAT: &str = "object id of the other format";
const NOT_A_BLOB: &str = "the object is not a blob";

/// `expect`: the reason names the case for the reader of the test.
pub(super) fn or_doubt(expect: Expect, _case: &'static str) -> Expect {
    expect
}

pub(super) fn owned(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

/// An id no object has, of the length of `like`.
pub(super) fn absent(like: &str) -> String {
    "1234567890".repeat(7)[..like.len()].to_owned()
}

/// A well-formed id of the object format the repository does not use.
pub(super) fn other_format(like: &str) -> String {
    "a".repeat(if like.len() == 40 { 64 } else { 40 })
}

pub(super) fn has(repo: &GitRepo, id: &str) -> bool {
    repo.run_unchecked(["--no-replace-objects", "cat-file", "-e", id])
        .unwrap()
        .success()
}

/// Whether `git` works there at all: not with an extension it does not
/// know, and in a bare repository only if the configuration of whoever runs
/// the tests lets it.
pub(super) fn usable(repo: &GitRepo) -> bool {
    repo.run_unchecked(["rev-parse", "--git-dir"])
        .unwrap()
        .success()
}

fn stored(repo: &GitRepo, kind: &str, id: &str) -> Vec<u8> {
    repo.run_bytes(["--no-replace-objects", "cat-file", kind, id], None)
        .unwrap()
        .stdout
}

pub(super) fn write_blob(repo: &GitRepo, content: &[u8]) -> String {
    let write = ["hash-object", "-w", "--no-filters", "--stdin"];
    git_fed(repo, &write, content)
}

/// Makes the blobs reachable from `refs/heads/<branch>`, so that no `gc`
/// prunes them.
pub(super) fn keep(repo: &GitRepo, branch: &str, blobs: &[String]) -> String {
    let mut listing = String::new();
    for (index, id) in blobs.iter().enumerate() {
        listing.push_str(&format!("100644 blob {id}\tfile-{index:04}\n"));
    }
    let tree = git_fed(repo, &["mktree"], listing.as_bytes());
    let commit = git_fed(repo, &["commit-tree", &tree, "-m", branch], b"");
    git(
        repo,
        ["update-ref", &format!("refs/heads/{branch}"), &commit],
    );
    commit
}

fn loose_path(repo: &GitRepo, id: &str) -> PathBuf {
    repo.root.join(".git/objects").join(&id[..2]).join(&id[2..])
}

fn count(repo: &GitRepo, field: &str) -> u64 {
    let listing = git(repo, ["count-objects", "-v"]);
    let line = listing
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{field}: ")));
    line.unwrap().parse().unwrap()
}

fn digest(content: &[u8]) -> u64 {
    content.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Each blob as it was handed over: id, length and a digest of the content.
type Seen = Vec<(String, usize, u64)>;

/// What `visit_blobs` hands over before it ends, and how it ends. The
/// callback fails instead of taking the blob with index `fail_at`.
fn visits(
    repo: &dyn Queries,
    ids: &[String],
    fail_at: Option<usize>,
) -> Result<(Seen, std::result::Result<(), String>)> {
    let mut seen = Seen::new();
    let result = repo.visit_blobs(ids, &mut |id, content| {
        if fail_at == Some(seen.len()) {
            return Err(Error::message("the visitor stops here"));
        }
        seen.push((id.to_owned(), content.len(), digest(content)));
        Ok(())
    });
    Ok((seen, result.map_err(|error| untraced(&error.to_string()))))
}

fn seen_of(blobs: &[(String, Vec<u8>)]) -> Seen {
    blobs
        .iter()
        .map(|(id, content)| (id.clone(), content.len(), digest(content)))
        .collect()
}

#[test]
fn object_kinds_agree_in_every_shape() {
    if !alone!() {
        return;
    }
    const KINDS: [(&str, &str); 6] = [
        ("merge", "commit"),
        ("tree", "tree"),
        ("blob", "blob"),
        ("v1", "tag"),
        ("v2", "tag"),
        ("empty-tree", "tree"),
    ];
    for format in FORMATS {
        let lab = Lab::new(format);
        let absent = absent(lab.id("merge"));
        let other = other_format(lab.id("merge"));
        for shape in lab.shapes() {
            let at = format!("{format} {}", shape.name);
            let repo = &shape.repo;
            let usable = usable(repo);
            let missing = or_doubt(shape.expect, MISSING);
            let kinds = |ids: &[&str], expect| {
                let ids = owned(ids);
                let answer = agree(repo, expect, |repo| repo.object_types(&ids));
                assert_eq!(answer.is_ok(), usable, "{at}: {answer:?}");
                answer.unwrap_or_default()
            };

            let mut present = Vec::new();
            for (name, kind) in KINDS {
                let id = lab.id(name);
                let found = has(repo, id);
                let expect = if found { shape.expect } else { missing };
                let answer = kinds(&[id], expect);
                if usable {
                    let expected = found.then(|| kind.to_owned());
                    assert_eq!(answer[id], expected, "{at} {name}");
                }
                if found {
                    present.push((id, kind));
                }
            }
            if let Some((first, _)) = present.first().copied() {
                let upper = first.to_ascii_uppercase();
                let mut ids: Vec<&str> = present.iter().map(|(id, _)| *id).collect();
                ids.extend([first, upper.as_str()]);
                let answer = kinds(&ids, shape.expect);
                assert_eq!(answer.len(), present.len() + 1, "{at}");
                assert_eq!(answer[&upper], answer[first], "{at}");
                for (id, kind) in &present {
                    assert_eq!(answer[*id].as_deref(), Some(*kind), "{at} {id}");
                }
                let mixed = kinds(&[first, &absent], missing);
                if usable {
                    assert_eq!(mixed[first], answer[first], "{at}");
                    assert_eq!(mixed[&absent], None, "{at}");
                }
            }
            for (id, expect) in [
                (&absent, missing),
                (&other, or_doubt(shape.expect, OTHER_FORMAT)),
            ] {
                let answer = kinds(&[id], expect);
                if usable {
                    assert_eq!(answer[id], None, "{at} {id}");
                }
            }

            let commit = lab.id("merge");
            let found = has(repo, commit);
            let expect = if found { shape.expect } else { missing };
            let answer = agree(repo, expect, |repo| repo.has_commit(commit));
            if usable {
                assert_eq!(answer, Ok(found), "{at}");
            }
            let answer = agree(repo, missing, |repo| repo.has_commit(&absent));
            if usable {
                assert_eq!(answer, Ok(false), "{at}");
            }
            let blob = lab.id("blob");
            if has(repo, blob) {
                let answer = agree(repo, shape.expect, |repo| repo.has_commit(blob));
                let refusal = format!("Git object {blob} is a blob, not a commit");
                assert_eq!(answer, Err(refusal), "{at}");
            }
            for name in ["HEAD", &commit[..12], "refs/heads/main"] {
                let answer = agree(repo, Expect::Own, |repo| repo.has_commit(name));
                assert_eq!(
                    answer,
                    Err(format!("invalid Git object ID {name:?}")),
                    "{at}"
                );
            }
        }
        let nothing = agree(&lab.repo, Expect::Own, |repo| repo.object_types(&[]));
        assert!(nothing.unwrap().is_empty());
    }
}

/// Git knows the empty tree without storing it and the library does too;
/// the empty blob is an object like any other.
#[test]
fn an_object_that_is_not_stored_is_read_in_process() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let directory = tempfile::tempdir().unwrap();
        let repo = init(directory.path(), format);
        let empty_tree = git_fed(&repo, &["hash-object", "-t", "tree", "--stdin"], b"");
        let empty_blob = git_fed(&repo, &["hash-object", "--stdin"], b"");
        assert_eq!(count(&repo, "count"), 0);
        assert_eq!(count(&repo, "in-pack"), 0);

        let kinds = |id: &String, expect| {
            agree(&repo, expect, |repo| {
                repo.object_types(std::slice::from_ref(id))
            })
            .unwrap()
            .remove(id)
            .unwrap()
        };
        let missing = Expect::Same;
        assert_eq!(
            kinds(&empty_tree, Expect::Same).as_deref(),
            Some("tree"),
            "{format}"
        );
        assert_eq!(kinds(&empty_blob, missing), None, "{format}");
        let body = agree(&repo, Expect::Same, |repo| {
            repo.unreplaced_object(&empty_tree)
        });
        assert_eq!(body, Ok(("tree".to_owned(), Vec::new())), "{format}");
        let read = agree(&repo, missing, |repo| {
            repo.read_blobs(std::slice::from_ref(&empty_blob))
        });
        assert_eq!(
            read,
            Err(format!("Git object {empty_blob} is missing locally")),
            "{format}"
        );
        let stored = agree(&repo, missing, |repo| repo.unreplaced_object(&empty_blob));
        assert_eq!(
            stored,
            Err(format!("Git object {empty_blob} is missing locally")),
            "{format}"
        );
    }
}

/// [`agree`] for a case where the test does not say beforehand whether
/// the program answers as `git` does.
pub(super) fn same<T: PartialEq + Debug>(
    repo: &GitRepo,
    _at: &str,
    query: impl Fn(&dyn Queries) -> Result<T>,
) -> std::result::Result<T, String> {
    agree(repo, Expect::Same, query)
}

/// The library has not been compared with Git on a multi-pack index.
#[test]
fn a_multi_pack_index_is_read_in_process() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("multi-pack-index");
        git(&repo, ["repack", "-a", "-d", "-q"]);
        let blob = write_blob(&repo, b"in a second pack\n");
        keep(&repo, "second", std::slice::from_ref(&blob));
        git(&repo, ["repack", "-d", "-q"]);
        git(&repo, ["multi-pack-index", "write"]);
        assert_eq!(count(&repo, "packs"), 2);
        let doubt = Expect::Same;
        let ids = owned(&[&blob, lab.id("blob")]);
        let read = agree(&repo, doubt, |repo| repo.read_blobs(&ids)).unwrap();
        assert_eq!(read[&blob], b"in a second pack\n", "{format}");
        let kinds = agree(&repo, doubt, |repo| repo.object_types(&ids)).unwrap();
        assert_eq!(kinds[&blob].as_deref(), Some("blob"), "{format}");
        let stored = agree(&repo, doubt, |repo| repo.unreplaced_object(&blob));
        assert_eq!(stored.unwrap().1, b"in a second pack\n", "{format}");
    }
}

#[test]
fn blob_reads_agree_in_every_shape() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let contents: [(&str, &[u8]); 3] = [
            ("blob", b"content\n"),
            ("binary-blob", b"\x00binary\xff\n"),
            ("link-blob", b"top.txt"),
        ];
        let absent = absent(lab.id("blob"));
        let other = other_format(lab.id("blob"));
        for shape in lab.shapes() {
            let at = format!("{format} {}", shape.name);
            let repo = &shape.repo;
            let present = contents.iter().all(|(name, _)| has(repo, lab.id(name)));
            let expect = if present {
                shape.expect
            } else {
                or_doubt(shape.expect, MISSING)
            };
            let upper = lab.id("blob").to_ascii_uppercase();
            let mut ids: Vec<String> = contents
                .iter()
                .map(|(name, _)| lab.id(name).to_owned())
                .collect();
            ids.extend([lab.id("binary-blob").to_owned(), upper.clone()]);
            let read = agree(repo, expect, |repo| repo.read_blobs(&ids));
            assert_eq!(read.is_ok(), present, "{at}: {read:?}");
            if let Ok(read) = read {
                // The blob asked for in upper case comes under the id Git
                // prints, which is the one already there.
                assert_eq!(read.len(), 3, "{at}");
                for (name, content) in contents {
                    assert_eq!(read[lab.id(name)], content, "{at} {name}");
                }
                let seen = agree(repo, expect, |repo| visits(repo, &ids, None)).unwrap();
                let order = ["blob", "binary-blob", "link-blob", "blob"];
                let order: Vec<&str> = order.iter().map(|name| lab.id(name)).collect();
                let visited: Vec<&str> = seen.0.iter().map(|(id, ..)| id.as_str()).collect();
                assert_eq!(visited, order, "{at}");
                assert_eq!(seen.1, Ok(()), "{at}");

                let binary = lab.id("binary-blob");
                let text = agree(repo, expect, |repo| repo.blob_text(binary));
                assert_eq!(text.as_deref(), Ok("\0binary\u{fffd}\n"), "{at}");
            }
            for (id, doubt) in [(&absent, MISSING), (&other, OTHER_FORMAT)] {
                let ids = owned(&[lab.id("blob"), id, lab.id("link-blob")]);
                let expect = or_doubt(shape.expect, doubt);
                let read = agree(repo, expect, |repo| repo.read_blobs(&ids));
                if present {
                    assert_eq!(
                        read,
                        Err(format!("Git object {id} is missing locally")),
                        "{at}"
                    );
                }
            }
            let invalid = owned(&[lab.id("blob"), "HEAD"]);
            let read = agree(repo, Expect::Own, |repo| repo.read_blobs(&invalid));
            assert_eq!(
                read,
                Err("invalid Git blob object ID \"HEAD\"".to_owned()),
                "{at}"
            );
        }
        let nothing = agree(&lab.repo, Expect::Own, |repo| repo.read_blobs(&[]));
        assert!(nothing.unwrap().is_empty());
    }
}

/// 1001 small blobs, an empty one, a binary one and one of 5 MiB, loose in
/// one repository and packed in the other.
fn blob_store(lab: &Lab) -> ([GitRepo; 2], Vec<(String, Vec<u8>)>) {
    let repo = lab.copy("blobs");
    let files = lab.path("blob-files");
    fs::create_dir(&files).unwrap();
    let mut contents: Vec<Vec<u8>> = (0..1001)
        .map(|index| format!("blob {index}\n").into_bytes())
        .collect();
    contents.push(Vec::new());
    contents.push(b"\x00\xff\xfe binary \r\n\x00".to_vec());
    let mut state = 0x9e37_79b9_u32;
    let large = (0..5 * 1024 * 1024).map(|_| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    });
    contents.push(large.collect());
    let mut paths = String::new();
    for (index, content) in contents.iter().enumerate() {
        let path = files.join(index.to_string());
        fs::write(&path, content).unwrap();
        paths.push_str(text(&path));
        paths.push('\n');
    }
    let write = ["hash-object", "-w", "--no-filters", "--stdin-paths"];
    let ids = git_fed(&repo, &write, paths.as_bytes());
    let ids: Vec<String> = ids.lines().map(str::to_owned).collect();
    assert_eq!(ids.len(), contents.len());
    keep(&repo, "blobs", &ids);
    let packed = lab.copy_of(&repo, "blobs-packed");
    git(&packed, ["gc", "-q", "--prune=now"]);
    assert_eq!(count(&packed, "count"), 0);
    assert!(count(&repo, "count") > 1000);
    ([repo, packed], ids.into_iter().zip(contents).collect())
}

#[test]
fn blob_batches_agree_loose_and_packed() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (repos, blobs) = blob_store(&lab);
        let all: Vec<String> = blobs.iter().map(|(id, _)| id.clone()).collect();
        let absent = absent(&all[0]);
        let other = other_format(&all[0]);
        let tree = lab.id("tree").to_owned();
        for (repo, state) in repos.iter().zip(["loose", "packed"]) {
            let at = format!("{format} {state}");
            let library = Expect::Same;

            let mut ids = all.clone();
            ids.extend([all[7].clone(), all[1003].to_ascii_uppercase()]);
            let read = agree(repo, library, |repo| repo.read_blobs(&ids)).unwrap();
            assert_eq!(read.len(), blobs.len(), "{at}");
            for (id, content) in &blobs {
                assert!(read[id] == *content, "{at} {id}");
            }
            let (seen, end) = agree(repo, library, |repo| visits(repo, &ids, None)).unwrap();
            assert_eq!(end, Ok(()), "{at}");
            let mut expected = seen_of(&blobs);
            expected.push(expected[1003].clone());
            assert!(seen == expected, "{at}");

            let some = &blobs[..50];
            for (stranger, doubt) in [
                (&absent, MISSING),
                (&other, OTHER_FORMAT),
                (&tree, NOT_A_BLOB),
            ] {
                for position in [0, 25, 50] {
                    let mut ids: Vec<String> = all[..50].to_vec();
                    ids.insert(position, stranger.clone());
                    // The words for an object that is no blob are the
                    // program's own.
                    let expect = match doubt {
                        NOT_A_BLOB => Expect::Own,
                        _ => or_doubt(library, doubt),
                    };
                    let (seen, end) = agree(repo, expect, |repo| visits(repo, &ids, None)).unwrap();
                    assert_eq!(seen, seen_of(&some[..position]), "{at} {position}");
                    let unique: BTreeSet<&String> = seen.iter().map(|(id, ..)| id).collect();
                    assert_eq!(unique.len(), seen.len(), "{at} {position}");
                    let end = end.unwrap_err();
                    if doubt == NOT_A_BLOB {
                        let start = format!("Git object {tree} is a tree, not a blob");
                        assert!(end.starts_with(&start), "{at}: {end}");
                    } else {
                        let missing = format!("Git object {stranger} is missing locally");
                        assert_eq!(end, missing, "{at} {position}");
                    }
                }
            }

            let ids = &all[..50];
            let (seen, end) = agree(repo, library, |repo| visits(repo, ids, Some(2))).unwrap();
            assert_eq!(seen, seen_of(&some[..2]), "{at}");
            assert_eq!(end, Err("the visitor stops here".to_owned()), "{at}");
            // The library has handed over two blobs when it meets the
            // stranger; the visitor then fails at the first one from Git.
            let mut ids = all[..50].to_vec();
            ids.insert(2, absent.clone());
            ids.swap(2, 3);
            let expect = or_doubt(library, MISSING);
            let (seen, end) = agree(repo, expect, |repo| visits(repo, &ids, Some(3))).unwrap();
            assert_eq!(seen, seen_of(&some[..3]), "{at}");
            assert_eq!(
                end,
                Err(format!("Git object {absent} is missing locally")),
                "{at}"
            );

            let binary = &blobs[1002];
            let text = agree(repo, library, |repo| repo.blob_text(&binary.0)).unwrap();
            assert_eq!(text, String::from_utf8_lossy(&binary.1), "{at}");
            assert!(text.contains('\u{fffd}'), "{at}");
            let empty = agree(repo, library, |repo| repo.blob_text(&blobs[1001].0));
            assert_eq!(empty.as_deref(), Ok(""), "{at}");
        }
    }
}

#[test]
fn objects_as_stored_agree_in_every_shape() {
    if !alone!() {
        return;
    }
    const KINDS: [(&str, &str); 7] = [
        ("merge", "commit"),
        ("third", "commit"),
        ("tree", "tree"),
        ("blob", "blob"),
        ("binary-blob", "blob"),
        ("v1", "tag"),
        ("v2", "tag"),
    ];
    for format in FORMATS {
        let lab = Lab::new(format);
        let absent = absent(lab.id("merge"));
        let other = other_format(lab.id("merge"));
        for shape in lab.shapes() {
            let at = format!("{format} {}", shape.name);
            let repo = &shape.repo;
            let missing = or_doubt(shape.unreplaced, MISSING);
            for (name, kind) in KINDS {
                let id = lab.id(name);
                let found = has(repo, id);
                let expect = if found { shape.unreplaced } else { missing };
                let answer = agree(repo, expect, |repo| repo.unreplaced_object(id));
                if found {
                    let body = stored(&lab.repo, kind, id);
                    assert_eq!(answer, Ok((kind.to_owned(), body)), "{at} {name}");
                    let upper = id.to_ascii_uppercase();
                    let same = agree(repo, expect, |repo| repo.unreplaced_object(&upper));
                    assert_eq!(same, answer, "{at} {name}");
                } else if usable(repo) {
                    let refusal = format!("Git object {id} is missing locally");
                    assert_eq!(answer, Err(refusal), "{at} {name}");
                }
            }
            for (id, expect) in [
                (&absent, missing),
                (&other, or_doubt(shape.unreplaced, OTHER_FORMAT)),
            ] {
                let answer = agree(repo, expect, |repo| repo.unreplaced_object(id));
                if usable(repo) {
                    let refusal = format!("Git object {id} is missing locally");
                    assert_eq!(answer, Err(refusal), "{at}");
                }
            }
            let answer = agree(repo, Expect::Own, |repo| repo.unreplaced_object("HEAD"));
            assert_eq!(
                answer,
                Err("invalid Git object ID \"HEAD\"".to_owned()),
                "{at}"
            );
        }
    }
}

/// With a replace ref the library answers only for objects as stored; what
/// Git shows in place of an object is Git's to say.
#[test]
fn replaced_objects_are_read_as_stored_or_as_shown() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("replaced");
        let (third, second) = (lab.id("third"), lab.id("second"));
        let (blob, binary) = (lab.id("blob"), lab.id("binary-blob"));
        let tag = lab.id("v1");
        git(&repo, ["replace", third, second]);
        git(&repo, ["replace", blob, binary]);
        // Not `v2`: it is a tag of `v1`, and Git would follow the two forever.
        git(&repo, ["replace", tag, lab.id("tree-tag")]);
        let library = Expect::Same;
        let replaced = or_doubt(library, "replace refs");
        for packed in [false, true] {
            let at = format!("{format} packed: {packed}");
            if packed {
                git(&repo, ["gc", "-q", "--prune=now"]);
                git(&repo, ["pack-refs", "--all", "--prune"]);
                assert_eq!(count(&repo, "count"), 0);
            }
            for (id, kind) in [(third, "commit"), (blob, "blob"), (tag, "tag")] {
                let answer = agree(&repo, library, |repo| repo.unreplaced_object(id));
                let body = stored(&lab.repo, kind, id);
                assert_eq!(answer, Ok((kind.to_owned(), body)), "{at} {kind}");
            }
            let original = agree(&repo, library, |repo| repo.unreplaced_object(blob));
            assert_eq!(original.unwrap().1, b"content\n", "{at}");

            let ids = owned(&[blob, binary]);
            let read = agree(&repo, replaced, |repo| repo.read_blobs(&ids)).unwrap();
            assert_eq!(read[blob], b"\x00binary\xff\n", "{at}");
            assert_eq!(read[binary], b"\x00binary\xff\n", "{at}");
            let ids = owned(&[third, blob, tag]);
            let kinds = agree(&repo, replaced, |repo| repo.object_types(&ids)).unwrap();
            assert_eq!(kinds[third].as_deref(), Some("commit"), "{at}");
            assert_eq!(kinds[blob].as_deref(), Some("blob"), "{at}");
            assert_eq!(kinds[tag].as_deref(), Some("tag"), "{at}");
            let commit = agree(&repo, replaced, |repo| repo.has_commit(third));
            assert_eq!(commit, Ok(true), "{at}");
        }
    }
}

/// A replacement that is replaced again is followed to its end, as `git`
/// follows it, by every read through replace refs: of blobs, trees and
/// commits, and of the histories they make. Four replacements in a row end
/// where the last points; a fifth, two that come back to each other and one
/// that replaces itself are past what `git` follows, and it refuses to read
/// through them, also where a walk or a listing comes to them from another
/// object, while every other object reads as before. A listing of objects
/// does not read the files it lists, and lists those too.
#[test]
fn chained_replacements_are_followed_as_git_follows_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("chained");
        let tree_of = |commit: &str| git(&lab.repo, ["rev-parse", &format!("{commit}^{{tree}}")]);
        let (first_tree, second_tree) = (tree_of(lab.id("first")), tree_of(lab.id("second")));
        let blobs: Vec<String> = (0..10)
            .map(|n| write_blob(&repo, format!("link {n}\n").as_bytes()))
            .collect();
        let kept = keep(&repo, "chained", &blobs);
        let replace = |from: &str, to: &str| {
            git(&repo, ["update-ref", &format!("refs/replace/{from}"), to]);
        };
        let (blob, binary, link) = (lab.id("blob"), lab.id("binary-blob"), lab.id("link-blob"));
        let (first, second, third) = (lab.id("first"), lab.id("second"), lab.id("third"));
        // Two in a row of each kind.
        replace(blob, binary);
        replace(binary, link);
        replace(lab.id("tree"), &second_tree);
        replace(&second_tree, &first_tree);
        replace(third, second);
        replace(second, first);
        for pair in blobs[..5].windows(2) {
            replace(&pair[0], &pair[1]);
        }
        replace(&blobs[5], &blobs[0]);
        replace(&blobs[6], &blobs[7]);
        replace(&blobs[7], &blobs[6]);
        replace(&blobs[9], &blobs[9]);
        // A commit whose parent, and a tree whose subtree, come back to
        // themselves. `git commit-tree` and `git mktree` check what they are
        // given through replace refs, so they are made before.
        let commit = |parents: &[&str], message: &str| {
            let mut args = vec!["commit-tree", first_tree.as_str(), "-m", message];
            for parent in parents {
                args.extend(["-p", parent]);
            }
            git_fed(&repo, &args, b"")
        };
        let (round, trip) = (commit(&[], "round"), commit(&[], "trip"));
        let child = commit(&[&round], "child");
        let tree = |listing: String| git_fed(&repo, &["mktree"], listing.as_bytes());
        let subtree = |n: usize| tree(format!("100644 blob {}\tfile\n", blobs[n]));
        let (left, right) = (subtree(0), subtree(8));
        let holder = tree(format!("040000 tree {left}\tsub\n"));
        let held = git_fed(&repo, &["commit-tree", &holder, "-m", "held"], b"");
        git(&repo, ["update-ref", "refs/heads/looped", &child]);
        git(&repo, ["update-ref", "refs/heads/held", &held]);
        for (from, to) in [
            (&round, &trip),
            (&trip, &round),
            (&left, &right),
            (&right, &left),
        ] {
            replace(from, to);
        }
        let main = "refs/heads/main";
        for packed in [false, true] {
            let at = format!("{format} packed: {packed}");
            if packed {
                // `git gc` itself refuses the chains past its limit.
                git(&repo, ["--no-replace-objects", "gc", "-q", "--prune=now"]);
                assert_eq!(count(&repo, "count"), 0, "{at}");
            }
            let ids = owned(&[blob, binary, link]);
            let read = agree(&repo, Expect::Same, |repo| repo.read_blobs(&ids));
            let read = read.unwrap_or_else(|error| panic!("{at}: {error}"));
            assert_eq!(read[blob], b"top.txt", "{at}");
            let objects = owned(&[blob, lab.id("tree"), third, lab.id("merge")]);
            let kinds = agree(&repo, Expect::Same, |repo| repo.object_types(&objects));
            assert!(kinds.is_ok(), "{at}: {kinds:?}");
            let paths = owned(&["top.txt", "d/file.txt", "d", "bin", "absent"]);
            let entries = agree(&repo, Expect::Same, |repo| repo.tree_entries(main, &paths));
            assert!(entries.is_ok(), "{at}: {entries:?}");
            let listing = agree(&repo, Expect::Same, |repo| {
                repo.list_tree(main, &[], true, true)
            });
            assert!(listing.is_ok(), "{at}: {listing:?}");
            let revisions = owned(&[third, lab.id("merge")]);
            let peeled = agree(&repo, Expect::Same, |repo| repo.peel(&revisions, true));
            assert!(peeled.is_ok(), "{at}: {peeled:?}");
            let message = agree(&repo, Expect::Same, |repo| repo.commit_message(third));
            assert_eq!(message.as_deref().map(str::trim), Ok("first"), "{at}");
            // `third` reads as `first`, which has no parent.
            let descends = agree(&repo, Expect::Same, |repo| repo.is_ancestor(first, third));
            assert_eq!(descends, Ok(false), "{at}");
            let bases = agree(&repo, Expect::Same, |repo| {
                repo.merge_bases(third, lab.id("side"))
            });
            assert!(bases.is_ok(), "{at}: {bases:?}");
            let walked = agree(&repo, Expect::Same, |repo| repo.range(&[main], &[]));
            assert!(walked.is_ok(), "{at}: {walked:?}");
            let changed = agree(&repo, Expect::Same, |repo| repo.changed_paths(first, main));
            assert!(changed.is_ok(), "{at}: {changed:?}");

            let one = |at_blob: usize| owned(&[blobs[at_blob].as_str()]);
            let read = |ids: &[String]| agree(&repo, Expect::Same, |repo| repo.read_blobs(ids));
            let four = read(&one(0)).unwrap_or_else(|error| panic!("{at}: {error}"));
            assert_eq!(four[blobs[0].as_str()], b"link 4\n", "{at}");
            let alone = read(&one(8)).unwrap_or_else(|error| panic!("{at}: {error}"));
            assert_eq!(alone[blobs[8].as_str()], b"link 8\n", "{at}");
            // `git rev-list --objects` looks for the files it lists as
            // stored, without their replace refs: those past the limit too.
            let listed = agree(&repo, Expect::Same, |repo| {
                repo.new_objects(&[Start::Commit(&kept)], &[])
            });
            assert_eq!(listed.map(|objects| objects.len()), Ok(12), "{at}");
            let looped = agree(&repo, Expect::Same, |repo| {
                repo.range(&[child.as_str()], &[])
            });
            assert!(looped.is_err(), "{at}: {looped:?}");
            let holding = agree(&repo, Expect::Same, |repo| {
                repo.list_tree(&holder, &[], true, false)
            });
            assert!(holding.is_err(), "{at}: {holding:?}");
            for past in [5, 6, 7, 9] {
                assert!(read(&one(past)).is_err(), "{at} {past}");
                let kinds = agree(&repo, Expect::Same, |repo| repo.object_types(&one(past)));
                assert!(kinds.is_err(), "{at} {past}: {kinds:?}");
            }
        }
    }
}

/// A file that an object listing names is looked for as `git rev-list
/// --objects` looks for it: as stored, without its replace refs. One that is
/// stored is listed though its replacement is not stored, and one that is
/// not stored fails the listing though its replacement is stored.
#[test]
fn listed_files_are_looked_for_without_replace_refs() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("listed");
        let (stored, other) = (
            write_blob(&repo, b"stored\n"),
            write_blob(&repo, b"other\n"),
        );
        let gone = absent(&stored);
        let missing = git_fed(&repo, &["hash-object", "--stdin"], b"never written\n");
        // `git update-ref` writes no ref to an object that is not stored.
        let replaced = repo.root.join(".git/refs/replace");
        fs::create_dir_all(&replaced).unwrap();
        fs::write(replaced.join(&stored), format!("{gone}\n")).unwrap();
        git(
            &repo,
            ["update-ref", &format!("refs/replace/{missing}"), &other],
        );
        for (file, listed) in [(&stored, true), (&missing, false)] {
            let listing = format!("100644 blob {file}\tfile\n");
            let tree = git_fed(&repo, &["mktree", "--missing"], listing.as_bytes());
            let found = agree(&repo, Expect::Same, |repo| {
                repo.new_objects(&[Start::Tree(&tree)], &[])
            });
            assert_eq!(found.is_ok(), listed, "{format} {file}: {found:?}");
        }
    }
}

/// Every write is made by a `git` process after the handle exists, and has
/// to be seen by the next read.
#[test]
fn object_reads_see_what_git_wrote_since() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("fresh");
        let library = Expect::Same;
        let missing = or_doubt(library, MISSING);
        let read = |id: &str, content: &[u8], step: &str| {
            let ids = owned(&[id]);
            let blobs = agree(&repo, library, |repo| repo.read_blobs(&ids)).unwrap();
            assert_eq!(blobs[id], content, "{format} {step}");
            let kinds = agree(&repo, library, |repo| repo.object_types(&ids)).unwrap();
            assert_eq!(kinds[id].as_deref(), Some("blob"), "{format} {step}");
            let stored = agree(&repo, library, |repo| repo.unreplaced_object(id));
            let expected = ("blob".to_owned(), content.to_vec());
            assert_eq!(stored, Ok(expected), "{format} {step}");
        };
        let commit_exists = |id: &str, expect, expected: bool, step: &str| {
            let answer = agree(&repo, expect, |repo| repo.has_commit(id));
            assert_eq!(answer, Ok(expected), "{format} {step}");
        };

        let old = lab.id("blob");
        read(old, b"content\n", "at the start");

        let new = write_blob(&repo, b"written after the first read\n");
        read(&new, b"written after the first read\n", "new loose blob");

        let commit = keep(&repo, "kept", std::slice::from_ref(&new));
        commit_exists(&commit, library, true, "new commit");

        git(&repo, ["repack", "-a", "-d", "-q"]);
        git(&repo, ["prune-packed", "-q"]);
        assert_eq!(count(&repo, "count"), 0);
        assert_eq!(count(&repo, "packs"), 1);
        read(old, b"content\n", "repacked, read before");
        read(&new, b"written after the first read\n", "repacked");
        read(lab.id("link-blob"), b"top.txt", "repacked, never read");
        commit_exists(&commit, library, true, "repacked");

        let pair = [
            write_blob(&repo, b"second pack, one\n"),
            write_blob(&repo, b"second pack, two\n"),
        ];
        keep(&repo, "second-pack", &pair);
        let pack = repo.root.join(".git/objects/pack/pack");
        let input = format!("{}\n{}\n", pair[0], pair[1]);
        git_fed(
            &repo,
            &["pack-objects", "-q", text(&pack)],
            input.as_bytes(),
        );
        git(&repo, ["prune-packed", "-q"]);
        assert_eq!(count(&repo, "packs"), 2);
        assert!(!loose_path(&repo, &pair[0]).exists());
        read(&pair[0], b"second pack, one\n", "second pack");
        read(&pair[1], b"second pack, two\n", "second pack");
        read(old, b"content\n", "second pack, first pack");

        git(&repo, ["gc", "-q", "--prune=now"]);
        assert_eq!(count(&repo, "count"), 0);
        assert_eq!(count(&repo, "packs"), 1);
        read(old, b"content\n", "after gc");
        read(&new, b"written after the first read\n", "after gc");
        read(&pair[1], b"second pack, two\n", "after gc");
        commit_exists(&commit, library, true, "after gc");

        let loose = write_blob(&repo, b"nothing refers to this\n");
        read(&loose, b"nothing refers to this\n", "unreachable");
        git(&repo, ["gc", "-q", "--prune=now"]);
        assert!(!has(&repo, &loose));
        let ids = owned(&[&loose]);
        let gone = agree(&repo, missing, |repo| repo.read_blobs(&ids));
        let refusal = format!("Git object {loose} is missing locally");
        assert_eq!(gone, Err(refusal.clone()), "{format}");
        let gone = agree(&repo, missing, |repo| repo.object_types(&ids)).unwrap();
        assert_eq!(gone[&loose], None, "{format}");
        let gone = agree(&repo, missing, |repo| repo.unreplaced_object(&loose));
        assert_eq!(gone, Err(refusal), "{format}");
        commit_exists(&loose, missing, false, "pruned");

        // The store is rewritten while a batch is being handed over: each
        // run makes a commit, so that `gc` writes a pack it has not written
        // before and removes the one being read.
        let many: Vec<(String, Vec<u8>)> = (0..50)
            .map(|index| {
                let content = format!("handed over {index}\n").into_bytes();
                (write_blob(&repo, &content), content)
            })
            .collect();
        let ids: Vec<String> = many.iter().map(|(id, _)| id.clone()).collect();
        keep(&repo, "many", &ids);
        let rounds = Cell::new(0);
        let tree = lab.id("tree");
        let (seen, end) = agree(&repo, library, |asked| {
            let repo = &repo;
            let mut seen = Seen::new();
            let result = asked.visit_blobs(&ids, &mut |id, content| {
                seen.push((id.to_owned(), content.len(), digest(content)));
                if seen.len() == 1 {
                    rounds.set(rounds.get() + 1);
                    let message = format!("round {}", rounds.get());
                    let commit = git_fed(repo, &["commit-tree", tree, "-m", &message], b"");
                    git(repo, ["update-ref", "refs/heads/churn", &commit]);
                    let packs = repo.root.join(".git/objects/pack");
                    let before = pack_names(&packs, "pack");
                    git(repo, ["gc", "-q", "--prune=now"]);
                    let after = pack_names(&packs, "pack");
                    assert!(before.is_disjoint(&after), "{before:?} {after:?}");
                    assert_eq!(count(repo, "count"), 0);
                }
                Ok(())
            });
            Ok((seen, result.map_err(|error| error.to_string())))
        })
        .unwrap();
        assert_eq!(rounds.get(), 2, "{format}");
        assert_eq!(end, Ok(()), "{format}");
        assert_eq!(seen, seen_of(&many), "{format}");

        let donor = init(&lab.path("donor"), format);
        let donated = keep(&donor, "main", &[write_blob(&donor, b"from elsewhere\n")]);
        commit_exists(&donated, missing, false, "before the fetch");
        let fetch = ["fetch", "-q", "--no-tags", text(&donor.root)];
        repo.run(
            fetch
                .into_iter()
                .chain(["refs/heads/main:refs/heads/donated"]),
        )
        .unwrap();
        commit_exists(&donated, library, true, "after the fetch");
    }
}

fn pack_names(directory: &Path, extension: &str) -> BTreeSet<String> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| {
            name.rsplit_once('.')
                .is_some_and(|(_, end)| end == extension)
        })
        .collect()
}

/// One handle shared by reader threads, each of which asks the library,
/// while `git` processes add commits and rewrite the packs.
#[test]
fn threads_read_through_one_handle_while_git_rewrites_the_store() {
    let name = "threads_read_through_one_handle_while_git_rewrites_the_store";
    if !rerun_apart_with(module_path!(), name, &[&[]]) {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = &lab.copy("threads");
        let blobs = owned(&[lab.id("blob"), lab.id("binary-blob"), lab.id("link-blob")]);
        let contents: [&[u8]; 3] = [b"content\n", b"\x00binary\xff\n", b"top.txt"];
        let objects = [("merge", "commit"), ("tree", "tree"), ("v2", "tag")];
        let kinds = owned(&objects.map(|(name, _)| lab.id(name)));
        let bodies = objects.map(|(name, kind)| stored(repo, kind, lab.id(name)));
        let done = AtomicBool::new(false);

        let answered = std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                let mut parent = lab.id("merge").to_owned();
                for round in 0..20 {
                    let message = format!("round {round}");
                    let commit = ["commit-tree", lab.id("tree"), "-p", &parent, "-m", &message];
                    parent = git_fed(repo, &commit, b"");
                    git(repo, ["update-ref", "refs/heads/churn", &parent]);
                    git(repo, ["repack", "-a", "-d", "-q"]);
                    git(repo, ["gc", "-q", "--prune=now"]);
                }
                done.store(true, Ordering::Relaxed);
                parent
            });
            let readers: Vec<_> = (0..8)
                .map(|reader| {
                    let (blobs, kinds, bodies) = (&blobs, &kinds, &bodies);
                    let done = &done;
                    scope.spawn(move || {
                        let read = |call: usize| match (call + reader) % 3 {
                            0 => {
                                let read = repo.read_blobs(blobs).unwrap();
                                for (id, content) in blobs.iter().zip(contents) {
                                    assert_eq!(read[id], content);
                                }
                            }
                            1 => {
                                let found = repo.object_types(kinds).unwrap();
                                for (id, (_, kind)) in kinds.iter().zip(objects) {
                                    assert_eq!(found[id].as_deref(), Some(kind));
                                }
                            }
                            _ => {
                                let at = call % 3;
                                let found = repo.unreplaced_object(&kinds[at]).unwrap();
                                assert_eq!(found.0, objects[at].1);
                                assert_eq!(found.1, bodies[at]);
                            }
                        };
                        let mut call = 0;
                        while call < 200 || !done.load(Ordering::Relaxed) {
                            read(call);
                            call += 1;
                        }
                        call
                    })
                })
                .collect();
            let last = writer.join().unwrap();
            let answered: Vec<usize> = readers
                .into_iter()
                .map(|reader| reader.join().unwrap())
                .collect();
            assert!(repo.has_commit(&last).unwrap());
            answered
        });
        println!("{format}: queries per thread: {answered:?}");
        for queries in answered {
            assert!(queries >= 200, "{format}: {queries}");
        }
    }
}
