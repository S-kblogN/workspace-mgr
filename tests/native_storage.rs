mod common;

use common::*;
use md5::Digest;

#[test]
fn automatic_policy_plans_without_mutation_and_publishes_to_s3() {
    let fixture = GitFixture::new();
    let storage_remote = fixture.root.join("storage-remote");
    workspace(
        &fixture.seed,
        ["manage", "--s3-url", storage_remote.to_str().unwrap()],
    );
    fixture.commit_seed("Initialize automatic storage policy");
    fixture.clone_shared();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "automatic-placement",
            "--title",
            "Automatic placement",
            "--purpose",
            "Test automatic S3 routing.",
            "--timestamp",
            "20260829-170450",
        ],
    );
    let task_id = "20260829-170450-automatic-placement";
    let task = fixture.shared.join(task_id);
    document_task(&task);
    std::fs::write(task.join("large.bin"), vec![7_u8; 10_485_761]).unwrap();
    std::fs::write(task.join("review-band.bin"), vec![6_u8; 2_097_152]).unwrap();
    std::fs::write(task.join("small.bin"), vec![5_u8; 1_048_575]).unwrap();

    let review_status = workspace(
        &task,
        [
            "storage",
            "status",
            &format!("{task_id}/review-band.bin"),
            &format!("{task_id}/small.bin"),
        ],
    );
    assert_eq!(
        json(&review_status)["placements"][0]["warnings"][0]["code"],
        "semantic-placement-review"
    );
    assert!(
        json(&review_status)["placements"][1]
            .get("warnings")
            .is_none()
    );

    let plan = workspace(&task, ["plan"]);
    assert_eq!(json(&plan)["status"], "dry_run");
    let plan_json = json(&plan);
    let decisions = plan_json["storage"]["placement"]["decisions"]
        .as_array()
        .unwrap();
    let large = decisions
        .iter()
        .find(|decision| decision["path"] == format!("{task_id}/large.bin"))
        .unwrap();
    assert_eq!(large["target"], "s3");
    assert_eq!(large["basis"], "automatic-size-fallback");
    assert_eq!(large["payload_bytes"], 10_485_761);
    let review_band = decisions
        .iter()
        .find(|decision| decision["path"] == format!("{task_id}/review-band.bin"))
        .unwrap();
    assert_eq!(review_band["target"], "git");
    assert_eq!(review_band["basis"], "automatic-size-fallback");
    assert_eq!(
        review_band["warnings"][0]["code"],
        "semantic-placement-review"
    );
    assert!(
        !decisions
            .iter()
            .any(|decision| decision["path"] == format!("{task_id}/small.bin"))
    );
    assert_eq!(
        json(&plan)["storage"]["placement"]["recommended_s3_minimum_bytes"],
        1_048_576
    );
    assert_eq!(
        json(&plan)["storage"]["placement"]["automatic_s3_above_bytes"],
        10_485_760
    );
    assert!(!task.join("large.bin.wm-storage.json").exists());
    assert!(!storage_remote.exists());

    let published = workspace(&task, ["publish", "-m", "Publish automatic placement"]);
    assert_eq!(json(&published)["status"], "pushed");
    assert!(task.join("large.bin.wm-storage.json").is_file());
    let native: serde_json::Value =
        serde_json::from_slice(&std::fs::read(task.join("large.bin.wm-storage.json")).unwrap())
            .unwrap();
    assert_eq!(native["schema_version"], 2);
    assert_eq!(native["kind"], "file");
    assert_eq!(native["checksum"]["algorithm"], "md5");
    assert!(native.get("outs").is_none());
    assert!(native.get("cloud").is_none());
    assert!(!task.join("large.bin.dvc").exists());
    assert!(storage_remote.exists());

    std::fs::write(task.join("second-large.bin"), vec![8_u8; 10_485_761]).unwrap();
    let second_plan = workspace(&task, ["plan"]);
    assert_eq!(json(&second_plan)["status"], "dry_run");
    assert!(
        json(&second_plan)["storage"]["placement"]["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|decision| {
                decision["path"] == format!("{task_id}/second-large.bin")
                    && decision["target"] == "s3"
            })
    );
    assert!(
        !json(&second_plan)["changed_paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path == &format!("{task_id}/second-large.bin"))
    );
    assert!(!task.join("second-large.bin.wm-storage.json").exists());
}

