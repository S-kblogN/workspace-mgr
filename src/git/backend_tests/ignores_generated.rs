//! Generated ignore files against `git check-ignore -v`: one pattern in a
//! directory of its own for the matching itself, whole repositories for
//! the walk over several files, and the same question asked again after a
//! file or a setting changed and from several threads at once.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::generated::seeds;
use super::ignores::{GLOBAL, Ground, INFO};
use super::trees::Random;
use super::*;
use crate::git::DecidingRule;

/// Source, line and pattern, or no rule.
type Row = Option<(Vec<u8>, usize, Vec<u8>)>;

fn row(rule: Option<DecidingRule>) -> Row {
    rule.map(|rule| (rule.source, rule.line, rule.pattern))
}

fn shown(row: &Row) -> String {
    match row {
        None => "no rule".to_owned(),
        Some((source, line, pattern)) => format!(
            "{}:{line}:{}",
            source.escape_ascii(),
            pattern.escape_ascii()
        ),
    }
}

fn pick<'a>(random: &mut Random, from: &[&'a [u8]]) -> &'a [u8] {
    from[random.below(from.len())]
}

fn chance(random: &mut Random, percent: usize) -> bool {
    random.below(100) < percent
}

fn below(root: &Path, path: &[u8]) -> PathBuf {
    root.join(OsStr::from_bytes(path))
}

/// Everything a pattern can be made of: classes of every kind, escapes,
/// asterisks in every place, a byte that is no text, and what only means
/// something at the start or the end of a line. The escaped capital is
/// what the library reads otherwise than `git` while case is folded.
#[rustfmt::skip]
const GENERAL: &[&[u8]] = &[
    b"a", b"b", b"c", b"A", b"B", b"ab", b".", b"*", b"*", b"**", b"?", b"/", b"/", b"/", b"[a-c]",
    b"[!a]", b"[^b]", b"[ab]", b"[[:alpha:]]", b"[[:upper:]]", b"[[:digit:]]", b"[]a]", b"[a",
    b"]", b"[", b"\\", b"\\*", b"\\?", b"\\[", b"\\a", b"\\\\", b"!", b"#", b" ", b"-", b"^",
    b"0", b"\xe9", b"**/", b"/**", b"*/", b"x", b"[A-Z]", b"[a-z]", b"[!A-C]", b"\\ ", b"[\\]]",
    b"[a\\-c]", b"$", b"\t", b"\\A",
];

/// Mostly asterisks and slashes.
#[rustfmt::skip]
const STARS: &[&[u8]] = &[
    b"a", b"b", b"ab", b"*", b"**", b"**", b"/", b"/", b"/", b"?", b"**/", b"/**", b"/**/", b"*/",
    b"/*", b"x", b"c", b"[ab]", b"[!a]", b"\\*", b"!", b".", b"A",
];

/// What the ignore files of projects are made of, with the classes the
/// library reads as `git` does while case is folded and a few it does not.
#[rustfmt::skip]
const TEMPLATES: &[&[u8]] = &[
    b"*", b"*", b".", b"py", b"[cod]", b"[a-z]", b"[0-9]", b"[!a-c]", b"[^x]", b"build", b"/",
    b"/", b"?", b"a-b", b"log", b"[ab]", b"x", b"**/", b"/**", b"/**/", b"[a-c0-9]", b"[!0-9]",
    b"a", b"b", b"c", b"[a-cx-z]", b"[.]", b"[_a]", b"[ab-]", b"[-ab]", b"!", b"0", b"_", b"[]a]",
    b"[a", b"~", b"+", b"[+a]", b"[a-c]", b"[b-a]", b"[z-a]",
];

/// What stands beside the classes and escapes of [`folded`].
#[rustfmt::skip]
const BESIDE: &[&[u8]] = &[
    b"a", b"b", b"A", b"B", b"x", b"Z", b".", b"*", b"*", b"?", b"/", b"/", b"**/", b"/**",
    b"/**/", b"!", b"-", b"0", b"ini", b"D", b"d",
];

/// The bytes of a class: letters in both cases next to each other and at
/// the ends of the alphabet, digits, and what means something in a class.
const MEMBERS: &[u8] = b"aabbccAABBCCdDxXzZmM09-_.]^!@[`{/ ,";

/// Every punctuation mark of ASCII, letters in both cases, digits and a
/// space: what a backslash may stand before.
const ESCAPED: &[u8] = b"!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~aabcxzAABCXZ019 ";

fn member(random: &mut Random) -> Vec<u8> {
    let byte = MEMBERS[random.below(MEMBERS.len())];
    match chance(random, 12) {
        true => vec![b'\\', ESCAPED[random.below(ESCAPED.len())]],
        false => vec![byte],
    }
}

/// A class: one to four bytes or ranges, a letter often with its other
/// case, sometimes turned around, seldom left open or with a named set.
fn class(random: &mut Random) -> Vec<u8> {
    let mut class = b"[".to_vec();
    match random.below(10) {
        0 | 1 => class.push(b'!'),
        2 => class.push(b'^'),
        _ => {}
    }
    for _ in 0..[1, 1, 2, 2, 2, 3, 4][random.below(7)] {
        match random.below(20) {
            0..7 => class.extend(member(random)),
            // A letter and its other case, in either order.
            7..11 => {
                let letter = b"abcdxz"[random.below(6)];
                let pair = [letter, letter.to_ascii_uppercase()];
                let first = random.below(2);
                class.extend([pair[first], pair[1 - first]]);
            }
            11..19 => {
                class.extend(member(random));
                class.push(b'-');
                match chance(random, 6) {
                    true => class.extend_from_slice(b"[:alpha:]"),
                    false => class.extend(member(random)),
                }
            }
            _ => class.extend_from_slice(pick(random, &[b"[:upper:]", b"[:lower:]", b"[:"])),
        }
    }
    if !chance(random, 4) {
        class.push(b']');
    }
    class
}

