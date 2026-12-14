//! `git`'s own listing of its configuration, and every answer taken from
//! it, against what `git` prints or does on the same repository.

use std::sync::atomic::{AtomicBool, Ordering};

use super::environment::{Stage, Variables, staged_in};
use super::*;

/// Exit code, standard output and standard error of a `git config`.
type Printed = (i32, String, String);

/// The exit code and the value have to be the ones of `git`; what is
/// said of a refusal is the program's own.
fn read(repo: &GitRepo, expect: Expect, form: ConfigForm, key: &str) -> Printed {
    let (code, stdout) = agree(repo, expect, |repo| {
        let output = repo.config_read(form, key)?;
        Ok((output.code, output.stdout))
    })
    .unwrap();
    let said = repo.config_read(form, key).unwrap().stderr;
    (code, stdout, said)
}

/// The value the program gives for `key`.
fn library_reads(repo: &GitRepo, key: &str) -> String {
    repo.config_read(ConfigForm::Text, key).unwrap().stdout
}

fn found(value: &str) -> Printed {
    (0, format!("{value}\n"), String::new())
}

fn unset() -> Printed {
    (1, String::new(), String::new())
}

fn fresh(format: &str) -> (tempfile::TempDir, GitRepo) {
    let directory = tempfile::tempdir().unwrap();
    let repo = init(&directory.path().join("repo"), format);
    (directory, repo)
}

fn append_bytes(repo: &GitRepo, settings: &[u8]) {
    let config = repo.root.join(".git/config");
    let mut content = fs::read(&config).unwrap();
    content.extend_from_slice(settings);
    fs::write(&config, content).unwrap();
}

/// A copy of the stage's loose repository for one case to change.
fn scratch(stage: &Stage) -> (tempfile::TempDir, GitRepo) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap().join("repo");
    copy_tree(&stage.base.join("loose"), &root);
    (directory, GitRepo::at(root))
}

/// Writes `content` to `file` below a home directory of the stage, and
/// gives the directory.
fn home(stage: &Stage, name: &str, file: &str, content: &str) -> String {
    let home = stage.base.join("home").join(name);
    let path = home.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    text(&home).to_owned()
}

