//! Tree comparisons: the raw records of two trees and the names that
//! differ between them.

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use super::generated::{Node, Store, seeds};
use super::objects::{absent, other_format, same, usable};
use super::trees::{Random, literal};
use super::*;
use crate::git::{Changed, TreeChange};

const UNREAD_INDEX: &str = "git has not read this index";
const SPLIT_INDEX: &str = "a split index";
const UNTOLD_INDEX: &str = "the state of the index cannot be told";
const READ_BY_COMMAND: &str = "configuration the command reads";
const HIDDEN_SUBMODULE: &str = "a submodule change git may hide";
const ODD_SELECTION: &str = "a selection git may match in its own way";
const NAMED_FILE: &str = "a file has the name of a revision";
const DEEP_TREE: &str = "a tree is too deep";
const MANY_TREES: &str = "many trees";
const ODD_TREE: &str = "a tree the library does not vouch for";
const MISSING: &str = "the library does not find the object";
const NO_REF: &str = "the library does not find the ref";
const NOT_A_TREE: &str = "the revision does not name a tree";
const NOT_A_REVISION: &str = "not a full object id or ref name";
const OTHER_FORMAT: &str = "object id of the other format";

/// The selections the callers make.
const POINTERS: Changed<'static> = Changed::Ending(&[".dvc", ".wm-storage.json"]);
const RECEIPT: Changed<'static> = Changed::Named(".workspace-mgr-archive.json");
const KEEPS: [Changed<'static>; 3] = [Changed::All, POINTERS, RECEIPT];

/// Asks for one comparison, which `git` has to make because it has not
/// read the index of this checkout in this process; from then on the
/// library may answer.
pub(super) fn primed(repo: &GitRepo) {
    let empty = git_fed(repo, &["mktree"], b"");
    let (found, taken) = same(repo, "the first comparison", |repo| {
        repo.tree_changes(&empty, &empty, Changed::All)
    });
    assert_eq!(found, Ok(Vec::new()));
    assert_eq!(taken, [Route::Subprocess(UNREAD_INDEX)]);
}

pub(super) fn fresh(format: &str) -> (tempfile::TempDir, GitRepo) {
    let directory = tempfile::tempdir().unwrap();
    let repo = init(&directory.path().join("repo"), format);
    (directory, repo)
}

type Changes = std::result::Result<Vec<TreeChange>, String>;

fn changes(repo: &GitRepo, expect: Expect, old: &str, new: &str, keep: Changed<'_>) -> Changes {
    agree(repo, expect, |repo| repo.tree_changes(old, new, keep))
}

fn names(
    repo: &GitRepo,
    expect: Expect,
    old: &str,
    new: &str,
) -> std::result::Result<Vec<String>, String> {
    agree(repo, expect, |repo| repo.changed_paths(old, new))
}

fn record(old: (&str, &str), new: (&str, &str), status: char, path: &str) -> TreeChange {
    TreeChange {
        old_mode: old.0.to_owned(),
        new_mode: new.0.to_owned(),
        old_oid: old.1.to_owned(),
        new_oid: new.1.to_owned(),
        status,
        path: path.to_owned(),
    }
}

fn paths(records: &[TreeChange]) -> Vec<&str> {
    records.iter().map(|record| record.path.as_str()).collect()
}

/// A change `git` shows or hides by settings the library does not read:
/// a submodule that moved, came or went. One that became a file, or a
/// file that became one, is shown whatever the settings.
fn hides(records: &[TreeChange]) -> bool {
    records.iter().any(|record| {
        matches!(
            (record.old_mode.as_str(), record.new_mode.as_str()),
            ("160000", "160000" | "000000") | ("000000", "160000")
        )
    })
}

fn routed(records: &[TreeChange]) -> Vec<Route> {
    match hides(records) {
        true => vec![Route::Subprocess(HIDDEN_SUBMODULE)],
        false => vec![Route::Library],
    }
}

const SEEDS: [u64; 6] = [1, 89, 4181, 0xdead_beef, 0x9e37_79b9_7f4a_7c15, u64::MAX];
const PAIRS: usize = 55;

fn random_pairs(format: &'static str) {
    let (_directory, repo) = fresh(format);
    primed(&repo);
    let mut store = Store::new(&repo);
    let mut statuses = BTreeSet::new();
    let (mut hidden, mut pointers, mut receipts, mut not_text, mut records) = (0, 0, 0, 0, 0);
    let (seeds, own) = seeds(&SEEDS);
    for seed in seeds {
        // Shown when the test fails: the seed to run again.
        eprintln!("seed {seed} ({format})");
        let mut random = Random(seed);
        let mut nodes = Vec::new();
        for _ in 0..PAIRS {
            let old = Node::grown(&mut random, 0);
            let new = match random.below(6) {
                0 => Node::grown(&mut random, 0),
                _ => {
                    let mut new = old.clone();
                    for _ in 0..1 + random.below(3) {
                        new.mutate(&mut random, 0);
                    }
                    new
                }
            };
            nodes.extend([old, new]);
        }
        let trees = store.trees(&nodes.iter().collect::<Vec<_>>());
        let commits = store.commits(&trees);
        for (pair, (trees, commits)) in trees.chunks(2).zip(commits.chunks(2)).enumerate() {
            let at = format!("seed {seed} pair {pair} ({format}): {trees:?}");
            let (old, new) = (&trees[0], &trees[1]);
            let (all, taken) = same(&repo, &at, |repo| repo.tree_changes(old, new, Changed::All));
            let all = all.unwrap_or_else(|error| panic!("{at}: {error}"));
            assert_eq!(taken, routed(&all), "{at}");
            hidden += usize::from(hides(&all));
            records += all.len();
            statuses.extend(all.iter().map(|record| record.status));
            not_text += usize::from(paths(&all).iter().any(|path| path.contains('\u{fffd}')));
            let (of_commits, taken) = same(&repo, &at, |repo| {
                repo.tree_changes(&commits[0], &commits[1], Changed::All)
            });
            assert_eq!(of_commits.as_ref(), Ok(&all), "{at}");
            assert_eq!(taken, routed(&all), "{at}");

            for (keep, count) in [(POINTERS, &mut pointers), (RECEIPT, &mut receipts)] {
                let (kept, taken) = same(&repo, &at, |repo| repo.tree_changes(old, new, keep));
                let kept = kept.unwrap_or_else(|error| panic!("{at} {keep:?}: {error}"));
                assert_eq!(taken, routed(&kept), "{at} {keep:?}");
                assert!(kept.iter().all(|record| all.contains(record)), "{at}");
                *count += kept.len();
            }

            let mut sorted: Vec<String> = all.iter().map(|record| record.path.clone()).collect();
            sorted.sort();
            for (old, new) in [(old, new), (&commits[0], &commits[1])] {
                let (named, taken) = same(&repo, &at, |repo| repo.changed_paths(old, new));
                assert_eq!(named.as_ref(), Ok(&sorted), "{at}");
                assert_eq!(taken, routed(&all), "{at}");
            }
        }
    }
    println!(
        "{format}: {records} records, {pointers} of pointers, {receipts} of receipts, {hidden} \
         pairs with a moved submodule, {not_text} with a name that is no text"
    );
    if !own {
        return;
    }
    // The generator reaches what the comparison has to tell apart.
    assert_eq!(statuses, BTreeSet::from(['A', 'D', 'M', 'T']), "{format}");
    assert!(hidden >= 3, "{format}: {hidden}");
    assert!(pointers >= 100, "{format}: {pointers}");
    assert!(receipts >= 10, "{format}: {receipts}");
    assert!(not_text >= 10, "{format}: {not_text}");
    assert!(records >= 1500, "{format}: {records}");
}

#[test]
fn random_pairs_of_trees_compare_the_same_in_sha1() {
    if alone!() {
        random_pairs("sha1");
    }
}

#[test]
fn random_pairs_of_trees_compare_the_same_in_sha256() {
    if alone!() {
        random_pairs("sha256");
    }
}

#[test]
fn constructed_pairs_of_trees_compare_the_same() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        primed(&repo);
        let mut store = Store::new(&repo);
        let library = Expect::Library;
        let hidden = Expect::Git(HIDDEN_SUBMODULE);
        let blobs = store.blobs.clone();
        let links = store.links.clone();
        let zero = "0".repeat(blobs[0].len());
        let empty = store.tree(&Node::of(&[]));
        let full = store.tree(&Node::of(&[
            ("a", "100644", 0),
            ("d/x.dvc", "100644", 1),
            ("d/deep/q.wm-storage.json", "100755", 2),
            ("link", "120000", 3),
            ("s", "160000", 0),
            (".workspace-mgr-archive.json", "100644", 4),
            ("d/.workspace-mgr-archive.json", "100644", 4),
        ]));
        for keep in KEEPS {
            assert_eq!(changes(&repo, library, &empty, &empty, keep), Ok(vec![]));
            assert_eq!(changes(&repo, library, &full, &full, keep), Ok(vec![]));
        }
        assert_eq!(names(&repo, library, &empty, &empty), Ok(vec![]));
        assert_eq!(names(&repo, library, &full, &full), Ok(vec![]));
        // The submodule that comes or goes is `git`'s to show.
        let added = changes(&repo, hidden, &empty, &full, Changed::All).unwrap();
        assert_eq!(
            paths(&added),
            [
                ".workspace-mgr-archive.json",
                "a",
                "d/.workspace-mgr-archive.json",
                "d/deep/q.wm-storage.json",
                "d/x.dvc",
                "link",
                "s"
            ],
            "{format}"
        );
        assert_eq!(
            added[6],
            record(("000000", &zero), ("160000", &links[0]), 'A', "s"),
            "{format}"
        );
        let deleted = changes(&repo, hidden, &full, &empty, Changed::All).unwrap();
        assert_eq!(
            deleted[3],
            record(
                ("100755", &blobs[2]),
                ("000000", &zero),
                'D',
                "d/deep/q.wm-storage.json"
            ),
            "{format}"
        );
        let kept = changes(&repo, library, &empty, &full, POINTERS).unwrap();
        assert_eq!(paths(&kept), ["d/deep/q.wm-storage.json", "d/x.dvc"]);
        let kept = changes(&repo, library, &full, &empty, RECEIPT).unwrap();
        assert_eq!(
            paths(&kept),
            [
                ".workspace-mgr-archive.json",
                "d/.workspace-mgr-archive.json"
            ]
        );
        // No suffix at all is no pathspec at all.
        let unselected = changes(&repo, hidden, &empty, &full, Changed::Ending(&[]));
        assert_eq!(unselected.as_ref(), Ok(&added), "{format}");
        assert_eq!(names(&repo, hidden, &full, &empty).unwrap().len(), 7);

        // A directory whose own name is the pattern is selected with all
        // that is below it; one that the pattern matches is not.
        let literal_names = store_tree(
            &mut store,
            &[
                ("**/.workspace-mgr-archive.json/x", "100644", 0),
                ("**/.workspace-mgr-archive.json/y/z", "100644", 0),
                ("**/q/.workspace-mgr-archive.json", "100644", 0),
                ("**/q/r", "100644", 0),
                ("d/**/.workspace-mgr-archive.json/x", "100644", 0),
                (".workspace-mgr-archive.json/x", "100644", 0),
                ("*.dvc/x", "100644", 0),
                ("*.dvc/y/z", "100644", 0),
                ("*.wm-storage.json/q", "100644", 0),
                ("d/*.dvc/x", "100644", 0),
                ("x.dvc/x", "100644", 0),
                ("*.dvcx/x", "100644", 0),
            ],
        );
        let kept = changes(&repo, library, &empty, &literal_names, RECEIPT).unwrap();
        assert_eq!(
            paths(&kept),
            [
                "**/.workspace-mgr-archive.json/x",
                "**/.workspace-mgr-archive.json/y/z",
                "**/q/.workspace-mgr-archive.json"
            ],
            "{format}"
        );
        let kept = changes(&repo, library, &literal_names, &empty, POINTERS).unwrap();
        assert_eq!(
            paths(&kept),
            ["*.dvc/x", "*.dvc/y/z", "*.wm-storage.json/q"],
            "{format}"
        );

        // Names that are no text sort by what they are decoded to.
        let grin = "n\u{1f600}";
        let unsorted = [
            [&b"100644 "[..], grin.as_bytes(), b"\0", &raw_id(&blobs[0])].concat(),
            [&b"100644 n\xff\0"[..], &raw_id(&blobs[0])].concat(),
        ];
        let undecoded = store.objects("tree", &[unsorted.concat()]).remove(0);
        let found = changes(&repo, library, &empty, &undecoded, Changed::All).unwrap();
        assert_eq!(paths(&found), [grin, "n\u{fffd}"], "{format}");
        assert_eq!(
            names(&repo, library, &empty, &undecoded).unwrap(),
            ["n\u{fffd}", grin],
            "{format}"
        );

        // A file and a directory under names that are prefixes of each
        // other change places.
        let before = store.tree(&Node::of(&[
            ("a", "100644", 0),
            ("a-", "100644", 0),
            ("a./x", "100644", 0),
            ("a0", "100644", 0),
        ]));
        let after = store.tree(&Node::of(&[
            ("a/x", "100644", 0),
            ("a-/x", "100644", 0),
            ("a.", "100644", 0),
            ("a0", "100644", 1),
        ]));
        let swapped = changes(&repo, library, &before, &after, Changed::All).unwrap();
        let listed: Vec<(char, &str)> = swapped
            .iter()
            .map(|record| (record.status, record.path.as_str()))
            .collect();
        assert_eq!(
            listed,
            [
                ('D', "a"),
                ('D', "a-"),
                ('A', "a-/x"),
                ('A', "a."),
                ('D', "a./x"),
                ('A', "a/x"),
                ('M', "a0")
            ],
            "{format}"
        );
        let back = changes(&repo, library, &after, &before, Changed::All).unwrap();
        assert_eq!(back.len(), 7, "{format}");
        assert_eq!(names(&repo, library, &before, &after).unwrap().len(), 7);

        // Changes of the mode and of the kind of one entry.
        let mut store_kinds = Vec::new();
        for (mode, id) in [
            ("100644", 0),
            ("100755", 0),
            ("120000", 0),
            ("160000", 0),
            ("160000", 1),
        ] {
            store_kinds.push(store_tree(&mut store, &[("e", mode, id)]));
        }
        let [plain, executable, link, module, other_module] = &store_kinds[..] else {
            panic!();
        };
        let status = |old: &str, new: &str, expect: Expect| {
            let found = changes(&repo, expect, old, new, Changed::All).unwrap();
            assert_eq!(found.len(), 1, "{format}");
            assert_eq!(names(&repo, expect, old, new), Ok(vec!["e".to_owned()]));
            (
                found[0].status,
                found[0].old_mode.clone(),
                found[0].new_mode.clone(),
            )
        };
        let modes = |status: char, old: &str, new: &str| (status, old.to_owned(), new.to_owned());
        assert_eq!(
            status(plain, executable, library),
            modes('M', "100644", "100755")
        );
        assert_eq!(
            status(executable, plain, library),
            modes('M', "100755", "100644")
        );
        assert_eq!(status(plain, link, library), modes('T', "100644", "120000"));
        assert_eq!(
            status(link, executable, library),
            modes('T', "120000", "100755")
        );
        assert_eq!(
            status(plain, module, library),
            modes('T', "100644", "160000")
        );
        assert_eq!(
            status(module, link, library),
            modes('T', "160000", "120000")
        );
        assert_eq!(
            status(&empty, module, hidden),
            modes('A', "000000", "160000")
        );
        assert_eq!(
            status(module, &empty, hidden),
            modes('D', "160000", "000000")
        );
        assert_eq!(
            status(module, other_module, hidden),
            modes('M', "160000", "160000")
        );
        // A selection that leaves the submodule out leaves the doubt out.
        for (old, new) in [(module, other_module), (&empty, module), (module, &empty)] {
            assert_eq!(changes(&repo, library, old, new, POINTERS), Ok(vec![]));
        }

        // 3000 files of which every tenth changes.
        let file = |number: usize| format!("d{:02}/f{number:04}.dvc", number % 30);
        let many: Vec<String> = (0..3000).map(file).collect();
        let wide = |changed: usize| -> Vec<(&str, &'static str, usize)> {
            let mut files = Vec::new();
            for (number, path) in many.iter().enumerate() {
                let id = usize::from(number % 10 == 0) * changed;
                files.push((path.as_str(), "100644", id));
            }
            files
        };
        let wide_old = store.tree(&Node::of(&wide(0)));
        let wide_new = store.tree(&Node::of(&wide(1)));
        for keep in [Changed::All, POINTERS] {
            let found = changes(&repo, library, &wide_old, &wide_new, keep).unwrap();
            assert_eq!(found.len(), 300, "{format}");
        }
        assert_eq!(
            changes(&repo, library, &wide_old, &wide_new, RECEIPT),
            Ok(vec![])
        );
        assert_eq!(
            names(&repo, library, &wide_old, &wide_new).unwrap().len(),
            300
        );
        assert_eq!(
            names(&repo, library, &empty, &wide_new).unwrap().len(),
            3000
        );

        // A stored mode of a group-writable file is the mode of a file.
        let raw = |mode: &str, name: &str, id: &str| {
            [mode.as_bytes(), b" ", name.as_bytes(), b"\0", &raw_id(id)].concat()
        };
        let legacy = literal(&repo, "tree", &raw("100664", "e", &blobs[0]));
        assert_ne!(&legacy, plain);
        assert_eq!(
            changes(&repo, library, &legacy, plain, Changed::All),
            Ok(vec![])
        );
        assert_eq!(names(&repo, library, plain, &legacy), Ok(vec![]));
        assert_eq!(
            status(&legacy, executable, library),
            modes('M', "100644", "100755")
        );

        // Trees `git` does not write.
        let a = raw("100644", "a", &blobs[0]);
        let b = raw("100644", "b", &blobs[1]);
        let cut = [a.as_slice(), &b[..b.len() - 1]].concat();
        let sound = store_tree(&mut store, &[("a", "100644", 1), ("c", "100644", 0)]);
        let odd: [(&str, Vec<u8>, &str); 5] = [
            ("unsorted", [b.clone(), a.clone()].concat(), ODD_TREE),
            ("twice", [a.clone(), a.clone()].concat(), ODD_TREE),
            (
                "slash",
                [a.clone(), raw("100644", "b/x", &blobs[1])].concat(),
                ODD_TREE,
            ),
            (
                "no-name",
                [raw("100644", "", &blobs[1]), a.clone()].concat(),
                ODD_TREE,
            ),
            ("cut", cut, ""),
        ];
        for (name, content, doubt) in odd {
            let at = format!("{format} {name}");
            let tree = literal(&repo, "tree", &content);
            let inside = store
                .objects("tree", &[raw("40000", "sub", &tree)])
                .remove(0);
            let sound_inside = store
                .objects("tree", &[raw("40000", "sub", &sound)])
                .remove(0);
            let pairs = [
                (&tree, &sound),
                (&sound, &tree),
                (&tree, &tree),
                (&inside, &sound_inside),
                (&sound_inside, &inside),
                (&empty, &inside),
            ];
            for (old, new) in pairs {
                let mut all = Vec::new();
                for keep in KEEPS {
                    let (_, taken) = same(&repo, &at, |repo| repo.tree_changes(old, new, keep));
                    all.extend(taken);
                }
                let (_, taken) = same(&repo, &at, |repo| repo.changed_paths(old, new));
                all.extend(taken);
                assert!(!all.contains(&Route::Library), "{at}: {all:?}");
                if !doubt.is_empty() {
                    assert!(
                        all.iter().all(|route| *route == Route::Subprocess(doubt)),
                        "{at}: {all:?}"
                    );
                }
            }
        }

        // A directory that is not stored is read when the other side
        // differs there or has nothing there, and not when both name it.
        let gone = absent(&blobs[0]);
        let holed = store
            .objects("tree", &[raw("40000", "sub", &gone)])
            .remove(0);
        let whole = store
            .objects("tree", &[raw("40000", "sub", &sound)])
            .remove(0);
        let more = [raw("100644", "a", &blobs[0]), raw("40000", "sub", &gone)].concat();
        let more = store.objects("tree", &[more]).remove(0);
        let unread = Expect::Git(MISSING);
        for (old, new) in [
            (&holed, &whole),
            (&whole, &holed),
            (&empty, &holed),
            (&holed, &empty),
        ] {
            for keep in KEEPS {
                let found = changes(&repo, unread, old, new, keep);
                assert!(found.is_err(), "{format}: {found:?}");
            }
            let found = names(&repo, unread, old, new);
            assert!(found.unwrap_err().contains(&gone), "{format}");
        }
        let found = changes(&repo, library, &holed, &more, Changed::All).unwrap();
        assert_eq!(paths(&found), ["a"], "{format}");
        assert_eq!(
            names(&repo, library, &more, &holed),
            Ok(vec!["a".to_owned()])
        );

        // A blob is never read.
        let lost = store
            .objects("tree", &[raw("100644", "e", &gone)])
            .remove(0);
        let found = changes(&repo, library, plain, &lost, POINTERS);
        assert_eq!(found, Ok(vec![]), "{format}");
        let found = changes(&repo, library, plain, &lost, Changed::All).unwrap();
        assert_eq!(
            found,
            [record(("100644", &blobs[0]), ("100644", &gone), 'M', "e")],
            "{format}"
        );
        assert_eq!(
            names(&repo, library, &empty, &lost),
            Ok(vec!["e".to_owned()])
        );

        // Revisions: commits, tags of commits and of trees, full ref names.
        let commits = store.commits(&[full.clone(), before.clone()]);
        git(&repo, ["update-ref", "refs/heads/main", &commits[0]]);
        git(&repo, ["update-ref", "refs/heads/other", &commits[1]]);
        for (name, object) in [
            ("commit-tag", &commits[1]),
            ("tree-tag", &after),
            ("blob-tag", &blobs[0]),
        ] {
            git(&repo, ["tag", "-a", "--no-sign", "-m", name, name, object]);
        }
        let commit_tag = git(&repo, ["rev-parse", "refs/tags/commit-tag"]);
        let expected = changes(&repo, library, &before, &after, Changed::All).unwrap();
        for (old, new) in [
            ("refs/heads/other", "refs/tags/tree-tag"),
            ("refs/tags/commit-tag", after.as_str()),
            (commit_tag.as_str(), "refs/tags/tree-tag"),
            (commits[1].as_str(), after.as_str()),
        ] {
            let found = changes(&repo, library, old, new, Changed::All);
            assert_eq!(found.as_ref(), Ok(&expected), "{format} {old} {new}");
            assert_eq!(
                names(&repo, library, old, new).unwrap().len(),
                7,
                "{format}"
            );
        }
        let found = changes(&repo, library, "HEAD", "refs/heads/main", RECEIPT);
        assert_eq!(found, Ok(vec![]), "{format}");
        let found = changes(&repo, library, "HEAD", &empty, RECEIPT).unwrap();
        assert_eq!(found.len(), 2, "{format}");

        let refused: [(&str, &str); 7] = [
            (&blobs[0], NOT_A_TREE),
            ("refs/tags/blob-tag", NOT_A_TREE),
            ("main", NOT_A_REVISION),
            ("HEAD^{tree}", NOT_A_REVISION),
            (&other_format(&blobs[0]), OTHER_FORMAT),
            (&gone, MISSING),
            ("refs/heads/none", NO_REF),
        ];
        for (revision, doubt) in refused {
            let at = format!("{format} {revision}");
            let expect = Expect::Git(doubt);
            for (old, new) in [(revision, full.as_str()), (full.as_str(), revision)] {
                let works = ["main", "HEAD^{tree}"].contains(&revision);
                for keep in KEEPS {
                    let found = changes(&repo, expect, old, new, keep);
                    assert_eq!(found.is_ok(), works, "{at}: {found:?}");
                }
                let found = names(&repo, expect, old, new);
                // Two blobs or a blob and a tree: `git diff` has a way of
                // its own with them, and then answers itself.
                if doubt != NOT_A_TREE {
                    assert_eq!(found.is_ok(), works, "{at}: {found:?}");
                }
            }
        }

        // A selection that is more than a plain word is `git`'s to match.
        for keep in [
            Changed::Ending(&["*.dvc"]),
            Changed::Ending(&[".dvc", ""]),
            Changed::Ending(&["a/b"]),
            Changed::Ending(&[".d[v]c"]),
            Changed::Named("a/b"),
            Changed::Named("*"),
            Changed::Named(":x"),
            Changed::Named("."),
            Changed::Named(".."),
        ] {
            let odd = Expect::Git(ODD_SELECTION);
            let found = changes(&repo, odd, &empty, &full, keep);
            assert!(found.is_ok(), "{format} {keep:?}: {found:?}");
        }
    }
}

