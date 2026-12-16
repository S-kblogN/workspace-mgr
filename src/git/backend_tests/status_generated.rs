//! Generated work trees against `git status --short`: an index against a
//! commit or against none, files that changed, that did not, or that
//! changed while the stat data the index keeps stayed, in the second the
//! index was written or long before, line ends and a filter that convert,
//! executable bits, links and directories where files were, paths added
//! with intent to add, unresolved paths, submodules without a checkout,
//! untracked and ignored files and directories, renames in the index and
//! in the work tree, the settings of renames and of the comparison, names
//! `git` quotes, with the checkout's index and a private one, in each of
//! the ways the program asks. The same work trees are added to their
//! indexes by the program and by `git add -A`, with the pathspecs and
//! exclusions of scopes and others.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, SystemTime};

use super::generated::seeds;
use super::index_writes::{Bench, chance, pick, same_or_refused};
use super::trees::Random;
use super::*;
use crate::git::library::{IgnoredFiles, StatusRequest, UntrackedFiles};
use crate::process::run_bytes;

const SEEDS_OWN: [u64; 2] = [8, 1031];
const SEEDS_ADD_OWN: [u64; 2] = [5, 2027];
const CASES: usize = 30;

/// The names of the work tree, some that `git` quotes.
const NAMES: [&str; 14] = [
    "a.txt",
    "b.txt",
    "c.log",
    "keep.log",
    "e",
    "x y.txt",
    "q\"uote",
    "back\\slash",
    "tab\there",
    "\u{e9}.txt",
    "n.up",
    "crlf.txt",
    "data.bin",
    "ignored.tmp",
];

/// The directories the files are in.
const DIRECTORIES: [&str; 5] = ["", "", "d/", "sub/", "sub/deep/"];

/// Lines of the files; files of many lines are found again when they move.
const LINES: [&[u8]; 12] = [
    b"the first line of a file\n",
    b"a second line that is longer than the first\n",
    b"lower case text that a filter makes upper\n",
    b"a line with a carriage return\r\n",
    b"\x00binary\x01\x02\n",
    b"short\n",
    b"same size A\n",
    b"same size B\n",
    b"\n",
    b"line ends with nothing",
    b"one more line of text\n",
    b"and the last of them\n",
];

const RULES: [&str; 10] = [
    "*.log",
    "!keep.log",
    "*.tmp",
    "build/",
    "ign*",
    "d/*.tmp",
    "sub/deep/",
    "/e",
    "**/x y.txt",
    "new*",
];

const ATTRIBUTES: [&str; 8] = [
    "*.up filter=up",
    "*.txt text",
    "crlf.txt eol=crlf",
    "*.bin binary",
    "*.txt -text",
    "* text=auto",
    "*.log text eol=lf",
    "data.bin -diff",
];

/// The pathspecs the program and the tests ask with.
const PATHSPECS: [&str; 16] = [
    "d",
    "d/",
    ":(literal)d",
    ":(literal)x y.txt",
    "sub",
    ":(literal)sub/deep",
    "*.txt",
    ":(exclude)*.log",
    ":(glob)**/a.txt",
    "new",
    "moved",
    "e",
    "\u{e9}.txt",
    ":(literal)tab\there",
    "*",
    ".",
];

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

/// Gives the file at `path` the time of modification `when`.
fn timed(path: &Path, when: SystemTime) {
    if let Ok(file) = fs::File::open(path) {
        let _ = file.set_times(fs::FileTimes::new().set_modified(when).set_accessed(when));
    }
}

fn content(random: &mut Random) -> Vec<u8> {
    let mut content = Vec::new();
    for _ in 0..random.below(9) {
        content.extend_from_slice(pick(random, &LINES));
    }
    content
}

