//! Logs: the commits `git log --all --raw --no-renames [-- <pathspec>]`
//! shows from every ref, `HEAD` and the `HEAD` of every other checkout,
//! with the records below each; whether `git --literal-pathspecs log --all
//! -1 -- <path>` shows a commit; and the paths `git diff --name-only`
//! prints for two commits.

use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::diffs::fresh;
use super::generated::{Dag, FIRST_TIME, NAMES, Store, Times, seeds};
use super::histories::{Files, Story};
use super::trees::Random;
use super::*;
use crate::git::{Changed, LoggedCommit};

/// The selection the doctor makes.
const MANIFESTS: Changed<'static> = Changed::Named(".workspace-mgr-task.toml");
const POINTERS: Changed<'static> = Changed::Ending(&[".dvc"]);

type Answer<T> = std::result::Result<T, String>;

/// What `git log` is held to under `log.follow` with a single pathspec of
/// `glob` magic, as `Changed::Named` is: Git 2.44 and later do not follow
/// it, as the program does not; earlier releases stop there on an internal
/// error (`BUG: tree-diff.c: unsupported magic`), and are not asked.
fn glob_under_follow() -> Expect {
    match git_at_least(2, 44) {
        true => Expect::Same,
        false => Expect::Own,
    }
}

fn logged(repo: &GitRepo, expect: Expect, keep: Changed<'_>) -> Answer<Vec<LoggedCommit>> {
    agree(repo, expect, |repo| repo.logged_commits(keep))
}

fn recorded(repo: &GitRepo, expect: Expect, path: &str) -> Answer<bool> {
    agree(repo, expect, |repo| repo.ever_recorded(path))
}

fn path_lines(repo: &GitRepo, expect: Expect, old: &str, new: &str) -> Answer<String> {
    agree(repo, expect, |repo| repo.changed_path_lines(old, new))
}

/// A tag object of `object`, which is of the kind given.
fn tag(store: &mut Store, object: &str, kind: &str, name: &str) -> String {
    let body = format!(
        "object {object}\ntype {kind}\ntag {name}\n\
         tagger Lab <lab@example.invalid> {FIRST_TIME} +0000\n\n{name}\n"
    );
    store.objects("tag", &[body.into_bytes()]).remove(0)
}

/// Writes a blob of the content given and gives its number among the
/// store's blobs, which the files of a story name.
fn blob(story: &mut Story, content: &[u8]) -> usize {
    let id = story.store.objects("blob", &[content.to_vec()]).remove(0);
    story.store.blobs.push(id);
    story.store.blobs.len() - 1
}

/// Writes a file of the Git directory as it is.
fn write_git_file(repo: &GitRepo, name: &str, content: &str) {
    let path = repo.root.join(".git").join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn remove_git_file(repo: &GitRepo, name: &str) {
    let path = repo.root.join(".git").join(name);
    match path.is_dir() {
        true => fs::remove_dir_all(path).unwrap(),
        false => fs::remove_file(path).unwrap(),
    }
}

impl Story<'_> {
    /// What the program and `git` show of every ref, each commit as
    /// `<name>:<status> <path>,..`.
    fn log_of(&self, keep: Changed<'_>) -> Vec<String> {
        self.log_as(Expect::Same, keep)
    }

    /// [`Story::log_of`], with what the program is held to next to `git`.
    fn log_as(&self, expect: Expect, keep: Changed<'_>) -> Vec<String> {
        let found = logged(self.repo, expect, keep);
        let found = found.unwrap_or_else(|error| panic!("{}: {error}", self.label));
        let told = |commit: &LoggedCommit| {
            let record =
                |change: &crate::git::TreeChange| format!("{} {}", change.status, change.path);
            let records: Vec<String> = commit.changes.iter().map(record).collect();
            format!("{}:{}", self.name(&commit.commit), records.join(","))
        };
        found.iter().map(told).collect()
    }

    /// Whether the program and `git` show a commit for the path.
    fn ever(&self, path: &str) -> bool {
        let found = recorded(self.repo, Expect::Same, path);
        found.unwrap_or_else(|error| panic!("{} {path:?}: {error}", self.label))
    }

    /// The lines the program and `git` print for two commits.
    fn diffed(&self, old: &str, new: &str) -> String {
        let (old, new) = (self.id(old), self.id(new));
        let found = path_lines(self.repo, Expect::Same, old, new);
        found.unwrap_or_else(|error| panic!("{} {old} {new}: {error}", self.label))
    }

    fn point(&self, reference: &str, name: &str) {
        git(self.repo, ["update-ref", reference, self.id(name)]);
    }
}

const FILE: &str = "100644";
const LINK: &str = "160000";

#[test]
fn constructed_logs_agree() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        depths(format);
        simplified(format);
        times(format);
        tips(format);
    }
}

