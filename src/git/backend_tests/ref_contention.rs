//! Ref updates when something is in the way: locks held and left behind,
//! other writers at the same moment, hooks, damaged files and settings
//! from the environment. The library either writes what `git` writes or
//! stands back before its first byte, and then the answer is the one of
//! `git`.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use super::environment::{Stage, Variables, staged_in};
use super::ref_updates::{
    MAIN, SIDE, UNRELATED, Update, by_library, done, home, left, refused, scratch, tip,
};
use super::written::{Form, Twin, agree_written, assert_same, compare_written, rootless, snapshot};
use super::*;
use crate::error::Error;
use crate::git::Expected;

const LOCKED: &str = "a lock file of the ref store exists";
const HEAD_CHANGED: &str = "HEAD changed while the ref was locked";
const PACKED_IN_THE_WAY: &str = "a packed ref is in the way of the ref";
const IN_THE_WAY: &str = "a file or a directory is in the way of the ref";
const UNLOCKED: &str = "the library cannot lock the ref";
const REF_CHANGED: &str = "the ref changed before it was locked";

/// The directory all work trees of the repository share.
fn common(repo: &GitRepo) -> PathBuf {
    let which = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    PathBuf::from(git(repo, which))
}

/// Every lock file of the repository outside its objects, by its name
/// below the directory the work trees share.
fn locks(repo: &GitRepo) -> Vec<String> {
    fn walk(base: &Path, below: &str, found: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(base.join(below)) else {
            return;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let name = match below {
                "" => name,
                _ => format!("{below}/{name}"),
            };
            if name == "objects" {
                continue;
            }
            if name.ends_with(".lock") {
                found.push(name.clone());
            }
            if entry.file_type().unwrap().is_dir() {
                walk(base, &name, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(&common(repo), "", &mut found);
    found.sort();
    found
}

/// The error is the refusal of `git` for the lock `lock` it could not
/// take, of the class the callers tell from a remote that is out of reach.
#[track_caller]
fn assert_lock_refusal(error: &Error, lock: &str) {
    let Error::Command {
        command, detail, ..
    } = error
    else {
        panic!("{error:?}");
    };
    assert_eq!(command, "git", "{detail}");
    assert!(error.is_local_ref_lock(), "{detail}");
    assert!(detail.contains("cannot lock ref"), "{detail}");
    let named = format!("{lock}.lock'");
    let unable = |line: &str| line.contains("Unable to create '") && line.contains(&named);
    assert!(detail.lines().any(unable), "{detail}");
}

/// What `git` and the library, asked first, each make of the update in
/// their twin, as the errors the callers get.
fn typed(twin: &Twin, update: Update<'_>) -> [Result<()>; 2] {
    [
        with_backend(Choice::Subprocess, || update.run(&twin.git)),
        with_backend(Choice::Library, || update.run(&twin.library)),
    ]
}

/// A loose ref in both twins, so that `refs/heads` is not empty where all
/// refs are packed and the library may write there.
fn keep_heads(twin: &Twin, id: &str) {
    for repo in twin.both() {
        git(repo, ["update-ref", "refs/heads/keeper", id]);
    }
}

fn stale(twin: &Twin, lock: &str) {
    for repo in twin.both() {
        let file = repo.root.join(".git").join(lock);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "").unwrap();
    }
}

/// A lock file somebody left behind is for `git` to refuse, in the words
/// the callers look for, and it stays where it is.
#[test]
fn a_stale_lock_of_the_ref_is_refused_in_the_words_of_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, old) = (lab.id("first"), lab.id("unrelated"));
        for form in [Form::Loose, Form::Packed] {
            for expected in [Expected::Value(old), Expected::Any] {
                let label = format!("stale ref {form:?} {expected:?}");
                let twin = Twin::of(&lab, &label, form);
                stale(&twin, "refs/heads/unrelated.lock");
                let update = Update::of(UNRELATED, first, expected);
                let refusal = refused(&twin, LOCKED, update);
                assert!(refusal.contains("cannot lock ref"), "{refusal}");
                for made in typed(&twin, update) {
                    assert_lock_refusal(&made.unwrap_err(), "refs/heads/unrelated");
                }
                for repo in twin.both() {
                    assert_eq!(locks(repo), ["refs/heads/unrelated.lock"], "{label}");
                    assert_eq!(tip(repo, UNRELATED).as_deref(), Some(old), "{label}");
                }
            }
        }
    }
}

/// `git` locks `HEAD` to note the update of the branch it names in the
/// reflog of `HEAD`, and for no other branch.
#[test]
fn a_stale_lock_of_head_stops_only_the_branch_head_names() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, merge) = (lab.id("first"), lab.id("merge"));
        for form in [Form::Loose, Form::Packed] {
            let label = format!("stale head {form:?}");
            let twin = Twin::of(&lab, &label, form);
            if form == Form::Packed {
                keep_heads(&twin, first);
            }
            stale(&twin, "HEAD.lock");
            let update = Update::of(MAIN, first, Expected::Value(merge));
            let refusal = refused(&twin, LOCKED, update);
            assert!(refusal.contains("HEAD.lock': File exists"), "{refusal}");
            for made in typed(&twin, update) {
                assert_lock_refusal(&made.unwrap_err(), "HEAD");
            }
            done(&twin, Update::of(SIDE, first, Expected::Any));
            for repo in twin.both() {
                assert_eq!(locks(repo), ["HEAD.lock"], "{label}");
                assert_eq!(tip(repo, MAIN).as_deref(), Some(merge), "{label}");
            }
        }
    }
}

/// `git` takes the lock of the packed refs only to delete, so one left
/// behind does not stop its update. The library would wait for it, and so
/// it does not begin.
#[test]
fn a_stale_lock_of_the_packed_refs_does_not_stop_an_update() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let first = lab.id("first");
        for form in [Form::Loose, Form::Packed] {
            for name in [MAIN, UNRELATED] {
                let label = format!("stale packed {form:?} {name}");
                let twin = Twin::of(&lab, &label.replace('/', " "), form);
                if form == Form::Packed {
                    keep_heads(&twin, first);
                }
                stale(&twin, "packed-refs.lock");
                let packed = twin.library.root.join(".git/packed-refs");
                assert_eq!(packed.exists(), form == Form::Packed);
                let old = tip(&twin.library, name).unwrap();
                let update = Update::of(name, first, Expected::Value(&old));

                let started = Instant::now();
                with_backend(Choice::Subprocess, || update.run(&twin.git)).unwrap();
                let by_git = started.elapsed();
                let started = Instant::now();
                let (made, taken) =
                    routes(|| with_backend(Choice::Library, || update.run(&twin.library)));
                let by_library = started.elapsed();
                made.unwrap();
                let taken: Vec<Route> = taken.into_iter().map(|(_, route)| route).collect();
                assert_eq!(taken, [Route::Subprocess(LOCKED)], "{label}");
                // Waiting for the lock would take a second.
                assert!(
                    by_library < by_git + Duration::from_millis(900),
                    "{label}: {by_library:?} against {by_git:?}"
                );
                assert_same(&snapshot(&twin.library), &snapshot(&twin.git), &label);
                for repo in twin.both() {
                    assert_eq!(locks(repo), ["packed-refs.lock"], "{label}");
                    assert_eq!(tip(repo, name).as_deref(), Some(first), "{label}");
                }
            }
        }
    }
}

/// A `git update-ref --stdin` that has prepared one update and waits: it
/// holds the locks of that update until it is told to go on.
struct Holder {
    child: Child,
    orders: Option<ChildStdin>,
    answers: BufReader<ChildStdout>,
}

impl Holder {
    fn prepared(repo: &GitRepo, name: &str, new: &str, old: &str) -> Self {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(&repo.root)
            .args(["update-ref", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let orders = child.stdin.take();
        let answers = BufReader::new(child.stdout.take().unwrap());
        let mut holder = Self {
            child,
            orders,
            answers,
        };
        holder.say("start");
        let orders = holder.orders.as_mut().unwrap();
        writeln!(orders, "update {name} {new} {old}").unwrap();
        holder.say("prepare");
        holder
    }

    /// Gives the order and waits until `git` has carried it out.
    fn say(&mut self, order: &str) {
        let orders = self.orders.as_mut().unwrap();
        writeln!(orders, "{order}").unwrap();
        orders.flush().unwrap();
        let mut answer = String::new();
        self.answers.read_line(&mut answer).unwrap();
        if answer != format!("{order}: ok\n") {
            drop(self.orders.take());
            let mut said = String::new();
            use std::io::Read;
            let errors = self.child.stderr.as_mut().unwrap();
            errors.read_to_string(&mut said).unwrap();
            panic!("{order}: {answer:?} {said}");
        }
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        drop(self.orders.take());
        let _ = self.child.wait();
    }
}

/// While a `git` process holds the lock of a ref, the update of that ref
/// is refused by `git`, another ref is written by the library, and once
/// the lock is given up the library writes the ref.
#[test]
fn a_lock_git_holds_is_waited_for_and_refused_by_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, second) = (lab.id("first"), lab.id("second"));
        for form in [Form::Loose, Form::Packed] {
            for name in [UNRELATED, MAIN] {
                let label = format!("held by git {form:?} {name}");
                let twin = Twin::of(&lab, &label.replace('/', " "), form);
                if form == Form::Packed {
                    keep_heads(&twin, first);
                }
                let old = tip(&twin.library, name).unwrap();
                let holders = twin
                    .both()
                    .map(|repo| Holder::prepared(repo, name, first, &old));
                let mut held = vec![format!("{name}.lock")];
                if name == MAIN {
                    held.insert(0, "HEAD.lock".to_owned());
                }
                for repo in twin.both() {
                    assert_eq!(locks(repo), held, "{label}");
                }

                let update = Update::of(name, second, Expected::Value(&old));
                let refusal = refused(&twin, LOCKED, update);
                assert!(refusal.contains("cannot lock ref"), "{refusal}");
                for made in typed(&twin, update) {
                    assert_lock_refusal(&made.unwrap_err(), name);
                }
                done(&twin, Update::of(SIDE, second, Expected::Any));

                for mut holder in holders {
                    holder.say("abort");
                }
                for repo in twin.both() {
                    assert_eq!(locks(repo), [""; 0], "{label}");
                    assert_eq!(tip(repo, name), Some(old.clone()), "{label}");
                }
                done(&twin, update);
            }
        }
    }
}

