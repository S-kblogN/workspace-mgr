//! Object listings: what is below the wanted trees and not below the known
//! ones, as `git rev-list --objects` prints it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use super::diffs::{fresh, store_tree};
use super::generated::{NAMES, Node, Store, seeds};
use super::objects::{absent, other_format, same, usable};
use super::trees::Random;
use super::*;
use crate::git::{ListedObject, Start};

const NOTHING_WANTED: &str = "nothing is wanted";
const MANY_TREES: &str = "many trees";
const TWO_KINDS: &str = "an object is named as a directory and as a file";
const UNSTORED_FILE: &str = "a listed file is not stored as a blob";
const READ_BY_COMMAND: &str = "configuration the command reads";
const NAMED_FILE: &str = "a file has the name of a revision";
const DEEP_TREE: &str = "a tree is too deep";
const ODD_TREE: &str = "a tree the library does not vouch for";
const ODD_ID: &str = "an object id git reads in its own way";
const MISSING: &str = "the library does not find the object";
const NOT_A_COMMIT: &str = "the revision does not name a commit";
const OTHER_FORMAT: &str = "object id of the other format";

type Listed = std::result::Result<Vec<ListedObject>, String>;

fn listed(repo: &GitRepo, expect: Expect, wanted: &[Start<'_>], known: &[Start<'_>]) -> Listed {
    agree(repo, expect, |repo| repo.new_objects(wanted, known))
}

/// The two forms the callers ask in: a tree against the base, and against
/// the target and the base.
fn against(base: &str) -> [Start<'_>; 2] {
    [Start::Commit(base), Start::TreeOf(base)]
}

fn beside<'a>(target: &'a str, base: &'a str) -> [Start<'a>; 3] {
    [
        Start::TreeOf(target),
        Start::Commit(base),
        Start::TreeOf(base),
    ]
}

fn lines(objects: &[ListedObject]) -> Vec<(&str, &str)> {
    objects
        .iter()
        .map(|object| (object.oid.as_str(), object.name.as_deref().unwrap()))
        .collect()
}

fn commit(store: &mut Store, tree: &str) -> String {
    store.commits(&[tree.to_owned()]).remove(0)
}

fn below(repo: &GitRepo, tree: &str, path: &str) -> String {
    git(repo, ["rev-parse", &format!("{tree}:{path}")])
}

fn unstore(repo: &GitRepo, id: &str) {
    fs::remove_file(repo.root.join(".git/objects").join(&id[..2]).join(&id[2..])).unwrap();
}

fn subtrees<'a>(node: &'a Node, found: &mut Vec<&'a Node>) {
    if let Node::Tree(entries) = node {
        for entry in entries.values() {
            if matches!(entry, Node::Tree(_)) {
                found.push(entry);
                subtrees(entry, found);
            }
        }
    }
}

/// Puts a directory of `from` into `into` under another name, at the top
/// or one level down.
fn transplant(random: &mut Random, from: &Node, into: &mut Node) -> bool {
    let mut found = Vec::new();
    subtrees(from, &mut found);
    if found.is_empty() {
        return false;
    }
    let moved = found[random.below(found.len())].clone();
    let Node::Tree(entries) = into else {
        panic!();
    };
    let name = NAMES[random.below(NAMES.len())].to_vec();
    let lower = entries
        .values_mut()
        .find(|entry| matches!(entry, Node::Tree(_)));
    match lower {
        Some(Node::Tree(lower)) if random.below(2) == 0 => lower.insert(name, moved),
        _ => entries.insert(name, moved),
    };
    true
}

const SEEDS: [u64; 6] = [
    3,
    233,
    6765,
    0xfeed_f00d,
    0x9e37_79b9_7f4a_7c15,
    u64::MAX - 1,
];
const QUERIES: usize = 70;