/// Runs `git` at the root, with the index file `index` where one is
/// given; whether it succeeded.
fn run(root: &Path, index: Option<&str>, args: &[&str], input: Option<&[u8]>) -> bool {
    let mut environment = BTreeMap::new();
    if let Some(index) = index {
        environment.insert(
            "GIT_INDEX_FILE".to_owned(),
            root.join(index).display().to_string(),
        );
    }
    run_bytes("git", args, root, &environment, input, false).is_ok_and(|output| output.code == 0)
}

/// The settings of a case.
fn settings(random: &mut Random) -> Vec<(String, String)> {
    let mut extra = vec![("filter.up.clean".to_owned(), "tr a-z A-Z".to_owned())];
    for (key, values) in [
        ("core.autocrlf", &["true", "false", "input"][..]),
        ("core.fileMode", &["true", "false"]),
        ("core.symlinks", &["true", "false"]),
        ("core.trustctime", &["true", "false"]),
        ("core.checkStat", &["default", "minimal"]),
        ("core.quotePath", &["true", "false"]),
        ("status.renames", &["true", "false", "copies"]),
        ("diff.renames", &["true", "false", "copies"]),
        ("status.renameLimit", &["0", "1", "1000"]),
        ("diff.renameLimit", &["1", "1000"]),
        ("status.showUntrackedFiles", &["no", "normal", "all"]),
    ] {
        if chance(random, 30) {
            extra.push((key.to_owned(), pick(random, values).to_owned()));
        }
    }
    // A second value, which `git` may or may not take.
    if chance(random, 15) {
        let value = pick(random, &["true", "false", "copies"]);
        extra.push(("diff.renames".to_owned(), value.to_owned()));
    }
    extra
}

