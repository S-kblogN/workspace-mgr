//! Histories: the commits `git log --reverse --full-history --raw <tip>
//! --not <base> -- <paths>` shows, oldest first, and the records below
//! each of them.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::diffs::{fresh, known_to_git};
use super::generated::{Dag, FIRST_TIME, Node, Store, Times, commit_body, seeds};
use super::objects::{absent, other_format, same, usable};
use super::trees::Random;
use super::*;
use crate::git::{COMMITS_READ, Changed, TreeChange};

const MISSING: &str = "the library does not find the object";
const NOT_A_COMMIT: &str = "the revision does not name a commit";
const LONG_HISTORY: &str = "the history is long";
const SHALLOW: &str = "a shallow repository";
const ODD_ID: &str = "an object id git reads in its own way";
const READ_BY_COMMAND: &str = "configuration the command reads";
const HIDDEN_SUBMODULE: &str = "a submodule change git may hide";
const ODD_SELECTION: &str = "a selection git may match in its own way";

/// The selection the caller makes.
const POINTERS: Changed<'static> = Changed::Ending(&[".dvc", ".wm-storage.json"]);

type Group = (String, Vec<TreeChange>);
type Groups = std::result::Result<Vec<Group>, String>;

fn history(repo: &GitRepo, expect: Expect, tip: &str, base: &str, keep: Changed<'_>) -> Groups {
    agree(repo, expect, |repo| repo.history_commits(tip, base, keep))
}

type Files<'a> = &'a [(&'a str, &'static str, usize)];

/// A history built commit by commit, each under a short name and with the
/// files given.
struct Story<'a> {
    repo: &'a GitRepo,
    store: Store<'a>,
    label: &'static str,
    ids: BTreeMap<String, String>,
}

impl<'a> Story<'a> {
    fn new(repo: &'a GitRepo, label: &'static str) -> Self {
        Self {
            repo,
            store: Store::new(repo),
            label,
            ids: BTreeMap::new(),
        }
    }

    /// A commit `time` seconds after the first time.
    fn node(&mut self, name: &str, parents: &[&str], time: i64, node: &Node) -> String {
        let tree = self.store.tree(node);
        let above: Vec<&str> = parents.iter().map(|parent| self.id(parent)).collect();
        let message = format!("{} {name}", self.label);
        let id = self
            .store
            .commit(&tree, &above, FIRST_TIME + time, &message);
        self.ids.insert(name.to_owned(), id.clone());
        id
    }

    /// A commit with the parents given by their ids, stored as it is:
    /// `git commit-tree` drops a parent that is named twice.
    fn odd(&mut self, name: &str, parents: &[String], time: i64, files: Files<'_>) -> String {
        let tree = self.store.tree(&Node::of(files));
        let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
        let message = format!("{} {name}", self.label);
        let body = commit_body(&tree, &parents, FIRST_TIME + time, &message);
        let id = self.store.objects("commit", &[body]).remove(0);
        self.ids.insert(name.to_owned(), id.clone());
        id
    }

    fn add(&mut self, name: &str, parents: &[&str], time: i64, files: Files<'_>) -> String {
        self.node(name, parents, time, &Node::of(files))
    }

    fn id(&self, name: &str) -> &str {
        &self.ids[name]
    }

    fn name(&self, id: &str) -> &str {
        let found = self.ids.iter().find(|(_, known)| *known == id);
        found.unwrap_or_else(|| panic!("{}: {id}", self.label)).0
    }

    /// Each group as `<commit>:<status> <path>,..`.
    fn told(&self, groups: &[Group]) -> Vec<String> {
        let record = |change: &TreeChange| format!("{} {}", change.status, change.path);
        let group = |(commit, changes): &Group| {
            let records: Vec<String> = changes.iter().map(record).collect();
            format!("{}:{}", self.name(commit), records.join(","))
        };
        groups.iter().map(group).collect()
    }

    /// What both backends show of a range, the library asked first and
    /// answering.
    fn shown(&self, tip: &str, base: &str, keep: Changed<'_>) -> Vec<String> {
        let (tip, base) = (self.id(tip), self.id(base));
        let groups = history(self.repo, Expect::Library, tip, base, keep);
        let at = format!("{} {tip} {base}", self.label);
        self.told(&groups.unwrap_or_else(|error| panic!("{at}: {error}")))
    }

    fn pointers(&self, tip: &str, base: &str) -> Vec<String> {
        self.shown(tip, base, POINTERS)
    }
}

