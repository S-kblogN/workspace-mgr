//! Ref listings as `git for-each-ref` gives them, ref deletions as `git
//! update-ref -d` makes them, and the names of the remotes as `git remote`
//! lists them.

use super::objects::absent;
use super::written::{Form, Twin, agree_written};
use super::*;
use crate::git::RefEntry;

const PREFIXES: [&str; 10] = [
    "refs",
    "refs/",
    "refs/heads",
    "refs/heads/",
    "refs/tags",
    "refs/hea",
    "refs/heads/main",
    "refs/heads/sym",
    "refs/remotes",
    "refs/replace",
];

/// Whether the `git` here peels a tag of a tag to its end, as the program
/// does; before Git 2.44, `%(*objectname)` peeled one level only.
fn peels_fully() -> bool {
    git_at_least(2, 44)
}

/// The listing as compared: without a tag of a tag where `git` peels one
/// level only.
fn listed(repo: &dyn Queries, prefix: &str, peel: bool) -> Result<Vec<RefEntry>> {
    let mut listed = repo.refs_under(prefix, peel)?;
    if peel && !peels_fully() {
        listed.retain(|entry| entry.name != "refs/tags/v2");
    }
    Ok(listed)
}

fn names(listed: &[RefEntry]) -> Vec<&str> {
    listed.iter().map(|entry| entry.name.as_str()).collect()
}

#[test]
fn ref_listings_agree_in_every_shape() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        for shape in lab.shapes() {
            for prefix in PREFIXES {
                for peel in [false, true] {
                    let found = agree(&shape.repo, shape.expect, |repo| listed(repo, prefix, peel));
                    let at = format!("{format} {} {prefix} {peel}", shape.name);
                    assert!(found.is_ok() || shape.name == "shallow", "{at}: {found:?}");
                }
            }
        }
        // A tag of a tag is peeled to its end.
        let tags = lab.repo.refs_under("refs/tags", true).unwrap();
        let v2 = tags.iter().find(|entry| entry.name == "refs/tags/v2");
        assert_eq!(
            v2.and_then(|entry| entry.peeled.as_deref()),
            Some(lab.id("first"))
        );
        let heads = lab.repo.refs_under("refs/heads", false).unwrap();
        let sym2 = heads.iter().find(|entry| entry.name == "refs/heads/sym2");
        assert_eq!(
            sym2.and_then(|entry| entry.symbolic_target.as_deref()),
            Some("refs/heads/main")
        );
    }
}

/// What a ref file in one state makes of the listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Want {
    Listed,
    Omitted,
    Fails,
}