/// Patterns of the shapes that are read with folded case in two ways:
/// classes with letters of both cases, ranges that cross from one case to
/// the other, classes turned around, and a backslash before every kind of
/// byte, beside asterisks, question marks and plain text.
fn folded(random: &mut Random) -> Vec<u8> {
    let mut pattern = Vec::new();
    let pieces = [1, 1, 2, 2, 3, 3, 4, 5][random.below(8)];
    let special = random.below(pieces);
    for piece in 0..pieces {
        match random.below(10) {
            _ if piece == special && chance(random, 60) => pattern.extend(class(random)),
            _ if piece == special => {
                pattern.extend([b'\\', ESCAPED[random.below(ESCAPED.len())]]);
            }
            0 | 1 => pattern.extend(class(random)),
            2 => pattern.extend([b'\\', ESCAPED[random.below(ESCAPED.len())]]),
            _ => pattern.extend_from_slice(pick(random, BESIDE)),
        }
    }
    pattern
}

/// Makes one pattern.
type Maker = fn(&mut Random) -> Vec<u8>;

const ALPHABETS: [(&str, Maker); 4] = [
    ("general", |random| pattern(random, GENERAL)),
    ("stars", |random| pattern(random, STARS)),
    ("templates", |random| pattern(random, TEMPLATES)),
    ("folded", folded),
];

#[rustfmt::skip]
const PATH_ATOMS: &[&[u8]] = &[
    b"a", b"b", b"c", b"A", b"B", b"ab", b".", b"/", b"/", b"x", b"0", b"-", b"]", b"[", b"\\",
    b"*", b"?", b"!", b"#", b" ", b"^", b"\xe9", b"aa", b"abc", b"$", b"\t",
];

fn pattern(random: &mut Random, atoms: &[&[u8]]) -> Vec<u8> {
    let mut pattern = Vec::new();
    for _ in 0..[1, 1, 2, 2, 3, 3, 4, 5, 6, 8][random.below(10)] {
        pattern.extend_from_slice(pick(random, atoms));
    }
    pattern
}

/// `path` without the names `git` would rewrite or refuse.
fn cleaned(path: &[u8]) -> Vec<u8> {
    let names = path
        .split(|byte| *byte == b'/')
        .filter(|name| !matches!(*name, b"" | b"." | b".."));
    names.collect::<Vec<_>>().join(&b'/')
}

/// A path with a fair chance to match `pattern`, or to miss it narrowly.
fn instance(random: &mut Random, pattern: &[u8]) -> Vec<u8> {
    let negations = pattern.iter().take_while(|byte| **byte == b'!').count();
    let pattern = &pattern[negations..];
    let mut path = Vec::new();
    let mut at = 0;
    while at < pattern.len() {
        let byte = pattern[at];
        let closed = || (at + 2..pattern.len()).find(|end| pattern[*end] == b']');
        match byte {
            b'\\' if at + 1 < pattern.len() => {
                path.push(pattern[at + 1]);
                at += 2;
            }
            b'*' => {
                let run: [&[u8]; 9] = [b"", b"a", b"b", b"ab", b"x", b"a/b", b"x/", b"/x", b"A"];
                path.extend_from_slice(pick(random, &run));
                at += 1;
            }
            b'?' => {
                path.extend_from_slice(pick(random, &[b"a", b"b", b"x", b"A", b"/", b"\xe9"]));
                at += 1;
            }
            b'[' if closed().is_some() => {
                let end = closed().unwrap();
                let members: [&[u8]; 10] =
                    [b"a", b"b", b"c", b"A", b"B", b"x", b"0", b"]", b"-", b"Z"];
                // A byte of the class itself, as it is, in its other case
                // or the one before or after it; or any of a few.
                let inside = pattern[at + 1 + random.below(end - at - 1)];
                let near = match random.below(8) {
                    0..3 => inside,
                    3..5 if inside.is_ascii_alphabetic() => inside ^ 0x20,
                    5 => inside.wrapping_add(1),
                    6 => inside.wrapping_sub(1),
                    _ => 0,
                };
                match near {
                    0 | b'/' | 0x80.. => path.extend_from_slice(pick(random, &members)),
                    near => path.push(near),
                }
                at = end + 1;
            }
            _ => {
                path.push(byte);
                at += 1;
            }
        }
    }
    if chance(random, 25) && !path.is_empty() {
        let at = random.below(path.len());
        match random.below(10) {
            0..3 => {
                path.remove(at);
            }
            3..6 => {
                let added = pick(random, &[b"a", b"/", b"x", b"A", b"b/"]);
                path.splice(at..at, added.iter().copied());
            }
            _ => path[at] = pick(random, &[b"a", b"A", b"b", b"B", b"/"])[0],
        }
    }
    // Another case for one letter: what only folded case matches.
    let letters = path.iter().filter(|byte| byte.is_ascii_alphabetic());
    let letters = letters.count();
    if chance(random, 20) && letters > 0 {
        let turned = random.below(letters);
        let letters = path.iter_mut().filter(|byte| byte.is_ascii_alphabetic());
        for byte in letters.skip(turned).take(1) {
            *byte ^= 0x20;
        }
    }
    if chance(random, 30) {
        let mut longer = pick(random, &[b"x/", b"a/", b"x/y/", b"A/"]).to_vec();
        longer.extend_from_slice(&path);
        path = longer;
    }
    if chance(random, 20) {
        path.extend_from_slice(pick(random, &[b"/c", b"/x/y", b"c"]));
    }
    cleaned(&path)
}

fn any_path(random: &mut Random) -> Vec<u8> {
    let mut path = Vec::new();
    for _ in 0..1 + random.below(5) {
        path.extend_from_slice(pick(random, PATH_ATOMS));
    }
    cleaned(&path)
}

/// One pattern, the file it stands in and where its paths are in the list
/// of its repository.
struct Asked {
    pattern: Vec<u8>,
    file: Vec<u8>,
    paths: Range<usize>,
}

const PER_REPOSITORY: usize = 250;
const PER_PATTERN: usize = 8;

