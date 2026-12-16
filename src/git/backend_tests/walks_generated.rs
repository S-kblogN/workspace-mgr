//! Generated work trees against `git ls-files`: files, empty directories,
//! links, repositories of their own and files that name one, ignore files
//! at several depths, an index that holds some of the paths, unresolved
//! ones and submodules, and pathspecs of every kind, listed in each of the
//! ways the program asks for.

use std::fs;
use std::os::unix::ffi::OsStrExt;

use super::generated::seeds;
use super::index_writes::{Bench, chance, pick, same_or_refused};
use super::trees::Random;
use super::*;
use crate::git::library::Untracked;
use crate::process::run_bytes;

const SEEDS_OWN: [u64; 2] = [5, 1031];
const CASES: usize = 60;

/// The names of the work tree, some only in one case or another, some
/// composed and decomposed, one no text.
fn names() -> Vec<&'static [u8]> {
    let mut names: Vec<&'static [u8]> = vec![
        b"a",
        b"A",
        b"b",
        b"a.log",
        b"keep.log",
        b"build",
        b"Build",
        b"d",
        b"d-",
        b"d0",
        b"e",
        b"x y",
        b"*",
        b"sub",
        "\u{e9}".as_bytes(),
        "e\u{301}".as_bytes(),
        "\u{1100}\u{1161}".as_bytes(),
    ];
    // Names that are no text are refused by the file systems of macOS.
    if !cfg!(target_os = "macos") {
        names.push(b"n\xff");
    }
    names
}

/// The lines of the ignore files.
const RULES: [&str; 26] = [
    "*.log",
    "!keep.log",
    "build/",
    "/build",
    "build",
    "d/",
    "d",
    "e",
    "**/b",
    "a*",
    "*",
    "!*/",
    "!d/",
    "B*",
    "sub",
    "sub/",
    "d/*",
    "!d/a",
    "x y",
    "/d/e",
    "*/",
    "!a",
    "\u{e9}",
    "e\u{301}",
    "[ab]",
    "!b",
];

/// [`same_or_refused`] for a listing of the work tree. The walk starts at
/// the leading directories that the pathspecs that do not exclude share,
/// which Git 2.56 finds from the first of them; earlier releases find them
/// from the first pathspec, as the program does, and so start at the top
/// where that one excludes, where a listing of ignored directories may name
/// one that no pathspec names. From 2.56 on, `git` is held there to what
/// the program lists with the exclusions put last.
fn listed_or_refused(repo: &GitRepo, listing: Untracked, pathspecs: &[String]) -> bool {
    let query = |side: &dyn Queries| side.ls_files(None, listing, pathspecs);
    let leading = pathspecs.first().is_some_and(|first| excludes(first));
    if !leading || !git_at_least(2, 56) {
        return same_or_refused(repo, query);
    }
    let own = agree(repo, Expect::Own, query);
    if let Err(error) = &own
        && error.contains(UNSUPPORTED)
    {
        eprintln!("refused: {error}");
        return true;
    }
    let (excluding, selecting): (Vec<&String>, Vec<&String>) =
        pathspecs.iter().partition(|pathspec| excludes(pathspec));
    let last: Vec<String> = selecting.into_iter().chain(excluding).cloned().collect();
    let found = agree(repo, Expect::Own, |side| {
        side.ls_files(None, listing, &last)
    });
    let git = query(&Oracle(repo)).map_err(|error| untraced(&error.to_string()));
    if found.is_ok() || git.is_ok() {
        assert_eq!(
            found,
            git,
            "the program, with the exclusions last, and git disagree at {}",
            repo.root.display()
        );
    }
    false
}

/// Whether a pathspec excludes: the magic word `exclude`, or `!` or `^`
/// among the short magic.
fn excludes(pathspec: &str) -> bool {
    if let Some(long) = pathspec.strip_prefix(":(") {
        let words = long.split(')').next().unwrap_or_default();
        return words.split(',').any(|word| word == "exclude");
    }
    let Some(short) = pathspec.strip_prefix(':') else {
        return false;
    };
    short
        .chars()
        .take_while(|magic| matches!(magic, '/' | '!' | '^'))
        .any(|magic| magic != '/')
}

/// The pathspecs the listings are asked with.
const PATHSPECS: [&str; 30] = [
    ".",
    "d",
    "d/",
    ":(literal)d",
    ":(literal)d/e",
    ":(glob)d/*",
    ":(glob)**/a",
    "*.log",
    ":(exclude)*.log",
    ":!d",
    ":^build",
    ":(icase)D",
    ":(icase)build/a",
    "a*",
    "d/e",
    ":(top)d",
    "x y",
    ":(literal)a*",
    "build",
    "sub",
    "sub/a",
    "d*",
    "?",
    "[ab]",
    "e\u{301}",
    "\u{e9}",
    ":(exclude,literal)d/a",
    ":/d",
    "d/e/",
    "*",
];

/// What makes up a case: the paths written, what was staged, the rules,
/// the settings; shown when the two sides disagree.
struct Case {
    shown: Vec<String>,
}

