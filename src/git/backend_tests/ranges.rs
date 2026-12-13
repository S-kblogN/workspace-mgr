//! Ranges: the commits `git rev-list <tips> --not <bases>` prints, in its
//! order, and the objects it lists below them.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::diffs::fresh;
use super::generated::{Dag, FIRST_TIME, Node, Store, Times, commit_body, seeds};
use super::objects::{absent, same, usable};
use super::trees::{Random, literal};
use super::*;
use crate::git::{COMMITS_READ, ListedObject, Start};

const MISSING: &str = "the library does not find the object";
const NOT_A_COMMIT: &str = "the revision does not name a commit";
const ODD_OBJECT: &str = "a commit or tag the library does not vouch for";
const LONG_HISTORY: &str = "the history is long";
const SHALLOW: &str = "a shallow repository";
const NAMED_FILE: &str = "a file has the name of a revision";
const ODD_ID: &str = "an object id git reads in its own way";

type Shown = std::result::Result<Vec<String>, String>;
type Listed = std::result::Result<Vec<ListedObject>, String>;

fn range(repo: &GitRepo, expect: Expect, wanted: &[&str], excluded: &[&str]) -> Shown {
    agree(repo, expect, |repo| repo.range(wanted, excluded))
}

/// The first form the callers ask in: what a branch has that its base and
/// the tree of its base have not.
fn against(base: &str) -> [Start<'_>; 2] {
    [Start::Commit(base), Start::TreeOf(base)]
}

fn listed(repo: &GitRepo, expect: Expect, tips: &[&str], known: &[Start<'_>]) -> Listed {
    let wanted: Vec<Start<'_>> = tips.iter().map(|tip| Start::Commit(tip)).collect();
    agree(repo, expect, |repo| repo.new_objects(&wanted, known))
}

/// The commits a listing starts with.
fn commits(objects: &[ListedObject]) -> Vec<String> {
    let commits = objects.iter().take_while(|object| object.name.is_none());
    commits.map(|object| object.oid.clone()).collect()
}

/// A history built commit by commit, each under a short name. Every commit
/// has a tree of its own, with a directory that has the same content in
/// all of them under another name.
struct Made<'a> {
    repo: &'a GitRepo,
    store: Store<'a>,
    label: &'static str,
    ids: BTreeMap<String, String>,
}

impl<'a> Made<'a> {
    fn new(repo: &'a GitRepo, label: &'static str) -> Self {
        Self {
            repo,
            store: Store::new(repo),
            label,
            ids: BTreeMap::new(),
        }
    }

    fn tree(&mut self, name: &str) -> String {
        let at = self.ids.len();
        let below = format!("{name}/x");
        let files = [
            ("f", "100644", at % 6),
            (below.as_str(), "100644", 0),
            ("same/y", "100755", 1),
        ];
        self.store.tree(&Node::of(&files))
    }

    /// A commit `time` seconds after the first time.
    fn add(&mut self, name: &str, parents: &[&str], time: i64) -> String {
        let tree = self.tree(name);
        let above: Vec<&str> = parents.iter().map(|parent| self.id(parent)).collect();
        let message = format!("{} {name}", self.label);
        let id = self
            .store
            .commit(&tree, &above, FIRST_TIME + time, &message);
        self.ids.insert(name.to_owned(), id.clone());
        id
    }

    /// A commit with the head given after its tree, stored as it is.
    fn odd(&mut self, name: &str, head: &str) -> String {
        let tree = self.tree(name);
        let content = format!("tree {tree}\n{head}\n{} {name}\n", self.label);
        let id = literal(self.repo, "commit", content.as_bytes());
        self.ids.insert(name.to_owned(), id.clone());
        id
    }

    fn chain(&mut self, prefix: &str, length: usize, from: Option<&str>, time: i64) {
        let mut parent = from.map(str::to_owned);
        for index in 0..length {
            let name = format!("{prefix}{index}");
            let parents: Vec<&str> = parent.iter().map(String::as_str).collect();
            self.add(&name, &parents, time + 10 * index as i64);
            parent = Some(name);
        }
    }

    fn id(&self, name: &str) -> &str {
        &self.ids[name]
    }

    fn names(&self, ids: &[String]) -> Vec<&str> {
        let name = |id: &String| self.ids.iter().find(|(_, known)| *known == id).unwrap().0;
        ids.iter().map(|id| name(id).as_str()).collect()
    }

    /// The commits of a range through both backends, by their names.
    fn range(&self, wanted: &[&str], excluded: &[&str]) -> Vec<&str> {
        let ids =
            |names: &[&str]| -> Vec<&str> { names.iter().map(|name| self.id(name)).collect() };
        let shown = range(self.repo, Expect::Library, &ids(wanted), &ids(excluded));
        let at = format!("{} {wanted:?} {excluded:?}", self.label);
        self.names(&shown.unwrap_or_else(|error| panic!("{at}: {error}")))
    }

    /// One tip and one base: the range, and the objects listed below it
    /// in the form the callers ask and without the tree of the base. Each
    /// listing has to start with the commits of the range.
    fn both(&self, tip: &str, base: &str) -> Vec<&str> {
        let shown = self.range(&[tip], &[base]);
        let (tip, base) = (self.id(tip), self.id(base));
        for known in [&against(base)[..], &[Start::Commit(base)]] {
            let objects = listed(self.repo, Expect::Library, &[tip], known).unwrap();
            assert_eq!(self.names(&commits(&objects)), shown, "{}", self.label);
            if !shown.is_empty() {
                assert!(objects.len() > shown.len(), "{}", self.label);
            }
        }
        shown
    }
}

