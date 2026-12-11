//! Ancestry: whether one commit is reachable from another, and their best
//! common ancestor.

use super::objects::{absent, or_doubt, other_format};
use super::trees::literal;
use super::*;

const MISSING: &str = "the library does not find the object";
const OTHER_FORMAT: &str = "object id of the other format";
const NOT_A_REVISION: &str = "not a full object id or ref name";
const NOT_A_COMMIT: &str = "the revision does not name a commit";
const SHALLOW: &str = "a shallow repository";
const SEVERAL_BASES: &str = "more than one best common ancestor";
const ODD_OBJECT: &str = "a commit or tag the library does not vouch for";
const LONG_HISTORY: &str = "the history is long";

type Ancestry = (
    std::result::Result<bool, String>,
    std::result::Result<Option<String>, String>,
);

/// Both questions about a pair, each through both backends.
fn ask(repo: &GitRepo, expect: Expect, one: &str, two: &str) -> Ancestry {
    (
        agree(repo, expect, |repo| repo.is_ancestor(one, two)),
        agree(repo, expect, |repo| repo.merge_base(one, two)),
    )
}

fn commit(repo: &GitRepo, tree: &str, message: &str, parents: &[&str]) -> String {
    let mut args = vec!["commit-tree", tree, "-m", message];
    for parent in parents {
        args.extend(["-p", parent]);
    }
    git_fed(repo, &args, b"")
}

/// The pairs of the Lab's history with what holds for each: whether the
/// first is an ancestor of the second, and the name of their common
/// ancestor.
const PAIRS: [(&str, &str, bool, Option<&str>); 12] = [
    ("first", "merge", true, Some("first")),
    ("merge", "first", false, Some("first")),
    ("merge", "merge", true, Some("merge")),
    ("first", "second", true, Some("first")),
    ("third", "second", false, Some("second")),
    ("unrelated", "merge", false, None),
    ("merge", "unrelated", false, None),
    ("side", "third", false, Some("first")),
    ("third", "side", false, Some("first")),
    ("side", "merge", true, Some("side")),
    ("third", "merge", true, Some("third")),
    ("second", "side", false, Some("first")),
];

/// The same pairs named through refs and tags.
const NAMED: [(&str, &str, bool, Option<&str>); 9] = [
    ("refs/tags/v1", "HEAD", true, Some("first")),
    ("HEAD", "refs/tags/v1", false, Some("first")),
    ("refs/tags/v2", "refs/heads/main", true, Some("first")),
    ("refs/heads/main", "refs/tags/v2", false, Some("first")),
    ("refs/tags/v2", "refs/tags/v1", true, Some("first")),
    ("HEAD", "refs/heads/main", true, Some("merge")),
    ("refs/heads/side", "refs/heads/sym2", true, Some("side")),
    ("refs/heads/unrelated", "HEAD", false, None),
    ("refs/heads/side", "refs/heads/unrelated", false, None),
];

fn walked(shape: &Shape) -> Expect {
    match shape.name {
        "shallow" => or_doubt(shape.expect, SHALLOW),
        _ => shape.expect,
    }
}

#[test]
fn ancestry_agrees_in_every_shape() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        for shape in lab.shapes() {
            let expect = walked(&shape);
            // The shapes that hold the Lab's history and refs unchanged.
            let stored = matches!(
                shape.name,
                "loose" | "packed" | "linked" | "separate-git-dir" | "alternates" | "include"
            );
            let at = |one: &str, two: &str| format!("{format} {} {one} {two}", shape.name);
            for (one, two, ancestor, base) in PAIRS {
                let found = ask(&shape.repo, expect, lab.id(one), lab.id(two));
                if stored || matches!(shape.name, "loose-over-packed" | "subdirectory") {
                    let base = base.map(|base| lab.id(base).to_owned());
                    assert_eq!(found, (Ok(ancestor), Ok(base)), "{}", at(one, two));
                }
            }
            for (one, two, ancestor, base) in NAMED {
                let found = ask(&shape.repo, expect, one, two);
                // The linked checkout has a `HEAD` of its own, detached at
                // the same commit.
                if stored {
                    let base = base.map(|base| lab.id(base).to_owned());
                    assert_eq!(found, (Ok(ancestor), Ok(base)), "{}", at(one, two));
                }
            }
        }
    }
}

