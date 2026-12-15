use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use fs2::FileExt;
use semver::Version;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::archive_migration;

use crate::cloud_usage::{
    CloudUsageReport, LocalUsageStatus, UsageGate, UsageInputs, blobs_at, read_blobs,
    retires_content_only,
};
use crate::config::{
    CONFIG_NAME, Config, cli_version_satisfies, declared_minimum_cli_version,
    installed_cli_version, require_supported_cli_at,
};
use crate::error::{Error, IoContext, Result};
use crate::git::{Expected, GitRepo};
use crate::hex::encode_lower;
use crate::lock::RepositoryLock;
use crate::manifest::{
    AdditionalScope, CloudUsageApproval, ResolvedTask, TaskKind, one_line, parse_task_identity,
    published_history_path, published_task_paths, validate_additional_scopes,
};
use crate::path::{allowed, repo_path, resolved_under};
use crate::policy::{
    ARCHIVE_STORAGE_PROTOCOL_MINIMUM_CLI_VERSION, ARCHIVED_GIT_LFS_MINIMUM_CLI_VERSION,
    ARCHIVED_TASK_PATH_MINIMUM_CLI_VERSION, AUTO_S3_ABOVE_BYTES, BULK_PUBLICATION_BYTES,
    BULK_PUBLICATION_FILES, BULK_PUBLICATION_MIB, REPOSITORY_IGNORE_MODULE, REVIEW_INITIAL_STATE,
    REVIEW_MANAGED_BY, REVIEW_MERGE_AUTHORITY, REVIEW_PULL_REQUEST, ROOT_IGNORE_NAME,
    TASK_MANIFEST_NAME, TASK_RENAME_STORAGE_MINIMUM_CLI_VERSION,
    minimum_cli_version_for_task_schema,
};
use crate::s3_purge;
use crate::scaffold::{product_ignore_rules, task_readme_directory_map};
use crate::storage::{self, PLACEMENT_SUFFIX};
use crate::storage_metadata::{self, DataStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Plan,
    Publish,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Publish => "publish",
        }
    }

    fn dry_run(self, explicit: bool) -> bool {
        self == Self::Plan || explicit
    }
}

#[derive(Debug, Clone)]
pub struct TransactionOptions {
    pub start: PathBuf,
    pub manifest: Option<PathBuf>,
    pub message: Option<String>,
    pub include: Vec<String>,
    pub scope_note: Option<String>,
    pub allow_non_shared_head: bool,
    pub dry_run: bool,
    pub operation: Operation,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransactionReport {
    pub status: String,
    pub operation: String,
    pub cloud_usage: CloudUsageReport,
    pub head: Option<String>,
    pub branch: String,
    pub base: String,
    pub base_oid: String,
    pub remote_base_oid: String,
    pub scopes: Vec<String>,
    pub review: ReviewHandoff,
    pub changed_paths: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<TransactionWarning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_requirement: Option<RepositoryRequirement>,
    pub storage: serde_json::Value,
    pub ignored_entries: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignored_paths: Vec<String>,
    pub tree_oid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_oid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_oid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push: Option<String>,
}

/// A change of the repository's `minimum_cli_version` that a publication
/// carries relative to the task branch it updates. Only the private index
/// changes; the shared worktree keeps its configuration until the
/// publication is merged and refreshed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepositoryRequirement {
    pub path: String,
    pub change: RequirementChange,
    /// The published declaration, or `None` when the publication removes it.
    pub minimum_cli_version: Option<String>,
    /// The declaration the publication's `.workspace-mgr.toml` carried before
    /// workspace-mgr reconciled it.
    pub previous_minimum_cli_version: Option<String>,
    /// The schema of the task manifest driving the newer requirement, whether
    /// through its schema or archived path; `None` without a manifest trigger.
    pub task_manifest_schema: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequirementChange {
    /// A task manifest in the publication needs a newer release.
    Raise,
    /// The publication needs a newer release and adopts the higher
    /// declaration of the base branch, so both carry the same configuration.
    Follow,
    /// No task manifest in the publication needs the task branch's earlier
    /// raise any more, so the declaration returns to the base branch's value
    /// at the task's fork point.
    Withdraw,
}

impl RepositoryRequirement {
    /// The audit trailer for this change. `base` names the base branch, such
    /// as `origin/main`.
    fn trailer(&self, base: &str) -> String {
        let key = crate::config::MINIMUM_CLI_VERSION_KEY;
        let value = match &self.minimum_cli_version {
            Some(version) => format!("{key}={version}"),
            None => format!("{key} removed"),
        };
        let reason = match (self.change, self.task_manifest_schema) {
            (RequirementChange::Raise, Some(schema)) => format!("task manifest schema {schema}"),
            (RequirementChange::Follow, Some(schema)) => {
                format!("task manifest schema {schema}; follows {base}")
            }
            (RequirementChange::Raise, None) => "storage metadata compatibility".to_owned(),
            (RequirementChange::Follow, None) => {
                format!("follows {base}")
            }
            (RequirementChange::Withdraw, _) => format!(
                "withdraws this branch's raise to {}; no task manifest in this publication needs it",
                self.previous_minimum_cli_version
                    .as_deref()
                    .unwrap_or("an earlier version")
            ),
        };
        format!("Workspace-Requirement: {value} ({reason})")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TransactionWarning {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReviewHandoff {
    pub pull_request: &'static str,
    pub initial_state: &'static str,
    pub managed_by: &'static str,
    pub merge_authority: &'static str,
    pub remote: String,
    pub base_branch: String,
    pub head_branch: String,
}

pub fn execute(options: &TransactionOptions) -> Result<TransactionReport> {
    let repo = if let Some(manifest) = &options.manifest {
        GitRepo::discover_for_manifest(manifest)?
    } else {
        GitRepo::discover(&options.start)?
    };
    let _repository_lock = RepositoryLock::acquire(&repo)?;
    // The steps below list the same scopes of the work tree again and again.
    // Each write into the work tree is announced (`git::WorkTreeWrite`): the
    // storage engine announces every operation, archive preparation its
    // rewrites of receipts and metadata, and the restorations after a
    // refusal theirs.
    let _listings = repo.keep_listings();
    let config = Config::load_compatible(&repo)?;
    let manifest_path = match &options.manifest {
        Some(path) => path.clone(),
        None => ResolvedTask::discover(&repo, &options.start)?,
    };
    let task = ResolvedTask::load(&repo, &config, &manifest_path)?;
    if task.kind == TaskKind::Deliverable {
        let task_path = task
            .task_path
            .as_deref()
            .ok_or_else(|| Error::message("deliverable task is missing its task path"))?;
        if !resolved_under(&repo.root, &format!("{task_path}/README.md")).is_file() {
            return Err(Error::message(format!(
                "task README is required but missing: {task_path}/README.md"
            )));
        }
    }
    repo.validate_branch(&task.branch)?;
    repo.validate_remote_name(&task.remote)?;
    if task.kind == TaskKind::Deliverable {
        repo.ensure_branch_not_checked_out(&task.branch)?;
    }
    let (mut scopes, authorizations) = resolve_scopes(&task, options)?;
    validate_checkout(&repo, &task, &scopes, options)?;
    let message = match options.operation {
        Operation::Plan => None,
        Operation::Publish => Some(one_line(
            options
                .message
                .as_deref()
                .ok_or_else(|| Error::message("publish requires -m/--message"))?,
            "commit message",
        )?),
    };
    if options.operation == Operation::Publish && !options.dry_run {
        for identity_name in ["GIT_AUTHOR_IDENT", "GIT_COMMITTER_IDENT"] {
            let identity = repo.run_unchecked(["var", identity_name])?;
            if !identity.success() {
                return Err(Error::message(
                    "publication author and committer names and emails must be configured before publish",
                ));
            }
        }
    }
    let dry_run = options.operation.dry_run(options.dry_run);
    let local_state_dir = repo.local_state_dir()?;
    let state_dir = task_state_dir(&local_state_dir, &task);
    fs::create_dir_all(&state_dir).at(&state_dir)?;
    let _task_lock = LockGuard::acquire(
        &state_dir.join("transaction.lock"),
        &format!(
            "another workspace-mgr transaction is running for {}",
            task.task_id
        ),
    )?;

    let remote_base_oid = repo.fetch_branch(&task.remote, &task.base_branch)?;
    // The shared branch may already require a newer workspace-mgr than the
    // local checkout declares.
    let remote_base_minimum = require_supported_cli_at(
        &repo,
        &remote_base_oid,
        &format!("{}/{}", task.remote, task.base_branch),
    )?;
    if task.kind == TaskKind::Infrastructure
        && repo.optional_oid("HEAD")?.as_deref() != Some(&remote_base_oid)
    {
        return Err(Error::message(
            "infrastructure publication requires the shared checkout to match the fetched base branch; run workspace-mgr refresh first, preserving task overlays, then retry with the task's --manifest",
        ));
    }
    let remote_target_oid =
        repo.remote_branch_oid(&task.remote, &task.branch, &task.base_branch)?;
    let has_remote_target = remote_target_oid.is_some();
    let (base_ref, base_oid) = if let Some(remote_target_oid) = remote_target_oid {
        let fetched = repo.fetch_branch(&task.remote, &task.branch)?;
        if fetched != remote_target_oid {
            return Err(Error::message(
                "target branch changed while it was being fetched; retry",
            ));
        }
        validate_remote_task_identity(&repo, &task, &fetched)?;
        // A newer release may have published the task branch with a
        // declaration this one does not meet.
        require_supported_cli_at(&repo, &fetched, &format!("{}/{}", task.remote, task.branch))?;
        (
            format!("refs/remotes/{}/{}", task.remote, task.branch),
            fetched,
        )
    } else {
        (
            format!("refs/remotes/{}/{}", task.remote, task.base_branch),
            remote_base_oid.clone(),
        )
    };
    let mut published_task_path = None;
    if task.kind == TaskKind::Deliverable && has_remote_target {
        let published_paths = published_task_paths(&repo, &base_oid, &task)?;
        if published_paths.len() != 1 {
            return Err(Error::message(format!(
                "published deliverable branch must contain exactly one manifest for task {:?}; found {}",
                task.task_id,
                published_paths.len()
            )));
        }
        published_task_path = published_paths.first().cloned();
        for retired in published_paths {
            if task.task_path.as_deref() == Some(&retired) {
                continue;
            }
            if local_path_exists(&resolved_under(&repo.root, &retired))? {
                return Err(Error::message(format!(
                    "previously published task path {retired:?} reappeared locally after rename; move or remove the conflicting path before publication"
                )));
            }
            scopes.push(retired);
        }
        scopes.sort();
        scopes.dedup();
    }

    if let Some(source) = archive_migration::pending_rename_source(&repo, &task, &base_oid)? {
        scopes.push(source);
        scopes.sort();
        scopes.dedup();
    }

    let installed = installed_cli_version();
    let base_location = format!("{}/{}", task.remote, task.base_branch);
    let own_manifest = task
        .task_path
        .as_ref()
        .map(|path| format!("{path}/{TASK_MANIFEST_NAME}"));
    let requirement_inputs = RequirementInputs {
        base_oid: &base_oid,
        remote_base_oid: &remote_base_oid,
        remote_base_minimum: remote_base_minimum.as_ref(),
        config_in_scope: allowed(CONFIG_NAME, &scopes),
        own_manifest: own_manifest.as_deref(),
        installed: &installed,
    };

    // Nested Git repositories are always opaque, ignored local content.
    // Check before placement so S3/local storage cannot hide a tracked repo.
    for scope in &scopes {
        if resolved_under(&repo.root, scope).is_dir() {
            crate::nested_git::validate(&repo, scope)?;
        }
    }
    let local_only = storage::local_boundaries(&repo, &scopes)?;
    for boundary in &local_only {
        let pointer = storage_metadata::pointer_path(boundary);
        if local_path_exists(&resolved_under(&repo.root, &pointer))? {
            return Err(Error::message(format!(
                "managed-storage metadata {pointer:?} conflicts with local-only content {boundary:?}; run `workspace-mgr untrack {boundary}` again to reconcile local retention, or run `workspace-mgr storage set {boundary} --to git|s3 --reason <reason>` to restore tracking explicitly"
            )));
        }
    }
    let initial_pointers = storage_metadata::discover(&repo, &scopes)?;
    storage_metadata::require_addressable_metadata(&initial_pointers)?;
    let initial_outputs = storage_metadata::output_paths(&repo, &initial_pointers)?;
    let placement_preview = storage::apply_automatic(&repo, &config, &scopes, &base_oid, true)?;
    let preview_automatic_s3 = placement_preview.automatic_s3().to_vec();
    // The preview runs first, so a publication this build cannot declare is
    // refused before anything is placed or uploaded.
    let mut preview = stage_private_index(
        &repo,
        &config,
        &scopes,
        &requirement_inputs,
        state_dir.join("preview-index"),
        IndexRecipe::new(
            &local_only,
            initial_outputs
                .values()
                .flatten()
                .chain(&preview_automatic_s3),
        ),
        None,
    )?;
    let preview_policy = PrivateIndexPolicy {
        task: &task,
        published_task_path: published_task_path.as_deref(),
        large_file_threshold: AUTO_S3_ABOVE_BYTES,
        automatic_s3: &preview_automatic_s3,
        local_only: &local_only,
        config: &config,
        uncommitted: &initial_pointers,
        // Decided once the gate has measured, below.
        withheld_records_are_content: false,
    };
    validate_private_index(&repo, &mut preview, &scopes, &preview_policy)?;
    // Decided on the preview, before any placement change or upload, so `plan`
    // and `publish` refuse the same machine-local ignore rule at the same point.
    let preview_ignored = check_untracked_ignore_sources(&repo, &preview.path, &scopes, &task)?;
    let mut lock_names = initial_pointers
        .iter()
        .map(|path| format!("pointer:{path}"))
        .chain(
            preview_automatic_s3
                .iter()
                .map(|path| format!("output:{path}")),
        )
        .collect::<Vec<_>>();
    lock_names.sort();
    lock_names.dedup();
    let _storage_locks = acquire_storage_locks(&local_state_dir, &lock_names)?;
    if config.requires_object_versioning()
        && (!initial_pointers.is_empty() || !preview_automatic_s3.is_empty())
    {
        storage_metadata::verify_object_versioning(&repo, &config)?;
    } else if config.s3_enabled() && !initial_pointers.is_empty() {
        // The usage gate trusts the storage engine's report of changed outputs.
        storage_metadata::ensure_ready(&repo, &config)?;
    }
    // Nothing has been placed, committed, or uploaded yet: this is the last
    // point where a publication can be refused without leaving local changes.
    let projected_tree_oid = preview.tree(&repo)?;
    let usage_inputs = UsageInputs {
        state_dir: &state_dir,
        remote_base_oid: &remote_base_oid,
        remote_target_oid: has_remote_target.then_some(base_oid.as_str()),
        projected_tree_oid: &projected_tree_oid,
        pointers: &initial_pointers,
        automatic_s3: &preview_automatic_s3,
        inspect_outputs: true,
    };
    let mut usage = UsageGate::open(
        &repo,
        &config,
        &task,
        &usage_inputs,
        crate::cloud_usage::effective_threshold(),
    )?;
    // The placement record of a result kept local before it was ever
    // published is that result's only durable trace, so the documentation
    // guard counts it as content, except while the task waits for the user's
    // cloud-usage decision: then the question comes first, and a record added
    // to a cleanup the limit allows would make it growth the limit refuses.
    // Only the measurement tells the two apart, so the preview left these
    // records to this point.
    let withheld_records_are_content = !usage.report().approval_required();
    if withheld_records_are_content
        && preview
            .paths
            .iter()
            .any(|path| records_local_retention(path, &local_only))
    {
        check_task_documentation(
            &repo,
            &preview.path,
            &base_oid,
            &preview.paths,
            &PrivateIndexPolicy {
                // The preview already asked the storage engine.
                uncommitted: &[],
                withheld_records_are_content,
                ..preview_policy
            },
        )?;
    }
    if options.operation == Operation::Publish {
        usage.enforce()?;
    }

    let placement = if dry_run {
        placement_preview
    } else {
        // Placement decides on the work tree as it is now: a large file that
        // another process wrote since the preview is placed with the others,
        // not taken into Git by a staging after a placement that missed it.
        // What the preview staged stays as good as it was, so this counts as
        // no write.
        repo.forget_listings();
        storage::apply_automatic(&repo, &config, &scopes, &base_oid, false)?
    };
    let automatic_s3 = placement.automatic_s3().to_vec();
    let publication_policy = PrivateIndexPolicy {
        automatic_s3: &automatic_s3,
        uncommitted: &[],
        withheld_records_are_content,
        ..preview_policy
    };
    let pointers = storage_metadata::discover(&repo, &scopes)?;
    let archived_pointers = archive_migration::pointer_set(&repo, &scopes)?;
    let ordinary_pointers = pointers
        .iter()
        .filter(|pointer| !archived_pointers.contains(*pointer))
        .cloned()
        .collect::<Vec<_>>();
    let mut preflight = None;
    if !dry_run {
        let preflight_outputs = storage_metadata::output_paths(&repo, &pointers)?;
        let mut staged = stage_private_index(
            &repo,
            &config,
            &scopes,
            &requirement_inputs,
            state_dir.join("preflight-index"),
            IndexRecipe::new(&local_only, preflight_outputs.values().flatten()),
            Some(&preview),
        )?;
        validate_private_index(&repo, &mut staged, &scopes, &publication_policy)?;
        preflight = Some(staged);
    }
    // The metadata as the storage engine finds it, so that a refusal before
    // the upload leaves the worktree as the publication found it.
    let archive_receipts = if dry_run {
        archive_migration::receipts(&repo, &scopes)?
            .into_iter()
            .map(|(_, receipt)| receipt)
            .collect()
    } else {
        archive_migration::prepare(&repo, &config, &scopes, &base_oid)?
    };
    let uncommitted_metadata = if dry_run {
        Vec::new()
    } else {
        read_metadata(&repo, &pointers)?
    };
    let reconciled = storage_metadata::reconcile(&repo, &config, &ordinary_pointers, dry_run);
    if !dry_run {
        crate::archive_cancel::record_rename_reconciliation(
            &repo,
            &archive_receipts,
            &uncommitted_metadata,
        )?;
    }
    let mut s3 = reconciled?;
    // What the preview staged, for the ignored paths of the report below.
    let previewed = preview.clone();
    if !dry_run {
        let committed = IndexRecipe::new(
            &local_only,
            storage_metadata::output_paths(&repo, &pointers)?
                .values()
                .flatten(),
        );
        // Staging the scopes again over the preview and removing the same
        // paths gives what the preview holds, unless something was written
        // since or the scopes hold the configuration, which the requirement
        // reconciliation may have staged otherwise than the work tree has it.
        let committed_tree = if !requirement_inputs.config_in_scope
            && preview.unwritten_since()
            && preview.recipe == committed
        {
            projected_tree_oid.clone()
        } else {
            preview.restage(&repo, &config, &scopes, &committed)?
        };
        // Background writers may have changed outputs since the preview and
        // the gate; the committed metadata is exactly what the upload would
        // send, so both judge it again before anything is uploaded.
        let judged = check_committed_documentation(
            &repo,
            &state_dir,
            &base_oid,
            &scopes,
            &s3,
            &publication_policy,
        )
        .and_then(|()| {
            usage.recheck_storage(
                &repo,
                &config,
                &UsageInputs {
                    projected_tree_oid: &committed_tree,
                    pointers: &pointers,
                    automatic_s3: &[],
                    inspect_outputs: false,
                    ..usage_inputs
                },
            )
        })
        .and_then(|()| usage.enforce());
        if let Err(error) = judged {
            // Metadata left naming the refused content would make a retry
            // judge that content again after it is gone.
            return Err(
                match restore_metadata(&repo, &uncommitted_metadata, &s3.committed) {
                    Ok(()) => error,
                    Err(restore) => Error::message(format!(
                        "{error}; restoring the storage metadata the refused publication committed also failed: {restore}"
                    )),
                },
            );
        }
        let before_upload = read_metadata(&repo, &ordinary_pointers)?;
        let uploaded = storage_metadata::push_outputs(&repo, &config, &mut s3);
        crate::archive_cancel::record_rename_reconciliation(
            &repo,
            &archive_receipts,
            &before_upload,
        )?;
        uploaded?;
    }
    // Copied archive versions already exist remotely and may be deliberately
    // unmaterialized. Never let native storage upload manufacture replacement versions.
    let archived = archived_pointers.into_iter().collect::<Vec<_>>();
    s3.outputs
        .extend(storage_metadata::output_paths(&repo, &archived)?);
    s3.files.extend(archived.iter().cloned());
    if !dry_run {
        s3.pushed.extend(archived);
    }
    let mut purge_preview = s3_purge::preview(&repo)?;
    if !local_only.is_empty() {
        let retired_pointers = local_only
            .iter()
            .map(|path| {
                storage_metadata::pointer_path(&published_history_path(
                    path,
                    task.task_path.as_deref(),
                    published_task_path.as_deref(),
                ))
            })
            .collect::<Vec<_>>();
        purge_preview.queued =
            s3_purge::candidates_for_revision(&repo, &config, &base_oid, &retired_pointers)?;
        if !purge_preview.queued.is_empty() {
            purge_preview.status = "pending_publication".to_owned();
        }
    }
    let storage_report = serde_json::json!({
        "placement": placement,
        "local_only": local_only,
        "s3": s3,
        "purge": purge_preview,
        "archive": archive_receipts,
    });

    let mut index = stage_private_index(
        &repo,
        &config,
        &scopes,
        &requirement_inputs,
        state_dir.join("index"),
        IndexRecipe::new(
            &local_only,
            s3.outputs.values().flatten().chain(&automatic_s3),
        ),
        Some(preflight.as_ref().unwrap_or(&preview)),
    )?;
    let requirement = index.requirement.clone();
    let paths = index.paths.clone();
    validate_private_index(&repo, &mut index, &scopes, &publication_policy)?;
    // A plan applies no placement and writes nothing, so its final index is
    // built from the same inputs as the preview and the ignore listing taken
    // there is still the listing now. A publication may have written pointers
    // and their ignore rules since, so it pays for a second walk unless its
    // index holds what the preview held.
    let (ignored_entries, ignored_paths) = if dry_run || index.holds_what(&previewed) {
        summarize_ignored(preview_ignored)
    } else {
        count_ignored(&repo, &index.path, &scopes)?
    };
    let mut warnings = Vec::new();
    if let Some(task_path) = deliverable_task_path(&task) {
        // A plan leaves the S3 metadata of changed outputs as it is, and
        // `publish` commits it, so the record advice counts that metadata in
        // both.
        let mut touched = paths.clone();
        if dry_run {
            touched.extend(pending_metadata_rewrites(&repo, &s3, task_path)?);
            touched.sort();
            touched.dedup();
        }
        if changes_task_content(task_path, &touched, &automatic_s3) {
            let projection = TaskProjection::resolve(&repo, &index.path, task_path)?;
            warnings.extend(
                documentation_warning(
                    task_path,
                    &projection.documentation,
                    &touched,
                    &automatic_s3,
                )
                .map(|warning| defer_record_past_the_limit(warning, usage.report())),
            );
        }
        if changes_task_content(task_path, &paths, &automatic_s3) {
            let (files, bytes) =
                bulk_publication_volume(&repo, &index.path, &base_oid, task_path, &automatic_s3)?;
            warnings.extend(bulk_publication_warning(files, bytes));
        }
    }
    let tree_oid = index.tree(&repo)?;
    let storage_dirty = storage_report
        .get("s3")
        .and_then(|value| value.get("dirty_files"))
        .and_then(|value| value.as_array())
        .is_some_and(|files| !files.is_empty());
    let placement_pending = !automatic_s3.is_empty();
    let mut report = TransactionReport {
        status: if dry_run { "dry_run" } else { "pending" }.to_owned(),
        operation: options.operation.name().to_owned(),
        cloud_usage: usage.report().clone(),
        head: repo.current_branch()?,
        branch: task.branch.clone(),
        base: base_ref,
        base_oid: base_oid.clone(),
        remote_base_oid: remote_base_oid.clone(),
        scopes: scopes.clone(),
        review: ReviewHandoff {
            pull_request: REVIEW_PULL_REQUEST,
            initial_state: REVIEW_INITIAL_STATE,
            managed_by: REVIEW_MANAGED_BY,
            merge_authority: REVIEW_MERGE_AUTHORITY,
            remote: task.remote.clone(),
            base_branch: task.base_branch.clone(),
            head_branch: task.branch.clone(),
        },
        changed_paths: paths.clone(),
        warnings,
        repository_requirement: requirement.clone(),
        storage: storage_report,
        ignored_entries,
        ignored_paths,
        tree_oid: tree_oid.clone(),
        commit_oid: None,
        remote_oid: None,
        push: None,
    };
    if paths.is_empty() && !storage_dirty && !placement_pending {
        if dry_run {
            report.status = "no_changes".to_owned();
        } else {
            let purge = s3_purge::purge_pending(&repo, &config, &task.remote)?;
            if let Some((code, message)) = purge.warning() {
                report.warnings.push(TransactionWarning {
                    code: code.to_owned(),
                    message,
                });
            }
            report.status = if purge.deleted.is_empty()
                || !purge.pending.is_empty()
                || !purge.pending_prefixes.is_empty()
            {
                "no_changes"
            } else {
                "s3_purged"
            }
            .to_owned();
            report.storage["purge"] = serde_json::to_value(purge).map_err(|error| {
                Error::message(format!("failed to encode S3 purge report: {error}"))
            })?;
        }
        return Ok(report);
    }
    if dry_run {
        return Ok(report);
    }
    if paths.is_empty() {
        report.status = "no_changes".to_owned();
        return Ok(report);
    }
    usage.recheck_git(
        &repo,
        &UsageInputs {
            projected_tree_oid: &tree_oid,
            pointers: &pointers,
            automatic_s3: &[],
            inspect_outputs: false,
            ..usage_inputs
        },
    )?;
    report.cloud_usage = usage.report().clone();
    usage.enforce()?;

    let commit_message = build_commit_message(
        message
            .as_deref()
            .ok_or_else(|| Error::message("publish requires -m/--message"))?,
        &task.task_id,
        &scopes,
        &authorizations,
        requirement
            .as_ref()
            .map(|requirement| requirement.trailer(&base_location)),
        usage.approval(),
    );
    let commit_oid = repo
        .run_with_index(
            &index.path,
            ["commit-tree", &tree_oid, "-p", &base_oid],
            Some(&commit_message),
            true,
        )?
        .stdout
        .trim()
        .to_owned();
    let mut purge_candidates =
        s3_purge::candidates_between(&repo, &config, &base_oid, &commit_oid, &scopes)?;
    purge_candidates.extend(archive_migration::purge_candidates(&archive_receipts)?);
    purge_candidates.sort();
    purge_candidates.dedup();
    s3_purge::queue(&repo, &purge_candidates)?;
    s3_purge::queue_archive_prefixes(&repo, &archive_receipts)?;
    let local_ref = format!("refs/heads/{}", task.branch);
    let old_local_oid = repo.optional_oid(&local_ref)?;
    crate::archive_cancel::record_publication(&repo, &task, &archive_receipts, &commit_oid, false)?;
    repo.update_ref(
        &local_ref,
        &commit_oid,
        old_local_oid
            .as_deref()
            .map_or(Expected::Absent, Expected::Value),
        Some(&format!("workspace-mgr publish for {}", task.task_id)),
    )?;
    let refspec = format!("{commit_oid}:refs/heads/{}", task.branch);
    repo.run(["push", "--porcelain", &task.remote, &refspec])?;
    let observed = repo
        .remote_branch_oid(&task.remote, &task.branch, &task.base_branch)?
        .ok_or_else(|| Error::message("remote branch disappeared after push"))?;
    if observed != commit_oid {
        return Err(Error::message(format!(
            "push verification failed: remote has {observed}, expected {commit_oid}"
        )));
    }
    crate::archive_cancel::record_publication(&repo, &task, &archive_receipts, &commit_oid, true)?;
    repo.update_ref(
        &format!("refs/remotes/{}/{}", task.remote, task.branch),
        &commit_oid,
        Expected::Any,
        Some(&format!("record push for {}", task.task_id)),
    )?;
    let mut purge = s3_purge::purge_pending(&repo, &config, &task.remote)?;
    purge.queued = purge_candidates;
    if let Some((code, message)) = purge.warning() {
        report.warnings.push(TransactionWarning {
            code: code.to_owned(),
            message,
        });
    }
    report.storage["purge"] = serde_json::to_value(purge)
        .map_err(|error| Error::message(format!("failed to encode S3 purge report: {error}")))?;
    report.status = "pushed".to_owned();
    report.commit_oid = Some(commit_oid);
    report.remote_oid = Some(observed);
    report.push = Some("explicit refspec pushed and remote object ID verified".to_owned());
    Ok(report)
}

fn local_path_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(Error::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

#[derive(Clone, Copy)]
struct PrivateIndexPolicy<'a> {
    task: &'a ResolvedTask,
    published_task_path: Option<&'a str>,
    large_file_threshold: u64,
    automatic_s3: &'a [String],
    /// Boundaries whose placement record keeps their payload on this machine.
    local_only: &'a BTreeSet<String>,
    config: &'a Config,
    /// In-scope S3 metadata whose outputs may hold changes the storage engine
    /// has not committed yet. Only the preview passes it: its staged metadata
    /// cannot show those changes, which `publish` commits after placement and
    /// just before the upload, so the documentation guard asks the engine.
    uncommitted: &'a [String],
    /// Whether the placement record of a result kept local before it was ever
    /// published counts as content for the documentation guard; see where
    /// `execute` decides it after the cloud-usage measurement.
    withheld_records_are_content: bool,
}

/// What a private index of a transaction holds apart from the base commit
/// and the scopes, which every index of the transaction shares: the paths
/// taken out of it, each with everything below it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IndexRecipe {
    /// Removed before the scopes are staged.
    before: BTreeSet<String>,
    /// Removed after the scopes are staged.
    after: BTreeSet<String>,
}

impl IndexRecipe {
    /// Local-only content is removed before and after the scopes are
    /// staged, `removed` after them.
    fn new<'a>(
        local_only: &BTreeSet<String>,
        removed: impl IntoIterator<Item = &'a String>,
    ) -> Self {
        let mut after = removed.into_iter().cloned().collect::<BTreeSet<_>>();
        after.extend(local_only.iter().cloned());
        Self {
            before: local_only.clone(),
            after,
        }
    }
}

/// A private index of the transaction and what was read from it.
#[derive(Debug, Clone)]
struct PrivateIndex {
    path: PathBuf,
    base: String,
    recipe: IndexRecipe,
    /// [`crate::git::work_tree_writes`] while the scopes were staged;
    /// `None` when a write was announced meanwhile, or once the file
    /// changed afterwards.
    writes: Option<u64>,
    /// What the requirement reconciliation reported.
    requirement: Option<RepositoryRequirement>,
    /// The paths where it differs from the base commit, sorted.
    paths: Vec<String>,
    /// Whether `git diff --cached --check` passed.
    checked: bool,
    tree: Option<String>,
}

impl PrivateIndex {
    /// Whether no write into the work tree was announced since the scopes
    /// were staged into this index, which has not changed since.
    fn unwritten_since(&self) -> bool {
        self.writes == Some(crate::git::work_tree_writes())
    }

