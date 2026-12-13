//! Tree reads: exact entries, files at a revision, recursive listings and
//! what a revision finally names.

use std::collections::BTreeSet;

use super::objects::{absent, has, other_format, owned, same, usable, write_blob};
use super::*;
use crate::git::{TreeEntry, TreeRecord};

const MISSING: &str = "the library does not find the object";
const OTHER_FORMAT: &str = "object id of the other format";
const NOT_A_REVISION: &str = "not a full object id or ref name";
const NOT_A_TREE: &str = "the revision does not name a tree";
const UNCLEAN_PATH: &str = "a path git would rewrite";
const ODD_TREE: &str = "a tree the library does not vouch for";
const ODD_OBJECT: &str = "a commit or tag the library does not vouch for";
const DEEP_TREE: &str = "a tree is too deep";
const SIZES: &str = "sizes are read by git";
const MANY_PREFIXES: &str = "more prefixes than one git call takes";
const NO_REF: &str = "the library does not find the ref";
const NOT_PLAIN: &str = "argument is not precomposed";

const FLAGS: [(bool, bool); 4] = [(false, false), (true, false), (false, true), (true, true)];

fn git_for(doubt: &'static str) -> Expect {
    Expect::Git(doubt)
}

/// Who lists a tree: with sizes always `git`, which reads the size of a
/// blob in its header where the library would read the blob.
fn lister(expect: Expect, with_sizes: bool) -> Expect {
    if with_sizes {
        Expect::Git(SIZES)
    } else {
        expect
    }
}

fn entry(mode: &str, kind: &str, id: &str) -> TreeEntry {
    TreeEntry {
        mode: mode.to_owned(),
        kind: kind.to_owned(),
        oid: id.to_owned(),
    }
}

/// Paths the tree of `main` has, of every kind of entry.
const PRESENT: [&str; 18] = [
    "top.txt",
    "d",
    "d/file.txt",
    "d/nested",
    "d/nested/deep/leaf.txt",
    "bin/run.sh",
    "link",
    "module",
    "d/with space.txt",
    "d/star*.txt",
    "d/tab\there.txt",
    "d/quote\".txt",
    "d/\u{fc}n\u{ef}.txt",
    "d-",
    "d.txt",
    "d0",
    "legacy",
    "legacy/legacy.txt",
];

/// Paths it does not have: unknown names, a part of a name, paths below a
/// file, a link and a submodule, another case, and names that would match
/// as patterns.
const ABSENT: [&str; 11] = [
    "none",
    "d/sp",
    "d/none",
    "top.txt/x",
    "module/x",
    "link/x",
    "d/nested/deep/leaf.txt/y",
    "D",
    "d/star?.txt",
    "d/*",
    "*",
];

/// Paths `git` rewrites before it compares them.
const UNCLEAN: [&str; 8] = [
    "d/",
    "",
    "./top.txt",
    "d//file.txt",
    "d/../top.txt",
    "/top.txt",
    "d/.",
    "..",
];

fn tree_of(repo: &GitRepo, revision: &str) -> String {
    git(repo, ["rev-parse", &format!("{revision}^{{tree}}")])
}

pub(super) fn literal(repo: &GitRepo, kind: &str, content: &[u8]) -> String {
    let write = ["hash-object", "-t", kind, "-w", "--stdin", "--literally"];
    match repo.run_bytes(write, Some(content)) {
        Ok(output) => String::from_utf8(output.stdout).unwrap().trim().to_owned(),
        Err(_) => git_fed(repo, &write[..5], content),
    }
}

fn commit_of(repo: &GitRepo, tree: &str) -> String {
    git_fed(repo, &["commit-tree", tree, "-m", "made"], b"")
}

/// The tree of `main` with more entries, each `<mode> <kind> <id>` and a
/// name; the objects need not exist.
fn extended(lab: &Lab, repo: &GitRepo, more: &[(&str, &[u8])]) -> String {
    let list = ["ls-tree", "-z", lab.id("tree")];
    let mut listing = repo.run_bytes(list, None).unwrap().stdout;
    for (attributes, name) in more {
        listing.extend_from_slice(attributes.as_bytes());
        listing.push(b'\t');
        listing.extend_from_slice(name);
        listing.push(0);
    }
    git_fed(repo, &["mktree", "-z", "--missing"], &listing)
}

/// A copy of the Lab with two more commits. The tree of `holes` names a
/// blob and a submodule commit that are not stored and has a name with a
/// colon; the tree of `broken` also names a directory that is not stored.
struct Holes {
    repo: GitRepo,
    holes: String,
    broken: String,
    gone: String,
}

fn holes(lab: &Lab, name: &str) -> Holes {
    let repo = lab.copy(name);
    let gone = absent(lab.id("blob"));
    let blob = format!("100644 blob {gone}");
    let module = format!("160000 commit {gone}");
    let colon = format!("100644 blob {}", lab.id("blob"));
    let tree = format!("040000 tree {gone}");
    let more: [(&str, &[u8]); 4] = [
        (&blob, b"gone.txt"),
        (&module, b"lost"),
        (&colon, b"co:lon.txt"),
        (&tree, b"gone-dir"),
    ];
    let holes = commit_of(&repo, &extended(lab, &repo, &more[..3]));
    let broken = commit_of(&repo, &extended(lab, &repo, &more));
    Holes {
        repo,
        holes,
        broken,
        gone,
    }
}

/// Whether Git answers there as in the Lab's own repository: it has to work
/// at all, and from a subdirectory it reads paths as relative to that.
fn faithful(shape: &Shape) -> bool {
    usable(&shape.repo) && shape.name != "subdirectory"
}

fn no_library(routes: &[Route], at: &str) {
    assert!(!routes.is_empty(), "{at}");
    assert!(!routes.contains(&Route::Library), "{at}: {routes:?}");
}

#[test]
fn tree_entries_agree_in_every_shape() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let paths = owned(&[&PRESENT[..], &ABSENT[..]].concat());
        let expected = lab.repo.tree_entries_git(lab.id("merge"), &paths).unwrap();
        assert_eq!(
            expected.keys().map(String::as_str).collect::<BTreeSet<_>>(),
            PRESENT.into_iter().collect()
        );
        let blob = lab.id("blob");
        assert_eq!(expected["top.txt"], entry("100644", "blob", blob));
        assert_eq!(expected["legacy/legacy.txt"], entry("100644", "blob", blob));
        assert_eq!(
            expected["bin/run.sh"],
            entry("100755", "blob", lab.id("binary-blob"))
        );
        assert_eq!(
            expected["link"],
            entry("120000", "blob", lab.id("link-blob"))
        );
        assert_eq!(
            expected["module"],
            entry("160000", "commit", lab.id("unrelated"))
        );
        assert_eq!(
            expected["legacy"],
            entry("040000", "tree", lab.id("legacy-tree"))
        );

        for shape in lab.shapes() {
            let at = format!("{format} {}", shape.name);
            let works = faithful(&shape);
            for revision in [lab.id("merge"), "HEAD", "refs/heads/main"] {
                if shape.name == "reftable" {
                    continue;
                }
                let found = agree(&shape.repo, shape.expect, |repo| {
                    repo.tree_entries(revision, &paths)
                });
                if works {
                    assert_eq!(found.as_ref(), Ok(&expected), "{at} {revision}");
                }
                let one = agree(&shape.repo, shape.expect, |repo| {
                    repo.tree_entry(revision, "d/file.txt")
                });
                let none = agree(&shape.repo, shape.expect, |repo| {
                    repo.tree_entry(revision, "d/sp")
                });
                let bytes = agree(&shape.repo, shape.expect, |repo| {
                    repo.file_bytes_at(revision, "d/file.txt")
                });
                let text = agree(&shape.repo, shape.expect, |repo| {
                    repo.file_text_at(revision, "link")
                });
                let absent = agree(&shape.repo, shape.expect, |repo| {
                    repo.file_bytes_at(revision, "top.txt/x")
                });
                let module = agree(&shape.repo, shape.expect, |repo| {
                    repo.file_bytes_at(revision, "module")
                });
                if works {
                    assert_eq!(one, Ok(Some(expected["d/file.txt"].clone())), "{at}");
                    assert_eq!(none, Ok(None), "{at}");
                    assert_eq!(bytes, Ok(Some(b"\x00binary\xff\n".to_vec())), "{at}");
                    assert_eq!(text, Ok(Some("top.txt".to_owned())), "{at}");
                    assert_eq!(absent, Ok(None), "{at}");
                    assert_eq!(
                        module,
                        Err(format!("{revision}:module is not a file")),
                        "{at}"
                    );
                }
            }
            // No path, no question: the revision is not even read.
            let nothing = agree(&shape.repo, Expect::Unrouted, |repo| {
                repo.tree_entries("no such revision", &[])
            });
            assert_eq!(nothing, Ok(BTreeMap::new()), "{at}");
        }
    }
}

