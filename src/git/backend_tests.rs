//! The library bodies against the `git` bodies they stand for: every query
//! is run through both on the same repository and has to give the same
//! result, errors included, and the test says which of the two it expects to
//! have answered.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::fs;
use std::path::{Path, PathBuf};

use super::library::{self, Purpose};
use super::tests::{TEST_HOME, UNSET, rerun_apart_marked, rerun_apart_with, untraced};
use super::{BACKEND_VARIABLE, Choice, ConfigForm, GitRepo, Helper, Route, routes, with_backend};
use crate::error::Result;

mod ancestry;
mod diffs;
mod environment;
mod facts;
mod fallbacks;
mod generated;
mod histories;
#[cfg(unix)]
mod ignore_sources;
mod ignores;
#[cfg(unix)]
mod ignores_generated;
mod listings;
mod objects;
mod objects_written;
mod paths;
mod ranges;
mod ref_contention;
mod ref_updates;
mod refs;
mod trees;
mod urls;
mod written;

pub(super) const FORMATS: [&str; 2] = ["sha1", "sha256"];

/// Runs the test it is called in once more in a process of its own, which
/// inherits no `GIT_` variable, no backend choice and no configuration of
/// a user; true in that process, where the test then runs its body. Run
/// where it was started, a test would compare `git` with `git` under a
/// variable that `git bisect run` or a hook sets, and would depend on the
/// settings of whoever runs it.
pub(super) fn alone_at(here: &str) -> bool {
    let (module, name) = here
        .strip_suffix("::here")
        .and_then(|test| test.rsplit_once("::"))
        .unwrap();
    let alone = rerun_apart_with(module, name, &[&[]]);
    // A case of `environment::staged` sets its variables on purpose.
    if alone && std::env::var_os(environment::STAGE).is_none() {
        assert_eq!(library::environment(), None);
    }
    alone
}

macro_rules! alone {
    () => {{
        fn here() {}
        $crate::git::backend_tests::alone_at(std::any::type_name_of_val(&here))
    }};
}
pub(super) use alone;

/// Who has to answer when the library is asked first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Expect {
    Library,
    /// `git`, for this doubt of the library.
    Git(&'static str),
    /// The query is refused before a backend is asked.
    Unrouted,
}

/// Runs `query` with `git` and then with the library asked first, and gives
/// the common result with an error as its text. A comparison that passes
/// only because `git` answered twice fails unless `expect` says so.
pub(super) fn agree<T: PartialEq + Debug>(
    repo: &GitRepo,
    expect: Expect,
    query: impl Fn(&GitRepo) -> Result<T>,
) -> std::result::Result<T, String> {
    let at = repo.root.display();
    let (library, taken) = agree_however(repo, query);
    let expected = match expect {
        Expect::Library => Some(Route::Library),
        Expect::Git(doubt) => Some(Route::Subprocess(doubt)),
        Expect::Unrouted => None,
    };
    match expected {
        Some(route) => assert!(
            !taken.is_empty() && taken.iter().all(|taken| *taken == route),
            "expected {route:?} at {at}, took {taken:?}"
        ),
        None => assert!(taken.is_empty(), "expected no query at {at}: {taken:?}"),
    }
    library
}

/// [`agree`] for a query whose route the caller cannot know beforehand:
/// the common result and the routes the library side took.
pub(super) fn agree_however<T: PartialEq + Debug>(
    repo: &GitRepo,
    query: impl Fn(&GitRepo) -> Result<T>,
) -> (std::result::Result<T, String>, Vec<Route>) {
    let text = |result: Result<T>| result.map_err(|error| untraced(&error.to_string()));
    let at = repo.root.display();
    let git = text(with_backend(Choice::Subprocess, || query(repo)));
    let (library, taken) = routes(|| with_backend(Choice::Library, || query(repo)));
    let library = text(library);
    assert_eq!(library, git, "the backends disagree at {at}");
    (library, taken.into_iter().map(|(_, route)| route).collect())
}