#[test]
fn config_reads_are_what_git_prints() {
    use ConfigForm::{Bool, Path, Text};
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        append_bytes(
            &repo,
            b"[a]\n\tnov\n\tempty =\n\ttwice = first\n\ttwice = second\n\
              \tyes = YES\n\ton = on\n\ttrue = True\n\tone = 1\n\
              \tzero = 0\n\tno = No\n\toff = OFF\n\tfalse = false\n\
              \ttwo = 2\n\tkilo = 1k\n\tmaybe = maybe\n\
              \tspoiled = maybe\n\tspoiled = true\n\
              \tabsolute = /some/where\n\trelative = some/where\n\thome = ~/x\n\
              \tprefix = %(prefix)/x\n\tother = %(other)/x\n\tpercent = %x/y\n\
              \tlines = \"x\\ny\"\n\tspaced = \"  kept  \"\n\
              [filter \"My Filter\"]\n\tclean = cat %f\n\
              [filter \"a.b.C\"]\n\tprocess = run\n\
              [Upper \"Sub\"]\n\tCase = value\n\
              [a]\n\traw = \xff\n\tnopath\n\tnopath = /later\n",
        );
        let library = Expect::Same;
        let reads = |form, key| read(&repo, library, form, key);

        for (key, value) in [
            ("a.twice", "second"),
            ("A.Twice", "second"),
            ("a.nov", ""),
            ("a.empty", ""),
            ("a.lines", "x\ny"),
            ("a.spaced", "  kept  "),
            ("a.maybe", "maybe"),
            ("a.home", "~/x"),
            ("filter.My Filter.clean", "cat %f"),
            ("FILTER.My Filter.CLEAN", "cat %f"),
            ("filter.a.b.C.process", "run"),
            ("UPPER.Sub.CASE", "value"),
            ("upper.Sub.case", "value"),
            ("user.name", "Lab"),
        ] {
            assert_eq!(reads(Text, key), found(value), "{format} {key}");
        }
        for key in [
            "a.unset",
            "b.unset",
            "filter.my filter.clean",
            "filter.a.b.c.process",
            "upper.sub.case",
            "a..twice",
            "a.b.twice",
            "a.x-y",
            "1a.b",
        ] {
            assert_eq!(reads(Text, key), unset(), "{format} {key}");
            assert_eq!(reads(Bool, key), unset(), "{format} {key}");
            assert_eq!(reads(Path, key), unset(), "{format} {key}");
        }

        for key in ["a.yes", "a.on", "a.true", "a.one", "a.nov", "A.YES"] {
            assert_eq!(reads(Bool, key), found("true"), "{format} {key}");
        }
        for key in ["a.zero", "a.no", "a.off", "a.false", "a.empty"] {
            assert_eq!(reads(Bool, key), found("false"), "{format} {key}");
        }
        let odd = Expect::Own;
        assert_eq!(read(&repo, odd, Bool, "a.two"), found("true"));
        assert_eq!(read(&repo, odd, Bool, "a.kilo"), found("true"));
        // Of several values the last is read; `git config --bool` also
        // refuses an earlier one it cannot read.
        assert_eq!(read(&repo, odd, Bool, "a.spoiled"), found("true"));
        for key in ["a.maybe", "a.absolute"] {
            let (code, stdout, stderr) = read(&repo, odd, Bool, key);
            assert!(
                code != 0 && stderr.contains("bad boolean config value"),
                "{format} {key}: {code} {stdout:?} {stderr:?}"
            );
        }

        assert_eq!(reads(Path, "a.absolute"), found("/some/where"));
        assert_eq!(reads(Path, "a.relative"), found("some/where"));
        assert_eq!(reads(Path, "A.Relative"), found("some/where"));
        let odd = Expect::Own;
        let (code, expanded, _) = read(&repo, odd, Path, "a.home");
        assert!(
            code == 0 && expanded.ends_with("/x\n") && !expanded.starts_with('~'),
            "{expanded:?}"
        );
        // The directory `git` is installed below, which only `git` knows:
        // the read fails, and is not taken for a key that is not set.
        let prefix = agree(&repo, Expect::Unsupported, |repo| {
            repo.config_read(Path, "a.prefix").map(|output| output.code)
        });
        assert!(prefix.is_err(), "{format}");
        assert_eq!(read(&repo, odd, Path, "a.other"), found("%(other)/x"));
        assert_eq!(reads(Path, "a.percent"), found("%x/y"));
        assert_eq!(read(&repo, odd, Path, "a.empty"), found(""));
        // A key without a value is refused; of several values the last
        // is read.
        let (code, stdout, _) = read(&repo, odd, Path, "a.nov");
        assert!(code != 0 && stdout.is_empty(), "{format}");

        let (code, lossy, _) = read(&repo, Expect::Own, Text, "a.raw");
        assert_eq!((code, lossy.as_str()), (0, "\u{fffd}\n"));
        let odd = Expect::Own;
        assert_eq!(read(&repo, odd, Text, "a.\u{e9}.twice"), unset());
        assert_eq!(read(&repo, odd, Text, "a.b\tc.twice"), unset());
        for key in ["nodot", "a.", ".a", "a.1x", "a_b.c", "a.k x", "", "a.-x"] {
            for form in [Text, Bool, Path] {
                let (code, stdout, stderr) = read(&repo, odd, form, key);
                assert!(
                    code != 0 && stdout.is_empty() && !stderr.is_empty(),
                    "{format} {key:?}: {code} {stderr:?}"
                );
            }
        }
    }
}

#[test]
fn config_reads_agree_in_every_shape() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        for shape in lab.shapes() {
            let at = format!("{format} {}", shape.name);
            let (code, stdout, _) =
                read(&shape.repo, shape.unreplaced, ConfigForm::Bool, "gc.auto");
            match shape.name {
                "unknown-extension" => assert_ne!(code, 0, "{at}"),
                // What Git makes of these is not a matter of this query.
                "bare" | "subdirectory" | "reftable" => {}
                _ => assert_eq!((code, stdout.as_str()), (0, "false\n"), "{at}"),
            }
            let name = read(&shape.repo, shape.unreplaced, ConfigForm::Text, "user.name");
            if !["unknown-extension", "bare", "subdirectory", "reftable"].contains(&shape.name) {
                assert_eq!(name, found("Lab"), "{at}");
            }
        }
    }
}

