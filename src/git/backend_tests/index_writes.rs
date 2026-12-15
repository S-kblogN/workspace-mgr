//! The index files the program writes, against those `git` writes from the
//! same start: a tree read into an index, entries put in and taken out,
//! trees written with the cache of trees, an index reset to a tree in whole
//! or in part. And what `git diff --cached` finds between a tree and an
//! index: the paths that changed, the paths a change adds once renames are
//! found, and the report of `--check`.

use std::time::{Duration, SystemTime};

use super::generated::{self, seeds};
use super::trees::Random;
use super::written::{Form, Twin};
use super::*;
use crate::process::run_bytes;

/// The private index the steps work on.
pub(super) const PRIVATE: &str = ".git/private-index";
/// An index with unresolved paths.
const UNMERGED: &str = ".git/unmerged-index";

pub(super) fn hash_size(format: &str) -> usize {
    if format == "sha1" { 20 } else { 32 }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `decode_varint`: the number and how many bytes it took.
fn varint(bytes: &[u8]) -> (usize, usize) {
    let mut at = 0;
    let mut byte = bytes[at];
    at += 1;
    let mut value = usize::from(byte & 127);
    while byte & 128 != 0 {
        value += 1;
        byte = bytes[at];
        at += 1;
        value = (value << 7) + usize::from(byte & 127);
    }
    (value, at)
}

/// An index file read back field by field, so that a difference can be
/// read: the version, each entry with its stat data, and each extension,
/// the cache of trees node by node.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::git) struct Decoded {
    version: u32,
    pub(super) entries: Vec<String>,
    pub(super) extensions: Vec<String>,
}

pub(super) fn decoded(bytes: &[u8], hash: usize) -> Decoded {
    let number = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let half = |at: usize| u16::from_be_bytes(bytes[at..at + 2].try_into().unwrap());
    assert_eq!(&bytes[..4], b"DIRC");
    let version = number(4);
    let mut at = 12;
    let mut entries = Vec::new();
    let mut previous: Vec<u8> = Vec::new();
    for _ in 0..number(8) {
        let start = at;
        let stat: Vec<String> = (0..10)
            .map(|field| number(at + field * 4).to_string())
            .collect();
        at += 40;
        let id = hex(&bytes[at..at + hash]);
        at += hash;
        let flags = half(at);
        at += 2;
        let mut extended = 0;
        if flags & 0x4000 != 0 {
            extended = half(at);
            at += 2;
        }
        let path = if version == 4 {
            let (strip, used) = varint(&bytes[at..]);
            at += used;
            let end = at + bytes[at..].iter().position(|byte| *byte == 0).unwrap();
            let mut path = previous[..previous.len() - strip].to_vec();
            path.extend_from_slice(&bytes[at..end]);
            at = end + 1;
            path
        } else {
            let end = at + bytes[at..].iter().position(|byte| *byte == 0).unwrap();
            let path = bytes[at..end].to_vec();
            at = start + ((end - start + 8) & !7);
            path
        };
        entries.push(format!(
            "{} {id} {flags:04x} {extended:04x} {:?}",
            stat.join(","),
            String::from_utf8_lossy(&path)
        ));
        previous = path;
    }
    let mut extensions = Vec::new();
    while at + hash < bytes.len() {
        let signature = String::from_utf8_lossy(&bytes[at..at + 4]).into_owned();
        let size = number(at + 4) as usize;
        let data = &bytes[at + 8..at + 8 + size];
        at += 8 + size;
        extensions.push(match signature.as_str() {
            "TREE" => format!("TREE {}", cache_tree(data, hash)),
            _ => format!("{signature} {}", hex(data)),
        });
    }
    Decoded {
        version,
        entries,
        extensions,
    }
}

fn cache_tree(mut data: &[u8], hash: usize) -> String {
    let mut nodes = Vec::new();
    while !data.is_empty() {
        let nul = data.iter().position(|byte| *byte == 0).unwrap();
        let name = String::from_utf8_lossy(&data[..nul]).into_owned();
        data = &data[nul + 1..];
        let line = data.iter().position(|byte| *byte == b'\n').unwrap();
        let counts = String::from_utf8_lossy(&data[..line]).into_owned();
        data = &data[line + 1..];
        let count: i64 = counts.split(' ').next().unwrap().parse().unwrap();
        let mut id = "-".to_owned();
        if count >= 0 {
            id = hex(&data[..hash]);
            data = &data[hash..];
        }
        nodes.push(format!("[{name}] {counts} {id}"));
    }
    nodes.join("; ")
}

/// Runs `git` with the index file `index`.
pub(super) fn indexed(repo: &GitRepo, index: &Path, args: &[&str], input: &[u8]) -> String {
    let environment = BTreeMap::from([("GIT_INDEX_FILE".to_owned(), text(index).to_owned())]);
    let output = run_bytes("git", args, &repo.root, &environment, Some(input), true).unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Two trees and their commits, `main` at the first, and the blobs they are
/// made of; nothing is checked out.
struct Fixture {
    directory: tempfile::TempDir,
    format: &'static str,
    repo: GitRepo,
    base: String,
    next: String,
    blobs: BTreeMap<&'static str, String>,
}

const CONTENTS: [(&str, &[u8]); 13] = [
    ("a", b"a\n"),
    ("a2", b"a, again\n"),
    ("nested", b"nested\n"),
    ("deeper", b"deeper\n"),
    ("sibling", b"sibling\n"),
    ("script", b"#!/bin/sh\n"),
    ("target", b"d/f.txt"),
    ("target2", b"a.txt"),
    ("space", b"space\n"),
    ("x", b"x\n"),
    ("new", b"new\n"),
    ("e", b"e as a file\n"),
    ("only", b"only\n"),
];

impl Fixture {
    fn new(format: &'static str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let repo = init(
            &directory.path().canonicalize().unwrap().join("source"),
            format,
        );
        let mut blobs = BTreeMap::new();
        for (name, content) in CONTENTS {
            let write = ["hash-object", "-w", "--no-filters", "--stdin"];
            blobs.insert(name, git_fed(&repo, &write, content));
        }
        let mut fixture = Self {
            directory,
            format,
            repo,
            base: String::new(),
            next: String::new(),
            blobs,
        };
        let base = fixture.tree(&[
            ("100644", "a", "a.txt"),
            ("100644", "nested", "d/f.txt"),
            ("100644", "deeper", "d/sub/g.txt"),
            ("100644", "sibling", "d2/h.txt"),
            ("100755", "script", "run.sh"),
            ("120000", "target", "link"),
            ("160000", "x", "mod"),
            ("100644", "space", "with space.txt"),
            ("100644", "x", "e/x"),
            ("100644", "x", "e-x"),
            ("100644", "x", "e.x"),
            ("100644", "x", "e0"),
        ]);
        let next = fixture.tree(&[
            ("100644", "a2", "a.txt"),
            ("100755", "deeper", "d/sub/g.txt"),
            ("100644", "new", "d/new.txt"),
            ("100644", "sibling", "d2/h.txt"),
            ("100755", "script", "run.sh"),
            ("120000", "target2", "link"),
            ("160000", "new", "mod"),
            ("100644", "space", "with space.txt"),
            ("100644", "e", "e"),
            ("100644", "x", "e-x"),
            ("100644", "x", "e.x"),
            ("100644", "x", "e0"),
            ("100644", "new", "z.txt"),
        ]);
        let repo = &fixture.repo;
        fixture.base = git_fed(repo, &["commit-tree", &base, "-m", "base"], b"");
        fixture.next = git_fed(
            repo,
            &["commit-tree", &next, "-p", &fixture.base, "-m", "next"],
            b"",
        );
        git(repo, ["update-ref", "refs/heads/main", &fixture.base]);
        fixture
    }

    fn tree(&self, entries: &[(&str, &str, &str)]) -> String {
        let index = self.repo.root.join(".git/fixture-index");
        let mut input = String::new();
        for (mode, blob, path) in entries {
            input += &format!("{mode} {}\t{path}\n", self.blobs[blob]);
        }
        indexed(
            &self.repo,
            &index,
            &["update-index", "--index-info"],
            input.as_bytes(),
        );
        let tree = indexed(&self.repo, &index, &["write-tree"], b"");
        fs::remove_file(&index).unwrap();
        tree
    }

    fn blob(&self, name: &str) -> &'static str {
        self.blobs[name].clone().leak()
    }

    fn base(&self) -> &'static str {
        self.base.clone().leak()
    }

    fn next(&self) -> &'static str {
        self.next.clone().leak()
    }

    /// Runs `git` in the source with the index file `index`.
    fn indexed(&self, index: &str, args: &[&str], input: &[u8]) -> String {
        indexed(&self.repo, &self.repo.root.join(index), args, input)
    }

    /// A file of the work tree with the content of a blob, dated long ago so
    /// that no entry made from it is racily clean.
    fn file(&self, path: &str, blob: &str) {
        let content = CONTENTS.iter().find(|(name, _)| *name == blob).unwrap().1;
        let file = self.repo.root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, content).unwrap();
        let long_ago = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let handle = fs::File::options().write(true).open(&file).unwrap();
        handle.set_modified(long_ago).unwrap();
    }
}