    /// Whether this index holds what `other` held when it was staged: both
    /// follow one recipe from one base over a work tree that nothing was
    /// written into in between, as a copy does.
    fn holds_what(&self, other: &PrivateIndex) -> bool {
        self.writes.is_some()
            && self.writes == other.writes
            && self.base == other.base
            && self.recipe == other.recipe
    }

    fn tree(&mut self, repo: &GitRepo) -> Result<String> {
        if let Some(tree) = &self.tree {
            return Ok(tree.clone());
        }
        let tree = repo
            .run_with_index(&self.path, ["write-tree"], None, true)?
            .stdout
            .trim()
            .to_owned();
        self.tree = Some(tree.clone());
        Ok(tree)
    }

    /// Stages the scopes into this index again, removes what `recipe` says
    /// after staging, and writes its tree. The requirement is not reconciled
    /// again, and the index no longer holds what was read from it before.
    fn restage(
        &mut self,
        repo: &GitRepo,
        config: &Config,
        scopes: &[String],
        recipe: &IndexRecipe,
    ) -> Result<String> {
        self.writes = None;
        self.paths.clear();
        self.checked = false;
        self.tree = None;
        stage_scopes(repo, config, &self.base, &self.path, scopes)?;
        remove_output_paths_from_index(repo, &self.path, recipe.after.iter())?;
        self.tree(repo)
    }
}

/// Stages a private index at `path`: the base commit, without what `recipe`
/// removes before and after the scopes are staged, with the requirement
/// reconciled. When `earlier` has the same base and recipe and no write into
/// the work tree was announced since its scopes were staged, it holds the
/// same and is copied instead, with what was read from it.
fn stage_private_index(
    repo: &GitRepo,
    config: &Config,
    scopes: &[String],
    requirement_inputs: &RequirementInputs<'_>,
    path: PathBuf,
    recipe: IndexRecipe,
    earlier: Option<&PrivateIndex>,
) -> Result<PrivateIndex> {
    if path.exists() {
        fs::remove_file(&path).at(&path)?;
    }
    let base = requirement_inputs.base_oid;
    if let Some(earlier) = earlier.filter(|earlier| {
        earlier.base == base && earlier.recipe == recipe && earlier.unwritten_since()
    }) {
        fs::copy(&earlier.path, &path).at(&path)?;
        return Ok(PrivateIndex {
            path,
            ..earlier.clone()
        });
    }
    let writes = crate::git::work_tree_writes();
    repo.run_with_index(&path, ["read-tree", base], None, true)?;
    remove_output_paths_from_index(repo, &path, recipe.before.iter())?;
    stage_scopes(repo, config, base, &path, scopes)?;
    remove_output_paths_from_index(repo, &path, recipe.after.iter())?;
    let writes = (crate::git::work_tree_writes() == writes).then_some(writes);
    let requirement = reconcile_repository_requirement(repo, &path, requirement_inputs)?;
    let paths = changed_paths(repo, &path, base)?;
    Ok(PrivateIndex {
        path,
        base: base.to_owned(),
        recipe,
        writes,
        requirement,
        paths,
        checked: false,
        tree: None,
    })
}

fn validate_private_index(
    repo: &GitRepo,
    index: &mut PrivateIndex,
    scopes: &[String],
    policy: &PrivateIndexPolicy<'_>,
) -> Result<()> {
    let escaped: Vec<String> = index
        .paths
        .iter()
        .filter(|path| !allowed(path, scopes))
        // Outside the scopes, only the requirement reconciliation stages the
        // repository configuration.
        .filter(|path| path.as_str() != CONFIG_NAME)
        .cloned()
        .collect();
    if !escaped.is_empty() {
        return Err(Error::message(format!(
            "private index escaped the declared scope: {}",
            escaped.join(", ")
        )));
    }
    // The checks below read the work-tree listing the command keeps; a file
    // that the staging found and the listing does not name appeared after
    // the listing, which is then taken again, and this index is not copied
    // for a later step.
    let staged = index
        .paths
        .iter()
        .filter(|path| allowed(path, scopes))
        .cloned()
        .collect::<Vec<_>>();
    if !repo.kept_listing_holds(scopes, &staged)? {
        index.writes = None;
    }
    check_staged_entry_modes(repo, &index.path, &index.paths, policy)?;
    check_storage_import_projection(repo, &index.path, &index.base)?;
    check_large_files(repo, scopes, &index.base, policy)?;
    // The check reads only the index and the base commit.
    if !index.checked {
        repo.run_with_index(
            &index.path,
            ["diff", "--cached", "--check", &index.base, "--"],
            None,
            true,
        )?;
        index.checked = true;
    }
    check_task_documentation(repo, &index.path, &index.base, &index.paths, policy)?;
    Ok(())
}

fn check_storage_import_projection(repo: &GitRepo, index: &Path, base_oid: &str) -> Result<()> {
    if !crate::legacy_dvc::is_content_addressed_revision(repo, base_oid)? {
        return Ok(());
    }
    let public_route = staged_config(repo, index)?
        .filter(IndexEntry::is_regular_file)
        .map(|entry| repo.blob_text(&entry.oid))
        .transpose()?
        .is_some_and(|raw| {
            Config::parse(&raw, &repo.root.join(CONFIG_NAME))
                .ok()
                .is_some_and(|config| config.requires_object_versioning())
        });
    let legacy = index_entries(repo, index, ":(literal).dvc/config")?
        .into_iter()
        .find(IndexEntry::is_regular_file);
    if legacy
        .map(|entry| repo.blob_text(&entry.oid))
        .transpose()?
        .is_some_and(|raw| {
            crate::native_s3::is_legacy_cas_configuration_with_public_route(&raw, public_route)
        })
    {
        return Ok(());
    }
    let mut retained = Vec::new();
    for entry in index_entries(repo, index, ":(glob)**/*.dvc")? {
        if !entry.is_regular_file() {
            continue;
        }
        let mut ancestor = Path::new(&entry.path).parent();
        let mut nested = false;
        while let Some(path) = ancestor.filter(|path| !path.as_os_str().is_empty()) {
            if fs::symlink_metadata(repo.root.join(path).join(".git")).is_ok() {
                nested = true;
                break;
            }
            ancestor = path.parent();
        }
        if nested {
            continue;
        }
        retained.push(entry);
    }
    let contents = repo.read_blobs(
        &retained
            .iter()
            .map(|entry| entry.oid.clone())
            .collect::<Vec<_>>(),
    )?;
    for entry in retained {
        let raw = String::from_utf8_lossy(&contents[&entry.oid]);
        let document: crate::yaml::Value = crate::yaml::from_str(&raw).map_err(|_| {
            Error::message(format!("invalid legacy storage metadata: {}", entry.path))
        })?;
        let unbound = document["outs"].as_sequence().is_some_and(|outputs| {
            !outputs.is_empty()
                && outputs.iter().all(|output| {
                    output.get("cloud").is_none()
                        && output["files"].as_sequence().is_none_or(|files| {
                            files.iter().all(|file| file.get("cloud").is_none())
                        })
                })
        });
        if unbound {
            return Err(Error::message(format!(
                "the publication removes the content-addressed storage configuration but retains legacy manifest {}; publish every converted manifest and obsolete control removal together in the authorized infrastructure scope",
                entry.path
            )));
        }
    }
    Ok(())
}

fn stage_scopes(
    repo: &GitRepo,
    config: &Config,
    base_oid: &str,
    index: &Path,
    scopes: &[String],
) -> Result<()> {
    let archived_lfs = storage::archived_lfs_entries(repo, config, scopes, base_oid)?;
    let literal = scopes
        .iter()
        .map(|scope| format!(":(literal){scope}"))
        .collect::<Vec<_>>();
    let tracked = repo
        .staged_paths(Some(index), &literal)?
        .iter()
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect::<BTreeSet<_>>();
    let mut present = Vec::new();
    for scope in scopes {
        if storage::is_local(repo, scope)? {
            continue;
        }
        let exists = match fs::symlink_metadata(resolved_under(&repo.root, scope)) {
            Ok(_) => true,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                false
            }
            Err(source) => {
                return Err(Error::Io {
                    path: resolved_under(&repo.root, scope),
                    source,
                });
            }
        };
        if exists
            || tracked
                .iter()
                .any(|path| path == scope || inside(scope, path))
        {
            present.push(format!(":(literal){scope}"));
        }
    }
    if present.is_empty() {
        return Ok(());
    }
    present.extend(
        archived_lfs
            .iter()
            .filter(|entry| entry.unchanged)
            .map(|entry| format!(":(exclude,literal){}", entry.path)),
    );
    // An upgraded repository may still have its older root ignore file.
    // Scope-wide staging must exclude product state independently of it.
    present.extend(crate::local_state::LOCAL_STATE_EXCLUDE_PATHSPECS.map(str::to_owned));
    let mut input = present.join("\0");
    input.push('\0');
    repo.run_with_index(
        index,
        ["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"],
        Some(&input),
        true,
    )?;
    storage::reconcile_archived_lfs_index(repo, index, &archived_lfs)?;
    Ok(())
}

fn remove_stored_outputs_from_index(
    repo: &GitRepo,
    index: &Path,
    outputs: &std::collections::BTreeMap<String, Vec<String>>,
) -> Result<()> {
    remove_output_paths_from_index(repo, index, outputs.values().flatten())
}

fn remove_output_paths_from_index<'a>(
    repo: &GitRepo,
    index: &Path,
    outputs: impl IntoIterator<Item = &'a String>,
) -> Result<()> {
    let literal = outputs
        .into_iter()
        .map(|output| format!(":(literal){output}"))
        .collect::<Vec<_>>();
    let tracked = repo
        .staged_paths(Some(index), &literal)?
        .iter()
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect::<BTreeSet<_>>();
    if !tracked.is_empty() {
        let mut input = tracked.into_iter().collect::<Vec<_>>().join("\0");
        input.push('\0');
        repo.run_with_index(
            index,
            ["update-index", "--force-remove", "-z", "--stdin"],
            Some(&input),
            true,
        )?;
    }
    Ok(())
}

fn validate_checkout(
    repo: &GitRepo,
    task: &ResolvedTask,
    _scopes: &[String],
    options: &TransactionOptions,
) -> Result<()> {
    let head = repo.current_branch()?;
    if task.kind == TaskKind::Infrastructure {
        if head.as_deref() != Some(&task.shared_head) {
            return Err(Error::message(format!(
                "infrastructure task must run from the shared checkout on {:?}; current branch is {:?}",
                task.shared_head,
                head.as_deref().unwrap_or("detached HEAD")
            )));
        }
        repo.ensure_branch_not_checked_out(&task.branch)?;
        return Ok(());
    }
    if head.as_deref() != Some(&task.shared_head) {
        if !options.allow_non_shared_head {
            return Err(Error::message(format!(
                "checkout is on {:?}, expected {:?}; use an explicitly authorized alternate workflow or --allow-non-shared-head with --scope-note",
                head.as_deref().unwrap_or("detached HEAD"),
                task.shared_head
            )));
        }
        if options.scope_note.is_none() {
            return Err(Error::message(
                "--allow-non-shared-head requires --scope-note",
            ));
        }
    }
    if head.as_deref() == Some(&task.branch) {
        return Err(Error::message(
            "target branch may not be the checkout's current branch",
        ));
    }
    Ok(())
}

fn resolve_scopes(
    task: &ResolvedTask,
    options: &TransactionOptions,
) -> Result<(Vec<String>, Vec<AdditionalScope>)> {
    let mut additional = task.additional_scopes.clone();
    if !options.include.is_empty() && options.scope_note.is_none() {
        return Err(Error::message(
            "--include requires --scope-note describing its authorization",
        ));
    }
    if let Some(reason) = &options.scope_note {
        let reason = one_line(reason, "scope note")?;
        for path in &options.include {
            additional.push(AdditionalScope {
                path: repo_path(path, "included scope")?,
                reason: reason.clone(),
            });
        }
    }
    let additional = validate_additional_scopes(task.task_path.as_deref(), additional)?;
    let scopes = task
        .task_path
        .iter()
        .cloned()
        .chain(additional.iter().map(|entry| entry.path.clone()))
        .collect();
    Ok((scopes, additional))
}

pub(crate) fn task_state_dir(local_state_dir: &Path, task: &ResolvedTask) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(task.task_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(task.branch.as_bytes());
    local_state_dir
        .join("state")
        .join(encode_lower(hasher.finalize()))
}

struct LockGuard {
    _file: File,
}

impl LockGuard {
    fn acquire(path: &Path, busy_message: &str) -> Result<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| Error::message("lock path has no parent"))?;
        fs::create_dir_all(parent).at(parent)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .at(path)?;
        file.try_lock_exclusive()
            .map_err(|_| Error::message(busy_message))?;
        Ok(Self { _file: file })
    }
}

fn acquire_storage_locks(local_state_dir: &Path, names: &[String]) -> Result<Vec<LockGuard>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let lock_dir = local_state_dir.join("storage-locks");
    let mut guards = vec![LockGuard::acquire(
        &lock_dir.join("transaction.lock"),
        "another repository transaction is running",
    )?];
    for name in names {
        let mut hasher = Sha256::new();
        hasher.update(name.as_bytes());
        let path = lock_dir.join(format!("{}.lock", encode_lower(hasher.finalize())));
        guards.push(LockGuard::acquire(
            &path,
            &format!("another transaction is updating the same storage boundary: {name}"),
        )?);
    }
    Ok(guards)
}

fn changed_paths(repo: &GitRepo, index: &Path, base: &str) -> Result<Vec<String>> {
    let output = repo.run_with_index(
        index,
        [
            "diff",
            "--cached",
            "--name-only",
            "--no-renames",
            "-z",
            base,
            "--",
        ],
        None,
        true,
    )?;
    let mut paths: Vec<String> = output
        .stdout
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    paths.sort();
    Ok(paths)
}

/// The largest pathspec argument payload handed to one `git` invocation. Modes
/// are read for every changed path at once rather than one process per path,
/// because on a large publication the per-path process cost dominates the
/// transaction; the budget keeps the argument list well inside every platform's
/// limit without reintroducing that cost.
const PATHSPEC_ARGUMENT_BYTES: usize = 96 * 1024;

fn pathspec_batches(paths: &[String]) -> Vec<&[String]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut budget = 0;
    for (position, path) in paths.iter().enumerate() {
        let cost = path.len() + 1;
        if position > start && budget + cost > PATHSPEC_ARGUMENT_BYTES {
            batches.push(&paths[start..position]);
            start = position;
            budget = 0;
        }
        budget += cost;
    }
    if start < paths.len() {
        batches.push(&paths[start..]);
    }
    batches
}

/// Refuses the two staged entry modes that point at content no other checkout
/// has: a nested Git checkout (gitlink) and a symbolic link whose target leaves
/// the repository. Both are read from one staged-mode listing per batch of
/// paths, so a publication pays one process per batch rather than two per path.
///
/// Only what reaches the private index is inspected. Content removed from it
/// before validation — an S3-placed boundary or an `untrack`ed path — is not
/// classified here; see `escapes_repository`.
fn check_staged_entry_modes(
    repo: &GitRepo,
    index: &Path,
    paths: &[String],
    policy: &PrivateIndexPolicy<'_>,
) -> Result<()> {
    let destination = retained_content_destination(policy.task);
    let mut links = Vec::new();
    let literal = paths
        .iter()
        .map(|path| format!(":(literal){path}"))
        .collect::<Vec<_>>();
    for entry in repo.staged_entries(Some(index), &literal)? {
        let path = entry.path_lossy();
        if entry.mode == "160000" {
            return Err(Error::message(format!(
                "{path:?} is staged as a nested Git checkout/gitlink; ignore the checkout instead, or copy the files this task needs into {destination}"
            )));
        }
        if entry.mode == "120000" {
            links.push((path, entry.oid));
        }
    }
    let targets = repo.read_blobs(&links.iter().map(|(_, oid)| oid.clone()).collect::<Vec<_>>())?;
    for (path, oid) in links {
        let target = String::from_utf8_lossy(&targets[&oid]);
        let target = target.trim();
        if escapes_repository(&path, target) {
            return Err(Error::message(format!(
                "{path:?} is a symbolic link to {target:?}, which is outside the repository; keep the work inside {destination} and copy retained content into it instead of linking to it"
            )));
        }
    }
    Ok(())
}

/// Where a refusal tells this task to keep content it must retain. An
/// infrastructure task has no repository task directory, so naming one would
/// send it looking for a path it does not have.
fn retained_content_destination(task: &ResolvedTask) -> &'static str {
    match task.kind {
        TaskKind::Deliverable => "the task directory",
        TaskKind::Infrastructure => "a declared scope",
    }
}

/// Classifies a staged symbolic link from its recorded target alone. This is a
/// workspace-discipline guard, not a security boundary: it never reads the
/// filesystem, so an unreadable or ignored directory is never inspected and a
/// dangling target is classified like any other. It also sees only the staged
/// tree, so a link inside a boundary placed in S3 or kept local with `untrack`
/// is never classified, because that content is removed from the private index
/// before validation runs.
fn escapes_repository(link_path: &str, target: &str) -> bool {
    if target.starts_with('/') || target.starts_with('~') {
        return true;
    }
    let bytes = target.as_bytes();
    let windows_drive = bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
        && matches!(bytes.get(2), None | Some(b'/') | Some(b'\\'));
    if target.starts_with("\\\\") || windows_drive {
        return true;
    }
    let mut depth = link_path.split('/').count() - 1;
    for component in target.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            _ => depth += 1,
        }
    }
    false
}

fn deliverable_task_path(task: &ResolvedTask) -> Option<&str> {
    if task.kind != TaskKind::Deliverable {
        return None;
    }
    task.task_path.as_deref()
}

/// The task's own control surface: its README, its manifest, and its ignore
/// rules. Every other path inside the task directory is content the task
/// produced.
fn is_housekeeping_name(name: &str) -> bool {
    name == "README.md"
        || name == TASK_MANIFEST_NAME
        || name == ".gitignore"
        || name == crate::archive_migration::RECEIPT_NAME
        || name == crate::archive_adoption::LEGACY_RECORD
}