fn random_listings(format: &'static str) {
    let (_directory, repo) = fresh(format);
    let mut store = Store::new(&repo);
    let (mut empty, mut full, mut shown, mut not_text, mut moved, mut narrowed) =
        (0, 0, 0, 0, 0, 0);
    let (seeds, own) = seeds(&SEEDS);
    for seed in &seeds {
        let seed = *seed;
        // Shown when the test fails: the seed to run again.
        eprintln!("seed {seed} ({format})");
        let mut random = Random(seed);
        let mut nodes = Vec::new();
        for _ in 0..QUERIES {
            let base = Node::grown(&mut random, 0);
            let mut target = base.clone();
            for _ in 0..random.below(3) {
                target.mutate(&mut random, 0);
            }
            let changed = |from: &Node, random: &mut Random| {
                let mut wanted = from.clone();
                for _ in 0..1 + random.below(3) {
                    wanted.mutate(random, 0);
                }
                wanted
            };
            let wanted = match random.below(9) {
                0 => Node::grown(&mut random, 0),
                1 => base.clone(),
                2 => target.clone(),
                3 | 4 => changed(&base, &mut random),
                5 => changed(&target, &mut random),
                _ => {
                    let mut wanted = changed(&base, &mut random);
                    let from = if random.below(2) == 0 { &base } else { &target };
                    moved += usize::from(transplant(&mut random, from, &mut wanted));
                    wanted
                }
            };
            nodes.extend([base, target, wanted]);
        }
        let trees = store.trees(&nodes.iter().collect::<Vec<_>>());
        let commits = store.commits(&trees);
        for (query, (trees, commits)) in trees.chunks(3).zip(commits.chunks(3)).enumerate() {
            let at = format!("seed {seed} query {query} ({format}): {trees:?}");
            let wanted = [Start::Tree(&trees[2])];
            let (base, target) = (&commits[0], &commits[1]);
            let first = listed(&repo, Expect::Library, &wanted, &against(base));
            let first = first.unwrap_or_else(|error| panic!("{at}: {error}"));
            let second = listed(&repo, Expect::Library, &wanted, &beside(target, base));
            let second = second.unwrap_or_else(|error| panic!("{at}: {error}"));
            let ids: BTreeSet<&str> = first.iter().map(|object| object.oid.as_str()).collect();
            assert_eq!(ids.len(), first.len(), "{at}");
            assert!(
                second.iter().all(|object| ids.contains(&*object.oid)),
                "{at}"
            );
            assert!(first.iter().all(|object| object.name.is_some()), "{at}");
            empty += usize::from(first.is_empty());
            full += usize::from(!first.is_empty());
            narrowed += usize::from(second.len() < first.len());
            shown += first.len() + second.len();
            let odd = |object: &ListedObject| object.name.as_ref().unwrap().contains('\u{fffd}');
            not_text += usize::from(first.iter().any(odd));
        }
    }
    println!(
        "{format}: {empty} empty, {full} not, {shown} lines, {not_text} with a name that is \
         no text, {moved} with a moved directory, {narrowed} narrowed by the target"
    );
    assert_eq!(empty + full, seeds.len() * QUERIES);
    if !own {
        return;
    }
    assert!(empty + full >= 400, "{format}");
    assert!(empty >= 30 && full >= 250, "{format}: {empty} {full}");
    assert!(not_text >= 10, "{format}: {not_text}");
    assert!(moved >= 60, "{format}: {moved}");
    assert!(narrowed >= 10, "{format}: {narrowed}");
}

#[test]
fn random_trees_are_listed_the_same_in_sha1() {
    if alone!() {
        random_listings("sha1");
    }
}

#[test]
fn random_trees_are_listed_the_same_in_sha256() {
    if alone!() {
        random_listings("sha256");
    }
}