type Step<'s> = (String, Box<dyn Fn(&dyn Queries) -> Result<String> + 's>);

fn step<'s>(name: &str, run: impl Fn(&dyn Queries) -> Result<String> + 's) -> Step<'s> {
    (name.to_owned(), Box::new(run))
}

fn done(_: ()) -> String {
    String::new()
}

/// A setting written on each side before the steps that follow it, which
/// the two do not compare.
fn setting<'s>(key: &'s str, value: &'s str) -> Step<'s> {
    step(&format!("git config {key} {value}"), move |side| {
        GitRepo::at(side.root()).run(["config", key, value])?;
        Ok(String::new())
    })
}

fn owned(pathspecs: &[&str]) -> Vec<String> {
    pathspecs
        .iter()
        .map(|pathspec| (*pathspec).to_owned())
        .collect()
}

/// Runs the steps in order on the two sides of a twin of the source, `git`
/// on one and the program on the other: each step has to give the same
/// answer, or fail on both, and leave the same index files, byte for byte.
fn alike(fixture: &Fixture, case: &str, steps: &[Step<'_>]) {
    let twin = Twin::copy(
        &fixture.repo.root,
        &fixture.directory.path().join(case),
        Form::Loose,
    );
    for (name, run) in steps {
        let answer = |result: Result<String>| result.map_err(|error| untraced(&error.to_string()));
        let by_library = answer(run(&twin.library));
        let by_git = answer(run(&Oracle(&twin.git)));
        if by_library.is_ok() || by_git.is_ok() {
            assert_eq!(by_library, by_git, "{} {case}: {name}", fixture.format);
        }
        same_indexes(&twin, fixture.format, &format!("{case}: {name}"));
    }
}

/// The two sides' index files: the same fields, and the same bytes where
/// `git` wrote no untracked cache, which names the place of its work tree
/// and which the program does not write, and with the checksum the program
/// writes where `git` left zeros under `index.skipHash`.
pub(super) fn same_indexes(twin: &Twin, format: &str, at: &str) {
    for name in [".git/index", PRIVATE, UNMERGED] {
        let read = |repo: &GitRepo| fs::read(repo.root.join(name)).ok();
        let (mut by_git, by_library) = (read(&twin.git), read(&twin.library));
        if let (Some(by_git), Some(by_library)) = (&mut by_git, &by_library) {
            let at = by_git.len().saturating_sub(hash_size(format));
            if by_git.len() == by_library.len() && by_git[at..].iter().all(|byte| *byte == 0) {
                by_git[at..].copy_from_slice(&by_library[at..]);
            }
        }
        let decode = |bytes: &Option<Vec<u8>>| {
            bytes.as_deref().map(|bytes| {
                let mut decoded = decoded(bytes, hash_size(format));
                decoded
                    .extensions
                    .retain(|extension| !extension.starts_with("UNTR "));
                decoded
            })
        };
        assert_eq!(
            decode(&by_library),
            decode(&by_git),
            "{format} {name} after {at}"
        );
        let cached = by_git.as_deref().is_some_and(|bytes| {
            decoded(bytes, hash_size(format))
                .extensions
                .iter()
                .any(|extension| extension.starts_with("UNTR "))
        });
        assert!(
            cached || by_library == by_git,
            "{format} {name} after {at}: other bytes"
        );
        let lock = |repo: &GitRepo| repo.root.join(format!("{name}.lock")).exists();
        assert!(!lock(&twin.library), "{format} {name}.lock after {at}");
    }
}

/// What a private index goes through: a tree read into it, entries put in
/// and taken out, trees written from it, another tree read over it.
fn lifecycle(fixture: &Fixture, prefix: Vec<Step<'static>>) -> Vec<Step<'static>> {
    let index = Path::new(PRIVATE);
    let (base, next) = (fixture.base(), fixture.next());
    let (x, new, a, target) = (
        fixture.blob("x"),
        fixture.blob("new"),
        fixture.blob("a"),
        fixture.blob("target2"),
    );
    let mut steps = prefix;
    steps.extend([
        step("read-tree", move |side| {
            side.read_tree_into(index, base).map(done)
        }),
        step("add a new file", move |side| {
            side.stage_entry(index, "100644", x, "new/file.txt")
                .map(done)
        }),
        step("change a mode", move |side| {
            side.stage_entry(index, "100755", a, "a.txt").map(done)
        }),
        step("remove", move |side| {
            side.unstage(index, &["d/f.txt", "absent"]).map(done)
        }),
        step("write-tree", move |side| side.write_tree(index)),
        step("add a link", move |side| {
            side.stage_entry(index, "120000", target, "link2").map(done)
        }),
        step("write-tree again", move |side| side.write_tree(index)),
        step("write-tree once more", move |side| side.write_tree(index)),
        step("add a submodule", move |side| {
            side.stage_entry(index, "160000", new, "sub/mod").map(done)
        }),
        step("remove what is absent", move |side| {
            side.unstage(index, &["nothing"]).map(done)
        }),
        step("write-tree at last", move |side| side.write_tree(index)),
        step("remove a directory", move |side| {
            side.unstage(index, &["d2"]).map(done)
        }),
        step("write-tree without it", move |side| side.write_tree(index)),
        step("read-tree over it", move |side| {
            side.read_tree_into(index, next).map(done)
        }),
        step("write-tree of the read tree", move |side| {
            side.write_tree(index)
        }),
    ]);
    steps
}

/// A tree read into a private index, entries put in and taken out, and
/// trees written from it, with the cache of trees kept as `git` keeps it.
#[test]
fn private_indexes_are_written_as_git_writes_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let fixture = Fixture::new(format);
        let index = Path::new(PRIVATE);
        let base = fixture.base();
        let x = fixture.blob("x");
        alike(&fixture, "lifecycle", &lifecycle(&fixture, Vec::new()));
        for (case, key, value) in [
            ("version-4", "index.version", "4"),
            ("version-2", "index.version", "2"),
            ("many-files", "feature.manyFiles", "true"),
        ] {
            alike(
                &fixture,
                case,
                &lifecycle(&fixture, vec![setting(key, value)]),
            );
        }
        alike(
            &fixture,
            "from-nothing",
            &[
                step("add to no index", move |side| {
                    side.stage_entry(index, "100644", x, "x/y/z.txt").map(done)
                }),
                step("a file where a directory is", move |side| {
                    side.stage_entry(index, "100644", x, "x/y").map(done)
                }),
                step("a directory where a file is", move |side| {
                    side.stage_entry(index, "100644", x, "x/y/z.txt/w")
                        .map(done)
                }),
                step("write-tree", move |side| side.write_tree(index)),
                step("remove the only file", move |side| {
                    side.unstage(index, &["x/y/z.txt"]).map(done)
                }),
                step("write-tree of nothing", move |side| side.write_tree(index)),
            ],
        );
        alike(
            &fixture,
            "files-and-directories",
            &[
                step("read-tree", move |side| {
                    side.read_tree_into(index, base).map(done)
                }),
                step("below a file", move |side| {
                    side.stage_entry(index, "100644", x, "a.txt/inner")
                        .map(done)
                }),
                step("over a directory", move |side| {
                    side.stage_entry(index, "100644", x, "e").map(done)
                }),
                step("beside a directory", move |side| {
                    side.stage_entry(index, "100644", x, "e-y").map(done)
                }),
                step("write-tree", move |side| side.write_tree(index)),
                step("a missing object", move |side| {
                    let missing = "1".repeat(x.len());
                    side.stage_entry(index, "100644", &missing, "gone.txt")
                        .map(done)
                }),
                step("write-tree of a missing object", move |side| {
                    side.write_tree(index)
                }),
            ],
        );
    }
}