#[test]
fn constructed_histories_are_shown_the_same() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);

        let mut line = Story::new(&repo, "linear");
        let b = "d/b.wm-storage.json";
        line.add("r", &[], 0, &[("a.dvc", "100644", 0), ("f", "100644", 0)]);
        line.add(
            "c1",
            &["r"],
            10,
            &[("a.dvc", "100644", 0), ("f", "100644", 1)],
        );
        line.add(
            "c2",
            &["c1"],
            20,
            &[("a.dvc", "100644", 1), ("f", "100644", 1)],
        );
        let files = [("a.dvc", "100644", 1), ("f", "100644", 1), (b, "100644", 0)];
        line.add("c3", &["c2"], 30, &files);
        let files = [("a.dvc", "100644", 1), ("f", "100644", 2), (b, "100644", 0)];
        line.add("c4", &["c3"], 40, &files);
        let files = [("f", "100644", 2), (b, "100644", 0)];
        line.add("c5", &["c4"], 50, &files);
        line.add("c6", &["c5"], 60, &files);
        line.add("u", &[], 5, &[("z", "100644", 0)]);
        line.add("u1", &["u"], 15, &[("z.dvc", "100644", 0)]);
        // A commit that changed no pointer is not there at all.
        assert_eq!(
            line.pointers("c5", "r"),
            ["c2:M a.dvc", "c3:A d/b.wm-storage.json", "c5:D a.dvc"],
            "{format}"
        );
        assert_eq!(
            line.shown("c5", "r", Changed::All),
            [
                "c1:M f",
                "c2:M a.dvc",
                "c3:A d/b.wm-storage.json",
                "c4:M f",
                "c5:D a.dvc"
            ],
            "{format}"
        );
        // Without paths every commit is, also one that changed nothing.
        assert_eq!(line.shown("c6", "c4", Changed::All), ["c5:D a.dvc", "c6:"]);
        assert_eq!(line.shown("c6", "c4", Changed::Ending(&[])).len(), 2);
        assert_eq!(line.pointers("c6", "c4"), ["c5:D a.dvc"], "{format}");
        assert!(line.pointers("c1", "r").is_empty(), "{format}");
        assert!(line.pointers("c5", "c5").is_empty(), "{format}");
        assert!(line.pointers("c2", "c5").is_empty(), "{format}");
        assert!(line.shown("c5", "c5", Changed::All).is_empty(), "{format}");
        // A root in the range is compared with nothing.
        assert_eq!(
            line.pointers("c2", "u"),
            ["r:A a.dvc", "c2:M a.dvc"],
            "{format}"
        );
        assert_eq!(
            line.shown("c2", "u", Changed::All),
            ["r:A a.dvc,A f", "c1:M f", "c2:M a.dvc"],
            "{format}"
        );
        assert_eq!(line.pointers("u1", "c5"), ["u1:A z.dvc"], "{format}");
        assert_eq!(
            line.shown("u1", "c5", Changed::All),
            ["u:A z", "u1:D z,A z.dvc"],
            "{format}"
        );
        assert!(line.pointers("u", "c5").is_empty(), "{format}");
        // The caller's form gives the groups without the commits.
        let (tip, base) = (line.id("c5"), line.id("r"));
        let groups = history(&repo, Expect::Library, tip, base, POINTERS).unwrap();
        let plain = agree(&repo, Expect::Library, |repo| {
            repo.history_changes(tip, base, POINTERS)
        });
        let bare: Vec<Vec<TreeChange>> = groups.into_iter().map(|(_, changes)| changes).collect();
        assert_eq!(plain, Ok(bare), "{format}");

        let mut merge = Story::new(&repo, "merge");
        let tree = |a: usize, b: usize, f: usize| {
            [
                ("a.dvc", "100644", a),
                ("b.dvc", "100644", b),
                ("f", "100644", f),
            ]
        };
        merge.add("r", &[], 0, &tree(0, 0, 0));
        merge.add("b1", &["r"], 10, &tree(0, 1, 0));
        merge.add("b2", &["b1"], 20, &tree(0, 2, 0));
        merge.add("b3", &["b2"], 30, &tree(0, 2, 1));
        merge.add("t1", &["r"], 15, &tree(1, 0, 0));
        // The base merged into the branch.
        merge.add("m_base", &["t1", "b2"], 40, &tree(1, 2, 0));
        assert_eq!(
            merge.pointers("m_base", "b1"),
            ["t1:M a.dvc", "b2:M b.dvc", "m_base:"],
            "{format}"
        );
        // The other parent is the base itself: it counts.
        assert_eq!(
            merge.pointers("m_base", "b2"),
            ["t1:M a.dvc", "m_base:"],
            "{format}"
        );
        // A merge that kept its first parent's pointers differs from the
        // base alone.
        merge.add("m_ours", &["t1", "b2"], 41, &tree(1, 0, 0));
        assert_eq!(
            merge.pointers("m_ours", "b2"),
            ["t1:M a.dvc", "m_ours:"],
            "{format}"
        );
        assert_eq!(
            merge.pointers("m_ours", "r"),
            ["b1:M b.dvc", "t1:M a.dvc", "b2:M b.dvc", "m_ours:"],
            "{format}"
        );
        // A merge with the pointers of both parents is not there.
        merge.add("t_f", &["b2"], 35, &tree(0, 2, 5));
        merge.add("m_same", &["t_f", "b2"], 42, &tree(0, 2, 5));
        assert!(merge.pointers("m_same", "b2").is_empty(), "{format}");
        assert_eq!(
            merge.shown("m_same", "b2", Changed::All),
            ["t_f:M f", "m_same:"],
            "{format}"
        );
        // The other parent is an older ancestor of the base, which does
        // not count. The merge is later than the base: the walk comes to
        // it before it has excluded that parent, and judges it again at
        // the end.
        merge.add("m_old", &["t1", "b1"], 50, &tree(1, 0, 0));
        assert_eq!(merge.pointers("m_old", "b3"), ["t1:M a.dvc"], "{format}");
        merge.add("m_rev", &["b1", "t1"], 51, &tree(1, 0, 0));
        assert_eq!(merge.pointers("m_rev", "b3"), ["t1:M a.dvc"], "{format}");
        // The merge is older than the base: the parent is excluded first.
        merge.add("m_early", &["t1", "b1"], 25, &tree(1, 0, 0));
        assert_eq!(merge.pointers("m_early", "b3"), ["t1:M a.dvc"], "{format}");
        // A merge that differs from the parent that counts is shown.
        merge.add("m_theirs", &["t1", "b1"], 52, &tree(0, 1, 0));
        assert_eq!(
            merge.pointers("m_theirs", "b3"),
            ["t1:M a.dvc", "m_theirs:"],
            "{format}"
        );
        // No parent counts: then every parent decides.
        merge.add("n", &["b2", "b1"], 60, &tree(0, 2, 0));
        assert_eq!(merge.pointers("n", "b3"), ["n:"], "{format}");
        merge.add("n_early", &["b2", "b1"], 26, &tree(0, 2, 0));
        assert_eq!(merge.pointers("n_early", "b3"), ["n_early:"], "{format}");
        // A merge that was left out for a parent that counted when the
        // walk came to it stays out, though that parent is excluded since
        // and the other one differs. Had the walk excluded both first, it
        // is shown.
        merge.add("n_first", &["b1", "b2"], 61, &tree(0, 1, 0));
        assert!(merge.pointers("n_first", "b3").is_empty(), "{format}");
        merge.add("n_late", &["b1", "b2"], 27, &tree(0, 1, 0));
        assert_eq!(merge.pointers("n_late", "b3"), ["n_late:"], "{format}");
        // A parent named twice makes a merge, as written.
        let twice = [merge.id("t1").to_owned(), merge.id("t1").to_owned()];
        let twice = merge.odd("twice", &twice, 62, &tree(1, 0, 0));
        let parents = git(&repo, ["rev-list", "--parents", "-1", &twice]);
        assert_eq!(parents.split(' ').count(), 3, "{format}");
        assert!(merge.pointers("twice", "b3").len() == 1, "{format}");
        assert_eq!(
            merge.shown("twice", "r", Changed::All),
            ["t1:M a.dvc", "twice:"],
            "{format}"
        );
        let both = [merge.id("t1").to_owned(), merge.id("b2").to_owned()];
        let thrice = [both[0].clone(), both[0].clone(), both[1].clone()];
        merge.odd("thrice", &thrice, 63, &tree(1, 0, 0));
        assert_eq!(
            merge.pointers("thrice", "b2"),
            ["t1:M a.dvc", "thrice:"],
            "{format}"
        );
        merge.add("s", &["b1"], 70, &tree(3, 1, 0));
        assert_eq!(merge.pointers("s", "b3"), ["s:M a.dvc"], "{format}");
        // Three parents.
        let with_c = |a: usize, b: usize| {
            [
                ("a.dvc", "100644", a),
                ("b.dvc", "100644", b),
                ("c.dvc", "100644", 0),
                ("f", "100644", 0),
            ]
        };
        merge.add("x", &["r"], 16, &with_c(0, 0));
        merge.add("o", &["t1", "b2", "x"], 80, &with_c(1, 2));
        assert_eq!(
            merge.pointers("o", "r"),
            ["b1:M b.dvc", "t1:M a.dvc", "x:A c.dvc", "b2:M b.dvc", "o:"],
            "{format}"
        );
        assert_eq!(merge.pointers("o", "b2"), ["t1:M a.dvc", "x:A c.dvc", "o:"]);

        let mut cross = Story::new(&repo, "cross");
        cross.add("r", &[], 0, &tree(0, 0, 0));
        cross.add("a1", &["r"], 10, &tree(1, 0, 0));
        cross.add("b1", &["r"], 11, &tree(0, 1, 0));
        cross.add("x1", &["a1", "b1"], 20, &tree(1, 1, 0));
        cross.add("x2", &["b1", "a1"], 21, &tree(1, 1, 0));
        cross.add("top", &["x1", "x2"], 30, &tree(1, 1, 0));
        assert_eq!(
            cross.pointers("top", "r"),
            ["a1:M a.dvc", "b1:M b.dvc", "x1:", "x2:"],
            "{format}"
        );
        assert_eq!(cross.pointers("top", "x1"), ["x2:"], "{format}");
        assert_eq!(cross.pointers("top", "a1"), ["b1:M b.dvc", "x1:", "x2:"]);
        assert_eq!(
            cross.shown("top", "x1", Changed::All),
            ["x2:", "top:"],
            "{format}"
        );

        // One time everywhere.
        let mut ties = Story::new(&repo, "ties");
        let three = |a: usize, b: usize, c: usize| {
            [
                ("a.dvc", "100644", a),
                ("b.dvc", "100644", b),
                ("c.dvc", "100644", c),
            ]
        };
        ties.add("r", &[], 0, &three(0, 0, 0));
        ties.add("a", &["r"], 0, &three(1, 0, 0));
        ties.add("b", &["r"], 0, &three(0, 1, 0));
        ties.add("c", &["r"], 0, &three(0, 0, 1));
        ties.add("m1", &["a", "b"], 0, &three(1, 1, 0));
        ties.add("m2", &["b", "c"], 0, &three(0, 1, 1));
        ties.add("t", &["m1", "m2"], 0, &three(1, 1, 1));
        ties.add("t2", &["m2", "m1"], 0, &three(1, 1, 1));
        assert_eq!(
            ties.pointers("t", "r"),
            ["c:M c.dvc", "b:M b.dvc", "a:M a.dvc", "m2:", "m1:", "t:"],
            "{format}"
        );
        assert_eq!(
            ties.pointers("t2", "r"),
            ["a:M a.dvc", "c:M c.dvc", "b:M b.dvc", "m1:", "m2:", "t2:"],
            "{format}"
        );
        assert_eq!(ties.pointers("t", "m1"), ["c:M c.dvc", "m2:", "t:"]);
        assert_eq!(
            ties.pointers("t", "b"),
            ["c:M c.dvc", "a:M a.dvc", "m2:", "m1:", "t:"]
        );

        // The base reaches `r` only through commits that are all older
        // than `r`: `git` stops looking and shows `r`, a root.
        let mut slop = Story::new(&repo, "slop");
        slop.add("r", &[], 1000, &tree(0, 0, 0));
        let mut below = "r".to_owned();
        for index in 0..12 {
            let name = format!("h{index}");
            slop.add(
                &name,
                &[&below],
                900 - index,
                &tree(0, 0, 1 + index as usize % 5),
            );
            below = name;
        }
        slop.add("v", &["r"], 2000, &tree(1, 0, 0));
        slop.add("w", &["h11"], 3000, &tree(0, 1, 0));
        slop.add("z", &["v", "w"], 4000, &tree(1, 1, 0));
        assert_eq!(slop.pointers("v", "h5"), ["v:M a.dvc"], "{format}");
        assert_eq!(
            slop.pointers("v", "h6"),
            ["r:A a.dvc,A b.dvc", "v:M a.dvc"],
            "{format}"
        );
        assert_eq!(
            slop.pointers("z", "h11"),
            ["r:A a.dvc,A b.dvc", "v:M a.dvc", "w:M b.dvc", "z:"],
            "{format}"
        );
        assert_eq!(slop.pointers("w", "v").len(), 1, "{format}");
        assert_eq!(slop.shown("w", "v", Changed::All).len(), 13, "{format}");
    }
}