/// Revisions the library does not read, and objects that are no commits:
/// the answer and every error text are those of `git`.
#[test]
fn revisions_the_library_does_not_resolve_are_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let merge = lab.id("merge");
        let gone = absent(merge);
        let other = other_format(merge);
        let cases = [
            ("main", NOT_A_REVISION, true),
            ("HEAD~1", NOT_A_REVISION, true),
            ("refs/heads/main^", "not a full ref name", true),
            (&merge[..12], NOT_A_REVISION, true),
            ("heads/main", NOT_A_REVISION, true),
            (lab.id("blob"), NOT_A_COMMIT, false),
            (lab.id("tree"), NOT_A_COMMIT, false),
            ("refs/tags/tree-tag", NOT_A_COMMIT, false),
            ("refs/tags/blob-tag", NOT_A_COMMIT, false),
            (gone.as_str(), MISSING, false),
            (other.as_str(), OTHER_FORMAT, false),
            (
                "refs/heads/absent",
                "the library does not find the ref",
                false,
            ),
        ];
        for (revision, doubt, works) in cases {
            let expect = Expect::Git(doubt);
            for (one, two) in [(revision, merge), (merge, revision)] {
                let (ancestor, base) = ask(&lab.repo, expect, one, two);
                let at = format!("{format} {one} {two}");
                assert_eq!(ancestor.is_ok(), works, "{at}: {ancestor:?}");
                assert_eq!(base.is_ok(), works, "{at}: {base:?}");
            }
        }
        // An unborn `HEAD` names nothing.
        let unborn = lab.copy("unborn");
        git(&unborn, ["symbolic-ref", "HEAD", "refs/heads/unborn"]);
        let expect = Expect::Git("the library does not find the ref");
        let (ancestor, base) = ask(&unborn, expect, "HEAD", merge);
        assert!(ancestor.is_err() && base.is_err());
    }
}

/// With two best common ancestors `git` prints the one its walk meets
/// first; the library names one only when there is no other.
#[test]
fn a_criss_cross_history_is_left_to_git_for_its_base() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("criss-cross");
        let tree = lab.id("empty-tree");
        let left = commit(&repo, tree, "left", &[lab.id("first")]);
        let right = commit(&repo, tree, "right", &[lab.id("first")]);
        let one = commit(&repo, tree, "one", &[&left, &right]);
        let two = commit(&repo, tree, "two", &[&right, &left]);
        let above = commit(&repo, tree, "above", &[&one]);
        for (name, id) in [("one", &above), ("two", &two)] {
            git(&repo, ["update-ref", &format!("refs/heads/{name}"), id]);
        }
        let states: [&[&str]; 3] = [
            &[],
            &["commit-graph", "write", "--reachable"],
            &["gc", "-q", "--prune=now"],
        ];
        for state in states {
            if !state.is_empty() {
                repo.run(state.iter().copied()).unwrap();
            }
            let several = Expect::Git(SEVERAL_BASES);
            for (first, second) in [(&one, &two), (&two, &one), (&above, &two)] {
                let base = agree(&repo, several, |repo| repo.merge_base(first, second));
                let base = base.unwrap().unwrap();
                assert!(base == left || base == right, "{format} {state:?}");
                let ancestor = agree(&repo, Expect::Library, |repo| {
                    repo.is_ancestor(first, second)
                });
                assert_eq!(ancestor, Ok(false), "{format} {state:?}");
            }
            for (first, second, base) in [(&one, &left, &left), (&right, &two, &right)] {
                let found = ask(&repo, Expect::Library, first, second);
                let ancestor = first == base;
                assert_eq!(found, (Ok(ancestor), Ok(Some(base.clone()))), "{format}");
            }
        }
    }
}

