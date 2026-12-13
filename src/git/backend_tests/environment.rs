//! What `git` takes from the environment and from configuration outside
//! the repository, none of which the library reads: each such case has to
//! end at `git`, with the answer `git` gives there. Every case runs in a
//! process of its own, on repositories its parent built.

use super::objects::{owned, write_blob};
use super::*;
use crate::git::{Changed, Expected, ListedObject, Start, TreeChange, TreeEntry, TreeRecord};

pub(super) const STAGE: &str = "WORKSPACE_MGR_TEST_STAGE";
const CASE: &str = "WORKSPACE_MGR_TEST_CASE";
const ENVIRONMENT: &str = "a Git environment variable is set";
const NO_ENTRY: &str = "no .git entry in the root";
const GIT_REFUSES: &str = "git does not start with this configuration";
const REPLACE_REFS: &str = "replace refs";
const READ_BY_COMMAND: &str = "configuration the command reads";
const UNREAD_INDEX: &str = "git has not read this index";
const UNLISTED: &str = "git does not list its configuration";

type Found<T> = std::result::Result<T, String>;

/// The repositories and files of one `Lab`, by name below one directory,
/// so that a child process finds what its parent built.
pub(super) struct Stage {
    pub(super) base: PathBuf,
    ids: BTreeMap<String, String>,
}