#[test]
fn configuration_outside_the_repository_is_read() {
    if !alone!() {
        return;
    }
    let name = "configuration_outside_the_repository_is_read";
    let global = "[outside]\n\tkey = from-home\n\tshared = from-home\n";
    let cases: [(&str, Variables); 9] = [
        ("global", |stage| {
            let global = "[outside]\n\tkey = from-home\n\tshared = from-home\n";
            vec![("HOME", home(stage, "global", ".gitconfig", global))]
        }),
        ("xdg", |stage| {
            let settings = "[outside]\n\tkey = from-xdg\n";
            let base = home(stage, "xdg", "git/config", settings);
            vec![("XDG_CONFIG_HOME", base)]
        }),
        ("both", |stage| {
            let settings = "[outside]\n\tkey = from-xdg\n\tother = from-xdg\n";
            let base = home(stage, "both-xdg", "git/config", settings);
            let global = "[outside]\n\tkey = from-home\n";
            vec![
                ("XDG_CONFIG_HOME", base),
                ("HOME", home(stage, "both", ".gitconfig", global)),
            ]
        }),
        ("changed", |stage| {
            let global = "[outside]\n\tkey = before\n";
            vec![("HOME", home(stage, "changed", ".gitconfig", global))]
        }),
        ("include-global", |stage| {
            let include = format!("[include]\n\tpath = {}\n", stage.path("unreplaced.config"));
            vec![("HOME", home(stage, "include", ".gitconfig", &include))]
        }),
        ("includeif-global", |stage| {
            let included = stage.path("unreplaced.config");
            let include = format!("[includeIf \"gitdir:/\"]\n\tpath = {included}\n");
            vec![("HOME", home(stage, "includeif", ".gitconfig", &include))]
        }),
        ("includeif-idle", |stage| {
            let included = stage.path("unreplaced.config");
            let include = format!("[includeIf \"gitdir:/nowhere/\"]\n\tpath = {included}\n");
            vec![("HOME", home(stage, "idle", ".gitconfig", &include))]
        }),
        ("include-local", |_| Vec::new()),
        ("count", |_| {
            vec![
                ("GIT_CONFIG_COUNT", "1".to_owned()),
                ("GIT_CONFIG_KEY_0", "outside.key".to_owned()),
                ("GIT_CONFIG_VALUE_0", "counted".to_owned()),
            ]
        }),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    let text = ConfigForm::Text;
    let (_directory, repo) = scratch(&stage);
    let library = Expect::Same;
    match case.as_str() {
        "global" => {
            assert_eq!(
                read(&repo, library, text, "outside.key"),
                found("from-home")
            );
            assert_eq!(read(&repo, library, text, "user.name"), found("Lab"));
            // The repository's own value comes last and wins.
            git(&repo, ["config", "outside.key", "from-here"]);
            git(&repo, ["config", "outside.own", "from-here"]);
            assert_eq!(
                read(&repo, library, text, "outside.key"),
                found("from-here")
            );
            assert_eq!(
                read(&repo, library, text, "outside.shared"),
                found("from-home")
            );
        }
        "xdg" => assert_eq!(read(&repo, library, text, "outside.key"), found("from-xdg")),
        "both" => {
            assert_eq!(
                read(&repo, library, text, "outside.key"),
                found("from-home")
            );
            assert_eq!(
                read(&repo, library, text, "outside.other"),
                found("from-xdg")
            );
        }
        "changed" => {
            assert_eq!(read(&repo, library, text, "outside.key"), found("before"));
            let file = Path::new(&stage.path("home/changed")).join(".gitconfig");
            fs::write(&file, global).unwrap();
            assert_eq!(library_reads(&repo, "outside.key"), "from-home\n");
            assert_eq!(
                read(&repo, library, text, "outside.key"),
                found("from-home")
            );
            fs::remove_file(&file).unwrap();
            assert_eq!(read(&repo, library, text, "outside.key"), unset());
        }
        "include-global" | "includeif-global" => {
            let includes = Expect::Same;
            let replace = "core.useReplaceRefs";
            assert_eq!(read(&repo, includes, text, replace), found("false"));
            assert_eq!(read(&repo, includes, text, "user.name"), found("Lab"));
        }
        "includeif-idle" => {
            let includes = Expect::Same;
            assert_eq!(read(&repo, includes, text, "core.useReplaceRefs"), unset());
            assert_eq!(read(&repo, includes, text, "user.name"), found("Lab"));
        }
        // The library sees this one when it opens the repository.
        "include-local" => {
            let includes = Expect::Same;
            let repo = stage.repo("including");
            let replace = "core.useReplaceRefs";
            assert_eq!(read(&repo, includes, text, replace), found("false"));
        }
        "count" => {
            let environment = Expect::Own;
            assert_eq!(
                read(&repo, environment, text, "outside.key"),
                found("counted")
            );
        }
        other => panic!("{other}"),
    }
}

#[test]
fn a_changed_configuration_is_read_again() {
    if !alone!() {
        return;
    }
    let text = ConfigForm::Text;
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        let library = Expect::Same;
        assert_eq!(read(&repo, library, text, "a.key"), unset());
        git(&repo, ["config", "a.key", "one"]);
        assert_eq!(library_reads(&repo, "a.key"), "one\n");
        git(&repo, ["config", "a.key", "another"]);
        assert_eq!(library_reads(&repo, "a.key"), "another\n");
        assert_eq!(read(&repo, library, text, "a.key"), found("another"));
        repo.run(["config", "--unset", "a.key"]).unwrap();
        assert_eq!(read(&repo, library, text, "a.key"), unset());

        // The same file with the same length and time of writing: the
        // time of its change still tells.
        #[cfg(unix)]
        {
            use std::io::Write;

            git(&repo, ["config", "a.key", "one"]);
            assert_eq!(library_reads(&repo, "a.key"), "one\n");
            let config = repo.root.join(".git/config");
            let before = fs::metadata(&config).unwrap();
            let content = fs::read_to_string(&config).unwrap();
            let changed = content.replace("key = one", "key = two");
            assert_ne!(changed, content);
            std::thread::sleep(std::time::Duration::from_millis(50));
            let mut file = fs::OpenOptions::new().write(true).open(&config).unwrap();
            file.write_all(changed.as_bytes()).unwrap();
            file.set_modified(before.modified().unwrap()).unwrap();
            drop(file);
            let after = fs::metadata(&config).unwrap();
            assert_eq!(after.len(), before.len());
            assert_eq!(after.modified().unwrap(), before.modified().unwrap());
            assert_eq!(library_reads(&repo, "a.key"), "two\n");
            assert_eq!(read(&repo, library, text, "a.key"), found("two"));
        }

        // A second file of the repository appears: Git reads it only with
        // an extension.
        git(&repo, ["config", "core.repositoryformatversion", "1"]);
        git(&repo, ["config", "extensions.worktreeConfig", "true"]);
        git(&repo, ["config", "--worktree", "a.key", "three"]);
        assert_eq!(read(&repo, library, text, "a.key"), found("three"));
    }
}

