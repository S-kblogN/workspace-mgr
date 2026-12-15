//! Linked checkouts made, removed and pruned by the program and by `git
//! worktree`, each in its own copy of one setup: the registrations, the
//! files that link them to their checkouts, the checkouts and the reflog of
//! each new `HEAD` have to be the same afterwards.

use std::os::unix::fs::PermissionsExt;

use super::written::masked;
use super::*;

/// One `git worktree` command. A path that begins with `/` is taken below
/// the directory that holds a side's repository and checkouts, and given
/// whole; any other is given as it is, to be read from the repository.
#[derive(Debug, Clone, Copy)]
pub(in crate::git) enum Step<'a> {
    /// `git worktree add --quiet --detach --no-checkout <path> <commit>`.
    Add(&'a str, &'a str),
    /// `git worktree remove --force --force <path>`.
    Remove(&'a str),
    /// `git worktree prune`.
    Prune,
}

impl Step<'_> {
    /// The path of the step for the side whose repository is `repo`.
    pub(in crate::git) fn placed(path: &str, repo: &GitRepo) -> PathBuf {
        match path.strip_prefix('/') {
            Some(below) => repo.root.parent().unwrap().join(below),
            None => PathBuf::from(path),
        }
    }
}

/// What a side's directory holds: every checkout whole, and of the
/// repository's Git directory only the registry of checkouts, with the
/// directory itself written `<base>` and the seconds of reflogs as `T`.
/// The empty `refs` of a registration, which Git 2.39 does not make, is
/// left out.
fn layout(base: &Path) -> Vec<String> {
    let real = base.canonicalize().unwrap();
    let plain = |bytes: &[u8]| {
        let mut text = String::from_utf8_lossy(bytes).into_owned();
        for form in [&real, &base.to_path_buf()] {
            text = text.replace(&*form.to_string_lossy(), "<base>");
        }
        text.escape_debug().to_string()
    };
    let mut lines = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let path = base.join(&relative);
        let mut names: Vec<_> = fs::read_dir(&path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        for name in names {
            let below = relative.join(&name);
            let shown = below.display().to_string();
            if relative == Path::new("repo/.git") && name != "worktrees" {
                continue;
            }
            let file = base.join(&below);
            let found = fs::symlink_metadata(&file).unwrap();
            if found.file_type().is_symlink() {
                let target = fs::read_link(&file).unwrap();
                lines.push(format!(
                    "l {shown} -> {}",
                    plain(target.as_os_str().as_encoded_bytes())
                ));
            } else if found.is_dir() {
                let parts: Vec<_> = below.components().collect();
                let empty = fs::read_dir(&file).map(|mut entries| entries.next().is_none());
                if parts.len() == 5
                    && name == "refs"
                    && shown.starts_with("repo/.git/worktrees/")
                    && empty.unwrap_or(false)
                {
                    continue;
                }
                lines.push(format!("d {shown}"));
                pending.push(below);
            } else {
                let mode = found.permissions().mode() & 0o777;
                let content = fs::read(&file).unwrap_or_else(|_| b"<unreadable>".to_vec());
                let content = match shown.contains("/logs/") {
                    true => masked(&content).0.into_bytes(),
                    false => content,
                };
                lines.push(format!("f {shown} {mode:o} {}", plain(&content)));
            }
        }
    }
    lines.sort();
    lines
}

/// Two copies of the lab's repository below `directory`, each made ready
/// by `setup` with the directory that holds it and its checkouts; `step`
/// is run by `git` in one and by the program in the other, and the two
/// have to give the same and hold the same afterwards.
fn compared(
    lab: &Lab,
    name: &str,
    setup: &dyn Fn(&Path, &GitRepo),
    step: Step<'_>,
    expect: Expect,
) -> std::result::Result<Vec<String>, String> {
    let directory = lab.path(name);
    let side = |side: &str| {
        let base = directory.join(side);
        let repo = GitRepo::at(base.join("repo"));
        copy_tree(&lab.repo.root, &repo.root);
        setup(&base, &repo);
        (base, repo)
    };
    let (git_base, git_repo) = side("by-git");
    let (base, repo) = side("by-library");
    let before = layout(&base);
    assert_eq!(layout(&git_base), before, "{name}: the setups differ");
    let result = Queries::worktree(&repo, step).map_err(|error| error.to_string());
    let after = layout(&base);
    match expect {
        Expect::Same => {
            let by_git = Oracle(&git_repo)
                .worktree(step)
                .map_err(|error| error.to_string());
            assert_eq!(
                result.is_ok(),
                by_git.is_ok(),
                "{name} {step:?}: the program gave {result:?} and git {by_git:?}"
            );
            assert_eq!(after, layout(&git_base), "{name} {step:?}");
        }
        Expect::Unsupported => {
            let refusal = result
                .as_ref()
                .err()
                .map(String::as_str)
                .unwrap_or_default();
            assert!(refusal.contains(UNSUPPORTED), "{name} {step:?}: {result:?}");
            assert_eq!(after, before, "{name}: a refusal changed something");
        }
        Expect::Refused | Expect::Own => unreachable!(),
    }
    result.map(|()| after)
}