/// Fills `root` with directories `p<number>`, each with one pattern in its
/// `.gitignore`, and gives the paths to ask about below each.
fn furnish(
    root: &Path,
    random: &mut Random,
    make: Maker,
    first: usize,
) -> (Vec<Asked>, Vec<Vec<u8>>) {
    let mut asked = Vec::new();
    let mut paths = Vec::new();
    for number in first..first + PER_REPOSITORY {
        let pattern = make(random);
        let directory = format!("p{number}").into_bytes();
        let mut file = Vec::new();
        match random.below(50) {
            0..35 => file.extend_from_slice(&[&pattern[..], b"\n"].concat()),
            35..40 => file.extend_from_slice(&[&pattern[..], b"\r\n"].concat()),
            40..45 => file.extend_from_slice(&pattern),
            45..49 => file.extend_from_slice(&[b"# c\n\n", &pattern[..], b"\n"].concat()),
            // The mark of a file in UTF-16, which is no part of a pattern
            // for the library and the start of one for `git`.
            _ => file.extend_from_slice(&[b"\xff\xfe", &pattern[..], b"\n"].concat()),
        }
        fs::create_dir(below(root, &directory)).unwrap();
        fs::write(below(root, &directory).join(".gitignore"), &file).unwrap();
        let mut names = BTreeSet::new();
        for _ in 0..PER_PATTERN {
            let name = match chance(random, 75) {
                true => instance(random, &pattern),
                false => any_path(random),
            };
            if !name.is_empty() {
                names.insert(name);
            }
        }
        let start = paths.len();
        for name in names {
            let path = [&directory[..], b"/", &name].concat();
            if chance(random, 30) {
                // Not every name can be one of this file system.
                let _ = fs::create_dir_all(below(root, &path));
            }
            if chance(random, 10) {
                paths.push([&path[..], b"/"].concat());
            }
            paths.push(path);
        }
        asked.push(Asked {
            pattern,
            file,
            paths: start..paths.len(),
        });
    }
    (asked, paths)
}

#[derive(Default)]
struct Tally {
    patterns: usize,
    pairs: usize,
    /// Pairs for which `git` names a rule.
    matched: usize,
    /// Patterns for which every path gets the row `git` gives.
    answered: usize,
    answered_pairs: usize,
    /// Patterns that hide the same paths under another row.
    named_otherwise: usize,
    /// Patterns that hide other paths than with `git`.
    read_otherwise: usize,
    /// Patterns the program refuses as a setup it does not handle.
    refused: usize,
    /// Patterns that differ only where `git check-ignore` matches an empty
    /// pattern.
    empty_in_git: usize,
    example: Option<String>,
}

impl Tally {
    fn add(&mut self, other: Self) {
        self.patterns += other.patterns;
        self.pairs += other.pairs;
        self.matched += other.matched;
        self.answered += other.answered;
        self.answered_pairs += other.answered_pairs;
        self.named_otherwise += other.named_otherwise;
        self.read_otherwise += other.read_otherwise;
        self.refused += other.refused;
        self.empty_in_git += other.empty_in_git;
        if other.example.is_some() {
            self.example = other.example;
        }
    }
}

const PATTERNS: usize = 1000;

/// Asks `git` once for all `paths` and the program once for each pattern.
/// The patterns are read by the library, whose reading of an odd pattern
/// is not in every case the one of `git`: the patterns read alike are
/// counted, and one of the others is kept to be shown.
fn compare(repo: &GitRepo, at: &str, asked: &[Asked], paths: &[Vec<u8>]) -> Tally {
    let paths: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
    let git = Oracle(repo)
        .ignore_rules(&paths, "cannot ask")
        .unwrap_or_else(|error| panic!("{at}: {error}"));
    let git: Vec<Row> = git.into_iter().map(row).collect();

    let mut tally = Tally::default();
    for asked in asked {
        let wanted = &git[asked.paths.clone()];
        let paths = &paths[asked.paths.clone()];
        let described = || {
            format!(
                "{at}: pattern \"{}\" in a file \"{}\"",
                asked.pattern.escape_ascii(),
                asked.file.escape_ascii()
            )
        };
        tally.patterns += 1;
        tally.pairs += paths.len();
        tally.matched += wanted.iter().flatten().count();
        let found = match repo.ignore_rules(paths, "cannot ask") {
            Ok(found) => found,
            Err(error) if error.to_string().contains(UNSUPPORTED) => {
                tally.refused += 1;
                continue;
            }
            Err(error) => panic!("{}: {error}", described()),
        };
        let found: Vec<Row> = found.into_iter().map(row).collect();
        assert_eq!(found.len(), wanted.len(), "{}", described());
        let hidden = |rows: &[Row]| -> Vec<bool> {
            let hides = |row: &Row| {
                row.as_ref()
                    .is_some_and(|(_, _, pattern)| !pattern.starts_with(b"!"))
            };
            rows.iter().map(hides).collect()
        };
        // `git check-ignore` matches an empty pattern (a line of spaces,
        // `!` or `/` alone, an empty line that ends in a carriage return)
        // against a path given with a slash at its end; `git status`
        // never does, and the program never does.
        let empty_in_git = |path: &[u8], wanted: &Row| {
            let pattern = wanted.as_ref().map(|(_, _, pattern)| pattern.as_slice());
            let pattern = pattern.map(|pattern| pattern.strip_prefix(b"!").unwrap_or(pattern));
            let pattern = pattern.map(|pattern| pattern.strip_suffix(b"/").unwrap_or(pattern));
            path.ends_with(b"/") && pattern.is_some_and(<[u8]>::is_empty)
        };
        let apart = paths.iter().zip(&found).zip(wanted);
        let mut apart = apart.filter(|((_, found), wanted)| found != wanted);
        if found == wanted {
            tally.answered += 1;
            tally.answered_pairs += paths.len();
        } else if apart.all(|((path, _), wanted)| empty_in_git(path, wanted)) {
            tally.empty_in_git += 1;
        } else if hidden(&found) == hidden(wanted) {
            tally.named_otherwise += 1;
            tally.example.get_or_insert_with(described);
        } else {
            tally.read_otherwise += 1;
            let rows = paths.iter().zip(&found).zip(wanted);
            let ((path, found), wanted) = { rows }.find(|((_, f), w)| f != w).unwrap();
            tally.example = Some(format!(
                "{}, path \"{}\": git {}, the program {}",
                described(),
                path.escape_ascii(),
                shown(wanted),
                shown(found)
            ));
        }
    }
    tally
}

