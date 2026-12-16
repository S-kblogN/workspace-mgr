//! Generated comparisons of the attributes the program reads with those
//! `git check-attr` gives: files of attributes at several depths, in the
//! work tree, in the index or in both, `info/attributes` and the file of
//! the user, with macros, negations, quoted patterns and the settings that
//! change how patterns match.

use std::fs;
use std::path::Path;

use super::generated::seeds;
use super::index_writes::{Bench, chance, file, pick, same_or_refused};
use super::trees::Random;
use super::*;

const SEEDS_OWN: [u64; 1] = [71];
const CASES: usize = 120;

/// The index the answers are read with.
const INDEX: &str = ".git/attributes-index";

/// The directories that may hold a `.gitattributes`.
const DIRECTORIES: [&str; 3] = ["", "d", "d/e"];

const PATTERNS: [&str; 30] = [
    "*",
    "*.txt",
    "*.c",
    "a.txt",
    "/a.txt",
    "d/a.txt",
    "/d/a.txt",
    "d",
    "d/",
    "e/",
    "**/a.txt",
    "d/**",
    "d/**/f.c",
    "**/e/*",
    "\"with space\"",
    "\"q\\\"uote\"",
    "\"tab\\there\"",
    "\"\\141.txt\"",
    "[ab].txt",
    "?.c",
    "e/*.c",
    "A.TXT",
    "*.TXT",
    "!a.txt",
    "\\#hash",
    "f.c",
    "x*",
    "deep/**/c.txt",
    "\"unended",
    "D/a.txt",
];

const STATES: [&str; 26] = [
    "text",
    "-text",
    "!text",
    "diff",
    "-diff",
    "diff=x",
    "diff=y",
    "foo",
    "-foo",
    "foo=bar",
    "foo=a=b",
    "binary",
    "-binary",
    "m1",
    "-m1",
    "!m1",
    "m2",
    "eol=lf",
    "eol=crlf",
    "merge=union",
    "a",
    "!a",
    "-",
    "bad/name",
    "x=",
    "=y",
];

const MACROS: [&str; 7] = [
    "[attr]m1 foo -text diff=m",
    "[attr]m2 m1 !foo a",
    "[attr]m1 -foo",
    "[attr]binary text",
    "[attr]m2 -a eol=lf",
    "[attr]-bad foo",
    "[attr] m1 a",
];

const QUERIED: [&str; 18] = [
    "a.txt",
    "b.c",
    "d/a.txt",
    "d/f.c",
    "d/e/f.c",
    "d/e/a.txt",
    "x/d/a.txt",
    "with space",
    "q\"uote",
    "tab\there",
    "A.TXT",
    "D/a.txt",
    "e/g.c",
    "#hash",
    "ab.txt",
    "deep/a/b/c.txt",
    "d/e/x.txt",
    "xyz",
];

const NAMES: [&str; 10] = [
    "text", "diff", "foo", "m1", "m2", "binary", "eol", "a", "merge", "x",
];

/// A file of attributes: lines of patterns and what they say, macros where
/// `macros`, comments and blank lines, with line ends of either kind and
/// maybe a byte order mark.
fn attributes_file(random: &mut Random, macros: bool) -> Vec<u8> {
    let mut lines = Vec::new();
    for _ in 0..1 + random.below(6) {
        let line = match random.below(12) {
            0 if macros => pick(random, &MACROS).to_owned(),
            1 => "# a comment".to_owned(),
            2 => String::new(),
            _ => {
                let mut line = pick(random, &PATTERNS).to_owned();
                for _ in 0..1 + random.below(3) {
                    line += pick(random, &["\t", " ", "  "]);
                    line += pick(random, &STATES);
                }
                if chance(random, 10) {
                    line.insert_str(0, "  ");
                }
                line
            }
        };
        lines.push(line);
    }
    let end = match chance(random, 15) {
        true => "\r\n",
        false => "\n",
    };
    let mut text = lines.join(end);
    if chance(random, 80) {
        text += end;
    }
    let mut bytes = text.into_bytes();
    if chance(random, 5) {
        bytes.splice(0..0, *b"\xef\xbb\xbf");
    }
    bytes
}

/// Where a file of attributes is for a case: the work tree, the index,
/// both with other contents, or neither.
#[derive(Clone, Copy, Debug)]
enum Place {
    WorkTree,
    Index,
    Both,
    Neither,
}

