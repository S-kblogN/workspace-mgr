//! The deciding rule of a path as the library finds it by `git`'s own walk
//! over the ignore files, against `git check-ignore -v`. Every case sets
//! `core.ignoreCase` and `core.excludesFile` in the repository, so neither
//! the file system nor an ignore file of whoever runs the tests decides.

use super::*;
use crate::git::DecidingRule;

const ODD_QUERY: &str = "a path git reads in its own way";
const NUL_IN_IGNORE: &str = "a NUL byte in an ignore file";
const MARKED: &str = "an ignore file that may start with a byte order mark";
const ENDS_IN_CR: &str = "a carriage return at the end of an ignore file";
const BLANK_PATTERN: &str = "a pattern that is empty or blank";
const ESCAPED_DOLLAR: &str = "a pattern that starts with an escaped dollar";
const ASTERISKS: &str = "two asterisks beside other text";
const ODD_SET: &str = "a bracket and a colon that name no set";
const FOLDED_ESCAPE: &str = "an escape while case is folded";
const FOLDED_CLASS: &str = "a class while case is folded";
const FOLDED_BYTE: &str = "a byte beyond ASCII in a pattern while case is folded";
const MANY_ASTERISKS: &str = "a pattern with very many asterisks";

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

/// Asks both backends for the paths of `rows` at once and holds the answer
/// against the rows.
fn ask(repo: &GitRepo, global: &Path, route: Expect, rows: &[(&[u8], Rule)], label: &str) {
    let paths: Vec<&[u8]> = rows.iter().map(|(path, _)| *path).collect();
    let rules = agree(repo, route, |repo| repo.ignore_rules(&paths, "cannot ask"))
        .unwrap_or_else(|error| panic!("{label}: {error}"));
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
    ask(&repo, &global, case.route, case.queries, &label);
}

impl Ground {
    fn format(&self) -> String {
        git(&self.template, ["rev-parse", "--show-object-format"])
    }
}

