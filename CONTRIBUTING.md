# Contributing

Contributions are welcome through focused pull requests.

Before submitting a change, run:

```sh
cargo fmt --check
cargo deny check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
```

Tests that exercise managed storage must use a new temporary repository and
either the test-only filesystem adapter or the CI-owned versioned MinIO service.
They must not read user credentials, contact a real cloud remote, or depend on
deleting shared remote objects after the test.

Every Git helper of `GitRepo` (`src/git.rs`) has one implementation: it is
done in the process by the `gix` library (`src/git/library.rs`, the files
below `src/git/library/`, `src/git/facts.rs`) or it runs the `git`
executable, never both. Only the remote is a reason to run `git`: fetches,
ref listings of a remote and pushes. The rules:

- Do not add a second body, a setting, an environment variable or a list
  that chooses between the two, and do not run `git` from a helper that is
  done in the process when the library cannot answer. Where the library
  cannot give the right answer, return `library::unsupported(...)` with the
  name of the setup (the error begins `unsupported Git setup:`), or an
  ordinary error. A local helper that cannot be made right for ordinary
  repositories does not go back to `git` on its own: that is a decision
  for the maintainers, recorded in `docs/architecture.md` under "Helpers
  that run `git`", where the packed size of a publication waits for one.
- Functional equality with `git` is required for ordinary repositories;
  equal error texts are not. A difference that is left goes into "Known
  differences from `git`" in `docs/architecture.md`.
- `gix` is named only in `src/git/library.rs`, the files below
  `src/git/library/` and `src/git/facts.rs`, and a value from Git's
  configuration comes from `Facts`.
- No local work starts `git`. The integration tests in
  `tests/publication_performance.rs` and `tests/refresh_performance.rs`
  trace the `git` processes of `plan`, `publish`, `refresh` and the local
  commands and fail on any but `version`, `fetch`, `ls-remote` and
  `push`, and `git_runs_for_pushes_and_reads_from_a_remote_alone` in
  `src/git.rs` fails on a call of a repository's runners in production
  code that does not push.
- `git` may be run as an oracle in tests. A helper that is done in the
  process needs a test in `src/git/backend_tests/` that calls the production
  helper through `agree(repo, Expect::Same, ...)`, which compares its answer
  with the `git` commands of `backend_tests/oracle.rs`, on the repository
  shapes of the `Lab`, in SHA-1 and SHA-256. `Expect::Unsupported` and
  `Expect::Refused` are for the setups that are refused, and `Expect::Own`
  for a documented difference, where the test states the program's answer. A write is made once by the helper and once
  by `git` on two equal copies of a repository (`compare_written` and
  `agree_written` in `backend_tests/written.rs`), which have to be equal
  afterwards. Each refused setup has a test in
  `backend_tests/unsupported.rs`.
- A comparison test starts with `if !alone!() { return; }`: it then runs in
  a process of its own without `GIT_` variables, with `TZ=UTC` and with a
  home directory made for it. A test that writes into that home asserts
  that the file `.workspace-mgr-test-home` is there.

A publication keeps its work-tree listings while it runs
(`GitRepo::keep_listings`). Code on its way that writes into a work tree, a
file, an ignore rule or the shared index, holds a `git::WorkTreeWrite` for
as long as it writes; without one, a kept listing goes on naming what was
there before. A call of the storage engine announces itself in
`native_engine::execute`.

The system's Git config (`/etc/gitconfig`) cannot be hidden without a `GIT_`
variable, so these tests assume it sets nothing that changes how Git stores
or reads a repository (such as `safe.bareRepository`, `pack.indexVersion` or
`core.preferSymlinkRefs`).

A read from a Git remote (`ls-remote`, `fetch`) is a function of `GitRepo`
in `src/git.rs` that runs `git`; it has no library body, and the test that
scans the other source files fails on a raw `ls-remote` or `fetch` there.
The reasons are in `docs/architecture.md`, "Network operations stay with
git". Each of these functions sets its own time limit (a total one for a
listing, one without progress for a fetch); a unit test shortens both with
`git::set_network_limits`, and a test of the binary with
`WORKSPACE_MGR_TEST_GIT_NETWORK_LIMIT_MS`, which only a `test-storage` build
reads. A test of a network failure uses the listeners and stand-in programs
of `src/git/network_faults.rs`: they listen on 127.0.0.1 inside the test
process, the test runs in a process of its own with an empty home and
without a credential helper, proxy variables or an ssh agent, and it never
contacts a real remote or reads the user's credentials. A test that pins
behaviour nobody wants carries `known_hazard_` in its name.

## Information locality

Keep information at its point of use. Default `instructions` and explicit
`instructions all` contain the mental model, operation discovery and genuinely
session-wide constraints, rather than concatenating every operation's policy.
Put prerequisites, applicable rules and procedures in the relevant command help.
Put facts, conditional decisions and outcome-specific reminders in that
operation's execution report. A relocation-success reminder belongs only to a
successful relocation report, never to unconditional global instructions.

Detailed compatibility topics may remain available on demand. Moving a policy
out of global output is not authorization to weaken or remove it. Every change
must preserve the underlying policy and make its relevant command entrypoint
reachable. Repository-owned instructions stay user text: index the module in
global output, expose it through `instructions repository`, and retain hash
sensitivity to its current bytes.

Verify compact default/all output, operation-help coverage, retained policies,
repository-module reachability and outcome-only notices with isolated tests.
The [routing audit](docs/control-plane-audit.md) records the current map and the
explicitly authorized content-boundary changes.