#[test]
fn ref_files_in_every_state_are_listed_as_git_lists_them() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let id = lab.id("first");
        let missing = absent(id);
        let null = "0".repeat(id.len());
        let states: Vec<(&str, String, Want)> = vec![
            ("upper", format!("{}\n", id.to_uppercase()), Want::Listed),
            ("trailing", format!("{id} trailing words\n"), Want::Listed),
            ("tab", format!("{id}\tx"), Want::Listed),
            ("bare", id.to_owned(), Want::Listed),
            ("nul", format!("{id}\0junk\n"), Want::Listed),
            ("crlf", format!("{id}\r\n"), Want::Listed),
            (
                "spaced-sym",
                "ref:   refs/heads/main  \r\n".into(),
                Want::Listed,
            ),
            ("tight-sym", "ref:refs/heads/main".into(), Want::Listed),
            ("to-head", "ref: HEAD\n".into(), Want::Listed),
            ("to-tag", "ref: refs/tags/v1\n".into(), Want::Listed),
            ("missing", format!("{missing}\n"), Want::Listed),
            (".hidden", "garbage\n".into(), Want::Omitted),
            ("x.lock", "garbage\n".into(), Want::Omitted),
            (
                "dangling",
                "ref: refs/heads/nowhere\n".into(),
                Want::Omitted,
            ),
            (
                "to-bad-name",
                "ref: refs/heads/a..b\n".into(),
                Want::Omitted,
            ),
            ("sym..bad", "ref: refs/heads/main\n".into(), Want::Fails),
            ("garbage", "garbage\n".into(), Want::Fails),
            ("null", format!("{null}\n"), Want::Fails),
            ("glued", format!("{id}x\n"), Want::Fails),
            ("short", format!("{}\n", &id[..id.len() - 1]), Want::Fails),
            ("vertical-tab", format!("{id}\x0b"), Want::Fails),
            ("empty", String::new(), Want::Fails),
            ("bad..name", format!("{id}\n"), Want::Fails),
        ];
        for (name, content, want) in &states {
            let repo = lab.copy(&format!("state-{name}"));
            let file = repo.root.join(".git/refs/heads").join(name);
            fs::write(&file, content).unwrap();
            let full = format!("refs/heads/{name}");
            for peel in [false, true] {
                let at = format!("{format} {name} {peel}");
                let found = agree(&repo, Expect::Same, |repo| listed(repo, "refs/heads", peel));
                match (want, &found) {
                    // Peeled, a ref to a missing object fails.
                    (Want::Listed, Err(_)) if *name == "missing" && peel => {}
                    (Want::Listed, Ok(listed)) => {
                        assert!(names(listed).contains(&full.as_str()), "{at}: {listed:?}");
                    }
                    (Want::Omitted, Ok(listed)) => {
                        assert!(!names(listed).contains(&full.as_str()), "{at}: {listed:?}");
                    }
                    (Want::Fails, Err(_)) => {}
                    _ => panic!("{at}: wanted {want:?}, found {found:?}"),
                }
            }
            // A broken ref named with the prefix fails also a listing whose
            // paths it is not in, as `git` warns before it matches.
            let headsx = repo.root.join(".git/refs/headsx");
            fs::create_dir_all(&headsx).unwrap();
            fs::rename(&file, headsx.join(name)).unwrap();
            let found = agree(&repo, Expect::Same, |repo| {
                listed(repo, "refs/heads", false)
            });
            assert_eq!(
                found.is_err(),
                *want == Want::Fails,
                "{format} {name}: {found:?}"
            );
        }

        // Chains of symbolic refs: four steps are read, five are not.
        let repo = lab.copy("chains");
        let heads = repo.root.join(".git/refs/heads");
        let mut previous = "refs/heads/main".to_owned();
        for step in 1..=5 {
            let name = format!("chain{step}");
            fs::write(heads.join(&name), format!("ref: {previous}\n")).unwrap();
            previous = format!("refs/heads/{name}");
        }
        let found = agree(&repo, Expect::Same, |repo| {
            listed(repo, "refs/heads", false)
        });
        let chains = found.unwrap();
        assert!(names(&chains).contains(&"refs/heads/chain4"), "{chains:?}");
        assert!(!names(&chains).contains(&"refs/heads/chain5"), "{chains:?}");

        // Refs in `packed-refs` only, and one loose over its packed line.
        let repo = lab.copy("packed-states");
        git(&repo, ["pack-refs", "--all"]);
        git(&repo, ["update-ref", "refs/heads/side", lab.id("third")]);
        for prefix in PREFIXES {
            for peel in [false, true] {
                let _ = agree(&repo, Expect::Same, |repo| listed(repo, prefix, peel));
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn ref_files_behind_symbolic_links_are_read_as_git_reads_them() {
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let repo = lab.copy("links");
    let heads = repo.root.join(".git/refs/heads");
    // A link that does not resolve is passed over; one to a file is the
    // file.
    std::os::unix::fs::symlink("refs/heads/main", heads.join("dangling-link")).unwrap();
    std::os::unix::fs::symlink(heads.join("side"), heads.join("file-link")).unwrap();
    let found = agree(&repo, Expect::Same, |repo| {
        listed(repo, "refs/heads", false)
    });
    let heads = found.unwrap();
    assert!(!names(&heads).contains(&"refs/heads/dangling-link"));
    assert!(names(&heads).contains(&"refs/heads/file-link"));
    // A symbolic ref through a link `git` reads as a symbolic ref.
    let through = repo.root.join(".git/refs/heads/through");
    fs::write(through, "ref: refs/heads/dangling-link\n").unwrap();
    let _ = agree(&repo, Expect::Unsupported, |repo| {
        listed(repo, "refs/heads", false)
    });
}

#[test]
fn refs_of_a_checkout_are_listed_from_that_checkout() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let main = lab.copy("main-checkout");
        let linked = lab.path("linked-checkout");
        let add = ["worktree", "add", "-q", "--no-checkout", "--detach"];
        main.run(add.into_iter().chain([text(&linked), "main"]))
            .unwrap();
        let linked = GitRepo::at(linked);
        for (repo, names) in [
            (&main, ["refs/bisect/good", "refs/worktree/here"]),
            (&linked, ["refs/bisect/bad", "refs/rewritten/x"]),
        ] {
            for name in names {
                git(repo, ["update-ref", name, lab.id("second")]);
            }
        }
        for repo in [&main, &linked] {
            for prefix in ["refs", "refs/bisect", "refs/worktree", "refs/rewritten/"] {
                for peel in [false, true] {
                    let found = agree(repo, Expect::Same, |repo| listed(repo, prefix, peel));
                    assert!(found.is_ok(), "{format} {prefix}: {found:?}");
                }
            }
        }
        let listed = linked.refs_under("refs", false).unwrap();
        assert!(names(&listed).contains(&"refs/bisect/bad"));
        assert!(!names(&listed).contains(&"refs/bisect/good"));
    }
}