/// The lock files the library holds for an update of `name`.
fn held_by_the_library(repo: &GitRepo, name: &str) -> Vec<String> {
    let mut held = vec![format!("{name}.lock")];
    let head = fs::read_to_string(repo.root.join(".git/HEAD")).unwrap();
    if head == format!("ref: {name}\n") {
        held.insert(0, "HEAD.lock".to_owned());
    }
    if repo.root.join(".git/packed-refs").exists() {
        held.push("packed-refs.lock".to_owned());
    }
    held.sort();
    held
}

/// Runs the update by the library, with `during` run in its repository
/// while it holds the locks and is about to write.
fn paused(
    repo: &GitRepo,
    update: Update<'_>,
    during: impl FnOnce(&GitRepo) + 'static,
) -> Result<()> {
    let pause = move |root: &Path| during(&GitRepo::at(root));
    crate::git::BEFORE_REF_COMMIT.set(Some(Box::new(pause)));
    let (made, taken) = routes(|| with_backend(Choice::Library, || update.run(repo)));
    assert!(
        crate::git::BEFORE_REF_COMMIT.take().is_none(),
        "the library did not come to write {update:?}: {taken:?}"
    );
    let taken: Vec<Route> = taken.into_iter().map(|(_, route)| route).collect();
    assert_eq!(taken, [Route::Library], "{update:?}");
    made
}

/// While the library holds the locks of an update, `git` is refused the
/// ref as by a `git` that holds them, writes every other ref, and waits
/// with the packed refs until the library is done.
#[test]
fn the_locks_the_library_holds_are_the_ones_git_respects() {
    if !alone!() {
        return;
    }
    assert_eq!(by_library(), Expect::Library, "the harness sets a zone");
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, second) = (lab.id("first"), lab.id("second"));
        for form in [Form::Loose, Form::Packed] {
            for name in [MAIN, UNRELATED] {
                let label = format!("held by the library {form:?} {name}");
                let twin = Twin::of(&lab, &label.replace('/', " "), form);
                if form == Form::Packed {
                    keep_heads(&twin, first);
                }
                let old = tip(&twin.library, name).unwrap();
                let update = Update::of(name, first, Expected::Value(&old));
                let side = ["update-ref", "-m", "beside", SIDE, second];
                // Not the second `git` gives by default: the test is not
                // to fail on a machine that stands still for that long.
                let pack = ["-c", "core.packedRefsTimeout=60000", "pack-refs", "--all"];
                let waiting: Rc<std::cell::RefCell<Option<Child>>> = Rc::default();

                let packed = form == Form::Packed;
                let (told, waits) = (label.clone(), Rc::clone(&waiting));
                let (owned, other) = (name.to_owned(), second.to_owned());
                let was = old.clone();
                let made = paused(&twin.library, update, move |repo| {
                    assert_eq!(locks(repo), held_by_the_library(repo, &owned), "{told}");
                    let same = repo.run(["update-ref", &owned, &other, &was]);
                    assert_lock_refusal(&same.unwrap_err(), &owned);
                    repo.run(["update-ref", "-m", "beside", SIDE, &other])
                        .unwrap();
                    if packed {
                        let mut command = Command::new("git");
                        command.arg("-C").arg(&repo.root).args(pack);
                        command.stdout(Stdio::null()).stderr(Stdio::null());
                        let mut child = command.spawn().unwrap();
                        assert_eq!(child.try_wait().unwrap(), None, "{told}");
                        waits.replace(Some(child));
                    } else {
                        repo.run(pack).unwrap();
                    }
                });
                made.unwrap();
                if let Some(mut child) = waiting.take() {
                    assert!(child.wait().unwrap().success(), "{label}");
                }

                // The same, one after the other, by `git` alone.
                let repo = &twin.git;
                repo.run(side).unwrap();
                if packed {
                    with_backend(Choice::Subprocess, || update.run(repo)).unwrap();
                    repo.run(pack).unwrap();
                } else {
                    repo.run(pack).unwrap();
                    with_backend(Choice::Subprocess, || update.run(repo)).unwrap();
                }
                assert_same(&snapshot(&twin.library), &snapshot(&twin.git), &label);
                for repo in twin.both() {
                    assert_eq!(locks(repo), [""; 0], "{label}");
                    assert_eq!(tip(repo, name).as_deref(), Some(first), "{label}");
                    assert_eq!(tip(repo, SIDE).as_deref(), Some(second), "{label}");
                }
            }
        }
    }
}

type Meddle<'a> = Rc<dyn Fn(&GitRepo) + 'a>;

/// Runs `meddle` in the twin of `git` and then the update there; in the
/// other twin the library is asked, and `meddle` runs when it has looked
/// at everything and is about to take the locks. It has to find the change
/// under the locks and leave the update to `git`.
fn overtaken(
    twin: &Twin,
    update: Update<'_>,
    doubt: &'static str,
    meddle: Rc<dyn Fn(&GitRepo)>,
) -> std::result::Result<(), String> {
    overtaken_with(twin, update, doubt, meddle, &[])
}

/// [`overtaken`] where `meddle` leaves the lock files `left` behind.
fn overtaken_with(
    twin: &Twin,
    update: Update<'_>,
    doubt: &'static str,
    meddle: Rc<dyn Fn(&GitRepo)>,
    left: &[&str],
) -> std::result::Result<(), String> {
    let at = format!("{update:?} at {}", twin.library.root.display());
    assert_same(&snapshot(&twin.library), &snapshot(&twin.git), &at);
    meddle(&twin.git);
    let by_git = with_backend(Choice::Subprocess, || update.run(&twin.git))
        .map_err(|error| rootless(&error.to_string(), &twin.git));

    let late = Rc::clone(&meddle);
    let hook = move |root: &Path| late(&GitRepo::at(root));
    crate::git::BEFORE_REF_LOCKS.set(Some(Box::new(hook)));
    let (made, taken) = routes(|| with_backend(Choice::Library, || update.run(&twin.library)));
    assert!(
        crate::git::BEFORE_REF_LOCKS.take().is_none(),
        "the library did not come to lock: {taken:?} at {at}"
    );
    let taken: Vec<Route> = taken.into_iter().map(|(_, route)| route).collect();
    assert_eq!(taken, [Route::Subprocess(doubt)], "{at}");
    let by_library = made.map_err(|error| rootless(&error.to_string(), &twin.library));
    assert_eq!(by_library, by_git, "{at}");
    assert_same(&snapshot(&twin.library), &snapshot(&twin.git), &at);
    assert_eq!(locks(&twin.library), left, "{at}");
    by_library
}