#[cfg(unix)]
#[test]
fn automatic_s3_placement_refuses_backslash_paths_before_engine_writes() {
    let fixture = GitFixture::new();
    let storage_remote = fixture.root.join("storage-remote");
    workspace(
        &fixture.seed,
        ["manage", "--s3-url", storage_remote.to_str().unwrap()],
    );
    fixture.commit_seed("Initialize automatic storage policy");
    fixture.clone_shared();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "backslash-placement",
            "--title",
            "Backslash placement",
            "--purpose",
            "Refuse storage boundaries the engine cannot address.",
            "--timestamp",
            "20260829-170455",
        ],
    );
    let task_id = "20260829-170455-backslash-placement";
    let task = fixture.shared.join(task_id);
    document_task(&task);
    let top_level = format!("{task_id}/top\\level.bin");
    std::fs::write(task.join("top\\level.bin"), vec![7_u8; 10_485_761]).unwrap();

    for args in [
        vec!["plan"],
        vec!["publish", "-m", "Publish a backslash file name"],
        vec![
            "storage",
            "set",
            &top_level,
            "--to",
            "s3",
            "--reason",
            "Explicit S3 placement is refused too.",
        ],
    ] {
        let refused = workspace_unchecked(&task, &args);
        assert_eq!(refused.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains(&format!("{top_level:?} contains a backslash")),
            "{stderr}"
        );
        assert!(!task.join("top\\level.bin.wm-storage.json").exists());
        assert!(!task.join(".gitignore").exists());
        assert!(!storage_remote.exists());
    }

    workspace(
        &task,
        [
            "storage",
            "set",
            &top_level,
            "--to",
            "git",
            "--reason",
            "Keep the backslash file name in Git.",
        ],
    );
    let in_git = workspace(&task, ["publish", "-m", "Publish backslash file in Git"]);
    assert_eq!(json(&in_git)["status"], "pushed");
    let commit = json(&in_git)["commit_oid"].as_str().unwrap().to_owned();
    assert!(
        git_unchecked(
            &fixture.remote,
            ["cat-file", "-e", &format!("{commit}:{top_level}")]
        )
        .status
        .success()
    );

    let nested = format!("{task_id}/d\\x/big.bin");
    std::fs::create_dir(task.join("d\\x")).unwrap();
    std::fs::write(task.join("d\\x").join("big.bin"), vec![7_u8; 10_485_761]).unwrap();
    let refused = workspace_unchecked(&task, ["publish", "-m", "Publish a backslash directory"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains(&format!("{nested:?} contains a backslash"))
    );
    assert!(!task.join("d\\x").join("big.bin.wm-storage.json").exists());
    assert!(!storage_remote.exists());

    let renamed = format!("{task_id}/dx/big.bin");
    workspace(&task, ["move", &nested, &renamed]);
    let in_s3 = workspace(&task, ["publish", "-m", "Publish renamed data in S3"]);
    assert_eq!(json(&in_s3)["status"], "pushed");
    assert_eq!(
        json(&in_s3)["storage"]["placement"]["placed_in_s3"],
        serde_json::json!([renamed])
    );
    assert!(task.join("dx").join("big.bin.wm-storage.json").is_file());
    assert!(storage_remote.exists());
}