#[test]
fn constructed_ranges_are_walked_the_same() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);

        let mut line = Made::new(&repo, "linear");
        line.chain("c", 8, None, 0);
        line.chain("u", 2, None, 35);
        assert_eq!(line.both("c7", "c3"), ["c7", "c6", "c5", "c4"], "{format}");
        assert!(line.both("c7", "c7").is_empty(), "{format}");
        assert!(line.both("c3", "c7").is_empty(), "{format}");
        assert!(line.both("c0", "c0").is_empty(), "{format}");
        assert_eq!(line.both("c1", "c0"), ["c1"], "{format}");
        // A tip that is a root, alone and against another history.
        assert_eq!(line.range(&["c0"], &[]), ["c0"], "{format}");
        assert_eq!(line.both("c0", "u1"), ["c0"], "{format}");
        assert_eq!(line.both("u1", "c7"), ["u1", "u0"], "{format}");
        assert_eq!(
            line.both("c7", "u1"),
            ["c7", "c6", "c5", "c4", "c3", "c2", "c1", "c0"],
            "{format}"
        );
        assert_eq!(line.range(&["c2", "u0"], &[]).len(), 4, "{format}");
        assert_eq!(line.range(&["c7", "c7", "c2"], &["c5", "c5"]).len(), 2);
        // All of a history, with the objects of every commit.
        let whole = listed(&repo, Expect::Library, &[line.id("u1")], &[]).unwrap();
        assert_eq!(line.names(&commits(&whole)), ["u1", "u0"], "{format}");
        // Two commits, their trees with a file `f` each, and once the two
        // directories with a file each that all trees have.
        assert_eq!(whole.len(), 2 + 2 * 2 + 4, "{format}");
        // The tree of an excluded commit that is no parent of a commit
        // of the range is not known: what it shares is listed again.
        let apart = listed(
            &repo,
            Expect::Library,
            &[line.id("u1")],
            &[Start::Commit(line.id("c7"))],
        );
        assert_eq!(apart.unwrap(), whole, "{format}");
        let known = listed(
            &repo,
            Expect::Library,
            &[line.id("u1")],
            &against(line.id("c7")),
        );
        assert_eq!(known.unwrap().len(), 2 + 2 * 2, "{format}");
        // A parent's tree is, with or without it being named.
        let next = listed(
            &repo,
            Expect::Library,
            &[line.id("c4")],
            &[Start::Commit(line.id("c3"))],
        );
        assert_eq!(next.unwrap().len(), 1 + 2, "{format}");
        // Wanted trees come before the trees of the commits.
        let tree = git(&repo, ["rev-parse", &format!("{}^{{tree}}", line.id("u0"))]);
        let wanted = [
            Start::Commit(line.id("c1")),
            Start::Tree(&tree),
            Start::TreeOf(line.id("c5")),
        ];
        let mixed = agree(&repo, Expect::Library, |repo| {
            repo.new_objects(&wanted, &against(line.id("c0")))
        });
        let mixed = mixed.unwrap();
        assert_eq!(mixed[0].name, None, "{format}");
        assert_eq!(mixed[1].oid, tree, "{format}");

        let mut merge = Made::new(&repo, "merge");
        merge.add("r", &[], 0);
        merge.add("a1", &["r"], 10);
        merge.add("b1", &["r"], 11);
        merge.add("a2", &["a1"], 20);
        merge.add("b2", &["b1"], 21);
        merge.add("m", &["a2", "b2"], 30);
        merge.add("x1", &["a2", "b2"], 31);
        merge.add("x2", &["b2", "a2"], 32);
        merge.add("xx", &["x1", "x2"], 40);
        merge.add("o", &["a2", "b2", "x1", "x2", "m"], 50);
        // `git commit-tree` drops a parent that is named twice.
        let who = format!("Lab <lab@example.invalid> {} +0000", FIRST_TIME + 51);
        let (a2, b1) = (merge.id("a2").to_owned(), merge.id("b1").to_owned());
        let head =
            format!("parent {a2}\nparent {a2}\nparent {b1}\nauthor {who}\ncommitter {who}\n");
        merge.odd("twice", &head);
        assert_eq!(merge.both("m", "a2"), ["m", "b2", "b1"], "{format}");
        assert_eq!(merge.both("m", "b1"), ["m", "b2", "a2", "a1"], "{format}");
        assert_eq!(merge.both("xx", "x1"), ["xx", "x2"], "{format}");
        assert_eq!(merge.both("o", "m"), ["o", "x2", "x1"], "{format}");
        assert_eq!(merge.both("o", "xx"), ["o", "m"], "{format}");
        assert_eq!(merge.both("twice", "a1"), ["twice", "a2", "b1"], "{format}");
        assert_eq!(merge.both("twice", "a2"), ["twice", "b1"], "{format}");
        assert_eq!(merge.both("o", "twice").len(), 5, "{format}");
        assert_eq!(merge.range(&["o"], &[]).len(), 9, "{format}");
        assert_eq!(merge.range(&["xx", "o"], &[]).len(), 10, "{format}");
        assert_eq!(merge.range(&["x1", "x2"], &["a2", "b2"]), ["x2", "x1"]);
        assert_eq!(merge.range(&["o"], &["a1", "b1"]).len(), 6, "{format}");
        assert_eq!(merge.range(&["o", "r"], &["o"]).len(), 0, "{format}");

        let mut roots = Made::new(&repo, "roots");
        roots.add("p", &[], 0);
        roots.add("q", &[], 5);
        roots.add("p1", &["p"], 10);
        roots.add("q1", &["q"], 11);
        roots.add("j", &["p1", "q1"], 20);
        assert_eq!(roots.both("j", "p"), ["j", "q1", "p1", "q"], "{format}");
        assert_eq!(roots.both("p1", "q1"), ["p1", "p"], "{format}");
        assert_eq!(roots.range(&["j"], &[]), ["j", "q1", "p1", "q", "p"]);
        assert_eq!(roots.range(&["p1", "q1"], &[]).len(), 4, "{format}");

        // One time everywhere: the order in which commits are queued
        // decides.
        let mut ties = Made::new(&repo, "ties");
        ties.add("r", &[], 0);
        for name in ["a", "b", "c"] {
            ties.add(name, &["r"], 0);
        }
        ties.add("m1", &["a", "b"], 0);
        ties.add("m2", &["b", "c"], 0);
        ties.add("t", &["m1", "m2"], 0);
        ties.add("t2", &["m2", "m1"], 0);
        assert_eq!(
            ties.range(&["t"], &[]),
            ["t", "m1", "m2", "a", "b", "c", "r"],
            "{format}"
        );
        assert_eq!(
            ties.range(&["t2"], &[]),
            ["t2", "m2", "m1", "b", "c", "a", "r"],
            "{format}"
        );
        assert_eq!(
            ties.range(&["m1", "m2"], &[])[..2],
            ["m1", "m2"],
            "{format}"
        );
        assert_eq!(
            ties.range(&["m2", "m1"], &[])[..2],
            ["m2", "m1"],
            "{format}"
        );
        assert_eq!(ties.range(&["c", "a", "b"], &[]), ["c", "a", "b", "r"]);
        assert_eq!(ties.both("t", "m1"), ["t", "m2", "c"], "{format}");
        assert_eq!(
            ties.both("t2", "a"),
            ["t2", "m2", "m1", "b", "c"],
            "{format}"
        );
        assert_eq!(ties.range(&["t", "t2"], &["m1", "c"]), ["t", "t2", "m2"]);
        ties.both("m1", "m2");
        ties.both("r", "t");
        for tips in [["m1", "m2"], ["m2", "m1"]] {
            let tips = tips.map(|tip| ties.id(tip));
            let found = listed(&repo, Expect::Library, &tips, &against(ties.id("r")));
            let found = commits(&found.unwrap());
            assert_eq!(found.len(), 5, "{format}");
            assert_eq!(found[..2], tips.map(str::to_owned), "{format}");
        }

        // Children that are older than their parents.
        let mut skew = Made::new(&repo, "skew");
        skew.add("r", &[], 100);
        skew.add("a", &["r"], 50);
        skew.add("b", &["a"], 200);
        skew.add("c", &["b"], 10);
        skew.add("s", &["r"], 5);
        skew.add("m", &["c", "s"], 0);
        skew.add("u", &["r"], 300);
        assert_eq!(skew.range(&["m"], &[]), ["m", "c", "b", "a", "r", "s"]);
        assert_eq!(skew.both("m", "a"), ["m", "c", "b", "s"], "{format}");
        assert_eq!(skew.both("m", "s"), ["m", "c", "b", "a"], "{format}");
        assert_eq!(skew.range(&["m", "u"], &["b"]), ["u", "m", "c", "s"]);
        assert_eq!(skew.both("u", "m"), ["u"], "{format}");

        // The base reaches `r` only through twelve commits that are all
        // older than `r`. `git` stops looking five commits below the base
        // and prints `r`, which the base reaches; so must the library.
        let mut slop = Made::new(&repo, "slop");
        slop.add("r", &[], 1000);
        let mut below = "r".to_owned();
        for index in 0..12 {
            let name = format!("h{index}");
            slop.add(&name, &[&below], 900 - index);
            below = name;
        }
        slop.add("v", &["r"], 2000);
        slop.add("w", &["h11"], 3000);
        slop.add("z", &["v", "w"], 4000);
        assert_eq!(slop.both("z", "h11"), ["z", "w", "v", "r"], "{format}");
        assert_eq!(slop.both("v", "w"), ["v", "r"], "{format}");
        // Six commits below `r` the base still excludes it, after the
        // walk took it; seven below, no more.
        assert_eq!(slop.both("v", "h4"), ["v"], "{format}");
        assert_eq!(slop.both("v", "h5"), ["v"], "{format}");
        assert_eq!(slop.both("v", "h6"), ["v", "r"], "{format}");
        assert_eq!(slop.both("w", "v").len(), 13, "{format}");
        // `r` is listed with its tree: nothing took that tree for known.
        let objects = listed(
            &repo,
            Expect::Library,
            &[slop.id("z")],
            &[Start::Commit(slop.id("h11"))],
        );
        let objects = objects.unwrap();
        let tree = git(&repo, ["rev-parse", &format!("{}^{{tree}}", slop.id("r"))]);
        assert!(objects.iter().any(|object| object.oid == tree), "{format}");
    }
}