/// What changes between the library's look at the repository and its
/// locks is found once the locks are held, and then `git` answers as if
/// the library had never looked.
#[test]
fn a_change_between_the_look_and_the_locks_is_left_to_git() {
    if !alone!() {
        return;
    }
    assert_eq!(by_library(), Expect::Library, "the harness sets a zone");
    for format in FORMATS {
        let lab = Lab::new(format);
        let first = lab.id("first").to_owned();
        let absent = match format {
            "sha1" => Expected::Absent,
            _ => Expected::Any,
        };
        for form in [Form::Loose, Form::Packed] {
            let pair = |label: &str| {
                let twin = Twin::of(&lab, &format!("overtaken {form:?} {label}"), form);
                if form == Form::Packed {
                    keep_heads(&twin, &first);
                }
                twin
            };

            // `HEAD` is written anew with the content it had.
            for name in [MAIN, UNRELATED] {
                let twin = pair(&name.replace('/', " "));
                let old = tip(&twin.library, name).unwrap();
                let update = Update::of(name, &first, Expected::Value(&old));
                let rewrite: Meddle = Rc::new(|repo: &GitRepo| {
                    git(repo, ["symbolic-ref", "HEAD", SIDE]);
                    git(repo, ["symbolic-ref", "HEAD", MAIN]);
                });
                assert_eq!(overtaken(&twin, update, HEAD_CHANGED, rewrite), Ok(()));
                assert_eq!(tip(&twin.library, name).as_deref(), Some(&*first));
            }

            // The ref is moved. The library itself finds that when it
            // takes the lock, and has nothing to say about it.
            for name in [MAIN, UNRELATED] {
                let twin = pair(&format!("moved {}", name.replace('/', " ")));
                let old = tip(&twin.library, name).unwrap();
                let update = Update::of(name, &first, Expected::Value(&old));
                let id = lab.id("second").to_owned();
                let moved: Meddle = Rc::new(move |repo: &GitRepo| {
                    git(repo, ["update-ref", name, &id]);
                });
                let refusal = overtaken(&twin, update, UNLOCKED, moved).unwrap_err();
                assert!(refusal.contains("but expected"), "{refusal}");
                assert_eq!(tip(&twin.library, name).as_deref(), Some(lab.id("second")));
            }

            // A ref that is to be created appears: with another value,
            // which the library finds as above, and with the value it is
            // to get, which the library would take for its own work.
            if format == "sha1" {
                for (label, held, doubt) in [
                    ("another", "second", UNLOCKED),
                    ("the same", "first", REF_CHANGED),
                ] {
                    let twin = pair(&format!("created with {label}"));
                    let id = lab.id(held).to_owned();
                    let created: Meddle = Rc::new(move |repo: &GitRepo| {
                        git(repo, ["update-ref", "refs/heads/fresh", &id]);
                    });
                    let update = Update::of("refs/heads/fresh", &first, Expected::Absent);
                    let refusal = overtaken(&twin, update, doubt, created).unwrap_err();
                    assert!(refusal.contains("reference already exists"), "{refusal}");
                    let log = super::ref_updates::log(&twin.library, "refs/heads/fresh");
                    assert_eq!(log.len(), 1, "{label}");
                }
            }

            // A packed ref appears where the new one needs a directory.
            let twin = pair("below a packed ref");
            let id = first.clone();
            let pack: Meddle = Rc::new(move |repo: &GitRepo| {
                git(repo, ["update-ref", "refs/heads/a", &id]);
                git(repo, ["pack-refs", "--all"]);
            });
            let update = Update::of("refs/heads/a/b", &first, absent);
            let refusal = overtaken(&twin, update, PACKED_IN_THE_WAY, pack).unwrap_err();
            assert!(
                refusal.contains("'refs/heads/a' exists; cannot create 'refs/heads/a/b'"),
                "{refusal}"
            );
            assert_eq!(tip(&twin.library, "refs/heads/a/b"), None);

            // A ref appears below the name of the new one.
            let twin = pair("above a ref");
            let id = first.clone();
            let below: Meddle = Rc::new(move |repo: &GitRepo| {
                git(repo, ["update-ref", "refs/heads/x/y", &id]);
            });
            let update = Update::of("refs/heads/x", &first, absent);
            let refusal = overtaken(&twin, update, IN_THE_WAY, below).unwrap_err();
            assert!(
                refusal.contains("'refs/heads/x/y' exists; cannot create 'refs/heads/x'"),
                "{refusal}"
            );
            assert_eq!(tip(&twin.library, "refs/heads/x"), None);
        }
    }
}

/// What the library alone makes of the update when `lock` appears after
/// it has looked for locks: its reason to stand back, and how long it
/// took to find it.
fn locked_out(repo: &GitRepo, update: Update<'_>, lock: &'static str) -> (&'static str, Duration) {
    let opened = library::Repo::open(&repo.root, Purpose::Replaced)
        .unwrap_or_else(|doubt| panic!("{}", doubt.0));
    let facts = repo
        .facts(&opened)
        .unwrap_or_else(|doubt| panic!("{}", doubt.0));
    let appear = move |root: &Path| fs::write(root.join(".git").join(lock), "").unwrap();
    crate::git::BEFORE_REF_LOCKS.set(Some(Box::new(appear)));
    let started = Instant::now();
    let answer = opened.update_ref(
        update.name,
        update.new,
        update.expected,
        update.message,
        &facts,
    );
    let took = started.elapsed();
    assert!(crate::git::BEFORE_REF_LOCKS.take().is_none(), "{update:?}");
    match answer {
        Err(doubt) => (doubt.0, took),
        Ok(_) => panic!("{update:?} was made past {lock}"),
    }
}

/// `git` takes the lock of the ref first and then the one of `HEAD`, and
/// the lock of the packed refs last; the library takes them the other
/// way round. Were it to wait for one while it holds another, it and a
/// `git` process could each wait for the lock the other holds until both
/// give up. So it waits for none: a lock it does not get at once is a
/// reason to leave the update to `git`, which waits in its own order.
#[test]
fn a_lock_that_appears_is_not_waited_for() {
    if !alone!() {
        return;
    }
    assert_eq!(by_library(), Expect::Library, "the harness sets a zone");
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, merge) = (lab.id("first"), lab.id("merge"));
        let update = Update::of(MAIN, first, Expected::Value(merge));
        for form in [Form::Loose, Form::Packed] {
            for (lock, refused) in [
                ("refs/heads/main.lock", true),
                ("HEAD.lock", true),
                ("packed-refs.lock", false),
            ] {
                let label = format!("appearing {form:?} {}", lock.replace('/', " "));
                let twin = Twin::of(&lab, &label, form);
                if form == Form::Packed {
                    keep_heads(&twin, first);
                }
                // The shortest of three: `git` waits a tenth of a second
                // for the first two and a second for the last, and a
                // machine may stand still once.
                let repo = &twin.library;
                let before = snapshot(repo);
                let mut shortest = Duration::MAX;
                for _ in 0..3 {
                    let (doubt, took) = locked_out(repo, update, lock);
                    assert_eq!(doubt, UNLOCKED, "{label}");
                    assert_eq!(locks(repo), [lock], "{label}");
                    fs::remove_file(repo.root.join(".git").join(lock)).unwrap();
                    assert_same(&snapshot(repo), &before, &label);
                    shortest = shortest.min(took);
                }
                assert!(
                    shortest < Duration::from_millis(80),
                    "{label}: {shortest:?}"
                );

                // And then `git` answers as it does for such a lock.
                let appear: Meddle = Rc::new(move |repo: &GitRepo| {
                    fs::write(repo.root.join(".git").join(lock), "").unwrap();
                });
                let made = overtaken_with(&twin, update, UNLOCKED, appear, &[lock]);
                assert_eq!(made.is_err(), refused, "{label}: {made:?}");
            }
        }
    }
}

/// A sequence of numbers that its seed gives again.
struct Dice(u64);

impl Dice {
    /// From `WORKSPACE_MGR_TEST_SEED` when a failure is to be seen again.
    fn seeded() -> (u64, Self) {
        let seed = match std::env::var("WORKSPACE_MGR_TEST_SEED") {
            Ok(seed) => seed.parse().unwrap(),
            Err(_) => {
                let now = std::time::SystemTime::now();
                let since = now.duration_since(std::time::UNIX_EPOCH).unwrap();
                since.as_nanos() as u64
            }
        };
        (seed, Self(seed | 1))
    }

    fn roll(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.roll() % bound as u64) as usize
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for last in (1..items.len()).rev() {
            items.swap(last, self.below(last + 1));
        }
    }
}

/// Keeps the thread busy for a while, so that the writers do not always
/// arrive in the same order.
fn dawdle(micros: u64) {
    let until = Instant::now() + Duration::from_micros(micros);
    while Instant::now() < until {
        std::hint::spin_loop();
    }
}

const RACED: &str = "refs/heads/raced";

/// Where writers meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ground {
    /// A loose branch that no `HEAD` names.
    Loose,
    /// The same, with a `packed-refs` file that held it first.
    Packed,
    /// The branch `HEAD` names.
    Head,
    /// The branch the `HEAD` of a linked work tree names, written there.
    Linked,
    /// A branch that is not there yet.
    Created,
}

/// A repository of commits in one line, the first of them on `main` and on
/// `raced`, the last on `keep`.
struct Arena {
    _directory: tempfile::TempDir,
    /// Where the writers run.
    repo: GitRepo,
    common: PathBuf,
    /// The reflog of the `HEAD` the writers see.
    head_log: PathBuf,
    commits: Vec<String>,
    /// How long a `git` process takes here to update a ref.
    pace: Duration,
}