/// Manifests at several depths, a commit that changed none of them, and
/// a file below a directory of a manifest's name.
fn depths(format: &str) {
    let (_directory, repo) = fresh(format);
    let mut story = Story::new(&repo, "depths");
    let manifest = ".workspace-mgr-task.toml";
    let deep = "d/.workspace-mgr-task.toml";
    let below = "d/e/.workspace-mgr-task.toml/x";
    story.add("r", &[], 0, &[(manifest, FILE, 0), ("a", FILE, 1)]);
    story.add("c1", &["r"], 10, &[(manifest, FILE, 0), ("a", FILE, 2)]);
    let both: Files<'_> = &[(manifest, FILE, 1), ("a", FILE, 2), (deep, FILE, 0)];
    story.add("c2", &["c1"], 20, both);
    let moved: Files<'_> = &[("a", FILE, 2), (deep, FILE, 1), (below, FILE, 3)];
    story.add("c3", &["c2"], 30, moved);
    story.point("refs/heads/main", "c3");
    let manifests = [
        "c3:D .workspace-mgr-task.toml,M d/.workspace-mgr-task.toml",
        "c2:M .workspace-mgr-task.toml,A d/.workspace-mgr-task.toml",
        "r:A .workspace-mgr-task.toml",
    ];
    assert_eq!(story.log_of(MANIFESTS), manifests);
    assert_eq!(story.log_of(Changed::Ending(&[".toml"])), manifests);
    assert_eq!(
        story.log_of(Changed::All),
        [
            "c3:D .workspace-mgr-task.toml,M d/.workspace-mgr-task.toml,\
             A d/e/.workspace-mgr-task.toml/x",
            "c2:M .workspace-mgr-task.toml,A d/.workspace-mgr-task.toml",
            "c1:M a",
            "r:A .workspace-mgr-task.toml,A a",
        ]
    );
    assert_eq!(
        story.log_of(Changed::Literal("d")),
        [
            "c3:M d/.workspace-mgr-task.toml,A d/e/.workspace-mgr-task.toml/x",
            "c2:A d/.workspace-mgr-task.toml",
        ]
    );
    assert_eq!(
        story.log_of(Changed::Literal("d/e")),
        ["c3:A d/e/.workspace-mgr-task.toml/x"]
    );
    for (path, ever) in [
        ("a", true),
        ("d", true),
        ("d/", true),
        ("d/e", true),
        ("d/e/.workspace-mgr-task.toml", true),
        (deep, true),
        ("a/", false),
        ("e", false),
        ("D", false),
        ("d/e/.workspace-mgr-task.tom", false),
    ] {
        assert_eq!(story.ever(path), ever, "{path}");
    }
}

/// Merges that changed none of the selected paths against a parent, which
/// then is the only one the walk goes through, and merges that did.
fn simplified(format: &str) {
    let (_directory, repo) = fresh(format);
    let mut story = Story::new(&repo, "simplified");
    story.add("r", &[], 0, &[("x.dvc", FILE, 0)]);
    story.add("side", &["r"], 10, &[("x.dvc", FILE, 1)]);
    story.add("main", &["r"], 20, &[("x.dvc", FILE, 0), ("y", FILE, 1)]);
    let kept: Files<'_> = &[("x.dvc", FILE, 0), ("y", FILE, 1)];
    story.add("merge", &["main", "side"], 30, kept);
    story.point("refs/heads/main", "merge");
    // The side branch is the walk's no more: the merge kept the pointer of
    // its first parent.
    assert_eq!(story.log_of(POINTERS), ["r:A x.dvc"]);
    assert_eq!(
        story.log_of(Changed::All),
        ["merge:", "main:A y", "side:M x.dvc", "r:A x.dvc"]
    );
    assert!(story.ever("y") && story.ever("x.dvc") && !story.ever("z"));
    // The same as its second parent: only that one is walked.
    let taken: Files<'_> = &[("x.dvc", FILE, 1), ("y", FILE, 1)];
    story.add("merge2", &["main", "side"], 40, taken);
    story.point("refs/heads/second", "merge2");
    assert_eq!(story.log_of(POINTERS), ["side:M x.dvc", "r:A x.dvc"]);
    // Different from every parent: shown, without records.
    let neither: Files<'_> = &[("x.dvc", FILE, 2), ("y", FILE, 1)];
    story.add("merge3", &["main", "side"], 50, neither);
    story.point("refs/heads/third", "merge3");
    assert_eq!(
        story.log_of(POINTERS),
        ["merge3:", "side:M x.dvc", "r:A x.dvc"]
    );
    // A parent named twice, and three parents.
    let side = story.id("side").to_owned();
    story.odd("twice", &[side.clone(), side], 60, &[("x.dvc", FILE, 3)]);
    story.point("refs/heads/twice", "twice");
    story.add("three", &["main", "side", "r"], 70, kept);
    story.point("refs/heads/three", "three");
    assert_eq!(
        story.log_of(POINTERS),
        ["twice:", "merge3:", "side:M x.dvc", "r:A x.dvc"]
    );
    story.log_of(Changed::All);
    story.log_of(Changed::Literal("y"));
}

