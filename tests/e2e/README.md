# End-to-end test

[`COVERAGE.md`](COVERAGE.md) is the auditable coverage contract: it separates
cross-service invariants that must run here from parser permutations and fault
injection that are intentionally kept in isolated integration tests.

`run.py` treats the compiled CLI as an external program and exercises the public
lifecycle against two local network services:

- a versioned MinIO bucket through the S3 API;
- a bare repository through `git daemon`, including an intentional server-side
  rejection.

The scenario covers native-engine setup, repository management,
instructions, diagnostics, task creation, storage status, explicit Git and S3
placement, published task slug rename with stable branch/PR identity and exact
S3 hydration, aggregate boundary sizing, tiny-S3 warnings, the semantic review
band, automatic placement, reset, hydrate, move, scoped plan and publish,
configuration drift and repair, disabled-versioning refusal before upload,
first-adoption instruction collisions, automatic preservation of repository ignore rules and scaffold reconciliation,
infrastructure task scaffolding with an explicit private manifest in the shared
`main` checkout, scoped publication without shared-index changes, and stable
publication of a deleted infrastructure file scope,
deliverable and infrastructure task discard with branch/private-state cleanup,
declared shared-scope restoration without deleting the shared repository, and
permanent unreferenced S3-path deletion,
fixed policy with a minimal Git/S3-only public configuration,
Git-to-S3 and S3-to-Git transitions, explicit remove, delete/move/rename purge,
failure ordering, successful and rolled-back
ordinary Git/S3 shared-checkout refresh, fresh-clone hydration, missing exact S3
versions, the per-task cloud-usage gate at the real 1 GiB threshold (version-aware
usage accounting, refusal before any cloud write, an approval recorded in the
task manifest, a plan within the approved limit clearing the pending decision,
and the publication's commit trailers and raised repository minimum version),
the network minimum-version guard for refresh, plan, and publish, cross-process
locks, alternate checkouts, and network non-fast-forwards.
It checks that placement commands never write either remote, that S3 object
versions exist before the corresponding Git ref, and that remote failure cannot
produce a Git commit pointing to missing content. Every command and assertion is
recorded in `evidence.jsonl`.

A Git remote that fails (refused, unauthorized, not found, silent, or answering
with something that is no repository) is not part of the scenario: the section
"Failures of the Git remote" of `COVERAGE.md` names the isolated tests that
cover it and what no test covers.

`scripts/test_archive_s3.py` adds a separate complete-history archive scenario.
It uses the same real Git/MinIO services and a feature-gated synthetic GitHub
merge response. It checks a fresh unmaterialized clone, standalone and directory
version bindings, superseded payloads, retired keys, delete markers, failed Git
push and repaired metadata retry, prefix protection through merge, complete
old-prefix retirement of data versions and delete markers, refusal to finish
while unmapped concurrent history remains, lossless cancellation with copied
versions and markers removed, and historical Git hydration through the durable
registry without recreating the old prefix. CI runs it after the production
lifecycle using a `test-storage` binary and its own bucket and evidence directory.

GitHub Actions owns the MinIO process, verifies its pinned official binary's
SHA-256 checksum, and installs an isolated S3 verification client. The test owns only newly created repositories, buckets, caches, and
refs under its runner directory. It never reads developer configuration or
credentials.
