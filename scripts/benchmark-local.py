#!/usr/bin/env python3
"""Time local workspace-mgr commands on a synthetic workspace of realistic size.

`--build` makes the fixture once: a bare remote, a seed checkout that plays
the side merging into `main`, and a shared checkout cloned from the remote.
Every repetition of a scenario then runs in a fresh copy of that fixture, so
scenarios that change state start from the same place. With several
`--binary` options the binaries take turns within each repetition, so a
change of machine load affects all of them alike.

Per scenario and binary it prints the median wall time, the number of `git`
processes the command started, and the time spent inside them, from
`GIT_TRACE2_EVENT`. Nothing reaches a network: the remote is a bare
repository on disk, and the Git and AWS configuration of the user is not
read.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import sys
import time


def environment(home: Path, trace: Path | None = None) -> dict[str, str]:
    env = {
        key: value
        for key, value in os.environ.items()
        if not key.startswith(("GIT_", "AWS_", "WORKSPACE_MGR_"))
    }
    env.update(
        {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / "none"),
            "GIT_CONFIG_NOSYSTEM": "1",
            "TZ": "UTC",
            "WORKSPACE_MGR_FORMAT": "json",
            "WORKSPACE_MGR_UPDATE_CHECK_DISABLE": "1",
            "AWS_EC2_METADATA_DISABLED": "true",
            "AWS_CONFIG_FILE": "/__workspace_mgr_benchmark_none__",
            "AWS_SHARED_CREDENTIALS_FILE": "/__workspace_mgr_benchmark_none__",
        }
    )
    if trace is not None:
        env["GIT_TRACE2_EVENT"] = str(trace)
    return env


class Fixture:
    def __init__(self, root: Path, tasks: int, files: int, large: int, commits: int):
        self.root = root.resolve()
        self.tasks = tasks
        self.files = files
        self.large = large
        self.commits = commits
        self.home = self.root / "home"

    def run(self, cwd: Path, *args: str, env: dict[str, str] | None = None):
        done = subprocess.run(
            list(args),
            cwd=cwd,
            env=env or environment(self.home),
            capture_output=True,
        )
        if done.returncode != 0:
            sys.exit(
                f"failed in {cwd}: {args}\n{done.stdout.decode()}\n{done.stderr.decode()}"
            )
        return done

    def git(self, cwd: Path, *args: str):
        return self.run(cwd, "git", *args)

    def quiet(self, repo: Path) -> None:
        # Automatic gc and maintenance run detached after a commit or a fetch:
        # they race the next command for the object directory and would run
        # in the middle of a measurement.
        self.git(repo, "config", "gc.auto", "0")
        self.git(repo, "config", "maintenance.auto", "false")

    @staticmethod
    def task_id(index: int) -> str:
        day = 1 + index % 28
        month = 1 + (index // 28) % 12
        return f"2026{month:02d}{day:02d}-{index // 336:02d}{index % 60:02d}00-bench-{index:03d}"

    def write_task(self, base: Path, index: int) -> None:
        task_id = self.task_id(index)
        slug = f"bench-{index:03d}"
        task = base / task_id
        (task / "data").mkdir(parents=True, exist_ok=True)
        (task / "notes").mkdir(exist_ok=True)
        (task / ".workspace-mgr-task.toml").write_text(
            "schema_version = 2\n"
            'kind = "deliverable"\n'
            f'id = "{task_id}"\n'
            f'slug = "{slug}"\n'
            f'path = "{task_id}"\n'
            f'branch = "codex/{slug}"\n'
            f'title = "Benchmark task {index}"\n'
            f'purpose = "Synthetic task {index} for timing workspace-mgr."\n'
            "additional_scopes = []\n"
        )
        (task / "README.md").write_text(
            f"# Benchmark task {index}\n\n"
            f"Synthetic task {index} for timing workspace-mgr.\n\n"
            "## Directory map\n\n"
            "- `README.md` describes this task and its retained outputs.\n"
            "- `.workspace-mgr-task.toml` declares the task scope and target branch.\n"
            "- `data/` and `notes/` hold generated content.\n"
        )
        for number in range(self.files):
            folder = "data" if number % 3 else "notes"
            line = f"task {index} file {number} " + "x" * (number % 50) + "\n"
            (task / folder / f"part-{number:04d}.txt").write_text(line * (8 + number % 40))
        for number in range(self.large):
            block = (f"task {index} large {number} ".encode() * 4096)[: 256 * 1024]
            (task / "data" / f"large-{number}.bin").write_bytes(block)

    def build(self, binary: Path) -> None:
        if self.root.exists():
            shutil.rmtree(self.root)
        self.home.mkdir(parents=True)
        remote, seed, shared = self.root / "remote.git", self.root / "seed", self.root / "shared"
        self.git(self.root, "init", "-q", "--bare", "-b", "main", str(remote))
        self.git(self.root, "init", "-q", "-b", "main", str(seed))
        for repo in [remote, seed]:
            self.quiet(repo)
        self.git(seed, "config", "user.name", "Benchmark")
        self.git(seed, "config", "user.email", "benchmark@example.invalid")
        (seed / "README.md").write_text("base\n")
        self.git(seed, "add", "README.md")
        self.git(seed, "commit", "-q", "-m", "Initial main")
        self.git(seed, "remote", "add", "origin", str(remote))
        self.git(seed, "push", "-q", "-u", "origin", "main")
        self.run(seed, str(binary), "manage")
        self.git(seed, "add", "-A")
        self.git(seed, "commit", "-q", "-m", "Initialize workspace")
        per_commit = max(1, self.tasks // self.commits)
        index = 0
        while index < self.tasks:
            for _ in range(per_commit):
                if index < self.tasks:
                    self.write_task(seed, index)
                    index += 1
            self.git(seed, "add", "-A")
            self.git(seed, "commit", "-q", "-m", f"Add tasks up to {index}")
        self.git(seed, "push", "-q", "origin", "main")
        self.git(self.root, "clone", "-q", str(remote), str(shared))
        self.quiet(shared)
        self.git(shared, "config", "user.name", "Benchmark")
        self.git(shared, "config", "user.email", "benchmark@example.invalid")
        for repo in [remote, seed, shared]:
            self.git(repo, "gc", "-q")
        files = self.git(shared, "ls-files", "-z").stdout.count(b"\0")
        commits = self.git(shared, "rev-list", "--count", "HEAD").stdout.decode().strip()
        print(f"fixture: {self.tasks} tasks, {files} tracked files, {commits} commits")

    def copy(self, name: str) -> Path:
        """A fresh copy of the fixture, cloned where the file system can."""
        target = self.root / "work" / name
        if target.exists():
            shutil.rmtree(target)
        target.mkdir(parents=True)
        for part in ["remote.git", "seed", "shared", "home"]:
            source = self.root / part
            if platform.system() == "Darwin":
                command = ["cp", "-c", "-R", str(source), str(target / part)]
            else:
                command = ["cp", "-R", "--reflink=auto", str(source), str(target / part)]
            if subprocess.run(command).returncode != 0:
                shutil.copytree(source, target / part, symlinks=True)
        for repo in ["seed", "shared"]:
            self.git(target / repo, "remote", "set-url", "origin", str(target / "remote.git"))
            # A copy has new inodes and change times: without this the first
            # `git status` hashes every file again, which a checkout in use
            # does not.
            self.git(target / repo, "update-index", "-q", "--refresh")
        return target


def edit_task(task: Path, count: int) -> None:
    for number in range(count):
        (task / "data" / f"edited-{number:04d}.txt").write_text(f"edited {number}\n" * 20)
    with open(task / "README.md", "a") as readme:
        readme.write("\n- `data/edited-*.txt` are edits made while timing.\n")


def prepare(fixture: Fixture, name: str, base: Path) -> tuple[Path, list[str]]:
    """Sets up `base` for the scenario `name`; the directory and arguments."""
    shared = base / "shared"
    task = shared / fixture.task_id(0)
    if name == "refresh-noop":
        return shared, ["refresh"]
    if name == "task-list":
        return shared, ["task", "list"]
    if name == "task-status":
        return task, ["task", "status"]
    if name == "task-create":
        return shared, [
            "task",
            "create",
            "bench-new",
            "--title",
            "New benchmark task",
            "--purpose",
            "A task created while timing.",
            "--timestamp",
            "20261231-235959",
        ]
    if name == "plan-50":
        edit_task(task, 50)
        return task, ["plan"]
    if name == "publish-50":
        edit_task(task, 50)
        return task, ["publish", "-m", "Publish edits"]
    if name == "refresh-1200":
        seed = base / "seed"
        changed = 0
        for index in range(0, fixture.tasks, max(1, fixture.tasks // 40)):
            data = seed / fixture.task_id(index) / "data"
            for path in sorted(data.glob("part-*.txt"))[:30]:
                path.write_text(path.read_text() + "changed upstream\n")
                changed += 1
        fixture.git(seed, "add", "-A")
        fixture.git(seed, "commit", "-q", "-m", f"Change {changed} files upstream")
        fixture.git(seed, "push", "-q", "origin", "main")
        return shared, ["refresh"]
    raise SystemExit(f"unknown scenario {name!r}")


SCENARIOS = [
    "refresh-noop",
    "task-list",
    "task-status",
    "task-create",
    "plan-50",
    "publish-50",
    "refresh-1200",
]


def traced(trace: Path) -> tuple[int, float]:
    """The number of `git` processes the program started in a trace and
    the seconds they ran. A process that `git` started itself, such as
    `pack-objects` under a push, has the session of its parent before a
    `/` in its own, and counts as part of that parent."""
    if not trace.exists():
        return 0, 0.0
    started, seconds = set(), 0.0
    for line in trace.read_text().splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        session = str(event.get("sid", ""))
        if "/" in session:
            continue
        if event.get("event") == "start":
            started.add(session)
        elif event.get("event") == "exit":
            seconds += float(event.get("t_abs", 0))
    return len(started), seconds


def measure(fixture: Fixture, binaries: dict[str, Path], names: list[str], repeat: int) -> dict:
    results: dict = {}
    for name in names:
        samples = {label: [] for label in binaries}
        for attempt in range(repeat):
            for label, binary in binaries.items():
                base = fixture.copy(f"{name}-{label}-{attempt}")
                cwd, args = prepare(fixture, name, base)
                trace = base / "trace.jsonl"
                started = time.perf_counter()
                done = subprocess.run(
                    [str(binary), *args],
                    cwd=cwd,
                    env=environment(base / "home", trace),
                    capture_output=True,
                )
                wall = time.perf_counter() - started
                if done.returncode != 0:
                    sys.exit(
                        f"{label} {name} failed:\n{done.stdout.decode()}\n{done.stderr.decode()}"
                    )
                processes, inside = traced(trace)
                samples[label].append((wall, processes, inside))
                shutil.rmtree(base)
        results[name] = {}
        for label, runs in samples.items():
            row = {
                "wall_ms": round(statistics.median(run[0] for run in runs) * 1000, 1),
                "git_processes": statistics.median(run[1] for run in runs),
                "git_ms": round(statistics.median(run[2] for run in runs) * 1000, 1),
            }
            results[name][label] = row
            print(
                f"{name:13} {label:12} wall {row['wall_ms']:8.1f} ms   "
                f"git {row['git_processes']:5} processes {row['git_ms']:8.1f} ms",
                flush=True,
            )
    return results


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("fixture", type=Path, help="directory of the fixture")
    parser.add_argument(
        "--binary",
        action="append",
        default=[],
        metavar="LABEL=PATH",
        help="a workspace-mgr binary to time, repeatable",
    )
    parser.add_argument("--build", action="store_true", help="make the fixture first")
    parser.add_argument("--scenario", action="append", choices=SCENARIOS)
    parser.add_argument("--repeat", type=int, default=5)
    parser.add_argument("--tasks", type=int, default=200)
    parser.add_argument("--files", type=int, default=190, help="small files per task")
    parser.add_argument("--large", type=int, default=2, help="256 KiB files per task")
    parser.add_argument("--commits", type=int, default=100)
    parser.add_argument("--json", type=Path, help="also write the results here")
    options = parser.parse_args()

    binaries = {}
    for given in options.binary:
        label, _, path = given.partition("=")
        if not path:
            parser.error(f"--binary takes LABEL=PATH, not {given!r}")
        binaries[label] = Path(path).resolve()
    if not binaries:
        parser.error("name at least one --binary")
    fixture = Fixture(options.fixture, options.tasks, options.files, options.large, options.commits)
    if options.build:
        fixture.build(next(iter(binaries.values())))
    results = measure(fixture, binaries, options.scenario or SCENARIOS, options.repeat)
    if options.json:
        options.json.write_text(json.dumps(results, indent=2) + "\n")


if __name__ == "__main__":
    main()