/// Tips and parents of equal times, which keep the order in which they
/// were read, and a child older than its parent.
fn times(format: &str) {
    let (_directory, repo) = fresh(format);
    let mut story = Story::new(&repo, "times");
    story.add("a", &[], 0, &[("f", FILE, 0)]);
    story.add("b", &[], 0, &[("f", FILE, 1)]);
    story.add("c", &[], 0, &[("f", FILE, 2)]);
    story.add("old", &["a"], -50, &[("f", FILE, 3)]);
    story.add("tied", &["b", "c"], 0, &[("f", FILE, 4)]);
    story.point("refs/heads/z", "a");
    story.point("refs/heads/y", "old");
    story.point("refs/heads/x", "tied");
    assert_eq!(
        story.log_of(Changed::All),
        ["tied:", "a:A f", "b:A f", "c:A f", "old:M f"]
    );
    assert_eq!(story.log_of(POINTERS), Vec::<String>::new());
    assert_eq!(
        story.log_of(Changed::Literal("f")),
        ["tied:", "a:A f", "b:A f", "c:A f", "old:M f"]
    );
}

/// Tips other than branches: tags of commits, trees and blobs, a tag of a
/// tag, a replaced commit, a detached `HEAD` and the `HEAD` of another
/// checkout, and a query from that checkout.
fn tips(format: &str) {
    let (directory, repo) = fresh(format);
    let mut story = Story::new(&repo, "tips");
    story.add("r", &[], 0, &[("f.dvc", FILE, 0)]);
    for (index, name) in ["tagged", "detached", "elsewhere", "replacement", "main"]
        .into_iter()
        .enumerate()
    {
        let time = 10 * (index as i64 + 1);
        story.add(name, &["r"], time, &[("f.dvc", FILE, index + 1)]);
    }
    story.point("refs/heads/main", "main");
    let tagged = story.id("tagged").to_owned();
    let annotated = tag(&mut story.store, &tagged, "commit", "annotated");
    let nested = tag(&mut story.store, &annotated, "tag", "nested");
    let tree = git(&repo, ["rev-parse", &format!("{tagged}^{{tree}}")]);
    let of_tree = tag(&mut story.store, &tree, "tree", "of-tree");
    let blob = story.store.blobs[0].clone();
    let of_blob = tag(&mut story.store, &blob, "blob", "of-blob");
    for (name, id) in [
        ("annotated", &annotated),
        ("nested", &nested),
        ("of-tree", &of_tree),
        ("of-blob", &of_blob),
        ("tree", &tree),
        ("blob", &blob),
    ] {
        git(&repo, ["update-ref", &format!("refs/tags/{name}"), id]);
    }
    let detached = story.id("detached").to_owned();
    git(&repo, ["update-ref", "--no-deref", "HEAD", &detached]);
    let linked = directory.path().join("linked");
    let elsewhere = story.id("elsewhere").to_owned();
    git(
        &repo,
        [
            "worktree",
            "add",
            "-q",
            "--detach",
            text(&linked),
            &elsewhere,
        ],
    );
    let shown = [
        "main:M f.dvc",
        "elsewhere:M f.dvc",
        "detached:M f.dvc",
        "tagged:M f.dvc",
        "r:A f.dvc",
    ];
    assert_eq!(story.log_of(POINTERS), shown);
    assert_eq!(story.log_of(Changed::All), shown);
    // The replaced commit is read as its replacement, which is a tip too.
    let (main, replacement) = (story.id("main"), story.id("replacement"));
    git(&repo, ["replace", main, replacement]);
    assert_eq!(
        story.log_of(POINTERS),
        [
            "main:M f.dvc",
            "replacement:M f.dvc",
            "elsewhere:M f.dvc",
            "detached:M f.dvc",
            "tagged:M f.dvc",
            "r:A f.dvc",
        ]
    );
    // A stash, notes and any other ref are tips too.
    let notes = story.add("notes", &[], 5, &[("n", FILE, 0)]);
    git(&repo, ["update-ref", "refs/notes/commits", &notes]);
    let stash = story.add(
        "stash",
        &["r"],
        35,
        &[("f.dvc", FILE, 2), ("s.dvc", FILE, 0)],
    );
    git(&repo, ["update-ref", "refs/stash", &stash]);
    story.log_of(Changed::All);
    assert!(story.ever("n") && story.ever("s.dvc"));
    // `git` reads the refs of the main checkout, its `HEAD` and that of
    // every other from another checkout too, and its own `HEAD`: the
    // program refuses that.
    let other = GitRepo::at(&linked);
    assert!(logged(&other, Expect::Unsupported, Changed::All).is_err());
    assert!(recorded(&other, Expect::Unsupported, "f.dvc").is_err());
    // Without the checkout, its registration is read as long as it names
    // a directory.
    fs::remove_dir_all(&linked).unwrap();
    story.log_of(Changed::All);
    let registration = format!("worktrees/{}/gitdir", "linked");
    write_git_file(&repo, &registration, "");
    story.log_of(Changed::All);
}