/// A walk that takes nothing ends a few commits below where it knows so,
/// and a short range on a long history is short.
#[test]
fn a_range_reads_few_commits_below_its_base() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        let mut line = Made::new(&repo, "long");
        line.chain("c", 40, None, 0);
        let read = |tip: &str, base: &str| {
            let shown = line.range(&[tip], &[base]).len();
            (shown, COMMITS_READ.get())
        };
        // From the base down to the tip, and five more.
        assert_eq!(read("c30", "c35"), (0, 9), "{format}");
        assert_eq!(read("c30", "c30"), (0, 6), "{format}");
        assert_eq!(read("c39", "c36"), (3, 9), "{format}");
        assert_eq!(read("c2", "c0"), (2, 3), "{format}");
        assert_eq!(read("c39", "c1"), (38, 40), "{format}");
    }
}

/// Commits `git` reads by rules of its own: their time orders its walk.
#[test]
fn a_range_over_a_commit_git_would_not_write_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        let mut made = Made::new(&repo, "odd");
        made.chain("c", 4, None, 0);
        let who = "Lab <lab@example.invalid>";
        let parent = made.id("c1").to_owned();
        let heads = [
            format!("parent {parent}\nauthor {who} 1 +0000\ncommitter {who} -5 +0000\n"),
            format!(
                "parent {parent}\nauthor {who} 1 +0000\n\
                 committer {who} 99999999999999999999 +0000\n"
            ),
            format!("parent {parent}\nauthor {who} 1 +0000\n"),
            format!("parent {parent}\ncommitter {who} 1700000005 +0000\n"),
            format!("parent {parent}\n"),
        ];
        let doubt = Expect::Git(ODD_OBJECT);
        for (index, head) in heads.iter().enumerate() {
            let name = format!("odd{index}");
            let odd = made.odd(&name, head);
            let above = made.add(&format!("above{index}"), &[&name], 100);
            let at = format!("{format} {index}");
            let (c0, c3) = (made.id("c0"), made.id("c3"));
            for (tip, base) in [
                (odd.as_str(), c0),
                (above.as_str(), c0),
                (c3, odd.as_str()),
                (c3, above.as_str()),
                (above.as_str(), c3),
            ] {
                let shown = range(&repo, doubt, &[tip], &[base]);
                let objects = listed(&repo, doubt, &[tip], &against(base));
                println!("{at}: git says {shown:?}");
                assert_eq!(shown.is_ok(), objects.is_ok(), "{at} {tip} {base}");
                if let (Ok(shown), Ok(objects)) = (shown, objects) {
                    assert_eq!(commits(&objects), shown, "{at}");
                }
            }
        }
        // The walk ends five commits below the base. An odd commit that
        // is further down is not read.
        made.chain("k", 7, Some("above0"), 200);
        let (tip, base) = (made.id("k6"), made.id("k5"));
        let shown = range(&repo, Expect::Library, &[tip], &[base]);
        assert_eq!(shown, Ok(vec![tip.to_owned()]), "{format}");
        let shown = range(&repo, doubt, &[tip], &[made.id("k3")]);
        assert_eq!(shown.unwrap().len(), 3, "{format}");
    }
}

