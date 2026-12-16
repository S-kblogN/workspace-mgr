mod common;

use std::path::Path;

use common::*;

fn managed_fixture() -> GitFixture {
    let fixture = GitFixture::new();
    workspace(&fixture.seed, ["manage"]);
    fixture.commit_seed("Add workspace policy");
    fixture.clone_shared();
    fixture
}

/// The arguments of every `git` process a command started, from the trace
/// Git writes for it.
fn started(trace: &Path) -> Vec<Vec<String>> {
    std::fs::read_to_string(trace)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["event"] == "start")
        .map(|event| {
            event["argv"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|arg| arg.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// How many of `commands` carry every argument of `wanted`.
fn count(commands: &[Vec<String>], wanted: &[&str]) -> usize {
    commands
        .iter()
        .filter(|argv| {
            wanted
                .iter()
                .all(|arg| argv.iter().any(|given| given == arg))
        })
        .count()
}

/// Runs the command in `cwd` and gives what it printed and the `git`
/// processes it started, traced into `trace` outside the work tree. No
/// `GIT_` variable and no configuration of whoever runs the tests reaches
/// the command.
fn traced(cwd: &Path, args: &[&str], trace: &Path) -> (serde_json::Value, Vec<Vec<String>>) {
    let home = trace.with_extension("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut command = binary_command();
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    let output = command
        .args(args)
        .current_dir(cwd)
        .env("XDG_CONFIG_HOME", home.join("none"))
        .env("HOME", &home)
        .env("TZ", "UTC")
        .env("WORKSPACE_MGR_FORMAT", "json")
        .env("GIT_TRACE2_EVENT", trace)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    (json(&output), started(trace))
}

#[test]
fn a_publication_lists_the_work_tree_and_stages_one_private_index_once() {
    let fixture = managed_fixture();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "traced",
            "--title",
            "Traced",
            "--purpose",
            "Count the Git processes of a publication.",
            "--timestamp",
            "20260829-170300",
        ],
    );
    let task_id = "20260829-170300-traced";
    let task = fixture.shared.join(task_id);
    document_task(&task);
    std::fs::create_dir(task.join("results")).unwrap();
    for index in 0..20 {
        std::fs::write(
            task.join(format!("results/{index:02}.txt")),
            format!("result {index}\n"),
        )
        .unwrap();
    }
    let (plan, planning) = traced(&task, &["plan"], &fixture.root.join("plan.trace.jsonl"));
    assert_eq!(plan["status"], "dry_run");
    let (published, publishing) = traced(
        &task,
        &["publish", "-m", "Publish the traced task"],
        &fixture.root.join("publish.trace.jsonl"),
    );
    assert_eq!(published["status"], "pushed");
    // What the plan showed is what was published.
    assert_eq!(published["tree_oid"], plan["tree_oid"]);
    let commit = published["commit_oid"].as_str().unwrap();
    let tree = git(
        &fixture.shared,
        ["rev-parse", &format!("{commit}^{{tree}}")],
    );
    assert_eq!(
        String::from_utf8_lossy(&tree.stdout).trim(),
        plan["tree_oid"].as_str().unwrap()
    );
    let listed = git(
        &fixture.shared,
        ["ls-tree", "-r", "--name-only", commit, "--", task_id],
    );
    let listed = String::from_utf8_lossy(&listed.stdout);
    for index in 0..20 {
        assert!(
            listed.contains(&format!("{task_id}/results/{index:02}.txt")),
            "{listed}"
        );
    }
    // The scopes are listed once for the boundaries of local state and once
    // with the storage records beside them, and `publish` lists both again
    // for its placement; every other step is given the kept answer.
    for (command, commands, listings) in [("plan", &planning, 2), ("publish", &publishing, 4)] {
        assert!(
            count(commands, &["ls-files", "--cached", "--others"]) <= listings,
            "{command}: {commands:?}"
        );
        // Nothing is written into the work tree, so one private index is
        // staged and checked, and its content is copied for every later
        // step that needs the same. The index is filled from the base tree,
        // checked and written as a tree in the process.
        for (wanted, times) in [
            (&["add"][..], 1),
            (&["status", "--ignored"][..], 1),
            (&["read-tree"][..], 0),
            (&["write-tree"][..], 0),
            (&["diff"][..], 0),
            (&["update-index"][..], 0),
        ] {
            assert_eq!(
                count(commands, wanted),
                times,
                "{command}, {wanted:?}: {commands:?}"
            );
        }
    }
}