/// Unresolved paths: listed once, refused by `write-tree`, replaced by an
/// entry put in or by a tree.
#[test]
fn unresolved_paths_are_staged_as_git_stages_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let fixture = Fixture::new(format);
        fixture.indexed(UNMERGED, &["read-tree", &fixture.base], b"");
        let zero = "0".repeat(fixture.blob("a").len());
        let stages = format!(
            "0 {zero}\ta.txt\n100644 {} 1\ta.txt\n100644 {} 2\ta.txt\n100755 {} 3\ta.txt\n\
             100644 {} 2\tonly.txt\n100644 {} 3\tonly.txt\n",
            fixture.blob("a"),
            fixture.blob("a2"),
            fixture.blob("x"),
            fixture.blob("only"),
            fixture.blob("new"),
        );
        fixture.indexed(
            UNMERGED,
            &["update-index", "--index-info"],
            stages.as_bytes(),
        );
        let index = Path::new(UNMERGED);
        let (base, next) = (fixture.base(), fixture.next());
        let x = fixture.blob("x");
        let listed = move |side: &dyn Queries, base: Option<&str>, pathspecs: &[&str]| {
            let paths = side.staged_changes(Some(index), base, &owned(pathspecs))?;
            Ok(format!("{paths:?}"))
        };
        alike(
            &fixture,
            "unresolved",
            &[
                step("listed against the base", move |side| {
                    listed(side, Some(base), &[])
                }),
                step("listed against the next", move |side| {
                    listed(side, Some(next), &["*.txt"])
                }),
                step("listed against HEAD", move |side| {
                    listed(side, None, &["a.txt"])
                }),
                step("checked", move |side| side.staged_check(index, base)),
                step("added", move |side| {
                    Ok(format!("{:?}", side.added_paths(index, base)?))
                }),
                step("write-tree", move |side| side.write_tree(index)),
                step("restored from a tree without it", move |side| {
                    side.restore_staged(index, next, &owned(&["only.txt"]))
                        .map(done)
                }),
                step("restored from a tree with it", move |side| {
                    side.restore_staged(index, next, &owned(&["a.txt"]))
                        .map(done)
                }),
                step("still unresolved", move |side| side.write_tree(index)),
                step("put in over the stages", move |side| {
                    side.stage_entry(index, "100644", x, "only.txt").map(done)
                }),
                step("write-tree when resolved", move |side| {
                    side.write_tree(index)
                }),
            ],
        );
        // The checkout's index unresolved, reset in part.
        let root = &fixture.repo.root;
        fs::copy(root.join(UNMERGED), root.join(".git/index")).unwrap();
        alike(
            &fixture,
            "unresolved-reset",
            &[
                step("reset over the stages", move |side| {
                    side.reset_paths(base, &owned(&["a.txt", "only.txt"]))
                        .map(done)
                }),
                step("listed", move |side| {
                    Ok(format!("{:?}", side.staged_changes(None, Some(base), &[])?))
                }),
            ],
        );
    }
}

/// The checkout's index read again from a tree: an entry that stays keeps
/// its stat data, a changed one has none.
#[test]
fn indexes_are_reset_as_git_resets_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let fixture = Fixture::new(format);
        git(&fixture.repo, ["read-tree", &fixture.base]);
        fixture.file("a.txt", "a");
        fixture.file("with space.txt", "space");
        git(&fixture.repo, ["add", "a.txt", "with space.txt"]);
        let (base, next) = (fixture.base(), fixture.next());
        alike(
            &fixture,
            "whole",
            &[
                step("reset to the next", move |side| {
                    side.reset_index(next).map(done)
                }),
                step("listed", move |side| {
                    Ok(format!("{:?}", side.staged_changes(None, Some(next), &[])?))
                }),
                step("reset to the base", move |side| {
                    side.reset_index(base).map(done)
                }),
                step("reset to the base again", move |side| {
                    side.reset_index(base).map(done)
                }),
            ],
        );
    }
}