/// Whether the `git` of this machine is of the version given or a later
/// one, for what a test knows only of some versions. What the backends
/// have to agree on does not depend on it.
fn git_at_least(major: u32, minor: u32) -> bool {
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

    /// The same content in each shape of repository, with who has to answer
    /// there.
    pub(super) fn shapes(&self) -> Vec<Shape> {
        assert_eq!(library::environment(), None);
        let mut shapes = Vec::new();
        let mut shape = |name: &'static str, repo: GitRepo, expect: Expect, unreplaced: Expect| {
            shapes.push(Shape {
                name,
                repo,
                expect,
                unreplaced,
            });
        };

        shape("loose", self.repo.clone(), Expect::Library, Expect::Library);

        let packed = self.copy("packed");
        git(&packed, ["gc", "-q", "--prune=now"]);
        git(&packed, ["pack-refs", "--all"]);
        let over = self.copy_of(&packed, "loose-over-packed");
        shape("packed", packed, Expect::Library, Expect::Library);
        git(&over, ["update-ref", "refs/heads/side", self.id("third")]);
        git(&over, ["update-ref", "refs/heads/fresh", self.id("second")]);
        shape("loose-over-packed", over, Expect::Library, Expect::Library);

        let main = self.copy("linked-main");
        let linked = self.path("linked");
        let add = ["worktree", "add", "-q", "--no-checkout", "--detach"];
        main.run(add.into_iter().chain([text(&linked), "main"]))
            .unwrap();
        let linked = GitRepo::at(linked);
        shape("linked", linked, Expect::Library, Expect::Library);

        let separate = self.copy("separate-git-dir");
        let moved = self.path("separate.git");
        fs::rename(separate.root.join(".git"), &moved).unwrap();
        let pointer = format!("gitdir: {}\n", text(&moved));
        fs::write(separate.root.join(".git"), pointer).unwrap();
        shape(
            "separate-git-dir",
            separate,
            Expect::Library,
            Expect::Library,
        );

        let borrower = self.copy("alternates");
        let lender = self.path("alternates.objects");
        let objects = borrower.root.join(".git/objects");
        fs::rename(&objects, &lender).unwrap();
        fs::create_dir_all(objects.join("info")).unwrap();
        let alternates = format!("{}\n", text(&lender));
        fs::write(objects.join("info/alternates"), alternates).unwrap();
        shape("alternates", borrower, Expect::Library, Expect::Library);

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
        shape("shallow", shallow, Expect::Library, Expect::Library);

        let missing = Expect::Git("no .git entry in the root");
        let bare = self.path("bare");
        let clone = ["clone", "-q", "--bare", text(&self.repo.root), text(&bare)];
        with_ref_files(&parent, &clone);
        // Nothing is written there, so it needs no settings; with
        // `safe.bareRepository=explicit` Git would refuse to set them.
        let bare = GitRepo::at(bare);
        shape("bare", bare, missing, missing);

        let subdirectory = self.copy("around").root.join("subdirectory");
        fs::create_dir(&subdirectory).unwrap();
        shape("subdirectory", GitRepo::at(subdirectory), missing, missing);

        let replace = self.copy("replace");
        git(&replace, ["replace", self.id("third"), self.id("second")]);
        let doubt = Expect::Git("replace refs");
        shape("replace", replace, doubt, Expect::Library);

        let grafts = self.copy("grafts");
        fs::create_dir_all(grafts.root.join(".git/info")).unwrap();
        let graft = format!("{}\n", self.id("third"));
        fs::write(grafts.root.join(".git/info/grafts"), graft).unwrap();
        let doubt = Expect::Git("grafts file");
        shape("grafts", grafts, doubt, doubt);

        // Absent with a Git that has no reftable backend.
        let reftable = self.path("reftable");
        fs::create_dir(&reftable).unwrap();
        let reftable = GitRepo::at(reftable);
        let object_format = format!("--object-format={}", self.format);
        let init = ["init", "-q", "-b", "main", "--ref-format=reftable"];
        let created = reftable
            .run_unchecked(init.into_iter().chain([object_format.as_str()]))
            .unwrap();
        let extension = Expect::Git("repository extension");
        if created.success() {
            settle(&reftable);
            let tree = git_fed(&reftable, &["mktree"], b"");
            let commit = git_fed(&reftable, &["commit-tree", &tree, "-m", "only"], b"");
            git(&reftable, ["update-ref", "refs/heads/main", &commit]);
            shape("reftable", reftable, extension, extension);
        }

        let unknown = self.copy("unknown-extension");
        git(&unknown, ["config", "core.repositoryformatversion", "1"]);
        append(&unknown, "[extensions]\n\tworkspaceMgrUnknown = true\n");
        shape("unknown-extension", unknown, extension, extension);

        let promisor = self.copy("promisor");
        git(&promisor, ["config", "remote.origin.url", "/nowhere"]);
        git(&promisor, ["config", "remote.origin.promisor", "true"]);
        let doubt = Expect::Git("promisor remote");
        shape("promisor", promisor, doubt, doubt);

        let include = self.copy("include");
        git(&include, ["config", "include.path", "/nowhere/config"]);
        let doubt = Expect::Git("config include");
        shape("include", include, doubt, doubt);

        shapes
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

#[test]
fn every_shape_of_repository_takes_its_route() {
    let name = "every_shape_of_repository_takes_its_route";
    if !rerun_apart_with(module_path!(), name, &[&[]]) {
        return;
    }
    assert_eq!(library::environment(), None);
    for format in FORMATS {
        let lab = Lab::new(format);
        assert_eq!(lab.format, format);
        let shapes = lab.shapes();
        let mut names: Vec<_> = shapes.iter().map(|shape| shape.name).collect();
        names.retain(|name| *name != "reftable");
        assert_eq!(
            names,
            [
                "loose",
                "packed",
                "loose-over-packed",
                "linked",
                "separate-git-dir",
                "alternates",
                "shallow",
                "bare",
                "subdirectory",
                "replace",
                "grafts",
                "unknown-extension",
                "promisor",
                "include",
            ]
        );
        for shape in &shapes {
            let replaced = agree(&shape.repo, shape.expect, |repo| {
                repo.object_format(Purpose::Replaced)
            });
            let unreplaced = agree(&shape.repo, shape.unreplaced, |repo| {
                repo.object_format(Purpose::Unreplaced)
            });
            let at = format!("{format} {}", shape.name);
            assert_eq!(replaced, unreplaced, "{at}");
            match shape.name {
                // Git refuses the repository; the library must not answer.
                "unknown-extension" => assert!(replaced.is_err(), "{at}: {replaced:?}"),
                // `safe.bareRepository` of whoever runs the tests decides.
                "bare" => {}
                _ => assert_eq!(replaced.as_deref(), Ok(format), "{at}"),
            }
        }
        assert_eq!(
            git(&lab.repo, ["rev-parse", "refs/heads/main"]),
            lab.id("merge")
        );
    }
}

/// Every key of `[extensions]` is checked, whatever its case, and so are
/// the format version and the files Git reads beside the configuration.
#[test]
fn a_format_the_library_would_misread_is_left_to_git() {
    let name = "a_format_the_library_would_misread_is_left_to_git";
    if !rerun_apart_with(module_path!(), name, &[&[]]) {
        return;
    }
    let lab = Lab::new("sha1");
    let probe = |name: &str, settings: &str, expect: Expect| {
        let repo = lab.copy(name);
        append(&repo, settings);
        // A Git that does not know an extension yet refuses the repository,
        // and the library then leaves it to that Git.
        let expect = match expect {
            Expect::Library if !objects::usable(&repo) => {
                Expect::Git("git does not start with this configuration")
            }
            other => other,
        };
        let answer = agree(&repo, expect, |repo| repo.object_format(Purpose::Replaced));
        if expect == Expect::Library {
            assert_eq!(answer.as_deref(), Ok("sha1"), "{name}");
        }
    };
    let extension = Expect::Git("repository extension");
    let unopened = Expect::Git("the library cannot open the repository");
    let version_one = "[core]\n\trepositoryformatversion = 1\n";
    let with = |extensions: &str| format!("{version_one}[extensions]\n{extensions}");
    probe("version-one", version_one, Expect::Library);
    let known = "\tobjectFormat = sha1\n\tREFSTORAGE = files\n\tnoop = 1\n\tpreciousObjects\n";
    probe("known", &with(known), Expect::Library);
    probe("old-known", "[extensions]\n\tnoop = 1\n", Expect::Library);
    probe("old-unknown", "[extensions]\n\tother = 1\n", extension);
    probe(
        "worktree-config",
        "[extensions]\n\tworktreeConfig = true\n",
        extension,
    );
    probe(
        "worktree-config-off",
        "[extensions]\n\tWORKTREECONFIG = false\n",
        extension,
    );
    probe(
        "old-format",
        "[extensions]\n\tobjectFormat = sha1\n",
        unopened,
    );
    probe("storage", &with("\trefStorage = reftable\n"), extension);
    probe("storage-case", &with("\trefStorage = FILES\n"), extension);
    probe(
        "compat",
        &with("\tcompatObjectFormat = sha256\n"),
        extension,
    );
    probe("partial", &with("\tpartialClone = origin\n"), extension);
    probe("subsection", "[extensions \"x\"]\n\tnoop = 1\n", extension);
    probe(
        "version-two",
        "[core]\n\trepositoryformatversion = 2\n",
        unopened,
    );
    probe("broken", "[core\n", unopened);
    probe(
        "include-if",
        "[includeIf \"gitdir:/nowhere/\"]\n\tpath = /nowhere/config\n",
        Expect::Git("config include"),
    );
    probe(
        "filter",
        "[remote \"origin\"]\n\tpartialCloneFilter = blob:none\n",
        Expect::Git("promisor remote"),
    );
    let elsewhere = format!("[core]\n\tworktree = {}\n", text(&lab.path("loose")));
    probe(
        "worktree",
        &elsewhere,
        Expect::Git("the work tree is not the root"),
    );

    let format = |repo: &GitRepo| repo.object_format(Purpose::Replaced);
    let reftable = lab.copy("reftable-directory");
    fs::create_dir(reftable.root.join(".git/reftable")).unwrap();
    agree(&reftable, Expect::Git("reftable directory"), format).unwrap();

    let packed = lab.copy("packed-replace");
    git(&packed, ["replace", lab.id("third"), lab.id("second")]);
    git(&packed, ["pack-refs", "--all", "--prune"]);
    let loose = packed.root.join(".git/refs/replace").join(lab.id("third"));
    assert!(!loose.exists());
    agree(&packed, Expect::Git("replace refs"), format).unwrap();
    let stored = |repo: &GitRepo| repo.object_format(Purpose::Unreplaced);
    agree(&packed, Expect::Library, stored).unwrap();

    let absent = GitRepo::at(lab.path("absent"));
    agree(&absent, Expect::Git("no .git entry in the root"), format).unwrap_err();
}

fn object_format_with_environment(expect: Expect) {
    let lab = Lab::new("sha256");
    for purpose in [Purpose::Replaced, Purpose::Unreplaced] {
        let answer = agree(&lab.repo, expect, |repo| repo.object_format(purpose));
        assert_eq!(answer.as_deref(), Ok("sha256"));
    }
}

/// The library reads no environment variable, so one that moves the
/// repository or adds configuration sends every query to Git.
#[test]
fn a_git_variable_the_library_ignores_sends_the_query_to_git() {
    let name = "a_git_variable_the_library_ignores_sends_the_query_to_git";
    let environments: [&[(&str, &str)]; 2] = [
        &[("GIT_DIR", ".git")],
        &[
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "gc.auto"),
            ("GIT_CONFIG_VALUE_0", "0"),
        ],
    ];
    if rerun_apart_with(module_path!(), name, &environments) {
        assert!(library::environment().is_some());
        object_format_with_environment(Expect::Git("a Git environment variable is set"));
    }
}