#[test]
fn refs_and_settings_of_logs_agree() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        settings(format);
        unreadable(format);
        submodules(format);
    }
}

/// `log.showRoot`, `log.follow`, a shallow history and grafts.
fn settings(format: &str) {
    let (_directory, repo) = fresh(format);
    // No ref and an unborn `HEAD`: `git` walks nothing.
    assert_eq!(logged(&repo, Expect::Same, Changed::All).unwrap(), []);
    assert!(!recorded(&repo, Expect::Same, "f").unwrap());
    let mut story = Story::new(&repo, "settings");
    story.add("r", &[], 0, &[("f.dvc", FILE, 0), ("g", FILE, 0)]);
    story.add("moved", &["r"], 10, &[("g", FILE, 0), ("h.dvc", FILE, 0)]);
    story.add("c", &["moved"], 20, &[("g", FILE, 0), ("h.dvc", FILE, 1)]);
    story.point("refs/heads/main", "c");
    let shown = ["c:M h.dvc", "moved:D f.dvc,A h.dvc", "r:A f.dvc"];
    assert_eq!(story.log_of(POINTERS), shown);
    // A commit without parents is shown without records.
    git(&repo, ["config", "log.showRoot", "false"]);
    assert_eq!(
        story.log_of(POINTERS),
        ["c:M h.dvc", "moved:D f.dvc,A h.dvc", "r:"]
    );
    assert!(story.ever("g"));
    git(&repo, ["config", "--unset", "log.showRoot"]);
    // `git log` follows the renames of a single pathspec without magic
    // other than `literal`; the program answers only whether it shows a
    // commit then.
    git(&repo, ["config", "log.follow", "true"]);
    assert_eq!(
        story.log_as(glob_under_follow(), Changed::Named("h.dvc")),
        ["c:M h.dvc", "moved:A h.dvc"]
    );
    assert_eq!(story.log_of(Changed::Ending(&[".dvc", ".txt"])), shown);
    for keep in [POINTERS, Changed::Literal("h.dvc")] {
        assert!(logged(&repo, Expect::Unsupported, keep).is_err());
    }
    for (path, ever) in [("h.dvc", true), ("f.dvc", true), ("g", true), ("x", false)] {
        assert_eq!(story.ever(path), ever, "{path}");
    }
    // Following, a commit without parents is shown only with records.
    git(&repo, ["config", "log.showRoot", "false"]);
    assert!(!story.ever("g"));
    git(&repo, ["config", "--unset", "log.showRoot"]);
    git(&repo, ["config", "--unset", "log.follow"]);
    // A shallow history ends at the commits listed.
    let moved = story.id("moved").to_owned();
    write_git_file(&repo, "shallow", &format!("{moved}\n"));
    assert_eq!(
        story.log_of(Changed::All),
        ["c:M h.dvc", "moved:A g,A h.dvc"]
    );
    assert!(!story.ever("f.dvc"));
    remove_git_file(&repo, "shallow");
    // Grafts give a commit other parents, which nothing here reads.
    let (c, r) = (story.id("c"), story.id("r"));
    write_git_file(&repo, "info/grafts", &format!("{c} {r}\n"));
    assert!(logged(&repo, Expect::Unsupported, Changed::All).is_err());
    assert!(recorded(&repo, Expect::Unsupported, "g").is_err());
    remove_git_file(&repo, "info/grafts");
    story.log_of(Changed::All);
}