#[test]
fn refs_are_not_listed_where_git_would_leave_broken_ones_out() {
    let name = "refs_are_not_listed_where_git_would_leave_broken_ones_out";
    let environments: [&[(&str, &str)]; 4] = [
        &[("GIT_REF_PARANOIA", "false")],
        &[("GIT_REF_PARANOIA", "0")],
        &[("GIT_REF_PARANOIA", "true")],
        &[("GIT_REF_PARANOIA", "1")],
    ];
    if !rerun_apart_with(module_path!(), name, &environments) {
        return;
    }
    let lab = Lab::new("sha1");
    let paranoid =
        std::env::var("GIT_REF_PARANOIA").is_ok_and(|value| value == "true" || value == "1");
    let expect = match paranoid {
        true => Expect::Same,
        false => Expect::Unsupported,
    };
    let found = agree(&lab.repo, expect, |repo| listed(repo, "refs/heads", false));
    assert_eq!(found.is_ok(), paranoid, "{found:?}");
}

#[test]
fn ref_deletions_agree_in_every_form() {
    if !alone!() {
        return;
    }
    let forms = [
        Form::Loose,
        Form::Packed,
        Form::Linked,
        Form::MainOfLinked,
        Form::Detached,
        Form::SeparateGitDir,
        Form::Alternates,
    ];
    for format in FORMATS {
        let lab = Lab::new(format);
        let (side, merge) = (lab.id("side"), lab.id("merge"));
        for form in forms {
            let at = format!("{format} {form:?}");
            let twin = Twin::of(&lab, &format!("delete-{form:?}"), form);
            let delete = |name: &str, expected: &str, expect: Expect| {
                agree_written(&twin, expect, |repo| repo.delete_ref(name, expected))
            };
            // What does not hold the value given is left as it is.
            let found = delete("refs/heads/side", lab.id("first"), Expect::Same);
            assert!(found.is_err(), "{at}: {found:?}");
            let found = delete("refs/heads/absent", side, Expect::Same);
            assert!(found.is_err(), "{at}: {found:?}");
            assert_eq!(
                delete("refs/heads/side", side, Expect::Same),
                Ok(()),
                "{at}"
            );
            assert_eq!(
                delete("refs/tags/v1", lab.id("v1"), Expect::Same),
                Ok(()),
                "{at}"
            );
            // A ref both loose and packed, and one deep below its kind,
            // whose directories go but the one of its kind.
            for repo in twin.both() {
                git(repo, ["update-ref", "refs/tags/v2", lab.id("second")]);
                git(repo, ["update-ref", "refs/heads/a/b/c", side]);
            }
            assert_eq!(
                delete("refs/tags/v2", lab.id("second"), Expect::Same),
                Ok(()),
                "{at}"
            );
            assert_eq!(
                delete("refs/heads/a/b/c", side, Expect::Same),
                Ok(()),
                "{at}"
            );
            assert_eq!(
                delete("refs/heads/unrelated", lab.id("unrelated"), Expect::Same),
                Ok(())
            );
            for repo in twin.both() {
                let common = git(
                    repo,
                    ["rev-parse", "--path-format=absolute", "--git-common-dir"],
                );
                let common = PathBuf::from(common);
                assert!(common.join("refs/heads").is_dir(), "{at}");
                assert!(!common.join("refs/heads/a").exists(), "{at}");
            }
            // The branch `HEAD` names, where it names none.
            let named = !matches!(form, Form::Linked | Form::Detached);
            if !named {
                assert_eq!(
                    delete("refs/heads/main", merge, Expect::Same),
                    Ok(()),
                    "{at}"
                );
            }
            // Last, as `git` deletes what the program refuses: a symbolic
            // ref, and the branch `HEAD` names.
            let _ = delete("refs/heads/sym", merge, Expect::Unsupported);
            if named {
                let twin = Twin::of(&lab, &format!("delete-head-{form:?}"), form);
                let delete = |repo: &dyn Queries| repo.delete_ref("refs/heads/main", merge);
                let _ = agree_written(&twin, Expect::Unsupported, delete);
            }
        }
    }
}