// What `git` 2.54 printed for each case.
#[rustfmt::skip]
const CASES: &[Case] = &[
    Case { label: "deeper file, shallower file, info/exclude, global", fold: &[false, true], files: &[(".gitignore", b"f\n"), ("d/.gitignore", b"f\n"), ("d/e/.gitignore", b"!f\n"), ("INFO", b"f\ng\n/top\n"), ("GLOBAL", b"f\ng\nh\n/top\n/gtop\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"f", Some((".gitignore", 1, b"f"))), (b"d/f", Some(("d/.gitignore", 1, b"f"))), (b"d/e/f", Some(("d/e/.gitignore", 1, b"!f"))), (b"g", Some((".git/info/exclude", 2, b"g"))), (b"d/g", Some((".git/info/exclude", 2, b"g"))), (b"h", Some(("GLOBAL", 3, b"h"))), (b"d/e/h", Some(("GLOBAL", 3, b"h"))), (b"k", None), (b"top", Some((".git/info/exclude", 3, b"/top"))), (b"d/top", None), (b"gtop", Some(("GLOBAL", 5, b"/gtop"))), (b"d/gtop", None)] },
    Case { label: "the last matching line wins", fold: &[false, true], files: &[(".gitignore", b"x\n!x\nx\n*.o\n!a.o\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"x", Some((".gitignore", 3, b"x"))), (b"a.o", Some((".gitignore", 5, b"!a.o"))), (b"b.o", Some((".gitignore", 4, b"*.o"))), (b"d/a.o", Some((".gitignore", 5, b"!a.o"))), (b"y", None)] },
    Case { label: "a negative match in a deeper source ends the search", fold: &[false, true], files: &[(".gitignore", b"*.log\n"), ("d/.gitignore", b"!keep.log\n"), ("INFO", b"keep.log\n"), ("GLOBAL", b"keep.log\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"d/keep.log", Some(("d/.gitignore", 1, b"!keep.log"))), (b"d/a.log", Some((".gitignore", 1, b"*.log"))), (b"keep.log", Some((".gitignore", 1, b"*.log"))), (b"d/e/keep.log", Some(("d/.gitignore", 1, b"!keep.log")))] },
    Case { label: "a pattern of a directory counts from that directory", fold: &[false, true], files: &[("d/.gitignore", b"/a\nb/c\n*.x\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"d/a", Some(("d/.gitignore", 1, b"/a"))), (b"d/e/a", None), (b"d/b/c", Some(("d/.gitignore", 2, b"b/c"))), (b"d/e/b/c", None), (b"d/e/f.x", Some(("d/.gitignore", 3, b"*.x"))), (b"a", None), (b"f.x", None)] },
    Case { label: "an excluded parent decides and cannot be undone", fold: &[false, true], files: &[(".gitignore", b"p/\n!p/q/r/f\n!p/q/\n")], dirs: &["p/q/r"], touch: &[], route: Expect::Library, queries: &[(b"p/q/r/f", Some((".gitignore", 1, b"p/"))), (b"p/q/", Some((".gitignore", 1, b"p/"))), (b"p/q", Some((".gitignore", 1, b"p/"))), (b"p/x", Some((".gitignore", 1, b"p/"))), (b"p", Some((".gitignore", 1, b"p/"))), (b"p/", Some((".gitignore", 1, b"p/"))), (b"x/p/f", Some((".gitignore", 1, b"p/")))] },
    Case { label: "no file is read below an excluded directory", fold: &[false], files: &[(".gitignore", b"p/\n"), ("p/.gitignore", b"a**b\n")], dirs: &["p"], touch: &[], route: Expect::Library, queries: &[(b"p/x", Some((".gitignore", 1, b"p/"))), (b"p/q/x", Some((".gitignore", 1, b"p/"))), (b"p", Some((".gitignore", 1, b"p/")))] },
    Case { label: "the same file is read when the directory is not excluded", fold: &[false], files: &[(".gitignore", b"q/\n"), ("p/.gitignore", b"a**b\n")], dirs: &["p"], touch: &[], route: Expect::Git(ASTERISKS), queries: &[(b"p/x", None)] },
    Case { label: "a re-included directory below a wildcard", fold: &[false, true], files: &[(".gitignore", b"p/*\n!p/q/\n")], dirs: &["p/q"], touch: &[], route: Expect::Library, queries: &[(b"p/x", Some((".gitignore", 1, b"p/*"))), (b"p/q", Some((".gitignore", 2, b"!p/q/"))), (b"p/q/", None), (b"p/q/f", None), (b"p", None)] },
    Case { label: "everything but one directory and one file in it", fold: &[false, true], files: &[(".gitignore", b"/*\n!/o\n/o/*\n!/o/keep\n")], dirs: &["o/sub"], touch: &[], route: Expect::Library, queries: &[(b"x", Some((".gitignore", 1, b"/*"))), (b"o", Some((".gitignore", 2, b"!/o"))), (b"o/f", Some((".gitignore", 3, b"/o/*"))), (b"o/keep", Some((".gitignore", 4, b"!/o/keep"))), (b"o/sub/f", Some((".gitignore", 3, b"/o/*"))), (b"o/sub/keep", Some((".gitignore", 3, b"/o/*"))), (b"o/", Some((".gitignore", 3, b"/o/*")))] },
    Case { label: "everything but directories", fold: &[false, true], files: &[(".gitignore", b"*\n!*/\n")], dirs: &["d/e"], touch: &[], route: Expect::Library, queries: &[(b"f", Some((".gitignore", 1, b"*"))), (b"d", Some((".gitignore", 2, b"!*/"))), (b"d/f", Some((".gitignore", 1, b"*"))), (b"missing", Some((".gitignore", 1, b"*"))), (b"d/", Some((".gitignore", 2, b"!*/"))), (b"missing/", Some((".gitignore", 1, b"*"))), (b"d/e/f", Some((".gitignore", 1, b"*")))] },
    Case { label: "directory-only patterns", fold: &[false, true], files: &[(".gitignore", b"build/\nout/\nmissing/\n")], dirs: &["build", "sub"], touch: &["out"], route: Expect::Library, queries: &[(b"build", Some((".gitignore", 1, b"build/"))), (b"out", None), (b"missing", None), (b"build/", Some((".gitignore", 1, b"build/"))), (b"out/", Some((".gitignore", 2, b"out/"))), (b"missing/", Some((".gitignore", 3, b"missing/"))), (b"sub/build", None), (b"sub/build/", Some((".gitignore", 1, b"build/"))), (b"build/x", Some((".gitignore", 1, b"build/"))), (b"out/x", Some((".gitignore", 2, b"out/"))), (b"sub/missing/x", Some((".gitignore", 3, b"missing/")))] },
    Case { label: "a negated name asked with and without a slash", fold: &[false, true], files: &[(".gitignore", b"*\n!dir\n")], dirs: &["dir"], touch: &[], route: Expect::Library, queries: &[(b"dir", Some((".gitignore", 2, b"!dir"))), (b"dir/", Some((".gitignore", 1, b"*"))), (b"none", Some((".gitignore", 1, b"*"))), (b"none/", Some((".gitignore", 1, b"*"))), (b"dir/f", Some((".gitignore", 1, b"*")))] },
    Case { label: "a negated name below two asterisks asked with a slash", fold: &[false, true], files: &[(".gitignore", b"dir/**\n!dir/sub\n")], dirs: &["dir/sub"], touch: &[], route: Expect::Library, queries: &[(b"dir/sub/", Some((".gitignore", 1, b"dir/**"))), (b"dir/sub", Some((".gitignore", 2, b"!dir/sub"))), (b"dir/sub/f", Some((".gitignore", 1, b"dir/**"))), (b"dir/x", Some((".gitignore", 1, b"dir/**"))), (b"dir", None), (b"dir/", Some((".gitignore", 1, b"dir/**")))] },
    Case { label: "anchored patterns", fold: &[false, true], files: &[(".gitignore", b"/a\nb/c\n/d/e\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"a", Some((".gitignore", 1, b"/a"))), (b"x/a", None), (b"b/c", Some((".gitignore", 2, b"b/c"))), (b"x/b/c", None), (b"d/e", Some((".gitignore", 3, b"/d/e"))), (b"x/d/e", None), (b"b", None), (b"d", None)] },
    Case { label: "two asterisks as whole components", fold: &[false, true], files: &[(".gitignore", b"**/x\nq/**\nr/**/b\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"x", Some((".gitignore", 1, b"**/x"))), (b"d/x", Some((".gitignore", 1, b"**/x"))), (b"d/e/x", Some((".gitignore", 1, b"**/x"))), (b"q", None), (b"q/f", Some((".gitignore", 2, b"q/**"))), (b"q/d/f", Some((".gitignore", 2, b"q/**"))), (b"r/b", Some((".gitignore", 3, b"r/**/b"))), (b"r/m/b", Some((".gitignore", 3, b"r/**/b"))), (b"r/m/n/b", Some((".gitignore", 3, b"r/**/b"))), (b"r/mb", None), (b"s/q/f", None), (b"s/r/b", None)] },
    Case { label: "spaces at the end and escapes", fold: &[false], files: &[(".gitignore", b"a  \nb\\ \n\\#x\n\\!x\n c\nd\t\ne\\  \n#f\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"a", Some((".gitignore", 1, b"a"))), (b"a  ", None), (b"b ", Some((".gitignore", 2, b"b\\ "))), (b"b", None), (b"#x", Some((".gitignore", 3, b"\\#x"))), (b"!x", Some((".gitignore", 4, b"\\!x"))), (b" c", Some((".gitignore", 5, b" c"))), (b"c", None), (b"d\t", Some((".gitignore", 6, b"d\t"))), (b"d", None), (b"e ", Some((".gitignore", 7, b"e\\ "))), (b"e", None), (b"e  ", None), (b"#f", None), (b"f", None)] },
    Case { label: "spaces at the end while case is folded", fold: &[true], files: &[(".gitignore", b"a  \n c\nd\t\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"A", Some((".gitignore", 1, b"a"))), (b"a  ", None), (b" C", Some((".gitignore", 2, b" c"))), (b"c", None), (b"D\t", Some((".gitignore", 3, b"d\t"))), (b"d", None)] },
    Case { label: "classes", fold: &[false], files: &[(".gitignore", b"[a-c]1\n[!a]2\n[[:alpha:]]3\n[]x]4\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"a1", Some((".gitignore", 1, b"[a-c]1"))), (b"d1", None), (b"B1", None), (b"b2", Some((".gitignore", 2, b"[!a]2"))), (b"a2", None), (b"x3", Some((".gitignore", 3, b"[[:alpha:]]3"))), (b"13", None), (b"]4", Some((".gitignore", 4, b"[]x]4"))), (b"x4", Some((".gitignore", 4, b"[]x]4"))), (b"y4", None)] },
    Case { label: "classes the library folds as git does", fold: &[true], files: &[(".gitignore", b"*.py[cod]\n[a-z]x\n[0-9]y\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"A.PYC", Some((".gitignore", 1, b"*.py[cod]"))), (b"a.pyc", Some((".gitignore", 1, b"*.py[cod]"))), (b"a.pyx", None), (b"Qx", Some((".gitignore", 2, b"[a-z]x"))), (b"qX", Some((".gitignore", 2, b"[a-z]x"))), (b"1x", None), (b"5Y", Some((".gitignore", 3, b"[0-9]y"))), (b"d/M.PyO", Some((".gitignore", 1, b"*.py[cod]")))] },
    Case { label: "a class with an upper-case letter, case kept", fold: &[false], files: &[(".gitignore", b"[Bb]uild\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"build", Some((".gitignore", 1, b"[Bb]uild"))), (b"Build", Some((".gitignore", 1, b"[Bb]uild"))), (b"BUILD", None)] },
    Case { label: "a class with a letter in both cases, case folded", fold: &[true], files: &[(".gitignore", b"[Bb]uild\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"build", Some((".gitignore", 1, b"[Bb]uild"))), (b"Build", Some((".gitignore", 1, b"[Bb]uild"))), (b"BUILD", Some((".gitignore", 1, b"[Bb]uild")))] },
    Case { label: "a reversed range, case kept", fold: &[false], files: &[(".gitignore", b"[z-a]\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"m", None), (b"M", None), (b"z", Some((".gitignore", 1, b"[z-a]"))), (b"-", None)] },
    Case { label: "a reversed range, case folded", fold: &[true], files: &[(".gitignore", b"[z-a]\n")], dirs: &[], touch: &[], route: Expect::Git(FOLDED_CLASS), queries: &[(b"m", None), (b"M", None), (b"z", Some((".gitignore", 1, b"[z-a]"))), (b"-", None)] },
    Case { label: "an escaped letter, case kept", fold: &[false], files: &[(".gitignore", b"\\Ay\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"Ay", Some((".gitignore", 1, b"\\Ay"))), (b"ay", None), (b"AY", None)] },
    Case { label: "an escaped letter, case folded", fold: &[true], files: &[(".gitignore", b"\\Ay\n")], dirs: &[], touch: &[], route: Expect::Git(FOLDED_ESCAPE), queries: &[(b"Ay", None), (b"ay", None), (b"AY", None)] },
    Case { label: "a named class, case kept", fold: &[false], files: &[(".gitignore", b"[[:upper:]]\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"a", None), (b"A", Some((".gitignore", 1, b"[[:upper:]]"))), (b"1", None)] },
    Case { label: "a named class, case folded", fold: &[true], files: &[(".gitignore", b"[[:upper:]]\n")], dirs: &[], touch: &[], route: Expect::Git(FOLDED_CLASS), queries: &[(b"a", Some((".gitignore", 1, b"[[:upper:]]"))), (b"A", Some((".gitignore", 1, b"[[:upper:]]"))), (b"1", None)] },
    Case { label: "carriage returns before every line feed", fold: &[false, true], files: &[(".gitignore", b"a\r\nb/\r\n!c\r\n*.o  \r\n"), ("INFO", b"i\r\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"a", Some((".gitignore", 1, b"a"))), (b"a\r", None), (b"b/", Some((".gitignore", 2, b"b/"))), (b"c", Some((".gitignore", 3, b"!c"))), (b"x.o", Some((".gitignore", 4, b"*.o"))), (b"i", Some((".git/info/exclude", 1, b"i")))] },
    Case { label: "an empty line that ends in a carriage return", fold: &[false, true], files: &[(".gitignore", b"a\r\n\r\nb\r\n")], dirs: &[], touch: &[], route: Expect::Git(BLANK_PATTERN), queries: &[(b"a", Some((".gitignore", 1, b"a"))), (b"b", Some((".gitignore", 3, b"b"))), (b"\r", None)] },
    Case { label: "a byte order mark of UTF-8", fold: &[false, true], files: &[(".gitignore", b"\xef\xbb\xbfa\nb\n"), ("INFO", b"\xef\xbb\xbf# c\ni\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"a", Some((".gitignore", 1, b"a"))), (b"b", Some((".gitignore", 2, b"b"))), (b"\xef\xbb\xbfa", None), (b"i", Some((".git/info/exclude", 2, b"i")))] },
    Case { label: "bytes that are not UTF-8", fold: &[false], files: &[(".gitignore", b"x\ncaf\xe9*\n!caf\xe9-keep\n\xff\xfe/\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"caf\xe9-au-lait", Some((".gitignore", 2, b"caf\xe9*"))), (b"caf\xe9-keep", Some((".gitignore", 3, b"!caf\xe9-keep"))), (b"\xe9", None), (b"d/caf\xe9", Some((".gitignore", 2, b"caf\xe9*"))), (b"\xff\xfe/", Some((".gitignore", 4, b"\xff\xfe/"))), (b"\xff\xfe", None), (b"\xff\xfe/in", Some((".gitignore", 4, b"\xff\xfe/")))] },
    Case { label: "bytes that are not UTF-8, case folded", fold: &[true], files: &[(".gitignore", b"x\ncaf\xe9*\n!caf\xe9-keep\n\xff\xfe/\n")], dirs: &[], touch: &[], route: Expect::Git(FOLDED_BYTE), queries: &[(b"caf\xe9-au-lait", Some((".gitignore", 2, b"caf\xe9*"))), (b"caf\xe9-keep", Some((".gitignore", 3, b"!caf\xe9-keep"))), (b"\xe9", None), (b"d/caf\xe9", Some((".gitignore", 2, b"caf\xe9*"))), (b"\xff\xfe/", Some((".gitignore", 4, b"\xff\xfe/"))), (b"\xff\xfe", None), (b"\xff\xfe/in", Some((".gitignore", 4, b"\xff\xfe/")))] },
    Case { label: "a letter beyond ASCII and its like in UTF-8, case folded", fold: &[true], files: &[("d/.gitignore", b"/\xc3\x89*\nnotes-\xe3\x81\x82.txt\n")], dirs: &[], touch: &[], route: Expect::Git(FOLDED_BYTE), queries: &[(b"d/\xc3\x89x", Some(("d/.gitignore", 1, b"/\xc3\x89*"))), (b"d/notes-\xe3\x81\x82.txt", Some(("d/.gitignore", 2, b"notes-\xe3\x81\x82.txt"))), (b"d/NOTES-\xe3\x81\x82.TXT", Some(("d/.gitignore", 2, b"notes-\xe3\x81\x82.txt"))), (b"d/x", None)] },
    Case { label: "a byte beyond ASCII in a comment and in a path, case folded", fold: &[true], files: &[("d/.gitignore", b"# caf\xc3\xa9\n[!Dd]x\n[0-z]y\nNotes\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"d/\xc9x", Some(("d/.gitignore", 2, b"[!Dd]x"))), (b"d/\xe9x", Some(("d/.gitignore", 2, b"[!Dd]x"))), (b"d/\xe3\x81\x82x", None), (b"d/\xc9y", None), (b"d/\xffy", None), (b"d/\xc3\xa9/notes", Some(("d/.gitignore", 4, b"Notes"))), (b"d/notes\xc9", None), (b"d/\xdd", None)] },
    Case { label: "one asterisk fewer than the library follows", fold: &[false, true], files: &[("d/.gitignore", b"*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a\n"), ("e/.gitignore", b"x*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a\n"), ("f/.gitignore", b"?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*z\n"), ("g/.gitignore", b"*[z]\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"d/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Some(("d/.gitignore", 1, b"*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a"))), (b"d/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Some(("d/.gitignore", 1, b"*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a"))), (b"d/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", None), (b"d/b", None), (b"e/xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Some(("e/.gitignore", 1, b"x*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a"))), (b"e/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", None), (b"f/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqz", Some(("f/.gitignore", 1, b"?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*?*z"))), (b"f/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq", None), (b"g/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqz", Some(("g/.gitignore", 1, b"*[z]")))] },
    Case { label: "as many asterisks as the library follows", fold: &[false, true], files: &[("d/.gitignore", b"*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a\n")], dirs: &[], touch: &[], route: Expect::Git(MANY_ASTERISKS), queries: &[(b"d/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Some(("d/.gitignore", 1, b"*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a"))), (b"d/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", None), (b"d/b", None)] },
    Case { label: "more groups of two asterisks than the library follows", fold: &[false, true], files: &[("d/.gitignore", b"**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/a\n")], dirs: &[], touch: &[], route: Expect::Git(MANY_ASTERISKS), queries: &[(b"d/a", Some(("d/.gitignore", 1, b"**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/a"))), (b"d/x/y/a", Some(("d/.gitignore", 1, b"**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/a"))), (b"d/b", None)] },
    Case { label: "a first byte that may open a byte order mark", fold: &[false, true], files: &[(".gitignore", b"\xe9t\xe9\n")], dirs: &[], touch: &[], route: Expect::Git(MARKED), queries: &[(b"\xe9t\xe9", Some((".gitignore", 1, b"\xe9t\xe9"))), (b"t", None)] },
    Case { label: "a file as a leading name", fold: &[false, true], files: &[(".gitignore", b"x\nf/\n")], dirs: &[], touch: &["f", "g"], route: Expect::Library, queries: &[(b"f/x", Some((".gitignore", 2, b"f/"))), (b"f/y", Some((".gitignore", 2, b"f/"))), (b"f", None), (b"f/", Some((".gitignore", 2, b"f/"))), (b"g/x", Some((".gitignore", 1, b"x"))), (b"g/y", None)] },
    Case { label: "paths in the directory of the repository", fold: &[false, true], files: &[(".gitignore", b"config\n*.sample\n/.git/z\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b".git/config", Some((".gitignore", 1, b"config"))), (b".git/hooks/x.sample", Some((".gitignore", 2, b"*.sample"))), (b".git", None), (b".git/", None), (b".git/z", Some((".gitignore", 3, b"/.git/z"))), (b".git/info/exclude", None)] },
    Case { label: "a NUL byte", fold: &[false, true], files: &[(".gitignore", b"\x00")], dirs: &[], touch: &[], route: Expect::Git(NUL_IN_IGNORE), queries: &[(b"a", None)] },
    Case { label: "a first byte of 0x80", fold: &[false, true], files: &[(".gitignore", b"\x80")], dirs: &[], touch: &[], route: Expect::Git(MARKED), queries: &[(b"a", None), (b"\x80", Some((".gitignore", 1, b"\x80")))] },
    Case { label: "a first byte of 0x0e", fold: &[false, true], files: &[(".gitignore", b"\x0e")], dirs: &[], touch: &[], route: Expect::Git(MARKED), queries: &[(b"a", None), (b"\x0e", Some((".gitignore", 1, b"\x0e")))] },
    Case { label: "the mark of UTF-7", fold: &[false, true], files: &[(".gitignore", b"+/v")], dirs: &[], touch: &[], route: Expect::Git(MARKED), queries: &[(b"+/v", Some((".gitignore", 1, b"+/v"))), (b"v", None), (b"+", None)] },
    Case { label: "a carriage return as the last byte", fold: &[false, true], files: &[(".gitignore", b"a\r")], dirs: &[], touch: &[], route: Expect::Git(ENDS_IN_CR), queries: &[(b"a", Some((".gitignore", 1, b"a"))), (b"a\r", None)] },
    Case { label: "a space alone", fold: &[false, true], files: &[(".gitignore", b" ")], dirs: &[], touch: &[], route: Expect::Git(BLANK_PATTERN), queries: &[(b" ", None), (b"a", None)] },
    Case { label: "a slash alone", fold: &[false, true], files: &[(".gitignore", b"/")], dirs: &[], touch: &[], route: Expect::Git(BLANK_PATTERN), queries: &[(b"a", None), (b"d/", None)] },
    Case { label: "an exclamation mark alone", fold: &[false, true], files: &[(".gitignore", b"!")], dirs: &[], touch: &[], route: Expect::Git(BLANK_PATTERN), queries: &[(b"!", None), (b"a", None)] },
    Case { label: "a carriage return alone on its line", fold: &[false, true], files: &[(".gitignore", b"\r\n")], dirs: &[], touch: &[], route: Expect::Git(BLANK_PATTERN), queries: &[(b"\r", None), (b"a", None)] },
    Case { label: "a tab alone", fold: &[false, true], files: &[(".gitignore", b"\t")], dirs: &[], touch: &[], route: Expect::Git(BLANK_PATTERN), queries: &[(b"\t", Some((".gitignore", 1, b"\t"))), (b"a", None)] },
    Case { label: "an escaped dollar first", fold: &[false], files: &[(".gitignore", b"\\$")], dirs: &[], touch: &[], route: Expect::Git(ESCAPED_DOLLAR), queries: &[(b"$", Some((".gitignore", 1, b"\\$"))), (b"\\$", None)] },
    Case { label: "two asterisks after text", fold: &[false, true], files: &[(".gitignore", b"a**")], dirs: &[], touch: &[], route: Expect::Git(ASTERISKS), queries: &[(b"a", Some((".gitignore", 1, b"a**"))), (b"ab", Some((".gitignore", 1, b"a**"))), (b"a/b", Some((".gitignore", 1, b"a**")))] },
    Case { label: "two asterisks before text", fold: &[false, true], files: &[(".gitignore", b"**b")], dirs: &[], touch: &[], route: Expect::Git(ASTERISKS), queries: &[(b"b", Some((".gitignore", 1, b"**b"))), (b"ab", Some((".gitignore", 1, b"**b"))), (b"a/b", Some((".gitignore", 1, b"**b")))] },
    Case { label: "three asterisks", fold: &[false, true], files: &[(".gitignore", b"***")], dirs: &[], touch: &[], route: Expect::Git(ASTERISKS), queries: &[(b"a", Some((".gitignore", 1, b"***"))), (b"a/b", Some((".gitignore", 1, b"***")))] },
    Case { label: "a backslash while case is folded", fold: &[true], files: &[(".gitignore", b"\\")], dirs: &[], touch: &[], route: Expect::Git(FOLDED_ESCAPE), queries: &[(b"\\", None), (b"a", None)] },
    Case { label: "an escaped capital while case is folded", fold: &[true], files: &[(".gitignore", b"\\Ab\nc\\D\n")], dirs: &[], touch: &[], route: Expect::Git(FOLDED_ESCAPE), queries: &[(b"Ab", None), (b"ab", None), (b"AB", None), (b"cD", None), (b"cd", None)] },
    Case { label: "an escaped capital while case is not folded", fold: &[false], files: &[(".gitignore", b"\\Ab\nc\\D\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"Ab", Some((".gitignore", 1, b"\\Ab"))), (b"ab", None), (b"AB", None), (b"cD", Some((".gitignore", 2, b"c\\D"))), (b"cd", None)] },
    Case { label: "escapes that are no capitals while case is folded", fold: &[true], files: &[(".gitignore", b"\\#*\\#\n.\\#*\n\\a\\b\\*\n\\!x\\ \n\\[\\]\\?\\\\\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"#a#", Some((".gitignore", 1, b"\\#*\\#"))), (b"#A", None), (b"d/.#Lock", Some((".gitignore", 2, b".\\#*"))), (b"AB*", Some((".gitignore", 3, b"\\a\\b\\*"))), (b"ab*", Some((".gitignore", 3, b"\\a\\b\\*"))), (b"abc", None), (b"!X ", Some((".gitignore", 4, b"\\!x\\ "))), (b"!x", None), (b"[]?\\", Some((".gitignore", 5, b"\\[\\]\\?\\\\"))), (b"[]a\\", None)] },
    Case { label: "a class beside a hyphen while case is folded", fold: &[true], files: &[(".gitignore", b"[a]-")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"a-", Some((".gitignore", 1, b"[a]-"))), (b"A-", Some((".gitignore", 1, b"[a]-")))] },
    Case { label: "a class with a capital alone while case is folded", fold: &[true], files: &[(".gitignore", b"[D]esktop\n[!X]y\n")], dirs: &[], touch: &[], route: Expect::Git(FOLDED_CLASS), queries: &[(b"Desktop", None), (b"desktop", None), (b"xy", Some((".gitignore", 2, b"[!X]y"))), (b"Xy", Some((".gitignore", 2, b"[!X]y"))), (b"ay", Some((".gitignore", 2, b"[!X]y")))] },
    Case { label: "a class with a letter in both cases while case is folded", fold: &[true], files: &[(".gitignore", b"[Dd]esktop.ini\n*.[Oo]bj\n[!Xx]y\n[^xX]z\n[]Aa]]\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"Desktop.ini", Some((".gitignore", 1, b"[Dd]esktop.ini"))), (b"desktop.INI", Some((".gitignore", 1, b"[Dd]esktop.ini"))), (b"eesktop.ini", None), (b"d/a.OBJ", Some((".gitignore", 2, b"*.[Oo]bj"))), (b"a.pbj", None), (b"xy", None), (b"Xy", None), (b"aY", Some((".gitignore", 3, b"[!Xx]y"))), (b"XZ", None), (b"bz", Some((".gitignore", 4, b"[^xX]z"))), (b"A]", Some((".gitignore", 5, b"[]Aa]]"))), (b"]]", Some((".gitignore", 5, b"[]Aa]]"))), (b"b]", None)] },
    Case { label: "ranges of capitals while case is folded", fold: &[true], files: &[(".gitignore", b"[A-C]1\n[!A-Z]2\n[A-Ca-c]3\n[0-z]4\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"a1", Some((".gitignore", 1, b"[A-C]1"))), (b"C1", Some((".gitignore", 1, b"[A-C]1"))), (b"d1", None), (b"a2", None), (b"Z2", None), (b"_2", Some((".gitignore", 2, b"[!A-Z]2"))), (b"B3", Some((".gitignore", 3, b"[A-Ca-c]3"))), (b"d3", None), (b"_4", Some((".gitignore", 4, b"[0-z]4"))), (b"Q4", Some((".gitignore", 4, b"[0-z]4"))), (b"{4", None)] },
    Case { label: "a range from one case into the other while case is folded", fold: &[true], files: &[(".gitignore", b"[A-z]1\n[a-Z]2\n[X-b]3\n")], dirs: &[], touch: &[], route: Expect::Git(FOLDED_CLASS), queries: &[(b"_1", Some((".gitignore", 1, b"[A-z]1"))), (b"a1", Some((".gitignore", 1, b"[A-z]1"))), (b"a2", Some((".gitignore", 2, b"[a-Z]2"))), (b"b2", None), (b"Z2", None), (b"_3", Some((".gitignore", 3, b"[X-b]3"))), (b"y3", Some((".gitignore", 3, b"[X-b]3"))), (b"c3", None)] },
    Case { label: "a bracket and a colon that name no set", fold: &[false, true], files: &[(".gitignore", b"[[:b ]*b\n")], dirs: &[], touch: &[], route: Expect::Git(ODD_SET), queries: &[(b" b", Some((".gitignore", 1, b"[[:b ]*b"))), (b"[b", Some((".gitignore", 1, b"[[:b ]*b"))), (b"ab", None)] },
    Case { label: "a named set while case is not folded", fold: &[false], files: &[(".gitignore", b"[[:upper:]]1\n[![:digit:]x]2\n")], dirs: &[], touch: &[], route: Expect::Library, queries: &[(b"A1", Some((".gitignore", 1, b"[[:upper:]]1"))), (b"a1", None), (b"a2", Some((".gitignore", 2, b"[![:digit:]x]2"))), (b"72", None), (b"x2", None)] },
    Case { label: "a doubt in info/exclude", fold: &[false, true], files: &[("INFO", b"a**\n")], dirs: &[], touch: &[], route: Expect::Git(ASTERISKS), queries: &[(b"a", Some((".git/info/exclude", 1, b"a**")))] },
    Case { label: "a doubt in the file of the user", fold: &[false, true], files: &[("GLOBAL", b"a**\n")], dirs: &[], touch: &[], route: Expect::Git(ASTERISKS), queries: &[(b"a", Some(("GLOBAL", 1, b"a**")))] },
    Case { label: "only the file of the last path is in doubt", fold: &[false, true], files: &[(".gitignore", b"x\n"), ("d/.gitignore", b"a**b\n")], dirs: &["d", "e"], touch: &[], route: Expect::Git(ASTERISKS), queries: &[(b"x", Some((".gitignore", 1, b"x"))), (b"y", None), (b"e/x", Some((".gitignore", 1, b"x"))), (b"d/ab", Some(("d/.gitignore", 1, b"a**b")))] },
    Case { label: "only the last path is in doubt", fold: &[false, true], files: &[(".gitignore", b"x\n")], dirs: &[], touch: &[], route: Expect::Git(ODD_QUERY), queries: &[(b"x", Some((".gitignore", 1, b"x"))), (b"y", None), (b"d/x", Some((".gitignore", 1, b"x"))), (b"d//x", Some((".gitignore", 1, b"x")))] },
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

/// The table has a case for each value of `core.ignoreCase`, for a library
/// answer and for each doubt of the scanner.
#[test]
fn the_cases_cover_both_routes_and_both_cases() {
    let folded = |fold: bool| CASES.iter().filter(move |case| case.fold.contains(&fold));
    for fold in [false, true] {
        assert!(
            folded(fold)
                .filter(|case| case.route == Expect::Library)
                .count()
                >= 15
        );
    }
    for doubt in [
        ODD_QUERY,
        NUL_IN_IGNORE,
        MARKED,
        ENDS_IN_CR,
        BLANK_PATTERN,
        ESCAPED_DOLLAR,
        ASTERISKS,
        ODD_SET,
        FOLDED_ESCAPE,
        FOLDED_CLASS,
        FOLDED_BYTE,
        MANY_ASTERISKS,
    ] {
        let cases = CASES.iter().filter(|case| case.route == Expect::Git(doubt));
        assert!(cases.count() >= 1, "{doubt}");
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
            ask(&repo, &global, Expect::Library, &rows, "a long line");

            let (repo, global) = ground.repo(fold, &[("d/.gitignore", &many), (GLOBAL, &many)]);
            let rows: [(&[u8], Rule); 5] = [
                (b"d/p99999", Some(("d/.gitignore", 100_000, b"p99999"))),
                (b"d/p0", Some(("d/.gitignore", 1, b"p0"))),
                (b"d/e/p31415", Some(("d/.gitignore", 31_416, b"p31415"))),
                (b"p777", Some((GLOBAL, 778, b"p777"))),
                (b"d/q", None),
            ];
            ask(&repo, &global, Expect::Library, &rows, "many lines");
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
        ask(&repo, &global, Expect::Library, &rows, "tracked");
        // With the index `git` reports no tracked path.
        let tracked = repo.run_unchecked(["check-ignore", "-v", "t.log"]).unwrap();
        assert_eq!((tracked.code, tracked.stdout.as_str()), (1, ""));

        fs::write(repo.root.join(".git/index"), b"not an index\n").unwrap();
        ask(&repo, &global, Expect::Library, &rows, "garbage index");
        let refused = repo.run_unchecked(["check-ignore", "-v", "t.log"]).unwrap();
        assert_eq!(refused.code, 128, "{refused:?}");
    }
}

/// `git` refuses an exclude file that is a directory before it reads the
/// query. A query that fills the pipe is then cut off, one that fits may
/// have been written: the refusal has to read the same.
#[test]
fn a_refusal_before_the_query_is_read_reads_the_same_for_any_query() {
    if !alone!() {
        return;
    }
    let ground = Ground::new("sha1");
    let (repo, _) = ground.repo(false, &[]);
    let exclude = repo.root.join(".git/info/exclude");
    let _ = fs::remove_file(&exclude);
    fs::create_dir_all(&exclude).unwrap();
    let many: Vec<Vec<u8>> = (0..20_000)
        .map(|number| format!("some/directory/of/the/query/{number:0100}").into_bytes())
        .collect();
    let many: Vec<&[u8]> = many.iter().map(Vec::as_slice).collect();
    let one: Vec<&[u8]> = vec![b"a"];
    for paths in [&one, &many] {
        let refused = agree(
            &repo,
            Expect::Git("an exclude file that is not a file"),
            |repo| repo.ignore_rules(paths, "cannot ask"),
        );
        assert_eq!(
            refused.unwrap_err(),
            "cannot ask: fatal: cannot use .git/info/exclude as an exclude file"
        );
    }
}

/// The rules the product writes into the root ignore file of every managed
/// repository. The library answers under them whether case is folded, as
/// `git init` sets it on a file system that folds case, or not: the class
/// with a capital letter among them holds the small letter as well, and
/// no escape stands before a capital.
#[test]
fn the_rules_of_the_product_are_answered_by_the_library() {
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
    // Every rule of the product, not only those of the rows, passes the
    // scanner under both values.
    for fold in [false, true] {
        assert_eq!(library::ignore_file_doubt(file.as_bytes(), fold), None);
    }
    for format in FORMATS {
        let ground = Ground::new(format);
        for fold in [false, true] {
            let (repo, _) = ground.repo(fold, &[(".gitignore", file.as_bytes())]);
            let found = agree(&repo, Expect::Library, |repo| {
                repo.ignore_rules(&paths, "cannot ask")
            });
            // And so by default.
            let (_, taken) = routes(|| {
                with_backend(Choice::Default, || repo.ignore_rules(&paths, "cannot ask"))
            });
            assert_eq!(taken, [(Helper::IgnoreRules, Route::Library)]);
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

/// The library is asked first by default and `git` answers what it
/// doubts.
#[test]
fn ignore_rules_are_the_library_s_by_default() {
    if !alone!() {
        return;
    }
    assert!(super::super::MOVED.contains(&Helper::IgnoreRules));
    let ground = Ground::new("sha1");
    let (repo, _) = ground.repo(false, &[(".gitignore", b"x\n")]);
    let ask = |choice| {
        let (rules, taken) =
            routes(|| with_backend(choice, || repo.ignore_rules(&[b"x", b"y"], "cannot ask")));
        let lines: Vec<Option<usize>> = rules
            .unwrap()
            .iter()
            .map(|rule| rule.as_ref().map(|rule| rule.line))
            .collect();
        assert_eq!(lines, [Some(1), None]);
        taken
    };
    assert_eq!(
        ask(Choice::Default),
        [(Helper::IgnoreRules, Route::Library)]
    );
    let chosen = Route::Subprocess("the git backend is chosen");
    assert_eq!(ask(Choice::Subprocess), [(Helper::IgnoreRules, chosen)]);
    assert_eq!(
        ask(Choice::Library),
        [(Helper::IgnoreRules, Route::Library)]
    );
    // Nothing to ask is no query at all.
    let (rules, taken) =
        routes(|| with_backend(Choice::Library, || repo.ignore_rules(&[], "cannot ask")));
    assert!(rules.unwrap().is_empty() && taken.is_empty());
    let (refused, taken) = routes(|| {
        with_backend(Choice::Library, || {
            repo.ignore_rules(&[b"a\0b"], "cannot ask")
        })
    });
    assert!(refused.is_err() && taken.is_empty());
}
