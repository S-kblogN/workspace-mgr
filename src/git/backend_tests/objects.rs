//! Object reads: kinds, blob batches and objects as stored.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::error::Error;

const MISSING: &str = "the library does not find the object";
const OTHER_FORMAT: &str = "object id of the other format";
const NOT_A_BLOB: &str = "the object is not a blob";
const LIBRARY_ERROR: &str = "the library reported an error";

/// `expect`, or `git` for this doubt where the library would have answered.
pub(super) fn or_doubt(expect: Expect, doubt: &'static str) -> Expect {
    match expect {
        Expect::Library => Expect::Git(doubt),
        other => other,
    }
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
    repo: &GitRepo,
    ids: &[String],
    fail_at: Option<usize>,
) -> Result<(Seen, std::result::Result<(), String>)> {
    let mut seen = Seen::new();
    let result = repo.visit_blobs(ids, |id, content| {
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
                let answer = agree(repo, Expect::Unrouted, |repo| repo.has_commit(name));
                assert_eq!(
                    answer,
                    Err(format!("invalid Git object ID {name:?}")),
                    "{at}"
                );
            }
        }
        let nothing = agree(&lab.repo, Expect::Unrouted, |repo| repo.object_types(&[]));
        assert!(nothing.unwrap().is_empty());
    }
}

