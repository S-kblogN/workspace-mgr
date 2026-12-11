//! Where a checkout keeps its repository, and which directory is the top
//! level of a checkout.

use super::objects::{or_doubt, same, usable};
use super::*;

const NO_ENTRY: &str = "no .git entry in the root";
const UNOPENED: &str = "the library cannot open the repository";
const ODD_GIT_FILE: &str = "a .git file the library does not vouch for";
const ELSEWHERE: &str = "the work tree is not the root";
const ENVIRONMENT: &str = "a Git environment variable is set";

type Found<T> = std::result::Result<T, String>;

/// The Git directory and the common directory, each through both backends.
fn directories(repo: &GitRepo, expect: Expect) -> Found<(PathBuf, PathBuf)> {
    agree(repo, expect, |repo| {
        Ok((repo.git_dir()?, repo.common_dir()?))
    })
}

fn discover(path: &Path, expect: Expect) -> Found<PathBuf> {
    agree(&GitRepo::at(path), expect, |repo| {
        GitRepo::discover(&repo.root).map(|found| found.root)
    })
}

/// A temporary directory under its real path.
fn base() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let real = directory.path().canonicalize().unwrap();
    (directory, real)
}

/// A repository whose `main` has one commit.
fn seeded(root: &Path, format: &str) -> GitRepo {
    let repo = init(root, format);
    let tree = git_fed(&repo, &["mktree"], b"");
    let commit = git_fed(&repo, &["commit-tree", &tree, "-m", "only"], b"");
    git(&repo, ["update-ref", "refs/heads/main", &commit]);
    repo
}

fn linked(main: &GitRepo, root: &Path) -> GitRepo {
    let add = ["worktree", "add", "-q", "--no-checkout", "--detach"];
    main.run(add.into_iter().chain([text(root), "main"]))
        .unwrap();
    GitRepo::at(root)
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

fn both<T: Clone>(value: T) -> (T, T) {
    (value.clone(), value)
}

#[test]
fn main_and_linked_checkouts_name_their_directories() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_guard, base) = base();
        let route = Expect::Library;
        let main = seeded(&base.join("main"), format);
        let store = main.root.join(".git");
        assert_eq!(directories(&main, route), Ok(both(store.clone())));
        assert_eq!(discover(&main.root, route), Ok(main.root.clone()));

        let other = linked(&main, &base.join("other"));
        let own = store.join("worktrees/other");
        assert_eq!(directories(&other, route), Ok((own, store.clone())));
        assert_eq!(discover(&other.root, route), Ok(other.root.clone()));

        // Below the top level Git searches upwards.
        let below = main.root.join("a/b");
        fs::create_dir_all(&below).unwrap();
        let absent = or_doubt(route, NO_ENTRY);
        assert_eq!(discover(&below, absent), Ok(main.root.clone()));
        let found = directories(&GitRepo::at(&below), absent).unwrap();
        assert_eq!(found, (store.clone(), below.join("../../.git")));
        let below = other.root.join("a");
        fs::create_dir(&below).unwrap();
        assert_eq!(discover(&below, absent), Ok(other.root.clone()));

        // Inside the Git directory there is no work tree.
        let inside = GitRepo::at(&store);
        assert_eq!(directories(&inside, absent), Ok(both(store.join("."))));
        let error = discover(&store, absent).unwrap_err();
        let expected = format!("not inside a Git repository: {}", store.display());
        assert_eq!(error, expected);
    }
}

#[test]
fn a_separate_git_directory_is_named_by_its_real_path() {
    if !alone!() {
        return;
    }
    let (_guard, base) = base();
    let route = Expect::Library;
    let root = base.join("checkout");
    let store = base.join("store.git");
    fs::create_dir(&root).unwrap();
    let repo = GitRepo::at(&root);
    with_ref_files(
        &repo,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--separate-git-dir",
            text(&store),
        ],
    );
    assert_eq!(directories(&repo, route), Ok(both(store.clone())));
    assert_eq!(discover(&root, route), Ok(root.clone()));

    // Git resolves a path the file gives in another form.
    let odd = or_doubt(route, ODD_GIT_FILE);
    for pointer in [
        "gitdir: ../store.git\n".to_owned(),
        format!("gitdir: {}/\n", text(&store)),
        format!("gitdir: {}/checkout/../store.git\n", text(&base)),
        format!("gitdir: {}\n\n", text(&store)),
        format!("gitdir: {}", text(&store)),
        format!("gitdir: {}\r\n", text(&store)),
    ] {
        fs::write(root.join(".git"), &pointer).unwrap();
        let found = directories(&repo, odd);
        assert_eq!(found, Ok(both(store.clone())), "{pointer:?}");
        assert_eq!(discover(&root, route), Ok(root.clone()), "{pointer:?}");
    }
}