/// Refs that name no object, objects that are missing, and refs that are
/// not read.
fn unreadable(format: &str) {
    let (_directory, repo) = fresh(format);
    let mut story = Story::new(&repo, "unreadable");
    story.add("r", &[], 0, &[("f.dvc", FILE, 0)]);
    story.add("c", &["r"], 10, &[("f.dvc", FILE, 1)]);
    story.add("hidden", &["r"], 20, &[("f.dvc", FILE, 2)]);
    story.point("refs/heads/main", "c");
    let missing = "1".repeat(story.id("r").len());
    let cases: [(&str, String); 6] = [
        ("refs/heads/missing", format!("{missing}\n")),
        ("refs/heads/broken", "not an id\n".to_owned()),
        (
            "refs/heads/dangling",
            "ref: refs/heads/nowhere\n".to_owned(),
        ),
        ("refs/heads/looped", "ref: refs/heads/looped\n".to_owned()),
        ("refs/tags/lost", {
            let lost = tag(&mut story.store, &missing, "commit", "lost");
            format!("{lost}\n")
        }),
        ("worktrees/gone/HEAD", format!("{missing}\n")),
    ];
    for (name, content) in &cases {
        write_git_file(&repo, name, content);
        if name.starts_with("worktrees/") {
            write_git_file(&repo, "worktrees/gone/gitdir", "/nowhere/gone/.git\n");
        }
        let at = format!("{format} {name}");
        let found = logged(&repo, Expect::Same, Changed::All);
        let ever = recorded(&repo, Expect::Same, "f.dvc");
        println!("{at}: {:?} {ever:?}", found.as_ref().map(Vec::len));
        match name.starts_with("worktrees/") {
            true => remove_git_file(&repo, "worktrees/gone"),
            false => remove_git_file(&repo, name),
        }
    }
    // A registration without a `gitdir` file, or with an empty one, is
    // none: its `HEAD` is not read.
    let hidden = story.id("hidden").to_owned();
    write_git_file(&repo, "worktrees/empty/HEAD", &format!("{hidden}\n"));
    write_git_file(&repo, "worktrees/empty/gitdir", "");
    write_git_file(&repo, "worktrees/none/HEAD", &format!("{hidden}\n"));
    assert_eq!(story.log_of(POINTERS), ["c:M f.dvc", "r:A f.dvc"]);
    write_git_file(&repo, "worktrees/empty/gitdir", "\n");
    assert_eq!(
        story.log_of(POINTERS),
        ["hidden:M f.dvc", "c:M f.dvc", "r:A f.dvc"]
    );
    // A symbolic `HEAD` of another checkout is read through the refs.
    write_git_file(&repo, "worktrees/empty/HEAD", "ref: refs/heads/main\n");
    assert_eq!(story.log_of(POINTERS), ["c:M f.dvc", "r:A f.dvc"]);
    write_git_file(&repo, "worktrees/empty/HEAD", "ref: refs/heads/unborn\n");
    assert_eq!(story.log_of(POINTERS), ["c:M f.dvc", "r:A f.dvc"]);
}

/// A change of a submodule, which settings of submodules may tell `git`
/// to leave out: refused where there are any, and a .gitmodules file is
/// read from the work tree, the index or the tree of `HEAD`.
fn submodules(format: &str) {
    let (_directory, repo) = fresh(format);
    let mut story = Story::new(&repo, "submodules");
    story.add("r", &[], 0, &[("f", FILE, 0), ("s", LINK, 0)]);
    story.add("c", &["r"], 10, &[("f", FILE, 0), ("s", LINK, 1)]);
    story.point("refs/heads/main", "c");
    assert_eq!(story.log_of(Changed::All), ["c:M s", "r:A f,A s"]);
    assert_eq!(story.diffed("r", "c"), "s\n");
    let (r, c) = (story.id("r").to_owned(), story.id("c").to_owned());
    let listing = blob(
        &mut story,
        b"[submodule \"s\"]\n\tpath = s\n\tignore = all\n",
    );
    let listed_id = story.store.blobs[listing].clone();
    let refused = |repo: &GitRepo, label: &str| {
        let at = |error: String| format!("{label}: {error}");
        let found = logged(repo, Expect::Unsupported, Changed::All);
        assert!(found.is_err(), "{label}");
        let found = path_lines(repo, Expect::Unsupported, &r, &c);
        assert!(found.is_err(), "{label}");
        let history = agree(repo, Expect::Unsupported, |repo| {
            repo.history_commits(&c, &r, Changed::All)
        });
        assert!(history.is_err(), "{label}");
        // Whether a commit is shown does not depend on them.
        recorded(repo, Expect::Same, "s").map_err(at).unwrap();
    };
    // In the work tree.
    fs::write(repo.root.join(".gitmodules"), b"[submodule \"s\"]\n").unwrap();
    refused(&repo, "work tree");
    fs::remove_file(repo.root.join(".gitmodules")).unwrap();
    // In the index alone.
    let cacheinfo = format!("100644,{listed_id},.gitmodules");
    git(&repo, ["update-index", "--add", "--cacheinfo", &cacheinfo]);
    refused(&repo, "index");
    fs::remove_file(repo.root.join(".git/index")).unwrap();
    // In the tree of `HEAD`.
    let listed: Files<'_> = &[
        (".gitmodules", FILE, listing),
        ("f", FILE, 0),
        ("s", LINK, 1),
    ];
    story.add("listed", &["c"], 20, listed);
    story.point("refs/heads/listed", "listed");
    git(&repo, ["symbolic-ref", "HEAD", "refs/heads/listed"]);
    refused(&repo, "HEAD");
    git(&repo, ["symbolic-ref", "HEAD", "refs/heads/main"]);
    // In the configuration.
    git(&repo, ["config", "submodule.s.ignore", "all"]);
    refused(&repo, "configuration");
    git(&repo, ["config", "--unset", "submodule.s.ignore"]);
    git(&repo, ["config", "diff.ignoreSubmodules", "all"]);
    refused(&repo, "diff.ignoreSubmodules");
    git(&repo, ["config", "--unset", "diff.ignoreSubmodules"]);
    // Following the path of a submodule, whether a commit is shown
    // depends on them.
    git(&repo, ["config", "log.follow", "true"]);
    assert!(story.ever("s"));
    git(&repo, ["config", "submodule.s.ignore", "all"]);
    assert!(recorded(&repo, Expect::Unsupported, "s").is_err());
    git(&repo, ["config", "--unset", "submodule.s.ignore"]);
    git(&repo, ["config", "--unset", "log.follow"]);
    assert_eq!(
        story.log_of(Changed::All),
        ["listed:A .gitmodules", "c:M s", "r:A f,A s"]
    );
}

