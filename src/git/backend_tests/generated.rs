//! Generated trees for the comparisons, the same ones on every run, and a
//! store that writes them as objects: no name has to exist in a file
//! system, and one `git` process writes many objects.

use std::collections::{BTreeMap, HashMap};

use super::trees::Random;
use super::*;

/// Names that sort around the slash, that the pathspecs of the callers
/// select or nearly select, that mean something in a pattern, and that are
/// no text or hold a line feed.
pub(super) const NAMES: [&[u8]; 18] = [
    b"a",
    b"a-",
    b"a.",
    b"a0",
    b"d",
    b"d.dvc",
    b"x.dvc",
    b"*.dvc",
    b"**",
    b".dvc",
    b"q.wm-storage.json",
    b".workspace-mgr-archive.json",
    b"n\xff",
    b"l\nf.dvc",
    b"with space",
    b"[b].dvc",
    b"x.dvcx",
    b"Z",
];

/// The modes of the entries that are no directory. A submodule names one
/// of the store's commits that are not stored, the others one of its blobs.
pub(super) const MODES: [&str; 4] = ["100644", "100755", "120000", "160000"];
pub(super) const CONTENTS: usize = 6;
const DEPTH: usize = 5;

/// Names further seeds for the randomized comparisons, separated by
/// commas: they then run with these in place of their own.
const SEEDS: &str = "WORKSPACE_MGR_TEST_SEEDS";