fn worktree_git(repo: &GitRepo, args: &[&str]) {
    let output = repo.run_unchecked(args.iter().copied()).unwrap();
    assert!(output.success(), "{args:?}: {}", output.stderr);
}

fn nothing(_: &Path, _: &GitRepo) {}

/// A change a case makes to the directory of a side, by its name.
type Change<'a> = (&'a str, &'a dyn Fn(&Path));

#[test]
fn checkouts_are_added_as_git_adds_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let first = lab.id("first").to_owned();
        let add = |path: &'static str| Step::Add(path, lab.id("first"));
        let lines = compared(&lab, "absolute", &nothing, add("/linked/a"), Expect::Same).unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("f repo/.git/worktrees/a/HEAD")
                    && line.contains(&first)),
            "{lines:#?}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("f linked/a/.git")),
            "{lines:#?}"
        );
        compared(&lab, "relative", &nothing, add("../linked/b"), Expect::Same).unwrap();
        compared(&lab, "inside", &nothing, add("inner/deep/c"), Expect::Same).unwrap();
        compared(&lab, "slashes", &nothing, add("/linked/d//"), Expect::Same).unwrap();
        // The names of registrations.
        for path in [
            "/n/.hidden",
            "/n/a..b",
            "/n/c d",
            "/n/e:f?g[h]i^j~k*l\\m",
            "/n/x@{y",
            "/n/z.lock",
            "/n/z.lock.lock",
            "/n/..lock",
            "/n/caf\u{e9}",
        ] {
            compared(
                &lab,
                &format!("named {path}"),
                &nothing,
                add(path),
                Expect::Same,
            )
            .unwrap();
        }
        compared(&lab, "named @", &nothing, add("/n/@"), Expect::Unsupported).unwrap_err();
        // A name taken goes on with a number.
        let taken = |_: &Path, repo: &GitRepo| {
            let base = repo.root.parent().unwrap();
            for at in ["one/x", "two/x"] {
                let path = base.join(at);
                worktree_git(
                    repo,
                    &[
                        "worktree",
                        "add",
                        "-q",
                        "--detach",
                        "--no-checkout",
                        text(&path),
                        "main",
                    ],
                );
            }
            fs::create_dir_all(repo.root.join(".git/worktrees/x2")).unwrap();
        };
        let lines = compared(&lab, "taken", &taken, add("/three/x"), Expect::Same).unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("f repo/.git/worktrees/x3/HEAD")),
            "{lines:#?}"
        );
        // In the way, or empty.
        let occupied = |base: &Path, _: &GitRepo| {
            fs::create_dir_all(base.join("full/inside")).unwrap();
            fs::create_dir_all(base.join("empty")).unwrap();
            fs::write(base.join("file"), b"a file\n").unwrap();
            std::os::unix::fs::symlink("empty", base.join("to-empty")).unwrap();
            std::os::unix::fs::symlink("nowhere", base.join("dangling")).unwrap();
        };
        for (path, made) in [
            ("/full", false),
            ("/empty", true),
            ("/file", false),
            ("/to-empty", true),
            ("/dangling", false),
            ("..", false),
            (".", false),
        ] {
            let result = compared(
                &lab,
                &format!("occupied {path}"),
                &occupied,
                add(path),
                Expect::Same,
            );
            assert_eq!(result.is_ok(), made, "{path}: {result:?}");
        }
        // Registered, with the checkout gone, locked or not.
        let missing = |base: &Path, repo: &GitRepo| {
            for at in ["gone", "locked"] {
                let path = base.join(at);
                worktree_git(
                    repo,
                    &[
                        "worktree",
                        "add",
                        "-q",
                        "--detach",
                        "--no-checkout",
                        text(&path),
                        "main",
                    ],
                );
                fs::remove_dir_all(&path).unwrap();
            }
            worktree_git(repo, &["worktree", "lock", text(&base.join("locked"))]);
        };
        for path in ["/gone", "/locked", "../gone"] {
            let result = compared(
                &lab,
                &format!("missing {path}"),
                &missing,
                add(path),
                Expect::Same,
            );
            assert!(result.is_err(), "{path}");
        }
        // What the id names.
        for (object, made) in [
            ("v1", true),
            ("v2", true),
            ("tree", false),
            ("tree-tag", false),
            ("blob", false),
            ("blob-tag", false),
        ] {
            let step = Step::Add("/linked/o", lab.id(object));
            let result = compared(
                &lab,
                &format!("object {object}"),
                &nothing,
                step,
                Expect::Same,
            );
            assert_eq!(result.is_ok(), made, "{object}: {result:?}");
        }
        let absent = "0123456789abcdef".repeat(4)[..lab.id("first").len()].to_owned();
        let step = Step::Add("/linked/o", &absent);
        compared(&lab, "object absent", &nothing, step, Expect::Same).unwrap_err();
        // Reflogs, by the setting.
        for value in ["false", "true", "always", "no"] {
            let set = |_: &Path, repo: &GitRepo| {
                git(repo, ["config", "core.logAllRefUpdates", value]);
            };
            let lines = compared(
                &lab,
                &format!("logs {value}"),
                &set,
                add("/linked/l"),
                Expect::Same,
            )
            .unwrap();
            let logged = lines
                .iter()
                .any(|line| line.contains("worktrees/l/logs/HEAD"));
            assert_eq!(
                logged,
                !matches!(value, "false" | "no"),
                "{value}: {lines:#?}"
            );
        }
        // The settings of this checkout go with it.
        let own_settings = |content: &'static str| {
            move |_: &Path, repo: &GitRepo| {
                git(repo, ["config", "extensions.worktreeConfig", "true"]);
                fs::write(repo.root.join(".git/config.worktree"), content).unwrap();
            }
        };
        let copied = own_settings("[status]\n\tshowUntrackedFiles = no\n");
        let lines = compared(
            &lab,
            "own settings",
            &copied,
            add("/linked/s"),
            Expect::Same,
        )
        .unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("worktrees/s/config.worktree")),
            "{lines:#?}"
        );
        let unset = own_settings("[core]\n\tbare = false\n");
        compared(
            &lab,
            "own bare",
            &unset,
            add("/linked/s"),
            Expect::Unsupported,
        )
        .unwrap_err();
        let none = |_: &Path, repo: &GitRepo| {
            git(repo, ["config", "extensions.worktreeConfig", "true"]);
        };
        compared(
            &lab,
            "no own settings",
            &none,
            add("/linked/s"),
            Expect::Same,
        )
        .unwrap();
        // What is refused.
        let sparse = |_: &Path, repo: &GitRepo| git_set(repo, "core.sparseCheckout", "true");
        compared(
            &lab,
            "sparse",
            &sparse,
            add("/linked/r"),
            Expect::Unsupported,
        )
        .unwrap_err();
        let relative =
            |_: &Path, repo: &GitRepo| git_set(repo, "worktree.useRelativePaths", "true");
        compared(
            &lab,
            "relative paths",
            &relative,
            add("/linked/r"),
            Expect::Unsupported,
        )
        .unwrap_err();
        let hooked = |_: &Path, repo: &GitRepo| {
            let hook = repo.root.join(".git/hooks/reference-transaction");
            fs::create_dir_all(hook.parent().unwrap()).unwrap();
            fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        };
        compared(
            &lab,
            "hooked",
            &hooked,
            add("/linked/r"),
            Expect::Unsupported,
        )
        .unwrap_err();
    }
}