#[test]
fn readers_see_a_value_the_writer_has_set() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        git(&repo, ["config", "a.key", "one"]);
        let read = || repo.config_read(ConfigForm::Text, "a.key").unwrap();
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        let mut reads = 0;
                        while !done.load(Ordering::Relaxed) {
                            let output = read();
                            assert!(
                                output.code == 0 && ["one\n", "three\n"].contains(&&*output.stdout),
                                "{output:?}"
                            );
                            reads += 1;
                        }
                        reads
                    })
                })
                .collect();
            let rounds = std::panic::AssertUnwindSafe(|| {
                for round in 0..40 {
                    let value = ["three", "one"][round % 2];
                    git(&repo, ["config", "a.key", value]);
                    // The writer reads its own value, whatever the
                    // readers have kept in the meantime.
                    assert_eq!(read().stdout, format!("{value}\n"), "round {round}");
                }
            });
            let written = std::panic::catch_unwind(rounds);
            done.store(true, Ordering::Relaxed);
            for reader in readers {
                assert!(reader.join().unwrap() > 0);
            }
            written.unwrap();
        });
    }
}

#[test]
fn the_object_format_is_the_one_git_names() {
    for format in FORMATS {
        let lab = Lab::new(format);
        let named = agree(&lab.repo, Expect::Same, |repo| repo.object_format());
        assert_eq!(named.as_deref(), Ok(format));
    }
}
