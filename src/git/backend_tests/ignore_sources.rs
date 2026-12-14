//! Where the rules of an ignore query come from, and what `git` refuses,
//! rewrites or dies on: odd files in the place of an ignore file, paths the
//! library must not judge, shapes of repository, and the environment. Every
//! case asks both backends and says who has to answer; where `git` fails,
//! both fail with its words.

use std::os::unix::fs::{PermissionsExt, symlink};

use super::environment::{Variables, staged_in};
use super::*;
use crate::git::DecidingRule;

const ODD_QUERY: &str = "a path git reads in its own way";
const BEYOND_LINK: &str = "a path beyond a symbolic link";
const UNEXAMINED: &str = "a path the library cannot examine";
const LINKED_IGNORE: &str = "an ignore file that is a symbolic link";
const ODD_IGNORE: &str = "an ignore file that is not a file";
const ODD_EXCLUDE: &str = "an exclude file that is not a file";
const LARGE_IGNORE: &str = "a large ignore file";
const UNREAD_IGNORE: &str = "an ignore file the library cannot read";
const EXCLUDE_NAME: &str = "info/exclude under a name of git's";
const EXCLUDES_FILE: &str = "core.excludesFile is not a plain path";
const HOME_NOT_TEXT: &str = "the home of the user is not text";
const EMPTY_HOME: &str = "the home of the user is empty";
const NOT_BOOLEAN: &str = "a boolean git reads in its own way";
const ENVIRONMENT: &str = "a Git environment variable is set";
const NO_ENTRY: &str = "no .git entry in the root";
const INCLUDES: &str = "configuration includes";
const REPLACE_REFS: &str = "replace refs";
const NOT_THE_ROOT: &str = "the work tree is not the root";
const UNOPENED: &str = "the library cannot open the repository";

const FAILURE: &str = "cannot ask";
const LARGEST: u64 = library::LARGEST_IGNORE;

/// Source, line and pattern. `{out}` in a source stands for the directory
/// around the repository of the case.
type Rule<'a> = Option<(&'a str, usize, &'a [u8])>;