fn unstore(repo: &GitRepo, id: &str) {
    fs::remove_file(repo.root.join(".git/objects").join(&id[..2]).join(&id[2..])).unwrap();
}

#[test]
fn a_range_over_what_is_not_a_stored_commit_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        let mut made = Made::new(&repo, "holes");
        made.chain("c", 6, None, 0);
        made.chain("t", 2, Some("c5"), 100);
        made.chain("gone", 1, Some("c5"), 300);
        made.chain("over", 1, Some("gone0"), 400);
        let id = |name: &str| made.id(name).to_owned();
        let (c0, c1, c5, t1) = (id("c0"), id("c1"), id("c5"), id("t1"));
        let missing = Expect::Git(MISSING);
        let whole = range(&repo, Expect::Library, &[&t1], &[&c5]).unwrap();
        assert_eq!(whole.len(), 2, "{format}");

        // A parent of an excluded commit: `git` walks on without it.
        unstore(&repo, &id("c4"));
        assert_eq!(range(&repo, missing, &[&t1], &[&c5]).as_ref(), Ok(&whole));
        let objects = listed(&repo, missing, &[&t1], &against(&c5)).unwrap();
        assert_eq!(commits(&objects), whole, "{format}");
        // A parent of a wanted commit, and a tip.
        let refused = range(&repo, missing, &[&c5], &[&c0]).unwrap_err();
        println!("{format}: git says of a parent that is not stored: {refused}");
        listed(&repo, missing, &[&c5], &against(&c0)).unwrap_err();
        unstore(&repo, &id("gone0"));
        range(&repo, missing, &[&id("over0")], &[&c5]).unwrap_err();
        range(&repo, missing, &[&id("gone0")], &[&c5]).unwrap_err();
        listed(&repo, missing, &[&id("gone0")], &against(&c5)).unwrap_err();
        let nowhere = absent(&c5);
        range(&repo, missing, &[&nowhere], &[&c0]).unwrap_err();
        range(&repo, missing, &[&c1], &[&nowhere]).unwrap_err();
        range(&repo, missing, &[&c1], &[&id("gone0")]).unwrap_err();
        // What is stored above the holes is walked as before.
        assert_eq!(
            range(&repo, Expect::Library, &[&c1], &[&c0]),
            Ok(vec![c1.clone()])
        );

        // Other kinds of object where a commit is asked for.
        git(&repo, ["tag", "-a", "--no-sign", "-m", "t", "t", &c1]);
        let tag = git(&repo, ["rev-parse", "refs/tags/t"]);
        let tree = git(&repo, ["rev-parse", &format!("{c1}^{{tree}}")]);
        let blob = git(&repo, ["rev-parse", &format!("{c1}:f")]);
        let other = Expect::Git(NOT_A_COMMIT);
        assert_eq!(range(&repo, other, &[&tag], &[&c0]), Ok(vec![c1.clone()]));
        assert_eq!(range(&repo, other, &[&c1], &[&tag]), Ok(Vec::new()));
        for odd in [&tag, &tree, &blob] {
            for (tips, bases) in [([odd], [&c0]), ([&c1], [odd])] {
                let (tips, bases) = (tips.map(String::as_str), bases.map(String::as_str));
                let shown = range(&repo, other, &tips, &bases);
                let known = [Start::Commit(bases[0])];
                let objects = listed(&repo, other, &tips, &known);
                println!("{format}: git says of another kind: {shown:?} {objects:?}");
            }
        }

        // Other spellings, and an argument that is also a file.
        let spelt = Expect::Git(ODD_ID);
        git(&repo, ["update-ref", "refs/heads/main", &c1]);
        for tip in [&c1.to_uppercase(), "refs/heads/main", "HEAD", &c1[..12]] {
            assert_eq!(range(&repo, spelt, &[tip], &[&c0]), Ok(vec![c1.clone()]));
            assert_eq!(range(&repo, spelt, &[&c1], &[tip]), Ok(Vec::new()));
        }
        let file = Expect::Git(NAMED_FILE);
        for name in [&c1, &c0] {
            fs::write(repo.root.join(name), "").unwrap();
            let refused = range(&repo, file, &[&c1], &[&c0]).unwrap_err();
            assert!(refused.contains("both revision and filename"), "{refused}");
            listed(&repo, file, &[&c1], &against(&c0)).unwrap_err();
            fs::remove_file(repo.root.join(name)).unwrap();
        }
        assert_eq!(range(&repo, Expect::Library, &[&c1], &[&c0]), Ok(vec![c1]));
    }
}