/// Changes of kind and of mode, names that are no text, and names a
/// pattern would read in its own way.
#[test]
fn constructed_changes_of_a_history_are_recorded_the_same() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        let mut kinds = Story::new(&repo, "kinds");
        let files = [
            ("a.dvc", "100644", 0),
            ("e.dvc", "100644", 0),
            ("p.dvc", "100644", 0),
            ("s.dvc", "100644", 0),
            ("plain", "100644", 0),
            ("s", "160000", 0),
        ];
        kinds.add("r", &[], 0, &files);
        let files = [
            ("a.dvc", "120000", 0),
            ("e.dvc", "100755", 0),
            ("p.dvc/q.dvc", "100644", 1),
            ("p.dvc/other", "100644", 1),
            ("s.dvc", "160000", 0),
            ("plain", "100755", 0),
            ("s", "160000", 1),
        ];
        kinds.add("c1", &["r"], 10, &files);
        assert_eq!(
            kinds.pointers("c1", "r"),
            ["c1:T a.dvc,M e.dvc,D p.dvc,A p.dvc/q.dvc,T s.dvc"],
            "{format}"
        );
        let (tip, base) = (kinds.id("c1"), kinds.id("r"));
        let groups = history(&repo, Expect::Library, tip, base, POINTERS).unwrap();
        let modes: Vec<(&str, &str)> = (groups[0].1.iter())
            .map(|change| (change.old_mode.as_str(), change.new_mode.as_str()))
            .collect();
        assert_eq!(
            modes,
            [
                ("100644", "120000"),
                ("100644", "100755"),
                ("100644", "000000"),
                ("000000", "100644"),
                ("100644", "160000")
            ],
            "{format}"
        );
        // A submodule that moved, which settings may hide: among the kept
        // paths or not.
        let hidden = Expect::Git(HIDDEN_SUBMODULE);
        let all = history(&repo, hidden, tip, base, Changed::All).unwrap();
        assert_eq!(all[0].1.len(), 8, "{format}");
        let mut moved = files;
        moved[4] = ("s.dvc", "160000", 1);
        kinds.add("c2", &["c1"], 20, &moved);
        moved[0] = ("a.dvc", "120000", 1);
        kinds.add("c3", &["c2"], 30, &moved);
        let id = |name: &str| kinds.id(name);
        let shown = history(&repo, hidden, id("c2"), id("c1"), POINTERS).unwrap();
        assert_eq!(kinds.told(&shown), ["c2:M s.dvc"], "{format}");
        let shown = history(&repo, hidden, id("c3"), id("r"), POINTERS).unwrap();
        assert_eq!(shown.len(), 3, "{format}");
        assert_eq!(kinds.pointers("c3", "c2"), ["c3:M a.dvc"], "{format}");
        // A comparison that is made and not shown: with the parent of a
        // merge.
        kinds.add("side", &["c1"], 25, &files);
        kinds.add("m", &["c3", "side"], 40, &moved);
        let shown = history(&repo, hidden, kinds.id("m"), kinds.id("c3"), POINTERS).unwrap();
        assert_eq!(kinds.told(&shown), ["m:"], "{format}");

        // A submodule that comes and one that goes, shown or hidden by a
        // file of the work tree; `git` reads the index to find that file.
        let mut links = Story::new(&repo, "links");
        links.add("r", &[], 0, &[("a.dvc", "100644", 0)]);
        let with = [("a.dvc", "100644", 0), ("s.dvc", "160000", 0)];
        links.add("c1", &["r"], 10, &with);
        links.add("c2", &["c1"], 20, &[("a.dvc", "100644", 0)]);
        let (tip, base) = (links.id("c2"), links.id("r"));
        let shown = history(&repo, hidden, tip, base, POINTERS).unwrap();
        assert_eq!(links.told(&shown), ["c1:A s.dvc", "c2:D s.dvc"], "{format}");
        let modules = repo.root.join(".gitmodules");
        let ignored = "[submodule \"s\"]\n\tpath = s.dvc\n\turl = /nowhere\n\tignore = all\n";
        fs::write(&modules, ignored).unwrap();
        let shown = history(&repo, hidden, tip, base, POINTERS).unwrap();
        assert_eq!(links.told(&shown), ["c1:", "c2:"], "{format}");
        fs::remove_file(&modules).unwrap();
        let index = repo.root.join(".git/index");
        fs::write(&index, "garbage").unwrap();
        let refused = history(&repo, hidden, tip, base, POINTERS).unwrap_err();
        assert!(
            refused.contains("index file smaller"),
            "{format}: {refused}"
        );
        fs::remove_file(&index).unwrap();

        let mut names = Story::new(&repo, "names");
        names.add("r", &[], 0, &[("f", "100644", 0)]);
        let leaf = |id: usize| Node::Leaf("100644", id);
        let below = Node::Tree(BTreeMap::from([(b"inner".to_vec(), leaf(1))]));
        let odd = Node::Tree(BTreeMap::from([
            (b"f".to_vec(), leaf(0)),
            (b"n\xff.dvc".to_vec(), leaf(1)),
            (b"l\nf.dvc".to_vec(), leaf(2)),
            (b"*.dvc".to_vec(), below.clone()),
            (b"x.dvcx".to_vec(), leaf(3)),
            (b"[b].dvc".to_vec(), leaf(4)),
            (b"with space.wm-storage.json".to_vec(), leaf(5)),
            (b".dvc".to_vec(), leaf(1)),
            (b"deep".to_vec(), below),
        ]));
        names.node("c1", &["r"], 10, &odd);
        assert_eq!(
            names.pointers("c1", "r"),
            [
                "c1:A *.dvc/inner,A .dvc,A [b].dvc,A l\nf.dvc,A n\u{fffd}.dvc,\
              A with space.wm-storage.json"
            ],
            "{format}"
        );
        assert_eq!(
            names.shown("c1", "r", Changed::All)[0]
                .matches(",A ")
                .count(),
            7
        );
    }
}

