//! Ref updates made in the process, against `git update-ref`: the same
//! update in two equal repositories has to leave the same refs, reflogs
//! and files, and whatever `git` refuses has to be refused by `git`.

use std::cell::{Cell, RefCell};

use super::environment::{Stage, Variables, staged_in};
use super::objects::absent;
use super::written::{Form, Snapshot, Twin, agree_written, assert_same, compare_written, snapshot};
use super::*;
use crate::error::Error;
use crate::git::Expected;

const REF_NAMESPACE: &str = "a ref outside refs/heads and refs/remotes";
const NOT_A_REF: &str = "not a full ref name";
const DECOMPOSED: &str = "argument is not precomposed";
const ODD_ID: &str = "an object id git reads in its own way";
const SHORT_ZERO: &str = "git takes forty zeros for an absent ref";
const ODD_MESSAGE: &str = "a reflog message git would rewrite or refuse";
const HOOK: &str = "a reference-transaction hook";
const MISSING: &str = "the library does not find the object";
const NOT_FOR_A_BRANCH: &str = "a branch holds a commit only";
const SYMBOLIC: &str = "the ref is symbolic";
const UNEXPECTED: &str = "the ref does not hold what is expected";
const HEAD_CHAIN: &str = "HEAD reaches the ref through another symbolic ref";
const IN_THE_WAY: &str = "a file or a directory is in the way of the ref";
const PACKED_IN_THE_WAY: &str = "a packed ref is in the way of the ref";
const LOCKED: &str = "a lock file of the ref store exists";
const HEAD_CHANGED: &str = "HEAD changed while the ref was locked";
const REF_CHANGED: &str = "the ref changed before it was locked";
const SAME_THROUGH_HEAD: &str = "HEAD names the ref, which holds the value already";
const UNREADY_LOG: &str = "a reflog of HEAD or of its branch is not there to append to";
const EMPTY_TOP: &str = "no loose ref keeps the directory of the refs";
const REF_LOG: &str = "reflogs are not written by the default rule";
const SYNCED: &str = "files are synced by configuration";
const LOCK_TIMEOUTS: &str = "lock timeouts are configured";
const IDENTITY: &str = "a committer identity git would make up, rewrite or refuse";
const DATED: &str = "the committer date is set";
const ZONE: &str = "a time zone the library does not vouch for";
const INCLUDES: &str = "configuration includes";
const CONFIGURED_HOOK: &str = "a hook the configuration defines";
const MANY_PACKED_REFS: &str = "a large packed-refs file";

pub(super) const MAIN: &str = "refs/heads/main";
pub(super) const SIDE: &str = "refs/heads/side";
pub(super) const UNRELATED: &str = "refs/heads/unrelated";

/// The library, under a time zone it can tell; where it cannot, `git`
/// writes every reflog line. The harness sets `TZ=UTC`, so only a case
/// that sets another zone finds `git` here.
pub(super) fn by_library() -> Expect {
    let named = crate::git::facts::zone_is_named(
        std::env::var_os("TZ").as_deref(),
        std::env::var_os("TZDIR").is_some(),
    );
    if named && jiff::tz::TimeZone::try_system().is_ok() {
        Expect::Library
    } else {
        Expect::Git(ZONE)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Update<'a> {
    pub(super) name: &'a str,
    pub(super) new: &'a str,
    pub(super) expected: Expected<'a>,
    pub(super) message: Option<&'a str>,
}

impl<'a> Update<'a> {
    pub(super) fn of(name: &'a str, new: &'a str, expected: Expected<'a>) -> Self {
        Self {
            name,
            new,
            expected,
            message: Some("an update for a test"),
        }
    }

    pub(super) fn said(self, message: Option<&'a str>) -> Self {
        Self { message, ..self }
    }

    pub(super) fn run(&self, repo: &GitRepo) -> Result<()> {
        repo.update_ref(self.name, self.new, self.expected, self.message)
    }
}

/// The id the ref of exactly this name resolves to.
pub(super) fn tip(repo: &GitRepo, name: &str) -> Option<String> {
    let found = repo
        .run_unchecked(["rev-parse", "--verify", "-q", name])
        .unwrap();
    found.success().then(|| found.stdout.trim().to_owned())
}

pub(super) fn log_file(repo: &GitRepo, name: &str) -> PathBuf {
    let path = git(repo, ["rev-parse", "--git-path", &format!("logs/{name}")]);
    repo.root.join(path)
}

/// The lines of the reflog of `name` in the work tree of `repo`.
pub(super) fn log(repo: &GitRepo, name: &str) -> Vec<String> {
    let content = fs::read(log_file(repo, name)).unwrap_or_default();
    let content = String::from_utf8(content).unwrap();
    content.split_inclusive('\n').map(str::to_owned).collect()
}

/// The update is made by the library and leaves what `git` leaves.
pub(super) fn done(twin: &Twin, update: Update<'_>) {
    let made = agree_written(twin, by_library(), |repo| update.run(repo));
    assert_eq!(made, Ok(()), "{update:?}");
    assert_eq!(
        tip(&twin.library, update.name).as_deref(),
        Some(update.new),
        "{update:?}"
    );
}

/// The update is left to `git` for `doubt`, with whatever `git` makes of it.
pub(super) fn left(
    twin: &Twin,
    doubt: &'static str,
    update: Update<'_>,
) -> std::result::Result<(), String> {
    agree_written(twin, Expect::Git(doubt), |repo| update.run(repo))
}

/// The files of a repository. `git` leaves the directories it made for a
/// lock it then did not take.
pub(super) fn files(repo: &GitRepo) -> Snapshot {
    let mut found = snapshot(repo);
    found.state.retain(|name, _| !name.ends_with('/'));
    found
}

/// `git` refuses the update, and no file has changed in either repository.
pub(super) fn refused(twin: &Twin, doubt: &'static str, update: Update<'_>) -> String {
    let before = files(&twin.library);
    let refusal = left(twin, doubt, update);
    let what = format!("changed by {update:?}");
    assert_same(&files(&twin.library), &before, &what);
    refusal.expect_err(&format!("{update:?}"))
}

/// A commit of the fixture other than `old`.
fn another<'a>(lab: &'a Lab, old: &str) -> &'a str {
    match lab.id("first") == old {
        true => lab.id("second"),
        false => lab.id("first"),
    }
}

/// A compare-and-swap of `name` to another commit by the library; whether
/// the reflog of `HEAD` grew with the one of the ref is as `through_head`.
fn swapped(lab: &Lab, twin: &Twin, name: &str, through_head: bool) {
    let repo = &twin.library;
    let old = tip(repo, name).unwrap();
    let new = another(lab, &old);
    let (head, branch) = (log(repo, "HEAD"), log(repo, name));
    done(twin, Update::of(name, new, Expected::Value(&old)));
    let (head_now, branch_now) = (log(repo, "HEAD"), log(repo, name));
    assert_eq!(branch_now.len(), branch.len() + 1, "{name}");
    let line = branch_now.last().unwrap();
    assert!(line.starts_with(&format!("{old} {new} Lab <lab@example.invalid> ")));
    assert!(line.ends_with("\tan update for a test\n"), "{line:?}");
    if through_head {
        assert_eq!(head_now.len(), head.len() + 1, "{name}");
        assert_eq!(head_now.last(), Some(line), "{name}");
    } else {
        assert_eq!(head_now, head, "{name}");
    }
}

const SHAPES: [(&str, Form); 7] = [
    ("loose", Form::Loose),
    ("packed", Form::Packed),
    ("loose-over-packed", Form::Packed),
    ("linked", Form::Linked),
    ("main-of-linked", Form::MainOfLinked),
    ("detached", Form::Detached),
    ("separate-git-dir", Form::SeparateGitDir),
];