#[test]
fn constructed_path_lines_agree() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        quoted(format);
        renamed(format);
        attributes(format);
    }
}

/// Paths `git` quotes under `core.quotePath` and without it.
fn quoted(format: &str) {
    let (_directory, repo) = fresh(format);
    let mut story = Story::new(&repo, "quoted");
    let named = [
        "plain",
        "sp ace",
        "é",
        "tab\there",
        "quote\"q",
        "back\\slash",
        "new\nline",
        "del\x7f",
        "bell\x07",
        "d/é/x",
    ];
    let before: Vec<(&str, &'static str, usize)> =
        named.iter().map(|name| (*name, FILE, 0)).collect();
    let after: Vec<(&str, &'static str, usize)> =
        named.iter().map(|name| (*name, FILE, 1)).collect();
    story.add("r", &[], 0, &before);
    story.add("c", &["r"], 10, &after);
    let quoted = story.diffed("r", "c");
    assert!(quoted.contains("\"\\303\\251\""), "{quoted:?}");
    git(&repo, ["config", "core.quotePath", "false"]);
    let plain = story.diffed("r", "c");
    assert!(plain.contains("\né\n"), "{plain:?}");
    git(&repo, ["config", "core.quotePath", "no-such-value"]);
    assert!(path_lines(&repo, Expect::Same, story.id("r"), story.id("c")).is_err());
}

/// Renames and copies under `diff.renames` and `diff.renameLimit`.
fn renamed(format: &str) {
    let (_directory, repo) = fresh(format);
    let mut story = Story::new(&repo, "renamed");
    let lines = |changed: usize| -> Vec<u8> {
        let line = |at: usize| match at == changed {
            true => format!("changed {at}\n"),
            false => format!("line {at}\n"),
        };
        (0..20).map(line).collect::<String>().into_bytes()
    };
    let (a, b, b2) = (
        blob(&mut story, &lines(99)),
        blob(&mut story, &lines(98)),
        0,
    );
    let b2 = b2 + blob(&mut story, &[lines(98), b"more\n".to_vec()].concat());
    let (k, k2) = (blob(&mut story, b"kept\n".repeat(9).as_slice()), 0);
    let k2 = k2 + blob(&mut story, &[b"kept\n".repeat(9), b"x\n".to_vec()].concat());
    let before: Files<'_> = &[("a.txt", FILE, a), ("b.txt", FILE, b), ("keep", FILE, k)];
    story.add("r", &[], 0, before);
    let after: Files<'_> = &[
        ("c.txt", FILE, k),
        ("keep", FILE, k2),
        ("y.txt", FILE, b2),
        ("z/a.txt", FILE, a),
    ];
    story.add("c", &["r"], 10, after);
    let renamed = story.diffed("r", "c");
    assert_eq!(renamed, "c.txt\nkeep\ny.txt\nz/a.txt\n");
    git(&repo, ["config", "diff.renames", "false"]);
    assert_eq!(
        story.diffed("r", "c"),
        "a.txt\nb.txt\nc.txt\nkeep\ny.txt\nz/a.txt\n"
    );
    git(&repo, ["config", "diff.renames", "copies"]);
    story.diffed("r", "c");
    git(&repo, ["config", "diff.renames", "true"]);
    git(&repo, ["config", "diff.renameLimit", "1"]);
    let limited = story.diffed("r", "c");
    assert_ne!(limited, renamed);
    git(&repo, ["config", "diff.renames", "copies"]);
    story.diffed("r", "c");
    git(&repo, ["config", "--unset", "diff.renameLimit"]);
    git(&repo, ["config", "diff.renames", "maybe"]);
    assert!(path_lines(&repo, Expect::Same, story.id("r"), story.id("c")).is_err());
    git(&repo, ["config", "--unset", "diff.renames"]);
    // An order file only orders the lines, which the program does not do.
    git(&repo, ["config", "diff.orderFile", "order"]);
    let (r, c) = (story.id("r"), story.id("c"));
    assert!(path_lines(&repo, Expect::Unsupported, r, c).is_err());
}

/// The attributes that make a file binary for the scores of renames:
/// `git` reads those of the work tree, and of the index only once a change
/// of a submodule made it read the index.
fn attributes(format: &str) {
    let (_directory, repo) = fresh(format);
    let mut story = Story::new(&repo, "attributes");
    let crlf = blob(
        &mut story,
        b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\n",
    );
    let lf = blob(&mut story, b"one\ntwo\nthree\nfour\nfive\nsix\n");
    story.add("r", &[], 0, &[("old.txt", FILE, crlf), ("s", LINK, 0)]);
    story.add("c", &["r"], 10, &[("new.txt", FILE, lf), ("s", LINK, 0)]);
    story.add(
        "moved",
        &["r"],
        20,
        &[("new.txt", FILE, lf), ("s", LINK, 1)],
    );
    let text = story.diffed("r", "c");
    assert_eq!(text, "new.txt\n");
    let binary = b"*.txt -diff\n";
    fs::write(repo.root.join(".gitattributes"), binary).unwrap();
    assert_eq!(story.diffed("r", "c"), "new.txt\nold.txt\n");
    assert_eq!(story.diffed("r", "moved"), "new.txt\nold.txt\ns\n");
    fs::remove_file(repo.root.join(".gitattributes")).unwrap();
    let listed = blob(&mut story, binary);
    let cacheinfo = format!("100644,{},.gitattributes", story.store.blobs[listed]);
    git(&repo, ["update-index", "--add", "--cacheinfo", &cacheinfo]);
    assert_eq!(story.diffed("r", "c"), text);
    assert_eq!(story.diffed("r", "moved"), "new.txt\nold.txt\ns\n");
}

const LOGS: usize = 45;

#[derive(Default)]
struct Tally {
    queries: AtomicUsize,
    refused: AtomicUsize,
    shown: AtomicUsize,
    /// Commits the walk passed and did not show where paths are selected.
    hidden: AtomicUsize,
    merges_shown: AtomicUsize,
    recorded: AtomicUsize,
    unrecorded: AtomicUsize,
    lines: AtomicUsize,
}

/// The paths of a commit's tree, trees among them, that are text.
fn paths_of(repo: &GitRepo, commit: &str) -> Vec<String> {
    let listed = repo
        .run_bytes(["ls-tree", "-r", "-t", "-z", "--name-only", commit], None)
        .unwrap()
        .stdout;
    let paths = listed
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty());
    let paths = paths.filter_map(|path| std::str::from_utf8(path).ok());
    paths.map(str::to_owned).collect()
}