fn unstore(repo: &GitRepo, id: &str) {
    fs::remove_file(repo.root.join(".git/objects").join(&id[..2]).join(&id[2..])).unwrap();
}

/// Arguments and objects the library does not judge: `git` answers or
/// fails, and nothing of the library's is returned.
#[test]
fn a_doubt_of_a_history_is_never_an_answer() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        let mut made = Story::new(&repo, "doubts");
        made.add("r", &[], 0, &[("a.dvc", "100644", 0)]);
        made.add("c1", &["r"], 10, &[("a.dvc", "100644", 1)]);
        made.add("c2", &["c1"], 20, &[("a.dvc", "100644", 2)]);
        made.add("c3", &["c2"], 30, &[("a.dvc", "100644", 3)]);
        let id = |name: &str| made.id(name).to_owned();
        let (r, c1, c2, c3) = (id("r"), id("c1"), id("c2"), id("c3"));
        let whole = history(&repo, Expect::Library, &c3, &r, POINTERS).unwrap();
        assert_eq!(whole.len(), 3, "{format}");

        // Other spellings of the commits.
        let spelt = Expect::Git(ODD_ID);
        git(&repo, ["update-ref", "refs/heads/main", &c3]);
        for tip in [&c3.to_uppercase(), "refs/heads/main", "HEAD", &c3[..12]] {
            let found = history(&repo, spelt, tip, &r, POINTERS);
            assert_eq!(found.as_ref(), Ok(&whole), "{format} {tip}");
            assert_eq!(history(&repo, spelt, &r, tip, POINTERS), Ok(Vec::new()));
        }
        history(&repo, spelt, &other_format(&c3), &r, POINTERS).unwrap_err();
        history(&repo, spelt, &c3, "", POINTERS).unwrap_err();
        // The paths come after `--`: a file with the name of a commit
        // does not make it ambiguous.
        fs::write(repo.root.join(&c3), "").unwrap();
        let found = history(&repo, Expect::Library, &c3, &r, POINTERS);
        assert_eq!(found.as_ref(), Ok(&whole), "{format}");
        fs::remove_file(repo.root.join(&c3)).unwrap();

        // Other selections.
        let odd = Expect::Git(ODD_SELECTION);
        let named = history(&repo, odd, &c3, &r, Changed::Named("a.dvc"));
        assert_eq!(named.as_ref(), Ok(&whole), "{format}");
        for suffixes in [&["*.dvc"][..], &[".dvc", ""], &["a b"], &[":(top)a.dvc"]] {
            let found = history(&repo, odd, &c3, &r, Changed::Ending(suffixes));
            println!("{format}: git says of {suffixes:?}: {found:?}");
        }

        // Other kinds of object where a commit is asked for.
        git(&repo, ["tag", "-a", "--no-sign", "-m", "t", "t", &c3]);
        let tag = git(&repo, ["rev-parse", "refs/tags/t"]);
        let tree = git(&repo, ["rev-parse", &format!("{c3}^{{tree}}")]);
        let blob = git(&repo, ["rev-parse", &format!("{c3}:a.dvc")]);
        let other = Expect::Git(NOT_A_COMMIT);
        let found = history(&repo, other, &tag, &r, POINTERS);
        assert_eq!(found.as_ref(), Ok(&whole), "{format}");
        assert_eq!(history(&repo, other, &c3, &tag, POINTERS), Ok(Vec::new()));
        for odd in [&tree, &blob] {
            let found = history(&repo, other, odd, &r, POINTERS);
            let under = history(&repo, other, &c3, odd, POINTERS);
            println!("{format}: git says of another kind: {found:?} {under:?}");
        }

        // Objects that are not stored: a commit, and the tree of a commit
        // of the range, which is also the old side of the next commit.
        let missing = Expect::Git(MISSING);
        history(&repo, missing, &absent(&c3), &r, POINTERS).unwrap_err();
        history(&repo, missing, &c3, &absent(&c3), POINTERS).unwrap_err();
        let tree = git(&repo, ["rev-parse", &format!("{c2}^{{tree}}")]);
        unstore(&repo, &tree);
        let refused = history(&repo, missing, &c3, &r, POINTERS).unwrap_err();
        println!("{format}: git says of a tree that is not stored: {refused}");
        history(&repo, missing, &c3, &c2, POINTERS).unwrap_err();
        history(&repo, missing, &c2, &c1, Changed::All).unwrap_err();
        let found = history(&repo, Expect::Library, &c1, &r, POINTERS);
        assert_eq!(found.unwrap().len(), 1, "{format}");
        // A commit of the range that is not stored.
        unstore(&repo, &c1);
        history(&repo, missing, &c3, &r, POINTERS).unwrap_err();
    }
}

