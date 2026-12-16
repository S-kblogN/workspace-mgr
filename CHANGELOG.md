# Changelog

All notable changes to this project will be documented in this file. The format
is based on Keep a Changelog, and this project follows Semantic Versioning.

## [0.8.30] - 2026-12-15

### Fixed

- A replace ref whose replacement is replaced again is followed to the end
  of the chain, as Git follows it, by every read through replace refs:
  the reads in the process looked up one replacement and read the object
  it named as stored. An object whose chain goes on past the five lookups
  Git makes, as one that comes back to itself does, is refused with Git's
  error (`replace depth too high`), and a big blob that a chain replaces
  is written out as it is read, as other big blobs are.
- `git add -A` in the process and the object listing (`git rev-list
  --objects`) look for an object as stored without its replace refs, as
  Git does. A file whose blob was replaced by an object of another kind,
  or by one that is not stored, could not be staged, and a listed file was
  taken as stored where its replacement was, and as missing where its
  replacement was missing.

## [0.8.29] - 2026-12-15

### Changed

- A blob above `core.bigFileThreshold` that nothing converts is written
  out (`refresh`, `discard`, the preparation of a stored revision) as it
  is read from its loose file or from a pack entry that is no delta,
  rather than held in memory, as `git checkout-index` streams it. A
  delta, and a blob that a filter, the line ends or `ident` change, are
  read whole, as before.

## [0.8.28] - 2026-12-15

The history is walked and compared inside the process with the `gix`
library: `git log --all` and `git diff --name-only` with rename detection
no longer start `git`. `git` now runs, by decision, for fetches, ref
listings of a remote and pushes; for its version, which they check before
they run and `setup` and `doctor` check as well; and for the packed size
that the cloud-usage limit reads once a publication exceeds it, which
estimates what a push stores. Every other Git operation is done in the
process. A termination signal removes lock files and temporary files
before it ends the program.

### Added

- `SIGINT`, `SIGTERM` and `SIGQUIT` remove the lock files of the `gix`
  library (of a ref, `packed-refs` or an index) and the temporary files
  the program writes and renames over another file, a download from S3
  among them, before the signal ends the program, as Git removes its own.
  The program installs the library's handler before it makes any such
  file. `SIGHUP` and `SIGKILL`, the temporary file of a loose object that
  the library writes, temporary directories and the files that stand for
  a nonce are not covered; the architecture notes list them. The handler
  comes with the `interrupt` feature of `gix`, which adds the crates
  `signal-hook` and `signal-hook-registry`.

### Changed

- `doctor` reads the changes of task manifests in the history of every
  ref as `git log --all` walks it, with Git's simplification of history,
  and the cloud-usage check reads the paths two commits differ in as `git
  diff --name-only` lists them, with renames and copies found under
  `diff.renames` and `diff.renameLimit` and paths quoted under
  `core.quotePath`.
- `doctor` selects the task manifests of the history by Git's glob
  `**/.workspace-mgr-task.toml`, which also selects one at the root of the
  repository, where the pattern without magic it used selected none; the
  doctor's own checks pass over such a record as before. `log.follow` no
  longer narrows that history.
- The replay of a branch's history leaves out the changes of a commit
  without parents where `log.showRoot` is false, as `git log` does.
- A literal path with a slash at its end selects a directory or a
  submodule and what is below it, and no file of that name, as Git
  selects it.
- Under `core.precomposeUnicode`, which `git init` sets on macOS, the
  paths that select a history, the changes of two trees and the entries
  of an index are composed before they are matched, as Git composes its
  command line. A walk of a long history keeps the trees it parsed within
  a bound.
- Refused as unsupported setups: `git log --all` from a linked checkout,
  where Git also reads the refs of that checkout, and `log.follow` where
  `git log` would follow the renames of the path it is asked about. The
  settings of submodules (`diff.ignoreSubmodules`,
  `submodule.<name>.ignore`, a `.gitmodules` file) are looked for in the
  index and in the tree of `HEAD` as well as in the work tree, as Git
  finds them, and refused wherever a change of a submodule is compared or
  listed, the history walks and the paths two commits differ in
  included. An ignore line with two asterisks beside other text or more
  than two in a row, and an empty URL of a remote, are refused with every
  Git, since no `git` runs to tell its release; they were refused only
  with a Git older than 2.52 and 2.46 before.

## [0.8.27] - 2026-12-15

The work tree is read, hashed, staged and written inside the process with
the `gix` library: `git ls-files --others`, `git check-ignore`, `git
status`, `git add -A`, `git hash-object --filters`, `git check-attr`, `git
checkout-index` and `git worktree add`, `remove` and `prune` no longer
start `git`.

### Changed

- The listing of the work tree a publication plans from, the check for
  untracked ignored files and the ignore rules of a stand-in work tree
  follow Git's walk of `dir.c`: the index, ignored directories that are
  not entered, a repository of its own that stands for itself,
  `core.ignoreCase`, `core.precomposeUnicode` and pathspecs as Git
  matches them.
- `status` is read in the process as `git status --short` and
  `--porcelain=v1 -z` give it, with Git's comparison of the work tree by
  the stat data of the index and by content where that cannot decide, and
  Git's rename detection between the index and `HEAD`. The branch header
  and the colors that settings could add to `--short` are no longer
  printed by `task status`.
- A publication stages its scopes as `git add -A` does, through the clean
  filters and the line-end and `ident` conversions of the attributes,
  long-running process filters such as `git-lfs` included, and hashes
  files the same way. Files are written out (`refresh`, `discard`, the
  preparation of a stored revision) as `git checkout-index` writes them,
  through the smudge filters, with their modes and links.
- Files are hashed as Git's `index_fd` hashes them: a file that a filter
  cleans is fed to it from the file, a file above `core.bigFileThreshold`
  that nothing converts is hashed, and staged, as it is read rather than
  held in memory, and a file that shrank after it was found is a short
  read, as in Git. The size the index keeps is cut to 32 bits as Git cuts
  it.
- A status reads the index file once. Before a status or `git add -A`
  compares the files of an index of 1,000 entries or more, they are looked
  at in threads, as Git preloads the index under `core.preloadIndex`.
- `git add -A` in the process reads the index again, and stages anew, where
  another process wrote it meanwhile, as the other index writes do.
- A long-running filter that breaks the protocol is asked to end with
  `SIGTERM`, as Git asks it, and killed 2 seconds later if it is still
  there. An entry whose object is no blob is not written out, as Git
  writes none.
- The temporary checkout of a stored revision is registered, removed and
  pruned in the process, as `git worktree` does it.
- Refused as unsupported setups: a path of the work tree that is longer
  from the root of the file system than the system takes, which Git
  reaches from the root of the work tree, where the file may be there; a
  sparse checkout where the work tree is
  walked, staged or given a new checkout; a repository of its own at a
  path of the index or one `git add` would record as a submodule; names
  of the index that differ only in case under `core.ignoreCase`, or a
  directory spelled in several ways in an index of 4000 entries or more,
  where Git's answer depends on the order of its threads; pathspecs whose
  answer depends on the version of Git; `working-tree-encoding`; an
  attributes file with a NUL byte; and, for a new checkout, relative
  links between checkouts (`worktree.useRelativePaths`), a
  `config.worktree` that may set `core.bare` or `core.worktree`, a
  `reference-transaction` hook and a checkout named `@`.

### Fixed

- Integer settings (`core.filesRefLockTimeout`, `core.packedRefsTimeout`,
  `core.bigFileThreshold`) are read as Git reads them: in hexadecimal and
  octal too, with the units `k`, `m` and `g`, within Git's range, and a
  bad value stops the command with Git's error.
- A `.gitattributes` of the work tree that cannot be read, or that is a
  symbolic link, is warned of and the index's is read in its place, as
  Git does, where the command used to fail.
- A ref update no longer fails beside `git pack-refs` or `git gc` when
  the ref is packed, and its loose file removed, between the library's
  read of `packed-refs` and its lock of the ref, and the file it read did
  not hold the ref yet: the update is tried again, as one for which the
  library found an older value already was.

## [0.8.26] - 2026-12-15

The indexes are written, and compared with a tree, inside the process with
the `gix` library: `git read-tree`, `git update-index`, `git write-tree`,
`git diff --cached`, `git reset -- <paths>` and `git restore --staged` no
longer start `git`.

### Changed

- A publication fills its private index from the base tree, stages and
  removes entries, compares the index with the base and writes its tree
  in the process, with Git's cache of trees, the record of resolved
  merges and the format the index had. So do the cancellation of an
  archive, `discard`, `refresh`, `task rename`, `task upgrade` and the
  storage commands where they reset the index of the checkout, stage an
  entry or ask whether anything is staged.