#[test]
fn a_harmless_git_variable_keeps_the_library() {
    let name = "a_harmless_git_variable_keeps_the_library";
    let environments: [&[(&str, &str)]; 2] = [
        &[("GIT_TRACE", "1")],
        &[
            ("GIT_AUTHOR_NAME", "Somebody"),
            ("GIT_TERMINAL_PROMPT", "0"),
        ],
    ];
    if rerun_apart_with(module_path!(), name, &environments) {
        assert_eq!(library::environment(), None);
        object_format_with_environment(Expect::Library);
    }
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
        let branch = agree(&repo, Expect::Library, |repo| repo.is_valid_branch(name)).unwrap();
        let expect = if branch {
            Expect::Library
        } else {
            Expect::Git("the name is not valid")
        };
        let validated = agree(&repo, expect, |repo| repo.validate_branch(name));
        assert_eq!(validated.is_ok(), branch, "{name:?}: {validated:?}");
        if branch {
            valid.push(name);
        }

        let refused = name.starts_with('-') || name.chars().any(char::is_whitespace);
        let expect = if refused {
            Expect::Unrouted
        } else {
            Expect::Library
        };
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
        let remote = agree(&repo, Expect::Library, |repo| {
            repo.validate_remote_name(name)
        });
        let valid = ["origin", "up/stream", "@"].contains(&name);
        assert_eq!(remote.is_ok(), valid, "{name:?}: {remote:?}");
    }
}

/// Git fails where the library would judge: it cannot enter a missing
/// directory, and no argument can hold a NUL.
#[test]
fn names_git_cannot_be_asked_about_keep_its_error() {
    if !alone!() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let missing = GitRepo::at(directory.path().join("missing"));
    let file = directory.path().join("file");
    fs::write(&file, "").unwrap();
    let doubt = Expect::Git("the root is not a directory");
    for repo in [missing, GitRepo::at(file)] {
        agree(&repo, doubt, |repo| repo.is_valid_branch("main")).unwrap_err();
        agree(&repo, doubt, |repo| repo.validate_branch("main")).unwrap_err();
        agree(&repo, doubt, |repo| repo.validate_remote_name("origin")).unwrap_err();
    }
    let repo = GitRepo::at(directory.path());
    let doubt = Expect::Git("NUL in the name");
    agree(&repo, doubt, |repo| repo.is_valid_branch("a\0b")).unwrap_err();
    agree(&repo, doubt, |repo| repo.validate_branch("a\0b")).unwrap_err();
    agree(&repo, doubt, |repo| repo.validate_remote_name("a\0b")).unwrap_err();
}

/// What the queries do without a forced choice, for each value of the
/// variable. `library` exists for the tests of this crate only.
#[test]
fn the_backend_variable_chooses_who_answers() {
    let name = "the_backend_variable_chooses_who_answers";
    let values = ["git", "auto", "", "library", "gix", "GIT"];
    let environments = values.map(|value| [(BACKEND_VARIABLE, value)]);
    let environments = environments.each_ref().map(|value| &value[..]);
    if !rerun_apart_with(module_path!(), name, &environments) {
        return;
    }
    assert_eq!(library::environment(), None);
    let value = std::env::var(BACKEND_VARIABLE).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let repo = init(directory.path(), "sha1");
    let (moved, moved_route) = routes(|| repo.is_valid_branch("main"));
    let (other, other_route) = routes(|| repo.object_format(Purpose::Replaced));
    let moved_route: Vec<_> = moved_route.into_iter().map(|(_, route)| route).collect();
    let other_route: Vec<_> = other_route.into_iter().map(|(_, route)| route).collect();
    let git = Route::Subprocess("the git backend is chosen");
    let (expected_moved, expected_other) = match value.as_str() {
        "git" => (git, git),
        "auto" | "" => (Route::Library, Route::Subprocess("the query has not moved")),
        "library" => (Route::Library, Route::Library),
        _ => {
            let message = format!("{BACKEND_VARIABLE} must be `git` or `auto`, found {value:?}");
            assert_eq!(moved.unwrap_err().to_string(), message);
            assert_eq!(other.unwrap_err().to_string(), message);
            let branch = repo.validate_branch("main").unwrap_err();
            assert_eq!(branch.to_string(), message);
            let remote = repo.validate_remote_name("origin").unwrap_err();
            assert_eq!(remote.to_string(), message);
            assert!(moved_route.is_empty() && other_route.is_empty());
            // A forced choice is asked before the environment.
            let forced = with_backend(Choice::Subprocess, || repo.is_valid_branch("main"));
            assert!(forced.unwrap());
            return;
        }
    };
    assert!(moved.unwrap());
    assert_eq!(other.unwrap(), "sha1");
    assert_eq!(moved_route, [expected_moved]);
    assert_eq!(other_route, [expected_other]);
}