#[test]
fn tree_entries_agree_for_every_way_to_ask() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let packed = lab.copy("asked-packed");
        git(&packed, ["gc", "-q", "--prune=now"]);
        git(&packed, ["pack-refs", "--all"]);
        let merge = lab.id("merge");
        let library = Expect::Library;
        for repo in [&lab.repo, &packed] {
            for path in PRESENT.into_iter().chain(ABSENT) {
                let found = agree(repo, library, |repo| repo.tree_entry(merge, path));
                let present = PRESENT.contains(&path);
                assert_eq!(found.unwrap().is_some(), present, "{format} {path:?}");
            }
            for path in UNCLEAN {
                let paths = owned(&[path, "top.txt"]);
                let found = agree(repo, git_for(UNCLEAN_PATH), |repo| {
                    repo.tree_entries(merge, &paths)
                });
                if let Ok(found) = found {
                    assert!(!found.contains_key(path), "{format} {path:?}");
                }
            }
            // Git composes the characters of an argument on macOS only.
            let decomposed = owned(&["d/u\u{308}n\u{ef}.txt"]);
            let found = agree(repo, git_for(NOT_PLAIN), |repo| {
                repo.tree_entries(merge, &decomposed)
            });
            assert!(found.is_ok(), "{format}: {found:?}");

            let twice = owned(&["d/file.txt", "top.txt", "d/file.txt", "none", "none"]);
            let found = agree(repo, library, |repo| repo.tree_entries(merge, &twice)).unwrap();
            assert_eq!(found.len(), 2, "{format}");

            let first_tree = tree_of(repo, lab.id("first"));
            let paths = owned(&["top.txt", "d/file.txt", "d", "d-", "legacy.txt"]);
            let at = |revision: &str, expect: Expect| {
                agree(repo, expect, |repo| repo.tree_entries(revision, &paths))
            };
            let of_first = at(lab.id("first"), library).unwrap();
            assert_eq!(
                of_first.keys().collect::<Vec<_>>(),
                ["d", "d/file.txt", "top.txt"]
            );
            let of_main = at(merge, library).unwrap();
            assert_eq!(of_main.len(), 4, "{format}");
            let of_legacy = at(lab.id("legacy-tree"), library).unwrap();
            assert_eq!(of_legacy.keys().collect::<Vec<_>>(), ["legacy.txt"]);
            assert_eq!(of_legacy["legacy.txt"].mode, "100644");
            for (revision, expected) in [
                (first_tree.as_str(), &of_first),
                (lab.id("v1"), &of_first),
                (lab.id("v2"), &of_first),
                ("refs/tags/v1", &of_first),
                ("refs/tags/v2", &of_first),
                (lab.id("tree"), &of_main),
                (lab.id("tree-tag"), &of_main),
                ("refs/tags/tree-tag", &of_main),
                ("HEAD", &of_main),
                ("refs/heads/main", &of_main),
                ("refs/heads/sym2", &of_main),
                (&merge.to_ascii_uppercase(), &of_main),
            ] {
                assert_eq!(at(revision, library).as_ref(), Ok(expected), "{revision}");
            }
            assert_eq!(at(lab.id("empty-tree"), library), Ok(BTreeMap::new()));
            assert_eq!(at(lab.id("unrelated"), library), Ok(BTreeMap::new()));

            let short = &merge[..12];
            for (revision, doubt, expected) in [
                ("main", NOT_A_REVISION, Some(&of_main)),
                ("HEAD~1", NOT_A_REVISION, None),
                ("HEAD^{tree}", NOT_A_REVISION, Some(&of_main)),
                ("HEAD:d", NOT_A_REVISION, None),
                ("heads/main", NOT_A_REVISION, Some(&of_main)),
                ("v1", NOT_A_REVISION, Some(&of_first)),
                ("@", NOT_A_REVISION, Some(&of_main)),
                (short, NOT_A_REVISION, Some(&of_main)),
            ] {
                let found = at(revision, git_for(doubt));
                assert!(found.is_ok(), "{format} {revision}: {found:?}");
                if let Some(expected) = expected {
                    assert_eq!(found.as_ref(), Ok(expected), "{format} {revision}");
                }
            }
            let gone = absent(merge);
            let other = other_format(merge);
            for (revision, doubt) in [
                ("refs/heads/none", NO_REF),
                ("refs/tags/none", NO_REF),
                ("none", NOT_A_REVISION),
                (lab.id("blob"), NOT_A_TREE),
                (lab.id("blob-tag"), NOT_A_TREE),
                ("refs/tags/blob-tag", NOT_A_TREE),
                (gone.as_str(), MISSING),
                (other.as_str(), OTHER_FORMAT),
            ] {
                let found = at(revision, git_for(doubt));
                assert!(found.is_err(), "{format} {revision}: {found:?}");
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let unborn = init(directory.path(), format);
        let paths = owned(&["top.txt"]);
        let found = agree(&unborn, git_for(NO_REF), |repo| {
            repo.tree_entries("HEAD", &paths)
        });
        assert!(found.is_err(), "{format}: {found:?}");
    }
}

#[test]
fn many_paths_are_looked_up_in_one_call() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let mut paths = owned(&PRESENT);
        for index in 0..3000 {
            let directory = ["d", "none", "d/nested/deep", "top.txt"][index % 4];
            paths.push(format!(
                "{directory}/absent-path-with-a-long-name-number-{index:05}"
            ));
        }
        assert!(crate::git::pathspec_batches(&paths).len() > 1);
        let merge = lab.id("merge");
        let library = Expect::Library;
        let found = agree(&lab.repo, library, |repo| repo.tree_entries(merge, &paths));
        assert_eq!(found.unwrap().len(), PRESENT.len(), "{format}");
        let found = agree(&lab.repo, library, |repo| repo.blob_ids(merge, &paths)).unwrap();
        assert_eq!(found.len(), paths.len(), "{format}");
        assert_eq!(found.values().flatten().count(), 14, "{format}");
    }
}