pub(super) fn store_tree(store: &mut Store, files: &[(&str, &'static str, usize)]) -> String {
    store.tree(&Node::of(files))
}

/// Trees nested deeper than the library walks, and as deep as it walks.
#[test]
fn a_comparison_deeper_than_the_library_walks_is_left_to_git() {
    if !alone!() {
        return;
    }
    let (_directory, repo) = fresh("sha1");
    primed(&repo);
    let mut store = Store::new(&repo);
    let mut chains = Vec::new();
    for leaf in 0..2 {
        let mut tree = store.tree(&Node::of(&[("leaf.dvc", "100644", leaf)]));
        let mut chain = vec![tree.clone()];
        for _ in 0..300 {
            let body = [&b"40000 d\0"[..], &raw_id(&tree)].concat();
            tree = store.objects("tree", &[body]).remove(0);
            chain.push(tree.clone());
        }
        chains.push(chain);
    }
    let pair = |depth: usize| (chains[0][depth].as_str(), chains[1][depth].as_str());
    let (old, new) = pair(256);
    // So many loose trees are `git`'s to read, however they are nested.
    let many = Expect::Git(MANY_TREES);
    assert_eq!(names(&repo, many, old, new).unwrap().len(), 1);
    crate::git::COMPARED_TREES.set(Some(usize::MAX));
    for keep in [Changed::All, POINTERS] {
        let found = changes(&repo, Expect::Library, old, new, keep).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, format!("{}leaf.dvc", "d/".repeat(256)));
    }
    assert_eq!(names(&repo, Expect::Library, old, new).unwrap().len(), 1);
    let empty = store.tree(&Node::of(&[]));
    let deep = Expect::Git(DEEP_TREE);
    for (old, new) in [
        pair(257),
        pair(300),
        (&*empty, pair(300).1),
        (pair(257).0, &*empty),
    ] {
        for keep in KEEPS {
            let found = changes(&repo, deep, old, new, keep).unwrap();
            assert_eq!(found.len(), usize::from(keep != RECEIPT));
        }
        assert_eq!(names(&repo, deep, old, new).unwrap().len(), 1);
    }
}

#[test]
fn tree_comparisons_agree_in_every_shape() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let ids = |name: &str| lab.id(name).to_owned();
        let pairs = [
            (ids("legacy-tree"), "HEAD".to_owned()),
            ("refs/heads/main".to_owned(), ids("tree")),
            (ids("first"), ids("merge")),
            (ids("second"), "refs/tags/tree-tag".to_owned()),
            ("refs/heads/side".to_owned(), "refs/tags/v2".to_owned()),
            (ids("empty-tree"), ids("third")),
        ];
        let mut answered = Vec::new();
        for shape in lab.shapes() {
            let at = format!("{format} {}", shape.name);
            let library = shape.expect == Expect::Library;
            if library {
                primed(&shape.repo);
            }
            let mut answers = Vec::new();
            for (pair, (old, new)) in pairs.iter().enumerate() {
                let mut all = Vec::new();
                let mut found = Vec::new();
                // The fixture's submodule comes or goes in four of the
                // pairs: those are `git`'s where it is among the paths.
                let mut hidden = Vec::new();
                for keep in KEEPS {
                    let (records, taken) =
                        same(&shape.repo, &at, |repo| repo.tree_changes(old, new, keep));
                    all.extend(taken);
                    hidden.push(records.as_ref().is_ok_and(|records| hides(records)));
                    found.push(records.map(|records| paths(&records).join("\n")));
                }
                let (named, taken) = same(&shape.repo, &at, |repo| repo.changed_paths(old, new));
                all.extend(taken);
                hidden.push(hidden[0]);
                found.push(named.map(|named| named.join("\n")));
                assert_eq!(all.len(), 4, "{at}");
                assert_eq!(hidden[1..3], [false, false], "{at}");
                match shape.expect {
                    Expect::Library => {
                        // A shallow copy has neither every object nor
                        // every ref.
                        let unstored = |route: &Route| {
                            pair >= 2
                                && shape.name == "shallow"
                                && matches!(route, Route::Subprocess(MISSING | NO_REF))
                        };
                        for (route, hidden) in all.iter().zip(&hidden) {
                            let expected = match hidden {
                                true => Route::Subprocess(HIDDEN_SUBMODULE),
                                false => Route::Library,
                            };
                            assert!(
                                *route == expected || unstored(route),
                                "{at} pair {pair}: {all:?}"
                            );
                        }
                    }
                    Expect::Git(doubt) => assert!(
                        all.iter().all(|route| *route == Route::Subprocess(doubt)),
                        "{at} pair {pair}: {all:?}"
                    ),
                    Expect::Unrouted => panic!("{at}"),
                }
                if pair < 4
                    && usable(&shape.repo)
                    && !["subdirectory", "replace", "shallow", "reftable"].contains(&shape.name)
                {
                    answers.push(found);
                }
            }
            if !answers.is_empty() {
                answered.push((shape.name, answers));
            }
        }
        // What does not depend on the refs of a shape is the same in each.
        let (_, first) = &answered[0];
        assert!(
            first.iter().flatten().all(|found| found.is_ok()),
            "{format}: {first:?}"
        );
        assert!(
            first[2][0]
                .as_ref()
                .unwrap()
                .contains("d/bad-\u{fffd}-name")
        );
        assert!(answered.len() >= 9, "{format}: {}", answered.len());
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

const SLOTS: [&str; 23] = [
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

/// The keys that change or break `git diff` while `git` still starts, each
/// with a value it takes; the flag is set for those that do the same to
/// `git diff-tree`. Measured over every documented key.
const KEYS: [(&str, &str, bool); 26] = [
    ("color.diff", "always", false),
    ("color.ui", "always", false),
    ("core.maxTreeDepth", "4096", true),
    ("diff.algorithm", "histogram", false),
    ("diff.autoRefreshIndex", "true", false),
    ("diff.colorMoved", "zebra", false),
    ("diff.colorMovedWS", "ignore-space-change", false),
    ("diff.context", "5", false),
    ("diff.ignoreSubmodules", "all", false),
    ("diff.indentHeuristic", "true", true),
    ("diff.interHunkContext", "5", false),
    ("diff.mnemonicPrefix", "true", false),
    ("diff.noPrefix", "true", false),
    ("diff.orderFile", "", false),
    ("diff.relative", "true", false),
    ("diff.renameLimit", "5", true),
    ("diff.renames", "copies", false),
    ("diff.statGraphWidth", "5", false),
    ("diff.statNameWidth", "5", false),
    ("diff.suppressBlankEmpty", "true", true),
    ("diff.trustExitCode", "true", false),
    ("diff.wsErrorHighlight", "all", true),
    ("diff.x.binary", "true", true),
    ("diff.x.cachetextconv", "true", true),
    ("diff.x.trustExitCode", "true", true),
    ("remote.x.promisor", "true", true),
];

/// Whether the `git` of this machine reads `key`. The tables were measured
/// with Git 2.54; a `git` from before a key ignores any value of it.
pub(super) fn known_to_git(key: &str) -> bool {
    match key {
        "core.maxTreeDepth" | "diff.statNameWidth" => git_at_least(2, 43),
        "diff.trustExitCode" | "diff.x.trustExitCode" => git_at_least(2, 46),
        _ => true,
    }
}

fn configured(format: &'static str) {
    let (directory, repo) = fresh(format);
    primed(&repo);
    let mut store = Store::new(&repo);
    let old = store_tree(
        &mut store,
        &[
            ("a.dvc", "100644", 0),
            ("b", "100644", 1),
            ("s", "160000", 0),
        ],
    );
    let new = store_tree(
        &mut store,
        &[
            ("a.dvc", "100644", 2),
            ("c", "100755", 1),
            ("s", "160000", 0),
        ],
    );
    let moved = store_tree(
        &mut store,
        &[
            ("a.dvc", "100644", 2),
            ("c", "100755", 1),
            ("s", "160000", 1),
        ],
    );
    let library = Expect::Library;
    let records = changes(&repo, library, &old, &new, Changed::All).unwrap();
    let kept = changes(&repo, library, &old, &new, POINTERS).unwrap();
    let named = names(&repo, library, &old, &new).unwrap();
    assert_eq!((records.len(), kept.len(), named.len()), (3, 1, 3));

    let config = repo.root.join(".git/config");
    let base = fs::read_to_string(&config).unwrap();
    let set = |settings: &str| fs::write(&config, format!("{base}{settings}")).unwrap();
    let order = directory.path().join("order");
    fs::write(&order, "c\nb\n").unwrap();

    let slots = SLOTS.map(|slot| format!("color.diff.{slot}"));
    let mut rows: Vec<(&str, &str, bool)> = KEYS.to_vec();
    rows.extend(slots.iter().map(|slot| (slot.as_str(), "red", true)));
    assert_eq!(rows.len(), 49);
    assert_eq!(rows.iter().filter(|row| row.2).count(), 32);
    for (key, good, in_diff_tree) in rows {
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
        let by_section = key.starts_with("diff.") || key.starts_with("color.");
        let known = known_to_git(key);
        for (value, taken_by_git) in [(good, true), (bad, false)] {
            let at = format!("{format} {key}={value}");
            set(&setting(key, value));
            let routed = |taken: Vec<Route>| {
                // The two exceptions among the keys are told below.
                let excepted = ["color.diff", "color.ui"].contains(&key) && taken_by_git;
                match (by_section, excepted) {
                    (_, true) => assert_eq!(taken, [Route::Library], "{at}"),
                    (true, false) => {
                        assert_eq!(taken, [Route::Subprocess(READ_BY_COMMAND)], "{at}");
                    }
                    (false, false) => assert!(!taken.contains(&Route::Library), "{at}: {taken:?}"),
                }
            };
            for (keep, expected) in [(Changed::All, &records), (POINTERS, &kept)] {
                let (found, taken) = same(&repo, &at, |repo| repo.tree_changes(&old, &new, keep));
                routed(taken);
                if taken_by_git || !in_diff_tree || !known {
                    assert_eq!(found.as_ref(), Ok(expected), "{at}");
                } else {
                    assert!(found.is_err(), "{at}: {found:?}");
                }
            }
            let (found, taken) = same(&repo, &at, |repo| repo.changed_paths(&old, &new));
            routed(taken);
            if taken_by_git || !known {
                assert_eq!(found.as_ref(), Ok(&named), "{at}");
            } else {
                assert!(found.is_err(), "{at}: {found:?}");
            }
        }
    }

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
        let at = format!("{format} {key}={value}");
        set(&setting(key, value));
        for (keep, expected) in [(Changed::All, &records), (POINTERS, &kept)] {
            let found = changes(&repo, library, &old, &new, keep);
            assert_eq!(found.as_ref(), Ok(expected), "{at}");
        }
        assert_eq!(
            names(&repo, library, &old, &new).as_ref(),
            Ok(&named),
            "{at}"
        );
    }
    // The same keys with a value that is no switch, or with none.
    let read = Expect::Git(READ_BY_COMMAND);
    for settings in [
        "[color]\n\tui\n",
        "[color]\n\tdiff\n",
        "[color]\n\tui = 2\n",
        "[color]\n\tdiff =\n",
        "[diff]\n\ttool\n",
        "[diff]\n\tguitool\n",
        "[color \"diff\"]\n\tnew\n",
        "[diff \"x\"]\n\tcommand = false\n",
        "[diff]\n\texternal = false\n",
        "[diff]\n\tunknownToAnyone = 1\n",
    ] {
        set(settings);
        let (found, taken) = same(&repo, settings, |repo| {
            repo.tree_changes(&old, &new, Changed::All)
        });
        assert_eq!(taken, [Route::Subprocess(READ_BY_COMMAND)], "{settings}");
        if let Ok(found) = found {
            assert_eq!(found, records, "{format} {settings}");
        }
        let (found, taken) = same(&repo, settings, |repo| repo.changed_paths(&old, &new));
        assert_eq!(taken, [Route::Subprocess(READ_BY_COMMAND)], "{settings}");
        if let Ok(found) = found {
            assert_eq!(found, named, "{format} {settings}");
        }
    }
    // Sections other commands read are not read here.
    set("[log]\n\tshowRoot = false\n[format]\n\tpretty = fuller\n[grep]\n\tcolumn = true\n");
    assert_eq!(
        changes(&repo, library, &old, &new, Changed::All).as_ref(),
        Ok(&records)
    );
    assert_eq!(names(&repo, library, &old, &new).as_ref(), Ok(&named));

    // A hooks path without a value, on which `git` dies in every command
    // that reads the whole configuration, unless a later value stands in
    // for it. In the repository's file the library finds it when it
    // opens the repository.
    let late = Expect::Git("a hooks path git may refuse");
    set("[core]\n\thooksPath\n");
    changes(&repo, late, &old, &new, Changed::All).unwrap_err();
    names(&repo, late, &old, &new).unwrap_err();
    set("[core]\n\tHOOKSPATH\n\thookspath = hooks\n");
    let _ = changes(&repo, late, &old, &new, Changed::All);
    let _ = names(&repo, late, &old, &new);
    set("[core]\n\thooksPath = hooks\n");
    assert_eq!(names(&repo, library, &old, &new).as_ref(), Ok(&named));

    // A changed submodule, which settings hide.
    set("");
    let hidden = Expect::Git(HIDDEN_SUBMODULE);
    let shown = changes(&repo, hidden, &new, &moved, Changed::All).unwrap();
    assert_eq!(paths(&shown), ["s"], "{format}");
    assert_eq!(names(&repo, hidden, &new, &moved), Ok(vec!["s".to_owned()]));
    set("[diff]\n\tignoreSubmodules = all\n");
    assert_eq!(
        changes(&repo, read, &new, &moved, Changed::All).as_ref(),
        Ok(&shown)
    );
    assert_eq!(names(&repo, read, &new, &moved), Ok(vec![]), "{format}");
    set("[submodule \"s\"]\n\tignore = all\n");
    assert_eq!(
        changes(&repo, hidden, &new, &moved, Changed::All).as_ref(),
        Ok(&shown)
    );
    names(&repo, hidden, &new, &moved).unwrap();
    set("");
    let modules = repo.root.join(".gitmodules");
    fs::write(
        &modules,
        "[submodule \"s\"]\n\tpath = s\n\turl = /nowhere\n\tignore = all\n",
    )
    .unwrap();
    assert_eq!(
        changes(&repo, hidden, &new, &moved, Changed::All),
        Ok(vec![]),
        "{format}"
    );
    assert_eq!(names(&repo, hidden, &new, &moved), Ok(vec![]), "{format}");
    assert_eq!(
        changes(&repo, hidden, &old, &moved, Changed::All)
            .unwrap()
            .len(),
        3
    );
    // Without the submodule among the kept paths nothing is hidden.
    assert_eq!(
        changes(&repo, library, &old, &moved, POINTERS).as_ref(),
        Ok(&kept)
    );
    // One that comes or goes is hidden the same way; one that becomes a
    // file is shown.
    let without = store_tree(&mut store, &[("a.dvc", "100644", 2), ("c", "100755", 1)]);
    let file = store_tree(
        &mut store,
        &[
            ("a.dvc", "100644", 2),
            ("c", "100755", 1),
            ("s", "100644", 0),
        ],
    );
    for (old, new) in [(&without, &new), (&new, &without)] {
        assert_eq!(
            changes(&repo, hidden, old, new, Changed::All),
            Ok(vec![]),
            "{format}"
        );
        assert_eq!(names(&repo, hidden, old, new), Ok(vec![]), "{format}");
    }
    for (old, new) in [(&file, &new), (&new, &file)] {
        let shown = changes(&repo, library, old, new, Changed::All).unwrap();
        assert_eq!(paths(&shown), ["s"], "{format}");
        assert_eq!(shown[0].status, 'T', "{format}");
        assert_eq!(names(&repo, library, old, new), Ok(vec!["s".to_owned()]));
    }
    fs::remove_file(&modules).unwrap();
    for (old, new) in [(&without, &new), (&new, &without)] {
        let shown = changes(&repo, hidden, old, new, Changed::All).unwrap();
        assert_eq!(paths(&shown), ["s"], "{format}");
        assert_eq!(names(&repo, hidden, old, new), Ok(vec!["s".to_owned()]));
    }

    // The same settings in the file of the user, which the library never
    // opens.
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    assert!(home.join(TEST_HOME).is_file());
    for settings in [
        "[diff]\n\trenameLimit = 5\n",
        "[core]\n\tmaxTreeDepth = 4096\n",
        "[remote \"x\"]\n\tpromisor = true\n",
        "[remote \"x\"]\n\tpartialCloneFilter = blob:none\n",
        "[color \"diff\"]\n\tnew = red\n",
    ] {
        fs::write(home.join(".gitconfig"), settings).unwrap();
        assert_eq!(
            changes(&repo, read, &old, &new, Changed::All).as_ref(),
            Ok(&records),
            "{settings}"
        );
        assert_eq!(
            names(&repo, read, &old, &new).as_ref(),
            Ok(&named),
            "{settings}"
        );
    }
    fs::write(home.join(".gitconfig"), "[core]\n\thooksPath\n").unwrap();
    let refused = changes(&repo, read, &old, &new, Changed::All).unwrap_err();
    assert!(refused.contains("core.hookspath"), "{refused}");
    let refused = names(&repo, read, &old, &new).unwrap_err();
    assert!(refused.contains("core.hookspath"), "{refused}");
    // A later value stands in for the missing one; who answers is the
    // same.
    let twice = "[core]\n\tHOOKSPATH\n\thookspath = hooks\n";
    fs::write(home.join(".gitconfig"), twice).unwrap();
    let _ = changes(&repo, read, &old, &new, Changed::All);
    let _ = names(&repo, read, &old, &new);
    fs::write(
        home.join(".gitconfig"),
        "[color]\n\tui = always\n[diff]\n\ttool = x\n[core]\n\thooksPath = hooks\n",
    )
    .unwrap();
    assert_eq!(
        changes(&repo, library, &old, &new, Changed::All).as_ref(),
        Ok(&records)
    );
    assert_eq!(names(&repo, library, &old, &new).as_ref(), Ok(&named));
    fs::remove_file(home.join(".gitconfig")).unwrap();
}

#[test]
fn settings_a_comparison_reads_send_it_to_git_in_sha1() {
    if alone!() {
        configured("sha1");
    }
}

#[test]
fn settings_a_comparison_reads_send_it_to_git_in_sha256() {
    if alone!() {
        configured("sha256");
    }
}

/// Past a number of trees the library reads no further tree that is a
/// loose file: `git` reads those quicker. Out of a pack it reads on.
#[test]
fn a_comparison_of_many_loose_trees_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        primed(&repo);
        let mut store = Store::new(&repo);
        let files = |content: usize| -> Vec<(String, &'static str, usize)> {
            let file = |d: usize| (format!("d{d}/f{d}.dvc"), "100644", content);
            (0..6).map(file).collect()
        };
        let tree = |store: &mut Store, content: usize| {
            let files = files(content);
            let files: Vec<_> = files.iter().map(|(p, m, c)| (p.as_str(), *m, *c)).collect();
            store_tree(store, &files)
        };
        let (old, new) = (tree(&mut store, 0), tree(&mut store, 1));
        // Two roots and six directories on each side.
        let ask = |most: usize, expect: Expect| {
            crate::git::COMPARED_TREES.set(Some(most));
            let all = changes(&repo, expect, &old, &new, Changed::All).unwrap();
            let kept = changes(&repo, expect, &old, &new, POINTERS).unwrap();
            let named = names(&repo, expect, &old, &new).unwrap();
            crate::git::COMPARED_TREES.set(None);
            assert_eq!(all, kept, "{format}");
            assert_eq!(paths(&all), named, "{format}");
            assert_eq!(named.len(), 6, "{format}");
            named
        };
        let many = Expect::Git(MANY_TREES);
        let found = ask(14, Expect::Library);
        assert_eq!(ask(13, many), found, "{format}");
        assert_eq!(ask(0, many), found, "{format}");
        // The bound of a real comparison is far above this one.
        assert_eq!(names(&repo, Expect::Library, &old, &new), Ok(found.clone()));
        // One side packed: its trees are read on, the other side's are not.
        let commits = store.commits(&[old.clone(), new.clone()]);
        git(&repo, ["update-ref", "refs/heads/old", &commits[0]]);
        git(&repo, ["repack", "-a", "-d", "-q"]);
        git(&repo, ["prune-packed", "-q"]);
        assert_eq!(ask(0, many), found, "{format}");
        assert_eq!(ask(7, many), found, "{format}");
        git(&repo, ["update-ref", "refs/heads/new", &commits[1]]);
        git(&repo, ["repack", "-a", "-d", "-q"]);
        git(&repo, ["prune-packed", "-q"]);
        assert_eq!(ask(0, Expect::Library), found, "{format}");
    }
}

