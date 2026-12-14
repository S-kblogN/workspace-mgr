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

A local Git read answered by the Git library (`src/git/library.rs`) keeps its
`git` body, and needs a comparison test through `agree` in
`src/git/backend_tests.rs` that runs both on every repository shape of the
`Lab`, in SHA-1 and SHA-256, with the expected route. Run the suite three
times: as above, with `WORKSPACE_MGR_GIT_BACKEND=git`, and with
`WORKSPACE_MGR_GIT_BACKEND=library` (a value only test builds accept).
A comparison test starts with `if !alone!() { return; }`: it then runs in a
process of its own without `GIT_` variables, with `TZ=UTC` and with a home
directory made for it. A test that writes into that home asserts that the
file `.workspace-mgr-test-home` is there.

A local Git write made by the library follows four rules:

- The `git` body stays, with the argument list the call site had. It does the
  write whenever the library has a doubt, and it is what the tests compare
  with.
- The comparison test makes the write once by each on two equal copies of a
  repository (`compare_written` and `agree_written` in
  `src/git/backend_tests/written.rs`) and requires equal results, the
  expected route and equal repositories afterwards, in SHA-1 and SHA-256,
  for the refusals as well as for the successes.
- A doubt is allowed only before the first byte is written. The library body
  returns `Outcome::Failed` for what goes wrong after that, `git` is not run
  then, and the helper goes through `route_write`, which asks everything
  that can doubt before the body runs.
- The helper enters `MOVED` last, in a commit of its own, after the
  comparison tests, a review of every early return of the body, a mutation
  check of its guards, repeated runs of its concurrency tests, and the suite
  in the three modes above.

A helper that compares trees or walks history follows four rules as well:

- Its library body is a port of the rules in Git's source that decide the
  output (entry order, the range walk, history simplification), over
  objects read by the checked readers of `src/git/library.rs`. The
  library's own diff, walk and index code are not used, and the `git` body
  stays with the argument list the call site had.
- It is bounded: commits read, trees read, tree depth. A bound that is
  passed is a doubt.
- Every doubt comes before any answer. The body returns the whole of what
  `git` would print or a doubt, never a shortened list, an error or
  "unknown". What a command reads from the configuration is asked of
  `Facts::quiet_for`, by section, and an exception to a section needs a row
  in a comparison test.
- The comparison tests ask both bodies on random trees and histories from
  `src/git/backend_tests/generated.rs` (fixed seeds, objects loose, with a
  commit-graph and packed) and on the constructed cases of the neighbouring
  tests, with exact equality, order included. The helper enters `MOVED`
  last, in a commit of its own, under the conditions of a write helper, and
  only when `bench_backends` shows it faster than `git` in the cases a
  command reaches: `new_objects` has a body and stays on `git` for that
  reason.

A helper that reads rule files of the work tree (`ignore_rules` is the
one) follows the rules of a read helper, and these:

- Its body is Git's own walk over the files, read in Git's order within
  the call and kept nowhere. It does not use the library's ignore stack,
  directory walk or status, and it never reads an index.
- It scans the bytes of every file it reads for the shapes the library
  matches differently from `git`, and each such shape is a doubt before
  any answer. A new difference becomes a scan rule with the smallest file
  that needs it as a row of `ignores.rs`; no rule is loosened without the
  generated comparison of `ignores_generated.rs` over the widened shape.
- What it reports is taken from the file's own line, not from the
  library's parsed pattern.
- The comparison tests set `core.ignoreCase` and `core.excludesFile` in the
  repository of each case, so that neither the file system nor the user
  of the machine decides, and they run the walk once without the scan to
  show that the generated patterns still reach every scan rule.
- It enters `MOVED` only when the commands gain on every release platform
  under the rules `workspace-mgr manage` itself writes. `ignore_rules` has
  a body and stays on `git`: where case is folded, two of those rules send
  every query back to `git`.

A read from a Git remote (`ls-remote`, `fetch`) is a function of `GitRepo`
in `src/git.rs` that runs `git`; it has no library body, and the test that
scans the other source files fails on a raw `ls-remote` or `fetch` there.
The reasons are in `docs/architecture.md`, "Network operations stay with
git". A test of a network failure uses the listeners and stand-in programs
of `src/git/network_faults.rs`: they listen on 127.0.0.1 inside the test
process, the test runs in a process of its own with an empty home and
without a credential helper, proxy variables or an ssh agent, and it never
contacts a real remote or reads the user's credentials. A test that pins
behaviour nobody wants carries `known_hazard_` in its name.

A value from Git's configuration comes from `Facts` (`src/git/facts.rs`),
which is Git's own listing; do not read a config file of the user or the
system in the library.
The system's Git config (`/etc/gitconfig`) cannot be hidden without a `GIT_`
variable, so these tests assume it sets nothing that changes how Git stores
or reads a repository (such as `safe.bareRepository`, `pack.indexVersion` or
`core.preferSymlinkRefs`).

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