/// Writes the case: a commit (or none), an index, changes to both, and the
/// files the index does not hold; gives what it did and the index file the
/// program is to be asked with.
fn written(random: &mut Random, root: &Path) -> (Vec<String>, Option<&'static str>) {
    let mut shown = Vec::new();
    cleared(root);
    for index in [".git/index", ".git/private"] {
        let _ = fs::remove_file(root.join(index));
    }
    let unborn = chance(random, 15);
    let branch = if unborn {
        "refs/heads/unborn"
    } else {
        "refs/heads/main"
    };
    if unborn {
        run(root, None, &["update-ref", "-d", "refs/heads/unborn"], None);
    }
    assert!(run(root, None, &["symbolic-ref", "HEAD", branch], None));
    shown.push(format!("HEAD {branch}"));
    let past = SystemTime::now() - Duration::from_secs(1000);
    // The files of the commit, written long ago or just now.
    let mut files: Vec<String> = Vec::new();
    for _ in 0..random.below(9) {
        let path = format!("{}{}", pick(random, &DIRECTORIES), pick(random, &NAMES));
        if files.contains(&path) {
            continue;
        }
        let place = root.join(&path);
        fs::create_dir_all(place.parent().unwrap()).unwrap();
        let body = content(random);
        fs::write(&place, &body).unwrap();
        if chance(random, 60) {
            timed(&place, past);
        }
        shown.push(format!(
            "base {path:?}: {:?}",
            body.escape_ascii().to_string()
        ));
        files.push(path);
    }
    for directory in ["", "d/"] {
        if chance(random, 50) {
            let mut text = String::new();
            for _ in 0..1 + random.below(3) {
                text += pick(random, &RULES);
                text.push('\n');
            }
            fs::create_dir_all(root.join(directory)).unwrap();
            fs::write(root.join(directory).join(".gitignore"), &text).unwrap();
            shown.push(format!("{directory}.gitignore {text:?}"));
        }
    }
    if chance(random, 60) {
        let mut text = String::new();
        for _ in 0..1 + random.below(3) {
            text += pick(random, &ATTRIBUTES);
            text.push('\n');
        }
        fs::write(root.join(".gitattributes"), &text).unwrap();
        shown.push(format!(".gitattributes {text:?}"));
    }
    run(root, None, &["add", "-A"], None);
    if chance(random, 10) {
        let id = "1".repeat(
            if fs::read_to_string(root.join(".git/config"))
                .unwrap()
                .contains("sha256")
            {
                64
            } else {
                40
            },
        );
        let entry = format!("160000,{id},sub/module");
        run(
            root,
            None,
            &["update-index", "--add", "--cacheinfo", &entry],
            None,
        );
        match random.below(3) {
            0 => fs::create_dir_all(root.join("sub/module")).unwrap(),
            1 => {
                fs::create_dir_all(root.join("sub")).unwrap();
                fs::write(root.join("sub/module"), "a file\n").unwrap();
            }
            _ => {}
        }
        shown.push("submodule sub/module".to_owned());
    }
    if !unborn {
        assert!(run(
            root,
            None,
            &["commit", "-q", "--allow-empty", "--no-verify", "-m", "base"],
            None
        ));
    }
    // Changes to the work tree and the index.
    for path in &files {
        let place = root.join(path);
        let before = fs::symlink_metadata(&place).ok();
        let what = random.below(16);
        match what {
            0 => {
                let mut body = fs::read(&place).unwrap_or_default();
                body.extend_from_slice(b"more\n");
                fs::write(&place, body).unwrap();
            }
            1 => {
                // The same size, the time of modification kept: only the
                // time of change may tell.
                let body = fs::read(&place).unwrap_or_default();
                let swapped: Vec<u8> = body
                    .iter()
                    .map(|byte| match byte {
                        b'A' => b'B',
                        b'B' => b'A',
                        b'a' => b'b',
                        other => *other,
                    })
                    .collect();
                fs::write(&place, swapped).unwrap();
                if let Some(modified) = before.as_ref().and_then(|found| found.modified().ok()) {
                    timed(&place, modified);
                }
            }
            2 => timed(
                &place,
                SystemTime::now() - Duration::from_secs(random.below(5000) as u64),
            ),
            3 => fs::remove_file(&place).unwrap(),
            4 => {
                let mode = fs::metadata(&place).unwrap().permissions().mode() ^ 0o111;
                fs::set_permissions(&place, fs::Permissions::from_mode(mode)).unwrap();
            }
            5 => {
                fs::remove_file(&place).unwrap();
                std::os::unix::fs::symlink(pick(random, &["elsewhere", "a.txt", "../d"]), &place)
                    .unwrap();
            }
            6 => {
                fs::remove_file(&place).unwrap();
                fs::create_dir(&place).unwrap();
                if chance(random, 50) {
                    fs::write(place.join("inside"), "inside\n").unwrap();
                }
            }
            7 | 8 => {
                // Moved, staged or not.
                let moved = format!("moved/{}", pick(random, &NAMES));
                fs::create_dir_all(root.join("moved")).unwrap();
                if fs::rename(&place, root.join(&moved)).is_ok() {
                    if what == 7 {
                        run(root, None, &["add", "-A", "--", path, &moved], None);
                    }
                    shown.push(format!("moved {path:?} to {moved:?} staged {}", what == 7));
                }
                continue;
            }
            9 => {
                let mut body = fs::read(&place).unwrap_or_default();
                body.extend_from_slice(b"staged\n");
                fs::write(&place, &body).unwrap();
                run(root, None, &["add", "--", path], None);
                if chance(random, 50) {
                    body.extend_from_slice(b"and after\n");
                    fs::write(&place, &body).unwrap();
                }
            }
            10 => {
                run(root, None, &["rm", "--cached", "-q", "--", path], None);
            }
            11 => {
                // Line ends only.
                let body = fs::read(&place).unwrap_or_default();
                let mut turned = Vec::new();
                for byte in body {
                    match byte {
                        b'\r' => {}
                        b'\n' => turned.extend_from_slice(b"\r\n"),
                        other => turned.push(other),
                    }
                }
                fs::write(&place, turned).unwrap();
            }
            _ => continue,
        }
        shown.push(format!("change {what} of {path:?}"));
    }
    // Files the index does not hold, some added with intent to add.
    for _ in 0..random.below(5) {
        let path = format!(
            "{}{}",
            pick(random, &["", "d/", "new/", "build/", "sub/deep/"]),
            pick(
                random,
                &[
                    "new.txt", "new.log", "ign.tmp", "x y.txt", "keep.log", "big.bin"
                ]
            )
        );
        let place = root.join(&path);
        if fs::create_dir_all(place.parent().unwrap()).is_err() || place.exists() {
            continue;
        }
        let body = content(random);
        if fs::write(&place, &body).is_err() {
            continue;
        }
        let intent = chance(random, 25) && run(root, None, &["add", "-N", "--", &path], None);
        shown.push(format!("new {path:?} intent {intent}"));
    }
    if chance(random, 20) {
        fs::create_dir_all(root.join("empty/deeper")).unwrap();
        shown.push("empty directories".to_owned());
    }
    // An unresolved path.
    if chance(random, 15) {
        let path = format!("{}{}", pick(random, &DIRECTORIES), pick(random, &NAMES));
        let id = git_fed_root(root, &["hash-object", "-w", "--stdin"], b"theirs\n");
        let mut input = Vec::new();
        for stage in [1, 2, 3] {
            if chance(random, 70) {
                input.extend_from_slice(format!("100644 {id} {stage}\t{path}").as_bytes());
                input.push(0);
            }
        }
        if !input.is_empty() {
            let mut removal = format!("0 {} 0\t{path}", "0".repeat(id.len())).into_bytes();
            removal.push(0);
            removal.extend_from_slice(&input);
            run(
                root,
                None,
                &["update-index", "-z", "--index-info"],
                Some(&removal),
            );
            shown.push(format!("unresolved {path:?}"));
        }
    }
    // A private index, as the program builds one: from the commit, with
    // some paths of the work tree added.
    let mut private = None;
    if !unborn && chance(random, 30) {
        run(root, Some(".git/private"), &["read-tree", "HEAD"], None);
        for path in &files {
            if chance(random, 40) {
                run(root, Some(".git/private"), &["add", "-A", "--", path], None);
            }
        }
        private = Some(".git/private");
        shown.push("private index".to_owned());
    }
    (shown, private)
}

