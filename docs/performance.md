# Performance and verification

Performance changes retain the existing control-plane and storage integrity
checks. Their aim is to share work within one operation, batch Git requests, and
run independent computation or network requests concurrently.

## Shared work

- Git trees and immutable blobs are read inside the process by the Git
  library, and with `ls-tree -z` and `cat-file --batch` where the library
  leaves the read to `git` (see
  [Git access](architecture.md#queries-answered-in-the-process)).
  Blob IDs, modes, framing, missing objects, and requested paths are checked.
  Index removal and staging use NUL-delimited batches, including unusual paths.
- Refresh compares overlay paths with bounded literal tree and filtered hash
  batches, then materializes approved ordinary Git paths with one NUL-delimited
  `checkout-index` request. Executable modes, symlinks, filters and overlay
  conflicts remain checked. Temporary historical worktrees load their exact
  index and check out only storage controls, avoiding unrelated payloads and
  their smudge filters.
- Git's version is asked once per process, with one `git version` before the
  first Git command; a command that runs no Git, such as a help page, does not
  ask. A local read that the library answers starts no Git process, except
  that Git is asked once per repository and process whether it starts with
  the configuration it finds (one `rev-parse`). A ref update, a loose object
  write, a config read and a remote URL start none either, except that Git is
  asked once per repository and process for its configuration (one `config
  --list`). The process counts of ref deletions, commits, index and work-tree
  operations and network operations are unchanged.
- Cache routing is discovered once per engine or verification phase. Every candidate still receives
  its path traversal, file type, size, and checksum checks. Directory manifests
  are parsed once and remote version inventories are shared across their entries.
  Publish revalidates between status, record, upload, and final verification;
  hashes are not shared across those transaction boundaries. Legacy YAML paths
  retain their separate normalization and hash-selection compatibility checks.
- Hashes are reused only within a verification phase. On Unix, reuse requires the
  same device, inode, size, nanosecond modification time, and change time. The open
  descriptor and pathname are checked before and after reading. Other platforms
  do not reuse a hash on the strength of file metadata alone.
- Full verification computes raw MD5, legacy normalized MD5, and SHA256 in one
  pass. Status checks that need only MD5 do not pay for SHA256. The legacy text
  normalization heuristic and its chunk boundaries remain unchanged.
- Upload workers do not modify manifests. Completed exact-version bindings are
  merged once and saved atomically. Failed or interrupted uploads retain their
  durable ownership journals for recovery.

## Concurrency

Local hashing and cache validation use the available CPU parallelism. Nested
directory jobs share that budget rather than creating a pool per file. Exact
remote reads, doctor object checks, and independent scoped inventories use at
most 16 workers. Uploads use four object workers and up to four multipart workers
per object. These limits bound open files, connections, and memory.
Doctor splits its registry worker budget between independent sources and their
version histories, keeping the combined network concurrency at most 16.

Unarchived object retirement batches its exact versions with S3 `DeleteObjects`,
up to 1,000 per request, while retaining the ancestor registry checks and final
version inventory. Every response must cover the requested exact key/version
pairs once; HTTP 200 with an item error fails the operation. A regression fixture
retires 2,005 versions in three requests and proves that partial failure can be
retried without deleting neighboring objects. Archive retirement validates
the complete published receipt, canonical registry, Git binding and
destination history once per source prefix, with one HEAD per destination
version from a pool of 32 requests shared by the whole run. Before each
further batch of at most 1,000 exact versions and once after mutation it
lists the destination again and requires every row (key, version ID, size,
ETag, delete-marker kind, current flag) to equal the verified ones, reads the
registry again and has the Git remote confirm the binding and shared branch.
A failed HEAD ends the pass instead of reading the rest of the inventory. An
exact deletion that fails transiently is sent again up to four more times,
and only for the versions the provider did not acknowledge.
Pre-versioning `null` source versions use freshly guarded single-version
deletion. A final source inventory runs after the destination checks, so new
source writes remain pending. Cancellation retains its per-version ownership
and journal protocol.

Cleanup runs up to eight unrelated source-prefix groups at once
(`GROUP_WORKERS`); a prefix inside another one, or archived onward from
another archive's destination, waits for it, and batches of other retired
versions follow one at a time. One storage client, one bucket-versioning check
and one fetch of the shared branch serve the whole run, and groups that need
the Git remote's refs at the same moment share one answer that was requested
after each of them asked. A fetch or ref listing that cannot reach the remote
is repeated up to three times; a ref listing is stopped after 60 seconds and a
fetch after 10 minutes (`GIT_LISTING_LIMIT`, `GIT_FETCH_LIMIT`), so a remote
that never answers holds a question for a little over 4 or 40 minutes.

Cleanup saves each confirmed source-prefix group atomically as it finishes,
keeping generic and receipt aliases of the same physical version together.
Generic cleanup groups have at most 1,000 queued records. An interrupted or
failed group remains retryable and does not stop unrelated groups, while
previous checkpoints survive. No further group starts once eight groups in a
row could not reach the storage provider or the Git remote, or once a
checkpoint could not be saved. Refresh preserves the successful Git result and
reports cleanup errors, durable pending versions and prefixes in JSON; group
progress goes to stderr.

A receipt whose source prefix was listed empty is recorded in the private
`.workspace-mgr/local/s3-purge-clean.json` under the SHA-256 of its body. For
seven days an unchanged receipt is not queued or verified again, so a refresh
with nothing to clean sends no cleanup request for it. After seven days, or
when the file is deleted, the prefix is verified again in full.

Task rename uses the same server-side history copy as archive at publication.
Unchanged copied payloads require no client payload transfer. Active renamed
tasks retain normal reconciliation for later edits. This marked receipt requires
CLI 0.8.11; ordinary archive receipts continue to require 0.8.10.

Pagination within a single inventory remains ordered. Archive copies retain
their mutation order because lost-response recovery and version ownership depend
on it. Compressed Git usage accounting retains `pack.threads=1`: changing its
packing result would also change quota approval decisions. These are correctness
constraints, not unchecked performance shortcuts.

Archive and task-rename publication copies up to 16 versions of different
objects at once (`COPY_WORKERS`), one standard S3 `CopyObject` request each.
The versions of one object, delete markers, multipart copies and versions over
256 MiB are written one at a time, so an object's history keeps its order. One
Git claim read covers a batch, and the journal is saved once before a batch is
sent and once after its answers.

## Shared exact-version verification

Schema 2 manifests record a verified association between raw-byte SHA256 and an
exact endpoint, bucket, key and non-null VersionId. Local files are checked
against this shared record. Remote verification checks the immutable version's
existence, scope, physical size and ETag, while retaining the layout and
transaction inventories. It does not download the payload, even when the
provider exposes only CRC checksums. Verification records do not expire by time;
changes to bytes or storage identity require a new record.
The record repeats its exact VersionId and must match its enclosing version
binding. Bound schema 2 cache entries use `objects/sha256/`; MD5 remains the
logical checksum and the routing identity of older or unbound cache entries.

New uploads establish the association through signed payload SHA256 and
Content-MD5 checks, bounded ordered multipart completion where needed, and an
exact-version metadata check. Source SHA256 is checked against the bytes being
uploaded; interrupted uploads retain evidence of the verified transfer in their
private ownership journal. A journal from an older release cannot acquire this
status merely because its ownership token or VersionId still exists.

`manage` upgrades schema 1 bindings once, after establishing the raw-byte
association. A reliable provider checksum can avoid reading the remote payload;
bindings lacking suitable evidence use the previous streamed verification path.
Dry runs list pending upgrades without downloading file payloads. Historical
schema 1 manifests continue to use the compatibility path below.

## Legacy S3 checksum verification

For schema 1, doctor requests `HeadObject` for the exact version with
`ChecksumMode=ENABLED`.
It accepts a correctly encoded `FULL_OBJECT` MD5 to verify an unmaterialized
raw-MD5 manifest. When local bytes are present, skipping GET requires a matching
`FULL_OBJECT` SHA256 of those checked raw bytes; matching MD5 alone retains the
literal byte comparison. The local manifest checksum is still checked, including
normalized MD5. A regression test verifies a [public MD5 collision pair](https://www.mscs.dal.ca/~selinger/md5collision/)
and proves its differing local and remote bytes are detected. A SHA256 alone
cannot prove an unmaterialized MD5 manifest. ETags and arbitrary user metadata
are not checksum evidence.

CRC checksums, composite checksums, unavailable or malformed checksums, and
normalization ambiguities fall back to a full exact-version GET. The GET is
streamed through the combined hash calculation and local byte comparison; it no
longer creates and rereads a temporary payload file. Both paths retain size,
ETag, exact version, layout, and before/after inventory checks. Local metadata
and payload generation snapshots are also checked after the audit. Provider
digest equality is a cryptographic checksum proof, with the collision limits of
the underlying algorithm.

New uploads to official AWS S3 HTTPS endpoints also send a provider-validated SHA256
alongside the existing MD5 and request signing, using the same local digest.
Custom S3 endpoints, including B2, use the signed SHA256 and Content-MD5 upload
protocol; schema 2 records the resulting verified version association without
depending on a remotely retrievable SHA256 header. A read-only probe of two
existing B2 objects returned only `FULL_OBJECT` CRC32 through S3. Schema 1 objects
with that response retain streamed verification until they are upgraded. No B2
Native API is used; the backend remains `s3`.

An upload response must identify the exact version before the signed transfer
can establish its proof. If that response is lost, the ownership token locates
a recovery candidate but does not prove its content: an offered full-object
SHA256 or an exact-version read must verify the candidate first. This recovery
does not change the metadata-only verification of already proven schema 2
bindings.

Protocol references: [AWS HeadObject](https://docs.aws.amazon.com/AmazonS3/latest/API/API_HeadObject.html),
[AWS PutObject](https://docs.aws.amazon.com/AmazonS3/latest/API/API_PutObject.html),
[AWS GetObjectAttributes](https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetObjectAttributes.html),
[AWS DeleteObjects](https://docs.aws.amazon.com/AmazonS3/latest/API/API_DeleteObjects.html),
[B2 S3 DeleteObjects](https://www.backblaze.com/apidocs/s3-delete-objects).

## Measurements

The initial read-only diagnosis used release 0.8.4 in Sunnyvale's
`biocorda-workspace`. Its manifests declared 13,953 entries totaling 3.881 GiB;
13,851 entries had exact remote bindings. A full doctor was still running at
the 30-second diagnostic limit and had read about 4.56 GB locally without
printing a result. This is a bounded observation, not its total runtime.

An isolated macOS Git microbenchmark checked identical file sets and blob bytes:

| Work on 1,000 files | Previous sequence | Batched sequence |
| --- | --- | --- |
| Index removal | 1,001 Git processes, 17.3338 s | 2 processes, 0.0362 s |
| Immutable metadata reads | 1,000 processes, 17.2404 s | 2 processes, 0.0295 s |

These measure the specific subprocess sequences, not complete plan or publish
latency. Integration tests were also running during the measurement.

The reproducible [doctor benchmark](../scripts/benchmark-doctor.py) runs complete
CLI audits against a temporary loopback S3 fixture. It verifies the official
release archive's SHA256 before comparison and uses isolated Git/AWS configuration
with dummy credentials. Each case has 128 materialized objects of 64 KiB and
20 ms delay per HEAD or payload GET. These measurements used schema 1 manifests
before the schema 2 upgrade. The official release 0.8.5 was compared with
the optimized working-tree debug build after that rebuild, with no concurrent
build or test work. Release 0.8.5's doctor storage source is unchanged from 0.8.4.

| Provider checksum | Release time | Current time | Payload GETs, release → current | Peak concurrency, release → current |
| --- | --- | --- | --- | --- |
| CRC32 only | 4.8413 s | 0.9691 s | 128 → 128 | 1 → 16 |
| FULL_OBJECT SHA256 | 4.8355 s | 0.7415 s | 128 → 0 | 1 → 16 |

All four audits reported the same 128 expected objects and no integrity issues.
The CRC32 case downloaded the full 8 MiB in both builds; the SHA256 case reduced
payload downloads from 8 MiB to zero. The fixture uses one metadata boundary and
does not demonstrate history batching or real B2 throughput. Scratch payload
bytes are an estimate from the implementation, not filesystem instrumentation.
These runs were about 4.86× faster for CRC32 and 6.26× faster for SHA256.
An earlier run against release 0.8.4 during concurrent integration tests measured
6.5478 → 2.7182 s for CRC32 and 6.2707 → 2.4405 s for SHA256; background load
affects these timings.
Updated full-workspace timings require a stable target workspace and are not
inferred from these benchmarks.

Local reads through the Git library were measured against the same reads
through the `git` executable on an Apple M4 with macOS 27.2 and Git 2.54.0, in
a release build, on a repository with 1,000 small blobs in 20 directories and
1,000 refs (`bench_backends` in `src/git/backend_tests.rs`; run it with
`cargo test --release --all-features bench_backends -- --ignored --nocapture`):

| Query, time per call | `git`, loose | Library, loose | `git`, packed | Library, packed |
| --- | --- | --- | --- | --- |
| Blob content by ID | 8.4 ms | 0.27 ms | 6.5 ms | 0.37 ms |
| 1,000 blobs in one batch | 61 ms | 44 ms | 9.8 ms | 2.2 ms |
| ID of an existing ref | 6.2 ms | 0.18 ms | 5.9 ms | 0.28 ms |
| ID of an absent ref (left to `git`) | 5.9 ms | 6.2 ms | 6.2 ms | 6.3 ms |
| Tree entry at a path | 6.7 ms | 0.36 ms | 6.9 ms | 0.38 ms |
| File content at a revision | 13.4 ms | 0.56 ms | 13.5 ms | 0.75 ms |
| Recursive listing of 1,000 files, no sizes | 8.1 ms | 1.4 ms | 7.8 ms | 0.71 ms |
| Common Git directory | 5.8 ms | 0.14 ms | 5.8 ms | 0.17 ms |
| Ancestry over 20 commits | 7.6 ms | 0.97 ms | 6.5 ms | 0.55 ms |

A single read costs the library a fraction of a millisecond where a `git`
process costs about 6 ms. These times leave out the one `git rev-parse` per
repository and process that asks Git whether it starts (about 6 ms).

Two reads stay on `git` because Git reads an object header where the library
would read and hash the whole object: a tree listing with sizes, and the kind
of an object above 1 MiB. Measured before that decision, a sized listing of
300 packed blobs of 900 KiB took the library 142 ms against 8 ms for `git`,
and the kind of one 400 MiB loose blob 0.3 to 3 s and several times the
blob's size in memory against 0.1 s.

The cost of a read grows with the `packed-refs` file, which is read and
checked whole once per query, by an object read too, which looks there for
replace refs. With 101,000 packed refs (6 MB) the library is as fast as a
`git` process and no faster:

| Query, time per call | `git` | Library |
| --- | --- | --- |
| Current branch | 6.0 ms | 6.8 ms |
| Blob content by ID | 6.2 ms | 6.8 ms |
| ID of a loose ref | 6.1 ms | 6.2 ms |
| ID of a packed ref | 5.9 ms | 6.1 ms |
| Ancestry between a loose and a packed ref | 6.6 ms | 6.4 ms |
| What 10 packed tags name | 6.8 ms | 6.6 ms |

In the refresh regression below, the command started 35 Git processes
instead of 87 in 0.8.17 (the one `rev-parse` that asks whether Git starts,
and no `ls-tree`, `cat-file`, `check-ref-format`, `merge-base` or
`symbolic-ref`) and took 0.47 s instead of 0.87 s. The release binary grew
from 10.1 MB to 11.7 MB with the library, and a clean release build from 29 s
to 39 s.

Local writes, config reads and remote URLs through the library were measured
the same way for 0.8.18, on the same machine and repository, 300 calls
each, in both object formats (the second of two runs; the first differed by
less than a tenth):

| Operation, time per call | `git`, SHA-1 | Library, SHA-1 | `git`, SHA-256 | Library, SHA-256 |
| --- | --- | --- | --- | --- |
| One boolean config value | 5.7 ms | 0.19 ms | 6.0 ms | 0.19 ms |
| Fetch and push URLs of a remote | 12.2 ms | 0.30 ms | 12.0 ms | 0.31 ms |
| IDs of an archive control envelope (3 objects), not written | 17.9 ms | 0.41 ms | 17.8 ms | 0.43 ms |
| The envelope written, new objects | 20.3 ms | 1.09 ms | 20.4 ms | 1.13 ms |
| The envelope written again | 19.2 ms | 0.88 ms | 19.0 ms | 0.91 ms |
| One blob written, new | 6.8 ms | 0.39 ms | 6.6 ms | 0.39 ms |
| One blob written again | 6.2 ms | 0.27 ms | 6.5 ms | 0.30 ms |
| Ref update with expected value, branch apart from `HEAD` | 7.0 ms | 0.63 ms | 7.1 ms | 0.57 ms |
| The same for the branch `HEAD` names | 7.2 ms | 0.75 ms | 7.0 ms | 0.77 ms |

These are the times of a repeated call. The first such call in a process
also pays for the two questions to Git, whether it starts and what its
configuration is. Measured with one call per process (median of five,
SHA-1):

| First call in a process | `git` | Library |
| --- | --- | --- |
| One boolean config value | 11.5 ms | 18.5 ms |
| Fetch and push URLs of a remote | 17.4 ms | 18.7 ms |
| IDs of an envelope, not written (no configuration needed) | 23.1 ms | 12.6 ms |
| The envelope written | 26.1 ms | 19.6 ms |
| One blob written | 12.2 ms | 19.5 ms |
| Ref update, branch apart from `HEAD` | 12.5 ms | 19.9 ms |
| Ref update, the branch `HEAD` names | 12.6 ms | 20.1 ms |

So there is no gain where a command makes one such call and nothing else
that the library answers: one ref update by the library costs one `git config
--list` instead of one `git update-ref`, and about 7 ms more when it is also
the first thing asked of the repository. The gain comes from sharing the
answer. Counted with Git's trace on the test fixtures, by default against
`WORKSPACE_MGR_GIT_BACKEND=git`:

| Command | 0.8.17 | 0.8.18 | With `git` |
| --- | --- | --- | --- |
| `refresh` of 1,205 changed paths | 35 | 33 | 87 |
| `task create` | 11 | 11 | 26 |
| `publish` of a new task | 112 | 111 | 210 |

Refresh no longer starts `update-ref` and `remote get-url` and starts one
`config --list` in place of one `config --bool`. A publication starts one
`config --list` in place of its two `update-ref`. Task creation starts one
`config --list` in place of its one `update-ref`. The times did not change
measurably: the refresh took 0.49 to 0.55 s in 0.8.17 and 0.46 to 0.65 s in 0.8.18
(three runs each on a machine that was busy with other work, against 0.78 to
1.0 s with `git`), the publication 0.83 s and 0.79 s. The paths that gain
are the ones that repeat within one process: archive and purge passes
compute or write three control objects per claim and ask for the URL pair of
the remote again and again.

The ref update times above are from a repository with few packed refs. The
library reads `packed-refs` in full for an update, `git` searches it in
place, so the library falls behind as the file grows (40 updates each,
SHA-1, before the limit below existed):

| `packed-refs` | `git` | Library |
| --- | --- | --- |
| 6.8 MB, 101,000 refs | 6.9 ms | 16.0 ms |
| 33.6 MB, 501,000 refs | 7.9 ms | 79.6 ms |

That is about 2.3 ms per MB, with the break-even near 3 MB. An update in a
repository whose `packed-refs` is above 1 MiB is therefore left to `git`.

With an `include` or `includeIf` in the user's configuration the library
takes no listing, and config values, remote URLs and the writes that need
the configuration are answered by `git` as in 0.8.17, after one `git config
--list` per command. Such a command starts one Git process more than with
`WORKSPACE_MGR_GIT_BACKEND=git`, which a test of `refresh` holds.

The release binary grew from 12,508,480 to 12,877,600 bytes (3%) with no
new dependency. The 11.7 MB given above for 0.8.17 was measured before
`main` was merged into that release; the released 0.8.17 tree builds to
12.5 MB. A clean release build took 50 s and 45 s before and 62 s and
41 s after, in two runs each on the busy machine: no difference that can be
told from the load.

Refresh regressions cover 1,205 paths, including long names, tabs, newlines,
glob characters, executable files, symlinks and Git filters. The Git trace
requires bounded hash batches and one checkout request rather than a subprocess
sequence per file. A 512-version archive retirement fixture requires one delete
batch and 1,024 destination HEAD checks across its pre/post guards. A 1,001-version
fixture checks that registry changes between batches stop the second mutation.
These are request-count and safety assertions, not measured B2 wall-clock gains.
