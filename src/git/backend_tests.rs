//! The in-process queries against `git`: a query is run by the program,
//! which never runs `git` for it, and by the [`oracle`], which runs the
//! `git` commands that define the answer; the two have to give the same
//! result. Where the program has an answer of its own, or refuses a setup
//! it does not support, the test says so.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::fs;
use std::path::{Path, PathBuf};

use super::library::UNSUPPORTED;
use super::tests::{TEST_HOME, UNSET, rerun_apart_marked, rerun_apart_with, untraced};
use super::{ConfigForm, GitRepo};
use crate::error::Result;
pub(crate) use oracle::{Oracle, Queries};

mod adds;
mod ancestry;
#[cfg(unix)]
mod attributes_generated;
mod checkouts;
mod commits;
mod diffs;
mod environment;
mod facts;
mod filters_generated;
mod generated;
mod histories;
#[cfg(unix)]
mod ignore_sources;
mod ignores;
#[cfg(unix)]
mod ignores_generated;
mod index_writes;
mod indexes;
mod listings;
mod logs;
mod objects;
mod objects_written;
mod oracle;
mod paths;
mod ranges;
mod ref_contention;
mod ref_listing;
mod ref_updates;
mod refs;
mod sizes;
mod status_generated;
mod trees;
mod unsupported;
mod urls;
mod walks_generated;
mod worktrees;
mod written;

pub(super) const FORMATS: [&str; 2] = ["sha1", "sha256"];

/// Runs the test it is called in once more in a process of its own, which
/// inherits no `GIT_` variable and no configuration of a user; true in
/// that process, where the test then runs its body. Run where it was
/// started, a test would depend on a variable that `git bisect run` or a
/// hook sets, and on the settings of whoever runs it.
pub(crate) fn alone_at(here: &str, environment: &[(&str, &str)]) -> bool {
    let (module, name) = here
        .strip_suffix("::here")
        .and_then(|test| test.rsplit_once("::"))
        .unwrap();
    rerun_apart_with(module, name, &[environment])
}

/// [`alone_at`] for the test it stands in: with nothing more, or with the
/// variables given.
macro_rules! alone {
    () => {{
        fn here() {}
        $crate::git::backend_tests::alone_at(std::any::type_name_of_val(&here), &[])
    }};
    ($environment:expr) => {{
        fn here() {}
        $crate::git::backend_tests::alone_at(std::any::type_name_of_val(&here), $environment)
    }};
}
pub(super) use alone;

/// What the answer of the program has to be, next to the one of `git`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Expect {
    /// The same: both answer alike, or both refuse.
    Same,
    /// The program refuses a setup it does not support, whatever `git`
    /// does there.
    Unsupported,
    /// The program refuses the query, whatever `git` does.
    Refused,
    /// The program has an answer of its own, which the test states; `git`
    /// is not asked.
    Own,
}

/// Runs `query` in the program and, where the two have to agree, with
/// `git`; gives the result of the program with an error as its text. The
/// texts of two errors are not compared.
pub(super) fn agree<T: PartialEq + Debug>(
    repo: &GitRepo,
    expect: Expect,
    query: impl Fn(&dyn Queries) -> Result<T>,
) -> std::result::Result<T, String> {
    let text = |result: Result<T>| result.map_err(|error| untraced(&error.to_string()));
    let at = repo.root.display();
    let found = text(query(repo));
    match expect {
        Expect::Own => {}
        Expect::Refused => assert!(found.is_err(), "at {at}: {found:?}"),
        Expect::Unsupported => {
            let refusal = found.as_ref().err().map(String::as_str).unwrap_or_default();
            assert!(refusal.contains(UNSUPPORTED), "at {at}: {found:?}");
        }
        Expect::Same => {
            let git = text(query(&Oracle(repo)));
            match (&found, &git) {
                (Err(_), Err(_)) => {}
                _ => assert_eq!(found, git, "the program and git disagree at {at}"),
            }
        }
    }
    found
}

/// Whether the `git` of this machine is of the version given or a later
/// one, for what a test knows only of some versions. What the program and
/// `git` have to agree on does not depend on it.
pub(super) fn git_at_least(major: u32, minor: u32) -> bool {
    static VERSION: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
    let version = VERSION.get_or_init(|| {
        let output = std::process::Command::new("git")
            .arg("--version")
            .output()
            .unwrap();
        let printed = String::from_utf8(output.stdout).unwrap();
        parsed_version(&printed).unwrap_or_else(|| panic!("{printed:?}"))
    });
    *version >= (major, minor)
}