/// One thing a case puts in place. Names count from the root of its
/// repository, which lies in a directory of its own: `../x` is beside the
/// repository. `{out}` stands for that directory as an absolute path.
enum Make {
    File(&'static str, &'static [u8]),
    /// A file of this size whose first line is the pattern `big`.
    Big(&'static str, u64),
    Dir(&'static str),
    /// A symbolic link and what it points to.
    Link(&'static str, &'static str),
    Gone(&'static str),
    /// Lines for the end of the repository's configuration.
    Config(&'static str),
    /// Without any permission, once everything else is in place.
    Locked(&'static str),
}

enum Want {
    /// The rule of each path.
    Rules(&'static [(&'static [u8], Rule<'static>)]),
    /// `git` fails for these paths and says this.
    Fails(&'static [&'static [u8]], &'static str),
    /// What the `git` of this machine says, which depends on its version.
    Agreed(&'static [&'static [u8]]),
}

struct Case {
    label: &'static str,
    make: &'static [Make],
    route: Expect,
    want: Want,
}

/// One template repository; every case gets a copy with `core.ignoreCase`
/// off, in a directory of its own.
struct Ground {
    _directory: tempfile::TempDir,
    base: PathBuf,
    format: &'static str,
    template: GitRepo,
    places: std::cell::Cell<usize>,
}

impl Ground {
    fn new(format: &'static str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let template = init(&base.join("template"), format);
        Self {
            _directory: directory,
            base,
            format,
            template,
            places: std::cell::Cell::new(0),
        }
    }

    /// A new directory and the repository `r` in it.
    fn place(&self) -> (PathBuf, GitRepo) {
        let number = self.places.get();
        self.places.set(number + 1);
        let out = self.base.join(format!("place-{number}"));
        let repo = GitRepo::at(out.join("r"));
        copy_tree(&self.template.root, &repo.root);
        append(&repo, "[core]\n\tignoreCase = false\n");
        (out, repo)
    }
}

/// Gives back the permissions a case took away, so that its directory can
/// be removed.
struct Locked(Vec<PathBuf>);

impl Locked {
    /// False for a user no permission stops.
    fn holds(&self) -> bool {
        let shut = |path: &PathBuf| fs::read_dir(path).is_err() && fs::read(path).is_err();
        self.0.iter().all(shut)
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
        }
    }
}

fn make(out: &Path, repo: &GitRepo, steps: &[Make]) -> Locked {
    let at = |name: &str| {
        let path = repo.root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        path
    };
    let filled = |words: &str| words.replace("{out}", text(out));
    let mut locked = Vec::new();
    for step in steps {
        match step {
            Make::File(name, content) => fs::write(at(name), content).unwrap(),
            Make::Big(name, size) => {
                let mut content = b"big\n#".to_vec();
                content.resize(usize::try_from(*size).unwrap() - 1, b'x');
                content.push(b'\n');
                fs::write(at(name), content).unwrap();
            }
            Make::Dir(name) => fs::create_dir_all(at(name)).unwrap(),
            Make::Link(name, target) => symlink(filled(target), at(name)).unwrap(),
            Make::Gone(name) => {
                let path = at(name);
                if path.is_dir() {
                    fs::remove_dir_all(path).unwrap();
                } else if path.exists() {
                    fs::remove_file(path).unwrap();
                }
            }
            Make::Config(settings) => append(repo, &filled(settings)),
            Make::Locked(name) => locked.push(at(name)),
        }
    }
    for path in &locked {
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
    }
    Locked(locked)
}

fn asked(repo: &GitRepo, route: Expect, paths: &[&[u8]]) -> Found {
    agree(repo, route, |repo| repo.ignore_rules(paths, FAILURE))
}

type Found = std::result::Result<Vec<Option<DecidingRule>>, String>;

/// Asks both backends for the paths of `rows` at once and holds the answer
/// against the rows.
fn ask(repo: &GitRepo, route: Expect, rows: &[(&[u8], Rule)], label: &str) {
    let paths: Vec<&[u8]> = rows.iter().map(|(path, _)| *path).collect();
    let rules = asked(repo, route, &paths).unwrap_or_else(|error| panic!("{label}: {error}"));
    for ((path, found), (_, wanted)) in paths.iter().zip(&rules).zip(rows) {
        let wanted = wanted.map(|(source, line, pattern)| DecidingRule {
            source: source.as_bytes().to_vec(),
            line,
            pattern: pattern.to_vec(),
        });
        let path = String::from_utf8_lossy(path);
        assert_eq!(*found, wanted, "{label}: {path:?}");
    }
}

/// Both backends fail, with the words of the caller and then `git`'s.
fn fails(repo: &GitRepo, route: Expect, paths: &[&[u8]], says: &str, label: &str) {
    let error = asked(repo, route, paths).expect_err(label);
    let prefix = format!("{FAILURE}: ");
    assert!(
        error.starts_with(&prefix) && error.contains(says),
        "{label}: {error}"
    );
}

fn check(ground: &Ground, case: &Case) {
    let (out, repo) = ground.place();
    let locked = make(&out, &repo, case.make);
    if !locked.holds() {
        return;
    }
    let label = format!("{} ({})", case.label, ground.format);
    let filled = |words: &str| words.replace("{out}", text(&out));
    match case.want {
        Want::Rules(rows) => {
            let sources: Vec<Option<String>> = rows
                .iter()
                .map(|(_, rule)| rule.map(|(source, _, _)| filled(source)))
                .collect();
            let rows: Vec<(&[u8], Rule)> = rows
                .iter()
                .zip(&sources)
                .map(|((path, rule), source)| {
                    let rule =
                        rule.map(|(_, line, pattern)| (source.as_deref().unwrap(), line, pattern));
                    (*path, rule)
                })
                .collect();
            ask(&repo, case.route, &rows, &label);
        }
        Want::Fails(paths, says) => fails(&repo, case.route, paths, &filled(says), &label),
        Want::Agreed(paths) => {
            let _ = asked(&repo, case.route, paths);
        }
    }
}

const EXCLUDE: &str = ".git/info/exclude";
const LOWER: &[u8] = b"camelcase";
const FOLDED: &[(&[u8], Rule)] = &[(LOWER, Some((".gitignore", 1, b"CamelCase")))];
const KEPT: &[(&[u8], Rule)] = &[(LOWER, None)];
const MIXED: Make = Make::File(".gitignore", b"CamelCase\n");

#[rustfmt::skip]
const CASES: &[Case] = &[
    // Files of a directory.
    Case { label: "a .gitignore that is a link to a file of the tree", make: &[Make::File("rules", b"a\n"), Make::Link(".gitignore", "rules"), Make::File(EXCLUDE, b"b\n")], route: Expect::Git(LINKED_IGNORE), want: Want::Rules(&[(b"a", None), (b"b", Some((EXCLUDE, 1, b"b")))]) },
    Case { label: "a .gitignore that is a link to a file outside", make: &[Make::File("../rules", b"a\n"), Make::Link(".gitignore", "{out}/rules")], route: Expect::Git(LINKED_IGNORE), want: Want::Rules(&[(b"a", None)]) },
    Case { label: "a .gitignore that is a link to nothing", make: &[Make::Link(".gitignore", "nowhere")], route: Expect::Git(LINKED_IGNORE), want: Want::Rules(&[(b"a", None)]) },
    Case { label: "a deeper .gitignore that is a link", make: &[Make::File("rules", b"a\n"), Make::Link("d/.gitignore", "../rules")], route: Expect::Git(LINKED_IGNORE), want: Want::Rules(&[(b"d/a", None), (b"a", None)]) },
    Case { label: "a link that no path passes is not looked at", make: &[Make::File("rules", b"a\n"), Make::Link("d/.gitignore", "../rules")], route: Expect::Library, want: Want::Rules(&[(b"a", None), (b"e/a", None), (b"d", None)]) },
    Case { label: "a directory named .gitignore", make: &[Make::Dir(".gitignore")], route: Expect::Git(ODD_IGNORE), want: Want::Rules(&[(b"a", None)]) },
    Case { label: "a .gitignore nobody may read", make: &[Make::File(".gitignore", b"a\n"), Make::Locked(".gitignore")], route: Expect::Git(UNREAD_IGNORE), want: Want::Rules(&[(b"a", None)]) },
    Case { label: "a .gitignore in a directory nobody may read", make: &[Make::File(".gitignore", b"*.log\n"), Make::File("locked/.gitignore", b"a\n"), Make::Locked("locked")], route: Expect::Git(UNREAD_IGNORE), want: Want::Rules(&[(b"locked/a", None), (b"locked/b.log", Some((".gitignore", 1, b"*.log")))]) },
    Case { label: "a path below a directory nobody may read", make: &[Make::File(".gitignore", b"*.log\n"), Make::Dir("locked/sub"), Make::Locked("locked")], route: Expect::Git(UNEXAMINED), want: Want::Rules(&[(b"locked/sub/a", None), (b"locked/sub/b.log", Some((".gitignore", 1, b"*.log")))]) },
    Case { label: "an empty .gitignore", make: &[Make::File(".gitignore", b""), Make::File("d/.gitignore", b"")], route: Expect::Library, want: Want::Rules(&[(b"a", None), (b"d/a", None)]) },
    Case { label: "a .gitignore of the largest size the library reads", make: &[Make::Big(".gitignore", LARGEST)], route: Expect::Library, want: Want::Rules(&[(b"big", Some((".gitignore", 1, b"big"))), (b"x", None)]) },
    Case { label: "a .gitignore one byte larger", make: &[Make::Big(".gitignore", LARGEST + 1)], route: Expect::Git(LARGE_IGNORE), want: Want::Rules(&[(b"big", Some((".gitignore", 1, b"big"))), (b"x", None)]) },
    Case { label: "a deeper .gitignore one byte larger", make: &[Make::Big("d/.gitignore", LARGEST + 1)], route: Expect::Git(LARGE_IGNORE), want: Want::Rules(&[(b"d/big", Some(("d/.gitignore", 1, b"big"))), (b"big", None)]) },

    Case { label: "a directory with a .git of its own", make: &[Make::File(".gitignore", b"a\n"), Make::Dir("nested/.git"), Make::File("nested/.gitignore", b"!a\nn\n")], route: Expect::Library, want: Want::Rules(&[(b"nested/a", Some(("nested/.gitignore", 1, b"!a"))), (b"nested/n", Some(("nested/.gitignore", 2, b"n"))), (b"nested/.git/a", Some(("nested/.gitignore", 1, b"!a"))), (b"nested", None)]) },
    Case { label: "settings that change no ignore decision", make: &[Make::File(".gitignore", b"a\n"), Make::Config("[core]\n\tsparseCheckout = true\n\tuntrackedCache = true\n\tquotePath = true\n\tattributesFile = /nowhere\n\tprecomposeUnicode = false\n[status]\n\tshowUntrackedFiles = no\n")], route: Expect::Library, want: Want::Rules(&[(b"a", Some((".gitignore", 1, b"a"))), (b"b", None)]) },

    // info/exclude.
    Case { label: "no info/exclude", make: &[Make::Gone(EXCLUDE), Make::File(".gitignore", b"a\n")], route: Expect::Library, want: Want::Rules(&[(b"a", Some((".gitignore", 1, b"a"))), (b"b", None)]) },
    Case { label: "no info directory", make: &[Make::Gone(".git/info"), Make::File(".gitignore", b"a\n")], route: Expect::Library, want: Want::Rules(&[(b"a", Some((".gitignore", 1, b"a"))), (b"b", None)]) },
    Case { label: "info/exclude that is a link to a file", make: &[Make::File("../rules", b"a\n"), Make::Gone(EXCLUDE), Make::Link(EXCLUDE, "{out}/rules")], route: Expect::Library, want: Want::Rules(&[(b"a", Some((EXCLUDE, 1, b"a"))), (b"b", None)]) },
    Case { label: "info/exclude that is a link to nothing", make: &[Make::Gone(EXCLUDE), Make::Link(EXCLUDE, "nowhere")], route: Expect::Library, want: Want::Rules(&[(b"a", None)]) },
    Case { label: "info/exclude that is a link to a directory", make: &[Make::Gone(EXCLUDE), Make::Link(EXCLUDE, "{out}")], route: Expect::Git(ODD_EXCLUDE), want: Want::Fails(&[b"a"], "cannot use .git/info/exclude as an exclude file") },
    Case { label: "info/exclude that is a link to itself", make: &[Make::Gone(EXCLUDE), Make::Link(EXCLUDE, "exclude")], route: Expect::Git(UNREAD_IGNORE), want: Want::Rules(&[(b"a", None)]) },
    Case { label: "info/exclude that is a directory", make: &[Make::Gone(EXCLUDE), Make::Dir(EXCLUDE)], route: Expect::Git(ODD_EXCLUDE), want: Want::Fails(&[b"a"], "cannot use .git/info/exclude as an exclude file") },
    Case { label: "info/exclude nobody may read", make: &[Make::File(EXCLUDE, b"a\n"), Make::Locked(EXCLUDE)], route: Expect::Git(UNREAD_IGNORE), want: Want::Rules(&[(b"a", None)]) },
    Case { label: "info/exclude of the largest size", make: &[Make::Big(EXCLUDE, LARGEST)], route: Expect::Library, want: Want::Rules(&[(b"big", Some((EXCLUDE, 1, b"big")))]) },
    Case { label: "info/exclude one byte larger", make: &[Make::Big(EXCLUDE, LARGEST + 1)], route: Expect::Git(LARGE_IGNORE), want: Want::Rules(&[(b"big", Some((EXCLUDE, 1, b"big")))]) },

    // The file `core.excludesFile` names.
    Case { label: "an absolute excludes file", make: &[Make::Config("[core]\n\texcludesFile = {out}/gl\n"), Make::File("../gl", b"a\n")], route: Expect::Library, want: Want::Rules(&[(b"a", Some(("{out}/gl", 1, b"a"))), (b"d/a", Some(("{out}/gl", 1, b"a"))), (b"b", None)]) },
    Case { label: "an absolute excludes file that is not there", make: &[Make::Config("[core]\n\texcludesFile = {out}/gl\n")], route: Expect::Library, want: Want::Rules(&[(b"a", None)]) },
    Case { label: "an excludes file below a file", make: &[Make::Config("[core]\n\texcludesFile = {out}/gl/under\n"), Make::File("../gl", b"a\n")], route: Expect::Library, want: Want::Rules(&[(b"a", None)]) },
    Case { label: "a relative excludes file", make: &[Make::Config("[core]\n\texcludesFile = rel/gl\n"), Make::File("rel/gl", b"a\n")], route: Expect::Library, want: Want::Rules(&[(b"a", Some(("rel/gl", 1, b"a"))), (b"d/a", Some(("rel/gl", 1, b"a")))]) },
    Case { label: "a relative excludes file with a dot", make: &[Make::Config("[core]\n\texcludesFile = ./rel\n"), Make::File("rel", b"a\n")], route: Expect::Library, want: Want::Rules(&[(b"a", Some(("./rel", 1, b"a")))]) },
    Case { label: "a relative excludes file outside", make: &[Make::Config("[core]\n\texcludesFile = ../gl\n"), Make::File("../gl", b"a\n")], route: Expect::Library, want: Want::Rules(&[(b"a", Some(("../gl", 1, b"a")))]) },
    Case { label: "an excludes file that is a link", make: &[Make::Config("[core]\n\texcludesFile = {out}/link\n"), Make::File("../gl", b"a\n"), Make::Link("../link", "gl")], route: Expect::Library, want: Want::Rules(&[(b"a", Some(("{out}/link", 1, b"a")))]) },
    Case { label: "an excludes file that is a directory", make: &[Make::Config("[core]\n\texcludesFile = {out}/gl\n"), Make::Dir("../gl")], route: Expect::Git(ODD_EXCLUDE), want: Want::Fails(&[b"a"], "cannot use {out}/gl as an exclude file") },
    Case { label: "an excludes file named with two dots and two slashes", make: &[Make::Config("[core]\n\texcludesFile = {out}/r/..//gl\n"), Make::File("../gl", b"a\n")], route: Expect::Library, want: Want::Rules(&[(b"a", Some(("{out}/r/..//gl", 1, b"a")))]) },
    Case { label: "an excludes file nobody may read", make: &[Make::Config("[core]\n\texcludesFile = {out}/gl\n"), Make::File("../gl", b"a\n"), Make::Locked("../gl")], route: Expect::Git(UNREAD_IGNORE), want: Want::Rules(&[(b"a", None)]) },
    Case { label: "an excludes file one byte too large", make: &[Make::Config("[core]\n\texcludesFile = {out}/gl\n"), Make::Big("../gl", LARGEST + 1)], route: Expect::Git(LARGE_IGNORE), want: Want::Rules(&[(b"big", Some(("{out}/gl", 1, b"big")))]) },
    Case { label: "an excludes file named with a slash at its end", make: &[Make::Config("[core]\n\texcludesFile = {out}/gl/\n"), Make::File("../gl", b"a\n")], route: Expect::Library, want: Want::Rules(&[(b"a", None)]) },
    Case { label: "a directory named with a slash at its end", make: &[Make::Config("[core]\n\texcludesFile = {out}/gl/\n"), Make::Dir("../gl")], route: Expect::Git(ODD_EXCLUDE), want: Want::Fails(&[b"a"], "cannot use {out}/gl/ as an exclude file") },
    Case { label: "the file of a directory as the excludes file", make: &[Make::Config("[core]\n\texcludesFile = d/.gitignore\n"), Make::File("d/.gitignore", b"/a\nb\n")], route: Expect::Library, want: Want::Rules(&[(b"a", Some(("d/.gitignore", 1, b"/a"))), (b"d/a", Some(("d/.gitignore", 1, b"/a"))), (b"e/a", None), (b"e/b", Some(("d/.gitignore", 2, b"b"))), (b"d/e/a", None)]) },
    Case { label: "the home itself as the excludes file", make: &[Make::Config("[core]\n\texcludesFile = ~\n")], route: Expect::Git(EXCLUDES_FILE), want: Want::Fails(&[b"a"], "as an exclude file") },
    Case { label: "the home with a slash as the excludes file", make: &[Make::Config("[core]\n\texcludesFile = ~/\n")], route: Expect::Git(ODD_EXCLUDE), want: Want::Fails(&[b"a"], "/ as an exclude file") },
    Case { label: "the last of two excludes files", make: &[Make::Config("[core]\n\texcludesFile = {out}/first\n\texcludesFile = {out}/gl\n"), Make::File("../first", b"b\n"), Make::File("../gl", b"a\n")], route: Expect::Library, want: Want::Rules(&[(b"a", Some(("{out}/gl", 1, b"a"))), (b"b", None)]) },
    Case { label: "an empty excludes file setting", make: &[Make::Config("[core]\n\texcludesFile = {out}/gl\n\texcludesFile =\n"), Make::File("../gl", b"a\n")], route: Expect::Git(EXCLUDES_FILE), want: Want::Rules(&[(b"a", None)]) },
    Case { label: "an empty excludes file setting before another", make: &[Make::Config("[core]\n\texcludesFile =\n\texcludesFile = {out}/gl\n"), Make::File("../gl", b"a\n")], route: Expect::Git(EXCLUDES_FILE), want: Want::Rules(&[(b"a", Some(("{out}/gl", 1, b"a")))]) },
    Case { label: "an optional excludes file", make: &[Make::Config("[core]\n\texcludesFile = :(optional){out}/gl\n"), Make::File("../gl", b"a\n")], route: Expect::Git(EXCLUDES_FILE), want: Want::Agreed(&[b"a", b"b"]) },
    Case { label: "an optional excludes file that is not there", make: &[Make::Config("[core]\n\texcludesFile = :(optional){out}/gl\n")], route: Expect::Git(EXCLUDES_FILE), want: Want::Agreed(&[b"a"]) },
    Case { label: "an excludes file below the prefix of git", make: &[Make::Config("[core]\n\texcludesFile = %(prefix)/workspace-mgr-nothing\n")], route: Expect::Git(EXCLUDES_FILE), want: Want::Agreed(&[b"a"]) },
    Case { label: "an excludes file in the home of nobody", make: &[Make::Config("[core]\n\texcludesFile = ~workspace-mgr-nobody/gl\n")], route: Expect::Git(EXCLUDES_FILE), want: Want::Fails(&[b"a"], "failed to expand user dir") },
    Case { label: "an excludes file key without a value", make: &[Make::Config("[core]\n\texcludesFile\n")], route: Expect::Git(EXCLUDES_FILE), want: Want::Fails(&[b"a"], "core.excludesfile") },

    // `core.ignoreCase`.
    Case { label: "ignoreCase true", make: &[MIXED, Make::Config("[core]\n\tignoreCase = true\n")], route: Expect::Library, want: Want::Rules(FOLDED) },
    Case { label: "ignoreCase TRUE", make: &[MIXED, Make::Config("[core]\n\tignoreCase = TRUE\n")], route: Expect::Library, want: Want::Rules(FOLDED) },
    Case { label: "ignoreCase yes", make: &[MIXED, Make::Config("[core]\n\tignoreCase = yes\n")], route: Expect::Library, want: Want::Rules(FOLDED) },
    Case { label: "ignoreCase on", make: &[MIXED, Make::Config("[core]\n\tignoreCase = on\n")], route: Expect::Library, want: Want::Rules(FOLDED) },
    Case { label: "ignoreCase 1", make: &[MIXED, Make::Config("[core]\n\tignoreCase = 1\n")], route: Expect::Library, want: Want::Rules(FOLDED) },
    Case { label: "ignoreCase without a value", make: &[MIXED, Make::Config("[core]\n\tignoreCase\n")], route: Expect::Library, want: Want::Rules(FOLDED) },
    Case { label: "ignoreCase false", make: &[MIXED, Make::Config("[core]\n\tignoreCase = true\n\tignoreCase = false\n")], route: Expect::Library, want: Want::Rules(KEPT) },
    Case { label: "ignoreCase off", make: &[MIXED, Make::Config("[core]\n\tignoreCase = off\n")], route: Expect::Library, want: Want::Rules(KEPT) },
    Case { label: "ignoreCase 0", make: &[MIXED, Make::Config("[core]\n\tignoreCase = 0\n")], route: Expect::Library, want: Want::Rules(KEPT) },
    Case { label: "ignoreCase empty", make: &[MIXED, Make::Config("[core]\n\tignoreCase =\n")], route: Expect::Library, want: Want::Rules(KEPT) },
    Case { label: "ignoreCase 2", make: &[MIXED, Make::Config("[core]\n\tignoreCase = 2\n")], route: Expect::Git(NOT_BOOLEAN), want: Want::Rules(FOLDED) },
    Case { label: "ignoreCase -1", make: &[MIXED, Make::Config("[core]\n\tignoreCase = -1\n")], route: Expect::Git(NOT_BOOLEAN), want: Want::Rules(FOLDED) },
    Case { label: "ignoreCase maybe", make: &[MIXED, Make::Config("[core]\n\tignoreCase = maybe\n")], route: Expect::Git(UNOPENED), want: Want::Fails(&[LOWER], "bad boolean config value 'maybe' for 'core.ignorecase'") },
];

#[test]
fn every_source_is_read_or_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let ground = Ground::new(format);
        for case in CASES {
            check(&ground, case);
        }
    }
}

/// What one query of [`QUERIES`] gives.
#[derive(Clone, Copy)]
enum Reply {
    Rule(Rule<'static>),
    /// `git` fails and says this.
    Fails(&'static str),
}

const LOG: Reply = Reply::Rule(Some((".gitignore", 1, b"*.log")));
const NONE: Reply = Reply::Rule(None);
const ONLY: Reply = Reply::Rule(Some((".gitignore", 2, b"only/")));
const IGN: Reply = Reply::Rule(Some((".gitignore", 3, b"ign/")));
const IN_REAL: Reply = Reply::Rule(Some(("real/.gitignore", 1, b"in.rule")));
const BEYOND: Reply = Reply::Fails("beyond a symbolic link");
const OUTSIDE: Reply = Reply::Fails("is outside repository");
const ODD: Expect = Expect::Git(ODD_QUERY);
const LINK: Expect = Expect::Git(BEYOND_LINK);
const LIBRARY: Expect = Expect::Library;

/// The tree every query of [`QUERIES`] is asked in.
const TREE: &[Make] = &[
    Make::File(
        ".gitignore",
        b"*.log\nonly/\nign/\ntofile/\ntodir/\ndangling/\ncaf\xc3\xa9\n",
    ),
    Make::Dir("real/in"),
    Make::File("real/.gitignore", b"in.rule\n"),
    Make::Dir("ign"),
    Make::File("plain", b""),
    Make::Link("tofile", "plain"),
    Make::Link("todir", "real"),
    Make::Link("dangling", "nowhere"),
    Make::Link("named.log", "plain"),
    Make::Link("dir.log", "real"),
    Make::Link("gone.log", "nowhere"),
    Make::Link("ign/l", "../real"),
    Make::Link("real/deep", "in"),
];

/// Each path is asked alone: one doubt sends a whole call to `git`.
#[rustfmt::skip]
const QUERIES: &[(&[u8], Expect, Reply)] = &[
    // Paths `git` rewrites before it judges them.
    (b"", ODD, Reply::Fails("")),
    (b"./x.log", ODD, LOG),
    (b"./y", ODD, NONE),
    (b"a/./b.log", ODD, LOG),
    (b"a/../b.log", ODD, LOG),
    (b"ign/../y", ODD, NONE),
    (b"a//b.log", ODD, LOG),
    (b"real//in.rule", ODD, IN_REAL),
    (b"real/./in.rule", ODD, IN_REAL),
    (b"ign/../real/in.rule", ODD, IN_REAL),
    (b"real//", ODD, NONE),
    (b".", ODD, NONE),
    (b":/x.log", ODD, LOG),
    (b":colon.log", ODD, LOG),
    (b":colon", ODD, NONE),
    // Paths it refuses.
    (b"/abs.log", ODD, OUTSIDE),
    (b"../x.log", ODD, OUTSIDE),
    (b"..", ODD, OUTSIDE),
    (b"real/../../x", ODD, OUTSIDE),
    (b":(glob)x.log", ODD, Reply::Fails("pathspec magic not supported by this command")),
    (b":(literal)x.log", ODD, Reply::Fails("pathspec magic not supported by this command")),
    (b"todir/in/p.log", LINK, BEYOND),
    (b"todir/x", LINK, BEYOND),
    (b"todir/", LINK, BEYOND),
    (b"tofile/", LINK, BEYOND),
    (b"dangling/", LINK, BEYOND),
    (b"dangling/x", LINK, BEYOND),
    (b"real/deep/x", LINK, BEYOND),
    (b"ign/l/in/p", LINK, BEYOND),
    (b"ign/l/", LINK, BEYOND),
    // A link as the last name is a name like any other, and no directory.
    (b"tofile", LIBRARY, NONE),
    (b"todir", LIBRARY, NONE),
    (b"dangling", LIBRARY, NONE),
    (b"named.log", LIBRARY, LOG),
    (b"dir.log", LIBRARY, LOG),
    (b"gone.log", LIBRARY, LOG),
    (b"real/deep", LIBRARY, NONE),
    (b"ign/l", LIBRARY, IGN),
    // A leading name that is a file, or not there, is taken for a
    // directory.
    (b"plain/x.log", LIBRARY, LOG),
    (b"plain/y", LIBRARY, NONE),
    (b"plain/", LIBRARY, NONE),
    (b"plain/only", LIBRARY, NONE),
    (b"plain/only/", LIBRARY, ONLY),
    (b"missing/x.log", LIBRARY, LOG),
    (b"missing/y", LIBRARY, NONE),
    (b"missing/only", LIBRARY, NONE),
    (b"missing/only/", LIBRARY, ONLY),
    (b"missing/only/y", LIBRARY, ONLY),
    (b"real/", LIBRARY, NONE),
    (b"ign/", LIBRARY, IGN),
    (b"ign/x", LIBRARY, IGN),
    // Names that hold what a shell or a pathspec would read.
    (b"a\nb.log", LIBRARY, LOG),
    (b"a\nb", LIBRARY, NONE),
    (b"a\tb.log", LIBRARY, LOG),
    (b"*.log", LIBRARY, LOG),
    (b"a[b]?.log", LIBRARY, LOG),
    (b"q*", LIBRARY, NONE),
    (b"real/\xff\xfe.log", LIBRARY, LOG),
    (b"real/\xc3\x28", LIBRARY, NONE),
    (b" ", LIBRARY, NONE),
    (b"-v", LIBRARY, NONE),
    (b"--stdin.log", LIBRARY, LOG),
    // Neither side composes the characters of a path.
    (b"caf\xc3\xa9", LIBRARY, Reply::Rule(Some((".gitignore", 7, b"caf\xc3\xa9")))),
    (b"cafe\xcc\x81", LIBRARY, NONE),
    (b"d/cafe\xcc\x81/x", LIBRARY, NONE),
];

fn reply(repo: &GitRepo, path: &[u8], route: Expect, reply: Reply, format: &str) {
    let label = format!("{:?} ({format})", String::from_utf8_lossy(path));
    match reply {
        Reply::Rule(rule) => ask(repo, route, &[(path, rule)], &label),
        Reply::Fails(says) => fails(repo, route, &[path], says, &label),
    }
}

#[test]
fn a_path_is_judged_as_it_stands_or_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let ground = Ground::new(format);
        let (out, repo) = ground.place();
        let _locked = make(&out, &repo, TREE);
        for (path, route, wanted) in QUERIES {
            reply(&repo, path, *route, *wanted, format);
        }

        // The same file by its absolute name.
        let inside = format!("{}/real/x.log", text(&repo.root));
        reply(&repo, inside.as_bytes(), ODD, LOG, format);
        let inside = format!("{}/real/y", text(&repo.root));
        reply(&repo, inside.as_bytes(), ODD, NONE, format);

        // Longer than the library takes, and shorter than what `git`
        // itself falls over.
        let long = [[b'a'; 99].as_slice(); 12].join(&b'/');
        assert_eq!(long.len(), 1199);
        let rules = asked(&repo, ODD, &[&long]);
        assert!(rules.is_ok_and(|rules| rules == [None]), "{format}");
        let mut long = long;
        long.extend_from_slice(b"/x.log");
        let rules = asked(&repo, ODD, &[&long]).unwrap();
        let rule = rules[0].as_ref().unwrap();
        assert_eq!(
            (rule.line, rule.pattern.as_slice()),
            (1, b"*.log".as_slice())
        );

        // A name longer than a file system takes: as the last one it is
        // no directory, as a leading one it cannot be examined.
        let name = [b'n'; 300];
        let last = [b"real/", name.as_slice(), b".log"].concat();
        reply(&repo, &last, LIBRARY, LOG, format);
        let leading = [name.as_slice(), b"/x.log"].concat();
        reply(&repo, &leading, Expect::Git(UNEXAMINED), LOG, format);

        // One odd path among plain ones: the whole call is `git`'s.
        let rows: [(&[u8], Rule); 3] = [
            (b"x.log", Some((".gitignore", 1, b"*.log"))),
            (b"./x.log", Some((".gitignore", 1, b"*.log"))),
            (b"y", None),
        ];
        ask(&repo, ODD, &rows, "one odd path");
        fails(
            &repo,
            LINK,
            &[b"x.log", b"todir/x", b"y"],
            "beyond a symbolic link",
            "one link",
        );

        // Nothing to ask and a path no query can carry are answered
        // before anybody is asked.
        assert_eq!(asked(&repo, Expect::Unrouted, &[]), Ok(Vec::new()));
        let refused = asked(&repo, Expect::Unrouted, &[b"x", b"a\0b"]);
        assert_eq!(refused, Err(format!("{FAILURE}: a path holds a NUL byte")));
    }
}

/// The table has a row for each doubt a path or a source can raise.
#[test]
fn the_cases_cover_every_doubt_of_a_source_and_of_a_path() {
    let sources = CASES.iter().map(|case| case.route);
    let queries = QUERIES.iter().map(|(_, route, _)| *route);
    let routes: Vec<Expect> = sources.chain(queries).collect();
    for doubt in [
        ODD_QUERY,
        BEYOND_LINK,
        UNEXAMINED,
        LINKED_IGNORE,
        ODD_IGNORE,
        ODD_EXCLUDE,
        LARGE_IGNORE,
        UNREAD_IGNORE,
        EXCLUDES_FILE,
        NOT_BOOLEAN,
    ] {
        assert!(routes.contains(&Expect::Git(doubt)), "{doubt}");
    }
    let answered = routes.iter().filter(|route| **route == Expect::Library);
    assert!(answered.count() >= 50);
}

fn commit(repo: &GitRepo, message: &str, parents: &[&str]) -> String {
    let tree = git_fed(repo, &["mktree"], b"");
    let mut args = vec!["commit-tree", tree.as_str(), "-m", message];
    for parent in parents {
        args.extend(["-p", parent]);
    }
    git_fed(repo, &args, b"")
}

#[test]
fn the_shape_of_the_repository_decides_who_answers() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let ground = Ground::new(format);
        let object_format = format!("--object-format={format}");
        let local: (&[u8], Rule) = (b"x", Some((".gitignore", 1, b"x")));
        let none: (&[u8], Rule) = (b"y", None);
        let shared: (&[u8], Rule) = (b"inf", Some((EXCLUDE, 1, b"inf")));
        let fill = |repo: &GitRepo, common: &Path| {
            fs::write(repo.root.join(".gitignore"), "x\n").unwrap();
            fs::create_dir_all(common.join("info")).unwrap();
            fs::write(common.join("info/exclude"), "inf\n").unwrap();
        };

        // `.git` as a link to a directory.
        let (out, repo) = ground.place();
        fill(&repo, &repo.root.join(".git"));
        let kept = out.join("kept.git");
        fs::rename(repo.root.join(".git"), &kept).unwrap();
        symlink(&kept, repo.root.join(".git")).unwrap();
        ask(&repo, LIBRARY, &[local, none, shared], "a linked .git");

        // A linked work tree: the file of the main repository under its
        // absolute name, and none of the work tree's own.
        let (out, main) = ground.place();
        fill(&main, &main.root.join(".git"));
        let first = commit(&main, "first", &[]);
        git(&main, ["update-ref", "refs/heads/main", &first]);
        let linked = out.join("linked");
        git(
            &main,
            ["worktree", "add", "-q", "--detach", text(&linked), "main"],
        );
        let linked = GitRepo::at(linked);
        fill(&linked, &main.root.join(".git/worktrees/linked"));
        fs::write(
            main.root.join(".git/worktrees/linked/info/exclude"),
            "own\n",
        )
        .unwrap();
        let own: (&[u8], Rule) = (b"own", None);
        ask(&linked, LIBRARY, &[local, none, own], "a linked work tree");
        let source = format!("{}/.git/info/exclude", text(&main.root));
        let named: (&[u8], Rule) = (b"inf", Some((&source, 1, b"inf")));
        let by_git = Expect::Git(EXCLUDE_NAME);
        ask(&linked, by_git, &[local, named, none], "a linked work tree");
        ask(
            &linked,
            by_git,
            &[(b"d/inf", named.1)],
            "a linked work tree",
        );
        ask(
            &main,
            LIBRARY,
            &[local, none, shared, own],
            "its main work tree",
        );

        // A directory elsewhere, named by a `.git` file.
        let apart = GitRepo::at(out.join("apart"));
        fs::create_dir(&apart.root).unwrap();
        let store = out.join("apart.git");
        let create = ["init", "-q", "-b", "main", &object_format];
        with_ref_files(
            &apart,
            &[&create[..], &["--separate-git-dir", text(&store)]].concat(),
        );
        settle(&apart);
        git(&apart, ["config", "core.ignoreCase", "false"]);
        fill(&apart, &store);
        ask(&apart, LIBRARY, &[local, none], "a separate directory");
        let source = format!("{}/info/exclude", text(&store));
        let named: (&[u8], Rule) = (b"inf", Some((&source, 1, b"inf")));
        ask(
            &apart,
            by_git,
            &[local, named, none],
            "a separate directory",
        );

        // A `.git` directory that names another common directory, which
        // `git` itself writes only for a linked work tree, and a link to
        // such a directory.
        let (out, main) = ground.place();
        fill(&main, &main.root.join(".git"));
        let other = GitRepo::at(out.join("other"));
        let own = other.root.join(".git");
        fs::create_dir_all(own.join("objects")).unwrap();
        fs::create_dir(own.join("refs")).unwrap();
        fs::write(own.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let name = text(main.root.file_name().unwrap().as_ref()).to_owned();
        fs::write(own.join("commondir"), format!("../../{name}/.git\n")).unwrap();
        fs::write(other.root.join(".gitignore"), "x\n").unwrap();
        let through = GitRepo::at(out.join("through"));
        fs::create_dir(&through.root).unwrap();
        symlink(&own, through.root.join(".git")).unwrap();
        fs::write(through.root.join(".gitignore"), "x\n").unwrap();
        let source = format!("{}/.git/info/exclude", text(&main.root));
        let named: (&[u8], Rule) = (b"inf", Some((&source, 1, b"inf")));
        for (repo, label) in [
            (&other, "a common directory elsewhere"),
            (&through, "a link to a directory with a common directory"),
        ] {
            ask(repo, LIBRARY, &[local, none], label);
            ask(repo, by_git, &[local, named, none], label);
            ask(repo, by_git, &[(b"d/inf", named.1)], label);
        }
        ask(
            &main,
            LIBRARY,
            &[local, none, shared],
            "its common directory",
        );

        // No work tree at all.
        let bare = GitRepo::at(out.join("bare.git"));
        fs::create_dir(&bare.root).unwrap();
        with_ref_files(&bare, &[&create[..], &["--bare"]].concat());
        let no_entry = Expect::Git(NO_ENTRY);
        fails(
            &bare,
            no_entry,
            &[b"x"],
            "must be run in a work tree",
            "bare",
        );

        // A directory of the work tree as the root.
        let (_, around) = ground.place();
        fill(&around, &around.root.join(".git"));
        let below = GitRepo::at(around.root.join("sub"));
        fs::create_dir(&below.root).unwrap();
        fs::write(below.root.join(".gitignore"), "z\n").unwrap();
        let rows: [(&[u8], Rule); 4] = [
            (b"x", Some((".gitignore", 1, b"x"))),
            (b"z", Some(("sub/.gitignore", 1, b"z"))),
            (b"inf", Some((EXCLUDE, 1, b"inf"))),
            none,
        ];
        ask(&below, no_entry, &rows, "a subdirectory");

        // `core.worktree` that names the root keeps the names; any other
        // work tree is `git`'s.
        for value in ["{root}", "..", "../"] {
            let (_, repo) = ground.place();
            fill(&repo, &repo.root.join(".git"));
            let value = value.replace("{root}", text(&repo.root));
            git(&repo, ["config", "core.worktree", &value]);
            ask(&repo, LIBRARY, &[local, none, shared], "core.worktree");
        }
        let elsewhere = Expect::Git(NOT_THE_ROOT);
        for value in ["{out}/elsewhere", "../sub"] {
            let (out, repo) = ground.place();
            fill(&repo, &repo.root.join(".git"));
            fs::create_dir(out.join("elsewhere")).unwrap();
            fs::create_dir(repo.root.join("sub")).unwrap();
            fs::write(repo.root.join("sub/.gitignore"), "z\n").unwrap();
            git(
                &repo,
                [
                    "config",
                    "core.worktree",
                    &value.replace("{out}", text(&out)),
                ],
            );
            let source = format!("{}/.git/info/exclude", text(&repo.root));
            let below: Rule = (value == "../sub").then_some((".gitignore", 1, b"z"));
            let rows: [(&[u8], Rule); 4] = [
                (b"x", None),
                (b"inf", Some((&source, 1, b"inf"))),
                (b"z", below),
                none,
            ];
            ask(&repo, elsewhere, &rows, value);
        }
        let (_, repo) = ground.place();
        append(&repo, "[core]\n\tbare = true\n");
        fails(
            &repo,
            elsewhere,
            &[b"x"],
            "must be run in a work tree",
            "core.bare",
        );
        git(&repo, ["config", "core.worktree", ".."]);
        let says = "unable to set up work tree using invalid config";
        fails(
            &repo,
            elsewhere,
            &[b"x"],
            says,
            "core.bare and core.worktree",
        );

        // The root under another name, and a repository inside.
        let (out, repo) = ground.place();
        fill(&repo, &repo.root.join(".git"));
        let nested = init(&repo.root.join("nested"), format);
        fs::write(nested.root.join(".gitignore"), "n\n").unwrap();
        let inner: (&[u8], Rule) = (b"nested/n", Some(("nested/.gitignore", 1, b"n")));
        let outer: (&[u8], Rule) = (b"nested/x", Some((".gitignore", 1, b"x")));
        let rows = [
            local,
            none,
            shared,
            inner,
            outer,
            (b"nested/.git/x", outer.1),
        ];
        ask(&repo, LIBRARY, &rows, "a repository inside");
        symlink(&repo.root, out.join("alias")).unwrap();
        ask(
            &GitRepo::at(out.join("alias")),
            LIBRARY,
            &rows,
            "a root that is a link",
        );

        // Replace refs: no object is read, and the query is `git`'s all
        // the same.
        let (_, replaced) = ground.place();
        fill(&replaced, &replaced.root.join(".git"));
        let first = commit(&replaced, "first", &[]);
        let second = commit(&replaced, "second", &[&first]);
        git(&replaced, ["replace", &second, &first]);
        let by_git = Expect::Git(REPLACE_REFS);
        ask(&replaced, by_git, &[local, none, shared], "replace refs");
    }
}

/// On a file system that folds case, `git` names the file of a directory
/// as the query spells the directory.
#[test]
fn the_file_of_a_directory_is_named_as_the_query_spells_it() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let ground = Ground::new(format);
        for fold in ["false", "true"] {
            let (_, repo) = ground.place();
            append(&repo, &format!("[core]\n\tignoreCase = {fold}\n"));
            fs::create_dir(repo.root.join("Sub")).unwrap();
            fs::write(repo.root.join("Sub/.gitignore"), "x\n").unwrap();
            let folds = repo.root.join("SUB/.gitignore").exists();
            let upper: Rule = folds.then_some(("SUB/.gitignore", 1, b"x"));
            let rows: [(&[u8], Rule); 4] = [
                (b"Sub/x", Some(("Sub/.gitignore", 1, b"x"))),
                (b"SUB/x", upper),
                (b"SUB/d/x", upper),
                (b"sub/y", None),
            ];
            ask(&repo, LIBRARY, &rows, &format!("fold {fold}, {format}"));
        }
    }
}