- The check of a publication for whitespace errors and conflict markers
  (`git diff --cached --check`) runs in the process: Git's line
  comparison, the rules of `core.whitespace` and of the attributes
  `whitespace` and `conflict-marker-size`, and Git's binary detection.
  The report is Git's, without colors. The added paths of a publication
  are found with Git's rename and copy detection, as `git diff
  --find-renames` finds them.
- Attributes are read in the process as `git check-attr` reads them for a
  change that is checked in. The system's file is `/etc/gitattributes`, as
  for a Git built for `/usr`.
- Refused as unsupported setups: a split or sparse index that would be
  written, a sparse checkout whose index is reset, `diff.orderFile` for a
  staged comparison, submodule settings that hide a changed submodule
  from `git diff`, a `diff` driver Git may know by itself while
  `diff.default.binary` is set, the whitespace rule `incomplete-line`
  for an added last line without a line feed, which Git releases check
  differently, and a `post-index-change` hook, which Git runs after every
  write of an index and the process does not run.
- The index written in the process holds its checksum also under
  `index.skipHash` and `feature.manyFiles`, and no untracked cache; Git
  rebuilds the cache when it next looks at the work tree.
- An index is read without its lock, which is taken for the write alone;
  where another process wrote the index in between, the update is made
  again from a new read, so that its write is not lost. A lock file that
  is there stops the writes where Git stops, `git write-tree` included.
- `git diff --cached` in the process passes over the directories whose
  cache of trees holds the tree compared with, as Git does, which spares
  the comparison of their entries.
- An entry that may be racily clean is marked by the second of its time,
  as Git compares it, and not by the nanosecond.
- A split index is told from its file, so that its write is refused as
  documented; the library had joined its parts as it read them.

## [0.8.25] - 2026-12-15

Commits, identities, ref listings and deletions, and the sizes of objects
on disk are done inside the process with the `gix` library, and no longer
start `git`.

### Changed

- `publish` writes its commit in the process (`git commit-tree`), with the
  author and committer Git would write, the `encoding` header of
  `i18n.commitEncoding` and Git's conversion of bytes that are not UTF-8.
  The check that a publication has an identity reads it the same way
  (`git var`), and so does `doctor`. An identity that Git would make up
  from the account and the host, where no name or email is configured, is
  refused as an unsupported setup: configure `user.name` and `user.email`.
- Ref listings (`git for-each-ref`) read every loose ref before
  `packed-refs`, as Git does, so a ref packed meanwhile is not missed.
  Deletions of refs (`git update-ref -d`) of the archive cancellation, the
  branch cleanup, `discard` and a failed `task new` are made under Git's
  locks with their reflogs. Deleting the branch `HEAD` names, or a symbolic
  ref, is refused.
- The sizes of objects on disk (`git cat-file --batch-check`) follow the
  order in which Git 2.54 finds a copy: each object store in turn, the
  multi-pack index, the packs newest first and the last used first, then
  the loose file.
- The message of a commit (`git show -s --format=%B`), the remotes
  (`git remote`) and the staged entries that `legacy_dvc` and the storage
  of archives read (`git ls-files --stage`, `git rev-parse :<path>`) are
  read in the process. A message stored or printed in another encoding
  than UTF-8 is refused.
- Writing an object that is stored already freshens it as Git does: the
  pack it is found in is given the time of now, unless it is a cruft pack,
  else its loose file, and where neither can be freshened the object is
  written anew, so that a collection that runs meanwhile does not prune an
  object a new commit names.

### Fixed

- The sizes of objects on disk pass over a pack that a repack removed
  since the packs were listed, and list the packs anew before an object is
  called missing, as Git does.
- A ref deletion that failed reads `packed-refs` anew before it takes the
  ref for gone, which a `git pack-refs` within the same second of a coarse
  clock could otherwise make it believe.

## [0.8.24] - 2026-12-14

`plan` and `publish` start fewer `git` processes. A publication lists the
work tree of its scopes when it starts, and `publish` once more before its
placement, and keeps Git's answer until it writes into the work tree; when
it wrote nothing in between, it stages one private index where it staged
three and copies it for the later steps. On the synthetic workspace of
0.8.23 (200 tasks, 38,804 tracked files; macOS on Apple Silicon, Git
2.54.0, the median of five runs taken in turn with 0.8.23), `publish` of
50 new files took 0.69 s instead of 1.21 s and started 22 `git` processes
instead of 56, and `plan` took 0.50 s instead of 0.81 s with 14 processes
instead of 34. `docs/performance.md` lists the measurements.

### Changed

- The work-tree listing of a publication (`git ls-files --cached
  --others`) runs for each of its two sets of scopes when it starts and,
  in `publish`, once more before the placement, instead of 23 times.
  Git's answer is kept while the publication runs, and only the presence
  of each listed path is looked up again at each use. Every write of the
  program into a work tree is announced and drops what is kept: every
  call of the storage engine, even one that only reads, a receipt or a
  record rewritten, metadata restored. So does a staged path that a kept
  answer does not name, a file that another process added meanwhile. The
  listing itself stays with `git`.
- The pre-flight index and the final index of a publication are copies of
  the preview index when nothing was written into the work tree since the
  preview was staged and they leave out the same paths. The changed
  paths, the whitespace check, the requirement reconciliation, the tree
  and the ignored entries read from the preview carry over, and the
  storage usage is measured again on the preview's tree. A publication
  whose scopes hold storage metadata calls the storage engine, and so
  stages each index afresh as before. Without a write, a file that
  another process changes after the preview was staged is published as
  the preview held it, and the change stays for a later publication;
  before, the final index took it in. A large file that another process
  writes after the preview was staged and before the placement is placed
  with the others.
- The reconciliation of `minimum_cli_version` no longer writes the
  configuration entry of a private index that already holds it, which
  saves one `git update-index` per index.

## [0.8.23] - 2026-12-14

Local commands start fewer `git` processes and repeat less of their own
work. The index and the list of checkouts are read inside the process by
the Git library, as refs, objects and trees already were, and what a
command reads more than once from content that cannot change under it is
read once. On a synthetic workspace of 200 tasks and 38,804 tracked files
(macOS on Apple Silicon, Git 2.54.0, the median of five runs taken in
turn with 0.8.21), `publish` of 50 new files took 1.19 s instead of 2.12 s
and started 56 `git` processes instead of 92, `plan` 0.76 s instead of
1.21 s, `refresh` with nothing to bring 288 ms instead of 441 ms, and a
`refresh` that brings 1,200 changed files 644 ms instead of 905 ms; `task
list` starts no `git` process. `scripts/benchmark-local.py` makes these
measurements, and `docs/performance.md` lists them.

### Changed

- Listings of the shared index and of the private publication indexes no
  longer run `git ls-files`, and finding the checkouts of a repository no
  longer runs `git worktree list`. The library reads index formats 2 to
  4, split and sparse indexes and indexes without a checksum, and the
  tests compare every listing with `git`'s on each shape of repository,
  in SHA-1 and SHA-256. What is listed, published and refused is
  unchanged, but for an index that `GIT_INDEX_FILE` names outside the Git
  directory, which is listed only whole: the private indexes of a
  publication are now written whole whatever `core.splitIndex` says.
- A decoded index file is kept for the rest of a command by the checksum
  it ends with, and the published task manifests of a commit and the
  object kinds of a branch's history are read once per command and
  commit.
- The presence check of a long work-tree listing runs in several threads,
  and a publication finds the task manifests, storage metadata and archive
  receipts of an index by their names instead of matching three glob
  pathspecs against every entry.
- One crate is new in the build, `gix-pathspec` (pinned to one exact
  version), from the project of the Git library; its own dependencies
  were in the build already.

## [0.8.22] - 2026-12-14

A Git remote that stops answering no longer holds a command. Every read
from a remote now has a time limit, and a read that reaches it ends the
command with an error that says so and can be retried. Until now only the
questions of a cleanup run and the check of a retained archive
destination had one: against a peer that accepted the connection and said
nothing, `refresh`, `plan`, `publish` and every other command that reads
from the remote waited for as long as `git` did. Network reads stay with
the `git` executable.

### Fixed

- A ref listing (`git ls-remote`) is stopped when it has not finished
  within 60 seconds, and a fetch (`git fetch`) once Git has reported no
  progress for 60 seconds; a large fetch that keeps receiving is not
  stopped, however long it takes. The command exits with status 2 and
  `git fetch was stopped after 60 s without progress: <Git's error
  output>` (or `git ls-remote was stopped after 60 s without finishing:
  ...`), followed by `The Git remote did not answer in time; retry when it
  can be reached.` `refresh`, `plan` and `publish` change nothing before
  their first read, so they can be run again as they are.

### Changed

- Fetches run with `--progress` instead of `--quiet`, and with
  `fetch.unpackLimit` set to 1 for the command, so that Git reports what
  it receives while a pack arrives: a pack of fewer objects than
  `fetch.unpackLimit` is otherwise unpacked into loose objects without a
  word until it is complete, however large it is, and over http(s) with a
  protocol before version 2 `--keep` does not reach the fetch. Every
  fetched pack is now kept as a pack, as larger ones already were; `git gc
  --auto` repacks them once more than 50 have gathered
  (`gc.autoPackLimit`). Git's output still goes only to workspace-mgr,
  never to the terminal; the error of a failed or stopped fetch can now
  include Git's progress lines, each meter at its last state, but leaves
  out the lines that list the refs Git updated.
- The fetches of a cleanup run (the shared branch and the archive claims)
  are no longer stopped after 10 minutes in all, which could end a large
  fetch that was still receiving: like every fetch they are stopped after
  60 seconds without progress, and are still repeated up to three times.
  The fetch of the live branches and tags of a cleanup run, which had no
  limit, has the same one and is still made once.
- The check of an archive reservation repeats a claim listing that was
  stopped or whose output did not end, as it already repeated one that
  failed.
- Each helper in `src/git.rs` that reads from a remote sets its own limit;
  callers no longer pass one. Apart from `fetch.unpackLimit` for the
  fetch itself, they change no Git setting and set no environment
  variable, so the user's transport, proxy and credential configuration
  applies as before. A credential, passphrase or host-key prompt counts
  toward them, and only `git` is stopped, not an `ssh` it started.
- Test builds (feature `test-storage`) can lower both limits through
  `WORKSPACE_MGR_TEST_GIT_NETWORK_LIMIT_MS`; release builds ignore it.

## [0.8.21] - 2026-12-14

An answer that Git reads as a remote without refs no longer lets a
deletion, a release or a lifted refusal go ahead. Over http(s), Git reads
an answer `200` with an empty body, or with one line that does not end in
a newline, that is not of the smart content type as a remote without refs:
a ref listing is then empty, and a pruning fetch empties its local mirror
with exit status 0. Every ref listing whose answer can decide that a ref
is absent now asks for the shared branch in the same request, and the
fetch of the live branches and tags of a cleanup run must bring it; an
answer without the shared branch is refused as a failure that may differ
when repeated, with the sentence `Git remote "<remote>" answered ...
without the shared branch "<branch>", which it must have; ...`.

The commands that read from a Git remote (`ls-remote`, `fetch`) were
measured against the Git library and stay with the `git` executable, on
every transport: the library could not be stopped at a limit when a remote
stops answering, does not read all of the credentials and transport
configuration `git` reads, and needs C code or a second HTTP and TLS stack
for http(s). No dependency changed. The measurements, their limits (gix
0.91.0, Git 2.54.0, macOS on Apple Silicon; Linux not run) and what would
reopen the question are in `docs/architecture.md` under "Network
operations stay with git". This closes the move to the library that
0.8.17 began.

### Fixed

- A cleanup run whose fetch of the live branches and tags alone was
  answered that way, every other request being answered by the remote,
  permanently deleted a version that a live branch other than the shared
  one still named. The run now stops before any group, and the version
  stays queued.
- A deletion request whose claims fetch and ref listings were all answered
  that way permanently deleted the copies that only a registry claim
  keeps. The listing is refused, and the request deletes nothing.
- Releasing an archive reservation or a registry binding on such an
  answer reported success while the claim stayed on the remote, and
  removed the reservation's private state file. The release is refused
  and can be repeated.
- One such answer to the listing of a task branch read as "the branch is
  not on the remote", which lifted the refusals that guard an archive
  cancel of a pushed attempt, a discard of a merged task, a rename, and a
  legacy adoption whose remote branch has commits that its merged pull
  request does not. The listing is refused.

### Changed

- `remote_branch_oid` takes the shared branch and asks for it together
  with the task branch in one `git ls-remote`; the new
  `remote_refs_with_shared` does the same for the ref listings of a
  cleanup run and of a deletion request, and for the listings of the
  registry bindings and the archive reservations. These listings ask for
  branches and tags only (`--heads`, and `--tags` when a tag is asked
  for), so a ref elsewhere whose name ends in one asked for, such as
  `refs/original/refs/heads/main`, is neither listed nor refused, and a
  ref that Git lists only because its name ends in the shared branch's is
  left out. A remote that has lost its shared branch is refused by each
  of them with the same sentence; there `task create` used to fail at its
  fetch of the shared branch, and with `--dry-run` said `remote base
  branch does not exist`.
- A cleanup run asks a ref listing answered without the shared branch
  three more times before it refuses it, as it does when the remote
  cannot be reached. It no longer refuses an answer that also lists a ref
  whose name merely ends in the shared branch's, such as a branch
  `x/refs/heads/main`: that ref is left out, and the shared branch is
  read from its own row.
- The cleanup of merged branches after `refresh` makes no plan from a
  listing of the remote's branches that lacks the shared branch, and
  deletes no branch when the listing that confirms it lacks it. On such
  an answer it used to delete the local branch of a merged pull request
  and report the remote branch as absent.
- Every `git ls-remote` and `git fetch` call is a function of `GitRepo`
  that runs `git` (`remote_branch_oid`, `remote_refs`,
  `remote_refs_with_shared`, `remote_refs_bytes`, `remote_heads`,
  `remote_default_branch`, `fetch_branch`, `fetch_branch_objects`,
  `fetch_objects`, `fetch_mirror`), and the test that scans the other
  source files for raw query commands covers both commands. Pushes are as
  they were.
- Three ref listings now pass `--` before the remote name: the reviewed
  head of an archive, the registry binding and the archive reservation.
  Three others, in the archive code, now pass `-C <root>` instead of
  running in that directory. The answers are tested to be the same, byte
  for byte, for a ref that exists, one that does not, a wildcard, an empty
  remote and a remote that is missing.

### Added

- Tests that pin what a failing remote is to the code, against listeners
  on 127.0.0.1 inside the test process and stand-ins for `ssh` and a
  credential helper: a refused port, a peer that closes, answers
  something else or says nothing, HTTP 401, 403, 404, 500 and a page that
  is no repository, a missing path, a failing ssh. They run at the
  `GitRepo` functions (the error, the limit, and the state a stopped
  fetch leaves), at the callers of a ref listing in the cleanup, archive,
  registry, branch-cleanup, discard and rename code (what an empty answer
  leads to; the callers of `remote_branch_oid` in scaffold, transaction,
  archive cancel and adoption were read and not run) and at the binary
  for ten of the failures (`refresh`, `plan` and `publish` fail with Git's
  sentence and change nothing). `tests/e2e/COVERAGE.md` lists what no
  test covers.
- A test that fails when `Cargo.lock` gains a network client of the Git
  library or the library's features change.

## [0.8.20] - 2026-12-14

Every local Git operation now has exactly one implementation. An operation
is either done inside the process by the `gix` library or run by the `git`
executable; nothing chooses between the two at run time, and an operation
done in the process never runs `git` instead. Results are the ones `git`
gives for ordinary repositories; error texts are the program's own.

### Removed

- The environment variable `WORKSPACE_MGR_GIT_BACKEND` of 0.8.17 to 0.8.19
  (`auto`, `git`, and the test-only `library`). It is no longer read;
  setting it changes nothing.
- The second, `git`-running body of every helper that is done in the
  process, the list of moved helpers, the routing between the two bodies
  and every "doubt" that sent a question back to `git`, with the bounds
  that went with them (object size, `packed-refs` size, history length,
  number of trees or prefixes).
- The benchmark `bench_backends` and the test file `tests/git_backends.rs`,
  which compared the two bodies inside one build.

### Changed

- Done in the process by `gix`, always: branch and remote name checks;
  repository discovery, the Git directory and the common directory; config
  reads and remote URLs; reads of refs, `HEAD` and the current branch; ref
  updates and creations with their reflog entries; object kinds, blob
  reads, unreplaced objects, peeling; `hash-object` and blob writes; tree
  entries, listings (with sizes too) and file content at a revision;
  ancestry and merge base; changed paths and tree comparisons; the listing
  of new objects; the changes of the commits of a range; the ignore rule
  that decides a path. New in the process in this release: the ignore rule
  that decides a path, with its file and line (`ignore_rules`, was `git
  check-ignore -v -z --non-matching --no-index --stdin`, asked by `plan`,
  `publish` and the check of nested repositories); whether the ignore
  rules hide one path with the index left aside (`ignores_unindexed`, was
  `git check-ignore --no-index`); whether two trees differ below given
  paths (`changes_within`, was `git diff --name-only`); and the listing of
  new objects (`new_objects`, was `git rev-list --objects`, measured by
  `plan` and `publish`). A plan or a publication now starts no `git
  check-ignore` and no `git rev-list`.
- `ignore_rules` is Git's own walk written over the pattern lists of the
  `gix-ignore` crate, not the library's ignore stack, which differed from
  `git` in a fifth of the rows of 800 random repositories. It reads the
  root `.gitignore`, the `.gitignore` of each leading directory,
  `info/exclude` and the file of `core.excludesFile` (or the XDG default)
  in Git's order at each call, asks each leading directory before the
  path, and reports the line as it stands in the file.
- Every remaining `git check-ignore` and `git check-attr` call is a
  function of `GitRepo` (`shadow_ignore_rules`, `shadow_ignored`,
  `ignores_untracked`, `filter_attribute`), and the test that scans the
  other source files for raw query commands covers both commands. The
  texts `Git returned an incomplete nested ignore inventory` and `Git
  returned a mismatched nested ignore path` now read `Git returned an
  incomplete ignore inventory` and `Git returned a mismatched ignore
  path`.
- One dependency was added: `gix-ignore` 0.25.0 (MIT OR Apache-2.0), the
  version the pinned `gix` 0.91.0 pairs with, without default features, no
  C code and no network code. Its own dependencies were in `Cargo.lock`
  already; `deny.toml` is unchanged.
- Still run by `git`, always: fetch, push and `ls-remote`; commits; ref
  deletions; everything that reads or writes the index or the work tree;
  the worktree listing; the listing of refs under a prefix; on-disk object
  sizes; clean filters and attributes; ignore questions that read the
  index or are asked for a stand-in work tree; changed paths with rename
  detection; the history of a manifest over all refs; commit messages.
- `GIT_CONFIG_PARAMETERS` (what `git -c` hands to an alias or a hook) is
  read by the operations done in the process, like the other
  `GIT_CONFIG_*` variables.
- A `.gitignore` that begins with a byte order mark other than the one of
  UTF-8 is read as Git reads it: the mark is part of the first pattern. A
  carriage return at the end of the last line of an ignore file, without
  a line feed, is dropped as Git drops it.
- `publish` refuses a path that Git lists as ignored where no rule read in
  the process hides it, or only a negated one does, instead of letting it
  pass: the two readings parting is reported, never taken for "no machine
  rule". A directory that a negated rule re-includes is looked into, as
  one that no rule names already was.
- The merge base is every best common ancestor (`merge_bases`, as
  `git merge-base --all`), no longer one picked by commit time. Where a
  task branch and its base branch cross and share several, a publication
  reads the configuration they hold if it is the same in all, and
  otherwise refuses and asks for the base branch to be merged first.
- `core.worktree` of a separate Git directory is read from that
  directory's own configuration file only, as Git reads it during setup,
  by one function for the local state and for the infrastructure
  manifest; a file that one includes, or the file of the user, no longer
  counts, and a `~` in it is not expanded, as Git does not expand it.
- `ignore_rules` stops where `git` stops: at `info/exclude` or the file of
  `core.excludesFile` that is a directory (they used to count as no
  file), at `core.excludesFile` without a value or with a `~` and no
  `HOME`, and at a `core.ignoreCase` that is no boolean. An empty `HOME`
  is joined as Git joins it, and a configured path keeps its bytes. Given
  `GIT_DIR` or `GIT_COMMON_DIR`, `info/exclude` is named below the
  directory as the variable spells it, as Git names it. A path with a
  leading `:` is refused.
- `optional_oid` and `symbolic_target` refuse a name that is neither
  `HEAD` nor a valid full ref name, where they used to find nothing.
- A ref update made in the process beside `git pack-refs` or `git gc` no
  longer fails with `cannot lock ref` where the library compared the ref
  with a `packed-refs` that the other process had just replaced: the ref
  is read anew under the locks and the update is tried again, five times
  at most. An update that takes any value (the remote-tracking branch
  after a push) names in its reflog line the value it replaced, also
  then. A ref lock that cannot be taken is reported with its causes.
- Remote URLs follow `git` in three more ways: an `insteadOf` or
  `pushInsteadOf` with an empty value rewrites every URL; a `url`,
  `pushurl`, `insteadOf` or `pushInsteadOf` key without a value is an
  error for every remote; a remote whose name begins with `/` is no
  remote. `No such remote` is the program's own error, no longer one that
  poses as an exit of `git`. `doctor` checks the remote in the process.
- A ref update made in the process that is refused is reported as
  `cannot update the ref <name>: ...`, no longer as an exit of `git`; a
  locked ref is still told apart from a remote that cannot be reached.
- An object that is not found at once is looked for in the repository
  opened anew, with the same configuration (what `git -c` hands down
  included), at most once in a query.

### Setups that are now an error

These used to be handed to `git` silently. An operation done in the process
now fails with `unsupported Git setup: ...` and names the setup:

- refs stored in a reftable (`extensions.refStorage`), an unknown
  repository extension, and a repository format version above 1 (reported
  as a repository that cannot be opened);
- `GIT_DIR` or `GIT_COMMON_DIR` that name another repository than the one
  the command works in, `GIT_WORK_TREE` that names another directory than
  its root, and `GIT_OBJECT_DIRECTORY` or
  `GIT_ALTERNATE_OBJECT_DIRECTORIES`;
- a grafts file (`info/grafts` or `GIT_GRAFT_FILE`), for ancestry, merge
  base, the listing of new objects and the changes of a range;
- an object that a partial clone has not fetched: no remote is contacted,
  fetch the object with `git` and repeat the command;
- a `reference-transaction` hook (a file in the hooks directory or a
  `hook.<name>.event` setting), for ref updates, which are not made;
- a remote that only a legacy `remotes/<name>` or `branches/<name>` file
  defines, for remote URLs;
- a tree nested deeper than 128 directories;
- an ignore file the pattern parser would read otherwise than Git, with
  the file and the line: one larger than 100 MiB (Git 2.45.3 and later
  pass over it); a NUL byte in a line; a pattern of white space other
  than spaces alone; 64 asterisks or more, or more groups of `**` than
  the library follows; a bracket and a colon that name no set; with a Git
  older than 2.52, two asterisks beside other text or more than two in a
  row; where `core.ignoreCase` is true, an escaped letter or a backslash
  at the end of a pattern, a class whose letters Git does not fold
  (`[O]ther`, `[!X]`, a range from one case into the other, a named class
  of letters) and a byte of a Latin-1 capital letter; and folded case in
  a locale whose character set is neither UTF-8 nor the one of the C
  locale;
- with a Git older than 2.46, an empty URL of a remote, which those
  releases keep as a URL where later ones clear the list;
- a ref file that is a symbolic link to a name below `refs/`, which Git
  reads as a symbolic ref (`core.preferSymlinkRefs`), for every read of
  that ref;
- a configured path in the home of another user (`~name/`), below
  `%(prefix)/` or marked `:(optional)`, wherever it is read as a path
  (`core.excludesFile` for ignore rules among them), where such a read
  used to give the value as it stands or, once refused, count as a key
  that is not set; and, for ignore rules, `core.worktree` that names
  another work tree than the checkout.

### Known differences

`docs/architecture.md`, "Known differences from `git`", lists what is read
differently from `git` and left so. The ones most likely to be met: a
`packed-refs.lock` left behind refuses a ref update; and a ref update
writes a reflog only where `core.logAllRefUpdates` begins one.

## [0.8.19] - 2026-12-12

Comparisons of two trees and the walk that replays what a task branch
changed are now made inside the process where the result is the one `git`
gives. The `git` executable still does everything else, is still required,
and remains the reference: every operation keeps its `git` body, and tests
ask both on equal repositories, on random trees and histories among them,
and require equal answers in equal order.

### Changed

- The paths that differ between two commits (`git diff --name-only
  --no-renames`, asked by `refresh`), the entries that differ between two
  trees (`git diff-tree -r --no-renames`, with and without a selection of
  names, asked by the cloud-usage measurement of `plan` and `publish`), and
  what each commit of a task branch changed among the pointer files (`git
  log --reverse --full-history --raw <target> --not <base> -- <pointers>`)
  are answered in the process.
- These answers do not come from the library's own diff or revision walk,
  which differ from `git` in order, modes and missing-object handling. They
  are ports of the rules in Git's source that decide the output, over trees
  and commits the library has read and checked. Where Git's answer is not
  the exact difference (commit dates that run backwards), the port gives
  Git's answer.
- An answer is whole or it is Git's: a walk reads at most 512 commits, a
  comparison descends at most 256 levels and, past 256 trees, reads on
  only from packs, and past any of these, or on a missing, damaged or
  unusual object, `git` answers. An error is never read as "no change".
  None of these answers authorizes a deletion.
- `git` answers when: any key is set in the sections `diff` or `color`
  (except `color.ui` and `color.diff` with a plain switch word, `diff.tool`
  and `diff.guitool`), for the walk also in `log`, `format`, `grep` or
  `mailmap`, for `git diff-tree` also in `index`; `core.maxTreeDepth` or a
  promisor remote is set; `core.hooksPath` has no value in any file; a submodule entry moves,
  appears or disappears among the compared paths (settings Git reads from
  `.gitmodules` and the index can hide it); the repository is shallow or
  has grafts or replace refs; a revision is not a full object ID (or, for
  a comparison, a full ref name); a file in the checkout has the name of a
  revision argument. The cases of 0.8.17 and 0.8.18 apply as before.
- The first comparison of two trees in a process, and the first after the
  index file changed, is made by `git diff-tree`: Git reads the index
  before it compares and fails on one it cannot read, and the library does
  not judge an index. Later comparisons in the same process are the
  library's.
- Still always `git`: the object listing of the cloud-usage measurement
  (`git rev-list --objects`; a library body exists and is tested, and is
  not used because it is slower than `git` on large trees stored as loose
  objects); the two `git diff --name-only` of an archive cancellation
  (rename detection, and the answer decides whether a branch is moved back
  or deleted); `git log --all` in `doctor` and in the storage migration;
  `git show` of a commit message; and every command on a private index
  (`read-tree`, `add`, `update-index`, `ls-files`, `diff --cached`,
  `status`, `write-tree`): that index is filled from the work tree, and
  the library writes no index.
- `WORKSPACE_MGR_GIT_BACKEND=git` sends these comparisons and the walk to
  the `git` executable as well, as in 0.8.15.
- Known differences from `git`, each avoided by
  `WORKSPACE_MGR_GIT_BACKEND=git`: the commit-graph file is not read, so a
  graph file that disagrees with the stored commits changes Git's walk and
  not the library's; an index file that became unreadable while its size,
  times and inode stayed the same is not noticed by a comparison; the
  configuration rule was measured with the keys of Git 2.54.0 and goes by
  section. `core.maxTreeDepth` set outside the repository's own config file
  is still not followed by the tree reads of 0.8.17.
- A repeated comparison takes 0.4 to 0.7 ms instead of 7 to 9 ms when one
  directory changed, and 1.6 ms (packed) or 7 to 8 ms (loose) instead of 8
  or 11 ms when 60 did; the walk over 5 commits 0.6 to 2.2 ms instead of 8 ms,
  over 50 commits 3 ms (packed) or 14 ms (loose) instead of 9 or 21 ms
  (Apple M4, Git 2.54.0). `refresh` over 1,200 changed paths starts 32 Git
  processes instead of 33, a first `publish` 108 instead of 111, a second
  one 114 instead of 119, a `plan` of a published task 63 instead of 64,
  `task create` 11 as before. A plan of a task that is not pushed yet
  gains nothing: one `git config --list` stands in for the one `git
  diff-tree` saved. The times of the commands did not change measurably.
- No dependency was added or changed: `Cargo.lock` and `deny.toml` are those
  of 0.8.18 but for the version. The release binary grows from 12.88 MB to
  12.98 MB.

## [0.8.18] - 2026-12-11

Local Git writes that need no index and no work tree, config reads and
remote URLs are now done inside the process by the `gix` library where the
result is the one `git` gives. The `git` executable still does everything
else, is still required, and remains the reference: every operation keeps
its `git` body, and tests make each write by both on equal repositories and
require equal repositories afterwards.

### Changed

- Ref updates and creations with an expected old value, an expected absence
  or neither (`git update-ref` without `-d`) under `refs/heads/` and
  `refs/remotes/`, with their reflog entries; loose object writes and object
  IDs of blobs and of archive control objects (`git hash-object`); `git
  config --get`, `--bool` and `--path` for one key; and `git remote get-url`
  with `insteadOf` and `pushInsteadOf` rewriting are done by the library.
- A write is decided before its first byte: every check runs before anything
  is written, and when the library is not sure `git` makes the whole write.
  After the library began to write, `git` is not run for that operation. A
  compare-and-swap that does not hold, a locked ref and every other refusal
  are still found and reported by `git`, with the same error text and class.
  The library locks refs with Git's own `.lock` files and waits for none: a
  lock that is not free at once sends the update to `git`.
- Git's configuration is no longer read value by value. `git config --list`
  is run once per repository and process, and again when a config file
  changed; config values, remote URLs, the committer of a reflog entry, the
  hooks path and the settings below all come from that one answer.
- `git` makes the write when: a `reference-transaction` hook exists,
  `core.hooksPath` is not an absolute path or any `hook.<name>.*` key is set
  (Git 2.54 runs hooks defined in the configuration);
  `core.logAllRefUpdates` is not
  true; any `core.fsync*`, ref lock timeout, `core.bigFileThreshold` or
  `core.preferSymlinkRefs` is set; `core.sharedRepository` is set outside
  the repository; the configuration has an `include` or `includeIf`; the
  committer is not given plainly by `GIT_COMMITTER_NAME`/`_EMAIL`,
  `committer.*` or `user.*` (a name or email with white space of any kind
  at an end is not plain), or `GIT_COMMITTER_DATE` is set; `TZDIR` is set
  or `TZ` is not the name of a zone; `packed-refs` is above 1 MiB, where
  Git's search of the file is faster than the library's reading; the ref is
  symbolic, outside the two namespaces, or its directory holds no other
  loose ref (the first update after `git gc`); `HEAD` names the branch and
  the branch is unborn or already holds the value; a file, directory, packed
  ref or lock is in the way; the object is in a pack or an alternate, above
  32 MiB, or a tree or commit that is not an archive control object. A
  config path that starts with `~`, `:` or `%(` is expanded by `git`. A
  remote URL is left to `git` when the remote is not set in the repository's
  own config file, has an old `remotes/` or `branches/` file, or has a URL
  or rewrite rule that is empty or not plain text. The cases of 0.8.17 (a
  `GIT_` variable that changes what Git does, a bare repository, reftable,
  replace refs and the rest) apply as before.
- Still always `git`: `update-ref -d` (the library removes directories and
  rewrites `packed-refs` where Git does not), `commit-tree` (Git's identity
  and encoding rules decide the commit ID), `hash-object` with filters,
  `git var`, the two `core.worktree` reads, the index and work tree, and
  every network operation.
- `WORKSPACE_MGR_GIT_BACKEND=git` now sends these writes and reads to the
  `git` executable as well, as in 0.8.15.
- Known differences from `git`, each avoided by
  `WORKSPACE_MGR_GIT_BACKEND=git`: a process killed by a signal during a
  write by the library can leave a `.lock` file or an `objects/.tmp*` file,
  which Git would have removed on `SIGINT` or `SIGTERM` (delete the file
  when no other process works in the repository); `packed-refs.lock` is held
  for the moment of a ref update, so a `git pack-refs` or `git gc` at that
  moment waits; the compressed bytes of a loose object differ, its content,
  ID and mode do not; a ref update that fails after its locks were taken (a
  reflog that cannot be written) is reported with the library's description
  behind Git's `update_ref failed for ref`; config values are as fresh as
  the config files that are watched; the time zone of a reflog entry is read
  by `jiff`, and a zone it cannot tell is left to `git`.
- With an `include` or `includeIf` in a config file the listing is not
  used: `git` answers config values and remote URLs and makes these writes
  as in 0.8.17, after one `git config --list` per command.
- A repeated ref update takes about 0.6 to 0.8 ms instead of 7 ms, a blob
  write 0.3 to 0.4 ms instead of 6 to 7 ms, the three objects of an archive
  control envelope 1.1 ms instead of 20 ms, a remote's URL pair 0.3 ms
  instead of 12 ms (Apple M4, Git 2.54.0). A command that makes one such
  call gains nothing: the one `git config --list` stands in for the one
  process saved. `refresh` over 1,200 changed paths starts 33 Git processes
  instead of 35, `publish` 111 instead of 112, `task create` 11 as before,
  and their times did not change measurably.
- No dependency was added or changed: `Cargo.lock` and `deny.toml` are those
  of 0.8.17. The release binary grows from 12.5 MB to 12.9 MB (the 11.7 MB
  given for 0.8.17 below was measured before `main` was merged into it).

## [0.8.17] - 2026-12-11

Local read-only Git queries are now answered inside the process by the `gix`
library where it is sure of the answer. The `git` executable still answers
everything else, is still required, and remains the reference: every query
keeps its `git` body, and tests run both on the same repositories and require
equal results.

### Changed

- Ref lookups, the current branch, ancestry and merge base, tree entries and
  listings without sizes, file content at a revision, object kinds, blob
  content, name validation and the Git directories of a checkout are read by
  `gix` 0.91.0, pinned to that exact version and built without its network
  features and without C code. The repository is opened anew for every query,
  so nothing read from it is kept and a ref or object written by a `git`
  process in between is seen. Ref listings, tree listings with sizes, the
  worktree listing, on-disk object sizes, the index and work tree, every
  write and every network operation still run `git`.
- `git` answers whenever the library is not sure: a ref or object that does
  not exist, any error, a ref file, `packed-refs` file, tree, commit, tag,
  loose object or pack that is not in the form Git writes, and revisions
  other than a full object ID, `HEAD` or a full ref name. It answers every
  query that reads the repository (name validation reads none and is always
  answered in the process) when a `GIT_` variable is set that could change a
  read (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR`, `GIT_OBJECT_DIRECTORY`,
  `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_NAMESPACE`,
  `GIT_CEILING_DIRECTORIES`, `GIT_CONFIG_*` and any the program does not
  know), and for a bare repository, reftable, `extensions.worktreeConfig` or
  an unknown repository extension, replace refs, `info/grafts`, a `shallow`
  file Git cannot read, alternates of alternates, a promisor remote, an
  `include` or `core.maxTreeDepth` in the repository config, a root path that
  is not UTF-8, and a repository the user does not own. Errors and "does not
  exist" answers therefore read as before.