/// The library's own walk passes over a parent it cannot get where `git`
/// fails, so a commit that is not stored must end in a doubt wherever it
/// is met.
#[test]
fn a_history_with_a_commit_that_is_not_stored_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("hole");
        let first = lab.id("first");
        let path = repo.root.join(".git/objects").join(&first[..2]);
        fs::remove_file(path.join(&first[2..])).unwrap();
        let doubt = Expect::Git(MISSING);
        for (one, two) in [
            ("unrelated", "merge"),
            ("merge", "unrelated"),
            ("side", "third"),
            ("second", "side"),
            ("first", "merge"),
            ("merge", "first"),
        ] {
            let (ancestor, base) = ask(&repo, doubt, lab.id(one), lab.id(two));
            assert_eq!(ancestor.is_ok(), base.is_ok(), "{format} {one} {two}");
        }
        // Nothing below the commit asked about is needed here.
        let found = ask(&repo, Expect::Library, lab.id("merge"), lab.id("merge"));
        assert_eq!(found, (Ok(true), Ok(Some(lab.id("merge").to_owned()))));
    }
}

/// Commits `git` would not write. It reads their parents and their time
/// by rules of its own, and the time orders its walk.
#[test]
fn a_commit_git_would_not_write_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("odd");
        let tree = lab.id("empty-tree");
        let first = lab.id("first");
        let who = "Lab <lab@example.invalid>";
        let heads = [
            format!("tree {tree}\nparent {first}\n\nno author\n"),
            format!("tree {tree}\nparent {first}\nauthor {who} 1 +0000\n\nno committer\n"),
            format!(
                "tree {tree}\nparent {first}\nauthor {who} 1 +0000\ncommitter {who}\n\nno time\n"
            ),
            format!(
                "tree {tree}\nparent {first}\nauthor {who} 1 +0000\ncommitter {who} x +0000\n\n"
            ),
            format!(
                "tree {tree}\nparent {first}\nauthor {who} 1 +0000\ncommitter {who} -5 +0000\n\n"
            ),
            format!(
                "tree {tree}\nparent {first}\nauthor {who} 1 +0000\ncommitter {who}  7 +0000\n\n"
            ),
            format!(
                "tree {tree}\nparent {first}\nauthor {who} 1 +0000\ncommitter {who} 7\n\nno zone\n"
            ),
            format!(
                "tree {tree}\nparent {first}\nauthor {who} 1 +0000\n\
                 committer {who} 99999999999999999999 +0000\n\nlate\n"
            ),
            format!(
                "tree {tree}\nauthor {who} 1 +0000\nparent {first}\ncommitter {who} 7 +0000\n\n"
            ),
            format!(
                "tree {tree}\nparent {}\nauthor {who} 1 +0000\ncommitter {who} 7 +0000\n\n",
                first.to_uppercase()
            ),
            format!(
                "tree {tree}\nparent {}\nauthor {who} 1 +0000\ncommitter {who} 7 +0000\n\n",
                &first[..10]
            ),
            format!(
                "tree {tree}\nparent {}\nauthor {who} 1 +0000\ncommitter {who} 7 +0000\n\n",
                lab.id("blob")
            ),
        ];
        for (index, head) in heads.iter().enumerate() {
            let odd = literal(&repo, "commit", head.as_bytes());
            let above = commit(&repo, tree, "above", &[&odd]);
            let at = format!("{format} {index}");
            // The last one is found out when its parent, a blob, is read.
            let doubt = if index == heads.len() - 1 {
                NOT_A_COMMIT
            } else {
                ODD_OBJECT
            };
            let doubt = Expect::Git(doubt);
            for (one, two) in [
                (first, above.as_str()),
                (above.as_str(), lab.id("side")),
                (odd.as_str(), first),
            ] {
                let (ancestor, base) = ask(&repo, doubt, one, two);
                assert_eq!(ancestor.is_ok(), base.is_ok(), "{at} {one} {two}");
            }
        }
        // Parents the commit names twice change nothing.
        let twice = format!(
            "tree {tree}\nparent {first}\nparent {first}\nauthor {who} 1 +0000\n\
             committer {who} 7 +0000\n\ntwice\n"
        );
        let twice = literal(&repo, "commit", twice.as_bytes());
        let found = ask(&repo, Expect::Library, first, &twice);
        assert_eq!(found, (Ok(true), Ok(Some(first.to_owned()))), "{format}");
    }
}

