#!/usr/bin/env python3
"""Confirm that an NVX bug's regression tests reproduce it, and that its fix
makes them pass.

A bug's topic branch first adds only tests to its base, the commit of dev that
it starts from, or nothing when tests that the base holds show the bug:
`reproduce` runs the command that runs them, which must fail at HEAD with an
output line that a pattern of the bug's symptom matches, and records the
command and the pattern for the branch. Once the branch also changes
production files, `fix` runs the command again: it must pass at HEAD, and still
fail, with a line that the pattern matches, in a temporary worktree that holds
the base's production files and HEAD's tests. Both refuse a checkout with
changes, or a command that changes the tree that it runs in, so that every
result belongs to a commit, and refuse a command that names the checkout by its
absolute path, which the run in that worktree would still reach. `show` prints
the record, and fails once the record no longer holds at HEAD: when it belongs
to another branch, its base left the history of HEAD, or HEAD holds its tests
otherwise.

The test assets of check_test_changes.classify count as tests, but the test
tooling and ci.yml, which can hold a bug themselves; a Rust production file
counts as a test when only what only tests compile changes in it: its items
that a cfg limits to tests, such as the declaration of its tests module, and
its cfg_attr attributes whose predicate holds only in tests.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
from collections import Counter
from collections.abc import Generator, Mapping, Sequence
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from typing import TextIO, cast

import check_test_changes as changes
import check_test_layout as layout
import host_worktree
from openvmm_git import REPO_ROOT, GitError, git

DEFAULT_BASE = "origin/dev"
RECORD_FILE = "nvx-reproduction.json"
RECORD_VERSION = 1
TEST = "test"
PRODUCTION = "production"
MIXED = "mixed"
_RUST = "rust"
_TEST_CATEGORIES = frozenset(
    {changes.TEST_CODE, changes.TEST_DATA, changes.END_TO_END, changes.TEST_DOUBLES}
)
_TEST_WIRING = frozenset(
    {
        (changes.TEST_POLICY, "allowlist"),
        (changes.CI_WIRING, "lines"),
        (changes.CI_WIRING, "shards"),
    }
)
# The variables that point the tests at a build, which the run without the fix
# then uses too.
BUILD_VARIABLES = ("NVX", "NVX_OPENVMM", "NVX_GUEST_BINARIES", "NVX_ARTIFACTS_DIR")
# Paths per git command, which keeps a command within the length of a Windows
# command line.
_PATHS_PER_COMMAND = 100
_LINE_LIMIT = 300


class ReproductionError(RuntimeError):
    """The checkout or the branch cannot support the check."""


@dataclass(frozen=True)
class Change:
    """A file that HEAD changes over the base, with its role."""

    path: str
    role: str
    in_base: bool
    in_head: bool


@dataclass(frozen=True)
class RustParts:
    """The tokens of a Rust file's code that every build compiles, and the
    source of what only tests compile: its top-level items apart from the
    nested ones and the cfg_attr hooks."""

    production: tuple[str, ...]
    top_tests: tuple[str, ...]
    nested_tests: tuple[str, ...]


_NO_RUST = RustParts((), (), ())


@dataclass(frozen=True)
class Run:
    """A run of the command: its exit status, and the first line of its output
    that the pattern matches."""

    status: int
    matched: str | None

    def as_dict(self) -> dict[str, object]:
        return {"status": self.status, "matched": self.matched}


@dataclass(frozen=True)
class Checkout:
    """A checkout without changes, at HEAD, and the base of its branch."""

    repo: Path
    head: str
    branch: str | None
    base: str


@dataclass(frozen=True)
class Snapshot:
    """What the runs of the command must leave as it is in the tree that they
    run in: HEAD, its branch, the tree that its index holds, and what git
    status lists."""

    head: str
    branch: str | None
    index: str
    status: str


@dataclass
class Result:
    """The runs of a check, and why they do not confirm it, if they do not."""

    action: str
    checkout: Checkout
    command: list[str]
    expect: str
    runs: int
    tests: list[str]
    production: list[str]
    head_runs: list[Run] = field(default_factory=list["Run"])
    without_fix_runs: list[Run] = field(default_factory=list["Run"])
    problems: list[str] = field(default_factory=list[str])
    warnings: list[str] = field(default_factory=list[str])
    record: Path | None = None

    @property
    def confirmed(self) -> bool:
        return not self.problems

    def as_dict(self) -> dict[str, object]:
        return {
            "action": self.action,
            "confirmed": self.confirmed,
            "base": self.checkout.base,
            "head": self.checkout.head,
            "branch": self.checkout.branch,
            "command": self.command,
            "expect": self.expect,
            "runs": self.runs,
            "tests": self.tests,
            "production": self.production,
            "head_runs": [run.as_dict() for run in self.head_runs],
            "without_fix_runs": [run.as_dict() for run in self.without_fix_runs],
            "problems": self.problems,
            "warnings": self.warnings,
            "record": None if self.record is None else str(self.record),
        }


@dataclass(frozen=True)
class Record:
    """The reproduction that `reproduce` confirmed in a checkout, with what
    each of its tests held at its HEAD, as _fingerprints gives it."""

    path: Path
    branch: str | None
    head: str
    base: str
    command: list[str]
    expect: str
    runs: int
    matched: str | None
    tests: dict[str, str | None]

    def as_dict(self) -> dict[str, object]:
        return {
            "version": RECORD_VERSION,
            "branch": self.branch,
            "head": self.head,
            "base": self.base,
            "command": self.command,
            "expect": self.expect,
            "runs": self.runs,
            "matched": self.matched,
            "tests": self.tests,
        }


def rust_parts(text: str) -> RustParts:
    """Split Rust source into the code that every build compiles and what only
    tests compile, the items that a cfg limits to tests and the cfg_attr
    attributes that only tests apply; raises layout.RustSyntaxError when it
    does not parse."""
    parsed = layout.parse_rust(text)
    tokens = parsed.tokens
    if any(
        layout.attribute_requires_test(tokens, parsed.partner, attribute)
        for attribute in parsed.inner_attributes
    ):
        return RustParts((), (text.strip(),), ())
    test_only = [False] * len(tokens)
    top: list[str] = []
    nested: list[str] = []

    def visit(items: Sequence[layout.Item], top_level: bool) -> None:
        for item in items:
            attributes = (*item.attributes, *item.inner_attributes)
            if any(
                layout.attribute_requires_test(tokens, parsed.partner, attribute)
                for attribute in attributes
            ):
                test_only[item.start : item.end] = [True] * (item.end - item.start)
                source = text[tokens[item.start].start : tokens[item.end - 1].end]
                (top if top_level else nested).append(source)
            else:
                visit(item.children, False)

    visit(parsed.items, True)
    # A cfg_attr whose predicate holds only in tests, a test hook such as
    # #[cfg_attr(test, derive(Debug))], applies to no other build.
    for attribute in parsed.attributes:
        if (
            test_only[attribute.start]
            or attribute.path != "cfg_attr"
            or attribute.arguments is None
        ):
            continue
        pieces = layout.split_commas(tokens, parsed.partner, *attribute.arguments)
        if pieces and layout.requires_test(
            layout.parse_cfg(tokens, parsed.partner, *pieces[0])
        ):
            test_only[attribute.start : attribute.end + 1] = [True] * (
                attribute.end + 1 - attribute.start
            )
            nested.append(
                text[tokens[attribute.start].start : tokens[attribute.end].end]
            )
    production = tuple(
        token.text for token, test in zip(tokens, test_only, strict=True) if not test
    )
    return RustParts(production, tuple(top), tuple(nested))


def _rust(path: str, text: str | None) -> RustParts:
    if text is None:
        return _NO_RUST
    try:
        return rust_parts(text)
    except layout.RustSyntaxError as error:
        raise ReproductionError(f"cannot parse {path}: {error}") from error


def rust_change(path: str, base: str | None, head: str | None) -> str:
    """Return the role of a change to a Rust production file: TEST when only
    what only tests compile changes, MIXED when the code that every build
    compiles changes too, and PRODUCTION otherwise, as for a change to its
    comments alone."""
    before, after = _rust(path, base), _rust(path, head)
    tests_changed = Counter(before.top_tests) != Counter(after.top_tests) or Counter(
        before.nested_tests
    ) != Counter(after.nested_tests)
    if not tests_changed:
        return PRODUCTION
    return TEST if before.production == after.production else MIXED


def without_production_changes(
    path: str, base: str | None, head: str | None
) -> str | None:
    """Return the base's version of a Rust production file whose production
    code and test code HEAD both change, with the top-level items that only
    tests compile that HEAD adds to it, or None when the base lacks the file.
    Raise ReproductionError when HEAD deletes the file, whose tests no version
    of it would then lack, or changes its test code otherwise."""
    if base is None:
        return None
    if head is None:
        raise ReproductionError(
            f"HEAD deletes {path}, which holds test code, so no version of it "
            "holds only the base's production code; confirm this fix by hand"
        )
    before, after = _rust(path, base), _rust(path, head)
    added = Counter(after.top_tests)
    added.subtract(before.top_tests)
    if Counter(before.nested_tests) != Counter(after.nested_tests) or any(
        count < 0 for count in added.values()
    ):
        raise ReproductionError(
            f"{path} changes both its production code and test code that no "
            "version of it without the production changes can hold; keep the "
            "branch's test changes in it to the top-level items that only "
            "tests compile, such as the declaration of its tests module"
        )
    items: list[str] = []
    for item in after.top_tests:
        if added[item] > 0:
            items.append(item)
            added[item] -= 1
    return "".join([base.rstrip("\n") + "\n", *(f"\n{item}\n" for item in items)])


def asset_role(path: str, crates: Sequence[str]) -> str:
    """Return TEST for a test asset that a reproduction may change, PRODUCTION
    for another file, and _RUST for a Rust production file, whose items
    decide."""
    found = changes.classify(path, crates)
    if found is None:
        return PRODUCTION
    category, mode = found
    if mode == "rust-production":
        return _RUST
    if category in _TEST_CATEGORIES or found in _TEST_WIRING:
        return TEST
    return PRODUCTION


def _optional(runner: host_worktree.GitRunner, repo: Path, *args: str) -> str | None:
    try:
        value = runner(repo, *args).strip()
    except GitError:
        return None
    return value or None


def _blob(repo: Path, revision: str, path: str, runner: host_worktree.GitRunner) -> str:
    return runner(repo, "show", f"{revision}:{path}").replace("\r\n", "\n")


def classify_changes(
    repo: Path, base: str, head: str, runner: host_worktree.GitRunner = git
) -> list[Change]:
    """Return the files that head changes over base, with their roles."""
    fields = [
        value
        for value in runner(
            repo, "diff", "--name-status", "--no-renames", "-z", base, head
        ).split("\0")
        if value
    ]
    files = runner(repo, "ls-tree", "-r", "--name-only", "-z", head).split("\0")
    crates = layout.rust_crates(name for name in files if name)
    found: list[Change] = []
    for status, path in zip(fields[0::2], fields[1::2], strict=True):
        in_base, in_head = not status.startswith("A"), not status.startswith("D")
        role = asset_role(path, crates)
        if role == _RUST:
            role = rust_change(
                path,
                _blob(repo, base, path, runner) if in_base else None,
                _blob(repo, head, path, runner) if in_head else None,
            )
        found.append(Change(path, role, in_base, in_head))
    return found


def _status(repo: Path, runner: host_worktree.GitRunner) -> str:
    """The changes and the untracked files that git status lists in repo."""
    return runner(
        repo,
        "status",
        "--porcelain",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    )


def _checkout(
    path: Path, base: str | None, runner: host_worktree.GitRunner
) -> Checkout:
    repo = Path(runner(path, "rev-parse", "--show-toplevel")).resolve()
    status = _status(repo, runner)
    if status:
        paths = ", ".join(line[3:] for line in status.splitlines())
        raise ReproductionError(
            f"{repo} has changes, so a result would belong to no commit; commit "
            f"or move them: {paths}"
        )
    head = runner(repo, "rev-parse", "--verify", "HEAD^{commit}")
    branch = _optional(runner, repo, "symbolic-ref", "--quiet", "--short", "HEAD")
    if base is None:
        if _optional(runner, repo, "rev-parse", "--verify", "--quiet", DEFAULT_BASE):
            commit = runner(repo, "merge-base", "HEAD", DEFAULT_BASE)
        else:
            raise ReproductionError(
                f"{repo} has no {DEFAULT_BASE}; pass --base with the branch's base"
            )
    else:
        found = _optional(
            runner, repo, "rev-parse", "--verify", "--quiet", f"{base}^{{commit}}"
        )
        if found is None:
            raise ReproductionError(f"--base {base} names no commit in {repo}")
        if _optional(runner, repo, "merge-base", found, "HEAD") != found:
            raise ReproductionError(f"--base {base} is not an ancestor of HEAD")
        commit = found
    return Checkout(repo, head, branch, commit)


def _pattern(expect: str) -> re.Pattern[str]:
    try:
        return re.compile(expect)
    except re.error as error:
        raise ReproductionError(
            f"--expect {expect!r} is no regular expression: {error}"
        ) from error


def _require_relative(command: Sequence[str], repo: Path) -> None:
    """Refuse a command that names the checkout, or a path in it, by its
    absolute path, which the run without the fix, in another worktree, would
    still reach."""
    flags = re.IGNORECASE if os.name == "nt" else 0
    spellings = sorted({str(repo), repo.as_posix()}, key=len, reverse=True)
    checkout = re.compile(
        "(?:"
        + "|".join(re.escape(spelling) for spelling in spellings)
        + r")(?=$|[\\/])",
        flags,
    )
    for argument in command:
        if checkout.search(argument):
            raise ReproductionError(
                f"{argument!r} names the checkout {repo} by its absolute path, so "
                "the run without the fix, in a temporary worktree, would still "
                "reach the checkout; name its files relative to it, since the "
                "command runs in its root, and reach a tool that it holds, such "
                "as a virtual environment, through PATH"
            )


def _write(stream: TextIO, line: str) -> None:
    encoding = stream.encoding or "utf-8"
    stream.write(f"{line}\n".encode(encoding, "replace").decode(encoding))
    stream.flush()


def _shorten(line: str) -> str:
    return line if len(line) <= _LINE_LIMIT else line[: _LINE_LIMIT - 3] + "..."


def run_command(
    command: Sequence[str], cwd: Path, pattern: re.Pattern[str], output: TextIO
) -> Run:
    """Run command in cwd, copying its output to output, and return its exit
    status with the first line of its output that pattern matches."""
    try:
        process = subprocess.Popen(
            list(command),
            cwd=cwd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
    except OSError as error:
        raise ReproductionError(f"cannot run {command[0]}: {error}") from error
    matched: str | None = None
    with process:
        if process.stdout is not None:
            for raw in process.stdout:
                line = raw.decode("utf-8", "replace").rstrip("\r\n")
                _write(output, line)
                if matched is None and pattern.search(line):
                    matched = _shorten(line)
        status = process.wait()
    return Run(status, matched)


def _runs(
    command: Sequence[str],
    cwd: Path,
    pattern: re.Pattern[str],
    runs: int,
    output: TextIO,
    where: str,
) -> list[Run]:
    """Run the command up to runs times, until it fails."""
    done: list[Run] = []
    for attempt in range(1, runs + 1):
        run = run_command(command, cwd, pattern, output)
        detail = f", matching: {run.matched}" if run.status and run.matched else ""
        _write(
            output, f"run {attempt} of {runs} {where}: exit status {run.status}{detail}"
        )
        done.append(run)
        if run.status != 0:
            break
    return done


def _snapshot(tree: Path, runner: host_worktree.GitRunner) -> Snapshot:
    return Snapshot(
        runner(tree, "rev-parse", "--verify", "HEAD^{commit}"),
        _optional(runner, tree, "symbolic-ref", "--quiet", "--short", "HEAD"),
        runner(tree, "write-tree"),
        _status(tree, runner),
    )


def _require_unchanged(
    tree: Path, before: Snapshot, runner: host_worktree.GitRunner, where: str
) -> None:
    """Refuse the runs of the command when they changed the tree that they ran
    in, since their result then belongs to no commit."""
    after = _snapshot(tree, runner)
    if after == before:
        return
    changes: list[str] = []
    if after.head != before.head:
        changes.append(f"moved HEAD from {before.head[:12]} to {after.head[:12]}")
    if after.branch != before.branch:
        changes.append(
            f"left {before.branch or 'a detached HEAD'} for "
            f"{after.branch or 'a detached HEAD'}"
        )
    lines = set(before.status.splitlines()) ^ set(after.status.splitlines())
    if lines:
        changes.append(f"changed {', '.join(sorted({line[3:] for line in lines}))}")
    elif after.index != before.index and after.head == before.head:
        changes.append("changed the index")
    raise ReproductionError(
        f"running the command {where} {'; '.join(changes)} in {tree}, so the "
        "result belongs to no commit; make the command leave the tracked files, "
        "the index, HEAD, and the branch as they are, and write only files that "
        "Git ignores"
    )


def _failure_problem(
    runs: list[Run], expect: str, where: str, shows: str
) -> str | None:
    """Return why the runs do not show the bug, or None when the last one
    failed with a line that the pattern matches."""
    last = runs[-1]
    if last.status == 0:
        return (
            f"the command passed in each of {len(runs)} run(s) {where}, so the "
            f"tests do not {shows}"
        )
    if last.matched is None:
        return (
            f"the command failed with exit status {last.status} {where}, but no "
            f"line of its output matches {expect!r}, so it may fail for another "
            "reason"
        )
    return None


def _describe(output: TextIO, checkout: Checkout, found: Sequence[Change]) -> None:
    _write(output, f"base: {checkout.base}")
    _write(output, f"HEAD: {checkout.head} ({checkout.branch or 'detached'})")
    tests = [change.path for change in found if change.role in (TEST, MIXED)]
    production = [change.path for change in found if change.role != TEST]
    _write(output, f"tests: {', '.join(tests) or 'none'}")
    _write(output, f"production: {', '.join(production) or 'none'}")


def _record_path(repo: Path, runner: host_worktree.GitRunner) -> Path:
    git_dir = runner(repo, "rev-parse", "--path-format=absolute", "--git-dir")
    return Path(git_dir) / RECORD_FILE


def check_reproduction(
    checkout: Path,
    command: Sequence[str],
    expect: str,
    *,
    base: str | None = None,
    runs: int = 1,
    output: TextIO = sys.stdout,
    git_runner: host_worktree.GitRunner = git,
) -> Result:
    """Confirm that command fails at HEAD, which changes only tests over its
    base, or nothing when tests that the base holds show the bug, with a line
    that expect matches, and record the reproduction."""
    pattern = _pattern(expect)
    if not command:
        raise ReproductionError("pass the command that runs the tests after --")
    state = _checkout(checkout, base, git_runner)
    _require_relative(command, state.repo)
    found = classify_changes(state.repo, state.base, state.head, git_runner)
    _describe(output, state, found)
    tests = [change.path for change in found if change.role == TEST]
    production = [change.path for change in found if change.role != TEST]
    if production:
        raise ReproductionError(
            "a reproduction changes only tests, but HEAD also changes "
            f"{', '.join(production)} over its base; commit the fix after the "
            "reproduction"
        )
    if not tests:
        _write(
            output,
            "HEAD changes nothing over its base, so the command runs the tests "
            "that the base holds",
        )
    result = Result("reproduce", state, list(command), expect, runs, tests, [])
    before = _snapshot(state.repo, git_runner)
    result.head_runs = _runs(command, state.repo, pattern, runs, output, "at HEAD")
    _require_unchanged(state.repo, before, git_runner, "at HEAD")
    problem = _failure_problem(result.head_runs, expect, "at HEAD", "reproduce the bug")
    if problem is not None:
        result.problems.append(problem)
        return result
    record = Record(
        _record_path(state.repo, git_runner),
        state.branch,
        state.head,
        state.base,
        list(command),
        expect,
        runs,
        result.head_runs[-1].matched,
        _fingerprints(state.repo, state.head, tests, git_runner),
    )
    record.path.write_text(
        f"{json.dumps(record.as_dict(), indent=2, sort_keys=True)}\n", encoding="utf-8"
    )
    result.record = record.path
    return result


def _string_list(value: object) -> list[str] | None:
    if not isinstance(value, list):
        return None
    items = cast(list[object], value)
    if not all(isinstance(item, str) for item in items):
        return None
    return cast(list[str], items)


def _string_map(value: object) -> dict[str, str | None] | None:
    if not isinstance(value, dict):
        return None
    items = cast(dict[object, object], value)
    if not all(
        isinstance(path, str) and (blob is None or isinstance(blob, str))
        for path, blob in items.items()
    ):
        return None
    return cast(dict[str, str | None], items)


def _fingerprints(
    repo: Path, revision: str, paths: Sequence[str], runner: host_worktree.GitRunner
) -> dict[str, str | None]:
    """Return what each test path holds in revision: the object of a test file,
    a digest of what only tests compile in a Rust production file, whose other
    code a fix may change, or None where revision holds no such file."""
    found: dict[str, str | None] = dict.fromkeys(paths)
    for start in range(0, len(paths), _PATHS_PER_COMMAND):
        chunk = paths[start : start + _PATHS_PER_COMMAND]
        listing = runner(
            repo, "--literal-pathspecs", "ls-tree", "-r", "-z", revision, "--", *chunk
        )
        for entry in listing.split("\0"):
            metadata, _, path = entry.partition("\t")
            if path in found:
                found[path] = metadata.split()[2]
    if not any(path.endswith(".rs") and found[path] for path in found):
        return found
    files = runner(repo, "ls-tree", "-r", "--name-only", "-z", revision).split("\0")
    crates = layout.rust_crates(name for name in files if name)
    for path, blob in found.items():
        if blob is not None and asset_role(path, crates) == _RUST:
            parts = _rust(path, _blob(repo, revision, path, runner))
            tests = [sorted(parts.top_tests), sorted(parts.nested_tests)]
            digest = hashlib.sha256(json.dumps(tests).encode("utf-8")).hexdigest()
            found[path] = f"rust-tests:{digest}"
    return found


def read_record(checkout: Path, git_runner: host_worktree.GitRunner = git) -> Record:
    """Return the reproduction that `reproduce` recorded in the checkout."""
    repo = Path(git_runner(checkout, "rev-parse", "--show-toplevel")).resolve()
    path = _record_path(repo, git_runner)
    try:
        value: object = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError as error:
        raise ReproductionError(
            f"no reproduction is recorded in {repo}; confirm one there with "
            "reproduce, or pass --expect and the command"
        ) from error
    except json.JSONDecodeError as error:
        raise ReproductionError(
            f"invalid reproduction record {path}: {error}"
        ) from error
    item = cast(dict[str, object], value) if isinstance(value, dict) else {}
    branch, head, base = item.get("branch"), item.get("head"), item.get("base")
    expect, runs, matched = item.get("expect"), item.get("runs"), item.get("matched")
    command, tests = _string_list(item.get("command")), _string_map(item.get("tests"))
    if (
        item.get("version") != RECORD_VERSION
        or not (branch is None or isinstance(branch, str))
        or not isinstance(head, str)
        or not isinstance(base, str)
        or not command
        or not isinstance(expect, str)
        or not isinstance(runs, int)
        or isinstance(runs, bool)
        or runs < 1
        or not (matched is None or isinstance(matched, str))
        or tests is None
    ):
        raise ReproductionError(f"invalid reproduction record {path}")
    return Record(path, branch, head, base, command, expect, runs, matched, tests)


def _mismatches(
    record: Record,
    repo: Path,
    head: str,
    branch: str | None,
    runner: host_worktree.GitRunner,
) -> list[str]:
    """Return why record belongs to another branch or history than HEAD."""
    reasons: list[str] = []
    if record.branch != branch:
        reasons.append(
            f"it belongs to {record.branch or 'a detached HEAD'}, not to "
            f"{branch or 'a detached HEAD'}"
        )
    if _optional(runner, repo, "merge-base", record.base, head) != record.base:
        reasons.append(f"its base {record.base[:12]} is not in the history of HEAD")
    return reasons


def _changed_tests(
    record: Record, repo: Path, head: str, runner: host_worktree.GitRunner
) -> list[str]:
    """Return the tests that record confirmed and that HEAD holds otherwise."""
    current = _fingerprints(repo, head, list(record.tests), runner)
    return [path for path, held in record.tests.items() if current[path] != held]


def check_record(
    checkout: Path, git_runner: host_worktree.GitRunner = git
) -> tuple[Record, list[str]]:
    """Return the reproduction recorded in the checkout, with why it no longer
    holds at its HEAD, if it does not: it belongs to another branch, its base
    left the history of HEAD, or HEAD holds its tests otherwise, as when the
    reproduction's commit was reset away. Folding that commit into another, or
    rebasing it, keeps it."""
    record = read_record(checkout, git_runner)
    repo = Path(git_runner(checkout, "rev-parse", "--show-toplevel")).resolve()
    head = git_runner(repo, "rev-parse", "--verify", "HEAD^{commit}")
    branch = _optional(git_runner, repo, "symbolic-ref", "--quiet", "--short", "HEAD")
    reasons = _mismatches(record, repo, head, branch, git_runner)
    changed = _changed_tests(record, repo, head, git_runner)
    if changed:
        reasons.append(f"HEAD holds its tests otherwise: {', '.join(changed)}")
    return record, reasons


@contextmanager
def _without_fix(
    state: Checkout,
    found: Sequence[Change],
    spliced: Mapping[str, str | None],
    runner: host_worktree.GitRunner,
    warnings: list[str],
    output: TextIO,
) -> Generator[Path, None, None]:
    """Yield a temporary worktree of the base with the tests of HEAD, and
    remove it afterwards, warning of what remains. A warning also goes to
    output at once when an error ends the check, which then reports no
    result."""
    holder = Path(tempfile.mkdtemp(prefix="nvx-without-fix-", dir=state.repo.parent))
    worktree = holder / "nvx"
    failed = True
    try:
        host_worktree.add_worktree(
            state.repo, state.base, path=worktree, git_runner=runner
        )
        restore = [c.path for c in found if c.role == TEST and c.in_head]
        remove = [c.path for c in found if c.role == TEST and not c.in_head]
        for start in range(0, len(restore), _PATHS_PER_COMMAND):
            chunk = restore[start : start + _PATHS_PER_COMMAND]
            runner(
                worktree, "--literal-pathspecs", "checkout", state.head, "--", *chunk
            )
        for start in range(0, len(remove), _PATHS_PER_COMMAND):
            chunk = remove[start : start + _PATHS_PER_COMMAND]
            runner(worktree, "--literal-pathspecs", "rm", "--quiet", "--", *chunk)
        for path, text in spliced.items():
            if text is not None:
                (worktree / path).write_bytes(text.encode("utf-8"))
                runner(worktree, "--literal-pathspecs", "add", "--", path)
        yield worktree
        failed = False
    finally:
        left: list[str] = []
        # add_worktree keeps a worktree whose OpenVMM initialization failed,
        # for inspection, which this temporary one does not need.
        if worktree.exists():
            try:
                host_worktree.remove_worktree(
                    state.repo, worktree, discard=True, git_runner=runner
                )
            except (GitError, OSError) as error:
                left.append(
                    f"the temporary worktree {worktree} remains: {error}; remove it "
                    f"with python3 scripts/host_worktree.py remove {worktree} "
                    "--discard"
                )
        if not worktree.exists():
            try:
                holder.rmdir()
            except OSError as error:
                left.append(f"the temporary directory {holder} remains: {error}")
        warnings.extend(left)
        if failed:
            for warning in left:
                _write(output, f"warning: {warning}")


def check_fix(
    checkout: Path,
    command: Sequence[str] | None = None,
    expect: str | None = None,
    *,
    base: str | None = None,
    runs: int | None = None,
    output: TextIO = sys.stdout,
    git_runner: host_worktree.GitRunner = git,
) -> Result:
    """Confirm that command passes at HEAD, which changes production files over
    its base, and tests unless tests that the base holds show the bug, and fails
    with a line that expect matches with the base's production files and HEAD's
    tests. The tests of a production file that HEAD adds test code that the base
    lacks, so that run leaves them out, and a warning names the file. Without a
    command, use the reproduction that `reproduce` recorded for the branch."""
    state = _checkout(checkout, base, git_runner)
    changed: list[str] = []
    if not command:
        record = read_record(state.repo, git_runner)
        mismatches = _mismatches(
            record, state.repo, state.head, state.branch, git_runner
        )
        if mismatches:
            raise ReproductionError(
                f"the reproduction recorded in {state.repo} does not hold here: "
                f"{'; '.join(mismatches)}; pass --expect and the command"
            )
        changed = _changed_tests(record, state.repo, state.head, git_runner)
        command, expect = record.command, record.expect
        runs = record.runs if runs is None else runs
    elif expect is None:
        raise ReproductionError("pass --expect with the command")
    _require_relative(command, state.repo)
    runs = 1 if runs is None else runs
    pattern = _pattern(expect)
    found = classify_changes(state.repo, state.base, state.head, git_runner)
    _describe(output, state, found)
    tests = [change.path for change in found if change.role in (TEST, MIXED)]
    production = [change.path for change in found if change.role != TEST]
    if not found:
        raise ReproductionError(
            f"HEAD changes nothing over its base {state.base[:12]}, so it holds no fix"
        )
    if not production:
        raise ReproductionError(
            "HEAD changes only tests over its base, so it holds no fix; confirm "
            "a reproduction with reproduce"
        )
    spliced = {
        change.path: without_production_changes(
            change.path,
            _blob(state.repo, state.base, change.path, git_runner)
            if change.in_base
            else None,
            _blob(state.repo, state.head, change.path, git_runner)
            if change.in_head
            else None,
        )
        for change in found
        if change.role == MIXED
    }
    result = Result("fix", state, list(command), expect, runs, tests, production)
    result.warnings.extend(
        f"{name} is set, so the run without the fix uses the build that it names too"
        for name in BUILD_VARIABLES
        if os.environ.get(name)
    )
    result.warnings.extend(
        f"HEAD adds {path}, whose tests test production code that the base "
        "lacks, so the run without the fix leaves them out"
        for path, text in spliced.items()
        if text is None
    )
    if changed:
        result.warnings.append(
            "HEAD holds tests that reproduce confirmed otherwise, which the run "
            f"without the fix checks as HEAD holds them: {', '.join(changed)}"
        )
    before = _snapshot(state.repo, git_runner)
    result.head_runs = _runs(command, state.repo, pattern, runs, output, "at HEAD")
    _require_unchanged(state.repo, before, git_runner, "at HEAD")
    last = result.head_runs[-1]
    if last.status != 0:
        result.problems.append(
            f"the command failed with exit status {last.status} in run "
            f"{len(result.head_runs)} at HEAD, so the fix does not pass its tests"
        )
        return result
    with _without_fix(
        state, found, spliced, git_runner, result.warnings, output
    ) as worktree:
        _write(output, f"without the fix: {worktree}")
        before = _snapshot(worktree, git_runner)
        result.without_fix_runs = _runs(
            command, worktree, pattern, runs, output, "without the fix"
        )
        _require_unchanged(worktree, before, git_runner, "without the fix")
    problem = _failure_problem(
        result.without_fix_runs, expect, "without the fix", "show the bug that it fixes"
    )
    if problem is not None:
        result.problems.append(problem)
    return result


def _print_record(record: Record) -> None:
    print(f"record: {record.path}")
    print(f"branch: {record.branch or 'detached'}")
    print(f"HEAD: {record.head}")
    print(f"base: {record.base}")
    print(f"command: {shlex.join(record.command)}")
    print(f"expect: {record.expect}")
    print(f"runs: {record.runs}")
    print(f"matched: {record.matched}")
    print(f"tests: {', '.join(record.tests) or 'none, the base holds them'}")


def _print_result(result: Result) -> None:
    for warning in result.warnings:
        print(f"warning: {warning}")
    if not result.confirmed:
        return
    if result.action == "reproduce":
        print(
            "reproduced: the command fails at HEAD, whose changes over its base "
            "are only tests"
        )
        print(f"record: {result.record}")
    else:
        print(
            "fixed: the command passes at HEAD and fails without its production changes"
        )


def _positive(value: str) -> int:
    number = int(value)
    if number < 1:
        raise argparse.ArgumentTypeError("the count must be positive")
    return number


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    reproduce = commands.add_parser(
        "reproduce",
        help="confirm that the tests fail at HEAD, which adds only tests, if any",
    )
    fix = commands.add_parser(
        "fix", help="confirm that the tests pass at HEAD and fail without its fix"
    )
    for subcommand, default in ((reproduce, ""), (fix, ", or the recorded one")):
        subcommand.add_argument(
            "--base",
            help=f"the branch's base commit (default: its merge base with {DEFAULT_BASE})",
        )
        subcommand.add_argument(
            "--expect",
            required=subcommand is reproduce,
            metavar="PATTERN",
            help="a regular expression that a line of the failing output matches"
            f"{default}",
        )
        subcommand.add_argument(
            "--runs",
            type=_positive,
            help="run the command up to this many times until it fails, for an "
            f"intermittent bug (default: 1{default})",
        )
        subcommand.add_argument("--json", action="store_true")
        subcommand.add_argument(
            "command",
            nargs="*",
            help=f"the command that runs the tests, after --{default}; it runs in "
            "the checkout's root and names the checkout's files relative to it",
        )
    show = commands.add_parser(
        "show",
        help="print the reproduction recorded here, and fail unless it still "
        "holds at HEAD",
    )
    show.add_argument("--json", action="store_true")
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = _parser().parse_args(argv)
    action = cast(str, args.action)
    as_json = cast(bool, args.json)
    try:
        if action == "show":
            record, reasons = check_record(REPO_ROOT)
            if as_json:
                print(
                    json.dumps({**record.as_dict(), "stale": reasons}, sort_keys=True)
                )
            else:
                _print_record(record)
            for reason in reasons:
                print(
                    f"error: the recorded reproduction no longer holds: {reason}",
                    file=sys.stderr,
                )
            return 1 if reasons else 0
        command = cast(list[str], args.command)
        if command[:1] == ["--"]:
            command = command[1:]
        output = sys.stderr if as_json else sys.stdout
        base = cast(str | None, args.base)
        runs = cast(int | None, args.runs)
        expect = cast(str | None, args.expect)
        if action == "reproduce":
            result = check_reproduction(
                REPO_ROOT,
                command,
                cast(str, expect),
                base=base,
                runs=1 if runs is None else runs,
                output=output,
            )
        else:
            result = check_fix(
                REPO_ROOT, command, expect, base=base, runs=runs, output=output
            )
    except (GitError, ReproductionError, OSError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    if as_json:
        print(json.dumps(result.as_dict(), sort_keys=True))
    else:
        _print_result(result)
    for problem in result.problems:
        print(f"error: not confirmed: {problem}", file=sys.stderr)
    return 0 if result.confirmed else 1


if __name__ == "__main__":
    raise SystemExit(main())