impl Stage {
    fn build(lab: &Lab) -> Self {
        let base = lab.directory.path().canonicalize().unwrap();
        let mut ids: BTreeMap<String, String> = lab
            .ids
            .iter()
            .map(|(name, id)| ((*name).to_owned(), id.clone()))
            .collect();
        let mut note = |name: &str, id: String| ids.insert(name.to_owned(), id);

        // Another repository: its `main` and one of its blobs are in no
        // other one.
        let other = init(&base.join("other"), lab.format);
        let tree = git_fed(&other, &["mktree"], b"");
        let commit = git_fed(&other, &["commit-tree", &tree, "-m", "elsewhere"], b"");
        git(&other, ["update-ref", "refs/heads/main", &commit]);
        note("other-main", commit);
        note("other-blob", write_blob(&other, b"only there\n"));

        let replaced = lab.copy("replaced");
        git(&replaced, ["replace", lab.id("third"), lab.id("second")]);
        let tree = format!("{}^{{tree}}", lab.id("second"));
        note("second-tree", git(&lab.repo, ["rev-parse", &tree]));

        let bare = base.join("bare");
        let clone = ["clone", "-q", "--bare", text(&lab.repo.root), text(&bare)];
        with_ref_files(&GitRepo::at(&base), &clone);

        // Git for macOS writes the setting into each new repository, and
        // there it would hide the one of the user.
        let composed = lab.copy("composed");
        let branch = "refs/heads/\u{e4}";
        git(&composed, ["update-ref", branch, lab.id("first")]);
        composed
            .run_unchecked(["config", "--unset", "core.precomposeunicode"])
            .unwrap();

        let unreplaced = "[core]\n\tuseReplaceRefs = false\n";
        let write = |name: &str, content: &str| {
            let path = base.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write("unreplaced.config", unreplaced);
        let including = lab.copy("including");
        let included = base.join("unreplaced.config");
        git(&including, ["config", "include.path", text(&included)]);

        // Both cut the history above `third`.
        write("grafts", &format!("{}\n", lab.id("third")));
        write("shallow", &format!("{}\n", lab.id("third")));
        fs::create_dir(base.join("plain")).unwrap();
        fs::create_dir_all(base.join("home/empty")).unwrap();
        write("home/unreplaced/.gitconfig", unreplaced);
        write(
            "home/decomposed/.gitconfig",
            "[core]\n\tprecomposeUnicode = false\n",
        );
        write(
            "home/explicit/.gitconfig",
            "[safe]\n\tbareRepository = explicit\n",
        );
        write("home/broken/.gitconfig", "[core\n");
        write(
            "home/histogram/.gitconfig",
            "[diff]\n\talgorithm = histogram\n",
        );
        write("home/colour/.gitconfig", "[color]\n\tui = auto\n");
        write("home/log-date/.gitconfig", "[log]\n\tdate = iso\n");
        write("order", "legacy\nd\n");
        let order = format!("[diff]\n\torderFile = {}\n", text(&base.join("order")));
        write("home/order-file/.gitconfig", &order);
        write("home/tree-depth/.gitconfig", "[core]\n\tmaxTreeDepth = 2\n");
        write("damaged-index", "no index\n");
        #[cfg(unix)]
        super::ignore_sources::furnish(lab, &base);

        let listed: String = ids
            .iter()
            .map(|(name, id)| format!("{name} {id}\n"))
            .collect();
        write("ids", &listed);
        Self { base, ids }
    }

    fn load(base: &Path) -> Self {
        let ids = fs::read_to_string(base.join("ids"))
            .unwrap()
            .lines()
            .map(|line| line.split_once(' ').unwrap())
            .map(|(name, id)| (name.to_owned(), id.to_owned()))
            .collect();
        Self {
            base: base.to_owned(),
            ids,
        }
    }

    pub(super) fn id(&self, name: &str) -> String {
        self.ids[name].clone()
    }

    pub(super) fn path(&self, name: &str) -> String {
        text(&self.base.join(name)).to_owned()
    }

    pub(super) fn repo(&self, name: &str) -> GitRepo {
        GitRepo::at(self.base.join(name))
    }
}

pub(super) type Variables = fn(&Stage) -> Vec<(&'static str, String)>;

/// In the process the test runs alone in: builds a stage per object format
/// and runs the test again for each case, with the variables of the case
/// and nothing else that `git` reads from the environment or from the
/// user's files. In such a run: the stage and the name of the case.
fn staged(name: &str, cases: &[(&str, Variables)]) -> Option<(Stage, String)> {
    staged_in(module_path!(), name, cases)
}

/// [`staged`] for a test of another module.
pub(super) fn staged_in(
    module: &str,
    name: &str,
    cases: &[(&str, Variables)],
) -> Option<(Stage, String)> {
    if let Some(base) = std::env::var_os(STAGE) {
        let case = std::env::var(CASE).unwrap();
        return Some((Stage::load(Path::new(&base)), case));
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let stage = Stage::build(&lab);
        let environments: Vec<Vec<(&str, String)>> = cases
            .iter()
            .map(|(case, variables)| {
                let mut environment = variables(&stage);
                if !environment.iter().any(|(name, _)| *name == "HOME") {
                    environment.push(("HOME", stage.path("home/empty")));
                }
                if !environment
                    .iter()
                    .any(|(name, _)| *name == "XDG_CONFIG_HOME")
                {
                    environment.push(("XDG_CONFIG_HOME", stage.path("home/empty/none")));
                }
                environment.push((STAGE, stage.path("")));
                environment.push((CASE, (*case).to_owned()));
                environment
            })
            .collect();
        let borrowed: Vec<Vec<(&str, &str)>> = environments
            .iter()
            .map(|environment| {
                environment
                    .iter()
                    .map(|(name, value)| (*name, value.as_str()))
                    .collect()
            })
            .collect();
        let borrowed: Vec<&[(&str, &str)]> = borrowed.iter().map(Vec::as_slice).collect();
        assert!(!rerun_apart_marked(module, name, &borrowed, STAGE));
    }
    None
}

/// Who has to answer a query that reads objects through replace refs, and
/// one that does not.
#[derive(Clone, Copy)]
struct Who {
    replaced: Expect,
    stored: Expect,
}

impl Who {
    fn all(expect: Expect) -> Self {
        Self {
            replaced: expect,
            stored: expect,
        }
    }
}

/// With `alone`, the library is asked and has to answer: no `git` runs.
fn ask<T: PartialEq + Debug>(
    alone: bool,
    repo: &GitRepo,
    expect: Expect,
    query: impl Fn(&GitRepo) -> Result<T>,
) -> Found<T> {
    if !alone {
        return agree(repo, expect, query);
    }
    let (answer, taken) = routes(|| with_backend(Choice::Library, || query(repo)));
    assert!(
        !taken.is_empty() && taken.iter().all(|(_, route)| *route == Route::Library),
        "{taken:?}"
    );
    answer.map_err(|error| error.to_string())
}

/// One answer of every kind of query the library has a body for.
#[derive(Debug)]
struct Answers {
    valid: Found<bool>,
    kinds: Found<BTreeMap<String, Option<String>>>,
    blobs: Found<BTreeMap<String, Vec<u8>>>,
    stored: Found<(String, Vec<u8>)>,
    main: Found<Option<String>>,
    target: Found<Option<String>>,
    branch: Found<Option<String>>,
    entries: Found<BTreeMap<String, TreeEntry>>,
    files: Found<BTreeMap<String, Option<String>>>,
    listing: Found<Vec<TreeRecord>>,
    peeled: Found<Vec<Option<(String, String)>>>,
    descends: Found<bool>,
    base: Found<Option<String>>,
    directories: Found<(PathBuf, PathBuf)>,
    top: Found<PathBuf>,
}

fn every_query(alone: bool, repo: &GitRepo, id: &dyn Fn(&str) -> String, who: Who) -> Answers {
    let Who { replaced, stored } = who;
    let (first, second, third, side) = (id("first"), id("second"), id("third"), id("side"));
    let objects = [id("merge"), id("blob"), id("tree"), id("v2")];
    let blobs = [id("blob"), id("binary-blob")];
    let paths = owned(&["top.txt", "d/file.txt", "d", "absent", "link", "module"]);
    let under = owned(&["d/nested", "bin"]);
    Answers {
        // A name is judged without a repository, whatever the environment.
        valid: ask(alone, repo, Expect::Library, |repo| {
            repo.is_valid_branch("feature/x")
        }),
        kinds: ask(alone, repo, replaced, |repo| repo.object_types(&objects)),
        blobs: ask(alone, repo, replaced, |repo| repo.read_blobs(&blobs)),
        stored: ask(alone, repo, stored, |repo| repo.unreplaced_object(&third)),
        main: ask(alone, repo, replaced, |repo| {
            repo.optional_oid("refs/heads/main")
        }),
        target: ask(alone, repo, replaced, |repo| {
            repo.symbolic_target("refs/heads/sym2")
        }),
        branch: ask(alone, repo, replaced, GitRepo::current_branch),
        entries: ask(alone, repo, replaced, |repo| {
            repo.tree_entries("refs/heads/main", &paths)
        }),
        files: ask(alone, repo, replaced, |repo| {
            repo.blob_ids("refs/heads/main", &paths)
        }),
        listing: ask(alone, repo, replaced, |repo| {
            repo.list_tree("refs/heads/main", &under, true, false)
        }),
        peeled: ask(alone, repo, replaced, |repo| {
            repo.peel(std::slice::from_ref(&third), true)
        }),
        descends: ask(alone, repo, replaced, |repo| {
            repo.is_ancestor(&second, &third)
        }),
        base: ask(alone, repo, replaced, |repo| repo.merge_base(&third, &side)),
        directories: ask(alone, repo, stored, |repo| {
            Ok((repo.git_dir()?, repo.common_dir()?))
        }),
        top: ask(alone, repo, stored, |repo| {
            GitRepo::discover(&repo.root).map(|found| found.root)
        })
        .inspect(|_| assert!(!first.is_empty())),
    }
}

fn compared(stage: &Stage, repo: &str, who: Who) -> Answers {
    every_query(false, &stage.repo(repo), &|name| stage.id(name), who)
}

/// Who has to answer a query that compares trees or walks a history, by
/// the command `git` runs for it.
#[derive(Clone, Copy)]
struct Walkers {
    diff_tree: Expect,
    diff: Expect,
    rev_list: Expect,
    log: Expect,
}

impl Walkers {
    fn all(expect: Expect) -> Self {
        Self {
            diff_tree: expect,
            diff: expect,
            rev_list: expect,
            log: expect,
        }
    }
}

/// How a query is asked: of both backends, which have to agree; of the
/// library, which has to answer; or of `git`.
#[derive(Clone, Copy)]
enum Asking {
    Both,
    Library,
    Git,
}

impl Asking {
    fn ask<T: PartialEq + Debug>(
        self,
        repo: &GitRepo,
        expect: Expect,
        query: impl Fn(&GitRepo) -> Result<T>,
    ) -> Found<T> {
        match self {
            Self::Both => agree(repo, expect, query),
            Self::Library => ask(true, repo, expect, query),
            Self::Git => {
                with_backend(Choice::Subprocess, || query(repo)).map_err(|error| error.to_string())
            }
        }
    }
}

type Records = Found<Vec<TreeChange>>;

/// One answer of every query that compares trees or walks a history, in
/// the forms the callers ask them.
#[derive(Debug)]
struct Walks {
    changes: Records,
    texts: Records,
    capitals: Records,
    leaves: Records,
    paths: Found<Vec<String>>,
    published: Found<Vec<ListedObject>>,
    projected: Found<Vec<ListedObject>>,
    history: Found<Vec<(String, Vec<TreeChange>)>>,
}

const WALKS: usize = 8;
const PATHS: usize = 1;
const TEXTS: Changed<'static> = Changed::Ending(&[".txt"]);

fn every_walk(asking: Asking, repo: &GitRepo, id: &dyn Fn(&str) -> String, who: Walkers) -> Walks {
    let (first, second, third, merge) = (id("first"), id("second"), id("third"), id("merge"));
    let tree = id("tree");
    let compare = |old: &str, new: &str, keep: Changed<'_>| {
        asking.ask(repo, who.diff_tree, |repo| {
            repo.tree_changes(old, new, keep)
        })
    };
    let base = [Start::Commit(&first), Start::TreeOf(&first)];
    let beside = [
        Start::TreeOf(&second),
        Start::Commit(&first),
        Start::TreeOf(&first),
    ];
    Walks {
        changes: compare(&second, &third, Changed::All),
        texts: compare(&first, &merge, TEXTS),
        capitals: compare(&first, &merge, Changed::Ending(&[".TXT"])),
        leaves: compare(&first, &merge, Changed::Named("leaf.txt")),
        // From the second commit on, where the submodule of the fixture
        // stays as it is.
        paths: asking.ask(repo, who.diff, |repo| repo.changed_paths(&second, &merge)),
        published: asking.ask(repo, who.rev_list, |repo| {
            repo.new_objects(&[Start::Commit(&merge)], &base)
        }),
        projected: asking.ask(repo, who.rev_list, |repo| {
            repo.new_objects(&[Start::Tree(&tree)], &beside)
        }),
        history: asking.ask(repo, who.log, |repo| {
            repo.history_commits(&merge, &first, TEXTS)
        }),
    }
}

/// `git` makes the first comparison of trees in a process, whoever is
/// asked; where the library is not asked at all this changes nothing.
fn prime(repo: &GitRepo, empty: &str) {
    let first = with_backend(Choice::Library, || {
        repo.tree_changes(empty, empty, Changed::All)
    });
    drop(first);
}

fn walked(stage: &Stage, repo: &str, who: Walkers) -> Walks {
    let repo = stage.repo(repo);
    prime(&repo, &stage.id("empty-tree"));
    every_walk(Asking::Both, &repo, &|name| stage.id(name), who)
}

fn told(records: &[TreeChange]) -> Vec<String> {
    let told = |record: &TreeChange| format!("{} {}", record.status, record.path);
    records.iter().map(told).collect()
}

/// What the loose repository answers about its trees and its history when
/// nothing interferes.
fn assert_undisturbed_walks(id: &dyn Fn(&str) -> String, walks: &Walks) {
    let at = format!("{walks:?}");
    let changes = walks.changes.as_ref().unwrap();
    assert_eq!(told(changes), ["A legacy/legacy.txt"], "{at}");
    let texts = told(walks.texts.as_ref().unwrap());
    assert_eq!(texts.len(), 8, "{at}");
    assert!(texts.iter().all(|text| text.starts_with("A ")), "{at}");
    assert!(texts.contains(&"A d/star*.txt".to_owned()), "{at}");
    assert_eq!(walks.capitals, Ok(Vec::new()), "{at}");
    let leaves = told(walks.leaves.as_ref().unwrap());
    assert_eq!(leaves, ["A d/nested/deep/leaf.txt"], "{at}");
    let paths = walks.paths.as_ref().unwrap();
    assert_eq!(paths.len(), PATHS, "{at}: {paths:?}");
    assert!(paths.is_sorted() && paths.contains(&"legacy/legacy.txt".to_owned()));
    let published = walks.published.as_ref().unwrap();
    let mut commits: Vec<&str> = published
        .iter()
        .filter(|object| object.name.is_none())
        .map(|object| object.oid.as_str())
        .collect();
    assert_eq!(commits[0], id("merge"), "{at}");
    commits.sort_unstable();
    let mut range = ["merge", "third", "side", "second"].map(id);
    range.sort_unstable();
    assert_eq!(commits, range, "{at}");
    assert_eq!(published[4].name.as_deref(), Some(""), "{at}");
    let listed = |oid: String, name: &str| ListedObject {
        oid,
        name: Some(name.to_owned()),
    };
    let below = vec![listed(id("tree"), ""), listed(id("legacy-tree"), "legacy")];
    assert_eq!(walks.projected.as_ref(), Ok(&below), "{at}");
    let history = walks.history.as_ref().unwrap();
    assert_eq!(history.len(), 4, "{at}");
    assert_eq!(history[3], (id("merge"), Vec::new()), "{at}");
}

/// What the loose repository answers when nothing interferes.
fn assert_undisturbed(stage: &Stage, answers: &Answers) {
    let at = format!("{answers:?}");
    assert_eq!(answers.valid, Ok(true), "{at}");
    let kinds = answers.kinds.as_ref().unwrap();
    assert_eq!(kinds[&stage.id("merge")].as_deref(), Some("commit"), "{at}");
    assert_eq!(kinds[&stage.id("v2")].as_deref(), Some("tag"), "{at}");
    let blobs = answers.blobs.as_ref().unwrap();
    assert_eq!(blobs[&stage.id("blob")], b"content\n", "{at}");
    assert_eq!(answers.stored.as_ref().unwrap().0, "commit", "{at}");
    assert_eq!(answers.main, Ok(Some(stage.id("merge"))), "{at}");
    assert_eq!(
        answers.target,
        Ok(Some("refs/heads/main".to_owned())),
        "{at}"
    );
    assert_eq!(answers.branch, Ok(Some("main".to_owned())), "{at}");
    let entries = answers.entries.as_ref().unwrap();
    assert_eq!(entries.len(), 5, "{at}");
    assert_eq!(entries["d"].kind, "tree", "{at}");
    let files = answers.files.as_ref().unwrap();
    assert_eq!(files["top.txt"], Some(stage.id("blob")), "{at}");
    assert_eq!(files["absent"], None, "{at}");
    assert_eq!(answers.listing.as_ref().unwrap().len(), 6, "{at}");
    let tree = (stage.id("tree"), "tree".to_owned());
    assert_eq!(answers.peeled, Ok(vec![Some(tree)]), "{at}");
    assert_eq!(answers.descends, Ok(true), "{at}");
    assert_eq!(answers.base, Ok(Some(stage.id("first"))), "{at}");
    let store = stage.base.join("loose/.git");
    assert_eq!(answers.directories, Ok((store.clone(), store)), "{at}");
    assert_eq!(answers.top, Ok(stage.base.join("loose")), "{at}");
}

fn git_for_the_environment() -> Who {
    assert_eq!(library::environment(), Some(ENVIRONMENT));
    Who::all(Expect::Git(ENVIRONMENT))
}

fn git_for_the_environment_walks() -> Walkers {
    assert_eq!(library::environment(), Some(ENVIRONMENT));
    Walkers::all(Expect::Git(ENVIRONMENT))
}

#[test]
fn variables_that_place_the_repository_are_git_s_to_read() {
    if !alone!() {
        return;
    }
    let name = "variables_that_place_the_repository_are_git_s_to_read";
    let cases: [(&str, Variables); 9] = [
        ("dir", |stage| vec![("GIT_DIR", stage.path("other/.git"))]),
        ("dir-and-tree", |stage| {
            vec![
                ("GIT_DIR", stage.path("other/.git")),
                ("GIT_WORK_TREE", stage.path("plain")),
            ]
        }),
        ("tree", |stage| vec![("GIT_WORK_TREE", stage.path("plain"))]),
        ("common", |stage| {
            vec![("GIT_COMMON_DIR", stage.path("other/.git"))]
        }),
        ("ceiling", |stage| {
            vec![("GIT_CEILING_DIRECTORIES", stage.path("loose"))]
        }),
        ("ceiling-above", |stage| {
            vec![("GIT_CEILING_DIRECTORIES", stage.path(""))]
        }),
        ("index", |stage| {
            vec![("GIT_INDEX_FILE", stage.path("plain/index"))]
        }),
        ("namespace", |_| vec![("GIT_NAMESPACE", "space".to_owned())]),
        ("unknown", |_| vec![("GIT_SOMETHING_NEW", "1".to_owned())]),
    ];
    let Some((stage, case)) = staged(name, &cases) else {
        return;
    };
    let answers = compared(&stage, "loose", git_for_the_environment());
    let walks = walked(&stage, "loose", git_for_the_environment_walks());
    let elsewhere = Ok(Some(stage.id("other-main")));
    match case.as_str() {
        // The refs are those of the repository the variable names, and
        // the objects of this one are not there.
        "dir" | "dir-and-tree" => {
            assert_eq!(answers.main, elsewhere, "{case}");
            walks.changes.unwrap_err();
            walks.published.unwrap_err();
            walks.history.unwrap_err();
        }
        // Whether Git reads this one without `GIT_DIR` is Git's matter.
        "common" => {}
        "tree" => assert_eq!(answers.main, Ok(Some(stage.id("merge"))), "{case}"),
        _ => {
            assert_undisturbed(&stage, &answers);
            assert_undisturbed_walks(&|name| stage.id(name), &walks);
        }
    }
}

#[test]
fn variables_that_place_the_objects_are_git_s_to_read() {
    if !alone!() {
        return;
    }
    let name = "variables_that_place_the_objects_are_git_s_to_read";
    let cases: [(&str, Variables); 2] = [
        ("objects", |stage| {
            vec![("GIT_OBJECT_DIRECTORY", stage.path("other/.git/objects"))]
        }),
        ("alternates", |stage| {
            let objects = stage.path("other/.git/objects");
            vec![("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects)]
        }),
    ];
    let Some((stage, case)) = staged(name, &cases) else {
        return;
    };
    let who = git_for_the_environment();
    let answers = compared(&stage, "loose", who);
    let blob = [stage.id("other-blob")];
    // In the repository itself there is no such object.
    let there = agree(&stage.repo("loose"), who.replaced, |repo| {
        repo.object_types(&blob)
    });
    let kind = there.unwrap().remove(&blob[0]).unwrap();
    assert_eq!(kind.as_deref(), Some("blob"), "{case}");
    let read = agree(&stage.repo("loose"), who.replaced, |repo| {
        repo.blob_text(&blob[0])
    });
    assert_eq!(read.as_deref(), Ok("only there\n"), "{case}");
    let walks = walked(&stage, "loose", git_for_the_environment_walks());
    if case == "alternates" {
        assert_undisturbed(&stage, &answers);
        assert_undisturbed_walks(&|name| stage.id(name), &walks);
    } else {
        walks.changes.unwrap_err();
        walks.paths.unwrap_err();
        walks.projected.unwrap_err();
        walks.history.unwrap_err();
        // The refs stay; the objects they name are in the other directory.
        assert_eq!(answers.main, Ok(Some(stage.id("merge"))));
        let kinds = answers.kinds.unwrap();
        assert!(kinds.values().all(Option::is_none), "{kinds:?}");
        answers.blobs.unwrap_err();
    }
}

/// `third` stands replaced by `second` unless the configuration, wherever
/// it comes from, turns replace refs off.
fn assert_replacement(stage: &Stage, answers: &Answers, replaced: bool) {
    let tree = if replaced { "second-tree" } else { "tree" };
    let tree = (stage.id(tree), "tree".to_owned());
    assert_eq!(answers.peeled, Ok(vec![Some(tree)]), "{answers:?}");
    assert_eq!(answers.descends, Ok(!replaced), "{answers:?}");
}

/// [`assert_replacement`] for the comparisons and the walks: `third`
/// read as `second` has its tree and is its own parent's twin.
fn assert_replaced_walks(stage: &Stage, who: Walkers, replaced: bool) {
    let walks = walked(stage, "replaced", who);
    if replaced {
        assert_eq!(walks.changes, Ok(Vec::new()), "{walks:?}");
    } else {
        assert_undisturbed_walks(&|name| stage.id(name), &walks);
    }
}

#[test]
fn configuration_from_the_environment_is_git_s_to_read() {
    if !alone!() {
        return;
    }
    let name = "configuration_from_the_environment_is_git_s_to_read";
    let cases: [(&str, Variables); 8] = [
        ("count", |_| {
            vec![
                ("GIT_CONFIG_COUNT", "1".to_owned()),
                ("GIT_CONFIG_KEY_0", "core.useReplaceRefs".to_owned()),
                ("GIT_CONFIG_VALUE_0", "false".to_owned()),
            ]
        }),
        ("parameters", |_| {
            let setting = "'core.useReplaceRefs=false'".to_owned();
            vec![("GIT_CONFIG_PARAMETERS", setting)]
        }),
        ("global", |stage| {
            vec![("GIT_CONFIG_GLOBAL", stage.path("unreplaced.config"))]
        }),
        ("system", |stage| {
            vec![("GIT_CONFIG_SYSTEM", stage.path("unreplaced.config"))]
        }),
        ("no-replace", |_| {
            vec![("GIT_NO_REPLACE_OBJECTS", "1".to_owned())]
        }),
        ("replace-base", |_| {
            vec![("GIT_REPLACE_REF_BASE", "refs/elsewhere/".to_owned())]
        }),
        ("no-system", |_| {
            vec![("GIT_CONFIG_NOSYSTEM", "1".to_owned())]
        }),
        ("no-system-plain", |_| {
            vec![("GIT_CONFIG_NOSYSTEM", "1".to_owned())]
        }),
    ];
    let Some((stage, case)) = staged(name, &cases) else {
        return;
    };
    let who = git_for_the_environment();
    let walkers = git_for_the_environment_walks();
    match case.as_str() {
        "no-system-plain" => {
            assert_undisturbed(&stage, &compared(&stage, "loose", who));
            let walks = walked(&stage, "loose", walkers);
            assert_undisturbed_walks(&|name| stage.id(name), &walks);
        }
        "no-system" => {
            assert_replacement(&stage, &compared(&stage, "replaced", who), true);
            assert_replaced_walks(&stage, walkers, true);
        }
        _ => {
            assert_replacement(&stage, &compared(&stage, "replaced", who), false);
            assert_replaced_walks(&stage, walkers, false);
        }
    }
}

#[test]
fn files_that_cut_the_history_are_git_s_to_read() {
    if !alone!() {
        return;
    }
    let name = "files_that_cut_the_history_are_git_s_to_read";
    let cases: [(&str, Variables); 2] = [
        ("grafts", |stage| {
            vec![("GIT_GRAFT_FILE", stage.path("grafts"))]
        }),
        ("shallow", |stage| {
            vec![("GIT_SHALLOW_FILE", stage.path("shallow"))]
        }),
    ];
    let Some((stage, _)) = staged(name, &cases) else {
        return;
    };
    let answers = compared(&stage, "loose", git_for_the_environment());
    // `third` has no parent any more.
    assert_eq!(answers.descends, Ok(false), "{answers:?}");
    assert_eq!(answers.main, Ok(Some(stage.id("merge"))));
    // So `second` is in no range above `first`, and `third` is a root.
    let walks = walked(&stage, "loose", git_for_the_environment_walks());
    let published = walks.published.unwrap();
    let commits = published.iter().filter(|object| object.name.is_none());
    assert_eq!(commits.count(), 3, "{published:?}");
    let history = walks.history.unwrap();
    assert!(
        history
            .iter()
            .all(|(commit, _)| *commit != stage.id("second")),
        "{history:?}"
    );
    assert_eq!(walks.changes.map(|changes| changes.len()), Ok(1));
}

#[test]
fn variables_that_change_no_read_keep_the_library() {
    if !alone!() {
        return;
    }
    let name = "variables_that_change_no_read_keep_the_library";
    let cases: [(&str, Variables); 6] = [
        ("trace", |_| vec![("GIT_TRACE", "1".to_owned())]),
        ("trace-file", |stage| {
            vec![("GIT_TRACE2_EVENT", stage.path("plain/trace"))]
        }),
        ("identity", |_| {
            vec![
                ("GIT_AUTHOR_NAME", "Somebody".to_owned()),
                ("GIT_COMMITTER_NAME", "Somebody".to_owned()),
            ]
        }),
        ("prompt", |_| vec![("GIT_TERMINAL_PROMPT", "0".to_owned())]),
        ("hash", |_| vec![("GIT_DEFAULT_HASH", "sha256".to_owned())]),
        ("ref-format", |_| {
            vec![("GIT_DEFAULT_REF_FORMAT", "files".to_owned())]
        }),
    ];
    let Some((stage, _)) = staged(name, &cases) else {
        return;
    };
    assert_eq!(library::environment(), None);
    let answers = compared(&stage, "loose", Who::all(Expect::Library));
    assert_undisturbed(&stage, &answers);
    let walks = walked(&stage, "loose", Walkers::all(Expect::Library));
    assert_undisturbed_walks(&|name| stage.id(name), &walks);
}

/// Variables `git` reads for a comparison. No `git` this program starts
/// sees the four that change what a pathspec selects, so the answers are
/// the plain ones; the library stands back all the same.
#[test]
fn variables_that_change_a_comparison_are_git_s_to_read() {
    if !alone!() {
        return;
    }
    let name = "variables_that_change_a_comparison_are_git_s_to_read";
    let cases: [(&str, Variables); 7] = [
        ("literal", |_| {
            vec![("GIT_LITERAL_PATHSPECS", "1".to_owned())]
        }),
        ("glob", |_| vec![("GIT_GLOB_PATHSPECS", "1".to_owned())]),
        ("noglob", |_| vec![("GIT_NOGLOB_PATHSPECS", "1".to_owned())]),
        ("icase", |_| vec![("GIT_ICASE_PATHSPECS", "1".to_owned())]),
        ("diff-opts", |_| {
            vec![("GIT_DIFF_OPTS", "--unified=9".to_owned())]
        }),
        ("external-diff", |_| {
            vec![("GIT_EXTERNAL_DIFF", "false".to_owned())]
        }),
        ("damaged-index", |stage| {
            vec![("GIT_INDEX_FILE", stage.path("damaged-index"))]
        }),
    ];
    let Some((stage, case)) = staged(name, &cases) else {
        return;
    };
    let walks = walked(&stage, "loose", git_for_the_environment_walks());
    if case != "damaged-index" {
        assert_undisturbed_walks(&|name| stage.id(name), &walks);
        return;
    }
    // Only the comparison that reads the index fails.
    let at = format!("{walks:?}");
    for records in [&walks.changes, &walks.texts, &walks.leaves] {
        let refused = records.as_ref().unwrap_err();
        assert!(refused.contains("index file"), "{at}");
    }
    assert_eq!(walks.paths.map(|paths| paths.len()), Ok(PATHS), "{at}");
    assert_eq!(walks.history.map(|history| history.len()), Ok(4), "{at}");
    assert_eq!(walks.projected.map(|objects| objects.len()), Ok(2), "{at}");
}

/// Settings of a user for the commands behind the comparisons and the
/// walks: the library reads none of them, so a command that reads one is
/// `git`'s, and a command that does not stays with the library.
#[test]
fn a_user_s_settings_for_a_command_send_only_that_command_to_git() {
    if !alone!() {
        return;
    }
    let name = "a_user_s_settings_for_a_command_send_only_that_command_to_git";
    let cases: [(&str, Variables); 5] = [
        ("histogram", |stage| {
            vec![("HOME", stage.path("home/histogram"))]
        }),
        ("colour", |stage| vec![("HOME", stage.path("home/colour"))]),
        ("log-date", |stage| {
            vec![("HOME", stage.path("home/log-date"))]
        }),
        ("order-file", |stage| {
            vec![("HOME", stage.path("home/order-file"))]
        }),
        ("tree-depth", |stage| {
            vec![("HOME", stage.path("home/tree-depth"))]
        }),
    ];
    let Some((stage, case)) = staged(name, &cases) else {
        return;
    };
    assert_eq!(library::environment(), None);
    let (library, git) = (Expect::Library, Expect::Git(READ_BY_COMMAND));
    let who = match case.as_str() {
        "histogram" | "order-file" => Walkers {
            diff_tree: git,
            diff: git,
            rev_list: library,
            log: git,
        },
        "colour" => Walkers::all(library),
        "log-date" => Walkers {
            log: git,
            ..Walkers::all(library)
        },
        "tree-depth" => Walkers::all(git),
        other => panic!("{other}"),
    };
    let walks = walked(&stage, "loose", who);
    let at = format!("{case}: {walks:?}");
    match case.as_str() {
        // `git log` prints the records in the order of the file, with
        // what the file does not name last; `git diff-tree` does not.
        "order-file" => {
            let texts = told(&walks.texts.unwrap());
            assert_eq!(texts.len(), 8, "{at}");
            assert_eq!(texts[0], "A d.txt", "{at}");
            let history = walks.history.unwrap();
            assert_eq!(history.len(), 4, "{at}");
            assert_eq!(told(&history[0].1).last().unwrap(), "A d.txt", "{at}");
            assert_eq!(walks.paths.map(|paths| paths.len()), Ok(PATHS), "{at}");
            assert_eq!(walks.projected.map(|objects| objects.len()), Ok(2), "{at}");
        }
        // `git` refuses the trees below the second level, if it knows
        // the key.
        "tree-depth" if git_at_least(2, 43) => {
            let refused = walks.texts.unwrap_err();
            assert!(
                refused.contains("exceeded maximum allowed tree depth"),
                "{at}"
            );
            walks.published.unwrap_err();
            walks.history.unwrap_err();
            assert_eq!(walks.paths.map(|paths| paths.len()), Ok(PATHS));
        }
        _ => assert_undisturbed_walks(&|name| stage.id(name), &walks),
    }
}

/// No variable here: `git` finds these files by itself, and the library
/// never looks. Each is covered by something the library sees in the
/// repository or in the question.
#[test]
fn configuration_outside_the_repository_is_git_s_to_read() {
    if !alone!() {
        return;
    }
    let name = "configuration_outside_the_repository_is_git_s_to_read";
    let cases: [(&str, Variables); 5] = [
        ("none", |_| Vec::new()),
        ("unreplaced", |stage| {
            vec![("HOME", stage.path("home/unreplaced"))]
        }),
        ("decomposed", |stage| {
            vec![("HOME", stage.path("home/decomposed"))]
        }),
        ("explicit", |stage| {
            vec![("HOME", stage.path("home/explicit"))]
        }),
        ("included", |_| Vec::new()),
    ];
    let Some((stage, case)) = staged(name, &cases) else {
        return;
    };
    assert_eq!(library::environment(), None);
    let replace_refs = Who {
        replaced: Expect::Git(REPLACE_REFS),
        stored: Expect::Library,
    };
    let replaced_walks = Walkers::all(Expect::Git(REPLACE_REFS));
    match case.as_str() {
        "none" => {
            let who = Who::all(Expect::Library);
            assert_undisturbed(&stage, &compared(&stage, "loose", who));
            let walks = walked(&stage, "loose", Walkers::all(Expect::Library));
            assert_undisturbed_walks(&|name| stage.id(name), &walks);
            assert_replacement(&stage, &compared(&stage, "replaced", replace_refs), true);
            assert_replaced_walks(&stage, replaced_walks, true);
        }
        "unreplaced" => {
            assert_replacement(&stage, &compared(&stage, "replaced", replace_refs), false);
            assert_replaced_walks(&stage, replaced_walks, false);
        }
        "decomposed" => {
            let repo = stage.repo("composed");
            let doubt = Expect::Git("argument is not precomposed");
            // Whether Git finds the ref is the file system's matter.
            let _ = agree(&repo, doubt, |repo| {
                repo.optional_oid("refs/heads/a\u{308}")
            });
            let stored = agree(&repo, Expect::Library, |repo| {
                repo.optional_oid("refs/heads/\u{e4}")
            });
            assert_eq!(stored, Ok(Some(stage.id("first"))));
        }
        "explicit" => {
            let answers = compared(&stage, "bare", Who::all(Expect::Git(NO_ENTRY)));
            // Git before 2.38 does not know the setting and answers.
            let walks = walked(&stage, "bare", Walkers::all(Expect::Git(NO_ENTRY)));
            if let Err(refused) = answers.main {
                assert!(refused.contains("safe.bareRepository"), "{refused}");
                answers.kinds.unwrap_err();
                answers.directories.unwrap_err();
                walks.paths.unwrap_err();
                walks.history.unwrap_err();
            }
        }
        "included" => {
            let who = Who::all(Expect::Git("config include"));
            let answers = compared(&stage, "including", who);
            assert_eq!(answers.main, Ok(Some(stage.id("merge"))));
            let walks = walked(
                &stage,
                "including",
                Walkers::all(Expect::Git("config include")),
            );
            assert_undisturbed_walks(&|name| stage.id(name), &walks);
        }
        other => panic!("{other}"),
    }
}

// With a file Git cannot parse in its user's configuration every `git`
// fails. The library does not read that file, and asks Git whether it
// starts before it answers. A name is judged without a repository: that is
// the recorded difference between the backends.
#[test]
fn a_user_configuration_git_cannot_parse_stops_every_read() {
    if !alone!() {
        return;
    }
    let name = "a_user_configuration_git_cannot_parse_stops_every_read";
    let cases: [(&str, Variables); 1] =
        [("broken", |stage| vec![("HOME", stage.path("home/broken"))])];
    let Some((stage, _)) = staged(name, &cases) else {
        return;
    };
    let repo = stage.repo("loose");
    let refused = Expect::Git(GIT_REFUSES);
    let (merge, blob) = (stage.id("merge"), stage.id("blob"));
    let ids = [merge.clone(), blob.clone()];
    let none: Vec<String> = Vec::new();
    let main = "refs/heads/main";
    agree(&repo, refused, |repo| repo.optional_oid(main)).unwrap_err();
    agree(&repo, refused, GitRepo::current_branch).unwrap_err();
    agree(&repo, refused, |repo| repo.object_types(&ids)).unwrap_err();
    agree(&repo, refused, |repo| repo.read_blobs(&ids[1..])).unwrap_err();
    agree(&repo, refused, |repo| repo.unreplaced_object(&blob)).unwrap_err();
    agree(&repo, refused, |repo| repo.is_ancestor(&merge, &merge)).unwrap_err();
    agree(&repo, refused, |repo| {
        repo.list_tree(main, &none, false, false)
    })
    .unwrap_err();
    agree(&repo, refused, GitRepo::common_dir).unwrap_err();
    let top = |repo: &GitRepo| GitRepo::discover(&repo.root).map(|found| found.root);
    agree(&repo, refused, top).unwrap_err();
    // A query the library leaves to Git fails as Git does.
    let doubt = Expect::Git("the library does not find the ref");
    agree(&repo, doubt, |repo| repo.optional_oid("refs/heads/absent")).unwrap_err();
    // The comparisons and the walks are answered from `git`'s listing of
    // its configuration, which it cannot make.
    let walks = walked(&stage, "loose", Walkers::all(Expect::Git(UNLISTED)));
    walks.changes.unwrap_err();
    walks.texts.unwrap_err();
    walks.paths.unwrap_err();
    walks.published.unwrap_err();
    walks.projected.unwrap_err();
    walks.history.unwrap_err();
    let valid = |repo: &GitRepo| repo.is_valid_branch("feature/x");
    with_backend(Choice::Subprocess, || valid(&repo)).unwrap_err();
    let (answer, taken) = routes(|| with_backend(Choice::Library, || valid(&repo)));
    assert!(answer.unwrap());
    assert_eq!(taken, [(Helper::NameValidation, Route::Library)]);
}

fn lines(path: &Path) -> usize {
    fs::read(path).map_or(0, |content| content.split(|byte| *byte == b'\n').count())
}

/// Git records every process it starts in the trace file, whoever started
/// it; the second run also puts a `git` first on `PATH` that records its
/// own start, for a `git` that would not trace.
#[cfg(unix)]
#[test]
fn the_library_starts_no_git_process() {
    use std::os::unix::fs::PermissionsExt;

    const TRACE: &str = "GIT_TRACE2_EVENT";
    const STARTS: &str = "WORKSPACE_MGR_TEST_STARTS";
    let name = "the_library_starts_no_git_process";
    let Some(starts) = std::env::var_os(STARTS).map(PathBuf::from) else {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let shims = base.join("shims");
        fs::create_dir(&shims).unwrap();
        let quote = |path: &Path| format!("'{}'", text(path).replace('\'', "'\\''"));
        let (starts, shim) = (base.join("starts"), shims.join("git"));
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> {}\nexec {} \"$@\"\n",
            quote(&starts),
            quote(&which::which("git").unwrap())
        );
        fs::write(&shim, script).unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let searched = std::env::var_os("PATH").unwrap();
        let searched = std::iter::once(shims).chain(std::env::split_paths(&searched));
        let searched = std::env::join_paths(searched).unwrap();
        let (plain, shimmed) = (base.join("trace-plain"), base.join("trace-shimmed"));
        let environments: [&[(&str, &str)]; 2] = [
            &[(TRACE, text(&plain)), (STARTS, text(&starts))],
            &[
                (TRACE, text(&shimmed)),
                (STARTS, text(&starts)),
                ("PATH", searched.to_str().unwrap()),
            ],
        ];
        assert!(!rerun_apart_with(module_path!(), name, &environments));
        // Both watches saw the Git processes that built the repositories.
        assert!(lines(&plain) > 1 && lines(&shimmed) > 1 && lines(&starts) > 1);
        return;
    };
    assert_eq!(library::environment(), None);
    let trace = PathBuf::from(std::env::var_os(TRACE).unwrap());
    for format in FORMATS {
        let lab = Lab::new(format);
        let shapes = lab.shapes();
        let mut asked = 0;
        for shape in &shapes {
            if !["loose", "packed", "loose-over-packed", "alternates"].contains(&shape.name) {
                continue;
            }
            // Git is asked once whether it starts in the repository, and
            // not again while its configuration files stay as they are.
            let who = Who::all(Expect::Library);
            let unasked = (lines(&trace), lines(&starts));
            let first = with_backend(Choice::Library, || shape.repo.current_branch());
            assert_eq!(first.unwrap().as_deref(), Some("main"));
            let before = (lines(&trace), lines(&starts));
            assert!(before.0 > unasked.0, "{}", shape.name);
            assert!(before.0 > 1);
            let answers = every_query(true, &shape.repo, &|name| lab.id(name).to_owned(), who);
            assert_eq!((lines(&trace), lines(&starts)), before, "{}", shape.name);
            assert_eq!(answers.base, Ok(Some(lab.id("first").to_owned())));
            let kinds = answers.kinds.unwrap();
            assert_eq!(kinds[lab.id("merge")].as_deref(), Some("commit"));
            asked += 1;
        }
        assert_eq!(asked, 4);

        // The same for what the library reads from the listing of the
        // configuration and for what it writes: `git` lists once, and no
        // question or write after that starts it again.
        let repo = lab.copy("written");
        git(&repo, ["remote", "add", "o", "https://e.invalid/o"]);
        let unasked = begun(&trace);
        let filemode = |repo: &GitRepo| {
            let read = repo.config_read(ConfigForm::Bool, "core.filemode")?;
            Ok(read.stdout)
        };
        ask(true, &repo, Expect::Library, filemode).unwrap();
        let before = (begun(&trace), lines(&starts));
        assert!(before.0 > unasked, "{format}");
        let (second, third) = (lab.id("second").to_owned(), lab.id("third").to_owned());
        let turn = std::cell::Cell::new(false);
        type Step<'a> = &'a dyn Fn(&GitRepo) -> Result<String>;
        let steps: [(&str, Step<'_>); 7] = [
            ("config", &|repo| {
                let name = repo.config_read(ConfigForm::Text, "user.name")?;
                Ok(name.stdout)
            }),
            ("fetch url", &|repo| {
                Ok(repo.remote_urls("o", false, true)?.stdout)
            }),
            ("push url", &|repo| {
                Ok(repo.remote_urls("o", true, true)?.stdout)
            }),
            ("id", &|repo| {
                repo.hash_object("blob", b"not stored\n", false)
            }),
            ("object", &|repo| {
                repo.hash_object("blob", b"stored by the one asked\n", true)
            }),
            ("blob", &|repo| repo.write_blob(b"stored as a blob\n")),
            ("ref", &|repo| {
                let moved = if turn.replace(!turn.get()) {
                    &third
                } else {
                    &second
                };
                repo.update_ref("refs/heads/moved", moved, Expected::Any, Some("moved"))?;
                Ok(moved.clone())
            }),
        ];
        let mut answers = Vec::new();
        for (step, query) in steps {
            answers.push(ask(true, &repo, Expect::Library, query).unwrap());
            let after = (begun(&trace), lines(&starts));
            assert_eq!(after, before, "{format} {step}");
        }
        assert_eq!(answers[1], "https://e.invalid/o\n");
        assert_eq!(git(&repo, ["rev-parse", "refs/heads/moved"]), answers[6]);
        // By `git`, each is a process of its own.
        for (step, query) in steps {
            let before = begun(&trace);
            with_backend(Choice::Subprocess, || query(&repo)).unwrap();
            assert_eq!(begun(&trace) - before, 1, "{format} {step}");
        }

        // `git` makes the first comparison of trees, with one `diff-tree`
        // that reads the index. No comparison, listing or history after it
        // starts `git` again.
        let id = |name: &str| lab.id(name).to_owned();
        let empty = lab.id("empty-tree");
        let before = (begun(&trace), lines(&starts));
        let (first, taken) = routes(|| {
            with_backend(Choice::Library, || {
                repo.tree_changes(empty, empty, Changed::All)
            })
        });
        assert_eq!(first.unwrap(), []);
        let unread = Route::Subprocess(UNREAD_INDEX);
        assert_eq!(taken, [(Helper::TreeChanges, unread)], "{format}");
        assert_eq!(begun(&trace) - before.0, 1, "{format}");
        assert!(last_begun(&trace).contains("\"diff-tree\""), "{format}");
        let before = (begun(&trace), lines(&starts));
        assert!(before.1 == 0 || before.1 > 1);
        let walks = every_walk(Asking::Library, &repo, &id, Walkers::all(Expect::Library));
        assert_eq!((begun(&trace), lines(&starts)), before, "{format}");
        assert_undisturbed_walks(&id, &walks);
        let by_git = every_walk(Asking::Git, &repo, &id, Walkers::all(Expect::Library));
        assert_eq!(begun(&trace) - before.0, WALKS, "{format}");
        assert_undisturbed_walks(&id, &by_git);
    }
}

/// The line of the last `git` process the trace has seen begin.
fn last_begun(trace: &Path) -> String {
    let events = fs::read_to_string(trace).unwrap_or_default();
    let mut begun = events
        .lines()
        .filter(|line| line.contains("\"event\":\"start\""));
    begun.next_back().unwrap_or_default().to_owned()
}

/// The `git` processes the trace has seen begin.
fn begun(trace: &Path) -> usize {
    let events = fs::read_to_string(trace).unwrap_or_default();
    events
        .lines()
        .filter(|line| line.contains("\"event\":\"start\""))
        .count()
}
