# Architecture and transaction guarantees

## State boundaries

`workspace-mgr` separates fixed product policy, tracked repository facts,
scoped task state, and private runtime state. `.workspace-mgr.toml` contains
only non-secret Git and optional S3 locations, plus the `minimum_cli_version`
compatibility declaration that `workspace-mgr` maintains itself. Task manifests
contain identity, purpose, current slug, scope, and branch state and, from
schema 3, the user's cloud-usage approval and, from schema 4, durable archive
review provenance. The task ID and review branch are
immutable; the slug and deliverable path may change together. Deliverable
manifests are tracked inside their task directories; infrastructure manifests
live below the primary checkout's `.workspace-mgr/local/` and are selected
explicitly with `--manifest`. Both kinds work in the shared checkout on the
configured base branch and publish to unmounted task refs. Private indexes and
locks also live in `.workspace-mgr/local/`. All linked worktrees resolve that
same directory in the primary checkout rather than each keeping an independent
copy, so repository locks still exclude operations across worktrees.
All mutating repository, placement, publication, hydration, and refresh
operations share `.workspace-mgr/local/repository.lock`; task locks under
`state/<hash>/` and storage-boundary locks under `storage-locks/` add narrower
diagnostics.

An infrastructure manifest is stored at
`<primary-checkout>/.workspace-mgr/local/infrastructure-tasks/<id>/.workspace-mgr-infrastructure.toml`.
Creation returns the shared repository root as `path` and the absolute manifest
path as `manifest`. It creates no worktree or checkout transition. Existing
legacy infrastructure worktrees are not migrated automatically.
Creating, adopting, renaming or archiving a task requires the local shared
branch to equal the fetched base revision; a behind checkout must refresh
first.

The generated root `.gitignore` includes `/.workspace-mgr/local/`; it does not
ignore all of `.workspace-mgr/`, because repository-owned configuration and
instruction modules remain tracked. The private directory also holds archive
retry journals, pending S3 cleanup, discard confirmation and backup state,
and caches. This state is not all disposable: deleting it can lose an
infrastructure task or the records needed to finish a pending transaction.

The primary checkout is the original checkout identified by Git's worktree
metadata, independent of which branch it currently has checked out. It is
usually the shared main checkout. A linked worktree never anchors private
state in its own root. For repositories created with `git init --separate-git-dir`,
Git's common directory does not identify the original
checkout; set Git's `core.worktree` to that checkout's absolute path:

```sh
git config core.worktree /absolute/path/to/primary-checkout
```

This setting records a Git checkout location, not a configurable product-state
directory. Without it, a separate Git directory is refused rather than resolved
from whichever worktree invoked the command. A bare repository or an unavailable
primary checkout is also refused rather than assigned a second private state
directory.

On access, the CLI automatically migrates existing private state from
`<git-common-dir>/workspace-mgr` into the primary checkout's
`.workspace-mgr/local/`, preserving its contents. Old infrastructure manifest
paths supplied with `--manifest` continue to select the migrated manifest.
Migration refuses a lock held by an older process or a conflicting destination
path instead of combining divergent state. It does not leave a symlink at the
old location. Upgrade the CLI used by every linked worktree and stop older
processes before migration. Older binaries still use the previous directory
and cannot share the new repository lock; running old and new CLIs in parallel
is unsupported.

The user's cloud-usage approval is task state. `task approve-cloud-usage`
writes it into the task manifest's `[cloud_usage_approval]` table, which makes
the manifest at least schema 3, so a deliverable publishes the approval with
the task and reviewers see it in the pull request. An infrastructure manifest
keeps it private. Every publication commit also carries a `Cloud-Usage-Approval`
trailer while the manifest records an approval; the trailer is written for
review only and is never read back. The usage gate, the reminder, and
`task status` read the approval from the manifest alone. Each task's private
state directory, keyed by its immutable task ID and branch, holds
`cloud-usage.json` only while a measurement waits for the user's decision: the
file records that pending decision and is removed when none remains. It
survives rename and is deleted by confirmed discard. A disposable
`cloud-usage-cache.json` beside it holds results derived from immutable Git
objects and is recomputed when missing or unreadable.

Scaffold ownership is structural. In a repository established by
`.workspace-mgr.toml`, `AGENTS.md`, and the root `.gitignore` have fixed roles:
the TOML file is the user-editable source of Git/S3 facts; the other two are
whole-file generated paths reconciled by `manage`. Native storage reads that
TOML directly and creates no duplicate remote configuration. Ownership is
structural for all but one: the root `.gitignore` exists in most repositories
before the product does, so it is claimed by the generated header the product
writes rather than by its path. During adoption, `manage` preserves a file
without that header in `.workspace-mgr/repository.gitignore` and creates the
generated root file in the same transaction. An incompatible existing module
refuses adoption. Git has no include directive, so the root ignore file is generated
rather than merged: it carries the product's fixed rules, imports
`.workspace-mgr/repository.gitignore` verbatim, and preserves any well-formed
managed local-only block the file already holds.
`.workspace-mgr/instructions/repository.md` and
`.workspace-mgr/repository.gitignore` remain repository-owned content.
Shared aggregate files such as `.gitattributes` keep unrelated repository
content while the product enforces only its required rules. Before first
initialization, existing reserved scaffold paths are reported as collisions
rather than classified from their contents.

The task layout, branch prefix, shared-checkout behavior, semantic storage
model, 1 MiB S3 recommendation, 10 MiB automatic threshold, 1 GiB per-task
cloud-usage threshold, instruction set, pull-request ownership, and merge
authority are compiled product policy. They
are intentionally absent from repository configuration so different
repositories cannot drift into different management strategies.

## Information routing

Default and explicit `instructions all` load a short mental model, operation
index and session-wide constraints, plus current repository facts. Detailed
policy remains in `guidance::topic` for explicit compatibility views. Command
help is rendered by `command_guidance::command` and is available without
repository configuration or network access. Conditions and outcomes that only
become known at execution are reported by that operation; relocation success
reminders never appear unconditionally in global instructions.

The user-owned repository instruction module is indexed globally and exposed
through `instructions repository`. Default rendering validates its path, size
and encoding and includes its current bytes in the policy hash without printing
the body. This preserves effective-policy change detection while avoiding a
second global operation manual.

New policy and guidance follow the durable information locality requirement in
[CONTRIBUTING.md](../CONTRIBUTING.md). The routing and retained-policy audit is
[control-plane-audit.md](control-plane-audit.md).

## Repository compatibility

Tracked task state evolves with the CLI. Releases parse task manifests
strictly, so a manifest schema added by a newer release cannot be read by an
older one. Instead of keeping every future schema readable by every old
release, a repository declares the oldest compatible release in
`minimum_cli_version` and older releases fail closed.

- Every configuration load first reads `minimum_cli_version` leniently from the
  raw TOML and refuses a newer requirement before strict parsing, so a
  configuration that also carries fields from a newer release still produces a
  message naming both versions. `doctor` loads the configuration without that
  refusal and reports a `cli-version` check, which also reads the declaration
  at the last fetched base-branch ref without fetching. Commands that fetch
  check the declaration in what they fetched before they change anything,
  because the remote may be ahead of the local checkout: `task create` and
  `task discard` check the base tip, `task rename`, `plan`, and `publish` check
  the base tip and the task-branch tip, and `refresh` checks the incoming
  revision before it changes the ref, index, or files. A `task create --dry-run` fetches a missing
  base commit without moving any ref. `manage` preserves higher existing
  declarations and raises the requirement to at least 0.8.1 when adopting
  native storage.
- Declarations are plain release versions. An installed release meets one by
  semantic-version precedence, and a pre-release also meets a declaration of
  its own release, so a release candidate can operate on the repositories it
  raises.
- Product policy maps each task manifest schema to the oldest release that
  reads it: top-level manifests with schemas 1 and 2 need no declaration, and
  schema 3 needs 0.4.0 and schema 4 completion evidence needs 0.7.0.
  A nested archive task manifest needs at least 0.5.0 regardless
  of its schema; publication uses the higher schema or path requirement.
  Writers use the lowest schema that represents a manifest, so only a task that
  records a cloud-usage approval without a checkpoint produces schema 3, and a
  task retaining a checkpoint stays at schema 4 even after approval reset.
- Publication reconciles the declaration. Each private publication index (the
  preview, the pre-upload validation, and the final index) is scanned for task
  manifests at the top level and in nested archived task directories, excluding
  ordinary nested copies. When `.workspace-mgr.toml` is outside
  the publication's scopes and the task branch's copy is exactly what
  `workspace-mgr` writes there, meaning the blob at the task's fork point with
  the fetched base branch or that configuration rendered canonically with the
  branch's own declaration, the configuration belongs to `workspace-mgr`. If a
  manifest needs more than the fork point declares, the index receives the
  fork point's configuration rendered canonically with the higher of the
  requirement and the fetched base tip's declaration. Otherwise a branch that
  never changed the file keeps the fork point's blob exactly, and a branch
  that raised it earlier withdraws the raise down to the higher of the fork
  point's and the fetched base tip's declaration: to the fork point's blob when
  the base tip declares no more, and otherwise to the fork point's
  configuration rendered with the base tip's declaration. So a branch that
  never needs a newer release never touches the file, branches raised for the
  same requirements produce the same content, a branch raised earlier follows
  a base branch raised further, and a branch whose manifests no longer need
  its raise withdraws it without ever lowering a declaration the base branch
  carries, which a rebase merge would otherwise replay onto the base branch;
  hosting merges stay clean as long as every raised branch is published after the base
  branch's last raise. When the configuration is inside the scopes, or the
  branch's copy differs from the fork point in anything else, even comments or
  formatting only, the staged file is the user's: its declaration is only ever
  raised, to the highest of the requirement and the fetched base tip's
  declaration. The reconciled path passes the scope check as a
  workspace-mgr-managed change and counts as a control file for cleanup-only
  measurement. When the published declaration differs from the task-branch
  tip's, the report's `repository_requirement` names the `raise`, `follow`, or
  `withdraw` and the commit carries a `Workspace-Requirement` trailer. A merged
  declaration is never lowered. A build refuses to publish a raise that it does not meet
  itself, before placement or upload, and a tree without `.workspace-mgr.toml`
  cannot be raised, so such a publication is refused. The refusal offers
  removing the approval only when it clears the task's own schema requirement;
  archived-path requirements and another task's requirements, such as one
  merged on the base branch, need an update. Infrastructure manifests are
  private and never trigger a raise, but an infrastructure publication raises
  the declaration when base content it publishes needs one. The reconciled
  configuration exists only in the publication tree until merged refresh,
  unless the task explicitly changes that shared path within its scopes.
- Releases up to 0.3.0 do not know the key. Once a raised configuration is
  merged, they reject it as an unknown field, which also fails closed.
- Another task's published manifest is read only for the identity fields that
  placement history needs, so its newer optional fields never break a
  repository-wide scan.

## Git access