/// A path of names the trees are made of, which few trees have.
fn made_up(random: &mut Random) -> String {
    let names: Vec<&str> = NAMES
        .iter()
        .filter_map(|name| std::str::from_utf8(name).ok())
        .collect();
    let parts: Vec<&str> = (0..1 + random.below(3))
        .map(|_| names[random.below(names.len())])
        .collect();
    parts.join("/")
}

/// One random history with random tips and settings: the program and
/// `git` show the same of it under four selections, say the same of
/// whether paths were ever recorded, and list the same paths for pairs of
/// its commits.
fn random_log(format: &'static str, index: usize, seed: u64, tally: &Tally) {
    let (directory, repo) = fresh(format);
    let mut store = Store::new(&repo);
    let mut random = Random(seed);
    let times = [Times::Rising, Times::Tied, Times::Skewed][index % 3];
    let dag = Dag::grow(&mut store, &mut random, times);
    let count = dag.ids.len();
    let mut updates = String::new();
    for (commit, id) in dag.ids.iter().enumerate() {
        match random.below(8) {
            0..=2 => updates += &format!("create refs/heads/c{commit} {id}\n"),
            3 => {
                let tag = tag(&mut store, id, "commit", &format!("t{commit}"));
                updates += &format!("create refs/tags/t{commit} {tag}\n");
            }
            _ => {}
        }
    }
    let last = &dag.ids[count - 1];
    updates += &format!("create refs/heads/last {last}\n");
    let blob = store.blobs[random.below(store.blobs.len())].clone();
    let of_blob = tag(&mut store, &blob, "blob", "of-blob");
    updates += &format!("create refs/tags/of-blob {of_blob}\n");
    git_fed(&repo, &["update-ref", "--stdin"], updates.as_bytes());
    let some = |random: &mut Random| dag.ids[random.below(count)].clone();
    match random.below(4) {
        // `HEAD` names the unborn branch `main`.
        0 => {}
        1 => drop(git(
            &repo,
            ["update-ref", "--no-deref", "HEAD", &some(&mut random)],
        )),
        2 => drop(git(&repo, ["symbolic-ref", "HEAD", "refs/heads/last"])),
        _ => {
            write_git_file(
                &repo,
                "worktrees/w/HEAD",
                &format!("{}\n", some(&mut random)),
            );
            let gitdir = directory.path().join("w/.git");
            write_git_file(&repo, "worktrees/w/gitdir", &format!("{}\n", text(&gitdir)));
        }
    }
    let show_root = random.below(4) != 0;
    if !show_root {
        git(&repo, ["config", "log.showRoot", "false"]);
    }
    let follow = random.below(4) == 0;
    if follow {
        git(&repo, ["config", "log.follow", "true"]);
    }
    match random.below(4) {
        0 => drop(git(&repo, ["config", "diff.renames", "false"])),
        1 => drop(git(&repo, ["config", "diff.renames", "copies"])),
        _ => {}
    }
    if random.below(4) == 0 {
        git(&repo, ["config", "core.quotePath", "false"]);
    }
    if random.below(3) == 0 {
        git(&repo, ["commit-graph", "write", "--reachable"]);
    }
    let at = format!(
        "{format} log {index} seed {seed} {times:?}: show root {show_root}, follow {follow}"
    );
    let add = |counter: &AtomicUsize, more: usize| counter.fetch_add(more, Ordering::Relaxed);
    let mut paths = paths_of(&repo, &some(&mut random));
    paths.push(made_up(&mut random));
    let literal = paths[random.below(paths.len())].clone();
    let named = Changed::Named(".workspace-mgr-archive.json");
    let mut walked = None;
    for keep in [Changed::All, POINTERS, named, Changed::Literal(&literal)] {
        let follows = follow && matches!(keep, Changed::Ending(_) | Changed::Literal(_));
        let glob = follow && matches!(keep, Changed::Named(_));
        let expect = match (follows, glob) {
            (true, _) => Expect::Unsupported,
            (false, true) => glob_under_follow(),
            (false, false) => Expect::Same,
        };
        add(&tally.queries, 1);
        let found = logged(&repo, expect, keep);
        if follows {
            assert!(found.is_err(), "{at}: {keep:?}");
            add(&tally.refused, 1);
            continue;
        }
        let found = found.unwrap_or_else(|error| panic!("{at}: {keep:?}: {error}"));
        if expect == Expect::Own {
            // `git` is asked without `log.follow`, which does not change
            // what Git 2.44 and later show for such a pathspec.
            git(&repo, ["config", "--unset", "log.follow"]);
            let unfollowed = logged(&repo, Expect::Same, keep);
            git(&repo, ["config", "log.follow", "true"]);
            assert_eq!(Ok(&found), unfollowed.as_ref(), "{at}: {keep:?}");
        }
        add(&tally.shown, found.len());
        let merges = found.iter().filter(|commit| {
            let at = dag.ids.iter().position(|id| *id == commit.commit);
            at.is_some_and(|at| dag.parents[at].len() > 1)
        });
        add(&tally.merges_shown, merges.count());
        match walked {
            None => walked = Some(found.len()),
            Some(walked) => drop(add(&tally.hidden, walked - found.len())),
        }
    }
    for _ in 0..4 {
        let path = match random.below(3) {
            0 => made_up(&mut random),
            _ => paths[random.below(paths.len())].clone(),
        };
        add(&tally.queries, 1);
        let found = recorded(&repo, Expect::Same, &path);
        let found = found.unwrap_or_else(|error| panic!("{at}: {path:?}: {error}"));
        add(
            if found {
                &tally.recorded
            } else {
                &tally.unrecorded
            },
            1,
        );
    }
    for _ in 0..3 {
        let (old, new) = (some(&mut random), some(&mut random));
        add(&tally.queries, 1);
        let found = path_lines(&repo, Expect::Same, &old, &new);
        let found = found.unwrap_or_else(|error| panic!("{at}: {old} {new}: {error}"));
        add(&tally.lines, found.lines().count());
    }
}