/// A pair of repositories in the shape of this name. In the two with a
/// linked work tree that one has `side` checked out.
fn shaped(lab: &Lab, label: &str, shape: &str, form: Form) -> Twin {
    let twin = Twin::of(lab, &format!("{label} {shape}"), form);
    for repo in twin.both() {
        match shape {
            "loose-over-packed" => {
                for (name, id) in [(MAIN, "third"), (UNRELATED, "second")] {
                    git(repo, ["update-ref", "-m", "over", name, lab.id(id)]);
                }
            }
            "linked" => {
                git(repo, ["symbolic-ref", "HEAD", SIDE]);
            }
            "main-of-linked" => {
                let linked = GitRepo::at(repo.root.parent().unwrap().join("linked"));
                git(&linked, ["symbolic-ref", "HEAD", SIDE]);
            }
            _ => {}
        }
    }
    twin
}

#[test]
fn updates_leave_what_git_leaves_in_every_shape() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        for (shape, form) in SHAPES {
            let twin = shaped(&lab, "shapes", shape, form);
            let repo = &twin.library;

            // The branch this work tree has checked out, another one, and
            // one that the other work tree has checked out.
            match shape {
                "detached" => swapped(&lab, &twin, MAIN, false),
                "linked" => {
                    swapped(&lab, &twin, SIDE, true);
                    swapped(&lab, &twin, MAIN, false);
                }
                "main-of-linked" => {
                    swapped(&lab, &twin, MAIN, true);
                    swapped(&lab, &twin, SIDE, false);
                }
                _ => swapped(&lab, &twin, MAIN, true),
            }
            swapped(&lab, &twin, UNRELATED, false);
            // Once more, now that the ref is a loose file in every shape.
            swapped(&lab, &twin, UNRELATED, false);

            // A branch that is not there, which `git` is told by forty
            // zeros whatever the length of an id.
            let first = lab.id("first");
            for name in ["refs/heads/new", "refs/heads/a/b/c"] {
                let create = Update::of(name, first, Expected::Absent);
                if format == "sha1" {
                    done(&twin, create);
                    let line = format!("{} {first} ", "0".repeat(40));
                    assert!(log(repo, name)[0].starts_with(&line), "{shape}");
                } else {
                    let refusal = refused(&twin, SHORT_ZERO, create);
                    assert!(refusal.contains("not a valid old SHA1"), "{refusal}");
                    done(&twin, Update::of(name, first, Expected::Any));
                }
                assert_eq!(log(repo, name).len(), 1, "{shape} {name}");
            }

            // A ref that is and is not there, whatever it holds. The
            // first one below `refs/remotes` is for `git` to make.
            let tracking = "refs/remotes/origin/x";
            let other = "refs/remotes/other/x/y";
            let update = Update::of("refs/remotes/first", first, Expected::Any);
            assert_eq!(left(&twin, EMPTY_TOP, update), Ok(()), "{shape}");
            done(&twin, Update::of(tracking, first, Expected::Any));
            done(&twin, Update::of(tracking, lab.id("second"), Expected::Any));
            done(&twin, Update::of(other, first, Expected::Any));
            assert_eq!(log(repo, tracking).len(), 2, "{shape}");

            // The value a ref has is written without a trace, but for
            // the branch `HEAD` names: `git` notes that in the reflog of
            // `HEAD`, and in no other.
            let checked_out = match shape {
                "detached" => None,
                "linked" => Some(SIDE),
                _ => Some(MAIN),
            };
            for name in [MAIN, SIDE, UNRELATED, tracking] {
                let before = snapshot(repo);
                let head = log(repo, "HEAD");
                let held = tip(repo, name).unwrap();
                let same = [
                    Update::of(name, &held, Expected::Value(&held)),
                    Update::of(name, &held, Expected::Any),
                ];
                if checked_out == Some(name) {
                    for (times, update) in same.into_iter().enumerate() {
                        assert_eq!(left(&twin, SAME_THROUGH_HEAD, update), Ok(()));
                        let head_now = log(repo, "HEAD");
                        assert_eq!(head_now.len(), head.len() + times + 1, "{shape}");
                        let line = head_now.last().unwrap();
                        assert!(line.starts_with(&format!("{held} {held} ")), "{line:?}");
                    }
                    assert_eq!(log(repo, name).len(), log(&twin.git, name).len());
                } else {
                    for update in same {
                        done(&twin, update);
                    }
                    assert_same(&snapshot(repo), &before, shape);
                }
            }

            // Without a message the line ends after the zone.
            let old = tip(repo, UNRELATED).unwrap();
            let new = another(&lab, &old);
            done(
                &twin,
                Update::of(UNRELATED, new, Expected::Value(&old)).said(None),
            );
            let logged = log(repo, UNRELATED);
            let line = logged.last().unwrap();
            assert!(!line.contains('\t'), "{line:?}");
            let zone = line.trim_end().rsplit(' ').next().unwrap();
            assert!(zone.len() == 5 && zone.starts_with(['+', '-']), "{line:?}");

            for message in [
                "workspace-mgr task create 20260101-000000-a-task",
                "workspace-mgr publish for 20260101-000000-a-task",
                "record push for 20260101-000000-a-task",
                "workspace-mgr refresh from origin/main",
                "workspace-mgr refresh rollback",
                "\u{fc}ml\u{e4}ut: 100% \"quoted\" <and> \\ more",
            ] {
                let old = tip(repo, UNRELATED).unwrap();
                let new = another(&lab, &old);
                let update = Update::of(UNRELATED, new, Expected::Value(&old));
                done(&twin, update.said(Some(message)));
                let logged = log(repo, UNRELATED);
                let line = logged.last().unwrap();
                assert!(line.ends_with(&format!("\t{message}\n")), "{line:?}");
            }
        }
    }
}

/// A branch that `HEAD` names before it exists gets both reflogs with its
/// first value. The library begins no reflog through `HEAD`.
#[test]
fn an_unborn_branch_is_created_through_head() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let twin = Twin::of(&lab, "unborn", Form::Loose);
        for repo in twin.both() {
            git(repo, ["symbolic-ref", "HEAD", "refs/heads/unborn"]);
        }
        let head = log(&twin.library, "HEAD").len();
        let update = Update::of("refs/heads/unborn", lab.id("first"), Expected::Any);
        assert_eq!(left(&twin, UNREADY_LOG, update), Ok(()));
        done(
            &twin,
            Update::of("refs/heads/apart", lab.id("first"), Expected::Any),
        );
        assert_eq!(log(&twin.library, "HEAD").len(), head + 1);
        assert_eq!(log(&twin.library, "refs/heads/unborn").len(), 1);
        done(
            &twin,
            Update::of("refs/heads/unborn", lab.id("second"), Expected::Any),
        );
        assert_eq!(log(&twin.library, "HEAD").len(), head + 2);
    }
}