fn git_set(repo: &GitRepo, key: &str, value: &str) {
    git(repo, ["config", key, value]);
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// Checkouts at `a`, `b/x` and `c/x` of the side's directory, with files in
/// the first.
fn three(base: &Path, repo: &GitRepo) {
    for at in ["a", "b/x", "c/x"] {
        let path = base.join(at);
        worktree_git(
            repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                "--no-checkout",
                text(&path),
                "main",
            ],
        );
    }
    fs::create_dir_all(base.join("a/deep/er")).unwrap();
    fs::write(base.join("a/deep/er/file"), b"untracked\n").unwrap();
    fs::write(base.join("a/read-only"), b"kept from writing\n").unwrap();
    fs::set_permissions(base.join("a/read-only"), fs::Permissions::from_mode(0o444)).unwrap();
    std::os::unix::fs::symlink("/nowhere", base.join("a/link")).unwrap();
}

#[test]
fn checkouts_are_removed_as_git_removes_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        for (path, removed) in [
            ("/a", true),
            ("../a", true),
            ("a", true),
            ("/b/x", true),
            ("b/x", true),
            ("x", false),
            ("/c/x/", true),
            ("/missing", false),
            ("", false),
            ("/repo", false),
            (".", false),
        ] {
            let result = compared(
                &lab,
                &format!("remove {path}"),
                &three,
                Step::Remove(path),
                Expect::Same,
            );
            assert_eq!(result.is_ok(), removed, "{path}: {result:?}");
        }
        // Locked, or with the checkout gone.
        let locked = |base: &Path, repo: &GitRepo| {
            three(base, repo);
            worktree_git(
                repo,
                &[
                    "worktree",
                    "lock",
                    "--reason",
                    "kept",
                    text(&base.join("a")),
                ],
            );
        };
        compared(
            &lab,
            "remove locked",
            &locked,
            Step::Remove("/a"),
            Expect::Same,
        )
        .unwrap();
        let gone = |base: &Path, repo: &GitRepo| {
            three(base, repo);
            fs::remove_dir_all(base.join("b/x")).unwrap();
        };
        let lines = compared(
            &lab,
            "remove gone",
            &gone,
            Step::Remove("/b/x"),
            Expect::Same,
        )
        .unwrap();
        assert!(
            !lines.iter().any(|line| line.contains("worktrees/x/")),
            "{lines:#?}"
        );
        // A checkout that does not lead back to its registration.
        let broken: [Change<'_>; 5] = [
            ("no file", &|base| {
                fs::remove_file(base.join("a/.git")).unwrap()
            }),
            ("a directory", &|base| {
                fs::remove_file(base.join("a/.git")).unwrap();
                fs::create_dir(base.join("a/.git")).unwrap();
            }),
            ("elsewhere", &|base| {
                let elsewhere = fs::read(base.join("b/x/.git")).unwrap();
                fs::write(base.join("a/.git"), elsewhere).unwrap();
            }),
            ("no prefix", &|base| {
                fs::write(base.join("a/.git"), b"somewhere\n").unwrap()
            }),
            ("no head", &|base| {
                let registration = base.join("repo/.git/worktrees/a/HEAD");
                fs::write(registration, b"not an id\n").unwrap();
            }),
        ];
        for (what, damage) in broken {
            let setup = |base: &Path, repo: &GitRepo| {
                three(base, repo);
                damage(base);
            };
            compared(
                &lab,
                &format!("remove {what}"),
                &setup,
                Step::Remove("/a"),
                Expect::Same,
            )
            .unwrap_err();
        }
        // A registration named by a relative path is refused.
        let relative = |base: &Path, repo: &GitRepo| {
            three(base, repo);
            fs::write(
                base.join("repo/.git/worktrees/a/gitdir"),
                b"../../../../a/.git\n",
            )
            .unwrap();
        };
        compared(
            &lab,
            "remove relative",
            &relative,
            Step::Remove("/a"),
            Expect::Unsupported,
        )
        .unwrap_err();
    }
}