/// `git diff-tree` reads the settings of the index with the index, also
/// when they appear after it has read that index once.
#[test]
fn a_setting_of_the_index_sends_a_comparison_to_git() {
    if !alone!() {
        return;
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    assert!(home.join(TEST_HOME).is_file());
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        fs::write(repo.root.join("file"), "content\n").unwrap();
        git(&repo, ["add", "file"]);
        let mut store = Store::new(&repo);
        let old = store_tree(&mut store, &[("a.dvc", "100644", 0)]);
        let new = store_tree(&mut store, &[("a.dvc", "100644", 1), ("b", "100644", 0)]);
        let ask = |expect: Expect| changes(&repo, expect, &old, &new, Changed::All);
        let records = ask(Expect::Git(UNREAD_INDEX)).unwrap();
        assert_eq!(ask(Expect::Library).as_ref(), Ok(&records), "{format}");
        let named = names(&repo, Expect::Library, &old, &new).unwrap();

        let config = repo.root.join(".git/config");
        let user = home.join(".gitconfig");
        let sound = fs::read_to_string(&config).unwrap();
        let read = Expect::Git(READ_BY_COMMAND);
        for file in [&config, &user] {
            let set = |settings: &str| {
                let before = if *file == config { sound.as_str() } else { "" };
                fs::write(file, format!("{before}{settings}")).unwrap();
            };
            let at = format!("{format} {}", file.display());
            for value in ["garbage", "always"] {
                set(&format!("[index]\n\tthreads = {value}\n"));
                let refused = ask(read).unwrap_err();
                assert!(refused.contains("index.threads"), "{at}: {refused}");
                // `git diff` reads no index for two trees.
                assert_eq!(
                    names(&repo, Expect::Library, &old, &new).as_ref(),
                    Ok(&named),
                    "{at}"
                );
            }
            for settings in ["[index]\n\tthreads = 4\n", "[index]\n\tunknownToAnyone\n"] {
                set(settings);
                assert_eq!(ask(read).as_ref(), Ok(&records), "{at} {settings}");
            }
            set("");
            assert_eq!(ask(Expect::Library).as_ref(), Ok(&records), "{at}");
        }
        fs::remove_file(&user).unwrap();
    }
}