- Git refuses to run with a configuration value it cannot read, in whichever
  file it is. Before a read answered in the process is used, `git` is asked
  once per repository whether it starts there (one `git rev-parse`), and
  again when a Git config file of the repository, the user or `/etc` has
  changed. If it does not start, the read goes to `git` and fails with Git's
  message, as in 0.8.15.
- `WORKSPACE_MGR_GIT_BACKEND=git` makes every local read run the `git`
  executable as in 0.8.15. Use it when a command reads something other than
  what `git` prints, and report the difference. `auto` (the default) lets the
  library answer; any other value is an error.
- Known differences from `git`: with a user or system Git config file that
  Git cannot parse, branch and remote names are still validated in the
  process, while every command that reads the repository or runs `git` fails
  as before. `core.maxTreeDepth` set only in the user or system config is not
  seen by tree reads in the process, which walk up to 256 levels. A value Git
  refuses only inside one command and not at its start is not noticed, except
  `core.hooksPath` without a value in the repository config.
  `WORKSPACE_MGR_GIT_BACKEND=git` gives Git's answer in each case.
- A single read takes about 0.2 to 0.8 ms instead of the 6 to 14 ms of one or
  two `git` processes (Apple M4, Git 2.54.0). `refresh` over 1,200 changed
  paths starts 35 Git processes instead of 87 and takes 0.47 s instead of
  0.87 s. With 100,000 packed refs a read costs the same 6 ms either way.
  The release binary grows from 10.1 MB to 11.7 MB.