#[cfg(unix)]
#[test]
fn engine_metadata_at_a_backslash_path_is_reported_and_recoverable() {
    let fixture = GitFixture::new();
    let storage_remote = fixture.root.join("storage-remote");
    workspace(
        &fixture.seed,
        ["manage", "--s3-url", storage_remote.to_str().unwrap()],
    );
    fixture.commit_seed("Initialize automatic storage policy");
    fixture.clone_shared();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "backslash-recovery",
            "--title",
            "Backslash recovery",
            "--purpose",
            "Recover metadata the engine cannot address.",
            "--timestamp",
            "20260829-170456",
        ],
    );
    let task_id = "20260829-170456-backslash-recovery";
    let task = fixture.shared.join(task_id);
    document_task(&task);
    let top_level = format!("{task_id}/top\\level.bin");
    std::fs::write(task.join("top\\level.bin"), vec![7_u8; 10_485_761]).unwrap();
    // Imported metadata can preserve a historical boundary spelling. It must
    // remain visible and recoverable through an explicit move.
    let payload = std::fs::read(task.join("top\\level.bin")).unwrap();
    let digest = md5::Md5::digest(&payload)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    std::fs::write(
        task.join("top\\level.bin.wm-storage.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": 1, "path": "top\\level.bin", "kind": "file",
            "checksum": { "algorithm": "md5", "digest": digest }, "size": payload.len()
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(task.join(".gitignore"), "/top\\\\level.bin\n").unwrap();
    let cache = fixture
        .shared
        .join(".workspace-mgr/local/cache/objects/md5")
        .join(&digest[..2])
        .join(&digest[2..]);
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(cache, payload).unwrap();
    assert!(task.join("top\\level.bin.wm-storage.json").is_file());
    let stale_pointer = format!("{top_level}.wm-storage.json");

    for args in [
        vec!["plan"],
        vec!["publish", "-m", "Publish unaddressable metadata"],
        vec!["storage", "hydrate"],
        vec![
            "storage",
            "set",
            &top_level,
            "--to",
            "git",
            "--reason",
            "Removal would leave the payload ignored.",
        ],
    ] {
        let refused = workspace_unchecked(&task, &args);
        assert_eq!(refused.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains(&format!("{stale_pointer:?} contains a backslash")),
            "{stderr}"
        );
        assert!(stderr.contains("workspace-mgr move"), "{stderr}");
        assert!(task.join("top\\level.bin.wm-storage.json").is_file());
    }

    let renamed = format!("{task_id}/top-level.bin");
    workspace(&task, ["move", &top_level, &renamed]);
    let published = workspace(&task, ["publish", "-m", "Publish recovered data"]);
    assert_eq!(json(&published)["status"], "pushed");
    let pointer = format!("{renamed}.wm-storage.json");
    assert_eq!(
        json(&published)["storage"]["s3"]["pushed"],
        serde_json::json!([pointer])
    );
    assert!(!task.join("top\\level.bin.wm-storage.json").exists());
    assert!(storage_remote.exists());
}

#[test]
fn placement_publish_and_hydrate_use_an_isolated_local_remote() {
    let fixture = GitFixture::new();
    let dvc_remote = fixture.root.join("dvc-remote");
    workspace(
        &fixture.seed,
        ["manage", "--s3-url", dvc_remote.to_str().unwrap()],
    );
    let config = std::fs::read_to_string(fixture.seed.join(".workspace-mgr.toml")).unwrap();
    assert!(config.contains("[s3]"));
    assert!(config.contains(&format!("url = {:?}", dvc_remote.to_str().unwrap())));
    assert!(!fixture.seed.join(".dvc").exists());
    assert!(!fixture.seed.join(".dvcignore").exists());
    fixture.commit_seed("Initialize managed DVC repository");
    fixture.clone_shared();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "dvc-flow",
            "--title",
            "DVC flow",
            "--purpose",
            "Test local DVC publication.",
            "--timestamp",
            "20260829-170500",
        ],
    );
    let task_name = "20260829-170500-dvc-flow";
    let task = fixture.shared.join(task_name);
    document_task(&task);
    let data = task.join("data.bin");
    std::fs::write(&data, b"version one\n").unwrap();
    let bundle = task.join("bundle");
    std::fs::create_dir(&bundle).unwrap();
    std::fs::write(bundle.join("alpha.txt"), b"alpha\n").unwrap();
    std::fs::write(bundle.join("bulk.bin"), vec![4_u8; 1_048_576]).unwrap();

    let placed = workspace(
        &task,
        [
            "storage",
            "set",
            &format!("{task_name}/data.bin"),
            &format!("{task_name}/bundle"),
            "--to",
            "s3",
            "--reason",
            "Exercise explicit S3 placement.",
        ],
    );
    assert_eq!(json(&placed)["status"], "updated");
    assert_eq!(json(&placed)["remote_writes"], false);
    let placed_json = json(&placed);
    let placements = placed_json["placements"].as_array().unwrap();
    let small_file = placements
        .iter()
        .find(|placement| placement["path"] == format!("{task_name}/data.bin"))
        .unwrap();
    assert_eq!(small_file["boundary"], format!("{task_name}/data.bin"));
    assert_eq!(small_file["payload_bytes"], 12);
    assert_eq!(small_file["payload_files"], 1);
    assert_eq!(small_file["warnings"][0]["code"], "small-s3-boundary");
    let aggregate = placements
        .iter()
        .find(|placement| placement["path"] == format!("{task_name}/bundle"))
        .unwrap();
    assert_eq!(aggregate["payload_bytes"], 1_048_582);
    assert_eq!(aggregate["payload_files"], 2);
    assert!(aggregate.get("warnings").is_none());
    let tracked = workspace(&task, ["publish", "-m", "Publish S3 data"]);
    assert_eq!(json(&tracked)["status"], "pushed");
    assert!(task.join("data.bin.wm-storage.json").is_file());

    let reset = workspace(
        &task,
        ["storage", "reset", &format!("{task_name}/data.bin")],
    );
    assert_eq!(json(&reset)["placements"][0]["target"], "s3");
    assert!(task.join("data.bin.wm-storage.json").is_file());
    assert!(!task.join("data.bin.workspace-mgr-storage.toml").exists());

    let inherited = workspace(
        &task,
        [
            "storage",
            "status",
            &format!("{task_name}/bundle/alpha.txt"),
        ],
    );
    assert_eq!(json(&inherited)["placements"][0]["target"], "s3");
    assert_eq!(
        json(&inherited)["placements"][0]["basis"],
        "explicit-ancestor"
    );
    assert_eq!(
        json(&inherited)["placements"][0]["boundary"],
        format!("{task_name}/bundle")
    );
    assert_eq!(json(&inherited)["placements"][0]["payload_files"], 2);
    let overlap = workspace_unchecked(
        &task,
        [
            "storage",
            "set",
            &format!("{task_name}/bundle/alpha.txt"),
            "--to",
            "git",
            "--reason",
            "This nested choice must be rejected.",
        ],
    );
    assert_eq!(overlap.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&overlap.stderr).contains("existing placement boundary"));
    let nested_reset = workspace_unchecked(
        &task,
        ["storage", "reset", &format!("{task_name}/bundle/alpha.txt")],
    );
    assert_eq!(nested_reset.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&nested_reset.stderr).contains("existing placement boundary"));

    std::fs::write(&data, b"version two\n").unwrap();
    let published = workspace(&task, ["publish", "-m", "Update DVC data"]);
    assert_eq!(json(&published)["status"], "pushed");
    assert_eq!(
        json(&published)["storage"]["s3"]["dirty_files"][0],
        format!("{task_name}/data.bin.wm-storage.json")
    );

    let cache = fixture.shared.join(".workspace-mgr/local/cache");
    std::fs::remove_dir_all(&cache).unwrap();
    let exact_without_cache = workspace(&task, ["storage", "hydrate"]);
    assert_eq!(json(&exact_without_cache)["status"], "hydrated");
    assert_eq!(std::fs::read(&data).unwrap(), b"version two\n");

    std::fs::write(&data, b"unpublished local edit\n").unwrap();
    std::fs::remove_dir_all(&cache).unwrap();
    let conflict = workspace_unchecked(&task, ["storage", "hydrate"]);
    assert_eq!(conflict.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("locally changed outputs"));
    assert_eq!(std::fs::read(&data).unwrap(), b"unpublished local edit\n");
    std::fs::write(&data, b"version two\n").unwrap();

    std::fs::remove_file(&data).unwrap();
    let hydrated = workspace(&task, ["storage", "hydrate"]);
    assert_eq!(json(&hydrated)["status"], "hydrated");
    assert_eq!(std::fs::read(&data).unwrap(), b"version two\n");

    let moved = task.join("moved.bin");
    let move_report = workspace(
        &task,
        [
            "move",
            &format!("{task_name}/data.bin"),
            &format!("{task_name}/moved.bin"),
        ],
    );
    assert_eq!(json(&move_report)["status"], "updated");
    assert_eq!(json(&move_report)["remote_writes"], false);
    let moved_publish = workspace(&task, ["publish", "-m", "Publish moved S3 data"]);
    assert_eq!(json(&moved_publish)["status"], "pushed");
    assert!(moved.is_file());
    assert!(task.join("moved.bin.wm-storage.json").is_file());

    let git_placement = workspace(
        &task,
        [
            "storage",
            "set",
            &format!("{task_name}/moved.bin"),
            "--to",
            "git",
            "--reason",
            "Exercise explicit Git placement.",
        ],
    );
    assert_eq!(json(&git_placement)["status"], "updated");
    let git_publish = workspace(&task, ["publish", "-m", "Publish Git placement"]);
    assert_eq!(json(&git_publish)["status"], "pushed");
    assert!(moved.is_file());
    assert!(!task.join("moved.bin.wm-storage.json").exists());
}