/// `git diff-tree` reads the index and fails on one it cannot read; the
/// library answers only for a state of the index `git` has read.
#[test]
fn the_index_is_read_by_git_before_the_library_compares() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (directory, repo) = fresh(format);
        let index = repo.root.join(".git/index");
        assert!(!index.exists(), "{format}");
        let mut store = Store::new(&repo);
        let old = store_tree(&mut store, &[("a.dvc", "100644", 0)]);
        let new = store_tree(&mut store, &[("a.dvc", "100644", 1), ("b", "100644", 0)]);
        let linked_tree = store_tree(
            &mut store,
            &[
                ("a.dvc", "100644", 1),
                ("b", "100644", 0),
                ("s", "160000", 0),
            ],
        );
        let library = Expect::Library;
        let unread = Expect::Git(UNREAD_INDEX);
        let ask = |repo: &GitRepo, expect: Expect| {
            let found = changes(repo, expect, &old, &new, Changed::All);
            if let Ok(found) = &found {
                assert_eq!(found.len(), 2, "{format}");
            }
            found
        };
        // No index at all is a state.
        ask(&repo, unread).unwrap();
        ask(&repo, library).unwrap();
        assert_eq!(
            changes(&repo, library, &old, &new, POINTERS).unwrap().len(),
            1
        );
        assert!(!index.exists(), "{format}");

        // Each time `git` writes the index, `git` reads it first.
        fs::write(repo.root.join("file"), "content\n").unwrap();
        git(&repo, ["add", "file"]);
        assert!(index.is_file(), "{format}");
        ask(&repo, unread).unwrap();
        ask(&repo, library).unwrap();
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        let file = fs::File::options().write(true).open(repo.root.join("file"));
        file.unwrap().set_modified(earlier).unwrap();
        git(&repo, ["update-index", "--refresh"]);
        ask(&repo, unread).unwrap();
        ask(&repo, library).unwrap();
        git(&repo, ["read-tree", &new]);
        ask(&repo, unread).unwrap();
        ask(&repo, library).unwrap();
        let state = fs::read(&index).unwrap();
        fs::remove_file(&index).unwrap();
        ask(&repo, library).unwrap();

        // A damaged index is `git`'s to refuse, every time.
        fs::write(&index, "garbage").unwrap();
        for _ in 0..2 {
            let refused = ask(&repo, unread).unwrap_err();
            assert!(
                refused.contains("index file smaller than expected"),
                "{refused}"
            );
        }
        for keep in [POINTERS, RECEIPT] {
            changes(&repo, unread, &old, &new, keep).unwrap_err();
        }
        // The other comparison does not read it, unless a submodule
        // comes or goes.
        assert_eq!(
            names(&repo, library, &old, &new).unwrap().len(),
            2,
            "{format}"
        );
        let hidden = Expect::Git(HIDDEN_SUBMODULE);
        for (old, new) in [(&new, &linked_tree), (&linked_tree, &new)] {
            let refused = names(&repo, hidden, old, new).unwrap_err();
            assert!(refused.contains("index file smaller"), "{refused}");
        }
        // The content `git` has read before is a new file all the same.
        fs::write(&index, &state).unwrap();
        ask(&repo, unread).unwrap();
        ask(&repo, library).unwrap();
        let mut spoilt = state.clone();
        spoilt[0] ^= 0x20;
        fs::write(&index, spoilt).unwrap();
        ask(&repo, unread).unwrap_err();
        ask(&repo, unread).unwrap_err();
        fs::write(&index, &state).unwrap();
        ask(&repo, unread).unwrap();

        // A split index has a second file, which is not watched.
        git(&repo, ["update-index", "--split-index"]);
        let shared = fs::read_dir(repo.root.join(".git"))
            .unwrap()
            .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
            .find(|name| name.starts_with("sharedindex."));
        let shared = repo.root.join(".git").join(shared.unwrap());
        let split = Expect::Git(SPLIT_INDEX);
        for _ in 0..3 {
            ask(&repo, split).unwrap();
        }
        let content = fs::read(&shared).unwrap();
        fs::write(&shared, "garbage").unwrap();
        ask(&repo, split).unwrap_err();
        assert_eq!(
            names(&repo, library, &old, &new).unwrap().len(),
            2,
            "{format}"
        );
        fs::write(&shared, content).unwrap();
        git(&repo, ["update-index", "--no-split-index"]);
        if shared.exists() {
            fs::remove_file(&shared).unwrap();
        }
        ask(&repo, unread).unwrap();
        ask(&repo, library).unwrap();

        // An index whose state cannot be told.
        #[cfg(unix)]
        {
            fs::remove_file(&index).unwrap();
            std::os::unix::fs::symlink("index", &index).unwrap();
            let untold = Expect::Git(UNTOLD_INDEX);
            for _ in 0..2 {
                let refused = ask(&repo, untold).unwrap_err();
                assert!(refused.contains("index file open failed"), "{refused}");
            }
            fs::remove_file(&index).unwrap();
            ask(&repo, library).unwrap();
        }

        // A linked work tree has an index of its own.
        let commit = store.commits(std::slice::from_ref(&new)).remove(0);
        git(&repo, ["update-ref", "refs/heads/main", &commit]);
        let linked = directory.path().join("linked");
        let add = ["worktree", "add", "-q", "--detach", text(&linked), "main"];
        repo.run(add).unwrap();
        let linked = GitRepo::at(linked);
        let own = repo.root.join(".git/worktrees/linked/index");
        assert!(own.is_file(), "{format}");
        ask(&linked, unread).unwrap();
        ask(&linked, library).unwrap();
        ask(&repo, library).unwrap();
        git(&linked, ["read-tree", &old]);
        ask(&repo, library).unwrap();
        ask(&linked, unread).unwrap();
        ask(&linked, library).unwrap();
        fs::write(&own, "garbage").unwrap();
        ask(&linked, unread).unwrap_err();
        ask(&repo, library).unwrap();
    }
}