#[test]
fn constructed_trees_are_listed_the_same() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        let mut store = Store::new(&repo);
        let library = Expect::Library;
        let blobs = store.blobs.clone();
        let empty = store.tree(&Node::of(&[]));
        let nothing = commit(&mut store, &empty);
        let tree = store_tree(
            &mut store,
            &[
                ("a", "100644", 0),
                ("d/x.dvc", "100644", 1),
                ("d/e/y", "100755", 2),
                ("s", "160000", 0),
            ],
        );
        let base = commit(&mut store, &tree);
        let (d, e) = (below(&repo, &tree, "d"), below(&repo, &tree, "d/e"));
        let ask = |wanted: &str, known: &[Start<'_>]| {
            listed(&repo, library, &[Start::Tree(wanted)], known)
                .unwrap_or_else(|error| panic!("{format}: {error}"))
        };

        // The base itself, and nothing at all.
        assert!(ask(&tree, &against(&base)).is_empty(), "{format}");
        assert!(ask(&tree, &beside(&base, &base)).is_empty(), "{format}");
        assert!(ask(&tree, &[Start::Tree(&tree)]).is_empty(), "{format}");
        assert!(ask(&empty, &against(&nothing)).is_empty(), "{format}");
        assert_eq!(
            lines(&ask(&empty, &against(&base))),
            [(&*empty, "")],
            "{format}"
        );
        // Everything, in the stored order, without the submodule.
        let whole = ask(&tree, &against(&nothing));
        assert_eq!(
            lines(&whole),
            [
                (&*tree, ""),
                (&*blobs[0], "a"),
                (&*d, "d"),
                (&*e, "d/e"),
                (&*blobs[2], "d/e/y"),
                (&*blobs[1], "d/x.dvc"),
            ],
            "{format}"
        );
        assert_eq!(ask(&tree, &[]), whole, "{format}");
        assert_eq!(ask(&tree, &[Start::Commit(&base)]), whole, "{format}");
        let twice = [Start::Tree(&tree), Start::Tree(&tree), Start::TreeOf(&base)];
        assert_eq!(
            listed(&repo, library, &twice, &against(&nothing)).unwrap(),
            whole,
            "{format}"
        );
        // A known tree that is a directory of the wanted one.
        assert_eq!(
            lines(&ask(&tree, &[Start::Tree(&d)])),
            [(&*tree, ""), (&*blobs[0], "a")],
            "{format}"
        );

        // An object is listed where it is met first.
        let named_twice = store_tree(
            &mut store,
            &[
                ("k/one", "100644", 3),
                ("k2/one", "100644", 3),
                ("one", "100644", 3),
                ("two", "100755", 3),
            ],
        );
        let k = below(&repo, &named_twice, "k");
        assert_eq!(
            lines(&ask(&named_twice, &against(&base))),
            [(&*named_twice, ""), (&*k, "k"), (&*blobs[3], "k/one")],
            "{format}"
        );
        // A directory of the base at another place is known.
        let elsewhere = store_tree(
            &mut store,
            &[
                ("moved/x.dvc", "100644", 1),
                ("moved/e/y", "100755", 2),
                ("new", "100644", 4),
                ("other/y", "100755", 2),
            ],
        );
        assert_eq!(below(&repo, &elsewhere, "moved"), d);
        assert_eq!(
            lines(&ask(&elsewhere, &against(&base))),
            [(&*elsewhere, ""), (&*blobs[4], "new")],
            "{format}"
        );

        // A name ends at its first line feed.
        let cut = store_tree(
            &mut store,
            &[
                ("l\nf", "100644", 3),
                ("\nstart", "100644", 4),
                ("t\nd/in", "100644", 5),
            ],
        );
        let t = below(&repo, &cut, "t\nd");
        assert_eq!(
            lines(&ask(&cut, &against(&base))),
            [
                (&*cut, ""),
                (&*blobs[4], ""),
                (&*blobs[3], "l"),
                (&*t, "t"),
                (&*blobs[5], "t"),
            ],
            "{format}"
        );
        // Spaces, and bytes that are no text.
        let inner = Node::Tree(BTreeMap::from([(b"f g".to_vec(), Node::Leaf("100644", 5))]));
        let odd = store.tree(&Node::Tree(BTreeMap::from([
            (b"with space".to_vec(), Node::Leaf("100644", 3)),
            (b"n\xff".to_vec(), Node::Leaf("120000", 4)),
            (b"\xff\xfe dir".to_vec(), inner.clone()),
        ])));
        let inner = store.tree(&inner);
        assert_eq!(
            lines(&ask(&odd, &against(&base))),
            [
                (&*odd, ""),
                (&*blobs[4], "n\u{fffd}"),
                (&*blobs[3], "with space"),
                (&*inner, "\u{fffd}\u{fffd} dir"),
                (&*blobs[5], "\u{fffd}\u{fffd} dir/f g"),
            ],
            "{format}"
        );

        // Submodules on both sides are no objects.
        let links = store_tree(
            &mut store,
            &[("f", "100644", 3), ("s", "160000", 1), ("s2", "160000", 0)],
        );
        assert_eq!(
            lines(&ask(&links, &against(&base))),
            [(&*links, ""), (&*blobs[3], "f")],
            "{format}"
        );
        // A known submodule that names the id of a wanted file hides nothing.
        let body = [&b"160000 s\0"[..], &raw_id(&blobs[5])].concat();
        let named = store.objects("tree", &[body]).remove(0);
        let file = store_tree(&mut store, &[("f", "100644", 5)]);
        assert_eq!(
            lines(&ask(&file, &[Start::Tree(&named)])),
            [(&*file, ""), (&*blobs[5], "f")],
            "{format}"
        );

        // A wide tree, half of it known.
        let contents: Vec<Vec<u8>> = (0..3000)
            .map(|file| format!("wide {file}\n").into_bytes())
            .collect();
        let files = store.objects("blob", &contents);
        let record = |file: usize| {
            let name = format!("100644 f{file:04}\0");
            [name.as_bytes(), &raw_id(&files[file])].concat()
        };
        let wide: Vec<u8> = (0..3000).flat_map(record).collect();
        let half: Vec<u8> = (0..3000).step_by(2).flat_map(record).collect();
        let trees = store.objects("tree", &[wide, half]);
        let half = commit(&mut store, &trees[1]);
        let all = ask(&trees[0], &against(&base));
        assert_eq!(all.len(), 3001, "{format}");
        assert_eq!(lines(&all)[3000], (&*files[2999], "f2999"), "{format}");
        let rest = ask(&trees[0], &beside(&half, &base));
        assert_eq!(rest.len(), 1501, "{format}");
        assert_eq!(lines(&rest)[1], (&*files[1], "f0001"), "{format}");
    }
}

/// Trees nested deeper than the library walks, and as deep as it walks.
#[test]
fn a_listing_deeper_than_the_library_walks_is_left_to_git() {
    if !alone!() {
        return;
    }
    let (_directory, repo) = fresh("sha1");
    let mut store = Store::new(&repo);
    let mut tree = store.tree(&Node::of(&[("leaf.dvc", "100644", 0)]));
    let mut chain = vec![tree.clone()];
    for _ in 0..300 {
        let body = [&b"40000 d\0"[..], &raw_id(&tree)].concat();
        tree = store.objects("tree", &[body]).remove(0);
        chain.push(tree.clone());
    }
    let small = store_tree(&mut store, &[("n", "100644", 1)]);
    let base = commit(&mut store, &small);
    let found = listed(
        &repo,
        Expect::Library,
        &[Start::Tree(&chain[256])],
        &against(&base),
    );
    let found = found.unwrap();
    assert_eq!(found.len(), 258);
    let leaf = format!("{}leaf.dvc", "d/".repeat(256));
    assert_eq!(found[257].name.as_deref(), Some(leaf.as_str()));
    let deep = Expect::Git(DEEP_TREE);
    for depth in [257, 300] {
        let found = listed(&repo, deep, &[Start::Tree(&chain[depth])], &against(&base));
        assert_eq!(found.unwrap().len(), depth + 2);
    }
    // The same depths on the known side.
    let known = commit(&mut store, &chain[256]);
    let found = listed(
        &repo,
        Expect::Library,
        &[Start::Tree(&small)],
        &against(&known),
    );
    assert_eq!(found.unwrap().len(), 2);
    let known = commit(&mut store, &chain[300]);
    let found = listed(&repo, deep, &[Start::Tree(&small)], &against(&known));
    assert_eq!(found.unwrap().len(), 2);
    let found = listed(&repo, deep, &[Start::Tree(&chain[299])], &against(&known));
    assert_eq!(found, Ok(Vec::new()));
}