#[test]
fn a_published_git_file_can_move_to_s3_without_remaining_in_git() {
    let fixture = GitFixture::new();
    let dvc_remote = fixture.root.join("dvc-remote");
    workspace(
        &fixture.seed,
        ["manage", "--s3-url", dvc_remote.to_str().unwrap()],
    );
    fixture.commit_seed("Initialize managed storage");
    fixture.clone_shared();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "git-to-s3",
            "--title",
            "Git to S3",
            "--purpose",
            "Exercise a published placement transition.",
            "--timestamp",
            "20260829-171000",
        ],
    );
    let task_id = "20260829-171000-git-to-s3";
    let task = fixture.shared.join(task_id);
    document_task(&task);
    std::fs::write(task.join("data.txt"), "published in Git first\n").unwrap();
    workspace(&task, ["publish", "-m", "Publish data in Git"]);

    workspace(
        &task,
        [
            "storage",
            "set",
            &format!("{task_id}/data.txt"),
            "--to",
            "s3",
            "--reason",
            "Move the published payload to S3.",
        ],
    );
    let plan = workspace(&task, ["plan"]);
    assert!(
        json(&plan)["changed_paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path == &format!("{task_id}/data.txt"))
    );
    let published = workspace(&task, ["publish", "-m", "Move data to S3"]);
    let commit = json(&published)["commit_oid"].as_str().unwrap().to_owned();
    let payload = git_unchecked(
        &fixture.remote,
        ["cat-file", "-e", &format!("{commit}:{task_id}/data.txt")],
    );
    assert!(!payload.status.success());
    let pointer = git_unchecked(
        &fixture.remote,
        [
            "cat-file",
            "-e",
            &format!("{commit}:{task_id}/data.txt.wm-storage.json"),
        ],
    );
    assert!(pointer.status.success());
}