/// `git diff --cached` passes over a directory for which the cache of trees
/// of the index holds the tree it is compared with, without a look at the
/// entries below it. An entry changed where the cache does not know of it,
/// which no `git` command leaves but a file written by another tool may, is
/// therefore not listed below such a directory, and is listed at the top.
#[test]
fn a_directory_the_cache_of_trees_holds_is_passed_over_as_git_does() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let fixture = Fixture::new(format);
        let twin = Twin::copy(
            &fixture.repo.root,
            &fixture.directory.path().join("cached"),
            Form::Loose,
        );
        let (base, x) = (fixture.base(), fixture.blob("x"));
        let private = Path::new(PRIVATE);
        let x_id = (0..x.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&x[at..at + 2], 16).unwrap())
            .collect::<Vec<u8>>();
        for repo in twin.both() {
            let file = repo.root.join(PRIVATE);
            indexed(repo, &file, &["read-tree", base], b"");
            let mut bytes = fs::read(&file).unwrap();
            for path in ["a.txt", "d/f.txt", "d/sub/g.txt"] {
                let mut name = path.as_bytes().to_vec();
                name.push(0);
                let at = bytes
                    .windows(name.len())
                    .position(|window| window == name.as_slice())
                    .unwrap();
                // The ID comes before the flags of two bytes, which come
                // before the path in an index of version 2.
                let id = at - 2 - hash_size(format);
                bytes[id..id + x_id.len()].copy_from_slice(&x_id);
            }
            // Another checksum, which no reader checks, for another file.
            let last = bytes.len() - 1;
            bytes[last] ^= 1;
            fs::write(&file, bytes).unwrap();
        }
        let steps: [Step<'_>; 4] = [
            step("listed", move |side| {
                Ok(format!(
                    "{:?}",
                    side.staged_changes(Some(private), Some(base), &[])?
                ))
            }),
            step("listed below the directory", move |side| {
                let pathspecs = owned(&["d"]);
                let changes = side.staged_changes(Some(private), Some(base), &pathspecs)?;
                Ok(format!("{changes:?}"))
            }),
            step("added", move |side| {
                Ok(format!("{:?}", side.added_paths(private, base)?))
            }),
            step("checked", move |side| side.staged_check(private, base)),
        ];
        for (name, run) in &steps {
            let answer =
                |result: Result<String>| result.map_err(|error| untraced(&error.to_string()));
            let by_library = answer(run(&twin.library));
            let by_git = answer(run(&Oracle(&twin.git)));
            assert_eq!(by_library, by_git, "{format} {name}");
        }
        let listed = twin
            .library
            .staged_changes(Some(private), Some(base), &[])
            .unwrap();
        assert_eq!(listed, [b"a.txt".to_vec()], "{format}");
    }
}

/// An index whose lock file another process holds: `git read-tree`, `git
/// write-tree`, `git reset` and `git update-index` stop where they would
/// write it, and `git update-index` passes where nothing changes. The lock
/// file stays, and so does the index.
#[test]
fn a_locked_index_is_written_as_git_writes_it() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let fixture = Fixture::new(format);
        let twin = Twin::copy(
            &fixture.repo.root,
            &fixture.directory.path().join("locked"),
            Form::Loose,
        );
        let (base, next, x) = (fixture.base(), fixture.next(), fixture.blob("x"));
        let private = Path::new(PRIVATE);
        let plain = Path::new(".git/plain-index");
        for repo in twin.both() {
            git(repo, ["read-tree", base]);
            repo.read_tree_into(private, base).unwrap();
            // An index without a cache of trees.
            repo.stage_entry(plain, "100644", x, "x.txt").unwrap();
        }
        let steps: [Step<'_>; 9] = [
            step("read-tree", move |side| {
                side.read_tree_into(private, next).map(done)
            }),
            step("write-tree", move |side| side.write_tree(private)),
            step("add", move |side| {
                side.stage_entry(private, "100644", x, "new.txt").map(done)
            }),
            step(
                "remove what is absent beside a cache of trees",
                move |side| side.unstage(private, &["absent"]).map(done),
            ),
            step("remove what is absent", move |side| {
                side.unstage(plain, &["absent"]).map(done)
            }),
            step("remove", move |side| {
                side.unstage(plain, &["x.txt"]).map(done)
            }),
            step("write-tree without a cache of trees", move |side| {
                side.write_tree(plain)
            }),
            step("reset the index", move |side| {
                side.reset_index(next).map(done)
            }),
            step("reset paths", move |side| {
                side.reset_paths(next, &owned(&["d"])).map(done)
            }),
        ];
        let files = [".git/index", PRIVATE, ".git/plain-index"];
        for repo in twin.both() {
            for file in files {
                fs::write(repo.root.join(format!("{file}.lock")), "").unwrap();
            }
        }
        let read = |repo: &GitRepo| files.map(|file| fs::read(repo.root.join(file)).unwrap());
        let before = twin.both().map(read);
        for (name, run) in &steps {
            let answer =
                |result: Result<String>| result.map_err(|error| untraced(&error.to_string()));
            let by_library = answer(run(&twin.library));
            let by_git = answer(run(&Oracle(&twin.git)));
            assert_eq!(
                by_library.is_ok(),
                by_git.is_ok(),
                "{format} {name}: {by_library:?} {by_git:?}"
            );
            if let (Ok(by_library), Ok(by_git)) = (&by_library, &by_git) {
                assert_eq!(by_library, by_git, "{format} {name}");
            }
            if let Err(error) = &by_library {
                assert!(
                    error.contains("Unable to create '"),
                    "{format} {name}: {error}"
                );
            }
            for (repo, before) in twin.both().into_iter().zip(&before) {
                assert_eq!(&read(repo), before, "{format} {name}");
                for file in files {
                    let lock = repo.root.join(format!("{file}.lock"));
                    assert!(lock.is_file(), "{format} {name}: {file}.lock");
                }
            }
        }
    }
}

