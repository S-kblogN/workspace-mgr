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

Git is reached in two ways: local read-only queries, and local writes that
need no index and no work tree, are done inside the process by the `gix`
library when it is sure of the result, and everything else runs the `git`
executable. The rules for the first are under
[Queries answered in the process](#queries-answered-in-the-process),
[Writes made in the process](#writes-made-in-the-process),
[Comparisons and walks made in the process](#comparisons-and-walks-made-in-the-process).
The one question about ignore rules that the library answers, and what it
leaves to `git`, is under
[Ignore rules resolved in the process](#ignore-rules-resolved-in-the-process).

- Git 2.36.0 or newer is required. The version is asked once per process,
  before the first Git command, and an older Git is refused with one error.
  2.36.0 is the release that has every option the commands use: `worktree list
  -z` and `checkout-index --ignore-skip-worktree-bits` came with it, and no
  option of a later release is used.
- Git runs with `LC_MESSAGES=C` and without `LC_ALL` and `LANGUAGE`; the
  character type of `LC_ALL` is kept as `LC_CTYPE`. The few decisions that read
  Git's wording (a locked ref, a ref Git skips with a warning, "not a git
  repository") therefore do not depend on the user's language.
- Git runs without the four `GIT_*_PATHSPECS` variables. Every pathspec is
  passed with explicit magic, mostly `:(literal)`, and a mode inherited from
  the caller would change what it matches.
- Local read-only queries are functions of `GitRepo` in `src/git.rs`: refs
  (`optional_oid`, `symbolic_target`, `refs_under`, `current_branch`), ancestry
  (`is_ancestor`, `merge_base`), paths at a revision (`tree_entry`,
  `tree_entries`, `list_tree`, `file_bytes_at`, `file_text_at`), objects
  (`has_commit`, `object_types`, `object_sizes`, `peel`, `read_blobs`), and
  repository discovery and the worktree listing. Their signatures carry no Git
  argument lists and no raw output, so their bodies can be replaced without
  touching callers. Tree comparisons and history walks are functions of
  `GitRepo` too (`changed_paths`, `tree_changes`, `new_objects`,
  `history_changes`, and the five that always run `git`), and so are the
  questions about ignore rules and attributes (`ignore_rules`,
  `shadow_ignore_rules`, `shadow_ignored`, `ignores_unindexed`,
  `ignores_untracked`, `filter_attribute`). A test scans the other source
  files for raw query commands, `diff-tree`, `rev-list`, `log`, `show`,
  `check-ignore` and `check-attr` among them, and fails when one appears;
  the one exception (a read of a private index) is pinned to its call.
- Each query has three outcomes: a value, absent (or "no"), and an error. A
  Git failure, a ref Git cannot read, or a revision that is not a tree is an
  error and is never read as absent, because several of these answers decide
  whether S3 data may be deleted. Tests run each function and the Git command
  it stands for on the same temporary repository and require equal answers,
  including the absent and error cases.
- Ref updates, loose object writes, object IDs, config reads and remote
  URLs are functions of `GitRepo` as well (`update_ref`, `write_blob`,
  `hash_object`, `config_read`, `remote_urls`). Ref deletions, commits, index
  and work-tree operations, and network operations (`fetch`, `push`,
  `ls-remote`) call Git with their argument lists as before.

### Queries answered in the process

The `gix` library (pinned to one exact version, built without its network
features and without C code) is named only in `src/git/library.rs`. Each query
there has the `git` body next to it in `src/git.rs`, and a library body
returns either the value `git` would print or a doubt; on a doubt the `git`
body runs, so every error a user sees is still Git's.

The library answers:

- whether a branch or remote name is valid;
- the ID a full ref name or `HEAD` resolves to, the target of a symbolic ref,
  and the current branch;
- the kind of an object, blob content, and an object as stored (ignoring
  replace refs);
- tree entries at given paths, recursive tree listings without sizes, the
  content of a file at a revision, and the object or tree a revision finally
  names;
- whether one commit is an ancestor of another, and their merge base;
- the Git directory and common directory of a checkout, and whether a
  directory is the top level of one.

The library opens the repository for one query and drops it afterwards, as a
`git` process would. Nothing read from the repository is kept between
queries, so a ref, object or pack that a `git` process wrote in between is
seen, and a handle is never shared between threads. Within one query the
`packed-refs` file is read once for all the refs whose loose file was looked
for before that reading, and again for any ref looked for later: `git
pack-refs` writes the packed file before it removes a loose one, so in this
order a ref that exists is found.

`git` answers whenever the library has a doubt:

- A ref that does not exist, an object that is not stored and a revision that
  does not resolve are always `git`'s to report, with its error. The library
  says "no" only for what it has read in full: a path that a tree it read
  does not have, a ref that is not symbolic, a detached `HEAD`, a commit that
  is not an ancestor after a walk of verified commits.
- A revision is taken only as a full object ID, `HEAD` or a full `refs/...`
  name. Abbreviations and the rest of Git's revision syntax stay with `git`.
- An object answer is given only after Git's own checks were made: a loose
  object must be one whole stream that hashes to its ID, and every pack must
  match its index. Ref files, `packed-refs`, trees, commits and tags must be
  in the form Git writes. Anything else is a doubt.
- A repository with a multi-pack index, an object above 512 MiB, a tree
  deeper than 256 levels, an ancestry walk that reads more than 512 commits
  and a pair of commits with several best common ancestors are left to `git`.
- A tree listing with sizes and the kind of an object above 1 MiB are left to
  `git`, which reads the header of an object where the library would read and
  hash all of it.

These cases use `git` for every query that reads the repository. Name
validation opens no repository and is answered in the process whatever the
environment and the repository are:

- A `GIT_` environment variable that is not on a short list of variables
  known to change no read (`GIT_TRACE*`, author and committer identity,
  `GIT_SSH*`, `GIT_ASKPASS`, `GIT_TERMINAL_PROMPT` and the like). The library
  reads no environment variable, so `GIT_DIR`, `GIT_WORK_TREE`,
  `GIT_COMMON_DIR`, `GIT_OBJECT_DIRECTORY`,
  `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_NAMESPACE`,
  `GIT_CEILING_DIRECTORIES`, every `GIT_CONFIG_*` and any `GIT_` name nobody
  thought of send the query to `git`.
- A bare repository, and a root that is a subdirectory of a checkout or lies
  inside a Git directory.
- A root whose path is not UTF-8: `git` is given the root as text.
- `extensions.refStorage = reftable`, a `reftable` directory, a repository
  format version above 1 and any extension other than `objectFormat`, `noop`
  and `preciousObjects`. `extensions.worktreeConfig` is among them: its second
  config file can call a checkout bare or move its work tree.
- Replace refs, except for the read that ignores them by definition. They
  are looked for in Git's order, loose files before `packed-refs`, and the
  library's own replacement list is not used.
- An `info/grafts` file. A shallow repository for ancestry, and for every
  query a `shallow` file that is not a list of full object IDs, one a line.
- An alternate object store that has alternates of its own. Git follows such
  a chain through a few stores only; one level is read alike.
- `core.maxTreeDepth` in the repository's own config file, and
  `core.hooksPath` there without a value.
- A configuration Git refuses to start with; see below.
- A promisor remote (a partial clone), because Git would fetch a missing
  object.
- An `include` or `includeIf` section in the repository's own config file.
- A repository or `.git` file that the current user does not own, and a
  `core.worktree` that points elsewhere.
- `WORKSPACE_MGR_GIT_BACKEND=git`, the user's way out when a read differs
  from what `git` prints; see [Platform support](platform-support.md).

These stay on `git` by design: ref listings (`refs_under`: the library takes
its `packed-refs` snapshot before it walks the loose refs, so a ref packed in
between could be missing from a listing that protects S3 data), the worktree
listing, on-disk object sizes, everything that touches the index or the work
tree, every network operation, and the writes listed under
[Writes made in the process](#writes-made-in-the-process).

The library reads the repository's config file only, and never the user's,
the system's or the installation's Git config. The keys there that could
change a read (`core.useReplaceRefs`, `core.precomposeUnicode`,
`safe.directory`, `safe.bareRepository`) are covered by the rules above.
Values that a write or a config read needs from those files come from `git`
itself; see [Git's configuration](#gits-configuration).

Git reads its whole configuration before every command and refuses to run
with a value it cannot read (`core.filemode = maybe`, a `user.name` without a
value, a file it cannot parse), in whichever file the value is. The library
reads few of those keys. So before an answer of the library leaves, `git` is
asked whether it starts in that repository: `git rev-parse --verify -q
<empty tree>^{tree}`, which reads the configuration and no object of the
repository. If it fails, the query goes to `git` and the user sees Git's
error. A success is remembered for the process and asked again when one of
these files has changed (size, times, inode): the repository's `config` and
`config.worktree`, `~/.gitconfig`, `$XDG_CONFIG_HOME/git/config` (or
`~/.config/git/config`) and `/etc/gitconfig`. A command therefore starts one
extra `git` process per repository, and a second one when it needs Git's
configuration (below); the library itself starts none.

Differences that are known and left:

- Name validation does not ask. With a user or system config file Git cannot
  parse, `git check-ref-format` fails and the in-process check still answers.
  A command that also reads the repository or runs `git`, which nearly every
  command does, fails there as before.
- `core.maxTreeDepth` set only in the user's or the system's config is not
  seen: the library lists a tree up to 256 levels deep that such a Git would
  refuse.
- A value Git refuses only inside one command, not at its start, is seen only
  if it is among those probed for this release. `core.hooksPath` without a
  value is the one found, and it is handled when it is in the repository's
  own file, not when it is in the user's.
- A config file that changes during one command in a place not listed above
  (an included file, a system file elsewhere) is not asked about again.

`WORKSPACE_MGR_GIT_BACKEND=git` gives Git's answer in each of these cases.

Comparison tests in `src/git/backend_tests.rs` run every query through both
bodies on the same temporary repositories, in SHA-1 and SHA-256 and in every
repository shape above, and require equal results and the expected route.
Each test runs in a process of its own without `GIT_` variables, with
`TZ=UTC` and with a home directory made for it that holds no configuration,
so a variable set by `git bisect run` or a hook, the time zone of the
machine and the settings of whoever runs the tests decide nothing.

### Git's configuration

A config read, a remote URL, every write, and every comparison of trees or
walk of history need values that may be set in any of Git's config files:
the committer, `core.hooksPath`, `core.logAllRefUpdates`, `core.fsync`,
`url.<base>.insteadOf`, and for the comparisons and walks the keys listed
under [Comparisons and walks made in the process](#comparisons-and-walks-made-in-the-process). The library
does not work out which files Git reads. `git` is asked once, with `git config
--null --list --show-origin --show-scope`, and every such value is taken from
what it prints (`src/git/facts.rs`, which does not name `gix`). The answer is
kept for the process and asked for again when one of the files named above,
or a file the listing itself names, has changed. So a command that needs the
configuration starts one `git config` process, however many values it reads.

A listing with an `include.path` or `includeIf` key, an entry from the
command line or from `config.worktree`, and a listing the parser does not
take are a doubt for every helper that uses it. The doubt is kept like an
answer, until one of the files named above changes, so such a command also
starts one `git config --list` and then one `git` process for each value,
as 0.8.17 did. When the state of one of those files cannot be told (a
permission error on the way to it), nothing is kept and each call asks
again.

The time zone of a reflog entry is the system's, read by the `jiff` library
at the moment of the write. It is a doubt when `jiff` cannot determine it,
when `TZDIR` is set, and when `TZ` is anything but the name of a zone
(letters, digits, `/`, `_`, `-`, `+`, after an optional leading `:`): the C
library that `git` asks reads a rule written out in `TZ` differently from
`jiff` on some systems, and macOS ignores `TZDIR`.

From the listing the library answers:

- `git config --get`, `--bool` and `--path --get` for one key: the last
  entry, as Git prints it. A boolean that is not one of `true`, `yes`, `on`,
  `1`, `false`, `no`, `off`, `0` or empty, a path that is empty or starts
  with `~`, `:` or `%(` (Git expands `%(prefix)/`), and a value that is not
  UTF-8 are left to `git`. The two reads of `core.worktree` run `git`.
- `git remote get-url [--push] [--all]`, by Git's own rules for
  `url.<base>.insteadOf` and `pushInsteadOf` over the values as listed; a
  URL is never parsed. The result is part of a ref namespace (through its
  SHA-256), so these are left to `git`: a remote that is not set in the
  repository's own config file, a name outside `[A-Za-z0-9._/-]`, a file
  `remotes/<name>` or `branches/<name>` in the Git directory, a `url`,
  `pushurl` or rewrite rule that is missing, empty, not UTF-8 or holds a
  control byte, one prefix rewritten to two bases, and any `remote.*` or
  `branch.*` setting Git may refuse or warn about (a key without a value, an
  unreadable boolean, an unusual refspec).

### Writes made in the process

The library performs:

- the ID of a blob, and of the one tree and commit shape of an archive
  control object, without writing (`git hash-object --stdin`);
- the write of such an object as a loose object (`git hash-object -w
  --stdin`): absent, it is written to a temporary file, renamed, and read
  back; already loose in the repository's own store, it is read, compared,
  and its file times are set, as Git freshens it;
- the update or creation of a ref under `refs/heads/` or `refs/remotes/`
  with an expected old value, an expected absence, or neither (`git
  update-ref [-m <message>] <ref> <new> [<old>]`), with the reflog entries
  Git writes, including the one of `HEAD` when `HEAD` names the branch.

A write is decided before its first byte. Every check that can end in a doubt
runs before anything is written, and on a doubt `git` does the whole
operation, so each write is made by exactly one of the two. Once the library
has begun to write, `git` is not run for that operation: the result is
success or an error, and a ref update that fails inside its commit is
reported only after the ref was read again and does not hold the new value.
A failed compare-and-swap is never a success: an expectation that does not
hold is found before the locks and again under them, and is then `git`'s to
refuse in its own words. Every refusal a caller tells apart (a locked ref, a
mismatch, an existing ref, a hook) is therefore still Git's text.

The library locks a ref with the files Git uses (`<ref>.lock`, `HEAD.lock`,
`packed-refs.lock`), created exclusively, so a `git` process and the library
exclude each other. Git takes them in another order than the library, so the
library waits for none: a lock that is not free at once is a doubt, the locks
already taken are given up, and `git` does the update with its own waiting.
Under its locks the library reads `HEAD` and the ref a second time and
compares them with what it saw before.

`git` makes the write, whole, in these cases, besides the cases of
[Queries answered in the process](#queries-answered-in-the-process):

- A ref outside `refs/heads/` and `refs/remotes/`; an ID that is not a full
  lower-case one, or all zeros; an expected absence in a SHA-256 repository
  (the callers pass 40 zeros, which Git refuses there); a message Git would
  rewrite or refuse.
- A `reference-transaction` entry in the hooks directory, executable or not,
  a `core.hooksPath` that is not an absolute path, and any `hook.<name>.*`
  key in any config file: Git 2.54 and later runs hooks defined that way,
  and the library does not work out which event they are for.
- `core.logAllRefUpdates` set to anything but a true value in any file, any
  `core.fsync`, `core.fsyncMethod`, `core.fsyncObjectFiles`,
  `core.filesRefLockTimeout`, `core.packedRefsTimeout`,
  `core.bigFileThreshold` or `core.preferSymlinkRefs`, and
  `core.sharedRepository` set outside the repository's own file.
- A committer that is not given by `GIT_COMMITTER_NAME` and
  `GIT_COMMITTER_EMAIL` or by `committer.*` and `user.*` exactly as Git would
  write it, which excludes a name or email that begins or ends with white
  space of any kind (the library would trim a no-break or ideographic space
  that Git keeps); `GIT_COMMITTER_DATE`.
- A `packed-refs` file above 1 MiB (about 15,000 refs). The library reads
  the file in full, once before and once under the locks, where Git
  searches it in place; above that size Git is the faster one and holds the
  locks for less time.
- A new value that is not stored, or is not a commit under `refs/heads/`; a
  symbolic ref; `HEAD` reaching the ref through another symbolic ref; a ref
  that does not hold the expected value.
- Through `HEAD`: a ref that already holds the new value (Git notes it in
  the reflog of `HEAD`), and a reflog of `HEAD` or of the branch that does
  not exist yet, which includes the first commit of an unborn branch.
- A file or directory where the ref or its reflog would be, a packed ref
  above or below the name, any lock file in the way, and a `refs/heads` or
  `refs/remotes` directory that holds no other loose entry: the library
  would remove the empty directory with its lock where Git keeps it. The
  first update after `git gc` packed every ref is therefore Git's.
- An object that is in a pack or only in an alternate (Git freshens the
  pack), an existing loose file that does not hold the object, a store that
  cannot be written, a blob above 32 MiB, and any tree or commit that is not
  the archive control shape (Git checks those as `fsck` does).

These stay on `git` by design:

- `git update-ref -d`: the library rewrites `packed-refs` whole, removes
  `refs/heads` when it becomes empty, and orders the removal of reflog,
  packed and loose ref differently. The six deletions are undo and cleanup
  steps.
- `git commit-tree`: it needs Git's author and committer rules and failure
  texts, `i18n.commitEncoding` and Git's recoding of a message, and the ID
  feeds the push and the purge queue.
- `git hash-object` with filters, `git var`, `git remote`, the reads of
  `core.worktree`, and `git config --list` itself.
- Everything that touches the index or the work tree, and every network
  operation.

Tests in `src/git/backend_tests/` make each write once by `git` and once by
the library on two copies of one repository and require equal results and
equal repositories afterwards: refs, reflogs, `packed-refs`, `HEAD`, the
object set, file modes, and no lock or temporary file. Writers of both kinds
are also run against each other on one ref, and `tests/git_backends.rs` runs
whole commands under each backend.

The differences that are known and left are listed under
[Platform support](platform-support.md).

### Comparisons and walks made in the process

Four questions about trees and history have a library body:

- `changed_paths`: the paths that differ between two commits, sorted (`git
  diff --name-only --no-renames -z <old> <new> --`). A refresh asks it to
  decide what to materialize.
- `tree_changes`: the entries that differ between two trees, with modes, IDs
  and status letters in Git's order: all of them, those whose name ends in
  one of some suffixes, or those with one file name (`git diff-tree -r -z
  --no-renames <old> <new> [-- <pathspecs>]`). The cloud-usage measurement
  asks it three times.
- `history_changes`: what each commit of a branch beyond its base changed
  among the pointer files, oldest first (`git log --reverse --full-history
  --raw -z --no-renames --format=%H <tip> --not <base> -- <pathspecs>`). The
  cloud-usage measurement replays it.
- `new_objects`: the commits, trees and blobs reachable from some commits
  or trees and not from others, under the names Git lists them with (`git
  rev-list --objects <wanted> --not <known>`). The cloud-usage measurement
  asks it twice.

All four are answered by the library in a release. `new_objects` is slower
than `git` where a large tree is stored as loose files (see
[Performance](performance.md#measurements)); it gives the same list there,
and a query is the library's when it is shown equal to `git`, not when it
is shown faster. It was the last query with a library body that only the
tests ran.

The bodies do not use the library's own tree diff, revision walk, tree
editor or index code. Each of those differs from `git` in a way that shows
here: the diff visits entries in another order and with other modes, the
walk ignores an excluded commit that is missing, orders equal commit times
differently, and has no object listing and no path limiting. Each body is
instead a port of the rules in Git's own source that decide the output,
over trees and commits read by the readers of
[Queries answered in the process](#queries-answered-in-the-process), which
check every object before they use it:

- The comparison walks two trees in Git's entry order, in which a name
  sorts differently as a file and as a directory, and reads a subtree only
  where the IDs differ. A file that becomes a directory is a deletion and
  additions, a file that becomes a link or a submodule is a type change.
- The range walk is Git's `limit_list`: commits come off a queue ordered
  by commit date, and the walk goes on for a few commits after everything
  left is excluded. Git's answer is therefore not always the true
  difference: with commit dates that run backwards, `git rev-list <a> --not
  <b>` can list a commit that `<b>` reaches. The port lists the same
  commit, and tests hold a constructed case and the random ones where this
  happens.
- `history_changes` judges each commit against the parents that count, as
  Git's `--full-history` does with paths, and looks at merges a second time
  after the walk. A commit that changed none of the paths is left out, and
  a merge that stays is shown without records, as `git log --raw` shows it.
  Without paths every commit of the range is shown.
- `new_objects` lists commits, then the wanted trees, then the trees of
  the commits, each tree and blob once under the name it is first met
  with, and leaves out what the trees of the excluded side hold.

Each call is bounded, and a bound that is passed is a doubt before any
answer, never a shortened list: 512 commits read by one walk (506 shown at
most, because the walk reads past the range), 256 levels of trees, and
4,000 trees read by one listing. A walk has to come down from the base to
the tip when the tip is behind the base, so the 512 count the commits
between them as well. `history_changes` compares no tree before its walk
is over, so a range that is too long costs the commits read and no more.
`tree_changes` and `changed_paths` read 256 trees however they are stored;
past that a tree stored as a loose file sends the comparison to `git`,
which reads such files faster, and trees in packs are read on. A level
that alone holds more differing directories than the bound leaves is
handed over before the directories are read.

An empty answer is positive knowledge: both trees were read wherever their
IDs differ, and every commit the walk used was read. A missing object, an
unknown revision and every other failure are `git`'s to report. No answer
of these four authorizes a deletion, and every caller stops on an error.

`git` answers, besides the cases of
[Queries answered in the process](#queries-answered-in-the-process):

- By configuration, read from Git's listing and judged by section, so that
  a key nobody measured goes to `git`. For all four: `core.maxTreeDepth`,
  a `core.hooksPath` without a value in any file (Git dies on it), and
  `remote.<name>.promisor` or `partialclonefilter`. For the three that
  stand for `diff`, `diff-tree` and `log`: any key in the sections `diff`
  and `color`, except `color.ui` and `color.diff` with one of Git's switch
  words and `diff.tool` and `diff.guitool` with a value. For
  `tree_changes` also any key in `index`, which `git diff-tree` reads with
  the index. For `history_changes` also any key in `log`, `format`, `grep`
  and `mailmap`. A setting in the user's file sends only the helpers of
  that command to `git`.
- `tree_changes` when `git` has not made such a comparison in this process
  while the index file was in its present state. `git diff-tree` reads the
  index before it compares and fails on one it cannot read, and the library
  does not judge an index. So the first comparison of a process, and the
  first after the index changed, is `git`'s, and its success is the proof
  for the next ones; no extra process is started. A split index
  (`sharedindex.*`) and an index whose state cannot be told are never
  remembered.
- A submodule entry that moves, appears or disappears among the paths
  kept, in any comparison a body makes, shown or not: `submodule.<name>.ignore`
  in a configuration file or in `.gitmodules`, and `diff.ignoreSubmodules`,
  can hide it, and Git reads the index to find `.gitmodules`. A submodule
  that becomes a file, or the reverse, is shown by Git whatever is set and
  is answered.
- A revision that is not a full lower-case object ID (for the two
  comparisons, also a full ref name); a tag, tree or blob where a commit is
  meant; and, for the commands that run without `--`, a file or directory
  below the root of the checkout that has the name of a revision argument,
  where Git refuses the argument as ambiguous.
- A suffix or file name outside `[A-Za-z0-9._-]`, and the names `.` and
  `..`: Git's pathspec matching would decide.
- A `shallow` file, grafts and replace refs, for a walk.
- For a listing: an object named both as a directory and as a file, a
  listed file that is not stored as a blob, and nothing wanted.
- A tree or commit that is missing, damaged or not in the form Git writes.

These stay on `git` by design:

- The two `git diff --name-only` of an archive cancellation. Git detects
  renames there by default and does not print the source of one, the
  library's rename detection needs further crates and differed from Git's
  in measured cases, and the answer decides whether a branch ref is moved
  back or deleted. They run once per cancellation.
- `git log --all` in `doctor` and in the storage migration: the history of
  every ref, with Git's default simplification deciding the set, and in
  the migration an empty answer is the permissive one.
- `git show -s --format=%B` of a re-publication: Git's output encoding
  rules, one process.
- Every command that runs on a private index (`GIT_INDEX_FILE`):
  `read-tree`, `add -A`, `update-index`, `ls-files`, `diff --cached`,
  `status`, `write-tree`, `restore --staged`, `checkout-index`. The
  publication index is filled from the work tree by
  `git add -A` and then read by these commands, so it is not a function of
  tree objects, and the library's index writing is incomplete. The one
  flow that only combines trees (an archive cancellation) runs four
  processes once per cancellation and needs Git's pathspec matching and
  its "matched nothing" refusal. Nothing is written into an index by the
  library, and no index is read by it.
- Everything that touches the real index or the work tree, and every
  network operation, as before.

Tests in `src/git/backend_tests/` (`diffs.rs`, `listings.rs`, `ranges.rs`,
`histories.rs`, on the generator in `generated.rs`) ask each helper of both
bodies and require equal answers, order included, and the expected route,
in SHA-1 and SHA-256: on random trees and random histories with merges,
several roots and tied or random commit dates, loose, with a commit-graph
and after `git gc`; on constructed cases (criss-cross and octopus merges, a
parent named twice, clock skew, files and directories whose names are
prefixes of each other, mode and type changes, links, submodules, names
that are not UTF-8, missing and damaged objects, shallow and grafted
histories, replace refs, linked work trees); under every key of the
sections above; after `git` changed the repository in between; and from
eight threads beside a writer. `tests/git_backends.rs` runs plans,
publications and refreshes under each backend and counts the `diff-tree`,
`diff`, `rev-list` and `log` processes each starts.

The differences that are known and left are listed under
[Platform support](platform-support.md).

## Ignore rules resolved in the process

One question about ignore rules has a library body: `ignore_rules`, the rule
that decides each of some paths in the checkout itself, with the file that
holds it, its line and its text, the index left aside (`git check-ignore -v
-z --non-matching --no-index --stdin`). A plan and a publication ask it for
the content their scopes hide, to refuse content that only a rule outside
the publication hides. The check of nested repositories asks it for the
directories an ignore rule makes opaque and for the rule that hides each
nested repository. No answer authorizes a deletion, and every caller stops
on an error.

The library is asked first by default and answers wherever it is sure;
`git` answers each of the doubts listed below, and every other question
about ignore rules and attributes. The numbers are under
[Performance](performance.md#measurements).

The body does not use the library's own ignore stack, directory walk or
status. The stack differed from `git` in a fifth of the rows of 800 random
repositories, for reasons no check of the input can see: it matches the
root against the user's patterns, reports the deepest excluded parent where
`git` reports the outermost, and lets a negated rule of a parent decide for
its children. The body is instead Git's own walk, written over the
library's pattern lists and its `wildmatch`:

- The sources are read in the call, in Git's order, and dropped at its
  end, so a file edited between two calls is seen: the `.gitignore` of the
  root, then for each leading directory of a path its own `.gitignore`,
  `info/exclude` of the common directory, and the file `core.excludesFile`
  names, or `$XDG_CONFIG_HOME/git/ignore`, or `$HOME/.config/git/ignore`.
  `core.ignoreCase` and `core.excludesFile` come from Git's configuration
  listing, `HOME` and `XDG_CONFIG_HOME` from the environment at each call.
  A default built from them loses one leading `./` in its name, as Git
  prints it; a configured name is printed as it stands.
- Each leading directory of a path is asked first, as a directory, from
  the outside in. One that a rule excludes decides for everything below
  it, and no file below it is read; one that a negated rule matches does
  not. Then the path itself is asked, as a directory when it is one in the
  work tree and not a link.
- For one name the lists are asked deepest directory first, then
  `info/exclude`, then the user's file, and in a list the last matching
  line wins.
- The answer names the source as `git` spells it, the line counted over
  every line of the file, and the pattern as the line stands in the file
  after Git's trim of trailing spaces, not as the library normalises it.
  `None` for a path means that every source on its way was read in full or
  is absent and no line matched.

Every difference found between this walk and `git` is a shape of a pattern
file, of a query or of the repository, and each is a doubt before any
answer; a doubt at one path sends the whole call to `git`. The bytes of
every file read are scanned for: a NUL byte; a first byte that may belong
to a byte order mark other than UTF-8's; a carriage return at the end of
the file; a pattern that is empty or blank after Git's trim; a pattern
that starts with `\$`; asterisks in a run other than `**` between slashes
or the ends of the pattern, which Git reads differently from version 2.52
on; 64 asterisks or more in one pattern (the library's `wildmatch` gives
up 64 asterisks deep and takes the pattern for one that does not match,
and Git's has no such limit); a bracket and a colon that do not spell one of Git's twelve named
sets, or that follow a hyphen (inside a class the library goes on from
them in a way of its own, whatever the case); and, where
`core.ignoreCase` is true, a byte beyond ASCII in a pattern, a backslash
before an upper-case letter or at the end of the pattern, a named set,
and a class to which `git` and the library give different bytes. Where
Git holds a name, the end of a pattern after one asterisk, or the literal
start of an anchored pattern against a path, it folds with the C
library's table for the user's character type (`LC_ALL`, `LC_CTYPE` or
`LANG`, which this program passes on), and the library folds ASCII. On
macOS the table of a UTF-8 locale folds the bytes from 0xc0 on as the
letters of Latin-1: there `git` takes `a\xe9` for the pattern `a\xc9`,
and the UTF-8 name `㉀` (e3 89 80) for the pattern `/É*` (c3 89 `*`). The
table of a character set of one byte may bring such a byte to an ASCII
letter (0xdd is a capital of `i` in `tr_TR.ISO8859-9`), which no scan of
a pattern file can tell, so with `core.ignoreCase` true every call is
`git`'s unless the character type is the C locale or a UTF-8 one; in
those, on macOS, 54,102 pairs of an ASCII pattern and a path byte were
folded by `git` as ASCII folds them. Git folds the path and the literal text of
a pattern, holds the folded byte against the members of a class and
against an escaped byte as they are written, and tries a range once more
with the upper-case byte; the library folds both sides. An escaped
capital and a class with a capital alone (`\D`, `[D]`, `[!D]`) therefore
match nothing, or everything, for `git` only, and a range from one case
into the other (`[A-z]`, `[a-Z]`, `[X-b]`) holds other bytes for the two.
The scan reads each class as Git does, asks the library's own `wildmatch`
which bytes it lets stand for the class, and compares that with Git's
rule byte by byte: `[Dd]`, `[!Dd]`, `[A-Z]`, `[A-Ca-c]`, `[a-p]`,
`[0-9]`, and every escape of a byte that is no capital (`\#`, `\ `,
`\*`, `\a`) are one thing to both and are answered; a class that does
not end matches nothing for either. A path is `git`'s when it is
empty, starts with `/` or `:`, has an empty, `.` or `..` component, lies
beyond a symbolic link, cannot be examined, or makes 1,000 bytes with the
root. A source is `git`'s when a `.gitignore` is a symbolic link, not a
file, or replaced between the look and the read; when an exclude file is
not a file (Git dies); when a file is larger than 1 MiB or cannot be
read; when `core.excludesFile` is empty, has no value, or starts with `:`,
`%(` or `~` other than `~/`; when `HOME` is needed and unset, empty or not
text; and when a rule of `info/exclude` decides in a checkout whose `.git`
is a file, or a directory with a `commondir` file, where Git prints that
source under a name of its own. On a
platform other than Unix every call is `git`'s. The cases of
[Queries answered in the process](#queries-answered-in-the-process) apply
as well, among them a `GIT_` variable off the short list, an include in
the configuration, a bare repository and replace refs.

The root ignore file `workspace-mgr manage` writes holds `[Dd]esktop.ini`,
`[._]*.sw[a-p]`, `\#*\#` and `.\#*`, and that file is read for every
path. Where `core.ignoreCase` is true, as `git init` and `git clone` set
it on a file system that folds case (macOS by default), the first version
of the scan doubted every backslash and every class with a capital, so
every query of a managed repository there came back to `git`. The scan
now tells `[Dd]` from `[D]` and `\#` from `\D`, a test requires that the
whole generated file passes it under both values of `core.ignoreCase`,
and the library answers under these rules on both kinds of file system:
a plan or a publication over ignored content starts three processes
fewer than with `git` asked, the publication of an archive four, and a
rename or an archive over ignored directories two fewer and one `git
config --list` more. A query enters the default when it is shown equal to
`git` over what it answers, not when it is shown faster: `ignore_rules`
is among the queries the library answers by default. Linux was not
measured.

One answer of the library is known to differ from Git's and is kept: Git
2.54 prints `(null)` for the file of a rule, or dies on a signal, when
one call asks for a path 30 directories deep below one directory and then
for one 60 deep below another. Asked for each path alone it names the
file, and the library names it for both; a test holds the library to
that. A doubt would hand the question to the call that is wrong.

Known and recorded: the library reads each ignore file once
per question, where `git` reads the `.gitignore` of a directory again
whenever the paths of one question leave it and come back, so with a file
replaced in between Git's own answer can mix two contents and the
library's is that of one; the answers were compared with Git 2.54.0, and
a shape another version reads differently that nobody measured would
differ; `HOME` and `XDG_CONFIG_HOME` are read at each question, and
`core.ignoreCase` and `core.excludesFile` are as fresh as the watched
config files.

These have no library body and stay on `git` by design:

- The two questions about a directory that stands in for the work tree
  (`shadow_ignore_rules` before an archive or a rename moves nested
  repositories, `shadow_ignored` before files are untracked or tracked
  again): the stand-in has no `.git`, Git prints `info/exclude` there
  under an absolute name of its own, a relative `core.excludesFile` is
  resolved differently at the two sites, and each runs once per command.
- `git check-ignore --no-index <path>` of `manage` and of the storage
  import, the guard that the private state is ignored: one process, and
  the path goes through the argument list, which Git may rewrite.
- `git check-ignore --quiet -- <path>` of `doctor`: the only form that
  reads the real index (a tracked path is not reported, a path below a
  submodule entry is fatal, a `.gitignore` marked skip-worktree is read
  from the index). The library reads no index.
- `git check-attr -z filter -- <path>` and with it every question about
  attributes: Git reads the real index, falls back to the `.gitattributes`
  stored in it, and reads the attributes file of its installation; the
  library's attribute stack differed in 16 of 478 measured cases, would
  add about 0.5 MB and eight crates, and the call runs in no ordinary
  flow.
- Every command that applies ignore rules while it walks the work tree or
  fills an index: `status --ignored`, `status --ignored=matching`,
  `ls-files --others --ignored --exclude-standard --directory`, the
  listings of visible paths, `add -A`. Most of the processes that depend
  on ignore rules are these.

Tests in `src/git/backend_tests/` ask both bodies and require the same
`(source, line, pattern)` for every path and the expected route, in SHA-1
and SHA-256, each repository with `core.ignoreCase` and `core.excludesFile`
set in its own configuration: `ignores.rs` on constructed cases, one row
per doubt with the smallest file that needs it; `ignore_sources.rs` on
sources that are links, directories, unreadable, missing or too large, on
odd paths, on every shape of repository and, in child processes, under
`HOME` and `XDG_CONFIG_HOME` in each state; `ignores_generated.rs` on
16,000 generated patterns with 130,000 pattern and path pairs a run, on 200
random repositories, with every source edited between two calls, and from
eight threads beside a writer. A quarter of the patterns come from a
generator of the shapes folded case reads in two ways: classes with
letters of both cases, ranges that cross from one case into the other,
classes turned around, named sets whole and broken, and a backslash
before every punctuation mark of ASCII, letters of both cases and
digits, beside asterisks, question marks, `**` and plain text, each with
paths built from the bytes of its own classes. The same file asks the walk with the scan
switched off and requires that it then differs from `git`, so that the
generator cannot drift away from the shapes the scan exists for. The
callers are run under both backends in `src/transaction.rs` and
`src/nested_git.rs`, and `tests/git_backends.rs` counts the `git`
processes of a task's commands over hidden content by subcommand, with
`git`, with the library asked first and by default.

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
the shared checkout or resetting its index. A `.workspace-mgr.toml` reconciled
only for publication stays in the published tree; it does not overwrite the
shared checkout's file.

The Git commit is the publication point for the combined transaction. A later
Git error may leave an unreferenced S3 object version, but a published Git
revision must never reference missing S3 content. Publication never switches or
rewrites the shared checkout's working files.

The usage re-checks in steps 6 and 9 guard against content that changes while
publication runs. A refusal there leaves local placement and S3 metadata
applied, like any other failure after placement. A refusal in step 9 may also
leave an unreferenced uploaded S3 version, which counts as projected usage
until a later publication succeeds. `plan` and `publish --dry-run` stop after
the preview and never run the re-checks; `plan` reports the measurement without
refusing, while `publish --dry-run` refuses where step 5 would.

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