#[cfg(unix)]
#[test]
fn failed_multi_path_storage_set_rolls_back_all_local_metadata() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = GitFixture::new();
    let storage_remote = fixture.root.join("storage-remote");
    workspace(
        &fixture.seed,
        ["manage", "--s3-url", storage_remote.to_str().unwrap()],
    );
    fixture.commit_seed("Initialize managed storage");
    fixture.clone_shared();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "rollback-storage",
            "--title",
            "Rollback storage",
            "--purpose",
            "Exercise all-or-nothing local placement.",
            "--timestamp",
            "20260829-171100",
        ],
    );
    let task_id = "20260829-171100-rollback-storage";
    let task = fixture.shared.join(task_id);
    std::fs::write(task.join("first.bin"), b"first\n").unwrap();
    std::fs::write(task.join("second.bin"), b"second\n").unwrap();

    let failure_hook = fixture.root.join("storage-failure-hook");
    let counter = fixture.root.join("storage-failure-hook-counter");
    std::fs::write(
        &failure_hook,
        "#!/bin/sh\nset -eu\nif [ \"${1:-}\" = \"add\" ]; then\n  count=0\n  if [ -f \"$STORAGE_FAILURE_COUNTER\" ]; then count=$(cat \"$STORAGE_FAILURE_COUNTER\"); fi\n  count=$((count + 1))\n  printf '%s\\n' \"$count\" > \"$STORAGE_FAILURE_COUNTER\"\n  if [ \"$count\" -gt 1 ]; then exit 23; fi\n  exit 0\nfi\nexit 0\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&failure_hook).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&failure_hook, permissions).unwrap();

    let output = binary_command()
        .args([
            "storage",
            "set",
            &format!("{task_id}/first.bin"),
            &format!("{task_id}/second.bin"),
            "--to",
            "s3",
            "--reason",
            "The second local conversion is expected to fail.",
        ])
        .current_dir(&task)
        .env("WORKSPACE_MGR_FORMAT", "json")
        .env("WORKSPACE_MGR_TEST_STORAGE_HOOK", &failure_hook)
        .env("STORAGE_FAILURE_COUNTER", &counter)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("was rolled back"));
    for name in ["first.bin", "second.bin"] {
        assert!(task.join(name).is_file());
        assert!(!task.join(format!("{name}.wm-storage.json")).exists());
        assert!(
            !task
                .join(format!("{name}.workspace-mgr-storage.toml"))
                .exists()
        );
    }
    assert!(!task.join(".gitignore").exists());
}

#[cfg(unix)]
#[test]
fn automatic_storage_failure_rolls_back_partial_engine_metadata() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = GitFixture::new();
    let storage_remote = fixture.root.join("storage-remote");
    workspace(
        &fixture.seed,
        ["manage", "--s3-url", storage_remote.to_str().unwrap()],
    );
    fixture.commit_seed("Initialize automatic storage rollback");
    fixture.clone_shared();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "automatic-rollback",
            "--title",
            "Automatic rollback",
            "--purpose",
            "Reject partial automatic placement metadata.",
            "--timestamp",
            "20260829-171200",
        ],
    );
    let task_id = "20260829-171200-automatic-rollback";
    let task = fixture.shared.join(task_id);
    document_task(&task);
    std::fs::write(task.join("large.bin"), vec![9_u8; 10_485_761]).unwrap();

    let failure_hook = fixture.root.join("partial-automatic-storage");
    std::fs::write(
        &failure_hook,
        "#!/bin/sh\nset -eu\nif [ \"${1:-}\" = \"add\" ]; then\n  path=$3\n  name=${path##*/}\n  dir=${path%/*}\n  printf 'partial metadata\\n' > \"$path.wm-storage.json\"\n  printf '/%s\\n' \"$name\" > \"$dir/.gitignore\"\n  exit 23\nfi\nexit 0\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&failure_hook).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&failure_hook, permissions).unwrap();

    let output = binary_command()
        .args(["publish", "-m", "This automatic placement must fail"])
        .current_dir(&task)
        .env("WORKSPACE_MGR_FORMAT", "json")
        .env("WORKSPACE_MGR_TEST_STORAGE_HOOK", &failure_hook)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("was rolled back"));
    assert!(task.join("large.bin").is_file());
    assert!(!task.join("large.bin.wm-storage.json").exists());
    assert!(!task.join(".gitignore").exists());
}