fn parsed_version(printed: &str) -> Option<(u32, u32)> {
    let mut numbers = printed
        .strip_prefix("git version ")?
        .split(['.', ' ', '\n']);
    let major = numbers.next()?.parse().ok()?;
    Some((major, numbers.next()?.parse().ok()?))
}

#[test]
fn the_version_of_git_is_read() {
    assert_eq!(
        parsed_version("git version 2.54.0 (Apple Git-157)\n"),
        Some((2, 54))
    );
    assert_eq!(parsed_version("git version 2.39.5\n"), Some((2, 39)));
    assert_eq!(parsed_version("git version 2.46.0.rc1\n"), Some((2, 46)));
    assert_eq!(parsed_version("git version 3.0\n"), Some((3, 0)));
    assert_eq!(parsed_version("something else"), None);
    assert!(git_at_least(2, 36) && !git_at_least(99, 0));
}

fn git<const N: usize>(repo: &GitRepo, args: [&str; N]) -> String {
    repo.run(args).unwrap().stdout.trim().to_owned()
}

fn git_fed(repo: &GitRepo, args: &[&str], input: &[u8]) -> String {
    let output = repo.run_bytes(args, Some(input)).unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Runs `args` asking for refs kept as files, which only Git 2.45 and later
/// has an option for; before, files were the only format.
fn with_ref_files(repo: &GitRepo, args: &[&str]) {
    let chosen = repo
        .run_unchecked(args.iter().copied().chain(["--ref-format=files"]))
        .unwrap();
    if !chosen.success() {
        repo.run(args).unwrap();
    }
}

/// The settings the fixtures rely on, so that the configuration of whoever
/// runs the tests decides nothing. Objects and refs stay as the test wrote
/// them: nothing is packed behind its back.
fn settle(repo: &GitRepo) {
    for (key, value) in [
        ("user.name", "Lab"),
        ("user.email", "lab@example.invalid"),
        ("commit.gpgsign", "false"),
        ("tag.gpgsign", "false"),
        ("tag.forcesignannotated", "false"),
        ("gc.auto", "0"),
        ("maintenance.auto", "false"),
    ] {
        git(repo, ["config", key, value]);
    }
}

fn init(root: &Path, format: &str) -> GitRepo {
    fs::create_dir_all(root).unwrap();
    let repo = GitRepo::at(root);
    let object_format = format!("--object-format={format}");
    with_ref_files(&repo, &["init", "-q", "-b", "main", &object_format]);
    settle(&repo);
    repo
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn raw_id(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
        .collect()
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// One repository in one object format, and the same content in every shape
/// a checkout can have. Its work tree stays empty: the names in its trees
/// include some that a file system refuses.
pub(super) struct Lab {
    directory: tempfile::TempDir,
    pub(super) format: &'static str,
    /// Loose objects and loose refs.
    pub(super) repo: GitRepo,
    ids: BTreeMap<&'static str, String>,
}

pub(super) struct Shape {
    pub(super) name: &'static str,
    pub(super) repo: GitRepo,
    pub(super) expect: Expect,
    /// For a query that reads objects as stored.
    pub(super) unreplaced: Expect,
}

impl Lab {
    pub(super) fn new(format: &'static str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let repo = init(&directory.path().join("loose"), format);
        let blob = |content: &[u8]| {
            git_fed(
                &repo,
                &["hash-object", "-w", "--no-filters", "--stdin"],
                content,
            )
        };
        let commit = |tree: &str, message: &str, parents: &[&str]| {
            let mut args = vec!["commit-tree", tree, "-m", message];
            for parent in parents {
                args.extend(["-p", parent]);
            }
            git_fed(&repo, &args, b"")
        };
        let stage = |entries: &[(&str, &str, &[u8])]| {
            let mut input = Vec::new();
            for (mode, id, path) in entries {
                input.extend_from_slice(format!("{mode} {id} 0\t").as_bytes());
                input.extend_from_slice(path);
                input.push(0);
            }
            git_fed(&repo, &["update-index", "-z", "--index-info"], &input);
            git(&repo, ["write-tree"])
        };

        let empty_tree = git_fed(&repo, &["mktree"], b"");
        let unrelated = commit(&empty_tree, "unrelated", &[]);
        let file = blob(b"content\n");
        let other = blob(b"\x00binary\xff\n");
        let target = blob(b"top.txt");
        let first_tree = stage(&[
            ("100644", &file, b"top.txt"),
            ("100644", &other, b"d/file.txt"),
        ]);
        let second_tree = stage(&[
            ("100644", &file, b"d/nested/deep/leaf.txt"),
            ("100644", &file, b"d-"),
            ("100644", &file, b"d.txt"),
            ("100644", &file, b"d0"),
            ("100755", &other, b"bin/run.sh"),
            ("120000", &target, b"link"),
            ("160000", &unrelated, b"module"),
            ("100644", &file, b"d/with space.txt"),
            ("100644", &file, b"d/star*.txt"),
            ("100644", &file, b"d/tab\there.txt"),
            ("100644", &file, b"d/quote\".txt"),
            ("100644", &file, "d/\u{fc}n\u{ef}.txt".as_bytes()),
            ("100644", &file, b"d/bad-\xff-name"),
        ]);
        // The index holds canonical modes only, so the tree with a
        // group-writable file is written as an object.
        let mut legacy = b"100664 legacy.txt\0".to_vec();
        legacy.extend(raw_id(&file));
        let literal = ["hash-object", "-t", "tree", "-w", "--stdin", "--literally"];
        let legacy_tree = match repo.run_bytes(literal, Some(&legacy)) {
            Ok(output) => String::from_utf8(output.stdout).unwrap().trim().to_owned(),
            Err(_) => git_fed(&repo, &literal[..5], &legacy),
        };
        let mut listing = repo
            .run_bytes(["ls-tree", "-z", &second_tree], None)
            .unwrap()
            .stdout;
        listing.extend_from_slice(format!("040000 tree {legacy_tree}\tlegacy\0").as_bytes());
        let third_tree = git_fed(&repo, &["mktree", "-z"], &listing);

        let first = commit(&first_tree, "first", &[]);
        let second = commit(&second_tree, "second", &[&first]);
        let third = commit(&third_tree, "third", &[&second]);
        let side = commit(&second_tree, "side", &[&first]);
        let merge = commit(&third_tree, "merge", &[&third, &side]);
        for (name, id) in [("main", &merge), ("side", &side), ("unrelated", &unrelated)] {
            git(&repo, ["update-ref", &format!("refs/heads/{name}"), id]);
        }
        for (name, object) in [
            ("v1", first.as_str()),
            ("v2", "refs/tags/v1"),
            ("tree-tag", third_tree.as_str()),
            ("blob-tag", file.as_str()),
        ] {
            git(&repo, ["tag", "-a", "--no-sign", "-m", name, name, object]);
        }
        git(&repo, ["symbolic-ref", "refs/heads/sym", "refs/heads/main"]);
        git(&repo, ["symbolic-ref", "refs/heads/sym2", "refs/heads/sym"]);

        let tag = |name: &str| git(&repo, ["rev-parse", &format!("refs/tags/{name}")]);
        let ids = BTreeMap::from([
            ("v1", tag("v1")),
            ("v2", tag("v2")),
            ("tree-tag", tag("tree-tag")),
            ("blob-tag", tag("blob-tag")),
            ("first", first),
            ("second", second),
            ("third", third),
            ("side", side),
            ("merge", merge),
            ("unrelated", unrelated),
            ("tree", third_tree),
            ("legacy-tree", legacy_tree),
            ("empty-tree", empty_tree),
            ("blob", file),
            ("binary-blob", other),
            ("link-blob", target),
        ]);
        Self {
            directory,
            format,
            repo,
            ids,
        }
    }

    /// The id of a named object: the commits `first`, `second`, `third`,
    /// `side`, `merge` (the tip of `main`) and `unrelated`, the tag objects
    /// `v1`, `v2` (a tag of `v1`), `tree-tag` and `blob-tag`, the trees
    /// `tree`, `legacy-tree` and `empty-tree`, and the blobs.
    pub(super) fn id(&self, name: &str) -> &str {
        &self.ids[name]
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    /// A copy of the loose repository that a test may change or damage.
    pub(super) fn copy(&self, name: &str) -> GitRepo {
        self.copy_of(&self.repo, name)
    }

    fn copy_of(&self, repo: &GitRepo, name: &str) -> GitRepo {
        let root = self.path(name);
        assert!(!root.exists(), "{name} is taken");
        copy_tree(&repo.root, &root);
        GitRepo::at(root)
    }

    /// The same content in each shape of repository the program supports.
    pub(super) fn shapes(&self) -> Vec<Shape> {
        let mut shapes = Vec::new();
        let mut shape = |name: &'static str, repo: GitRepo| {
            shapes.push(Shape {
                name,
                repo,
                expect: Expect::Same,
                unreplaced: Expect::Same,
            });
        };

        shape("loose", self.repo.clone());

        let packed = self.copy("packed");
        git(&packed, ["gc", "-q", "--prune=now"]);
        git(&packed, ["pack-refs", "--all"]);
        let over = self.copy_of(&packed, "loose-over-packed");
        shape("packed", packed);
        git(&over, ["update-ref", "refs/heads/side", self.id("third")]);
        git(&over, ["update-ref", "refs/heads/fresh", self.id("second")]);
        shape("loose-over-packed", over);

        let main = self.copy("linked-main");
        let linked = self.path("linked");
        let add = ["worktree", "add", "-q", "--no-checkout", "--detach"];
        main.run(add.into_iter().chain([text(&linked), "main"]))
            .unwrap();
        let linked = GitRepo::at(linked);
        shape("linked", linked);

        let separate = self.copy("separate-git-dir");
        let moved = self.path("separate.git");
        fs::rename(separate.root.join(".git"), &moved).unwrap();
        let pointer = format!("gitdir: {}\n", text(&moved));
        fs::write(separate.root.join(".git"), pointer).unwrap();
        shape("separate-git-dir", separate);

        let borrower = self.copy("alternates");
        let lender = self.path("alternates.objects");
        let objects = borrower.root.join(".git/objects");
        fs::rename(&objects, &lender).unwrap();
        fs::create_dir_all(objects.join("info")).unwrap();
        let alternates = format!("{}\n", text(&lender));
        fs::write(objects.join("info/alternates"), alternates).unwrap();
        shape("alternates", borrower);

        let parent = GitRepo::at(self.directory.path());
        let shallow = self.path("shallow");
        let source = format!("file://{}", text(&self.repo.root));
        let allow = ["-c", "protocol.file.allow=always"];
        let clone = ["clone", "-q", "--no-checkout", "--depth", "1"];
        let clone: Vec<&str> = allow
            .into_iter()
            .chain(clone)
            .chain([source.as_str(), text(&shallow)])
            .collect();
        with_ref_files(&parent, &clone);
        let shallow = GitRepo::at(shallow);
        settle(&shallow);
        assert!(shallow.root.join(".git/shallow").is_file());
        shape("shallow", shallow);

        let bare = self.path("bare");
        let clone = ["clone", "-q", "--bare", text(&self.repo.root), text(&bare)];
        with_ref_files(&parent, &clone);
        // Nothing is written there, so it needs no settings; with
        // `safe.bareRepository=explicit` Git would refuse to set them.
        let bare = GitRepo::at(bare);
        shape("bare", bare);

        let replace = self.copy("replace");
        git(&replace, ["replace", self.id("third"), self.id("second")]);
        // Replaced again: `third` reads as `first`.
        git(&replace, ["replace", self.id("second"), self.id("first")]);
        shape("replace", replace);

        let include = self.copy("include");
        git(&include, ["config", "include.path", "/nowhere/config"]);
        shape("include", include);

        shapes
    }

    /// A repository whose history a grafts file cuts.
    pub(super) fn grafted(&self, name: &str) -> GitRepo {
        let grafts = self.copy(name);
        fs::create_dir_all(grafts.root.join(".git/info")).unwrap();
        let graft = format!("{}\n", self.id("third"));
        fs::write(grafts.root.join(".git/info/grafts"), graft).unwrap();
        grafts
    }

    /// A repository of one commit whose refs are in a reftable; `None`
    /// with a Git that has no reftable backend.
    pub(super) fn reftable(&self) -> Option<GitRepo> {
        let reftable = self.path("reftable");
        fs::create_dir(&reftable).unwrap();
        let reftable = GitRepo::at(reftable);
        let object_format = format!("--object-format={}", self.format);
        let init = ["init", "-q", "-b", "main", "--ref-format=reftable"];
        let created = reftable
            .run_unchecked(init.into_iter().chain([object_format.as_str()]))
            .unwrap();
        if !created.success() {
            return None;
        }
        settle(&reftable);
        let tree = git_fed(&reftable, &["mktree"], b"");
        let commit = git_fed(&reftable, &["commit-tree", &tree, "-m", "only"], b"");
        git(&reftable, ["update-ref", "refs/heads/main", &commit]);
        Some(reftable)
    }

    /// A repository with an extension the program does not know.
    pub(super) fn unknown_extension(&self) -> GitRepo {
        let unknown = self.copy("unknown-extension");
        git(&unknown, ["config", "core.repositoryformatversion", "1"]);
        append(&unknown, "[extensions]\n\tworkspaceMgrUnknown = true\n");
        unknown
    }
}

/// Adds `settings` to the repository's configuration as they are, also
/// ones that no `git config` would write.
fn append(repo: &GitRepo, settings: &str) {
    let config = repo.root.join(".git/config");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str(settings);
    fs::write(&config, text).unwrap();
}

const NAMES: [&str; 48] = [
    "main",
    "feature/x",
    "a/b/c",
    "A",
    "a.b",
    "a-b",
    "a@b",
    "refs/heads/x",
    "-dash",
    "-",
    "@",
    "HEAD",
    "..",
    "a..b",
    ".lock",
    "x.lock",
    "a.lock/b",
    "x.lockx",
    "/lead",
    "trail/",
    "a//b",
    "/",
    "a b",
    " ",
    "a~b",
    "a^b",
    "a:b",
    "a?b",
    "a*b",
    "a[b",
    "a\\b",
    ".dot",
    "a/.dot",
    "dot.",
    "a./b",
    "a@{b",
    "@{",
    "a\x7fb",
    "a\tb",
    "a\nb",
    "a\x01b",
    "\u{e4}",
    "\u{4e2d}\u{6587}",
    "a\u{308}",
    "",
    ".",
    "a]b",
    "a{b",
];

/// Each name as a branch and as a remote.
#[test]
fn names_are_judged_as_check_ref_format_judges_them() {
    if !alone!() {
        return;
    }
    // Git judges a name in any directory; no repository is needed.
    let directory = tempfile::tempdir().unwrap();
    let repo = GitRepo::at(directory.path());
    let mut valid = Vec::new();
    for name in NAMES {
        let branch = agree(&repo, Expect::Same, |repo| repo.is_valid_branch(name)).unwrap();
        let validated = agree(&repo, Expect::Same, |repo| repo.validate_branch(name));
        assert_eq!(validated.is_ok(), branch, "{name:?}: {validated:?}");
        if branch {
            valid.push(name);
        }

        let refused = name.starts_with('-') || name.chars().any(char::is_whitespace);
        let expect = if refused { Expect::Own } else { Expect::Same };
        let remote = agree(&repo, expect, |repo| repo.validate_remote_name(name));
        if let Err(error) = &remote {
            let kind = if refused { "unsafe" } else { "invalid" };
            let start = format!("{kind} Git remote name {name:?}");
            assert!(error.starts_with(&start), "{error}");
        }
    }
    assert_eq!(
        valid,
        [
            "main",
            "feature/x",
            "a/b/c",
            "A",
            "a.b",
            "a-b",
            "a@b",
            "refs/heads/x",
            "-dash",
            "-",
            "@",
            "HEAD",
            "x.lockx",
            "a./b",
            "\u{e4}",
            "\u{4e2d}\u{6587}",
            "a\u{308}",
            "a]b",
            "a{b",
        ]
    );
    for name in ["origin", "up/stream", "a..b", "x.lock", "", "@", "."] {
        let remote = agree(&repo, Expect::Same, |repo| repo.validate_remote_name(name));
        let valid = ["origin", "up/stream", "@"].contains(&name);
        assert_eq!(remote.is_ok(), valid, "{name:?}: {remote:?}");
    }
}

/// A name is judged without a repository, and one with a NUL is no name.
#[test]
fn names_are_judged_without_a_repository() {
    if !alone!() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let missing = GitRepo::at(directory.path().join("missing"));
    assert!(missing.is_valid_branch("main").unwrap());
    missing.validate_branch("main").unwrap();
    missing.validate_remote_name("origin").unwrap();
    let repo = GitRepo::at(directory.path());
    assert!(!repo.is_valid_branch("a\0b").unwrap());
    repo.validate_branch("a\0b").unwrap_err();
    repo.validate_remote_name("a\0b").unwrap_err();
}