/// Paths of an index made the tree's, by `git reset` and by `git restore
/// --staged`, which also fails for a pathspec that selects nothing.
#[test]
fn paths_are_reset_as_git_resets_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let fixture = Fixture::new(format);
        git(&fixture.repo, ["read-tree", &fixture.base]);
        fixture.indexed(PRIVATE, &["read-tree", &fixture.base], b"");
        let index = Path::new(PRIVATE);
        let (base, next) = (fixture.base(), fixture.next());
        let reset = |tree: &str, pathspecs: &'static [&'static str]| {
            let tree = if tree == "base" { base } else { next };
            step(&format!("reset {pathspecs:?}"), move |side| {
                side.reset_paths(tree, &owned(pathspecs)).map(done)
            })
        };
        let restore = |tree: &str, pathspecs: &'static [&'static str]| {
            let tree = if tree == "base" { base } else { next };
            step(&format!("restore {pathspecs:?}"), move |side| {
                side.restore_staged(index, tree, &owned(pathspecs))
                    .map(done)
            })
        };
        let listed = move |side: &dyn Queries| {
            let real = side.staged_changes(None, Some(next), &[])?;
            let private = side.staged_changes(Some(index), Some(next), &[])?;
            Ok(format!("{real:?} {private:?}"))
        };
        alike(
            &fixture,
            "reset-d",
            &[reset("next", &["d"]), step("listed", listed)],
        );
        alike(
            &fixture,
            "reset-txt",
            &[reset("next", &["*.txt"]), step("listed", listed)],
        );
        alike(&fixture, "reset-absent", &[reset("base", &["absent"])]);
        alike(
            &fixture,
            "reset-exclude",
            &[reset("next", &[":(exclude)d", "."]), step("listed", listed)],
        );
        alike(
            &fixture,
            "reset-swap",
            &[
                reset("next", &["e"]),
                reset("base", &["e"]),
                reset("next", &["e", "e-x"]),
            ],
        );
        alike(
            &fixture,
            "reset-all",
            &[reset("next", &["."]), step("listed", listed)],
        );
        alike(
            &fixture,
            "restore-d",
            &[restore("next", &["d"]), step("listed", listed)],
        );
        alike(
            &fixture,
            "restore-absent",
            &[
                restore("next", &["absent"]),
                restore("next", &["a.txt", "absent"]),
            ],
        );
        alike(
            &fixture,
            "restore-swap",
            &[restore("next", &["e"]), restore("base", &["e", "e-x"])],
        );
        alike(
            &fixture,
            "restore-all",
            &[restore("next", &["."]), step("listed", listed)],
        );
        alike(
            &fixture,
            "restore-links",
            &[restore("next", &["mod", "link"]), step("listed", listed)],
        );
    }
}

/// The paths `git diff --cached` lists: against `HEAD` or a tree, for the
/// checkout's index or a private one, with an entry added with intent to
/// add, among pathspecs.
#[test]
fn staged_changes_are_listed_as_git_lists_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let fixture = Fixture::new(format);
        git(&fixture.repo, ["read-tree", &fixture.next]);
        fixture.indexed(PRIVATE, &["read-tree", &fixture.base], b"");
        fixture.file("ita.txt", "new");
        fixture.file("with space.txt", "space");
        let private = fixture.repo.root.join(PRIVATE);
        let add = |args: &[&str]| indexed(&fixture.repo, &private, args, b"");
        add(&["update-index", "--force-remove", "with space.txt"]);
        add(&["add", "-N", "ita.txt", "with space.txt"]);
        let index = Path::new(PRIVATE);
        let pathspecs: [&[&str]; 9] = [
            &[],
            &["d"],
            &["*.txt"],
            &[":(exclude)d", "."],
            &["e"],
            &["absent"],
            &["mod"],
            &["ita.txt"],
            &[":(icase)A.TXT"],
        ];
        for pathspecs in pathspecs {
            for (index, base) in [
                (None, None),
                (None, Some(fixture.base.as_str())),
                (Some(index), Some(fixture.next.as_str())),
                (Some(index), None),
            ] {
                agree(&fixture.repo, Expect::Same, |side| {
                    side.staged_changes(index, base, &owned(pathspecs))
                })
                .unwrap();
            }
        }
    }
}

/// A repository whose private index is filled anew for each case: files of
/// the work tree, a base tree and the index, and settings of the case on
/// top of the fixed ones.
pub(super) struct Bench<'d> {
    pub(super) repo: GitRepo,
    store: generated::Store<'d>,
    settled: String,
}

impl<'d> Bench<'d> {
    pub(super) fn new(repo: &'d GitRepo) -> Self {
        let settled = fs::read_to_string(repo.root.join(".git/config")).unwrap();
        Self {
            repo: GitRepo::at(&repo.root),
            store: generated::Store::new(repo),
            settled,
        }
    }

    /// Writes `files` as an index at `index` and gives the ids of their
    /// blobs: a mode, a path and the content of each.
    pub(super) fn staged(&mut self, index: &str, files: &[(&str, Vec<u8>, Vec<u8>)]) {
        // A submodule names a commit that need not be stored: its content
        // is the id.
        let bodies: Vec<Vec<u8>> = files
            .iter()
            .filter(|(mode, ..)| *mode != "160000")
            .map(|(_, _, content)| content.clone())
            .collect();
        let mut ids = self.store.objects("blob", &bodies).into_iter();
        let ids = files.iter().map(|(mode, _, content)| match *mode {
            "160000" => String::from_utf8(content.clone()).unwrap(),
            _ => ids.next().unwrap(),
        });
        let mut input = Vec::new();
        for ((mode, path, _), id) in files.iter().zip(ids) {
            input.extend_from_slice(format!("{mode} {id}\t").as_bytes());
            input.extend_from_slice(path);
            input.push(0);
        }
        let file = self.repo.root.join(index);
        let _ = fs::remove_file(&file);
        indexed(
            &self.repo,
            &file,
            &["update-index", "-z", "--index-info"],
            &input,
        );
    }

    /// The tree of `files`.
    pub(super) fn tree(&mut self, files: &[(&str, Vec<u8>, Vec<u8>)]) -> String {
        self.staged(".git/tree-index", files);
        let file = self.repo.root.join(".git/tree-index");
        let tree = indexed(&self.repo, &file, &["write-tree"], b"");
        fs::remove_file(file).unwrap();
        tree
    }

    /// The fixed settings and those of the case after them.
    pub(super) fn settings(&self, extra: &[(String, String)]) {
        let mut config = self.settled.clone();
        for (key, value) in extra {
            let (section, name) = key.rsplit_once('.').unwrap();
            let header = match section.split_once('.') {
                Some((section, subsection)) => format!("[{section} \"{subsection}\"]"),
                None => format!("[{section}]"),
            };
            config += &format!("{header}\n\t{name} = {value}\n");
        }
        fs::write(self.repo.root.join(".git/config"), config).unwrap();
    }

    /// The work tree's file `.gitattributes`, or none.
    pub(super) fn attributes(&self, content: Option<&[u8]>) {
        let file = self.repo.root.join(".gitattributes");
        match content {
            Some(content) => fs::write(file, content).unwrap(),
            None => {
                let _ = fs::remove_file(file);
            }
        }
    }
}

pub(super) fn file(mode: &str, path: &str, content: &[u8]) -> (&'static str, Vec<u8>, Vec<u8>) {
    let mode: &'static str = match mode {
        "100644" => "100644",
        "100755" => "100755",
        "120000" => "120000",
        _ => "160000",
    };
    (mode, path.as_bytes().to_vec(), content.to_vec())
}