#[test]
fn publish_refuses_a_missing_dirty_dvc_output() {
    let fixture = GitFixture::new();
    let dvc_remote = fixture.root.join("dvc-remote");
    workspace(
        &fixture.seed,
        ["manage", "--s3-url", dvc_remote.to_str().unwrap()],
    );
    fixture.commit_seed("Initialize managed DVC repository");
    fixture.clone_shared();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "missing-dvc",
            "--title",
            "Missing DVC",
            "--purpose",
            "Exercise missing-output refusal.",
            "--timestamp",
            "20260829-170800",
        ],
    );
    let task_name = "20260829-170800-missing-dvc";
    let task = fixture.shared.join(task_name);
    document_task(&task);
    let data = task.join("data.bin");
    std::fs::write(&data, b"content\n").unwrap();
    workspace(
        &task,
        [
            "storage",
            "set",
            &format!("{task_name}/data.bin"),
            "--to",
            "s3",
            "--reason",
            "Exercise missing output guard.",
        ],
    );
    workspace(&task, ["publish", "-m", "Publish S3 data"]);
    std::fs::remove_file(&data).unwrap();
    let rejected = workspace_unchecked(&task, ["publish", "-m", "Delete output"]);
    assert_eq!(rejected.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("missing locally"));
}

#[cfg(unix)]
#[test]
fn native_storage_has_one_routing_authority_and_no_external_engine_files() {
    let fixture = GitFixture::new();
    let output = binary_command()
        .args([
            "manage",
            "--s3-url",
            "s3://example.invalid/workspace",
            "--s3-endpoint-url",
            "https://s3.example.invalid",
        ])
        .current_dir(&fixture.seed)
        .env("WORKSPACE_MGR_FORMAT", "json")
        .output()
        .unwrap();
    assert!(output.status.success());
    let public = std::fs::read_to_string(fixture.seed.join(".workspace-mgr.toml")).unwrap();
    assert!(public.contains("[s3]"));
    assert!(public.contains("url = \"s3://example.invalid/workspace\""));
    assert!(!public.contains("[dvc]"));
    assert!(!public.contains("require_version_aware"));
    assert!(!public.contains("python"));
    assert!(!fixture.seed.join(".dvc").exists());
    assert!(!fixture.seed.join(".dvcignore").exists());
    assert!(!fixture.seed.join(".dvc/config").exists());
}

#[test]
fn content_routed_to_s3_still_needs_a_task_record() {
    let fixture = GitFixture::new();
    let storage_remote = fixture.root.join("storage-remote");
    workspace(
        &fixture.seed,
        ["manage", "--s3-url", storage_remote.to_str().unwrap()],
    );
    fixture.commit_seed("Initialize automatic storage policy");
    fixture.clone_shared();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "expensive-only",
            "--title",
            "Expensive only",
            "--purpose",
            "Publish an expensive result and nothing else.",
            "--timestamp",
            "20260829-171300",
        ],
    );
    let task_id = "20260829-171300-expensive-only";
    let task = fixture.shared.join(task_id);
    let scaffold = workspace(&task, ["publish", "-m", "Publish the initial scaffold"]);
    assert_eq!(json(&scaffold)["status"], "pushed");

    // The payload never reaches the private index, so the guard has to read the
    // placement decision. Otherwise it would be strongest for a small CSV and
    // absent for exactly the results the policy calls hard to reproduce.
    std::fs::write(task.join("expensive.bin"), vec![4_u8; 10_485_761]).unwrap();
    let refused_plan = workspace_unchecked(&task, ["plan"]);
    assert_eq!(refused_plan.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&refused_plan.stderr)
            .contains("publishes content but documents nothing"),
        "{}",
        String::from_utf8_lossy(&refused_plan.stderr)
    );
    let refused_publish = workspace_unchecked(&task, ["publish", "-m", "Publish the dataset"]);
    assert_eq!(refused_publish.status.code(), Some(2));
    assert!(!task.join("expensive.bin.wm-storage.json").exists());

    document_task(&task);
    let published = workspace(
        &task,
        ["publish", "-m", "Publish the dataset and its record"],
    );
    let published = json(&published);
    assert_eq!(published["status"], "pushed");
    let changed = published["changed_paths"].as_array().unwrap();
    assert!(
        changed.contains(&serde_json::json!(format!(
            "{task_id}/expensive.bin.wm-storage.json"
        ))),
        "{changed:?}"
    );
    assert!(
        changed.contains(&serde_json::json!(format!("{task_id}/record.md"))),
        "{changed:?}"
    );
    assert!(published["warnings"].is_null());

    // A second expensive result with the record untouched warns at plan time,
    // where the delta is still empty because the payload has not been placed.
    std::fs::write(task.join("second.bin"), vec![5_u8; 10_485_761]).unwrap();
    let stale = workspace(&task, ["plan"]);
    let stale = json(&stale);
    assert!(stale["changed_paths"].as_array().unwrap().is_empty());
    let warnings = stale["warnings"].as_array().unwrap().clone();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["code"], "task-record-unchanged");
}