struct Fixture {
    _directory: tempfile::TempDir,
    repo: GitRepo,
    blobs: Vec<String>,
    /// `a` and `d/x`.
    base: String,
    /// `a`, `n`, `x` and `q/z`.
    wanted: String,
}

fn fixture(format: &str) -> Fixture {
    let (directory, repo) = fresh(format);
    let mut store = Store::new(&repo);
    let tree = store_tree(&mut store, &[("a", "100644", 0), ("d/x", "100644", 2)]);
    let base = commit(&mut store, &tree);
    let wanted = store_tree(
        &mut store,
        &[
            ("a", "100644", 0),
            ("n", "100644", 1),
            ("x", "100644", 2),
            ("q/z", "100644", 3),
        ],
    );
    let blobs = store.blobs.clone();
    Fixture {
        _directory: directory,
        repo,
        blobs,
        base,
        wanted,
    }
}

#[test]
fn objects_that_are_not_stored_are_never_listed_by_the_library() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let ask = |fixture: &Fixture, expect: Expect| {
            let wanted = [Start::Tree(&fixture.wanted)];
            listed(&fixture.repo, expect, &wanted, &against(&fixture.base))
        };
        let whole = fixture(format);
        let found = ask(&whole, Expect::Library).unwrap();
        assert_eq!(found.len(), 4, "{format}");

        // A listed file: `git` fails.
        let lost = fixture(format);
        unstore(&lost.repo, &lost.blobs[1]);
        let refused = ask(&lost, Expect::Git(UNSTORED_FILE)).unwrap_err();
        assert!(refused.contains("missing blob object"), "{refused}");

        // A file of the base: nobody looks for it.
        let lost = fixture(format);
        unstore(&lost.repo, &lost.blobs[0]);
        unstore(&lost.repo, &lost.blobs[2]);
        assert_eq!(ask(&lost, Expect::Library).unwrap(), found, "{format}");

        // A directory of the base: `git` passes over it, and lists what
        // only that directory would have made known.
        let lost = fixture(format);
        let d = below(&lost.repo, &format!("{}^{{tree}}", lost.base), "d");
        unstore(&lost.repo, &d);
        let more = ask(&lost, Expect::Git(MISSING)).unwrap();
        assert_eq!(more.len(), 5, "{format}");
        assert!(more.iter().any(|object| object.oid == lost.blobs[2]));

        // The tree of the base.
        let lost = fixture(format);
        let tree = git(
            &lost.repo,
            ["rev-parse", &format!("{}^{{tree}}", lost.base)],
        );
        unstore(&lost.repo, &tree);
        ask(&lost, Expect::Git(MISSING)).unwrap_err();

        // A directory of the wanted tree, and that tree.
        let lost = fixture(format);
        let q = below(&lost.repo, &lost.wanted, "q");
        unstore(&lost.repo, &q);
        ask(&lost, Expect::Git(MISSING)).unwrap_err();
        let lost = fixture(format);
        unstore(&lost.repo, &lost.wanted);
        ask(&lost, Expect::Git(MISSING)).unwrap_err();

        // The base commit, which `git` reads though it walks nothing.
        let lost = fixture(format);
        unstore(&lost.repo, &lost.base);
        ask(&lost, Expect::Git(MISSING)).unwrap_err();
        let known = [Start::Commit(&lost.base)];
        let wanted = [Start::Tree(&lost.wanted)];
        listed(&lost.repo, Expect::Git(MISSING), &wanted, &known).unwrap_err();
        let gone = absent(&lost.base);
        let known = [Start::Commit(&gone)];
        listed(&lost.repo, Expect::Git(MISSING), &wanted, &known).unwrap_err();
    }
}