impl Arena {
    fn new(format: &str, ground: Ground, count: usize) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let main = init(&base.join("repo"), format);
        let tree = git_fed(&main, &["mktree"], b"");
        let mut commits: Vec<String> = Vec::new();
        for number in 0..count {
            let message = format!("commit {number}");
            let mut args = vec!["commit-tree", &tree, "-m", &message];
            if let Some(parent) = commits.last() {
                args.extend(["-p", parent]);
            }
            commits.push(git_fed(&main, &args, b""));
        }
        let last = commits.last().unwrap();
        for (name, id) in [
            (MAIN, &commits[0]),
            (RACED, &commits[0]),
            ("refs/heads/keep", last),
        ] {
            git(&main, ["update-ref", "-m", "start", name, id]);
        }
        let common = main.root.join(".git");
        let mut head_log = common.join("logs/HEAD");
        let mut repo = main.clone();
        match ground {
            Ground::Packed => {
                git(&main, ["pack-refs", "--all"]);
                git(&main, ["update-ref", "refs/heads/loose", &commits[0]]);
            }
            Ground::Linked => {
                let linked = base.join("linked");
                let add = ["worktree", "add", "-q", "--no-checkout", "--detach"];
                main.run(add.into_iter().chain([text(&linked), "main"]))
                    .unwrap();
                repo = GitRepo::at(linked);
                git(&repo, ["symbolic-ref", "HEAD", RACED]);
                head_log = common.join("worktrees/linked/logs/HEAD");
            }
            _ => {}
        }
        assert!(head_log.is_file());
        let mut paces: Vec<Duration> = (0..5)
            .map(|_| {
                let started = Instant::now();
                git(&repo, ["update-ref", "refs/heads/paced", &commits[0]]);
                started.elapsed()
            })
            .collect();
        paces.sort();
        Self {
            pace: paces[2],
            _directory: directory,
            repo,
            common,
            head_log,
            commits,
        }
    }

    fn log(&self, name: &str) -> Vec<String> {
        let content = fs::read(self.common.join("logs").join(name)).unwrap_or_default();
        let content = String::from_utf8(content).unwrap();
        content.lines().map(str::to_owned).collect()
    }

    fn head_log(&self) -> Vec<String> {
        let content = fs::read_to_string(&self.head_log).unwrap();
        content.lines().map(str::to_owned).collect()
    }

    /// `git` finds nothing wrong, and the ref is the same once packed.
    fn sound(&self, name: &str, held: &str, at: &str) {
        let checked = self.repo.run_unchecked(["fsck", "--strict"]).unwrap();
        assert!(checked.success(), "{at}: {}", checked.stderr);
        git(&self.repo, ["pack-refs", "--all", "--prune"]);
        assert_eq!(tip(&self.repo, name).as_deref(), Some(held), "{at}");
        assert_eq!(locks(&self.repo), [""; 0], "{at}");
    }
}

/// Who made the updates that were made.
#[derive(Debug, Default)]
struct Tally {
    /// A `git` process the test started.
    git: usize,
    library: usize,
    /// `git`, for a writer that asked the library first.
    left_to_git: usize,
}

impl Tally {
    /// Written where `WORKSPACE_MGR_TEST_TALLY` says, for whoever wants to
    /// know how the writers fared.
    fn note(&self, what: &str, took: Duration) {
        let line = format!("{what}: {self:?} in {} ms\n", took.as_millis());
        if let Some(file) = std::env::var_os("WORKSPACE_MGR_TEST_TALLY") {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(file)
                .unwrap();
            file.write_all(line.as_bytes()).unwrap();
        }
    }
}

fn only_routes(taken: Vec<(Helper, Route)>) -> Vec<Route> {
    taken.into_iter().map(|(_, route)| route).collect()
}

/// Three `git` processes and three writers that ask the library first set
/// `name` from `start` to six different commits at the same moment. One of
/// them does; every other one is refused by `git`. Gives the new value.
fn contend(
    arena: &Arena,
    name: &str,
    start: Option<&str>,
    dice: &mut Dice,
    tally: &mut Tally,
    at: &str,
) -> String {
    let repo = &arena.repo;
    let mut values: Vec<&String> = arena.commits.iter().collect();
    values.retain(|id| Some(id.as_str()) != start);
    dice.shuffle(&mut values);
    // A process of `git` comes to the ref when it has started, the library
    // at once. It is held back by about that long, another part of it in
    // each round, so that either may be first.
    let pace = arena.pace.as_micros() as usize;
    let lead = dice.below(pace * 3);
    let mut writers: Vec<(bool, &str, u64)> = (0..6)
        .map(|number| {
            let asks_library = number < 3;
            let wait = match asks_library {
                true => lead + dice.below(pace / 5 + 1),
                false => dice.below(pace / 5 + 1),
            };
            (asks_library, values[number].as_str(), wait as u64)
        })
        .collect();
    dice.shuffle(&mut writers);
    let expected = match start {
        Some(start) => Expected::Value(start),
        None => Expected::Absent,
    };
    let (branch_log, head_log) = (arena.log(name), arena.head_log());

    let barrier = std::sync::Barrier::new(writers.len());
    let results: Vec<(Result<()>, Option<Vec<Route>>)> = std::thread::scope(|scope| {
        let running: Vec<_> = writers
            .iter()
            .map(|(asks_library, new, wait)| {
                let barrier = &barrier;
                scope.spawn(move || {
                    let write = || repo.update_ref(name, new, expected, Some("a race"));
                    barrier.wait();
                    dawdle(*wait);
                    if *asks_library {
                        let (made, taken) = routes(|| with_backend(Choice::Library, write));
                        (made, Some(only_routes(taken)))
                    } else {
                        (with_backend(Choice::Subprocess, write), None)
                    }
                })
            })
            .collect();
        running
            .into_iter()
            .map(|writer| writer.join().unwrap())
            .collect()
    });

    let shown = format!("{at}: {results:?}");
    let winners: Vec<usize> = (0..results.len())
        .filter(|writer| results[*writer].0.is_ok())
        .collect();
    assert_eq!(winners.len(), 1, "{shown}");
    let new = writers[winners[0]].1;
    for (made, taken) in &results {
        match (made, taken) {
            (Ok(()), None) => tally.git += 1,
            (Ok(()), Some(taken)) if taken == &[Route::Library] => tally.library += 1,
            (Ok(()), Some(taken)) => {
                assert!(matches!(taken[..], [Route::Subprocess(_)]), "{shown}");
                tally.left_to_git += 1;
            }
            (Err(error), taken) => {
                // The refusal is the one of `git`, also for a writer that
                // asked the library: it never refuses by itself.
                let by_git = matches!(error, Error::Command { command, .. } if command == "git");
                assert!(by_git && error.is_local_ref_lock(), "{shown}");
                let left = |taken: &Vec<Route>| matches!(taken[..], [Route::Subprocess(_)]);
                assert!(taken.as_ref().is_none_or(left), "{shown}");
            }
        }
    }

    assert_eq!(tip(repo, name).as_deref(), Some(new), "{shown}");
    let zeros = "0".repeat(new.len());
    let line = format!("{} {new} ", start.unwrap_or(&zeros));
    let branch_now = arena.log(name);
    assert_eq!(branch_now.len(), branch_log.len() + 1, "{shown}");
    assert_eq!(branch_now[..branch_log.len()], branch_log[..], "{shown}");
    let written = branch_now.last().unwrap();
    assert!(written.starts_with(&line), "{written}\n{shown}");
    assert!(written.ends_with("\ta race"), "{written}\n{shown}");
    let head_now = arena.head_log();
    let through_head = fs::read_to_string(
        arena
            .head_log
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("HEAD"),
    )
    .unwrap()
        == format!("ref: {name}\n");
    if through_head {
        assert_eq!(head_now.len(), head_log.len() + 1, "{shown}");
        assert_eq!(head_now.last(), Some(written), "{shown}");
    } else {
        assert_eq!(head_now, head_log, "{shown}");
    }
    assert_eq!(locks(repo), [""; 0], "{shown}");
    new.to_owned()
}

/// `rounds` rounds of [`contend`] on each ground, in each object format
/// that can say what the ground needs.
fn mixed_writers(grounds: &[Ground], rounds: usize) {
    assert_eq!(by_library(), Expect::Library, "the harness sets a zone");
    let (seed, mut dice) = Dice::seeded();
    for format in FORMATS {
        for ground in grounds {
            // `git` is told an absent ref by forty zeros, which it takes
            // for an id only where ids are that long.
            if *ground == Ground::Created && format != "sha1" {
                continue;
            }
            let what = format!("{ground:?} {format}");
            let arena = Arena::new(format, *ground, 10);
            let started = Instant::now();
            let mut tally = Tally::default();
            let name = match ground {
                Ground::Head => MAIN,
                _ => RACED,
            };
            let mut held = arena.commits[0].clone();
            // Alone, the library writes here: the rounds are not between
            // processes of `git` only.
            if *ground != Ground::Created {
                let update = Update::of(name, &arena.commits[1], Expected::Value(&held));
                let (made, taken) =
                    routes(|| with_backend(Choice::Library, || update.run(&arena.repo)));
                made.unwrap();
                assert_eq!(only_routes(taken), [Route::Library], "{what}");
                held = arena.commits[1].clone();
            }
            let mut name = name.to_owned();
            for round in 0..rounds {
                let at = format!("seed {seed}, {what}, round {round}");
                let start = match ground {
                    Ground::Created => {
                        name = format!("refs/heads/created/{round}");
                        None
                    }
                    _ => Some(held.as_str()),
                };
                held = contend(&arena, &name, start, &mut dice, &mut tally, &at);
            }
            tally.note(&format!("{what}, {rounds} rounds"), started.elapsed());
            // Otherwise the rounds would be among writers of one kind.
            assert!(
                tally.library > 0 && tally.git > 0,
                "seed {seed}, {what}: {tally:?}"
            );
            arena.sound(&name, &held, &format!("seed {seed}, {what}"));
        }
    }
}