#[test]
fn the_backend_variable_is_read_as_one_of_its_values() {
    let parse = |value: &str| Choice::parse(Some(std::ffi::OsStr::new(value)));
    assert_eq!(Choice::parse(None), Ok(Choice::Default));
    assert_eq!(parse(""), Ok(Choice::Default));
    assert_eq!(parse("auto"), Ok(Choice::Default));
    assert_eq!(parse("git"), Ok(Choice::Subprocess));
    assert_eq!(parse("library"), Ok(Choice::Library));
    for value in ["gix", "Git", "auto ", "0", "subprocess"] {
        let error = parse(value).unwrap_err();
        assert!(error.contains("must be `git` or `auto`"), "{error}");
        assert!(error.contains(&format!("{value:?}")), "{error}");
    }
    // Every query that has a library body but the listing of new objects,
    // and not the probe of the tests.
    assert_eq!(super::MOVED.len(), 24);
    assert!(super::MOVED.contains(&Helper::IsAncestor));
    assert!(super::MOVED.contains(&Helper::ConfigRead));
    assert!(super::MOVED.contains(&Helper::ObjectId));
    assert!(super::MOVED.contains(&Helper::ObjectWrite));
    assert!(super::MOVED.contains(&Helper::RemoteUrls));
    assert!(super::MOVED.contains(&Helper::RefUpdate));
    assert!(super::MOVED.contains(&Helper::TreeChanges));
    assert!(super::MOVED.contains(&Helper::ChangedPaths));
    assert!(super::MOVED.contains(&Helper::HistoryChanges));
    assert!(super::MOVED.contains(&Helper::IgnoreRules));
    assert!(!super::MOVED.contains(&Helper::NewObjects));
    assert!(!super::MOVED.contains(&Helper::Probe));
}

/// The wall time of `calls` runs of `query` under each backend, and the
/// share of the library's runs that the library answered itself.
fn race<T: PartialEq + Debug>(label: &str, calls: [u32; 2], query: impl Fn(usize) -> Result<T>) {
    let run = |choice, calls: u32| {
        let started = std::time::Instant::now();
        let (values, taken) = routes(|| {
            with_backend(choice, || {
                (0..calls as usize)
                    .map(|call| query(call).unwrap())
                    .collect::<Vec<_>>()
            })
        });
        let each = started.elapsed().as_secs_f64() * 1e6 / f64::from(calls);
        let answered = taken
            .iter()
            .filter(|(_, route)| *route == Route::Library)
            .count();
        (values, each, answered, taken.len())
    };
    let (git, git_each, ..) = run(Choice::Subprocess, calls[0]);
    let (library, library_each, answered, asked) = run(Choice::Library, calls[1]);
    let common = git.len().min(library.len());
    assert_eq!(git[..common], library[..common], "{label}");
    println!(
        "{label:<34} git {git_each:>10.1} us x{:<5} library {library_each:>10.1} us x{:<5} \
         ({answered}/{asked} by the library) ratio {:.1}",
        calls[0],
        calls[1],
        git_each / library_each
    );
}

/// The repository the measurements run on: 20 commits, the last with
/// 1000 files, and 1000 refs outside the branches.
struct Bench {
    _directory: tempfile::TempDir,
    repo: GitRepo,
    head: String,
    first: String,
    paths: Vec<String>,
    claims: Vec<String>,
    ids: Vec<String>,
}

impl Bench {
    fn new(format: &str) -> Self {
        use std::fmt::Write as _;

        let directory = tempfile::tempdir().unwrap();
        let repo = init(directory.path(), format);
        git(&repo, ["config", "fastimport.unpackLimit", "1000000"]);
        let paths: Vec<String> = (0..1000)
            .map(|file| format!("d{:02}/f{file:04}.txt", file % 20))
            .collect();
        let mut script = String::new();
        for commit in 0..20 {
            let message = format!("commit {commit}");
            let when = 1_700_000_000 + commit;
            write!(
                script,
                "commit refs/heads/main\ncommitter Lab <lab@example.invalid> {when} +0000\n\
                 data {}\n{message}\n",
                message.len()
            )
            .unwrap();
            let files = if commit == 19 {
                &paths[..]
            } else {
                &paths[..1]
            };
            for path in files {
                let content = format!("content of {path} in commit {commit}\n");
                write!(
                    script,
                    "M 100644 inline {path}\ndata {}\n{content}",
                    content.len()
                )
                .unwrap();
            }
            script.push('\n');
        }
        git_fed(&repo, &["fast-import", "--quiet"], script.as_bytes());
        let head = git(&repo, ["rev-parse", "refs/heads/main"]);
        let first = git(&repo, ["rev-list", "--max-parents=0", "refs/heads/main"]);
        let claims: Vec<String> = (0..1000)
            .map(|claim| format!("refs/workspace-mgr/claims/c{claim:04}"))
            .collect();
        let created: String = claims
            .iter()
            .map(|claim| format!("create {claim} {head}\n"))
            .collect();
        git_fed(&repo, &["update-ref", "--stdin"], created.as_bytes());
        let ids = with_backend(Choice::Subprocess, || repo.blob_ids(&head, &paths)).unwrap();
        let ids: Vec<String> = paths
            .iter()
            .map(|path| ids[path].clone().unwrap())
            .collect();
        git(
            &repo,
            ["remote", "add", "origin", "https://example.invalid/o/r.git"],
        );
        git(&repo, ["update-ref", "refs/heads/apart", &head]);
        Self {
            _directory: directory,
            repo,
            head,
            first,
            paths,
            claims,
            ids,
        }
    }
}

/// The wall time of `calls` runs of `write` under each backend. Each
/// backend gets inputs of its own, so that neither finds what the other
/// left.
fn race_written<T>(label: &str, calls: u32, write: impl Fn(Choice, u32) -> Result<T>) {
    let run = |choice| {
        let started = std::time::Instant::now();
        let ((), taken) = routes(|| {
            for call in 0..calls {
                with_backend(choice, || write(choice, call)).unwrap();
            }
        });
        let each = started.elapsed().as_secs_f64() * 1e6 / f64::from(calls);
        let answered = taken
            .iter()
            .filter(|(_, route)| *route == Route::Library)
            .count();
        (each, answered, taken.len())
    };
    let (git_each, ..) = run(Choice::Subprocess);
    let (library_each, answered, asked) = run(Choice::Library);
    println!(
        "{label:<34} git {git_each:>10.1} us x{calls:<5} library {library_each:>10.1} us \
         x{calls:<5} ({answered}/{asked} by the library) ratio {:.1}",
        git_each / library_each
    );
}

