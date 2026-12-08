mod common;

use common::*;

#[test]
fn refresh_reports_git_advance_and_durable_queue_when_cleanup_preflight_fails() {
    let fixture = GitFixture::new();
    workspace(&fixture.seed, ["manage"]);
    fixture.commit_seed("Manage Git repository");
    fixture.clone_shared();

    // Retained cleanup can outlive removal of the repository's S3 settings.
    // Retirement must fail, while a completed Git refresh still has a report.
    let queued = serde_json::json!({
        "pointer": "retired/file.bin.wm-storage.json",
        "object": "retired/file.bin",
        "version_id": "exact-retired-version"
    });
    let state_path = fixture.shared.join(".workspace-mgr/local/s3-purge.json");
    std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    std::fs::write(
        &state_path,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 2,
            "pending": [queued],
            "pending_prefixes": {}
        }))
        .unwrap(),
    )
    .unwrap();

    std::fs::write(fixture.seed.join("README.md"), "incoming Git content\n").unwrap();
    fixture.commit_seed("Advance Git independently of pending storage cleanup");
    let incoming = String::from_utf8(git(&fixture.seed, ["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_owned();
    for expected_status in ["updated", "no_changes"] {
        let report = json(&workspace(&fixture.shared, ["refresh"]));
        assert_eq!(report["status"], expected_status);
        assert_eq!(report["new_oid"], incoming);
        assert_eq!(report["storage"]["purge"]["status"], "cleanup_pending");
        assert_eq!(
            report["storage"]["purge"]["pending"],
            serde_json::json!([queued])
        );
        assert!(
            report["storage"]["purge"]["errors"][0]
                .as_str()
                .unwrap()
                .contains("managed storage is not enabled")
        );
        assert!(
            report["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning["code"] == "s3-cleanup-failed")
        );
        assert_eq!(
            std::fs::read_to_string(fixture.shared.join("README.md")).unwrap(),
            "incoming Git content\n"
        );
        assert_eq!(
            String::from_utf8(git(&fixture.shared, ["rev-parse", "HEAD"]).stdout)
                .unwrap()
                .trim(),
            incoming
        );
        let persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
        assert_eq!(persisted["pending"], serde_json::json!([queued]));
        assert_eq!(persisted["schema_version"], 2);
        assert!(
            git(&fixture.shared, ["diff", "--cached", "--name-only"])
                .stdout
                .is_empty()
        );
    }
}

#[test]
fn refresh_does_not_queue_a_receipt_an_earlier_cleanup_verified_clean() {
    use sha2::Digest;

    let fixture = GitFixture::new();
    workspace(&fixture.seed, ["manage"]);
    let source = "20260712-121000-task";
    let destination = format!("2026/07/{source}");
    let receipt = serde_json::json!({
        "schema_version":1,"task_id":source,"source":source,
        "destination":destination,"status":"copied",
        "bucket":"isolated-fixture","remote_prefix":"dvc",
        "versions":[
            {"source_object":format!("{source}/retired"),"source_version_id":"old-payload",
             "destination_object":format!("{destination}/retired"),
             "destination_version_id":"new-payload","delete_marker":false}
        ]
    });
    std::fs::create_dir_all(fixture.seed.join(&destination)).unwrap();
    std::fs::write(
        fixture
            .seed
            .join(&destination)
            .join(".workspace-mgr-archive.json"),
        receipt.to_string(),
    )
    .unwrap();
    fixture.commit_seed("Publish a complete archive receipt");
    fixture.clone_shared();
    let local = fixture.shared.join(".workspace-mgr/local");
    let queue = local.join("s3-purge.json");
    let ledger = local.join("s3-purge-clean.json");

    // Without a record, every refresh queues the receipt and tries to
    // verify it. This repository has no storage to verify against.
    let report = json(&workspace(&fixture.shared, ["refresh"]));
    assert_eq!(report["status"], "no_changes");
    assert_eq!(report["storage"]["purge"]["status"], "cleanup_pending");
    assert_eq!(
        report["storage"]["purge"]["queued"][0]["version_id"],
        "old-payload"
    );
    assert_eq!(
        report["storage"]["purge"]["pending_prefixes"],
        serde_json::json!([source])
    );
    assert!(queue.is_file());
    assert!(!ledger.exists());

    // A cleanup run that listed the source prefix empty records the body.
    std::fs::remove_file(&queue).unwrap();
    let digest = sha2::Sha256::digest(serde_json::to_vec(&receipt).unwrap())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let record = |digest: &str, verified_at: u64| {
        std::fs::write(
            &ledger,
            serde_json::json!({"schema_version":2,"receipts":{
                digest:{"source":source,"verified_at":verified_at}}})
            .to_string(),
        )
        .unwrap();
    };
    record(&digest, now);
    let report = json(&workspace(&fixture.shared, ["refresh"]));
    assert_eq!(report["status"], "no_changes");
    assert_eq!(report["storage"]["purge"]["status"], "no_changes");
    assert_eq!(report["storage"]["purge"]["queued"], serde_json::json!([]));
    assert_eq!(
        report["storage"]["purge"]["already_absent"],
        serde_json::json!([])
    );
    assert!(report.get("warnings").is_none());
    assert!(!queue.exists());

    // A record of any other body settles nothing.
    record(
        &digest.replace(|digit: char| digit.is_ascii_digit(), "f"),
        now,
    );
    let report = json(&workspace(&fixture.shared, ["refresh"]));
    assert_eq!(report["storage"]["purge"]["status"], "cleanup_pending");
    assert!(queue.is_file());

    // The record spares the listing for seven days. After that, and for a
    // record of the earlier format, the receipt is queued and verified again.
    let week = 7 * 24 * 60 * 60;
    for stale in [
        serde_json::json!({"schema_version":2,"receipts":{
            &digest:{"source":source,"verified_at":now - week - 60}}}),
        serde_json::json!({"schema_version":1,"receipts":{&digest:source}}),
    ] {
        std::fs::remove_file(&queue).unwrap();
        record(&digest, now - week + 3600);
        let report = json(&workspace(&fixture.shared, ["refresh"]));
        assert_eq!(report["storage"]["purge"]["status"], "no_changes");
        assert!(!queue.exists());
        std::fs::write(&ledger, stale.to_string()).unwrap();
        let report = json(&workspace(&fixture.shared, ["refresh"]));
        assert_eq!(report["storage"]["purge"]["status"], "cleanup_pending");
        assert_eq!(
            report["storage"]["purge"]["pending_prefixes"],
            serde_json::json!([source])
        );
        assert!(queue.is_file());
    }
}