const ROUNDS: usize = 60;

/// Writers of both kinds on a branch no `HEAD` names: one wins each time.
#[test]
fn of_writers_of_both_kinds_on_a_branch_one_wins() {
    if !alone!() {
        return;
    }
    mixed_writers(&[Ground::Loose, Ground::Packed], ROUNDS);
}

/// The same on the branch `HEAD` names, where both kinds also lock `HEAD`
/// and write its reflog.
#[test]
fn of_writers_of_both_kinds_on_the_branch_of_head_one_wins() {
    if !alone!() {
        return;
    }
    mixed_writers(&[Ground::Head], ROUNDS);
}

#[test]
fn of_writers_of_both_kinds_in_a_linked_work_tree_one_wins() {
    if !alone!() {
        return;
    }
    mixed_writers(&[Ground::Linked], ROUNDS);
}

/// A branch that is not there is created by one writer only.
#[test]
fn of_creators_of_both_kinds_one_wins() {
    if !alone!() {
        return;
    }
    mixed_writers(&[Ground::Created], ROUNDS);
}

/// Ten times the rounds; run with `--ignored`.
#[test]
#[ignore = "takes minutes"]
fn of_writers_of_both_kinds_one_wins_in_many_rounds() {
    if !alone!() {
        return;
    }
    let grounds = [
        Ground::Loose,
        Ground::Packed,
        Ground::Head,
        Ground::Linked,
        Ground::Created,
    ];
    mixed_writers(&grounds, 10 * ROUNDS);
}

/// `git pack-refs` and `git gc` run again and again while four writers
/// each take a ref of their own through a list of commits. Every step
/// arrives, whoever makes it, and every reflog has the steps in order.
#[test]
fn updates_beside_packing_and_collecting_all_arrive() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    if !alone!() {
        return;
    }
    assert_eq!(by_library(), Expect::Library, "the harness sets a zone");
    const STEPS: usize = 24;
    for format in FORMATS {
        let arena = Arena::new(format, Ground::Loose, STEPS + 1);
        let (repo, commits) = (&arena.repo, &arena.commits);
        let chains: Vec<String> = (0..4)
            .map(|chain| format!("refs/heads/chain-{chain}"))
            .collect();
        for name in &chains {
            git(repo, ["update-ref", "-m", "step 0", name, &commits[0]]);
        }
        let started = Instant::now();
        let stop = AtomicBool::new(false);
        let (packs, collections) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let troubles = AtomicUsize::new(0);
        let again = |args: &[&str], count: &AtomicUsize| {
            while !stop.load(Ordering::SeqCst) {
                let ran = repo.run_unchecked(args.iter().copied());
                if !ran.is_ok_and(|output| output.success()) {
                    troubles.fetch_add(1, Ordering::SeqCst);
                }
                count.fetch_add(1, Ordering::SeqCst);
            }
        };
        let again = &again;
        let (packs, collections) = (&packs, &collections);
        let written = std::thread::scope(|scope| {
            scope.spawn(move || again(&["pack-refs", "--all", "--prune"], packs));
            scope.spawn(move || again(&["gc", "-q", "--prune=now"], collections));
            let writers: Vec<_> = chains
                .iter()
                .map(|name| {
                    scope.spawn(move || {
                        let mut tally = Tally::default();
                        for step in 1..=STEPS {
                            // Not ahead of the two: every few steps meet
                            // another packing and another collection.
                            while packs.load(Ordering::SeqCst) < step / 2
                                || collections.load(Ordering::SeqCst) < step / 8
                            {
                                std::thread::yield_now();
                            }
                            let message = format!("step {step}");
                            let old = Expected::Value(&commits[step - 1]);
                            let update = Update::of(name, &commits[step], old);
                            let update = update.said(Some(&message));
                            let (made, taken) =
                                routes(|| with_backend(Choice::Library, || update.run(repo)));
                            let taken = only_routes(taken);
                            if let Err(error) = made {
                                return Err(format!("{name} {message}: {taken:?} {error}"));
                            }
                            match taken[..] {
                                [Route::Library] => tally.library += 1,
                                _ => tally.left_to_git += 1,
                            }
                        }
                        Ok(tally)
                    })
                })
                .collect();
            let written: Vec<_> = writers.into_iter().map(|writer| writer.join()).collect();
            stop.store(true, Ordering::SeqCst);
            written
        });
        let mut tally = Tally::default();
        for chain in written {
            let chain = chain.unwrap().unwrap();
            tally.library += chain.library;
            tally.left_to_git += chain.left_to_git;
        }
        tally.git = packs.load(Ordering::SeqCst) + collections.load(Ordering::SeqCst);
        // The two get in each other's way at times. That is between
        // them: what is asked here is what became of the updates.
        let troubled = troubles.load(Ordering::SeqCst);
        tally.note(
            &format!("chains {format}, {troubled} failed"),
            started.elapsed(),
        );
        // Otherwise `git` alone would have written beside itself.
        assert!(tally.library > 0, "{format}: {tally:?}");
        let zeros = "0".repeat(commits[0].len());
        for name in &chains {
            assert_eq!(tip(repo, name).as_deref(), Some(&*commits[STEPS]), "{name}");
            let lines = arena.log(name);
            assert_eq!(lines.len(), STEPS + 1, "{name}: {lines:#?}");
            for (step, line) in lines.iter().enumerate() {
                let old = step
                    .checked_sub(1)
                    .map_or(&zeros, |before| &commits[before]);
                let begins = format!("{old} {} ", commits[step]);
                let ends = format!("\tstep {step}");
                assert!(line.starts_with(&begins) && line.ends_with(&ends), "{line}");
            }
        }
        arena.sound(&chains[0], &commits[STEPS], format);
    }
}

/// Threads that share one handle of the repository, half of them reading
/// a ref through the library while the other half write it: a reader
/// never sees anything but a value that was written.
#[test]
fn readers_beside_writers_see_a_value_that_was_written() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    if !alone!() {
        return;
    }
    assert_eq!(by_library(), Expect::Library, "the harness sets a zone");
    let (seed, mut dice) = Dice::seeded();
    for format in FORMATS {
        let arena = Arena::new(format, Ground::Loose, 8);
        let (repo, commits) = (&arena.repo, &arena.commits);
        let plans: Vec<Vec<&str>> = (0..4)
            .map(|_| {
                let pick = |_| commits[dice.below(commits.len())].as_str();
                (0..15).map(pick).collect()
            })
            .collect();
        let finished = AtomicUsize::new(0);
        let barrier = std::sync::Barrier::new(8);
        let (finished, barrier) = (&finished, &barrier);
        let (refusals, strange) = std::thread::scope(|scope| {
            let writers: Vec<_> = plans
                .iter()
                .map(|plan| {
                    scope.spawn(move || {
                        barrier.wait();
                        let write = |new: &&str| {
                            let update = || repo.update_ref(RACED, new, Expected::Any, None);
                            with_backend(Choice::Library, update).err()
                        };
                        let refusals: Vec<Error> = plan.iter().filter_map(write).collect();
                        finished.fetch_add(1, Ordering::SeqCst);
                        refusals
                    })
                })
                .collect();
            let readers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(move || {
                        barrier.wait();
                        let mut strange = Vec::new();
                        loop {
                            let last = finished.load(Ordering::SeqCst) == 4;
                            let read = with_backend(Choice::Library, || repo.optional_oid(RACED));
                            match read {
                                Ok(Some(id)) if commits.contains(&id) => {}
                                other => strange.push(format!("{other:?}")),
                            }
                            if last {
                                return strange;
                            }
                        }
                    })
                })
                .collect();
            let join = |writer: std::thread::ScopedJoinHandle<'_, Vec<Error>>| writer.join();
            let refusals: Vec<_> = writers.into_iter().map(join).collect();
            // A writer that panicked has not said that it is done.
            finished.store(4, Ordering::SeqCst);
            let strange: Vec<_> = readers.into_iter().map(|reader| reader.join()).collect();
            (refusals, strange)
        });
        let at = format!("seed {seed}, {format}");
        let strange: Vec<String> = strange.into_iter().flat_map(|read| read.unwrap()).collect();
        assert!(strange.is_empty(), "{at}: {strange:?}");
        // A writer may find the ref locked by another for too long.
        let refusals: Vec<Error> = refusals
            .into_iter()
            .flat_map(|made| made.unwrap())
            .collect();
        assert!(refusals.len() < 30, "{at}: {refusals:?}");
        for refusal in refusals {
            assert!(refusal.is_local_ref_lock(), "{at}: {refusal:?}");
        }
        let held = tip(repo, RACED).unwrap();
        assert!(commits.contains(&held), "{at}");
        arena.sound(RACED, &held, &at);
    }
}