/// An entry is an answer whether or not its object is stored; the content
/// of an object that is not stored is `git`'s error.
#[test]
fn entries_of_objects_that_are_not_stored_agree() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let Holes {
            repo,
            holes,
            broken,
            gone,
        } = holes(&lab, "holes");
        let library = Expect::Library;
        let blob = lab.id("blob");
        for revision in [&holes, &broken] {
            let paths = owned(&["gone.txt", "lost", "co:lon.txt", "gone-dir", "top.txt"]);
            let found = agree(&repo, library, |repo| repo.tree_entries(revision, &paths));
            let found = found.unwrap();
            assert_eq!(found["gone.txt"], entry("100644", "blob", &gone));
            assert_eq!(found["lost"], entry("160000", "commit", &gone));
            assert_eq!(found["co:lon.txt"], entry("100644", "blob", blob));
            assert_eq!(found.contains_key("gone-dir"), *revision == broken);

            let (content, routes) = same(&repo, format, |repo| {
                repo.file_bytes_at(revision, "gone.txt")
            });
            assert_eq!(
                content,
                Err(format!("Git object {gone} is missing locally"))
            );
            if library == Expect::Library {
                assert_eq!(routes, [Route::Library, Route::Subprocess(MISSING)]);
            }
            let colon = agree(&repo, library, |repo| {
                repo.file_text_at(revision, "co:lon.txt")
            });
            assert_eq!(colon, Ok(Some("content\n".to_owned())));

            // What exists is asked of the object store, one doubt for all.
            let (existing, routes) = same(&repo, format, |repo| {
                repo.existing_paths(revision, &paths[..3])
            });
            let expected = owned(&["co:lon.txt"]).into_iter().collect();
            assert_eq!(existing, Ok(expected));
            if library == Expect::Library {
                assert_eq!(routes, [Route::Library, Route::Subprocess(MISSING)]);
            }
            let ids = agree(&repo, library, |repo| repo.blob_ids(revision, &paths[1..3]));
            let ids = ids.unwrap();
            assert_eq!(ids["lost"], None);
            assert_eq!(ids["co:lon.txt"].as_deref(), Some(blob));
            let (shown, _) = same(&repo, format, |repo| repo.show_files(revision, &paths[..1]));
            assert_eq!(
                shown,
                Err(format!("Git object {gone} is missing locally")),
                "{format}"
            );
        }

        // Git reads a directory that is not stored only when it has to
        // enter it; then it fails, and so the library leaves it to Git.
        let below = owned(&["gone-dir/x", "top.txt"]);
        let found = agree(&repo, git_for(MISSING), |repo| {
            repo.tree_entries(&broken, &below)
        });
        assert!(found.is_err(), "{format}: {found:?}");
        let found = agree(&repo, git_for(MISSING), |repo| {
            repo.blob_ids(&broken, &below)
        });
        assert!(found.is_err(), "{format}: {found:?}");
        // A recursive listing enters every directory it is asked for.
        let itself = owned(&["gone-dir"]);
        let (found, routes) = same(&repo, format, |repo| repo.existing_paths(&broken, &itself));
        assert!(found.is_err(), "{format}: {found:?}");
        if library == Expect::Library {
            assert_eq!(routes, [Route::Subprocess(MISSING)]);
        }
        let beside = owned(&["top.txt", "d", "gone-dir-not"]);
        let found = agree(&repo, library, |repo| repo.existing_paths(&broken, &beside));
        assert_eq!(found.unwrap().len(), 2, "{format}");
    }
}

#[test]
fn file_ids_agree_in_every_shape() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let merge = lab.id("merge");
        let all = owned(&[&PRESENT[..], &ABSENT[..]].concat());
        let files = owned(&[
            "top.txt",
            "d/file.txt",
            "bin/run.sh",
            "d/star*.txt",
            "d/\u{fc}n\u{ef}.txt",
            "legacy/legacy.txt",
        ]);
        let with_link = owned(&["top.txt", "link"]);
        // A shallow clone does not have the commit of the submodule.
        let mut stored = all.clone();
        stored.retain(|path| path != "module");
        for shape in lab.shapes() {
            if shape.name == "reftable" {
                continue;
            }
            let at = format!("{format} {}", shape.name);
            let works = faithful(&shape);
            for revision in [merge, "HEAD", "refs/heads/main"] {
                let ids = agree(&shape.repo, shape.expect, |repo| {
                    repo.blob_ids(revision, &all)
                });
                let existing = agree(&shape.repo, shape.expect, |repo| {
                    repo.existing_paths(revision, &stored)
                });
                let shown = agree(&shape.repo, shape.expect, |repo| {
                    repo.show_files(revision, &files)
                });
                let regular = agree(&shape.repo, shape.expect, |repo| {
                    repo.show_regular_files(revision, &files)
                });
                let linked = agree(&shape.repo, shape.expect, |repo| {
                    repo.show_files(revision, &with_link)
                });
                let not_regular = agree(&shape.repo, shape.expect, |repo| {
                    repo.show_regular_files(revision, &with_link)
                });
                let directory = agree(&shape.repo, shape.expect, |repo| {
                    repo.show_files(revision, &all[..2])
                });
                if !works {
                    continue;
                }
                let ids = ids.unwrap();
                assert_eq!(ids.len(), all.len(), "{at}");
                let blobs: Vec<_> = ids
                    .iter()
                    .filter_map(|(path, id)| id.as_ref().map(|_| path.as_str()))
                    .collect();
                let mut expected: Vec<_> = PRESENT.into_iter().collect();
                expected.retain(|path| !["d", "d/nested", "legacy", "module"].contains(path));
                expected.sort_unstable();
                assert_eq!(blobs, expected, "{at}");
                assert_eq!(ids["link"].as_deref(), Some(lab.id("link-blob")), "{at}");
                let mut expected: BTreeSet<_> = owned(&PRESENT).into_iter().collect();
                expected.remove("module");
                assert_eq!(existing, Ok(expected), "{at}");
                let shown = shown.unwrap();
                assert_eq!(shown.len(), files.len(), "{at}");
                assert_eq!(shown["top.txt"], "content\n", "{at}");
                assert_eq!(shown["bin/run.sh"], "\0binary\u{fffd}\n", "{at}");
                assert_eq!(regular, Ok(shown), "{at}");
                assert_eq!(linked.unwrap()["link"], "top.txt", "{at}");
                assert_eq!(
                    not_regular,
                    Err(format!("Git blob {revision}:link is missing")),
                    "{at}"
                );
                assert_eq!(
                    directory,
                    Err(format!("Git blob {revision}:d is missing")),
                    "{at}"
                );
            }
            let nothing = agree(&shape.repo, Expect::Unrouted, |repo| {
                repo.blob_ids("no such revision", &[])
            });
            assert_eq!(nothing, Ok(BTreeMap::new()), "{at}");
        }

        for path in UNCLEAN {
            let paths = owned(&[path, "top.txt"]);
            // Git lists; whether the blobs exist the library knows.
            let (found, routes) = same(&lab.repo, format, |repo| repo.blob_ids(merge, &paths));
            assert_eq!(routes[0], Route::Subprocess(UNCLEAN_PATH), "{path:?}");
            if let Ok(found) = found {
                assert_eq!(found[path], None, "{format} {path:?}");
            }
        }
        let paths = owned(&["top.txt"]);
        for (revision, doubt) in [("main", NOT_A_REVISION), ("HEAD~1", NOT_A_REVISION)] {
            let (found, routes) = same(&lab.repo, format, |repo| {
                repo.existing_paths(revision, &paths)
            });
            assert_eq!(routes, [Route::Subprocess(doubt), Route::Library]);
            assert_eq!(found.unwrap().len(), 1, "{format} {revision}");
        }
        let gone = absent(merge);
        for (revision, doubt) in [
            (lab.id("blob"), NOT_A_TREE),
            (gone.as_str(), MISSING),
            ("refs/heads/none", NO_REF),
        ] {
            let found = agree(&lab.repo, git_for(doubt), |repo| {
                repo.show_files(revision, &paths)
            });
            assert!(found.is_err(), "{format} {revision}: {found:?}");
        }
    }
}