/// Each reason the listing has to stand back, by its text: `git` answers,
/// and the library does not.
#[test]
fn a_doubt_of_a_listing_is_never_an_answer() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let Fixture {
            _directory,
            repo,
            blobs,
            base,
            wanted,
        } = fixture(format);
        let mut store = Store::new(&repo);
        let library = Expect::Library;
        let tree = [Start::Tree(&wanted)];
        let found = listed(&repo, library, &tree, &against(&base)).unwrap();
        assert_eq!(found.len(), 4, "{format}");
        let base_tree = git(&repo, ["rev-parse", &format!("{base}^{{tree}}")]);
        git(&repo, ["tag", "-a", "--no-sign", "-m", "t", "t", &base]);
        let tag = git(&repo, ["rev-parse", "refs/tags/t"]);

        // Other kinds of object than the argument is for.
        let odd = Expect::Git(ODD_TREE);
        let walked = listed(&repo, odd, &[Start::Tree(&base)], &[]).unwrap();
        assert_eq!(walked[0].name, None, "{format}");
        listed(&repo, odd, &[Start::Tree(&tag)], &[]).unwrap();
        listed(&repo, odd, &[Start::Tree(&blobs[0])], &[]).unwrap();
        let no_commit = Expect::Git(NOT_A_COMMIT);
        for known in [
            [Start::Commit(&base), Start::TreeOf(&base_tree)],
            [Start::Commit(&base), Start::TreeOf(&tag)],
            [Start::Commit(&tag), Start::TreeOf(&base)],
        ] {
            assert_eq!(
                listed(&repo, no_commit, &tree, &known).as_ref(),
                Ok(&found),
                "{format}"
            );
        }
        listed(&repo, no_commit, &[Start::TreeOf(&wanted)], &against(&base)).unwrap();
        assert_eq!(
            listed(&repo, library, &[Start::TreeOf(&base)], &[])
                .unwrap()
                .len(),
            4,
            "{format}"
        );

        // Other spellings of an id.
        let other = other_format(&base);
        let refused = Expect::Git(OTHER_FORMAT);
        listed(&repo, refused, &[Start::Tree(&other)], &against(&base)).unwrap_err();
        listed(&repo, refused, &tree, &against(&other)).unwrap_err();
        let spelt = Expect::Git(ODD_ID);
        let upper = wanted.to_uppercase();
        assert_eq!(
            listed(&repo, spelt, &[Start::Tree(&upper)], &against(&base)).as_ref(),
            Ok(&found),
            "{format}"
        );
        let upper = base.to_uppercase();
        assert_eq!(
            listed(&repo, spelt, &tree, &against(&upper)).as_ref(),
            Ok(&found),
            "{format}"
        );
        git(&repo, ["update-ref", "refs/heads/main", &base]);
        assert_eq!(
            listed(&repo, spelt, &tree, &against("refs/heads/main")).as_ref(),
            Ok(&found),
            "{format}"
        );
        listed(&repo, spelt, &tree, &against(&base[..12])).unwrap();

        // What the library does not list at all.
        // A wanted commit is walked: the commit, the wanted tree with the
        // five objects below it, then the tree of the commit with what is
        // new there.
        let both = [Start::Tree(&wanted), Start::Commit(&base)];
        let walked = listed(&repo, library, &both, &[]).unwrap();
        assert_eq!(walked.len(), 9, "{format}");
        assert_eq!((&*walked[0].oid, &walked[0].name), (&*base, &None));
        assert_eq!(lines(&walked[1..])[0], (&*wanted, ""), "{format}");
        assert_eq!(lines(&walked[1..])[6], (&*base_tree, ""), "{format}");
        let none = Expect::Git(NOTHING_WANTED);
        assert_eq!(listed(&repo, none, &[], &against(&base)), Ok(Vec::new()));
        assert_eq!(listed(&repo, none, &[], &[]), Ok(Vec::new()));

        // One id named as a directory and as a file, whichever comes
        // first, and a directory named as a file that is met nowhere else.
        let d = below(&repo, &base_tree, "d");
        let q = below(&repo, &wanted, "q");
        let entry = |mode: &str, name: &str, id: &str| {
            [mode.as_bytes(), b" ", name.as_bytes(), b"\0", &raw_id(id)].concat()
        };
        let bodies = [
            entry("100644", "file", &d),
            [entry("100644", "file", &q), entry("40000", "q", &q)].concat(),
            [entry("40000", "q", &q), entry("100644", "r", &q)].concat(),
            entry("40000", "dir", &blobs[2]),
            entry("100644", "file", &q),
            entry("100644", "file", &base),
        ];
        let trees = store.objects("tree", &bodies);
        let two = Expect::Git(TWO_KINDS);
        for wanted in &trees[..3] {
            let said = listed(&repo, two, &[Start::Tree(wanted)], &against(&base));
            println!("{format}: git says of two kinds: {said:?}");
        }
        let said = listed(
            &repo,
            odd,
            &[Start::Tree(&trees[3])],
            &[Start::Commit(&base)],
        );
        println!("{format}: git says of a file named as a directory: {said:?}");
        let said = listed(&repo, two, &[Start::Tree(&trees[3])], &against(&base));
        println!("{format}: git says of a known file named as a directory: {said:?}");
        let unstored = Expect::Git(UNSTORED_FILE);
        for wanted in &trees[4..] {
            let said = listed(&repo, unstored, &[Start::Tree(wanted)], &against(&base));
            println!("{format}: git says of another object named as a file: {said:?}");
        }

        // Without `--`, an argument that is also a file is ambiguous.
        let file = Expect::Git(NAMED_FILE);
        for name in [wanted.clone(), base.clone(), format!("{base}^{{tree}}")] {
            fs::write(repo.root.join(&name), "").unwrap();
            let refused = listed(&repo, file, &tree, &against(&base)).unwrap_err();
            assert!(refused.contains("both revision and filename"), "{refused}");
            fs::remove_file(repo.root.join(&name)).unwrap();
        }
        fs::create_dir(repo.root.join(&wanted)).unwrap();
        listed(&repo, file, &tree, &against(&base)).unwrap_err();
        fs::remove_dir(repo.root.join(&wanted)).unwrap();

        // More trees than one listing reads: two are wanted, two known.
        let many = Expect::Git(MANY_TREES);
        let ask = |most: usize, expect: Expect, wanted: &[Start<'_>], known: &[Start<'_>]| {
            crate::git::LISTED_TREES.set(Some(most));
            listed(&repo, expect, wanted, known).unwrap()
        };
        assert_eq!(ask(3, many, &tree, &against(&base)), found, "{format}");
        assert_eq!(ask(4, library, &tree, &against(&base)), found, "{format}");
        let parts = [Start::Tree(&d), Start::Tree(&q)];
        assert_eq!(ask(2, many, &tree, &parts).len(), 3, "{format}");
        assert_eq!(ask(3, library, &tree, &parts).len(), 3, "{format}");
        // A tree that is known is not read to be listed.
        let same_tree = [Start::Tree(&base_tree)];
        assert!(ask(1, many, &same_tree, &against(&base)).is_empty());
        assert!(ask(2, library, &same_tree, &against(&base)).is_empty());
        crate::git::LISTED_TREES.set(None);

        // Settings the listing reads, in the file of the repository and
        // in the file of the user, which the library never opens.
        let config = repo.root.join(".git/config");
        let plain = fs::read_to_string(&config).unwrap();
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert!(home.join(TEST_HOME).is_file());
        let read = Expect::Git(READ_BY_COMMAND);
        // The repository's own file is looked at when it is opened.
        let depth = Expect::Git("tree depth limit");
        let ask = |expect: Expect, at: &str| {
            let found_now = listed(&repo, expect, &tree, &against(&base));
            assert_eq!(found_now.as_ref(), Ok(&found), "{format} {at}");
        };
        for (settings, own, user) in [
            ("[core]\n\tmaxTreeDepth = 4096\n", depth, read),
            (
                "[remote \"x\"]\n\tpromisor = true\n",
                Expect::Git("promisor remote"),
                read,
            ),
            (
                "[remote \"x\"]\n\tpartialCloneFilter = blob:none\n",
                Expect::Git("promisor remote"),
                read,
            ),
            ("[diff]\n\trenames = copies\n", library, library),
            ("[log]\n\tshowRoot = false\n", library, library),
            ("[color]\n\tui = always\n", library, library),
            ("[mailmap]\n\tfile = /nowhere\n", library, library),
            ("[index]\n\tthreads = 4\n", library, library),
            ("[core]\n\thooksPath = hooks\n", library, library),
        ] {
            fs::write(&config, format!("{plain}{settings}")).unwrap();
            ask(own, settings);
            fs::write(&config, &plain).unwrap();
            fs::write(home.join(".gitconfig"), settings).unwrap();
            ask(user, settings);
            fs::remove_file(home.join(".gitconfig")).unwrap();
            ask(library, "plain again");
        }
        // A hooks path without a value, on which `git` dies.
        fs::write(home.join(".gitconfig"), "[core]\n\thooksPath\n").unwrap();
        let refused = listed(&repo, read, &tree, &against(&base)).unwrap_err();
        assert!(refused.contains("core.hookspath"), "{format}: {refused}");
        fs::remove_file(home.join(".gitconfig")).unwrap();
        // A small depth, which `git` may refuse the wanted tree for.
        fs::write(&config, format!("{plain}[core]\n\tmaxTreeDepth = 0\n")).unwrap();
        let small = listed(&repo, depth, &tree, &against(&base));
        println!("{format}: git says with no depth allowed: {small:?}");
        fs::write(&config, &plain).unwrap();
        ask(library, "plain at last");
    }
}