/// The library reads no commit-graph file, so a damaged one cannot change
/// what it answers.
#[test]
fn a_damaged_commit_graph_file_does_not_reach_the_library() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("graph");
        git(&repo, ["commit-graph", "write", "--reachable"]);
        let file = repo.root.join(".git/objects/info/commit-graph");
        let whole = fs::read(&file).unwrap();
        for at in (8..whole.len()).step_by(whole.len() / 24) {
            let mut damaged = whole.clone();
            damaged[at] ^= 0x55;
            fs::remove_file(&file).unwrap();
            fs::write(&file, damaged).unwrap();
            for (one, two, ancestor, base) in PAIRS {
                let (found, taken) = routes(|| {
                    with_backend(Choice::Library, || {
                        let ancestor = repo.is_ancestor(lab.id(one), lab.id(two)).unwrap();
                        (ancestor, repo.merge_base(lab.id(one), lab.id(two)).unwrap())
                    })
                });
                let base = base.map(|base| lab.id(base).to_owned());
                assert_eq!(found, (ancestor, base), "{format} byte {at} {one} {two}");
                assert!(taken.iter().all(|(_, route)| *route == Route::Library));
            }
        }
    }
}

/// A history longer than the library reads goes to `git`; one just short
/// of that is the library's.
#[test]
fn a_long_history_is_left_to_git() {
    if !alone!() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let repo = init(directory.path(), "sha1");
    let tree = git_fed(&repo, &["mktree"], b"");
    let mut script = String::new();
    let mut mark = 0;
    for index in 0..600 {
        mark += 1;
        script.push_str(&format!(
            "commit refs/heads/long\nmark :{mark}\n\
             committer Lab <lab@example.invalid> {} +0000\ndata 0\n",
            1_700_000_000 + index
        ));
        if mark > 1 {
            script.push_str(&format!("from :{}\n", mark - 1));
        }
        script.push('\n');
    }
    git_fed(&repo, &["fast-import", "--quiet"], script.as_bytes());
    let tip = git(&repo, ["rev-parse", "refs/heads/long"]);
    let root = git(&repo, ["rev-list", "--max-parents=0", "refs/heads/long"]);
    let near = git(&repo, ["rev-parse", "refs/heads/long~500"]);
    let other = commit(&repo, &tree, "other", &[]);
    let long = Expect::Git(LONG_HISTORY);
    assert_eq!(
        ask(&repo, long, &root, &tip),
        (Ok(true), Ok(Some(root.clone())))
    );
    assert_eq!(ask(&repo, long, &other, &tip), (Ok(false), Ok(None)));
    assert_eq!(
        ask(&repo, Expect::Library, &near, &tip),
        (Ok(true), Ok(Some(near.clone())))
    );
    assert_eq!(
        ask(&repo, Expect::Library, &tip, &near),
        (Ok(false), Ok(Some(near)))
    );
}

/// A replace ref that gives a commit other parents changes the history
/// `git` walks, as do a grafts file and a `shallow` file.
#[test]
fn a_grafted_history_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, side, merge) = (lab.id("first"), lab.id("side"), lab.id("merge"));
        let stored = (Ok(true), Ok(Some(side.to_owned())));
        assert_eq!(ask(&lab.repo, Expect::Library, side, merge), stored);

        let replaced = lab.copy("replace-graft");
        git(&replaced, ["replace", "--graft", merge, first]);
        let doubt = Expect::Git("replace refs");
        let grafted = (Ok(false), Ok(Some(first.to_owned())));
        assert_eq!(ask(&replaced, doubt, side, merge), grafted, "{format}");

        let grafts = lab.copy("grafts-file");
        fs::create_dir_all(grafts.root.join(".git/info")).unwrap();
        let graft = format!("{merge} {first}\n");
        fs::write(grafts.root.join(".git/info/grafts"), graft).unwrap();
        let doubt = Expect::Git("grafts file");
        assert_eq!(ask(&grafts, doubt, side, merge), grafted, "{format}");

        // A history cut at a commit whose parents are all stored.
        let cut = lab.copy("shallow-file");
        fs::write(cut.root.join(".git/shallow"), format!("{merge}\n")).unwrap();
        let doubt = Expect::Git(SHALLOW);
        assert_eq!(
            ask(&cut, doubt, side, merge),
            (Ok(false), Ok(None)),
            "{format}"
        );
    }
}