- The license allow list of `deny.toml` gained `Zlib`, the only license
  `zlib-rs` and `foldhash` are offered under; both come with `gix`.

## [0.8.16] - 2026-12-09

### Security

- YAML is read and written with `serde-saphyr` 3.0 (pure Rust, maintained)
  instead of `serde_yaml`, which is unmaintained and brought in
  `unsafe-libyaml`, a machine translation of the C library
  (RUSTSEC-2024-0449).

### Changed

- Written YAML may differ in style: a string is quoted with double quotes
  where it was quoted with single quotes, a string that a YAML 1.1 reader
  takes for a boolean or a number (`yes`, `on`, `12:30`) is now quoted, and a
  string with a line break in a rewritten legacy pointer is written on one
  line with escapes. Values, unknown keys and the order of keys are kept, and
  human-readable reports keep their structure.
- Legacy pointers as DVC and earlier releases write them are read to the same
  values, with one exception: a path or other string with the line separator
  U+2028 or U+2029 that a release up to 0.8.15 rewrote is read with two extra
  spaces after that character, because these are now ordinary characters
  instead of line breaks. A checksum, ETag or version ID that an earlier
  release wrote without quotes and that looks like a number too large for a
  float (`1234567890123456e789012345678901`) is still read as text.
- Some forms that neither DVC nor an earlier release writes are now read
  differently:
  - Refused: `.inf` and `.nan` without quotes where any value is accepted, a
    value whose explicit tag contradicts it (`!!int yes`), a repeated key that
    the reader does not use, a byte order mark inside the document, a comment
    that follows a quoted value without a space (`'a'#b`), collections nested
    more than 64 deep, and a document in which one anchor is referenced
    hundreds of times.
  - Accepted: a tab before a value, an empty key (`: value`), an unknown
    directive.
  - Read differently in fields this program does not use but keeps when it
    rewrites a pointer: an application tag (`!custom value`) is dropped, a
    block of lines that ends the file without a line break gains the final
    line break, and U+0085 is an ordinary character instead of a line break.

## [0.8.15] - 2026-12-08

This release prepares the replacement of the `git` executable by a Git
library for local read-only queries. No library is used yet: every Git
operation still runs the `git` executable. The local queries (refs, ancestry,
trees, file content at a revision, object kinds and sizes, repository
discovery, the worktree listing) now go through one set of typed functions,
and each of them tells "no" and "absent" from a Git failure.

### Changed

- Git older than 2.36.0 is refused with one error that names the version found
  and where it is, instead of failing at the first Git option that version
  does not know (`worktree list -z`, `checkout-index
  --ignore-skip-worktree-bits`). `setup` checks the version, and `doctor`
  reports it in `repository-runtime`; with Git missing or too old, `doctor`
  reports that one check and stops.
- Git runs with `LC_MESSAGES=C`, with `LC_ALL` and `LANGUAGE` removed and the
  character type of `LC_ALL` kept as `LC_CTYPE`. Git's messages quoted in
  errors are therefore always English, and a locked ref is recognized whatever
  the user's language is. Programs Git starts (ssh, credential helpers, hooks,
  filters) inherit this.
- Git runs without `GIT_LITERAL_PATHSPECS`, `GIT_GLOB_PATHSPECS`,
  `GIT_NOGLOB_PATHSPECS` and `GIT_ICASE_PATHSPECS`. Git sets these for the
  hooks and aliases of `git --literal-pathspecs` and its sibling options;
  with the first one inherited, every path that this program marks as literal
  matched nothing, so tree, index and work-tree checks read existing paths as
  absent, and with the last one Git refused those commands.
- A local ref that Git cannot read is reported as an error instead of being
  read as a ref that does not exist. A broken ref file or a symbolic ref
  without a target fails the commands that look that ref up, and
  `branch cleanup`, the archive destination protection listing and the S3
  purge protection listing (so every command that cleans up S3) fail when Git
  leaves such a ref out of a listing with a warning. A ref that does not exist
  is still read as absent whatever else Git prints (a configuration warning,
  `GIT_TRACE` output). A failing `git symbolic-ref` is likewise an error, not
  "symbolic" (`branch cleanup`) or "no remote default branch" (`manage`).
- `doctor` reports why a configured remote name is refused in
  `publication-remote`, instead of saying that the remote does not exist.
- A repository that Git finds but cannot open (an unsupported repository
  format, a `.git` file Git cannot parse, an ownership Git does not trust) is
  reported as `cannot open the Git repository at <path>` with Git's reason,
  instead of `not inside a Git repository`. A `.git` file that points to a Git
  directory that no longer exists is still reported as `not inside a Git
  repository`, in both of Git's wordings for it (`not a git repository` in
  Git 2.54, `gitfile does not point to a valid repository` in Git 2.56).
- A failed worktree listing after a temporary preparation worktree is removed
  is reported as a cleanup failure instead of being read as "not registered".
  A worktree path that is not UTF-8 is an error wherever worktrees are listed.
- A shared-branch revision that Git cannot read is an error instead of being
  read as "the path is not there". `archive` (destination check),
  `archive cancel` (published receipt check), `task discard` and `task rename`
  (published task path checks) stop instead of proceeding, the
  `minimum_cli_version` gate of a fetched revision is no longer skipped, and
  the archive completion and pending-rename checks no longer treat the receipt
  as unpublished. `task upgrade` reports Git's failure instead of asking for a
  task manifest on the shared branch, and `refresh`, like every command that
  fetches a revision, applies the `minimum_cli_version` gate or stops. A path
  whose tree entry exists but whose object is missing now counts as present in
  these checks.
- A Git failure while checking that a commit is held locally is reported as
  that failure, instead of starting a fetch that ends in "changed while it was
  being inspected". An object of another kind under the expected commit ID is
  an error.
- A directory at the path of an archive receipt or task manifest on the shared
  branch is an error, instead of being read as an unpublished or invalid file.
- The S3 purge protection of archive sources keeps a source directory that
  contains another archive source. The directory listing used before left the
  outer one out when both were asked for together, so only the inner source
  was protected while a live branch or tag still held both.
- The scans for small Git LFS pointers below archive sources and destinations
  match those directories literally. A top-level directory whose name starts
  with `:` was read as Git pathspec magic before, so another directory was
  scanned or the command failed.
- A record Git prints for a tree entry or an object size that does not have
  the expected shape is an error wherever trees are listed, and the cloud
  usage measurement fails when Git answers for fewer objects than were asked.
  A blob whose size Git cannot read (`BAD` in the listing: the object is not
  in the local object store) is skipped by the Git LFS pointer scans, as
  before.