#[test]
fn listings_agree_in_every_shape() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let id = |name: &str| lab.id(name);
        let queries: [(Start<'_>, Vec<Start<'_>>); 5] = [
            (Start::Tree(id("tree")), against(id("first")).to_vec()),
            (
                Start::Tree(id("legacy-tree")),
                beside(id("second"), id("first")).to_vec(),
            ),
            (Start::Tree(id("empty-tree")), against(id("merge")).to_vec()),
            (
                Start::TreeOf(id("merge")),
                against(id("unrelated")).to_vec(),
            ),
            (
                Start::Tree(id("tree")),
                beside(id("side"), id("first")).to_vec(),
            ),
        ];
        let mut answered = Vec::new();
        for shape in lab.shapes() {
            let at = format!("{format} {}", shape.name);
            let mut answers = Vec::new();
            for (query, (wanted, known)) in queries.iter().enumerate() {
                let (found, taken) =
                    same(&shape.repo, &at, |repo| repo.new_objects(&[*wanted], known));
                assert_eq!(taken.len(), 1, "{at}");
                match shape.expect {
                    // A shallow copy does not have every object.
                    Expect::Library => assert!(
                        taken[0] == Route::Library
                            || shape.name == "shallow" && taken[0] == Route::Subprocess(MISSING),
                        "{at} query {query}: {taken:?}"
                    ),
                    Expect::Git(doubt) => {
                        assert_eq!(taken[0], Route::Subprocess(doubt), "{at} query {query}");
                    }
                    Expect::Unrouted => panic!("{at}"),
                }
                answers.push(found);
            }
            if usable(&shape.repo) && !["replace", "shallow", "reftable"].contains(&shape.name) {
                answered.push((shape.name, answers));
            }
        }
        let (_, first) = &answered[0];
        assert!(
            first.iter().all(|found| found.is_ok()),
            "{format}: {first:?}"
        );
        let names = |query: usize| -> Vec<&str> {
            let found = first[query].iter().flatten();
            found.filter_map(|object| object.name.as_deref()).collect()
        };
        assert_eq!(
            names(0),
            [
                "",
                "bin",
                "d",
                "d/nested",
                "d/nested/deep",
                "legacy",
                "link"
            ],
            "{format}"
        );
        for name in ["", "bin/run.sh", "d-", "d/nested/deep", "legacy", "link"] {
            assert!(names(3).contains(&name), "{format}: {name}");
        }
        assert_eq!(first[1].as_ref().unwrap().len(), 1, "{format}");
        assert_eq!(first[2].as_ref().unwrap().len(), 1, "{format}");
        assert_eq!(first[4].as_ref().unwrap().len(), 2, "{format}");
        assert!(answered.len() >= 9, "{format}: {}", answered.len());
        for (name, answers) in &answered {
            assert_eq!(answers, first, "{format} {name}");
        }
    }
}