#[test]
fn updates_git_refuses_are_refused_by_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let other_format = Lab::new(FORMATS[usize::from(format == "sha1")]);
        let (first, merge) = (lab.id("first"), lab.id("merge"));
        for form in [Form::Loose, Form::Packed] {
            let at = format!("{format} {form:?}");
            let twin = Twin::of(&lab, &format!("refused {form:?}"), form);
            keep_remotes(&twin, first);
            let value = |name, new, old| Update::of(name, new, Expected::Value(old));

            // The ref holds another value, or none.
            let refusal = refused(&twin, UNEXPECTED, value(MAIN, first, first));
            let told = format!("cannot lock ref '{MAIN}': is at {merge} but expected {first}");
            assert!(refusal.contains(&told), "{at}: {refusal}");
            let refusal = refused(&twin, UNEXPECTED, value(SIDE, first, merge));
            assert!(refusal.contains("but expected"), "{at}: {refusal}");
            let none = "refs/heads/none";
            let refusal = refused(&twin, UNEXPECTED, value(none, first, first));
            assert!(refusal.contains("unable to resolve reference"), "{refusal}");
            let tracking = "refs/remotes/origin/none";
            refused(&twin, UNEXPECTED, value(tracking, first, first));

            // A ref that is there cannot be created, also not with the
            // value it has.
            let exists = match format {
                "sha1" => (UNEXPECTED, "reference already exists"),
                _ => (SHORT_ZERO, "not a valid old SHA1"),
            };
            for new in [first, merge] {
                let create = Update::of(MAIN, new, Expected::Absent);
                let refusal = refused(&twin, exists.0, create);
                assert!(refusal.contains(exists.1), "{at}: {refusal}");
            }
            let zeros = "0".repeat(first.len());
            let refusal = refused(&twin, ODD_ID, value(MAIN, first, &zeros));
            assert!(refusal.contains("reference already exists"), "{refusal}");

            // What a ref cannot hold.
            let nothing = absent(first);
            for name in ["refs/heads/new", MAIN, "refs/remotes/origin/new"] {
                let update = Update::of(name, &nothing, Expected::Any);
                let refusal = refused(&twin, MISSING, update);
                assert!(refusal.contains("nonexistent object"), "{at}: {refusal}");
            }
            for object in ["blob", "tree", "v1"] {
                for name in ["refs/heads/new", MAIN] {
                    let update = Update::of(name, lab.id(object), Expected::Any);
                    let refusal = refused(&twin, NOT_FOR_A_BRANCH, update);
                    assert!(refusal.contains("non-commit object"), "{at}: {refusal}");
                }
                let tracking = format!("refs/remotes/origin/{object}");
                done(&twin, Update::of(&tracking, lab.id(object), Expected::Any));
            }
            // Zeros for the new value ask `git` to delete.
            let zero = Update::of("refs/heads/new", &zeros, Expected::Any);
            assert_eq!(left(&twin, ODD_ID, zero), Ok(()), "{at}");

            // Ids in a form the callers never give: `git` reads some.
            let foreign = other_format.id("first");
            refused(&twin, ODD_ID, Update::of(MAIN, foreign, Expected::Any));
            refused(&twin, ODD_ID, value(MAIN, first, foreign));
            let upper = first.to_uppercase();
            let short = &first[..12];
            for (new, old, taken) in [
                (upper.as_str(), merge, true),
                (first, &merge.to_uppercase(), true),
                (short, merge, true),
                (first, &merge[..12], true),
                ("refs/heads/side", merge, true),
                (first, "refs/heads/main", true),
                (&format!(" {first}"), merge, false),
            ] {
                let made = left(&twin, ODD_ID, value(MAIN, new, old));
                assert_eq!(made.is_ok(), taken, "{at}: {new} over {old}: {made:?}");
                for repo in twin.both() {
                    git(repo, ["update-ref", MAIN, merge]);
                }
            }

            // Names the library does not write.
            for name in [
                "refs/tags/x",
                "refs/workspace-mgr/x",
                "refs/worktree/x",
                "refs/notes/x",
                "refs/x",
                "HEAD",
                "main",
                "heads/main",
                "",
            ] {
                let made = left(&twin, REF_NAMESPACE, Update::of(name, first, Expected::Any));
                assert_eq!(made.is_ok(), !name.is_empty(), "{at}: {name:?}: {made:?}");
            }
            for name in [
                "refs/heads/",
                "refs/heads/a..b",
                "refs/heads/.a",
                "refs/heads/a.lock",
                "refs/heads/a b",
                "refs/heads/a//b",
                "refs/heads/a/",
                "refs/remotes/a~1",
                "refs/heads/@{now}",
            ] {
                refused(&twin, NOT_A_REF, Update::of(name, first, Expected::Any));
            }
            let decomposed = "refs/heads/a\u{308}";
            let update = Update::of(decomposed, first, Expected::Any);
            assert_eq!(left(&twin, DECOMPOSED, update), Ok(()), "{at}");
            done(
                &twin,
                Update::of("refs/heads/\u{f6}/\u{4e2d}", first, Expected::Any),
            );
        }
    }
}

/// A loose ref below `refs/remotes`, without which the first update there
/// is left to `git`.
fn keep_remotes(twin: &Twin, id: &str) {
    for repo in twin.both() {
        git(repo, ["update-ref", "refs/remotes/kept", id]);
    }
}

fn config(twin: &Twin, key: &str, value: &str) {
    for repo in twin.both() {
        git(repo, ["config", key, value]);
    }
}