/// The files and repositories the cases of the environment read, below
/// the directory of a stage: built where no variable is set.
pub(super) fn furnish(lab: &Lab, base: &Path) {
    let at = |name: &str| text(&base.join("ignored").join(name)).to_owned();
    let write = |name: &str, content: &str| {
        let path = base.join("ignored").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    };
    write("home/gl", "tild\n");
    write("home/.config/git/ignore", "xdgrule\n");
    write("xdg/git/ignore", "xdgrule\n");
    fs::create_dir_all(base.join("ignored/odd/git/ignore")).unwrap();
    symlink("home", base.join("ignored/link")).unwrap();
    let excludes = format!("[core]\n\texcludesFile = {}\n", at("home/gl"));
    write("global.config", &excludes);
    write("more.config", &excludes);
    let configured = format!("{excludes}\tignoreCase = true\n");
    write("configured/.gitconfig", &configured);
    let including = format!("[include]\n\tpath = {}\n", at("more.config"));
    write("including/.gitconfig", &including);

    let tilde = "[core]\n\tignoreCase = false\n\texcludesFile = ~/gl\n";
    let plain = "[core]\n\tignoreCase = false\n";
    for (name, settings) in [
        ("ignored-tilde", Some(tilde)),
        ("ignored-plain", Some(plain)),
        ("ignored-unset", None),
    ] {
        let repo = lab.copy(name);
        fs::write(repo.root.join(".gitignore"), "local\n").unwrap();
        fs::create_dir_all(repo.root.join(".git/info")).unwrap();
        fs::write(repo.root.join(".git/info/exclude"), "inf\n").unwrap();
        match settings {
            Some(settings) => append(&repo, settings),
            // What `git init` wrote for the file system is taken out, so
            // that the file of the user decides.
            None => {
                let config = repo.root.join(".git/config");
                let kept: String = fs::read_to_string(&config)
                    .unwrap()
                    .lines()
                    .filter(|line| !line.to_ascii_lowercase().contains("ignorecase"))
                    .map(|line| format!("{line}\n"))
                    .collect();
                fs::write(config, kept).unwrap();
            }
        }
    }

    // Below the roots, for a home that starts with `./`.
    for name in [
        "xdg/git/ignore",
        "h/.config/git/ignore",
        ".config/git/ignore",
    ] {
        write(&format!("../ignored-plain/{name}"), "xdgrule\n");
    }
    write("../ignored-tilde/h/gl", "tild\n");
}