#[test]
fn listings_see_what_git_wrote_since() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("fresh-listings");
        let library = Expect::Library;
        let (first, merge) = (lab.id("first"), lab.id("merge"));
        let whole = [Start::Tree(lab.id("tree"))];
        let before = listed(&repo, library, &whole, &against(first)).unwrap();
        assert_eq!(before.len(), 7, "{format}");

        // New objects, kept by no ref.
        let mut store = Store::new(&repo);
        let added = store_tree(
            &mut store,
            &[("fresh.dvc", "100644", 0), ("in/it", "100755", 1)],
        );
        let kept = store_tree(&mut store, &[("kept.dvc", "100644", 2)]);
        let commit = git_fed(
            &repo,
            &["commit-tree", &kept, "-p", merge, "-m", "kept"],
            b"",
        );
        let (added, kept) = ([Start::Tree(&added)], [Start::Tree(&kept)]);
        let ask = |step: &str| {
            let at = format!("{format} {step}");
            assert_eq!(
                listed(&repo, library, &whole, &against(first)).as_ref(),
                Ok(&before),
                "{at}"
            );
            let found = listed(&repo, library, &kept, &against(merge)).unwrap();
            assert_eq!(found.len(), 2, "{at}");
            let found = listed(&repo, library, &kept, &against(&commit));
            assert_eq!(found, Ok(Vec::new()), "{at}");
        };
        ask("new objects");
        let fresh = listed(&repo, library, &added, &against(merge)).unwrap();
        assert_eq!(fresh.len(), 4, "{format}");
        git(&repo, ["update-ref", "refs/heads/main", &commit]);
        git(&repo, ["repack", "-a", "-d", "-q"]);
        ask("repacked");
        assert_eq!(
            listed(&repo, library, &added, &against(merge)).as_ref(),
            Ok(&fresh),
            "{format}"
        );
        git(&repo, ["pack-refs", "--all", "--prune"]);
        git(&repo, ["gc", "-q", "--prune=now"]);
        ask("collected");
        // What no ref kept is gone, and the library does not remember it.
        let gone = listed(&repo, Expect::Git(MISSING), &added, &against(merge));
        gone.unwrap_err();
        // A base whose file is gone while a wanted tree still names it.
        let mut store = Store::new(&repo);
        let again = store_tree(
            &mut store,
            &[("fresh.dvc", "100644", 0), ("in/it", "100755", 1)],
        );
        assert_eq!(again, added[0].revision());
        assert_eq!(
            listed(&repo, library, &added, &against(merge)).as_ref(),
            Ok(&fresh),
            "{format}"
        );
    }
}

