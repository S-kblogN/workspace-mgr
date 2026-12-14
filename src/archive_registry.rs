//! Git's compare-and-create ref update coordinates providers without S3 CAS.
//! An immutable control commit binds the complete receipt; no lease expires or is stolen.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::archive_git_control::object_ids;
use crate::archive_migration::RECEIPT_NAME;
use crate::config::{Config, GitConfig};
use crate::error::{Error, Result};
use crate::git::GitRepo;
use crate::hex::encode_lower;
use crate::purge_run::PurgeRun;

fn text<'a>(receipt: &'a Value, key: &str) -> Result<&'a str> {
    receipt
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::message(format!("archive registry receipt has no {key}")))
}

pub fn binding_ref(receipt: &Value) -> Result<String> {
    let identity = serde_json::to_vec(&[
        text(receipt, "bucket")?,
        text(receipt, "remote_prefix")?,
        text(receipt, "source")?,
    ])
    .map_err(|error| Error::message(error.to_string()))?;
    Ok(format!(
        "refs/tags/workspace-mgr/archive-registry/{}",
        encode_lower(Sha256::digest(identity))
    ))
}

fn validate_remote(repo: &GitRepo, remote: &str) -> Result<()> {
    repo.validate_remote_name(remote)?;
    let fetch = repo.remote_urls(remote, false, true)?;
    let push = repo.remote_urls(remote, true, true)?;
    let fetch = fetch.stdout.lines().collect::<Vec<_>>();
    let push = push.stdout.lines().collect::<Vec<_>>();
    if fetch.len() != 1 || push != fetch {
        return Err(Error::message(
            "archive coordination requires one identical verified Git fetch and push destination",
        ));
    }
    Ok(())
}

/// Where `reference` is on the configured remote, asked together with the
/// shared branch: an answer without that branch is an error, never "no
/// binding", which would let a release report success while the claim
/// stays.
fn remote_oid(repo: &GitRepo, git: &GitConfig, reference: &str) -> Result<Option<String>> {
    validate_remote(repo, &git.remote)?;
    let listing = repo.remote_refs_with_shared(None, &git.remote, &git.branch, &[reference])?;
    let mut found = None;
    for row in GitRepo::ref_rows(&listing.rows, "invalid archive coordination ref response") {
        let (oid, name) = row?;
        if name != reference
            || ![40, 64].contains(&oid.len())
            || !oid.bytes().all(|byte| byte.is_ascii_hexdigit())
            || found.replace(oid.to_owned()).is_some()
        {
            return Err(Error::message(
                "ambiguous archive coordination ref response",
            ));
        }
    }
    Ok(found)
}

pub fn has_binding(repo: &GitRepo, receipt: &Value) -> Result<bool> {
    let config = Config::load(repo)?;
    Ok(remote_oid(repo, &config.git, &binding_ref(receipt)?)?.is_some())
}

/// Produces a proof only for the owning private journal or an exact receipt
/// already present on the freshly fetched shared Git branch.
pub fn coordinate(repo: &GitRepo, receipt: &Value, create: bool) -> Result<Value> {
    coordinate_with_authority(repo, receipt, create, false)
}

/// Fixtures bind a published receipt the way its publication did. Cleanup
/// itself uses [`coordinate_cleanup`], which never creates a binding.
#[cfg(test)]
pub fn coordinate_published(repo: &GitRepo, receipt: &Value) -> Result<Value> {
    coordinate_with_authority(repo, receipt, true, true)
}

/// Why `receipt` is not the file published at `path` in `revision`, if it is not.
fn unpublished(shown: std::result::Result<String, String>, receipt: &Value) -> Option<String> {
    match shown {
        Err(git) => Some(git),
        Ok(raw) => (serde_json::from_str::<Value>(&raw).ok().as_ref() != Some(receipt))
            .then(|| "the published file is another receipt".to_owned()),
    }
}

fn requires_publication(reason: &str) -> Error {
    Error::message(format!(
        "archive registry mutation requires this attempt's verified private copy journal or its exact published Git receipt: {reason}"
    ))
}