/// One `GitRepo` across what `git` processes write: a commit made after a
/// question is seen by the next one, and packing in between changes
/// nothing.
#[test]
fn ancestry_follows_what_git_writes_in_between() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("fresh");
        let tree = lab.id("empty-tree");
        let main = "refs/heads/main";
        let side = "refs/heads/side";
        let route = Expect::Library;
        let merge = lab.id("merge").to_owned();
        assert_eq!(
            ask(&repo, route, main, side),
            (Ok(false), Ok(Some(lab.id("side").to_owned())))
        );
        let next = commit(&repo, tree, "next", &[&merge]);
        git(&repo, ["update-ref", side, &next]);
        assert_eq!(
            ask(&repo, route, main, side),
            (Ok(true), Ok(Some(merge.clone())))
        );
        git(&repo, ["pack-refs", "--all", "--prune"]);
        git(&repo, ["repack", "-q", "-a", "-d"]);
        assert_eq!(
            ask(&repo, route, main, side),
            (Ok(true), Ok(Some(merge.clone())))
        );
        let apart = commit(&repo, tree, "apart", &[]);
        git(&repo, ["update-ref", main, &apart]);
        assert_eq!(ask(&repo, route, main, side), (Ok(false), Ok(None)));
        git(&repo, ["gc", "-q", "--prune=now"]);
        assert_eq!(ask(&repo, route, main, side), (Ok(false), Ok(None)));
        let joined = commit(&repo, tree, "joined", &[&next, &apart]);
        git(&repo, ["update-ref", side, &joined]);
        assert_eq!(
            ask(&repo, route, main, side),
            (Ok(true), Ok(Some(apart.clone())))
        );
        assert_eq!(
            ask(&repo, route, &merge, side),
            (Ok(true), Ok(Some(merge.clone())))
        );
    }
}

/// A small generator of the same numbers on every run.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }
}

const COMMITS: usize = 40;
const QUESTIONS: usize = 300;

/// A history of [`COMMITS`] commits with up to three parents each among
/// the earlier ones and several roots. The times are few and in no order,
/// so that many commits share one and children can be older than parents.
struct Dag {
    ids: Vec<String>,
    /// For each commit the set of its ancestors, itself included, as bits.
    ancestors: Vec<u64>,
}

impl Dag {
    fn grow(repo: &GitRepo, random: &mut Random) -> Self {
        let tree = git_fed(repo, &["mktree"], b"");
        let mut ids: Vec<String> = Vec::new();
        let mut ancestors: Vec<u64> = Vec::new();
        let mut refs = String::new();
        for index in 0..COMMITS {
            let wanted = match random.below(10) {
                0 => 0,
                1..=5 => 1,
                6..=8 => 2,
                _ => 3,
            };
            let mut parents: Vec<usize> = Vec::new();
            while parents.len() < wanted.min(index) {
                let parent = random.below(index);
                if !parents.contains(&parent) {
                    parents.push(parent);
                }
            }
            let mut content = format!("tree {tree}\n");
            let mut reached = 1 << index;
            for parent in &parents {
                content.push_str(&format!("parent {}\n", ids[*parent]));
                reached |= ancestors[*parent];
            }
            let time = 1_700_000_000 + random.below(12);
            let who = format!("Lab <lab@example.invalid> {time} +0000");
            content.push_str(&format!(
                "author {who}\ncommitter {who}\n\ncommit {index}\n"
            ));
            let write = ["hash-object", "-t", "commit", "-w", "--stdin"];
            let id = git_fed(repo, &write, content.as_bytes());
            refs.push_str(&format!("create refs/heads/c{index} {id}\n"));
            ids.push(id);
            ancestors.push(reached);
        }
        git_fed(repo, &["update-ref", "--stdin"], refs.as_bytes());
        Self { ids, ancestors }
    }

