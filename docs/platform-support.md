# Platform support

Release artifacts are built and tested natively on:

- Linux x86-64 and arm64;
- macOS on Apple Silicon.

Building from source requires Rust 1.99 or newer. Repository development, CI,
and release builds use Rust 1.99.0, pinned in `rust-toolchain.toml`.
The native installer and `workspace-mgr setup` require platform Git.
Every command that runs Git requires Git 2.36.0 or newer. Storage operations
run in the Rust
binary, including AWS Signature Version 4, exact-version reads, history copying,
registry publication, and cancellation. They require no Python or DVC install.

Local Git queries (refs, ancestry, trees, file content at a revision,
object kinds, repository directories, config values, remote URLs, the
differences between two trees, what the commits of a branch changed, and
the ignore rule that decides a path of the checkout) and local writes that
need no index and no work tree (ref updates and creations, loose object
writes) are done inside the process by the `gix` library. Everything else
runs the `git` executable, which is still required: network operations,
commits, the index and the work tree, worktree and ref listings, attributes
and filters. Each operation has one implementation; no setting or
environment variable moves an operation from one to the other, and an
operation done in the process never runs `git` instead. The variable
`WORKSPACE_MGR_GIT_BACKEND` of releases 0.8.17 to 0.8.19 is gone and is
ignored if set.

A repository the library cannot read as `git` reads it is refused with an
error that begins `unsupported Git setup:` and names the setup:

- refs stored in a reftable, or an extension the library does not know;
- `GIT_DIR`, `GIT_COMMON_DIR` or `GIT_WORK_TREE` that point elsewhere than
  the repository the command works in, and `GIT_OBJECT_DIRECTORY` or
  `GIT_ALTERNATE_OBJECT_DIRECTORIES`;
- a grafts file, for the operations that walk history;
- an object a partial clone has not fetched (fetch it with `git` first);
- a `reference-transaction` hook, for ref updates;
- a ref file that is a symbolic link to a name below `refs/`
  (`core.preferSymlinkRefs`);
- a remote defined only by a legacy `remotes/<name>` or `branches/<name>`
  file;
- a tree nested deeper than 128 directories;
- an ignore file the library would read otherwise than `git` (the file and
  the line are named), or, where `core.ignoreCase` is true, a locale whose
  character set is neither UTF-8 nor the one of the C locale;
- a configured path in the home of another user, below `%(prefix)/` or
  marked `:(optional)`, where it is read as a path (`core.excludesFile`
  among them), and, for ignore rules, `core.worktree` that names another
  work tree than the checkout;
- with a `git` older than 2.46, an empty URL of a remote.

A repository format version above 1 is not opened at all, and fails with
`cannot open the Git repository`.

Ref listings of a remote, fetches and pushes always run the `git`
executable, with the credentials and the transport configuration `git`
reads ([Network operations stay with git](architecture.md#network-operations-stay-with-git)).

The full list of what is done where, and of the known differences from
`git`, is under [Git access](architecture.md#git-access). The differences
that depend on the platform or on how a process ends:

- A process killed by a signal while it writes can leave a lock file
  (`<ref>.lock`, `HEAD.lock` or `packed-refs.lock` in the Git directory) or
  a temporary object file (`objects/.tmp*`). `git` removes its own files on
  `SIGINT` and `SIGTERM`. The window is under a millisecond per write. A
  ref or `HEAD` lock left behind makes the next update of that ref fail,
  and a `packed-refs.lock` left behind stops ref updates, `git pack-refs`
  and `git gc`; when no `git` and no `workspace-mgr` process is running in
  the repository, delete the lock file. A temporary object file is harmless
  and can be deleted the same way.
- While a ref is updated `packed-refs.lock` is held when a `packed-refs`
  file exists. A `git pack-refs`, `git gc` or ref deletion that runs at
  that moment waits for it (up to Git's `core.packedRefsTimeout`, one
  second by default).
- The compressed bytes of a loose object differ from those Git writes. The
  content, the ID and the file mode are equal, and Git reads the object.
- The time zone of a reflog entry is the one the `jiff` library reads from
  `TZ` and the system. It was equal to Git's for every named zone tested;
  a `TZ` that writes a rule out instead of naming a zone may be read
  differently from the C library.
- On a file system that folds case, `git init` and `git clone` set
  `core.ignoreCase` to true: macOS by default. There the ignore rules fold
  ASCII case on both sides throughout. Git does not fold an escaped
  capital letter (`\D`) or a capital that stands alone in a class (`[D]`,
  `[!D]`), and folds bytes beyond ASCII with the C library's table for the
  user's character type. `[Dd]`, `[A-Z]`, `[a-p]` and `\#` are read alike,
  as is every pattern in the root ignore file `workspace-mgr manage`
  writes. A name that is spelled the same in the pattern and on disk
  matches under both readings.

`workspace-mgr manage` converts legacy DVC metadata into versioned native JSON
manifests while retaining exact object versions and reusable cache bytes.
Fresh repositories create no DVC configuration or pointers.
Setup accepts the old `--runtime-dir` flag for installer compatibility but does
not create, inspect, replace, or remove that directory. A former Python runtime
may be removed separately after upgrading; the CLI does not alter it.

Python remains a development tool for isolated S3 fixture clients and release
automation. It is not packaged or invoked by
the production executable.

Intel macOS and Windows are not supported release targets. The source contains
portable path and symlink handling, but the end-to-end transaction suite does
not qualify artifacts for those platforms.

Operational commands produce concise YAML in human mode and stable JSON with
`--format json` or `WORKSPACE_MGR_FORMAT=json`. `instructions` produces Markdown
in human mode so a small `AGENTS.md` bootstrap can invoke it directly.