/// Random files of attributes against `git check-attr`, read with an index
/// that holds some of them, without the system's file, which the `git` of
/// a machine may place elsewhere.
#[test]
fn random_attributes_are_read_as_git_reads_them() {
    if !alone!(&[("GIT_ATTR_NOSYSTEM", "1")]) {
        return;
    }
    let (seeds, own) = seeds(&SEEDS_OWN);
    let home = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap());
    let user_file = home.join("git/attributes");
    for seed in seeds {
        eprintln!("seed {seed}");
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let directory = tempfile::tempdir().unwrap();
        let repo = init(&directory.path().canonicalize().unwrap(), "sha1");
        let mut bench = Bench::new(&repo);
        let (mut refused, mut set) = (0, 0);
        for number in 0..CASES {
            let mut indexed = Vec::new();
            let mut shown = Vec::new();
            let _ = fs::remove_dir_all(repo.root.join("d"));
            for directory in DIRECTORIES {
                let name = match directory {
                    "" => ".gitattributes".to_owned(),
                    _ => format!("{directory}/.gitattributes"),
                };
                let place = pick(
                    &mut random,
                    &[Place::WorkTree, Place::Index, Place::Both, Place::Neither],
                );
                let root = directory.is_empty();
                let worked = fs::remove_file(repo.root.join(&name));
                drop(worked);
                if matches!(place, Place::WorkTree | Place::Both) {
                    let content = attributes_file(&mut random, root);
                    fs::create_dir_all(repo.root.join(directory)).unwrap();
                    fs::write(repo.root.join(&name), &content).unwrap();
                    shown.push(format!(
                        "work tree {name}: {:?}",
                        String::from_utf8_lossy(&content)
                    ));
                }
                if matches!(place, Place::Index | Place::Both) {
                    let content = attributes_file(&mut random, root);
                    shown.push(format!(
                        "index {name}: {:?}",
                        String::from_utf8_lossy(&content)
                    ));
                    indexed.push(file("100644", &name, &content));
                }
            }
            let info = repo.root.join(".git/info/attributes");
            let _ = fs::remove_file(&info);
            if chance(&mut random, 30) {
                let content = attributes_file(&mut random, true);
                fs::create_dir_all(info.parent().unwrap()).unwrap();
                fs::write(&info, &content).unwrap();
                shown.push(format!("info: {:?}", String::from_utf8_lossy(&content)));
            }
            let _ = fs::remove_file(&user_file);
            let mut extra = Vec::new();
            match random.below(4) {
                0 => {
                    let content = attributes_file(&mut random, true);
                    fs::create_dir_all(user_file.parent().unwrap()).unwrap();
                    fs::write(&user_file, &content).unwrap();
                    shown.push(format!("user: {:?}", String::from_utf8_lossy(&content)));
                }
                1 => {
                    let content = attributes_file(&mut random, true);
                    let named = repo.root.join(".git/named-attributes");
                    fs::write(&named, &content).unwrap();
                    let value = match chance(&mut random, 50) {
                        true => named.display().to_string(),
                        false => ".git/named-attributes".to_owned(),
                    };
                    extra.push(("core.attributesFile".to_owned(), value));
                    shown.push(format!("named: {:?}", String::from_utf8_lossy(&content)));
                }
                _ => {}
            }
            if chance(&mut random, 25) {
                extra.push(("core.ignoreCase".to_owned(), "true".to_owned()));
            }
            // Entries beside the files of attributes, which change nothing.
            indexed.push(file("100644", "a.txt", b"a\n"));
            indexed.push(file("100644", "d/e/f.c", b"f\n"));
            indexed.sort_by(|one, two| one.1.cmp(&two.1));
            bench.settings(&[]);
            bench.staged(INDEX, &indexed);
            bench.settings(&extra);
            eprintln!("case {number}: {shown:?} settings {extra:?}");
            let paths: Vec<Vec<u8>> = QUERIED
                .iter()
                .map(|path| path.as_bytes().to_vec())
                .collect();
            let query = |side: &dyn Queries| side.attributes(Path::new(INDEX), &paths, &NAMES);
            if same_or_refused(&bench.repo, query) {
                refused += 1;
            } else if let Ok(found) = agree(&bench.repo, Expect::Own, query) {
                set += found
                    .iter()
                    .flatten()
                    .filter(|value| value.as_slice() != b"unspecified")
                    .count();
            }
        }
        eprintln!("refused {refused}, set {set}");
        if own {
            assert!(refused < CASES / 6, "{refused}");
            assert!(set > CASES * 4, "{set}");
        }
    }
}