Every Git helper of `GitRepo` (`src/git.rs`) has exactly one implementation.
It is either done inside the process with the `gix` library, or it runs the
`git` executable. No helper has both, nothing chooses between them at run
time, and an in-process helper never falls back to `git`: where it cannot
give the right answer it fails with an error that says why. There is no
environment variable that changes this.
Why every command that talks to a remote runs `git` is under
[Network operations stay with git](#network-operations-stay-with-git).

- Git 2.36.0 or newer is required for the commands that run it, which all
  reach a remote, and `setup` and `doctor` check it. The version is asked
  once per process, before the first command that reaches a remote, and an
  older Git is refused with one error; `setup` refuses it with that error
  as well, and `doctor` reports a missing or older Git as its one check,
  `repository-runtime`. Any other command that reaches no remote starts no
  `git` process. 2.36.0 was chosen when local commands still ran
  `worktree list -z` and `checkout-index --ignore-skip-worktree-bits`,
  which came with it; the fetches, listings and pushes use no option of a
  later release.
- Git runs with `LC_MESSAGES=C` and without `LC_ALL` and `LANGUAGE`; the
  character type of `LC_ALL` is kept as `LC_CTYPE`. The few decisions that
  read Git's wording therefore do not depend on the user's language.
- Git runs without the four `GIT_*_PATHSPECS` variables, and the helpers
  done in the process read none of them either: a mode inherited from the
  caller would change what a pathspec matches.
- The signatures of the helpers carry no Git argument lists and no raw
  output. A test scans the other source files for raw query commands,
  `diff-tree`, `rev-list`, `log`, `show`, `check-ignore`, `check-attr`,
  `commit-tree`, `update-ref`, `var`, `read-tree`, `update-index`,
  `write-tree`, `diff`, `reset`, `restore`, `ls-files`, `hash-object`,
  `checkout-index` and `worktree` among them, and the options only `git
  status` and `git add` take, and fails when one appears. A second scan
  reads every call of a repository's runners in production code, in
  `src/git.rs` and the library's files as well, and fails when one does
  not push; the one exception is the packed size of a publication (see
  [Helpers that run `git`](#helpers-that-run-git)).
- Each query has three outcomes: a value, absent (or "no"), and an error. A
  ref that cannot be read, an object that is not stored where one is needed,
  or a revision that is not a tree is an error and is never read as absent,
  because several of these answers decide whether S3 data may be deleted.
- Every read from a remote is a function of `GitRepo` that runs `git`:
  ref listings (`remote_branch_oid`, `remote_refs`,
  `remote_refs_with_shared`, `remote_refs_bytes`, `remote_heads`,
  `remote_default_branch`) and fetches (`fetch_branch`,
  `fetch_branch_objects`, `fetch_objects`, `fetch_mirror`). Each sets its
  own time limit, which no caller chooses: a listing is stopped when it has
  not finished within 60 seconds, a fetch when Git has reported nothing for
  60 seconds (see
  [Time limits of reads from a remote](#time-limits-of-reads-from-a-remote)).
  The scan named above covers `ls-remote` and `fetch` as well. Pushes still
  pass their argument lists at the call site and have no limit; the second
  scan lets nothing else pass there.
- A listing whose answer can decide that a ref is absent asks for the
  shared branch in the same request (`remote_refs_with_shared`, which
  lists branches and tags only, and `remote_branch_oid`, which uses it),
  and an answer without that branch is an error that may differ when
  repeated, never "no such ref": every remote the program works with has
  the shared branch, and Git reads some failed answers as a remote without
  refs (see "Known about the git path" below). The pruning fetch of the
  live branches and tags of a cleanup run requires the shared branch in
  its mirror for the same reason, and so does the cleanup of merged
  branches in the listing of all branches it plans from.

### Helpers done in the process

The `gix` library (pinned to one exact version, built without its network
features and without C code) is named only in `src/git/library.rs`, the
files below `src/git/library/` and `src/git/facts.rs`. These helpers use it
and start no `git` process:

- names: `is_valid_branch`, `validate_branch`, `validate_remote_name`;
- repository discovery and directories: `discover`, `common_dir`, `git_dir`;
- configuration: `config_read`, `remote_urls`, `remote_names`;
- refs: `optional_oid`, `symbolic_target`, `current_branch`, the listing
  `refs_under`, and the writes `update_ref` and `delete_ref`;
- objects: `object_types`, `has_commit`, `read_blobs`, `blob_text`,
  `unreplaced_object`, `peel`, `object_sizes`, and the writes
  `hash_object` and `write_blob`;
- commits: `commit_message`, `identity`, and the write `commit_tree`;
- trees: `tree_entries`, `tree_entry`, `list_tree`, `file_bytes_at`,
  `file_text_at` and the lookups built on them;
- ancestry: `is_ancestor`, `merge_bases`;
- comparisons and walks: `changed_paths`, `tree_changes`, `changes_within`,
  `new_objects`, `history_changes`, and the history of every ref
  (`logged_commits`, `ever_recorded`) and the paths two commits differ in
  with renames found (`changed_path_lines`);
- ignore rules of the checkout itself, the index left aside: `ignore_rules`
  and `ignores_unindexed`;
- the index of the checkout or a private index: `all_staged_entries`,
  `staged_entries`, `staged_entries_literally` and `staged_paths`, and the
  writes `read_tree_into`, `reset_index`, `stage_entry`, `unstage`,
  `write_tree`, `reset_paths` and `restore_staged`;
- the index against a tree: `staged_changes`, `has_staged_changes`,
  `added_paths` and `check_staged`;
- the work tree: `visible_paths`, `ignores_untracked`, `status`,
  `shadow_ignore_rules` and `shadow_ignored`, `filtered_worktree_hashes`
  and `filter_attribute`, and the writes `add_all` and `checkout_index`;
- checkouts: `worktrees` and `primary_worktree_of`, and the writes
  `add_worktree`, `remove_worktree` and `prune_worktrees`.

How they work:

- The repository is opened for one call and dropped afterwards, as a `git`
  process would. Nothing read from it is kept between calls, so a ref,
  object or pack that a `git` process wrote in between is seen, and a
  handle is never shared between threads. The one thing kept is a decoded
  index file, with the checksum it ends with: Git writes an index anew and
  renames it into place, and that checksum covers all of it, so a file
  that ends in the same checksum holds the same entries. An index without
  a checksum (`index.skipHash`) is read anew each time. Above these
  helpers, two readings are kept for the rest of a command by the commit
  or object ID they were read from, which fixes their content: the
  published task manifests of a commit, and the kinds of the objects in
  the history of a branch that are stored in the repository. An object
  that was not stored at its first look is looked for again each time; one
  found stored is taken as stored for the rest of the command, which Git
  keeps it for, since it prunes only objects no ref reaches.
- The library reads Git's whole configuration as `git` does: the system's,
  the user's (`~/.gitconfig` and the XDG file), the repository's, the one
  of a linked checkout, `include` and `includeIf` sections, and the
  `GIT_CONFIG_*` variables, `GIT_CONFIG_PARAMETERS` (what `git -c` hands
  to an alias or a hook) among them. Config values, remote URLs with
  `url.<base>.insteadOf` and `pushInsteadOf`, the committer of a reflog
  entry, `core.logAllRefUpdates`, `core.ignoreCase` and
  `core.excludesFile` all come from that one reading.
- A revision is a full object ID, `HEAD` or a full `refs/...` name. No
  caller passes anything else, and the rest of Git's revision syntax is not
  read.
- Loose objects, packs of any size, multi-pack indexes, alternates,
  `packed-refs` files of any size, linked checkouts, a separate Git
  directory, SHA-1 and SHA-256, shallow repositories and replace refs are
  read by the library. `unreplaced_object` ignores replace refs by
  definition; every other read follows them as `git` does, also a
  replacement that is replaced again, to the end of the chain. Git makes
  five lookups at most for one object and refuses to read one whose chain
  goes on past them, as one that comes back to itself does, and so does
  the program. The library looks up one replacement for an object it
  reads, so where a repository has such a chain, its object database is
  opened anew with each object replaced by the end of its chain, and an
  object past the limit by one no repository stores. Where `git` only
  looks for an object as stored, before it writes one, for the files of a
  tree it lists and for the entries of an index it writes trees of, it
  does not follow replace refs, and neither does the program. Which refs
  replace an object differs a little (see
  [Known differences from `git`](#known-differences-from-git)).
- A comparison of two trees is made over the trees themselves, in Git's
  entry order, without rename detection; a selection of changed paths is a
  list of plain suffixes, one plain file name, or one literal path, which
  with a slash at its end selects a directory or a submodule and not a
  file. The history walk of `history_changes` follows Git's rules for a
  range with first-parent history simplification by tree. Neither reads
  the index, the commit-graph file or `diff.*` settings.
- `logged_commits` and `ever_recorded` walk as `git log --all` does: from
  every ref, from `HEAD` and from the `HEAD` of every other checkout whose
  registration has a `gitdir` record, tags peeled and trees and blobs
  passed over, a ref to an object that is not stored failing the walk;
  latest commit first, and of equal times in the order they were read.
  With a selection of paths, a commit that changed none of them against a
  parent is left out and the walk goes on through that parent alone
  (Git's default simplification of history). A merge shows no records, a
  commit without parents its records against the empty tree unless
  `log.showRoot` is false. `ever_recorded` ends at the first commit shown;
  where `log.follow` makes `git log` follow its path, a commit is shown
  only with records of its own, which is all the first one depends on.
  Git 2.44 and later do not follow a single pathspec of `glob` magic,
  such as the `**/` selection of the doctor, and neither does the
  program; earlier releases stop there on an internal error.
  The paths that select are composed under `core.precomposeUnicode`, as
  `git` composes its command line, and so are those of the comparisons of
  two trees and of the listings of an index. The trees a walk has parsed
  are kept for the next commit, up to 262,144 entries in all.
- `changed_path_lines` gives what `git diff --name-only <old> <new>`
  prints: the paths of the changes between the two trees, renames and
  copies found as `added_paths` finds them under `diff.renames` and
  `diff.renameLimit`, each listed by its new path, quoted as Git quotes
  them under `core.quotePath`. The attributes that make a file binary for
  the scores are those of the work tree alone, as Git reads them without
  an index; a change of a submodule makes Git read the index for the
  settings of submodules, and then its `.gitattributes` count where the
  work tree has none.
- `update_ref` locks the ref as Git does, checks the expected old value
  under the lock, and writes the reflog entries Git writes, including the
  one of `HEAD` when `HEAD` names the branch. The time zone of the entry is
  the system's, read by the `jiff` library. An update that takes any value
  is made against the value the ref holds, so that its reflog line names
  the value it replaced. The library reads `packed-refs` before it locks
  the file, and `git pack-refs` or `git gc` can replace the file in
  between and prune the loose ref: the library then finds the value the
  file it read holds, or no ref where that file did not hold the ref yet.
  The ref is therefore read anew under the locks, and an update for which
  only the library saw a change, or no ref, is tried again, five times at
  most.
- `write_blob` and `hash_object -w` write a loose object through a
  temporary file and a rename and read it back, and so does every other
  write of an object. An object that is stored already is freshened as
  Git freshens it (`freshen_packed_object`, `freshen_loose_object`) and
  not written again: the pack it is found in first is given the time of
  now, once, unless it is a cruft pack; else the loose file of the first
  object directory that has one. Where neither can be freshened it is
  written anew, loose, as Git writes it, so that a prune that has begun
  does not take it.
- `refs_under` lists the refs below a prefix as `git for-each-ref` does,
  in its safe order: every loose ref is read before `packed-refs`, which
  is read anew afterwards, so a ref that `git pack-refs` packs meanwhile
  is found in one of the two. A ref whose name Git does not accept is
  reported with Git's warning and fails the listing; a symbolic ref is
  listed with the object its target names, and one whose target names no
  object, a name Git does not accept, or more than four refs in a row is
  left out. The refs of one checkout (`refs/bisect/`, `refs/worktree/`,
  `refs/rewritten/`) are read in the checkout the program works in. A tag
  is peeled to the object it finally names, as Git 2.44 and later peel it.
- `delete_ref` deletes a ref as `git update-ref -d <name> <old>` does:
  under the locks of the ref and of `packed-refs`, after checking the old
  value, from both stores and with its reflog. The directories Git keeps
  (`refs/heads`, `refs/tags` and the like, and their reflog directories)
  stay. Like `update_ref` it is tried again, five times at most, when
  `packed-refs` changed meanwhile.
- `object_sizes` gives the kind, size and size on disk of each object as
  `git cat-file --batch-check` gives `%(objectsize:disk)`, and finds the
  copy on disk as Git 2.54 finds it: it asks each object store in turn,
  the repository's own before its alternates, and in each the multi-pack
  index first, then the other packs, newest first and the one that last
  held an object before the rest, then the loose file. The size of an
  object in a pack is the distance to the next object of the pack; a loose
  object is the size of its file. The empty tree has size 0 on disk, as
  Git has it built in. Replace refs are followed as Git follows them, four
  in a row at most. An object replaced by the empty tree is sized as the
  built-in one too, as Git 2.54 and earlier size it; Git 2.56 sizes it as
  the loose file of the empty tree where one is stored (`git mktree`
  stores one), while it sizes the empty tree itself as the built-in one.
- The writes of an index read the index file whole, change its entries
  as the Git command does, and write it whole through `<index>.lock` and
  a rename, in the format it had (2, 3 or 4; a new file in the one
  `index.version` or `feature.manyFiles` asks for), with the cache of
  trees (`TREE`) and the record of resolved merges (`REUC`) Git keeps: a
  side of an unresolved merge that leaves the index is recorded there,
  as Git records it, and `read_tree_into` and `reset_index` drop the
  record, as `git read-tree` does. An entry whose file is not older than
  the index file is marked for Git to look at its file again. They are
  `git read-tree <tree>` (`read_tree_into`), `git read-tree --reset`
  (`reset_index`, which keeps what Git knew about the file of an entry
  the tree leaves equal), `git update-index --add --cacheinfo`
  (`stage_entry`, which refuses a file where the index has a directory or
  the reverse, as Git does without `--replace`), `git update-index
  --force-remove` (`unstage`), `git write-tree` (`write_tree`, which
  writes every tree below the root and stores the cache of trees back
  where it was not valid), `git reset -- <paths>` (`reset_paths`) and
  `git restore --staged` (`restore_staged`, which fails as Git fails for
  a pathspec that selects nothing and for a path of an unresolved merge
  the tree does not hold). Git takes the lock of the index before it
  reads it and holds it to the write. The program reads the index without
  the lock and takes it for the write alone, so that an interrupt leaves
  it behind for no longer than one write; under the lock the file must
  still be the one it read (the same checksum, inode, size and times),
  or the whole update is made again from a new read, five times at most,
  so that no write of another process in between is lost. A lock file
  that is there stops each of them where Git stops: `write_tree` before
  it reads, the others at their write, and `unstage` of paths the index
  does not hold passes without a write where the index has no cache of
  trees, as `git update-index` passes.
- `staged_changes` and `has_staged_changes` compare the index with a tree
  as `git diff --cached` does: an entry added with `--intent-to-add`
  counts as absent, a path of an unresolved merge counts once, a sparse
  index is read in full, and a directory for which the cache of trees of
  the index holds the tree compared with is passed over without a look at
  its entries (`cache_tree_matches_traversal`). `added_paths` detects renames as `git diff
  --find-renames` does: exact matches first, then files of the same base
  name, then by Git's estimate of similarity within `diff.renameLimit`,
  and copies where `diff.renames` asks for them. `check_staged` reports
  what `git diff --cached --check` reports: the lines Git's comparison
  (the Myers algorithm of xdiff) finds added, checked by the whitespace
  rule of `core.whitespace` and of the attribute `whitespace` of each
  path, conflict markers of the size the attribute
  `conflict-marker-size` gives, blank lines added at the end, files Git
  takes for binary (the attribute `diff`, `diff.<driver>.binary`, a NUL
  byte) left out; its error holds Git's report. A conflict marker is a run
  of `<`, `=`, `>` or `|` that any whitespace follows, a line feed among
  them, as Git 2.55 and earlier find it; Git 2.56 takes a run of `<` or
  `>` for one only where a space follows it, as Git writes its conflicts,
  and passes over a line such as `<<<<<<<` alone.
- Attributes are read as `git check-attr` reads them for a change that
  is checked in: the `.gitattributes` of each directory from the work
  tree, or from the index where the work tree has none, `info/attributes`,
  `core.attributesFile` or the XDG file, the system's file unless
  `GIT_ATTR_NOSYSTEM` is set, and Git's built-in macro `binary`. Lines
  are read as Git reads them (quoted patterns, macros in the files that
  may define them, a byte order mark passed over in a file and kept in a
  blob), and patterns are matched by the library as it matches ignore
  patterns.
- `commit_tree` writes the commit `git commit-tree -p <parent> -m
  <message>` writes. The author and the committer follow Git's rules: the
  `GIT_AUTHOR_*` and `GIT_COMMITTER_*` variables, then `author.*` and
  `committer.*`, then `user.*`, with `user.useConfigOnly` and `EMAIL`;
  each is dated now in the system's time zone unless `GIT_AUTHOR_DATE` or
  `GIT_COMMITTER_DATE` gives the date. `i18n.commitEncoding` writes its
  `encoding` header; where the encoding is UTF-8, bytes of the message
  that are not UTF-8 are read as Latin-1 and converted, as Git converts
  them. The commit is not signed, and `git commit-tree` does not sign one
  under `commit.gpgSign` either. `identity` gives the identity `git var
  GIT_AUTHOR_IDENT` or `GIT_COMMITTER_IDENT` prints, or Git's reason to
  give none.
- `commit_message` gives the message of a commit as `git show -s
  --format=%B` prints it: up to a NUL byte, with a line feed at the end.
- `remote_names` lists the remotes as `git remote` does: each
  `remote.<name>.<key>` setting makes one, sorted by name.
- `ignore_rules` is Git's own walk over the library's pattern lists: the
  `.gitignore` files from the root down to the directory of the path,
  `info/exclude` and `core.excludesFile` are read anew in each call, a
  directory that a rule excludes decides for everything below it, and the
  answer is the file, line and pattern of the deciding rule.
  `ignores_unindexed` asks it for one path and reads an error as "no".
  A byte order mark of UTF-8 at the start of a file is passed over, as
  Git does, and no other mark is; a carriage return before a line feed,
  or at the end of the last line, is dropped, as Git drops it. It stops
  where `git` stops: at `info/exclude` or the file of `core.excludesFile`
  that is a directory, at `core.excludesFile` without a value or with a
  `~` and no `HOME`, and at a `core.ignoreCase` that is no boolean. Given
  `GIT_DIR` or `GIT_COMMON_DIR`, it names `info/exclude` as Git does,
  below the directory as the variable spells it.
- An index listing gives what `git ls-files --stage` gives: the entries in
  the order of the index, a path of an unresolved merge once for each of
  its stages, and a sparse index in full, its directories read as trees.
  Index formats 2 to 4, a split index and an index without a checksum are
  read; `GIT_INDEX_FILE` names the index as it does for `git`. A split
  index is told from its file (the extension `link`) where a shared part
  (`sharedindex.<id>`) is in the Git directory or beside the index, since
  the library joins the parts as it reads them; its write is refused.
  The private indexes are written whole whatever `core.splitIndex` says,
  since `git` keeps the shared part of a split index in the Git directory
  and the library looks for it beside the index (see
  [Known differences from `git`](#known-differences-from-git)). Pathspecs
  are read by the `gix-pathspec` library as `git` reads them without the
  `GIT_*_PATHSPECS` variables, with every magic but attributes. No
  pathspec selects nothing, where `git` would list every entry: the
  callers pass the paths they found, and `all_staged_entries` lists all.
- `worktrees` lists the checkouts as `git worktree list --porcelain` does:
  the primary one first, at the real path of the common Git directory
  without a last `/.git`, bare by `core.bare` or, without that setting,
  where the repository has no work tree; then the linked ones by the path
  their `gitdir` record holds, relative ones resolved from the registry,
  in the order of those paths (without case where `core.ignoreCase` is
  set), each with the branch its `HEAD` finally names through symbolic
  refs; a branch `git` does not resolve, as where a ref cannot be read or
  more than five refs are to be read, `HEAD` among them, leaves the
  checkout without one. A linked checkout whose record is missing or empty
  is not listed. `primary_worktree_of` gives the first of them for a Git
  directory known by its path alone, which goes before `GIT_DIR` and which
  `GIT_WORK_TREE` does not move, as with `git --git-dir`.
- The work tree is walked as `dir.c` walks it for `git ls-files --others`,
  `git status` and `git add`: names are read from each directory as they
  stand, a name the index holds is passed over, a directory a rule ignores
  is not entered unless ignored paths are asked for, a directory that
  holds a repository of its own stands for itself, and the pathspecs
  decide what is entered and what is shown. The walk starts at the
  leading directories that the pathspecs that do not exclude share, found
  from the first pathspec as Git 2.55 and earlier find them: where that
  one excludes, the walk starts at the top, and a listing of ignored
  directories (`--others --ignored --directory`) may then name one that
  no pathspec names, as `git` lists it. Git 2.56 finds them from the
  first pathspec that does not exclude. Under `core.ignoreCase` a
  name is found in the index in any case; under `core.precomposeUnicode`
  names are read in their composed form. `visible_paths` lists the files
  of the index and those the walk adds, `ignores_untracked` asks whether
  the walk hides a path the index does not hold, and `shadow_ignore_rules`
  and `shadow_ignored` ask the rules of a directory that stands in for the
  work tree, with the repository's `info/exclude` and settings.
- `status` gives what `git status --short` or `--porcelain=v1 -z` gives:
  the index against `HEAD`, with Git's rename detection where it is asked
  for, the work tree against the index, and the paths the walk adds or
  hides. The work tree is compared as `git status` compares it after it
  refreshes the index: by the stat data the index keeps, to the second,
  and by content, through the filters, where the stat data cannot decide
  or the entry may have changed in the second the index was written. The
  index file is read once for all of it and is not written. As `git`
  preloads the index, the files of an index of 1,000 entries or more are
  looked at in threads first, one for each 500 entries and 20 at most,
  unless `core.preloadIndex` is false; `add_all` looks at them so too.
  A file is hashed as `index_fd` hashes it: one that a filter cleans is
  fed to it from the file, one above `core.bigFileThreshold` that nothing
  converts is hashed as it is read, and the rest is read whole, its size
  as it was found, so that a file that shrank meanwhile is a short read:
  changed for a status, a failure for `add_all`.
- `add_all` stages what the pathspecs select as `git add -A` does: an
  entry whose file changed is hashed again through the filters, or goes
  where its file went; an unresolved path becomes the file of the work
  tree, or goes with it; the files the walk adds are added, a new file
  under `core.ignoreCase` in the case of the directories and entries the
  index already has. An index that changed is written whole, with the
  entries that may look clean but are not marked for Git to look at
  again. A path a pathspec names that a rule hides fails the command once
  the rest is written, as it fails `git add`.
- Content passes the filters as `convert.c` passes it: the `filter`
  drivers of the configuration, each run once per file through the shell
  or as one long-running process that speaks Git's protocol (version 2,
  with `clean` and `smudge`; no file is ever delayed), with
  `filter.<driver>.required`; the line ends of `text`, `eol`, `crlf`,
  `core.autocrlf`, `core.eol` and `core.safecrlf`; and the `$Id$` of
  `ident`, each in Git's order and with Git's rules for which failures are
  passed over and which stop the command. `filtered_worktree_hashes` gives
  the IDs `git hash-object --filters` gives, and `filter_attribute` the
  attribute `git check-attr filter` gives.
- `checkout_index` writes entries of an index as `git checkout-index
  --force` writes them: a file the stat data shows unchanged is left,
  anything else in the way goes, a directory with all it holds, the
  directories that lead to the entry are made, and the content passes the
  smudge filters, converted whole in memory, with the
  attribute files of the work tree and of the index read as Git reads
  them while it writes, so that an attribute file the command replaced is
  read from the index. A blob above `core.bigFileThreshold` that nothing
  converts (Git's null stream filter: no driver with a command, no line
  ends left to a guess or converted, no `$Id$`) is written as it is read,
  from its loose file or from a pack entry that is no delta, as Git
  streams it (`streaming_write_entry`); where the file cannot be made or
  the stream breaks off, a file begun goes and the blob is read whole, as
  Git goes on, and so is a blob whose copy the program does not look for,
  as beside an incremental multi-pack index. A file gets the mode 0777 or
  0666 before the umask, as it is executable or not; a link is made as a
  link, or as a file under `core.symlinks=false`. An entry that is
  missing, unresolved or marked to skip the work tree fails the command
  after the others are written, as it fails `git`.
- `add_worktree`, `remove_worktree` and `prune_worktrees` make, remove and
  prune linked checkouts as `git worktree add --detach --no-checkout`,
  `git worktree remove --force --force` and `git worktree prune` do. A new
  checkout is registered in `worktrees/<name>`, the name of its directory
  made a name of a ref and given a number where it is taken, with
  `gitdir`, `commondir`, `HEAD` and its first reflog line where
  `core.logAllRefUpdates` asks for one, the checkout's own settings under
  `extensions.worktreeConfig`, the empty `refs` directory newer Git makes,
  and the `.git` file of the checkout, all under a `locked` file that keeps
  a prune away while they are written. A checkout to remove is found by
  the end of its path, or by its real path, and has to lead back to its
  registration. A registration is pruned when it is no directory, has no
  readable `gitdir`, names a checkout that is gone, or names one that the
  primary checkout or an earlier registration names, unless it is locked.

### Setups that are refused

An in-process helper fails with `unsupported Git setup: ...`, naming the
setup, where the library would not give the answer `git` gives. `git` is
not run instead.

- Refs stored in a reftable (`extensions.refStorage`) and an extension
  other than `noop`, `objectFormat`, `partialClone`, `preciousObjects`,
  `refStorage = files`, `relativeWorktrees` and `worktreeConfig`. Refused
  for every helper. A repository format version above 1 is not opened at
  all: every helper fails with `cannot open the Git repository`.
- `GIT_DIR` or `GIT_COMMON_DIR` that name another repository than the one
  the command works in, `GIT_WORK_TREE` that names another directory than
  its root, and `GIT_OBJECT_DIRECTORY` or
  `GIT_ALTERNATE_OBJECT_DIRECTORIES`. Refused for every helper.
- A grafts file (`info/grafts` or `GIT_GRAFT_FILE`). Refused by the helpers
  that walk history (`is_ancestor`, `merge_bases`, `new_objects`,
  `history_changes`, `logged_commits`, `ever_recorded`); objects, refs and
  trees are read as usual.
- `git log --all` from a linked checkout, where Git reads its own refs and
  `HEAD` besides those of the main checkout; and `log.follow` where `git
  log` follows the renames of a single pathspec without magic other than
  `literal`. Refused by `logged_commits` and `history_changes`;
  `ever_recorded` answers under `log.follow` (see above).
- An object that is not stored in a partial clone (a repository with a
  promisor remote). `git` would fetch it; the helpers contact no remote
  and name the object. Fetch it with `git` and repeat the command.
- A `reference-transaction` hook, as an executable file in the hooks
  directory or as a `hook.<name>.event` setting, and a `core.hooksPath`
  that cannot be expanded, which may hold one. Refused by `update_ref`,
  which cannot run it; the ref is left as it is.
- A ref file that is a symbolic link to a name below `refs/`, which Git
  reads as a symbolic ref (`core.preferSymlinkRefs` writes one) and the
  library would follow to a file. Refused by every helper that reads
  the ref.
- A remote that only a legacy file `remotes/<name>` or `branches/<name>` in
  the Git directory defines, and an empty URL of a remote, which Git 2.46
  and later read as the end of the list and earlier releases keep as a URL:
  no `git` is run to learn its release. Refused by `remote_urls`.
- An ignore file that the pattern parser would read otherwise than Git:
  one larger than 100 MiB, which Git 2.45.3 and later pass over; a line
  with a NUL byte; a pattern of white space other than spaces alone; 64
  asterisks or more, or more groups of `**` than the library follows; a
  bracket and a colon that name no set (`[[:b ]`); and two asterisks
  beside other text or more than two in a row (`a**b`, `***`), which Git
  reads in another way before 2.52: no `git` is run to learn its release.
  Where `core.ignoreCase` is true also an escaped letter
  or a backslash at the end of a pattern, a class whose letters Git does
  not fold (`[O]ther`, `[!X]`, a range from one case into the other, a
  named class of letters), and a byte of a capital letter of Latin-1
  (0xc0 to 0xde), which Git folds by the locale on some systems; and
  folded case at all in a locale whose character set is neither UTF-8
  nor the one of the C locale. Refused by `ignore_rules`, which names the
  file and the line; a publication and the check of nested repositories
  stop there.
- `core.excludesFile` in the home of another user (`~name/`), below the
  installation of Git (`%(prefix)/`) or marked `:(optional)`, which Git
  finds from the system or reads by its release; and `core.worktree` that
  sends Git to another work tree than the root of the checkout. Refused by
  `ignore_rules`; `config_read` refuses such a path too.
- A tree nested deeper than 128 directories.
- An author or committer that Git would make up from the account and the
  host, because no name or no email is configured (`user.name`,
  `user.email`, or their `author.*` and `committer.*` forms, the
  `GIT_AUTHOR_*` and `GIT_COMMITTER_*` variables and `EMAIL`); and a
  `GIT_AUTHOR_DATE` or `GIT_COMMITTER_DATE` in another form than
  `@<seconds> <+hhmm>` or `<seconds> <+hhmm>`, which Git reads by its date
  parser. Refused by `identity` and `commit_tree`, so a publication asks
  for `user.name` and `user.email`.
- A message that is stored or printed in another encoding than UTF-8 (an
  `encoding` header, `i18n.commitEncoding` or `i18n.logOutputEncoding`),
  which Git converts with the system's `iconv`; and, with
  `log.showSignature`, a commit that is signed or merges a signed tag,
  for which Git prints the check of the signature. Refused by
  `commit_message`.
- `GIT_REF_PARANOIA` set to false, with which Git passes over refs it
  cannot read, and a ref whose name is not UTF-8. Refused by
  `refs_under`.
- A deletion of the branch `HEAD` names, for which Git also writes a line
  into the reflog of `HEAD`, and of a symbolic ref. Refused by
  `delete_ref`, as is a `reference-transaction` hook.
- An incremental multi-pack index (`objects/pack/multi-pack-index.d`).
  Refused by `object_sizes`.
- A split index (`core.splitIndex`) or a sparse index (`index.sparse`)
  where an index is written, and a sparse checkout
  (`core.sparseCheckout`) where `reset_index` writes the checkout's
  index. Refused by the writes of an index.
- A `post-index-change` hook, as an executable file in the hooks
  directory or as a `hook.<name>.event` setting, which Git runs after
  every write of an index, a private one as well. Refused by the writes
  of an index, before anything is written.
- An entry marked `assume-unchanged` or `skip-worktree` that a reset
  would replace, which Git checks against the work tree first, an entry
  marked `skip-worktree` among those `restore_staged` restores, and,
  with `submodule.recurse`, a submodule that `reset_index` changes.
- `diff.orderFile`, which orders what `git diff` lists, and a change of a
  submodule where `diff.ignoreSubmodules`, a `submodule.<name>.ignore`
  setting or a `.gitmodules` file may tell `git diff` to leave it out; Git
  reads `.gitmodules` from the work tree, else from the index, else from
  the tree of `HEAD`. Refused by `staged_changes`, `has_staged_changes`,
  `added_paths`, `check_staged` and `changed_path_lines`, as is a
  `GIT_BASENAME_FACTOR` outside 0 to 100; the settings of submodules also
  by `status`, and by `logged_commits`, `ever_recorded` and
  `history_changes` where they would print the change of a submodule or
  their answer depends on one.
- A path whose attribute `diff` names a driver no `diff.<driver>` setting
  defines while `diff.default.binary` is set, since the drivers Git knows
  by itself differ by release; a driver name that is not UTF-8; and an
  added last line without a line feed where the whitespace rule holds
  `incomplete-line`, which only Git 2.53 and later know. Refused by
  `check_staged`.
- Attributes read from a tree (`attr.tree`, `GIT_ATTR_SOURCE`) or along
  with a sparse index; an attributes file of 100 MiB or more, or with a
  line of 2048 bytes or more, which Git releases read differently; a NUL
  byte; an attribute named `builtin_*`; a `.gitattributes` the index
  holds as a symbolic link or one in the work tree that is no file; and
  the patterns refused in an ignore file (see above). Refused where
  attributes are read.
- A path of the work tree that is longer from the root of the file system
  than the system takes (1,024 bytes on macOS, 4,096 elsewhere) while it
  is shorter from the root of the work tree, from which `git` reaches it:
  refused where the file may be there, so for a file to be written and
  wherever the leading directories that can be looked at exist; one
  below a missing directory, or below a file, is as absent as `git` finds
  it.
- A sparse checkout (`core.sparseCheckout`) where the work tree is walked,
  compared, staged or given a new linked checkout, and a sparse index
  where the work tree is compared.
- A repository of its own at a path of the index, whose state `git status`
  reads from its `HEAD` or by running `git` in it, and one that `git add`
  would record as a submodule. Refused by `status` and `add_all`.
- Names of the index that differ only in case under `core.ignoreCase`, of
  which Git takes the one its hash table finds first, and a directory the
  index spells in several ways in an index of 4000 entries or more, where
  Git spells a new file in it by the order of its threads. Refused by
  `add_all`.
- Pathspecs whose answer depends on the version of Git: newer Git passes
  over a pathspec for the entries after one it named exactly, so that an
  exclusion that names an unresolved path drops only its first stage and
  the others resolve it, where Git 2.39 leaves the path as it is. Refused
  by `add_all`. So is a pathspec that names a prefix of its own or an
  absolute path, where the work tree is walked.
- A name under `core.precomposeUnicode` whose characters Unicode composes
  otherwise than the system does.
- `working-tree-encoding`, a conversion between encodings that `git`
  makes with the converter of the system. Refused where content is
  converted.
- For a new linked checkout: links between checkouts written as relative
  paths (`worktree.useRelativePaths`), which change the repository's
  format; a `config.worktree` that may set `core.bare` or `core.worktree`,
  which Git takes out of the copy by rewriting it; a
  `reference-transaction` hook, which Git runs for the new `HEAD`; and a
  checkout named `@`, whose registration Git puts in a directory of its
  own. For a removal and a prune, a registration whose `gitdir` record is
  relative, which Git 2.39 reads from the current directory and newer Git
  from the registration.
- A directory below the root of a checkout as the place of a `GitRepo`: the
  library opens a repository at its root (or at a bare repository) and
  does not search upwards. `discover` is the helper that searches.

A selection of changed paths that is not plain text (`*`, `?`, `[`, `\`,
`/` or a leading `:`) is refused as an internal error, and an index listing
refuses a pathspec that selects by attributes (`:(attr:...)`) as an
unsupported setup; no caller passes either.

### Helpers that run `git`

The remote is the one reason left to start `git`, and what stays with it
stays by decision. These helpers always run it, and nothing else does
their work:

- Every network operation (`fetch`, `push`, `ls-remote`), for the reasons
  under [Network operations stay with git](#network-operations-stay-with-git),
  and the check of Git's version before the first of them.
- The version of the Git that pushes and fetches (`git version`), which
  `setup` requires and `doctor` reports in its `repository-runtime` check.
- The packed size of a publication that the cloud-usage limit reads once
  the totals of a publication exceed the limit (`git pack-objects
  --stdout`, with one thread, a window of 10, a depth of 50 and the
  default compression). It stays with `git` beside the network: `git push`
  packs with the same program, so the size estimates what the push
  stores. The library's packs search no deltas (and compress with another
  zlib), so a size of theirs would overstate a task whose history edits
  large files, since the published set holds every version since the
  base, and would refuse publications that pass today. It runs only when a
  total exceeds the limit.

A command that reaches no remote starts no `git` process but `git version`
in `doctor` and `setup`: `instructions`, `config show`, `task list`, `task
show`, `task status` and `storage status` start none, and `plan`,
`publish` and `refresh` start it to fetch, list and push alone, and for the
packed size above. The tests trace every `git` process these commands start
and fail on any other (see [Tests](#tests)).

A publication asks `visible_paths` about the same scopes many times, so it
keeps the listing for each set of scopes while it runs and looks up only
the presence of each path again, which leaves out a file that is gone.
Every write of the program into a work tree on the way is announced and
drops what is kept: every call of the storage engine, even one that only
reads, a receipt or a record rewritten, metadata restored. So does a
staged path that a kept listing does not name, a file that another process
added meanwhile, and the placement that `publish` applies lists the work
tree anew.

### Known differences from `git`

Functional equality with `git` is the goal for the in-process helpers, and
byte-for-byte equality of error texts is not. These differences are known
and left:

- Error texts are the program's own, not Git's.
- Paths are taken as they stand. `git` rewrites `./x`, `d//x`, `d/../x` or
  `/x` before it looks; the helpers refuse such a path or find nothing
  under it. `ignore_rules` refuses a path with a leading `:`, which `git
  check-ignore` reads as pathspec magic. No caller passes one.
- `optional_oid` and `symbolic_target` take `HEAD` or a full ref name and
  refuse any other name. `git rev-parse` reads a revision there
  (`refs/heads/main~1`), and finds a full name that is no ref by its rules
  of abbreviation (`refs/heads/x` as `refs/heads/refs/heads/x`), where
  the program finds nothing.
- Where `core.precomposeUnicode` is true, a ref name is looked for in its
  composed form, as the Git commands that take a branch name read it;
  `git rev-parse` looks for the name as it is spelled.
- `list_tree` with several prefixes lists in tree order, not prefix by
  prefix. `existing_paths` gives nothing for a directory whose tree is not
  stored, where `git` fails. `new_objects` fails where a tree of the base
  is not stored, where `git` passes over it.
- A replace ref is one named by the full ID of the object it replaces,
  right below `refs/replace/`, that names an object itself, as gix reads
  them; `git` also reads one in a directory below, one whose name goes on
  after the ID, and a symbolic one. A read of the empty tree gives the one
  the library has built in, where `git` follows a replace ref of it, as
  `object_sizes` does.
- A comparison of two trees (`changed_paths`, `tree_changes`,
  `changes_within`) does not read `.gitmodules` (`ignore = all` hides
  nothing), `diff.orderFile`, `core.maxTreeDepth`, the index or the
  commit-graph file. The history walks and `changed_path_lines` refuse
  where such settings may hide a change of a submodule (see above).
- `current_branch` gives the plain branch name where a tag of the same name
  makes `git symbolic-ref --short` print `heads/<name>`, and nothing where
  `HEAD` names a ref outside `refs/heads/`.
- Ref files and `packed-refs` lines that Git did not write (junk after the
  ID or after the target of a symbolic ref, a missing space, a line cut
  short or ending in a carriage return, a ref of a checkout in
  `packed-refs`) are read by the library's parser, which accepts or
  refuses some that Git reads otherwise.
- `update_ref` takes the `packed-refs.lock` file, so a lock left there
  refuses the update where Git would go on. An update to the value a ref
  already has writes no reflog line for `HEAD`. It writes a reflog only
  where `core.logAllRefUpdates` begins one, also when an older log file is
  there. A ref that is symbolic, other than a branch reached through
  `HEAD`, is refused. Without `user.name` and `user.email` the committer
  is the account name at `localhost`; Git asks the system for the full
  name and the host. A `TZ` written as a rule and not as a zone name is
  read by the `jiff` library.
- `hash_object` does not run Git's checks on the shape of a tree, commit or
  tag it is given. An object is freshened by setting the times of its file
  as its owner sets them, where Git also may through its right to write:
  the pack or loose file of another account is not freshened, and the
  object is written anew.
- Nothing the program writes is synced to disk under `core.fsync`,
  `core.fsyncObjectFiles` or `core.fsyncMethod`; the library has no such
  step. Git's default syncs none of the files the program writes (loose
  objects, refs, `packed-refs`, indexes) either, but a repository set to
  sync them (`committed`, `added`, `all`) gets less from the program than
  from Git after a crash of the system.
- `SIGINT`, `SIGTERM` and `SIGQUIT` remove the lock files the library
  holds while a ref, `packed-refs` or an index is written, and every
  temporary file that the program writes and then renames over another
  file, a download of S3 content among them, before the signal ends the
  program as its default action does. Git removes its own files on such a
  signal; the program installs the library's handler for it
  (`gix::tempfile::signal::setup`) first thing in `main`, before anything
  registers a file, and writes its temporary files through a handle of
  its own, which leaves them in the library's registry for as long as a
  write takes. What a signal leaves:
  - `SIGHUP`, which Git handles as well, as when a terminal closes, and
    `SIGKILL` end the program without removing anything: a `.lock` file
    stays, and Git and the program refuse to write that file until it is
    removed by hand.
  - A loose object being written: the library writes it to a temporary
    `.tmp*` file in `objects` that it does not register, which `git
    prune` does not remove. The window is the few milliseconds of one
    write, or as long as a large file takes to compress.
  - Directories, which the library does not register: those the program
    makes in the system's temporary directory, such as the checkout that
    prepares a revision of stored outputs, whose registration in the
    repository stays as well, and the directory beside the outputs in
    which a storage checkout assembles them (`.workspace-mgr-checkout-*`).
  - A file with a random name that stands for a nonce for the moment its
    name is read, and a file of the work tree being written out, which is
    written in place as Git writes it.
  - An interrupt while `add_worktree` makes a checkout leaves the new
    registration with its `locked` file, which keeps `git worktree prune`
    away, and the checkout's directory, where Git removes both on such a
    signal; `git worktree remove --force --force` clears them.
  - Every file it removes otherwise, where the signal comes while the
    program registers or releases such a file, in any of its threads: the
    library's handler then passes over the whole cleanup rather than wait
    for the registry.
- The locks the program takes on its own transactions are `flock`s on
  files it keeps (`transaction.lock`, `repository.lock` and those in
  `storage-locks`): the system releases them when the program ends,
  however it ends.
- `remote_urls` prints bytes of a URL that are not UTF-8 as the Unicode
  replacement character. `config_read` gives the last value of a key with
  several values where `git config --bool` would fail, and refuses a path
  below `%(prefix)/`, in the home of another user or marked
  `:(optional)`.
- A bare repository with `safe.bareRepository = explicit` is read; the
  program is always sent to it by name.
- The directories of a linked checkout are named as the file system spells
  them, which on a case-insensitive file system may differ in case from the
  `.git` file.
- Ignore rules: an empty pattern (a line of spaces, or `!` or `/`
  alone) matches nothing; `git check-ignore` matches one against a path
  asked with a slash at its end, which `git status` and the callers never
  ask about. Where `core.ignoreCase` is true a path whose name is not
  UTF-8 is folded in ASCII alone, where Git may fold more bytes by the
  locale: Git may then find a rule the program does not, and the path
  counts as not ignored, the answer that refuses more. No file system of
  macOS holds such a name. The rules of a stand-in work tree
  (`shadow_ignore_rules`, `shadow_ignored`) are read the same way, with
  the same refusals.
- `worktrees` follows the `HEAD` of every checkout through symbolic refs
  as the checkout the program works in sees them; `git` reads the refs
  that belong to one checkout (`refs/worktree/`, `refs/bisect/`) in that
  checkout. A `HEAD` that reaches a branch only through such a ref, or
  through a name outside `refs/`, is listed without its branch. A
  `gitdir` record that is relative or holds only blanks is resolved from
  the checkout's directory in the registry, as Git 2.48 and later resolve
  it; earlier versions list it as it stands.
- An index outside the Git directory, as `GIT_INDEX_FILE` can name one, is
  listed only whole: `git` keeps the shared part of a split index
  (`core.splitIndex`) in the Git directory, and the library looks for it
  beside the index, so the listing fails. The private indexes of the
  program are written whole.
- `object_sizes` follows the order of Git 2.54. Earlier releases ask the
  multi-pack indexes and the packs of every object store before any loose
  file, and among packs written in the same second take the last one the
  directory lists where Git 2.54 takes the first; an object stored more
  than once, in different packs or both packed and loose, may then be
  given another size on disk than such a `git` gives.
- The writes of an index leave out the untracked cache (`UNTR`), which
  `core.untrackedCache` and `feature.manyFiles` ask Git to write, the
  extension of the file system monitor (`FSMN`) and the offsets that let
  Git read an index in parallel (`EOIE`, `IEOT`): Git builds the first
  two again the next time it looks at the work tree and reads the index
  without the others. They write the checksum also where
  `index.skipHash` or `feature.manyFiles` let Git 2.40 and later write
  zeros, which every release reads and `git fsck` of an earlier one
  would take for damage. They mark every entry that may be racily clean
  for Git to look at its file again, comparing seconds as Git built
  without `USE_NSEC` compares them, where Git first compares the
  content; and `reset_paths` leaves the entries it replaces without what
  Git knew about their files, where `git reset` refreshes them. Either
  way the next `git status` hashes those files once more.
- The system's files are `/etc/gitconfig` (or `GIT_CONFIG_SYSTEM`) and
  `/etc/gitattributes`, where a Git built for the prefix `/usr` reads
  them. A Git built for another prefix, such as Homebrew's, reads them
  below that prefix, and Apple's Git reads files of its installation as
  well.
- `check_staged` gives Git's report without colors, and `status` never
  the branch header or the colors that settings may add to `git status
  --short`.
- `add_all` matches each path of the work tree with each pathspec as it is
  written. `git add` before 2.56 first cuts the part that the pathspecs
  that do not exclude share from each path, and from each exclusion as
  well, so that an exclusion outside that part can drop a path it does not
  name, or be read past its end; the program does not do that, and Git
  2.56 matches every exclusion with the whole path.
- The untracked cache and the file system monitor (`core.untrackedCache`,
  `core.fsmonitor`) are neither read nor written: the work tree is walked
  and its files are looked at each time, with the answer Git gives with
  them. `checkout.workers` is not read either; the files written are those
  Git writes in one worker.
- `add_all` writes every new object loose: a file above
  `core.bigFileThreshold` that nothing converts is streamed into a loose
  object, where `git add` streams it into a pack of its own.
  `checkout_index` reads whole a blob that only line ends or `ident`
  change, and a loose blob up to `core.bigFileThreshold`, where Git
  streams both; the files written are the same.
- A long-running filter process is closed and waited for once the command
  is done with it, as Git does. One that breaks the protocol is asked to
  end with `SIGTERM`, as Git asks it, and killed if it is still there 2
  seconds later, where Git waits for it; the filters are not given
  `GIT_EXEC_PATH`.
- `add_worktree` always makes the empty `refs` directory in a new
  registration, as newer releases of Git do; Git 2.39 makes none. A linked
  checkout whose `gitdir` record is relative is listed by `worktrees` as
  newer Git lists it, but refused by `remove_worktree` and
  `prune_worktrees`.
- `logged_commits`, `ever_recorded` and `history_changes` give commits,
  not text: the settings that change only what `git log` prints
  (`log.showSignature`, `log.decorate`, colors) are not read. Nor are the
  commit-graph file and its filters of changed paths, which make `git log`
  faster but not different.
- `merge_bases` gives every best common ancestor, sorted by ID, where
  `git merge-base --all` sorts them by date. A publication whose task
  branch and base branch cross, so that they share several, refuses when
  those hold different `.workspace-mgr.toml` files, and asks for the base
  branch to be merged first.

### Tests

`src/git/backend_tests.rs` and the files below it call the production
helpers and compare each answer with the one of the `git` commands that
define it, which only the tests run (`backend_tests/oracle.rs`): on the
same temporary repositories, in SHA-1 and SHA-256, on every supported
shape of repository (loose, packed, loose over packed, linked checkout,
separate Git directory, alternates, shallow, bare, replace refs, included
configuration), on generated trees, histories, ignore patterns,
attributes and staged changes (whitespace checks and renames), on
generated histories of many refs, tags and checkouts as `git log --all`
walks and simplifies them and `git diff --name-only` lists the paths of
two of their commits with renames, on
generated work trees for the walk, the filters, `status`, `git add` and
`git checkout-index` (local filter drivers and a filter process written
for the tests, never a real LFS server), and for writes on two equal
copies of a repository, or of a repository with its linked checkouts,
that have to be equal afterwards, index files byte for byte. `backend_tests/unsupported.rs` holds one test for each
refused setup. Each test runs in a process of its own without `GIT_`
variables, with `TZ=UTC` and with a home directory made for it that holds
no configuration, so a variable set by `git bisect run` or a hook, the time
zone of the machine and the settings of whoever runs the tests decide
nothing.

That no local work starts `git` is tested twice. The integration tests in
`tests/publication_performance.rs` and `tests/refresh_performance.rs` run
`plan`, `publish`, `refresh` and the commands that stay local with Git's
trace on, and fail on any `git` process the program starts that does not
ask for Git's version, fetch, list a remote or push; the local commands
may start none at all, `doctor` aside, which asks for Git's version alone.
A scan of the production code (`src/git.rs`) fails on a call of a
repository's runners that does not push, the packed size of a publication
aside.

## Network operations stay with git

The last question of the move to the Git library was whether the commands
that read from a remote, `git ls-remote` and `git fetch` in every form the
code uses, can be done inside the process. Pushes were never part of it.
Four things had to be shown, with tests against servers started on the
same machine:

- A failure is told apart as it is today: no credentials, no connection,
  no answer in time, no such remote, an empty answer and an answer that is
  not Git's must each end as the code ends them now.
- Every phase, from the name lookup to the ref update, can be ended within
  a bound when a limit passes, and leaves nothing that a later `git`
  command misreads.
- The credentials and the transport configuration a user has today keep
  working unchanged.
- The cost in dependencies is acceptable: no C code, no second HTTP or TLS
  stack, licences within `deny.toml`.

**Nothing moves.** No `ls-remote` and no `fetch` is done in the process,
on any transport, not by default and not as a tested body beside the `git`
one. The library is still built without its network features, and
`Cargo.toml`, `Cargo.lock` and `deny.toml` did not change; a test fails
when the lock file gains a network client. What this decision left in the
code is a function of `GitRepo` for every read from a remote, the scan
that keeps raw `ls-remote` and `fetch` commands out of the other source
files, and tests that pin what the `git` path does when the remote fails.

Everything below was measured with gix 0.91.0 and Git 2.54.0 on macOS on
Apple Silicon. Linux was not run.

### What the code tells apart today

The code does not classify a network failure by its cause. A read from a
remote ends in one of these ways:

- an answer with refs;
- an empty answer: `git` ended with status 0 and printed nothing. No call
  passes `--exit-code`, so this is "the remote has no such ref", except
  in a listing that asks for the shared branch as well: there an answer
  without that branch is refused as one that may differ when repeated
  (since 0.8.21);
- an answer that is not what was asked for: a line without a tab, a ref
  nobody named, two rows where one was expected. The caller refuses it
  with a text of its own;
- `git` failed (`Error::Command`). Its status and its sentence are shown;
  whether a password, a name lookup, a certificate or the repository was
  the cause is not decided anywhere;
- stopped at a limit (`Error::Stopped`), or output that never ended after
  `git` had gone (`Error::Unfinished`);
- `git` ended by a signal (`Error::Terminated`);
- a ref of this repository was locked: read from Git's sentence
  (`Error::is_local_ref_lock`), and not a failure of the remote.

A failed, stopped or unfinished command becomes "the remote could not be
reached" (`Error::remote_unreachable`) in two places: a question of a
cleanup run (its ref listing, its fetch of the shared branch, its fetch of
the archive claims), after up to three repeats, and the listing that
checks a retained archive destination, which is asked once. The ref
listing of a cleanup run repeats an answer without the shared branch the
same way. The check of
an archive reservation repeats a failed, stopped or unfinished command up
to three times and returns the last failure as it is. Every other call is
made once.

Every read has a limit since 0.8.22: a ref listing is stopped when it has
not finished within 60 seconds, a fetch when Git has reported no progress
for 60 seconds. Until then only the questions of a cleanup run (60 seconds
for a listing, 10 minutes for a fetch) and the listing that checks a
retained archive destination had one, and every other call waited for as
long as `git` did.

So the first requirement comes down to this: an error stays an error, an
empty answer stays an empty answer, a limit ends the call, and the user
still reads Git's sentence.

### What was measured

A prototype made each listing and each fetch once with `git` and once
with the library, 1,076 rows in all, against a bare repository by path
and by `file://`, a `git daemon`, `git http-backend` behind a small HTTP
server with and without a password and a certificate, an unprivileged
`sshd` with a host key and a key pair made for the run, and listeners
that refuse, close, answer something else or say nothing.

| Transport | Failures as today | Ended within a bound | Configuration unchanged | Cost |
| --- | --- | --- | --- | --- |
| path, `file://` | equal in 8 cases; differs when `remote.<name>.uploadpack` is set (`git` fails, the library answers), and the remote's own message is lost | yes while data flows; a stall could not be produced | no: `remote.<name>.uploadpack` is not read | 7 or 8 packages, 1.4 MB; `git upload-pack` is still started |
| `git://` | same kind of outcome in 14 fault cases; causes only as I/O error kinds | no: 13 of 13 stalled runs | `insteadOf`, `protocol.*.allow` and `protocol.version` are read | as above |
| ssh | same kind of outcome in 19 rows, classed by English substrings of ssh's output | no: 2 of 2, and the `ssh` process stays behind | no: a refused key sends the library to the credential helpers | as above; `ssh` is still started |
| http(s) | no, in both directions | no: 16 of 16 stalled runs | no | C code, or 59 to 69 packages |

In detail:

- **Limits.** With a peer that stopped answering, the library did not
  return within 8 seconds of the interrupt flag in any run: `git://` 13 of
  13, http 16 of 16, ssh 2 of 2, in the connection, the handshake, the ref
  listing, the wait for a negotiation answer and inside a pack. Its
  `connect` and its ref listing take no interrupt flag, the fetch reads
  its flag only between protocol steps and when bytes arrive, and no read
  has a timeout. `git` ended within 35 ms of `SIGTERM` in 31 stalled runs
  and in 47 interrupted transfers. A call that cannot be ended can only be
  abandoned on its thread, with its socket, its `ssh` process and its
  temporary files.
- **ssh.** The library classes a failure by looking for `Permission
  denied`, `resolve hostname` and `connect to host` in what `ssh` printed.
  A login banner that contains "Permission denied" failed a listing that
  `git` completes. A wrong host key and a missing repository gave the same
  error, without ssh's sentence. After a refused key the library asked the
  credential helpers for a password, connected again as the user they
  named, and told them to erase the entry; `git` does none of that.
- **http(s).** The library has two clients. One is libcurl, which is C
  code. The other is reqwest, which with TLS brings `aws-lc-sys` (C
  again), 59 to 69 packages and a second HTTP and TLS stack beside the one
  the S3 client uses. It ignores `http.proxy`, so it answered where `git`
  could not connect; it ignores `http.sslCAInfo`, so a remote behind a
  private certificate authority failed where `git` answers; it ignores the
  low-speed keys, reads no cookie file and sends no client certificate.
- **Paths.** `remote.<name>.uploadpack` is not read. The test remotes of
  the cleanup code count and refuse their round trips through that key,
  and a library call would pass them by. `transfer.fsckObjects` and
  `fetch.fsckObjects` are not read either: the library stored a ref whose
  objects `git` refused.
- **Fetch.** The library has no pruning; the two mirrors that decide what
  a cleanup protects are pruning fetches, and a ref the remote had dropped
  stayed in 16 of 16 runs. A fetch that updates no ref left a `.keep` file
  beside its pack in 16 of 16 runs, and so did a fetch that failed on a
  locked ref. An abandoned fetch left `objects/pack/.tmp*` files, up to 30
  MiB, which `git gc --prune=now` does not remove; `git` leaves
  `tmp_pack_*`, which it does. No `reference-transaction` hook runs, no
  maintenance follows, and a locked local ref fails the whole update where
  `git` updates the other refs.
- **Cost and gain.** The network client without http adds 7 or 8
  packages, all Rust, and 1.4 MB (listing only) to 3.3 MB (with fetch) to
  a probe binary. Over `file://`, process start included on both sides, a
  listing took 15 to 20 ms instead of 21 to 28 ms and a fetch with nothing
  to fetch 16 to 21 ms instead of 52 to 75 ms: 6 to 12 ms and 30 to 50 ms
  saved, against a round trip to a real remote of hundreds. `git
  upload-pack`, `ssh` and every named credential helper are still started
  as programs.

The second requirement fails on every transport a real remote uses, and
that alone decides. The third fails on each of them as well, and the
fourth for http(s).

### Why no part moves

- Listings over paths and `file://` only: no real remote is reached that
  way. The call would still start `git upload-pack`, would pass by the
  test remotes that work through `remote.<name>.uploadpack`, and would
  need the library's network client in every binary for 6 to 12 ms.
- A body that only tests run, as `ignore_rules` has: it needs the same
  feature and the same packages in the released binary, and its comparison
  could not require equality in the stalled and failing cases, which are
  the ones that matter.
- Transports of our own handed to the library, so that the socket and the
  `ssh` process are ours to close: that is writing and owning a `git://`
  and an ssh transport. It would give the limit and nothing else, and it
  was not tried.

### Known about the git path

The tests of this decision pin what `git` does, and some of it is not what
one would want. All of it stands, except the cases that 0.8.21 made
refusals, named in the second item, and the reads without a time limit,
which 0.8.22 bounded (see
[Time limits of reads from a remote](#time-limits-of-reads-from-a-remote)).

- **An empty HTTP answer is a remote without refs.** Over http(s), an
  answer `200` whose content type is not the smart one and whose body is
  empty, or one line that does not end in a newline, is read by Git as the
  listing of a remote that has no refs. A ref listing is then an empty
  answer, and a pruning fetch with wildcards empties its local mirror and
  ends with status 0. A page with a final newline, an answer of the smart
  type that is no listing, and every other status are failures. Nothing
  like it was found over ssh, `git://`, `file://` or a path.
  (`git::network_tests::an_empty_http_200_is_read_by_git_as_a_remote_without_refs`,
  `..::an_http_200_page_of_one_unended_line_is_read_by_git_as_a_remote_without_refs`.)
- **What that leads to.** `refresh`, `plan` and `publish` fail at their
  first fetch and change nothing
  (`known_hazard_an_empty_http_answer_fails_refresh_plan_and_publish_as_a_missing_branch`
  in `tests/network_failures.rs`). A cleanup run whose every request is
  answered that way stops at its fetch of the shared branch. The checks
  that compare a listing with something known refuse: the confirmation
  before a deletion, the binding of a retained destination, a reservation,
  a registry binding, a publication proof, the reviewed head of an archive,
  the branch cleanup plan. Each is pinned by a test beside its code whose
  name says so. Until 0.8.21 the following cases did not refuse. Each does
  now, because its listing asks for the shared branch as well, or its
  fetch must bring it, and an answer without it is refused:
  - One empty answer to the fetch of the live branches and tags of a
    cleanup run, with every other request answered by the remote, emptied
    the mirror the run takes its protected versions from, and the run
    permanently deleted a version that a live branch other than the shared
    one still named. The run now stops before any group, and the version
    stays queued
    (`s3_purge::tests::empty_answers::a_cleanup_run_refuses_one_empty_tips_answer_and_deletes_nothing`).
  - When the claims fetch of a deletion request and every ref listing of
    that request were answered empty, the two agreed on "no claim", and
    the request permanently deleted the copies that only a registry claim
    keeps. The listing is now refused and the request sends no deletion
    (`native_versions::transport_tests::empty_answers::empty_answers_make_a_deletion_request_refuse_and_delete_nothing`).
    With only the fetch empty the request refused already. A cleanup run
    asks such a listing three more times before it refuses, as it does
    when the remote cannot be reached.
  - Releasing an archive reservation or a registry binding on an empty
    listing reported success while the claim stayed on the remote, and
    removed the reservation's private state file. The release is now
    refused and can be repeated
    (`an_empty_listing_makes_a_release_...` in `archive_registry.rs` and
    `archive_reservation.rs`).
  - One empty listing of a task branch (`remote_branch_oid`) read as "the
    branch is not on the remote", which lifted the refusal to cancel an
    archive attempt whose branch is pushed, the refusal to discard a
    merged task, the checks of a task rename, and the refusal of a legacy
    adoption whose remote branch has commits that its merged pull request
    does not. The listing is now refused (`git::network_tests`, and at two
    of the callers
    `discard::tests::an_empty_listing_of_the_task_branch_is_refused` and
    `task_rename::tests::an_empty_listing_of_the_task_branch_is_refused`;
    the archive cancel and the adoption were read from the code).
  - The cleanup of merged branches after `refresh` planned from an empty
    listing of the remote's branches, and with the listing that confirms
    a branch empty as well, it deleted the local branch of a merged pull
    request, which that pull request allows, and reported the remote
    branch as absent. It now makes no plan from a listing without the
    shared branch, and deletes nothing when the confirmation lacks it
    (`branch_cleanup::tests::empty_answers::an_empty_branch_listing_makes_no_cleanup_plan`,
    `..::an_empty_confirmation_deletes_no_branch`).

  A remote that has lost its shared branch gives the same refusal, whose
  sentence names both causes.
- **The shared branch proves an answer, not that it is whole or current.**
  Git keeps every complete line of a listing that is not of the smart
  type and drops an unended last one, so such a listing cut after the
  line of the shared branch passes the checks above, and so does a stale
  copy of a listing that a cache serves. A pruning fetch of the live
  branches and tags then removes the refs it leaves out from the mirror of
  a cleanup run, and the versions only those refs name are no longer
  protected. Neither was seen with a smart server; nothing guards against
  them.
- **The fetch of the live branches and tags of a cleanup run is not
  repeated**, unlike the two fetches beside it. Since 0.8.22 it is stopped
  at the limit of every fetch; a failed or stopped one stops the run
  before any group, as before (read from the code,
  `fetch_current_remote_tips`).
- **A `git` ended by a signal is not repeated** and is not "no answer". A
  `git://` peer that closes at once ended `git ls-remote` by `SIGPIPE` in 2
  of 30 runs; otherwise it is a failed command
  (`git::network_tests::a_git_peer_that_closes_at_once_is_a_failed_command_or_a_broken_pipe`).
  `git://` is used by the end-to-end tests only.
- **A stopped fetch can leave a kept pack.** `SIGTERM` during a fetch
  normally leaves at most a `tmp_pack_*` file, which `git gc` removes
  (`git::network_tests::a_fetch_stopped_in_the_middle_of_a_pack_leaves_nothing_git_misreads`).
  In 1 of 19 interrupted http fetches of the prototype it left a complete
  pack with a `.keep` file, which a later fetch did not remove. No test
  reproduces that.

### Time limits of reads from a remote

Since 0.8.22 a read from a remote that stops answering ends with an error
that says so, instead of holding the command. The limit belongs to the
helper that makes the read, one per operation: no caller chooses it or
lifts it, and there is no switch.

- **A ref listing has a total limit of 60 seconds** (`LISTING_LIMIT`,
  `Bound::Total`): `remote_refs`, `remote_refs_bytes`,
  `remote_refs_with_shared`, `remote_heads`, `remote_default_branch` and
  `remote_branch_oid`. A listing is one request and one answer the size of
  the remote's list of refs, so a minute without its end is a remote that
  does not answer, not a large answer. `ref_rows` only parses a listing.
- **A fetch has a stall limit of 60 seconds** (`FETCH_QUIET_LIMIT`,
  `Bound::Quiet`): `fetch_branch`, `fetch_branch_objects`,
  `fetch_objects` and `fetch_mirror` are stopped once Git has written
  nothing for 60 seconds, however long they have run, so a large fetch
  that keeps receiving is never ended for its size; a total limit would
  end it. The fetch runs with `--progress` instead of `--quiet`, and with
  `fetch.unpackLimit` set to 1 for the command (`git -c`). With `--quiet`
  Git still passes on the remote's `remote:` lines while the remote counts
  and compresses, but prints no meter while it receives the pack. A pack
  of fewer objects than `fetch.unpackLimit` (100 unless configured) Git
  unpacks into loose objects, and then it reports nothing on a pipe until
  the pack is complete, however large its objects are, even with
  `--progress`; a pack it keeps as a pack it reports about once a second
  as it arrives. At 1 every pack is kept, as Git keeps a larger one
  anyway. `--keep` does the same where `git fetch` makes the fetch
  itself, but over http(s) with a protocol before version 2 the fetch is
  made by the `fetch-pack` of `git-remote-http`, which reads the setting
  and not the option (Git 2.54.0: over a path, and over http with
  protocol versions 0 and 2). What Git prints goes to a pipe, never to the
  terminal, and appears only in an error: each meter at its last state,
  without the lines that list the refs Git updated.
- **Stopping** sends `SIGTERM` to `git` and `SIGKILL` 2 seconds later if
  it is still there. The error, `Error::Stopped`, reads `git fetch was
  stopped after 60 s without progress: ` or `git ls-remote was stopped
  after 60 s without finishing: `, then what Git wrote to its error output
  (or `no diagnostic output`), then `The Git remote did not answer in
  time; retry when it can be reached.` A fetch stopped while its pack
  arrives has moved no ref and leaves at most a `tmp_pack_*` file, which
  `git gc` removes.
- **The classes stay apart.** A stopped read is neither a failed command
  nor an empty answer. It becomes "the remote could not be reached", the
  transient class, exactly where a failed command does: in a question of a
  cleanup run and in the listing that checks a retained archive
  destination. Everywhere else it ends the command with status 2, like any
  other failure of the remote. A locked ref of the local repository is
  still never transient.
- **What is repeated** is what was repeated before:
  - the questions of a cleanup run (its ref listing, its fetch of the
    shared branch, its fetch of the archive claims) are asked up to three
    more times, and stderr says that the run is waiting once an answer
    takes more than 10 seconds; a remote that never answers holds a
    question for a little over 4 minutes;
  - the check of an archive reservation asks its listing up to three more
    times when it failed, was stopped or did not end (stopped and
    unfinished since 0.8.22) and returns the last failure as it is;
  - the listing that checks a retained archive destination and the fetch
    of the live branches and tags of a cleanup run are asked once;
  - every other read is made once, by a command the user runs and can run
    again: `refresh`, `plan`, `publish`, the `task` and `archive` commands,
    and the cleanup of merged branches after `refresh`, whose failure is a
    warning beside a successful refresh. A remote that never answers costs
    such a read a minute. `refresh`, `plan` and `publish` read before they
    change anything, and a stopped read leaves them unchanged.
- **The user's transport and credentials are unchanged.** The limits set
  no environment variable and no setting of the transport or of the
  credentials: `http.lowSpeedLimit` and `http.lowSpeedTime`,
  `core.sshCommand`, the ssh client's own timeouts, proxies and credential
  helpers apply as before, and one of them that ends the read sooner ends
  it as a failed command. The one setting a fetch overrides,
  `fetch.unpackLimit`, decides only how a fetched pack is stored.
- **What counts as silence.** A credential, passphrase or host-key prompt
  on the terminal writes nothing to the pipe and counts towards either
  limit, so an ssh agent, keychain or credential helper is recommended.
  Only `git` is stopped: an `ssh` it started may stay until its own
  timeout. A remote that computes for more than a minute without
  reporting progress, a proxy that holds an answer back until it is
  complete, and automatic maintenance that Git runs in the foreground
  after a fetch (`maintenance.autoDetach` or `gc.autoDetach` set to
  `false`) and that reports nothing for a minute are stopped like a remote
  that stalled; in the last case the fetch itself is done, and the next
  one finds nothing to bring. Because every fetched pack is kept, `git gc
  --auto` repacks all packs once more than `gc.autoPackLimit` (50) have
  gathered, about every 50 fetches that bring something, where loose
  objects were packed only every few thousand objects; by default that
  runs in the background.
- **Tests.** Every helper is stopped at its limit by a `git://` peer, an
  http and an https peer that accept and say nothing, and an `ssh` that
  says nothing
  (`git::network_tests::a_git_peer_that_says_nothing_is_stopped_at_the_limit`
  and its three neighbours); before its limit a read waits
  (`..::before_its_bound_a_silent_peer_is_waited_for_until_it_goes_away`);
  a fetch whose remote keeps sending runs well past a limit shorter than
  its transfer, over a path and over http with protocol version 0
  (`..::a_fetch_that_keeps_reporting_progress_runs_past_its_limit`,
  `..::a_fetch_over_http_that_keeps_reporting_progress_runs_past_its_limit`);
  a failed fetch leaves out the refs it updated and still shows a locked
  ref (`git::tests::a_failed_fetch_leaves_out_the_refs_it_updated`);
  a fetch stopped inside a pack leaves nothing Git misreads
  (`..::a_fetch_stopped_in_the_middle_of_a_pack_leaves_nothing_git_misreads`).
  The binary's `refresh`, `plan` and `publish` are stopped at the limit
  by a silent remote, change nothing, and work against the remote
  afterwards (`*_is_stopped_at_the_limit_when_the_remote_falls_silent` in
  `tests/network_failures.rs`). The tests lower both limits through
  `WORKSPACE_MGR_TEST_GIT_NETWORK_LIMIT_MS`, which only a build with the
  `test-storage` feature reads and which can only lower them
  (`git::tests::production_build_ignores_git_network_limit_override`).

### What would reopen the question

In the library: an interrupt flag or a deadline in the connection and in
the ref listing, and a timeout or a flag in every blocking read, with the
`ssh` process ended and reaped; failure classes that do not come from
substrings of ssh's output, with the remote's message kept; no round trip
to the credential helpers after an ssh denial; `remote.<name>.uploadpack`,
pruning, `transfer.fsckObjects` and `fetch.fsckObjects`, the
`reference-transaction` hook, no `.keep` file when no ref is updated, and
temporary files that `git gc` sweeps or none; an HTTP client without C
code and without a second TLS stack that reads `http.proxy`,
`http.sslCAInfo`, `http.sslCert` and `http.sslKey`, `http.cookieFile`,
the `http.<url>.*` keys and the low-speed keys. Or in the requirements:
giving up http(s) and owning the ssh and `git://` transports.

The measurement is repeated like this. Build a small program on the
library version in question, with its network features, that makes each
listing and each fetch the helpers make and prints the outcome with its
error kind; run it and `git` with the same arguments, an empty home and no
system or global configuration, against servers on 127.0.0.1 with
ephemeral ports, and compare outcome, output and the repository
afterwards. The servers: a bare repository by path and by `file://`; `git
daemon`; `git http-backend` behind an HTTP server that can ask for a
password, speak TLS with a certificate made for the run and sit behind a
proxy; an unprivileged `sshd` with a temporary host key and key pair;
and a listener that can refuse, close, answer a page or garbage, cut an
answer after a number of bytes, or stay silent in each phase. The cases:
every fault once per transport; each configuration key named above set
and unset; every fetch form on a healthy remote, compared ref by ref,
with reflogs and the files left in `objects/pack`; an interrupt at a
dozen points of a slowed transfer; and an interrupt during a stall in
each phase, with a fixed time after which the program is given up on.
`cargo tree` and `cargo deny` on each feature set give the cost. The
listeners and stand-in programs of `src/git/network_faults.rs` cover the
faults that need no real server.

Not run: Linux; another Git version; a connection attempt that gets no
answer at all; a name lookup that hangs or fails; a real credential helper
(the keychain, the credential manager, `store`, `cache`); the ssh agent,
`~/.ssh/config`, `ProxyJump` and `ControlMaster`; a working proxy; client
certificates; a certificate that is not trusted, as opposed to a handshake
that fails. For each of them the decision means that `git` keeps doing
what it did.

### The migration, closed

The move to the library was made in stages. 0.8.17 answered local
read-only queries in the process: refs, ancestry, trees, file content at a
revision, object kinds and repository discovery. 0.8.18 added ref updates
and creations, loose object writes, object IDs, config reads and remote
URLs. 0.8.19 added the comparison of two trees and the replay of a
branch's history. 0.8.20 moved the ignore rule that decides a path into
the process and gave every operation one implementation, with no fallback
to `git` and no setting that chooses. This last stage is a decision without
a release of its own. 0.8.23 read the index and the list of checkouts in
the process. 0.8.25 added commits, identities, ref listings and deletions
and the sizes of objects on disk; 0.8.26 the writes of an index, the
comparisons of an index with a tree and attributes; 0.8.27 the work tree:
its walk, `status`, staging, filters, writing files out and linked
checkouts; 0.8.28 the walks of `git log --all` with Git's simplification
and the comparison with rename detection, and a handler that removes the
library's lock files and the program's temporary files on a termination
signal; 0.8.29 the writing out of a big blob that nothing converts as it
is read, as Git streams it. With `git` still, by decision: pushes and every read from a
remote; Git's version, which they check before they run and `setup` and
`doctor` check as well; and the packed size of a publication, which
estimates what a push stores (see
[Helpers that run `git`](#helpers-that-run-git)). Every other Git
operation is done in the process.

## Update observation boundary

Update discovery is advisory and user-scoped, not repository configuration.
Arguments are parsed before update discovery. Help, argument errors and offline
`task list`, `task path` and `task show` skip the update cache and network check.
Other invocations, including explicit `--version`, read a small cache in the
user's cache directory. A successful crates.io result is reused for six hours
and a failed attempt for one hour. Refresh uses a nonblocking process lock, a 750 ms
request deadline, a 1 MiB response limit, and an atomic cache replacement. Lock
contention, unavailable cache storage, malformed responses, and all network
failures are ignored.

The cache records only timestamps and the newest non-yanked stable and overall
versions. Stable installations compare against the stable entry; prerelease
installations compare against the overall entry using semantic-version
precedence. A newer candidate emits one stderr line per invocation. The update
checker never writes stdout, changes the requested command's status, downloads
an executable, mutates a repository, or changes product policy.

An explicit storage choice is recorded beside its path as workspace-mgr-owned
metadata. This makes the choice reviewable and keeps independently active task
scopes from contending on one central placement file. Users must not edit these
sidecars or the generated S3 metadata directly.

A directory choice is one recursive placement boundary. Descendants inherit
the explicit or published directory placement, and nested boundaries are
rejected so one path never has competing owners. Status enumeration reports a
directory boundary once while still listing ordinary Git files elsewhere in the
scope.

## Placement lifecycle

Content has one placement: Git, S3, or explicit local-only state.

- Git represents collaboration/control-plane history; S3 represents
  artifact/data-plane object history. An explicit choice and reason carry the
  semantic decision, while size is only the fallback for unclassified new
  files.
- `storage status` explains the effective target, boundary, basis, payload
  metrics, semantic reason, and warnings.
- `storage set` records an explicit local choice.
- `storage reset` removes that choice and reapplies automatic policy.
- `move` preserves placement while changing a path.
- `storage hydrate` reads exact S3 content into the working tree.
- `untrack` records `target = "local"` in the existing placement sidecar and
  maintains a literal anchored rule in the parent `.gitignore`. It removes S3
  pointers while preserving the payload. The sidecar is the durable intent;
  ignore rules alone cannot remove already tracked Git files.
- An S3 boundary must stay addressable by the storage engine, which reads a
  backslash as a separator although the repository keeps it as an ordinary
  name character. Automatic and explicit S3 placement refuse such a path
  before any metadata is written, and every command that would address
  metadata an earlier release left at one refuses with a rename hint, so the
  engine never holds metadata it cannot be commanded to address again.

Local boundaries are excluded from automatic placement and explicitly removed
from every private publication index. Only their sidecars and ignore rules are
published. S3 cleanup reuses the reference-protected purge transaction.
`refresh` reads incoming and pending local placement to keep payload bytes
through merged Git deletions, without requiring retired S3 data to be fetched.
An explicit `storage set --to git|s3` resumes tracking and removes only the
managed ignore rule; reset does not implicitly resume tracking.

These commands do not publish. Automatic policy is evaluated during `plan` and
`publish`; existing published content is not silently moved because its size
changed. An automatic candidate below 1 MiB uses Git without routine warning;
1–10 MiB uses Git with semantic-review feedback; above 10 MiB uses S3. Explicit
S3 below 1 MiB remains valid but reports an efficiency warning based on the
aggregate materialized boundary size.

## Scoped publication

`archive` is a separate transition for completed deliverable tasks. It checks
merged GitHub pull-request evidence against the fetched shared branch, retains
task identity, and prepares a date-grouped directory with an immutable source
inventory in `.workspace-mgr-archive.json`. It requires an explicitly requested
infrastructure task and both source and destination scopes. The default layout
is `{year}/{month}` from the original task timestamp; active tasks stay at the
top level. No merge or synchronization hook invokes it automatically.

Publication measures the full inventory before copying any S3 version. The
transport copies all payload versions and recreates delete markers, including
objects absent from current storage manifests, with a durable private retry journal.
It preserves literal S3 keys and records original timestamps plus the new exact
VersionIds and ETags. Storage file and directory entries are rewritten without
changing their content hashes. The complete receipt remains in Git even when
large; it is storage control metadata and may not be untracked or placed in S3.
An identical canonical receipt under the remote's
`.workspace-mgr/archive/<source-prefix-sha256>.json` makes old Git revisions
addressable independently of their checked-out files. Historical hydration
follows bounded mappings only after an exact original version is missing,
preserving hash and size checks. Planned local pointers can read their original
exact versions before publication.

Archive completion uses supported current task identity and current associated
PR state. Saved review branch metadata is a lookup hint, never replayed content
proof. Historical configuration, directory-tree transitions, commit-to-PR
coverage, full-history availability and branch-tip ancestry do not determine
eligibility. `task upgrade` locally preserves compatible current metadata rather
than creating a new historical checkpoint. `task adopt` verifies the supplied
live PR control association without inspecting ordinary payload trees or dirty
content.

Archive and task rename move ordinary directory contents unchanged. They do not
parse Git worktree pointers or administration, inspect environment launchers,
follow ordinary links, scan script paths, or repair runtime dependencies. Nested
Git remains governed by shared-ignore and no-outer-tracking control rules.
Zero-byte `.git` cache markers remain ordinary payloads. New relocation plans
contain no runtime rewrite references. Old attempt journals retain their saved
reference snapshots for backward-compatible cancellation.

Before a local archive move, `.workspace-mgr/local/archive-attempts/` saves
original tool-mutated metadata, modes, directory relocation facts, owner refs,
and retirement records. Older journals may also hold saved Git rewrite
snapshots, which remain readable for lossless cancellation. It records generated publication commits before
their ref update and verified pushes before cleanup. `archive --cancel` restores
only an unpublished attempt, preserving whole local directories by rename.
Cancel phases and generated undo commits are durable, so interruption can be
resumed without losing other infrastructure work. Before local restoration,
cancel verifies the original source history, withdraws only the attempt's exact
registry versions, deletes owned copies and markers by exact version ID, and
aborts owned unfinished uploads. A full scan must prove remote cleanup and
record it durably before local restoration. Cancel restores local directories,
metadata, refs and retirement state and removes empty generated parents, then
releases both exact ownership claims before marking the attempt cancelled.
Foreign history blocks initial remote cleanup and stays intact. A retry after
durable remote cleanup finishes local undo without touching later foreign writes
or another owner's claims; completed retries do not recheck original source
generations that a newer archive may have retired.

The configured Git remote first reserves source copying with a control tag under
`refs/tags/workspace-mgr/archive-copy/`. Its immutable descriptor binds the
normalized planned receipt and the private copy journal's attempt nonce before
any destination history is written. It coordinates canonical publication with
a separate tag under `refs/tags/workspace-mgr/archive-registry/`. Its immutable blob
binds the complete copied receipt and transaction. Compare-and-create chooses
the owner; exact remote object ID checks fence mutations. Bindings have no
expiration or takeover. Cancellation releases only its exact copy reservation
and canonical binding after remote cleanup and local restoration. Canonical mappings for completed
archives remain available to historical readers.

Conditional registry Put remains the default. For B2's official endpoints, a
separate writer suppresses SDK flexible checksum headers and writes Content-MD5.
An explicit provider not-implemented/not-supported response permits an
unconditional retry only with the verified Git binding for that exact receipt.
Fresh reads enumerate and compare every registry version, rejecting conflicts
or delete markers. This retains concurrency protection without retaining a
second payload history at the original task path.

Source deletion requires the exact copied receipt on the configured shared
branch. Before that merge, a live branch or tag containing the original task
tree protects the whole source prefix, including trees from before manifest
adoption. After merge, old mapped generations hydrate through the registry, so
historical tags remain while their source bytes can retire. Actual newer
referenced generations without mappings remain protected. Cleanup deletes
only verified mapped versions and completes only when a full scan finds the
original prefix empty of both payload versions and delete markers. Protected
history reports `cleanup_pending`; unmapped concurrent additions report
`blocked_unmapped` and remain in the durable retry queue. Neither is terminal
completion, even when Git publication or synchronization succeeded. A typed
copied-receipt prefix intent persists even when its original inventory is
empty; only a published-receipt scan confirming no versions or markers clears
that intent. Historical revisions use workspace-mgr hydration to interpret the
canonical archive mappings after
their original versions have been retired.

Refresh cleans up to eight unrelated source prefixes at once and checkpoints
the private queue after each confirmed group, under one lock and in the order
groups finish. Related prefixes, one inside another or one archived onward
from another's destination, are never in flight together. A failed group
changes nothing, stays queued and does not stop unrelated groups; cleanup
stops starting groups only after eight in a row could not reach the storage
provider or the Git remote, or when a checkpoint cannot be saved. Cleanup
never creates an archive registry binding: a published archive whose Git
binding is missing on the remote is refused. The report's `deleted` holds only
versions the provider deleted in that run and `already_absent` the queued
versions that were already gone.

A confirmed empty scan is remembered per receipt in the private
`.workspace-mgr/local/s3-purge-clean.json`, keyed by the SHA-256 of the
canonical receipt body with the time of the scan. For seven days refresh does
not queue an unchanged receipt again; a changed receipt, an older entry, a
ledger of another schema or a missing file all lead to the full scan. The
ledger is separate from the purge queue, can only skip a verification, and
never authorizes a deletion.

Private purge queues and copy journals use schema 2, fencing the released
0.6.0 reader's schema-1 deletion/resume path. New clients read old schema 1
journals for preview, then durably persist schema 2 before any copy,
registry mutation, source deletion or remote cancellation. Restoring an old
purge snapshot through cancel also writes schema 2. Public receipt/registry
contexts normalize to schema 1 so immutable receipt bindings and old data
formats remain stable. Any archive receipt in the publication index requires
workspace-mgr 0.8.10 independently of task schema or S3 inventory size, and the
managed repository declaration rises before uploads. Source and registry Git
bindings use deterministic parentless commits with one control JSON file; they
do not reference task trees or payload history. Exact legacy blob bindings remain
readable for retries and cancellation, without rewriting existing tags.
New S3 copy ownership keys use `wm-ac-` followed by the first 44 lowercase
hexadecimal characters of SHA256(transaction ID UTF-8 bytes), fitting
[B2's 50-byte file-info key limit](https://www.backblaze.com/docs/cloud-storage-add-file-information-with-the-native-api).
The full per-version ownership token remains the metadata
value. Recovery and cancellation recognize both compact and previous long keys;
source metadata, tags and properties remain intact, and a case-insensitive
source metadata collision with an ownership key is refused.

The executable, local storage engine, S3 transport, archive registry, and
history copy/cancel adapters are Rust. Native storage uses versioned JSON
manifests and typed Rust operations. Legacy DVC metadata is read only by the
migration and historical compatibility layer; no Python assets are executed. S3 requests use
native Signature Version 4 and explicit checksum/conditional headers. The
production path does not install or invoke Python or DVC.

`task rename` is a local identity-preserving transition. It moves an ordinary
task directory as one filesystem unit and atomically rewrites the lowest schema
that preserves its fields, including schema 4 completion evidence, or rewrites
only private metadata for infrastructure. Existing schema 1
manifests remain readable and are upgraded by rename. The immutable task ID
keeps private state and commit ownership stable, while the unchanged target
branch preserves the existing pull request. When a published deliverable path
differs from the current path, publication finds the prior manifest by stable
task ID, treats that old tree as a temporary cleanup scope, maps published
placement history to the new path, and removes the old tree in the same commit.
Version-aware S3 object IDs are path-bound. Local rename retains source bindings
and freezes a full-history receipt with `migration_kind: task-rename`. Publication
uses server-side copy, verifies destination versions and rewrites bindings;
new or changed active payloads then use normal reconciliation. The canonical
registry keeps historical source identities resolvable. Source retirement waits
for the complete copied receipt on the shared branch and retains protected or
unmapped history. Marked rename receipts require CLI 0.8.11.

For a task publication, the CLI:

1. resolves the task and explicitly authorized scopes;
2. fetches the configured base and target branches and refuses when the base
   tip requires a newer CLI;
3. verifies that an existing target branch belongs to the same task identity;
4. previews placement, refusing an existing or newly selected S3 boundary the
   storage engine cannot address, builds and validates a preview private index,
   resolves the rule source of every ignored path in the scopes in one batched
   pass, and acquires task and storage-boundary locks. The step-8 refusals,
   including a task manifest schema this build cannot declare, are decided on
   that preview, before the cloud-usage measurement and before any placement
   change or upload, because resolving them can change what the publication
   holds. The preview's S3 metadata does not yet show output changes that step
   6 commits, so for a task that documents nothing the documentation refusal
   asks the storage engine whether a boundary in the task gained or changed
   files, and recognizes canonical native metadata that only drops unchanged
   entries as retiring content; the legacy reader retains its line comparison;
5. measures the task's cloud usage from the preview tree and refuses a
   publication that would exceed the task's limit, unless it only removes
   content apart from at most 1 MiB (1048576 bytes) of new control-file
   content per publication, where metadata that only drops entries is free,
   before any local placement or upload. The placement record of a result kept
   local before it was ever published is the one input to the documentation
   refusal decided here rather than in step 4: it counts as content only when
   the task is within its limit, because while the task waits for the user's
   decision a record added to the cleanup would be growth this step refuses;
6. applies automatic placement, reconciles S3 metadata, judges the documentation
   refusal and re-measures S3 usage from the committed metadata, restoring that
   metadata if either refuses, then uploads all live in-scope objects and
   verifies them;
7. builds a private Git index from the target branch, or the base branch when no
   target exists;
8. stages only declared scopes, reconciles `minimum_cli_version` in that
   index with the task manifests it holds, and rejects gitlinks, symbolic links
   that escape the repository, invalid placement, whitespace errors, paths
   outside the scopes other than that reconciliation, a deliverable publication
   that adds or changes content inside its own task directory while that
   directory documents nothing, and scoped content that only an untracked
   ignore source hides;
9. re-measures Git usage from the final tree, then creates a commit with its
   task identity, scope, and scope-authorization trailers plus any
   requirement-change and cloud-usage approval trailers, updates the local
   target ref with compare-and-swap semantics, pushes an explicit refspec, and
   verifies the remote object ID;
10. permanently deletes all versions at obsolete S3 object paths, deferring
    paths still referenced by a current remote branch or tag.

Deliverable and infrastructure target refs remain unmounted. Publication uses
a private Git index and commit-tree to advance the task ref without switching
the shared checkout or resetting its index. The preview index of step 4, the
pre-flight index that step 6 checks before it reconciles metadata, the tree
that step 6 measures again and the index of steps 7 and 8 are staged the
same way from the same base, each leaving out the paths it must. When the
program wrote nothing into the work tree since the earlier one was staged
and the later one leaves out the same paths, the later is a copy of the
earlier, and what was checked or read from it (the changed paths, the
whitespace check, the requirement reconciliation, the tree and the ignored
entries) carries over. Every call of the storage engine counts as such a
write, even one that only reads, so a publication whose scopes hold storage
metadata stages each index afresh, as does one that places content or
rewrites a receipt. Without a write, a file that another process changes
after the preview was staged is published as the preview held it, and the
change stays in the work tree for a later publication; a large file that
appears after the preview was staged and before the placement of step 6 is
placed with the others, since that placement lists the work tree anew. A
`.workspace-mgr.toml` reconciled only for publication stays in the published
tree; it does not overwrite the shared checkout's file.

The Git commit is the publication point for the combined transaction. A later
Git error may leave an unreferenced S3 object version, but a published Git
revision must never reference missing S3 content. Publication never switches or
rewrites the shared checkout's working files.

The usage re-checks in steps 6 and 9 guard against content that changes while
publication runs, which a fresh staging takes in. A refusal there leaves local
placement and S3 metadata applied, like any other failure after placement. A
refusal in step 9 may also leave an unreferenced uploaded S3 version, which
counts as projected usage until a later publication succeeds. `plan` and
`publish --dry-run` stop after the preview and never run the re-checks; `plan`
reports the measurement without refusing, while `publish --dry-run` refuses
where step 5 would.

## Cloud-usage measurement

Usage is measured per task from the fetched base tip, the fetched task tip when
one exists, and the projected tree. Published usage describes the task tip;
projected usage adds this publication.

- Git: published objects are those reachable from the task tip but not from the
  base tip or its tree. The delta is the projected tree's objects that are in
  neither the task tip's tree nor the base, so content a merged base already
  holds is not charged again. Sizes are uncompressed object sizes; a Git LFS
  pointer blob adds the size of the object it references. When either total
  exceeds the limit, both object sets are packed with fixed single-threaded
  settings and the packed byte counts replace the uncompressed Git figures,
  and Git contributors use each object's compressed size in the local object
  store instead of its uncompressed size. The published pack size is cached per
  task tip and base tip.
- S3 on a version-aware bucket: the task's commits since the base branch are
  replayed in order over its storage metadata. Each recorded object version is
  counted at its object path. A path that a commit removes from every metadata
  file is retired with all its versions, matching the purge after publication;
  a path that moves between metadata files in the same commit stays live. The
  projection applies this publication's metadata changes, including the
  worktree metadata, as one such change, then adds pending uploads: new
  automatic S3 placements, metadata without a recorded version, and outputs the
  storage engine reports as changed, sized from the worktree with symlinked
  files counted by their targets. Recorded versions that the published history
  does not contain, such as uploads left by a publication that failed before
  its Git push, also count.
- The filesystem adapter used by isolated tests is content-addressed and never
  purged, so each distinct file digest counts once. A directory recorded only
  by its aggregate is resolved to its files through its manifest in the local
  storage cache or the filesystem remote, and each file is sized by its stored
  object. At the gate, each added or modified file beneath such a directory is
  charged its worktree size; the check before upload and the replayed history
  charge the digests the new manifest adds. New content, including same-size
  and shrinking rewrites, is therefore charged the same at every check, and a
  deletion adds nothing. A directory version whose manifest or objects are not
  available locally is charged whole.
- Names in storage metadata and in the storage engine's status only label the
  accounting and are kept as the storage engine wrote them, with `/` as the only
  separator: a backslash is an ordinary name character on Linux and macOS. No
  published metadata can make a measurement fail.

A publication is cleanup-only when it uploads nothing to S3 and, apart from
deletions, changes only workspace-mgr control files (task manifests, placement
records, storage metadata, `.gitignore` files, and the root
`.workspace-mgr.toml`) with at most 1 MiB (1048576 bytes) of new control-file
content. Each added or changed control
file that the remote does not hold yet is charged its full new size, because a
rewrite stores its new content whatever its size. A canonical native directory
manifest that only removes entries is free when every retained entry preserves
its path, checksum, physical size and exact version binding. Legacy metadata
whose object identities are a subset of the identities it replaces is charged
only for the lines it does not share with that version.
Each added control file is also charged its path plus 28 bytes, an upper bound
on the Git tree entries it adds, so new directory names cannot carry content.

Contributors are aggregated per path. Measurement reads Git objects, local
storage metadata, and one local status pass from the storage engine; it does
not list or read S3 objects. Parsed metadata is cached per immutable Git blob.
Native directory entries are inline in their manifests. Legacy directory
listings are read from the local storage cache and, for the filesystem test
remote, from the remote directory itself.

## Private storage adapter

The storage adapter is built into the Rust executable. S3 remotes require
exact object-version metadata and existence checks. A filesystem remote is
compiled only by the `test-storage` feature for isolated tests and uses
remote-presence verification. Release builds reject it in the public S3 schema.

Versioned reads use a private adapter instead of the engine's generic fetch
path. It requires a complete file/version manifest, checks existing cache bytes
against the recorded content hash, and fetches missing bytes with exact-version
GETs. GET responses supply the version, full object length, and ETag checks;
downloaded bytes are hashed locally before cache insertion. Temporary downloads
stay on their destination cache filesystem and are removed on success or failure.
Cache writes and
directory-tree construction run on the owning thread. Checkout and local
conflict/content validation remain with the engine. A hydrate or refresh reuses
only the remote verification performed in that same operation; it never persists
a remote-existence receipt for a future command.

For cache hits and publication verification, groups of at least eight entries
under the same non-root parent prefix share at most two ListObjectVersions pages
of up to 1,000 results each. Matching uses both key and exact version ID, including
historical versions under a current delete marker. A page proves only the
versions it contains; unresolved entries fall back to exact HEAD requests,
including after a denied/unsupported listing or a non-advancing pagination
marker. Listing metadata does not prove object-read permission, which GET checks
for downloads. Both listing groups and individual HEAD/GET requests use bounded
concurrency of sixteen, with at most sixteen submitted futures at once. This
limits historical traversal without weakening recorded version/size/ETag or
downloaded-content checks. The immutable version manifest and the local content
hash remain separate from ETags, which are not assumed to be content MD5s.

Moving an S3 boundary clears path-bound cloud metadata before upload so the new
object path receives and records its own version ID. After Git publication,
every version at the old object path is permanently deleted unless protected by
a current remote branch or tag. This deliberately makes older Git revisions
that used the removed path non-hydratable.

## Shared-checkout refresh

`refresh` requires the configured shared branch and a clean shared Git index. It
first refuses an incoming revision whose `minimum_cli_version` this CLI does
not meet, then verifies a fast-forward, detects incoming boundaries the storage
engine cannot address, prefetches incoming S3 revisions, compare-and-swap
updates the local branch ref, resets the index, materializes ordinary Git paths
whose prior working state was clean or absent, and hydrates stored content.
Existing working-tree overlays are preserved. A failure after the ref update
rolls back the ref, index, ordinary files, metadata, and outputs created by the
refresh.

Merged-branch cleanup follows successful materialization and storage
verification, and also runs when synchronization finds the shared branch
already current. Dry-run only reports the deletion plan. The cleanup checks
same-repository GitHub pull requests through `gh`: the merged revision must be
reachable from the fetched base, and the immutable pull-request head must
match every live local and configured-remote head. This proves squash merges
without treating Git ancestry of the original head as proof or discarding new
local commits. Open, resumed, ambiguous, fork, and other-base refs are retained.
Configured base, current, default and protected branches are excluded. Any
branch checked out in a legacy or custom worktree is retained. Cleanup never
detaches a worktree or removes its directory or files.

Remote deletions use an exact head lease, and local deletions compare and swap
the expected ref. The `branch_cleanup` report separates planned and deleted
refs, skipped branches, errors, warnings, and unavailable GitHub evidence.
Cleanup errors do not roll back a successful refresh transaction. It removes
branch refs only; task directories and retained S3 payloads remain. A normal
pending purge retry can delete previously queued S3 paths after a removed ref
releases their last live protection. Completed-directory archive remains an
explicit user-requested infrastructure operation.

The requirement check precedes detection, so refresh never inspects incoming
storage metadata that only a newer release can read, and `--dry-run` refuses
where an applied refresh would. Detection precedes every change, including the
purge queue, so `--dry-run` reports the same condition an applied refresh does.
An unaddressable boundary is excluded from prefetch, checkout, verification,
and the unsafe-output scan. This preserves the existing path convention during
the native migration; older engines disagreed about literal backslashes. The
purge adapter still enumerates its metadata literally. Its metadata advances
with the branch, and refresh places no payload for it. A payload already held
there is compared with incoming metadata: an exact match is kept; different
bytes or a payload without accompanying metadata refuse refresh before any
change. Rollback restores the boundary from its metadata alone because refresh
never placed or removed its output. `move` is the supported recovery to a name
without backslashes.

A `move` whose source payload is not materialized fetches it through the source
metadata before any change and checks it out at the destination, because the
rename drops the recorded S3 version, which a version-aware remote needs to
locate the old object.