/// A history longer than the library reads goes to `git`; a short range
/// on top of it does not.
#[test]
fn a_long_range_is_left_to_git() {
    if !alone!() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let repo = init(directory.path(), "sha1");
    let mut script = String::new();
    for mark in 1..=600 {
        script.push_str(&format!(
            "commit refs/heads/long\nmark :{mark}\n\
             committer Lab <lab@example.invalid> {} +0000\ndata 0\n",
            FIRST_TIME + mark
        ));
        if mark > 1 {
            script.push_str(&format!("from :{}\n", mark - 1));
        }
        script.push_str(&format!("M 100644 inline f\ndata 4\n{mark:04}\n"));
    }
    git_fed(&repo, &["fast-import", "--quiet"], script.as_bytes());
    let at = |back: usize| git(&repo, ["rev-parse", &format!("refs/heads/long~{back}")]);
    let (tip, root, near) = (at(0), at(599), at(3));
    let long = Expect::Git(LONG_HISTORY);
    let library = Expect::Library;
    assert_eq!(range(&repo, long, &[&tip], &[&root]).unwrap().len(), 599);
    assert_eq!(range(&repo, long, &[&tip], &[]).unwrap().len(), 600);
    let objects = listed(&repo, long, &[&tip], &against(&root)).unwrap();
    assert_eq!(objects.len(), 3 * 599);
    // Three commits on top of all the others.
    assert_eq!(range(&repo, library, &[&tip], &[&near]).unwrap().len(), 3);
    assert_eq!(COMMITS_READ.get(), 9);
    let objects = listed(&repo, library, &[&tip], &against(&near)).unwrap();
    assert_eq!(objects.len(), 9);
    // The bound is on the commits read: 506 shown and 6 below them.
    assert_eq!(
        range(&repo, library, &[&tip], &[&at(506)]).unwrap().len(),
        506
    );
    assert_eq!(COMMITS_READ.get(), 512);
    assert_eq!(range(&repo, long, &[&tip], &[&at(507)]).unwrap().len(), 507);
    // A tip far below the base: `git` walks all the way down to it.
    assert_eq!(range(&repo, library, &[&at(400)], &[&tip]), Ok(Vec::new()));
    assert_eq!(range(&repo, long, &[&root], &[&tip]), Ok(Vec::new()));
}

/// A replace ref, a grafts file and a `shallow` file change the history
/// `git` walks.
#[test]
fn a_grafted_range_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, side, merge) = (lab.id("first"), lab.id("side"), lab.id("merge"));
        let ask = |repo: &GitRepo, expect: Expect| {
            let shown = range(repo, expect, &[merge], &[side]).unwrap();
            let objects = listed(repo, expect, &[merge], &against(side)).unwrap();
            assert_eq!(commits(&objects), shown, "{format}");
            shown
        };
        let stored = ask(&lab.repo, Expect::Library);
        assert_eq!(stored.len(), 3, "{format}");

        let replaced = lab.copy("replace-graft");
        git(&replaced, ["replace", "--graft", merge, first]);
        let grafted = ask(&replaced, Expect::Git("replace refs"));
        assert_eq!(grafted, [merge], "{format}");

        let grafts = lab.copy("grafts-file");
        fs::create_dir_all(grafts.root.join(".git/info")).unwrap();
        let graft = format!("{merge} {first}\n");
        fs::write(grafts.root.join(".git/info/grafts"), graft).unwrap();
        assert_eq!(
            ask(&grafts, Expect::Git("grafts file")),
            grafted,
            "{format}"
        );

        let cut = lab.copy("shallow-file");
        fs::write(cut.root.join(".git/shallow"), format!("{merge}\n")).unwrap();
        assert_eq!(ask(&cut, Expect::Git(SHALLOW)), grafted, "{format}");
        // A listing that walks nothing does not ask about the history.
        let tree = [Start::Tree(lab.id("tree"))];
        agree(&cut, Expect::Library, |repo| {
            repo.new_objects(&tree, &against(first))
        })
        .unwrap();
    }
}