/// Runs `jobs` on the threads the machine has and gives their results in
/// order.
fn spread<J: Sync, T: Send>(jobs: &[J], run: impl Fn(&J) -> T + Sync) -> Vec<T> {
    let workers = std::thread::available_parallelism().map_or(2, usize::from);
    let next = AtomicUsize::new(0);
    let done = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..workers.min(jobs.len()) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(index) else {
                        break;
                    };
                    let result = run(job);
                    done.lock().unwrap().push((index, result));
                }
            });
        }
    });
    let mut done = done.into_inner().unwrap();
    done.sort_by_key(|(index, _)| *index);
    done.into_iter().map(|(_, result)| result).collect()
}

const WILDMATCH_SEEDS: [u64; 1] = [21];
struct Job {
    repo: GitRepo,
    alphabet: usize,
    fold: bool,
    first: usize,
    seed: u64,
}

/// The single patterns of every alphabet against `git`, with and without
/// folded case. The counts say that the generators reach both outcomes and
/// that most patterns are answered by the library; the rates are lower
/// with folded case, where an escaped capital and a class that holds a
/// capital without its small letter are `git`'s.
fn wildmatch(format: &'static str) {
    let (seeds, own) = seeds(&WILDMATCH_SEEDS);
    for seed in seeds {
        // Shown when the test fails: the seed to run again.
        eprintln!("seed {seed} ({format})");
        let ground = Ground::new(format);
        let mut jobs = Vec::new();
        for alphabet in 0..ALPHABETS.len() {
            for fold in [false, true] {
                for first in (0..PATTERNS).step_by(PER_REPOSITORY) {
                    let (repo, _) = ground.repo(fold, &[]);
                    // Other patterns for each object format.
                    let number = jobs.len() as u64 + if format == "sha1" { 1 } else { 1001 };
                    let mixed = number.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    jobs.push(Job {
                        repo,
                        alphabet,
                        fold,
                        first,
                        seed: seed.wrapping_mul(0xbf58_476d_1ce4_e5b9).wrapping_add(mixed) | 1,
                    });
                }
            }
        }
        let tallies = spread(&jobs, |job| {
            let (name, make) = ALPHABETS[job.alphabet];
            let mut random = Random(job.seed);
            let (asked, paths) = furnish(&job.repo.root, &mut random, make, job.first);
            let at = format!("seed {seed} ({format}, {name}, fold {})", job.fold);
            compare(&job.repo, &at, &asked, &paths)
        });

        let mut all = Tally::default();
        let mut each: BTreeMap<(usize, bool), Tally> = BTreeMap::new();
        for (job, tally) in jobs.iter().zip(tallies) {
            all.add(Tally {
                example: tally.example.clone(),
                ..tally
            });
            each.entry((job.alphabet, job.fold)).or_default().add(tally);
        }
        for ((alphabet, fold), tally) in &each {
            let name = ALPHABETS[*alphabet].0;
            eprintln!(
                "{format} {name} fold {fold}: {} patterns, {} pairs, {} matched by git, \
                 {} patterns and {} pairs read as git reads them, {} named otherwise, {} read \
                 otherwise, {} refused, {} apart where git matches an empty pattern",
                tally.patterns,
                tally.pairs,
                tally.matched,
                tally.answered,
                tally.answered_pairs,
                tally.named_otherwise,
                tally.read_otherwise,
                tally.refused,
                tally.empty_in_git
            );
            if let Some(example) = &tally.example {
                eprintln!("    as for {example}");
            }
            assert_eq!(tally.patterns, PATTERNS);
            if !own {
                continue;
            }
            assert!(tally.pairs >= 5 * PATTERNS, "{name} fold {fold}");
            assert!(tally.matched * 8 >= tally.pairs, "{name} fold {fold}");
            // Every pattern is read as `git` reads it, rule and all, or
            // refused; none is read in another way.
            assert_eq!(
                tally.read_otherwise + tally.named_otherwise,
                0,
                "{name} fold {fold}: as for {:?}",
                tally.example
            );
            assert_eq!(
                tally.answered + tally.refused + tally.empty_in_git,
                tally.patterns,
                "{name} fold {fold}"
            );
            // The refusals leave enough patterns to be compared; the
            // alphabet of folded shapes is refused most often.
            assert!(
                tally.answered * 3 >= tally.patterns,
                "{name} fold {fold}: {} refused",
                tally.refused
            );
        }
        eprintln!(
            "{format} in all: {} patterns, {} pairs, {} matched by git, {} patterns read as git \
             reads them, {} named otherwise, {} read otherwise",
            all.patterns,
            all.pairs,
            all.matched,
            all.answered,
            all.named_otherwise,
            all.read_otherwise
        );
        if !own {
            continue;
        }
        assert!(all.pairs >= 40 * PATTERNS);
    }
}

#[test]
fn one_pattern_matches_as_git_matches_it_in_sha1() {
    if alone!() {
        wildmatch("sha1");
    }
}

#[test]
fn one_pattern_matches_as_git_matches_it_in_sha256() {
    if alone!() {
        wildmatch("sha256");
    }
}

/// `git` 2.54 names the file of a rule `(null)`, or stops on a signal, when
/// one call asks for a deep path below one directory and then for a deeper
/// one below another. That is a defect of `git` and no rule of its walk:
/// asked for one path at a time it names the file, and so does the library
/// for both at once. The library is not made to doubt here, since the
/// doubt would be answered by that very call.
#[test]
fn deep_paths_asked_together_are_answered_as_git_answers_each_alone() {
    if !alone!() {
        return;
    }
    let ground = Ground::new("sha1");
    for fold in [false, true] {
        let files: [(&str, &[u8]); 2] = [("p/.gitignore", b"x\n"), ("q/.gitignore", b"x\n")];
        let (repo, _) = ground.repo(fold, &files);
        let paths = [
            [&b"p/"[..], &b"d/".repeat(34), b"x"].concat(),
            [&b"q/"[..], &b"d/".repeat(62), b"x"].concat(),
        ];
        let paths: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
        let sources = [&b"p/.gitignore"[..], b"q/.gitignore"];
        let wanted: Vec<Row> = (sources.iter())
            .map(|source| Some((source.to_vec(), 1, b"x".to_vec())))
            .collect();
        let alone: Result<Vec<Row>> = (paths.iter())
            .map(|path| Oracle(&repo).ignore_rules(&[path], "cannot ask"))
            .collect::<Result<Vec<_>>>()
            .map(|answers| answers.into_iter().flatten().map(row).collect());
        match alone {
            Ok(alone) => assert_eq!(alone, wanted, "fold {fold}"),
            // Other builds of `git` (2.39, and the one of the Linux runner)
            // stop on a signal for such a path even when it is asked alone;
            // the rule that decides it is then the one stated above.
            Err(crate::error::Error::Terminated { .. }) => {}
            Err(other) => panic!("fold {fold}: {other:?}"),
        }
        let found = repo.ignore_rules(&paths, "cannot ask").unwrap();
        let found: Vec<Row> = found.into_iter().map(row).collect();
        assert_eq!(found, wanted, "fold {fold}");
    }
}