/// Runs `query` in the program; where it refuses a setup it does not
/// support, true; else it has to answer as `git` does.
pub(super) fn same_or_refused<T: PartialEq + Debug>(
    repo: &GitRepo,
    query: impl Fn(&dyn Queries) -> Result<T>,
) -> bool {
    let own = agree(repo, Expect::Own, &query);
    if let Err(error) = &own
        && error.contains(UNSUPPORTED)
    {
        eprintln!("refused: {error}");
        return true;
    }
    // Both may fail, for a setting `git` refuses.
    let _ = agree(repo, Expect::Same, query);
    false
}

/// [`same_or_refused`] for what `git diff --cached --check` reports of the
/// files `new` staged, held to `git` as [`checked_as_git_checks`] holds it.
fn checked_or_refused(
    repo: &GitRepo,
    new: &[(&str, Vec<u8>, Vec<u8>)],
    check: impl Fn(&dyn Queries) -> Result<String>,
) -> bool {
    let own = agree(repo, Expect::Own, &check);
    if let Err(error) = &own
        && error.contains(UNSUPPORTED)
    {
        eprintln!("refused: {error}");
        return true;
    }
    let _ = checked_as_git_checks(repo, new, check);
    false
}

/// What `git diff --cached --check` reports of the files `new` staged, as
/// the program reports it, held to what the `git` of this machine reports.
/// Git 2.56 takes a run of `<` or `>` for a conflict marker only where a
/// space follows it, as Git writes its conflicts; earlier releases take one
/// that any whitespace follows, a line feed among them, and so does the
/// program. From 2.56 on, `git` is held to the program's report without
/// such markers.
fn checked_as_git_checks(
    repo: &GitRepo,
    new: &[(&str, Vec<u8>, Vec<u8>)],
    check: impl Fn(&dyn Queries) -> Result<String>,
) -> std::result::Result<String, String> {
    if !git_at_least(2, 56) {
        return agree(repo, Expect::Same, check);
    }
    let found = agree(repo, Expect::Own, &check);
    let git = check(&Oracle(repo)).map_err(|error| untraced(&error.to_string()));
    if found.is_ok() || git.is_ok() {
        let held = found
            .clone()
            .map(|report| without_markers_git_passes_over(&report, new));
        assert_eq!(
            held,
            git,
            "the program, without the markers Git 2.56 passes over, and git disagree at {}",
            repo.root.display()
        );
    }
    found
}

/// `report` without the conflict markers Git 2.56 passes over: a run of `<`
/// or `>` that a character other than a space follows.
fn without_markers_git_passes_over(report: &str, new: &[(&str, Vec<u8>, Vec<u8>)]) -> String {
    let passed_over = |line: &str| {
        let Some(place) = line.strip_suffix(": leftover conflict marker\n") else {
            return false;
        };
        let (path, number) = place.rsplit_once(':').unwrap();
        let number: usize = number.parse().unwrap();
        let (_, _, content) = new
            .iter()
            .find(|(_, name, _)| name.as_slice() == path.as_bytes())
            .unwrap_or_else(|| panic!("{path} is not staged"));
        let marker = content
            .split_inclusive(|byte| *byte == b'\n')
            .nth(number - 1)
            .unwrap();
        let after = marker.iter().position(|byte| *byte != marker[0]);
        matches!(marker[0], b'<' | b'>') && after.is_some_and(|at| marker[at] != b' ')
    };
    report
        .split_inclusive('\n')
        .filter(|line| !passed_over(line))
        .collect()
}

/// What `git diff --cached --check` reports: whitespace errors of every
/// rule, conflict markers, blank lines at the end, lines without a line
/// feed, binary files passed over, the rules of attributes and of the
/// configuration, renames that take the old path's rules.
#[test]
fn whitespace_is_checked_as_git_checks_it() {
    if !alone!() {
        return;
    }
    let moved: Vec<u8> = (0..20)
        .flat_map(|line| format!("line {line} of a file that moves\n").into_bytes())
        .collect();
    let mut renamed = moved.clone();
    renamed.extend_from_slice(b"one more line \n");
    let base = vec![
        file("100644", "plain.txt", b"one\ntwo\nthree\n"),
        file("100644", "trail.txt", b"keep\n"),
        file("100644", "conflict.txt", b"a\nb\n"),
        file("100644", "eof.txt", b"x\n"),
        file("100644", "crlf.txt", b"a\r\nb\r\n"),
        file("100644", "moved.txt", &moved),
        file("100644", "rules/strict.c", b"int x;\n"),
        file("100644", "bin.dat", b"\0\x01"),
        file("100644", "forced.txt", b"a\n"),
        file("100644", "gone.txt", b"gone \n"),
        file("100644", "same.txt", b"same \n"),
    ];
    let attributes: &[u8] = b"rules/*.c whitespace=tab-in-indent,trailing-space\n\
        forced.txt diff\nnodiff.txt -diff\nmarkers.txt conflict-marker-size=3\n\
        loose.txt -whitespace\nstrict.txt whitespace\ndriven.txt diff=drv\n";
    let new = vec![
        file("100644", ".gitattributes", attributes),
        file(
            "100644",
            "plain.txt",
            b"one\ntwo  \n\tthree\n  \tfour\n        eight spaces\n   \t \n",
        ),
        file("100644", "trail.txt", b"keep\nadded \t\n"),
        file(
            "100644",
            "conflict.txt",
            b"a\n<<<<<<< ours\nb\n=======\nc\n>>>>>>> theirs\n||||||| base\n<<<<<<<\n",
        ),
        file("100644", "eof.txt", b"x\n\n \n\t\n"),
        file("100644", "crlf.txt", b"a\r\nb\r\nc \r\n\r\n"),
        file("100644", "renamed.txt", &renamed),
        file("100644", "rules/strict.c", b"int x;\n\tint y;\n  int z; \n"),
        file("100644", "bin.dat", b"\0\x02 \n"),
        file("100644", "forced.txt", b"a\n\0 trailing \n"),
        file("100644", "driven.txt", b"\0 driven \n"),
        file("100644", "nodiff.txt", b"trailing \n"),
        file("100644", "markers.txt", b"<<<\n<<<<\n=== x\n"),
        file("100644", "loose.txt", b"trailing \n \tmixed\n"),
        file("100644", "strict.txt", b"        spaces\n"),
        file("120000", "link", b"target "),
        file("100644", "noeol.txt", b"no newline "),
        file("100755", "run.sh", b"#!/bin/sh \n"),
        file("160000", "mod", b""),
        file("100644", "same.txt", b"same \n"),
    ];
    for format in FORMATS {
        let directory = tempfile::tempdir().unwrap();
        let repo = init(&directory.path().canonicalize().unwrap(), format);
        let mut bench = Bench::new(&repo);
        let base_tree = bench.tree(&base);
        let mut new = new.clone();
        // A submodule names a commit that need not be stored.
        let link = "5".repeat(hash_size(format) * 2);
        new.retain(|(mode, ..)| *mode != "160000");
        bench.staged(PRIVATE, &new);
        indexed(
            &repo,
            &repo.root.join(PRIVATE),
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{link},mod"),
            ],
            b"",
        );
        let index = Path::new(PRIVATE);
        let check = |side: &dyn Queries| side.staged_check(index, &base_tree);
        let added = |side: &dyn Queries| side.added_paths(index, &base_tree);
        let settings: [&[(&str, &str)]; 17] = [
            &[],
            &[("core.whitespace", "-trailing-space,cr-at-eol")],
            &[("core.whitespace", "indent-with-non-tab,tabwidth=4")],
            &[("core.whitespace", "tab-in-indent,-blank-at-eof")],
            &[("core.whitespace", "space,-tab,in")],
            &[("core.whitespace", "tab-in-indent,indent-with-non-tab")],
            &[(
                "core.whitespace",
                "tabwidth=0,tabwidth=99,tabwidth=4294967298",
            )],
            &[
                ("core.whitespace", "trailing-space"),
                ("core.whitespace", "-trailing"),
            ],
            &[("diff.renames", "false")],
            &[("diff.renames", "copies")],
            &[("diff.renameLimit", "1")],
            &[("diff.orderFile", "order")],
            &[("diff.drv.binary", "false")],
            &[("diff.drv.binary", "true")],
            &[("diff.drv.binary", "auto"), ("diff.default.binary", "true")],
            &[("diff.default.binary", "true")],
            &[("diff.drv.binary", "maybe")],
        ];
        let mut refused = Vec::new();
        for (number, extra) in settings.iter().enumerate() {
            let extra: Vec<(String, String)> = extra
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect();
            bench.settings(&extra);
            for in_work_tree in [false, true] {
                bench.attributes(in_work_tree.then_some(attributes));
                if checked_or_refused(&repo, &new, check) {
                    refused.push((number, "check", in_work_tree));
                }
                if same_or_refused(&repo, added) {
                    refused.push((number, "added", in_work_tree));
                }
            }
        }
        // The order file is refused, and a driver `git` may know by
        // itself while files of no driver are binary.
        let expected = [11, 15].map(|number| {
            [false, true].map(|in_work_tree| {
                [
                    (number, "check", in_work_tree),
                    (number, "added", in_work_tree),
                ]
            })
        });
        let expected: Vec<(usize, &str, bool)> = expected.into_iter().flatten().flatten().collect();
        assert_eq!(refused, expected, "{format}");
        bench.settings(&[]);
        let report = checked_as_git_checks(&repo, &new, check).unwrap();
        for found in [
            "renamed.txt:21: trailing whitespace.",
            "conflict.txt:2: leftover conflict marker",
            "eof.txt:2: new blank line at EOF.",
            "link:1: trailing whitespace.",
            "forced.txt:2: trailing whitespace.",
        ] {
            assert!(report.contains(found), "{found} in {report}");
        }
        for passed in [
            "bin.dat",
            "nodiff.txt",
            "driven.txt",
            "same.txt",
            "gone.txt",
            "mod",
        ] {
            assert!(
                !report.contains(&format!("{passed}:")),
                "{passed} in {report}"
            );
        }
    }
}