#[cfg(unix)]
const HOOK: &str = "a reference-transaction hook";

/// `git` says "ref updates aborted by hook" up to 2.53 and "update aborted
/// by the reference-transaction hook" from 2.54.
fn aborted_by_the_hook(refusal: &str) -> bool {
    refusal.contains("aborted by") && refusal.contains("hook")
}
#[cfg(unix)]
const HOOKS: &str = "a hooks path git resolves in its own way";

/// A hook in `directory` that notes how it was called and what it was fed
/// in the file `record`, and ends with `code`.
#[cfg(unix)]
fn install(directory: &Path, record: &str, code: u8, mode: u32) {
    fs::create_dir_all(directory).unwrap();
    let file = directory.join("reference-transaction");
    let script = format!("#!/bin/sh\n{{ echo \"$1\"; cat; }} >>'{record}'\nexit {code}\n");
    fs::write(&file, script).unwrap();
    super::ref_updates::set_mode(&file, mode);
}

/// The hook saw the update `line` being made, and both saw the same.
/// An older `git` does not tell a hook of the first phase.
#[cfg(unix)]
#[track_caller]
fn assert_hooked(records: [PathBuf; 2], line: &str) {
    let [by_git, by_library] = records.map(|record| fs::read_to_string(record).unwrap());
    assert_eq!(by_library, by_git);
    let lines: Vec<&str> = by_library.lines().collect();
    let all = ["preparing", line, "prepared", line, "committed", line];
    assert!(lines == all || lines == all[2..], "{lines:?}");
}

/// `git` runs the hook around every ref update and lets it refuse; the
/// library runs none, so where there is one the update is the one of
/// `git`.
#[cfg(unix)]
#[test]
fn a_reference_transaction_hook_is_run_by_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, old) = (lab.id("first"), lab.id("unrelated"));
        let line = format!("{old} {first} {UNRELATED}");
        let update = Update::of(UNRELATED, first, Expected::Value(old));
        for form in [Form::Loose, Form::Linked] {
            for configured in [false, true] {
                for (kind, code, mode) in [
                    ("passes", 0, 0o755),
                    ("fails", 1, 0o755),
                    ("is no program", 0, 0o644),
                ] {
                    let label = format!("hook {form:?} {configured} {kind}");
                    let twin = Twin::of(&lab, &label, form);
                    let records = twin.both().map(|repo| {
                        let beside = repo.root.parent().unwrap();
                        let record = beside.join("hook.record");
                        let directory = if configured {
                            let directory = beside.join("hooks elsewhere");
                            git(repo, ["config", "core.hooksPath", text(&directory)]);
                            directory
                        } else {
                            common(repo).join("hooks")
                        };
                        install(&directory, text(&record), code, mode);
                        record
                    });
                    match kind {
                        "passes" => {
                            assert_eq!(left(&twin, HOOK, update), Ok(()), "{label}");
                            assert_hooked(records, &line);
                        }
                        "fails" => {
                            let refusal = refused(&twin, HOOK, update);
                            assert!(aborted_by_the_hook(&refusal), "{refusal}");
                            let [by_git, by_library] =
                                records.map(|record| fs::read_to_string(record).unwrap());
                            assert_eq!(by_library, by_git, "{label}");
                            assert!(by_library.contains(&line), "{label}: {by_library}");
                            assert_eq!(tip(&twin.library, UNRELATED).as_deref(), Some(old));
                        }
                        _ => {
                            assert_eq!(left(&twin, HOOK, update), Ok(()), "{label}");
                            assert!(records.iter().all(|record| !record.exists()), "{label}");
                        }
                    }
                }
            }
        }

        // `git` resolves these two by rules of its own.
        let twin = Twin::of(&lab, "hooks path in the work tree", Form::Loose);
        let records = twin.both().map(|repo| {
            let record = repo.root.parent().unwrap().join("hook.record");
            git(repo, ["config", "core.hooksPath", "hk"]);
            install(&repo.root.join("hk"), text(&record), 0, 0o755);
            record
        });
        assert_eq!(left(&twin, HOOKS, update), Ok(()));
        assert_hooked(records, &line);
        let twin = Twin::of(&lab, "hooks path at home", Form::Loose);
        for repo in twin.both() {
            git(repo, ["config", "core.hooksPath", "~/hk"]);
        }
        assert_eq!(left(&twin, HOOKS, update), Ok(()));

        // Where the setting names no directory there is no hook.
        let twin = Twin::of(&lab, "hooks path nowhere", Form::Loose);
        for repo in twin.both() {
            let nowhere = repo.root.parent().unwrap().join("nowhere");
            git(repo, ["config", "core.hooksPath", text(&nowhere)]);
        }
        done(&twin, update);
    }
}

/// A hook for every repository of the user, which writes its record into
/// the directory `git` runs it in: the top of the work tree.
#[cfg(unix)]
fn hook_of_the_user(stage: &Stage, name: &str, code: u8) -> Vec<(&'static str, String)> {
    let directory = stage.base.join(format!("hooks of the user {name}"));
    install(&directory, "hook.record", code, 0o755);
    let content = format!("[core]\n\thooksPath = {}\n", text(&directory));
    home(stage, name, &content)
}

#[cfg(unix)]
#[test]
fn a_hook_the_configuration_of_the_user_names_is_run_by_git() {
    if !alone!() {
        return;
    }
    let name = "a_hook_the_configuration_of_the_user_names_is_run_by_git";
    let cases: [(&str, Variables); 2] = [
        ("passes", |stage| hook_of_the_user(stage, "passes", 0)),
        ("fails", |stage| hook_of_the_user(stage, "fails", 1)),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    let (_directory, twin) = scratch(&stage);
    let (first, old) = (stage.id("first"), stage.id("unrelated"));
    let line = format!("{old} {first} {UNRELATED}");
    let update = Update::of(UNRELATED, &first, Expected::Value(&old));
    let records = twin.both().map(|repo| repo.root.join("hook.record"));
    if case == "passes" {
        assert_eq!(left(&twin, HOOK, update), Ok(()));
        assert_hooked(records, &line);
    } else {
        let refusal = refused(&twin, HOOK, update);
        assert!(aborted_by_the_hook(&refusal), "{refusal}");
        let [by_git, by_library] = records.map(|record| fs::read_to_string(record).unwrap());
        assert_eq!(by_library, by_git);
        assert!(by_library.contains(&line), "{by_library}");
    }
}

#[cfg(unix)]
const CONFIGURED_HOOK: &str = "a hook the configuration defines";

/// The settings by which Git 2.54 and later runs `program` around every
/// ref update, with no file in the directory of the hooks.
#[cfg(unix)]
fn hook_settings(program: &Path) -> String {
    let program = text(program);
    assert!(!program.contains(['\'', '#', ';', '"', '\\']), "{program}");
    format!("[hook \"probe\"]\n\tevent = reference-transaction\n\tcommand = '{program}'\n")
}

/// The update is left to `git` for the hook of the configuration, and
/// `git` lets the hook decide. A `git` that does not know such hooks
/// makes the update without it; then both twins do.
#[cfg(unix)]
fn configured_hook_decides(twin: &Twin, update: Update<'_>, records: [PathBuf; 2], fails: bool) {
    let old = tip(&twin.library, update.name);
    let Expected::Value(held) = update.expected else {
        panic!("{update:?}");
    };
    let line = format!("{held} {} {}", update.new, update.name);
    let (doubt, made) = left_for(twin, update);
    assert_eq!(doubt, CONFIGURED_HOOK);
    let ran = records[0].exists();
    assert_eq!(records[1].exists(), ran);
    assert!(ran || !git_at_least(2, 54), "git runs no configured hook");
    if !ran {
        assert!(made);
    } else if fails {
        assert!(!made);
        let [by_git, by_library] = records.map(|record| fs::read_to_string(record).unwrap());
        assert_eq!(by_library, by_git);
        assert!(by_library.contains(&line), "{by_library}");
        assert_eq!(tip(&twin.library, update.name), old);
        assert_eq!(tip(&twin.git, update.name), old);
    } else {
        assert!(made);
        assert_hooked(records, &line);
    }
}

/// A hook that only the configuration of the repository defines.
#[cfg(unix)]
#[test]
fn a_hook_the_configuration_defines_is_run_by_git() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, old) = (lab.id("first"), lab.id("unrelated"));
        let update = Update::of(UNRELATED, first, Expected::Value(old));
        for form in [Form::Loose, Form::Linked] {
            for (kind, code) in [("passes", 0), ("fails", 1)] {
                let twin = Twin::of(&lab, &format!("configured hook {form:?} {kind}"), form);
                let records = twin.both().map(|repo| {
                    let beside = repo.root.parent().unwrap();
                    let record = beside.join("hook.record");
                    let directory = beside.join("configured");
                    install(&directory, text(&record), code, 0o755);
                    let settings = hook_settings(&directory.join("reference-transaction"));
                    let config = common(repo).join("config");
                    let mut content = fs::read_to_string(&config).unwrap();
                    content.push_str(&settings);
                    fs::write(config, content).unwrap();
                    record
                });
                configured_hook_decides(&twin, update, records, code != 0);
            }
        }
    }
}

