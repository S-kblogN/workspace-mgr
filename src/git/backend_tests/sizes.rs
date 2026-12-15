//! Object sizes as `git cat-file --batch-check='%(objectname)
//! %(objecttype) %(objectsize) %(objectsize:disk)'` gives them. The size on
//! disk is the one of the copy `git` finds first, so the tests store
//! objects more than once, in packs that compress them differently.

use std::time::{Duration, SystemTime};

use super::objects::{absent, write_blob};
use super::*;
use crate::git::ObjectSize;

/// The ids of every object of the lab.
fn every(lab: &Lab) -> Vec<String> {
    lab.ids.values().cloned().collect()
}

#[test]
fn object_sizes_agree_in_every_shape() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let ids = every(&lab);
        for shape in lab.shapes() {
            let repo = &shape.repo;
            let expect = shape.expect;
            let _ = agree(repo, expect, |repo| repo.object_sizes(&ids));
            for id in &ids {
                let _ = agree(repo, expect, |repo| {
                    repo.object_sizes(std::slice::from_ref(id))
                });
            }
            let twice = vec![ids[0].clone(), ids[1].clone(), ids[0].clone()];
            let _ = agree(repo, expect, |repo| repo.object_sizes(&twice));
            let upper = vec![ids[2].to_uppercase()];
            let _ = agree(repo, expect, |repo| repo.object_sizes(&upper));
            let missing = vec![ids[0].clone(), absent(&ids[0])];
            let found = agree(repo, expect, |repo| repo.object_sizes(&missing));
            assert!(found.is_err(), "{} {format}: {found:?}", shape.name);
            let _ = agree(repo, expect, |repo| repo.object_sizes(&[]));
        }
    }
}

/// A pack of the objects `ids`, compressed at `level` and with no delta,
/// in the object directory `objects`; the path of the pack.
fn pack(repo: &GitRepo, objects: &Path, level: u32, ids: &[&str]) -> PathBuf {
    let input: String = ids.iter().map(|id| format!("{id}\n")).collect();
    let base = objects.join("pack/pack");
    fs::create_dir_all(objects.join("pack")).unwrap();
    let level = format!("pack.compression={level}");
    let write = [
        "-c",
        &level,
        "pack-objects",
        "-q",
        "--window=0",
        "--no-reuse-object",
        text(&base),
    ];
    let hash = git_fed(repo, &write, input.as_bytes());
    objects.join(format!("pack/pack-{hash}.pack"))
}

fn loose(objects: &Path, id: &str) -> PathBuf {
    objects.join(&id[..2]).join(&id[2..])
}

/// Dates the file `seconds` before now.
fn age(file: &Path, seconds: u64) {
    let time = SystemTime::now() - Duration::from_secs(seconds);
    let handle = fs::File::open(file).unwrap();
    handle.set_modified(time).unwrap();
}

/// The size on disk the program gives for each of `ids`.
fn disk_sizes(repo: &GitRepo, ids: &[String]) -> Vec<u64> {
    let sizes = repo.object_sizes(ids).unwrap();
    sizes.into_iter().map(|size| size.disk_size).collect()
}

/// Every order of the ids `git` is asked for, so that each pack comes to
/// the front.
fn orders(ids: &[String]) -> Vec<Vec<String>> {
    let mut orders = vec![ids.to_vec()];
    for first in ids {
        let mut order = vec![first.clone()];
        order.extend(ids.iter().filter(|id| *id != first).cloned());
        orders.push(order.clone());
        order.reverse();
        orders.push(order);
    }
    for one in ids {
        for two in ids {
            orders.push(vec![one.clone(), two.clone(), one.clone()]);
        }
    }
    orders
}