const CHANGE_SEEDS: [u64; 1] = [53];
const CHANGES: usize = 160;

/// Lines the generated files are made of: whitespace `git` reports and
/// whitespace it lets be, conflict markers of several sizes, blank lines,
/// carriage returns.
const LINES: [&[u8]; 26] = [
    b"alpha\n",
    b"beta\n",
    b"gamma\n",
    b"delta\n",
    b"epsilon and more words on a line\n",
    b"  two spaces\n",
    b"\ttab\n",
    b" \tspace then tab\n",
    b"\t space after tab\n",
    b"        eight spaces\n",
    b"    four spaces\n",
    b"trailing space \n",
    b"trailing tab\t\n",
    b"\n",
    b" \n",
    b"\t\n",
    b"<<<<<<< ours\n",
    b"=======\n",
    b">>>>>>> theirs\n",
    b"<<<\n",
    b"carriage\r\n",
    b"space carriage \r\n",
    b"\r\n",
    b"||||||| base\n",
    b"======= x\n",
    b"a line long enough to make a span of its own in the hash of the file\n",
];

/// Names that share a base name across directories, and others: enough
/// for the most a case takes, seven in the tree, as many renamed or copied,
/// two added and a submodule.
const CHANGED_PATHS: [&str; 18] = [
    "a.txt",
    "b.txt",
    "c.c",
    "dir/a.txt",
    "dir/d.txt",
    "dir/sub/e.md",
    "other/a.txt",
    "f",
    "g.txt",
    "h.dat",
    "x/y.txt",
    "y.txt",
    "dir/sub/f",
    "dir/b.txt",
    "z.c",
    "other/sub/a.txt",
    "k.md",
    "dir/g.txt",
];

const RULES: [&str; 20] = [
    "trailing-space",
    "-trailing-space",
    "space-before-tab",
    "-space-before-tab",
    "indent-with-non-tab",
    "-indent-with-non-tab",
    "tab-in-indent",
    "-tab-in-indent",
    "cr-at-eol",
    "-cr-at-eol",
    "blank-at-eol",
    "-blank-at-eol",
    "blank-at-eof",
    "-blank-at-eof",
    "tabwidth=4",
    "tabwidth=1",
    "in",
    "sp",
    "-",
    "",
];

pub(super) fn chance(random: &mut Random, percent: usize) -> bool {
    random.below(100) < percent
}

pub(super) fn pick<T: Copy>(random: &mut Random, from: &[T]) -> T {
    from[random.below(from.len())]
}

fn rules(random: &mut Random) -> String {
    let count = 1 + random.below(3);
    let rules: Vec<&str> = (0..count).map(|_| pick(random, &RULES)).collect();
    rules.join(",")
}

fn finished(random: &mut Random, lines: &[Vec<u8>]) -> Vec<u8> {
    let mut content = lines.concat();
    if chance(random, 10) && content.ends_with(b"\n") {
        content.pop();
    }
    if chance(random, 5) {
        let at = random.below(content.len() + 1);
        content.insert(at, 0);
    }
    content
}

fn content(random: &mut Random) -> Vec<u8> {
    let count = random.below(16);
    let lines: Vec<Vec<u8>> = (0..count).map(|_| pick(random, &LINES).to_vec()).collect();
    finished(random, &lines)
}

fn edited(random: &mut Random, content: &[u8]) -> Vec<u8> {
    let mut lines: Vec<Vec<u8>> = content
        .split_inclusive(|byte| *byte == b'\n')
        .map(<[u8]>::to_vec)
        .collect();
    for _ in 0..1 + random.below(3) {
        let line = pick(random, &LINES).to_vec();
        match random.below(4) {
            0 => {
                let at = random.below(lines.len() + 1);
                lines.insert(at, line);
            }
            1 if !lines.is_empty() => {
                let at = random.below(lines.len());
                lines.remove(at);
            }
            2 if !lines.is_empty() => {
                let at = random.below(lines.len());
                lines[at] = line;
            }
            _ => lines.push(pick(random, &[&b"\n"[..], b" \n", b"\t\n"]).to_vec()),
        }
    }
    finished(random, &lines)
}