## [0.8.14] - 2026-12-08

### Fixed

- `refresh` cleanup of a published archive prefix reads each destination
  version's HEAD once per prefix instead of once more before every further
  1,000-version delete batch and before the prefix is reported clean. Those
  later checks list the destination again and require every row (key, version
  ID, size, ETag, delete-marker kind, current flag) to equal the verified
  pass; the registry is read again and the Git binding confirmed as before. A
  prefix with nothing left to delete is verified once instead of twice.
- A permanent exact-version deletion that fails transiently is sent again
  after a growing delay, up to five sends, and a final failure names the
  request, how many versions were still outstanding and how often it was sent.
  Versions a provider refuses transiently inside an otherwise successful
  `DeleteObjects` answer are asked again without the ones it acknowledged.
- When the answer to a deletion is lost, or reports an internal error for a
  version, and the repeat reports that version as no longer existing, it
  counts as deleted. This holds per version: a version the provider only
  refused as busy, or that was not part of a request whose outcome is unknown,
  is still an error when it turns out to be gone, as on a first request.
- A failure in one cleanup group no longer discards or stops the others.
  Finished groups keep their checkpoints, unrelated groups still run, and the
  report names every failed group and keeps what the run did delete. No
  further group starts once eight groups in a row could not reach the storage
  provider or the Git remote, or once progress could not be saved. Groups
  refused for a reason of their own, such as a missing binding, are listed and
  do not stop the others.
- When a group's checkpoint cannot be saved, the report's `deleted` still
  lists the versions the provider deleted for that group, while their records
  stay queued as the last saved checkpoint holds them.
- When the shared branch moves during cleanup, the receipt is checked again at
  the new revision. Cleanup of that prefix is refused only if the receipt is
  no longer published there or another receipt is. Before, any push to the
  shared branch during a prefix failed it.
- Cleanup no longer creates a missing archive registry binding. If the Git
  binding of a published archive is absent on the remote, cleanup of that
  prefix stops with "archive registry has no canonical Git coordination
  binding" and deletes nothing.
- A fetch or ref listing that cannot reach the Git remote during cleanup is
  repeated up to three times with backoff, including the fetch of the registry
  bindings that protect archive destinations; the final error is Git's own
  message. Groups that run together no longer fetch those bindings at the same
  time, which Git fails when two fetches lock the same local ref.
- A Git network call of cleanup has a time limit: a ref listing
  (`git ls-remote`) that has not finished after 60 seconds and a fetch that
  has not finished after 10 minutes are stopped and count as a failed attempt.
  A connection to the Git remote that hangs therefore holds the waiting groups
  for a bounded time instead of without limit: four attempts and about 9
  seconds of backoff, which is a little over 4 minutes for a ref listing and a
  little over 40 minutes for a fetch. The final error says that `git fetch` or
  `git ls-remote` was stopped, and a line on stderr says that cleanup is
  waiting once a question is unanswered for 10 seconds. The ref listing that
  checks the binding of a retained archive destination, in cleanup and in the
  archive command, is stopped after 60 seconds as well and is asked once, not
  repeated. A stopped Git command is first asked to end, so that it
  removes its own lock files, and killed 2 seconds later if it is still
  running; its output is never used.
- The time limit of these calls includes any credential, passphrase or
  host-key prompt, which still works when answered within the limit. An SSH
  agent, keychain or credential helper is recommended for cleanup. Only the
  Git command is stopped: a helper it started, such as `ssh`, may stay until
  its own timeout, and a prompt it left on the terminal answers nothing.
- A Git command of cleanup that exited while a process it started still holds
  its output open fails as "exited ... but its output did not end" and is
  repeated like an unreachable remote, instead of being waited for.
- A cleanup fetch that fails because a ref of the local repository is locked
  ("cannot lock ref", "Unable to create '....lock'") is no longer repeated or
  reported as an unreachable remote. The error is Git's message with the
  advice to check for another running Git process and, if there is none, to
  remove the stale lock file. workspace-mgr never removes a lock file.
- The error for a receipt that is not published on the shared branch includes
  Git's answer instead of only "requires ... its exact published Git receipt".
- The cleanup report's `deleted` lists only versions the provider deleted in
  this run, including other generations of a retired object. Queued versions
  that were already gone are listed in the new `already_absent` field, and
  `refresh` no longer reports `s3_purged` when nothing was deleted.
- A failed destination HEAD ends the verification of that prefix instead of
  still reading the rest of its inventory.

### Changed

- `refresh` cleans up unrelated archived prefixes at the same time, up to
  eight, instead of one after another. A prefix nested in another, or archived
  onward from another archive's destination, still waits for it. Each group is
  checkpointed as it finishes.
- `refresh` remembers archive receipts whose source prefix was verified empty
  in the private file `.workspace-mgr/local/s3-purge-clean.json`, keyed by the
  SHA-256 of the receipt, and does not queue and verify them again on every
  run. A record holds for seven days; after that the prefix is listed again,
  so a version written under it in the meantime is reported. A changed receipt
  is verified in full, and deleting the file forces full verification. The
  record can only skip a verification and never authorizes a deletion.
- Cleanup opens one storage connection, checks bucket versioning once and
  fetches the shared branch once per run, instead of for every archived
  prefix. It asks the Git remote once before and once after each prefix's
  deletions, with one listing that covers the shared branch and all registry
  bindings, instead of one fetch and five separate questions per prefix.
  Cleanup reads each prefix's registry receipt once before deleting instead of
  twice, and does not look for registries above objects that belong to a
  prefix being cleaned.
- Destination HEAD requests of one archive run through one rolling pool
  instead of chunks of 16 that each waited for their slowest answer. All
  prefixes verified at the same time share one limit of 32 requests in flight.
- S3 cleanup prints progress on stderr: a line before it reads the remote, and
  one line per group with deleted, already-absent, retained and protected
  counts and the elapsed time, or the failure.
- Cleanup with tens of thousands of queued versions no longer copies the whole
  queue at every checkpoint or compares every version with every prefix, and
  reads the shared branch's receipts once per run.

## [0.8.13] - 2026-12-08

### Fixed

- A stalled S3 request is ended much sooner than the 30-minute whole-request
  limit. Request headers must be sent within 60 seconds. Response headers must
  arrive within 2 minutes for a read, 5 minutes for a small write, and two
  minutes plus one second per MiB for a server-side copy of a known size.
- Archive and task-rename publication repeats a version copy that failed
  transiently, up to five times per version with increasing delays, instead of
  failing the whole publication on one dropped connection or HTTP 503 among
  thousands of copies. Before each repeat it reconciles the
  destination with the private journal exactly as a later invocation would,
  so a copy whose response was lost is adopted rather than written twice.
  When the outcome of the failed write is unknown, it waits as long as a copy
  of that size can take and reconciles a second time before repeating, and
  checks the destination again right after the repeat. A delete marker whose
  outcome is unknown is adopted when present and never written again in the
  same invocation.
- A Git claim read made for an archive write is repeated when Git cannot reach
  the remote; an answer that differs from the claim stays final.
- A buffered S3 request body of 64 KiB or more waits up to one second for the
  provider's go-ahead (`Expect: 100-continue`) before it is sent. A provider that refuses a
  request from its headers alone, as Backblaze B2 does for the `If-None-Match`
  condition of a registry receipt, closes the connection without reading the
  body; with a large receipt, such as the one of a task with thousands of
  versions, that ended in a broken pipe which hid the answer, so the
  unconditional fallback was never reached and publication failed every time.
- Archive registry publication repeats the write of a registry receipt, up
  to four times with increasing delays, when the provider is known not to
  have applied it: it answered as busy, or the connection broke while the
  request was still being sent. A broken pipe is now recognised as such a
  failure. A write whose outcome is unknown is still left to the next
  publication, which first reads what is there.
- Buffered S3 reads (HEAD, GET and listings) repeat a transient failure up to
  four times with backoff and jitter, and managed-storage downloads back off
  between their repeats. This covers `refresh` prefetch and archive
  eligibility checks over many tasks.
- An unsuccessful S3 response whose body is not XML keeps its HTTP status
  instead of being reported as an invalid XML response.

### Changed

- Archive and task-rename publication copies up to 16 versions of different
  objects at once, each with one standard S3 `CopyObject` request, instead of
  one version at a time; the copy of a history of thousands of small objects
  was bound by one network round trip after another. The versions of one
  object, delete markers and versions over 256 MiB are still written one at a
  time in their order. Every answer of a batch is journaled before a failure
  is reported, and a version whose answer was lost is adopted by the
  ownership token its copy carries, also when several are pending. An
  interrupted copy that left several versions pending must be continued with
  this version or later; an earlier version refuses it without writing.
- A continued archive copy that finds writes of an earlier attempt unanswered
  waits until they have had the time to land, counted from the journal's last
  save, which now precedes every request that creates a version, and looks
  again before it sends anything a second time. A version sent twice without
  an answer is looked for once more after the second, also across attempts.
- The S3 client keeps up to 32 idle connections for reuse instead of 3, so
  that 16 concurrent requests do not open most of their connections anew.
- While versions are being copied, a payload copy reuses the remote's answer
  about its Git copy claim for up to 10 seconds, by both the monotonic and the
  wall clock, instead of asking Git before every version; one Git round trip
  per version made up most of the time of a copy of thousands of small
  versions. Should the claim be removed or replaced out of band, payload
  copies started within those 10 seconds are still sent, each carrying the
  transaction token that `archive cancel` cleans up by. The first and final
  check of a copy, a delete marker and a multipart completion always ask the
  remote, and every local check still runs before each write.
- Errors from buffered S3 calls and from failed connections name the request:
  operation, method, object path, version or upload identifiers and, when it
  was repeated, how many times it was sent. They include the provider request
  ID from the response headers when the body carries none.
- A failed managed-storage prefetch suggests checking credentials and provider
  caps only for a refusal. A transient provider or connection failure says so.
- Long archive publication reports progress on stderr every 30 seconds, by
  task and by copied version, and reports each copy retry. Operations that
  finish sooner print nothing.
- A connection that the local system refuses (permission denied) is reported
  as `TransportRefused` and is not repeated.

## [0.8.12] - 2026-12-07

### Changed

- `task create`, `task adopt`, `task rename` and `archive` now require a
  synchronized shared checkout. After fetching the configured base branch they
  refuse, including with `--dry-run`, unless the local shared branch equals the
  fetched revision, and direct the agent to `workspace-mgr refresh`. Previously
  only infrastructure task creation made this check. Commands that change an
  existing task, such as `plan`, `publish` and storage commands, and
  `archive --cancel` are unaffected.

### Security

- Update rustls, rustls-webpki, webpki-roots, serde_json and url to releases
  that fix their published RustSec advisories.
- Replace the unmaintained chrono dependency (RUSTSEC-2026-0543) with jiff.
  Timestamp formats written to task identifiers, cloud-usage records, S3
  signatures and archive receipts are unchanged.

## [0.8.11] - 2026-10-08

### Fixed

- Refresh retires copied archive source versions in guarded S3 batches,
  normalizes duplicate queue aliases and checkpoints completed groups so
  retries retain progress. Retirement waits for the canonical receipt to reach
  shared main; storage failures report pending cleanup separately from successful
  Git synchronization.
- Task rename preserves existing S3 history through verified server-side copies
  instead of uploading unchanged payloads again. Published copy bindings remain
  available for historical hydration and subsequent archive migrations. S3 rename
  publications require CLI 0.8.11.
- Doctor recognizes canonical copied archive history at historical filenames,
  including versions absent from current local outputs, while still reporting
  missing copies, unmapped versions and obsolete source prefixes.

### Changed

- Batch Git refresh queries and checkouts with literal, NUL-framed paths and
  prepare storage revisions without materializing unrelated payloads.

## [0.8.10] - 2026-10-08

### Fixed

- Archive S3 copies use lowercase ownership metadata keys within B2's 50-byte
  file-info limit. The full per-version ownership token, original metadata,
  tags and object properties remain intact; retries and cancellation also
  recognize existing copies with the previous long marker keys.
- Archive publications require CLI 0.8.10 so older writers and cancellation
  commands cannot misread the compact ownership markers. Private journals,
  public receipts and S3 registry formats are unchanged.

## [0.8.9] - 2026-10-08

### Fixed

- Archive source reservations and canonical registry bindings use deterministic
  Git commits containing only control JSON, instead of tags pointing directly
  to large blobs that GitHub can reject with a Git LFS integrity-check error.
  Exact compare-and-create ownership, copy verification and protected retirement
  remain required. Existing blob bindings retain retry and cancellation support
  without rewriting their references.
- Archive publications require CLI 0.8.9 so older readers cannot misread the
  new Git control bindings. Public receipt and S3 registry formats are unchanged.

## [0.8.8] - 2026-10-08

### Fixed

- Archive publication preserves each moved task's existing Git, Git LFS and
  S3 placement, including batch archives with newly adopted legacy tasks.
  Existing large Git/LFS payloads are no longer classified as new S3 uploads
  merely because their directory moved.
  Publications retaining archived Git LFS pointers require CLI 0.8.8 so older
  clients cannot write the materialized payload as an ordinary Git blob.