/// Whether the `git` of a user with this character type finds a rule for
/// each path, asked as this program asks it.
#[cfg(target_os = "macos")]
fn ignored_in(repo: &GitRepo, character_type: &str, paths: &[&[u8]]) -> Vec<bool> {
    use std::io::Write;
    let mut child = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo.root)
        .args(["check-ignore", "-v", "-z", "--non-matching", "--no-index"])
        .arg("--stdin")
        .env_remove("LC_ALL")
        .env("LC_CTYPE", character_type)
        .env("LC_MESSAGES", "C")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for path in paths {
        input.write_all(&[path, &b"\0"[..]].concat()).unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    let fields: Vec<&[u8]> = output.stdout.split(|byte| *byte == 0).collect();
    assert_eq!(fields.len(), 4 * paths.len() + 1, "{character_type}");
    let sources = fields.iter().step_by(4).take(paths.len());
    sources.map(|source| !source.is_empty()).collect()
}

/// `git` folds case by the table of the user's character type where it
/// holds a name against a path, and the library folds ASCII. On macOS the
/// table of a UTF-8 locale folds the bytes 0xc0 to 0xde as the capitals
/// of Latin-1, and that of a character set of one byte may bring such a
/// byte to an ASCII letter. A pattern with such a capital is refused, and
/// so is folded case in such a locale. What is left is a path that is not
/// UTF-8, which no file system of macOS holds: there `git` finds a rule
/// that the program does not, so the program answers "not ignored", the
/// answer that refuses.
#[cfg(target_os = "macos")]
#[test]
fn git_folds_bytes_beyond_ascii_by_the_character_type_of_the_user() {
    if !alone!() {
        return;
    }
    /// A character type, a file and a path `git` matches there only.
    type Case = (&'static str, &'static [u8], &'static [u8], bool);
    let in_patterns: [Case; 5] = [
        ("en_US.UTF-8", b"a\xc9\n", b"d/a\xe9", true),
        ("en_US.UTF-8", b"*\xc9c\n", b"d/\xe9c", true),
        ("UTF-8", b"/a\xc9\n", b"d/a\xe9", true),
        // A pattern and a path that are both UTF-8.
        ("zh_CN.UTF-8", b"/\xc3\x89*\n", b"d/\xe3\x89\x80", true),
        // A path that is not UTF-8.
        (
            "en_US.UTF-8",
            b"notes-\xe3\x81\x82.txt\n",
            b"d/notes-\xc3\x81\x82.txt",
            false,
        ),
    ];
    let ground = Ground::new("sha1");
    for (character_type, file, path, refused) in in_patterns {
        let at = format!("\"{}\" ({character_type})", file.escape_ascii());
        let (repo, _) = ground.repo(true, &[("d/.gitignore", file)]);
        assert_eq!(ignored_in(&repo, character_type, &[path]), [true], "{at}");
        assert_eq!(ignored_in(&repo, "C", &[path]), [false], "{at}");
        let found = repo.ignore_rules(&[path], "cannot ask");
        match refused {
            true => {
                let error = found.unwrap_err().to_string();
                assert!(error.contains(UNSUPPORTED), "{at}: {error}");
            }
            false => assert_eq!(found.unwrap(), [None], "{at}"),
        }
        // Without folded case the bytes are held as they are by both.
        let (repo, _) = ground.repo(false, &[("d/.gitignore", file)]);
        assert_eq!(ignored_in(&repo, character_type, &[path]), [false], "{at}");
        assert_eq!(repo.ignore_rules(&[path], "cannot ask").unwrap(), [None]);
    }
    // A pattern of ASCII alone: no scan of the file can tell, so folded
    // case in such a locale is refused as a whole.
    let (repo, _) = ground.repo(true, &[("d/.gitignore", b"ix\n")]);
    let paths: [&[u8]; 3] = [b"d/\xddx", b"d/Ix", b"d/\xfdx"];
    let turkish = "tr_TR.ISO8859-9";
    assert_eq!(ignored_in(&repo, turkish, &paths), [true, true, false]);
    let refusal = crate::git::library::character_type_refusal(true, Some(turkish.as_bytes()));
    assert!(refusal.unwrap_err().to_string().contains(UNSUPPORTED));
    // In the C locale and in the UTF-8 ones the program's answer is
    // `git`'s for a pattern of ASCII.
    let found = repo.ignore_rules(&paths, "cannot ask").unwrap();
    let found: Vec<bool> = found.iter().map(Option::is_some).collect();
    assert_eq!(found, [false, true, false]);
    for sure in ["C", "UTF-8", "en_US.UTF-8", "tr_TR.UTF-8", "zh_CN.UTF-8"] {
        assert_eq!(ignored_in(&repo, sure, &paths), found, "{sure}");
        assert!(crate::git::library::character_type_refusal(true, Some(sure.as_bytes())).is_ok());
    }
}

#[rustfmt::skip]
const LINES: &[&str] = &[
    "a", "b", "c", "*", "*.log", "a/", "b/", "/a", "/b/", "a/b", "a/*", "**/c", "a/**", "!a", "!b",
    "!a/", "!b/", "!*", "!a/b", "!/a", "x", "x/", "!x", "!x/", "*/", "!*/", "/x/a", "x/a/", "!x/a",
    "c.log", "!c.log", "[ab]", "![ab]/", "?", "a/b/", "!a/b/", "/*", "!/*", "**/a/", "!**/a/", "A",
    "!B/", "#c", "", "\\!a", "b/c", "[Aa]", "![Bb]/", "[A-C]", "\\c", "x/[!Aa]", "\\a/\\b",
];
const DIRECTORIES: [&str; 9] = ["", "a", "b", "a/b", "x", "x/a", "a/a", "b/a", "a/b/c"];
const NAMES: [&str; 8] = ["a", "b", "c", "x", "c.log", "A", "B", "!a"];

fn lines(random: &mut Random, most: usize) -> String {
    let mut text = String::new();
    for _ in 0..1 + random.below(most) {
        text.push_str(LINES[random.below(LINES.len())]);
        text.push('\n');
    }
    text
}

/// Shown when the test fails while it is alive.
struct Described(String);

impl Drop for Described {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("{}", self.0);
        }
    }
}