    /// The common ancestors of two commits that none of the others
    /// descends from.
    fn bases(&self, one: usize, two: usize) -> Vec<&str> {
        let common = self.ancestors[one] & self.ancestors[two];
        let within = |index: &usize| common & (1 << index) != 0;
        (0..COMMITS)
            .filter(within)
            .filter(|base| {
                !(0..COMMITS)
                    .filter(within)
                    .any(|other| other != *base && self.ancestors[other] & (1 << base) != 0)
            })
            .map(|base| self.ids[base].as_str())
            .collect()
    }
}

/// Asks every question of a history while its objects are loose, and every
/// `sampled`-th one in the two later states. Returns how many of the
/// questions had more than one best base.
fn random_history(format: &'static str, seed: u64, sampled: usize) -> usize {
    let directory = tempfile::tempdir().unwrap();
    let repo = init(directory.path(), format);
    let mut random = Random(seed);
    let dag = Dag::grow(&repo, &mut random);
    let questions: Vec<(usize, usize)> = (0..QUESTIONS)
        .map(|_| (random.below(COMMITS), random.below(COMMITS)))
        .collect();
    let states: [&[&str]; 3] = [
        &[],
        &["commit-graph", "write", "--reachable"],
        &["gc", "-q", "--prune=now"],
    ];
    let mut several = 0;
    for state in states {
        let mut step = 1;
        if !state.is_empty() {
            repo.run(state.iter().copied()).unwrap();
            step = sampled;
        }
        for (one, two) in questions.iter().step_by(step) {
            let at = format!("{format} seed {seed} {state:?} commits {one} {two}");
            let (first, second) = (dag.ids[*one].as_str(), dag.ids[*two].as_str());
            let ancestor = agree(&repo, Expect::Library, |repo| {
                repo.is_ancestor(first, second)
            });
            let reached = dag.ancestors[*two] & (1 << one) != 0;
            assert_eq!(ancestor, Ok(reached), "{at}");
            let bases = dag.bases(*one, *two);
            let expect = if bases.len() > 1 {
                several += 1;
                Expect::Git(SEVERAL_BASES)
            } else {
                Expect::Library
            };
            let base = agree(&repo, expect, |repo| repo.merge_base(first, second)).unwrap();
            match base {
                Some(base) => assert!(bases.contains(&base.as_str()), "{at}: {base}"),
                None => assert!(bases.is_empty(), "{at}"),
            }
        }
    }
    several
}

/// Random histories in three states of the store, against `git` and
/// against the ancestry the test itself knows from how it built them.
fn random_histories(format: &'static str, sampled: usize) {
    let seeds: Vec<u64> = (1..=20u64)
        .map(|seed| seed.wrapping_mul(0x9e37_79b9_7f4a_7c15))
        .collect();
    let workers = std::thread::available_parallelism().map_or(2, usize::from);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let several = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..workers.min(seeds.len()) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(seed) = seeds.get(index) else {
                        break;
                    };
                    let found = random_history(format, *seed, sampled);
                    several.fetch_add(found, std::sync::atomic::Ordering::Relaxed);
                }
            });
        }
    });
    // Some histories have to show the case the library leaves to `git`.
    assert!(several.into_inner() > 0);
}

#[test]
fn random_histories_agree_in_sha1() {
    if rerun_apart_with(module_path!(), "random_histories_agree_in_sha1", &[&[]]) {
        random_histories("sha1", 5);
    }
}

#[test]
fn random_histories_agree_in_sha256() {
    if rerun_apart_with(module_path!(), "random_histories_agree_in_sha256", &[&[]]) {
        random_histories("sha256", 5);
    }
}

/// Every question in every state; some minutes.
#[test]
#[ignore = "slow; the tests above ask a sample in the later states"]
fn random_histories_agree_in_every_state() {
    let name = "random_histories_agree_in_every_state";
    if rerun_apart_with(module_path!(), name, &[&[]]) {
        for format in FORMATS {
            random_histories(format, 1);
        }
    }
}