- Verified relocation of existing S3 history is no longer charged again as
  newly retained payload of the archive task. New or changed payloads and
  new control objects still count toward its limit. Copy verification and
  protected source retirement remain required.

## [0.8.7] - 2026-10-08

### Changed

- Batch Git tree, blob, index, receipt and nested-repository checks shared by
  planning, publication, storage and history operations. Parse directory
  manifests and resolve cache routing once per verification phase.
- Reuse local hashes within a phase only while file-generation checks match,
  compute required digests in one pass, and parallelize independent hashing
  and cache checks across available CPU cores.
- Bound independent S3 reads and checks to 16 workers, upload four objects
  concurrently, and save completed version bindings in one atomic manifest
  update while preserving durable upload recovery.
- Native storage schema 2 records reliably verified raw SHA256 bindings to
  endpoint, bucket, key and exact version. New uploads establish proof through
  signed payload checks and exact-version metadata, including ordered multipart
  part checksums. Doctor checks local SHA256 and remote metadata without payload
  downloads; schema 1 retains provider-checksum and streamed verification.
- `manage` upgrades existing storage controls after establishing each binding's
  proof once, preserves exact versions, and raises the repository compatibility
  floor to 0.8.7. Dry runs inventory upgrades without payload downloads. Proofs
  follow verified archive copies and invalidate when raw bytes or identity change.
  Lost upload responses require content proof before accepting a recovered version.
  Terminal progress and reports expose checksum proofs and streamed counts.
- Batch ordinary immutable-version retirement with S3 DeleteObjects while
  retaining per-item result validation, historical null-version handling,
  archive coordination and final version inventories. All storage transport
  remains S3, with existing integrity and transaction checks retained.

## [0.8.6] - 2026-10-08

### Fixed

- S3 response-interruption test clients retain the production transport's
  same-connection read recovery beneath the targeted fault injector. Injected
  GET/HEAD failures still exercise request replay, while unrelated real I/O
  interruptions no longer bypass recovery or spuriously fail DELETE tests.
  Production request behavior and the no-retry rule for writes are unchanged.

## [0.8.5] - 2026-10-08

### Fixed

- Archive treats only an open associated pull request as pending. A successful
  current-metadata lookup with no matching pull request qualifies as done,
  without reconstructing historical branch names or requiring a closed review.
  Hosting failures still report errors, and every saved branch hint is checked
  for open reviews. No-review archive receipts retain a null PR association.
- Legacy task adoption no longer requires a pull request. Without
  `--pull-request`, it creates current task metadata without querying historical
  reviews or writing review evidence; existing explicit-review adoption remains
  available.

## [0.8.4] - 2026-10-08

### Added

- `doctor [<task>]` resolves one current task by ID, name, slug or path, including
  archived tasks; omission audits every task and the full configured S3 prefix.
- Read-only storage diagnostics compare local manifests, materialized payloads,
  complete S3 version/delete-marker inventories and exact remote GET checksums.
  They report stale bindings, extra or misplaced objects, obsolete historical
  paths, and incomplete or changing audit evidence without hydrating or deleting
  data. Historical versions at valid current keys remain permitted.

### Fixed

- `manage` no longer refuses a version-aware repository whose native cache
  root already exists, as it does after any native command such as `refresh`
  ran before migration. The legacy DVC cache moves whole below
  `.workspace-mgr/local/cache/legacy/`, the layout already used for
  content-addressed imports and read by the legacy cache lookup, so existing
  native objects and every legacy object stay in place and reusable.
- `manage` converts a legacy S3 pointer that was never published, meaning no
  index entry and no local or remote-tracking revision records it, binds no
  version, and whose local payload is exactly what it records, into a pending
  native placement instead of refusing for missing versions. The migration
  report lists it under `pending_upload`, and the owning task's next
  publication uploads it. Recorded pointers without exact versions, partly
  bound pointers and mismatched payloads are still refused.

## [0.8.3] - 2026-10-07

### Fixed

- Legacy DVC 3 pointers for cloud-versioned directories, which record a
  complete `files` list without the aggregate `md5`, `size` or `nfiles`, are
  read again. The aggregate is rebuilt in memory as DVC does on load, so
  `refresh`, hydration, usage accounting, S3 retirement protection and `manage`
  migration accept them instead of refusing with a directory manifest hash
  mismatch or a missing MD5 checksum. A stated aggregate that disagrees with
  its list is still refused, an empty list is not a directory, and pointer files
  are never rewritten. Migration takes an undeclared directory size from its
  resolved entries.

## [0.8.2] - 2026-10-07

### Changed

- Raise the minimum supported Rust version from 1.85 to 1.99 and pin repository
  development, CI, native packaging, and crate publication to Rust 1.99.0.
- Use equivalent let-chain conditions to satisfy the updated Clippy checks.

## [0.8.1] - 2026-10-07

### Changed

- `manage` replaces `init` as the repository adoption and reconciliation command,
  combining current scaffolding and legacy storage migration. `init` remains a
  hidden compatibility alias.
- Native storage uses strict, versioned `.wm-storage.json` manifests and typed
  Rust operations. `.workspace-mgr.toml` supplies public S3 routing directly;
  credentials, cache and retry state stay in ignored shared local storage.
  Native repositories require CLI 0.8.1 or later.

### Added

- Whole-checkout migration supports complete path-based exact-version DVC
  manifests and ordinary DVC 2/3 S3 content stores, including remote-only
  directory listings. Imports verify physical bytes and exact destination
  versions before removing old sidecars and recognized obsolete controls.
- Read-only migration previews, durable transfer/local recovery, ownership-based
  retry and cancellation preserve existing objects, uploaded versions, caches
  and receipts. Historical CAS objects remain available to old Git revisions.
- Raw-byte proofs and version-isolated caches protect imported normalized text
  identities. Publication refuses partial migration that removes routing
  controls still required by legacy manifests.

### Fixed

- S3 response and upload-file reads continue after a system-call interruption
  on the existing connection and byte position. Response reads retain their
  original timeout deadline, and mutation requests are never replayed.

## [0.7.4] - 2026-10-07

### Fixed

- Permanent retirement pipelines at most four distinct ordinary S3 objects
  concurrently. Each object still reads fresh ancestor registries and deletes
  exact versions with a final history check; archive-prefix retirement keeps
  its sequential coordination fences. In-flight workers finish before errors
  return, and the existing purge queue remains available for retry.

## [0.7.3] - 2026-10-07

### Fixed

- Pending S3 retirement discovers every pointer in live remote branches and
  tags, preserving objects republished under a parent or renamed pointer.
  Blob coordination tags are skipped, nested annotated tags are peeled, and
  archive exact-version and complete-prefix protection remain unchanged.

## [0.7.2] - 2026-10-07

### Fixed

- The large-registry loopback test fixture serves repeated reads by exact
  request identity and keeps listening when a reader abandons a response.
  A deterministic response-header interruption regression verifies complete
  registry reads above 64 MiB without changing production retry behavior.

## [0.7.1] - 2026-10-07

### Fixed

- Interrupted S3 GET and HEAD requests retry at most twice when the HTTP
  transport reports `Interrupted` before returning a response. Other failures
  still surface immediately; the transport never replays writes or deletions.

### Added

- Regression coverage for multi-megabyte S3 purge requests through the native
  adapter, including retry histories, exact version and delete-marker cleanup,
  and rejection of malformed candidates before deletion. The in-process Rust
  path introduced in 0.7.0 avoids the operating-system argument-size limit that
  stopped large purge journals in 0.6.0.

## [0.7.0] - 2026-10-06

### Added

- Read-only, offline `task list`, `task path`, and `task show` discover current
  deliverable and private infrastructure tasks after rename or archive. Listing
  supports search, kind and placement filters, and linewise paths; exact path
  resolution refuses ambiguous selectors instead of guessing. Legacy task
  candidates and malformed current metadata remain visible with diagnostics.
- Explicit `task adopt` for reviewed legacy directories without manifests.
- Previewable, idempotent `task upgrade` for supported current task metadata,
  preserving identity, scopes, cloud-usage approval and compatible saved schema 4
  review fields. It no longer produces historical task-content proofs.
- Previewable, idempotent `archive --cancel` with durable local metadata and Git
  reference snapshots, preserving ignored/hydrated content and other task edits.

### Fixed

- Archive uses current task configuration and live associated PR states,
  including saved review branches after a branch change. Merged PRs
  and PRs closed without merging qualify; open, missing or
  unverifiable corresponding PRs refuse. Historical configuration, directory
  trees, commit review coverage, full-history availability and branch-tip
  ancestry no longer determine archive eligibility. Existing completion
  checkpoints remain readable but are not an archive prerequisite.
- Archive preserves all ordinary local contents unchanged, including tracked,
  staged, untracked, ignored and local-only files. It checks managed-storage
  integrity, scopes and move conflicts without checking script paths,
  cross-task references, logs, README commands or environment usability.
- Archive retirement completes only after a full S3 history scan finds no data
  versions or delete markers under the original task prefix. Protected history
  reports `cleanup_pending`; unmapped concurrent writes report
  `blocked_unmapped` and remain durably queued instead of being forgotten.
  Publication and refresh report these incomplete cleanup states separately
  from successful Git push or synchronization. Empty original inventories also
  retain typed prefix cleanup intents until a published-receipt scan verifies
  no source versions or delete markers remain.
- Archive cancellation removes the attempt's exact registry versions, copied
  payloads, delete markers and unfinished uploads after verifying the original
  source generations. It releases its exact canonical binding and copy
  reservation after durable remote cleanup and local restoration,
  preserving unrelated history and refusing terminal success on conflicts.
  Retries after durable remote cleanup preserve later foreign writes and newer
  claims while completing local undo; completed retries do not require source
  versions that a subsequent archive may have retired.
- Live legacy task trees on branches or tags protect their complete S3 prefix
  before archive merge, even when the old Git snapshot has no task manifest.
  After the copied receipt merges, historical tags hydrate mapped versions
  through the registry without retaining duplicate source history.
- Nested Git repositories must be covered by shared outer-repository ignore
  rules at both their source and destination, with no outer-tracked files or
  gitlinks. Task-local rules may be added and published with the task. `plan`
  and `publish` enforce the same boundary before storage placement. Ignored
  repositories move unchanged; archive does not repair Git
  controls, registrations, or external administration. Zero-byte `.git` cache
  markers remain ordinary content.
- Archive receipts independently raise the publication requirement to 0.7.0,
  including schema 2/3 tasks and empty S3 histories. Private purge and copy
  journals use schema 2 so 0.6.0 rejects them before deleting protected versions.
  Legacy private state is durably upgraded before a destructive retry or
  cancellation; previews preserve it and public receipts remain schema 1.
- Legacy adoption review records remain in Git and are protected from
  automatic S3 placement, explicit storage changes, and untracking.

### Changed

- Default and explicit `instructions all` now provide the short mental model,
  operation directory and session-wide constraints. Operation prerequisites and
  retained policies live in command help and on-demand compatibility topics;
  outcome-specific guidance lives in execution reports. The user-owned
  repository instruction module remains accessible through `instructions
  repository`, and its bytes still affect the effective policy hash.
- Directory relocation no longer validates or repairs ordinary runtime content,
  Python environments, symlinks or nested Git administrative references. Actual
  successful moves report a manual-content-audit notice; global instructions and
  dry-runs do not issue unconditional broken-link warnings. Existing cancel
  journals remain readable for lossless undo.
- Task upgrade/adoption no longer require proof about ordinary historical task
  content, directory-tree transitions or earlier imports. Current task/PR/ref
  control checks remain. Other repository-management policies, including task
  documentation, whitespace, storage semantics, ignore, symlink publication and
  cloud-usage requirements, are retained and relocated rather than removed.
- Managed storage runs entirely in Rust, including DVC-compatible local pointer
  and cache handling, streaming exact-version S3 reads, Signature Version 4,
  full-history archive copy, immutable registry publication, and lossless cancel.
  Python and DVC are no longer production runtime dependencies. Existing pointer,
  cache, receipt, and private transaction formats remain readable.
- `setup` verifies Git and the native engine without installing packages or
  modifying former runtime directories; `--runtime-dir` remains accepted.

- Canonical archive registries use an immutable complete-receipt binding on a
  reserved Git control tag for compare-and-create ownership. A separate source
  copy reservation binds a normalized planned receipt and attempt nonce before
  any copied history is written. Both ownership claims do not
  expire or permit takeover. B2 registry writes suppress automatic checksum
  headers and send Content-MD5 while retaining conditional Put as the first
  attempt. An explicit unsupported-operation response permits a plain retry
  only under the verified binding; completed archives retire their original
  payload prefix instead of retaining duplicate source history permanently.

### Upgrading

- `task upgrade` remains a separate operation for current manifest control
  metadata, with current published identity and client compatibility checks.
  It preserves old checkpoint fields without synthesizing or replaying payload
  history proof. Archive needs no checkpoint or upgrade: supported current
  metadata and corresponding closed PRs suffice.
  Manifestless directories still require explicit `task adopt` to establish
  current metadata; archive does not trace their pre-adoption imports.
