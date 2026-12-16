//! The deciding rule of a path as the library finds it by `git`'s own walk
//! over the ignore files, against `git check-ignore -v`. Every case sets
//! `core.ignoreCase` and `core.excludesFile` in the repository, so neither
//! the file system nor an ignore file of whoever runs the tests decides.

use super::*;
use crate::git::DecidingRule;

/// A file name that stands for `.git/info/exclude`.
pub(super) const INFO: &str = "INFO";
/// A file name, and a source, that stands for the file `core.excludesFile`
/// names.
pub(super) const GLOBAL: &str = "GLOBAL";

/// Source, line and pattern.
type Rule<'a> = Option<(&'a str, usize, &'a [u8])>;

struct Case {
    label: &'static str,
    /// The values of `core.ignoreCase` the rows hold for.
    fold: &'static [bool],
    files: &'static [(&'static str, &'static [u8])],
    dirs: &'static [&'static str],
    /// Empty files.
    touch: &'static [&'static str],
    route: Expect,
    queries: &'static [(&'static [u8], Rule<'static>)],
}

/// One template repository. Every case gets a copy in a directory of its
/// own and an exclude file of its own beside it.
pub(super) struct Ground {
    directory: tempfile::TempDir,
    template: GitRepo,
    copies: std::cell::Cell<usize>,
}

impl Ground {
    pub(super) fn new(format: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let template = init(&base.join("template"), format);
        Self {
            directory,
            template,
            copies: std::cell::Cell::new(0),
        }
    }

    /// A repository with `files`, and the exclude file of its user.
    pub(super) fn repo(&self, fold: bool, files: &[(&str, &[u8])]) -> (GitRepo, PathBuf) {
        let number = self.copies.get();
        self.copies.set(number + 1);
        let base = self.directory.path().canonicalize().unwrap();
        let root = base.join(format!("case-{number}"));
        let global = base.join(format!("case-{number}.ignore"));
        copy_tree(&self.template.root, &root);
        let config = root.join(".git/config");
        let mut content = fs::read_to_string(&config).unwrap();
        let quoted = text(&global).replace('\\', "\\\\").replace('"', "\\\"");
        content.push_str(&format!(
            "[core]\n\tignoreCase = {fold}\n\texcludesFile = \"{quoted}\"\n"
        ));
        fs::write(&config, content).unwrap();
        fs::write(&global, b"").unwrap();
        for (name, content) in files {
            let file = match *name {
                INFO => root.join(".git/info/exclude"),
                GLOBAL => global.clone(),
                name => root.join(name),
            };
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, content).unwrap();
        }
        (GitRepo::at(root), global)
    }
}

fn expected(rows: &[(&[u8], Rule)], global: &Path) -> Vec<Option<DecidingRule>> {
    let rule = |(source, line, pattern): &(&str, usize, &[u8])| DecidingRule {
        source: match *source {
            GLOBAL => text(global).as_bytes().to_vec(),
            source => source.as_bytes().to_vec(),
        },
        line: *line,
        pattern: pattern.to_vec(),
    };
    rows.iter().map(|(_, row)| row.as_ref().map(rule)).collect()
}

/// Asks the program and `git` for the paths of `rows` at once and holds the answer
/// against the rows.
fn ask(repo: &GitRepo, global: &Path, route: Expect, rows: &[(&[u8], Rule)], label: &str) {
    let paths: Vec<&[u8]> = rows.iter().map(|(path, _)| *path).collect();
    let rules = agree(repo, route, |repo| repo.ignore_rules(&paths, "cannot ask"));
    // The rows say what `git` answers. Where the program refuses, they are
    // held against `git` alone, and so show what is refused.
    let rules = match route {
        Expect::Unsupported | Expect::Refused => Oracle(repo)
            .ignore_rules(&paths, "cannot ask")
            .map_err(|error| error.to_string()),
        _ => rules,
    };
    let rules = rules.unwrap_or_else(|error| panic!("{label}: {error}"));
    for ((path, found), wanted) in paths.iter().zip(&rules).zip(expected(rows, global)) {
        let path = String::from_utf8_lossy(path);
        assert_eq!(
            *found,
            wanted,
            "{label}: {path:?} at {}",
            repo.root.display()
        );
    }
}

fn check(ground: &Ground, case: &Case, fold: bool) {
    let (repo, global) = ground.repo(fold, case.files);
    for directory in case.dirs {
        fs::create_dir_all(repo.root.join(directory)).unwrap();
    }
    for file in case.touch {
        fs::write(repo.root.join(file), b"").unwrap();
    }
    let label = format!("{} ({}, fold {fold})", case.label, ground.format());
    // A `git` before 2.52 reads two asterisks beside other text, or more
    // than two in a row (`a**b`, `a**`, `***`), in another way, and the
    // program, which asks no `git` which release it is, refuses a file that
    // holds them there. Below an excluded directory such a file is not
    // read at all.
    let read_otherwise = case.label != "no file is read below an excluded directory"
        && case
            .files
            .iter()
            .any(|(_, bytes)| crate::git::library::odd_asterisks_line(bytes).is_some());
    let route = match read_otherwise {
        true => Expect::Unsupported,
        false => case.route,
    };
    ask(&repo, &global, route, case.queries, &label);
}

impl Ground {
    fn format(&self) -> String {
        git(&self.template, ["rev-parse", "--show-object-format"])
    }
}