const UNDER: [&[&str]; 22] = [
    &[],
    &["d"],
    &["d/nested"],
    &["d/nested/deep"],
    &["top.txt"],
    &["top.txt", "d"],
    &["d", "d/nested", "d/nested/deep/leaf.txt"],
    &["d/nested/deep/leaf.txt", "d/nested/deep/leaf.txt"],
    &["none"],
    &["top.txt/x"],
    &["d/sp"],
    &["d/nested/de"],
    &["d-"],
    &["d", "d-", "d.txt", "d0"],
    &["module"],
    &["module/x"],
    &["link"],
    &["link/x"],
    &["legacy"],
    &["bin", "none", "d/file.txt"],
    &["d/star*.txt", "d/with space.txt", "d/\u{fc}n\u{ef}.txt"],
    &["d/*", "*", "d/star?.txt"],
];

fn paths_of(records: &[TreeRecord]) -> Vec<&[u8]> {
    records.iter().map(|record| &record.path[..]).collect()
}

#[test]
fn list_tree_agrees_in_every_shape() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let merge = lab.id("merge");
        let mut expected = BTreeMap::new();
        for shape in lab.shapes() {
            if shape.name == "reftable" {
                continue;
            }
            let at = format!("{format} {}", shape.name);
            let works = faithful(&shape);
            let everywhere = ["loose", "packed", "shallow"];
            let sets = if everywhere.contains(&shape.name) {
                &UNDER[..]
            } else {
                &UNDER[..6]
            };
            for (index, under) in sets.iter().enumerate() {
                let under = owned(under);
                let revisions = if index < 6 {
                    &[merge, "HEAD"][..]
                } else {
                    &[merge]
                };
                for (with_trees, with_sizes) in FLAGS {
                    for revision in revisions {
                        let expect = lister(shape.expect, with_sizes);
                        let listed = agree(&shape.repo, expect, |repo| {
                            repo.list_tree(revision, &under, with_trees, with_sizes)
                        });
                        if !works {
                            continue;
                        }
                        let key = (under.clone(), with_trees, with_sizes);
                        let expected = expected.entry(key).or_insert_with(|| {
                            let git = &lab.repo;
                            git.list_tree_git(merge, &under, with_trees, with_sizes)
                                .unwrap()
                        });
                        assert_eq!(&listed.unwrap(), expected, "{at} {under:?}");
                    }
                }
            }
        }

        let library = Expect::Library;
        let list = |under: &[&str], with_trees: bool, with_sizes: bool| {
            let under = owned(under);
            agree(&lab.repo, lister(library, with_sizes), |repo| {
                repo.list_tree(merge, &under, with_trees, with_sizes)
            })
            .unwrap()
        };
        let whole = list(&[], false, true);
        assert_eq!(whole.len(), 16, "{format}");
        assert!(paths_of(&whole).contains(&&b"d/bad-\xff-name"[..]));
        let find = |records: &[TreeRecord], path: &str| {
            let found = records.iter().find(|record| record.path == path.as_bytes());
            found.cloned().unwrap()
        };
        assert_eq!(find(&whole, "top.txt").size, Some(8));
        assert_eq!(find(&whole, "link").size, Some(7));
        assert_eq!(find(&whole, "link").mode, "120000");
        assert_eq!(find(&whole, "module").size, None);
        assert_eq!(find(&whole, "module").kind, "commit");
        assert_eq!(find(&whole, "legacy/legacy.txt").mode, "100644");
        assert_eq!(find(&whole, "bin/run.sh").mode, "100755");
        assert!(list(&[], false, false).iter().all(|r| r.size.is_none()));
        let with_trees = list(&[], true, true);
        assert_eq!(with_trees.len(), 21, "{format}");
        assert_eq!(find(&with_trees, "d").size, None);
        assert_eq!(find(&with_trees, "d").mode, "040000");
        // The tree comes before what is in it, and `d` after `d-` and
        // `d.txt`, as in the stored tree.
        let order = paths_of(&with_trees);
        let place = |path: &str| order.iter().position(|p| *p == path.as_bytes()).unwrap();
        assert!(place("d-") < place("d.txt") && place("d.txt") < place("d"));
        assert!(place("d") < place("d/file.txt"));
        assert!(place("d/nested/deep") < place("d/nested/deep/leaf.txt"));
        assert!(place("d/with space.txt") < place("d0"));
        // On the way to a path that is not there, the trees are listed.
        assert_eq!(paths_of(&list(&["d/sp"], true, false)), [b"d"]);
        assert!(list(&["d/sp"], false, false).is_empty());
        assert_eq!(
            paths_of(&list(&["d/nested/deep/none"], true, false)),
            [&b"d"[..], b"d/nested", b"d/nested/deep"]
        );
        assert!(list(&["top.txt/x"], true, false).is_empty());
        assert!(list(&["module/x"], true, true).is_empty());
        assert_eq!(paths_of(&list(&["module"], false, true)), [b"module"]);

        let none: Vec<String> = Vec::new();
        for revision in [lab.id("unrelated"), lab.id("empty-tree")] {
            let listed = agree(&lab.repo, lister(library, true), |repo| {
                repo.list_tree(revision, &none, true, true)
            });
            assert_eq!(listed, Ok(Vec::new()), "{format}");
        }
        for revision in ["refs/tags/v2", lab.id("tree-tag"), "refs/heads/sym"] {
            let listed = agree(&lab.repo, library, |repo| {
                repo.list_tree(revision, &none, true, false)
            });
            assert!(!listed.unwrap().is_empty(), "{format} {revision}");
        }
        for path in UNCLEAN {
            let under = owned(&[path]);
            for (with_trees, with_sizes) in FLAGS {
                let expect = lister(git_for(UNCLEAN_PATH), with_sizes);
                let listed = agree(&lab.repo, expect, |repo| {
                    repo.list_tree(merge, &under, with_trees, with_sizes)
                });
                // Git lists the directory for `d/` and all for no path.
                if path == "d/" && !with_trees {
                    assert_eq!(listed.unwrap().len(), 8, "{format}");
                }
            }
        }
        let gone = absent(merge);
        let other = other_format(merge);
        for (revision, doubt, fails) in [
            ("main", NOT_A_REVISION, false),
            ("HEAD:d", NOT_A_REVISION, false),
            ("refs/heads/none", NO_REF, true),
            (lab.id("blob"), NOT_A_TREE, true),
            (lab.id("blob-tag"), NOT_A_TREE, true),
            (gone.as_str(), MISSING, true),
            (other.as_str(), OTHER_FORMAT, true),
        ] {
            let listed = agree(&lab.repo, git_for(doubt), |repo| {
                repo.list_tree(revision, &none, false, false)
            });
            assert_eq!(listed.is_err(), fails, "{format} {revision}: {listed:?}");
        }

        // More prefixes than one Git call takes are listed call by call.
        let mut many = owned(&["d", "top.txt"]);
        many.extend(
            (0..2500).map(|index| format!("none/prefix-number-{index:05}-{}", "x".repeat(20))),
        );
        many.push("bin".to_owned());
        let literal: Vec<_> = many.iter().map(|p| format!(":(literal){p}")).collect();
        assert!(crate::git::pathspec_batches(&literal).len() > 1);
        for (with_trees, with_sizes) in FLAGS {
            let listed = agree(&lab.repo, Expect::Git(MANY_PREFIXES), |repo| {
                repo.list_tree(merge, &many, with_trees, with_sizes)
            });
            let listed = listed.unwrap();
            assert!(paths_of(&listed).contains(&&b"bin/run.sh"[..]), "{format}");
        }
    }
}