#[test]
fn updates_git_makes_in_its_own_way_are_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, second, merge) = (lab.id("first"), lab.id("second"), lab.id("merge"));
        let fresh = |name: &str| {
            let twin = Twin::of(&lab, name, Form::Loose);
            keep_remotes(&twin, first);
            twin
        };
        let any = |name, new| Update::of(name, new, Expected::Any);

        // `git` follows a symbolic ref and writes what it names.
        let twin = fresh("symbolic");
        for name in ["refs/heads/sym", "refs/heads/sym2"] {
            let update = Update::of(name, first, Expected::Value(merge));
            assert_eq!(left(&twin, SYMBOLIC, update), Ok(()), "{format}");
            assert_eq!(tip(&twin.library, MAIN).as_deref(), Some(first));
            let back = Update::of(name, merge, Expected::Any);
            assert_eq!(left(&twin, SYMBOLIC, back), Ok(()), "{format}");
        }
        // `HEAD` names the branch by way of another name.
        for through in ["refs/heads/sym", "refs/heads/sym2"] {
            for repo in twin.both() {
                git(repo, ["symbolic-ref", "HEAD", through]);
            }
            let update = Update::of(MAIN, first, Expected::Value(merge));
            assert_eq!(left(&twin, HEAD_CHAIN, update), Ok(()), "{format}");
            assert_eq!(left(&twin, HEAD_CHAIN, any(MAIN, merge)), Ok(()));
            // Another branch is none of that.
            done(&twin, any("refs/heads/apart", first));
        }

        // `git` writes a message on one line with single spaces.
        let twin = fresh("messages");
        let mut old = tip(&twin.library, UNRELATED).unwrap();
        for message in [
            "a\tb", "a\nb", "a\r\nb", "a  b", " a", "a ", "a\n", " ", "\n", "a\u{7f}b", "a\u{1}b",
        ] {
            let new = another(&lab, &old);
            let update = Update::of(UNRELATED, new, Expected::Value(&old));
            let made = left(&twin, ODD_MESSAGE, update.said(Some(message)));
            assert_eq!(made, Ok(()), "{format} {message:?}");
            old = new.to_owned();
        }
        let update = any(UNRELATED, another(&lab, &old)).said(Some(""));
        let refusal = refused(&twin, ODD_MESSAGE, update);
        assert!(refusal.contains("empty message"), "{refusal}");

        // The rule for reflogs: only the default one is the library's.
        for (value, doubt) in [("false", REF_LOG), ("always", REF_LOG), ("0", REF_LOG)] {
            let twin = fresh(&format!("reflogs {value}"));
            config(&twin, "core.logAllRefUpdates", value);
            for name in [MAIN, UNRELATED, "refs/heads/new", "refs/remotes/o/new"] {
                assert_eq!(left(&twin, doubt, any(name, first)), Ok(()), "{value}");
            }
        }
        for value in ["true", "yes", "ON", "1"] {
            let twin = fresh(&format!("reflogs {value}"));
            config(&twin, "core.logAllRefUpdates", value);
            for name in [MAIN, UNRELATED, "refs/heads/new", "refs/remotes/o/new"] {
                done(&twin, any(name, first));
            }
        }
        let twin = fresh("reflogs unset");
        for repo in twin.both() {
            repo.run_unchecked(["config", "--unset-all", "core.logAllRefUpdates"])
                .unwrap();
            assert!(
                !repo
                    .run_unchecked(["config", "core.logAllRefUpdates"])
                    .unwrap()
                    .success()
            );
        }
        for name in [MAIN, UNRELATED, "refs/heads/new", "refs/remotes/o/new"] {
            done(&twin, any(name, first));
        }

        let twin = fresh("lock timeout");
        config(&twin, "core.filesRefLockTimeout", "0");
        assert_eq!(left(&twin, LOCK_TIMEOUTS, any(MAIN, first)), Ok(()));
        let twin = fresh("packed timeout");
        config(&twin, "core.packedRefsTimeout", "0");
        assert_eq!(left(&twin, LOCK_TIMEOUTS, any(MAIN, first)), Ok(()));
        let twin = fresh("synced");
        config(&twin, "core.fsync", "reference");
        assert_eq!(left(&twin, SYNCED, any(MAIN, first)), Ok(()));

        // A name below a ref, and a name above one. The reflogs stand in
        // the way as the refs do, also once the refs are packed; without
        // them only the packed file tells.
        for (label, form, logged, doubt) in [
            ("loose", Form::Loose, true, IN_THE_WAY),
            ("packed", Form::Packed, true, IN_THE_WAY),
            ("unlogged", Form::Packed, false, PACKED_IN_THE_WAY),
        ] {
            let twin = Twin::of(&lab, &format!("in the way {label}"), form);
            for repo in twin.both() {
                git(repo, ["update-ref", "refs/heads/deep/er/leaf", first]);
                git(repo, ["update-ref", "refs/remotes/o/leaf", first]);
                if form == Form::Packed {
                    git(repo, ["pack-refs", "--all"]);
                }
                if !logged {
                    fs::remove_dir_all(repo.root.join(".git/logs")).unwrap();
                }
            }
            keep_remotes(&twin, first);
            for name in [
                "refs/heads/main/below",
                "refs/heads/main/far/below",
                "refs/heads/deep/er/leaf/below",
                "refs/heads/deep/er",
                "refs/heads/deep",
                "refs/remotes/o",
                "refs/remotes/o/leaf/below",
            ] {
                let refusal = refused(&twin, doubt, any(name, first));
                assert!(
                    refusal.contains("exists; cannot create"),
                    "{name}: {refusal}"
                );
            }
            done(&twin, any("refs/heads/deep/er/twig", first));
            done(&twin, any("refs/heads/deep/leaf", first));
        }

        // Empty directories where the files belong: `git` removes them.
        let twin = fresh("directories");
        for repo in twin.both() {
            let common = repo.root.join(".git");
            fs::create_dir_all(common.join("refs/heads/hollow/er")).unwrap();
            fs::create_dir_all(common.join("logs/refs/heads/echo/er")).unwrap();
        }
        for name in ["refs/heads/hollow", "refs/heads/echo"] {
            assert_eq!(left(&twin, IN_THE_WAY, any(name, first)), Ok(()), "{name}");
            done(&twin, any(name, second));
        }

        // No directory for reflogs yet.
        let twin = fresh("no logs");
        for repo in twin.both() {
            fs::remove_dir_all(repo.root.join(".git/logs")).unwrap();
        }
        for name in [UNRELATED, "refs/heads/new/er", "refs/remotes/o/new"] {
            done(&twin, any(name, first));
        }
        for repo in twin.both() {
            fs::remove_dir_all(repo.root.join(".git/logs/refs")).unwrap();
        }
        done(&twin, any(UNRELATED, second));
        // Through `HEAD` the library goes on with reflogs, and begins none.
        assert_eq!(left(&twin, UNREADY_LOG, any(MAIN, first)), Ok(()));
        done(&twin, any(MAIN, second));

        // A repository shared with a group says so in its own file.
        for value in ["group", "0664", "all", "0600"] {
            let twin = fresh(&format!("shared {value}"));
            config(&twin, "core.sharedRepository", value);
            for name in [MAIN, UNRELATED, "refs/heads/new/er", "refs/remotes/o/new"] {
                done(&twin, any(name, first));
                done(&twin, any(name, second));
            }
        }
    }
}

/// A lock that is there, held or left behind, is answered by `git`: it
/// waits and refuses in its words, and goes on past the one of the packed
/// refs.
#[test]
fn a_lock_that_is_there_is_left_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, merge) = (lab.id("first"), lab.id("merge"));
        for (lock, name, taken) in [
            ("refs/heads/unrelated.lock", UNRELATED, false),
            ("refs/heads/main.lock", MAIN, false),
            ("HEAD.lock", MAIN, false),
            ("packed-refs.lock", UNRELATED, true),
            ("packed-refs.lock", MAIN, true),
            ("refs/heads/fresh.lock", "refs/heads/fresh", false),
        ] {
            for form in [Form::Loose, Form::Packed] {
                let label = format!("locked {} {name} {form:?}", lock.replace('/', " "));
                let twin = Twin::of(&lab, &label.replace('/', " "), form);
                for repo in twin.both() {
                    fs::write(repo.root.join(".git").join(lock), "").unwrap();
                }
                let update = Update::of(name, first, Expected::Any);
                let before = files(&twin.library);
                let made = compare_written(&twin, |repo| update.run(repo));
                let made = made.routed(Expect::Git(LOCKED)).timed().result;
                assert_eq!(made.is_ok(), taken, "{label}: {made:?}");
                if let Err(refusal) = made {
                    assert!(refusal.contains(".lock': File exists"), "{refusal}");
                    assert_same(&files(&twin.library), &before, &label);
                    let held = (name == MAIN).then_some(merge);
                    if name != "refs/heads/fresh" {
                        assert!(held.is_none() || tip(&twin.library, name).as_deref() == held);
                    }
                }
                // Another ref is not held up, but through `HEAD`.
                if lock != "packed-refs.lock" {
                    done(&twin, Update::of(SIDE, first, Expected::Any));
                }
            }
        }
    }
}