/// Objects and refs written by `git` after the first comparison are the
/// ones the next comparison reads.
#[test]
fn comparisons_see_what_git_wrote_since() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("fresh-diffs");
        primed(&repo);
        let library = Expect::Library;
        let merge = lab.id("merge");
        let before = changes(
            &repo,
            library,
            lab.id("second"),
            "refs/heads/main",
            Changed::All,
        );
        let before = before.unwrap();
        assert_eq!(names(&repo, library, "refs/heads/main", merge), Ok(vec![]));

        let mut store = Store::new(&repo);
        let added = store_tree(&mut store, &[("fresh.dvc", "100644", 0)]);
        let listing = repo
            .run_bytes(["ls-tree", "-z", lab.id("tree")], None)
            .unwrap();
        let mut listing = listing.stdout;
        listing.extend_from_slice(format!("040000 tree {added}\tnew\0").as_bytes());
        let tree = git_fed(&repo, &["mktree", "-z", "--missing"], &listing);
        let made = ["commit-tree", &tree, "-p", merge, "-m", "fresh"];
        let commit = git_fed(&repo, &made, b"");
        let expected = [record(
            ("000000", &"0".repeat(merge.len())),
            ("100644", &store.blobs[0]),
            'A',
            "new/fresh.dvc",
        )];
        let ask = |step: &str| {
            let at = format!("{format} {step}");
            for keep in [Changed::All, POINTERS] {
                let found = changes(&repo, library, merge, &commit, keep);
                assert_eq!(found.as_deref(), Ok(&expected[..]), "{at}");
            }
            let found = names(&repo, library, &commit, "refs/heads/main").unwrap();
            let after = changes(
                &repo,
                library,
                lab.id("second"),
                "refs/heads/main",
                Changed::All,
            );
            (found, after.unwrap())
        };
        let (found, after) = ask("new commit");
        assert_eq!(found, ["new/fresh.dvc"], "{format}");
        assert_eq!(after, before, "{format}");
        git(&repo, ["update-ref", "refs/heads/main", &commit]);
        let (found, after) = ask("moved ref");
        assert_eq!(found, Vec::<String>::new(), "{format}");
        assert_eq!(after.len(), before.len() + 1, "{format}");
        git(&repo, ["repack", "-a", "-d", "-q"]);
        assert_eq!(ask("repacked").1, after, "{format}");
        git(&repo, ["pack-refs", "--all", "--prune"]);
        git(&repo, ["gc", "-q", "--prune=now"]);
        assert!(!repo.root.join(".git/refs/heads/main").exists());
        assert_eq!(ask("collected").1, after, "{format}");
    }
}