/// The library reads no commit-graph file, so a damaged one cannot change
/// what it answers: always what the commits say. `git` follows the file,
/// and then answers the same, something else, or fails; that difference is
/// a recorded one, and how often each happens is printed.
#[test]
fn a_damaged_commit_graph_file_does_not_reach_a_range() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("graph");
        let pairs = [("merge", "first"), ("merge", "side"), ("third", "side")];
        let ask = |choice: Choice| {
            routes(|| {
                with_backend(choice, || {
                    let ask = |(tip, base): &(&str, &str)| {
                        let (tip, base) = (lab.id(tip), lab.id(base));
                        let shown = repo.range(&[tip], &[base]);
                        let objects = repo.new_objects(&[Start::Commit(tip)], &against(base));
                        (shown.ok(), objects.ok())
                    };
                    pairs.iter().map(ask).collect::<Vec<_>>()
                })
            })
        };
        let (stored, _) = ask(Choice::Subprocess);
        assert!(
            stored
                .iter()
                .all(|(shown, objects)| shown.is_some() && objects.is_some())
        );
        git(&repo, ["commit-graph", "write", "--reachable"]);
        assert_eq!(ask(Choice::Library).0, stored, "{format}");
        let file = repo.root.join(".git/objects/info/commit-graph");
        let whole = fs::read(&file).unwrap();
        let (mut equal, mut other, mut failed) = (0, 0, 0);
        for at in (8..whole.len()).step_by(whole.len() / 24) {
            let mut damaged = whole.clone();
            damaged[at] ^= 0x55;
            fs::remove_file(&file).unwrap();
            fs::write(&file, damaged).unwrap();
            let (found, taken) = ask(Choice::Library);
            assert_eq!(found, stored, "{format} byte {at}");
            assert_eq!(taken.len(), 2 * pairs.len(), "{format} byte {at}");
            assert!(taken.iter().all(|(_, route)| *route == Route::Library));
            for (by_git, stored) in ask(Choice::Subprocess).0.iter().zip(&stored) {
                match by_git {
                    (Some(_), Some(_)) if by_git == stored => equal += 1,
                    (Some(_), Some(_)) => other += 1,
                    _ => failed += 1,
                }
            }
        }
        println!(
            "{format}: with a damaged commit-graph file git answers as from the commits \
             {equal} times, otherwise {other} times, and fails {failed} times"
        );
        // Most bytes of the file are not read for these ranges.
        assert!(equal > 0, "{format}");
        assert!(equal + other + failed >= 24 * pairs.len(), "{format}");
    }
}

#[test]
fn ranges_agree_in_every_shape() {
    if !alone!() {
        return;
    }
    const PAIRS: [(&str, &str, usize); 8] = [
        ("merge", "first", 4),
        ("merge", "side", 3),
        ("merge", "third", 2),
        ("third", "side", 2),
        ("side", "third", 1),
        ("merge", "unrelated", 5),
        ("unrelated", "merge", 1),
        ("first", "merge", 0),
    ];
    for format in FORMATS {
        let lab = Lab::new(format);
        let mut answered = Vec::new();
        for shape in lab.shapes() {
            let at = format!("{format} {}", shape.name);
            let mut answers = Vec::new();
            for (tip, base, _) in PAIRS {
                let (tip, base) = (lab.id(tip), lab.id(base));
                let (shown, taken) = same(&shape.repo, &at, |repo| repo.range(&[tip], &[base]));
                let (objects, listing) = same(&shape.repo, &at, |repo| {
                    repo.new_objects(&[Start::Commit(tip)], &against(base))
                });
                for taken in [taken, listing] {
                    assert_eq!(taken.len(), 1, "{at}");
                    match shape.expect {
                        Expect::Library if shape.name == "shallow" => {
                            assert_eq!(taken[0], Route::Subprocess(SHALLOW), "{at}");
                        }
                        Expect::Library => assert_eq!(taken[0], Route::Library, "{at}"),
                        Expect::Git(doubt) => {
                            assert_eq!(taken[0], Route::Subprocess(doubt), "{at}");
                        }
                        Expect::Unrouted => panic!("{at}"),
                    }
                }
                if let (Ok(shown), Ok(objects)) = (&shown, &objects) {
                    assert_eq!(&commits(objects), shown, "{at}");
                }
                answers.push((shown, objects));
            }
            if usable(&shape.repo)
                && !["replace", "grafts", "shallow", "reftable"].contains(&shape.name)
            {
                answered.push((shape.name, answers));
            }
        }
        let (_, first) = &answered[0];
        for ((shown, objects), (tip, base, length)) in first.iter().zip(PAIRS) {
            let shown = shown.as_ref().unwrap();
            assert_eq!(shown.len(), length, "{format} {tip} {base}");
            assert!(objects.as_ref().unwrap().len() >= length, "{format}");
        }
        assert!(answered.len() >= 9, "{format}: {}", answered.len());
        for name in ["linked", "alternates", "packed"] {
            assert!(answered.iter().any(|(shape, _)| *shape == name), "{name}");
        }
        for (name, answers) in &answered {
            assert_eq!(answers, first, "{format} {name}");
        }
    }
}