/// `git` keeps `refs/heads` and `refs/remotes` when nothing is left in
/// them, as after packing; the library would remove them with a lock it
/// gives up. So the first update there is the one of `git`.
#[test]
fn a_directory_git_keeps_is_not_emptied() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, second) = (lab.id("first"), lab.id("second"));
        let leaf = "refs/heads/deep/er/leaf";
        let tracking = "refs/remotes/o/leaf";
        let packed = |name: &str| {
            let twin = Twin::of(&lab, name, Form::Loose);
            for repo in twin.both() {
                git(repo, ["symbolic-ref", "-d", "refs/heads/sym"]);
                git(repo, ["symbolic-ref", "-d", "refs/heads/sym2"]);
                git(repo, ["update-ref", leaf, first]);
                git(repo, ["update-ref", tracking, first]);
                git(repo, ["pack-refs", "--all"]);
                for top in ["refs/heads", "refs/remotes"] {
                    let entries = fs::read_dir(repo.root.join(".git").join(top)).unwrap();
                    assert_eq!(entries.count(), 0, "{top}");
                }
            }
            twin
        };
        let tops = |twin: &Twin| {
            for repo in twin.both() {
                assert!(repo.root.join(".git/refs/heads").is_dir());
                assert!(repo.root.join(".git/refs/remotes").is_dir());
            }
        };
        for (index, name) in [leaf, SIDE, tracking].into_iter().enumerate() {
            let held = tip(&lab.repo, name).unwrap_or(first.to_owned());
            let other = another(&lab, &held);
            for (label, update) in [
                ("same", Update::of(name, &held, Expected::Any)),
                ("same swap", Update::of(name, &held, Expected::Value(&held))),
                ("set", Update::of(name, other, Expected::Any)),
                ("swap", Update::of(name, other, Expected::Value(&held))),
            ] {
                let twin = packed(&format!("emptied {index} {label}"));
                // `HEAD` names no branch of these.
                assert_eq!(left(&twin, EMPTY_TOP, update), Ok(()), "{name} {label}");
                tops(&twin);
            }
        }
        for (index, name) in ["refs/heads/x/y/z", "refs/heads/flat", "refs/remotes/p/q"]
            .into_iter()
            .enumerate()
        {
            let twin = packed(&format!("emptied new {index}"));
            let update = Update::of(name, first, Expected::Any);
            assert_eq!(left(&twin, EMPTY_TOP, update), Ok(()), "{name}");
            tops(&twin);
        }

        // Once a loose ref is there the library goes on, also for a ref
        // that is packed and whose own directories are missing or empty.
        let twin = packed("emptied then kept");
        for repo in twin.both() {
            git(repo, ["update-ref", "refs/heads/kept", first]);
            git(repo, ["update-ref", "refs/remotes/kept", first]);
            fs::create_dir_all(repo.root.join(".git/refs/remotes/o")).unwrap();
            fs::create_dir_all(repo.root.join(".git/refs/heads/hollow/er")).unwrap();
        }
        for name in [leaf, SIDE, tracking] {
            let held = tip(&twin.library, name).unwrap();
            done(&twin, Update::of(name, &held, Expected::Any));
            done(&twin, Update::of(name, &held, Expected::Value(&held)));
            done(&twin, Update::of(name, second, Expected::Value(&held)));
        }
        done(
            &twin,
            Update::of("refs/heads/hollow/er/leaf", first, Expected::Any),
        );
        // A directory with nothing but the way to the ref keeps nothing.
        for repo in twin.both() {
            git(repo, ["pack-refs", "--all"]);
            fs::create_dir_all(repo.root.join(".git/refs/heads/deep/er")).unwrap();
        }
        let update = Update::of(leaf, second, Expected::Any);
        assert_eq!(left(&twin, EMPTY_TOP, update), Ok(()));
        tops(&twin);
    }
}

/// Names that differ only in case are one file on some file systems.
#[test]
fn a_name_in_another_case_is_written_as_git_writes_it() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, second) = (lab.id("first"), lab.id("second"));
        fs::write(lab.path("Case Probe"), "").unwrap();
        let folded = lab.path("case probe").exists();
        for packed in [false, true] {
            let twin = Twin::of(&lab, &format!("case {packed}"), Form::Loose);
            for repo in twin.both() {
                git(repo, ["update-ref", "refs/heads/Topic", first]);
                if packed {
                    git(repo, ["pack-refs", "--all"]);
                }
            }
            let name = "refs/heads/topic";
            // A file answers to both names, a packed record to its own.
            let found = folded && !packed;
            let swap = Update::of(name, second, Expected::Value(first));
            let swapped = compare_written(&twin, |repo| swap.run(repo)).timed();
            let expect = match found {
                true => by_library(),
                false => Expect::Git(UNEXPECTED),
            };
            assert_eq!(swapped.routed(expect).result.is_ok(), found, "{format}");
            done(&twin, Update::of(name, first, Expected::Any));
            done(&twin, Update::of(name, second, Expected::Value(first)));
        }
    }
}

thread_local! {
    /// The ref the meddlers below act on.
    static TARGET: Cell<&'static str> = const { Cell::new("") };
    /// An id the ref does not hold.
    static OTHER: RefCell<String> = const { RefCell::new(String::new()) };
}

fn replace_head(root: &Path) {
    let head = root.join(".git/HEAD");
    let content = fs::read(&head).unwrap();
    let copy = root.join(".git/HEAD.copy");
    fs::write(&copy, content).unwrap();
    fs::rename(copy, head).unwrap();
}

fn move_ref(root: &Path) {
    let file = root.join(".git").join(TARGET.get());
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, format!("{}\n", OTHER.with_borrow(String::clone))).unwrap();
}

fn pack_below(root: &Path) {
    let other = OTHER.with_borrow(String::clone);
    let record = format!("{other} {}/below\n", TARGET.get());
    let header = "# pack-refs with: peeled fully-peeled sorted \n";
    fs::write(root.join(".git/packed-refs"), format!("{header}{record}")).unwrap();
}

fn block_log(root: &Path) {
    fs::create_dir_all(root.join(".git/logs").join(TARGET.get())).unwrap();
}

fn see_locks(root: &Path) {
    let common = root.join(".git");
    let lock = |name: &str| common.join(format!("{name}.lock")).is_file();
    assert!(lock(TARGET.get()), "no lock of the ref");
    let head = fs::read_to_string(common.join("HEAD")).unwrap();
    assert_eq!(lock("HEAD"), head == format!("ref: {}\n", TARGET.get()));
    assert_eq!(lock("packed-refs"), common.join("packed-refs").exists());
}

/// What the library alone makes of an update, with `meddle` run while it
/// holds the locks.
fn library_alone(
    repo: &GitRepo,
    update: Update<'_>,
    meddle: fn(&Path),
) -> std::result::Result<std::result::Result<(), String>, &'static str> {
    crate::git::AFTER_REF_LOCKS.set(Some(meddle));
    let answer = (|| {
        let opened = library::Repo::open(&repo.root, Purpose::Replaced)?;
        let facts = repo.facts(&opened)?;
        opened.update_ref(
            update.name,
            update.new,
            update.expected,
            update.message,
            &facts,
        )
    })();
    assert!(
        crate::git::AFTER_REF_LOCKS.take().is_none(),
        "the ref was not locked: {:?}",
        answer.as_ref().err()
    );
    match answer {
        Ok(library::Outcome::Done(())) => Ok(Ok(())),
        Ok(library::Outcome::Failed(text)) => Ok(Err(text)),
        Err(doubt) => Err(doubt.0),
    }
}

/// What the library finds once it holds the locks makes it stand back,
/// and then it has written nothing and holds no lock.
#[test]
fn a_ref_found_changed_under_the_locks_is_left_as_it_is() {
    if !alone!() {
        return;
    }
    assert_eq!(by_library(), Expect::Library, "the harness sets a zone");
    type Meddler = (&'static str, fn(&Path), &'static str);
    let meddlers: [Meddler; 4] = [
        ("head", replace_head, HEAD_CHANGED),
        ("ref", move_ref, REF_CHANGED),
        ("packed", pack_below, PACKED_IN_THE_WAY),
        ("log", block_log, IN_THE_WAY),
    ];
    for format in FORMATS {
        let lab = Lab::new(format);
        let first = lab.id("first");
        OTHER.set(lab.id("side").to_owned());
        for form in [Form::Loose, Form::Packed] {
            for target in [MAIN, UNRELATED, "refs/heads/new/er"] {
                TARGET.set(target);
                let at = format!("{format} {form:?} {target}");
                let old = tip(&lab.repo, target);
                let expected = match &old {
                    Some(old) => Expected::Value(old),
                    None if format == "sha1" => Expected::Absent,
                    None => Expected::Any,
                };
                let update = Update::of(target, first, expected);

                // The locks are there while the library looks again.
                let twin = Twin::of(&lab, &format!("seen {form:?} {target}"), form);
                let made = library_alone(&twin.library, update, see_locks);
                assert_eq!(made, Ok(Ok(())), "{at}");
                assert_eq!(tip(&twin.library, target).as_deref(), Some(first), "{at}");

                for (name, meddle, doubt) in meddlers {
                    let exists = tip(&lab.repo, target).is_some();
                    // The reflog of a ref that exists is a file, and a
                    // file system stops whoever makes a directory of it.
                    // A packed-refs file that is locked is the library's.
                    // An update that expects nothing takes what it finds.
                    if (name == "log" && exists)
                        || (name == "packed" && form == Form::Packed)
                        || (name == "ref" && expected == Expected::Any)
                    {
                        continue;
                    }
                    let twin = Twin::of(&lab, &format!("{name} {form:?} {target}"), form);
                    meddle(&twin.git.root);
                    let made = library_alone(&twin.library, update, meddle);
                    assert_eq!(made, Err(doubt), "{at} {name}");
                    let what = format!("{at} {name}");
                    assert_same(&snapshot(&twin.library), &snapshot(&twin.git), &what);
                }
            }
        }
    }
}