#[cfg(unix)]
#[test]
fn symbolic_links_on_the_way_are_resolved_as_git_resolves_them() {
    if !alone!() {
        return;
    }
    let (_guard, base) = base();
    let route = Expect::Library;
    let main = seeded(&base.join("main"), "sha1");
    let store = main.root.join(".git");
    let other = linked(&main, &base.join("other"));
    let own = store.join("worktrees/other");

    // A root that is a link keeps its name where `.git` is a directory.
    let alias = base.join("alias");
    symlink(&main.root, &alias);
    let through = GitRepo::at(&alias);
    assert_eq!(directories(&through, route), Ok(both(alias.join(".git"))));
    assert_eq!(discover(&alias, route), Ok(main.root.clone()));
    let alias = base.join("other-alias");
    symlink(&other.root, &alias);
    let through = GitRepo::at(&alias);
    let found = directories(&through, route);
    assert_eq!(found, Ok((own.clone(), store.clone())));
    assert_eq!(discover(&alias, route), Ok(other.root.clone()));

    // A `.git` file that names the directory through a link, or relative
    // to the checkout.
    let around = base.join("around");
    symlink(&base, &around);
    let odd = or_doubt(route, ODD_GIT_FILE);
    for pointer in [
        format!("gitdir: {}/main/.git/worktrees/other\n", text(&around)),
        "gitdir: ../main/.git/worktrees/other\n".to_owned(),
    ] {
        fs::write(other.root.join(".git"), &pointer).unwrap();
        let found = directories(&other, odd);
        assert_eq!(found, Ok((own.clone(), store.clone())), "{pointer:?}");
        assert_eq!(discover(&other.root, route), Ok(other.root.clone()));
    }

    // `.git` as a link to a directory.
    let moved = seeded(&base.join("moved"), "sha1");
    let kept = base.join("kept.git");
    fs::rename(moved.root.join(".git"), &kept).unwrap();
    symlink(&kept, &moved.root.join(".git"));
    let found = directories(&moved, route);
    assert_eq!(found, Ok(both(moved.root.join(".git"))));
    assert_eq!(discover(&moved.root, route), Ok(moved.root.clone()));

    // `.git` as a link to the directory of a linked checkout.
    let third = linked(&main, &base.join("third"));
    let own = store.join("worktrees/third");
    fs::remove_file(third.root.join(".git")).unwrap();
    symlink(&own, &third.root.join(".git"));
    let (found, taken) = same(&third, "link to a linked checkout", |repo| {
        Ok((repo.git_dir()?, repo.common_dir()?))
    });
    assert!(found.is_ok(), "{found:?}");
    assert!(!taken.contains(&Route::Library), "{taken:?}");
}

#[test]
fn a_checkout_git_places_or_refuses_is_left_to_git() {
    if !alone!() {
        return;
    }
    let (_guard, base) = base();
    let route = Expect::Library;

    let plain = base.join("plain");
    fs::create_dir(&plain).unwrap();
    let absent = or_doubt(route, NO_ENTRY);
    let error = discover(&plain, absent).unwrap_err();
    let expected = format!("not inside a Git repository: {}", plain.display());
    assert_eq!(error, expected);
    directories(&GitRepo::at(&plain), absent).unwrap_err();

    let elsewhere = seeded(&base.join("elsewhere"), "sha1");
    git(&elsewhere, ["config", "core.worktree", text(&plain)]);
    let moved = or_doubt(route, ELSEWHERE);
    let store = elsewhere.root.join(".git");
    assert_eq!(directories(&elsewhere, moved), Ok(both(store)));
    assert_eq!(discover(&elsewhere.root, moved), Ok(plain.clone()));

    // A checkout whose configuration calls it bare has no work tree.
    let called_bare = seeded(&base.join("called-bare"), "sha1");
    git(&called_bare, ["config", "core.bare", "true"]);
    let store = called_bare.root.join(".git");
    assert_eq!(directories(&called_bare, moved), Ok(both(store)));
    let error = discover(&called_bare.root, moved).unwrap_err();
    assert!(
        error.starts_with("not inside a Git repository: "),
        "{error}"
    );

    let bare = base.join("bare.git");
    let parent = GitRepo::at(&base);
    with_ref_files(
        &parent,
        &["init", "-q", "--bare", "-b", "main", text(&bare)],
    );
    let bare = GitRepo::at(bare);
    let found = directories(&bare, absent);
    if usable(&bare) {
        assert_eq!(found, Ok(both(bare.root.join("."))));
    }
    let error = discover(&bare.root, absent).unwrap_err();
    let expected = format!("not inside a Git repository: {}", bare.root.display());
    assert_eq!(error, expected);

    let broken = seeded(&base.join("broken"), "sha1");
    append(&broken, "[core\n");
    let unopened = or_doubt(route, UNOPENED);
    directories(&broken, unopened).unwrap_err();
    let error = discover(&broken.root, unopened).unwrap_err();
    let start = format!(
        "cannot open the Git repository at {}: ",
        broken.root.display()
    );
    assert!(error.starts_with(&start), "{error}");

    let main = seeded(&base.join("main"), "sha1");
    let orphan = linked(&main, &base.join("orphan"));
    fs::remove_dir_all(&main.root).unwrap();
    directories(&orphan, unopened).unwrap_err();
    let error = discover(&orphan.root, unopened).unwrap_err();
    let expected = format!("not inside a Git repository: {}", orphan.root.display());
    assert_eq!(error, expected);

    // Absent with a Git that has no reftable backend.
    let reftable = base.join("reftable");
    fs::create_dir(&reftable).unwrap();
    let reftable = GitRepo::at(reftable);
    let init = ["init", "-q", "-b", "main", "--ref-format=reftable"];
    if reftable.run_unchecked(init).unwrap().success() {
        let extension = or_doubt(route, "repository extension");
        let store = reftable.root.join(".git");
        assert_eq!(directories(&reftable, extension), Ok(both(store)));
        let found = discover(&reftable.root, extension);
        assert_eq!(found, Ok(reftable.root.clone()));
    }
}