const REPOSITORY_SEEDS: [u64; 1] = [31];
const REPOSITORIES: usize = 200;

/// Repositories with ignore files in several directories, an exclude file
/// and a file of the user, against `git`: which file is asked first, which
/// directory decides for what is below it, and what is never opened.
#[test]
fn random_repositories_are_walked_as_git_walks_them() {
    if !alone!() {
        return;
    }
    let (seeds, own) = seeds(&REPOSITORY_SEEDS);
    let grounds = FORMATS.map(Ground::new);
    for seed in seeds {
        eprintln!("seed {seed}");
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let (mut asked, mut matched, mut answered, mut folded) = (0, 0, 0, 0);
        let mut refused = 0;
        let mut otherwise: Vec<String> = Vec::new();
        for number in 0..REPOSITORIES {
            let format = FORMATS[number % 2];
            let fold = chance(&mut random, 40);
            let mut files: Vec<(String, String)> = Vec::new();
            for directory in DIRECTORIES {
                if chance(&mut random, 55) {
                    let name = Path::new(directory).join(".gitignore");
                    files.push((text(&name).to_owned(), lines(&mut random, 6)));
                }
            }
            // An empty file in place of the one `git init` writes.
            let excluded = match chance(&mut random, 50) {
                true => lines(&mut random, 3),
                false => String::new(),
            };
            files.push((INFO.to_owned(), excluded));
            if chance(&mut random, 50) {
                files.push((GLOBAL.to_owned(), lines(&mut random, 3)));
            }
            let described = Described(format!(
                "seed {seed}, repository {number} ({format}, fold {fold}): {files:?}"
            ));
            let content: Vec<(&str, &[u8])> = files
                .iter()
                .map(|(name, content)| (name.as_str(), content.as_bytes()))
                .collect();
            let (repo, _) = grounds[number % 2].repo(fold, &content);

            // The directories first, so that no file takes the name of one.
            for directory in DIRECTORIES {
                fs::create_dir_all(repo.root.join(directory)).unwrap();
            }
            let mut paths = BTreeSet::new();
            for directory in DIRECTORIES {
                let directory = repo.root.join(directory);
                let inside = directory.strip_prefix(&repo.root).unwrap();
                for name in NAMES {
                    if !chance(&mut random, 40) {
                        continue;
                    }
                    // A file, a directory or nothing, unless the name is
                    // taken already.
                    let _ = match random.below(3) {
                        0 if !directory.join(name).exists() => fs::write(directory.join(name), ""),
                        1 => fs::create_dir(directory.join(name)),
                        _ => Ok(()),
                    };
                    let path = text(&inside.join(name)).to_owned();
                    if chance(&mut random, 15) {
                        paths.insert(format!("{path}/"));
                    }
                    paths.insert(path);
                }
                if !inside.as_os_str().is_empty() {
                    if chance(&mut random, 30) {
                        paths.insert(format!("{}/", text(inside)));
                    }
                    paths.insert(text(inside).to_owned());
                }
            }
            let paths: Vec<&[u8]> = paths.iter().map(String::as_bytes).collect();
            let rows = |rules: Result<Vec<Option<DecidingRule>>>| -> Vec<Row> {
                rules.unwrap().into_iter().map(row).collect()
            };
            let rules = match repo.ignore_rules(&paths, "cannot ask") {
                Err(error) if error.to_string().contains(UNSUPPORTED) => {
                    refused += 1;
                    continue;
                }
                rules => rows(rules),
            };
            let by_git = rows(Oracle(&repo).ignore_rules(&paths, "cannot ask"));
            assert_eq!(rules.len(), paths.len());
            asked += paths.len();
            matched += by_git.iter().flatten().count();
            folded += usize::from(fold);
            match rules == by_git {
                true => answered += 1,
                false => otherwise.push(described.0.clone()),
            }
            drop(described);
        }
        eprintln!(
            "{REPOSITORIES} repositories, {folded} with folded case, {asked} paths, {matched} \
             with a rule, {answered} walked as git walks them, {refused} refused"
        );
        for other in &otherwise {
            eprintln!("    otherwise: {other}");
        }
        if own {
            assert!(asked >= 30 * REPOSITORIES && matched * 4 >= asked);
            assert!(folded * 4 >= REPOSITORIES);
            // Every repository is walked as `git` walks it, or refused.
            assert!(otherwise.is_empty(), "{otherwise:?}");
            assert_eq!(answered + refused, REPOSITORIES);
            assert!(refused * 10 <= REPOSITORIES, "{refused} refused");
        }
    }
}

/// What is asked after every change of [`an_edited_file_or_setting_is_seen_at_the_next_call`].
struct Fresh {
    root: &'static str,
    sub: &'static str,
    info: &'static str,
    /// The file of the user as `git` prints it, and its pattern.
    global: Option<(String, &'static str)>,
    /// The pattern of `new/.gitignore`.
    new: Option<&'static str>,
    fold: bool,
}

const ROOT_NAMES: [&str; 3] = ["one", "uno", "ein"];
const SUB_NAMES: [&str; 3] = ["two", "dos", "zwo"];
const INFO_NAMES: [&str; 3] = ["six", "sei", "sex"];
const GLOBAL_NAMES: [&str; 4] = ["ten", "dix", "dez", "elf"];
const NEW_NAME: &str = "neu";

impl Fresh {
    fn paths() -> Vec<String> {
        let mut paths = Vec::new();
        let top = ROOT_NAMES.iter().chain(&INFO_NAMES).chain(&GLOBAL_NAMES);
        for name in top {
            paths.extend([name.to_string(), name.to_uppercase()]);
        }
        for name in SUB_NAMES {
            paths.extend([
                format!("sub/{name}"),
                format!("sub/{}", name.to_uppercase()),
            ]);
        }
        paths.extend([format!("new/{NEW_NAME}"), "new/other".to_owned()]);
        paths
    }