fn random_logs(format: &'static str) {
    let workers = std::thread::available_parallelism().map_or(2, usize::from);
    let next = AtomicUsize::new(0);
    let tally = Tally::default();
    let golden = |index: u64| (index + 11).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let (seeds, own) = seeds(&(0..LOGS as u64).map(golden).collect::<Vec<_>>());
    std::thread::scope(|scope| {
        for _ in 0..workers.min(seeds.len()) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(seed) = seeds.get(index) else {
                        break;
                    };
                    random_log(format, index, *seed, &tally);
                }
            });
        }
    });
    let count = |counter: &AtomicUsize| counter.load(Ordering::Relaxed);
    println!(
        "{format}: {} queries, {} refused; {} commits shown, {} hidden by the selections, {} \
         merges shown; {} paths recorded, {} not; {} lines",
        count(&tally.queries),
        count(&tally.refused),
        count(&tally.shown),
        count(&tally.hidden),
        count(&tally.merges_shown),
        count(&tally.recorded),
        count(&tally.unrecorded),
        count(&tally.lines),
    );
    assert_eq!(count(&tally.queries), 11 * seeds.len(), "{format}");
    if !own {
        return;
    }
    assert!(count(&tally.refused) >= 5, "{format}");
    assert!(count(&tally.hidden) >= 200, "{format}");
    assert!(count(&tally.merges_shown) >= 50, "{format}");
    assert!(count(&tally.recorded) >= 40, "{format}");
    assert!(count(&tally.unrecorded) >= 20, "{format}");
    assert!(count(&tally.lines) >= 100, "{format}");
}

#[test]
fn random_logs_agree_in_sha1() {
    if alone!() {
        random_logs("sha1");
    }
}

#[test]
fn random_logs_agree_in_sha256() {
    if alone!() {
        random_logs("sha256");
    }
}