#[test]
fn registrations_are_pruned_as_git_prunes_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        compared(&lab, "prune none", &nothing, Step::Prune, Expect::Same).unwrap();
        compared(&lab, "prune three", &three, Step::Prune, Expect::Same).unwrap();
        let cases: [Change<'_>; 9] = [
            ("gone", &|base| fs::remove_dir_all(base.join("a")).unwrap()),
            ("gone locked", &|base| {
                fs::remove_dir_all(base.join("a")).unwrap();
                fs::write(base.join("repo/.git/worktrees/a/locked"), b"").unwrap();
            }),
            ("dot git gone", &|base| {
                fs::remove_file(base.join("b/x/.git")).unwrap()
            }),
            ("no gitdir", &|base| {
                fs::remove_file(base.join("repo/.git/worktrees/a/gitdir")).unwrap()
            }),
            ("empty gitdir", &|base| {
                fs::write(base.join("repo/.git/worktrees/a/gitdir"), b"\r\n").unwrap()
            }),
            ("a file", &|base| {
                fs::write(base.join("repo/.git/worktrees/file"), b"").unwrap()
            }),
            ("twice", &|base| {
                let gitdir = fs::read(base.join("repo/.git/worktrees/a/gitdir")).unwrap();
                fs::write(base.join("repo/.git/worktrees/x/gitdir"), &gitdir).unwrap();
                fs::write(base.join("repo/.git/worktrees/x1/gitdir"), gitdir).unwrap();
            }),
            ("the main one", &|base| {
                let main = base.join("repo/.git").canonicalize().unwrap();
                fs::write(
                    base.join("repo/.git/worktrees/x/gitdir"),
                    format!("{}\n", main.display()),
                )
                .unwrap();
            }),
            ("all gone", &|base| {
                for at in ["a", "b", "c"] {
                    fs::remove_dir_all(base.join(at)).unwrap();
                }
            }),
        ];
        for (what, change) in cases {
            let setup = |base: &Path, repo: &GitRepo| {
                three(base, repo);
                change(base);
            };
            compared(
                &lab,
                &format!("prune {what}"),
                &setup,
                Step::Prune,
                Expect::Same,
            )
            .unwrap();
        }
        let relative = |base: &Path, repo: &GitRepo| {
            three(base, repo);
            fs::write(
                base.join("repo/.git/worktrees/a/gitdir"),
                b"../../../../a/.git\n",
            )
            .unwrap();
        };
        compared(
            &lab,
            "prune relative",
            &relative,
            Step::Prune,
            Expect::Unsupported,
        )
        .unwrap_err();
    }
}