/// A repository of its own at `directory`: a `HEAD`, objects and refs are
/// what `git` looks for.
fn fake_repository(directory: &Path) {
    fs::create_dir_all(directory.join("objects")).unwrap();
    fs::create_dir_all(directory.join("refs")).unwrap();
    fs::write(directory.join("HEAD"), "ref: refs/heads/main\n").unwrap();
}

/// Writes an ignore file of random rules at `file`, where its directory
/// can be made.
fn write_rules(random: &mut Random, file: &Path) -> Option<String> {
    let mut text = String::new();
    for _ in 0..1 + random.below(4) {
        let mut rule = pick(random, &RULES);
        // Rules that are no ASCII are refused while case is folded.
        if !rule.is_ascii() && chance(random, 70) {
            rule = "a*";
        }
        text += rule;
        text.push('\n');
    }
    fs::create_dir_all(file.parent().unwrap()).ok()?;
    fs::write(file, &text).ok()?;
    Some(text)
}

/// A path of one to three names below `directories`.
fn random_path(random: &mut Random, names: &[&'static [u8]]) -> Vec<u8> {
    let mut path = Vec::new();
    for number in 0..1 + random.below(3) {
        if number > 0 {
            path.push(b'/');
        }
        path.extend_from_slice(pick(random, names));
    }
    path
}

fn below(root: &Path, path: &[u8]) -> PathBuf {
    root.join(std::ffi::OsStr::from_bytes(path))
}

/// Empties the work tree of everything but `.git`.
fn cleared(root: &Path) {
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        match entry.file_type().unwrap().is_dir() {
            true => fs::remove_dir_all(path).unwrap(),
            false => fs::remove_file(path).unwrap(),
        }
    }
}

/// Writes a random work tree, ignore files and an index; gives the case.
fn written(random: &mut Random, bench: &mut Bench<'_>) -> Case {
    let root = bench.repo.root.clone();
    let names = names();
    cleared(&root);
    let mut shown = Vec::new();
    let mut files: Vec<Vec<u8>> = Vec::new();
    for _ in 0..random.below(14) {
        let path = random_path(random, &names);
        let place = below(&root, &path);
        if place.symlink_metadata().is_ok() {
            continue;
        }
        let parent = place.parent().unwrap();
        // A leading name may be a file already.
        if fs::create_dir_all(parent).is_err() {
            continue;
        }
        match random.below(10) {
            0 => {
                if fs::create_dir(&place).is_ok() {
                    shown.push(format!("empty {}", path.escape_ascii()));
                }
            }
            1 => {
                let target = pick(random, &["d", "../d", "a", "missing"]);
                if std::os::unix::fs::symlink(target, &place).is_ok() {
                    shown.push(format!("link {} -> {target}", path.escape_ascii()));
                    files.push(path);
                }
            }
            2 => {
                fake_repository(&place.join(".git"));
                fs::write(place.join("inner"), "inner\n").unwrap();
                shown.push(format!("repository {}", path.escape_ascii()));
            }
            3 => {
                let stored = root.join(".git/elsewhere");
                fake_repository(&stored);
                if fs::create_dir(&place).is_ok() {
                    fs::write(
                        place.join(".git"),
                        format!("gitdir: {}\n", stored.display()),
                    )
                    .unwrap();
                    shown.push(format!("gitfile {}", path.escape_ascii()));
                }
            }
            _ => {
                if fs::write(&place, b"content\n").is_ok() {
                    files.push(path);
                }
            }
        }
    }
    shown.push(format!(
        "files {:?}",
        files
            .iter()
            .map(|path| path.escape_ascii().to_string())
            .collect::<Vec<_>>()
    ));
    for directory in ["", "d", "d/e", "build", "sub"] {
        if !chance(random, 35) {
            continue;
        }
        let place = root.join(directory);
        if place.symlink_metadata().is_ok_and(|found| !found.is_dir()) {
            continue;
        }
        let file = place.join(".gitignore");
        if file.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(text) = write_rules(random, &file) {
            shown.push(format!("{directory}/.gitignore: {text:?}"));
        }
    }
    let info = root.join(".git/info/exclude");
    let _ = fs::remove_file(&info);
    if chance(random, 30) {
        let text = write_rules(random, &info).unwrap();
        shown.push(format!("info/exclude: {text:?}"));
    }
    // The index: some of the files, paths the work tree lacks, submodules
    // and unresolved paths.
    let mut staged: Vec<(&str, Vec<u8>, Vec<u8>)> = Vec::new();
    for path in &files {
        if chance(random, 40) {
            staged.push(("100644", path.clone(), b"content\n".to_vec()));
        }
    }
    for _ in 0..random.below(4) {
        let path = random_path(random, &names);
        let mode = pick(random, &["100644", "160000"]);
        let content = match mode {
            "160000" => "1".repeat(40).into_bytes(),
            _ => b"staged\n".to_vec(),
        };
        staged.push((mode, path, content));
    }
    staged.sort_by(|one, two| one.1.cmp(&two.1));
    staged.dedup_by(|one, two| one.1 == two.1);
    // `git` refuses a path below a file it holds.
    let mut kept: Vec<(&str, Vec<u8>, Vec<u8>)> = Vec::new();
    for entry in staged {
        let clashes = kept.iter().any(|held| {
            let (short, long) = match held.1.len() < entry.1.len() {
                true => (&held.1, &entry.1),
                false => (&entry.1, &held.1),
            };
            long.starts_with(short) && long.get(short.len()) == Some(&b'/')
        });
        if !clashes {
            kept.push(entry);
        }
    }
    shown.push(format!(
        "staged {:?}",
        kept.iter()
            .map(|(mode, path, _)| format!("{mode} {}", path.escape_ascii()))
            .collect::<Vec<_>>()
    ));
    bench.staged(".git/index", &kept);
    if chance(random, 20) && !kept.is_empty() {
        let (_, path, _) = &kept[random.below(kept.len())];
        let id = git_fed(&bench.repo, &["hash-object", "-w", "--stdin"], b"theirs\n");
        let mut input = Vec::new();
        for stage in [1, 3] {
            input.extend_from_slice(format!("100644 {id} {stage}\t").as_bytes());
            input.extend_from_slice(path);
            input.push(0);
        }
        let environment = BTreeMap::from([(
            "GIT_INDEX_FILE".to_owned(),
            root.join(".git/index").display().to_string(),
        )]);
        run_bytes(
            "git",
            ["update-index", "-z", "--index-info"],
            &root,
            &environment,
            Some(&input),
            true,
        )
        .unwrap();
        shown.push(format!("unresolved {}", path.escape_ascii()));
    }
    Case { shown }
}