#[test]
fn list_tree_agrees_where_objects_are_not_stored() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let Holes {
            repo,
            holes,
            broken,
            ..
        } = holes(&lab, "listed-holes");
        let library = Expect::Library;
        let none: Vec<String> = Vec::new();
        for with_trees in [false, true] {
            let listed = agree(&repo, library, |repo| {
                repo.list_tree(&holes, &none, with_trees, false)
            });
            let paths = listed.unwrap();
            assert!(paths_of(&paths).contains(&&b"gone.txt"[..]), "{format}");
            assert!(paths_of(&paths).contains(&&b"lost"[..]), "{format}");
            // Git prints `BAD` for the size, and that is for Git to say.
            let sized = agree(&repo, git_for(SIZES), |repo| {
                repo.list_tree(&holes, &none, with_trees, true)
            });
            let sized = sized.unwrap();
            let gone = sized.iter().find(|record| record.path == b"gone.txt");
            assert_eq!(gone.unwrap().size, None, "{format}");
            let top = sized.iter().find(|record| record.path == b"top.txt");
            assert_eq!(top.unwrap().size, Some(8), "{format}");
            let under = owned(&["d", "co:lon.txt", "lost"]);
            let sized = agree(&repo, git_for(SIZES), |repo| {
                repo.list_tree(&holes, &under, with_trees, true)
            });
            assert!(sized.unwrap().len() >= 10, "{format}");

            for with_sizes in [false, true] {
                let missing = lister(git_for(MISSING), with_sizes);
                let failed = agree(&repo, missing, |repo| {
                    repo.list_tree(&broken, &none, with_trees, with_sizes)
                });
                assert!(failed.is_err(), "{format}: {failed:?}");
                let under = owned(&["gone-dir/x"]);
                let failed = agree(&repo, missing, |repo| {
                    repo.list_tree(&broken, &under, with_trees, with_sizes)
                });
                assert!(failed.is_err(), "{format}: {failed:?}");
            }
            // Git does not enter a directory no prefix leads to.
            let under = owned(&["d/nested", "top.txt", "gone-dir-not"]);
            let listed = agree(&repo, library, |repo| {
                repo.list_tree(&broken, &under, with_trees, false)
            });
            assert!(listed.is_ok(), "{format}: {listed:?}");
        }

        let large = write_blob(&repo, &vec![b'x'; 1024 * 1024 + 1]);
        let small = write_blob(&repo, &vec![b'x'; 1024 * 1024]);
        let listing = format!("100644 blob {large}\tlarge\n100644 blob {small}\tsmall\n");
        let tree = git_fed(&repo, &["mktree"], listing.as_bytes());
        // Whatever the size of a blob, the library reads none to list it.
        let sized = agree(&repo, git_for(SIZES), |repo| {
            repo.list_tree(&tree, &none, false, true)
        });
        assert_eq!(sized.unwrap()[0].size, Some(1024 * 1024 + 1), "{format}");
        let under = owned(&["small"]);
        let sized = agree(&repo, git_for(SIZES), |repo| {
            repo.list_tree(&tree, &under, false, true)
        });
        assert_eq!(sized.unwrap()[0].size, Some(1024 * 1024), "{format}");
        let unsized_ = agree(&repo, library, |repo| {
            repo.list_tree(&tree, &none, false, false)
        });
        assert_eq!(unsized_.unwrap().len(), 2, "{format}");
    }
}

#[test]
fn peel_agrees_in_every_shape() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (merge, tree, blob) = (lab.id("merge"), lab.id("tree"), lab.id("blob"));
        let some = |id: &str, kind: &str| Some((id.to_owned(), kind.to_owned()));
        let revisions = owned(&[merge, tree, blob, "HEAD", "refs/heads/main"]);
        for shape in lab.shapes() {
            if shape.name == "reftable" {
                continue;
            }
            let at = format!("{format} {}", shape.name);
            let ends = agree(&shape.repo, shape.expect, |repo| {
                repo.peel(&revisions, false)
            });
            let trees = agree(&shape.repo, shape.expect, |repo| {
                repo.peel(&revisions, true)
            });
            for to_tree in [false, true] {
                let nothing = agree(&shape.repo, Expect::Unrouted, |repo| {
                    repo.peel(&[], to_tree)
                });
                assert_eq!(nothing, Ok(Vec::new()), "{at}");
                let spaced = owned(&[merge, "HEAD x"]);
                let refused = agree(&shape.repo, Expect::Unrouted, |repo| {
                    repo.peel(&spaced, to_tree)
                });
                assert_eq!(
                    refused,
                    Err("invalid Git revision \"HEAD x\"".to_owned()),
                    "{at}"
                );
            }
            if !usable(&shape.repo) {
                continue;
            }
            let commit = some(merge, "commit");
            let expected = vec![
                commit.clone(),
                some(tree, "tree"),
                some(blob, "blob"),
                commit.clone(),
                commit,
            ];
            assert_eq!(ends, Ok(expected), "{at}");
            let tree = some(tree, "tree");
            let expected = vec![tree.clone(), tree.clone(), None, tree.clone(), tree];
            assert_eq!(trees, Ok(expected), "{at}");
        }

        let packed = lab.copy("peeled-packed");
        git(&packed, ["gc", "-q", "--prune=now"]);
        git(&packed, ["pack-refs", "--all"]);
        let library = Expect::Library;
        let first = lab.id("first");
        let first_tree = tree_of(&lab.repo, first);
        for repo in [&lab.repo, &packed] {
            let upper = merge.to_ascii_uppercase();
            for (revision, end, end_tree) in [
                (first, some(first, "commit"), some(&first_tree, "tree")),
                (
                    lab.id("v1"),
                    some(first, "commit"),
                    some(&first_tree, "tree"),
                ),
                (
                    lab.id("v2"),
                    some(first, "commit"),
                    some(&first_tree, "tree"),
                ),
                (
                    "refs/tags/v1",
                    some(first, "commit"),
                    some(&first_tree, "tree"),
                ),
                (
                    "refs/tags/v2",
                    some(first, "commit"),
                    some(&first_tree, "tree"),
                ),
                (lab.id("tree-tag"), some(tree, "tree"), some(tree, "tree")),
                ("refs/tags/tree-tag", some(tree, "tree"), some(tree, "tree")),
                (lab.id("blob-tag"), some(blob, "blob"), None),
                ("refs/tags/blob-tag", some(blob, "blob"), None),
                ("refs/heads/sym2", some(merge, "commit"), some(tree, "tree")),
                (upper.as_str(), some(merge, "commit"), some(tree, "tree")),
                (
                    lab.id("empty-tree"),
                    some(lab.id("empty-tree"), "tree"),
                    some(lab.id("empty-tree"), "tree"),
                ),
            ] {
                let revisions = owned(&[revision]);
                let found = agree(repo, library, |repo| repo.peel(&revisions, false));
                assert_eq!(found, Ok(vec![end]), "{format} {revision}");
                let found = agree(repo, library, |repo| repo.peel(&revisions, true));
                assert_eq!(found, Ok(vec![end_tree]), "{format} {revision}");
            }

            let gone = absent(merge);
            let other = other_format(merge);
            let short = &merge[..12];
            for (list, doubt, known) in [
                (vec![gone.as_str()], MISSING, false),
                (vec![other.as_str()], OTHER_FORMAT, false),
                (vec!["refs/heads/none"], NO_REF, false),
                (vec!["none"], NOT_A_REVISION, false),
                (vec!["main"], NOT_A_REVISION, true),
                (vec!["HEAD~1"], NOT_A_REVISION, true),
                (vec!["v2"], NOT_A_REVISION, true),
                (vec![short], NOT_A_REVISION, true),
                (vec![merge, "main", blob], NOT_A_REVISION, true),
                (vec![merge, gone.as_str(), blob], MISSING, false),
                (vec![gone.as_str(), merge], MISSING, false),
            ] {
                let revisions = owned(&list);
                for to_tree in [false, true] {
                    let found = agree(repo, git_for(doubt), |repo| repo.peel(&revisions, to_tree));
                    let found = found.unwrap();
                    assert_eq!(found.len(), list.len(), "{format} {list:?}");
                    let odd = list.iter().position(|r| *r != merge && *r != blob);
                    assert_eq!(found[odd.unwrap()].is_some(), known, "{format} {list:?}");
                    if list.len() == 3 {
                        assert!(found[0].is_some(), "{format}");
                        assert_eq!(found[2].is_some(), !to_tree, "{format}");
                    }
                }
            }
        }
    }
}

