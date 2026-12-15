# Performance and verification

Performance changes retain the existing control-plane and storage integrity
checks. Their aim is to share work within one operation, batch Git requests, and
run independent computation or network requests concurrently.

## Shared work

- Every local Git operation but the packed size of a publication is done
  inside the process by the Git library (see
  [Git access](architecture.md#git-access)): refs, objects, commits, trees
  and histories, the configuration, the indexes and the work tree. Blob
  IDs, modes, missing objects, and requested paths are checked.
- Refresh compares overlay paths with the tree and with the hashes of their
  files through the clean filters, then writes the approved ordinary Git
  paths as `git checkout-index` writes them. Executable modes, symlinks,
  filters and overlay conflicts remain checked. Temporary historical
  worktrees load their exact index and check out only storage controls,
  avoiding unrelated payloads and their smudge filters.
- A command that reaches no remote starts no `git` process (since 0.8.28)
  but `git version` in `doctor` and `setup`. `git` runs for fetches, ref
  listings of a remote and pushes, after one `git version` per process
  before the first of them, and for the packed size of a publication whose
  totals exceed its cloud-usage limit, which estimates what a push stores.
  Every ref listing of a remote and every fetch is one `git` process: over
  `file://` the library saved 6 to 12 ms per listing and 30 to 50 ms per
  fetch with nothing to fetch, and could not be stopped at a limit; see
  [Network operations stay with git](architecture.md#network-operations-stay-with-git).
- The index and the checkouts of a repository are read in the process
  (since 0.8.23): a listing of the shared index or of a private
  publication index, and the list of checkouts that a command reads to
  find the primary checkout, start no `git` process. A decoded index file
  is kept for the rest of the command by the checksum it ends with, so an
  index that was not written since its last listing is not read again.
  The published task manifests of a commit and the object kinds of a
  branch's history, which several steps of a publication read, are read
  once per command and commit; an object that was not stored at the
  first look is looked for again each time. A work-tree listing of more
  than 2,048 paths checks their presence in up to eight threads.
- A publication lists the work tree of its scopes when it starts and, in
  `publish`, once more before the placement (since 0.8.24): the listing,
  as `git ls-files --cached --others` gives it, is kept for each set of
  scopes until the program writes into a work tree, and only the presence
  of the listed paths is looked up at each use. Every call of the storage engine
  counts as a write, even one that only reads. When nothing was written
  in between, the pre-flight and final private indexes are copies of the
  preview index, with the changed paths, the whitespace check and the
  tree read from it, so a publication whose scopes hold no storage
  metadata fills, stages and writes one private index. The
  configuration entry of a private index is written only when its
  reconciliation changes it.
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
is repeated up to three times; a ref listing is stopped when it has not
finished after 60 seconds and a fetch once Git has reported no progress for 60
seconds (`LISTING_LIMIT`, `FETCH_QUIET_LIMIT` in `src/git.rs`, the limits of
every read from a remote), so a remote that never answers holds a question for
a little over 4 minutes, while a large fetch that keeps receiving runs to its
end.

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

The Git measurements from here to the paragraph on release binary size were
taken with releases 0.8.16 to 0.8.19 and during the work on 0.8.20, and
are kept as a record. Those builds could run the same local operation
through the library or through the `git` executable
(`WORKSPACE_MGR_GIT_BACKEND=git`), left some cases to `git`, and had the
benchmarks `bench_backends` and `bench_ignores` and the test file
`tests/git_backends.rs`. From 0.8.20 each operation has one
implementation ([Git access](architecture.md#git-access)): the variable,
the benchmarks and that test file are removed, and what the text below
calls "left to `git`", a "doubt" or a bound (an absent ref, a `packed-refs`
file above 1 MiB, a listing with sizes, the kind of a large object, long
histories) is now done in the process as well. Those cases were not
measured again; a call in the process costs what the "Library" columns
show for the neighbouring rows, and a comparison with `git` can no longer
be made inside one build.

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

Tree comparisons and history walks through the library were measured the
same way for 0.8.19 (`bench_backends`, same machine, release build, the
second of two runs; single rows of the first differed by up to a quarter,
SHA-256 by up to 15% from SHA-1). The comparisons run on 2,400 files in 80
trees, 300 calls each; the first `tree_changes` of the 300 is `git`'s by
design and is in the library's average:

| Comparison, time per call | `git`, loose | Library, loose | `git`, packed | Library, packed |
| --- | --- | --- | --- | --- |
| `changed_paths`, 1 file changed | 8.6 ms | 0.74 ms | 7.7 ms | 0.40 ms |
| `tree_changes`, all entries, 1 changed | 7.9 ms | 0.67 ms | 7.5 ms | 0.43 ms |
| `tree_changes`, pointer suffixes, 1 changed | 7.7 ms | 0.72 ms | 7.3 ms | 0.45 ms |
| `tree_changes`, one file name, 1 changed | 7.6 ms | 0.66 ms | 7.2 ms | 0.41 ms |
| `changed_paths`, 60 files changed in 60 trees | 11.0 ms | 7.2 ms | 8.0 ms | 1.6 ms |
| `tree_changes`, all entries, 60 changed | 11.8 ms | 8.5 ms | 7.8 ms | 1.6 ms |
| `tree_changes`, pointer suffixes, 60 changed | 11.1 ms | 7.0 ms | 8.9 ms | 1.7 ms |
| `tree_changes`, one file name, 60 changed | 11.2 ms | 6.9 ms | 8.1 ms | 1.5 ms |

The library reads and checks every tree whose ID differs, so its time
grows with the number of changed directories; with loose objects and 60
changed directories it is about a third faster than `git`, not ten times.
A loose tree costs the library about twice what it costs `git`, and from
about 300 of them (150 changed directories) the process `git` starts is
made up for: unbounded, the library took 12 ms against 13 ms at 150
changed loose directories, 23 ms against 19 ms at 300 and 48 ms against
32 ms at 600. So a comparison reads 256 trees however they are stored and
then leaves a loose one to `git`; a level that alone has more differing
directories than that is handed over before they are read. One file
changed in each of N directories of four files, 40 calls each, a later
run on the same machine:

| Comparison, time per call | `git`, loose | Default, loose | `git`, packed | Default, packed |
| --- | --- | --- | --- | --- |
| `changed_paths`, 60 directories | 10.0 ms | 5.2 ms | 7.1 ms | 0.65 ms |
| `changed_paths`, 100 directories | 11.2 ms | 9.2 ms | 7.2 ms | 0.87 ms |
| `changed_paths`, 150 directories | 13.0 ms | 15.1 ms (`git`) | 7.3 ms | 1.3 ms |
| `changed_paths`, 300 directories | 20.6 ms | 20.2 ms (`git`) | 8.2 ms | 2.2 ms |
| `changed_paths`, 600 directories | 32.6 ms | 32.6 ms (`git`) | 8.3 ms | 3.9 ms |
| `tree_changes`, pointer suffixes, 600 directories | 31.3 ms | 33.8 ms (`git`) | 9.1 ms | 3.7 ms |

Where the row says `git`, the library gave the comparison up and the time
is Git's plus what the library had read: 1 to 2 ms here, where the root
shows how wide the change is, and up to 256 loose trees (about 11 ms) when
the changed directories are nested so that no single level shows it.

`history_changes` over a branch of 5 and of 50 commits, two pointers
changed in each, on a base of 2,400 pointers, 100 calls each:

| Walk, time per call | `git`, loose | Library, loose | `git`, packed | Library, packed |
| --- | --- | --- | --- | --- |
| 5 commits | 8.5 ms | 2.2 ms | 7.5 ms | 0.63 ms |
| 50 commits | 21.2 ms | 13.7 ms | 8.7 ms | 3.0 ms |

Longer ranges, 20 calls each, a later run on the same machine. With packed
objects the library draws level with `git` at about 300 commits. A range
of more than 506 commits is Git's: the library walks 512 commits, compares
no tree before the walk is over, and then gives up, which costs the
commits it read on top of Git's time.

| Walk, time per call | `git`, loose | Default, loose | `git`, packed | Default, packed |
| --- | --- | --- | --- | --- |
| 300 commits | 89 ms | 68 ms | 14.4 ms | 16.8 ms |
| 700 commits (answered by `git`) | 200 ms | 220 ms | 24.1 ms | 25.6 ms |

`new_objects` is answered by the library since 0.8.20, with these numbers
(100 calls each; the two forms are the ones a plan and a publication ask
for):

| Listing, time per call | `git`, loose | Library, loose | `git`, packed | Library, packed |
| --- | --- | --- | --- | --- |
| Target beyond base, 2,400 files in 80 trees | 9.3 ms | 4.5 ms | 7.4 ms | 1.1 ms |
| Projected tree beside target and base, the same | 9.6 ms | 4.6 ms | 8.2 ms | 1.2 ms |
| Target beyond base, 20,000 files in 2,041 trees | 52.5 ms | 89.9 ms | 12.0 ms | 8.4 ms |
| Projected tree beside target and base, the same | 57.4 ms | 88.6 ms | 12.5 ms | 8.5 ms |
| Range of 5 commits, 2,400 files | 9.7 ms | 5.3 ms | 7.9 ms | 1.4 ms |
| Range of 50 commits, 2,400 files | 15.6 ms | 15.9 ms | 8.1 ms | 3.2 ms |

A listing reads the whole tree of the excluded side, as `git` does, and
the library checks each object it reads. With about 2,000 trees stored as
loose files it takes 1.7 times as long as `git`, and over 50 commits of
loose objects it gains nothing. A repository is in that state between two
`git gc` runs. In 0.8.19 the listing stayed on `git` for that reason.
Since 0.8.20 the library answers it: the list is the same, the library is
used wherever it is shown equal to `git`, and the slower case costs about
40 ms a call at 20,000 files where a publication starts more than a
hundred Git processes of 7 ms and more. Nothing bounds that cost for a
larger tree whose objects are all loose; `WORKSPACE_MGR_GIT_BACKEND=git`
sends the listing back to `git rev-list`.

As the first thing a process asks of a repository, one such call is slower
through the library, as for the writes above: it pays for the question
whether Git starts and for the configuration listing, and the first
`tree_changes` runs `git diff-tree` as well (one call per process, median
of five, SHA-1, first run):

| First call in a process | `git` | Library |
| --- | --- | --- |
| `changed_paths` | 14.5 ms | 22.7 ms |
| `tree_changes` (the comparison itself is `git`'s) | 15.5 ms | 22.4 ms |
| `history_changes` over 19 commits | 18.6 ms | 28.2 ms |
| `new_objects`, 1,000 new loose files (the library's since 0.8.20) | 20.3 ms | 48.7 ms |

No command makes such a call first: refresh, plan and publish have asked
the library before, and refresh and publish have the configuration listing
already. Counted with Git's trace on the test fixtures, by default against
0.8.18 and against `WORKSPACE_MGR_GIT_BACKEND=git` (which starts the same
processes in both releases):

| Command | 0.8.18 | 0.8.19 | With `git` |
| --- | --- | --- | --- |
| `refresh` of 1,205 changed paths | 33 | 32 | 87 |
| `task create` | 11 | 11 | 26 |
| `publish` of a new task | 111 | 108 | 210 |
| Second `publish` of the task | 119 | 114 | 245 |
| `plan` of the published task | 64 | 63 | 138 |

Refresh no longer starts its `git diff` between the old and the new
commit. A publication starts one `git diff-tree` instead of four (the
first comparison of each process stays Git's), and a second publication
no `git log --raw` instead of two. A plan starts one `diff-tree` instead
of two and no `log`, and one `git config --list` it did not need before,
so a plan of a task that is not pushed yet, which has no history to
replay, starts as many processes as before. The `git rev-list --objects`
of the listings (two in a first publication, four in a second one) are
unchanged. The times did not change measurably: refresh 0.47 s before and
after (three runs each, 0.83 s with `git`), a first publication 0.82 to
0.86 s before and 0.80 to 0.99 s after, a second one 0.89 to 0.97 s and
0.85 to 0.91 s, the plan 0.48 to 0.53 s and 0.48 to 0.55 s (four runs
each). Three to five processes of 7 ms are below what these runs can show.

No helper of 0.8.19 is on a purge path. The refreshes of
`tests/refresh_cleanup.rs`, which carry a purge queue and an archive
receipt, start 279 Git processes together instead of 280 (the one `git
diff` of the refresh that moves the branch) and 840 with `git` in both
releases; the discard preview with its purge plan starts 79 in both and
196 with `git`.

The release binary grew from 12,877,504 to 12,976,288 bytes (0.8%) with no
new dependency. A clean release build took 44 s and 64 s before and 47 s
and 54 s after, in two runs each with other work on the machine: no
difference that can be told from the load.

The rule that decides whether a path is ignored (`ignore_rules`, `git
check-ignore -v --no-index --stdin`) is answered by the library by default
from 0.8.20 on and was measured the same way (`bench_backends`, same
machine, release build, the second of two runs, SHA-1; SHA-256 within
10%; 200 calls each, medians): a repository with five `.gitignore` files,
`info/exclude` and an exclude file of the user, `core.ignoreCase` false,
and for the last row one with the root rules `manage` writes.

| Question, time per call | `git` | Library |
| --- | --- | --- |
| 1 path | 6.6 ms | 0.19 ms |
| 50 paths | 7.4 ms | 0.27 ms |
| 1,000 paths in one call | 20.2 ms | 1.07 ms |
| 1,000 paths, one call each, in total | 8.1 s | 0.19 s |
| First call of a process, 50 paths | 14.2 ms | 20.6 ms |
| The root rules `manage` writes, 50 paths, case not folded | 7.8 ms | 0.24 ms |

On a file system that folds case (macOS by default) `git init` sets
`core.ignoreCase` to true, and the product's own root rules hold a class
with a capital letter and escaped number signs. The first version of the
scan left every pattern file with either to `git`: under those rules with
case folded a question took 7.9 ms by `git` and 8.2 ms with the library
asked first, none of 200 calls answered by the library. The scan now
admits what both read alike (see
[Git access](architecture.md#git-access)),
and the two questions under the product's rules were measured again
(`bench_ignores`, the ignore part of `bench_backends` alone) while other
work loaded the machine, so that every time is about twice what the table
shows: with case not folded 12.3 and 21.2 ms by `git` against 0.58 and
0.62 ms by the library in the two object formats, with case folded 16.6
and 20.8 ms against 0.58 and 0.57 ms, and 200 of 200 calls answered by
the library in each. The first call of a process is slower with the
library, which opens the repository and asks `git` for its configuration
once; a command that has asked any other question before has paid that
already. The commands of a task
were counted with Git's trace over content that ignore rules hide (a file
under the task's own rule, one under a root rule, a directory of
by-products, and for the rename and the archive a nested repository under
a rule of the task; `tests/git_backends.rs`, run with `--nocapture`), in
a checkout as `manage` leaves it on macOS, `core.ignoreCase` true:

| Command, Git processes | With `git` | Default in 0.8.19 | With the rules by the library | Default |
| --- | --- | --- | --- | --- |
| `plan` of a new task | 129 | 70 | 67 | 66 |
| First `publish` | 216 | 114 | 111 | 109 |
| Second `publish` | 251 | 120 | 117 | 113 |
| `refresh` beside the task | 82 | 29 | 29 | 29 |
| `task rename` | 55 | 26 | 25 | 25 |
| `archive` | 91 | 33 | 32 | 32 |
| `publish` of the archive | 358 | 154 | 150 | 148 |

The last step is the listing of new objects, which the library answers
as well since 0.8.20: one `git rev-list --objects` fewer in a plan, two in
a first publication, four in a second and two in the publication of an
archive. Without hidden content the same commands start 123, 210, 245,
82, 50, 86 and 350 processes with `git` and 63, 106, 110, 29, 22, 29 and
144 by default (64, 108, 114, 29, 22, 29 and 146 in 0.8.19, the listings
apart the same); a plan or a publication of the task over hidden
content starts three `git check-ignore`, two `status` and one `ls-files`
more than one without when `git` is asked, and the publication of the
archive four, two and two. By default none of those `check-ignore` is
left: a plan and a publication of the task start three processes fewer
than before, the publication of the archive four, and a rename and an
archive two `check-ignore` fewer and one `git config --list` more (the
one `check-ignore` they keep asks about a directory that stands in for
the work tree, which stays with `git`). The same counts were found with
`core.ignoreCase = false` and with `core.ignoreCase = true` set in the
same checkout; a test sets each value and requires the same counts, so it
holds on a file system that does not fold case as well. No Linux machine
was measured. A refresh asks for no
ignore rule (the refresh of 1,205 paths starts 32 processes by default
and 87 with `git`, as before). The discard preview with its purge plan
starts 79 processes by default and 196 with `git`, and the refreshes of
`tests/refresh_cleanup.rs` 279 and 840, in 0.8.19 and in 0.8.20: no
ignore helper is on a purge path, and the `check-ignore` in those traces
are the ones of `manage` about its private state.

Before the scan was widened, the shapes it now admits were held against
`git` (2.54.0, macOS): 16,000 generated patterns a run under fixed seeds, in SHA-1 and SHA-256, with
and without folded case, a quarter of them built from the widened shapes;
under 40 further seeds 640,000 patterns with 5.2 million pattern and path
pairs, of which the library answered 444,168 patterns and 3.57 million
pairs, among them 35,064 patterns and 269,516 pairs of the widened shapes
with case folded; and 4,200 random repositories under 21 seeds, each
answered by the library. No answer of the library differed from `git`'s.
The 40 seeds, asked without the scan, differed from `git` where case is
folded for 19,557 patterns with a class and 6,382 with an escape that the
scan still leaves to `git` (13,915 and 3,870 of them among the widened
shapes), and for 2,815 with a bracket and a colon that name no set, all
among the widened shapes: 1,859 with case folded and 956 without.
Two doubts were added after those runs, both for differences that were
in the body from the start and that no generated pattern reached. A
pattern with 64 asterisks or more is `git`'s: the library's `wildmatch`
gives up at that depth. And where case is folded a pattern with a byte
beyond ASCII is `git`'s, so fewer of the patterns above are answered
there now: `git` folds such a byte by the character type of the user,
the runs above were made in the C locale, where it folds none, and in
the UTF-8 locales of macOS it takes `a\xe9` for the pattern `a\xc9`
(`git_folds_bytes_beyond_ascii_by_the_character_type_of_the_user`). The
40 seeds were run again in `en_US.UTF-8` with both doubts: no answer of
the library differed, it answered 442,121 patterns and 3.55 million
pairs, and of the 2,897 patterns left to `git` for a byte beyond ASCII
144 differed there without the scan.

The release binary grew from 12,959,856 to 13,009,264 bytes (0.4%) with one new
crate, `gix-ignore`, whose own dependencies were in the build already. A
clean release build took 50 s and 60 s before and 50 s and 53 s after, in
two runs each with other work on the machine.

Refresh regressions cover 1,205 paths, including long names, tabs, newlines,
glob characters, executable files, symlinks and Git filters. The Git trace
requires bounded hash batches and one checkout request rather than a subprocess
sequence per file. A 512-version archive retirement fixture requires one delete
batch and 1,024 destination HEAD checks across its pre/post guards. A 1,001-version
fixture checks that registry changes between batches stop the second mutation.
These are request-count and safety assertions, not measured B2 wall-clock gains.

### Local commands, 0.8.21 and 0.8.23

[`scripts/benchmark-local.py`](../scripts/benchmark-local.py) times local
commands on a synthetic workspace: 200 tasks of 192 small files and two
files of 256 KiB each, 38,804 tracked files in 102 commits, with a bare
remote on disk and neither the Git nor the AWS configuration of the user.
Each repetition starts from a fresh copy of the fixture whose indexes are
refreshed first, as in a checkout in use, and the binaries run in turn
within each repetition, so a change of load on the machine falls on both.
Git's trace is on in every run, to count the `git` processes the program
starts; one that `git` starts itself, such as `pack-objects` under a push,
counts as part of the one that started it. Release 0.8.21 and the build of
0.8.23 ran five times each on an Apple M4 with macOS 27.2.1 and Git 2.54.0,
with other work on the machine; the table gives the medians.

| Command | 0.8.21 | 0.8.23 | `git` processes |
| --- | --- | --- | --- |
| `refresh`, nothing to bring | 441 ms | 288 ms | 18 → 5 |
| `task list` | 77 ms | 42 ms | 3 → 0 |
| `task status` | 74 ms | 55 ms | 4 → 2 |
| `task create` | 122 ms | 97 ms | 5 → 3 |
| `plan`, 50 new files | 1,206 ms | 757 ms | 56 → 34 |
| `publish`, 50 new files | 2,118 ms | 1,190 ms | 92 → 56 |
| `refresh`, 1,200 changed files | 905 ms | 644 ms | 24 → 10 |

The 36 processes that `publish` no longer starts are 27 listings of an
index and 9 lists of the checkouts. Of the 928 ms it saves, about 130 ms
is time inside `git` processes as Git's own trace counts it; the rest is
the start of the processes that are gone, which the trace does not see,
and work in the process that 0.8.21 repeated, above all the object kinds
of a branch's history, read anew for each step that needed them. Of the
1,190 ms of a `publish` in 0.8.23, about 560 ms is spent in the `git`
processes it starts: the listing of the work tree with its untracked
files (`git ls-files --cached --others`, 23 runs, about 100 ms), which
stays with `git` (see
[Helpers that run `git`](architecture.md#helpers-that-run-git)), the
writes of the private indexes (`read-tree`, `add`, `update-index`,
`write-tree`, about 220 ms), their comparisons with the base (`diff
--cached`), and the transfers with the remote (`ls-remote`, `fetch`,
`push`). The release binary grew from 13,755,344 to 13,905,920 bytes
(1.1%) with one new crate, `gix-pathspec`.

### Local commands, 0.8.23 and 0.8.24

The same script and fixture compared the build of 0.8.23 (with the network
time limits of 0.8.22 merged in) with the build of 0.8.24, five times each
in turn, on the same machine (Apple M4, macOS 27.2.1, Git 2.54.0). The
system's file indexing ran meanwhile, busy with the copies of the fixture;
the table gives the medians.

| Command | 0.8.23 | 0.8.24 | `git` processes |
| --- | --- | --- | --- |
| `refresh`, nothing to bring | 289 ms | 288 ms | 5 → 5 |
| `task list` | 42 ms | 41 ms | 0 → 0 |
| `task status` | 54 ms | 55 ms | 2 → 2 |
| `task create` | 115 ms | 117 ms | 3 → 3 |
| `plan`, 50 new files | 814 ms | 503 ms | 34 → 14 |
| `publish`, 50 new files | 1,215 ms | 687 ms | 56 → 22 |
| `refresh`, 1,200 changed files | 686 ms | 804 ms | 10 → 10 |

Only `plan` and `publish` changed; the other rows differ by the noise of
the machine. `refresh` with 1,200 changed files starts the same ten
processes with the same arguments in both builds, and three more runs of
it alone gave 659 against 743 ms, 661 against 754 ms with the builds in
the other order, and 706 against 658 ms in a run that timed each process,
which took as long in both.

Of the 34 processes that `publish` no longer starts, 19 are listings of
the work tree (`git ls-files --cached --others`, 23 runs before, 4 now:
the scopes, and the scopes with the storage records beside them, when the
publication starts and again before its placement), and 15 are writes
and reads of the private indexes: 14 that the copies of the preview index
make needless (2 `read-tree`, 3 `add`, 2 `update-index`, 2 `write-tree`,
2 comparisons with the base, `diff --cached --name-only`, 2 whitespace
checks, `diff --cached --check`, and 1 `status --ignored`), and the
`update-index` of the preview's configuration entry, which the
reconciliation no longer writes when the index holds it. `plan` does no
placement and lists the work tree twice. Time inside `git`, as Git's
trace counts it, went from 542 ms to 291 ms for `publish` and from 333 ms
to 190 ms for `plan`; what remains is the one staging of the scopes
(`read-tree`, `add`, `write-tree`), the transfers with the remote
(`fetch`, `push`, `ls-remote`), the listings and the checks of the staged
index. A publication whose scopes hold storage metadata calls the storage
engine, and every call counts as a write: it lists the work tree again
after each and stages its indexes afresh as 0.8.23 did, so it saves only
the listings between the calls. The release binary grew from 13,905,760
to 13,939,040 bytes (0.2%).

### Local commands, 0.8.24 and 0.8.28

0.8.25 to 0.8.28 move every Git operation that reaches no remote into the
process. The same script and fixture compared the build of 0.8.24 with the
build of 0.8.28, five times each in turn, on the same machine (Apple M4,
macOS 27.2.1, Git 2.54.0); the table gives the medians.

| Command | 0.8.24 | 0.8.28 | `git` processes |
| --- | --- | --- | --- |
| `refresh`, nothing to bring | 278 ms | 271 ms | 5 → 2 |
| `task list` | 19 ms | 19 ms | 0 → 0 |
| `task status` | 29 ms | 18 ms | 2 → 0 |
| `task create` | 89 ms | 88 ms | 3 → 3 |
| `plan`, 50 new files | 365 ms | 304 ms | 14 → 3 |
| `publish`, 50 new files | 567 ms | 469 ms | 22 → 5 |
| `refresh`, 1,200 changed files | 559 ms | 518 ms | 10 → 2 |

What 0.8.28 still starts is the network and the check before it: `git
version`, then `fetch` for `refresh`; `fetch` and `ls-remote` for `plan`
and `task create`; and `fetch`, `ls-remote`, `push` and a last `ls-remote`
for `publish`. Gone from `publish` are the identities (`var`), the
listings of the work tree (`ls-files`), the staging of the scopes
(`read-tree`, `add`, `write-tree`), the comparisons of the staged index
(`diff --cached`, its whitespace check and `status --ignored`), the object
reads (`cat-file`) and the commit (`commit-tree`); from `refresh`, the
status of the checkout, the hashes of the changed files (`hash-object
--filters`) and the files written out (`read-tree`, `checkout-index`).
Time inside `git`, as Git's trace counts it, went from 239 ms to 119 ms
for `publish`, from 129 ms to 26 ms for `plan` and from 367 ms to 50 ms
for `refresh` with 1,200 changed files: the transfers alone.

The work moved into the process costs about what Git spends on it, so the
gain is mostly the processes that are no longer started. A first build of
0.8.28 was slower than 0.8.24 for `refresh` (357 against 304 ms with
nothing to bring, 630 against 557 ms with 1,200 changed files): `git
status` looks at the files of the index in threads and passes over the
directories its cache of trees vouches for, and the program did neither.
It now does both, as Git does (`core.preloadIndex`, one thread for each
500 entries, 20 at most), which brought those rows below 0.8.24. A
publication that exceeds the cloud-usage limit still starts `git
pack-objects` for its packed size, which stays with `git` by decision (see
[Helpers that run `git`](architecture.md#helpers-that-run-git)); none of
these runs reached it. The release binary grew from 13,939,040 to
14,685,248 bytes (5.4%) with the code that does the work of the commands
it no longer starts and the cleanup on a termination signal; the
`interrupt` feature of `gix`, which brings that cleanup, added the two
crates `signal-hook` and `signal-hook-registry`.