/// One handle shared by threads that list while `git` adds commits and
/// rewrites the packs: every answer is the one `git` gives for the same
/// ids.
#[test]
fn threads_list_through_one_handle_while_git_rewrites_the_store() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = &lab.copy("threads-listings");
        let mut store = Store::new(repo);
        let mut random = Random(format.len() as u64 + 40);
        let old = Node::grown(&mut random, 0);
        let mut new = old.clone();
        for _ in 0..4 {
            new.mutate(&mut random, 0);
        }
        let trees = store.trees(&[&old, &new]);
        let commits = store.commits(&trees);
        // Kept from the collections the writer starts.
        for commit in &commits {
            git(
                repo,
                ["update-ref", &format!("refs/heads/keep-{commit}"), commit],
            );
        }
        let (first, merge, tree) = (lab.id("first"), lab.id("merge"), lab.id("tree"));
        let by_git = |wanted: &str, known: &[Start<'_>]| {
            with_backend(Choice::Subprocess, || {
                repo.new_objects(&[Start::Tree(wanted)], known)
            })
            .unwrap()
        };
        let whole = by_git(tree, &against(first));
        let changed = by_git(&trees[1], &against(&commits[0]));
        let beside_first = by_git(&trees[1], &beside(&commits[0], first));
        assert!(!whole.is_empty() && !changed.is_empty(), "{format}");
        let latest = Mutex::new(merge.to_owned());
        let done = AtomicBool::new(false);

        let answered = std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                let mut parent = merge.to_owned();
                for round in 0..16 {
                    let tree = if round % 2 == 0 { &trees[0] } else { &trees[1] };
                    let message = format!("round {round}");
                    let commit = ["commit-tree", tree, "-p", &parent, "-m", &message];
                    parent = git_fed(repo, &commit, b"");
                    git(repo, ["update-ref", "refs/heads/churn", &parent]);
                    *latest.lock().unwrap() = parent.clone();
                    git(repo, ["repack", "-a", "-d", "-q"]);
                    git(repo, ["gc", "-q", "--prune=now"]);
                }
                done.store(true, Ordering::Relaxed);
            });
            let readers: Vec<_> = (0..8)
                .map(|reader| {
                    let (whole, changed, beside_first) = (&whole, &changed, &beside_first);
                    let (trees, commits, latest, done) = (&trees, &commits, &latest, &done);
                    let by_git = &by_git;
                    scope.spawn(move || {
                        let list = |wanted: &str, known: &[Start<'_>]| {
                            repo.new_objects(&[Start::Tree(wanted)], known).unwrap()
                        };
                        let ask = |call: usize| match (call + reader) % 4 {
                            0 => assert_eq!(&list(tree, &against(first)), whole),
                            1 => assert_eq!(&list(&trees[1], &against(&commits[0])), changed),
                            2 => assert_eq!(
                                &list(&trees[1], &beside(&commits[0], first)),
                                beside_first
                            ),
                            _ => {
                                let tip = latest.lock().unwrap().clone();
                                let known = beside(&tip, first);
                                assert_eq!(list(&trees[1], &known), by_git(&trees[1], &known));
                            }
                        };
                        let ((), taken) = routes(|| {
                            with_backend(Choice::Library, || {
                                let mut call = 0;
                                while call < 200 || !done.load(Ordering::Relaxed) {
                                    ask(call);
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
            writer.join().unwrap();
            readers
                .into_iter()
                .map(|reader| reader.join().unwrap())
                .collect::<Vec<_>>()
        });
        println!("{format}: (answered by the library, queries) per thread: {answered:?}");
        for (library, queries) in answered {
            assert!(queries >= 200, "{format}: {queries}");
            assert!(library >= 20, "{format}: {library} of {queries}");
        }
    }
}

/// What the caller does with a listing: it has `git` pack the objects and
/// counts the bytes. Both listings make the same pack.
#[test]
fn both_listings_pack_to_the_same_size() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        let mut store = Store::new(&repo);
        let tree = store_tree(&mut store, &[("a", "100644", 0), ("d/x", "100644", 2)]);
        let base = commit(&mut store, &tree);
        let wanted = store.tree(&Node::Tree(BTreeMap::from([
            (b"a".to_vec(), Node::Leaf("100644", 0)),
            (b"n\xff".to_vec(), Node::Leaf("100644", 1)),
            (b"l\nf".to_vec(), Node::Leaf("100755", 3)),
            (b"\nfirst".to_vec(), Node::Leaf("120000", 4)),
            (
                b"with space".to_vec(),
                Node::of(&[("in it", "100644", 5), ("x", "100644", 2)]),
            ),
        ])));
        let packed = |choice: Choice| {
            let (objects, taken) = routes(|| {
                with_backend(choice, || {
                    repo.new_objects(&[Start::Tree(&wanted)], &against(&base))
                })
            });
            let objects = objects.unwrap();
            let input: String = objects
                .iter()
                .map(|object| match &object.name {
                    Some(name) if !name.is_empty() => format!("{} {name}\n", object.oid),
                    _ => format!("{}\n", object.oid),
                })
                .collect();
            let pack = ["-c", "pack.threads=1", "pack-objects", "--stdout", "-q"];
            let pack = repo.run_bytes(pack, Some(input.as_bytes())).unwrap();
            (objects, pack.stdout, taken)
        };
        let (by_git, git_pack, _) = packed(Choice::Subprocess);
        let (by_library, library_pack, taken) = packed(Choice::Library);
        assert_eq!(taken.len(), 1, "{format}");
        assert_eq!(taken[0].1, Route::Library, "{format}");
        assert_eq!(by_library, by_git, "{format}");
        assert_eq!(by_git.len(), 6, "{format}");
        assert!(git_pack.len() > 100, "{format}");
        assert_eq!(library_pack.len(), git_pack.len(), "{format}");
    }
}