#[cfg(unix)]
pub(super) fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// What fails after the library began to write is an error of the class
/// `git` gives, the ref is as it was, and `git` is not asked to try again.
#[cfg(unix)]
#[test]
fn a_reflog_that_cannot_be_written_fails_the_update() {
    if !alone!() {
        return;
    }
    let running_as_root = std::process::Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|output| output.stdout == b"0\n");
    assert_eq!(by_library(), Expect::Library, "the harness sets a zone");
    if running_as_root {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, merge) = (lab.id("first"), lab.id("merge"));
        let logs = |repo: &GitRepo| repo.root.join(".git/logs/refs/heads");
        let at = |name: &str| format!("{format} {name}");

        for name in ["refs/heads/unlogged", "refs/heads/un/logged/ref"] {
            let twin = Twin::of(&lab, &format!("unlogged {}", name.len()), Form::Loose);
            for repo in twin.both() {
                set_mode(&logs(repo), 0o555);
            }
            let before = twin.both().map(snapshot);
            let update = Update::of(name, first, Expected::Any);
            let by_git = with_backend(Choice::Subprocess, || update.run(&twin.git));
            let (by_library, taken) =
                routes(|| with_backend(Choice::Library, || update.run(&twin.library)));
            let after = twin.both().map(snapshot);
            let after_files = twin.both().map(files);
            for repo in twin.both() {
                set_mode(&logs(repo), 0o755);
            }
            assert_eq!(taken, [(Helper::RefUpdate, Route::Library)], "{}", at(name));
            let error = by_library.unwrap_err();
            assert!(!error.is_local_ref_lock(), "{}: {error}", at(name));
            let Error::Command {
                command,
                code,
                detail,
            } = &error
            else {
                panic!("{}: {error:?}", at(name));
            };
            assert_eq!((command.as_str(), *code), ("git", 128), "{}", at(name));
            let start =
                format!("fatal: update_ref failed for ref '{name}': Could not update reflog");
            assert!(detail.starts_with(&start), "{}: {detail}", at(name));
            match by_git.unwrap_err() {
                Error::Command { command, code, .. } => {
                    assert_eq!((command.as_str(), code), ("git", 128), "{}", at(name));
                }
                other => panic!("{}: {other:?}", at(name)),
            }
            // Neither has the ref, a line for it, or a lock. The library
            // has also removed the directories it made for the lock;
            // `git` leaves its own.
            let [by_git, by_library] = &after;
            assert_same(by_library, &before[1], &at(name));
            assert_same(&after_files[1], &after_files[0], &at(name));
            let left_by_git = by_git.state.contains_key("common/refs/heads/un/logged/");
            assert_eq!(left_by_git, name.contains("un/"), "{}", at(name));
            // Nothing is left that stops the next update.
            let _ = fs::remove_dir_all(twin.git.root.join(".git/refs/heads/un"));
            done(&twin, update);
        }

        // Through `HEAD` the library would append to the reflog of
        // `HEAD` before it finds that it cannot write the other one, so
        // it looks first, and the failure is the one of `git`.
        let twin = Twin::of(&lab, "unlogged head", Form::Loose);
        for repo in twin.both() {
            // A file that is there can be opened whatever its directory.
            fs::remove_file(logs(repo).join("main")).unwrap();
            set_mode(&logs(repo), 0o555);
        }
        let update = Update::of(MAIN, first, Expected::Value(merge));
        let refusal = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            refused(&twin, UNREADY_LOG, update)
        }));
        for repo in twin.both() {
            set_mode(&logs(repo), 0o755);
        }
        let refusal = refusal.unwrap();
        assert!(refusal.contains("update_ref failed for ref"), "{refusal}");
        for repo in twin.both() {
            assert_eq!(tip(repo, MAIN).as_deref(), Some(merge), "{}", at(MAIN));
        }
    }
}

pub(super) fn scratch(stage: &Stage) -> (tempfile::TempDir, Twin) {
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path().canonicalize().unwrap();
    let twin = Twin::copy(&stage.base.join("loose"), &base.join("twin"), Form::Loose);
    (directory, twin)
}

pub(super) fn home(stage: &Stage, name: &str, content: &str) -> Vec<(&'static str, String)> {
    let home = stage.base.join("home").join(name);
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(".gitconfig"), content).unwrap();
    vec![("HOME", text(&home).to_owned())]
}

fn hooks(stage: &Stage, name: &str, hook: bool) -> Vec<(&'static str, String)> {
    let directory = stage.base.join(name);
    fs::create_dir_all(&directory).unwrap();
    if hook {
        let file = directory.join("reference-transaction");
        fs::write(&file, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        set_mode(&file, 0o755);
    }
    let content = format!("[core]\n\thooksPath = {}\n", text(&directory));
    home(stage, name, &content)
}

/// The update of `unrelated` to another commit, and its reflog line.
fn swap_unrelated(stage: &Stage, twin: &Twin, expect: Expect) -> String {
    let old = tip(&twin.library, UNRELATED).unwrap();
    let new = match stage.id("first") == old {
        true => stage.id("second"),
        false => stage.id("first"),
    };
    let update = Update::of(UNRELATED, &new, Expected::Value(&old));
    let made = agree_written(twin, expect, |repo| update.run(repo));
    assert_eq!(made, Ok(()));
    log(&twin.library, UNRELATED).pop().unwrap()
}

fn forget_identity(twin: &Twin) {
    for repo in twin.both() {
        for key in ["user.name", "user.email"] {
            git(repo, ["config", "--unset-all", key]);
        }
    }
}

/// Adds refs to the packed refs of `repo`, after every ref it has, until
/// the file is longer than `length`.
fn pack_many(repo: &GitRepo, id: &str, length: u64) {
    let file = repo.root.join(".git/packed-refs");
    let mut content = fs::read_to_string(&file).unwrap();
    assert!(content.starts_with("# pack-refs with:") && content.contains(" sorted"));
    let mut number = content.matches(" refs/zz/bulk/").count();
    while content.len() as u64 <= length {
        content.push_str(&format!("{id} refs/zz/bulk/{number:06}\n"));
        number += 1;
    }
    fs::write(file, content).unwrap();
}

/// The library reads the packed refs in full where `git` searches them, so
/// beside a large file the update is left to `git`.
#[test]
fn an_update_beside_many_packed_refs_is_left_to_git() {
    if !alone!() {
        return;
    }
    let limit = library::LARGEST_PACKED_REFS;
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, second) = (lab.id("first"), lab.id("second"));
        let twin = Twin::of(&lab, "many packed refs", Form::Packed);
        let old = tip(&twin.library, UNRELATED).unwrap();
        let line = format!("{first} refs/zz/bulk/000000\n").len() as u64;
        for repo in twin.both() {
            pack_many(repo, first, limit - 2 * line);
            let length = fs::metadata(repo.root.join(".git/packed-refs"))
                .unwrap()
                .len();
            assert!(length <= limit && length > limit - 2 * line, "{length}");
            assert_eq!(tip(repo, "refs/zz/bulk/000000").as_deref(), Some(first));
        }
        // Just below the limit the library still makes the update.
        let new = another(&lab, &old);
        done(&twin, Update::of(UNRELATED, new, Expected::Value(&old)));
        let created = Update::of("refs/heads/beside", first, Expected::Absent);
        if format == "sha1" {
            done(&twin, created);
        }

        for repo in twin.both() {
            pack_many(repo, first, limit);
        }
        let back = Update::of(UNRELATED, &old, Expected::Value(new));
        assert_eq!(left(&twin, MANY_PACKED_REFS, back), Ok(()));
        assert_eq!(tip(&twin.library, UNRELATED).as_deref(), Some(&*old));
        // Refused updates are refused by `git`, with nothing written.
        assert_ne!(old, *first);
        let stale = Update::of(UNRELATED, second, Expected::Value(first));
        let refusal = refused(&twin, MANY_PACKED_REFS, stale);
        assert!(refusal.contains("cannot lock ref"), "{refusal}");
        assert_eq!(tip(&twin.library, UNRELATED).as_deref(), Some(&*old));
        let through_head = Update::of(MAIN, first, Expected::Any);
        assert_eq!(left(&twin, MANY_PACKED_REFS, through_head), Ok(()));
    }
}