/// One `GitRepo` across what `git` processes write: commits made after a
/// question are in the next answer, and collecting in between changes
/// nothing.
#[test]
fn ranges_see_what_git_wrote_since() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        let mut made = Made::new(&repo, "fresh");
        made.chain("c", 3, None, 0);
        let keep = |made: &Made, name: &str| {
            let branch = format!("refs/heads/{name}");
            git(&repo, ["update-ref", &branch, made.id(name)]);
        };
        keep(&made, "c2");
        assert_eq!(made.both("c2", "c0"), ["c2", "c1"], "{format}");
        made.chain("d", 2, Some("c2"), 100);
        assert_eq!(made.both("d1", "c0"), ["d1", "d0", "c2", "c1"], "{format}");
        assert_eq!(made.both("d1", "c2"), ["d1", "d0"], "{format}");
        keep(&made, "d1");
        git(&repo, ["repack", "-a", "-d", "-q"]);
        git(&repo, ["pack-refs", "--all", "--prune"]);
        assert_eq!(made.both("d1", "c2"), ["d1", "d0"], "{format}");
        made.add("side", &["c1"], 150);
        made.add("joined", &["d1", "side"], 300);
        assert_eq!(made.both("joined", "d1"), ["joined", "side"], "{format}");
        assert_eq!(made.both("joined", "c2"), ["joined", "side", "d1", "d0"]);
        // What no ref keeps is gone after a collection, and the library
        // does not remember it.
        let lost = made.id("joined").to_owned();
        git(&repo, ["gc", "-q", "--prune=now"]);
        let gone = Expect::Git(MISSING);
        range(&repo, gone, &[&lost], &[made.id("d1")]).unwrap_err();
        listed(&repo, gone, &[&lost], &against(made.id("d1"))).unwrap_err();
        assert_eq!(made.both("d1", "c0"), ["d1", "d0", "c2", "c1"], "{format}");
        // The same commits written again are found again.
        let mut again = Made::new(&repo, "fresh");
        again.ids = made.ids.clone();
        again.ids.remove("side");
        again.ids.remove("joined");
        again.add("side", &["c1"], 150);
        again.add("joined", &["d1", "side"], 300);
        assert_eq!(again.id("joined"), lost, "{format}");
        assert_eq!(again.both("joined", "d1"), ["joined", "side"], "{format}");
        git(&repo, ["commit-graph", "write", "--reachable"]);
        assert_eq!(again.both("joined", "c2"), ["joined", "side", "d1", "d0"]);
    }
}