// What `git` 2.54 printed for each case.
#[rustfmt::skip]
const CASES: &[Case] = &[
    Case { label: "deeper file, shallower file, info/exclude, global", fold: &[false, true], files: &[(".gitignore", b"f\n"), ("d/.gitignore", b"f\n"), ("d/e/.gitignore", b"!f\n"), ("INFO", b"f\ng\n/top\n"), ("GLOBAL", b"f\ng\nh\n/top\n/gtop\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"f", Some((".gitignore", 1, b"f"))), (b"d/f", Some(("d/.gitignore", 1, b"f"))), (b"d/e/f", Some(("d/e/.gitignore", 1, b"!f"))), (b"g", Some((".git/info/exclude", 2, b"g"))), (b"d/g", Some((".git/info/exclude", 2, b"g"))), (b"h", Some(("GLOBAL", 3, b"h"))), (b"d/e/h", Some(("GLOBAL", 3, b"h"))), (b"k", None), (b"top", Some((".git/info/exclude", 3, b"/top"))), (b"d/top", None), (b"gtop", Some(("GLOBAL", 5, b"/gtop"))), (b"d/gtop", None)] },
    Case { label: "the last matching line wins", fold: &[false, true], files: &[(".gitignore", b"x\n!x\nx\n*.o\n!a.o\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"x", Some((".gitignore", 3, b"x"))), (b"a.o", Some((".gitignore", 5, b"!a.o"))), (b"b.o", Some((".gitignore", 4, b"*.o"))), (b"d/a.o", Some((".gitignore", 5, b"!a.o"))), (b"y", None)] },
    Case { label: "a negative match in a deeper source ends the search", fold: &[false, true], files: &[(".gitignore", b"*.log\n"), ("d/.gitignore", b"!keep.log\n"), ("INFO", b"keep.log\n"), ("GLOBAL", b"keep.log\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"d/keep.log", Some(("d/.gitignore", 1, b"!keep.log"))), (b"d/a.log", Some((".gitignore", 1, b"*.log"))), (b"keep.log", Some((".gitignore", 1, b"*.log"))), (b"d/e/keep.log", Some(("d/.gitignore", 1, b"!keep.log")))] },
    Case { label: "a pattern of a directory counts from that directory", fold: &[false, true], files: &[("d/.gitignore", b"/a\nb/c\n*.x\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"d/a", Some(("d/.gitignore", 1, b"/a"))), (b"d/e/a", None), (b"d/b/c", Some(("d/.gitignore", 2, b"b/c"))), (b"d/e/b/c", None), (b"d/e/f.x", Some(("d/.gitignore", 3, b"*.x"))), (b"a", None), (b"f.x", None)] },
    Case { label: "an excluded parent decides and cannot be undone", fold: &[false, true], files: &[(".gitignore", b"p/\n!p/q/r/f\n!p/q/\n")], dirs: &["p/q/r"], touch: &[], route: Expect::Same, queries: &[(b"p/q/r/f", Some((".gitignore", 1, b"p/"))), (b"p/q/", Some((".gitignore", 1, b"p/"))), (b"p/q", Some((".gitignore", 1, b"p/"))), (b"p/x", Some((".gitignore", 1, b"p/"))), (b"p", Some((".gitignore", 1, b"p/"))), (b"p/", Some((".gitignore", 1, b"p/"))), (b"x/p/f", Some((".gitignore", 1, b"p/")))] },
    Case { label: "no file is read below an excluded directory", fold: &[false], files: &[(".gitignore", b"p/\n"), ("p/.gitignore", b"a**b\n")], dirs: &["p"], touch: &[], route: Expect::Same, queries: &[(b"p/x", Some((".gitignore", 1, b"p/"))), (b"p/q/x", Some((".gitignore", 1, b"p/"))), (b"p", Some((".gitignore", 1, b"p/")))] },
    Case { label: "the same file is read when the directory is not excluded", fold: &[false], files: &[(".gitignore", b"q/\n"), ("p/.gitignore", b"a**b\n")], dirs: &["p"], touch: &[], route: Expect::Same, queries: &[(b"p/x", None)] },
    Case { label: "a re-included directory below a wildcard", fold: &[false, true], files: &[(".gitignore", b"p/*\n!p/q/\n")], dirs: &["p/q"], touch: &[], route: Expect::Same, queries: &[(b"p/x", Some((".gitignore", 1, b"p/*"))), (b"p/q", Some((".gitignore", 2, b"!p/q/"))), (b"p/q/", None), (b"p/q/f", None), (b"p", None)] },
    Case { label: "everything but one directory and one file in it", fold: &[false, true], files: &[(".gitignore", b"/*\n!/o\n/o/*\n!/o/keep\n")], dirs: &["o/sub"], touch: &[], route: Expect::Same, queries: &[(b"x", Some((".gitignore", 1, b"/*"))), (b"o", Some((".gitignore", 2, b"!/o"))), (b"o/f", Some((".gitignore", 3, b"/o/*"))), (b"o/keep", Some((".gitignore", 4, b"!/o/keep"))), (b"o/sub/f", Some((".gitignore", 3, b"/o/*"))), (b"o/sub/keep", Some((".gitignore", 3, b"/o/*"))), (b"o/", Some((".gitignore", 3, b"/o/*")))] },
    Case { label: "everything but directories", fold: &[false, true], files: &[(".gitignore", b"*\n!*/\n")], dirs: &["d/e"], touch: &[], route: Expect::Same, queries: &[(b"f", Some((".gitignore", 1, b"*"))), (b"d", Some((".gitignore", 2, b"!*/"))), (b"d/f", Some((".gitignore", 1, b"*"))), (b"missing", Some((".gitignore", 1, b"*"))), (b"d/", Some((".gitignore", 2, b"!*/"))), (b"missing/", Some((".gitignore", 1, b"*"))), (b"d/e/f", Some((".gitignore", 1, b"*")))] },
    Case { label: "directory-only patterns", fold: &[false, true], files: &[(".gitignore", b"build/\nout/\nmissing/\n")], dirs: &["build", "sub"], touch: &["out"], route: Expect::Same, queries: &[(b"build", Some((".gitignore", 1, b"build/"))), (b"out", None), (b"missing", None), (b"build/", Some((".gitignore", 1, b"build/"))), (b"out/", Some((".gitignore", 2, b"out/"))), (b"missing/", Some((".gitignore", 3, b"missing/"))), (b"sub/build", None), (b"sub/build/", Some((".gitignore", 1, b"build/"))), (b"build/x", Some((".gitignore", 1, b"build/"))), (b"out/x", Some((".gitignore", 2, b"out/"))), (b"sub/missing/x", Some((".gitignore", 3, b"missing/")))] },
    Case { label: "a negated name asked with and without a slash", fold: &[false, true], files: &[(".gitignore", b"*\n!dir\n")], dirs: &["dir"], touch: &[], route: Expect::Same, queries: &[(b"dir", Some((".gitignore", 2, b"!dir"))), (b"dir/", Some((".gitignore", 1, b"*"))), (b"none", Some((".gitignore", 1, b"*"))), (b"none/", Some((".gitignore", 1, b"*"))), (b"dir/f", Some((".gitignore", 1, b"*")))] },
    Case { label: "a negated name below two asterisks asked with a slash", fold: &[false, true], files: &[(".gitignore", b"dir/**\n!dir/sub\n")], dirs: &["dir/sub"], touch: &[], route: Expect::Same, queries: &[(b"dir/sub/", Some((".gitignore", 1, b"dir/**"))), (b"dir/sub", Some((".gitignore", 2, b"!dir/sub"))), (b"dir/sub/f", Some((".gitignore", 1, b"dir/**"))), (b"dir/x", Some((".gitignore", 1, b"dir/**"))), (b"dir", None), (b"dir/", Some((".gitignore", 1, b"dir/**")))] },
    Case { label: "anchored patterns", fold: &[false, true], files: &[(".gitignore", b"/a\nb/c\n/d/e\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", Some((".gitignore", 1, b"/a"))), (b"x/a", None), (b"b/c", Some((".gitignore", 2, b"b/c"))), (b"x/b/c", None), (b"d/e", Some((".gitignore", 3, b"/d/e"))), (b"x/d/e", None), (b"b", None), (b"d", None)] },
    Case { label: "two asterisks as whole components", fold: &[false, true], files: &[(".gitignore", b"**/x\nq/**\nr/**/b\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"x", Some((".gitignore", 1, b"**/x"))), (b"d/x", Some((".gitignore", 1, b"**/x"))), (b"d/e/x", Some((".gitignore", 1, b"**/x"))), (b"q", None), (b"q/f", Some((".gitignore", 2, b"q/**"))), (b"q/d/f", Some((".gitignore", 2, b"q/**"))), (b"r/b", Some((".gitignore", 3, b"r/**/b"))), (b"r/m/b", Some((".gitignore", 3, b"r/**/b"))), (b"r/m/n/b", Some((".gitignore", 3, b"r/**/b"))), (b"r/mb", None), (b"s/q/f", None), (b"s/r/b", None)] },
    Case { label: "spaces at the end and escapes", fold: &[false], files: &[(".gitignore", b"a  \nb\\ \n\\#x\n\\!x\n c\nd\t\ne\\  \n#f\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", Some((".gitignore", 1, b"a"))), (b"a  ", None), (b"b ", Some((".gitignore", 2, b"b\\ "))), (b"b", None), (b"#x", Some((".gitignore", 3, b"\\#x"))), (b"!x", Some((".gitignore", 4, b"\\!x"))), (b" c", Some((".gitignore", 5, b" c"))), (b"c", None), (b"d\t", Some((".gitignore", 6, b"d\t"))), (b"d", None), (b"e ", Some((".gitignore", 7, b"e\\ "))), (b"e", None), (b"e  ", None), (b"#f", None), (b"f", None)] },
    Case { label: "spaces at the end while case is folded", fold: &[true], files: &[(".gitignore", b"a  \n c\nd\t\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"A", Some((".gitignore", 1, b"a"))), (b"a  ", None), (b" C", Some((".gitignore", 2, b" c"))), (b"c", None), (b"D\t", Some((".gitignore", 3, b"d\t"))), (b"d", None)] },
    Case { label: "classes", fold: &[false], files: &[(".gitignore", b"[a-c]1\n[!a]2\n[[:alpha:]]3\n[]x]4\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a1", Some((".gitignore", 1, b"[a-c]1"))), (b"d1", None), (b"B1", None), (b"b2", Some((".gitignore", 2, b"[!a]2"))), (b"a2", None), (b"x3", Some((".gitignore", 3, b"[[:alpha:]]3"))), (b"13", None), (b"]4", Some((".gitignore", 4, b"[]x]4"))), (b"x4", Some((".gitignore", 4, b"[]x]4"))), (b"y4", None)] },
    Case { label: "classes the library folds as git does", fold: &[true], files: &[(".gitignore", b"*.py[cod]\n[a-z]x\n[0-9]y\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"A.PYC", Some((".gitignore", 1, b"*.py[cod]"))), (b"a.pyc", Some((".gitignore", 1, b"*.py[cod]"))), (b"a.pyx", None), (b"Qx", Some((".gitignore", 2, b"[a-z]x"))), (b"qX", Some((".gitignore", 2, b"[a-z]x"))), (b"1x", None), (b"5Y", Some((".gitignore", 3, b"[0-9]y"))), (b"d/M.PyO", Some((".gitignore", 1, b"*.py[cod]")))] },
    Case { label: "a class with an upper-case letter, case kept", fold: &[false], files: &[(".gitignore", b"[Bb]uild\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"build", Some((".gitignore", 1, b"[Bb]uild"))), (b"Build", Some((".gitignore", 1, b"[Bb]uild"))), (b"BUILD", None)] },
    Case { label: "a class with a letter in both cases, case folded", fold: &[true], files: &[(".gitignore", b"[Bb]uild\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"build", Some((".gitignore", 1, b"[Bb]uild"))), (b"Build", Some((".gitignore", 1, b"[Bb]uild"))), (b"BUILD", Some((".gitignore", 1, b"[Bb]uild")))] },
    Case { label: "a reversed range, case kept", fold: &[false], files: &[(".gitignore", b"[z-a]\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"m", None), (b"M", None), (b"z", Some((".gitignore", 1, b"[z-a]"))), (b"-", None)] },
    Case { label: "a reversed range, case folded", fold: &[true], files: &[(".gitignore", b"[z-a]\n")], dirs: &[], touch: &[], route: Expect::Unsupported, queries: &[(b"m", None), (b"M", None), (b"z", Some((".gitignore", 1, b"[z-a]"))), (b"-", None)] },
    Case { label: "an escaped letter, case kept", fold: &[false], files: &[(".gitignore", b"\\Ay\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"Ay", Some((".gitignore", 1, b"\\Ay"))), (b"ay", None), (b"AY", None)] },
    Case { label: "an escaped letter, case folded", fold: &[true], files: &[(".gitignore", b"\\Ay\n")], dirs: &[], touch: &[], route: Expect::Unsupported, queries: &[(b"Ay", None), (b"ay", None), (b"AY", None)] },
    Case { label: "a named class, case kept", fold: &[false], files: &[(".gitignore", b"[[:upper:]]\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", None), (b"A", Some((".gitignore", 1, b"[[:upper:]]"))), (b"1", None)] },
    Case { label: "a named class, case folded", fold: &[true], files: &[(".gitignore", b"[[:upper:]]\n")], dirs: &[], touch: &[], route: Expect::Unsupported, queries: &[(b"a", Some((".gitignore", 1, b"[[:upper:]]"))), (b"A", Some((".gitignore", 1, b"[[:upper:]]"))), (b"1", None)] },
    Case { label: "carriage returns before every line feed", fold: &[false, true], files: &[(".gitignore", b"a\r\nb/\r\n!c\r\n*.o  \r\n"), ("INFO", b"i\r\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", Some((".gitignore", 1, b"a"))), (b"a\r", None), (b"b/", Some((".gitignore", 2, b"b/"))), (b"c", Some((".gitignore", 3, b"!c"))), (b"x.o", Some((".gitignore", 4, b"*.o"))), (b"i", Some((".git/info/exclude", 1, b"i")))] },
    Case { label: "an empty line that ends in a carriage return", fold: &[false, true], files: &[(".gitignore", b"a\r\n\r\nb\r\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", Some((".gitignore", 1, b"a"))), (b"b", Some((".gitignore", 3, b"b"))), (b"\r", None)] },
    Case { label: "a byte order mark of UTF-8", fold: &[false, true], files: &[(".gitignore", b"\xef\xbb\xbfa\nb\n"), ("INFO", b"\xef\xbb\xbf# c\ni\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", Some((".gitignore", 1, b"a"))), (b"b", Some((".gitignore", 2, b"b"))), (b"\xef\xbb\xbfa", None), (b"i", Some((".git/info/exclude", 2, b"i")))] },
    Case { label: "bytes that are not UTF-8", fold: &[false], files: &[(".gitignore", b"x\ncaf\xe9*\n!caf\xe9-keep\n\xff\xfe/\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"caf\xe9-au-lait", Some((".gitignore", 2, b"caf\xe9*"))), (b"caf\xe9-keep", Some((".gitignore", 3, b"!caf\xe9-keep"))), (b"\xe9", None), (b"d/caf\xe9", Some((".gitignore", 2, b"caf\xe9*"))), (b"\xff\xfe/", Some((".gitignore", 4, b"\xff\xfe/"))), (b"\xff\xfe", None), (b"\xff\xfe/in", Some((".gitignore", 4, b"\xff\xfe/")))] },
    Case { label: "bytes that are not UTF-8, case folded", fold: &[true], files: &[(".gitignore", b"x\ncaf\xe9*\n!caf\xe9-keep\n\xff\xfe/\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"caf\xe9-au-lait", Some((".gitignore", 2, b"caf\xe9*"))), (b"caf\xe9-keep", Some((".gitignore", 3, b"!caf\xe9-keep"))), (b"\xe9", None), (b"d/caf\xe9", Some((".gitignore", 2, b"caf\xe9*"))), (b"\xff\xfe/", Some((".gitignore", 4, b"\xff\xfe/"))), (b"\xff\xfe", None), (b"\xff\xfe/in", Some((".gitignore", 4, b"\xff\xfe/")))] },
    Case { label: "a letter beyond ASCII and its like in UTF-8, case folded", fold: &[true], files: &[("d/.gitignore", b"/\xc3\x89*\nnotes-\xe3\x81\x82.txt\n")], dirs: &[], touch: &[], route: Expect::Unsupported, queries: &[(b"d/\xc3\x89x", Some(("d/.gitignore", 1, b"/\xc3\x89*"))), (b"d/notes-\xe3\x81\x82.txt", Some(("d/.gitignore", 2, b"notes-\xe3\x81\x82.txt"))), (b"d/NOTES-\xe3\x81\x82.TXT", Some(("d/.gitignore", 2, b"notes-\xe3\x81\x82.txt"))), (b"d/x", None)] },
    Case { label: "a byte beyond ASCII in a comment and in a path, case folded", fold: &[true], files: &[("d/.gitignore", b"# caf\xc3\xa9\n[!Dd]x\n[0-z]y\nNotes\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"d/\xc9x", Some(("d/.gitignore", 2, b"[!Dd]x"))), (b"d/\xe9x", Some(("d/.gitignore", 2, b"[!Dd]x"))), (b"d/\xe3\x81\x82x", None), (b"d/\xc9y", None), (b"d/\xffy", None), (b"d/\xc3\xa9/notes", Some(("d/.gitignore", 4, b"Notes"))), (b"d/notes\xc9", None), (b"d/\xdd", None)] },
    Case { label: "one asterisk fewer than the library follows", fold: &[false, true], files: &[("d/.gitignore", b"*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a\n"), ("e/.gitignore", b"x*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a\n"), ("f/.gitignore", b"?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*z\n"), ("g/.gitignore", b"*[z]\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"d/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Some(("d/.gitignore", 1, b"*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a"))), (b"d/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Some(("d/.gitignore", 1, b"*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a"))), (b"d/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", None), (b"d/b", None), (b"e/xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Some(("e/.gitignore", 1, b"x*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a"))), (b"e/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", None), (b"f/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqz", Some(("f/.gitignore", 1, b"?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*z"))), (b"f/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq", None), (b"g/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqz", Some(("g/.gitignore", 1, b"*[z]")))] },
    Case { label: "as many asterisks as the library follows", fold: &[false, true], files: &[("d/.gitignore", b"*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a\n")], dirs: &[], touch: &[], route: Expect::Unsupported, queries: &[(b"d/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Some(("d/.gitignore", 1, b"*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a"))), (b"d/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", None), (b"d/b", None)] },
    Case { label: "more groups of two asterisks than the library follows", fold: &[false, true], files: &[("d/.gitignore", b"**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/a\n")], dirs: &[], touch: &[], route: Expect::Unsupported, queries: &[(b"d/a", Some(("d/.gitignore", 1, b"**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/a"))), (b"d/x/y/a", Some(("d/.gitignore", 1, b"**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/a"))), (b"d/b", None)] },
    Case { label: "a first byte that may open a byte order mark", fold: &[false, true], files: &[(".gitignore", b"\xe9t\xe9\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"\xe9t\xe9", Some((".gitignore", 1, b"\xe9t\xe9"))), (b"t", None)] },
    Case { label: "a file as a leading name", fold: &[false, true], files: &[(".gitignore", b"x\nf/\n")], dirs: &[], touch: &["f", "g"], route: Expect::Same, queries: &[(b"f/x", Some((".gitignore", 2, b"f/"))), (b"f/y", Some((".gitignore", 2, b"f/"))), (b"f", None), (b"f/", Some((".gitignore", 2, b"f/"))), (b"g/x", Some((".gitignore", 1, b"x"))), (b"g/y", None)] },
    Case { label: "paths in the directory of the repository", fold: &[false, true], files: &[(".gitignore", b"config\n*.sample\n/.git/z\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b".git/config", Some((".gitignore", 1, b"config"))), (b".git/hooks/x.sample", Some((".gitignore", 2, b"*.sample"))), (b".git", None), (b".git/", None), (b".git/z", Some((".gitignore", 3, b"/.git/z"))), (b".git/info/exclude", None)] },
    Case { label: "a NUL byte", fold: &[false, true], files: &[(".gitignore", b"\x00")], dirs: &[], touch: &[], route: Expect::Unsupported, queries: &[(b"a", None)] },
    Case { label: "a first byte of 0x80", fold: &[false, true], files: &[(".gitignore", b"\x80")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", None), (b"\x80", Some((".gitignore", 1, b"\x80")))] },
    Case { label: "a first byte of 0x0e", fold: &[false, true], files: &[(".gitignore", b"\x0e")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", None), (b"\x0e", Some((".gitignore", 1, b"\x0e")))] },
    Case { label: "the mark of UTF-7", fold: &[false, true], files: &[(".gitignore", b"+/v")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"+/v", Some((".gitignore", 1, b"+/v"))), (b"v", None), (b"+", None)] },
    Case { label: "a carriage return as the last byte", fold: &[false, true], files: &[(".gitignore", b"a\r")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", Some((".gitignore", 1, b"a"))), (b"a\r", None)] },
    Case { label: "a space alone", fold: &[false, true], files: &[(".gitignore", b" ")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b" ", None), (b"a", None)] },
    Case { label: "a slash alone", fold: &[false, true], files: &[(".gitignore", b"/")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", None), (b"d/", None)] },
    Case { label: "an exclamation mark alone", fold: &[false, true], files: &[(".gitignore", b"!")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"!", None), (b"a", None)] },
    Case { label: "a carriage return alone on its line", fold: &[false, true], files: &[(".gitignore", b"\r\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"\r", None), (b"a", None)] },
    Case { label: "a tab alone", fold: &[false, true], files: &[(".gitignore", b"\t")], dirs: &[], touch: &[], route: Expect::Unsupported, queries: &[(b"\t", Some((".gitignore", 1, b"\t"))), (b"a", None)] },
    Case { label: "an escaped dollar first", fold: &[false], files: &[(".gitignore", b"\\$")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"$", Some((".gitignore", 1, b"\\$"))), (b"\\$", None)] },
    Case { label: "two asterisks after text", fold: &[false, true], files: &[(".gitignore", b"a**")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", Some((".gitignore", 1, b"a**"))), (b"ab", Some((".gitignore", 1, b"a**"))), (b"a/b", Some((".gitignore", 1, b"a**")))] },
    Case { label: "two asterisks before text", fold: &[false, true], files: &[(".gitignore", b"**b")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"b", Some((".gitignore", 1, b"**b"))), (b"ab", Some((".gitignore", 1, b"**b"))), (b"a/b", Some((".gitignore", 1, b"**b")))] },
    Case { label: "three asterisks", fold: &[false, true], files: &[(".gitignore", b"***")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", Some((".gitignore", 1, b"***"))), (b"a/b", Some((".gitignore", 1, b"***")))] },
    Case { label: "a backslash while case is folded", fold: &[true], files: &[(".gitignore", b"\\")], dirs: &[], touch: &[], route: Expect::Unsupported, queries: &[(b"\\", None), (b"a", None)] },
    Case { label: "an escaped capital while case is folded", fold: &[true], files: &[(".gitignore", b"\\Ab\nc\\D\n")], dirs: &[], touch: &[], route: Expect::Unsupported, queries: &[(b"Ab", None), (b"ab", None), (b"AB", None), (b"cD", None), (b"cd", None)] },
    Case { label: "an escaped capital while case is not folded", fold: &[false], files: &[(".gitignore", b"\\Ab\nc\\D\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"Ab", Some((".gitignore", 1, b"\\Ab"))), (b"ab", None), (b"AB", None), (b"cD", Some((".gitignore", 2, b"c\\D"))), (b"cd", None)] },
    Case { label: "escapes that are no capitals while case is folded", fold: &[true], files: &[(".gitignore", b"\\#*\\#\n.\\#*\n\\a\\b\\*\n\\!x\\ \n\\[\\]\\?\\\\\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"#a#", Some((".gitignore", 1, b"\\#*\\#"))), (b"#A", None), (b"d/.#Lock", Some((".gitignore", 2, b".\\#*"))), (b"AB*", Some((".gitignore", 3, b"\\a\\b\\*"))), (b"ab*", Some((".gitignore", 3, b"\\a\\b\\*"))), (b"abc", None), (b"!X ", Some((".gitignore", 4, b"\\!x\\ "))), (b"!x", None), (b"[]?\\", Some((".gitignore", 5, b"\\[\\]\\?\\\\"))), (b"[]a\\", None)] },
    Case { label: "a class beside a hyphen while case is folded", fold: &[true], files: &[(".gitignore", b"[a]-")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a-", Some((".gitignore", 1, b"[a]-"))), (b"A-", Some((".gitignore", 1, b"[a]-")))] },
    Case { label: "a class with a capital alone while case is folded", fold: &[true], files: &[(".gitignore", b"[D]esktop\n[!X]y\n")], dirs: &[], touch: &[], route: Expect::Unsupported, queries: &[(b"Desktop", None), (b"desktop", None), (b"xy", Some((".gitignore", 2, b"[!X]y"))), (b"Xy", Some((".gitignore", 2, b"[!X]y"))), (b"ay", Some((".gitignore", 2, b"[!X]y")))] },
    Case { label: "a class with a letter in both cases while case is folded", fold: &[true], files: &[(".gitignore", b"[Dd]esktop.ini\n*.[Oo]bj\n[!Xx]y\n[^xX]z\n[]Aa]]\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"Desktop.ini", Some((".gitignore", 1, b"[Dd]esktop.ini"))), (b"desktop.INI", Some((".gitignore", 1, b"[Dd]esktop.ini"))), (b"eesktop.ini", None), (b"d/a.OBJ", Some((".gitignore", 2, b"*.[Oo]bj"))), (b"a.pbj", None), (b"xy", None), (b"Xy", None), (b"aY", Some((".gitignore", 3, b"[!Xx]y"))), (b"XZ", None), (b"bz", Some((".gitignore", 4, b"[^xX]z"))), (b"A]", Some((".gitignore", 5, b"[]Aa]]"))), (b"]]", Some((".gitignore", 5, b"[]Aa]]"))), (b"b]", None)] },
    Case { label: "ranges of capitals while case is folded", fold: &[true], files: &[(".gitignore", b"[A-C]1\n[!A-Z]2\n[A-Ca-c]3\n[0-z]4\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a1", Some((".gitignore", 1, b"[A-C]1"))), (b"C1", Some((".gitignore", 1, b"[A-C]1"))), (b"d1", None), (b"a2", None), (b"Z2", None), (b"_2", Some((".gitignore", 2, b"[!A-Z]2"))), (b"B3", Some((".gitignore", 3, b"[A-Ca-c]3"))), (b"d3", None), (b"_4", Some((".gitignore", 4, b"[0-z]4"))), (b"Q4", Some((".gitignore", 4, b"[0-z]4"))), (b"{4", None)] },
    Case { label: "a range from one case into the other while case is folded", fold: &[true], files: &[(".gitignore", b"[A-z]1\n[a-Z]2\n[X-b]3\n")], dirs: &[], touch: &[], route: Expect::Unsupported, queries: &[(b"_1", Some((".gitignore", 1, b"[A-z]1"))), (b"a1", Some((".gitignore", 1, b"[A-z]1"))), (b"a2", Some((".gitignore", 2, b"[a-Z]2"))), (b"b2", None), (b"Z2", None), (b"_3", Some((".gitignore", 3, b"[X-b]3"))), (b"y3", Some((".gitignore", 3, b"[X-b]3"))), (b"c3", None)] },
    Case { label: "a bracket and a colon that name no set", fold: &[false, true], files: &[(".gitignore", b"[[:b ]*b\n")], dirs: &[], touch: &[], route: Expect::Unsupported, queries: &[(b" b", Some((".gitignore", 1, b"[[:b ]*b"))), (b"[b", Some((".gitignore", 1, b"[[:b ]*b"))), (b"ab", None)] },
    Case { label: "a named set while case is not folded", fold: &[false], files: &[(".gitignore", b"[[:upper:]]1\n[![:digit:]x]2\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"A1", Some((".gitignore", 1, b"[[:upper:]]1"))), (b"a1", None), (b"a2", Some((".gitignore", 2, b"[![:digit:]x]2"))), (b"72", None), (b"x2", None)] },
    Case { label: "a doubt in info/exclude", fold: &[false, true], files: &[("INFO", b"a**\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", Some((".git/info/exclude", 1, b"a**")))] },
    Case { label: "a doubt in the file of the user", fold: &[false, true], files: &[("GLOBAL", b"a**\n")], dirs: &[], touch: &[], route: Expect::Same, queries: &[(b"a", Some(("GLOBAL", 1, b"a**")))] },
    Case { label: "only the file of the last path is in doubt", fold: &[false, true], files: &[(".gitignore", b"x\n"), ("d/.gitignore", b"a**b\n")], dirs: &["d", "e"], touch: &[], route: Expect::Same, queries: &[(b"x", Some((".gitignore", 1, b"x"))), (b"y", None), (b"e/x", Some((".gitignore", 1, b"x"))), (b"d/ab", Some(("d/.gitignore", 1, b"a**b")))] },
    Case { label: "only the last path is in doubt", fold: &[false, true], files: &[(".gitignore", b"x\n")], dirs: &[], touch: &[], route: Expect::Refused, queries: &[(b"x", Some((".gitignore", 1, b"x"))), (b"y", None), (b"d/x", Some((".gitignore", 1, b"x"))), (b"d//x", Some((".gitignore", 1, b"x")))] },
];

#[test]
fn the_walk_names_the_rule_git_names() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let ground = Ground::new(format);
        for case in CASES {
            for fold in case.fold {
                check(&ground, case, *fold);
            }
        }
    }
}

#[test]
fn a_long_line_and_many_lines_are_read_as_git_reads_them() {
    if !alone!() {
        return;
    }
    let mut long = vec![b'a'; 70_000];
    long.extend_from_slice(b"\nb\n");
    let many: Vec<u8> = (0..100_000)
        .flat_map(|number| format!("p{number}\n").into_bytes())
        .collect();
    let name = [b'a'; 200];
    for format in FORMATS {
        let ground = Ground::new(format);
        for fold in [false, true] {
            let (repo, global) = ground.repo(fold, &[(".gitignore", &long)]);
            let rows: [(&[u8], Rule); 3] = [
                (b"b", Some((".gitignore", 2, b"b"))),
                (&name, None),
                (b"a", None),
            ];
            ask(&repo, &global, Expect::Same, &rows, "a long line");

            let (repo, global) = ground.repo(fold, &[("d/.gitignore", &many), (GLOBAL, &many)]);
            let rows: [(&[u8], Rule); 5] = [
                (b"d/p99999", Some(("d/.gitignore", 100_000, b"p99999"))),
                (b"d/p0", Some(("d/.gitignore", 1, b"p0"))),
                (b"d/e/p31415", Some(("d/.gitignore", 31_416, b"p31415"))),
                (b"p777", Some((GLOBAL, 778, b"p777"))),
                (b"d/q", None),
            ];
            ask(&repo, &global, Expect::Same, &rows, "many lines");
        }
    }
}

/// The index is not read: a path it holds is decided by the patterns, and
/// a file that is no index changes nothing.
#[test]
fn a_tracked_path_is_decided_by_the_patterns_whatever_the_index_holds() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let ground = Ground::new(format);
        let (repo, global) = ground.repo(false, &[(".gitignore", b"*.log\n!kept.log\n")]);
        for name in ["t.log", "kept.log", "plain"] {
            fs::write(repo.root.join(name), name).unwrap();
        }
        git(&repo, ["add", "-f", "t.log", "kept.log", "plain"]);
        let rows: [(&[u8], Rule); 4] = [
            (b"t.log", Some((".gitignore", 1, b"*.log"))),
            (b"kept.log", Some((".gitignore", 2, b"!kept.log"))),
            (b"plain", None),
            (b"other.log", Some((".gitignore", 1, b"*.log"))),
        ];
        ask(&repo, &global, Expect::Same, &rows, "tracked");
        // With the index `git` reports no tracked path.
        let tracked = repo.run_unchecked(["check-ignore", "-v", "t.log"]).unwrap();
        assert_eq!((tracked.code, tracked.stdout.as_str()), (1, ""));

        fs::write(repo.root.join(".git/index"), b"not an index\n").unwrap();
        ask(&repo, &global, Expect::Same, &rows, "garbage index");
        let refused = repo.run_unchecked(["check-ignore", "-v", "t.log"]).unwrap();
        assert_eq!(refused.code, 128, "{refused:?}");
    }
}

/// The rules the product writes into the root ignore file of every managed
/// repository. The library answers under them whether case is folded, as
/// `git init` sets it on a file system that folds case, or not: the class
/// with a capital letter among them holds the small letter as well, and
/// no escape stands before a capital.
#[test]
fn the_rules_of_the_product_are_read_as_git_reads_them() {
    if !alone!() {
        return;
    }
    let rules: Vec<&str> = crate::scaffold::product_ignore_rules().collect();
    let mut file = String::from("# Generated\n\n");
    for rule in &rules {
        file.push_str(rule);
        file.push('\n');
    }
    let line = |rule: &str| 3 + rules.iter().position(|other| *other == rule).unwrap();
    // A path, its rule, and its rule where only folded case finds one.
    type Row = (&'static [u8], Option<&'static str>, Option<&'static str>);
    let rows: Vec<Row> = vec![
        (b".DS_Store", Some(".DS_Store"), None),
        (b"task/.ds_store", None, Some(".DS_Store")),
        (b"task/Desktop.ini", Some("[Dd]esktop.ini"), None),
        (b"task/desktop.ini", Some("[Dd]esktop.ini"), None),
        (b"task/DESKTOP.INI", None, Some("[Dd]esktop.ini")),
        (b"task/eesktop.ini", None, None),
        (b"task/#draft#", Some("\\#*\\#"), None),
        (b"task/#DRAFT#", Some("\\#*\\#"), None),
        (b"task/#draft", None, None),
        (b"task/.#lock", Some(".\\#*"), None),
        (b"task/.a.swp", Some("[._]*.sw[a-p]"), None),
        (b"task/_a.SWB", None, Some("[._]*.sw[a-p]")),
        (b"task/.a.swq", None, None),
        (b"task/src/lib.rs.bk", Some("**/*.rs.bk"), None),
        (b"task/src/LIB.RS.BK", None, Some("**/*.rs.bk")),
        (
            b".idea/a/b/workspace.xml",
            Some(".idea/**/workspace.xml"),
            None,
        ),
        (b"task/a.pyc", Some("*.py[codz]"), None),
        (b"task/a.PYZ", None, Some("*.py[codz]")),
        (b"task/thumbs.db", None, Some("Thumbs.db")),
        (b"task/record.md", None, None),
    ];
    let paths: Vec<&[u8]> = rows.iter().map(|(path, ..)| *path).collect();
    for format in FORMATS {
        let ground = Ground::new(format);
        for fold in [false, true] {
            let (repo, _) = ground.repo(fold, &[(".gitignore", file.as_bytes())]);
            let found = agree(&repo, Expect::Same, |repo| {
                repo.ignore_rules(&paths, "cannot ask")
            });
            for ((path, rule, folded), found) in rows.iter().zip(found.unwrap()) {
                let rule = rule.or(folded.filter(|_| fold));
                let wanted = rule.map(|rule| DecidingRule {
                    source: b".gitignore".to_vec(),
                    line: line(rule),
                    pattern: rule.as_bytes().to_vec(),
                });
                assert_eq!(found, wanted, "{}", String::from_utf8_lossy(path));
            }
        }
    }
}

/// Nothing to ask is no query, and a path with a NUL is refused.
#[test]
fn an_empty_query_is_answered_and_a_nul_is_refused() {
    if !alone!() {
        return;
    }
    let ground = Ground::new("sha1");
    let (repo, _) = ground.repo(false, &[(".gitignore", b"x\n")]);
    let rules = repo.ignore_rules(&[b"x", b"y"], "cannot ask").unwrap();
    let lines: Vec<Option<usize>> = rules
        .iter()
        .map(|rule| rule.as_ref().map(|rule| rule.line))
        .collect();
    assert_eq!(lines, [Some(1), None]);
    assert!(repo.ignore_rules(&[], "cannot ask").unwrap().is_empty());
    assert!(repo.ignore_rules(&[b"a\0b"], "cannot ask").is_err());
}

/// An empty pattern matches nothing in the program. `git check-ignore`
/// matches one against a path given with a slash at its end, which
/// `git status` never asks about: the line of spaces, the `!` and the `/`
/// alone and the empty line that ends in a carriage return below.
#[test]
fn an_empty_pattern_matches_nothing_in_the_program() {
    if !alone!() {
        return;
    }
    let ground = Ground::new("sha1");
    let files: [(&[u8], usize, &[u8]); 5] = [
        (b"  \n", 1, b""),
        (b"!\n", 1, b"!"),
        (b"/\n", 1, b"/"),
        (b"a\r\n\r\n", 2, b""),
        (b"x\n! \n", 2, b"!"),
    ];
    for (file, line, pattern) in files {
        for fold in [false, true] {
            let (repo, _) = ground.repo(fold, &[(".gitignore", file)]);
            fs::create_dir_all(repo.root.join("d")).unwrap();
            let paths: [&[u8]; 3] = [b"d/", b"d", b"f"];
            let found = repo.ignore_rules(&paths, "cannot ask").unwrap();
            assert_eq!(found, [None, None, None], "{file:?} {fold}");
            let git = Oracle(&repo).ignore_rules(&paths, "cannot ask").unwrap();
            let named = git[0]
                .as_ref()
                .map(|rule| (rule.line, rule.pattern.as_slice()));
            assert_eq!(named, Some((line, pattern)), "{file:?} {fold}");
            assert_eq!(git[1..], [None, None], "{file:?} {fold}");
        }
    }
}