#[test]
fn bulk_publication_counts_an_automatic_boundary_the_same_at_plan_and_publish() {
    let fixture = GitFixture::new();
    let storage_remote = fixture.root.join("storage-remote");
    workspace(
        &fixture.seed,
        ["manage", "--s3-url", storage_remote.to_str().unwrap()],
    );
    fixture.commit_seed("Initialize automatic storage policy");
    fixture.clone_shared();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "bulk-with-boundary",
            "--title",
            "Bulk with boundary",
            "--purpose",
            "Count an automatically placed boundary once in both operations.",
            "--timestamp",
            "20260829-171600",
        ],
    );
    let task_id = "20260829-171600-bulk-with-boundary";
    let task = fixture.shared.join(task_id);
    document_task(&task);
    let results = task.join("results");
    std::fs::create_dir(&results).unwrap();
    // 199 results plus the record are 200 counted files; the boundary is the
    // one that crosses the threshold.
    for index in 0..199 {
        std::fs::write(results.join(format!("run-{index:03}.json")), "{}\n").unwrap();
    }
    std::fs::write(task.join("dataset.bin"), vec![3_u8; 10_485_761]).unwrap();

    let planned = json(&workspace(&task, ["plan"]));
    let published = json(&workspace(
        &task,
        ["publish", "-m", "Publish the bulk task"],
    ));

    let message = |report: &serde_json::Value| {
        report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|warning| warning["code"] == "bulk-publication")
            .unwrap_or_else(|| panic!("{report}"))["message"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let planned_message = message(&planned);
    assert!(
        planned_message.contains("201 new files"),
        "{planned_message}"
    );
    // By publish time the boundary's pointer is staged as well. Counting both
    // it and the payload would report more content than the plan did for a
    // task nothing had touched in between.
    assert_eq!(
        planned_message,
        message(&published),
        "plan and publish must measure the same content"
    );
    assert_eq!(published["status"], "pushed");
}