/// One handle shared by threads that walk and list while `git` adds
/// commits and rewrites the packs: every answer is the one `git` gives for
/// the same ids.
#[test]
fn threads_walk_through_one_handle_while_git_rewrites_the_store() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = &lab.copy("threads-ranges");
        let (first, side, merge) = (lab.id("first"), lab.id("side"), lab.id("merge"));
        let (tree, other) = (lab.id("tree"), lab.id("legacy-tree"));
        let by_git = |tip: &str, base: &str| {
            with_backend(Choice::Subprocess, || {
                let shown = repo.range(&[tip], &[base]).unwrap();
                let objects = repo.new_objects(&[Start::Commit(tip)], &against(base));
                (shown, objects.unwrap())
            })
        };
        let whole = by_git(merge, first);
        let part = by_git(merge, side);
        assert!(whole.0.len() == 4 && part.0.len() == 3, "{format}");
        let latest = Mutex::new(merge.to_owned());
        let done = AtomicBool::new(false);

        let answered = std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                let mut parent = merge.to_owned();
                for round in 0..16 {
                    let tree = if round % 2 == 0 { tree } else { other };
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
                    let (whole, part, latest, done) = (&whole, &part, &latest, &done);
                    let by_git = &by_git;
                    scope.spawn(move || {
                        let ask = |tip: &str, base: &str| {
                            let shown = repo.range(&[tip], &[base]).unwrap();
                            let objects = repo.new_objects(&[Start::Commit(tip)], &against(base));
                            (shown, objects.unwrap())
                        };
                        let one = |call: usize| match (call + reader) % 3 {
                            0 => assert_eq!(&ask(merge, first), whole),
                            1 => assert_eq!(&ask(merge, side), part),
                            _ => {
                                let tip = latest.lock().unwrap().clone();
                                assert_eq!(ask(&tip, side), by_git(&tip, side));
                            }
                        };
                        let ((), taken) = routes(|| {
                            with_backend(Choice::Library, || {
                                let mut call = 0;
                                while call < 150 || !done.load(Ordering::Relaxed) {
                                    one(call);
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
            assert!(queries >= 300, "{format}: {queries}");
            assert!(library >= 30, "{format}: {library} of {queries}");
        }
    }
}

const HISTORIES: usize = 45;
const PAIRS: usize = 25;

#[derive(Default)]
struct Counts {
    queries: AtomicUsize,
    /// Ranges in which `git` prints a commit the base reaches.
    not_the_difference: AtomicUsize,
    empty: AtomicUsize,
    merges: AtomicUsize,
}

/// One random history in one state of the store: every pair is asked for
/// its range and for its objects, with and without the tree of the base.
fn random_history(format: &'static str, index: usize, seed: u64, counts: &Counts) {
    let (_directory, repo) = fresh(format);
    let mut store = Store::new(&repo);
    let mut random = Random(seed);
    let times = [Times::Rising, Times::Tied, Times::Skewed][index % 3];
    let state = index / 3 % 3;
    let dag = Dag::grow(&mut store, &mut random, times);
    let refs: String = (dag.ids.iter().enumerate())
        .map(|(commit, id)| format!("create refs/heads/c{commit} {id}\n"))
        .collect();
    git_fed(&repo, &["update-ref", "--stdin"], refs.as_bytes());
    match state {
        0 => {}
        1 => drop(git(&repo, ["commit-graph", "write", "--reachable"])),
        _ => drop(git(&repo, ["gc", "-q", "--prune=now"])),
    }
    let merges = dag.parents.iter().filter(|parents| parents.len() > 1);
    counts.merges.fetch_add(merges.count(), Ordering::Relaxed);
    let count = dag.ids.len();
    for pair in 0..PAIRS {
        let (tip, base) = (random.below(count), random.below(count));
        let at = format!(
            "{format} history {index} seed {seed} {times:?} state {state} pair {pair}: \
             commits {tip} {base}"
        );
        let (tip_id, base_id) = (dag.ids[tip].as_str(), dag.ids[base].as_str());
        let shown = range(&repo, Expect::Library, &[tip_id], &[base_id]);
        let shown = shown.unwrap_or_else(|error| panic!("{at}: {error}"));
        for known in [&against(base_id)[..], &[Start::Commit(base_id)]] {
            let objects = listed(&repo, Expect::Library, &[tip_id], known);
            let objects = objects.unwrap_or_else(|error| panic!("{at}: {error}"));
            assert_eq!(commits(&objects), shown, "{at}");
        }
        let bits = shown.iter().fold(0u64, |bits, id| {
            bits | 1 << dag.ids.iter().position(|known| known == id).unwrap()
        });
        let difference = dag.ancestors[tip] & !dag.ancestors[base];
        // `git` never leaves out a commit of the difference, and adds
        // none while times rise along the history.
        assert_eq!(bits & difference, difference, "{at}");
        assert_eq!(bits & !dag.ancestors[tip], 0, "{at}");
        if bits != difference {
            assert_ne!(times, Times::Rising, "{at}");
            counts.not_the_difference.fetch_add(1, Ordering::Relaxed);
        }
        counts
            .empty
            .fetch_add(usize::from(shown.is_empty()), Ordering::Relaxed);
        counts.queries.fetch_add(1, Ordering::Relaxed);
    }
}

fn random_ranges(format: &'static str) {
    let workers = std::thread::available_parallelism().map_or(2, usize::from);
    let next = AtomicUsize::new(0);
    let counts = Counts::default();
    let golden = |index: u64| (index + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let (seeds, own) = seeds(&(0..HISTORIES as u64).map(golden).collect::<Vec<_>>());
    std::thread::scope(|scope| {
        for _ in 0..workers.min(seeds.len()) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(seed) = seeds.get(index) else {
                        break;
                    };
                    random_history(format, index, *seed, &counts);
                }
            });
        }
    });
    let count = |count: &AtomicUsize| count.load(Ordering::Relaxed);
    println!(
        "{format}: {} ranges, {} empty, {} merges, {} in which git prints more than the \
         difference",
        count(&counts.queries),
        count(&counts.empty),
        count(&counts.merges),
        count(&counts.not_the_difference)
    );
    assert_eq!(count(&counts.queries), seeds.len() * PAIRS, "{format}");
    if !own {
        return;
    }
    assert!(count(&counts.merges) >= 100, "{format}");
    // Without such a range the steps that make `git` differ from the
    // difference were not walked.
    assert!(count(&counts.not_the_difference) >= 1, "{format}");
}

#[test]
fn random_ranges_agree_in_sha1() {
    if alone!() {
        random_ranges("sha1");
    }
}

#[test]
fn random_ranges_agree_in_sha256() {
    if alone!() {
        random_ranges("sha256");
    }
}

/// `commit_body` and `Made::odd` write the head `git commit-tree` writes.
#[test]
fn a_parent_named_twice_is_kept_as_written() {
    if !alone!() {
        return;
    }
    let (_directory, repo) = fresh("sha1");
    let mut store = Store::new(&repo);
    let tree = store.tree(&Node::of(&[("f", "100644", 0)]));
    let root = store.commits(std::slice::from_ref(&tree)).remove(0);
    let body = commit_body(&tree, &[&root, &root], FIRST_TIME + 5, "twice");
    let twice = store.objects("commit", &[body]).remove(0);
    let parents = git(&repo, ["rev-list", "--parents", "-1", &twice]);
    assert_eq!(parents, format!("{twice} {root} {root}"));
    let shown = range(&repo, Expect::Library, &[&twice], &[]).unwrap();
    assert_eq!(shown, [twice.clone(), root.clone()]);
    assert_eq!(
        range(&repo, Expect::Library, &[&twice], &[&root]),
        Ok(vec![twice])
    );
}