const FIRST_CALL: &str = "WORKSPACE_MGR_BENCH_FIRST_CALL";
const FIRST_CALLS: [&str; 11] = [
    "config_read",
    "remote_urls",
    "object_ids",
    "object_ids written",
    "write_blob",
    "update_ref",
    "update_ref of HEAD",
    "changed_paths",
    "tree_changes",
    "new_objects",
    "history_changes",
];

/// One call of each helper that writes, compares or walks as the first
/// thing a process asks of the repository, where the library still has to
/// open it and to ask `git` for its configuration: each in a process of its
/// own, five times.
fn race_first_calls(bench: &Bench) {
    for case in FIRST_CALLS {
        let mut line = format!("first {case:<28}");
        for choice in ["git", "library"] {
            let mut times: Vec<f64> = (0..5)
                .map(|round| {
                    // The branches go to and fro, as one child after another
                    // expects them.
                    let reads = FIRST_CALLS[7..].contains(&case);
                    let (new, old) = match round % 2 {
                        0 => (&bench.first, &bench.head),
                        _ if reads => (&bench.first, &bench.head),
                        _ => (&bench.head, &bench.first),
                    };
                    let root = text(&bench.repo.root);
                    first_call(&[case, choice, root, new, old, &round.to_string()])
                })
                .collect();
            // Six rounds would leave the branches where they were; the
            // sixth is not measured.
            if case.starts_with("update_ref") {
                let name = match case {
                    "update_ref" => "refs/heads/apart",
                    _ => "refs/heads/main",
                };
                git(&bench.repo, ["update-ref", name, &bench.head]);
            }
            times.sort_by(f64::total_cmp);
            line += &format!(" {choice} {:>9.1} us (least {:.1})", times[2], times[0]);
        }
        println!("{line}");
    }
}

