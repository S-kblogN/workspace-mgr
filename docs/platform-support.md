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

Local read-only Git queries (refs, ancestry, trees, file content at a
revision, object kinds, repository directories, config values, remote URLs)
and local writes that need no index and no work tree (ref updates and
creations, loose object writes) are done inside the process by a Git library
where it is sure of the result; the `git` executable does the rest and is
still required. The environment variable `WORKSPACE_MGR_GIT_BACKEND` chooses
who does them:

- `auto`, empty or unset (the default): the library works where it can.
- `git`: every local read and every one of these writes runs the `git`
  executable, as releases up to 0.8.15 did.

Any other value is an error. Set `WORKSPACE_MGR_GIT_BACKEND=git` when a
command reads or writes something other than what `git` does for the same
repository: it lets you keep working, and the difference is a bug to report.
The cases in which the library stands back by itself are listed under
[Git access](architecture.md#queries-answered-in-the-process) and
[Writes made in the process](architecture.md#writes-made-in-the-process).

A write by the library leaves the repository as `git` leaves it, with these
known differences. `WORKSPACE_MGR_GIT_BACKEND=git` avoids each of them.

- A process killed by a signal while the library writes can leave a lock
  file (`<ref>.lock`, `HEAD.lock` or `packed-refs.lock` in the Git directory)
  or a temporary object file (`objects/.tmp*`). `git` removes its own files
  on `SIGINT` and `SIGTERM`. The window is under a millisecond per write. A
  ref or `HEAD` lock left behind makes the next update of that ref fail with
  Git's `Unable to create '...lock': File exists`, and a `packed-refs.lock`
  left behind stops `git pack-refs` and `git gc`; when no `git` and no
  `workspace-mgr` process is running in the repository, delete the lock
  file. A temporary object file is harmless and can be deleted the same way;
  `git gc` does not remove it.
- While the library updates a ref it holds `packed-refs.lock` when a
  `packed-refs` file exists. Git takes that lock only to delete or pack refs.
  A `git pack-refs`, `git gc` or ref deletion that runs at that moment waits
  for it (up to Git's `core.packedRefsTimeout`, one second by default)
  instead of going on at once.
- The compressed bytes of a loose object written by the library differ from
  those Git writes. The content, the ID and the file mode are equal, and Git
  reads the object. `core.compression` and `core.looseCompression` are
  followed only when set in the repository's own config file.
- A ref update that fails after its locks were taken (a reflog that cannot
  be written, a full disk) is reported as `fatal: update_ref failed for ref
  '<name>'` followed by the library's description, not Git's. The ref keeps
  its old value. The directories made for the lock are removed, where Git
  leaves its own.
- Config values and remote URLs are as fresh as the config files that are
  watched: the repository's `config` and `config.worktree`, `~/.gitconfig`,
  `$XDG_CONFIG_HOME/git/config`, `/etc/gitconfig`, and every file that Git's
  listing named. A change is seen through the file's size, times and inode.
  A config file Git reads that held no key when Git was asked, in another
  place than these, is not watched; this matters only within one command.
- The time zone of a reflog entry is the one the `jiff` library reads from
  `TZ` and the system. It was equal to Git's for every named zone tested. A
  zone it cannot determine, a `TZ` that writes a rule out instead of naming
  a zone, and any `TZDIR` are left to `git`: there the C library of macOS
  and `jiff` were found to differ.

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