/// Source retirement needs the reviewed shared-branch receipt. A private
/// copy journal may authorize publication/cancellation, never source deletion.
///
/// The proof is built from what the run already holds: the shared branch
/// fetched once, and one remote answer for all bindings. Neither is the last
/// word, because every deletion is preceded by a confirmation the remote
/// gives after that group's verification began. The remote is asked again
/// here only when what the run holds does not prove this receipt.
///
/// A missing binding is never created. Publication creates it and only the
/// cancellation of an unpublished copy withdraws it, after the registry is
/// gone. A published registry without its binding was changed out of band;
/// writing a new claim and then deleting the source for good would remove
/// the one difference the later confirmations exist to detect.
pub(crate) fn coordinate_cleanup(run: &PurgeRun, repo: &GitRepo, receipt: &Value) -> Result<Value> {
    run.validate_remote(repo)?;
    let reference = binding_ref(receipt)?;
    let body = serde_json::to_string(receipt).map_err(|error| Error::message(error.to_string()))?;
    let ids = run.control_ids(repo, &body)?;
    let path = format!("{}/{RECEIPT_NAME}", text(receipt, "destination")?);
    let mut base = run.base(repo)?;
    if let Some(reason) = unpublished(run.shown(repo, &base, &path)?, receipt) {
        // Only a shared branch that moved since the fetch can change this.
        let refs = run.fresh_refs(repo)?;
        let tip = refs
            .get(&run.branch_ref())
            .filter(|tip| **tip != base)
            .ok_or_else(|| requires_publication(&reason))?;
        run.advance(repo, tip)?;
        base = tip.clone();
        if let Some(reason) = unpublished(run.shown(repo, &base, &path)?, receipt) {
            return Err(requires_publication(&reason));
        }
    }
    let owned = |held: &String| *held == ids.commit || *held == ids.legacy_blob;
    let mut held = run.known_refs(repo)?.get(&reference).cloned();
    if !held.as_ref().is_some_and(owned) {
        held = run.fresh_refs(repo)?.get(&reference).cloned();
    }
    let Some(held) = held else {
        return Err(Error::message(
            "archive registry has no canonical Git coordination binding; cleanup never creates one, so no source version was deleted",
        ));
    };
    if !owned(&held) {
        return Err(Error::message(
            "another archive transaction owns the canonical registry binding; its objects and mapping were preserved",
        ));
    }
    Ok(json!({
        "mode":"git-cas", "remote":run.remote(), "ref":reference,
        "oid":held, "receipt_sha256":encode_lower(Sha256::digest(body.as_bytes())),
        "transaction_id":receipt.get("transaction_id").cloned().unwrap_or(Value::Null),
        "publication_oid":base, "receipt_path":path, "base_branch":run.branch(),
    }))
}

fn coordinate_with_authority(
    repo: &GitRepo,
    receipt: &Value,
    create: bool,
    published_only: bool,
) -> Result<Value> {
    let config = Config::load(repo)?;
    repo.validate_remote_name(&config.git.remote)?;
    let reference = binding_ref(receipt)?;
    let body = serde_json::to_string(receipt).map_err(|error| Error::message(error.to_string()))?;
    let ids = object_ids(&repo.root, &body, create)?;
    let oid = &ids.commit;
    let mut proof = json!({
        "mode":"git-cas", "remote":config.git.remote, "ref":reference,
        "oid":oid, "receipt_sha256":encode_lower(Sha256::digest(body.as_bytes())),
        "transaction_id":receipt.get("transaction_id").cloned().unwrap_or(Value::Null),
    });
    if !published_only && crate::archive_migration::trusted_copy_journal(repo, receipt)? {
        let journal = crate::archive_cancel::copy_journal(
            repo,
            text(receipt, "source")?,
            text(receipt, "destination")?,
        )?;
        proof["state_path"] = journal.to_string_lossy().to_string().into();
    } else {
        let base = repo.fetch_branch(&config.git.remote, &config.git.branch)?;
        let path = format!("{}/{RECEIPT_NAME}", text(receipt, "destination")?);
        let shown = match repo.file_text_at(&base, &path) {
            Ok(Some(text)) => Ok(text),
            Ok(None) => Err(crate::purge_run::show_absent(&base, &path)),
            Err(error) => Err(crate::purge_run::show_failed(&base, &path, &error)),
        };
        if let Some(reason) = unpublished(shown, receipt) {
            return Err(requires_publication(&reason));
        }
        proof["publication_oid"] = base.into();
        proof["receipt_path"] = path.into();
        proof["base_branch"] = config.git.branch.clone().into();
    }
    if let Some(existing) = remote_oid(repo, &config.git, &reference)? {
        if existing != ids.commit && existing != ids.legacy_blob {
            return Err(Error::message(
                "another archive transaction owns the canonical registry binding; its objects and mapping were preserved",
            ));
        }
        proof["oid"] = existing.into();
        return Ok(proof);
    }
    if !create {
        return Err(Error::message(
            "archive registry has no canonical Git coordination binding",
        ));
    }
    let lease = format!("--force-with-lease={reference}:");
    let refspec = format!("{oid}:{reference}");
    let pushed =
        repo.run_unchecked(["push", "--porcelain", &lease, &config.git.remote, &refspec])?;
    // This read also recovers a lost response after the remote accepted CAS.
    let observed = remote_oid(repo, &config.git, &reference)?;
    if observed
        .as_ref()
        .is_none_or(|held| held != &ids.commit && held != &ids.legacy_blob)
    {
        return Err(Error::message(format!(
            "archive registry compare-and-create failed; no S3 registry write was authorized: {}",
            pushed.stderr.trim()
        )));
    }
    proof["oid"] = observed.expect("verified remote control identity").into();
    Ok(proof)
}