fn is_markdown(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

fn inside(task_path: &str, path: &str) -> bool {
    path.strip_prefix(task_path)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether a changed path is content the task itself produced. Only the task's
/// own directory counts: a user-authorized additional scope belongs to the
/// request that authorized it, not to the task's record. A storage pointer or
/// placement record stands in for the boundary it addresses, so routing a
/// result to S3 does not make it invisible here — otherwise the guard would be
/// strongest for a small CSV and absent for the expensive dataset it exists to
/// protect.
fn is_task_content(task_path: &str, path: &str) -> bool {
    if !inside(task_path, path) {
        return false;
    }
    let boundary = path
        .strip_suffix(PLACEMENT_SUFFIX)
        .or_else(|| storage_metadata::boundary_path(path))
        .unwrap_or(path);
    let name = boundary.rsplit('/').next().unwrap_or(boundary);
    !name.is_empty() && !is_housekeeping_name(name)
}

/// The task's own documentation in the projected tree, and every task path that
/// projection still tracks. The documentation is every tracked Markdown file
/// inside the task directory, except a README that is still the creation
/// scaffold. The product does not prescribe which files hold the record, only
/// that the task has one.
struct TaskProjection {
    documentation: Vec<String>,
    tracked: BTreeSet<String>,
    /// Staged blob of each S3 metadata file the projection tracks.
    metadata_blobs: BTreeMap<String, String>,
}

impl TaskProjection {
    fn resolve(repo: &GitRepo, index: &Path, task_path: &str) -> Result<Self> {
        let listed = repo.staged_entries(Some(index), &[task_path.to_owned()])?;
        let scaffold_readme = format!("{task_path}/README.md");
        let mut projection = Self {
            documentation: Vec::new(),
            tracked: BTreeSet::new(),
            metadata_blobs: BTreeMap::new(),
        };
        for entry in listed {
            let path = entry.path_lossy();
            projection.tracked.insert(path.clone());
            if storage_metadata::is_pointer(&path) {
                projection
                    .metadata_blobs
                    .insert(path.clone(), entry.oid.clone());
            }
            if !is_markdown(&path) {
                continue;
            }
            if path == scaffold_readme {
                let content = repo.blob_text(&entry.oid)?;
                if is_scaffold_readme(&content) {
                    continue;
                }
            }
            projection.documentation.push(path);
        }
        Ok(projection)
    }
}

/// Whether a README is still exactly what `task create` wrote. Only the fixed
/// directory map is compared, plus the shape of the heading and purpose line
/// the command interpolated. The title and purpose live in a tracked manifest
/// the agent may edit, so comparing against a rendering of them would let one
/// unrelated manifest edit silently retire the guard for that task.
fn is_scaffold_readme(content: &str) -> bool {
    let Some(prelude) = content.strip_suffix(&task_readme_directory_map()) else {
        return false;
    };
    let mut lines = prelude.split('\n');
    let (Some(heading), Some(""), Some(purpose), Some(""), Some(""), None) = (
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
    ) else {
        return false;
    };
    heading.starts_with("# ") && !purpose.is_empty()
}

/// Whether this publication adds or changes content inside the task directory.
/// A path the projection no longer tracks is a deletion: a publication that
/// only retires content cannot be an undocumented addition, so it is not judged
/// here. Content on its way to S3 is counted from the placement decision,
/// because its payload never reaches the private index.
fn publishes_task_content(
    task_path: &str,
    paths: &[String],
    automatic_s3: &[String],
    tracked: &BTreeSet<String>,
) -> bool {
    automatic_s3
        .iter()
        .any(|path| is_task_content(task_path, path))
        || paths
            .iter()
            .any(|path| is_task_content(task_path, path) && tracked.contains(path.as_str()))
}

/// Changed paths the projection still tracks that retire content rather than
/// publish it, so that a task that documents nothing can still carry out a
/// cleanup the user chose, which a cloud-usage limit may leave as the only
/// publication allowed:
///
/// - the placement record of a local-only boundary whose previously published
///   payload or S3 metadata this publication takes out of Git, which is what
///   `untrack` of published content writes (see [`retires_published_payload`]),
///   and, while the task waits for the user's cloud-usage decision, the record
///   of any local-only boundary;
/// - S3 metadata rewritten to name only content its published version already
///   names, which is what removing files from a directory boundary in S3
///   leaves once the storage engine commits the boundary.
fn retiring_paths(
    repo: &GitRepo,
    base_oid: &str,
    task_path: &str,
    paths: &[String],
    projection: &TaskProjection,
    policy: &PrivateIndexPolicy<'_>,
) -> Result<BTreeSet<String>> {
    let removed = paths
        .iter()
        .filter(|path| !projection.tracked.contains(path.as_str()))
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mut retiring = BTreeSet::new();
    let mut rewritten = Vec::new();
    for path in paths.iter().filter(|path| {
        is_task_content(task_path, path) && projection.tracked.contains(path.as_str())
    }) {
        if let Some(boundary) = path.strip_suffix(PLACEMENT_SUFFIX) {
            let published = published_history_path(
                boundary,
                policy.task.task_path.as_deref(),
                policy.published_task_path,
            );
            if policy.local_only.contains(boundary)
                && (!policy.withheld_records_are_content
                    || retires_published_payload(boundary, &published, &removed))
            {
                retiring.insert(path.clone());
            }
        } else if let Some(blob) = projection.metadata_blobs.get(path) {
            rewritten.push((path.clone(), blob.clone()));
        }
    }
    if rewritten.is_empty() {
        return Ok(retiring);
    }
    let names = rewritten
        .iter()
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    let published = blobs_at(repo, base_oid, &names)?;
    let pairs = rewritten
        .into_iter()
        .filter_map(|(path, staged)| {
            let old = published.get(&path)?.clone()?;
            Some((path, old, staged))
        })
        .collect::<Vec<_>>();
    let oids = pairs
        .iter()
        .flat_map(|(_, old, staged)| [old.clone(), staged.clone()])
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut contents = BTreeMap::new();
    read_blobs(repo, &oids, |oid, content| {
        contents.insert(oid.to_owned(), content.to_vec());
        Ok(())
    })?;
    for (path, old, staged) in pairs {
        let (Some(old), Some(staged)) = (contents.get(&old), contents.get(&staged)) else {
            continue;
        };
        if retires_content_only(repo, policy.config, &path, old, staged) {
            retiring.insert(path);
        }
    }
    Ok(retiring)
}

/// Whether the `removed` paths take a local-only boundary's previously
/// published payload or S3 metadata out of Git, at its current path or, for a
/// renamed task, at the path it was `published` under. That removal is what
/// the boundary's placement record stands for. A result kept local before it
/// was ever published retires nothing: its record is the only durable trace of
/// it, so the record stays content the task has to document, unless the task
/// waits for the user's cloud-usage decision.
fn retires_published_payload(boundary: &str, published: &str, removed: &[&str]) -> bool {
    removed.iter().any(|path| {
        [boundary, published].into_iter().any(|candidate| {
            *path == candidate
                || inside(candidate, path)
                || storage_metadata::boundary_path(path) == Some(candidate)
        })
    })
}

/// Whether a changed path is the placement record that keeps a local-only
/// boundary's payload on this machine.
fn records_local_retention(path: &str, local_only: &BTreeSet<String>) -> bool {
    path.strip_suffix(PLACEMENT_SUFFIX)
        .is_some_and(|boundary| local_only.contains(boundary))
}

/// Judges the documentation guard on the S3 metadata that `publish` has just
/// committed, before anything is uploaded. The preview asked the storage
/// engine about uncommitted output changes, but a background writer may change
/// a boundary's outputs between that answer and the commit; judging only the
/// final index would upload such content and then refuse it. Metadata the
/// engine did not commit is what the preflight already judged, so a
/// publication that committed none inside the task directory builds no index.
fn check_committed_documentation(
    repo: &GitRepo,
    state_dir: &Path,
    base_oid: &str,
    scopes: &[String],
    s3: &storage_metadata::StorageReport,
    policy: &PrivateIndexPolicy<'_>,
) -> Result<()> {
    let Some(task_path) = deliverable_task_path(policy.task) else {
        return Ok(());
    };
    if !s3
        .committed
        .iter()
        .any(|pointer| is_task_content(task_path, pointer))
    {
        return Ok(());
    }
    let index = state_dir.join("committed-index");
    if index.exists() {
        fs::remove_file(&index).at(&index)?;
    }
    repo.run_with_index(&index, ["read-tree", base_oid], None, true)?;
    remove_output_paths_from_index(repo, &index, policy.local_only.iter())?;
    stage_scopes(repo, policy.config, base_oid, &index, scopes)?;
    remove_stored_outputs_from_index(repo, &index, &s3.outputs)?;
    remove_output_paths_from_index(repo, &index, policy.local_only.iter())?;
    let paths = changed_paths(repo, &index, base_oid)?;
    check_task_documentation(repo, &index, base_oid, &paths, policy)
}

fn read_metadata(repo: &GitRepo, pointers: &[String]) -> Result<Vec<(String, Vec<u8>)>> {
    pointers
        .iter()
        .map(|pointer| {
            let path = resolved_under(&repo.root, pointer);
            Ok((pointer.clone(), fs::read(&path).at(&path)?))
        })
        .collect()
}

/// Writes back the content that each `committed` metadata file had before the
/// storage engine committed it.
fn restore_metadata(
    repo: &GitRepo,
    original: &[(String, Vec<u8>)],
    committed: &[String],
) -> Result<()> {
    let _write = crate::git::WorkTreeWrite::start();
    for (pointer, content) in original
        .iter()
        .filter(|(pointer, _)| committed.contains(pointer))
    {
        let path = resolved_under(&repo.root, pointer);
        if fs::read(&path).at(&path)? != *content {
            storage::atomic_write_bytes(&path, content)?;
        }
    }
    Ok(())
}

/// The S3 metadata inside the task directory that `publish` would rewrite
/// when it commits: a dirty pointer whose outputs the storage engine reports
/// files added to, changed in, removed from, or renamed in. A pointer that is
/// dirty only because its objects are missing from the local cache is
/// committed back to the same metadata, and a file the engine cannot compare
/// because its directory's manifest is missing changes nothing on its own.
fn pending_metadata_rewrites(
    repo: &GitRepo,
    s3: &storage_metadata::StorageReport,
    task_path: &str,
) -> Result<Vec<String>> {
    let dirty = s3
        .dirty_files
        .iter()
        .filter(|pointer| is_task_content(task_path, pointer))
        .collect::<Vec<_>>();
    if dirty.is_empty() {
        return Ok(Vec::new());
    }
    let outputs = dirty
        .iter()
        .flat_map(|pointer| s3.outputs.get(pointer.as_str()).into_iter().flatten())
        .cloned()
        .collect::<Vec<_>>();
    let status = storage_metadata::data_status(repo, &outputs)?;
    let changes = &status.uncommitted;
    let rows = changes
        .added
        .iter()
        .chain(&changes.modified)
        .chain(&changes.deleted)
        .chain(
            changes
                .renamed
                .iter()
                .flat_map(|rename| [&rename.old, &rename.new]),
        )
        .collect::<Vec<_>>();
    Ok(dirty
        .into_iter()
        .filter(|pointer| {
            s3.outputs.get(pointer.as_str()).is_some_and(|outputs| {
                outputs.iter().any(|output| {
                    rows.iter().any(|row| {
                        row.strip_prefix(output.as_str())
                            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                    })
                })
            })
        })
        .cloned()
        .collect())
}

/// Whether the storage engine reports content added or changed, rather than
/// only removed, inside the outputs of these S3 boundaries. Staged metadata
/// shows such a change only once `publish` has committed it, after placement
/// and just before the upload, so the preview asks the engine and the guard is
/// decided where `plan` decides it.
fn uncommitted_content(repo: &GitRepo, config: &Config, pointers: &[String]) -> Result<bool> {
    if pointers.is_empty() {
        return Ok(false);
    }
    storage_metadata::ensure_ready(repo, config)?;
    let outputs = pointers
        .iter()
        .filter_map(|pointer| storage_metadata::boundary_path(pointer))
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    Ok(adds_uncommitted_content(&storage_metadata::data_status(
        repo, &outputs,
    )?))
}

/// Directory rows are skipped: the engine reports a directory boundary as
/// modified when a file inside it is only removed. A file the engine reports
/// as unknown sits in a directory whose recorded listing it cannot load, so it
/// cannot be compared on its own. It counts only when that directory's
/// aggregate changed: an unchanged aggregate proves every file unchanged, while
/// a changed one may hide an addition.
fn adds_uncommitted_content(status: &DataStatus) -> bool {
    let changes = &status.uncommitted;
    let changed_directories = changes
        .modified
        .iter()
        .filter(|path| path.ends_with('/'))
        .collect::<Vec<_>>();
    changes
        .added
        .iter()
        .chain(&changes.modified)
        .chain(changes.renamed.iter().map(|rename| &rename.new))
        .any(|path| !path.ends_with('/'))
        || changes.unknown.iter().any(|path| {
            changed_directories
                .iter()
                .any(|directory| path.starts_with(directory.as_str()))
        })
}

/// Whether this publication changes content inside the task directory in any
/// direction, including retiring it. Retiring a result is a decision worth
/// recording, so the advisory warning counts it; the refusal does not.
fn changes_task_content(task_path: &str, paths: &[String], automatic_s3: &[String]) -> bool {
    paths
        .iter()
        .chain(automatic_s3.iter())
        .any(|path| is_task_content(task_path, path))
}

fn removes_task_documentation(
    task_path: &str,
    paths: &[String],
    tracked: &BTreeSet<String>,
) -> bool {
    paths.iter().any(|path| {
        inside(task_path, path) && is_markdown(path) && !tracked.contains(path.as_str())
    })
}

fn check_task_documentation(
    repo: &GitRepo,
    index: &Path,
    base_oid: &str,
    paths: &[String],
    policy: &PrivateIndexPolicy<'_>,
) -> Result<()> {
    let Some(task_path) = deliverable_task_path(policy.task) else {
        return Ok(());
    };
    let uncommitted = policy
        .uncommitted
        .iter()
        .filter(|pointer| is_task_content(task_path, pointer))
        .cloned()
        .collect::<Vec<_>>();
    // A transaction that touches nothing inside the task directory, and holds
    // no S3 boundary there whose outputs may have changed, cannot fail this
    // check, so it does not pay for the projection listing either.
    if uncommitted.is_empty() && !changes_task_content(task_path, paths, policy.automatic_s3) {
        return Ok(());
    }
    let projection = TaskProjection::resolve(repo, index, task_path)?;
    if !projection.documentation.is_empty() {
        return Ok(());
    }
    let retiring = retiring_paths(repo, base_oid, task_path, paths, &projection, policy)?;
    let published = paths
        .iter()
        .filter(|path| !retiring.contains(path.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    // The engine is asked last: only a task that documents nothing and
    // publishes nothing else pays for it.
    if !publishes_task_content(
        task_path,
        &published,
        policy.automatic_s3,
        &projection.tracked,
    ) && !uncommitted_content(repo, policy.config, &uncommitted)?
    {
        return Ok(());
    }
    if removes_task_documentation(task_path, paths, &projection.tracked) {
        return Err(Error::message(format!(
            "deliverable task {task_path:?} removes the last of its own documentation while publishing content; a published record is durable, so edit it instead of deleting it, or keep another Markdown file recording this task's decisions, process, tools, and hard-to-reproduce results inside {task_path:?}"
        )));
    }
    Err(Error::message(format!(
        "deliverable task {task_path:?} publishes content but documents nothing; record this task's decisions, process, tools, and hard-to-reproduce results in Markdown files of your choosing inside {task_path:?}, then list them in its README directory map"
    )))
}

fn documentation_warning(
    task_path: &str,
    documentation: &[String],
    paths: &[String],
    automatic_s3: &[String],
) -> Option<TransactionWarning> {
    if !changes_task_content(task_path, paths, automatic_s3) {
        return None;
    }
    if paths
        .iter()
        .any(|path| documentation.iter().any(|entry| entry == path))
    {
        return None;
    }
    Some(TransactionWarning {
        code: "task-record-unchanged".to_owned(),
        message: format!(
            "this publication changes task content but none of the task documentation in {task_path}; record the decision, tool, process step, or hard-to-reproduce result when the work produced one, and ignore this warning otherwise"
        ),
    })
}

/// While a task is over its cloud-usage limit, a publication is allowed only
/// when it adds no content, so the record the warning asks for would turn the
/// cleanup the user chose into growth the limit refuses. The warning then says
/// where the record goes instead of inviting that refusal.
fn defer_record_past_the_limit(
    mut warning: TransactionWarning,
    usage: &CloudUsageReport,
) -> TransactionWarning {
    if usage.approval_required() && usage.cleanup_only {
        warning.message.push_str(
            "; while the task is over its cloud-usage limit this publication is allowed only because it adds no content, so publish it as it is and record the decision in the first publication the limit allows",
        );
    }
    warning
}

/// The new content this publication adds inside the task directory, as a file
/// count and a byte total.
///
/// Content routed to S3 is counted from the placement decision and measured on
/// disk, because its payload never reaches the private index; the guard would
/// otherwise be loudest for a directory of small notes and silent for the
/// dataset beside them. An explicitly selected boundary appears as its pointer
/// and counts as one file: that placement was already a deliberate decision,
/// which is exactly what this warning asks for.
///
/// An automatically placed boundary is counted from the decision alone. By the
/// time `publish` reaches this point the pointer it writes is staged too, so
/// counting both would make `publish` report more content than the `plan` that
/// preceded it for a task nothing had touched in between.
fn bulk_publication_volume(
    repo: &GitRepo,
    index: &Path,
    base_oid: &str,
    task_path: &str,
    automatic_s3: &[String],
) -> Result<(u64, u64)> {
    let added = added_paths(repo, index, base_oid)?;
    let automatic_metadata: BTreeSet<String> = automatic_s3
        .iter()
        .flat_map(|path| {
            [
                storage_metadata::pointer_path(path),
                format!("{path}{PLACEMENT_SUFFIX}"),
            ]
        })
        .collect();
    let mut files = 0;
    let mut bytes = 0;
    for path in added
        .iter()
        .filter(|path| !automatic_metadata.contains(path.as_str()))
        .chain(automatic_s3.iter())
        .filter(|path| is_task_content(task_path, path))
    {
        files += 1;
        let absolute = resolved_under(&repo.root, path);
        // A staged path always exists, and an automatic S3 candidate was just
        // measured; a path that disappeared under a concurrent edit simply adds
        // nothing to the total rather than failing an advisory count.
        if let Ok(metadata) = fs::symlink_metadata(&absolute)
            && metadata.is_file()
            && !metadata.file_type().is_symlink()
        {
            bytes += metadata.len();
        }
    }
    Ok((files, bytes))
}

fn bulk_publication_warning(files: u64, bytes: u64) -> Option<TransactionWarning> {
    if files <= BULK_PUBLICATION_FILES && bytes <= BULK_PUBLICATION_BYTES {
        return None;
    }
    Some(TransactionWarning {
        code: "bulk-publication".to_owned(),
        message: format!(
            "this publication adds {files} new files and {bytes} bytes of new content inside the task directory, above the {BULK_PUBLICATION_FILES} file or {BULK_PUBLICATION_MIB} MiB ({BULK_PUBLICATION_BYTES} bytes) threshold; confirm that they are retained inputs, tools, evidence, or deliverables, and otherwise ignore the regenerable ones with the narrowest rule or keep bulk content on this machine with `workspace-mgr untrack`, then re-plan; this is a check rather than a refusal, so ignore it when the content is genuinely retained"
        ),
    })
}

/// The paths this publication adds, as opposed to the ones it edits, moves, or
/// retires. The bulk check is about content arriving in the task, so an edit to
/// a file the task already published is not part of it, and neither is the same
/// file under a new path: `workspace-mgr task rename` moves every published
/// file at once, which would otherwise read as the largest arrival the task
/// ever made.
fn added_paths(repo: &GitRepo, index: &Path, base: &str) -> Result<Vec<String>> {
    let output = repo.run_with_index(
        index,
        [
            "diff",
            "--cached",
            "--name-only",
            "--find-renames",
            "--diff-filter=A",
            "-z",
            base,
            "--",
        ],
        None,
        true,
    )?;
    Ok(output
        .stdout
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

fn check_large_files(
    repo: &GitRepo,
    scopes: &[String],
    base_oid: &str,
    policy: &PrivateIndexPolicy<'_>,
) -> Result<()> {
    let history = storage::history_for_oid(repo, policy.config, scopes, base_oid)?;
    let mut candidates = Vec::new();
    for relative in repo.visible_paths(scopes)? {
        if relative.ends_with(&format!("/{}", crate::archive_migration::RECEIPT_NAME))
            || relative.ends_with(&format!("/{}", crate::archive_adoption::LEGACY_RECORD))
        {
            continue;
        }
        if storage::is_local(repo, &relative)? {
            continue;
        }
        let absolute = resolved_under(&repo.root, &relative);
        let metadata = fs::symlink_metadata(&absolute).at(&absolute)?;
        if !metadata.is_file()
            || metadata.file_type().is_symlink()
            || metadata.len() <= policy.large_file_threshold
        {
            continue;
        }
        if policy.automatic_s3.contains(&relative) {
            continue;
        }
        if storage::explicit_target(repo, &relative)? == Some(crate::config::StorageTarget::Git) {
            continue;
        }
        let history_path = history.object_path(&relative);
        candidates.push((relative, history_path));
    }
    let history_paths = candidates
        .iter()
        .map(|(_, history_path)| history_path.clone())
        .collect::<Vec<_>>();
    let existing = repo.existing_paths(base_oid, &history_paths)?;
    for (relative, history_path) in candidates {
        if existing.contains(&history_path) {
            continue;
        }
        return Err(Error::message(format!(
            "retained file {relative:?} is larger than {} bytes and has no valid placement; run `workspace-mgr storage set {relative} --to git|s3 --reason <reason>`",
            policy.large_file_threshold
        )));
    }
    Ok(())
}

/// How many ignored paths a report lists beside the exact `ignored_entries`
/// count. `git status --ignored` collapses an ignored directory to one entry,
/// but a pattern rule such as `*.log` yields one entry per file, and the report
/// is emitted at every plan and publication. The list stays a sample the agent
/// can read; the count stays complete.
const REPORTED_IGNORED_PATHS: usize = 50;

/// Every path inside the scopes that Git ignores. An ignored directory arrives
/// collapsed to one entry, which is what keeps this from descending into a tree
/// the checkout may not even be able to read.
fn ignored_paths(repo: &GitRepo, index: &Path, scopes: &[String]) -> Result<Vec<String>> {
    let mut args = vec![
        "status".to_owned(),
        "--ignored".to_owned(),
        "--short".to_owned(),
        "-z".to_owned(),
        "--untracked-files=normal".to_owned(),
        "--".to_owned(),
    ];
    args.extend(scopes.iter().cloned());
    let mut paths: Vec<String> = repo
        .run_with_index(index, args, None, true)?
        .stdout
        .split('\0')
        .filter_map(|entry| entry.strip_prefix("!! "))
        .map(ToOwned::to_owned)
        .collect();
    paths.sort();
    Ok(paths)
}

fn count_ignored(repo: &GitRepo, index: &Path, scopes: &[String]) -> Result<(usize, Vec<String>)> {
    Ok(summarize_ignored(ignored_paths(repo, index, scopes)?))
}

fn summarize_ignored(mut paths: Vec<String>) -> (usize, Vec<String>) {
    let entries = paths.len();
    paths.truncate(REPORTED_IGNORED_PATHS);
    (entries, paths)
}

/// How many machine-local ignore rules a refusal names before it counts the
/// rest. One untracked rule can hide a whole tree, so the message lists enough
/// to diagnose the cause and then stops.
const REPORTED_UNTRACKED_IGNORE_SOURCES: usize = 5;

/// One decided ignore rule as `git check-ignore -v` reports it: the file the
/// rule lives in, the pattern, and the path it hid. The line number is
/// dropped, because the fix is to move the rule, not to edit that line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IgnoreRule {
    source: String,
    pattern: String,
    path: String,
}

/// The rules this publication does not carry: the user's global excludes,
/// `.git/info/exclude`, or an ignore file whose matching bytes are not in the
/// projected publication. Git resolves the deepest matching ignore file first
/// and only then falls back to `.git/info/exclude` and the global excludes, so
/// a repository or task rule that also matches is the reported source and the
/// common case never reaches here.
fn machine_local_ignores<'a>(
    rules: &'a [IgnoreRule],
    carried: &BTreeSet<String>,
) -> Vec<&'a IgnoreRule> {
    rules
        .iter()
        // A negated pattern decides that the path is not ignored at all, so it
        // hides nothing and names no rule to move.
        .filter(|rule| !rule.pattern.starts_with('!'))
        .filter(|rule| !is_product_ignore_rule(rule))
        .filter(|rule| !carried.contains(&rule.source))
        .collect()
}

/// A rule the product itself writes into the root ignore file. `manage`
/// regenerates that file in every clone from the installed CLI, so such a rule
/// is carried wherever the product is, including in the window between `manage`
/// and the publication of the generated file. Without this, the first plan of
/// every freshly initialized repository would be refused over a stray
/// `.DS_Store` hidden by the product's own wildcard, and the remedies the
/// refusal offers would all regenerate the same unpublished file.
fn is_product_ignore_rule(rule: &IgnoreRule) -> bool {
    rule.source == ROOT_IGNORE_NAME && product_ignore_rules().any(|product| product == rule.pattern)
}

fn untracked_ignore_message(rules: &[&IgnoreRule], destination: &str) -> String {
    let listed = rules
        .iter()
        .take(REPORTED_UNTRACKED_IGNORE_SOURCES)
        .map(|rule| {
            format!(
                "{:?} by rule {:?} in {:?}",
                rule.path, rule.pattern, rule.source
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let remaining = rules
        .len()
        .saturating_sub(REPORTED_UNTRACKED_IGNORE_SOURCES);
    let more = if remaining == 0 {
        String::new()
    } else {
        format!(", and {remaining} more")
    };
    format!(
        "this task's scopes hold content that only an ignore rule this publication does not carry hides, so the rule keeps it out of every other clone and out of review: {listed}{more}; put the rule in {destination}, which stays inside this task's write boundary and reaches review with the task, or let the content be published when the task retains it; a rule the whole repository needs belongs in `{REPOSITORY_IGNORE_MODULE}`, which `workspace-mgr manage` imports into the root `{ROOT_IGNORE_NAME}`, but both are shared root paths whose change needs the user's explicit authorization and counts only once it is published on the shared branch"
    )
}

/// Where a refusal tells this task to put an ignore rule it must keep. A
/// deliverable owns one directory; an infrastructure task owns only the paths
/// its manifest declares.
fn ignore_rule_destination(task: &ResolvedTask) -> String {
    match deliverable_task_path(task) {
        Some(task_path) => format!("`{task_path}/.gitignore`"),
        None => "the `.gitignore` of a declared scope".to_owned(),
    }
}

/// Refuses content that Git hides because of a rule this publication does not
/// carry. Such a rule is invisible to every other clone and to review, so the
/// file it hides is in neither of the two states a task's content may be in:
/// selected for publication, or ignored by a rule the repository carries.
///
/// Returns the ignored listing it produced, so the report does not pay for a
/// second walk of the same scopes when nothing between the two points can have
/// changed it.
///
/// Resolution is batched: one ignore listing, one rule resolution over all of
/// its paths, one expansion of the directories that resolution could not
/// explain, and one carried-source listing.
fn check_untracked_ignore_sources(
    repo: &GitRepo,
    index: &Path,
    scopes: &[String],
    task: &ResolvedTask,
) -> Result<Vec<String>> {
    let ignored = ignored_paths(repo, index, scopes)?;
    if ignored.is_empty() {
        return Ok(ignored);
    }
    let mut rules = resolve_ignore_rules(repo, &ignored)?;
    // `git status --ignored` collapses a directory whose every entry is ignored
    // into the directory itself, and a file-level rule such as `*.log` does not
    // match that directory, so the entry arrives with no rule at all — which is
    // exactly the shape this refusal exists for: a `results/` or `logs/` tree
    // of by-products hidden by one personal rule. A directory that a negated
    // rule re-includes is such an entry too. Only those directories are
    // expanded, and `--ignored=matching` leaves a directory that a directory
    // rule already covers collapsed, so a wholesale-ignored tree is still never
    // walked.
    let undecided = unhidden(&ignored, &rules);
    let (directories, others): (Vec<String>, Vec<String>) =
        undecided.into_iter().partition(|path| path.ends_with('/'));
    refuse_unexplained(&others)?;
    if !directories.is_empty() {
        let expanded = matching_ignored_paths(repo, index, &directories)?;
        if !expanded.is_empty() {
            let found = resolve_ignore_rules(repo, &expanded)?;
            refuse_unexplained(&unhidden(&expanded, &found))?;
            rules.extend(found);
        }
    }
    let carried = carried_ignore_sources(repo, index, &rules)?;
    let machine_local = machine_local_ignores(&rules, &carried);
    if machine_local.is_empty() {
        return Ok(ignored);
    }
    Err(Error::message(untracked_ignore_message(
        &machine_local,
        &ignore_rule_destination(task),
    )))
}

/// The paths among `listed` that no rule of `rules` hides: none decides them,
/// or a negated one does.
fn unhidden(listed: &[String], rules: &[IgnoreRule]) -> Vec<String> {
    let hidden: BTreeSet<&str> = rules
        .iter()
        .filter(|rule| !rule.pattern.starts_with('!'))
        .map(|rule| rule.path.as_str())
        .collect();
    listed
        .iter()
        .filter(|path| !hidden.contains(path.as_str()))
        .cloned()
        .collect()
}

/// Refuses paths that Git lists as ignored where no rule the program reads
/// hides them. The listing comes from Git and the rules are read in the
/// process; where they part, the check would otherwise let pass what it
/// cannot explain. An edit of an ignore file between the two can part them
/// as well, and then a second attempt passes.
fn refuse_unexplained(paths: &[String]) -> Result<()> {
    let Some(first) = paths.first() else {
        return Ok(());
    };
    let more = match paths.len() {
        1 => String::new(),
        count => format!(" and {} more", count - 1),
    };
    Err(Error::message(format!(
        "Git lists {first:?}{more} as ignored, but workspace-mgr finds no ignore rule that hides it, so it cannot tell whether a rule this publication does not carry hides it; if an ignore file changed meanwhile, retry, otherwise report the ignore files on the way to that path"
    )))
}

/// The rule that decides each of these paths, for the paths a rule decides,
/// resolved in one query for the whole listing. A listing no rule decides
/// gives none, which a concurrent edit can produce between the two commands.
fn resolve_ignore_rules(repo: &GitRepo, paths: &[String]) -> Result<Vec<IgnoreRule>> {
    let queried: Vec<&[u8]> = paths.iter().map(String::as_bytes).collect();
    let decided = repo.ignore_rules(
        &queried,
        "cannot resolve the Git ignore rules for this task",
    )?;
    Ok(paths
        .iter()
        .zip(decided)
        .filter_map(|(path, rule)| {
            let rule = rule?;
            Some(IgnoreRule {
                source: String::from_utf8_lossy(&rule.source).into_owned(),
                pattern: String::from_utf8_lossy(&rule.pattern).into_owned(),
                path: path.clone(),
            })
        })
        .collect())
}

/// The individual entries hidden inside directories the collapsed listing could
/// not explain. `--ignored=matching` reports only paths that a pattern matches,
/// so every entry it returns is one `check-ignore` can decide.
fn matching_ignored_paths(
    repo: &GitRepo,
    index: &Path,
    directories: &[String],
) -> Result<Vec<String>> {
    let literal: Vec<String> = directories
        .iter()
        .map(|path| format!(":(literal){}", path.trim_end_matches('/')))
        .collect();
    let mut paths = BTreeSet::new();
    for batch in pathspec_batches(&literal) {
        let mut args = vec![
            "status".to_owned(),
            "--ignored=matching".to_owned(),
            "--short".to_owned(),
            "-z".to_owned(),
            "--untracked-files=all".to_owned(),
            "--".to_owned(),
        ];
        args.extend(batch.iter().cloned());
        paths.extend(
            repo.run_with_index(index, args, None, true)?
                .stdout
                .split('\0')
                .filter_map(|entry| entry.strip_prefix("!! "))
                .map(ToOwned::to_owned),
        );
    }
    Ok(paths.into_iter().collect())
}

/// The ignore files among these rules whose rules this publication carries.
///
/// Being a path in the projected index is not enough. `git check-ignore`
/// resolves against the work tree, so a rule written into a tracked ignore file
/// and never staged decides here while reaching no other clone — which is how
/// the remedy for this very refusal could otherwise silence it without
/// publishing anything. The publication carries a source only when its
/// work-tree bytes are the bytes the projected index holds for that path, which
/// is true of a task's own `.gitignore` because the scopes are staged from the
/// work tree, and false of a local edit to a shared root file.
///
/// A source outside the work tree — the global excludes file, or anything below
/// `.git` — can never be carried, so it is never asked about.
fn carried_ignore_sources(
    repo: &GitRepo,
    index: &Path,
    rules: &[IgnoreRule],
) -> Result<BTreeSet<String>> {
    let mut candidates = BTreeSet::new();
    for rule in rules {
        if Path::new(&rule.source).is_absolute() || rule.source.starts_with(".git/") {
            continue;
        }
        candidates.insert(format!(":(literal){}", rule.source));
    }
    if candidates.is_empty() {
        return Ok(BTreeSet::new());
    }
    let candidates: Vec<String> = candidates.into_iter().collect();
    let mut carried = repo
        .staged_paths(Some(index), &candidates)?
        .iter()
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect::<BTreeSet<_>>();
    for batch in pathspec_batches(&candidates) {
        // `status` refreshes the index against the work tree, so the
        // work-tree column is a content comparison rather than a stat one.
        let mut compare = vec![
            "status".to_owned(),
            "--porcelain".to_owned(),
            "-z".to_owned(),
            "--untracked-files=no".to_owned(),
            "--no-renames".to_owned(),
            "--".to_owned(),
        ];
        compare.extend(batch.iter().cloned());
        for entry in repo
            .run_with_index(index, compare, None, true)?
            .stdout
            .split('\0')
        {
            // `XY <path>`: X is this publication against the base tree, which
            // is the whole point of the publication; Y is the work tree against
            // this publication, which is what must be empty.
            let Some(path) = entry.get(3..) else { continue };
            if entry.as_bytes().get(1).is_some_and(|state| *state != b' ') {
                carried.remove(path);
            }
        }
    }
    Ok(carried)
}

fn build_commit_message(
    message: &str,
    task_id: &str,
    scopes: &[String],
    authorizations: &[AdditionalScope],
    requirement_trailer: Option<String>,
    approval: Option<&CloudUsageApproval>,
) -> String {
    let mut lines = vec![
        message.to_owned(),
        String::new(),
        format!("Workspace-Task: {task_id}"),
        format!("Workspace-Scope: {}", scopes.join(", ")),
    ];
    for authorization in authorizations {
        lines.push(format!(
            "Scope-Authorization: {} -- {}",
            authorization.path, authorization.reason
        ));
    }
    lines.extend(requirement_trailer);
    lines.extend(approval.map(crate::cloud_usage::approval_trailer));
    lines.join("\n") + "\n"
}

/// What the requirement reconciliation compares a publication with.
struct RequirementInputs<'a> {
    /// The fetched task-branch tip, or the fetched base tip for a first
    /// publication; every private index starts from it.
    base_oid: &'a str,
    remote_base_oid: &'a str,
    remote_base_minimum: Option<&'a Version>,
    /// `.workspace-mgr.toml` lies inside the publication's user-authorized
    /// scopes, so its staged content is the user's.
    config_in_scope: bool,
    /// The repository path of this task's own manifest, which only a
    /// deliverable publishes.
    own_manifest: Option<&'a str>,
    installed: &'a Version,
}

/// Reconciles `minimum_cli_version` in a private publication index with the
/// task manifests the index holds.
///
/// Outside the publication's scopes the declaration belongs to
/// workspace-mgr while the task branch's configuration is exactly what
/// workspace-mgr wrote there: the configuration at the branch's fork point
/// with the base branch, or that configuration rendered canonically with the
/// branch's declaration. The index then receives the fork point's
/// configuration exactly when the branch never changed it and no manifest
/// needs more than the fork point declares. When a manifest needs more, it
/// receives the fork point's configuration rendered canonically with the
/// higher of the requirement and the fetched base branch's declaration. When
/// the branch raised the declaration earlier and no manifest needs more than
/// the fork point any more, it withdraws that raise, but never below the
/// fetched base branch's declaration. A branch that never needed a newer
/// release therefore never changes the configuration, a branch raised
/// earlier follows a base branch that was raised further, and no publication
/// lowers a declaration the base branch already carries.
///
/// Inside the scopes, or when the task branch carries any other change of
/// the configuration, the staged declaration is only ever raised, to the
/// highest of the requirement and the fetched base branch's declaration,
/// and never lowered.
///
/// The publication is refused when this build does not meet a declaration it
/// would raise. Only a declaration that differs from the task-branch tip's is
/// reported.
fn reconcile_repository_requirement(
    repo: &GitRepo,
    index: &Path,
    inputs: &RequirementInputs<'_>,
) -> Result<Option<RepositoryRequirement>> {
    let needs = manifest_requirement(repo, index, inputs.own_manifest)?;
    let staged = staged_config(repo, index)?;
    if !inputs.config_in_scope {
        let fork_config = fork_point_config(repo, inputs.base_oid, inputs.remote_base_oid)?;
        if managed_since_fork_point(repo, staged.as_ref(), fork_config.as_ref())? {
            return reconcile_from_fork_point(
                repo,
                index,
                inputs,
                staged.as_ref(),
                fork_config.as_ref(),
                &needs,
            );
        }
    }
    raise_staged_requirement(repo, index, inputs, staged.as_ref(), &needs)
}

fn reconcile_from_fork_point(
    repo: &GitRepo,
    index: &Path,
    inputs: &RequirementInputs<'_>,
    staged: Option<&IndexEntry>,
    fork_config: Option<&IndexEntry>,
    needs: &ManifestNeeds,
) -> Result<Option<RepositoryRequirement>> {
    let previous = match staged {
        Some(entry) => declared_minimum_cli_version(&repo.blob_text(&entry.oid)?),
        None => None,
    };
    let fork = match fork_config {
        Some(entry) => Some((entry, repo.blob_text(&entry.oid)?)),
        None => None,
    };
    let fork_declared = fork
        .as_ref()
        .and_then(|(_, raw)| declared_minimum_cli_version(raw));
    let trigger = needs.highest().filter(|(version, _)| {
        fork_declared
            .as_ref()
            .is_none_or(|declared| version.cmp_precedence(declared).is_gt())
    });
    let published = match (&trigger, &fork) {
        (Some((version, _)), Some((entry, raw))) => {
            let raised = highest(version, inputs.remote_base_minimum);
            require_publishable(inputs.installed, needs, &raised)?;
            let rendered = render_declaring(raw, &raised)?;
            stage_config_content(repo, index, &entry.mode, &rendered)?;
            Some(raised)
        }
        (Some((version, schema)), None) => {
            require_publishable(inputs.installed, needs, version)?;
            return Err(missing_configuration(version, *schema, needs));
        }
        (None, Some((entry, raw))) => {
            let untouched = staged.is_some_and(|staged| staged.oid == entry.oid);
            // A withdrawal never goes below the base branch's declaration,
            // so no merge of this branch, not even one that replays its
            // commits onto the base branch, lowers what the base branch
            // already requires.
            let floor = match (&fork_declared, inputs.remote_base_minimum) {
                (Some(fork), Some(base)) if base.cmp_precedence(fork).is_gt() => Some(base),
                (None, Some(base)) => Some(base),
                _ => None,
            };
            match floor {
                Some(floor) if !untouched => {
                    require_publishable(inputs.installed, &ManifestNeeds::default(), floor)?;
                    let rendered = render_declaring(raw, floor)?;
                    stage_config_content(repo, index, &entry.mode, &rendered)?;
                    Some(floor.clone())
                }
                _ => {
                    if staged
                        .is_none_or(|staged| staged.mode != entry.mode || staged.oid != entry.oid)
                    {
                        stage_config_entry(repo, index, &entry.mode, &entry.oid)?;
                    }
                    fork_declared
                }
            }
        }
        (None, None) => {
            if staged.is_some() {
                repo.run_with_index(
                    index,
                    ["update-index", "--force-remove", "--", CONFIG_NAME],
                    None,
                    true,
                )?;
            }
            None
        }
    };
    Ok(describe_requirement_change(previous, published, trigger))
}

/// Raises the staged declaration to the highest of what the manifests need
/// and the fetched base branch's declaration, keeping every other part of the
/// staged configuration and never lowering it.
fn raise_staged_requirement(
    repo: &GitRepo,
    index: &Path,
    inputs: &RequirementInputs<'_>,
    staged: Option<&IndexEntry>,
    needs: &ManifestNeeds,
) -> Result<Option<RepositoryRequirement>> {
    let required = needs.highest();
    let Some(entry) = staged else {
        if let Some((version, schema)) = &required {
            require_publishable(inputs.installed, needs, version)?;
            return Err(missing_configuration(version, *schema, needs));
        }
        return Ok(None);
    };
    if required.is_none() && inputs.remote_base_minimum.is_none() {
        return Ok(None);
    }
    if !entry.is_regular_file() {
        if required.is_none() {
            return Ok(None);
        }
        return Err(Error::message(format!(
            "{CONFIG_NAME} must be a regular file in the publication"
        )));
    }
    let raw = repo.blob_text(&entry.oid)?;
    let declared = declared_minimum_cli_version(&raw);
    let target = [
        required.as_ref().map(|(version, _)| version),
        inputs.remote_base_minimum,
    ]
    .into_iter()
    .flatten()
    .max_by(|left, right| left.cmp_precedence(right))
    .cloned();
    let Some(target) = target else {
        return Ok(None);
    };
    if declared
        .as_ref()
        .is_some_and(|declared| declared.cmp_precedence(&target).is_ge())
    {
        return Ok(None);
    }
    require_publishable(inputs.installed, needs, &target)?;
    let rendered = render_declaring(&raw, &target)?;
    stage_config_content(repo, index, &entry.mode, &rendered)?;
    // A configuration inside the task's scope may stage a lower declaration
    // than the branch already publishes; restoring it is not a change.
    if crate::config::minimum_cli_version_at(repo, inputs.base_oid)?
        .is_some_and(|published| published.cmp_precedence(&target).is_ge())
    {
        return Ok(None);
    }
    let raise = required
        .as_ref()
        .is_some_and(|(version, _)| target.cmp_precedence(version).is_le());
    Ok(Some(RepositoryRequirement {
        path: CONFIG_NAME.to_owned(),
        change: if raise {
            RequirementChange::Raise
        } else {
            RequirementChange::Follow
        },
        minimum_cli_version: Some(target.to_string()),
        previous_minimum_cli_version: declared.map(|version| version.to_string()),
        task_manifest_schema: required.and_then(|(_, schema)| schema),
    }))
}

/// Describes how the published declaration differs from `previous`, the
/// declaration staged before reconciliation.
fn describe_requirement_change(
    previous: Option<Version>,
    published: Option<Version>,
    trigger: Option<(Version, Option<u32>)>,
) -> Option<RepositoryRequirement> {
    let ordering = match (&previous, &published) {
        (None, None) => return None,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(previous), Some(published)) => published.cmp_precedence(previous),
    };
    let (change, task_manifest_schema) = match ordering {
        std::cmp::Ordering::Equal => return None,
        std::cmp::Ordering::Greater => {
            let raise = match (&trigger, &published) {
                (Some((required, _)), Some(published)) => {
                    published.cmp_precedence(required).is_le()
                }
                _ => false,
            };
            (
                if raise {
                    RequirementChange::Raise
                } else {
                    RequirementChange::Follow
                },
                trigger.and_then(|(_, schema)| schema),
            )
        }
        std::cmp::Ordering::Less => (RequirementChange::Withdraw, None),
    };
    Some(RepositoryRequirement {
        path: CONFIG_NAME.to_owned(),
        change,
        minimum_cli_version: published.map(|version| version.to_string()),
        previous_minimum_cli_version: previous.map(|version| version.to_string()),
        task_manifest_schema,
    })
}

/// Refuses to publish a declaration this build does not meet, because the
/// repository would then refuse the very build that raised it. The advice
/// depends on whose manifest and metadata need the newer release. Only schema
/// 3's own cloud-usage approval has the supported default-limit alternative;
/// completion provenance must be retained.
fn require_publishable(
    installed: &Version,
    needs: &ManifestNeeds,
    declaration: &Version,
) -> Result<()> {
    if let Some(path) = &needs.archived_git_lfs
        && !cli_version_satisfies(installed, &ARCHIVED_GIT_LFS_MINIMUM_CLI_VERSION)
    {
        return Err(Error::message(format!(
            "this build (workspace-mgr {installed}) cannot publish archived Git LFS pointer {path}; preserving its published LFS identity requires workspace-mgr {ARCHIVED_GIT_LFS_MINIMUM_CLI_VERSION} or newer; update workspace-mgr"
        )));
    }
    if let Some(storage) = &needs.native_storage {
        let required = &storage.version;
        if !cli_version_satisfies(installed, required) {
            return Err(Error::message(format!(
                "this build (workspace-mgr {installed}) cannot publish native storage manifest {} (schema {}); workspace-mgr {required} or newer is required",
                storage.path, storage.schema
            )));
        }
    }
    if let Some(path) = &needs.task_rename
        && !cli_version_satisfies(installed, &TASK_RENAME_STORAGE_MINIMUM_CLI_VERSION)
    {
        return Err(Error::message(format!(
            "this build (workspace-mgr {installed}) cannot publish task rename receipt {path}; preserving copied history with active destination publications requires workspace-mgr {TASK_RENAME_STORAGE_MINIMUM_CLI_VERSION} or newer; update workspace-mgr"
        )));
    }
    if let Some(path) = &needs.archive_protocol
        && !cli_version_satisfies(installed, &ARCHIVE_STORAGE_PROTOCOL_MINIMUM_CLI_VERSION)
    {
        return Err(Error::message(format!(
            "this build (workspace-mgr {installed}) cannot publish archive receipt {path}, because safe archive coordination and protected source retirement require workspace-mgr {ARCHIVE_STORAGE_PROTOCOL_MINIMUM_CLI_VERSION} or newer; update workspace-mgr"
        )));
    }
    if let Some(other) = &needs.others
        && !cli_version_satisfies(installed, &other.version)
    {
        if other.archived {
            return Err(Error::message(format!(
                "this build (workspace-mgr {installed}) cannot publish {}, another task's manifest in this publication, because reading its archived task manifest requires workspace-mgr {} or newer; update workspace-mgr. Tell the user both versions and ask before updating with `cargo install --locked workspace-mgr`.",
                other.path, other.version
            )));
        }
        return Err(Error::message(format!(
            "this build (workspace-mgr {installed}) cannot publish {}, another task's manifest in this publication, because its schema {} requires workspace-mgr {} or newer; update workspace-mgr. Tell the user both versions and ask before updating with `cargo install --locked workspace-mgr`.",
            other.path, other.schema, other.version
        )));
    }
    if let Some(own) = &needs.own
        && !cli_version_satisfies(installed, &own.version)
    {
        if own.archived {
            return Err(Error::message(format!(
                "this build (workspace-mgr {installed}) cannot publish {}, because reading its archived task manifest requires workspace-mgr {} or newer; update workspace-mgr. Tell the user both versions and ask before updating with `cargo install --locked workspace-mgr`.",
                own.path, own.version
            )));
        }
        let advice = if own.schema == 3 {
            "update workspace-mgr, or record the default limit to remove the approval. Tell the user both versions and ask before updating with `cargo install --locked workspace-mgr` or removing the approval."
        } else {
            "update workspace-mgr. Tell the user both versions and ask before updating with `cargo install --locked workspace-mgr`."
        };
        return Err(Error::message(format!(
            "this build (workspace-mgr {installed}) cannot publish task manifest schema {}, which requires workspace-mgr {} or newer; {advice}",
            own.schema, own.version
        )));
    }
    if !cli_version_satisfies(installed, declaration) {
        return Err(Error::message(format!(
            "this build (workspace-mgr {installed}) cannot publish `{}` {declaration}; update workspace-mgr. Tell the user both versions and ask before updating with `cargo install --locked workspace-mgr`.",
            crate::config::MINIMUM_CLI_VERSION_KEY
        )));
    }
    Ok(())
}

fn missing_configuration(required: &Version, schema: Option<u32>, needs: &ManifestNeeds) -> Error {
    let Some(schema) = schema else {
        if let Some(path) = &needs.archived_git_lfs {
            return Error::message(format!(
                "archived Git LFS pointer {path} requires workspace-mgr {required} or newer, but the publication has no {CONFIG_NAME}; publish the repository configuration first"
            ));
        }
        if let Some(storage) = &needs.native_storage {
            return Error::message(format!(
                "native storage manifest {} (schema {}) requires workspace-mgr {required} or newer, but the publication has no {CONFIG_NAME}; run `workspace-mgr manage` first",
                storage.path, storage.schema
            ));
        }
        return Error::message(format!(
            "archive storage protocol for {} requires workspace-mgr {required} or newer, but the publication has no {CONFIG_NAME} to record that in; publish the repository configuration first",
            needs
                .archive_protocol
                .as_deref()
                .unwrap_or("archive receipts")
        ));
    };
    if let Some(need) = needs.highest_need().filter(|need| need.archived) {
        return Error::message(format!(
            "reading archived task manifest {} requires workspace-mgr {required} or newer, but the publication has no {CONFIG_NAME} to record that in; publish the repository configuration first",
            need.path
        ));
    }
    Error::message(format!(
        "task manifest schema {schema} requires workspace-mgr {required} or newer, but the publication has no {CONFIG_NAME} to record that in; publish the repository configuration first"
    ))
}

/// A task manifest needing a newer workspace-mgr through its schema or path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ManifestNeed {
    version: Version,
    schema: u32,
    path: String,
    archived: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StorageManifestNeed {
    version: Version,
    schema: u32,
    path: String,
}

/// What the task manifests in a private index need, split by whether the
/// manifest is this task's own, since only this task's approval can be
/// withdrawn by this task.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ManifestNeeds {
    own: Option<ManifestNeed>,
    /// The most demanding other task manifest, such as one merged on the base
    /// branch.
    others: Option<ManifestNeed>,
    /// Archive receipts use a storage protocol newer than their task manifest
    /// and public data schemas. This floor must not depend on schema 4.
    archive_protocol: Option<String>,
    task_rename: Option<String>,
    native_storage: Option<StorageManifestNeed>,
    /// Older writers can stage a materialized archived LFS file as ordinary
    /// Git after its original root-prefix filter stops matching.
    archived_git_lfs: Option<String>,
}

impl ManifestNeeds {
    /// The newest workspace-mgr any manifest needs, with that manifest
    /// instance's schema.
    fn highest(&self) -> Option<(Version, Option<u32>)> {
        let mut required = self
            .highest_need()
            .map(|need| (need.version.clone(), Some(need.schema)));
        for (version, prefer_control) in [
            (
                self.native_storage
                    .as_ref()
                    .map(|storage| storage.version.clone()),
                true,
            ),
            (
                self.archive_protocol
                    .as_ref()
                    .map(|_| ARCHIVE_STORAGE_PROTOCOL_MINIMUM_CLI_VERSION),
                false,
            ),
            (
                self.task_rename
                    .as_ref()
                    .map(|_| TASK_RENAME_STORAGE_MINIMUM_CLI_VERSION),
                false,
            ),
            (
                self.archived_git_lfs
                    .as_ref()
                    .map(|_| ARCHIVED_GIT_LFS_MINIMUM_CLI_VERSION),
                true,
            ),
        ] {
            if let Some(version) = version
                && required.as_ref().is_none_or(|(current, _)| {
                    let comparison = version.cmp_precedence(current);
                    comparison.is_gt() || prefer_control && comparison.is_eq()
                })
            {
                required = Some((version, None));
            }
        }
        required
    }

    fn highest_need(&self) -> Option<&ManifestNeed> {
        [&self.own, &self.others]
            .into_iter()
            .flatten()
            .max_by(|left, right| left.version.cmp_precedence(&right.version))
    }
}

/// What top-level and archived task manifests in the index need. Nested copies
/// of a manifest under ordinary output directories are not task directories.
fn manifest_requirement(
    repo: &GitRepo,
    index: &Path,
    own_manifest: Option<&str>,
) -> Result<ManifestNeeds> {
    // The entries named as one of the three kinds below, each of which
    // selects its own again: what the pathspecs `:(glob)**/<name>` select,
    // without a glob matched against every entry of the index.
    let entries = repo
        .all_staged_entries(Some(index))?
        .into_iter()
        .filter(|entry| {
            let name = entry
                .path
                .rsplit(|byte| *byte == b'/')
                .next()
                .unwrap_or_default();
            name == TASK_MANIFEST_NAME.as_bytes()
                || name.ends_with(crate::storage_format::SUFFIX.as_bytes())
                || name == archive_migration::RECEIPT_NAME.as_bytes()
        })
        .map(IndexEntry::from)
        .collect::<Vec<_>>();
    let manifests = entries
        .iter()
        .filter(|entry| {
            Path::new(&entry.path)
                .file_name()
                .and_then(|name| name.to_str())
                == Some(TASK_MANIFEST_NAME)
        })
        .filter(|entry| entry.is_regular_file())
        .filter(|entry| {
            let Some(directory) = entry.path.strip_suffix(&format!("/{TASK_MANIFEST_NAME}")) else {
                return false;
            };
            match directory.rsplit_once('/') {
                None => true,
                Some((_, name)) => parse_task_identity(TaskKind::Deliverable, name).is_ok(),
            }
        })
        .cloned()
        .collect::<Vec<_>>();
    let storage_origins = entries
        .iter()
        .filter(|entry| {
            entry.is_regular_file() && entry.path.ends_with(crate::storage_format::SUFFIX)
        })
        .map(|entry| (entry.oid.clone(), entry.path.clone()))
        .collect::<BTreeMap<_, _>>();
    let archive_origins = entries
        .iter()
        .filter(|entry| {
            entry.is_regular_file()
                && entry
                    .path
                    .ends_with(&format!("/{}", archive_migration::RECEIPT_NAME))
        })
        .map(|entry| (entry.oid.clone(), entry.path.clone()))
        .collect::<BTreeMap<_, _>>();
    let oids = manifests
        .iter()
        .map(|entry| entry.oid.clone())
        .chain(storage_origins.keys().cloned())
        .chain(archive_origins.keys().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut schemas = std::collections::BTreeMap::new();
    let mut storage_schemas = BTreeMap::new();
    let mut task_rename = None;
    crate::cloud_usage::read_blobs(repo, &oids, |oid, content| {
        if let Some(schema) = manifest_schema(content) {
            schemas.insert(oid.to_owned(), schema);
        }
        if let Some(origin) = storage_origins.get(oid) {
            let raw = std::str::from_utf8(content).map_err(|_| {
                Error::message(format!("native storage metadata is not UTF-8: {origin}"))
            })?;
            let manifest = crate::storage_format::Manifest::parse(raw, origin)?;
            storage_schemas.insert(oid.to_owned(), manifest.schema_version);
        }
        if let Some(origin) = archive_origins.get(oid)
            && let Ok(receipt) = serde_json::from_slice::<serde_json::Value>(content)
            && archive_migration::is_task_rename(&receipt)
        {
            archive_migration::validate(origin, &receipt)?;
            task_rename = Some(origin.clone());
        }
        Ok(())
    })?;
    let archive_receipts = entries
        .iter()
        .filter(|entry| {
            Path::new(&entry.path)
                .file_name()
                .and_then(|name| name.to_str())
                == Some(archive_migration::RECEIPT_NAME)
        })
        .filter(|entry| entry.is_regular_file())
        .cloned()
        .collect::<Vec<_>>();
    let mut needs = ManifestNeeds {
        archive_protocol: archive_receipts.first().map(|entry| entry.path.clone()),
        task_rename,
        archived_git_lfs: archived_git_lfs_requirement(repo, index, &archive_receipts)?,
        ..ManifestNeeds::default()
    };
    for entry in entries.iter().filter(|entry| {
        entry.is_regular_file() && entry.path.ends_with(crate::storage_format::SUFFIX)
    }) {
        let schema = storage_schemas[&entry.oid];
        let version = match schema {
            1 => crate::policy::NATIVE_STORAGE_MINIMUM_CLI_VERSION,
            _ => crate::policy::VERIFIED_STORAGE_MINIMUM_CLI_VERSION,
        };
        if needs
            .native_storage
            .as_ref()
            .is_none_or(|need| version.cmp_precedence(&need.version).is_gt())
        {
            needs.native_storage = Some(StorageManifestNeed {
                version,
                schema,
                path: entry.path.clone(),
            });
        }
    }
    for entry in manifests {
        let Some(schema) = schemas.get(&entry.oid).copied() else {
            continue;
        };
        let archived = entry.path.split('/').count() > 2;
        let schema_minimum = minimum_cli_version_for_task_schema(schema);
        let version = match (schema_minimum, archived) {
            (Some(version), true) => {
                highest(&ARCHIVED_TASK_PATH_MINIMUM_CLI_VERSION, Some(&version))
            }
            (None, true) => ARCHIVED_TASK_PATH_MINIMUM_CLI_VERSION,
            (Some(version), false) => version,
            (None, false) => continue,
        };
        let slot = if own_manifest == Some(entry.path.as_str()) {
            &mut needs.own
        } else {
            &mut needs.others
        };
        let higher = slot
            .as_ref()
            .is_none_or(|current| version.cmp_precedence(&current.version).is_gt());
        if higher {
            *slot = Some(ManifestNeed {
                version,
                schema,
                path: entry.path,
                archived,
            });
        }
    }
    Ok(needs)
}

/// The requirement describes the published tree, independently of this
/// checkout's materialized files or configured clean filters. Only small Git
/// control blobs beneath validated archive destinations are read.
fn archived_git_lfs_requirement(
    repo: &GitRepo,
    index: &Path,
    receipts: &[IndexEntry],
) -> Result<Option<String>> {
    if receipts.is_empty() {
        return Ok(None);
    }
    let oids = receipts
        .iter()
        .map(|entry| entry.oid.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut documents = BTreeMap::new();
    read_blobs(repo, &oids, |oid, content| {
        if let Ok(receipt) = serde_json::from_slice::<serde_json::Value>(content) {
            documents.insert(oid.to_owned(), receipt);
        }
        Ok(())
    })?;
    let destinations = receipts
        .iter()
        .filter_map(|entry| {
            let receipt = documents.get(&entry.oid)?;
            archive_migration::validate(&entry.path, receipt).ok()?;
            receipt["destination"].as_str().map(ToOwned::to_owned)
        })
        .collect::<BTreeSet<_>>();
    if destinations.is_empty() {
        return Ok(None);
    }
    let tree = repo
        .run_with_index(index, ["write-tree"], None, true)?
        .stdout
        .trim()
        .to_owned();
    let destinations = destinations.into_iter().collect::<Vec<_>>();
    let mut candidates = BTreeMap::new();
    for record in repo.list_tree(&tree, &destinations, false, true)? {
        if record.kind == "blob"
            && matches!(record.mode.as_str(), "100644" | "100755")
            && record.size.is_some_and(|size| size <= 1024)
        {
            let path = record.path_lossy();
            candidates.entry(record.oid).or_insert(path);
        }
    }
    let oids = candidates.keys().cloned().collect::<Vec<_>>();
    let mut found = None;
    read_blobs(repo, &oids, |oid, content| {
        if found.is_none() && storage::is_git_lfs_pointer(content) {
            found = candidates.get(oid).cloned();
        }
        Ok(())
    })?;
    Ok(found)
}

fn highest(required: &Version, other: Option<&Version>) -> Version {
    match other {
        Some(other) if other.cmp_precedence(required).is_gt() => other.clone(),
        _ => required.clone(),
    }
}

fn render_declaring(raw: &str, version: &Version) -> Result<String> {
    let mut config = Config::parse_ignoring_cli_requirement(raw, Path::new(CONFIG_NAME))?;
    config.minimum_cli_version = Some(version.to_string());
    config.render()
}

/// The commit where the task branch left the base branch; for a first
/// publication both are the fetched base tip.
/// The configuration where the task branch left the base branch: in the
/// tree of their best common ancestor. Where the histories cross there are
/// several, which serve alike when they hold one configuration and are
/// refused otherwise. Unrelated histories share no fork point; the task
/// branch is then the only reference.
fn fork_point_config(repo: &GitRepo, tip: &str, base: &str) -> Result<Option<IndexEntry>> {
    if tip == base {
        return tree_config(repo, tip);
    }
    let shared = repo.merge_bases(tip, base).map_err(|error| {
        Error::message(format!(
            "failed to find where the task branch left the base branch: {error}"
        ))
    })?;
    let Some((first, others)) = shared.split_first() else {
        return tree_config(repo, tip);
    };
    let config = tree_config(repo, first)?;
    for other in others {
        if tree_config(repo, other)? != config {
            return Err(Error::message(format!(
                "the task branch left the base branch at several commits ({}) whose {CONFIG_NAME} differ, so workspace-mgr cannot tell which configuration the task branch started from; merge the base branch into the task branch first",
                shared.join(", ")
            )));
        }
    }
    Ok(config)
}

fn staged_config(repo: &GitRepo, index: &Path) -> Result<Option<IndexEntry>> {
    Ok(
        index_entries(repo, index, &format!(":(literal){CONFIG_NAME}"))?
            .into_iter()
            .find(|entry| entry.path == CONFIG_NAME),
    )
}

fn tree_config(repo: &GitRepo, revision: &str) -> Result<Option<IndexEntry>> {
    Ok(repo
        .tree_entry(revision, CONFIG_NAME)?
        .map(|entry| IndexEntry {
            mode: entry.mode,
            oid: entry.oid,
            path: CONFIG_NAME.to_owned(),
        }))
}

/// Whether the task branch's configuration is exactly what workspace-mgr
/// writes there: the fork point's blob, or the fork point's configuration
/// rendered canonically with the branch's declaration. Any other difference,
/// even one in comments or formatting only, is a user-authorized change.
fn managed_since_fork_point(
    repo: &GitRepo,
    staged: Option<&IndexEntry>,
    fork: Option<&IndexEntry>,
) -> Result<bool> {
    let (staged, fork) = match (staged, fork) {
        (None, None) => return Ok(true),
        (Some(staged), Some(fork)) => (staged, fork),
        _ => return Ok(false),
    };
    if staged.mode != fork.mode || !staged.is_regular_file() {
        return Ok(false);
    }
    if staged.oid == fork.oid {
        return Ok(true);
    }
    let staged_raw = repo.blob_text(&staged.oid)?;
    let Some(declared) = declared_minimum_cli_version(&staged_raw) else {
        return Ok(false);
    };
    let fork_raw = repo.blob_text(&fork.oid)?;
    // workspace-mgr only ever renders a declaration higher than the fork
    // point's, so a canonical copy at or below it is the user's own change.
    if declared_minimum_cli_version(&fork_raw).is_some_and(|forked| declared <= forked) {
        return Ok(false);
    }
    Ok(render_declaring(&fork_raw, &declared).is_ok_and(|rendered| rendered == staged_raw))
}

fn stage_config_content(repo: &GitRepo, index: &Path, mode: &str, content: &str) -> Result<()> {
    let blob = repo.write_blob(content.as_bytes())?;
    stage_config_entry(repo, index, mode, &blob)
}

fn stage_config_entry(repo: &GitRepo, index: &Path, mode: &str, oid: &str) -> Result<()> {
    repo.run_with_index(
        index,
        [
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("{mode},{oid},{CONFIG_NAME}"),
        ],
        None,
        true,
    )?;
    Ok(())
}

/// The schema a task manifest declares, read without validating the rest.
fn manifest_schema(content: &[u8]) -> Option<u32> {
    let table = toml::from_str::<toml::Table>(std::str::from_utf8(content).ok()?).ok()?;
    u32::try_from(table.get("schema_version")?.as_integer()?).ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IndexEntry {
    mode: String,
    oid: String,
    path: String,
}

impl IndexEntry {
    fn is_regular_file(&self) -> bool {
        matches!(self.mode.as_str(), "100644" | "100755")
    }
}

impl From<crate::git::StagedEntry> for IndexEntry {
    fn from(entry: crate::git::StagedEntry) -> Self {
        Self {
            path: entry.path_lossy(),
            mode: entry.mode,
            oid: entry.oid,
        }
    }
}

fn index_entries(repo: &GitRepo, index: &Path, pathspec: &str) -> Result<Vec<IndexEntry>> {
    Ok(repo
        .staged_entries(Some(index), &[pathspec.to_owned()])?
        .into_iter()
        .map(IndexEntry::from)
        .collect())
}

pub(crate) fn validate_remote_task_identity(
    repo: &GitRepo,
    task: &ResolvedTask,
    remote_oid: &str,
) -> Result<()> {
    if commit_belongs_to_task(repo, remote_oid, task)? {
        return Ok(());
    }
    Err(Error::message(format!(
        "target branch {:?} already belongs to another task; choose a different task slug",
        task.branch
    )))
}

fn commit_belongs_to_task(repo: &GitRepo, oid: &str, task: &ResolvedTask) -> Result<bool> {
    let message = repo.commit_message(oid)?;
    Ok(message.lines().any(|line| {
        line.strip_prefix("Workspace-Task:")
            .is_some_and(|value| value.trim() == task.task_id)
    }))
}

pub fn task_status(start: &Path, manifest: Option<&Path>) -> Result<TaskStatus> {
    let repo = match manifest {
        Some(path) => GitRepo::discover_for_manifest(path)?,
        None => GitRepo::discover(start)?,
    };
    let config = Config::load_compatible(&repo)?;
    let path = match manifest {
        Some(path) => path.to_path_buf(),
        None => ResolvedTask::discover(&repo, start)?,
    };
    let task = ResolvedTask::load(&repo, &config, &path)?;
    let scopes = task.scopes();
    let mut args = vec!["status".to_owned(), "--short".to_owned(), "--".to_owned()];
    args.extend(scopes.iter().cloned());
    let working_changes = repo
        .run(args)?
        .stdout
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    let cloud_usage = crate::cloud_usage::local_status(&repo, &task)?;
    Ok(TaskStatus {
        kind: task.kind,
        task_id: task.task_id,
        slug: task.slug,
        title: task.title,
        purpose: task.purpose,
        manifest: task.manifest_path.display().to_string(),
        branch: task.branch,
        remote: task.remote,
        base_branch: task.base_branch,
        scopes,
        working_changes,
        cloud_usage,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskStatus {
    pub kind: TaskKind,
    pub task_id: String,
    pub slug: String,
    pub title: String,
    pub purpose: String,
    pub manifest: String,
    pub branch: String,
    pub remote: String,
    pub base_branch: String,
    pub scopes: Vec<String>,
    pub working_changes: Vec<String>,
    pub cloud_usage: LocalUsageStatus,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requirement(
        change: RequirementChange,
        minimum: Option<&str>,
        previous: Option<&str>,
        schema: Option<u32>,
    ) -> RepositoryRequirement {
        RepositoryRequirement {
            path: CONFIG_NAME.to_owned(),
            change,
            minimum_cli_version: minimum.map(ToOwned::to_owned),
            previous_minimum_cli_version: previous.map(ToOwned::to_owned),
            task_manifest_schema: schema,
        }
    }

    #[test]
    fn requirement_and_approval_trailers_follow_the_scope_trailers() {
        let approval = CloudUsageApproval {
            limit_bytes: 3_221_225_472,
            note: "The user approved 3 GiB in chat".to_owned(),
        };
        let raise = requirement(RequirementChange::Raise, Some("0.4.0"), None, Some(3));
        let scopes = vec![
            "20260918-120000-demo".to_owned(),
            "docs/shared.md".to_owned(),
        ];
        let authorizations = vec![AdditionalScope {
            path: "docs/shared.md".to_owned(),
            reason: "The user requested this update".to_owned(),
        }];
        let message = build_commit_message(
            "Publish checkpoints",
            "20260918-120000-demo",
            &scopes,
            &authorizations,
            Some(raise.trailer("origin/main")),
            Some(&approval),
        );
        assert_eq!(
            message,
            "Publish checkpoints\n\nWorkspace-Task: 20260918-120000-demo\nWorkspace-Scope: 20260918-120000-demo, docs/shared.md\nScope-Authorization: docs/shared.md -- The user requested this update\nWorkspace-Requirement: minimum_cli_version=0.4.0 (task manifest schema 3)\nCloud-Usage-Approval: limit_bytes=3221225472; note=The user approved 3 GiB in chat\n"
        );
        let plain = build_commit_message(
            "Publish checkpoints",
            "20260918-120000-demo",
            &scopes,
            &authorizations,
            None,
            None,
        );
        assert!(!plain.contains(crate::cloud_usage::APPROVAL_TRAILER));
        assert!(!plain.contains("Workspace-Requirement"));
    }

    #[test]
    fn requirement_trailers_name_the_change() {
        for (change, expected) in [
            (
                requirement(
                    RequirementChange::Raise,
                    Some("0.4.0"),
                    Some("0.2.0"),
                    Some(3),
                ),
                "Workspace-Requirement: minimum_cli_version=0.4.0 (task manifest schema 3)",
            ),
            (
                requirement(
                    RequirementChange::Follow,
                    Some("0.5.0"),
                    Some("0.4.0"),
                    Some(3),
                ),
                "Workspace-Requirement: minimum_cli_version=0.5.0 (task manifest schema 3; follows origin/main)",
            ),
            (
                requirement(
                    RequirementChange::Follow,
                    Some("0.5.0"),
                    Some("0.2.0"),
                    None,
                ),
                "Workspace-Requirement: minimum_cli_version=0.5.0 (follows origin/main)",
            ),
            (
                requirement(
                    RequirementChange::Withdraw,
                    Some("0.2.0"),
                    Some("0.4.0"),
                    None,
                ),
                "Workspace-Requirement: minimum_cli_version=0.2.0 (withdraws this branch's raise to 0.4.0; no task manifest in this publication needs it)",
            ),
            (
                requirement(RequirementChange::Withdraw, None, Some("0.4.0"), None),
                "Workspace-Requirement: minimum_cli_version removed (withdraws this branch's raise to 0.4.0; no task manifest in this publication needs it)",
            ),
        ] {
            assert_eq!(change.trailer("origin/main"), expected);
        }
        assert_eq!(
            serde_json::to_value(requirement(
                RequirementChange::Withdraw,
                None,
                Some("0.4.0"),
                None
            ))
            .unwrap(),
            serde_json::json!({
                "path": CONFIG_NAME,
                "change": "withdraw",
                "minimum_cli_version": null,
                "previous_minimum_cli_version": "0.4.0",
                "task_manifest_schema": null,
            })
        );
    }

    const PLAIN_CONFIG: &str = "[git]\nremote = \"origin\"\nbranch = \"main\"\n";
    const TASK: &str = "20260918-120000-approved";

    fn declaring(version: &str, config: &str) -> String {
        format!("minimum_cli_version = \"{version}\"\n\n{config}")
    }

    /// A repository whose `main` holds a configuration, and a private index
    /// built the way publication builds it: from a base revision plus the
    /// staged task paths.
    struct Fixture {
        _temp: tempfile::TempDir,
        repo: GitRepo,
        index: PathBuf,
        main: String,
    }

    impl Fixture {
        fn new(config: Option<&str>) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("repo");
            fs::create_dir(&root).unwrap();
            let repo = GitRepo::at(root);
            repo.run(["init", "-q", "-b", "main"]).unwrap();
            repo.run(["config", "user.name", "workspace-mgr test"])
                .unwrap();
            repo.run(["config", "user.email", "test@example.invalid"])
                .unwrap();
            let index = temp.path().join("index");
            let mut fixture = Self {
                _temp: temp,
                repo,
                index,
                main: String::new(),
            };
            fixture.write("README.md", "base\n");
            if let Some(config) = config {
                fixture.write(CONFIG_NAME, config);
            }
            fixture.main = fixture.commit();
            fixture
        }

        fn write(&self, path: &str, content: &str) {
            let path = self.repo.root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        fn manifest(&self, directory: &str, schema: u32) {
            self.write(
                &format!("{directory}/{TASK_MANIFEST_NAME}"),
                &format!("schema_version = {schema}\nkind = \"deliverable\"\n"),
            );
        }

        /// Commits the worktree to the checked-out branch.
        fn commit(&self) -> String {
            self.repo.run(["add", "-A"]).unwrap();
            self.repo
                .run(["commit", "-q", "--allow-empty", "-m", "change"])
                .unwrap();
            self.repo
                .run(["rev-parse", "HEAD"])
                .unwrap()
                .stdout
                .trim()
                .to_owned()
        }

        fn stage(&self, base: &str, paths: &[&str]) {
            let _ = fs::remove_file(&self.index);
            self.repo
                .run_with_index(&self.index, ["read-tree", base], None, true)
                .unwrap();
            let mut add = vec!["add", "-A", "--"];
            add.extend(paths);
            self.repo
                .run_with_index(&self.index, add, None, true)
                .unwrap();
        }

        /// Records the private index as a task-branch commit on `parent`.
        fn publish(&self, parent: &str) -> String {
            let tree = self
                .repo
                .run_with_index(&self.index, ["write-tree"], None, true)
                .unwrap()
                .stdout
                .trim()
                .to_owned();
            self.repo
                .run(["commit-tree", &tree, "-p", parent, "-m", "publish"])
                .unwrap()
                .stdout
                .trim()
                .to_owned()
        }

        fn reconcile(
            &self,
            base: &str,
            remote_base: &str,
            remote_minimum: Option<&str>,
            config_in_scope: bool,
            installed: &str,
        ) -> Result<Option<RepositoryRequirement>> {
            let remote_minimum = remote_minimum.map(|version| Version::parse(version).unwrap());
            let installed = Version::parse(installed).unwrap();
            let own_manifest = format!("{TASK}/{TASK_MANIFEST_NAME}");
            reconcile_repository_requirement(
                &self.repo,
                &self.index,
                &RequirementInputs {
                    base_oid: base,
                    remote_base_oid: remote_base,
                    remote_base_minimum: remote_minimum.as_ref(),
                    config_in_scope,
                    own_manifest: Some(&own_manifest),
                    installed: &installed,
                },
            )
        }

        fn staged_config(&self) -> Option<String> {
            staged_config(&self.repo, &self.index)
                .unwrap()
                .map(|entry| self.repo.blob_text(&entry.oid).unwrap())
        }

        fn staged_config_oid(&self) -> Option<String> {
            staged_config(&self.repo, &self.index)
                .unwrap()
                .map(|entry| entry.oid)
        }

        fn config_oid_at(&self, revision: &str) -> Option<String> {
            tree_config(&self.repo, revision)
                .unwrap()
                .map(|entry| entry.oid)
        }
    }

    /// Where the histories cross, the branches share two best common
    /// ancestors: one configuration in both serves, two are refused.
    #[test]
    fn a_crossed_history_serves_one_configuration_and_refuses_two() {
        let fixture = Fixture::new(Some("[git]\nremote = \"origin\"\n"));
        let repo = &fixture.repo;
        let root = fixture.main.clone();
        let tree = |commit: &str| {
            let tree = repo.run(["rev-parse", &format!("{commit}^{{tree}}")]);
            tree.unwrap().stdout.trim().to_owned()
        };
        let commit = |tree: &str, parents: &[&str], message: &str| {
            let mut args = vec!["commit-tree", tree, "-m", message];
            for parent in parents {
                args.extend(["-p", parent]);
            }
            repo.run(args).unwrap().stdout.trim().to_owned()
        };
        let same = tree(&root);
        let left = commit(&same, &[&root], "left");
        let right = commit(&same, &[&root], "right");
        let one = commit(&same, &[&left, &right], "one");
        let two = commit(&same, &[&right, &left], "two");
        let mut bases = vec![left.clone(), right.clone()];
        bases.sort();
        assert_eq!(repo.merge_bases(&one, &two).unwrap(), bases);
        let config = fork_point_config(repo, &one, &two).unwrap();
        assert_eq!(config, tree_config(repo, &root).unwrap());

        fixture.write(CONFIG_NAME, "[git]\nremote = \"other\"\n");
        let changed = tree(&fixture.commit());
        let other = commit(&changed, &[&root], "other");
        let one = commit(&same, &[&left, &other], "one again");
        let two = commit(&same, &[&other, &left], "two again");
        let refusal = fork_point_config(repo, &one, &two).unwrap_err().to_string();
        assert!(refusal.contains("several commits"), "{refusal}");
        assert!(
            refusal.contains(&left) && refusal.contains(&other),
            "{refusal}"
        );
    }

    #[test]
    fn batched_index_removal_keeps_literal_boundaries_and_neighbor_files() {
        let fixture = Fixture::new(None);
        let directory = "data[?]*";
        let direct = "direct\nline\tfile";
        for path in [
            format!("{directory}/first\nfile"),
            format!("{directory}/second\\file"),
            format!("{directory}-neighbor/keep"),
            direct.to_owned(),
            "dataXneighbor/keep".to_owned(),
        ] {
            fixture.write(&path, "payload");
        }
        let base = fixture.commit();
        fixture.stage(&base, &["."]);
        let boundaries = [directory.to_owned(), direct.to_owned(), "absent".to_owned()];
        remove_output_paths_from_index(&fixture.repo, &fixture.index, &boundaries).unwrap();
        let tracked = fixture
            .repo
            .run_with_index(&fixture.index, ["ls-files", "-z"], None, true)
            .unwrap()
            .stdout;
        let paths = tracked
            .split('\0')
            .filter(|path| !path.is_empty())
            .collect::<BTreeSet<_>>();
        assert!(!paths.contains(direct));
        assert!(
            !paths
                .iter()
                .any(|path| path.starts_with(&format!("{directory}/")))
        );
        assert!(paths.contains(format!("{directory}-neighbor/keep").as_str()));
        assert!(paths.contains("dataXneighbor/keep"));
        assert!(
            fixture.repo.root.join(direct).is_file(),
            "index removal preserves worktree bytes"
        );
    }

    #[test]
    fn batched_scope_staging_preserves_deletions_and_literal_names() {
        let fixture = Fixture::new(None);
        fixture.write("deleted[?]*", "before");
        fixture.write("deletedXneighbor", "neighbor");
        let base = fixture.commit();
        fixture
            .repo
            .run_with_index(&fixture.index, ["read-tree", &base], None, true)
            .unwrap();
        fs::remove_file(fixture.repo.root.join("deleted[?]*")).unwrap();
        fixture.write("new\nname", "new payload");
        stage_scopes(
            &fixture.repo,
            &Config::default(),
            &base,
            &fixture.index,
            &[
                "deleted[?]*".to_owned(),
                "new\nname".to_owned(),
                "absent".to_owned(),
            ],
        )
        .unwrap();
        let changed = changed_paths(&fixture.repo, &fixture.index, &base).unwrap();
        assert_eq!(changed, ["deleted[?]*", "new\nname"]);
        let tracked = fixture
            .repo
            .run_with_index(&fixture.index, ["ls-files", "-z"], None, true)
            .unwrap()
            .stdout;
        assert!(tracked.split('\0').any(|path| path == "deletedXneighbor"));
    }

    #[test]
    fn partial_import_publication_cannot_retire_configuration_needed_by_remaining_manifests() {
        let fixture = Fixture::new(None);
        let control =
            "[core]\nremote = source\n['remote \"source\"']\nurl = s3://fixture-bucket/root\n";
        let pointer = |path: &str| {
            format!(
                "outs:\n- md5: 900150983cd24fb0d6963f7d28e17f72\n  hash: md5\n  size: 3\n  path: {path}\n"
            )
        };
        fixture.write(".dvc/config", control);
        fixture.write("first.dvc", &pointer("first"));
        fixture.write("second.dvc", &pointer("second"));
        let base = fixture.commit();
        fs::remove_file(fixture.repo.root.join(".dvc/config")).unwrap();
        fs::remove_file(fixture.repo.root.join("first.dvc")).unwrap();
        fs::remove_file(fixture.repo.root.join("second.dvc")).unwrap();
        fixture.write(
            "first.wm-storage.json",
            r#"{"schema_version":1,"path":"first","kind":"file","checksum":{"algorithm":"md5","digest":"900150983cd24fb0d6963f7d28e17f72"},"size":3,"version":{"id":"native-exact"}}"#,
        );
        fixture.stage(&base, &[".dvc", "first.dvc", "first.wm-storage.json"]);
        let before = fs::read(&fixture.index).unwrap();
        let rejected = check_storage_import_projection(&fixture.repo, &fixture.index, &base)
            .unwrap_err()
            .to_string();
        assert!(rejected.contains("second.dvc"), "{rejected}");
        assert!(
            rejected.contains("publish every converted manifest"),
            "{rejected}"
        );
        assert_eq!(fs::read(&fixture.index).unwrap(), before);

        fixture.stage(
            &base,
            &[".dvc", "first.dvc", "second.dvc", "first.wm-storage.json"],
        );
        check_storage_import_projection(&fixture.repo, &fixture.index, &base).unwrap();

        fixture.write(".dvc/config", control);
        fixture.stage(&base, &["first.dvc", "first.wm-storage.json"]);
        check_storage_import_projection(&fixture.repo, &fixture.index, &base).unwrap();
    }

    #[test]
    fn task_status_resolves_archived_tasks_from_descendants_and_explicit_manifests() {
        for grouping in ["2026", "202609", "2026/09"] {
            let fixture = Fixture::new(Some(PLAIN_CONFIG));
            let task_id = "20260918-120000-completed";
            let directory = format!("{grouping}/{task_id}");
            let manifest = format!("{directory}/{TASK_MANIFEST_NAME}");
            fixture.write(
                &manifest,
                &format!(
                    "schema_version = 3\nkind = \"deliverable\"\nid = \"{task_id}\"\nslug = \"completed\"\npath = \"{directory}\"\nbranch = \"codex/completed\"\ntitle = \"Completed\"\npurpose = \"Retain the completed task.\"\nadditional_scopes = []\n\n[cloud_usage_approval]\nlimit_bytes = 2147483648\nnote = \"The user approved 2 GiB\"\n"
                ),
            );
            fixture.write(&format!("{directory}/outputs/result.txt"), "retained\n");
            fixture.commit();

            let descendant = fixture.repo.root.join(&directory).join("outputs");
            let status = task_status(&descendant, None).unwrap();
            assert_eq!(status.task_id, task_id);
            assert_eq!(status.branch, "codex/completed");
            assert_eq!(status.scopes, vec![directory.clone()]);
            assert_eq!(status.cloud_usage.limit_bytes, 2_147_483_648);
            assert!(status.working_changes.is_empty());

            fixture.write(&format!("{directory}/outputs/result.txt"), "changed\n");
            let status =
                task_status(&fixture.repo.root, Some(&fixture.repo.root.join(&manifest))).unwrap();
            assert_eq!(status.task_id, task_id);
            assert_eq!(status.working_changes.len(), 1);
            assert!(status.working_changes[0].contains(&format!("{directory}/outputs/result.txt")));
        }
    }

    #[test]
    fn archived_tasks_require_a_release_that_reads_nested_paths() {
        for grouping in ["2026", "202609", "2026/09"] {
            for schema in [2, 3] {
                let fixture = Fixture::new(Some(PLAIN_CONFIG));
                let main = fixture.main.clone();
                let directory = format!("{grouping}/20260918-120000-completed");
                let manifest = format!("{directory}/{TASK_MANIFEST_NAME}");
                fixture.manifest(&directory, schema);
                fixture.manifest("20260918-120000-old/copy", 3);
                fixture.stage(&main, &[&directory, "20260918-120000-old"]);

                let needs = manifest_requirement(&fixture.repo, &fixture.index, None).unwrap();
                assert!(needs.own.is_none());
                let other = needs.others.unwrap();
                assert_eq!(other.path, manifest);
                assert_eq!(other.schema, schema);
                assert_eq!(other.version, Version::new(0, 5, 0));
                assert!(other.archived);

                let error = fixture
                    .reconcile(&main, &main, None, false, "0.4.1")
                    .unwrap_err()
                    .to_string();
                assert!(error.contains(&manifest), "{error}");
                assert!(error.contains("archived task manifest requires workspace-mgr 0.5.0"));
                assert!(!error.contains("remove the approval"));
                assert_eq!(fixture.staged_config().unwrap(), PLAIN_CONFIG);

                let own =
                    manifest_requirement(&fixture.repo, &fixture.index, Some(&manifest)).unwrap();
                let error =
                    require_publishable(&Version::new(0, 4, 1), &own, &Version::new(0, 5, 0))
                        .unwrap_err()
                        .to_string();
                assert!(error.contains(&manifest), "{error}");
                assert!(error.contains("archived task manifest requires workspace-mgr 0.5.0"));
                assert!(!error.contains("remove the approval"));

                assert_eq!(
                    fixture
                        .reconcile(&main, &main, None, false, "0.5.0")
                        .unwrap(),
                    Some(requirement(
                        RequirementChange::Raise,
                        Some("0.5.0"),
                        None,
                        Some(schema)
                    ))
                );
                assert_eq!(
                    fixture.staged_config().unwrap(),
                    declaring("0.5.0", PLAIN_CONFIG)
                );
            }
        }

        let fixture = Fixture::new(None);
        let main = fixture.main.clone();
        fixture.manifest("2026/09/20260918-120000-completed", 2);
        fixture.stage(&main, &["2026"]);
        let error = fixture
            .reconcile(&main, &main, None, false, "0.5.0")
            .unwrap_err()
            .to_string();
        assert!(error.contains("reading archived task manifest"), "{error}");
        assert!(error.contains("requires workspace-mgr 0.5.0"), "{error}");
        assert!(
            error.contains("publication has no .workspace-mgr.toml"),
            "{error}"
        );
    }

    #[test]
    fn archived_lfs_requirement_uses_private_controls_alongside_the_protocol_floor() {
        let fixture = Fixture::new(Some(PLAIN_CONFIG));
        let directory = "2026/09/20260918-120000-completed";
        fixture.manifest(directory, 2);
        fixture.write(
            &format!("{directory}/{}", archive_migration::RECEIPT_NAME),
            &serde_json::json!({
                "schema_version":1,"task_id":"20260918-120000-completed",
                "source":"20260918-120000-completed","destination":directory,
                "status":"copied","versions":[]
            })
            .to_string(),
        );
        let pointer = format!("{directory}/artifact.bin");
        fixture.write(
            &pointer,
            &format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 10485777\n",
                "1".repeat(64)
            ),
        );
        fixture.write(
            &format!("{directory}/stored.bin.wm-storage.json"),
            &serde_json::json!({
                "schema_version":2,"path":"stored.bin","kind":"file",
                "checksum":{"algorithm":"md5","digest":"0".repeat(32)},
                "size":3
            })
            .to_string(),
        );
        fixture.stage(&fixture.main, &["2026"]);
        // Changing the worktree representation or a machine-local filter never
        // changes the compatibility requirement of this immutable index.
        fixture.write(&pointer, "materialized bytes\n");
        fixture
            .repo
            .run(["config", "filter.lfs.clean", "false"])
            .unwrap();
        let needs = manifest_requirement(&fixture.repo, &fixture.index, None).unwrap();
        assert_eq!(needs.archived_git_lfs.as_deref(), Some(pointer.as_str()));
        assert_eq!(needs.highest(), Some((Version::new(0, 8, 10), None)));
        let error = fixture
            .reconcile(&fixture.main, &fixture.main, None, false, "0.8.6")
            .unwrap_err()
            .to_string();
        assert!(error.contains("archived Git LFS pointer"), "{error}");
        assert_eq!(fixture.staged_config().as_deref(), Some(PLAIN_CONFIG));
        fixture
            .reconcile(&fixture.main, &fixture.main, None, false, "0.8.10")
            .unwrap();
        assert_eq!(
            fixture.staged_config().unwrap(),
            declaring("0.8.10", PLAIN_CONFIG)
        );
        fixture
            .repo
            .run_with_index(
                &fixture.index,
                ["update-index", "--force-remove", "--", &pointer],
                None,
                true,
            )
            .unwrap();
        let needs = manifest_requirement(&fixture.repo, &fixture.index, None).unwrap();
        assert!(needs.archived_git_lfs.is_none());
        assert_eq!(needs.highest(), Some((Version::new(0, 8, 10), None)));
    }

    #[test]
    fn task_rename_receipt_requires_0_8_11_and_refuses_an_older_writer() {
        let fixture = Fixture::new(Some(PLAIN_CONFIG));
        let main = fixture.main.clone();
        let source = "20261008-120000-original";
        let destination = "20261008-120000-renamed";
        let path = format!("{destination}/{}", archive_migration::RECEIPT_NAME);
        fixture.write(
            &path,
            &serde_json::json!({
                "schema_version":1,"task_id":source,"source":source,"destination":destination,
                "migration_kind":"task-rename","status":"copied","versions":[]
            })
            .to_string(),
        );
        fixture.stage(&main, &[destination]);
        let needs = manifest_requirement(&fixture.repo, &fixture.index, None).unwrap();
        assert_eq!(needs.task_rename.as_deref(), Some(path.as_str()));
        assert_eq!(needs.highest(), Some((Version::new(0, 8, 11), None)));
        let error = fixture
            .reconcile(&main, &main, None, false, "0.8.10")
            .unwrap_err()
            .to_string();
        assert!(error.contains("task rename receipt"), "{error}");
        assert!(error.contains("requires workspace-mgr 0.8.11"), "{error}");
        assert_eq!(fixture.staged_config().as_deref(), Some(PLAIN_CONFIG));
        fixture
            .reconcile(&main, &main, None, false, "0.8.11")
            .unwrap();
        assert_eq!(
            fixture.staged_config().unwrap(),
            declaring("0.8.11", PLAIN_CONFIG)
        );
        assert_eq!(
            fs::read_to_string(fixture.repo.root.join(CONFIG_NAME)).unwrap(),
            PLAIN_CONFIG
        );
    }

    #[test]
    fn archive_receipts_require_0_8_10_independently_of_manifest_schema_or_storage() {
        for schema in [2, 3] {
            let fixture = Fixture::new(Some(PLAIN_CONFIG));
            let main = fixture.main.clone();
            let directory = "2026/09/20260918-120000-completed";
            fixture.manifest(directory, schema);
            let path = format!("{directory}/{}", archive_migration::RECEIPT_NAME);
            // No bucket or completion checkpoint: public schema 1 does not
            // imply old clients can safely implement the archive protocol.
            fixture.write(
                &path,
                &serde_json::json!({
                    "schema_version":1,"task_id":"20260918-120000-completed",
                    "source":"20260918-120000-completed","destination":directory,
                    "status":"copied","versions":[]
                })
                .to_string(),
            );
            fixture.stage(&main, &["2026"]);
            let needs = manifest_requirement(&fixture.repo, &fixture.index, None).unwrap();
            assert_eq!(needs.highest(), Some((Version::new(0, 8, 10), None)));
            let error = fixture
                .reconcile(&main, &main, None, false, "0.6.0")
                .unwrap_err()
                .to_string();
            assert!(error.contains("archive receipt"), "{error}");
            assert!(error.contains("require workspace-mgr 0.8.10"), "{error}");
            assert_eq!(fixture.staged_config().unwrap(), PLAIN_CONFIG);
            assert_eq!(
                fixture
                    .reconcile(&main, &main, None, false, "0.8.10")
                    .unwrap(),
                Some(requirement(
                    RequirementChange::Raise,
                    Some("0.8.10"),
                    None,
                    None
                ))
            );
            assert_eq!(
                fixture.staged_config().unwrap(),
                declaring("0.8.10", PLAIN_CONFIG)
            );
            assert_eq!(
                fs::read_to_string(fixture.repo.root.join(CONFIG_NAME)).unwrap(),
                PLAIN_CONFIG
            );
            let tip = fixture.publish(&main);
            fixture.stage(&tip, &["2026"]);
            assert!(
                fixture
                    .reconcile(&tip, &main, None, false, "0.8.10")
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn receipt_protocol_floor_requires_a_repository_configuration() {
        let fixture = Fixture::new(None);
        let main = fixture.main.clone();
        let directory = "2026/09/20260918-120000-completed";
        fixture.write(
            &format!("{directory}/{}", archive_migration::RECEIPT_NAME),
            "{}",
        );
        fixture.stage(&main, &["2026"]);
        let error = fixture
            .reconcile(&main, &main, None, false, "0.8.10")
            .unwrap_err()
            .to_string();
        assert!(error.contains("archive storage protocol"), "{error}");
        assert!(
            error.contains("publication has no .workspace-mgr.toml"),
            "{error}"
        );
    }

    #[test]
    fn schema_3_manifests_raise_only_the_private_configuration() {
        let fixture = Fixture::new(Some(PLAIN_CONFIG));
        let main = fixture.main.clone();
        fixture.manifest("20260918-120000-old", 2);
        fixture.stage(&main, &["20260918-120000-old"]);
        assert_eq!(
            fixture
                .reconcile(&main, &main, None, false, "0.4.0")
                .unwrap(),
            None
        );
        assert_eq!(fixture.staged_config().unwrap(), PLAIN_CONFIG);

        // Nested files that merely share the manifest name are not tasks.
        fixture.manifest("20260918-120000-old/copy", 3);
        fixture.stage(&main, &["20260918-120000-old"]);
        assert_eq!(
            fixture
                .reconcile(&main, &main, None, false, "0.4.0")
                .unwrap(),
            None
        );

        fixture.manifest(TASK, 3);
        fixture.stage(&main, &[TASK]);
        assert_eq!(
            fixture
                .reconcile(&main, &main, None, false, "0.4.0")
                .unwrap(),
            Some(requirement(
                RequirementChange::Raise,
                Some("0.4.0"),
                None,
                Some(3)
            ))
        );
        assert_eq!(
            fixture.staged_config().unwrap(),
            declaring("0.4.0", PLAIN_CONFIG)
        );
        // The worktree configuration is untouched.
        assert_eq!(
            fs::read_to_string(fixture.repo.root.join(CONFIG_NAME)).unwrap(),
            PLAIN_CONFIG
        );

        // Once the task branch declares it, nothing changes again.
        let tip = fixture.publish(&main);
        fixture.write(&format!("{TASK}/notes.md"), "notes\n");
        fixture.stage(&tip, &[TASK]);
        assert_eq!(
            fixture
                .reconcile(&tip, &main, None, false, "0.4.0")
                .unwrap(),
            None
        );
        assert_eq!(fixture.staged_config_oid(), fixture.config_oid_at(&tip));
    }

    #[test]
    fn schema_4_publication_retains_provenance_and_requires_a_compatible_build() {
        let fixture = Fixture::new(Some(PLAIN_CONFIG));
        let main = fixture.main.clone();
        fixture.manifest(TASK, 4);
        fixture.write(&format!("{TASK}/notes.md"), "retain completion evidence\n");
        fixture.stage(&main, &[TASK]);
        let before = fixture.staged_config_oid();
        let error = fixture
            .reconcile(&main, &main, None, false, "0.6.9")
            .unwrap_err()
            .to_string();
        assert!(error.contains("task manifest schema 4"), "{error}");
        assert!(error.contains("requires workspace-mgr 0.7.0"), "{error}");
        assert!(!error.contains("remove the approval"), "{error}");
        assert_eq!(fixture.staged_config_oid(), before);
        assert_eq!(
            fixture
                .reconcile(&main, &main, None, false, "0.7.0")
                .unwrap(),
            Some(requirement(
                RequirementChange::Raise,
                Some("0.7.0"),
                None,
                Some(4)
            ))
        );
        assert_eq!(
            fixture.staged_config().unwrap(),
            declaring("0.7.0", PLAIN_CONFIG)
        );
        assert_eq!(
            fs::read_to_string(fixture.repo.root.join(CONFIG_NAME)).unwrap(),
            PLAIN_CONFIG
        );
        let tip = fixture.publish(&main);
        fixture.write(&format!("{TASK}/notes.md"), "additional reviewed notes\n");
        fixture.stage(&tip, &[TASK]);
        assert_eq!(
            fixture
                .reconcile(&tip, &main, None, false, "0.7.0")
                .unwrap(),
            None
        );
        assert_eq!(fixture.staged_config_oid(), fixture.config_oid_at(&tip));
    }

    #[test]
    fn a_build_never_publishes_a_declaration_it_does_not_meet() {
        let fixture = Fixture::new(Some(PLAIN_CONFIG));
        let main = fixture.main.clone();
        fixture.manifest(TASK, 3);
        fixture.stage(&main, &[TASK]);
        let error = fixture
            .reconcile(&main, &main, None, false, "0.3.0")
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "this build (workspace-mgr 0.3.0) cannot publish task manifest schema 3, which requires workspace-mgr 0.4.0 or newer; update workspace-mgr, or record the default limit to remove the approval. Tell the user both versions and ask before updating with `cargo install --locked workspace-mgr` or removing the approval."
        );
        assert_eq!(fixture.staged_config().unwrap(), PLAIN_CONFIG);
        // An authorized configuration change is refused the same way.
        let error = fixture
            .reconcile(&main, &main, None, true, "0.3.9")
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(
                "this build (workspace-mgr 0.3.9) cannot publish task manifest schema 3"
            ),
            "{error}"
        );
        assert_eq!(fixture.staged_config().unwrap(), PLAIN_CONFIG);

        // A release candidate publishes the declaration of its release.
        assert_eq!(
            fixture
                .reconcile(&main, &main, None, false, "0.4.0-rc.1")
                .unwrap()
                .unwrap()
                .minimum_cli_version
                .as_deref(),
            Some("0.4.0")
        );

        // Defensively, a base declaration this build does not meet is never
        // copied either; fetching such a base already refuses.
        fixture.stage(&main, &[TASK]);
        let error = fixture
            .reconcile(&main, &main, Some("0.7.1"), false, "0.4.0")
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(
                "this build (workspace-mgr 0.4.0) cannot publish `minimum_cli_version` 0.7.1"
            ),
            "{error}"
        );
        assert_eq!(fixture.staged_config().unwrap(), PLAIN_CONFIG);
    }

    #[test]
    fn a_raise_takes_the_higher_declaration_of_the_base_branch() {
        let lower = declaring("0.3.5", PLAIN_CONFIG);
        let fixture = Fixture::new(Some(&lower));
        let main = fixture.main.clone();
        fixture.manifest(TASK, 3);
        fixture.stage(&main, &[TASK]);
        // The shared branch already requires more, so every task branch
        // writes the same value and merges cleanly.
        assert_eq!(
            fixture
                .reconcile(&main, &main, Some("0.7.1"), false, "1.0.0")
                .unwrap(),
            Some(requirement(
                RequirementChange::Follow,
                Some("0.7.1"),
                Some("0.3.5"),
                Some(3)
            ))
        );
        assert_eq!(
            fixture.staged_config().unwrap(),
            declaring("0.7.1", PLAIN_CONFIG)
        );

        // A declaration that already meets the manifests stays as it is.
        let higher = declaring("0.5.0", PLAIN_CONFIG);
        let fixture = Fixture::new(Some(&higher));
        let main = fixture.main.clone();
        fixture.manifest(TASK, 3);
        fixture.stage(&main, &[TASK]);
        assert_eq!(
            fixture
                .reconcile(&main, &main, Some("0.5.0"), false, "0.5.0")
                .unwrap(),
            None
        );
        assert_eq!(fixture.staged_config().unwrap(), higher);

        // Declarations are release versions, so a pre-release one cannot be
        // raised from.
        let prerelease = declaring("0.4.0-rc.1", PLAIN_CONFIG);
        let fixture = Fixture::new(Some(&prerelease));
        let main = fixture.main.clone();
        fixture.manifest(TASK, 3);
        fixture.stage(&main, &[TASK]);
        let error = fixture
            .reconcile(&main, &main, None, false, "0.4.0")
            .unwrap_err()
            .to_string();
        assert!(error.contains("not a pre-release"), "{error}");
    }

    #[test]
    fn a_raised_branch_follows_a_base_branch_raised_further() {
        let fixture = Fixture::new(Some(PLAIN_CONFIG));
        let fork = fixture.main.clone();
        fixture.manifest(TASK, 3);
        fixture.stage(&fork, &[TASK]);
        fixture
            .reconcile(&fork, &fork, None, false, "0.4.0")
            .unwrap();
        let tip = fixture.publish(&fork);

        // A later release raises main for its own schema.
        fixture.write(CONFIG_NAME, &declaring("0.5.0", PLAIN_CONFIG));
        fixture.write("later.md", "later\n");
        let main = fixture.commit();
        fixture.write(&format!("{TASK}/notes.md"), "notes\n");
        fixture.stage(&tip, &[TASK]);
        assert_eq!(
            fixture
                .reconcile(&tip, &main, Some("0.5.0"), false, "0.5.0")
                .unwrap(),
            Some(requirement(
                RequirementChange::Follow,
                Some("0.5.0"),
                Some("0.4.0"),
                Some(3)
            ))
        );
        // The branch now carries main's configuration blob exactly.
        assert_eq!(fixture.staged_config_oid(), fixture.config_oid_at(&main));
    }

    #[test]
    fn a_branch_withdraws_a_raise_its_manifests_no_longer_need() {
        for fork_config in [PLAIN_CONFIG.to_owned(), declaring("0.2.0", PLAIN_CONFIG)] {
            let fixture = Fixture::new(Some(&fork_config));
            let fork = fixture.main.clone();
            let fork_declared =
                declared_minimum_cli_version(&fork_config).map(|version| version.to_string());
            fixture.manifest(TASK, 3);
            fixture.stage(&fork, &[TASK]);
            let raised = fixture
                .reconcile(&fork, &fork, None, false, "0.4.0")
                .unwrap()
                .unwrap();
            assert_eq!(raised.change, RequirementChange::Raise);
            let tip = fixture.publish(&fork);

            // Main moves on without touching the configuration.
            fixture.write("later.md", "later\n");
            let main = fixture.commit();
            fixture.manifest(TASK, 2);
            fixture.stage(&tip, &[TASK]);
            assert_eq!(
                fixture
                    .reconcile(
                        &tip,
                        &main,
                        fork_declared.as_deref().map(|_| "0.2.0"),
                        false,
                        "0.4.0"
                    )
                    .unwrap(),
                Some(requirement(
                    RequirementChange::Withdraw,
                    fork_declared.as_deref(),
                    Some("0.4.0"),
                    None
                ))
            );
            // The branch configuration is the fork point's blob again.
            assert_eq!(fixture.staged_config_oid(), fixture.config_oid_at(&fork));
            let withdrawn = fixture.publish(&tip);
            fixture.stage(&withdrawn, &[TASK]);
            assert_eq!(
                fixture
                    .reconcile(&withdrawn, &main, None, false, "0.4.0")
                    .unwrap(),
                None
            );
        }
    }

    #[test]
    fn branches_that_need_no_raise_never_touch_the_configuration() {
        // Main already declares what its merged schema 3 manifests need.
        let fixture = Fixture::new(Some(&declaring("0.4.0", PLAIN_CONFIG)));
        fixture.manifest("20260918-110000-merged", 3);
        let fork = fixture.commit();
        fixture.manifest(TASK, 2);
        fixture.stage(&fork, &[TASK]);
        assert_eq!(
            fixture
                .reconcile(&fork, &fork, Some("0.4.0"), false, "0.4.0")
                .unwrap(),
            None
        );
        let tip = fixture.publish(&fork);

        // Main later changes its configuration and raises it further; the
        // untouched branch keeps its fork point's configuration.
        fixture.write(
            CONFIG_NAME,
            &format!(
                "{}\n[s3]\nurl = \"s3://bucket/prefix\"\n",
                declaring("0.5.0", PLAIN_CONFIG)
            ),
        );
        let main = fixture.commit();
        fixture.write(&format!("{TASK}/notes.md"), "notes\n");
        fixture.stage(&tip, &[TASK]);
        assert_eq!(
            fixture
                .reconcile(&tip, &main, Some("0.5.0"), false, "0.5.0")
                .unwrap(),
            None
        );
        assert_eq!(fixture.staged_config_oid(), fixture.config_oid_at(&fork));
    }

    #[test]
    fn authorized_configuration_changes_are_only_ever_raised() {
        let published = declaring("0.4.0", PLAIN_CONFIG);
        let fixture = Fixture::new(Some(&published));
        fixture.manifest(TASK, 3);
        let base = fixture.commit();
        // An authorized configuration change in the task's scope stages an
        // older declaration than the branch already publishes.
        fixture.write(CONFIG_NAME, &declaring("0.2.0", PLAIN_CONFIG));
        fixture.stage(&base, &[TASK, CONFIG_NAME]);
        assert_eq!(
            fixture
                .reconcile(&base, &base, None, true, "0.4.0")
                .unwrap(),
            None
        );
        assert_eq!(fixture.staged_config().unwrap(), published);

        // Against a branch that declares less, the same staging is a raise.
        let plain = Fixture::new(Some(PLAIN_CONFIG));
        let base = plain.main.clone();
        plain.manifest(TASK, 3);
        plain.write(CONFIG_NAME, &declaring("0.2.0", PLAIN_CONFIG));
        plain.stage(&base, &[TASK, CONFIG_NAME]);
        assert_eq!(
            plain.reconcile(&base, &base, None, true, "0.4.0").unwrap(),
            Some(requirement(
                RequirementChange::Raise,
                Some("0.4.0"),
                Some("0.2.0"),
                Some(3)
            ))
        );

        // A branch that published an authorized change of more than the
        // declaration keeps it, even when a later publication leaves the
        // configuration outside its scopes.
        let s3 = format!("{PLAIN_CONFIG}\n[s3]\nurl = \"s3://bucket/prefix\"\n");
        plain.write(CONFIG_NAME, &declaring("0.4.0", &s3));
        plain.stage(&base, &[TASK, CONFIG_NAME]);
        let tip = plain.publish(&base);
        plain.manifest(TASK, 2);
        plain.stage(&tip, &[TASK]);
        assert_eq!(
            plain.reconcile(&tip, &base, None, false, "0.4.0").unwrap(),
            None
        );
        assert_eq!(plain.staged_config_oid(), plain.config_oid_at(&tip));
    }

    #[test]
    fn a_publication_without_configuration_cannot_record_the_requirement() {
        let fixture = Fixture::new(None);
        let main = fixture.main.clone();
        fixture.manifest(TASK, 3);
        fixture.stage(&main, &[TASK]);
        let error = fixture
            .reconcile(&main, &main, None, false, "0.4.0")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("requires workspace-mgr 0.4.0 or newer, but the publication has no .workspace-mgr.toml"),
            "{error}"
        );
        let error = fixture
            .reconcile(&main, &main, None, false, "0.3.0")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("cannot publish task manifest schema 3"),
            "{error}"
        );
        assert_eq!(fixture.staged_config(), None);
    }

    #[test]
    fn a_withdrawal_never_lowers_the_base_branch_declaration() {
        let fixture = Fixture::new(Some(PLAIN_CONFIG));
        let fork = fixture.main.clone();
        fixture.manifest(TASK, 3);
        fixture.stage(&fork, &[TASK]);
        fixture
            .reconcile(&fork, &fork, None, false, "0.4.0")
            .unwrap();
        let tip = fixture.publish(&fork);

        // Hosting rebased the branch onto main, so main carries the raise in
        // commits the branch does not share, and another task's manifest
        // there still needs it.
        fixture.write(CONFIG_NAME, &declaring("0.4.0", PLAIN_CONFIG));
        fixture.manifest("20260918-110000-merged", 3);
        let main = fixture.commit();

        // The user resets the approval and the branch keeps publishing: its
        // commit keeps the declaration main already carries.
        fixture.manifest(TASK, 2);
        fixture.stage(&tip, &[TASK]);
        assert_eq!(
            fixture
                .reconcile(&tip, &main, Some("0.4.0"), false, "0.4.0")
                .unwrap(),
            None
        );
        assert_eq!(fixture.staged_config_oid(), fixture.config_oid_at(&tip));

        // After a later release raised main further, the branch follows it
        // instead of withdrawing.
        fixture.write(CONFIG_NAME, &declaring("0.5.0", PLAIN_CONFIG));
        let later = fixture.commit();
        fixture.stage(&tip, &[TASK]);
        assert_eq!(
            fixture
                .reconcile(&tip, &later, Some("0.5.0"), false, "0.5.0")
                .unwrap(),
            Some(requirement(
                RequirementChange::Follow,
                Some("0.5.0"),
                Some("0.4.0"),
                None
            ))
        );
        assert_eq!(fixture.staged_config_oid(), fixture.config_oid_at(&later));
        let followed = fixture.publish(&tip);
        fixture.stage(&followed, &[TASK]);
        assert_eq!(
            fixture
                .reconcile(&followed, &later, Some("0.5.0"), false, "0.5.0")
                .unwrap(),
            None
        );
    }

    #[test]
    fn authorized_comment_and_formatting_changes_are_never_reverted() {
        let commented_declaring = format!(
            "# Owned by the data team.\n{}",
            declaring("0.4.0", PLAIN_CONFIG)
        );
        for (fork_config, authorized) in [
            (
                PLAIN_CONFIG.to_owned(),
                format!("# Owned by the data team.\n{PLAIN_CONFIG}"),
            ),
            (
                PLAIN_CONFIG.to_owned(),
                "[git]\nremote = 'origin'\nbranch = 'main'\n".to_owned(),
            ),
            // Removing a comment from a configuration that already declares a
            // version yields exactly what workspace-mgr would render, but
            // workspace-mgr never renders a declaration that is not higher
            // than the fork point's, so the change is still the user's.
            (commented_declaring, declaring("0.4.0", PLAIN_CONFIG)),
        ] {
            let fixture = Fixture::new(Some(&fork_config));
            let fork = fixture.main.clone();
            fixture.manifest(TASK, 2);
            // An earlier publication carried the user-authorized change.
            fixture.write(CONFIG_NAME, &authorized);
            fixture.stage(&fork, &[TASK, CONFIG_NAME]);
            assert_eq!(
                fixture
                    .reconcile(&fork, &fork, None, true, "0.4.0")
                    .unwrap(),
                None
            );
            let tip = fixture.publish(&fork);
            // A later publication leaves the configuration outside its
            // scopes and keeps the change.
            fixture.write(&format!("{TASK}/notes.md"), "notes\n");
            fixture.stage(&tip, &[TASK]);
            assert_eq!(
                fixture
                    .reconcile(&tip, &fork, None, false, "0.4.0")
                    .unwrap(),
                None
            );
            assert_eq!(fixture.staged_config().unwrap(), authorized);
        }

        // What workspace-mgr itself wrote is recognized by its exact text, so
        // a raise of a commented configuration still withdraws to the fork
        // point's blob, comment included.
        let commented = format!("# Owned by the data team.\n{PLAIN_CONFIG}");
        let fixture = Fixture::new(Some(&commented));
        let fork = fixture.main.clone();
        fixture.manifest(TASK, 3);
        fixture.stage(&fork, &[TASK]);
        fixture
            .reconcile(&fork, &fork, None, false, "0.4.0")
            .unwrap();
        assert_eq!(
            fixture.staged_config().unwrap(),
            declaring("0.4.0", PLAIN_CONFIG)
        );
        let tip = fixture.publish(&fork);
        fixture.manifest(TASK, 2);
        fixture.stage(&tip, &[TASK]);
        assert_eq!(
            fixture
                .reconcile(&tip, &fork, None, false, "0.4.0")
                .unwrap(),
            Some(requirement(
                RequirementChange::Withdraw,
                None,
                Some("0.4.0"),
                None
            ))
        );
        assert_eq!(fixture.staged_config().unwrap(), commented);
    }

    #[test]
    fn authorized_configuration_changes_follow_the_base_branch() {
        let s3 = format!("{PLAIN_CONFIG}\n[s3]\nurl = \"s3://bucket/prefix\"\n");
        let fixture = Fixture::new(Some(PLAIN_CONFIG));
        let fork = fixture.main.clone();
        fixture.manifest(TASK, 3);
        fixture.write(CONFIG_NAME, &s3);
        fixture.stage(&fork, &[TASK, CONFIG_NAME]);
        assert_eq!(
            fixture
                .reconcile(&fork, &fork, None, true, "0.4.0")
                .unwrap(),
            Some(requirement(
                RequirementChange::Raise,
                Some("0.4.0"),
                None,
                Some(3)
            ))
        );
        assert_eq!(fixture.staged_config().unwrap(), declaring("0.4.0", &s3));
        let tip = fixture.publish(&fork);

        // A later release raises main further; the branch's next publication
        // follows it although the configuration is outside its scopes.
        fixture.write(CONFIG_NAME, &declaring("0.5.0", PLAIN_CONFIG));
        let main = fixture.commit();
        fixture.write(&format!("{TASK}/notes.md"), "notes\n");
        fixture.stage(&tip, &[TASK]);
        assert_eq!(
            fixture
                .reconcile(&tip, &main, Some("0.5.0"), false, "0.5.0")
                .unwrap(),
            Some(requirement(
                RequirementChange::Follow,
                Some("0.5.0"),
                Some("0.4.0"),
                Some(3)
            ))
        );
        assert_eq!(fixture.staged_config().unwrap(), declaring("0.5.0", &s3));

        // An authorized configuration that declares less than the base
        // branch, such as a stale checkout's copy, is raised to the base
        // branch's declaration even when no manifest needs it.
        fixture.manifest(TASK, 2);
        fixture.write(CONFIG_NAME, &s3);
        fixture.stage(&tip, &[TASK, CONFIG_NAME]);
        assert_eq!(
            fixture
                .reconcile(&tip, &main, Some("0.5.0"), true, "0.5.0")
                .unwrap(),
            Some(requirement(
                RequirementChange::Follow,
                Some("0.5.0"),
                None,
                None
            ))
        );
        assert_eq!(fixture.staged_config().unwrap(), declaring("0.5.0", &s3));

        // A higher authorized declaration is never lowered.
        let higher = declaring("0.6.0", &s3);
        fixture.write(CONFIG_NAME, &higher);
        fixture.stage(&tip, &[TASK, CONFIG_NAME]);
        assert_eq!(
            fixture
                .reconcile(&tip, &main, Some("0.5.0"), true, "0.6.0")
                .unwrap(),
            None
        );
        assert_eq!(fixture.staged_config().unwrap(), higher);
    }

    #[test]
    fn only_this_tasks_approval_is_offered_for_removal() {
        // Another task's schema 3 manifest reached main, whose declaration
        // was later removed by hand.
        let fixture = Fixture::new(Some(PLAIN_CONFIG));
        fixture.manifest("20260918-110000-merged", 3);
        let main = fixture.commit();
        let other_task = "this build (workspace-mgr 0.3.0) cannot publish 20260918-110000-merged/.workspace-mgr-task.toml, another task's manifest in this publication, because its schema 3 requires workspace-mgr 0.4.0 or newer; update workspace-mgr. Tell the user both versions and ask before updating with `cargo install --locked workspace-mgr`.";
        fixture.manifest(TASK, 2);
        fixture.stage(&main, &[TASK]);
        let error = fixture
            .reconcile(&main, &main, None, false, "0.3.0")
            .unwrap_err()
            .to_string();
        assert_eq!(error, other_task);
        assert_eq!(fixture.staged_config().unwrap(), PLAIN_CONFIG);

        // Removing this task's own approval would not help either.
        fixture.manifest(TASK, 3);
        fixture.stage(&main, &[TASK]);
        let error = fixture
            .reconcile(&main, &main, None, false, "0.3.0")
            .unwrap_err()
            .to_string();
        assert_eq!(error, other_task);

        // A build that reads the schema restores the declaration.
        fixture.manifest(TASK, 2);
        fixture.stage(&main, &[TASK]);
        assert_eq!(
            fixture
                .reconcile(&main, &main, None, false, "0.4.0")
                .unwrap(),
            Some(requirement(
                RequirementChange::Raise,
                Some("0.4.0"),
                None,
                Some(3)
            ))
        );
    }
}

#[cfg(test)]
mod curation_tests {
    use super::*;
    use crate::scaffold::task_readme;

    fn owned(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    #[test]
    fn classifies_symbolic_link_targets_from_the_recorded_target_alone() {
        for (link, target) in [
            ("task/link", "/private/tmp/scratch"),
            ("task/link", "~/scratch"),
            ("task/link", "C:\\scratch"),
            ("task/link", "\\\\server\\share"),
            ("task/link", "../../outside"),
            ("task/link", "./../.."),
            ("link", "../outside"),
            ("task/sub/link", "../../../outside"),
        ] {
            assert!(
                escapes_repository(link, target),
                "{target:?} from {link:?} must be refused"
            );
        }
        for (link, target) in [
            ("task/link", "notes.md"),
            ("task/link", "./notes.md"),
            ("task/link", "sub/notes.md"),
            ("task/link", "sub/"),
            ("task/link", "../sibling"),
            ("task/sub/link", "../../outside"),
            ("task/link", "a:b.txt"),
            ("task/link", ""),
        ] {
            assert!(
                !escapes_repository(link, target),
                "{target:?} from {link:?} must be allowed"
            );
        }
    }

    const TASK: &str = "20260829-170100-task";

    fn tracked(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    #[test]
    fn separates_task_housekeeping_from_task_content() {
        for path in [
            "20260829-170100-task/README.md",
            "20260829-170100-task/.workspace-mgr-task.toml",
            "20260829-170100-task/.gitignore",
            "20260829-170101-other/tools/run.py",
            "shared-area/config.yaml",
            "docs/guide.md",
            "20260829-170100-task",
        ] {
            assert!(!is_task_content(TASK, path), "{path} must not be content");
        }
        for path in [
            "20260829-170100-task/notes.md",
            "20260829-170100-task/tools/run.py",
            "20260829-170100-task/data.bin",
            "20260829-170100-task/data.bin.dvc",
            "20260829-170100-task/data.bin.workspace-mgr-storage.toml",
            "20260829-170100-task/dataset.dvc",
        ] {
            assert!(is_task_content(TASK, path), "{path} must be task content");
        }
    }

    #[test]
    fn a_storage_pointer_keeps_the_boundary_housekeeping_classification() {
        for path in [
            "20260829-170100-task/README.md.dvc",
            "20260829-170100-task/.gitignore.workspace-mgr-storage.toml",
        ] {
            assert!(!is_task_content(TASK, path), "{path} must not be content");
        }
    }

    #[test]
    fn only_additions_and_edits_count_as_publishing_task_content() {
        let projected = tracked(&[
            "20260829-170100-task/README.md",
            "20260829-170100-task/tools/run.py",
        ]);
        assert!(!publishes_task_content(TASK, &[], &[], &projected));
        assert!(!publishes_task_content(
            TASK,
            &owned(&[
                "20260829-170100-task/README.md",
                "20260829-170100-task/.workspace-mgr-task.toml",
            ]),
            &[],
            &projected,
        ));
        assert!(publishes_task_content(
            TASK,
            &owned(&["20260829-170100-task/tools/run.py"]),
            &[],
            &projected,
        ));
        // A path the projection no longer tracks is a deletion.
        assert!(!publishes_task_content(
            TASK,
            &owned(&[
                "20260829-170100-task/notes.md",
                "20260829-170100-task/result.csv",
            ]),
            &[],
            &projected,
        ));
        // Content on its way to S3 never reaches the index, so it is counted
        // from the placement decision instead.
        assert!(publishes_task_content(
            TASK,
            &[],
            &owned(&["20260829-170100-task/expensive.bin"]),
            &projected,
        ));
        // A user-authorized additional scope is not the task's own content.
        assert!(!publishes_task_content(
            TASK,
            &owned(&["shared-area/config.yaml"]),
            &owned(&["shared-area/large.bin"]),
            &tracked(&["shared-area/config.yaml"]),
        ));
    }

    #[test]
    fn a_pristine_readme_survives_a_manifest_title_or_purpose_edit() {
        assert!(is_scaffold_readme(&task_readme("Demo", "Demo purpose")));
        assert!(is_scaffold_readme(&task_readme(
            "Demo v2",
            "Another purpose"
        )));
        assert!(!is_scaffold_readme(&format!(
            "{}\n## Process\n\nRan the analysis.\n",
            task_readme("Demo", "Demo purpose")
        )));
        assert!(!is_scaffold_readme(&format!(
            "# Demo\n\nDemo purpose\n\nExtra prose.\n\n{}",
            task_readme_directory_map()
        )));
        assert!(!is_scaffold_readme(&task_readme_directory_map()));
        assert!(!is_scaffold_readme(""));
    }

    #[test]
    fn detects_a_publication_that_removes_the_last_task_documentation() {
        let projected = tracked(&["20260829-170100-task/result.csv"]);
        assert!(removes_task_documentation(
            TASK,
            &owned(&[
                "20260829-170100-task/notes.md",
                "20260829-170100-task/result.csv",
            ]),
            &projected,
        ));
        assert!(!removes_task_documentation(
            TASK,
            &owned(&["20260829-170100-task/result.csv"]),
            &projected,
        ));
        assert!(!removes_task_documentation(
            TASK,
            &owned(&["docs/guide.md"]),
            &projected,
        ));
    }

    #[test]
    fn warns_only_when_task_content_changes_without_its_documentation() {
        let documentation = owned(&[
            "20260829-170100-task/README.md",
            "20260829-170100-task/notes/process.md",
        ]);
        assert!(documentation_warning(TASK, &documentation, &[], &[]).is_none());
        assert!(
            documentation_warning(
                TASK,
                &documentation,
                &owned(&["20260829-170100-task/README.md"]),
                &[],
            )
            .is_none()
        );
        assert!(
            documentation_warning(
                TASK,
                &documentation,
                &owned(&["shared-area/config.yaml"]),
                &[],
            )
            .is_none()
        );
        assert!(
            documentation_warning(
                TASK,
                &documentation,
                &owned(&[
                    "20260829-170100-task/notes/process.md",
                    "20260829-170100-task/tools/run.py",
                ]),
                &[],
            )
            .is_none()
        );
        let warning = documentation_warning(
            TASK,
            &documentation,
            &owned(&[
                "20260829-170100-task/.gitignore",
                "20260829-170100-task/tools/run.py",
            ]),
            &[],
        )
        .expect("content without documentation warns");
        assert_eq!(warning.code, "task-record-unchanged");
        assert!(warning.message.contains(TASK));
        assert!(
            documentation_warning(
                TASK,
                &documentation,
                &[],
                &owned(&["20260829-170100-task/expensive.bin"]),
            )
            .is_some()
        );
    }

    #[test]
    fn a_local_placement_record_retires_only_content_that_was_published() {
        let boundary = "20260829-170100-task/results.bin";
        let directory = "20260829-170100-task/outputs";
        // `untrack` of a result published in Git removes its payload, and of
        // one published in S3 removes its metadata.
        assert!(retires_published_payload(boundary, boundary, &[boundary]));
        assert!(retires_published_payload(
            boundary,
            boundary,
            &["20260829-170100-task/results.bin.dvc"]
        ));
        assert!(retires_published_payload(
            directory,
            directory,
            &["20260829-170100-task/outputs/a.csv"]
        ));
        // A renamed task removes them where they were published.
        assert!(retires_published_payload(
            boundary,
            "20260829-170000-old/results.bin",
            &["20260829-170000-old/results.bin.dvc"]
        ));
        // A result kept local before it was ever published removes nothing,
        // and neither does a removal of a neighbour that shares a prefix.
        assert!(!retires_published_payload(boundary, boundary, &[]));
        assert!(!retires_published_payload(
            boundary,
            boundary,
            &[
                "20260829-170100-task/results.bin.bak",
                "20260829-170100-task/results.bin2.dvc",
                "20260829-170100-task/other.bin.dvc",
            ]
        ));
        assert!(!retires_published_payload(
            directory,
            directory,
            &["20260829-170100-task/outputs-old/a.csv"]
        ));
    }

    #[test]
    fn only_added_or_changed_files_are_uncommitted_content() {
        let status = |raw: &str| storage_metadata::parse_data_status(raw).unwrap();
        // Removing a file from a directory boundary also reports the directory.
        let removed = status(
            r#"{"committed": {"added": ["out/", "out/a.bin"]}, "uncommitted": {"modified": ["out/"], "deleted": ["out/b.bin"]}}"#,
        );
        assert!(!adds_uncommitted_content(&removed));
        assert!(!adds_uncommitted_content(&status("{}")));
        assert!(!adds_uncommitted_content(&status(
            r#"{"not_in_cache": ["out/a.bin"]}"#
        )));
        // Without the directory's recorded listing, its files are unknown;
        // an unchanged aggregate proves them unchanged.
        assert!(!adds_uncommitted_content(&status(
            r#"{"not_in_cache": ["out/"], "committed": {"added": ["out/"]}, "uncommitted": {"unknown": ["out/b.bin", "out/a.bin"]}}"#
        )));
        for raw in [
            r#"{"uncommitted": {"modified": ["out/"], "added": ["out/c.bin"], "deleted": ["out/b.bin"]}}"#,
            r#"{"uncommitted": {"modified": ["out/", "out/a.bin"]}}"#,
            r#"{"uncommitted": {"modified": ["stored.bin"]}}"#,
            // A changed aggregate over files the engine cannot compare may
            // hide an addition, here `out/c.bin` next to a removal.
            r#"{"not_in_cache": ["out/"], "uncommitted": {"modified": ["out/"], "unknown": ["out/a.bin", "out/c.bin"]}}"#,
            r#"{"uncommitted": {"modified": ["out/"], "unknown": ["out/sub/a.bin"]}}"#,
            r#"{"uncommitted": {"renamed": [{"old": "out/a.bin", "new": "out/b.bin"}]}}"#,
        ] {
            assert!(adds_uncommitted_content(&status(raw)), "{raw}");
        }
    }

    fn usage(status: &str, cleanup_only: bool) -> CloudUsageReport {
        CloudUsageReport {
            status: status.to_owned(),
            publish_allowed: status == "within_limit" || cleanup_only,
            cleanup_only,
            git_history_exceeds_limit: false,
            threshold_bytes: 1_000,
            limit_bytes: 1_000,
            approval: None,
            published: Default::default(),
            projected: Default::default(),
            git_measure: "uncompressed".to_owned(),
            headroom_bytes: 0,
            suggested_limit_bytes: 268_435_456,
            contributors: Vec::new(),
            message: None,
        }
    }

    #[test]
    fn the_record_warning_defers_the_record_only_for_a_cleanup_past_the_limit() {
        let documentation = owned(&["20260829-170100-task/notes/process.md"]);
        let warning = || {
            documentation_warning(
                TASK,
                &documentation,
                &owned(&["20260829-170100-task/results.bin.dvc"]),
                &[],
            )
            .expect("a retirement without documentation warns")
        };
        let plain = warning().message;
        for (status, cleanup_only) in [
            ("within_limit", false),
            ("within_limit", true),
            ("approval_required", false),
        ] {
            assert_eq!(
                defer_record_past_the_limit(warning(), &usage(status, cleanup_only)).message,
                plain,
                "{status} {cleanup_only}"
            );
        }
        let deferred = defer_record_past_the_limit(warning(), &usage("approval_required", true));
        assert_eq!(deferred.code, "task-record-unchanged");
        assert!(deferred.message.starts_with(&plain), "{}", deferred.message);
        assert!(
            deferred
                .message
                .ends_with("record the decision in the first publication the limit allows"),
            "{}",
            deferred.message
        );
    }

    #[test]
    fn batches_pathspec_arguments_without_dropping_any_path() {
        let paths: Vec<String> = (0..5_000)
            .map(|index| format!("20260829-170100-task/data/f{index:05}.txt"))
            .collect();
        let batches = pathspec_batches(&paths);
        assert!(batches.len() > 1);
        for batch in &batches {
            assert!(!batch.is_empty());
            let bytes: usize = batch.iter().map(|path| path.len() + 1).sum();
            assert!(bytes <= PATHSPEC_ARGUMENT_BYTES || batch.len() == 1);
        }
        let flattened: Vec<&String> = batches.iter().flat_map(|batch| batch.iter()).collect();
        assert_eq!(flattened.len(), paths.len());
        assert!(flattened.iter().zip(paths.iter()).all(|(a, b)| *a == b));
        assert!(pathspec_batches(&[]).is_empty());
        let single = owned(&["a"]);
        assert_eq!(pathspec_batches(&single).len(), 1);
    }

    fn rule(source: &str, pattern: &str, path: &str) -> IgnoreRule {
        IgnoreRule {
            source: source.to_owned(),
            pattern: pattern.to_owned(),
            path: path.to_owned(),
        }
    }

    #[test]
    fn only_a_rule_the_publication_does_not_carry_is_machine_local() {
        let rules = [
            rule(".gitignore", ".DS_Store", "20260829-170100-task/.DS_Store"),
            rule(
                "20260829-170100-task/.gitignore",
                "*.tmp",
                "20260829-170100-task/scratch.tmp",
            ),
            rule(
                "/home/dev/.config/git/ignore",
                "*.scratch",
                "20260829-170100-task/notes.scratch",
            ),
            rule(".git/info/exclude", "bulk/", "20260829-170100-task/bulk/"),
        ];
        let carried = tracked(&[".gitignore", "20260829-170100-task/.gitignore"]);

        let machine_local = machine_local_ignores(&rules, &carried);

        assert_eq!(
            machine_local
                .iter()
                .map(|rule| rule.source.as_str())
                .collect::<Vec<_>>(),
            vec!["/home/dev/.config/git/ignore", ".git/info/exclude"]
        );
        // A negated rule decides that the path is not ignored, so it hides
        // nothing even when its own file is untracked.
        let negated = [rule(
            "vendor/.gitignore",
            "!keep.log",
            "20260829-170100-task/keep.log",
        )];
        assert!(machine_local_ignores(&negated, &BTreeSet::new()).is_empty());
    }

    #[test]
    fn a_rule_the_product_itself_ships_is_never_machine_local() {
        // The generated root file is unpublished between `manage` and the first
        // scaffold publication, and on macOS a `.DS_Store` appears in a browsed
        // directory on its own. Refusing there would block the bootstrap the
        // guide prescribes, with no remedy the task could apply.
        let rules = product_ignore_rules()
            .map(|pattern| {
                rule(
                    ROOT_IGNORE_NAME,
                    pattern,
                    &format!("20260829-170100-task/{}", pattern.trim_end_matches('/')),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(rules.len(), product_ignore_rules().count());
        assert!(machine_local_ignores(&rules, &BTreeSet::new()).is_empty());

        // Only the product's own list, and only in the file the product owns.
        let rules = [
            rule(
                ROOT_IGNORE_NAME,
                "*.scratchlog",
                "20260829-170100-task/run.scratchlog",
            ),
            rule(
                "vendor/.gitignore",
                ".DS_Store",
                "20260829-170100-task/vendor/.DS_Store",
            ),
        ];
        assert_eq!(
            machine_local_ignores(&rules, &BTreeSet::new())
                .iter()
                .map(|rule| rule.pattern.as_str())
                .collect::<Vec<_>>(),
            vec!["*.scratchlog", ".DS_Store"]
        );
    }

    #[test]
    fn a_refusal_names_the_rule_its_source_and_both_fixes() {
        let rules = (0..7)
            .map(|index| {
                rule(
                    ".git/info/exclude",
                    "bulk/",
                    &format!("20260829-170100-task/bulk{index}/"),
                )
            })
            .collect::<Vec<_>>();
        let machine_local = machine_local_ignores(&rules, &BTreeSet::new());

        let message = untracked_ignore_message(&machine_local, "`20260829-170100-task/.gitignore`");

        assert!(
            message.contains("\"20260829-170100-task/bulk0/\""),
            "{message}"
        );
        assert!(message.contains("by rule \"bulk/\""), "{message}");
        assert!(message.contains("in \".git/info/exclude\""), "{message}");
        assert!(message.contains(", and 2 more"), "{message}");
        assert!(
            !message.contains("20260829-170100-task/bulk5/"),
            "the list is capped: {message}"
        );
        assert!(
            message.contains("`20260829-170100-task/.gitignore`")
                && message.contains(REPOSITORY_IGNORE_MODULE),
            "{message}"
        );
        // The fix inside the task's own write boundary is the one the message
        // leads with, and the repository layer states its cost rather than
        // reading as an equally cheap alternative.
        assert!(
            message.contains("stays inside this task's write boundary"),
            "{message}"
        );
        assert!(
            message
                .contains("shared root paths whose change needs the user's explicit authorization")
                && message.contains("published on the shared branch"),
            "{message}"
        );
        let single = machine_local_ignores(&rules[..1], &BTreeSet::new());
        assert!(!untracked_ignore_message(&single, "a scope").contains("more"));
    }

    #[test]
    fn bulk_publication_warns_above_either_threshold_and_stays_silent_below() {
        assert!(bulk_publication_warning(BULK_PUBLICATION_FILES, BULK_PUBLICATION_BYTES).is_none());
        assert!(bulk_publication_warning(0, 0).is_none());
        let many = bulk_publication_warning(BULK_PUBLICATION_FILES + 1, 1_024)
            .expect("one file above the file threshold warns");
        assert_eq!(many.code, "bulk-publication");
        assert!(many.message.contains(&BULK_PUBLICATION_FILES.to_string()));
        let large = bulk_publication_warning(1, BULK_PUBLICATION_BYTES + 1)
            .expect("one byte above the byte threshold warns");
        assert_eq!(large.code, "bulk-publication");
        // The threshold is read by an agent deciding whether it is close to it,
        // so it carries the unit the rest of the policy states sizes in.
        assert!(
            large.message.contains(&format!(
                "{BULK_PUBLICATION_MIB} MiB ({BULK_PUBLICATION_BYTES} bytes)"
            )),
            "{}",
            large.message
        );
        assert!(large.message.contains("rather than a refusal"));
    }
}

/// The refusal of content that only a machine-local rule hides, with the
/// rules named by the Git library.
#[cfg(all(test, unix))]
mod ignore_query_tests {
    use super::*;
    use crate::git::twin;

    const TASK: &str = "20260918-120000-approved";

    struct Fixture {
        _temp: tempfile::TempDir,
        repo: GitRepo,
        index: PathBuf,
        /// The file `core.excludesFile` names in the repository's own
        /// configuration.
        user: PathBuf,
        base: String,
    }

    impl Fixture {
        /// A repository whose `main` holds a root ignore file and a task
        /// with an ignore file of its own.
        fn new(format: &str, fold: bool) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let directory = temp.path().canonicalize().unwrap();
            let root = directory.join("repo");
            fs::create_dir(&root).unwrap();
            let repo = GitRepo::at(root);
            let object_format = format!("--object-format={format}");
            repo.run(["init", "-q", "-b", "main", &object_format])
                .unwrap();
            let user = directory.join("user.ignore");
            fs::write(&user, "").unwrap();
            for (key, value) in [
                ("user.name", "workspace-mgr test"),
                ("user.email", "test@example.invalid"),
                ("commit.gpgsign", "false"),
                ("core.ignoreCase", if fold { "true" } else { "false" }),
                ("core.excludesFile", user.to_str().unwrap()),
            ] {
                repo.run(["config", key, value]).unwrap();
            }
            let mut fixture = Self {
                index: directory.join("index"),
                _temp: temp,
                repo,
                user,
                base: String::new(),
            };
            fixture.write("README.md", "base\n");
            fixture.write(".gitignore", "# shared\n*.shared\n");
            fixture.write(&format!("{TASK}/README.md"), "task\n");
            fixture.write(&format!("{TASK}/.gitignore"), "*.own\n");
            fixture.repo.run(["add", "-A"]).unwrap();
            fixture.repo.run(["commit", "-q", "-m", "base"]).unwrap();
            let head = fixture.repo.run(["rev-parse", "HEAD"]).unwrap();
            fixture.base = head.stdout.trim().to_owned();
            fixture
        }

        fn write(&self, path: &str, content: &str) {
            let path = self.repo.root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        fn exclude(&self, content: &str) {
            self.write(".git/info/exclude", content);
        }

        fn user(&self, content: &str) {
            fs::write(&self.user, content).unwrap();
        }

        /// Builds the private index as a publication does and asks.
        fn check(&self) -> std::result::Result<Vec<String>, String> {
            let _ = fs::remove_file(&self.index);
            self.repo
                .run_with_index(&self.index, ["read-tree", &self.base], None, true)
                .unwrap();
            self.repo
                .run_with_index(&self.index, ["add", "-A", "--", TASK], None, true)
                .unwrap();
            self.check_staged()
        }

        fn check_staged(&self) -> std::result::Result<Vec<String>, String> {
            let scopes = [TASK.to_owned()];
            let task = task();
            check_untracked_ignore_sources(&self.repo, &self.index, &scopes, &task)
                .map_err(|error| error.to_string())
        }
    }

    fn task() -> ResolvedTask {
        ResolvedTask {
            manifest_path: PathBuf::from(format!("{TASK}/{TASK_MANIFEST_NAME}")),
            kind: TaskKind::Deliverable,
            task_id: TASK.to_owned(),
            slug: "approved".to_owned(),
            task_path: Some(TASK.to_owned()),
            branch: "codex/approved".to_owned(),
            title: "Approved".to_owned(),
            purpose: "Check the ignore rules.".to_owned(),
            remote: "origin".to_owned(),
            base_branch: "main".to_owned(),
            shared_head: String::new(),
            additional_scopes: Vec::new(),
            cloud_usage_approval: None,
            archive_completion: None,
        }
    }

    fn hidden(path: &str, pattern: &str, source: &str) -> String {
        format!(
            "{:?} by rule {pattern:?} in {source:?}",
            format!("{TASK}/{path}")
        )
    }

    /// The part of a refusal that names the rules.
    fn named(refusal: &str) -> &str {
        let (_, rest) = refusal.split_once("out of review: ").unwrap();
        rest.split_once("; put the rule in ").unwrap().0
    }

    fn each(body: impl Fn(&Fixture, bool)) {
        for format in ["sha1", "sha256"] {
            for fold in [false, true] {
                body(&Fixture::new(format, fold), fold);
            }
        }
    }

    #[test]
    fn rules_the_publication_carries_hide_content() {
        if !twin::alone!() {
            return;
        }
        each(|fixture, _| {
            fixture.write(&format!("{TASK}/a.own"), "by the task\n");
            fixture.write(&format!("{TASK}/deep/b.shared"), "by the root\n");
            let ignored = fixture.check().unwrap();
            assert_eq!(ignored, [format!("{TASK}/a.own"), format!("{TASK}/deep/")]);
            // A rule the task adds travels with the task.
            fixture.write(&format!("{TASK}/.gitignore"), "*.own\n*.new\n");
            fixture.write(&format!("{TASK}/c.new"), "by the new rule\n");
            assert_eq!(fixture.check().unwrap().len(), 3);
        });
    }

    #[test]
    fn a_root_rule_that_is_not_published_is_refused_unless_the_product_wrote_it() {
        if !twin::alone!() {
            return;
        }
        each(|fixture, _| {
            fixture.write(".gitignore", "# shared\n*.shared\n.DS_Store\n*.mine\n");
            fixture.write(&format!("{TASK}/.DS_Store"), "product rule\n");
            fixture.write(&format!("{TASK}/a.shared"), "published rule\n");
            fixture.write(&format!("{TASK}/b.mine"), "unpublished rule\n");
            let refusal = fixture.check().unwrap_err();
            // The published rule stands in a file that differs from the
            // publication, so it is not carried either.
            assert_eq!(
                named(&refusal),
                [
                    hidden("a.shared", "*.shared", ".gitignore"),
                    hidden("b.mine", "*.mine", ".gitignore"),
                ]
                .join(", ")
            );
            assert!(
                refusal.contains(&format!("`{TASK}/.gitignore`")),
                "{refusal}"
            );
        });
    }

    #[test]
    fn rules_of_the_machine_are_named_with_their_source() {
        if !twin::alone!() {
            return;
        }
        each(|fixture, fold| {
            fixture.exclude("*.local\n");
            fixture.user("*.user\n*.UPPER\n");
            fixture.write(&format!("{TASK}/a.local"), "info/exclude\n");
            fixture.write(&format!("{TASK}/b.user"), "the file of the user\n");
            fixture.write(&format!("{TASK}/c.upper"), "only when case is folded\n");
            let refusal = fixture.check().unwrap_err();
            let user = fixture.user.to_str().unwrap();
            let mut expected = vec![
                hidden("a.local", "*.local", ".git/info/exclude"),
                hidden("b.user", "*.user", user),
            ];
            if fold {
                expected.push(hidden("c.upper", "*.UPPER", user));
            }
            assert_eq!(named(&refusal), expected.join(", "));
        });
    }

    #[test]
    fn a_negated_rule_and_collapsed_directories_are_resolved_alike() {
        if !twin::alone!() {
            return;
        }
        each(|fixture, _| {
            fixture.exclude("*.log\n!kept/\n!keep.log\nbuild/\n");
            fixture.write(&format!("{TASK}/kept/a.log"), "below a negated rule\n");
            fixture.write(&format!("{TASK}/keep.log"), "included again\n");
            fixture.write(&format!("{TASK}/build/x"), "below a directory rule\n");
            fixture.write(&format!("{TASK}/logs/b.log"), "decided by no rule\n");
            fixture.write(&format!("{TASK}/logs/c.log"), "decided by no rule\n");
            let refusal = fixture.check().unwrap_err();
            assert_eq!(
                named(&refusal),
                [
                    hidden("build/", "build/", ".git/info/exclude"),
                    hidden("kept/a.log", "*.log", ".git/info/exclude"),
                    hidden("logs/b.log", "*.log", ".git/info/exclude"),
                    hidden("logs/c.log", "*.log", ".git/info/exclude"),
                ]
                .join(", ")
            );
            // What the refusal is made of: a negated rule is a rule, and
            // a directory named with its slash that only a negated rule or
            // no rule matches gives none.
            let paths = ["keep.log", "kept/", "logs/", "build/", "README.md"]
                .map(|path| format!("{TASK}/{path}"));
            let library =
                resolve_ignore_rules(&fixture.repo, &paths).map_err(|error| error.to_string());
            let rule = |path: &str, pattern: &str| IgnoreRule {
                source: ".git/info/exclude".to_owned(),
                pattern: pattern.to_owned(),
                path: format!("{TASK}/{path}"),
            };
            assert_eq!(
                library.unwrap(),
                [rule("keep.log", "!keep.log"), rule("build/", "build/"),]
            );
        });
    }

    #[test]
    fn a_blank_pattern_in_a_task_file_changes_nothing() {
        if !twin::alone!() {
            return;
        }
        each(|fixture, _| {
            fixture.write(&format!("{TASK}/.gitignore"), "*.own\r\n\r\n*.more\r\n");
            fixture.exclude("*.local\n");
            fixture.write(&format!("{TASK}/a.own"), "carried\n");
            fixture.write(&format!("{TASK}/b.more"), "carried\n");
            assert_eq!(fixture.check().unwrap().len(), 2);
            fixture.write(&format!("{TASK}/c.local"), "not carried\n");
            let refusal = fixture.check().unwrap_err();
            assert_eq!(
                named(&refusal),
                hidden("c.local", "*.local", ".git/info/exclude")
            );
        });
    }

    #[test]
    fn a_task_file_edited_after_staging_is_not_carried() {
        if !twin::alone!() {
            return;
        }
        each(|fixture, _| {
            fixture.write(&format!("{TASK}/a.own"), "carried\n");
            fixture.write(&format!("{TASK}/b.later"), "staged before the rule\n");
            assert_eq!(fixture.check().unwrap(), [format!("{TASK}/a.own")]);
            fixture.write(&format!("{TASK}/.gitignore"), "*.own\n*.later\n*.late\n");
            fixture.write(&format!("{TASK}/c.late"), "hidden by the edit\n");
            let refusal = fixture.check_staged().unwrap_err();
            let source = format!("{TASK}/.gitignore");
            assert_eq!(
                named(&refusal),
                [
                    hidden("a.own", "*.own", &source),
                    hidden("c.late", "*.late", &source),
                ]
                .join(", ")
            );
        });
    }

    #[test]
    fn more_rules_than_a_refusal_names_are_counted_alike() {
        if !twin::alone!() {
            return;
        }
        each(|fixture, _| {
            let rules = REPORTED_UNTRACKED_IGNORE_SOURCES + 2;
            let patterns: Vec<String> = (0..rules).map(|rule| format!("*.e{rule}")).collect();
            fixture.user(&format!("{}\n", patterns.join("\n")));
            for rule in 0..rules {
                fixture.write(&format!("{TASK}/f.e{rule}"), "hidden\n");
            }
            let refusal = fixture.check().unwrap_err();
            let user = fixture.user.to_str().unwrap();
            let listed: Vec<String> = (0..REPORTED_UNTRACKED_IGNORE_SOURCES)
                .map(|rule| hidden(&format!("f.e{rule}"), &format!("*.e{rule}"), user))
                .collect();
            assert_eq!(
                named(&refusal),
                format!("{}, and 2 more", listed.join(", "))
            );
        });
    }

    /// Machine-local rules that the process would once read otherwise than
    /// Git: each is named, or the publication is refused as a setup that is
    /// not handled. None lets the hidden content pass.
    #[test]
    fn a_rule_read_otherwise_than_git_never_lets_hidden_content_pass() {
        if !twin::alone!() {
            return;
        }
        for format in ["sha1", "sha256"] {
            // The last line of `info/exclude` ends in a carriage return.
            let fixture = Fixture::new(format, false);
            fixture.exclude("*.local\r");
            fixture.write(&format!("{TASK}/a.local"), "hidden\n");
            let refusal = fixture.check().unwrap_err();
            let source = ".git/info/exclude";
            assert_eq!(named(&refusal), hidden("a.local", "*.local", source));

            // Folded case and a class Git does not fold as the library does.
            let fixture = Fixture::new(format, true);
            fixture.user("[!X]y\n");
            fixture.write(&format!("{TASK}/xy"), "hidden\n");
            let refusal = fixture.check().unwrap_err();
            assert!(refusal.contains("unsupported Git setup"), "{refusal}");

            // A carried rule of that kind in front of a machine-local one.
            let mut fixture = Fixture::new(format, true);
            fixture.write(&format!("{TASK}/.gitignore"), "*.own\n[D]ata.log\n");
            fixture.repo.run(["add", "-A"]).unwrap();
            fixture.repo.run(["commit", "-q", "-m", "rule"]).unwrap();
            fixture.base = fixture.repo.run(["rev-parse", "HEAD"]).unwrap().stdout;
            fixture.base = fixture.base.trim().to_owned();
            fixture.user("*.log\n");
            fixture.write(&format!("{TASK}/Data.log"), "hidden\n");
            let refusal = fixture.check().unwrap_err();
            assert!(refusal.contains("unsupported Git setup"), "{refusal}");
        }
    }

    /// A path Git lists as ignored that no rule the process reads hides is
    /// refused, whatever made the two part.
    #[test]
    fn a_listed_path_no_rule_explains_is_refused() {
        let listed = vec![format!("{TASK}/a"), format!("{TASK}/d/")];
        let rules = vec![IgnoreRule {
            source: ".gitignore".to_owned(),
            pattern: "!a".to_owned(),
            path: format!("{TASK}/a"),
        }];
        assert_eq!(unhidden(&listed, &rules), listed);
        let refusal = refuse_unexplained(&listed).unwrap_err().to_string();
        assert!(
            refusal.contains(&format!("{:?} and 1 more", listed[0])),
            "{refusal}"
        );
        assert!(refuse_unexplained(&[]).is_ok());
    }
}