/// What `git` reads outside the repository decides as it does for `git`.
#[test]
fn settings_outside_the_repository_decide_who_updates() {
    if !alone!() {
        return;
    }
    let name = "settings_outside_the_repository_decide_who_updates";
    let cases: [(&str, Variables); 10] = [
        ("nothing", |_| Vec::new()),
        // Git 2.54 and later runs it; an earlier one does not know it.
        ("configured-hook", |stage| {
            let hook = "[hook \"probe\"]\n\tevent = reference-transaction\n\tcommand = true\n";
            home(stage, "configured-hook", hook)
        }),
        ("no-reflogs", |stage| {
            home(stage, "no-reflogs", "[core]\n\tlogAllRefUpdates = false\n")
        }),
        ("reflogs", |stage| {
            home(stage, "reflogs", "[core]\n\tlogAllRefUpdates = true\n")
        }),
        ("hooks", |stage| hooks(stage, "hooks", true)),
        ("no-hook", |stage| hooks(stage, "no-hook", false)),
        ("synced", |stage| {
            home(stage, "synced", "[core]\n\tfsync = reference\n")
        }),
        ("identity", |stage| {
            let identity = "[user]\n\tname = Global Body\n\temail = global@example.invalid\n";
            home(stage, "identity", identity)
        }),
        ("no-identity", |_| Vec::new()),
        ("include", |stage| {
            let included = stage.base.join("included.config");
            fs::write(&included, "[outside]\n\tkey = value\n").unwrap();
            let content = format!("[include]\n\tpath = {}\n", text(&included));
            home(stage, "include", &content)
        }),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    let (_directory, twin) = scratch(&stage);
    let line = match case.as_str() {
        "nothing" | "reflogs" | "no-hook" => swap_unrelated(&stage, &twin, by_library()),
        "no-reflogs" => {
            // The repository's own file says the same again, and wins.
            let line = swap_unrelated(&stage, &twin, Expect::Git(REF_LOG));
            for repo in twin.both() {
                git(repo, ["config", "--unset-all", "core.logAllRefUpdates"]);
            }
            // A log that is there `git` goes on with; it begins none.
            assert_eq!(
                swap_unrelated(&stage, &twin, Expect::Git(REF_LOG)).len(),
                line.len()
            );
            let first = stage.id("first");
            let update = Update::of("refs/heads/new", &first, Expected::Any);
            assert_eq!(left(&twin, REF_LOG, update), Ok(()));
            assert!(!log_file(&twin.library, "refs/heads/new").exists());
            line
        }
        "hooks" => swap_unrelated(&stage, &twin, Expect::Git(HOOK)),
        "configured-hook" => swap_unrelated(&stage, &twin, Expect::Git(CONFIGURED_HOOK)),
        "synced" => swap_unrelated(&stage, &twin, Expect::Git(SYNCED)),
        "identity" => {
            forget_identity(&twin);
            let line = swap_unrelated(&stage, &twin, by_library());
            assert!(
                line.contains(" Global Body <global@example.invalid> "),
                "{line:?}"
            );
            return;
        }
        // `git` makes one up from the account and the host, where the
        // machine has them.
        "no-identity" => {
            forget_identity(&twin);
            let old = tip(&twin.library, UNRELATED).unwrap();
            let first = stage.id("first");
            let update = Update::of(UNRELATED, &first, Expected::Value(&old));
            if left(&twin, IDENTITY, update).is_ok() {
                let line = log(&twin.library, UNRELATED).pop().unwrap();
                assert!(!line.contains("Lab <lab@example.invalid>"), "{line:?}");
            }
            return;
        }
        "include" => swap_unrelated(&stage, &twin, Expect::Git(INCLUDES)),
        other => panic!("{other}"),
    };
    assert!(line.contains(" Lab <lab@example.invalid> "), "{line:?}");
}

/// The reflog line names who `git` would name, at the time and in the zone
/// `git` would write.
#[test]
fn the_reflog_line_carries_the_identity_and_the_zone_git_writes() {
    if !alone!() {
        return;
    }
    let name = "the_reflog_line_carries_the_identity_and_the_zone_git_writes";
    let cases: [(&str, Variables); 17] = [
        // White space of Unicode at an end: `git` keeps it, the library
        // would trim it away.
        ("wide", |_| {
            vec![(
                "GIT_COMMITTER_NAME",
                "\u{5c71}\u{7530} \u{592a}\u{90ce}\u{3000}".to_owned(),
            )]
        }),
        ("unbroken", |_| {
            vec![
                ("GIT_COMMITTER_NAME", "\u{a0}A\u{a0}".to_owned()),
                ("GIT_COMMITTER_EMAIL", "\u{a0}e@x\u{a0}".to_owned()),
            ]
        }),
        ("next-line", |_| {
            vec![("GIT_COMMITTER_NAME", "A\u{85}".to_owned())]
        }),
        ("separator", |_| {
            vec![("GIT_COMMITTER_EMAIL", "\u{2028}e@x".to_owned())]
        }),
        ("only-space", |_| {
            vec![("GIT_COMMITTER_NAME", "\u{a0}".to_owned())]
        }),
        ("inside", |_| {
            vec![("GIT_COMMITTER_NAME", "A\u{a0}B\u{3000}C".to_owned())]
        }),
        ("rule", |_| {
            vec![("TZ", "EST5EDT,M3.2.0,M11.1.0".to_owned())]
        }),
        ("negative", |_| {
            vec![("TZ", "<-03>3<-02>,M3.5.0/-2,M10.5.0/-1".to_owned())]
        }),
        ("directory", |stage| {
            vec![
                ("TZ", "Asia/Tokyo".to_owned()),
                ("TZDIR", super::facts::other_zones(stage)),
            ]
        }),
        ("committer", |_| {
            vec![
                ("GIT_COMMITTER_NAME", "Env Body".to_owned()),
                ("GIT_COMMITTER_EMAIL", "env@example.invalid".to_owned()),
            ]
        }),
        ("name", |_| {
            vec![("GIT_COMMITTER_NAME", "Env Body".to_owned())]
        }),
        ("author", |_| {
            vec![
                ("GIT_AUTHOR_NAME", "Author Body".to_owned()),
                ("GIT_AUTHOR_EMAIL", "author@example.invalid".to_owned()),
                ("GIT_AUTHOR_DATE", "@1600000000 +0100".to_owned()),
            ]
        }),
        ("dated", |_| {
            vec![("GIT_COMMITTER_DATE", "@1700000000 +0000".to_owned())]
        }),
        ("inherited", |_| vec![("TZ", UNSET.to_owned())]),
        ("UTC", |_| vec![("TZ", "UTC".to_owned())]),
        ("Asia/Kolkata", |_| vec![("TZ", "Asia/Kolkata".to_owned())]),
        ("America/New_York", |_| {
            vec![("TZ", "America/New_York".to_owned())]
        }),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    let (_directory, twin) = scratch(&stage);
    let lab = " Lab <lab@example.invalid> ";
    let zone_of = |line: &str| {
        let head = line.split('\t').next().unwrap();
        head.rsplit(' ').next().unwrap().to_owned()
    };
    let kept = |name: &str, email: &str| {
        let line = swap_unrelated(&stage, &twin, Expect::Git(IDENTITY));
        assert!(line.contains(&format!(" {name} <{email}> ")), "{line:?}");
    };
    let mail = "lab@example.invalid";
    match case.as_str() {
        "wide" => kept("\u{5c71}\u{7530} \u{592a}\u{90ce}\u{3000}", mail),
        "unbroken" => kept("\u{a0}A\u{a0}", "\u{a0}e@x\u{a0}"),
        "next-line" => kept("A\u{85}", mail),
        "separator" => kept("Lab", "\u{2028}e@x"),
        "only-space" => kept("\u{a0}", mail),
        "inside" => {
            let line = swap_unrelated(&stage, &twin, by_library());
            assert!(
                line.contains(" A\u{a0}B\u{3000}C <lab@example.invalid> "),
                "{line:?}"
            );
        }
        "committer" => {
            let line = swap_unrelated(&stage, &twin, by_library());
            assert!(
                line.contains(" Env Body <env@example.invalid> "),
                "{line:?}"
            );
        }
        "name" => {
            let line = swap_unrelated(&stage, &twin, by_library());
            assert!(
                line.contains(" Env Body <lab@example.invalid> "),
                "{line:?}"
            );
        }
        "author" => {
            let line = swap_unrelated(&stage, &twin, by_library());
            assert!(line.contains(lab), "{line:?}");
        }
        "dated" => {
            let old = tip(&twin.library, UNRELATED).unwrap();
            let new = stage.id("first");
            let update = Update::of(UNRELATED, &new, Expected::Value(&old));
            let made = compare_written(&twin, |repo| update.run(repo));
            assert_eq!(made.routed(Expect::Git(DATED)).result, Ok(()));
            // Every byte of the line is the same, the time included.
            let logs = twin.both().map(|repo| log(repo, UNRELATED));
            assert_eq!(logs[0], logs[1]);
            let line = logs[1].last().unwrap();
            let fixed = format!("{old} {new}{lab}1700000000 +0000\tan update for a test\n");
            assert_eq!(*line, fixed);
        }
        zone => {
            if ["rule", "negative", "directory"].contains(&zone) {
                assert_eq!(by_library(), Expect::Git(ZONE), "{zone}");
            }
            let line = swap_unrelated(&stage, &twin, by_library());
            assert!(line.contains(lab), "{line:?}");
            let written = zone_of(&line);
            let printed = git(&twin.git, ["var", "GIT_COMMITTER_IDENT"]);
            assert_eq!(written, zone_of(&printed), "{zone}");
            if by_library() == Expect::Library {
                match zone {
                    "UTC" => assert_eq!(written, "+0000"),
                    "Asia/Kolkata" => assert_eq!(written, "+0530"),
                    "America/New_York" => {
                        assert!(written == "-0500" || written == "-0400", "{written}");
                    }
                    _ => {}
                }
            }
        }
    }
}

/// How many files the object store holds.
fn stored_files(repo: &GitRepo) -> usize {
    fn below(directory: &Path) -> usize {
        let entries = fs::read_dir(directory).unwrap();
        entries
            .map(|entry| entry.unwrap().path())
            .map(|path| if path.is_dir() { below(&path) } else { 1 })
            .sum()
    }
    below(&repo.root.join(".git/objects"))
}

/// With a file `git` cannot parse among the user's configuration every
/// `git` fails. The library never reads that file, and writes nothing
/// either: whether `git` starts is asked before the first byte.
#[test]
fn a_configuration_git_cannot_read_stops_every_write() {
    if !alone!() {
        return;
    }
    let name = "a_configuration_git_cannot_read_stops_every_write";
    let cases: [(&str, Variables); 1] = [("broken", |stage| home(stage, "unreadable", "[core\n"))];
    let Some((stage, _)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    let (_directory, twin) = scratch(&stage);
    let refused = Route::Subprocess("git does not start with this configuration");
    let unlisted = Route::Subprocess("git does not list its configuration");
    let (old, new) = (stage.id("merge"), stage.id("third"));
    for repo in twin.both() {
        let config = repo.root.join(".git/config");
        let mut settings = fs::read(&config).unwrap();
        settings.extend_from_slice(b"[remote \"o\"]\n\turl = https://e.invalid/o\n");
        fs::write(&config, settings).unwrap();
        let main = repo.root.join(".git/refs/heads/main");
        let before = (fs::read(&main).unwrap(), stored_files(repo));
        assert_eq!(before.0, format!("{old}\n").into_bytes());
        for choice in [Choice::Subprocess, Choice::Library] {
            let update = Update::of(MAIN, &new, Expected::Value(&old));
            let writes: [(Helper, &dyn Fn() -> bool); 5] = [
                (Helper::RefUpdate, &|| update.run(repo).is_err()),
                (Helper::ObjectWrite, &|| {
                    repo.write_blob(b"never stored\n").is_err()
                }),
                (Helper::ObjectWrite, &|| {
                    repo.hash_object("blob", b"nor this\n", true).is_err()
                }),
                (Helper::ObjectId, &|| {
                    repo.hash_object("blob", b"nor this\n", false).is_err()
                }),
                (Helper::RemoteUrls, &|| {
                    repo.remote_urls("o", false, true).is_err()
                }),
            ];
            for (helper, write) in writes {
                let (failed, taken) = routes(|| with_backend(choice, write));
                assert!(failed, "{helper:?} by {choice:?}");
                if choice == Choice::Library {
                    // A read from the listing finds first that `git`
                    // does not list.
                    let doubt = match helper {
                        Helper::RemoteUrls => unlisted,
                        _ => refused,
                    };
                    assert_eq!(taken, [(helper, doubt)]);
                }
                let after = (fs::read(&main).unwrap(), stored_files(repo));
                assert_eq!(after, before, "{helper:?} by {choice:?}");
            }
        }
    }
}

/// `git` looks at the commit that stands in for the one a branch is set
/// to, so with replace refs the update is its own. An object is stored
/// as it is whatever stands in for it.
#[test]
fn a_repository_with_replace_refs_leaves_ref_updates_to_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let twin = Twin::of(&lab, "replacing", Form::Loose);
        for repo in twin.both() {
            git(repo, ["replace", lab.id("third"), lab.id("second")]);
        }
        let old = tip(&twin.library, UNRELATED).unwrap();
        for new in [lab.id("third"), another(&lab, &old)] {
            let update = Update::of(UNRELATED, new, Expected::Any);
            assert_eq!(left(&twin, "replace refs", update), Ok(()));
            assert_eq!(tip(&twin.library, UNRELATED).as_deref(), Some(new));
        }
        let stored = agree_written(&twin, Expect::Library, |repo| {
            repo.write_blob(b"beside a replace ref\n")
        });
        stored.unwrap();
        // Among the packed refs it is found only when they are read.
        let twin = Twin::of(&lab, "replacing-packed", Form::Loose);
        for repo in twin.both() {
            git(repo, ["replace", lab.id("third"), lab.id("second")]);
            git(repo, ["pack-refs", "--all"]);
        }
        let update = Update::of(UNRELATED, lab.id("third"), Expected::Any);
        assert_eq!(left(&twin, "replace refs", update), Ok(()));
        assert_eq!(
            tip(&twin.library, UNRELATED).as_deref(),
            Some(lab.id("third"))
        );
    }
}