fn mode(random: &mut Random) -> &'static str {
    match random.below(20) {
        0 => "100755",
        1 => "120000",
        _ => "100644",
    }
}

/// A `.gitattributes` of the rules the check reads.
fn check_attributes(random: &mut Random) -> Vec<u8> {
    let patterns = [
        "*.txt",
        "*.c",
        "dir/*",
        "a.txt",
        "*",
        "*.md",
        "f",
        "**/sub/**",
    ];
    let mut text = String::new();
    for _ in 0..1 + random.below(4) {
        let spec = match random.below(13) {
            0 => "whitespace".to_owned(),
            1 => "-whitespace".to_owned(),
            2 => "!whitespace".to_owned(),
            3 => format!("whitespace={}", rules(random)),
            4 => "diff".to_owned(),
            5 => "-diff".to_owned(),
            6 => "diff=drv".to_owned(),
            7 => "binary".to_owned(),
            8 => "conflict-marker-size=3".to_owned(),
            9 => "conflict-marker-size=0".to_owned(),
            10 => "conflict-marker-size=12".to_owned(),
            11 => "diff=other".to_owned(),
            _ => "text".to_owned(),
        };
        text += &format!("{} {spec}\n", pick(random, &patterns));
    }
    text.into_bytes()
}

/// Random changes from a tree to an index, against `git`: edits that add
/// whitespace errors and conflict markers, renames and copies with and
/// without edits among files that share base names, binary files, the
/// rules of attributes in the work tree or only in the index, and settings
/// of rules, renames and drivers.
#[test]
fn random_changes_are_checked_and_renamed_as_git_does() {
    if !alone!() {
        return;
    }
    let (seeds, own) = seeds(&CHANGE_SEEDS);
    for seed in seeds {
        eprintln!("seed {seed}");
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let (mut reported, mut renamed, mut refused) = (0, 0, 0);
        let directories = FORMATS.map(|format| {
            let directory = tempfile::tempdir().unwrap();
            let repo = init(&directory.path().canonicalize().unwrap(), format);
            (directory, repo)
        });
        let mut benches: Vec<Bench<'_>> = directories
            .iter()
            .map(|(_, repo)| Bench::new(repo))
            .collect();
        for number in 0..CHANGES {
            let bench = &mut benches[number % 2];
            let format = FORMATS[number % 2];
            let mut unused: Vec<&str> = CHANGED_PATHS.to_vec();
            let mut take = |random: &mut Random| {
                let at = random.below(unused.len());
                unused.remove(at)
            };
            let mut base = Vec::new();
            for _ in 0..2 + random.below(6) {
                let path = take(&mut random);
                base.push(file(mode(&mut random), path, &content(&mut random)));
            }
            let mut new = Vec::new();
            for (mode, path, old) in &base {
                let path = std::str::from_utf8(path).unwrap();
                match random.below(20) {
                    0..=6 => new.push(file(mode, path, old)),
                    7..=11 => new.push(file(mode, path, &edited(&mut random, old))),
                    12..=14 => {}
                    15..=17 => {
                        let moved = match chance(&mut random, 50) {
                            true => old.clone(),
                            false => edited(&mut random, old),
                        };
                        new.push(file(mode, take(&mut random), &moved));
                    }
                    _ => {
                        new.push(file(mode, path, old));
                        let copied = edited(&mut random, old);
                        new.push(file(mode, take(&mut random), &copied));
                    }
                }
            }
            for _ in 0..random.below(3) {
                new.push(file(
                    mode(&mut random),
                    take(&mut random),
                    &content(&mut random),
                ));
            }
            if chance(&mut random, 4) {
                let link = "5".repeat(hash_size(format) * 2);
                new.push(file("160000", take(&mut random), link.as_bytes()));
            }
            let in_index = chance(&mut random, 35);
            let in_work_tree = chance(&mut random, 45);
            if in_index {
                new.push(file(
                    "100644",
                    ".gitattributes",
                    &check_attributes(&mut random),
                ));
            }
            let work_tree = in_work_tree.then(|| check_attributes(&mut random));
            let mut extra = Vec::new();
            if chance(&mut random, 25) {
                extra.push(("core.whitespace".to_owned(), rules(&mut random)));
            }
            if chance(&mut random, 25) {
                let renames = pick(&mut random, &["false", "copies", "true", "copy"]);
                extra.push(("diff.renames".to_owned(), renames.to_owned()));
            }
            if chance(&mut random, 15) {
                let limit = pick(&mut random, &["1", "2", "0", "-1"]);
                extra.push(("diff.renameLimit".to_owned(), limit.to_owned()));
            }
            if chance(&mut random, 15) {
                let binary = pick(&mut random, &["true", "false", "auto"]);
                extra.push(("diff.drv.binary".to_owned(), binary.to_owned()));
            }
            if chance(&mut random, 4) {
                extra.push(("diff.default.binary".to_owned(), "true".to_owned()));
            }
            new.sort_by(|one, two| one.1.cmp(&two.1));
            let shown = |files: &[(&str, Vec<u8>, Vec<u8>)]| -> Vec<String> {
                files
                    .iter()
                    .map(|(mode, path, content)| {
                        format!(
                            "{mode} {} {:?}",
                            String::from_utf8_lossy(path),
                            String::from_utf8_lossy(content)
                        )
                    })
                    .collect()
            };
            eprintln!(
                "case {number} {format}: base {:?} new {:?} settings {extra:?} work tree {:?}",
                shown(&base),
                shown(&new),
                work_tree.as_deref().map(String::from_utf8_lossy)
            );
            // `git` stops at some settings of the case, whatever it runs.
            bench.settings(&[]);
            let base_tree = bench.tree(&base);
            bench.staged(PRIVATE, &new);
            bench.settings(&extra);
            bench.attributes(work_tree.as_deref());
            let index = Path::new(PRIVATE);
            let repo = &bench.repo;
            let check = |side: &dyn Queries| side.staged_check(index, &base_tree);
            let added = |side: &dyn Queries| side.added_paths(index, &base_tree);
            refused += usize::from(checked_or_refused(repo, &new, check));
            refused += usize::from(same_or_refused(repo, added));
            if agree(repo, Expect::Own, check).is_ok_and(|report| !report.is_empty()) {
                reported += 1;
            }
            let additions = new
                .iter()
                .filter(|(_, path, _)| !base.iter().any(|(_, old, _)| old == path))
                .count();
            if agree(repo, Expect::Own, added).is_ok_and(|added| added.len() < additions) {
                renamed += 1;
            }
        }
        eprintln!("reported {reported}, renamed {renamed}, refused {refused}");
        if own {
            assert!(reported > CHANGES / 3, "{reported}");
            assert!(renamed > CHANGES / 6, "{renamed}");
            assert!(refused < CHANGES / 8, "{refused}");
        }
    }
}