/// Git prints a path as the file system stores it, with composed
/// characters on macOS, and the callers cut white space off what it
/// prints. Whatever the spelling, both backends have to name the same
/// directory.
#[test]
fn paths_spelled_in_another_way_are_found_alike() {
    if !alone!() {
        return;
    }
    let (_guard, base) = base();
    for name in [
        "x-a\u{308}",
        "y-\u{e4}",
        "\u{4e2d}\u{6587}",
        "with space",
        "end ",
    ] {
        let root = base.join(name);
        let repo = seeded(&root, "sha1");
        let at = format!("{name:?}");
        let (found, taken) = same(&repo, &at, |repo| {
            GitRepo::discover(&repo.root).map(|found| found.root)
        });
        if name == "with space" {
            assert_eq!(found, Ok(root.clone()));
            assert_eq!(taken, [Route::Library]);
        }
        if name == "end " {
            assert!(!taken.contains(&Route::Library), "{at}");
        }
        let other = linked(&repo, &base.join(format!("{name}-linked")));
        for checkout in [&repo, &other] {
            let (found, _) = same(checkout, &at, |repo| {
                Ok((repo.git_dir()?, repo.common_dir()?))
            });
            assert!(found.is_ok(), "{at}: {found:?}");
        }
    }

    // Where the file system takes one case for the other.
    let repo = seeded(&base.join("Cased"), "sha1");
    let other = linked(&repo, &base.join("Linked"));
    if !base.join("cased").exists() {
        return;
    }
    for (spelled, real) in [("cased", &repo.root), ("LINKED", &other.root)] {
        let spelled = base.join(spelled);
        let (found, _) = same(&GitRepo::at(&spelled), "case", |repo| {
            GitRepo::discover(&repo.root).map(|found| found.root)
        });
        assert_eq!(found.as_ref(), Ok(real));
        let (found, _) = same(&GitRepo::at(&spelled), "case", |repo| {
            Ok((repo.git_dir()?, repo.common_dir()?))
        });
        assert!(found.is_ok(), "{found:?}");
    }
    let pointer = fs::read_to_string(other.root.join(".git")).unwrap();
    fs::write(other.root.join(".git"), pointer.replace("Cased", "CASED")).unwrap();
    let (found, taken) = same(&other, "case in the .git file", |repo| {
        Ok((repo.git_dir()?, repo.common_dir()?))
    });
    assert!(found.is_ok(), "{found:?}");
    assert!(!taken.contains(&Route::Library), "{taken:?}");
}

/// The variables that move a repository are read by Git alone.
#[test]
fn variables_that_place_the_repository_send_the_question_to_git() {
    const FIXTURE: &str = "WORKSPACE_MGR_TEST_PATHS";
    let Some(base) = std::env::var_os(FIXTURE).map(PathBuf::from) else {
        let (_guard, base) = base();
        let main = seeded(&base.join("main"), "sha1");
        linked(&main, &base.join("other"));
        fs::create_dir(main.root.join("below")).unwrap();
        fs::create_dir(base.join("plain")).unwrap();
        let store = main.root.join(".git");
        let (store, main, plain) = (text(&store), text(&main.root), base.join("plain"));
        let fixture = (FIXTURE, text(&base));
        let environments: [&[(&str, &str)]; 6] = [
            &[fixture, ("GIT_DIR", store)],
            &[fixture, ("GIT_DIR", ".git")],
            &[fixture, ("GIT_DIR", store), ("GIT_WORK_TREE", text(&plain))],
            &[fixture, ("GIT_WORK_TREE", text(&plain))],
            &[fixture, ("GIT_COMMON_DIR", store)],
            &[fixture, ("GIT_CEILING_DIRECTORIES", main)],
        ];
        let name = "variables_that_place_the_repository_send_the_question_to_git";
        assert!(!rerun_apart_with(module_path!(), name, &environments));
        return;
    };
    assert_eq!(library::environment(), Some(ENVIRONMENT));
    let doubt = Expect::Git(ENVIRONMENT);
    let mut answers = 0;
    for name in ["main", "other", "main/below", "plain"] {
        let root = base.join(name);
        answers += usize::from(directories(&GitRepo::at(&root), doubt).is_ok());
        answers += usize::from(discover(&root, doubt).is_ok());
    }
    assert!(answers > 0);
}