/// The same hook defined for every repository of the user.
#[cfg(unix)]
#[test]
fn a_hook_the_configuration_of_the_user_defines_is_run_by_git() {
    if !alone!() {
        return;
    }
    fn defined(stage: &Stage, name: &str, code: u8) -> Vec<(&'static str, String)> {
        let directory = stage
            .base
            .join(format!("configured hooks of the user {name}"));
        install(&directory, "hook.record", code, 0o755);
        let settings = hook_settings(&directory.join("reference-transaction"));
        home(stage, &format!("configured {name}"), &settings)
    }
    let name = "a_hook_the_configuration_of_the_user_defines_is_run_by_git";
    let cases: [(&str, Variables); 2] = [
        ("passes", |stage| defined(stage, "passes", 0)),
        ("fails", |stage| defined(stage, "fails", 1)),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    let (_directory, twin) = scratch(&stage);
    let (first, old) = (stage.id("first"), stage.id("unrelated"));
    let update = Update::of(UNRELATED, &first, Expected::Value(&old));
    let records = twin.both().map(|repo| repo.root.join("hook.record"));
    configured_hook_decides(&twin, update, records, case == "fails");
}

/// Both twins leave the update to `git`: the reason of the library and
/// what `git` made of it.
fn left_for(twin: &Twin, update: Update<'_>) -> (&'static str, bool) {
    let written = compare_written(twin, |repo| update.run(repo));
    let [Route::Subprocess(doubt)] = written.routes[..] else {
        panic!("{:?} for {update:?}", written.routes);
    };
    (doubt, written.result.is_ok())
}

/// Collects what differs from what a table says, to show all of it.
#[derive(Default)]
struct Findings(Vec<String>);

impl Findings {
    fn compare<T: PartialEq + Debug>(&mut self, at: &str, found: T, wanted: T) {
        if found != wanted {
            self.0
                .push(format!("{at}: found {found:?}, wanted {wanted:?}"));
        }
    }

    #[track_caller]
    fn done(self) {
        assert!(self.0.is_empty(), "\n{}", self.0.join("\n"));
    }
}

const BROKEN_REF: &str = "a ref file the library does not vouch for";
const NOT_A_REF: &str = "not a full ref name";
const UNSOUND_PACKED: &str = "a packed-refs file the library does not vouch for";
const GIT_REFUSES: &str = "git does not start with this configuration";
const BROKEN_HEAD: &str = "HEAD is not one the library vouches for";
const UNOPENED: &str = "the library cannot open the repository";

/// A loose ref file `git` did not write is for `git` to judge. It
/// refuses every update of one it cannot read, also the update that
/// expects nothing, where the library would take the packed value below
/// the file, or none, and write.
#[test]
fn a_damaged_ref_file_is_left_to_git() {
    if !alone!() {
        return;
    }
    type Damage = fn(&Path, &str);
    // The reason of the library, and whether `git` makes the update that
    // expects nothing, where that is the same for every `git`.
    let mut damages: Vec<(&str, Damage, &str, Option<bool>)> = vec![
        (
            "garbage",
            |file, _| fs::write(file, "garbage\n").unwrap(),
            BROKEN_REF,
            Some(false),
        ),
        (
            "empty",
            |file, _| fs::write(file, "").unwrap(),
            BROKEN_REF,
            Some(false),
        ),
        (
            "short id",
            |file, id| fs::write(file, format!("{}\n", &id[1..])).unwrap(),
            BROKEN_REF,
            Some(false),
        ),
        (
            "long id",
            |file, id| fs::write(file, format!("{id}abc\n")).unwrap(),
            BROKEN_REF,
            Some(false),
        ),
        (
            "no target",
            |file, _| fs::write(file, "ref: \n").unwrap(),
            NOT_A_REF,
            Some(false),
        ),
    ];
    #[cfg(unix)]
    damages.extend([
        // `git` reads the link as a symbolic ref, and here it writes
        // `main`.
        (
            "symbolic link",
            (|file, _| {
                let _ = fs::remove_file(file);
                std::os::unix::fs::symlink("refs/heads/main", file).unwrap();
            }) as Damage,
            IN_THE_WAY,
            None,
        ),
        (
            "unreadable",
            |file, id| {
                fs::write(file, format!("{id}\n")).unwrap();
                super::ref_updates::set_mode(file, 0o000);
            },
            BROKEN_REF,
            Some(false),
        ),
    ]);
    let mut findings = Findings::default();
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, old) = (lab.id("first"), lab.id("unrelated"));
        for (label, damage, doubt, any) in &damages {
            for form in [Form::Loose, Form::Packed] {
                // No update that expects the old value is made: the ref
                // does not hold it for `git`.
                let cases = [(Expected::Any, *any), (Expected::Value(old), Some(false))];
                for (expected, made) in cases {
                    let at = format!("{label} {form:?} {expected:?}");
                    let twin = Twin::of(&lab, &format!("damaged {at}"), form);
                    if form == Form::Packed {
                        keep_heads(&twin, first);
                    }
                    for repo in twin.both() {
                        damage(&repo.root.join(".git").join(UNRELATED), old);
                    }
                    // Whoever may read every file is not stopped by a mode.
                    let file = twin.library.root.join(".git").join(UNRELATED);
                    if *label == "unreadable" && fs::read(file).is_ok() {
                        continue;
                    }
                    let found = left_for(&twin, Update::of(UNRELATED, first, expected));
                    let made = made.unwrap_or(found.1);
                    findings.compare(&format!("{format} {at}"), found, (*doubt, made));
                }
            }
        }
    }
    findings.done();
}

/// A `packed-refs` file `git` did not write this way is read by `git`:
/// it goes on with some and stops at others, whatever it is asked.
#[test]
fn a_damaged_packed_refs_file_is_left_to_git() {
    if !alone!() {
        return;
    }
    type Change = fn(&str) -> String;
    let damages: [(&str, Change); 5] = [
        ("truncated last line", |text| {
            text[..text.len() - 8].to_owned()
        }),
        ("no final newline", |text| text.trim_end().to_owned()),
        ("crlf", |text| text.replace('\n', "\r\n")),
        ("garbage line", |text| {
            text.replacen(" refs/heads/side\n", " refs/heads/side\ngarbage here\n", 1)
        }),
        ("unsorted", |text| {
            let mut lines: Vec<&str> = text.split_inclusive('\n').collect();
            let main = lines
                .iter()
                .position(|line| line.ends_with(" refs/heads/main\n"));
            let main = main.unwrap();
            assert!(lines[main + 1].ends_with(" refs/heads/side\n"));
            lines.swap(main, main + 1);
            lines.concat()
        }),
    ];
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, old) = (lab.id("first"), lab.id("unrelated"));
        for (label, change) in damages {
            for expected in [Expected::Any, Expected::Value(old)] {
                let at = format!("{format} {label} {expected:?}");
                let twin = Twin::of(
                    &lab,
                    &format!("damaged packed {label} {expected:?}"),
                    Form::Packed,
                );
                keep_heads(&twin, first);
                for repo in twin.both() {
                    let file = repo.root.join(".git/packed-refs");
                    let content = fs::read_to_string(&file).unwrap();
                    let changed = change(&content);
                    assert_ne!(changed, content, "{at}");
                    fs::write(file, changed).unwrap();
                }
                // Which of them stop `git` is for `git` to say, and it
                // says so before the library is asked.
                let (doubt, made) = left_for(&twin, Update::of(UNRELATED, first, expected));
                assert!(
                    doubt == GIT_REFUSES || doubt == UNSOUND_PACKED,
                    "{at}: {doubt}"
                );
                assert_eq!(made, doubt == UNSOUND_PACKED, "{at}");
                if made {
                    assert_eq!(
                        tip(&twin.library, UNRELATED).as_deref(),
                        Some(first),
                        "{at}"
                    );
                }
            }
        }
    }
}