/// Trees, commits and tags that Git does not write but may read: whatever
/// Git makes of them, the library must not answer in its place.
#[test]
fn odd_objects_are_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("odd");
        let blob = raw_id(lab.id("blob"));
        let subtree = raw_id(lab.id("legacy-tree"));
        let record = |mode: &str, name: &str, id: &[u8]| {
            [mode.as_bytes(), b" ", name.as_bytes(), b"\0", id].concat()
        };
        let a = record("100644", "a", &blob);
        let b = record("100644", "b", &blob);
        let sub = record("40000", "sub", &subtree);
        let cut = [a.as_slice(), &b[..b.len() - 1]].concat();
        let trees: [(&str, Vec<u8>, &str); 12] = [
            ("unsorted", [b.clone(), a.clone()].concat(), ODD_TREE),
            ("twice", [a.clone(), a.clone()].concat(), ODD_TREE),
            (
                "file-and-directory",
                [
                    a.clone(),
                    record("100644", "a.x", &blob),
                    record("40000", "a", &subtree),
                ]
                .concat(),
                ODD_TREE,
            ),
            (
                "directory-first",
                [
                    record("40000", "a", &subtree),
                    record("100644", "a.x", &blob),
                ]
                .concat(),
                ODD_TREE,
            ),
            (
                "padded-mode",
                [a.clone(), record("040000", "sub", &subtree)].concat(),
                ODD_TREE,
            ),
            (
                "private-mode",
                [record("100600", "a", &blob), b.clone()].concat(),
                ODD_TREE,
            ),
            (
                "fifo-mode",
                [record("10644", "a", &blob), b.clone()].concat(),
                "",
            ),
            (
                "slash",
                [a.clone(), record("100644", "sub/x", &blob)].concat(),
                ODD_TREE,
            ),
            (
                "no-name",
                [record("100644", "", &blob), b.clone()].concat(),
                ODD_TREE,
            ),
            ("cut", cut, ""),
            ("junk", [a.clone(), b"junk".to_vec()].concat(), ""),
            ("no-mode", [b" a\0".to_vec(), blob.clone()].concat(), ""),
        ];
        let paths = owned(&["a", "b", "sub", "sub/legacy.txt", "sub/x", "a.x"]);
        for (name, content, doubt) in trees {
            let at = format!("{format} {name}");
            let tree = literal(&repo, "tree", &content);
            let commit = commit_of(&repo, &tree);
            for revision in [&tree, &commit] {
                let mut all = Vec::new();
                let (_, routes) = same(&repo, &at, |repo| repo.tree_entries(revision, &paths));
                all.extend(routes);
                let (_, routes) = same(&repo, &at, |repo| repo.blob_ids(revision, &paths));
                all.extend(routes.into_iter().take(1));
                for (with_trees, with_sizes) in FLAGS {
                    for under in [&paths[..0], &paths[..2], &paths[2..]] {
                        let (_, routes) = same(&repo, &at, |repo| {
                            repo.list_tree(revision, under, with_trees, with_sizes)
                        });
                        if with_sizes {
                            assert_eq!(routes, [Route::Subprocess(SIZES)], "{at}");
                        } else {
                            all.extend(routes);
                        }
                    }
                }
                no_library(&all, &at);
                if !doubt.is_empty() {
                    assert!(
                        all.iter().all(|r| *r == Route::Subprocess(doubt)),
                        "{at}: {all:?}"
                    );
                }
                // Naming the tree does not read its entries, in Git either.
                let revisions = owned(&[revision]);
                let named = agree(&repo, Expect::Library, |repo| repo.peel(&revisions, true));
                assert_eq!(
                    named,
                    Ok(vec![Some((tree.clone(), "tree".to_owned()))]),
                    "{at}"
                );
            }
        }

        // The well-formed neighbours of the above are read by the library.
        let fine = literal(&repo, "tree", &[a.clone(), b.clone(), sub.clone()].concat());
        let found = agree(&repo, Expect::Library, |repo| {
            repo.tree_entries(&fine, &paths)
        });
        assert_eq!(found.unwrap().len(), 4, "{format}");

        let merge = lab.id("merge");
        let tree = lab.id("tree");
        let blob = lab.id("blob");
        let who = "Lab <lab@example.invalid> 0 +0000";
        let tag =
            |target: &str, kind: &str, rest: &str| format!("object {target}\ntype {kind}\n{rest}");
        let named = format!("tag odd\ntagger {who}\n\nodd\n");
        let commit = |head: &str| format!("{head}author {who}\ncommitter {who}\n\nodd\n");
        let upper = tree.to_ascii_uppercase();
        let objects: [(&str, &str, String); 14] = [
            ("tag-lies-commit", "tag", tag(blob, "commit", &named)),
            ("tag-lies-blob", "tag", tag(merge, "blob", &named)),
            ("tag-lies-tree", "tag", tag(merge, "tree", &named)),
            ("tag-unknown-kind", "tag", tag(merge, "thing", &named)),
            ("tag-no-name", "tag", tag(merge, "commit", "\nodd\n")),
            ("tag-name-unended", "tag", tag(merge, "commit", "tag odd")),
            ("tag-short", "tag", "object ".to_owned()),
            (
                "tag-upper",
                "tag",
                tag(&merge.to_ascii_uppercase(), "commit", &named),
            ),
            ("commit-no-tree", "commit", commit("")),
            ("commit-only-tree", "commit", format!("tree {tree}\n")),
            ("commit-upper", "commit", commit(&format!("tree {upper}\n"))),
            (
                "commit-bad-parent",
                "commit",
                commit(&format!("tree {tree}\nparent {}\n", &merge[1..])),
            ),
            (
                "commit-tree-is-blob",
                "commit",
                commit(&format!("tree {blob}\n")),
            ),
            (
                "commit-tree-is-commit",
                "commit",
                commit(&format!("tree {merge}\n")),
            ),
        ];
        let paths = owned(&["top.txt"]);
        for (name, kind, content) in objects {
            let at = format!("{format} {name}");
            let id = literal(&repo, kind, content.as_bytes());
            let revisions = owned(&[&id]);
            let mut all = Vec::new();
            let ends_itself = name.starts_with("commit-tree-is");
            for to_tree in [false, true] {
                let (_, routes) = same(&repo, &at, |repo| repo.peel(&revisions, to_tree));
                if to_tree || !ends_itself {
                    all.extend(routes);
                }
            }
            let (_, routes) = same(&repo, &at, |repo| repo.tree_entries(&id, &paths));
            all.extend(routes);
            let (_, routes) = same(&repo, &at, |repo| repo.list_tree(&id, &[], true, false));
            all.extend(routes);
            no_library(&all, &at);
            if name.starts_with("tag-lies") {
                let doubt = Route::Subprocess(ODD_OBJECT);
                assert!(all.iter().all(|route| *route == doubt), "{at}: {all:?}");
            }
        }
        // A tag and a commit as Git writes them, with nothing left out.
        let good = literal(&repo, "tag", tag(merge, "commit", &named).as_bytes());
        let revisions = owned(&[&good]);
        let found = agree(&repo, Expect::Library, |repo| repo.peel(&revisions, true));
        assert_eq!(found, Ok(vec![Some((tree.to_owned(), "tree".to_owned()))]));
        let parents = format!("tree {tree}\nparent {merge}\nparent {merge}\n");
        let good = literal(&repo, "commit", commit(&parents).as_bytes());
        let found = agree(&repo, Expect::Library, |repo| {
            repo.tree_entries(&good, &paths)
        });
        assert_eq!(found.unwrap().len(), 1, "{format}");
    }
}