/// Microseconds the call `asked` names took as the first of a process.
fn first_call(asked: &[&str; 6]) -> f64 {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "git::backend_tests::bench_first_call"])
        .args(["--nocapture", "--include-ignored"])
        .env(FIRST_CALL, asked.join("\t"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let time = stdout
        .lines()
        .find_map(|line| line.strip_prefix("first call: "))
        .unwrap_or_else(|| panic!("{asked:?}: {stdout}"));
    time.parse().unwrap()
}

/// The child of [`race_first_calls`] and of [`bench_ignore_rules`]; does
/// nothing when run by itself.
#[test]
#[ignore = "a measurement; started by bench_backends"]
fn bench_first_call() {
    let Ok(asked) = std::env::var(FIRST_CALL) else {
        return;
    };
    let asked: Vec<&str> = asked.split('\t').collect();
    let [case, choice, root, new, old, round] = asked[..] else {
        panic!("{asked:?}");
    };
    let choice = match choice {
        "git" => Choice::Subprocess,
        _ => Choice::Library,
    };
    let repo = GitRepo::at(root);
    let body = format!("{{\"first\":\"{choice:?} {case} {round}\"}}");
    let expected = super::Expected::Value(old);
    let started = std::time::Instant::now();
    let (result, taken) = routes(|| {
        with_backend(choice, || -> Result<()> {
            match case {
                "config_read" => {
                    repo.config_read(ConfigForm::Bool, "core.filemode")?;
                }
                "remote_urls" => {
                    repo.remote_urls("origin", false, true)?;
                    repo.remote_urls("origin", true, true)?;
                }
                "object_ids" => {
                    crate::archive_git_control::object_ids(&repo.root, &body, false)?;
                }
                "object_ids written" => {
                    crate::archive_git_control::object_ids(&repo.root, &body, true)?;
                }
                "write_blob" => {
                    repo.write_blob(body.as_bytes())?;
                }
                "update_ref" => {
                    repo.update_ref("refs/heads/apart", new, expected, Some("bench"))?;
                }
                "update_ref of HEAD" => {
                    repo.update_ref("refs/heads/main", new, expected, Some("bench"))?;
                }
                "changed_paths" => {
                    repo.changed_paths(new, old)?;
                }
                "tree_changes" => {
                    repo.tree_changes(new, old, super::Changed::All)?;
                }
                "new_objects" => {
                    let known = [super::Start::Commit(new), super::Start::TreeOf(new)];
                    repo.new_objects(&[super::Start::Commit(old)], &known)?;
                }
                "history_changes" => {
                    repo.history_changes(old, new, super::Changed::Ending(&[".txt"]))?;
                }
                "ignore_rules" => {
                    let names = ignored_names(50);
                    let paths: Vec<&[u8]> = names.iter().map(String::as_bytes).collect();
                    repo.ignore_rules(&paths, "cannot ask")?;
                }
                _ => panic!("{case}"),
            }
            Ok(())
        })
    });
    let time = started.elapsed().as_secs_f64() * 1e6;
    result.unwrap();
    // The first comparison of trees in a process is `git`'s, which reads
    // the index for the library.
    if case == "tree_changes" {
        assert!(
            taken.iter().all(|(_, route)| *route != Route::Library),
            "{taken:?}"
        );
    } else if choice == Choice::Library {
        assert!(
            taken.iter().all(|(_, route)| *route == Route::Library),
            "{taken:?}"
        );
    }
    println!("first call: {time:.1}");
}

/// The helpers that write, and the two that read the configuration.
fn bench_writes(bench: &Bench) {
    let Bench {
        repo, head, first, ..
    } = bench;
    race("config_read", [300, 300], |_| {
        let read = repo.config_read(ConfigForm::Bool, "core.filemode")?;
        Ok(read.stdout)
    });
    race("remote_urls, fetch and push", [300, 300], |_| {
        let fetch = repo.remote_urls("origin", false, true)?;
        let push = repo.remote_urls("origin", true, true)?;
        Ok(fetch.stdout + &push.stdout)
    });
    let envelope = |body: String, write: bool| {
        let ids = crate::archive_git_control::object_ids(&repo.root, &body, write)?;
        Ok(ids.commit)
    };
    race("object_ids, not written", [300, 300], |call| {
        envelope(format!("{{\"claim\":{call}}}"), false)
    });
    race_written("object_ids, written, new", 300, |choice, call| {
        envelope(format!("{{\"new\":\"{choice:?} {call}\"}}"), true)
    });
    race("object_ids, written again", [300, 300], |call| {
        envelope(format!("{{\"new\":\"Subprocess {call}\"}}"), true)
    });
    race_written("write_blob, new", 300, |choice, call| {
        repo.write_blob(format!("{{\"blob\":\"{choice:?} {call}\"}}").as_bytes())
    });
    race("write_blob, written again", [300, 300], |call| {
        repo.write_blob(format!("{{\"blob\":\"Subprocess {call}\"}}").as_bytes())
    });
    // Each backend moves the branch to and fro: one apart from `HEAD`,
    // and `main`, which `HEAD` names.
    for (label, name) in [
        ("update_ref, plain form", "refs/heads/apart"),
        ("update_ref, HEAD form", "refs/heads/main"),
    ] {
        race_written(label, 300, |_, call| {
            let (new, old) = match call % 2 {
                0 => (first, head),
                _ => (head, first),
            };
            repo.update_ref(name, new, super::Expected::Value(old), Some("bench"))
        });
    }
    race_first_calls(bench);
}

/// `count` paths below the five directories of [`bench_ignore_rules`], a
/// third of them hidden by a rule.
fn ignored_names(count: usize) -> Vec<String> {
    let directories = ["", "a/", "a/b/", "c/", "d/e/"];
    let endings = [
        "log", "txt", "tmp", "md", "global", "rs", "local", "o", "toml",
    ];
    (0..count)
        .map(|path| {
            let directory = directories[path % directories.len()];
            let ending = endings[path % endings.len()];
            format!("{directory}f{path:04}.{ending}")
        })
        .collect()
}

/// Per-call times of `ignore_rules` in a repository with five `.gitignore`
/// files, `info/exclude` and an exclude file of the user: 1, 50 and 1000
/// paths a call, 1000 paths asked one by one, the first call of a process,
/// and the product's root rules where case is not folded and where it is.
fn bench_ignore_rules() {
    const FILES: [(&str, &[u8]); 7] = [
        (".gitignore", b"# root\n*.log\n!keep.log\n/build/\n*.tmp\n"),
        ("a/.gitignore", b"*.o\n!f0001.txt\nlocal-*\n"),
        ("a/b/.gitignore", b"/deep/\n*.md\n"),
        ("c/.gitignore", b"**/cache/\n*.rs\n"),
        ("d/e/.gitignore", b"f00[0-4]?.toml\n"),
        (ignores::INFO, b"*.local\n"),
        (ignores::GLOBAL, b"*.global\n.DS_Store\n"),
    ];
    let timed = |choice: Choice, calls: usize, query: &dyn Fn(usize) -> usize| {
        let mut each = Vec::with_capacity(calls);
        let mut decided = 0;
        let (_, taken) = routes(|| {
            with_backend(choice, || {
                for call in 0..calls {
                    let started = std::time::Instant::now();
                    decided += query(call);
                    each.push(started.elapsed().as_secs_f64() * 1e6);
                }
            })
        });
        let total: f64 = each.iter().sum();
        each.sort_by(f64::total_cmp);
        let answered = taken
            .iter()
            .filter(|(_, route)| *route == Route::Library)
            .count();
        (each[calls / 2], total / 1e3, decided, answered, taken.len())
    };
    let race = |label: &str, calls: usize, query: &dyn Fn(usize) -> usize| {
        let git = timed(Choice::Subprocess, calls, query);
        let library = timed(Choice::Library, calls, query);
        assert_eq!(git.2, library.2, "{label}");
        println!(
            "{label:<40} git median {:>9.1} us total {:>8.1} ms x{calls:<5} library median \
             {:>9.1} us total {:>8.1} ms ({}/{} by the library) ratio {:.1}",
            git.0,
            git.1,
            library.0,
            library.1,
            library.3,
            library.4,
            git.0 / library.0
        );
    };
    for format in FORMATS {
        let ground = ignores::Ground::new(format);
        let (repo, _) = ground.repo(false, &FILES);
        println!("-- {format}, ignore rules");
        let names = ignored_names(1000);
        let paths: Vec<&[u8]> = names.iter().map(String::as_bytes).collect();
        let ask = |paths: &[&[u8]]| {
            let rules = repo.ignore_rules(paths, "cannot ask").unwrap();
            rules.iter().flatten().count()
        };
        for count in [1, 50, 1000] {
            race(
                &format!("ignore_rules, {count} paths a call"),
                200,
                &|call| ask(&paths[call % (1001 - count)..][..count]),
            );
        }
        race("ignore_rules, 1000 paths, one a call", 1000, &|call| {
            ask(&paths[call..=call])
        });
        let mut line = format!("first {:<28}", "ignore_rules, 50 paths");
        for choice in ["git", "library"] {
            let mut times: Vec<f64> = (0..5)
                .map(|round| {
                    let root = text(&repo.root);
                    first_call(&["ignore_rules", choice, root, "", "", &round.to_string()])
                })
                .collect();
            times.sort_by(f64::total_cmp);
            line += &format!(" {choice} {:>9.1} us (least {:.1})", times[2], times[0]);
        }
        println!("{line}");

        let mut product = String::new();
        for rule in crate::scaffold::product_ignore_rules() {
            product.push_str(rule);
            product.push('\n');
        }
        for fold in [false, true] {
            let (repo, _) = ground.repo(fold, &[(".gitignore", product.as_bytes())]);
            let label = format!("the product's rules, fold {fold}, 50 paths");
            race(&label, 200, &|call| {
                let paths = &paths[call % 951..][..50];
                let rules = repo.ignore_rules(paths, "cannot ask").unwrap();
                rules.iter().flatten().count()
            });
        }
    }
}

/// Requirement to measure, not a test of behaviour: prints per-call times
/// of the helpers that write, compare and walk in both object formats, and
/// of the hottest queries with the objects loose and then packed.
#[test]
#[ignore = "a measurement; run in a release build with --nocapture"]
fn bench_backends() {
    for format in FORMATS {
        let bench = Bench::new(format);
        println!("-- {format}");
        bench_writes(&bench);
        if format == "sha1" {
            bench_reads(&bench);
        }
    }
    bench_tree_comparisons();
    for wide in [60, 150, 600] {
        bench_wide_comparisons(wide);
    }
    bench_object_listings();
    bench_ranges();
    bench_histories();
    bench_ignore_rules();
}

/// The ignore rules of [`bench_backends`] alone.
#[test]
#[ignore = "a measurement; run in a release build with --nocapture"]
fn bench_ignores() {
    bench_ignore_rules();
}

/// Per-call times of the two tree comparisons over 2400 files in 80 trees,
/// with one file changed and with 60, the objects loose and then packed.
fn bench_tree_comparisons() {
    use std::fmt::Write as _;

    use super::Changed;

    for format in FORMATS {
        let directory = tempfile::tempdir().unwrap();
        let repo = init(directory.path(), format);
        git(&repo, ["config", "fastimport.unpackLimit", "1000000"]);
        let path = |file: usize| format!("d{:02}/f{file:04}.dvc", file % 79);
        let mut script = String::new();
        for (commit, changed) in [
            (0..2400).collect(),
            vec![7],
            (0..60).map(|n| n * 41).collect(),
        ]
        .into_iter()
        .enumerate()
        {
            let changed: Vec<usize> = changed;
            write!(
                script,
                "commit refs/heads/main\ncommitter Lab <lab@example.invalid> {} +0000\n\
                 data 1\nc\n",
                1_700_000_000 + commit
            )
            .unwrap();
            for file in changed {
                let content = format!("content of {file} in commit {commit}\n");
                let path = path(file);
                write!(
                    script,
                    "M 100644 inline {path}\ndata {}\n{content}",
                    content.len()
                )
                .unwrap();
            }
            script.push('\n');
        }
        git_fed(&repo, &["fast-import", "--quiet"], script.as_bytes());
        let base = git(&repo, ["rev-parse", "refs/heads/main~2"]);
        let one = git(&repo, ["rev-parse", "refs/heads/main~1"]);
        let sixty = git(&repo, ["rev-parse", "refs/heads/main"]);
        let pointers = Changed::Ending(&[".dvc", ".wm-storage.json"]);
        for state in ["loose", "packed"] {
            if state == "packed" {
                git(&repo, ["gc", "-q", "--prune=now"]);
            }
            println!("-- {format}, objects {state}");
            for (label, old, new) in [("1 change", &base, &one), ("60 changes", &one, &sixty)] {
                race(&format!("changed_paths, {label}"), [300, 300], |_| {
                    repo.changed_paths(old, new)
                });
                race(&format!("tree_changes, {label}"), [300, 300], |_| {
                    repo.tree_changes(old, new, Changed::All)
                });
                race(
                    &format!("tree_changes of pointers, {label}"),
                    [300, 300],
                    |_| repo.tree_changes(old, new, pointers),
                );
                race(
                    &format!("tree_changes of one name, {label}"),
                    [300, 300],
                    |_| repo.tree_changes(old, new, Changed::Named(".workspace-mgr-archive.json")),
                );
            }
        }
    }
}

/// Per-call times of a comparison in which one file changed in each of
/// `wide` directories, the objects loose and then packed. Past its bound
/// of loose trees the library hands the comparison to `git`, so the loose
/// times show what that costs.
fn bench_wide_comparisons(wide: usize) {
    use std::fmt::Write as _;

    use super::Changed;

    let directory = tempfile::tempdir().unwrap();
    let repo = init(directory.path(), "sha1");
    git(&repo, ["config", "fastimport.unpackLimit", "1000000"]);
    let mut script = String::new();
    for commit in 0..2 {
        write!(
            script,
            "commit refs/heads/main\ncommitter Lab <lab@example.invalid> {} +0000\n\
             data 1\nc\n",
            1_700_000_000 + commit
        )
        .unwrap();
        for file in 0..wide * [4, 1][commit] {
            let content = format!("content of {file} in commit {commit}\n");
            let path = format!("d{:04}/f{:02}.dvc", file % wide, file / wide);
            write!(
                script,
                "M 100644 inline {path}\ndata {}\n{content}",
                content.len()
            )
            .unwrap();
        }
        script.push('\n');
    }
    git_fed(&repo, &["fast-import", "--quiet"], script.as_bytes());
    let old = git(&repo, ["rev-parse", "refs/heads/main~1"]);
    let new = git(&repo, ["rev-parse", "refs/heads/main"]);
    let pointers = Changed::Ending(&[".dvc", ".wm-storage.json"]);
    for state in ["loose", "packed"] {
        if state == "packed" {
            git(&repo, ["gc", "-q", "--prune=now"]);
        }
        println!("-- sha1, {wide} changed directories, objects {state}");
        race("changed_paths", [40, 40], |_| {
            repo.changed_paths(&old, &new)
        });
        race("tree_changes of pointers", [40, 40], |_| {
            repo.tree_changes(&old, &new, pointers)
        });
    }
}

/// Per-call times of the two listings a plan and a publish ask for: what
/// the target holds beyond the base, and a projected tree against the
/// target and the base, over a base of 2400 files in 80 trees and of
/// 20 000 files in about 2000 trees, loose and then packed.
fn bench_object_listings() {
    use std::fmt::Write as _;

    use super::Start;

    type Place = fn(usize) -> String;
    let sizes: [(&str, usize, Place); 2] = [
        ("2400 files", 2400, |file| {
            format!("d{:02}/f{file:04}", file % 79)
        }),
        ("20000 files", 20_000, |file| {
            format!("a{:02}/b{:02}/f{file:05}", file % 40, file / 40 % 50)
        }),
    ];
    let calls = 100;
    for format in FORMATS {
        for (label, files, place) in sizes {
            let directory = tempfile::tempdir().unwrap();
            let repo = init(directory.path(), format);
            git(&repo, ["config", "fastimport.unpackLimit", "1000000"]);
            let mut script = String::new();
            for (commit, changed) in [(0..files).collect(), vec![7, 1500], vec![9, 11, 2000]]
                .into_iter()
                .enumerate()
            {
                let changed: Vec<usize> = changed;
                write!(
                    script,
                    "commit refs/heads/main\ncommitter Lab <lab@example.invalid> {} +0000\n\
                     data 1\nc\n",
                    1_700_000_000 + commit
                )
                .unwrap();
                for file in changed {
                    let content = format!("content of {file} in commit {commit}\n");
                    let path = place(file);
                    write!(
                        script,
                        "M 100644 inline {path}\ndata {}\n{content}",
                        content.len()
                    )
                    .unwrap();
                }
                script.push('\n');
            }
            git_fed(&repo, &["fast-import", "--quiet"], script.as_bytes());
            let base = git(&repo, ["rev-parse", "refs/heads/main~2"]);
            let target = git(&repo, ["rev-parse", "refs/heads/main~1"]);
            let projected = git(&repo, ["rev-parse", "refs/heads/main^{tree}"]);
            let trees = git(&repo, ["ls-tree", "-r", "-t", "-d", &base]);
            let trees = trees.lines().count() + 1;
            let known = [
                Start::TreeOf(&target),
                Start::Commit(&base),
                Start::TreeOf(&base),
            ];
            for state in ["loose", "packed"] {
                if state == "packed" {
                    git(&repo, ["gc", "-q", "--prune=now"]);
                }
                println!("-- {format}, {label} in {trees} trees, objects {state}");
                race("new_objects, target beyond base", [calls, calls], |_| {
                    repo.new_objects(&[Start::Commit(&target)], &known[1..])
                });
                race("new_objects, tree beside target", [calls, calls], |_| {
                    repo.new_objects(&[Start::Tree(&projected)], &known)
                });
                race("new_objects, tree against base", [calls, calls], |_| {
                    repo.new_objects(&[Start::Tree(&projected)], &known[1..])
                });
            }
        }
    }
}

/// Per-call times of the listing of what a branch has published: the
/// range of 5 and of 50 commits, two files changed in each, on a base of
/// 2400 files, the objects loose and then packed.
fn bench_ranges() {
    use std::fmt::Write as _;

    use super::Start;

    for format in FORMATS {
        let directory = tempfile::tempdir().unwrap();
        let repo = init(directory.path(), format);
        git(&repo, ["config", "fastimport.unpackLimit", "1000000"]);
        let mut script = String::new();
        for commit in 0..=50usize {
            let changed: Vec<usize> = match commit {
                0 => (0..2400).collect(),
                _ => vec![commit * 7, 1200 + commit * 11],
            };
            write!(
                script,
                "commit refs/heads/main\ncommitter Lab <lab@example.invalid> {} +0000\n\
                 data 1\nc\n",
                1_700_000_000 + commit
            )
            .unwrap();
            for file in changed {
                let content = format!("content of {file} in commit {commit}\n");
                let path = format!("d{:02}/f{file:04}", file % 79);
                write!(
                    script,
                    "M 100644 inline {path}\ndata {}\n{content}",
                    content.len()
                )
                .unwrap();
            }
            script.push('\n');
        }
        git_fed(&repo, &["fast-import", "--quiet"], script.as_bytes());
        let at = |back: usize| git(&repo, ["rev-parse", &format!("refs/heads/main~{back}")]);
        let (base, five, fifty) = (at(50), at(45), at(0));
        let known = [Start::Commit(&base), Start::TreeOf(&base)];
        for state in ["loose", "packed"] {
            if state == "packed" {
                git(&repo, ["gc", "-q", "--prune=now"]);
            }
            println!("-- {format}, objects {state}");
            for (label, tip) in [("5 commits", &five), ("50 commits", &fifty)] {
                race(
                    &format!("new_objects, range of {label}"),
                    [100, 100],
                    |_| repo.new_objects(&[Start::Commit(tip)], &known),
                );
            }
        }
    }
}

/// Per-call times of what the commits of a branch changed among the
/// pointers: ranges of 5, 50, 300 and 700 commits, two pointers changed
/// in each, on a base of 2400 pointers, the objects loose and then packed.
fn bench_histories() {
    use std::fmt::Write as _;

    use super::Changed;

    for format in FORMATS {
        let directory = tempfile::tempdir().unwrap();
        let repo = init(directory.path(), format);
        git(&repo, ["config", "fastimport.unpackLimit", "1000000"]);
        let mut script = String::new();
        for commit in 0..=700usize {
            let changed: Vec<usize> = match commit {
                0 => (0..2400).collect(),
                _ => vec![commit * 7 % 1200, 1200 + commit * 11 % 1200],
            };
            write!(
                script,
                "commit refs/heads/main\ncommitter Lab <lab@example.invalid> {} +0000\n\
                 data 1\nc\n",
                1_700_000_000 + commit
            )
            .unwrap();
            for file in changed {
                let content = format!("content of {file} in commit {commit}\n");
                let path = format!("d{:02}/f{file:04}.dvc", file % 79);
                write!(
                    script,
                    "M 100644 inline {path}\ndata {}\n{content}",
                    content.len()
                )
                .unwrap();
            }
            script.push('\n');
        }
        git_fed(&repo, &["fast-import", "--quiet"], script.as_bytes());
        let at = |back: usize| git(&repo, ["rev-parse", &format!("refs/heads/main~{back}")]);
        let (base, five, fifty) = (at(700), at(695), at(650));
        let (many, long) = (at(400), at(0));
        let pointers = Changed::Ending(&[".dvc", ".wm-storage.json"]);
        for state in ["loose", "packed"] {
            if state == "packed" {
                git(&repo, ["gc", "-q", "--prune=now"]);
            }
            println!("-- {format}, objects {state}");
            for (label, tip, calls) in [
                ("5 commits", &five, 100),
                ("50 commits", &fifty, 100),
                ("300 commits", &many, 20),
                // Longer than the library walks: `git`'s after the walk.
                ("700 commits", &long, 20),
            ] {
                race(
                    &format!("history_changes, range of {label}"),
                    [calls, calls],
                    |_| repo.history_changes(tip, &base, pointers),
                );
            }
        }
    }
}

fn bench_reads(bench: &Bench) {
    let Bench {
        repo,
        head,
        first,
        paths,
        claims,
        ids,
        ..
    } = bench;
    for state in ["loose", "packed"] {
        if state == "packed" {
            git(repo, ["gc", "-q", "--prune=now"]);
        }
        let count = git(repo, ["count-objects", "-v"]).replace('\n', " ");
        println!("-- objects and refs {state}: {count}");
        race("blob_text", [100, 1000], |call| repo.blob_text(&ids[call]));
        race("read_blobs of 1000", [3, 3], |_| repo.read_blobs(ids));
        race("optional_oid, existing ref", [100, 1000], |call| {
            repo.optional_oid(&claims[call])
        });
        race("optional_oid, absent ref", [100, 100], |call| {
            repo.optional_oid(&format!("refs/workspace-mgr/claims/absent{call}"))
        });
        race("tree_entry", [100, 1000], |call| {
            repo.tree_entry(head, &paths[call])
        });
        race("file_text_at", [100, 1000], |call| {
            repo.file_text_at(head, &paths[call])
        });
        race("list_tree of 1000 files", [3, 3], |_| {
            let listed = repo.list_tree(head, &[], false, false)?;
            Ok(listed
                .into_iter()
                .map(|record| (record.path, record.oid))
                .collect::<Vec<_>>())
        });
        race("common_dir", [100, 200], |_| repo.common_dir());
        race("GitRepo::discover", [100, 200], |_| {
            GitRepo::discover(&repo.root).map(|found| found.root)
        });
        race("is_ancestor over 20 commits", [100, 200], |_| {
            repo.is_ancestor(first, head)
        });
    }

    // Each reading of the packed refs costs in proportion to their number.
    let tags: String = (0..100_000)
        .map(|tag| format!("create refs/tags/t{tag:06} {head}\n"))
        .collect();
    git_fed(repo, &["update-ref", "--stdin"], tags.as_bytes());
    git(repo, ["pack-refs", "--all", "--prune"]);
    git(repo, ["update-ref", "refs/heads/loose", first]);
    let size = fs::metadata(repo.root.join(".git/packed-refs")).unwrap();
    println!("-- 101,000 packed refs, {} bytes", size.len());
    race("current_branch", [50, 50], |_| repo.current_branch());
    // An object read looks at the packed refs too, for replace refs.
    race("blob_text", [50, 50], |call| repo.blob_text(&ids[call]));
    race("optional_oid, loose ref", [50, 50], |_| {
        repo.optional_oid("refs/heads/loose")
    });
    race("optional_oid, packed ref", [50, 50], |call| {
        repo.optional_oid(&format!("refs/tags/t{call:06}"))
    });
    race("is_ancestor, loose and packed", [50, 50], |_| {
        repo.is_ancestor("refs/heads/loose", "refs/heads/main")
    });
    race("peel of 10 packed tags", [50, 50], |call| {
        let tags: Vec<String> = (call..call + 10)
            .map(|tag| format!("refs/tags/t{tag:06}"))
            .collect();
        repo.peel(&tags, false)
    });
}