/// Withdraw only our exact binding after both registry and copied objects are
/// absent. A new publisher cannot acquire the source until cleanup completes.
pub fn release(repo: &GitRepo, receipt: &Value) -> Result<()> {
    release_binding(repo, receipt, false)
}

/// A completed remote cancellation can resume local undo after a later owner
/// has acquired the source. Its binding must be preserved.
pub fn release_if_owned(repo: &GitRepo, receipt: &Value) -> Result<()> {
    release_binding(repo, receipt, true)
}

fn release_binding(repo: &GitRepo, receipt: &Value, allow_foreign: bool) -> Result<()> {
    let config = Config::load(repo)?;
    let reference = binding_ref(receipt)?;
    let body = serde_json::to_string(receipt).map_err(|error| Error::message(error.to_string()))?;
    let ids = object_ids(&repo.root, &body, false)?;
    let Some(existing) = remote_oid(repo, &config.git, &reference)? else {
        return Ok(());
    };
    if existing != ids.commit && existing != ids.legacy_blob {
        if allow_foreign {
            return Ok(());
        }
        return Err(Error::message(
            "archive cancel refuses to release another transaction's registry binding",
        ));
    }
    let lease = format!("--force-with-lease={reference}:{existing}");
    let refspec = format!(":{reference}");
    repo.run_unchecked(["push", "--porcelain", &lease, &config.git.remote, &refspec])?;
    if remote_oid(repo, &config.git, &reference)?.is_some() {
        return Err(Error::message(
            "archive registry binding changed or remains after cancellation; retry cleanup",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::IoContext;
    use std::fs;

    fn fixture() -> (tempfile::TempDir, GitRepo, Value) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let remote = temp.path().join("remote.git");
        fs::create_dir(&root).unwrap();
        let repo = GitRepo::at(root);
        repo.run(["init", "-q", "-b", "main"]).unwrap();
        repo.run(["init", "-q", "--bare", remote.to_str().unwrap()])
            .unwrap();
        repo.run(["remote", "add", "origin", remote.to_str().unwrap()])
            .unwrap();
        repo.push_shared_branch();
        fs::write(
            repo.root.join(".workspace-mgr.toml"),
            "[git]\nremote='origin'\nbranch='main'\n",
        )
        .unwrap();
        let receipt = json!({"schema_version":1,"remote":"workspace-mgr","bucket":"fixture","remote_prefix":"storage","source":"task","destination":"2026/07/task","transaction_id":"fixture-attempt","status":"copied","versions":[]});
        let journal = crate::archive_cancel::copy_journal(&repo, "task", "2026/07/task").unwrap();
        fs::create_dir_all(journal.parent().unwrap())
            .at(&journal)
            .unwrap();
        fs::write(journal, serde_json::to_vec(&receipt).unwrap()).unwrap();
        (temp, repo, receipt)
    }

    #[test]
    fn concurrent_claims_have_one_winner_and_no_expiring_takeover() {
        let (temp, repo, receipt) = fixture();
        let clone_root = temp.path().join("second");
        fs::create_dir(&clone_root).unwrap();
        let second = GitRepo::at(clone_root);
        second.run(["init", "-q"]).unwrap();
        second
            .run([
                "remote",
                "add",
                "origin",
                temp.path().join("remote.git").to_str().unwrap(),
            ])
            .unwrap();
        fs::copy(
            repo.root.join(".workspace-mgr.toml"),
            second.root.join(".workspace-mgr.toml"),
        )
        .unwrap();
        let mut other = receipt.clone();
        other["transaction_id"] = "second-attempt".into();
        let journal = crate::archive_cancel::copy_journal(&second, "task", "2026/07/task").unwrap();
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        fs::write(journal, serde_json::to_vec(&other).unwrap()).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let results = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                barrier.wait();
                coordinate(&repo, &receipt, true)
            });
            let second = scope.spawn(|| {
                barrier.wait();
                coordinate(&second, &other, true)
            });
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
    }

    #[test]
    fn different_push_destination_cannot_receive_or_authorize_a_binding() {
        let (temp, repo, receipt) = fixture();
        let foreign = temp.path().join("foreign.git");
        repo.run(["init", "--bare", "-q", foreign.to_str().unwrap()])
            .unwrap();
        repo.run([
            "remote",
            "set-url",
            "--push",
            "origin",
            foreign.to_str().unwrap(),
        ])
        .unwrap();
        assert!(
            coordinate(&repo, &receipt, true)
                .unwrap_err()
                .to_string()
                .contains("identical verified")
        );
        assert!(
            repo.run(["--git-dir", foreign.to_str().unwrap(), "for-each-ref"])
                .unwrap()
                .stdout
                .is_empty()
        );
    }

    #[test]
    fn immutable_binding_is_idempotent_and_conflict_never_overwrites_winner() {
        let (_temp, repo, receipt) = fixture();
        let winner = coordinate(&repo, &receipt, true).unwrap();
        assert_eq!(coordinate(&repo, &receipt, true).unwrap(), winner);
        let mut other = receipt.clone();
        other["transaction_id"] = "competing-attempt".into();
        let journal = crate::archive_cancel::copy_journal(&repo, "task", "2026/07/task").unwrap();
        fs::write(journal, serde_json::to_vec(&other).unwrap()).unwrap();
        assert!(
            coordinate(&repo, &other, true)
                .unwrap_err()
                .to_string()
                .contains("another archive transaction")
        );
        assert_eq!(
            remote_oid(
                &repo,
                &GitConfig::default(),
                winner["ref"].as_str().unwrap()
            )
            .unwrap()
            .as_deref(),
            winner["oid"].as_str()
        );
        assert!(release(&repo, &other).is_err());
        release_if_owned(&repo, &other).unwrap();
        assert_eq!(
            remote_oid(
                &repo,
                &GitConfig::default(),
                winner["ref"].as_str().unwrap()
            )
            .unwrap()
            .as_deref(),
            winner["oid"].as_str()
        );
        release(&repo, &receipt).unwrap();
        release(&repo, &receipt).unwrap();
    }
    fn publish(repo: &GitRepo, receipt: &Value) {
        repo.run(["config", "user.name", "Fixture"]).unwrap();
        repo.run(["config", "user.email", "fixture@example.invalid"])
            .unwrap();
        let path = repo.root.join("2026/07/task");
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(RECEIPT_NAME), receipt.to_string()).unwrap();
        repo.run(["add", "."]).unwrap();
        repo.run(["commit", "-q", "-m", "publish receipt"]).unwrap();
        repo.run(["push", "-q", "origin", "main"]).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_proof_reuses_the_run_and_never_creates_a_missing_binding() {
        use crate::purge_run::tests::{count_round_trips, round_trips};

        let (temp, repo, receipt) = fixture();
        publish(&repo, &receipt);
        let reference = binding_ref(&receipt).unwrap();
        let log = count_round_trips(&repo, temp.path());
        let run = PurgeRun::new(&repo).unwrap();
        let error = coordinate_cleanup(&run, &repo, &receipt)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("no canonical Git coordination binding"),
            "{error}"
        );
        assert!(
            remote_oid(&repo, &GitConfig::default(), &reference)
                .unwrap()
                .is_none(),
            "cleanup must not write the claim it is asked to prove"
        );
        // The owning publication binds the receipt; cleanup then proves it.
        let bound = coordinate_published(&repo, &receipt).unwrap();
        let before = round_trips(&log);
        let proof = coordinate_cleanup(&run, &repo, &receipt).unwrap();
        assert_eq!(proof, bound);
        assert_eq!(
            round_trips(&log),
            before + 1,
            "the binding is newer than the run's answer, so the remote is asked once"
        );
        // Nothing is asked again for a receipt the run can already prove.
        assert_eq!(coordinate_cleanup(&run, &repo, &receipt).unwrap(), bound);
        assert_eq!(round_trips(&log), before + 1);
        assert_eq!(run.round_trips().1, 1, "one fetch of the shared branch");
        // A binding that names another transaction's receipt is not ours.
        let mut other = receipt.clone();
        other["transaction_id"] = "competing-attempt".into();
        let error = coordinate_cleanup(&PurgeRun::new(&repo).unwrap(), &repo, &other)
            .unwrap_err()
            .to_string();
        assert!(error.contains("exact published Git receipt"), "{error}");
        assert!(error.contains("another receipt"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_proof_follows_a_shared_branch_that_moved_after_the_runs_fetch() {
        use crate::purge_run::tests::{count_round_trips, round_trips};

        let (temp, repo, receipt) = fixture();
        repo.run(["config", "user.name", "Fixture"]).unwrap();
        repo.run(["config", "user.email", "fixture@example.invalid"])
            .unwrap();
        repo.run(["add", "."]).unwrap();
        repo.run(["commit", "-q", "-m", "before publication"])
            .unwrap();
        repo.run(["push", "-q", "origin", "main"]).unwrap();
        let log = count_round_trips(&repo, temp.path());
        let run = PurgeRun::new(&repo).unwrap();
        let stale = run.base(&repo).unwrap();
        // Unpublished at the fetched revision: Git's own answer is reported.
        let error = coordinate_cleanup(&run, &repo, &receipt)
            .unwrap_err()
            .to_string();
        assert!(error.contains("exact published Git receipt"), "{error}");
        assert!(error.contains("does not exist"), "{error}");
        assert_eq!(round_trips(&log), 2, "one fetch and one answer: no move");
        // Another checkout publishes the receipt after this run's fetch.
        let other = GitRepo::at(temp.path().join("publisher"));
        repo.run([
            "clone",
            "-q",
            // The remote's HEAD may name another default branch.
            "--branch",
            "main",
            temp.path().join("remote.git").to_str().unwrap(),
            other.root.to_str().unwrap(),
        ])
        .unwrap();
        publish(&other, &receipt);
        coordinate_published(&other, &receipt).unwrap();
        let proof = coordinate_cleanup(&run, &repo, &receipt).unwrap();
        assert_ne!(proof["publication_oid"], stale.as_str());
        assert_eq!(
            proof["publication_oid"].as_str().unwrap(),
            other.run(["rev-parse", "HEAD"]).unwrap().stdout.trim()
        );
        assert_eq!(run.round_trips().1, 2, "fetched again only after the move");
    }

    #[test]
    fn unpublished_receipt_error_keeps_gits_answer() {
        let (_temp, repo, receipt) = fixture();
        repo.run(["config", "user.name", "Fixture"]).unwrap();
        repo.run(["config", "user.email", "fixture@example.invalid"])
            .unwrap();
        repo.run(["add", "."]).unwrap();
        repo.run(["commit", "-q", "-m", "no receipt"]).unwrap();
        repo.run(["push", "-q", "origin", "main"]).unwrap();
        let error = coordinate_published(&repo, &receipt)
            .unwrap_err()
            .to_string();
        assert!(error.contains("exact published Git receipt"), "{error}");
        assert!(
            error.contains("git show") && error.contains("does not exist"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn large_registry_inventory_uses_commit_only_host_and_preserves_legacy_binding() {
        let (temp, repo, mut receipt) = fixture();
        receipt["versions"] = Value::Array((0..800).map(|i| json!({
            "source_object":format!("task/file-{i:04}.bin"),
            "destination_object":format!("2026/07/task/file-{i:04}.bin"),
            "source_version_id":format!("source-version-{i:04}"),"destination_version_id":format!("copied-version-{i:04}"),
            "source_etag":format!("source-etag-{i:04}"),"destination_etag":format!("copied-etag-{i:04}"),
            "delete_marker":false,"size":7
        })).collect());
        let body = serde_json::to_string(&receipt).unwrap();
        assert!(body.len() >= 135_895);
        let journal = crate::archive_cancel::copy_journal(&repo, "task", "2026/07/task").unwrap();
        fs::write(&journal, &body).unwrap();
        let remote = temp.path().join("remote.git");
        crate::archive_git_control::tests::install_commit_only_hook(&remote);
        let proof = coordinate(&repo, &receipt, true).unwrap();
        let oid = proof["oid"].as_str().unwrap();
        assert_eq!(
            repo.run(["--git-dir", remote.to_str().unwrap(), "cat-file", "-t", oid])
                .unwrap()
                .stdout
                .trim(),
            "commit"
        );
        assert_eq!(
            crate::archive_git_control::read_body(&repo.root, oid).unwrap(),
            body
        );
        let ids = object_ids(&repo.root, &body, false).unwrap();
        let rejected = repo
            .run_unchecked([
                "push",
                "origin",
                &format!(
                    "{}:refs/tags/workspace-mgr/archive-registry/legacy-probe",
                    ids.legacy_blob
                ),
            ])
            .unwrap();
        assert!(!rejected.success());
        assert!(
            rejected
                .stderr
                .contains("archive control claim requires a commit")
        );
        assert_eq!(coordinate(&repo, &receipt, false).unwrap(), proof);
        release(&repo, &receipt).unwrap();

        fs::remove_file(remote.join("hooks/pre-receive")).unwrap();
        let ids = object_ids(&repo.root, &body, true).unwrap();
        let reference = binding_ref(&receipt).unwrap();
        repo.run([
            "push",
            &format!("--force-with-lease={reference}:"),
            "origin",
            &format!("{}:{reference}", ids.legacy_blob),
        ])
        .unwrap();
        crate::archive_git_control::tests::install_commit_only_hook(&remote);
        let legacy = coordinate(&repo, &receipt, true).unwrap();
        assert_eq!(legacy["oid"], ids.legacy_blob);
        assert_eq!(coordinate(&repo, &receipt, false).unwrap(), legacy);
        assert_eq!(
            remote_oid(&repo, &GitConfig::default(), &reference)
                .unwrap()
                .as_deref(),
            Some(ids.legacy_blob.as_str())
        );
        release(&repo, &receipt).unwrap();
        assert!(
            remote_oid(&repo, &GitConfig::default(), &reference)
                .unwrap()
                .is_none()
        );
    }

    /// What the claim of a registry does when the Git remote answers with
    /// an HTTP `200` without a body, which Git reads as a remote without
    /// refs. Each test runs in a process of its own.
    #[cfg(unix)]
    mod empty_answers {
        use super::*;
        use crate::git::empty_answer::{Remote, apart};

        fn held(temp: &tempfile::TempDir, reference: &str) -> bool {
            let bare = temp.path().join("remote.git");
            !crate::process::run(
                "git",
                [
                    "--git-dir",
                    bare.to_str().unwrap(),
                    "for-each-ref",
                    reference,
                ],
                temp.path(),
            )
            .unwrap()
            .stdout
            .is_empty()
        }

        /// The refusal of a listing of `origin` answered without the shared
        /// branch `main`.
        fn no_shared_branch(error: &Error) {
            assert!(error.is_transient(), "{error:?}");
            let error = error.to_string();
            assert!(
                error.contains(
                    "Git remote \"origin\" answered a listing of its refs without the shared branch \"main\""
                ),
                "{error}"
            );
        }

        // Such an answer shows no binding, and is refused before anything
        // is pushed.
        #[test]
        fn an_empty_listing_is_refused_and_no_claim_is_reported_as_taken() {
            if !apart!() {
                return;
            }
            let (temp, repo, receipt) = fixture();
            let reference = binding_ref(&receipt).unwrap();
            let Some(empty) = Remote::empty(&repo) else {
                return;
            };
            empty.answer_for(&repo, "origin");
            no_shared_branch(&has_binding(&repo, &receipt).unwrap_err());
            no_shared_branch(&remote_oid(&repo, &GitConfig::default(), &reference).unwrap_err());
            no_shared_branch(&coordinate(&repo, &receipt, false).unwrap_err());
            no_shared_branch(&coordinate(&repo, &receipt, true).unwrap_err());
            assert!(!held(&temp, &reference));
            assert!(empty.served() >= 4, "{}", empty.served());
        }

        // Read as "no binding", such an answer would report the release as
        // done while the claim stays on the remote, where it keeps the
        // source from every later attempt. The release is refused.
        #[test]
        fn an_empty_listing_makes_a_release_refuse_while_the_binding_remains() {
            if !apart!() {
                return;
            }
            let (temp, repo, receipt) = fixture();
            let proof = coordinate(&repo, &receipt, true).unwrap();
            let reference = proof["ref"].as_str().unwrap();
            assert!(held(&temp, reference));
            let Some(empty) = Remote::empty(&repo) else {
                return;
            };
            let healthy = empty.answer_for(&repo, "origin");
            no_shared_branch(&release(&repo, &receipt).unwrap_err());
            no_shared_branch(&release_if_owned(&repo, &receipt).unwrap_err());
            assert!(held(&temp, reference));
            // Answered by the remote, the release completes.
            repo.run(["remote", "set-url", "origin", &healthy]).unwrap();
            release(&repo, &receipt).unwrap();
            assert!(!held(&temp, reference));
        }
    }
}
