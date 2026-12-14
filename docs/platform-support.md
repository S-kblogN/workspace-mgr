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
revision, object kinds, repository directories, config values, remote URLs,
the differences between two trees and what the commits of a branch
changed) and local writes that need no index and no work tree (ref updates
and creations, loose object writes) are done inside the process by a Git
library where it is sure of the result; the `git` executable does the rest
and is still required. The environment variable `WORKSPACE_MGR_GIT_BACKEND`
chooses who does them:

- `auto`, empty or unset (the default): the library works where it can.
- `git`: every local read, every comparison and walk, and every one of
  these writes runs the `git` executable, as releases up to 0.8.15 did.

Any other value is an error. Set `WORKSPACE_MGR_GIT_BACKEND=git` when a
command reads or writes something other than what `git` does for the same
repository: it lets you keep working, and the difference is a bug to report.
The cases in which the library stands back by itself are listed under
[Git access](architecture.md#queries-answered-in-the-process),
[Writes made in the process](architecture.md#writes-made-in-the-process) and
[Comparisons and walks made in the process](architecture.md#comparisons-and-walks-made-in-the-process).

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

A comparison of trees or a walk of history by the library gives what `git`
prints, with these known differences, each avoided by
`WORKSPACE_MGR_GIT_BACKEND=git` as well:

- The commit-graph file is not read. A graph file that disagrees with the
  stored commits (a damaged file, or one left from other objects) changes
  what `git` walks, or makes it fail, and does not change the library's
  answer, which comes from the commits. This holds for `history_changes`
  as for the range walk. In tests of both with a damaged graph file `git`
  failed or answered differently in about one case in eight.
- A comparison of two trees is the library's only after `git` made one in
  the same process while the index file had its present size, times and
  inode. An index that became unreadable without any of these changing is
  not noticed; `git diff-tree` would fail on it.
- Which configuration keys send a comparison or a walk to `git` was
  measured with the keys Git 2.54.0 documents, each with several values
  and without a value, on a repository with an index file. The rule goes
  by section (`diff`, `color`, `log`, `format`, `grep`, `mailmap`, and
  `index` for `git diff-tree`), so a key of a later Git in those sections
  is covered; a key elsewhere that changes these commands would not be.
- `core.maxTreeDepth` sends these comparisons and walks to `git` wherever
  it is set. The tree reads of 0.8.17 (a tree entry, a listing, a file at
  a revision) follow it only from the repository's own config file: set in
  the user's file with a value below the depth of a path, `git` would
  refuse a tree the library reads.

Questions about ignore rules and attributes (`git check-ignore`, `git
check-attr`) are answered by the `git` executable, with one exception: the
rule that decides a path of the checkout itself is found by the library
under the default value of the variable, with the source, line and pattern
`git check-ignore -v` prints, and by `git` wherever the library is not
sure. Two of its doubts depend on the platform:

- On a file system that folds case, `git init` and `git clone` set
  `core.ignoreCase` to true: macOS by default. There `git` holds the
  folded path against the members of a class and against an escaped byte
  as they are written, and the library folds both sides. A pattern file
  with a backslash before an upper-case letter (`\D`), a named set
  (`[[:upper:]]`), or a class that holds other bytes for the two (`[D]`,
  `[!D]`, `[A-z]`) is left to `git` there; `[Dd]`, `[A-Z]`, `[a-p]` and
  `\#` are read alike and answered. The root ignore file `workspace-mgr
  manage` writes holds `[Dd]esktop.ini` and `\#*\#` and is answered by
  the library on both kinds of file system. A checkout that does not fold
  case (Linux by default) has none of these doubts; it was not measured.
- Where `core.ignoreCase` is true, `git` folds a name with the C
  library's table for the user's character type, and the library folds
  ASCII. In a UTF-8 locale macOS folds the bytes from 0xc0 on as Latin-1,
  so a pattern file with a byte beyond ASCII among its patterns (a name
  in Chinese, an accented letter) is left to `git` there; a comment may
  hold any byte, and so may a path. With a character type that is
  neither the C locale nor a UTF-8 one (`LC_ALL`, `LC_CTYPE` or `LANG`
  names `tr_TR.ISO8859-9`, `zh_CN.GBK` or a locale without a character
  set) every such question is left to `git`. The C library of Linux was
  not examined; a checkout there has `core.ignoreCase` false unless
  someone set it.

The body and what is known to differ from `git` are described under
[Ignore rules resolved in the process](architecture.md#ignore-rules-resolved-in-the-process).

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