/// The seeds of a randomized comparison and whether they are its own. The
/// counts a comparison expects of its generator hold for its own seeds.
pub(super) fn seeds(own: &[u64]) -> (Vec<u64>, bool) {
    let Some(named) = std::env::var_os(SEEDS) else {
        return (own.to_vec(), true);
    };
    let named = named.to_str().unwrap();
    let further = named.split(',').map(|seed| seed.trim().parse().unwrap());
    (further.collect(), false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Node {
    /// A mode and which of the store's ids of that kind.
    Leaf(&'static str, usize),
    Tree(BTreeMap<Vec<u8>, Node>),
}

impl Node {
    /// A tree of the files given as `(path, mode, id)`.
    pub(super) fn of(files: &[(&str, &'static str, usize)]) -> Self {
        let mut root = BTreeMap::new();
        for (path, mode, id) in files {
            let mut tree = &mut root;
            let mut parts = path.split('/').peekable();
            while let Some(part) = parts.next() {
                let name = part.as_bytes().to_vec();
                if parts.peek().is_none() {
                    tree.insert(name, Self::Leaf(mode, *id));
                    break;
                }
                let below = tree
                    .entry(name)
                    .or_insert_with(|| Self::Tree(BTreeMap::new()));
                let Self::Tree(entries) = below else {
                    panic!("{path} is below a file");
                };
                tree = entries;
            }
        }
        Self::Tree(root)
    }

    fn leaf(random: &mut Random) -> Self {
        // Few submodules: one that comes, goes or moves is `git`'s to
        // compare.
        let mode = MODES[[0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 2, 2, 2, 3][random.below(16)]];
        Self::Leaf(mode, random.below(CONTENTS))
    }

    fn entry(random: &mut Random, depth: usize) -> Self {
        if depth < DEPTH && random.below(5) < 2 {
            Self::grown(random, depth + 1)
        } else {
            Self::leaf(random)
        }
    }

    /// A random tree, `depth` levels below a root.
    pub(super) fn grown(random: &mut Random, depth: usize) -> Self {
        let most = if depth == 0 { 9 } else { 4 };
        let mut entries = BTreeMap::new();
        for _ in 0..random.below(most + 1) {
            let name = NAMES[random.below(NAMES.len())].to_vec();
            entries.insert(name, Self::entry(random, depth));
        }
        Self::Tree(entries)
    }

    /// Changes a tree in a few places: an entry is deleted, replaced,
    /// given another kind or another content, or changed below.
    pub(super) fn mutate(&mut self, random: &mut Random, depth: usize) {
        let Self::Tree(entries) = self else {
            return;
        };
        for _ in 0..1 + random.below(3) {
            let name = match entries.len() {
                present if present > 0 && random.below(3) > 0 => {
                    entries.keys().nth(random.below(present)).unwrap().clone()
                }
                _ => NAMES[random.below(NAMES.len())].to_vec(),
            };
            let how = random.below(6);
            match entries.get_mut(&name) {
                None => {
                    entries.insert(name, Self::entry(random, depth));
                }
                Some(_) if how == 0 => {
                    entries.remove(&name);
                }
                Some(below @ Self::Tree(_)) if how < 4 => below.mutate(random, depth + 1),
                Some(Self::Leaf(mode, _)) if how == 1 => {
                    let others = MODES.iter().filter(|other| *other != mode);
                    *mode = others.copied().nth(random.below(3)).unwrap();
                }
                Some(Self::Leaf(_, id)) if how == 2 => {
                    *id = (*id + 1 + random.below(CONTENTS - 1)) % CONTENTS;
                }
                Some(found) => *found = Self::entry(random, depth),
            }
        }
    }
}

/// The head of a commit as `git` writes it.
pub(super) fn commit_body(tree: &str, parents: &[&str], time: i64, message: &str) -> Vec<u8> {
    let mut body = format!("tree {tree}\n");
    for parent in parents {
        body += &format!("parent {parent}\n");
    }
    let who = format!("Lab <lab@example.invalid> {time} +0000");
    body += &format!("author {who}\ncommitter {who}\n\n{message}\n");
    body.into_bytes()
}

pub(super) struct Store<'a> {
    repo: &'a GitRepo,
    scratch: tempfile::TempDir,
    files: usize,
    pub(super) blobs: Vec<String>,
    /// Ids of commits that are not stored.
    pub(super) links: Vec<String>,
    written: HashMap<Vec<u8>, String>,
}

impl<'a> Store<'a> {
    pub(super) fn new(repo: &'a GitRepo) -> Self {
        let mut store = Self {
            repo,
            scratch: tempfile::tempdir().unwrap(),
            files: 0,
            blobs: Vec::new(),
            links: Vec::new(),
            written: HashMap::new(),
        };
        let contents: Vec<Vec<u8>> = (0..CONTENTS)
            .map(|content| format!("content {content}\n").into_bytes())
            .collect();
        store.blobs = store.objects("blob", &contents);
        let hex = store.blobs[0].len();
        store.links = (1..=CONTENTS)
            .map(|link| link.to_string().repeat(hex))
            .collect();
        store
    }

    /// Writes objects of one kind with the bodies given, those not written
    /// before in one process, and gives their ids in the order of the
    /// bodies.
    pub(super) fn objects(&mut self, kind: &str, bodies: &[Vec<u8>]) -> Vec<String> {
        let key = |body: &[u8]| [kind.as_bytes(), b"\0", body].concat();
        let mut paths = String::new();
        let mut new = Vec::new();
        for body in bodies {
            let key = key(body);
            if self.written.contains_key(&key) || new.contains(&key) {
                continue;
            }
            let file = self.scratch.path().join(self.files.to_string());
            self.files += 1;
            fs::write(&file, body).unwrap();
            paths += &format!("{}\n", text(&file));
            new.push(key);
        }
        if !new.is_empty() {
            let write = ["hash-object", "-t", kind, "-w", "--stdin-paths"];
            let ids = git_fed(self.repo, &write, paths.as_bytes());
            let ids: Vec<&str> = ids.lines().collect();
            assert_eq!(ids.len(), new.len(), "{kind}");
            for (key, id) in new.into_iter().zip(ids) {
                self.written.insert(key, id.to_owned());
            }
        }
        bodies
            .iter()
            .map(|body| self.written[&key(body)].clone())
            .collect()
    }

    /// The stored bytes of a tree, once every tree below it is written.
    fn body(&self, node: &Node) -> Option<Vec<u8>> {
        let Node::Tree(entries) = node else {
            panic!("a tree is written from a tree");
        };
        let mut records = Vec::new();
        for (name, entry) in entries {
            let (mode, id, order) = match entry {
                Node::Tree(_) => {
                    let key = [&b"tree\0"[..], &self.body(entry)?].concat();
                    let order = [name.as_slice(), b"/"].concat();
                    ("40000", self.written.get(&key)?.as_str(), order)
                }
                Node::Leaf(mode, id) => {
                    let ids = if *mode == "160000" {
                        &self.links
                    } else {
                        &self.blobs
                    };
                    (*mode, ids[*id].as_str(), name.clone())
                }
            };
            let record = [mode.as_bytes(), b" ", name, b"\0", &raw_id(id)].concat();
            records.push((order, record));
        }
        records.sort();
        Some(records.into_iter().flat_map(|(_, record)| record).collect())
    }

    fn unwritten(&self, node: &Node, bodies: &mut Vec<Vec<u8>>) {
        let Node::Tree(entries) = node else {
            return;
        };
        match self.body(node) {
            Some(body) => bodies.push(body),
            None => {
                for entry in entries.values() {
                    self.unwritten(entry, bodies);
                }
            }
        }
    }

    /// Writes the trees and gives their ids, the lowest trees first: a
    /// tree names the ids of those below it.
    pub(super) fn trees(&mut self, roots: &[&Node]) -> Vec<String> {
        loop {
            let whole: Option<Vec<Vec<u8>>> = roots.iter().map(|root| self.body(root)).collect();
            if let Some(bodies) = whole {
                return self.objects("tree", &bodies);
            }
            let mut bodies = Vec::new();
            for root in roots {
                self.unwritten(root, &mut bodies);
            }
            self.objects("tree", &bodies);
        }
    }

    pub(super) fn tree(&mut self, root: &Node) -> String {
        self.trees(&[root]).remove(0)
    }

    /// A commit as `git commit-tree` writes it at the time given.
    pub(super) fn commit(&self, tree: &str, parents: &[&str], time: i64, message: &str) -> String {
        let date = format!("@{time} +0000");
        let mut command = std::process::Command::new("git");
        command
            .arg("-C")
            .arg(&self.repo.root)
            .args(["commit-tree", tree, "-m", message]);
        for parent in parents {
            command.args(["-p", parent]);
        }
        command
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date);
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// A commit without parents for each tree.
    pub(super) fn commits(&mut self, trees: &[String]) -> Vec<String> {
        let bodies: Vec<Vec<u8>> = trees
            .iter()
            .map(|tree| commit_body(tree, &[], 1_700_000_000, "made"))
            .collect();
        self.objects("commit", &bodies)
    }
}

/// How the committer times of a generated history go with its order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Times {
    /// Every commit is later than the ones before it.
    Rising,
    /// Four times in all, in no order.
    Tied,
    /// Any time within a window: children older than their parents.
    Skewed,
}

pub(super) const FIRST_TIME: i64 = 1_700_000_000;

/// A history of 5 to 45 commits with up to three parents each among the
/// eight commits before it, and several roots. The tree of a commit is
/// the changed tree of one of its parents; a merge often keeps it as it is.
pub(super) struct Dag {
    pub(super) ids: Vec<String>,
    pub(super) parents: Vec<Vec<usize>>,
    /// For each commit the set of its ancestors, itself included, as bits.
    pub(super) ancestors: Vec<u64>,
}

impl Dag {
    pub(super) fn grow(store: &mut Store, random: &mut Random, times: Times) -> Self {
        let count = 5 + random.below(41);
        let mut nodes: Vec<Node> = Vec::new();
        let mut parents: Vec<Vec<usize>> = Vec::new();
        let mut stamps = Vec::new();
        for index in 0..count {
            let wanted = match random.below(12) {
                0 => 0,
                1..=6 => 1,
                7..=9 => 2,
                _ => 3,
            };
            let from = index.saturating_sub(8);
            let mut chosen: Vec<usize> = Vec::new();
            while chosen.len() < wanted.min(index - from) {
                let parent = from + random.below(index - from);
                if !chosen.contains(&parent) {
                    chosen.push(parent);
                }
            }
            let node = if chosen.is_empty() {
                Node::grown(random, 0)
            } else {
                let mut node = nodes[chosen[random.below(chosen.len())]].clone();
                if chosen.len() == 1 || random.below(2) == 0 {
                    node.mutate(random, 0);
                }
                node
            };
            stamps.push(match times {
                Times::Rising => index * 10,
                Times::Tied => random.below(4) * 10,
                Times::Skewed => random.below(400),
            });
            nodes.push(node);
            parents.push(chosen);
        }
        let trees = store.trees(&nodes.iter().collect::<Vec<_>>());
        let mut ids: Vec<String> = Vec::new();
        let mut ancestors: Vec<u64> = Vec::new();
        for index in 0..count {
            let above: Vec<&str> = parents[index].iter().map(|at| ids[*at].as_str()).collect();
            let time = FIRST_TIME + stamps[index] as i64;
            let id = store.commit(&trees[index], &above, time, &format!("commit {index}"));
            let reached = parents[index].iter().map(|at| ancestors[*at]);
            ancestors.push(reached.fold(1 << index, |all, one| all | one));
            ids.push(id);
        }
        Self {
            ids,
            parents,
            ancestors,
        }
    }
}

#[test]
fn generated_trees_are_the_ones_git_makes_of_the_same_entries() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let directory = tempfile::tempdir().unwrap();
        let repo = init(&directory.path().join("repo"), format);
        let mut store = Store::new(&repo);
        let mut random = Random(7);
        let mut deepest = 0;
        for _ in 0..12 {
            let mut node = Node::grown(&mut random, 0);
            node.mutate(&mut random, 0);
            let tree = store.tree(&node);
            // `mktree` sorts the entries and writes the same object.
            fn check(repo: &GitRepo, store: &Store, node: &Node, depth: usize) -> (String, usize) {
                let Node::Tree(entries) = node else {
                    panic!();
                };
                let mut listing = Vec::new();
                let mut deepest = depth;
                for (name, entry) in entries {
                    let attributes = match entry {
                        Node::Tree(_) => {
                            let (tree, below) = check(repo, store, entry, depth + 1);
                            deepest = deepest.max(below);
                            format!("040000 tree {tree}")
                        }
                        Node::Leaf("160000", id) => format!("160000 commit {}", store.links[*id]),
                        Node::Leaf(mode, id) => format!("{mode} blob {}", store.blobs[*id]),
                    };
                    listing.extend_from_slice(attributes.as_bytes());
                    listing.push(b'\t');
                    listing.extend_from_slice(name);
                    listing.push(0);
                }
                let tree = git_fed(repo, &["mktree", "-z", "--missing"], &listing);
                (tree, deepest)
            }
            let (made, depth) = check(&repo, &store, &node, 0);
            assert_eq!(tree, made, "{format}");
            deepest = deepest.max(depth);
        }
        assert!(deepest >= 3, "{format}: {deepest}");
        let tree = store.tree(&Node::of(&[("d/x", "100755", 1)]));
        let commits = store.commits(&[tree]);
        let shown = git(&repo, ["ls-tree", "-r", &commits[0]]);
        assert_eq!(
            shown,
            format!("100755 blob {}\td/x", store.blobs[1]),
            "{format}"
        );
        git(
            &repo,
            ["fsck", "--no-dangling", "--connectivity-only", &commits[0]],
        );
        // `commit_body` is what `git commit-tree` writes.
        let tree = store.tree(&Node::of(&[("f", "100644", 2)]));
        let made = store.commit(&tree, &[&commits[0]], FIRST_TIME + 7, "seven");
        let body = commit_body(&tree, &[&commits[0]], FIRST_TIME + 7, "seven");
        assert_eq!(store.objects("commit", &[body]), [made], "{format}");
    }
}