/// The listings the program asks for, and the ones `git` answers that
/// are in between.
const LISTINGS: [Untracked; 6] = [
    Untracked {
        cached: true,
        others: true,
        ignored: false,
        directory: false,
    },
    Untracked {
        cached: false,
        others: true,
        ignored: true,
        directory: true,
    },
    Untracked {
        cached: false,
        others: true,
        ignored: false,
        directory: false,
    },
    Untracked {
        cached: false,
        others: true,
        ignored: false,
        directory: true,
    },
    Untracked {
        cached: false,
        others: true,
        ignored: true,
        directory: false,
    },
    Untracked {
        cached: true,
        others: false,
        ignored: true,
        directory: false,
    },
];

/// Random work trees listed by the program and by `git ls-files`.
#[test]
fn random_work_trees_are_listed_as_git_lists_them() {
    if !alone!() {
        return;
    }
    let (seeds, own) = seeds(&SEEDS_OWN);
    for seed in seeds {
        eprintln!("seed {seed}");
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let directory = tempfile::tempdir().unwrap();
        let repo = init(&directory.path().canonicalize().unwrap(), "sha1");
        let mut bench = Bench::new(&repo);
        let (mut refused, mut listed, mut hidden) = (0, 0, 0);
        for number in 0..CASES {
            let mut extra = Vec::new();
            if chance(&mut random, 50) {
                let fold = pick(&mut random, &["true", "false"]);
                extra.push(("core.ignoreCase".to_owned(), fold.to_owned()));
            }
            if chance(&mut random, 50) {
                let compose = pick(&mut random, &["true", "false"]);
                extra.push(("core.precomposeUnicode".to_owned(), compose.to_owned()));
            }
            bench.settings(&extra);
            let case = written(&mut random, &mut bench);
            for listing in LISTINGS {
                let mut pathspecs = Vec::new();
                for _ in 0..random.below(3) {
                    pathspecs.push(pick(&mut random, &PATHSPECS).to_owned());
                }
                eprintln!(
                    "case {number}: {:?} settings {extra:?} listing {listing:?} pathspecs \
                     {pathspecs:?}",
                    case.shown
                );
                let query = |side: &dyn Queries| side.ls_files(None, listing, &pathspecs);
                if listed_or_refused(&bench.repo, listing, &pathspecs) {
                    refused += 1;
                } else if let Ok(found) = agree(&bench.repo, Expect::Own, query) {
                    listed += found.len();
                }
            }
            // Whether `git check-ignore` hides a path, with the index.
            let names = names();
            for _ in 0..4 {
                let path = random_path(&mut random, &names);
                let Ok(path) = String::from_utf8(path) else {
                    continue;
                };
                eprintln!("case {number}: {:?} check-ignore {path:?}", case.shown);
                let query = |side: &dyn Queries| side.ignores_untracked(&path);
                if !same_or_refused(&bench.repo, query) {
                    hidden += usize::from(agree(&bench.repo, Expect::Own, query) == Ok(true));
                }
            }
        }
        eprintln!("refused {refused}, listed {listed}, hidden {hidden}");
        if own {
            assert!(refused < CASES, "{refused}");
            assert!(listed > CASES * 6, "{listed}");
            assert!(hidden > CASES / 10, "{hidden}");
        }
    }
}