    fn rows(&self) -> Vec<Row> {
        let same = |name: &str, pattern: &str| match self.fold {
            true => name.eq_ignore_ascii_case(pattern),
            false => name == pattern,
        };
        let rule = |source: &str, pattern: &str| {
            Some((source.as_bytes().to_vec(), 1, pattern.as_bytes().to_vec()))
        };
        let row = |path: &String| {
            if let Some(name) = path.strip_prefix("sub/") {
                return same(name, self.sub)
                    .then(|| rule("sub/.gitignore", self.sub))
                    .flatten();
            }
            if let Some(name) = path.strip_prefix("new/") {
                let new = self.new.filter(|new| same(name, new))?;
                return rule("new/.gitignore", new);
            }
            if same(path, self.root) {
                return rule(".gitignore", self.root);
            }
            if same(path, self.info) {
                return rule(".git/info/exclude", self.info);
            }
            let (source, global) = self
                .global
                .as_ref()
                .filter(|(_, global)| same(path, global))?;
            rule(source, global)
        };
        Self::paths().iter().map(row).collect()
    }

    /// The program and `git`, the library answering, give the rows of this state.
    fn check(&self, repo: &GitRepo, step: &str) {
        let paths = Self::paths();
        let paths: Vec<&[u8]> = paths.iter().map(String::as_bytes).collect();
        let rules = agree(repo, Expect::Same, |repo| {
            repo.ignore_rules(&paths, "cannot ask")
        });
        let rules: Vec<Row> = rules.unwrap().into_iter().map(row).collect();
        let wanted = self.rows();
        for ((path, found), wanted) in paths.iter().zip(&rules).zip(&wanted) {
            assert!(
                found == wanted,
                "after {step} (fold {}), \"{}\": {}, not {}",
                self.fold,
                path.escape_ascii(),
                shown(found),
                shown(wanted)
            );
        }
    }
}

/// Writes `content` into `file` as it is: the same file, the same length
/// and the same time of modification as before.
fn rewrite_in_place(file: &Path, content: &str) {
    let before = fs::metadata(file).unwrap();
    assert_eq!(before.len(), content.len() as u64);
    fs::write(file, content).unwrap();
    let written = fs::File::options().write(true).open(file).unwrap();
    written.set_modified(before.modified().unwrap()).unwrap();
    let after = fs::metadata(file).unwrap();
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    assert_eq!(after.len(), before.len());
}

/// Puts a new file with `content` in the place of `file`.
fn replace(file: &Path, content: &str) {
    let new = file.with_extension("new");
    fs::write(&new, content).unwrap();
    fs::rename(new, file).unwrap();
}

/// Nothing is kept between two calls on one `GitRepo` in one process: a
/// file rewritten with the same length at the same time, a file put in the
/// place of another, a setting changed by `git config` and a file that
/// comes or goes all show in the next answer, as they do with a new `git`
/// process.
#[test]
fn an_edited_file_or_setting_is_seen_at_the_next_call() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let ground = Ground::new(format);
        for fold in [false, true] {
            let (repo, global) = ground.repo(
                fold,
                &[
                    (".gitignore", b"one\n"),
                    ("sub/.gitignore", b"two\n"),
                    (INFO, b"six\n"),
                    (GLOBAL, b"ten\n"),
                ],
            );
            fs::create_dir(repo.root.join("new")).unwrap();
            let mut fresh = Fresh {
                root: ROOT_NAMES[0],
                sub: SUB_NAMES[0],
                info: INFO_NAMES[0],
                global: Some((text(&global).to_owned(), GLOBAL_NAMES[0])),
                new: None,
                fold,
            };
            fresh.check(&repo, "nothing");

            let line = |name: &str| format!("{name}\n");
            for (number, write) in [rewrite_in_place, replace].iter().enumerate() {
                let version = number + 1;
                write(&repo.root.join(".gitignore"), &line(ROOT_NAMES[version]));
                fresh.root = ROOT_NAMES[version];
                fresh.check(&repo, "the file of the root");

                write(&repo.root.join("sub/.gitignore"), &line(SUB_NAMES[version]));
                fresh.sub = SUB_NAMES[version];
                fresh.check(&repo, "the file of a directory");

                write(
                    &repo.root.join(".git/info/exclude"),
                    &line(INFO_NAMES[version]),
                );
                fresh.info = INFO_NAMES[version];
                fresh.check(&repo, "info/exclude");

                write(&global, &line(GLOBAL_NAMES[version]));
                fresh.global = Some((text(&global).to_owned(), GLOBAL_NAMES[version]));
                fresh.check(&repo, "the file of the user");
            }

            let other = global.with_extension("other");
            fs::write(&other, line(GLOBAL_NAMES[3])).unwrap();
            git(&repo, ["config", "core.excludesFile", text(&other)]);
            fresh.global = Some((text(&other).to_owned(), GLOBAL_NAMES[3]));
            fresh.check(&repo, "another core.excludesFile");

            // `git init` may have written the key as well.
            let turned = if fold { "false" } else { "true" };
            git(
                &repo,
                ["config", "--replace-all", "core.ignoreCase", turned],
            );
            fresh.fold = !fold;
            fresh.check(&repo, "another core.ignoreCase");

            // The file `XDG_CONFIG_HOME` then names does not exist.
            git(&repo, ["config", "--unset", "core.excludesFile"]);
            fresh.global = None;
            fresh.check(&repo, "no core.excludesFile");

            fs::write(repo.root.join("new/.gitignore"), line(NEW_NAME)).unwrap();
            fresh.new = Some(NEW_NAME);
            fresh.check(&repo, "a new file");

            fs::remove_file(repo.root.join("new/.gitignore")).unwrap();
            fresh.new = None;
            fresh.check(&repo, "a removed file");

            fs::remove_file(repo.root.join(".gitignore")).unwrap();
            fresh.root = "";
            fresh.check(&repo, "a removed file of the root");
        }
    }
}