/// Git knows the empty tree without storing it and the library does too;
/// the empty blob is an object like any other.
#[test]
fn an_object_that_is_not_stored_is_left_to_git() {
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
        let missing = Expect::Git(MISSING);
        assert_eq!(
            kinds(&empty_tree, Expect::Library).as_deref(),
            Some("tree"),
            "{format}"
        );
        assert_eq!(kinds(&empty_blob, missing), None, "{format}");
        let body = agree(&repo, Expect::Library, |repo| {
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

/// Both backends on the same repository, as [`agree`] runs them, for a case
/// where the test does not say who answers: the result and who did.
pub(super) fn same<T: PartialEq + Debug>(
    repo: &GitRepo,
    at: &str,
    query: impl Fn(&GitRepo) -> Result<T>,
) -> (std::result::Result<T, String>, Vec<Route>) {
    let text = |result: Result<T>| result.map_err(|error| untraced(&error.to_string()));
    let git = text(with_backend(Choice::Subprocess, || query(repo)));
    let (library, taken) = routes(|| with_backend(Choice::Library, || query(repo)));
    let library = text(library);
    assert_eq!(library, git, "the backends disagree at {at}");
    (git, taken.into_iter().map(|(_, route)| route).collect())
}

fn replace_file(path: &Path, content: &[u8]) {
    fs::remove_file(path).unwrap();
    fs::write(path, content).unwrap();
}

/// Git reports a loose object it cannot read as missing where it is asked
/// for the kind, and fails where it is asked for the content. The library
/// reports an error for it, which must not become an answer.
#[test]
fn a_damaged_loose_object_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("damaged");
        let doubt = Expect::Git(LIBRARY_ERROR);
        let whole = lab.id("blob");
        for (name, content) in [("garbage", &b"not an object\n"[..]), ("empty", b"")] {
            let at = format!("{format} {name}");
            let id = write_blob(&repo, name.as_bytes());
            replace_file(&loose_path(&repo, &id), content);
            let ids = owned(&[&id, whole]);
            let kinds = agree(&repo, doubt, |repo| repo.object_types(&ids)).unwrap();
            assert_eq!(kinds[whole].as_deref(), Some("blob"), "{at}");
            assert_eq!(kinds[&id], None, "{at}");
            let commit = agree(&repo, doubt, |repo| repo.has_commit(&id));
            assert_eq!(commit, Ok(false), "{at}");
            let refusal = format!("Git object {id} is missing locally");
            let read = agree(&repo, doubt, |repo| {
                repo.read_blobs(std::slice::from_ref(&id))
            });
            assert_eq!(read, Err(refusal.clone()), "{at}");
            let stored = agree(&repo, doubt, |repo| repo.unreplaced_object(&id));
            assert_eq!(stored, Err(refusal.clone()), "{at}");
            // The blob before the damaged one is handed over once.
            let ids = owned(&[whole, &id, lab.id("binary-blob")]);
            let (seen, end) = agree(&repo, doubt, |repo| visits(repo, &ids, None)).unwrap();
            assert_eq!(seen, seen_of(&[(whole.to_owned(), b"content\n".to_vec())]));
            assert_eq!(end, Err(refusal), "{at}");
        }
    }
}

/// A loose object cut at any length, with any one byte changed or with a
/// byte after its end: whatever Git makes of it, the library says the same
/// or leaves it to Git. The library alone would hand over the content of
/// many of these, some of it changed.
fn loose_object_damaged_anywhere(format: &'static str) {
    let lab = Lab::new(format);
    let repo = lab.copy("damaged-anywhere");
    let large: Vec<u8> = (0..200_000u32)
        .map(|at| (at.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let large = write_blob(&repo, &large);
    let small = write_blob(&repo, b"a few bytes of content\n");
    // Every position of a small blob and of a commit, and the start, where
    // the header is, and some more positions of the others.
    let objects = [
        (small.as_str(), "blob", 1),
        (lab.id("merge"), "commit", 1),
        (lab.id("v2"), "tag", 7),
        (lab.id("tree"), "tree", 13),
        (large.as_str(), "blob", 9973),
    ];
    let mut answered = 0;
    for (id, kind, stride) in objects {
        let path = loose_path(&repo, id);
        let file = fs::read(&path).unwrap();
        let body = stored(&repo, kind, id);
        let ids = owned(&[id]);
        let mut cases: Vec<(String, Vec<u8>)> = Vec::new();
        for position in (0..file.len()).filter(|at| *at < 24 || at % stride == 0) {
            let mut flipped = file.clone();
            flipped[position] ^= 0x55;
            cases.push((format!("cut at {position}"), file[..position].to_vec()));
            cases.push((format!("changed at {position}"), flipped));
        }
        let mut longer = file.clone();
        longer.push(0);
        cases.push(("one byte longer".to_owned(), longer));
        for (damage, content) in cases {
            let at = format!("{format} {kind} {damage}");
            replace_file(&path, &content);
            // Git knows the kind as long as it can read the header, and
            // fails for a kind it has not heard of.
            let (kinds, route) = same(&repo, &at, |repo| repo.object_types(&ids));
            if let Ok(kinds) = kinds {
                let found = kinds[id].as_deref();
                assert!(found.is_none() || found == Some(kind), "{at}: {found:?}");
                answered += usize::from(route == [Route::Library]);
            }
            let (stored, route) = same(&repo, &at, |repo| repo.unreplaced_object(id));
            match stored {
                Ok(stored) => assert_eq!(stored, (kind.to_owned(), body.clone()), "{at}"),
                Err(_) => assert_ne!(route, [Route::Library], "{at}"),
            }
            answered += usize::from(route == [Route::Library]);
            if kind == "blob" {
                let (seen, _) = same(&repo, &at, |repo| visits(repo, &ids, None));
                let (seen, end) = seen.unwrap();
                assert_eq!(seen.is_empty(), end.is_err(), "{at}");
            }
        }
        replace_file(&path, &file);
        let whole = agree(&repo, Expect::Library, |repo| repo.unreplaced_object(id));
        assert_eq!(whole, Ok((kind.to_owned(), body)), "{format} {kind}");
    }
    // No damaged file passes for the object, not even for its kind, which
    // Git and the library read from the start of the file in their own ways.
    assert_eq!(answered, 0, "{format}");

    // An object filed under the id of another: Git does not compare the
    // content with the id when it reads, the library does and stands back.
    let other = write_blob(&repo, b"filed under another id\n");
    let file = fs::read(loose_path(&repo, &other)).unwrap();
    replace_file(&loose_path(&repo, &small), &file);
    let doubt = Expect::Git("a damaged loose object");
    let ids = owned(&[&small]);
    let read = agree(&repo, doubt, |repo| repo.read_blobs(&ids)).unwrap();
    assert_eq!(read[&small], b"filed under another id\n", "{format}");
    let stored = agree(&repo, doubt, |repo| repo.unreplaced_object(&small));
    assert_eq!(stored.unwrap().1, b"filed under another id\n", "{format}");
    let kinds = agree(&repo, doubt, |repo| repo.object_types(&ids)).unwrap();
    assert_eq!(kinds[&small].as_deref(), Some("blob"), "{format}");
}

#[test]
fn a_sha1_loose_object_damaged_anywhere_reads_the_same_through_both() {
    if !alone!() {
        return;
    }
    loose_object_damaged_anywhere("sha1");
}

#[test]
fn a_sha256_loose_object_damaged_anywhere_reads_the_same_through_both() {
    if !alone!() {
        return;
    }
    loose_object_damaged_anywhere("sha256");
}

/// The same for a pack and its index, cut or with one byte changed. Git
/// compares the two when it opens a pack and refuses both when they do not
/// belong together; the library would read on.
fn pack_damaged_anywhere(format: &'static str, everywhere: bool) {
    let lab = Lab::new(format);
    let repo = lab.copy("damaged-pack");
    git(&repo, ["gc", "-q", "--prune=now"]);
    assert_eq!(count(&repo, "count"), 0);
    let blobs = owned(&[lab.id("blob"), lab.id("binary-blob"), lab.id("link-blob")]);
    let mut all = owned(&["merge", "first", "tree", "v2"].map(|name| lab.id(name)));
    all.extend(blobs.iter().cloned());
    let bodies: Vec<(String, Vec<u8>)> = all
        .iter()
        .map(|id| repo.unreplaced_object(id).unwrap())
        .collect();
    let directory = repo.root.join(".git/objects/pack");
    let unsound = [Route::Subprocess("a pack does not match its index")];
    let (mut answered, mut refused, mut unsound_seen) = (0, 0, 0);
    for extension in ["pack", "idx"] {
        let name = pack_names(&directory, extension).pop_first().unwrap();
        let path = directory.join(name);
        let file = fs::read(&path).unwrap();
        // The start and the end hold what Git compares.
        let stride = if everywhere { 1 } else { file.len() / 60 + 1 };
        let ends = |at: &usize| *at < 16 || file.len() - at <= 72;
        let mut cases: Vec<(String, Vec<u8>)> = Vec::new();
        for position in (0..file.len()).filter(|at| ends(at) || at % stride == 0) {
            let mut changed = file.clone();
            changed[position] ^= 0x55;
            cases.push((format!("changed at {position}"), changed));
            if position % 8 == 0 {
                cases.push((format!("cut at {position}"), file[..position].to_vec()));
            }
        }
        for (damage, content) in cases {
            let at = format!("{format} {extension} {damage}");
            replace_file(&path, &content);
            let (kinds, route) = same(&repo, &at, |repo| repo.object_types(&all));
            if route == unsound {
                unsound_seen += 1;
                assert!(kinds.unwrap().values().all(Option::is_none), "{at}");
            }
            // Git does not compare what it reads from a pack with the id:
            // with an index that names the place of another object it
            // hands that object over. The library never does.
            let (read, route) = same(&repo, &at, |repo| repo.read_blobs(&blobs));
            if let Ok(read) = read
                && route == [Route::Library]
            {
                assert_eq!(read[lab.id("blob")], b"content\n", "{at}");
            }
            for (id, body) in all.iter().zip(&bodies) {
                let (stored, route) = same(&repo, &at, |repo| repo.unreplaced_object(id));
                match stored {
                    Ok(stored) if route == [Route::Library] => {
                        assert_eq!(stored, *body, "{at}");
                        answered += 1;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        assert_ne!(route, [Route::Library], "{at}");
                        refused += 1;
                    }
                }
            }
        }
        replace_file(&path, &file);
    }
    let whole = agree(&repo, Expect::Library, |repo| repo.read_blobs(&blobs)).unwrap();
    assert_eq!(whole[lab.id("binary-blob")], b"\x00binary\xff\n");
    println!("{format}: {answered} read by the library, {refused} refused by git");
    assert!(refused > 0, "{format}");
    assert!(answered > 0 && unsound_seen > 0, "{format}");
}

/// The index of a pack says where in the pack each object is. With a place
/// changed, or with the places of two objects exchanged, Git reads what it
/// finds there, also the kind of another object, or fails.
#[test]
fn an_index_that_names_another_place_reads_the_same_through_both() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("misplaced");
        git(&repo, ["gc", "-q", "--prune=now"]);
        assert_eq!(count(&repo, "count"), 0);
        let directory = repo.root.join(".git/objects/pack");
        let path = directory.join(pack_names(&directory, "idx").pop_first().unwrap());
        let file = fs::read(&path).unwrap();
        let objects = u32::from_be_bytes(file[1028..1032].try_into().unwrap()) as usize;
        let names = 1032;
        let places = names + objects * (lab.id("blob").len() / 2 + 4);
        assert_eq!(file.len(), places + objects * 4 + lab.id("blob").len());
        let id_at = |entry: usize| -> String {
            let length = lab.id("blob").len() / 2;
            let raw = &file[names + entry * length..names + (entry + 1) * length];
            raw.iter().map(|byte| format!("{byte:02x}")).collect()
        };
        let mut cases: Vec<(String, usize, Vec<u8>)> = Vec::new();
        for entry in 0..objects {
            let place = places + entry * 4;
            for byte in 0..4 {
                for change in [0x55, 0x01, 0x80] {
                    let mut changed = file.clone();
                    changed[place + byte] ^= change;
                    let damage = format!("entry {entry} byte {byte} changed by {change:#04x}");
                    cases.push((damage, entry, changed));
                }
            }
            let other = places + ((entry + 1) % objects) * 4;
            let mut exchanged = file.clone();
            exchanged.copy_within(other..other + 4, place);
            exchanged[other..other + 4].copy_from_slice(&file[place..place + 4]);
            cases.push((
                format!("entries {entry} and the next exchanged"),
                entry,
                exchanged,
            ));
        }
        let (mut answered, mut left) = (0, 0);
        for (damage, entry, content) in cases {
            let at = format!("{format} {damage}");
            replace_file(&path, &content);
            let id = id_at(entry);
            let ids = owned(&[&id]);
            // Git and the library know the empty tree without reading it.
            let known = id == lab.id("empty-tree");
            let (_, route) = same(&repo, &at, |repo| repo.object_types(&ids));
            assert_eq!(route == [Route::Library], known, "{at}");
            let (_, route) = same(&repo, &at, |repo| repo.unreplaced_object(&id));
            assert_eq!(route == [Route::Library], known, "{at}");
            left += 2;
            // The object after it in the index is where it was, unless the
            // two were exchanged.
            let next = owned(&[&id_at((entry + 2) % objects)]);
            let (_, route) = same(&repo, &at, |repo| repo.object_types(&next));
            answered += usize::from(route == [Route::Library]);
        }
        replace_file(&path, &file);
        println!("{format}: {left} misplaced reads left to git, {answered} others answered");
        assert!(answered > 0, "{format}");
    }
}

#[test]
fn a_sha1_pack_damaged_anywhere_reads_the_same_through_both() {
    if !alone!() {
        return;
    }
    pack_damaged_anywhere("sha1", false);
}

#[test]
fn a_sha256_pack_damaged_anywhere_reads_the_same_through_both() {
    if !alone!() {
        return;
    }
    pack_damaged_anywhere("sha256", false);
}

/// Every byte of the pack and of its index; about ten minutes each.
#[test]
#[ignore = "slow"]
fn a_sha1_pack_damaged_at_every_byte_reads_the_same_through_both() {
    if !alone!() {
        return;
    }
    pack_damaged_anywhere("sha1", true);
}

#[test]
#[ignore = "slow"]
fn a_sha256_pack_damaged_at_every_byte_reads_the_same_through_both() {
    if !alone!() {
        return;
    }
    pack_damaged_anywhere("sha256", true);
}

/// The library has not been compared with Git on a multi-pack index.
#[test]
fn a_multi_pack_index_is_left_to_git() {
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
        let doubt = Expect::Git("multi-pack index");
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
            let read = agree(repo, Expect::Unrouted, |repo| repo.read_blobs(&invalid));
            assert_eq!(
                read,
                Err("invalid Git blob object ID \"HEAD\"".to_owned()),
                "{at}"
            );
        }
        let nothing = agree(&lab.repo, Expect::Unrouted, |repo| repo.read_blobs(&[]));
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
            let library = Expect::Library;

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
                    let expect = or_doubt(library, doubt);
                    let (seen, end) = agree(repo, expect, |repo| visits(repo, &ids, None)).unwrap();
                    assert_eq!(seen, seen_of(&some[..position]), "{at} {position}");
                    let unique: BTreeSet<&String> = seen.iter().map(|(id, ..)| id).collect();
                    assert_eq!(unique.len(), seen.len(), "{at} {position}");
                    let end = end.unwrap_err();
                    if doubt == NOT_A_BLOB {
                        let start = format!("unexpected Git blob header \"{tree} tree ");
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
            let answer = agree(repo, Expect::Unrouted, |repo| {
                repo.unreplaced_object("HEAD")
            });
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
fn replaced_objects_are_read_as_stored_by_the_library_and_as_shown_by_git() {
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
        let library = Expect::Library;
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
        let library = Expect::Library;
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
        let (seen, end) = agree(&repo, library, |repo| {
            let mut seen = Seen::new();
            let result = repo.visit_blobs(&ids, |id, content| {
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
                        let ((), taken) = routes(|| {
                            with_backend(Choice::Library, || {
                                let mut call = 0;
                                while call < 200 || !done.load(Ordering::Relaxed) {
                                    read(call);
                                    call += 1;
                                }
                            });
                        });
                        let library = taken
                            .iter()
                            .filter(|(_, route)| *route == Route::Library)
                            .count();
                        (library, taken.len())
                    })
                })
                .collect();
            let last = writer.join().unwrap();
            let answered: Vec<_> = readers
                .into_iter()
                .map(|reader| reader.join().unwrap())
                .collect();
            assert!(with_backend(Choice::Library, || repo.has_commit(&last)).unwrap());
            answered
        });
        println!("{format}: (answered by the library, queries) per thread: {answered:?}");
        for (library, queries) in answered {
            assert!(queries >= 200, "{format}: {queries}");
            assert!(library >= 1, "{format}: {library} of {queries}");
        }
    }
}