/// The root tree of `main` as a loose file that is cut short, has a byte
/// changed, or is gone.
#[test]
fn a_damaged_tree_object_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let tree = lab.id("tree");
        let merge = lab.id("merge");
        let file = Path::new(".git/objects").join(&tree[..2]).join(&tree[2..]);
        let whole = fs::read(lab.repo.root.join(&file)).unwrap();
        let mut flipped = whole.clone();
        flipped[whole.len() / 2] ^= 0x20;
        let damages = [
            ("cut", Some(&whole[..whole.len() - 3])),
            ("flipped", Some(&flipped[..])),
            ("gone", None),
        ];
        let paths = owned(&["top.txt", "d/file.txt"]);
        let revisions = owned(&[merge]);
        for (name, content) in damages {
            let at = format!("{format} {name}");
            let repo = lab.copy(&format!("damaged-{name}"));
            let path = repo.root.join(&file);
            fs::remove_file(&path).unwrap();
            if let Some(content) = content {
                fs::write(&path, content).unwrap();
            }
            let mut all = Vec::new();
            let (found, routes) = same(&repo, &at, |repo| repo.tree_entries(merge, &paths));
            assert!(found.is_err(), "{at}: {found:?}");
            all.extend(routes);
            let (found, routes) = same(&repo, &at, |repo| repo.blob_ids("HEAD", &paths));
            assert!(found.is_err(), "{at}: {found:?}");
            all.extend(routes);
            for (with_trees, with_sizes) in FLAGS {
                let (found, routes) = same(&repo, &at, |repo| {
                    repo.list_tree(merge, &paths[..1], with_trees, with_sizes)
                });
                assert!(found.is_err(), "{at}: {found:?}");
                all.extend(routes);
            }
            let (found, routes) = same(&repo, &at, |repo| repo.peel(&revisions, true));
            // Git reports a tree that is gone as absent and fails on one
            // it cannot read.
            assert_eq!(found.ok(), (name == "gone").then(|| vec![None]), "{at}");
            all.extend(routes);
            no_library(&all, &at);
            // The commit is whole, and names itself.
            let found = agree(&repo, Expect::Library, |repo| repo.peel(&revisions, false));
            assert_eq!(found.unwrap()[0].as_ref().unwrap().1, "commit", "{at}");
        }
    }
}

#[test]
fn a_tree_deeper_than_the_library_walks_is_left_to_git() {
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let repo = lab.copy("deep");
    let mut tree = git_fed(
        &repo,
        &["mktree"],
        format!("100644 blob {}\tleaf\n", lab.id("blob")).as_bytes(),
    );
    let mut at_256 = String::new();
    for depth in 1..=258 {
        tree = git_fed(
            &repo,
            &["mktree"],
            format!("040000 tree {tree}\td\n").as_bytes(),
        );
        if depth == 256 {
            at_256.clone_from(&tree);
        }
    }
    let none: Vec<String> = Vec::new();
    let listed = agree(&repo, Expect::Library, |repo| {
        repo.list_tree(&at_256, &none, true, false)
    });
    assert_eq!(listed.unwrap().len(), 257);
    let listed = agree(&repo, git_for(DEEP_TREE), |repo| {
        repo.list_tree(&tree, &none, false, false)
    });
    assert_eq!(listed.unwrap().len(), 1);
    let paths = owned(&["d"]);
    let found = agree(&repo, Expect::Library, |repo| {
        repo.existing_paths(&at_256, &paths)
    });
    assert_eq!(found.unwrap().len(), 1);
    let (found, routes) = same(&repo, "deep", |repo| repo.existing_paths(&tree, &paths));
    assert_eq!(found.unwrap().len(), 1);
    assert_eq!(routes[0], Route::Subprocess(DEEP_TREE));
    // An exact entry needs only the trees on the way to it.
    let leaf = owned(&[&format!("{}leaf", "d/".repeat(258))]);
    let found = agree(&repo, Expect::Library, |repo| {
        repo.tree_entries(&tree, &leaf)
    });
    assert_eq!(found.unwrap().len(), 1);
}

/// A small generator of the same numbers on every run.
pub(super) struct Random(pub(super) u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub(super) fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }
}

/// The parts names are made of: letters, characters that mean something in
/// a pattern or sort around the slash, a character outside ASCII, and a
/// byte that is no text.
const PARTS: [&[u8]; 10] = [
    b"a",
    b"b",
    b" ",
    b"*",
    b"-",
    b".",
    b"0",
    b"A",
    "\u{e9}".as_bytes(),
    b"\xff",
];

struct Grower<'a> {
    random: Random,
    repo: &'a GitRepo,
    blobs: Vec<String>,
    commits: Vec<String>,
    /// The paths that are text, with whether each is a directory.
    paths: Vec<(String, bool)>,
}

impl Grower<'_> {
    /// Writes a tree of up to `most` entries; `prefix` is its path, when
    /// that is text.
    fn grow(&mut self, depth: usize, most: usize, prefix: Option<&str>) -> String {
        let mut names = BTreeSet::new();
        let mut listing = Vec::new();
        for _ in 0..self.random.below(most + 1) {
            let mut name = Vec::new();
            for _ in 0..1 + self.random.below(3) {
                name.extend_from_slice(PARTS[self.random.below(PARTS.len())]);
            }
            if name == b"." || name == b".." || !names.insert(name.clone()) {
                continue;
            }
            let path = match (prefix, std::str::from_utf8(&name)) {
                (Some(prefix), Ok(name)) => Some(format!("{prefix}{name}")),
                _ => None,
            };
            let pick = self.random.below(12);
            let (attributes, is_tree) = match pick {
                10 | 11 if depth < 5 => {
                    let below = path.as_ref().map(|path| format!("{path}/"));
                    let tree = self.grow(depth + 1, 8, below.as_deref());
                    (format!("040000 tree {tree}"), true)
                }
                9 => {
                    let commit = &self.commits[self.random.below(self.commits.len())];
                    (format!("160000 commit {commit}"), false)
                }
                _ => {
                    let mode = ["100644", "100755", "100664", "120000"][match pick {
                        6 => 1,
                        7 => 2,
                        8 => 3,
                        _ => 0,
                    }];
                    let blob = &self.blobs[self.random.below(self.blobs.len())];
                    (format!("{mode} blob {blob}"), false)
                }
            };
            if let Some(path) = path {
                self.paths.push((path, is_tree));
            }
            listing.extend_from_slice(attributes.as_bytes());
            listing.push(b'\t');
            listing.extend_from_slice(&name);
            listing.push(0);
        }
        git_fed(self.repo, &["mktree", "-z", "--missing"], &listing)
    }

    /// Some paths the tree has and some it has not, each one Git takes as
    /// it is.
    fn pick(&mut self, count: usize) -> Vec<String> {
        let mut picked = Vec::new();
        for _ in 0..count {
            let known = match self.paths.len() {
                0 => String::from("a"),
                paths => self.paths[self.random.below(paths)].0.clone(),
            };
            let path = match self.random.below(8) {
                0 => format!("{known}x"),
                1 => format!("{known}/a"),
                2 => known.chars().take(1).collect(),
                3 => match known.rsplit_once('/') {
                    Some((directory, _)) => format!("{directory}/zz"),
                    None => "zz".to_owned(),
                },
                4 => known
                    .rsplit_once('/')
                    .map_or(known.clone(), |(directory, _)| directory.to_owned()),
                _ => known,
            };
            let clean = path
                .split('/')
                .all(|component| !matches!(component, "" | "." | ".."));
            if clean {
                picked.push(path);
            }
        }
        picked
    }
}