#[test]
fn the_home_and_the_variables_are_read_as_git_reads_them() {
    if !alone!() {
        return;
    }
    let name = "the_home_and_the_variables_are_read_as_git_reads_them";
    let cases: [(&str, Variables); 35] = [
        // `core.excludesFile = ~/gl`.
        ("tilde", |stage| vec![("HOME", stage.path("ignored/home"))]),
        ("tilde-slash", |stage| {
            vec![("HOME", stage.path("ignored/home") + "/")]
        }),
        ("tilde-relative", |_| {
            vec![("HOME", "../ignored/home".to_owned())]
        }),
        ("tilde-link", |stage| {
            vec![("HOME", stage.path("ignored/link"))]
        }),
        ("tilde-dot", |_| vec![("HOME", "./h".to_owned())]),
        ("tilde-unset", |_| vec![("HOME", UNSET.to_owned())]),
        ("tilde-empty", |_| vec![("HOME", String::new())]),
        // No `core.excludesFile`.
        ("xdg", |stage| {
            vec![("XDG_CONFIG_HOME", stage.path("ignored/xdg"))]
        }),
        ("xdg-slash", |stage| {
            vec![("XDG_CONFIG_HOME", stage.path("ignored/xdg") + "/")]
        }),
        ("xdg-relative", |_| {
            vec![("XDG_CONFIG_HOME", "../ignored/xdg".to_owned())]
        }),
        ("xdg-dot", |_| vec![("XDG_CONFIG_HOME", "./xdg".to_owned())]),
        ("xdg-dot-slashes", |_| {
            vec![("XDG_CONFIG_HOME", ".//xdg".to_owned())]
        }),
        ("xdg-dot-twice", |_| {
            vec![("XDG_CONFIG_HOME", "././xdg".to_owned())]
        }),
        ("xdg-dot-inside", |_| {
            vec![("XDG_CONFIG_HOME", "xdg/./".to_owned())]
        }),
        ("xdg-empty", |stage| {
            vec![
                ("XDG_CONFIG_HOME", String::new()),
                ("HOME", stage.path("ignored/home")),
            ]
        }),
        ("xdg-alone", |stage| {
            vec![
                ("XDG_CONFIG_HOME", stage.path("ignored/xdg")),
                ("HOME", UNSET.to_owned()),
            ]
        }),
        ("home", |stage| {
            vec![
                ("XDG_CONFIG_HOME", UNSET.to_owned()),
                ("HOME", stage.path("ignored/home")),
            ]
        }),
        ("home-slash", |stage| {
            vec![
                ("XDG_CONFIG_HOME", UNSET.to_owned()),
                ("HOME", stage.path("ignored/home") + "/"),
            ]
        }),
        ("home-dot", |_| {
            vec![
                ("XDG_CONFIG_HOME", UNSET.to_owned()),
                ("HOME", "./h".to_owned()),
            ]
        }),
        ("home-point", |_| {
            vec![
                ("XDG_CONFIG_HOME", UNSET.to_owned()),
                ("HOME", ".".to_owned()),
            ]
        }),
        ("home-point-slash", |_| {
            vec![
                ("XDG_CONFIG_HOME", UNSET.to_owned()),
                ("HOME", "./".to_owned()),
            ]
        }),
        ("xdg-missing", |stage| {
            vec![
                ("XDG_CONFIG_HOME", stage.path("ignored/nowhere")),
                ("HOME", stage.path("ignored/home")),
            ]
        }),
        ("xdg-directory", |stage| {
            vec![("XDG_CONFIG_HOME", stage.path("ignored/odd"))]
        }),
        ("home-empty", |_| {
            vec![
                ("XDG_CONFIG_HOME", UNSET.to_owned()),
                ("HOME", String::new()),
            ]
        }),
        ("neither", |_| {
            vec![
                ("XDG_CONFIG_HOME", UNSET.to_owned()),
                ("HOME", UNSET.to_owned()),
            ]
        }),
        // The file of the user.
        ("configured", |stage| {
            vec![("HOME", stage.path("ignored/configured"))]
        }),
        ("including", |stage| {
            vec![("HOME", stage.path("ignored/including"))]
        }),
        // Variables of `git`.
        ("git-dir", |stage| {
            vec![("GIT_DIR", stage.path("ignored-plain/.git"))]
        }),
        ("work-tree", |stage| {
            vec![("GIT_WORK_TREE", stage.path("ignored-plain"))]
        }),
        ("index-file", |stage| {
            vec![("GIT_INDEX_FILE", stage.path("damaged-index"))]
        }),
        ("config-count", |stage| {
            vec![
                ("GIT_CONFIG_COUNT", "1".to_owned()),
                ("GIT_CONFIG_KEY_0", "core.excludesFile".to_owned()),
                ("GIT_CONFIG_VALUE_0", stage.path("ignored/home/gl")),
            ]
        }),
        ("config-global", |stage| {
            vec![("GIT_CONFIG_GLOBAL", stage.path("ignored/global.config"))]
        }),
        ("literal-pathspecs", |_| {
            vec![("GIT_LITERAL_PATHSPECS", "1".to_owned())]
        }),
        ("glob-pathspecs", |_| {
            vec![("GIT_GLOB_PATHSPECS", "1".to_owned())]
        }),
        ("icase-pathspecs", |_| {
            vec![("GIT_ICASE_PATHSPECS", "1".to_owned())]
        }),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    let at = |name: &str| stage.path(&format!("ignored/{name}"));
    let environment = Expect::Git(ENVIRONMENT);
    // The repository, who answers, the file that holds `tild` and the
    // one that holds `xdgrule`.
    let (repo, route, tilde, xdg): (&str, Expect, Option<String>, Option<String>) = match case
        .as_str()
    {
        "tilde" => ("tilde", LIBRARY, Some(at("home/gl")), None),
        "tilde-slash" => ("tilde", LIBRARY, Some(at("home//gl")), None),
        "tilde-relative" => ("tilde", LIBRARY, Some("../ignored/home/gl".into()), None),
        "tilde-link" => ("tilde", LIBRARY, Some(at("link/gl")), None),
        "tilde-unset" => {
            let repo = stage.repo("ignored-tilde");
            let route = Expect::Git(EXCLUDES_FILE);
            fails(&repo, route, &[b"tild"], "failed to expand user dir", &case);
            return;
        }
        "xdg-directory" => {
            let repo = stage.repo("ignored-plain");
            let says = format!("cannot use {} as an exclude file", at("odd/git/ignore"));
            fails(&repo, Expect::Git(ODD_EXCLUDE), &[b"tild"], &says, &case);
            return;
        }
        // `git` then reads `/.config/git/ignore`, which this test
        // cannot write: the pattern no such file would hold is not
        // asked for.
        "home-empty" => {
            let repo = stage.repo("ignored-plain");
            let rows: [(&[u8], Rule); 2] = [
                (b"local", Some((".gitignore", 1, b"local"))),
                (b"none", None),
            ];
            ask(&repo, Expect::Git(EMPTY_HOME), &rows, &case);
            return;
        }
        "tilde-empty" => ("tilde", Expect::Git(EXCLUDES_FILE), None, None),
        "xdg" | "xdg-alone" => ("plain", LIBRARY, None, Some(at("xdg/git/ignore"))),
        "xdg-slash" => ("plain", LIBRARY, None, Some(at("xdg//git/ignore"))),
        "xdg-relative" => {
            let source = "../ignored/xdg/git/ignore".to_owned();
            ("plain", LIBRARY, None, Some(source))
        }
        // `git` drops one leading `./` with the slashes after it
        // from the default it builds, and nothing from `~/`.
        "tilde-dot" => ("tilde", LIBRARY, Some("./h/gl".into()), None),
        "xdg-dot" | "xdg-dot-slashes" => ("plain", LIBRARY, None, Some("xdg/git/ignore".into())),
        "xdg-dot-twice" => ("plain", LIBRARY, None, Some("./xdg/git/ignore".into())),
        "xdg-dot-inside" => ("plain", LIBRARY, None, Some("xdg/.//git/ignore".into())),
        "home-dot" => {
            let source = "h/.config/git/ignore".to_owned();
            ("plain", LIBRARY, None, Some(source))
        }
        "home-point" | "home-point-slash" => {
            let source = ".config/git/ignore".to_owned();
            ("plain", LIBRARY, None, Some(source))
        }
        "xdg-empty" | "home" => {
            let source = at("home/.config/git/ignore");
            ("plain", LIBRARY, None, Some(source))
        }
        "home-slash" => {
            let source = at("home//.config/git/ignore");
            ("plain", LIBRARY, None, Some(source))
        }
        "neither" | "xdg-missing" => ("plain", LIBRARY, None, None),
        "configured" => ("unset", LIBRARY, Some(at("home/gl")), None),
        "including" => ("unset", Expect::Git(INCLUDES), Some(at("home/gl")), None),
        "config-count" | "config-global" => ("plain", environment, Some(at("home/gl")), None),
        _ => ("plain", environment, None, None),
    };
    let repo = stage.repo(&format!("ignored-{repo}"));
    let tilde: Rule = tilde
        .as_deref()
        .map(|source| (source, 1, b"tild".as_slice()));
    let xdg: Rule = xdg
        .as_deref()
        .map(|source| (source, 1, b"xdgrule".as_slice()));
    let exclude = stage.path("ignored-plain/.git/info/exclude");
    let exclude = match case.as_str() {
        "git-dir" => exclude.as_str(),
        _ => EXCLUDE,
    };
    let rows: [(&[u8], Rule); 5] = [
        (b"tild", tilde),
        (b"xdgrule", xdg),
        (b"local", Some((".gitignore", 1, b"local"))),
        (b"d/inf", Some((exclude, 1, b"inf"))),
        (b"none", None),
    ];
    ask(&repo, route, &rows, &case);
    if case == "configured" {
        let folded: [(&[u8], Rule); 2] = [
            (b"TILD", tilde),
            (b"Local", Some((".gitignore", 1, b"local"))),
        ];
        ask(&repo, route, &folded, &case);
    }
}

/// A home that is no text cannot be joined to a name as text.
#[test]
fn a_home_that_is_not_text_is_left_to_git() {
    use std::os::unix::ffi::OsStringExt;
    const ODD_HOME: &str = "WORKSPACE_MGR_TEST_ODD_HOME";
    if !alone!() {
        return;
    }
    let Some(case) = std::env::var_os(ODD_HOME) else {
        let odd = std::ffi::OsString::from_vec(b"/nowhere/\xff".to_vec());
        let (_, module) = module_path!().split_once("::").unwrap();
        let test = format!("{module}::a_home_that_is_not_text_is_left_to_git");
        for variable in ["XDG_CONFIG_HOME", "HOME"] {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", &test, "--nocapture", "--include-ignored"]);
            command.env_remove("XDG_CONFIG_HOME");
            command.env(variable, &odd).env(ODD_HOME, variable);
            let output = command.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{variable}\n{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    };
    assert!(std::env::var(&case).is_err());
    for format in FORMATS {
        let ground = Ground::new(format);
        let (out, repo) = ground.place();
        fs::write(repo.root.join(".gitignore"), "x\n").unwrap();
        let rows: [(&[u8], Rule); 2] = [(b"x", Some((".gitignore", 1, b"x"))), (b"y", None)];
        ask(&repo, Expect::Git(HOME_NOT_TEXT), &rows, "no excludes file");
        // With a file of its own the repository does not ask for the home.
        fs::write(out.join("gl"), "y\n").unwrap();
        let global = text(&out.join("gl")).to_owned();
        git(&repo, ["config", "core.excludesFile", &global]);
        let rows: [(&[u8], Rule); 2] = [rows[0], (b"y", Some((&global, 1, b"y")))];
        ask(&repo, LIBRARY, &rows, "an excludes file");
        git(&repo, ["config", "core.excludesFile", "~/gl"]);
        if case == "HOME" {
            let rows = [rows[0], (b"y", None)];
            ask(
                &repo,
                Expect::Git(EXCLUDES_FILE),
                &rows,
                "a file in the home",
            );
        }
    }
}