- Lossless `archive --cancel` requires an attempt journal created by this
  release, including its copy reservation nonce. Old receipts alone cannot
  reconstruct ownership and all original local metadata.
- Use this protocol on every CLI that archives, cancels or purges the same
  repository. The configured Git remote must permit creating and conditionally
  deleting the reserved `archive-copy` and `archive-registry` control tags.

## [0.6.0] - 2026-10-06

### Changed

- Private product state now lives in the primary checkout's ignored
  `.workspace-mgr/local/` instead of `<git-common-dir>/workspace-mgr`.
  Linked worktrees share this state and its repository lock. Existing state
  migrates automatically, and old infrastructure `--manifest` paths remain
  usable. Migration refuses active legacy locks and conflicting destination
  paths without overwriting state.

### Upgrading

- Upgrade the CLI used by every linked worktree and stop older processes before
  migration; running old and new CLIs in parallel is unsupported. Run
  `workspace-mgr init` in an infrastructure task and publish the generated root
  `.gitignore` rule `/.workspace-mgr/local/`. Repository-owned modules elsewhere
  in `.workspace-mgr/` remain trackable.

## [0.5.0] - 2026-10-06

### Changed

- Infrastructure tasks now work in the shared checkout on the configured main
  branch, with a private manifest selected through `--manifest`. They publish
  through a private index to an unmounted task branch, like deliverable tasks,
  without creating or switching to an infrastructure worktree.
  Legacy infrastructure worktrees are not migrated automatically.
- Active deliverable task directories stay at the repository's top level.
  Completed task directories whose pull requests are confirmed merged may be
  organized under flexible time folders, such as `YYYY/`, `YYYYMM/`, or
  `YYYY/MM/`. Organization happens only when the user requests it, through a
  repository-infrastructure task; merge and turn-end synchronization never
  trigger it automatically. When the user chooses no structure, use
  `YYYY/MM/<task-dir>` based on each task directory's timestamp.

### Fixed

- Task manifests can be read from completed-task archive folders while still
  validating the task directory's basename, identity, and declared location.
  Archived task manifests participate in publication's minimum CLI version
  checks and require workspace-mgr 0.5.0 or newer, so reorganizing old tasks
  does not hide their compatibility requirements.

### Added

- `archive` previews eligible merged tasks and organizes their directories
  through a user-requested infrastructure task, with flexible time layouts and
  a default of `YYYY/MM/<task-dir>`. Active tasks remain at the top level.
- Archive publication copies complete retained S3 history, including delete
  markers and retired paths, verifies destination versions, and rewrites DVC
  metadata automatically. Durable exact-version mappings let `storage hydrate`
  recover historical Git snapshots after protected source cleanup; receipts
  retain original and destination identities and timestamps.
- After successful shared-branch synchronization, `refresh` automatically
  cleans local and configured-remote branches whose exact heads match verified
  merged same-repository GitHub pull requests, including squash merges. It
  preserves protected refs, active or resumed branches, and new local commits.
  Branches checked out in any legacy or custom worktree are retained. Dry-run
  reports the proposal. Missing GitHub evidence or
  cleanup failures leave synchronization successful and report the retained
  refs without removing task directories or retained payloads.

## [0.4.1] - 2026-09-27

### Fixed

- Hydrating versioned S3 data, refreshing stored outputs, and moving an absent
  stored boundary download each needed object directly at its recorded version.
  The adapter verifies the GET response's version, size, and ETag, hashes the
  downloaded bytes locally, and only then populates the storage cache. It no
  longer serially rereads remote objects to compute hashes before downloading,
  or repeats remote HEAD checks after a verified download.
- Cached objects and published outputs use bounded batch metadata checks: groups
  of at least eight objects in one parent prefix share up to two version-list
  pages, then unresolved versions use exact HEAD requests. Network work has at
  most sixteen concurrent requests and bounded queued work. Listings stop as
  soon as all requested versions are found, never scan the bucket root, and
  fall back to HEAD if listing is unavailable or pagination cannot advance.
- Missing directory file/version manifests fail explicitly before the storage
  engine can fall back to an unbounded remote history scan. Corrupt cached bytes
  are fetched again; missing versions, invalid downloaded bytes, response
  mismatches, and truncated downloads remain errors. Downloads are staged on
  the cache filesystem; local output conflict checks and refresh rollback are
  preserved.

### Changed

- The generated root `.gitignore` carries a broader, grouped set of fixed
  rules drawn from GitHub's common ignore templates: operating-system metadata
  for macOS, Windows, and Linux, editor swap and backup files, more Python and
  JavaScript tool caches, R, Julia, and Rust by-products, and files that hold
  credentials or private runtime configuration, such as `.env` (with
  `!.env.example` kept publishable). The set remains curated rather than the
  templates' union: names that are as often retained data as build output,
  such as `build/`, `dist/`, `target/`, `docs/`, and `*.log`, stay out.

### Upgrading

- Run `workspace-mgr init` after upgrading to regenerate the root `.gitignore`,
  and publish the result like any other repository-wide change. Upgrade every
  clone that runs `init`: an earlier release treats the new generated file as
  drift and regenerates it without the new rules.

## [0.4.0] - 2026-09-20

### Added

- Every task has a cloud-usage limit of 1 GiB (1073741824 bytes) across the Git
  history its branch adds, including Git LFS objects, and its retained S3
  object versions. `plan` and `publish` report published and projected usage,
  the limit, a suggested higher limit, and the largest contributors in a new
  `cloud_usage` object. Sizes are reported in binary units with exact byte
  counts.
- `workspace-mgr task approve-cloud-usage --limit <size> --note <decision>`
  records the user's explicit approval of a higher limit in the task manifest's
  new `[cloud_usage_approval]` table. A deliverable's next publication carries
  the manifest change for review, and while an approval is in effect every
  publication commit ends with a write-only
  `Cloud-Usage-Approval: limit_bytes=<n>; note=<note>` audit trailer. A limit
  equal to the threshold removes the approval. The command writes only the
  manifest copy that the task's publications carry, so it follows the checkout
  rules of `plan` and `publish`, including `--allow-non-shared-head` with
  `--scope-note` in an authorized alternate workflow, and refuses any other
  checkout. It reports `status: unchanged` when the manifest already records
  the same decision, and then points to `plan` to see whether earlier manifest
  changes are still unpublished.
- `.workspace-mgr.toml` accepts an optional top-level `minimum_cli_version`,
  the oldest release that can read the repository's tracked task state, as a
  plain release version. It is maintained by `workspace-mgr`, not a policy
  setting: publication reconciles it in the published tree, never in the
  shared checkout. A task branch whose manifests need a newer release raises
  it, following the base branch's declaration when that is higher, a branch
  that no longer needs its raise withdraws it, but never below the base
  branch's declaration, and a branch that never needs one keeps the
  configuration it started from. A configuration that the user authorized the
  task to change, even only in comments or formatting, is kept and its
  declaration is only raised, also to follow the base branch. Nothing lowers a
  merged declaration. Publications that change the branch's declaration list
  `.workspace-mgr.toml` in `changed_paths`, report a `repository_requirement`
  object with its `change` (`raise`, `follow`, or `withdraw`), and add a
  `Workspace-Requirement` commit trailer such as
  `Workspace-Requirement: minimum_cli_version=<version> (task manifest schema <n>)`.
- `doctor` reports a `cli-version` check that compares the installed release
  with the repository's `minimum_cli_version` and with the declaration last
  fetched from the base branch.
- `task status` reports the task's threshold, effective limit, approval, and
  pending cloud-usage decision.
- While a task waits for the user's cloud-usage decision, task-scoped storage,
  move, remove, untrack, rename, and discard commands print a one-line stderr
  reminder of the last measurement without changing their output or exit
  status.
- Effective instructions require agents to stop all task work while a task
  waits for a cloud-usage decision, ask the user with concrete numbers and one
  proposed limit, record only the user's explicit answer, perform only the
  cleanup the user chooses, and never edit the approval table or
  `minimum_cli_version` by hand. The pause outranks the turn-end
  reconciliation: until the user answers, the agent records nothing in the
  task's files and curates nothing, and its turn-end report names the usage,
  the question, the unpublished `changed_paths`, and any path that is neither
  retained nor ignored. A cleanup the user chose is published on its own, with
  its record following in the first publication the limit allows.
- `init` owns the root `.gitignore` and generates it from the product's fixed
  rules for output that is regenerated rather than retained, this repository's
  own rules imported verbatim from the new optional
  `.workspace-mgr/repository.gitignore` module, and any well-formed
  `# workspace-mgr local begin` block the root file already holds, which
  regeneration preserves byte for byte. A hand edit below the generated header
  is drift that `doctor` reports and `init` repairs; a block marker left
  without its partner is dropped and named in the reported action. The ignore
  module carries ignore patterns only, and one containing those markers is
  refused. Git has no include directive, so the file is generated rather than
  merged.
- Before the first successful initialization, an existing root `.gitignore` is a
  scaffold collision like `AGENTS.md`. Nothing is migrated silently and nothing
  is discarded: move the repository's rules into
  `.workspace-mgr/repository.gitignore`, remove the root file, and run
  `workspace-mgr init` again.
- `plan` and `publish` refuse a path inside the resolved scopes that only a
  machine-local ignore rule hides — the user's global excludes,
  `.git/info/exclude`, or an ignore file whose matching bytes the publication
  does not carry — because such a rule keeps the file out of every other clone
  and out of review. The refusal names the path, the rule, and the file the rule
  came from, lists the first five and counts the rest, and is decided before
  placement or upload. Carrying is decided on content, so a rule appended to a
  tracked ignore file and never published is machine-local too. Git resolves the
  deepest matching ignore file first, so a carried repository or task rule that
  also matches is the reported source, and the product's own fixed rules are
  carried by every installation, so an ordinary `.DS_Store` never triggers it. A
  directory whose whole content is ignored, which Git reports as one collapsed
  entry, is expanded so a file-level rule is resolved rather than missed.
- `plan` and `publish` report the `bulk-publication` warning when one
  publication adds more than 200 new files, or more than 256 MiB (268435456
  bytes) of new content, inside a deliverable task directory, counting content
  automatic placement routes to S3 once rather than twice, and not counting a
  file that only moved. It is a check rather than a refusal.
- Publication refuses a deliverable task that adds or changes content inside its
  own task directory while that directory documents nothing. A task documents
  itself with Markdown files of its own choosing inside its directory; a README
  still carrying only the creation scaffold's directory map does not count. A
  storage pointer counts as the content it addresses, so a result routed to S3
  is judged like one kept in Git, including a change inside a boundary that
  the storage engine has not committed yet. A publication that only retires
  content is allowed; one that removes the task's last record while publishing
  content is refused by name. Removing files from a directory boundary in S3
  retires content when the rewritten metadata adds no line beyond the entries
  it keeps, and so does `untrack` of published content: the placement record
  then stands for payload or metadata the publication takes out of Git and S3,
  so a task that documents nothing can still publish the cleanup its user chose
  while it is over its cloud-usage limit. A result kept local before it was
  ever published retires nothing, and its placement record counts as content
  once the task is within its limit; while the task waits for the user's
  cloud-usage decision it does not, because a record added to that cleanup
  would be refused as growth. `plan` applies the same refusal, before it
  changes placement or uploads anything, and `publish` judges the metadata the
  storage engine commits once more before the upload, restoring that metadata
  when the refusal or the cloud-usage re-check stops the publication there.
- Publication refuses a staged symbolic link whose target is outside the
  repository. The target is classified from the staged link alone, without
  reading the filesystem, so a link inside a boundary placed in S3 or kept local
  with `untrack` is outside what the check can see.
- `plan` and `publish` report structured `warnings` when there is something to
  report. `task-record-unchanged` reports a publication that changes content
  inside the task directory while none of the task's own documentation changed
  with it, and says when to ignore it. When a task is over its cloud-usage
  limit and the publication is allowed only as a cleanup, it says to publish
  that cleanup as it is and record the decision in the first publication the
  limit allows, because a record added to it would be refused as growth. `plan`
  counts the S3 metadata of outputs that changed, which `publish` commits, and
  not metadata whose objects are only missing from the local cache.
- `plan` and `publish` report `ignored_paths` beside the existing
  `ignored_entries` count when any path inside the resolved scopes is ignored,
  so ignored content inside a task can be reviewed as reproducible output rather
  than lost work. The count stays exact; the list carries up to fifty entries.

### Upgrading

- The root `.gitignore` is now product-owned, so a repository initialized by an
  earlier release performs one migration before its next `init`. Unlike the
  other owned paths, this one is claimed by the generated header rather than by
  its name, so `init` and `doctor` refuse a root `.gitignore` the product did
  not write instead of replacing it. Move the repository's rules into
  `.workspace-mgr/repository.gitignore` (`git mv .gitignore
  .workspace-mgr/repository.gitignore`) and run `workspace-mgr init`, which
  regenerates the root file from the product's fixed rules followed by that
  module; every existing rule keeps working, negations included. Publish the
  result like any other repository-wide change.

