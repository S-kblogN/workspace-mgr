//! Ref updates of the program beside other writers at the same moment:
//! `git update-ref` on the same ref, and `git pack-refs` and `git gc`
//! rewriting the files of the ref store. Of two writers that expect one
//! value, one wins and the other is refused; no update is lost, and every
//! reflog holds the updates in the order they were made.

use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;
use crate::git::Expected;

/// A copy of the lab with `count` commits in a line, oldest first, all kept
/// by `refs/keep/line` so that a collection of garbage keeps them too.
fn line_of_commits(lab: &Lab, name: &str, count: usize) -> (GitRepo, Vec<String>) {
    let repo = lab.copy(name);
    let tree = git_fed(&repo, &["mktree"], b"");
    let mut commits: Vec<String> = Vec::new();
    for number in 0..count {
        let mut args = vec![
            "commit-tree".to_owned(),
            tree.clone(),
            "-m".to_owned(),
            format!("commit {number}"),
        ];
        if let Some(parent) = commits.last() {
            args.extend(["-p".to_owned(), parent.clone()]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        commits.push(git_fed(&repo, &args, b""));
    }
    git(
        &repo,
        ["update-ref", "refs/keep/line", commits.last().unwrap()],
    );
    (repo, commits)
}

/// The lines of the reflog of `name`, each as its old and its new value and
/// its message.
fn reflog(repo: &GitRepo, name: &str) -> Vec<(String, String, String)> {
    let log = fs::read_to_string(repo.root.join(".git/logs").join(name)).unwrap();
    log.lines()
        .map(|line| {
            let (head, message) = line.split_once('\t').unwrap();
            let mut fields = head.split(' ');
            let old = fields.next().unwrap().to_owned();
            let new = fields.next().unwrap().to_owned();
            (old, new, message.to_owned())
        })
        .collect()
}

/// The program and `git update-ref` set one branch at the same moment,
/// each from the value it holds to a commit of its own, round after round:
/// exactly one of the two wins each round, the branch holds what the winner
/// wrote, and its reflog has one line for each round, from the winner.
#[test]
fn of_two_writers_that_expect_one_value_one_wins() {
    if !alone!() {
        return;
    }
    const ROUNDS: usize = 24;
    for format in FORMATS {
        let lab = Lab::new(format);
        let (repo, commits) = line_of_commits(&lab, "contended", 2 * ROUNDS + 1);
        let name = "refs/heads/contended";
        git(&repo, ["update-ref", "-m", "start", name, &commits[0]]);
        let mut current = commits[0].clone();
        let mut winners = Vec::new();
        for round in 0..ROUNDS {
            let by_program = &commits[2 * round + 1];
            let by_git = &commits[2 * round + 2];
            let (said_program, said_git) = (format!("program {round}"), format!("git {round}"));
            let start = Barrier::new(2);
            let (program, git_made) = std::thread::scope(|scope| {
                let program = scope.spawn(|| {
                    start.wait();
                    let expected = Expected::Value(&current);
                    repo.update_ref(name, by_program, expected, Some(&said_program))
                });
                let by_git = scope.spawn(|| {
                    start.wait();
                    let args = ["update-ref", "-m", &said_git, name, by_git, &current];
                    repo.run_unchecked(args).unwrap().success()
                });
                (program.join().unwrap(), by_git.join().unwrap())
            });
            let tip = git(&repo, ["rev-parse", name]);
            let at = format!("{format} round {round}");
            match (&program, git_made) {
                (Ok(()), false) => assert_eq!(&tip, by_program, "{at}"),
                (Err(_), true) => assert_eq!(&tip, by_git, "{at}"),
                _ => panic!("{at}: the program {program:?}, git made it: {git_made}"),
            }
            winners.push((current.clone(), tip.clone(), program.is_ok()));
            current = tip;
        }
        let lines = reflog(&repo, name);
        assert_eq!(lines.len(), ROUNDS + 1, "{format}: {lines:#?}");
        for ((old, new, message), (before, after, program)) in lines[1..].iter().zip(&winners) {
            assert_eq!((old, new), (before, after), "{format}");
            let by = if *program { "program" } else { "git" };
            assert!(message.starts_with(by), "{format}: {message}");
        }
    }
}

/// `git pack-refs` packs a ref and removes its loose file under the lock of
/// the ref while the program waits for that lock, having found no
/// `packed-refs` before: the library then finds no ref, where a look anew
/// finds the value expected, packed. The update is made all the same,
/// whether it expects that value or takes any. Where `packed-refs` is there,
/// the library holds its lock while it waits, and `git pack-refs` waits for
/// the library.
#[test]
fn a_ref_packed_while_its_update_waits_for_the_lock_is_updated() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        for (case, expects) in [("expecting", true), ("taking-any", false)] {
            let at = format!("{format} {case}");
            let (repo, commits) = line_of_commits(&lab, case, 2);
            let (repo, commits) = (&repo, &commits);
            let git_dir = repo.root.join(".git");
            assert!(!git_dir.join("packed-refs").exists(), "{at}");
            // The program waits for the lock long enough for what follows.
            git(repo, ["config", "core.filesRefLockTimeout", "30000"]);
            let name = "refs/heads/waiting";
            git(repo, ["update-ref", "-m", "start", name, &commits[0]]);
            let expected = match expects {
                true => Expected::Value(&commits[0]),
                false => Expected::Any,
            };
            // The lock under which `git pack-refs` removes the loose ref.
            let lock = git_dir.join(format!("{name}.lock"));
            fs::write(&lock, b"").unwrap();
            let (packed, updated) = std::thread::scope(|scope| {
                let update = scope.spawn(move || {
                    repo.update_ref(name, &commits[1], expected, Some("by the program"))
                });
                // Time for the program to look for `packed-refs` and to wait.
                std::thread::sleep(std::time::Duration::from_secs(1));
                let args = ["pack-refs", "--all", "--no-prune"];
                let packed = repo.run_unchecked(args).unwrap().success();
                if packed {
                    fs::remove_file(git_dir.join(name)).unwrap();
                }
                fs::remove_file(&lock).unwrap();
                (packed, update.join().unwrap())
            });
            assert!(packed, "{at}: git pack-refs");
            updated.unwrap_or_else(|error| panic!("{at}: {error}"));
            assert_eq!(git(repo, ["rev-parse", name]), commits[1], "{at}");
            let lines = reflog(repo, name);
            let (old, new, message) = lines.last().unwrap();
            assert_eq!((old, new), (&commits[0], &commits[1]), "{at}");
            assert_eq!(message, "by the program", "{at}");
        }
    }
}