#[test]
fn random_trees_read_the_same_through_both() {
    if !alone!() {
        return;
    }
    const SEEDS: [u64; 24] = [
        1,
        2,
        3,
        5,
        8,
        13,
        21,
        34,
        55,
        89,
        144,
        233,
        377,
        610,
        987,
        1597,
        2584,
        4181,
        6765,
        10946,
        0x9e37_79b9_7f4a_7c15,
        0xdead_beef,
        0x0123_4567_89ab_cdef,
        u64::MAX,
    ];
    let labs = FORMATS.map(Lab::new);
    let mut stored_modes = BTreeSet::new();
    let mut listed = 0;
    for (index, seed) in SEEDS.into_iter().enumerate() {
        let lab = &labs[index % 2];
        let format = lab.format;
        // Shown when the test fails: the seed to run again.
        eprintln!("seed {seed} ({format})");
        let repo = lab.copy(&format!("random-{index}"));
        let blobs = (0..4)
            .map(|size| {
                write_blob(
                    &repo,
                    format!("blob {seed} {size}\n").repeat(size).as_bytes(),
                )
            })
            .collect();
        let mut grower = Grower {
            random: Random(seed),
            repo: &repo,
            blobs,
            commits: vec![lab.id("first").to_owned(), absent(lab.id("first"))],
            paths: Vec::new(),
        };
        let tree = grower.grow(0, 40, Some(""));
        let commit = commit_of(&repo, &tree);
        let raw = repo.run_bytes(["cat-file", "tree", &tree], None).unwrap();
        for mode in ["100664 ", "160000 ", "120000 ", "40000 ", "100755 "] {
            if raw.stdout.windows(mode.len()).any(|w| w == mode.as_bytes()) {
                stored_modes.insert(mode);
            }
        }
        let library = Expect::Library;
        let at = format!("seed {seed} ({format})");
        let mut sets = vec![Vec::new()];
        for count in [1, 3, 6] {
            sets.push(grower.pick(count));
        }
        for under in &sets {
            for (with_trees, with_sizes) in FLAGS {
                for revision in [&commit, &tree] {
                    let records = agree(&repo, lister(library, with_sizes), |repo| {
                        repo.list_tree(revision, under, with_trees, with_sizes)
                    });
                    listed += records
                        .unwrap_or_else(|error| panic!("{at}: {error}"))
                        .len();
                }
            }
        }
        let paths = grower.pick(40);
        let entries = agree(&repo, library, |repo| repo.tree_entries(&commit, &paths));
        let entries = entries.unwrap_or_else(|error| panic!("{at}: {error}"));
        let ids = agree(&repo, library, |repo| repo.blob_ids(&commit, &paths));
        let ids = ids.unwrap_or_else(|error| panic!("{at}: {error}"));
        for (path, id) in &ids {
            let entry = entries.get(path).filter(|entry| entry.kind == "blob");
            assert_eq!(id.as_ref(), entry.map(|entry| &entry.oid), "{at} {path:?}");
        }
        for (path, is_tree) in &grower.paths {
            if let Some(entry) = entries.get(path) {
                assert_eq!(entry.kind == "tree", *is_tree, "{at} {path:?}");
            }
        }
        assert!(has(&repo, &tree), "{at}");
    }
    assert_eq!(stored_modes.len(), 5, "{stored_modes:?}");
    assert!(listed > 2000, "{listed}");
}

/// Every object and ref is written by a `git` process after the handle
/// exists, and the next read has to see it.
#[test]
fn tree_reads_see_what_git_wrote_since() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let repo = lab.copy("fresh-trees");
        let library = Expect::Library;
        let none: Vec<String> = Vec::new();
        let list = |revision: &str, step: &str| {
            let listed = agree(&repo, library, |repo| {
                repo.list_tree(revision, &none, true, false)
            });
            listed.unwrap_or_else(|error| panic!("{format} {step}: {error}"))
        };
        let merge = lab.id("merge");
        let before = list(merge, "at the start");
        assert_eq!(before, list("HEAD", "at the start"));

        let blob = write_blob(&repo, b"written after the first listing\n");
        let fresh = format!("100644 blob {blob}");
        let tree = extended(&lab, &repo, &[(&fresh, &b"fresh.txt"[..])]);
        let commit = git_fed(
            &repo,
            &["commit-tree", &tree, "-p", merge, "-m", "fresh"],
            b"",
        );
        let after = list(&commit, "new commit");
        let added = after.iter().find(|record| record.path == b"fresh.txt");
        assert_eq!(added.unwrap().oid, blob, "{format}");
        assert_eq!(after.len(), before.len() + 1, "{format}");
        let peeled = agree(&repo, library, |repo| {
            repo.peel(std::slice::from_ref(&commit), true)
        });
        assert_eq!(peeled, Ok(vec![Some((tree.clone(), "tree".to_owned()))]));

        // `HEAD` still names the old commit, and then the new one.
        let entry = |revision: &str| {
            agree(&repo, library, |repo| {
                repo.tree_entry(revision, "fresh.txt")
            })
            .unwrap()
        };
        assert_eq!(entry("HEAD"), None, "{format}");
        git(&repo, ["update-ref", "refs/heads/main", &commit]);
        assert_eq!(entry("HEAD").unwrap().oid, blob, "{format}");
        assert_eq!(entry("refs/heads/main").unwrap().oid, blob, "{format}");
        assert_eq!(list("HEAD", "moved ref"), after, "{format}");
        let text = agree(&repo, library, |repo| {
            repo.file_text_at("HEAD", "fresh.txt")
        });
        let content = "written after the first listing\n".to_owned();
        assert_eq!(text, Ok(Some(content)), "{format}");

        git(&repo, ["repack", "-a", "-d", "-q"]);
        assert_eq!(list(&commit, "repacked"), after, "{format}");
        git(&repo, ["pack-refs", "--all", "--prune"]);
        git(&repo, ["gc", "-q", "--prune=now"]);
        assert!(!repo.root.join(".git/refs/heads/main").exists());
        assert_eq!(list("HEAD", "collected"), after, "{format}");
        assert_eq!(list(merge, "collected"), before, "{format}");
        assert_eq!(entry("refs/heads/main").unwrap().oid, blob, "{format}");
        let paths = owned(&["fresh.txt", "top.txt"]);
        let shown = agree(&repo, library, |repo| repo.show_files("HEAD", &paths));
        assert_eq!(shown.unwrap().len(), 2, "{format}");
    }
}