fn git_fed_root(root: &Path, args: &[&str], input: &[u8]) -> String {
    let output = run_bytes("git", args, root, &BTreeMap::new(), Some(input), true).unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn request(random: &mut Random) -> StatusRequest {
    let untracked = pick(
        random,
        &[
            None,
            Some(UntrackedFiles::No),
            Some(UntrackedFiles::Normal),
            Some(UntrackedFiles::Normal),
            Some(UntrackedFiles::All),
            Some(UntrackedFiles::All),
        ],
    );
    // `git` refuses to list ignored paths that match without untracked
    // ones, which the program never asks for.
    let ignored = match untracked {
        Some(UntrackedFiles::Normal | UntrackedFiles::All) => pick(
            random,
            &[
                IgnoredFiles::No,
                IgnoredFiles::No,
                IgnoredFiles::Traditional,
                IgnoredFiles::Matching,
            ],
        ),
        _ => pick(
            random,
            &[
                IgnoredFiles::No,
                IgnoredFiles::No,
                IgnoredFiles::Traditional,
            ],
        ),
    };
    StatusRequest {
        untracked,
        ignored,
        renames: chance(random, 80),
        nul: chance(random, 50),
    }
}

/// Random work trees and indexes listed by the program and by `git status`.
#[test]
fn random_work_trees_are_listed_as_git_status_lists_them() {
    if !alone!() {
        return;
    }
    let (seeds, own) = seeds(&SEEDS_OWN);
    for seed in seeds {
        eprintln!("seed {seed}");
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let directory = tempfile::tempdir().unwrap();
        let format = if seed % 2 == 0 { "sha1" } else { "sha256" };
        let repo = init(&directory.path().canonicalize().unwrap(), format);
        let root = repo.root.clone();
        let bench = Bench::new(&repo);
        let (mut refused, mut lines, mut moved, mut kinds) = (0, 0, 0, BTreeSet::new());
        for number in 0..CASES {
            let extra = settings(&mut random);
            bench.settings(&extra);
            let (shown, private) = written(&mut random, &root);
            for _ in 0..4 {
                let request = request(&mut random);
                let mut pathspecs = Vec::new();
                for _ in 0..random.below(3) {
                    pathspecs.push(pick(&mut random, &PATHSPECS).to_owned());
                }
                let index = match private {
                    Some(private) if chance(&mut random, 70) => Some(Path::new(private)),
                    _ => None,
                };
                eprintln!(
                    "case {number}: settings {extra:?} {shown:?} request {request:?} index \
                     {index:?} pathspecs {pathspecs:?}"
                );
                let query = |side: &dyn Queries| side.status(index, request, &pathspecs);
                if same_or_refused(&bench.repo, query) {
                    refused += 1;
                    continue;
                }
                let Ok(printed) = agree(&bench.repo, Expect::Own, query) else {
                    continue;
                };
                let end = if request.nul { 0 } else { b'\n' };
                for line in printed.split(|byte| *byte == end) {
                    if line.len() > 3 && line[2] == b' ' {
                        lines += 1;
                        kinds.insert(line[..2].to_vec());
                        moved += usize::from(line[0] == b'R' || line[1] == b'R');
                    }
                }
            }
        }
        let kinds: Vec<String> = kinds
            .iter()
            .map(|kind| kind.escape_ascii().to_string())
            .collect();
        eprintln!("refused {refused}, lines {lines}, renamed {moved}, kinds {kinds:?}");
        if own {
            assert!(refused < CASES, "{refused}");
            assert!(lines > CASES * 8, "{lines}");
            assert!(moved > 0, "{moved}");
            assert!(kinds.len() > 12, "{kinds:?}");
        }
    }
}

/// Pathspecs for `git add` of paths most cases have.
const ADDED: [&str; 8] = [".", "*", "d", "d/", ":(literal)d", "sub", "sub/", "*.txt"];

/// Pathspecs for `git add` of paths few cases have: one that names
/// nothing makes it fail before it adds anything.
const ADDED_RARELY: [&str; 6] = [
    ":(literal)sub/deep",
    ":(glob)**/a.txt",
    "*y.txt",
    "*here",
    "*\u{e9}*",
    "new",
];

/// Exclusions for `git add`.
const EXCLUSIONS: [&str; 5] = [
    ":(exclude)*.log",
    ":(exclude,literal)d/b.txt",
    ":(exclude)sub",
    ":(top,exclude,glob).workspace-mgr/[l]ocal/**",
    ":(exclude)*.tmp",
];

/// What `git` takes from a pathspec of [`ADDED`], [`ADDED_RARELY`] or
/// [`EXCLUSIONS`]
/// for the part the pathspecs share: its path, how many leading bytes
/// hold no wildcard, and whether it excludes.
fn parsed(pathspec: &str) -> (&str, usize, bool) {
    let (magic, path) = match pathspec.strip_prefix(":(") {
        Some(rest) => {
            let end = rest.find(')').unwrap();
            (rest[..end].split(',').collect::<Vec<_>>(), &rest[end + 1..])
        }
        None => (Vec::new(), pathspec),
    };
    let path = if path == "." { "" } else { path };
    let plain = match magic.contains(&"literal") {
        true => path.len(),
        false => path
            .find(|byte| "*?[\\".contains(byte))
            .unwrap_or(path.len()),
    };
    (path, plain, magic.contains(&"exclude"))
}

/// Whether `git add` takes each exclusion of `pathspecs` as it is
/// written: `git` cuts the leading directories the other pathspecs share
/// from the paths and from the exclusions too (`common_prefix_len`,
/// `prune_directory`), which the program does not.
fn cut_alike(pathspecs: &[String]) -> bool {
    let items: Vec<(&str, usize, bool)> = pathspecs.iter().map(|one| parsed(one)).collect();
    let Some(first) = items.first() else {
        return true;
    };
    let mut most = 0;
    for (number, (path, plain, exclude)) in items.iter().enumerate() {
        if *exclude {
            continue;
        }
        let (mut at, mut end) = (0, 0);
        while at < *plain && (number == 0 || at < most) {
            let byte = path.as_bytes()[at];
            if first.0.as_bytes().get(at) != Some(&byte) {
                break;
            }
            if byte == b'/' {
                end = at + 1;
            }
            at += 1;
        }
        if number == 0 || end < most {
            most = end;
            if most == 0 {
                break;
            }
        }
    }
    let shared = &first.0.as_bytes()[..most];
    items
        .iter()
        .filter(|(_, _, exclude)| *exclude)
        .all(|(path, plain, _)| path.as_bytes().starts_with(shared) && *plain >= most)
}

/// The same work trees added by the program and by `git add -A`.
#[test]
fn random_work_trees_are_added_as_git_adds_them() {
    if !alone!() {
        return;
    }
    let (seeds, own) = seeds(&SEEDS_ADD_OWN);
    for seed in seeds {
        eprintln!("seed {seed}");
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let directory = tempfile::tempdir().unwrap();
        let format = if seed % 2 == 0 { "sha1" } else { "sha256" };
        let repo = init(&directory.path().canonicalize().unwrap(), format);
        let root = repo.root.clone();
        let bench = Bench::new(&repo);
        let (mut refused, mut failed, mut entries, mut cut) = (0, 0, 0, 0);
        for number in 0..CASES {
            let mut extra = settings(&mut random);
            for (key, value) in [("add.ignoreErrors", "true"), ("core.ignoreStat", "true")] {
                if chance(&mut random, 15) {
                    extra.push((key.to_owned(), value.to_owned()));
                }
            }
            bench.settings(&extra);
            let (shown, private) = written(&mut random, &root);
            for _ in 0..3 {
                let mut pathspecs = Vec::new();
                for _ in 0..random.below(4) {
                    let added = if chance(&mut random, 80) {
                        &ADDED[..]
                    } else {
                        &ADDED_RARELY
                    };
                    pathspecs.push(pick(&mut random, added).to_owned());
                }
                for _ in 0..random.below(3) {
                    pathspecs.push(pick(&mut random, &EXCLUSIONS).to_owned());
                }
                if !cut_alike(&pathspecs) {
                    cut += 1;
                    pathspecs.retain(|pathspec| !parsed(pathspec).2);
                }
                let index = match private {
                    Some(private) if chance(&mut random, 70) => Path::new(private),
                    _ => Path::new(".git/index"),
                };
                eprintln!(
                    "case {number}: settings {extra:?} {shown:?} index {index:?} pathspecs \
                     {pathspecs:?}"
                );
                let query = |side: &dyn Queries| side.add_all(index, &pathspecs);
                if same_or_refused(&bench.repo, query) {
                    refused += 1;
                    continue;
                }
                let Ok((added, fails)) = agree(&bench.repo, Expect::Own, query) else {
                    continue;
                };
                failed += usize::from(fails);
                entries += added.map_or(0, |added| added.entries.len());
            }
        }
        eprintln!("refused {refused}, failed {failed}, entries {entries}, cut {cut}");
        if own {
            assert!(refused < CASES, "{refused}");
            assert!(failed > 0 && failed < CASES * 2, "{failed}");
            assert!(entries > CASES * 10, "{entries}");
        }
    }
}