const THREADS: usize = 8;
const CALLS: usize = 200;
const ONE: &str = "!*.a\nkeep\n*.b\n";
const OTHER: &str = "more\n!keep\n# c\n/f1.b\n*.c\n";

/// A repository and fifty paths, some of them decided by `sub/.gitignore`.
fn shared(ground: &Ground, fold: bool) -> (GitRepo, Vec<String>) {
    let files: [(&str, &[u8]); 4] = [
        (".gitignore", b"*.a\n!top3.a\n/sub/deep/\n"),
        ("sub/.gitignore", ONE.as_bytes()),
        (INFO, b"excluded\n"),
        (GLOBAL, b"*.c\n"),
    ];
    let (repo, _) = ground.repo(fold, &files);
    fs::create_dir_all(repo.root.join("sub/deep")).unwrap();
    let mut paths = Vec::new();
    for number in 0..12 {
        paths.extend([
            format!("sub/f{number}.a"),
            format!("sub/f{number}.b"),
            format!("top{number}.a"),
        ]);
    }
    #[rustfmt::skip]
    paths.extend([
        "sub/keep", "sub/more", "sub/deep/keep", "sub/deep/x.b", "keep", "more", "sub", "sub/",
        "sub/inner/more", "sub/x.c", "x.c", "excluded", "sub/excluded", "sub/KEEP",
    ].map(str::to_owned));
    assert_eq!(paths.len(), 50);
    (repo, paths)
}

fn asked_of_git(repo: &GitRepo, paths: &[&[u8]]) -> Vec<Row> {
    let rules = Oracle(repo).ignore_rules(paths, "cannot ask").unwrap();
    rules.into_iter().map(row).collect()
}

/// One call of the helper on this thread.
fn asked_first(repo: &GitRepo, paths: &[&[u8]]) -> Vec<Row> {
    let rules = repo.ignore_rules(paths, "cannot ask");
    rules.unwrap().into_iter().map(row).collect()
}

/// Threads that share one `GitRepo` each get `git`'s answer.
#[test]
fn threads_that_ask_at_once_get_the_answer_of_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let ground = Ground::new(format);
        for fold in [false, true] {
            let (repo, paths) = shared(&ground, fold);
            let paths: Vec<&[u8]> = paths.iter().map(String::as_bytes).collect();
            let wanted = asked_of_git(&repo, &paths);
            assert!(wanted.iter().flatten().count() >= 20);
            std::thread::scope(|scope| {
                for _ in 0..THREADS {
                    scope.spawn(|| {
                        for _ in 0..CALLS {
                            let rules = asked_first(&repo, &paths);
                            assert!(rules == wanted, "{format}, fold {fold}");
                        }
                    });
                }
            });
        }
    }
}

/// While a file is replaced again and again, every answer is `git`'s
/// answer for the content before or for the content after: no thread sees
/// half a file, an answer of an earlier call, or the rules of one content
/// under the lines of the other.
#[test]
fn threads_that_ask_while_a_file_is_replaced_see_one_of_its_contents() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let ground = Ground::new(format);
        let (repo, mut paths) = shared(&ground, false);
        // `git` reads the file of a directory again each time the paths
        // come back to that directory, so only a list that enters `sub`
        // once gets one content from it. The library reads a file once in
        // a call whatever the order.
        paths.sort_by_key(|path| !path.starts_with("sub/") || path == "sub/");
        let paths: Vec<&[u8]> = paths.iter().map(String::as_bytes).collect();
        let file = repo.root.join("sub/.gitignore");
        let spare = repo.root.join(".git/spare-ignore");
        let put = |content: &str| {
            fs::write(&spare, content).unwrap();
            fs::rename(&spare, &file).unwrap();
        };
        put(OTHER);
        let other = asked_of_git(&repo, &paths);
        put(ONE);
        let one = asked_of_git(&repo, &paths);
        let differing = one.iter().zip(&other).filter(|(one, other)| one != other);
        assert!(differing.count() >= 20);

        let finished = AtomicBool::new(false);
        let calls = AtomicUsize::new(0);
        let seen = [AtomicUsize::new(0), AtomicUsize::new(0)];
        let mut swaps = 0;
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..THREADS)
                .map(|_| {
                    scope.spawn(|| {
                        for _ in 0..CALLS {
                            let rules = asked_first(&repo, &paths);
                            let which = match rules {
                                rules if rules == one => 0,
                                rules if rules == other => 1,
                                rules => {
                                    finished.store(true, Ordering::Relaxed);
                                    let rows: Vec<String> = rules.iter().map(shown).collect();
                                    panic!("neither content ({format}): {rows:?}");
                                }
                            };
                            seen[which].fetch_add(1, Ordering::Relaxed);
                            calls.fetch_add(1, Ordering::Relaxed);
                        }
                    })
                })
                .collect();
            scope.spawn(|| {
                // Each content stays until a call that began under it has
                // ended, so both are seen.
                while !finished.load(Ordering::Relaxed) {
                    swaps += 1;
                    put(if swaps % 2 == 1 { OTHER } else { ONE });
                    let before = calls.load(Ordering::Relaxed);
                    while calls.load(Ordering::Relaxed) <= before + THREADS
                        && !finished.load(Ordering::Relaxed)
                    {
                        std::thread::yield_now();
                    }
                }
            });
            let ended = readers.into_iter().map(|reader| reader.join());
            let failed = ended.filter(|ended| ended.is_err()).count();
            finished.store(true, Ordering::Relaxed);
            assert_eq!(failed, 0);
        });
        let seen = seen.map(AtomicUsize::into_inner);
        eprintln!("{format}: {swaps} swaps, seen {seen:?}");
        assert_eq!(seen[0] + seen[1], THREADS * CALLS);
        assert!(
            seen[0] > 0 && seen[1] > 0,
            "only one content was ever seen in {swaps} swaps: {seen:?}"
        );
    }
}