/// A range longer than the library reads goes to `git`; a short one on
/// top of a long history does not.
#[test]
fn a_long_history_is_left_to_git() {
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
        let name = if mark % 2 == 0 { "f.dvc" } else { "f" };
        script.push_str(&format!("M 100644 inline {name}\ndata 4\n{mark:04}\n"));
    }
    git_fed(&repo, &["fast-import", "--quiet"], script.as_bytes());
    let at = |back: usize| git(&repo, ["rev-parse", &format!("refs/heads/long~{back}")]);
    let (tip, root) = (at(0), at(599));
    let long = Expect::Git(LONG_HISTORY);
    let library = Expect::Library;
    let shown = |expect, base: &str, keep| history(&repo, expect, &tip, base, keep).unwrap().len();
    assert_eq!(shown(long, &root, POINTERS), 300);
    assert_eq!(shown(long, &root, Changed::All), 599);
    assert_eq!(shown(library, &at(4), POINTERS), 2);
    assert_eq!(COMMITS_READ.get(), 10);
    // The bound is on the commits read: 506 shown and 6 below them.
    assert_eq!(shown(library, &at(506), POINTERS), 253);
    assert_eq!(COMMITS_READ.get(), 512);
    assert_eq!(shown(library, &at(506), Changed::All), 506);
    assert_eq!(shown(long, &at(507), POINTERS), 254);
    let below = history(&repo, long, &root, &tip, POINTERS);
    assert_eq!(below, Ok(Vec::new()));

    // The length is told before a tree is compared: a submodule at the
    // tip, which is `git`'s to show, is not reached in a long range.
    let entries = format!("160000 commit {tip}\ts.dvc\n");
    let tree = git_fed(&repo, &["mktree", "--missing"], entries.as_bytes());
    let top = Store::new(&repo).commit(&tree, &[&tip], FIRST_TIME + 700, "a submodule");
    let hidden = Expect::Git(HIDDEN_SUBMODULE);
    let told = |expect, base: &str| history(&repo, expect, &top, base, POINTERS).unwrap().len();
    assert_eq!(told(hidden, &at(4)), 3);
    assert_eq!(told(long, &root), 301);
}

/// The pairs asked of the fixture, with how many commits `git` shows
/// without paths.
const PAIRS_OF_THE_LAB: [(&str, &str, usize); 7] = [
    ("merge", "first", 4),
    ("merge", "side", 3),
    ("merge", "third", 2),
    ("third", "side", 2),
    ("merge", "unrelated", 5),
    ("unrelated", "merge", 1),
    ("first", "merge", 0),
];
const TEXTS: Changed<'static> = Changed::Ending(&[".txt", ".sh"]);

/// A replace ref, a grafts file and a `shallow` file change the history
/// `git` walks.
#[test]
fn a_grafted_history_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, side, merge) = (lab.id("first"), lab.id("side"), lab.id("merge"));
        let ask = |repo: &GitRepo, expect: Expect| {
            // The submodule the fixture adds is `git`'s to show.
            let all = match expect {
                Expect::Library => Expect::Git(HIDDEN_SUBMODULE),
                other => other,
            };
            let shown = history(repo, all, merge, side, Changed::All).unwrap();
            let texts = history(repo, expect, merge, side, TEXTS).unwrap();
            (shown.len(), texts.len())
        };
        assert_eq!(ask(&lab.repo, Expect::Library), (3, 3), "{format}");

        let replaced = lab.copy("replace-graft-history");
        git(&replaced, ["replace", "--graft", merge, first]);
        let grafted = ask(&replaced, Expect::Git("replace refs"));
        assert_eq!(grafted.0, 1, "{format}");

        let grafts = lab.copy("grafts-file-history");
        fs::create_dir_all(grafts.root.join(".git/info")).unwrap();
        let graft = format!("{merge} {first}\n");
        fs::write(grafts.root.join(".git/info/grafts"), graft).unwrap();
        assert_eq!(ask(&grafts, Expect::Git("grafts file")), grafted);

        let cut = lab.copy("shallow-file-history");
        fs::write(cut.root.join(".git/shallow"), format!("{merge}\n")).unwrap();
        assert_eq!(ask(&cut, Expect::Git(SHALLOW)), grafted, "{format}");
    }
}

#[test]
fn histories_agree_in_every_shape() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let mut answered = Vec::new();
        for shape in lab.shapes() {
            let at = format!("{format} {}", shape.name);
            let mut answers = Vec::new();
            for (tip, base, _) in PAIRS_OF_THE_LAB {
                let (tip, base) = (lab.id(tip), lab.id(base));
                for keep in [Changed::All, TEXTS] {
                    let (groups, taken) = same(&shape.repo, &at, |repo| {
                        repo.history_commits(tip, base, keep)
                    });
                    assert_eq!(taken.len(), 1, "{at}");
                    // The fixture's second commit adds a submodule.
                    let hidden = groups.as_ref().is_ok_and(|groups| {
                        let modes = |change: &TreeChange| {
                            change.old_mode == "160000" || change.new_mode == "160000"
                        };
                        groups.iter().any(|(_, changes)| changes.iter().any(modes))
                    });
                    assert!(!hidden || keep == Changed::All, "{at}");
                    match shape.expect {
                        Expect::Library if shape.name == "shallow" => {
                            assert_eq!(taken[0], Route::Subprocess(SHALLOW), "{at}");
                        }
                        Expect::Library if hidden => {
                            assert_eq!(taken[0], Route::Subprocess(HIDDEN_SUBMODULE), "{at}");
                        }
                        Expect::Library => assert_eq!(taken[0], Route::Library, "{at}"),
                        Expect::Git(doubt) => {
                            assert_eq!(taken[0], Route::Subprocess(doubt), "{at}");
                        }
                        Expect::Unrouted => panic!("{at}"),
                    }
                    answers.push(groups);
                }
            }
            // In a subdirectory `git` reads the paths from there.
            let apart = ["subdirectory", "replace", "grafts", "shallow", "reftable"];
            if usable(&shape.repo) && !apart.contains(&shape.name) {
                answered.push((shape.name, answers));
            }
        }
        let (_, first) = &answered[0];
        for (pair, (tip, base, length)) in PAIRS_OF_THE_LAB.iter().enumerate() {
            let all = first[2 * pair].as_ref().unwrap();
            assert_eq!(all.len(), *length, "{format} {tip} {base}");
            let texts = first[2 * pair + 1].as_ref().unwrap();
            assert!(texts.len() <= *length, "{format} {tip} {base}");
        }
        // The tip of the fixture is a merge and its second commit has
        // files of every kind.
        let whole = first[0].as_ref().unwrap();
        assert!(whole.iter().any(|(_, changes)| changes.len() >= 8));
        assert_eq!(whole[3], (lab.id("merge").to_owned(), Vec::new()));
        assert!(answered.len() >= 9, "{format}: {}", answered.len());
        for name in ["linked", "alternates", "packed"] {
            assert!(answered.iter().any(|(shape, _)| *shape == name), "{name}");
        }
        for (name, answers) in &answered {
            assert_eq!(answers, first, "{format} {name}");
        }
    }
}

fn setting(key: &str, value: &str) -> String {
    let (section, rest) = key.split_once('.').unwrap();
    match rest.rsplit_once('.') {
        Some((subsection, variable)) => {
            format!("[{section} \"{subsection}\"]\n\t{variable} = {value}\n")
        }
        None => format!("[{section}]\n\t{rest} = {value}\n"),
    }
}

const DIFF_SLOTS: [&str; 23] = [
    "commit",
    "context",
    "contextBold",
    "contextDimmed",
    "frag",
    "func",
    "meta",
    "new",
    "newBold",
    "newDimmed",
    "newMoved",
    "newMovedAlternative",
    "newMovedAlternativeDimmed",
    "newMovedDimmed",
    "old",
    "oldBold",
    "oldDimmed",
    "oldMoved",
    "oldMovedAlternative",
    "oldMovedAlternativeDimmed",
    "oldMovedDimmed",
    "plain",
    "whitespace",
];
const DECORATE_SLOTS: [&str; 6] = ["HEAD", "branch", "grafted", "remoteBranch", "stash", "tag"];
const GREP_SLOTS: [&str; 10] = [
    "column",
    "context",
    "filename",
    "function",
    "lineNumber",
    "match",
    "matchContext",
    "matchSelected",
    "selected",
    "separator",
];