#[test]
fn remote_names_are_the_ones_git_lists() {
    if !alone!() {
        return;
    }
    let lab = Lab::new("sha1");
    let repo = lab.copy("remotes");
    let check = |at: &str| {
        let found = agree(&repo, Expect::Same, |repo| repo.remote_names());
        assert!(found.is_ok(), "{at}: {found:?}");
        found.unwrap()
    };
    assert!(check("none").is_empty());
    git(
        &repo,
        ["config", "remote.origin.url", "/nowhere/origin.git"],
    );
    assert_eq!(check("origin"), ["origin"]);
    for (key, value) in [
        ("remote.zeta.url", "/nowhere/zeta.git"),
        ("remote.alpha.fetch", "+refs/heads/*:refs/remotes/alpha/*"),
        ("remote.Mid.pushurl", "/nowhere/mid.git"),
        ("remote.a.b.url", "/nowhere/ab.git"),
        ("remote.pushDefault", "origin"),
    ] {
        git(&repo, ["config", key, value]);
    }
    assert_eq!(check("several"), ["Mid", "a.b", "alpha", "origin", "zeta"]);
    append(&repo, "[remote \"/slash\"]\n\turl = /nowhere/slash.git\n");
    check("a name with a slash first");
    let included = lab.path("remotes.config");
    fs::write(&included, "[remote \"included\"]\n\turl = /nowhere/i.git\n").unwrap();
    git(&repo, ["config", "include.path", text(&included)]);
    let home = std::env::var_os("HOME").unwrap();
    let global = Path::new(&home).join(".gitconfig");
    fs::write(
        &global,
        "[remote \"origin\"]\n\tfetch = x\n[remote \"global\"]\n\turl = g\n",
    )
    .unwrap();
    let found = check("included and global");
    assert!(found.contains(&"included".to_owned()) && found.contains(&"global".to_owned()));
    fs::remove_file(global).unwrap();
}