/// One handle shared by threads that compare while `git` adds commits and
/// rewrites the packs: every answer is the one `git` gives for the same
/// ids.
#[test]
fn threads_compare_through_one_handle_while_git_rewrites_the_store() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = &lab.copy("threads-diffs");
        primed(repo);
        let mut store = Store::new(repo);
        let mut random = Random(format.len() as u64);
        let old = Node::grown(&mut random, 0);
        let mut new = old.clone();
        for _ in 0..4 {
            new.mutate(&mut random, 0);
        }
        let trees = store.trees(&[&old, &new]);
        // Kept from the collections the writer starts.
        for (tree, commit) in trees.iter().zip(store.commits(&trees)) {
            git(
                repo,
                ["update-ref", &format!("refs/heads/keep-{tree}"), &commit],
            );
        }
        // Between these the submodule of the fixture stays as it is.
        let (second, merge) = (lab.id("second"), lab.id("merge"));
        let by_git = |old: &str, new: &str, keep: Changed<'_>| {
            with_backend(Choice::Subprocess, || repo.tree_changes(old, new, keep)).unwrap()
        };
        let names_by_git = |old: &str, new: &str| {
            with_backend(Choice::Subprocess, || repo.changed_paths(old, new)).unwrap()
        };
        let whole = by_git(second, merge, Changed::All);
        let kept = by_git(&trees[0], &trees[1], POINTERS);
        let named = names_by_git(&trees[0], &trees[1]);
        assert!(!whole.is_empty() && !named.is_empty(), "{format}");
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
                    let (whole, kept, named, trees) = (&whole, &kept, &named, &trees);
                    let (latest, done) = (&latest, &done);
                    scope.spawn(move || {
                        let ask = |call: usize| match (call + reader) % 4 {
                            0 => {
                                let found = repo.tree_changes(second, merge, Changed::All);
                                assert_eq!(&found.unwrap(), whole);
                            }
                            1 => {
                                let found = repo.tree_changes(&trees[0], &trees[1], POINTERS);
                                assert_eq!(&found.unwrap(), kept);
                            }
                            2 => {
                                let found = repo.changed_paths(&trees[0], &trees[1]);
                                assert_eq!(&found.unwrap(), named);
                            }
                            _ => {
                                let tip = latest.lock().unwrap().clone();
                                let found = repo.changed_paths(merge, &tip).unwrap();
                                assert_eq!(found, names_by_git(merge, &tip));
                                let found = repo.tree_changes(&tip, &trees[1], RECEIPT).unwrap();
                                assert_eq!(found, by_git(&tip, &trees[1], RECEIPT));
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

/// Each reason the new bodies have to stand back, by its text: `git`
/// answers, and the library does not.
#[test]
fn a_doubt_of_a_comparison_is_never_an_answer() {
    if !alone!() {
        return;
    }
    let (_directory, repo) = fresh("sha256");
    let mut store = Store::new(&repo);
    let old = store_tree(&mut store, &[("a.dvc", "100644", 0), ("s", "160000", 0)]);
    let new = store_tree(&mut store, &[("a.dvc", "100644", 1), ("s", "160000", 1)]);
    let all = |expect: Expect| changes(&repo, expect, &old, &new, Changed::All);
    let named = |expect: Expect| names(&repo, expect, &old, &new);

    assert_eq!(all(Expect::Git(UNREAD_INDEX)).unwrap().len(), 2);
    assert_eq!(all(Expect::Git(HIDDEN_SUBMODULE)).unwrap().len(), 2);
    assert_eq!(named(Expect::Git(HIDDEN_SUBMODULE)).unwrap().len(), 2);
    let kept = changes(&repo, Expect::Library, &old, &new, POINTERS).unwrap();
    assert_eq!(paths(&kept), ["a.dvc"]);

    let odd = Expect::Git(ODD_SELECTION);
    let found = changes(&repo, odd, &old, &new, Changed::Ending(&["?.dvc"])).unwrap();
    assert_eq!(found, kept);
    let found = changes(&repo, odd, &old, &new, Changed::Named("[a].dvc")).unwrap();
    assert_eq!(found, kept);

    // Without `--` a revision that is also a file is ambiguous to `git`.
    let (plain_old, plain_new) = (
        store_tree(&mut store, &[("a.dvc", "100644", 0)]),
        store_tree(&mut store, &[("a.dvc", "100644", 1)]),
    );
    fs::write(repo.root.join(&plain_new), "").unwrap();
    let file = Expect::Git(NAMED_FILE);
    for (old, new) in [(&plain_old, &plain_new), (&plain_new, &plain_old)] {
        let refused = changes(&repo, file, old, new, Changed::All).unwrap_err();
        assert!(refused.contains("both revision and filename"), "{refused}");
        let refused = changes(&repo, file, old, new, Changed::Ending(&[])).unwrap_err();
        assert!(refused.contains("both revision and filename"), "{refused}");
        assert_eq!(
            changes(&repo, Expect::Library, old, new, POINTERS)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(names(&repo, Expect::Library, old, new).unwrap().len(), 1);
    }
    fs::remove_file(repo.root.join(&plain_new)).unwrap();
    fs::create_dir_all(repo.root.join("refs/heads/main")).unwrap();
    let commit = store.commits(std::slice::from_ref(&plain_old)).remove(0);
    git(&repo, ["update-ref", "refs/heads/main", &commit]);
    changes(&repo, file, "refs/heads/main", &plain_new, Changed::All).unwrap_err();
    assert_eq!(
        names(&repo, Expect::Library, "refs/heads/main", &plain_new)
            .unwrap()
            .len(),
        1
    );
    fs::remove_dir_all(repo.root.join("refs")).unwrap();
    assert_eq!(
        changes(
            &repo,
            Expect::Library,
            "refs/heads/main",
            &plain_new,
            Changed::All
        )
        .unwrap()
        .len(),
        1
    );

    let config = repo.root.join(".git/config");
    let base = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{base}[diff]\n\trenames = true\n")).unwrap();
    let read = Expect::Git(READ_BY_COMMAND);
    assert_eq!(
        changes(&repo, read, &plain_old, &plain_new, Changed::All)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(names(&repo, read, &plain_old, &plain_new).unwrap().len(), 1);
    fs::write(&config, &base).unwrap();
    assert_eq!(
        changes(&repo, Expect::Library, &plain_old, &plain_new, Changed::All)
            .unwrap()
            .len(),
        1
    );

    fs::write(repo.root.join(".git/sharedindex.0"), "").unwrap();
    let split = Expect::Git(SPLIT_INDEX);
    assert_eq!(
        changes(&repo, split, &plain_old, &plain_new, Changed::All)
            .unwrap()
            .len(),
        1
    );
    fs::remove_file(repo.root.join(".git/sharedindex.0")).unwrap();
    #[cfg(unix)]
    {
        let index = repo.root.join(".git/index");
        std::os::unix::fs::symlink("index", &index).unwrap();
        let untold = Expect::Git(UNTOLD_INDEX);
        changes(&repo, untold, &plain_old, &plain_new, Changed::All).unwrap_err();
        fs::remove_file(&index).unwrap();
    }
    assert_eq!(
        changes(&repo, Expect::Library, &plain_old, &plain_new, Changed::All)
            .unwrap()
            .len(),
        1
    );
}