/// The keys that change or break this `git log` while `git` still starts,
/// each with a value it takes. Measured over every documented key; the
/// colour slots are added below.
const KEYS: [(&str, &str); 42] = [
    ("color.diff", "always"),
    ("color.grep", "always"),
    ("color.ui", "always"),
    ("core.maxTreeDepth", "4096"),
    ("diff.algorithm", "histogram"),
    ("diff.autoRefreshIndex", "true"),
    ("diff.colorMoved", "zebra"),
    ("diff.colorMovedWS", "ignore-space-change"),
    ("diff.context", "5"),
    ("diff.ignoreSubmodules", "all"),
    ("diff.indentHeuristic", "true"),
    ("diff.interHunkContext", "5"),
    ("diff.mnemonicPrefix", "true"),
    ("diff.noPrefix", "true"),
    ("diff.orderFile", ""),
    ("diff.relative", "true"),
    ("diff.renameLimit", "5"),
    ("diff.renames", "copies"),
    ("diff.statGraphWidth", "5"),
    ("diff.statNameWidth", "5"),
    ("diff.suppressBlankEmpty", "true"),
    ("diff.trustExitCode", "true"),
    ("diff.wsErrorHighlight", "all"),
    ("diff.x.binary", "true"),
    ("diff.x.cachetextconv", "true"),
    ("diff.x.trustExitCode", "true"),
    ("format.encodeEmailHeaders", "true"),
    ("format.filenameMaxLength", "5"),
    ("format.pretty", "oneline"),
    ("grep.column", "true"),
    ("grep.extendedRegexp", "true"),
    ("grep.fullName", "true"),
    ("grep.lineNumber", "true"),
    ("grep.patternType", "basic"),
    ("log.abbrevCommit", "true"),
    ("log.date", "iso"),
    ("log.diffMerges", "separate"),
    ("log.follow", "true"),
    ("log.mailmap", "true"),
    ("log.showRoot", "false"),
    ("log.showSignature", "false"),
    ("remote.x.promisor", "true"),
];

/// The settings that change what this `git log` prints.
const CHANGING: [&str; 2] = ["diff.orderFile", "log.showRoot"];

fn configured(format: &'static str) {
    let (directory, repo) = fresh(format);
    let mut made = Story::new(&repo, "configured");
    let tree = |a: usize, b: usize| [("a.dvc", "100644", a), ("b.dvc", "100644", b)];
    made.add("u", &[], 0, &[("z", "100644", 0)]);
    made.add("r", &[], 5, &tree(0, 0));
    made.add("c1", &["r"], 10, &tree(1, 1));
    made.add("c2", &["r"], 11, &tree(0, 2));
    made.add("m", &["c1", "c2"], 20, &tree(1, 2));
    let (tip, base) = (made.id("m").to_owned(), made.id("u").to_owned());
    assert_eq!(
        made.pointers("m", "u"),
        [
            "r:A a.dvc,A b.dvc",
            "c1:M a.dvc,M b.dvc",
            "c2:M b.dvc",
            "m:"
        ],
        "{format}"
    );
    let library = Expect::Library;
    let ask = |expect: Expect| history(&repo, expect, &tip, &base, POINTERS);
    let plain = ask(library).unwrap();

    let config = repo.root.join(".git/config");
    let settled = fs::read_to_string(&config).unwrap();
    let set = |settings: &str| fs::write(&config, format!("{settled}{settings}")).unwrap();
    let order = directory.path().join("order");
    fs::write(&order, "b.dvc\na.dvc\n").unwrap();

    let slots = |section: &str, slots: &[&str]| -> Vec<String> {
        let key = |slot: &&str| format!("color.{section}.{slot}");
        slots.iter().map(key).collect()
    };
    let mut colours = slots("diff", &DIFF_SLOTS);
    colours.extend(slots("decorate", &DECORATE_SLOTS));
    colours.extend(slots("grep", &GREP_SLOTS));
    let mut rows: Vec<(&str, &str)> = KEYS.to_vec();
    rows.extend(colours.iter().map(|slot| (slot.as_str(), "red")));
    assert_eq!(rows.len(), 81);
    let read = Expect::Git(READ_BY_COMMAND);
    for (key, good) in rows {
        let good = if key == "diff.orderFile" {
            text(&order)
        } else {
            good
        };
        let bad = match key {
            "core.maxTreeDepth" => "-1",
            "diff.orderFile" => "/nonexistent/x",
            _ => "order",
        };
        let by_section = !key.starts_with("core.") && !key.starts_with("remote.");
        for (value, accepted) in [(good, true), (bad, false)] {
            let at = format!("{format} {key}={value}");
            set(&setting(key, value));
            let (found, taken) = same(&repo, &at, |repo| {
                repo.history_commits(&tip, &base, POINTERS)
            });
            // The two exceptions among the keys are told below.
            let excepted = ["color.diff", "color.ui"].contains(&key) && accepted;
            match (by_section, excepted) {
                (_, true) => assert_eq!(taken, [Route::Library], "{at}"),
                (true, false) => assert_eq!(taken, [Route::Subprocess(READ_BY_COMMAND)], "{at}"),
                (false, false) => assert!(!taken.contains(&Route::Library), "{at}: {taken:?}"),
            }
            match (accepted || !known_to_git(key), CHANGING.contains(&key)) {
                (false, _) => assert!(found.is_err(), "{at}: {found:?}"),
                (true, false) => assert_eq!(found.as_ref(), Ok(&plain), "{at}"),
                (true, true) => {
                    let found = found.unwrap();
                    assert_ne!(found, plain, "{at}");
                    println!("{at}: {:?}", made.told(&found));
                }
            }
        }
    }
    // What each of the two does.
    set("[log]\n\tshowRoot = false\n");
    assert_eq!(made.told(&ask(read).unwrap())[0], "r:", "{format}");
    set(&setting("diff.orderFile", text(&order)));
    assert_eq!(
        made.told(&ask(read).unwrap())[1],
        "c1:M b.dvc,M a.dvc",
        "{format}"
    );

    // What the rule by section leaves to the library.
    let switches = [
        "never", "always", "auto", "true", "false", "yes", "no", "on", "off", "0", "1", "ALWAYS",
        "Auto",
    ];
    let mut exceptions: Vec<(&str, &str)> = Vec::new();
    for key in ["color.ui", "color.diff"] {
        exceptions.extend(switches.map(|value| (key, value)));
    }
    exceptions.extend([("diff.tool", "vimdiff"), ("diff.guitool", "meld")]);
    for (key, value) in exceptions {
        set(&setting(key, value));
        assert_eq!(ask(library).as_ref(), Ok(&plain), "{format} {key}={value}");
    }
    // The same keys with a value that is no switch, or with none, and
    // keys of the sections nobody measured.
    for settings in [
        "[color]\n\tui\n",
        "[color]\n\tdiff\n",
        "[color]\n\tui = 2\n",
        "[diff]\n\ttool\n",
        "[diff]\n\texternal = false\n",
        "[log]\n\tshowRoot\n",
        "[log]\n\tunknownToAnyone = 1\n",
        "[format]\n\tunknownToAnyone = 1\n",
        "[grep]\n\tunknownToAnyone = 1\n",
        "[log]\n\tdecorate = full\n",
        "[log]\n\tinitialDecorationSet = all\n",
        "[log]\n\texcludeDecoration = refs/heads/*\n",
        "[format]\n\tnotes = true\n",
    ] {
        set(settings);
        let (found, taken) = same(&repo, settings, |repo| {
            repo.history_commits(&tip, &base, POINTERS)
        });
        assert_eq!(taken, [Route::Subprocess(READ_BY_COMMAND)], "{settings}");
        if let Ok(found) = found {
            assert_eq!(found, plain, "{format} {settings}");
        }
    }
    // A mailmap `git log` reads, and dies on when the key has no value.
    for settings in ["[mailmap]\n\tfile\n", "[mailmap]\n\tblob\n"] {
        set(settings);
        let refused = ask(read).unwrap_err();
        assert!(refused.contains("mailmap."), "{format}: {refused}");
    }
    set(&format!("[mailmap]\n\tfile = {}\n", text(&order)));
    assert_eq!(ask(read).as_ref(), Ok(&plain), "{format}");
    // A hooks path without a value: in the repository's file the library
    // finds it when it opens the repository.
    set("[core]\n\thooksPath\n");
    ask(Expect::Git("a hooks path git may refuse")).unwrap_err();
    // Sections this command does not read.
    set(
        "[status]\n\tshowUntrackedFiles = no\n[rerere]\n\tenabled = true\n[index]\n\tthreads = garbage\n",
    );
    assert_eq!(ask(library).as_ref(), Ok(&plain), "{format}");
    set("");

    // The same settings in the file of the user, which the library never
    // opens.
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    assert!(home.join(TEST_HOME).is_file());
    fs::write(home.join(".gitconfig"), "[log]\n\tshowRoot = false\n").unwrap();
    let rootless = ask(read).unwrap();
    assert_eq!(made.told(&rootless)[0], "r:", "{format}");
    for settings in [
        "[log]\n\tdate = iso\n",
        "[format]\n\tpretty = fuller\n",
        "[grep]\n\tcolumn = true\n",
        "[diff]\n\trenameLimit = 5\n",
        "[core]\n\tmaxTreeDepth = 4096\n",
        "[remote \"x\"]\n\tpromisor = true\n",
        "[color \"decorate\"]\n\ttag = red\n",
    ] {
        fs::write(home.join(".gitconfig"), settings).unwrap();
        assert_eq!(ask(read).as_ref(), Ok(&plain), "{settings}");
    }
    for (settings, key) in [
        ("[mailmap]\n\tfile\n", "mailmap.file"),
        ("[mailmap]\n\tblob\n", "mailmap.blob"),
        ("[core]\n\thooksPath\n", "core.hookspath"),
    ] {
        fs::write(home.join(".gitconfig"), settings).unwrap();
        let refused = ask(read).unwrap_err();
        assert!(refused.contains(key), "{format}: {refused}");
    }
    let twice = "[core]\n\tHOOKSPATH\n\thookspath = hooks\n";
    fs::write(home.join(".gitconfig"), twice).unwrap();
    let _ = ask(read);
    let quiet = "[color]\n\tui = always\n[diff]\n\ttool = x\n[core]\n\thooksPath = hooks\n";
    fs::write(home.join(".gitconfig"), quiet).unwrap();
    assert_eq!(ask(library).as_ref(), Ok(&plain), "{format}");
    fs::remove_file(home.join(".gitconfig")).unwrap();
}

