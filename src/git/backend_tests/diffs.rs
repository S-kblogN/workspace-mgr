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

const SEEDS: [u64; 6] = [1, 89, 4181, 0xdead_beef, 0x9e37_79b9_7f4a_7c15, u64::MAX];
const PAIRS: usize = 55;

fn random_pairs(format: &'static str) {
    let (_directory, repo) = fresh(format);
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
            let all = same(&repo, &at, |repo| repo.tree_changes(old, new, Changed::All));
            let all = all.unwrap_or_else(|error| panic!("{at}: {error}"));
            hidden += usize::from(hides(&all));
            records += all.len();
            statuses.extend(all.iter().map(|record| record.status));
            not_text += usize::from(paths(&all).iter().any(|path| path.contains('\u{fffd}')));
            let of_commits = same(&repo, &at, |repo| {
                repo.tree_changes(&commits[0], &commits[1], Changed::All)
            });
            assert_eq!(of_commits.as_ref(), Ok(&all), "{at}");

            for (keep, count) in [(POINTERS, &mut pointers), (RECEIPT, &mut receipts)] {
                let kept = same(&repo, &at, |repo| repo.tree_changes(old, new, keep));
                let kept = kept.unwrap_or_else(|error| panic!("{at} {keep:?}: {error}"));
                assert!(kept.iter().all(|record| all.contains(record)), "{at}");
                *count += kept.len();
            }

            let mut sorted: Vec<String> = all.iter().map(|record| record.path.clone()).collect();
            sorted.sort();
            for (old, new) in [(old, new), (&commits[0], &commits[1])] {
                let named = same(&repo, &at, |repo| repo.changed_paths(old, new));
                assert_eq!(named.as_ref(), Ok(&sorted), "{at}");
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
        let mut store = Store::new(&repo);
        let library = Expect::Same;
        let hidden = Expect::Own;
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
                let _ = doubt;
                for keep in KEEPS {
                    let _ = same(&repo, &at, |repo| repo.tree_changes(old, new, keep));
                }
                let _ = same(&repo, &at, |repo| repo.changed_paths(old, new));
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
        let unread = Expect::Same;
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
            let expect = Expect::Own;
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

        // A selection that is more than a plain word is refused.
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
            let odd = Expect::Refused;
            let found = changes(&repo, odd, &empty, &full, keep);
            assert!(found.is_err(), "{format} {keep:?}: {found:?}");
        }
    }
}

pub(super) fn store_tree(store: &mut Store, files: &[(&str, &'static str, usize)]) -> String {
    store.tree(&Node::of(files))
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
            let mut answers = Vec::new();
            for (pair, (old, new)) in pairs.iter().enumerate() {
                let mut found = Vec::new();
                // The fixture's submodule comes or goes in four of the
                // pairs: those are `git`'s where it is among the paths.
                let mut hidden = Vec::new();
                for keep in KEEPS {
                    let records = same(&shape.repo, &at, |repo| repo.tree_changes(old, new, keep));
                    hidden.push(records.as_ref().is_ok_and(|records| hides(records)));
                    found.push(records.map(|records| paths(&records).join("\n")));
                }
                let named = same(&shape.repo, &at, |repo| repo.changed_paths(old, new));
                hidden.push(hidden[0]);
                found.push(named.map(|named| named.join("\n")));
                assert_eq!(hidden[1..3], [false, false], "{at}");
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
        assert!(answered.len() >= 7, "{format}: {}", answered.len());
        for (name, answers) in &answered {
            assert_eq!(answers, first, "{format} {name}");
        }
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
        let library = Expect::Same;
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
            Oracle(repo).tree_changes(old, new, keep).unwrap()
        };
        let names_by_git = |old: &str, new: &str| Oracle(repo).changed_paths(old, new).unwrap();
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
                        let mut call = 0;
                        while call < 200 || !done.load(Ordering::Relaxed) {
                            ask(call);
                            call += 1;
                        }
                        call
                    })
                })
                .collect();
            writer.join().unwrap();
            readers
                .into_iter()
                .map(|reader| reader.join().unwrap())
                .collect::<Vec<_>>()
        });
        println!("{format}: queries per thread: {answered:?}");
        for queries in answered {
            assert!(queries >= 200, "{format}: {queries}");
        }
    }
}