#[test]
fn the_copy_git_finds_first_gives_the_size_on_disk() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("copies");
        let objects = repo.root.join(".git/objects");
        let blobs: Vec<String> = (0..6)
            .map(|n| {
                let content = format!("blob {n}\n{}\n", "abc".repeat(100 + 40 * n));
                write_blob(&repo, content.as_bytes())
            })
            .collect();
        let b: Vec<&str> = blobs.iter().map(String::as_str).collect();
        // Where Git before 2.54 finds another copy, the program is only run.
        let check = |repo: &GitRepo, at: &str, compared: bool| {
            let expect = match compared || since_2_54() {
                true => Expect::Same,
                false => Expect::Own,
            };
            for order in orders(&blobs) {
                let found = agree(repo, expect, |repo| repo.object_sizes(&order));
                assert!(found.is_ok(), "{format} {at}: {found:?}");
            }
        };

        // Loose and packed: the pack is asked first.
        let older = pack(&repo, &objects, 0, &[b[0], b[1], b[2]]);
        age(&older, 100);
        check(&repo, "loose and packed", true);
        // Two packs of one object: the newer first, until an object only
        // the older has brings it to the front.
        let newer = pack(&repo, &objects, 9, &[b[1], b[2], b[3]]);
        age(&newer, 10);
        for id in [b[0], b[1], b[3]] {
            fs::remove_file(loose(&objects, id)).unwrap();
        }
        check(&repo, "two packs", true);
        let alone = disk_sizes(&repo, &[blobs[1].clone()])[0];
        let after = disk_sizes(&repo, &[blobs[0].clone(), blobs[1].clone()])[1];
        assert_ne!(alone, after, "{format}: the order of the packs is not seen");

        // Packs of one second: the order of the directory decides.
        set_modified(&older, &newer);
        check(&repo, "packs of one second", false);
        age(&older, 100);

        // A multi-pack index is asked first; a pack it does not name, and
        // which is newer, comes after it.
        git(&repo, ["multi-pack-index", "write"]);
        let outside = pack(&repo, &objects, 5, &[b[1], b[4]]);
        age(&outside, 1);
        fs::remove_file(loose(&objects, b[4])).unwrap();
        check(&repo, "multi-pack index", true);
        git(&repo, ["config", "core.multiPackIndex", "false"]);
        check(&repo, "multi-pack index not read", true);
        git(&repo, ["config", "core.multiPackIndex", "true"]);

        // A store borrowed from is asked after the repository's own: its
        // packs after the loose copies here.
        let lender = lab.path("lender.objects");
        fs::create_dir_all(&lender).unwrap();
        let alternates = format!("{}\n", text(&lender));
        fs::create_dir_all(objects.join("info")).unwrap();
        fs::write(objects.join("info/alternates"), alternates).unwrap();
        pack(&repo, &lender, 0, &[b[5], b[2], b[0]]);
        check(&repo, "alternates", false);
        let borrowed = write_blob(&repo, b"borrowed\n");
        let there = loose(&lender, &borrowed);
        fs::create_dir_all(there.parent().unwrap()).unwrap();
        fs::copy(loose(&objects, &borrowed), &there).unwrap();
        let both = vec![borrowed.clone()];
        let _ = agree(&repo, Expect::Same, |repo| repo.object_sizes(&both));
        fs::remove_file(loose(&objects, &borrowed)).unwrap();
        let _ = agree(&repo, Expect::Same, |repo| repo.object_sizes(&both));

        // A multi-pack index in each store, each asked in its turn.
        git(
            &repo,
            ["multi-pack-index", "--object-dir", text(&lender), "write"],
        );
        check(&repo, "a multi-pack index in each store", false);
        fs::create_dir(objects.join("pack/multi-pack-index.d")).unwrap();
        let _ = agree(&repo, Expect::Unsupported, |repo| repo.object_sizes(&blobs));
    }
}

/// Whether the `git` here looks for objects as Git 2.54 does.
fn since_2_54() -> bool {
    git_at_least(2, 54)
}

/// What the program is held to where the empty tree takes part in a
/// replacement. Git 2.56 sizes an object replaced by the empty tree on disk
/// as the loose file of the empty tree where one is stored, as `git mktree`
/// stores it, while it sizes the empty tree itself as the one it has built
/// in; the program sizes both as the built-in one, as Git 2.54 and earlier
/// do, and `git` is asked there only before 2.56.
fn beside_the_empty_tree() -> Expect {
    match git_at_least(2, 56) {
        true => Expect::Own,
        false => Expect::Same,
    }
}

/// Gives `file` the time of `like`.
fn set_modified(file: &Path, like: &Path) {
    let time = fs::metadata(like).unwrap().modified().unwrap();
    fs::File::open(file).unwrap().set_modified(time).unwrap();
}

#[test]
fn replaced_objects_are_sized_as_git_sizes_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("replaced");
        let blobs: Vec<String> = (0..7)
            .map(|n| write_blob(&repo, format!("{}\n", "z".repeat(n * 50)).as_bytes()))
            .collect();
        let replace = |from: &str, to: &str| {
            git(&repo, ["update-ref", &format!("refs/replace/{from}"), to]);
        };
        // A chain of four replacements is followed to its end.
        for pair in blobs[..5].windows(2) {
            replace(&pair[0], &pair[1]);
        }
        let asked = blobs.clone();
        let found = agree(&repo, Expect::Same, |repo| repo.object_sizes(&asked));
        assert!(found.is_ok(), "{format}: {found:?}");
        // A fifth one is one too many for `git`.
        replace(&blobs[5], &blobs[0]);
        let found = agree(&repo, Expect::Same, |repo| repo.object_sizes(&asked[5..]));
        assert!(found.is_err(), "{format}: {found:?}");
        // A tree replaced by the empty tree is the empty tree `git` has
        // without storing it; the empty tree replaced is not.
        let tree = lab.id("tree");
        let empty = lab.id("empty-tree");
        let legacy = lab.id("legacy-tree");
        replace(tree, empty);
        let trees = vec![tree.to_owned(), empty.to_owned()];
        let found = agree(&repo, beside_the_empty_tree(), |repo| {
            repo.object_sizes(&trees)
        });
        let built_in = |oid: &str| ObjectSize {
            oid: oid.to_owned(),
            kind: "tree".to_owned(),
            size: 0,
            disk_size: 0,
        };
        assert_eq!(found, Ok(vec![built_in(tree), built_in(empty)]), "{format}");
        git(&repo, ["update-ref", "-d", &format!("refs/replace/{tree}")]);
        replace(empty, legacy);
        let found = agree(&repo, beside_the_empty_tree(), |repo| {
            repo.object_sizes(&trees)
        });
        // The empty tree replaced is sized as what replaces it.
        let replacement = agree(&repo, Expect::Same, |repo| {
            repo.object_sizes(&[legacy.to_owned()])
        });
        let replacement = replacement.unwrap().remove(0);
        let found = found.unwrap_or_else(|error| panic!("{format}: {error}"));
        let renamed = ObjectSize {
            oid: empty.to_owned(),
            ..replacement
        };
        assert_eq!(found[1], renamed, "{format}");
        // Unless replace refs are not to be read.
        git(&repo, ["config", "core.useReplaceRefs", "false"]);
        let _ = agree(&repo, Expect::Same, |repo| repo.object_sizes(&trees));
        let _ = agree(&repo, Expect::Same, |repo| repo.object_sizes(&asked));
    }
}