#[cfg(unix)]
#[test]
fn planning_large_storage_directories_keeps_cache_discovery_constant() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = GitFixture::new();
    let storage_remote = fixture.root.join("storage-remote");
    workspace(
        &fixture.seed,
        ["manage", "--s3-url", storage_remote.to_str().unwrap()],
    );
    fixture.commit_seed("Initialize storage performance fixture");
    fixture.clone_shared();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "storage-scale",
            "--title",
            "Storage scale",
            "--purpose",
            "Verify every file without per-file Git subprocesses.",
            "--timestamp",
            "20261008-120000",
        ],
    );
    let task_id = "20261008-120000-storage-scale";
    let task = fixture.shared.join(task_id);
    document_task(&task);
    let data = task.join("data");
    std::fs::create_dir(&data).unwrap();
    let boundary = format!("{task_id}/data");
    let pointer = format!("{boundary}.wm-storage.json");
    let wrappers = fixture.root.join("wrappers");
    std::fs::create_dir(&wrappers).unwrap();
    let log = fixture.root.join("cache-discovery.log");
    let real_git = which::which("git").unwrap();
    let quote =
        |path: &std::path::Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
    let wrapper = wrappers.join("git");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ \"$3\" = worktree ] && [ \"$4\" = list ]; then printf '.\\n' >> {}; fi\nexec {} \"$@\"\n",
            quote(&log), quote(&real_git),
        ),
    ).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", wrappers.display(), std::env::var("PATH").unwrap());
    let mut discoveries = Vec::new();
    for (from, to) in [(0, 32), (32, 160)] {
        for index in from..to {
            std::fs::write(
                data.join(format!("file-{index:04}")),
                format!("payload {index}\n"),
            )
            .unwrap();
        }
        workspace(
            &task,
            [
                "storage",
                "set",
                &boundary,
                "--to",
                "s3",
                "--reason",
                "Scale fixture.",
            ],
        );
        std::fs::write(
            task.join("record.md"),
            format!("# Record\n\nRecorded {to} fixture files.\n"),
        )
        .unwrap();
        workspace(&task, ["publish", "-m", "Prepare checked scale fixture"]);
        std::fs::write(&log, "").unwrap();
        let plan = workspace_env(&task, ["plan"], &[("PATH", &path)]);
        assert!(matches!(
            json(&plan)["status"].as_str(),
            Some("dry_run" | "no_changes")
        ));
        assert!(
            json(&plan)["storage"]["s3"]["dirty_files"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        discoveries.push(std::fs::read_to_string(&log).unwrap().lines().count());
    }
    assert!(
        discoveries[1] <= discoveries[0] + 2,
        "cache discovery grew with files: {discoveries:?}"
    );
    assert!(
        discoveries[1] < 32,
        "too many shared cache discoveries: {discoveries:?}"
    );

    // The last file is still checked despite its position in a large manifest.
    std::fs::write(data.join("file-0159"), "changed 159\n").unwrap();
    let plan = workspace_env(&task, ["plan"], &[("PATH", &path)]);
    assert_eq!(
        json(&plan)["storage"]["s3"]["dirty_files"],
        serde_json::json!([pointer])
    );
}

/// Another process may write into a task while it is published. A large file
/// that appears after the preview listed the work tree, and before the
/// placement, is placed with the others: the placement lists the work tree as
/// it is then, so the staging after it does not take the file into Git.
#[cfg(unix)]
#[test]
fn a_large_file_that_appears_after_the_preview_is_placed_with_the_others() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = GitFixture::new();
    let storage_remote = fixture.root.join("storage-remote");
    workspace(
        &fixture.seed,
        ["manage", "--s3-url", storage_remote.to_str().unwrap()],
    );
    fixture.commit_seed("Initialize automatic storage policy");
    fixture.clone_shared();
    workspace(
        &fixture.shared,
        [
            "task",
            "create",
            "late-large",
            "--title",
            "Late large",
            "--purpose",
            "Place a large file that appears during a publication.",
            "--timestamp",
            "20260829-170457",
        ],
    );
    let task_id = "20260829-170457-late-large";
    let task = fixture.shared.join(task_id);
    document_task(&task);
    std::fs::write(task.join("first.bin"), vec![7_u8; 10_485_761]).unwrap();
    // The preview stages the scopes as it listed them, and only then cleans
    // what it stages. The clean filter of one small file stands for a
    // process that writes a second large file then; it writes it once.
    let written = fixture.root.join("late.written");
    let filter = fixture.root.join("late-clean.sh");
    std::fs::write(
        &filter,
        format!(
            "#!/bin/sh\n\
             cat\n\
             [ -e '{written}' ] && exit 0\n\
             head -c 10485761 /dev/zero > '{late}'\n\
             : > '{written}'\n",
            written = written.display(),
            late = task.join("late.bin").display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&filter, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(
        &fixture.shared,
        ["config", "filter.late.clean", filter.to_str().unwrap()],
    );
    std::fs::write(task.join(".gitattributes"), "trigger.txt filter=late\n").unwrap();
    std::fs::write(task.join("trigger.txt"), "trigger\n").unwrap();

    let published = workspace(&task, ["publish", "-m", "Publish a late large file"]);
    assert_eq!(json(&published)["status"], "pushed");
    assert!(written.exists());
    let commit = json(&published)["commit_oid"].as_str().unwrap().to_owned();
    let listed = git(
        &fixture.shared,
        ["ls-tree", "-r", "--name-only", &commit, "--", task_id],
    );
    let listed = String::from_utf8_lossy(&listed.stdout);
    for name in ["first.bin", "late.bin"] {
        assert!(task.join(format!("{name}.wm-storage.json")).is_file());
        assert!(
            listed
                .lines()
                .any(|line| line == format!("{task_id}/{name}.wm-storage.json")),
            "{listed}"
        );
        assert!(
            !listed
                .lines()
                .any(|line| line == format!("{task_id}/{name}")),
            "{listed}"
        );
    }
}