#[test]
fn settings_a_history_reads_send_it_to_git_in_sha1() {
    if alone!() {
        configured("sha1");
    }
}

#[test]
fn settings_a_history_reads_send_it_to_git_in_sha256() {
    if alone!() {
        configured("sha256");
    }
}

/// One `GitRepo` across what `git` processes write: commits made after a
/// question are in the next answer, and collecting in between changes
/// nothing.
#[test]
fn histories_see_what_git_wrote_since() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        let mut made = Story::new(&repo, "fresh");
        let tree = |a: usize, f: usize| [("a.dvc", "100644", a), ("f", "100644", f)];
        made.add("c0", &[], 0, &tree(0, 0));
        made.add("c1", &["c0"], 10, &tree(1, 0));
        made.add("c2", &["c1"], 20, &tree(1, 1));
        let keep = |made: &Story, name: &str| {
            let branch = format!("refs/heads/{name}");
            git(&repo, ["update-ref", &branch, made.id(name)]);
        };
        keep(&made, "c2");
        assert_eq!(made.pointers("c2", "c0"), ["c1:M a.dvc"], "{format}");
        made.add("d0", &["c2"], 100, &tree(2, 1));
        made.add("d1", &["d0"], 110, &tree(3, 1));
        assert_eq!(
            made.pointers("d1", "c0"),
            ["c1:M a.dvc", "d0:M a.dvc", "d1:M a.dvc"],
            "{format}"
        );
        keep(&made, "d1");
        git(&repo, ["repack", "-a", "-d", "-q"]);
        git(&repo, ["pack-refs", "--all", "--prune"]);
        assert_eq!(made.pointers("d1", "c2"), ["d0:M a.dvc", "d1:M a.dvc"]);
        made.add("side", &["c1"], 150, &tree(4, 0));
        made.add("joined", &["d1", "side"], 300, &tree(4, 1));
        assert_eq!(
            made.pointers("joined", "d1"),
            ["side:M a.dvc", "joined:"],
            "{format}"
        );
        // What no ref keeps is gone after a collection, and the library
        // does not remember it.
        let lost = made.id("joined").to_owned();
        git(&repo, ["gc", "-q", "--prune=now"]);
        let gone = Expect::Git(MISSING);
        history(&repo, gone, &lost, made.id("d1"), POINTERS).unwrap_err();
        assert_eq!(made.pointers("d1", "c1"), ["d0:M a.dvc", "d1:M a.dvc"]);
        // The same commits written again are found again.
        let mut again = Story::new(&repo, "fresh");
        again.ids = made.ids.clone();
        again.add("side", &["c1"], 150, &tree(4, 0));
        again.add("joined", &["d1", "side"], 300, &tree(4, 1));
        assert_eq!(again.id("joined"), lost, "{format}");
        assert_eq!(again.pointers("joined", "d1"), ["side:M a.dvc", "joined:"]);
        git(&repo, ["commit-graph", "write", "--reachable"]);
        assert_eq!(again.pointers("joined", "c2").len(), 4, "{format}");
        // A setting written since sends the next question to `git`.
        git(&repo, ["config", "log.showRoot", "false"]);
        let read = Expect::Git(READ_BY_COMMAND);
        let (tip, base) = (again.id("joined"), again.id("c2"));
        assert_eq!(history(&repo, read, tip, base, POINTERS).unwrap().len(), 4);
        git(&repo, ["config", "--unset", "log.showRoot"]);
        assert_eq!(again.pointers("joined", "c2").len(), 4, "{format}");
    }
}