/// Four threads of the program each take a branch of its own through a
/// line of commits, while `git pack-refs` and `git gc` run over and over
/// beside them: every update arrives, and every reflog has the steps in
/// order. Half of the threads expect the value they wrote last, the other
/// half take any value, and their reflog lines name the value replaced all
/// the same.
#[test]
fn updates_beside_packing_and_collecting_all_arrive() {
    if !alone!() {
        return;
    }
    const STEPS: usize = 24;
    for format in FORMATS {
        let lab = Lab::new(format);
        let (repo, commits) = line_of_commits(&lab, "collected", STEPS + 1);
        let (repo, commits) = (&repo, &commits);
        let chains: Vec<String> = (0..4)
            .map(|chain| format!("refs/heads/chain-{chain}"))
            .collect();
        for name in &chains {
            git(repo, ["update-ref", "-m", "step 0", name, &commits[0]]);
        }
        let stop = AtomicBool::new(false);
        let (packs, collections) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let again = |args: &[&str], count: &AtomicUsize| {
            while !stop.load(Ordering::SeqCst) {
                // The two get in each other's way at times; that is between
                // them. What is asked here is what became of the updates.
                let _ = repo.run_unchecked(args.iter().copied());
                count.fetch_add(1, Ordering::SeqCst);
            }
        };
        let (again, packs, collections) = (&again, &packs, &collections);
        let written: Vec<std::result::Result<(), String>> = std::thread::scope(|scope| {
            scope.spawn(move || again(&["pack-refs", "--all", "--prune"], packs));
            scope.spawn(move || again(&["gc", "-q", "--prune=now"], collections));
            let writers: Vec<_> = chains
                .iter()
                .enumerate()
                .map(|(chain, name)| {
                    scope.spawn(move || {
                        for step in 1..=STEPS {
                            // Not ahead of the two: every few steps meet
                            // another packing and another collection.
                            while packs.load(Ordering::SeqCst) < step / 2
                                || collections.load(Ordering::SeqCst) < step / 8
                            {
                                std::thread::yield_now();
                            }
                            let message = format!("step {step}");
                            let old = match chain % 2 {
                                0 => Expected::Value(&commits[step - 1]),
                                _ => Expected::Any,
                            };
                            repo.update_ref(name, &commits[step], old, Some(&message))
                                .map_err(|error| format!("{name} {message}: {error}"))?;
                        }
                        Ok(())
                    })
                })
                .collect();
            let written = writers
                .into_iter()
                .map(|writer| writer.join().unwrap())
                .collect();
            stop.store(true, Ordering::SeqCst);
            written
        });
        for result in written {
            result.unwrap_or_else(|error| panic!("{format}: {error}"));
        }
        assert!(packs.load(Ordering::SeqCst) >= STEPS / 2, "{format}");
        let zeros = "0".repeat(commits[0].len());
        for name in &chains {
            let tip = git(repo, ["rev-parse", name]);
            assert_eq!(tip, commits[STEPS], "{format} {name}");
            let lines = reflog(repo, name);
            assert_eq!(lines.len(), STEPS + 1, "{format} {name}: {lines:#?}");
            for (step, (old, new, message)) in lines.iter().enumerate() {
                let before = step
                    .checked_sub(1)
                    .map_or(&zeros, |before| &commits[before]);
                assert_eq!((old, new), (before, &commits[step]), "{format} {name}");
                assert_eq!(message, &format!("step {step}"), "{format} {name}");
            }
        }
        git(repo, ["fsck", "--no-progress", "--strict"]);
    }
}
