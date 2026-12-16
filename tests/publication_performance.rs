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

/// Runs the command in `cwd` and gives what it printed and the `git`
/// processes it started itself, traced into `trace` outside the work tree.
/// No `GIT_` variable and no configuration of whoever runs the tests
/// reaches the command.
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
    (json(&output), git_started(trace))
}

#[test]
fn a_publication_starts_git_for_the_remote_alone() {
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
    // The work tree is listed, staged into a private index, checked and
    // written as a tree in the process: `git` runs to fetch, list and push
    // alone.
    for (command, commands, pushes) in [("plan", &planning, 0), ("publish", &publishing, 1)] {
        assert_remote_only(command, commands);
        let started = |name: &str| {
            let named = commands.iter().filter(|argv| git_subcommand(argv) == name);
            named.count()
        };
        assert!(started("ls-remote") >= 1, "{command}: {commands:?}");
        assert_eq!(started("push"), pushes, "{command}: {commands:?}");
    }
}

/// Commands that read and change local state alone start no `git`
/// process, but for `doctor`, which asks for Git's version alone.
#[test]
fn local_commands_start_no_git() {
    let fixture = managed_fixture();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "local",
            "--title",
            "Local",
            "--purpose",
            "Read local state without Git.",
            "--timestamp",
            "20260829-170400",
        ],
    );
    let task = fixture.shared.join("20260829-170400-local");
    document_task(&task);
    std::fs::write(task.join("notes.txt"), "notes\n").unwrap();
    for (index, args) in [
        &["instructions", "--repo", "."][..],
        &["config", "show"],
        &["doctor"],
        &["task", "list"],
        &["task", "show", "20260829-170400-local"],
        &["task", "status"],
        &["storage", "status"],
    ]
    .into_iter()
    .enumerate()
    {
        let trace = fixture.root.join(format!("local-{index}.trace.jsonl"));
        let (_, commands) = traced(&task, args, &trace);
        let asked = commands.iter().map(|argv| git_subcommand(argv));
        let expected: &[&str] = match args {
            ["doctor"] => &["version"],
            _ => &[],
        };
        assert_eq!(
            asked.collect::<Vec<_>>(),
            expected,
            "{args:?}: {commands:?}"
        );
    }
}