### Changed

- Task manifests gain schema 3: schema 2 plus the optional
  `[cloud_usage_approval]` table. `workspace-mgr` writes the lowest schema
  that represents a manifest, so tasks without an approval stay at schema 2,
  and `task rename` keeps an approval. Schema 1 and 2 manifests that contain
  the table are rejected. Reading schema 3 requires 0.4.0, so publishing a
  deliverable manifest with an approval raises the repository's
  `minimum_cli_version` to 0.4.0.
- Every command except `doctor` refuses a repository whose
  `minimum_cli_version` the installed release does not meet, with a message
  that names both versions and asks the agent to get the user's approval
  before updating. A pre-release meets a declaration of its own release.
  Commands that fetch check what they fetched before changing anything:
  `task create` and `task discard` the base branch, `task rename`, `plan`, and
  `publish` the base branch and the task branch, and `refresh` the incoming
  revision. `init` keeps an existing declaration.
- A build never publishes a `minimum_cli_version` it does not meet: `plan`,
  `publish --dry-run`, and `publish` refuse a task manifest schema that needs a
  newer release before anything is placed or uploaded. Only when the task's own
  manifest needs it does the refusal offer removing the approval; another
  task's manifest is named with update advice only.
- Releases up to 0.3.0 do not know `minimum_cli_version`. Once a task with a
  cloud-usage approval is merged, they fail on the unknown configuration key
  and must be updated.
- `publish` and `publish --dry-run` refuse, before any placement, upload, or
  commit, a publication that would take a task past its cloud-usage limit.
  Publication re-checks usage before its upload and before its Git commit.
  Publications that only remove content, apart from at most 1 MiB
  (1048576 bytes) of new workspace-mgr control-file content per publication,
  where metadata that only drops entries is free, remain allowed over the
  limit.
- The documentation, escaping-link, and machine-local-ignore refusals come
  before the cloud-usage gate in `plan`, `publish --dry-run`, and `publish`,
  so the user is asked about usage only for a publication those guards accept,
  and a refused transaction records no pending decision. `refresh` checks the
  incoming `minimum_cli_version` before it inspects incoming storage metadata,
  including boundaries the storage engine cannot address.
- Existing unmerged tasks that already exceed 1 GiB report `approval_required`
  on their next plan, and their next growing publication is refused until the
  user approves a higher limit or chooses cleanup.
- Other tasks' published manifests are read with only the identity fields
  placement history needs, so future optional manifest fields cannot break
  repository-wide storage and publication commands.
- The fixed policy, the workspace model, and the user guide state the curation
  half of the workplace rule: every file under a task is either selected for
  publication or ignored by a rule this repository tracks, the by-products of
  the work are not published by default, task-specific ignore rules belong in
  `<task>/.gitignore` while repository-wide rules belong in
  `.workspace-mgr/repository.gitignore` — a shared root path that costs the same
  authorization and publication as any change outside the task directory — and
  S3 is not a way to keep Git small. The turn-end
  reconciliation now reads the plan's `changed_paths`, `ignored_paths`, and
  placement decisions and resolves anything that is neither retained content nor
  ignored.
- The fixed policy, the workspace model, and the user guide state that the task
  directory is the workplace: tools, intermediate materials, and the task's
  record of decisions, process, and hard-to-reproduce results are created inside
  it rather than in a temporary directory, a `mktemp` directory, or the home
  directory. They also answer the two cases that push work outside a repository,
  large scratch content and credentials, and the instruction policy version
  moves from 9 to 11.
- The scaffolded task README's directory map asks the task to keep its tools,
  process, decisions, and hard-to-reproduce results in the task directory and to
  list them there. Existing tasks are unaffected: a task whose README was ever
  edited already satisfies the new publication guard, and no upgrade step or
  repository change is required.
- The nested-checkout refusal message now also names copying the needed files
  into the task directory, or into a declared scope for an infrastructure task,
  which has no task directory. The escaping-symbolic-link refusal names the same
  destination.
- `move` accepts a storage boundary whose payload is not materialized, which a
  fresh checkout and an unaddressable boundary both have, so the `refresh`
  recovery under Fixed is possible. It fetches that payload through the source
  metadata before it changes anything and materializes it at the destination,
  because the rename drops the recorded S3 version a version-aware remote needs
  to find the old object; a failed move removes what it materialized and
  restores the metadata.

### Fixed

- A command that receives input on its standard input no longer deadlocks once
  its reply outgrows the operating system's pipe buffer. The input is written
  while the reply is read, rather than in full beforehand, so resolving the
  ignore rules of a task with thousands of ignored files, or validating the
  ignore rules of a large `untrack` boundary, completes instead of hanging. A
  command that stops reading before its input ends, or that a signal ends, is
  always an error rather than an exit code, so an ignore-rule check killed
  partway through can no longer read as nothing ignored.
- Repository paths keep backslashes as ordinary file-name characters instead of
  rewriting them to `/`, so storage metadata, user-typed paths, and Git paths
  compare exactly.
- A file above 10 MiB whose path contains a backslash no longer breaks every
  later `plan` and `publish`. Automatic and explicit S3 placement refuse such a
  path before the storage engine writes metadata it cannot address, and
  metadata left by earlier releases is reported with a `workspace-mgr move`
  recovery hint.
- `refresh` no longer fails and rolls back, freezing inbound synchronization,
  because the shared branch carries one S3 boundary whose path contains a
  backslash, and `refresh --dry-run` no longer reports plain success for such a
  refresh. The storage engine's `status` rewrites that backslash, reports the
  rewritten path missing, and fails, so verifying the boundary rolled back the
  whole refresh, while the preview reported success for a boundary arriving
  new, because it inspects only metadata already present. Refresh now detects
  those boundaries before it changes the branch, the index, the working tree,
  the purge queue, or stored content, advances the branch, hydrates every other
  incoming boundary, and leaves only the unaddressable payload unhydrated. It
  names them in `storage.unaddressable` and in a new
  `unaddressable-storage-metadata` entry in `warnings`, which gives the
  recovery: in an infrastructure task scoped to the directory that holds the
  boundary, `move` it to a path without backslashes, hydrate the directory's
  other boundaries by name, publish, and merge. Refusing the whole refresh was
  rejected deliberately: it would freeze inbound synchronization for every
  checkout over one path, while the recovery needs no refresh at all. Refresh
  cannot replace or verify a payload at such a path either, so it refuses,
  before any change, in a checkout that holds a payload there the incoming
  metadata does not describe byte for byte, or one without metadata beside it;
  a payload that already matches is kept.

## [0.3.0] - 2026-09-14

### Added

- `workspace-mgr remove <path>...` explicitly deletes a file or complete storage
  boundary and schedules obsolete S3 content for permanent cleanup after
  publication.
- `workspace-mgr untrack <path>...` keeps local bytes, adds managed ignore rules,
  and records durable local-only placement. Publication removes payloads from
  Git and queues obsolete S3 versions for reference-protected permanent cleanup.
- Local-only placement is reported by storage status and plan, survives
  publication and post-merge refresh, and can be explicitly restored to Git or
  S3 with `storage set`.

### Changed

- Deletions, moves, task renames, S3-to-Git transitions, untracking, and task
  discard permanently purge all versions and delete markers at retired S3
  object paths. Current
  remote branches and tags protect referenced content; pending cleanup is
  retried by publication, refresh, or discard after those references disappear.
  Git history is retained, but old revisions cannot hydrate purged S3 content.

### Fixed

- Refresh preserves local-only payloads after merged Git deletions and S3
  retirement, including local edits and cases where old remote data or caches
  are unavailable. Failed refresh rolls back metadata without replacing the
  retained bytes.
- Conflicting stale S3 pointers are rejected before publication and can be
  reconciled through `untrack` or explicit re-tracking without damaging owned
  ignore rules.
- Updated rustls to 0.23.45 to address RUSTSEC-2026-0285.

## [0.2.2] - 2026-08-30

### Changed

- Deliverable task creation now hands agents an explicit requirement to publish
  the initial scaffold and create its draft pull request immediately.
- Effective instructions now require automatic publication and pull-request
  reconciliation before every writable-task turn ends, with blockers reported
  as exact unsynchronized state.

## [0.2.1] - 2026-08-30

### Changed

- Effective agent instructions now separate repository-wide read access from
  write ownership: deliverable tasks require explicit user approval for exact
  paths and actions outside their own directory, while infrastructure tasks
  write only their exact user-authorized manifest scopes.
- Additional-scope arguments are documented as an audit record of existing
  user authorization, never as a way for an agent to create authorization.

## [0.2.0] - 2026-08-30

### Added

- `workspace-mgr task rename <new-slug>` changes a task's current topic label,
  moves a deliverable workspace as one unit, preserves its immutable task and
  review-branch identity, and lets the next publication remove the old Git tree
  without losing published Git or S3 placement history.

### Changed

- Task manifest schema 2 records the mutable current slug separately from the
  immutable task ID. Schema 1 manifests remain readable and are upgraded when
  renamed.

## [0.1.1] - 2026-08-30

### Fixed

- Managed `AGENTS.md` now installs the latest stable crates.io release instead
  of pinning the CLI version that generated the scaffold.

## [0.1.0] - 2026-08-30

### Added

- Advisory update discovery on every invocation, with six-hour successful
  caching, one-hour silent failure caching, stable/prerelease channel-aware
  selection, agent-directed stderr notices, and no automatic mutation.
- Managed `AGENTS.md` bootstrap instructions for approval-gated installation of
  the exact scaffold-generating CLI version from crates.io, runtime setup, and
  instructions retry.
- Isolated update-check tests covering cache reuse, failure isolation, registry
  filtering, concurrency, timeouts, and structured-output separation.

## [0.1.0-alpha.1] - 2026-08-30

### Added

- Initial standalone Rust CLI project.
- Repository initialization, effective instructions, diagnostics, and task
  scaffolding.
- Structural scaffold ownership: first initialization reports reserved-path
  collisions without inspecting content, while later `init` runs replace old,
  edited, or damaged product-owned files with the current deterministic forms
  and `doctor` reports any remaining drift.
- Scoped repository and managed-storage transaction commands with strict
  repository and task schemas.
- A public storage schema with deterministic internal configuration, exact
  private-runtime provisioning and enforcement, and mandatory S3 object-version
  verification.
- Shared-checkout refresh and rollback support.
- Isolated local-storage and repository transaction integration tests, including
  refusal and rollback guards.
- A networked end-to-end suite using versioned MinIO and `git daemon`, including
  configuration-drift repair and failure-ordering assertions.
- Linux and macOS CI plus native packaging workflows.
- A declarative release workflow that publishes each new `Cargo.toml` version
  once, creates an immutable matching tag, and reconciles native GitHub Release
  assets after the full CI and end-to-end gates pass.
- Bidirectional Git/S3 placement transitions, ordinary Git refresh
  materialization, repository-wide operation locking, and tracked-input
  hardening.
- A fixed collaboration-versus-artifact storage model with aggregate boundary
  metrics, a 1 MiB recommended S3 minimum, a 1–10 MiB semantic-review band,
  structured placement warnings, and explainable plan/status decisions.
- First-class infrastructure tasks with explicit shared scopes, private task
  metadata, isolated worktrees, private storage-state handoff, and scoped
  publication without timestamped repository task directories.
- A provider-neutral review policy and publication handoff that assigns
  pull-request creation, living metadata, verification, and merge authority
  while keeping hosting-provider API calls outside the CLI.
- Transactional `task discard` for an explicitly abandoned, unmerged task,
  including stale-plan and merged-task refusal, leased remote-branch deletion,
  local quarantine and rollback, additional-scope restoration, infrastructure
  worktree cleanup, and non-destructive S3 orphan reporting.

### Fixed

- Planning and storage-status discovery now ask Git for tracked and non-ignored
  paths instead of recursively entering ignored directories; ignored-entry
  reporting also stays at directory granularity.
- Task manifests now enforce the product-owned task identity, branch mapping,
  required purpose metadata, and non-overlapping scopes on every load.
- Distinct tasks can no longer claim the same remote branch after a concurrent
  cross-clone task creation race.
- Runtime setup refuses unmanaged existing targets, records explicit ownership,
  and rechecks the target only after acquiring the setup lock.
- Shared-checkout refresh rejects incoming storage metadata and outputs that
  would traverse local symlink ancestors before advancing the shared ref.
- Private storage-engine failures now expose managed-storage diagnostics without
  leaking internal executables, runtime paths, or tracebacks.
- Failed refresh prefetches now identify object-read credentials and provider
  download or read-transaction caps as likely causes without exposing the
  internal engine command.
- Temporary detached worktrees are forcibly removed, pruned, and verified even
  when managed-storage prefetch fails.
- Repository operations no longer fall back to an ambient storage executable;
  only the provisioned private runtime is used in production builds.
- Refresh always uses the tracked Git remote and shared branch, and repository
  initialization refuses to relocate existing S3 boundaries.
- Failed automatic large-file placement restores partial metadata, while
  infrastructure storage status resolves the private task manifest correctly.