/// The ref store below `directory` as its files hold it, read without
/// `git`: with a damaged `HEAD`, or a variable that sends `git` to another
/// place, `git` answers no question about the repository at `directory`.
fn stored(directory: &Path) -> BTreeMap<String, String> {
    fn walk(base: &Path, below: &str, found: &mut BTreeMap<String, String>) {
        let path = base.join(below);
        let Ok(entry) = path.symlink_metadata() else {
            return;
        };
        if entry.is_dir() {
            let mut children: Vec<String> = fs::read_dir(&path)
                .unwrap()
                .map(|child| child.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            children.sort();
            for child in children {
                walk(base, &format!("{below}/{child}"), found);
            }
        } else {
            let content = fs::read(&path).unwrap_or_default();
            let content = match below.starts_with("logs/") {
                true => super::written::masked(&content).0,
                false => String::from_utf8_lossy(&content).into_owned(),
            };
            found.insert(below.to_owned(), content);
        }
    }
    let mut found = BTreeMap::new();
    for top in [
        "HEAD",
        "HEAD.lock",
        "packed-refs",
        "packed-refs.lock",
        "refs",
        "logs",
    ] {
        walk(directory, top, &mut found);
    }
    found
}

/// Without a `HEAD` that names a ref or holds an id, the directory is no
/// repository for `git`, and none for the library.
#[test]
fn a_damaged_head_is_left_to_git() {
    if !alone!() {
        return;
    }
    let damages: [(&str, Option<&str>, &str); 3] = [
        ("garbage", Some("garbage\n"), BROKEN_HEAD),
        ("empty", Some(""), BROKEN_HEAD),
        ("missing", None, UNOPENED),
    ];
    let mut findings = Findings::default();
    for format in FORMATS {
        let lab = Lab::new(format);
        let (first, old) = (lab.id("first"), lab.id("unrelated"));
        for (label, content, doubt) in damages {
            for expected in [Expected::Any, Expected::Value(old)] {
                let at = format!("{format} head {label} {expected:?}");
                let twin = Twin::of(
                    &lab,
                    &format!("damaged head {label} {expected:?}"),
                    Form::Loose,
                );
                for repo in twin.both() {
                    let head = repo.root.join(".git/HEAD");
                    match content {
                        Some(content) => fs::write(head, content).unwrap(),
                        None => fs::remove_file(head).unwrap(),
                    }
                }
                let before = stored(&twin.library.root.join(".git"));
                let update = Update::of(UNRELATED, first, expected);
                let by_git = with_backend(Choice::Subprocess, || update.run(&twin.git))
                    .map_err(|error| rootless(&error.to_string(), &twin.git));
                let (made, taken) =
                    routes(|| with_backend(Choice::Library, || update.run(&twin.library)));
                let by_library = made.map_err(|error| rootless(&error.to_string(), &twin.library));
                assert_eq!(by_library, by_git, "{at}");
                let refusal = by_library.unwrap_err();
                assert!(refusal.contains("not a git repository"), "{at}: {refusal}");
                findings.compare(&at, only_routes(taken), vec![Route::Subprocess(doubt)]);
                for repo in twin.both() {
                    assert_eq!(stored(&repo.root.join(".git")), before, "{at}");
                }
            }
        }
    }
    findings.done();
}

/// Values of a ref that name no object the repository holds by itself.
#[test]
fn a_ref_of_a_missing_or_borrowed_object_is_updated_as_git_does() {
    if !alone!() {
        return;
    }
    let by_the_library = match by_library() {
        Expect::Git(doubt) => Route::Subprocess(doubt),
        _ => Route::Library,
    };
    let mut findings = Findings::default();
    for format in FORMATS {
        let lab = Lab::new(format);
        let first = lab.id("first");
        let nothing = super::objects::absent(first);

        // The old value names nothing. Neither `git` nor the library
        // reads the object a ref is taken from.
        let dangling = "refs/heads/dangling";
        for expected in [Expected::Value(&nothing), Expected::Any] {
            let twin = Twin::of(&lab, &format!("dangling {expected:?}"), Form::Loose);
            for repo in twin.both() {
                let file = repo.root.join(".git").join(dangling);
                fs::write(file, format!("{nothing}\n")).unwrap();
            }
            let written = compare_written(&twin, |repo| {
                Update::of(dangling, first, expected).run(repo)
            });
            let at = format!("{format} dangling {expected:?}");
            findings.compare(&at, written.routes.clone(), vec![by_the_library]);
            findings.compare(&at, written.timed().result, Ok(()));
            assert_eq!(tip(&twin.library, dangling).as_deref(), Some(first));
        }

        // The new value is an object of a store the repository borrows.
        let twin = Twin::of(&lab, "borrowed", Form::Alternates);
        let old = lab.id("unrelated");
        let update = Update::of(UNRELATED, first, Expected::Value(old));
        let written = compare_written(&twin, |repo| update.run(repo));
        let at = format!("{format} borrowed");
        findings.compare(&at, written.routes.clone(), vec![by_the_library]);
        findings.compare(&at, written.timed().result, Ok(()));
    }
    findings.done();
}

const ENVIRONMENT: &str = "a Git environment variable is set";
const CHOSEN: &str = "the git backend is chosen";

/// What `git` reads from the environment decides for the library as well:
/// a variable that moves the repository or its settings leaves the update
/// to `git`, and so does the choice of the `git` backend.
#[test]
fn the_environment_decides_who_updates() {
    if !alone!() {
        return;
    }
    let name = "the_environment_decides_who_updates";
    let cases: [(&str, Variables); 11] = [
        ("dir", |stage| vec![("GIT_DIR", stage.path("other/.git"))]),
        ("common", |stage| {
            vec![("GIT_COMMON_DIR", stage.path("other/.git"))]
        }),
        ("tree", |stage| vec![("GIT_WORK_TREE", stage.path("plain"))]),
        ("namespace", |_| vec![("GIT_NAMESPACE", "space".to_owned())]),
        ("count", |_| {
            vec![
                ("GIT_CONFIG_COUNT", "1".to_owned()),
                ("GIT_CONFIG_KEY_0", "core.logAllRefUpdates".to_owned()),
                ("GIT_CONFIG_VALUE_0", "false".to_owned()),
            ]
        }),
        ("parameters", |_| {
            vec![(
                "GIT_CONFIG_PARAMETERS",
                "'core.logAllRefUpdates=false'".to_owned(),
            )]
        }),
        ("global", |stage| {
            vec![("GIT_CONFIG_GLOBAL", stage.path("unreplaced.config"))]
        }),
        ("no-system", |_| {
            vec![("GIT_CONFIG_NOSYSTEM", "1".to_owned())]
        }),
        ("backend", |_| vec![(BACKEND_VARIABLE, "git".to_owned())]),
        ("trace", |_| vec![("GIT_TRACE", "1".to_owned())]),
        ("author", |_| {
            vec![("GIT_AUTHOR_NAME", "Somebody".to_owned())]
        }),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    let first = stage.id("first");
    match case.as_str() {
        // `git` writes into another repository, so the two updates are
        // of two names there, and the files tell what became of them.
        "dir" | "common" => {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap().join("repo");
            copy_tree(&stage.base.join("loose"), &root);
            let repo = GitRepo::at(&root);
            let elsewhere = stage.base.join("other/.git");
            let before = stored(&root.join(".git"));
            let id = stage.id("other-main");
            let names = ["git", "library"].map(|by| format!("refs/heads/{case}-by-{by}"));
            let write = |name: &str| repo.update_ref(name, &id, Expected::Any, Some("moved"));
            let by_git = with_backend(Choice::Subprocess, || write(&names[0]));
            let (by_library, taken) = routes(|| with_backend(Choice::Library, || write(&names[1])));
            assert_eq!(only_routes(taken), [Route::Subprocess(ENVIRONMENT)]);
            let said = |made: Result<()>, name: &str| {
                made.map_err(|error| untraced(&error.to_string()).replace(name, "<name>"))
            };
            assert_eq!(said(by_library, &names[1]), said(by_git, &names[0]));
            // Each of the two repositories holds the same of both names.
            let (here, there) = (stored(&root.join(".git")), stored(&elsewhere));
            let placed = |name: &str| {
                let log = format!("logs/{name}");
                [&here, &there].map(|found| (found.get(name).cloned(), found.get(&log).cloned()))
            };
            assert_eq!(placed(&names[1]), placed(&names[0]));
            assert!(placed(&names[1]).iter().any(|(held, _)| held.is_some()));
            if case == "dir" {
                assert_eq!(here, before);
                assert_eq!(placed(&names[1])[1].0, Some(format!("{id}\n")));
            }
        }
        "backend" => {
            let (_directory, twin) = scratch(&stage);
            let old = tip(&twin.library, UNRELATED).unwrap();
            let update = Update::of(UNRELATED, &first, Expected::Value(&old));
            with_backend(Choice::Subprocess, || update.run(&twin.git)).unwrap();
            // Nothing is forced here: the variable chooses.
            let (made, taken) = routes(|| update.run(&twin.library));
            made.unwrap();
            assert_eq!(only_routes(taken), [Route::Subprocess(CHOSEN)]);
            assert_same(&snapshot(&twin.library), &snapshot(&twin.git), "backend");
        }
        _ => {
            let expect = match case.as_str() {
                "trace" | "author" => by_library(),
                _ => Expect::Git(ENVIRONMENT),
            };
            let (_directory, twin) = scratch(&stage);
            let old = tip(&twin.library, UNRELATED).unwrap();
            let update = Update::of(UNRELATED, &first, Expected::Value(&old));
            let made = agree_written(&twin, expect, |repo| update.run(repo));
            assert_eq!(made, Ok(()), "{case}");
            let fresh = Update::of("refs/heads/fresh", &first, Expected::Any);
            let made = agree_written(&twin, expect, |repo| fresh.run(repo));
            assert_eq!(made, Ok(()), "{case}");
            // The setting of the variables is in force: `git` begins no
            // reflog.
            let logged = twin
                .library
                .root
                .join(".git/logs/refs/heads/fresh")
                .exists();
            assert_eq!(
                logged,
                !matches!(case.as_str(), "count" | "parameters"),
                "{case}"
            );
        }
    }
}