/// The library reads no commit-graph file, so a damaged one cannot change
/// the history it shows: always what the commits say. `git` follows the
/// file, and then answers the same, something else, or fails; that
/// difference is a recorded one, and how often each happens is printed.
#[test]
fn a_damaged_commit_graph_file_does_not_reach_a_history() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("graph-history");
        let pairs = [("merge", "first"), ("merge", "side"), ("third", "side")];
        // Everything would show a submodule that came, which is `git`'s.
        let keeps = [TEXTS, POINTERS];
        let ask = |choice: Choice| {
            routes(|| {
                with_backend(choice, || {
                    let mut found = Vec::new();
                    for (tip, base) in pairs {
                        let (tip, base) = (lab.id(tip), lab.id(base));
                        for keep in keeps {
                            found.push(repo.history_commits(tip, base, keep).ok());
                        }
                    }
                    found
                })
            })
        };
        let (stored, _) = ask(Choice::Subprocess);
        assert!(stored.iter().all(Option::is_some), "{format}");
        assert!(stored.iter().flatten().any(|groups| !groups.is_empty()));
        git(&repo, ["commit-graph", "write", "--reachable"]);
        assert_eq!(ask(Choice::Subprocess).0, stored, "{format}");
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
            assert_eq!(taken.len(), stored.len(), "{format} byte {at}");
            assert!(
                taken.iter().all(|(_, route)| *route == Route::Library),
                "{format} byte {at}: {taken:?}"
            );
            for (by_git, stored) in ask(Choice::Subprocess).0.iter().zip(&stored) {
                match by_git {
                    Some(_) if by_git == stored => equal += 1,
                    Some(_) => other += 1,
                    None => failed += 1,
                }
            }
        }
        println!(
            "{format}: with a damaged commit-graph file git shows the history of the commits \
             {equal} times, another {other} times, and fails {failed} times"
        );
        assert!(equal > 0, "{format}");
        assert!(equal + other + failed >= 24 * stored.len(), "{format}");
    }
}

/// One handle shared by threads that ask for histories while `git` adds
/// commits and rewrites the packs: every answer is the one `git` gives
/// for the same ids.
#[test]
fn threads_read_histories_through_one_handle_while_git_rewrites_the_store() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = &lab.copy("threads-histories");
        let (first, side, merge) = (lab.id("first"), lab.id("side"), lab.id("merge"));
        let (tree, other) = (lab.id("tree"), lab.id("legacy-tree"));
        let by_git = |tip: &str, base: &str, keep: Changed<'_>| {
            with_backend(Choice::Subprocess, || {
                repo.history_commits(tip, base, keep).unwrap()
            })
        };
        let whole = by_git(merge, first, Changed::All);
        let part = by_git(merge, side, TEXTS);
        assert!(whole.len() == 4 && part.len() == 3, "{format}");
        let latest = Mutex::new(merge.to_owned());
        let done = AtomicBool::new(false);

        let answered = std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                let mut parent = merge.to_owned();
                for round in 0..16 {
                    let tree = if round % 2 == 0 { other } else { tree };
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
                        let ask = |tip: &str, base: &str, keep: Changed<'_>| {
                            repo.history_commits(tip, base, keep).unwrap()
                        };
                        let one = |call: usize| match (call + reader) % 3 {
                            0 => assert_eq!(&ask(merge, first, Changed::All), whole),
                            1 => assert_eq!(&ask(merge, side, TEXTS), part),
                            _ => {
                                let tip = latest.lock().unwrap().clone();
                                let found = ask(&tip, side, TEXTS);
                                assert_eq!(found, by_git(&tip, side, TEXTS));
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
            assert!(queries >= 150, "{format}: {queries}");
            assert!(library >= 30, "{format}: {library} of {queries}");
        }
    }
}

const HISTORIES: usize = 45;
const PAIRS: usize = 25;

#[derive(Default)]
struct Counts {
    queries: AtomicUsize,
    /// Queries the library answered, of the two selections together.
    library: AtomicUsize,
    /// Ranges with a merge among their commits, and those of them the
    /// library answered for the pointers.
    merges: AtomicUsize,
    merges_by_library: AtomicUsize,
    /// Merges shown with an empty group, and merges left out, where
    /// pointers are kept.
    merges_shown: AtomicUsize,
    merges_left_out: AtomicUsize,
    groups: AtomicUsize,
}

/// One random history in one state of the store: every pair is asked for
/// what its commits changed among the pointers and among all paths.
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
    let count = dag.ids.len();
    let is_merge = |id: &String| {
        let commit = dag.ids.iter().position(|known| known == id).unwrap();
        dag.parents[commit].len() > 1
    };
    let add = |count: &AtomicUsize, more: usize| count.fetch_add(more, Ordering::Relaxed);
    for pair in 0..PAIRS {
        let (tip, base) = (random.below(count), random.below(count));
        let at = format!(
            "{format} history {index} seed {seed} {times:?} state {state} pair {pair}: \
             commits {tip} {base}"
        );
        let (tip, base) = (dag.ids[tip].as_str(), dag.ids[base].as_str());
        let range = with_backend(Choice::Subprocess, || repo.range(&[tip], &[base]));
        let mut range = range.unwrap_or_else(|error| panic!("{at}: {error}"));
        range.reverse();
        let merge = range.iter().any(is_merge);
        add(&counts.merges, usize::from(merge));
        for keep in [POINTERS, Changed::All] {
            let (found, taken) = same(&repo, &at, |repo| repo.history_commits(tip, base, keep));
            let found = found.unwrap_or_else(|error| panic!("{at}: {error}"));
            // Only a submodule that moved, came or went sends a generated
            // history to `git`.
            let by_library = match taken[..] {
                [Route::Library] => true,
                [Route::Subprocess(HIDDEN_SUBMODULE)] => false,
                _ => panic!("{at}: {taken:?}"),
            };
            add(&counts.queries, 1);
            add(&counts.library, usize::from(by_library));
            let shown: Vec<&String> = found.iter().map(|(commit, _)| commit).collect();
            if keep == Changed::All {
                assert_eq!(shown, range.iter().collect::<Vec<_>>(), "{at}");
                continue;
            }
            // The commits of the range that are shown, in its order; a
            // merge with nothing below it and no other commit so.
            let mut rest = range.iter();
            for commit in &shown {
                assert!(rest.any(|next| next == *commit), "{at}");
            }
            for (commit, changes) in &found {
                assert_eq!(changes.is_empty(), is_merge(commit), "{at}");
            }
            let merges = range.iter().filter(|commit| is_merge(commit)).count();
            let merges_shown = shown.iter().filter(|commit| is_merge(commit)).count();
            add(&counts.merges_by_library, usize::from(merge && by_library));
            if by_library {
                add(&counts.merges_shown, merges_shown);
                add(&counts.merges_left_out, merges - merges_shown);
                add(&counts.groups, found.len());
            }
        }
    }
}

fn random_histories(format: &'static str) {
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
        "{format}: {} queries, {} answered by the library; {} ranges with a merge, {} of them \
         answered by the library for the pointers; there {} groups, {} merges shown and {} \
         left out",
        count(&counts.queries),
        count(&counts.library),
        count(&counts.merges),
        count(&counts.merges_by_library),
        count(&counts.groups),
        count(&counts.merges_shown),
        count(&counts.merges_left_out)
    );
    let pairs = seeds.len() * PAIRS;
    assert_eq!(count(&counts.queries), 2 * pairs, "{format}");
    if !own {
        return;
    }
    // A quarter of the ranges have a merge among their commits.
    assert!(4 * count(&counts.merges) >= pairs, "{format}");
    assert!(4 * count(&counts.merges_by_library) >= pairs, "{format}");
    assert!(count(&counts.merges_shown) >= 100, "{format}");
    assert!(count(&counts.merges_left_out) >= 100, "{format}");
}

#[test]
fn random_histories_agree_in_sha1() {
    if alone!() {
        random_histories("sha1");
    }
}

#[test]
fn random_histories_agree_in_sha256() {
    if alone!() {
        random_histories("sha256");
    }
}
