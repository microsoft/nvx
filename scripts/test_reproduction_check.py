#!/usr/bin/env python3
"""Tests for the confirmation of a bug's reproduction and of its fix."""

from __future__ import annotations

import io
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import reproduction_check as check  # noqa: E402
from openvmm_git import GitError  # noqa: E402
from test_issue_workspace import IssueRepository  # noqa: E402

BRANCH = "agents/issue-7-double"
BUGGY = "def double(value):\n    return value * 3\n"
FIXED = "def double(value):\n    return value * 2\n"
# The base of the branch: the bug, and the repository's ignored bytecode.
BASE = {"scripts/double.py": BUGGY, ".gitignore": "__pycache__/\n"}
# A test of scripts/double.py that prints the symptom of its bug and fails.
TEST = """\
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import double

result = double.double(2)
if result != 4:
    print(f"double(2) is {result}, not 4")
    sys.exit(1)
print("ok")
"""
SYMPTOM = r"double\(2\) is 6, not 4"
# -B keeps a run from importing the bytecode that an earlier run compiled from
# another version of the same size whose modification time falls in the same
# second, which Python would take for the current version.
COMMAND = [sys.executable, "-B", "scripts/test_double.py"]


def _git(repo: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(repo), *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=True,
    ).stdout.strip()


def _commit(repo: Path, files: dict[str, str], message: str) -> str:
    for name, text in files.items():
        path = repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(text.encode("utf-8"))
        _git(repo, "add", name)
    _git(repo, "commit", "--quiet", "-m", message)
    return _git(repo, "rev-parse", "HEAD")


class ReproduceTests(unittest.TestCase):
    """reproduce, in a repository whose dev holds the bug."""

    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.repo = self.root / "nvx"
        self.repo.mkdir()
        _git(self.repo, "init", "--quiet", "--initial-branch", "dev")
        for key, value in (
            ("user.name", "NVX Test"),
            ("user.email", "nvx@example.com"),
            ("commit.gpgsign", "false"),
        ):
            _git(self.repo, "config", key, value)
        self.base = _commit(self.repo, BASE, "add double")
        _git(self.repo, "update-ref", "refs/remotes/origin/dev", self.base)
        _git(self.repo, "switch", "--quiet", "-c", BRANCH)

    def reproduce(self, command: list[str], runs: int = 1) -> check.Result:
        return check.check_reproduction(
            self.repo, command, SYMPTOM, runs=runs, output=io.StringIO()
        )

    def test_confirms_tests_that_fail_with_the_symptom_and_records_them(self) -> None:
        head = _commit(self.repo, {"scripts/test_double.py": TEST}, "test double")
        result = self.reproduce(COMMAND)
        self.assertTrue(result.confirmed, result.problems)
        self.assertEqual(result.tests, ["scripts/test_double.py"])
        self.assertEqual(result.head_runs[-1].matched, "double(2) is 6, not 4")
        record = check.read_record(self.repo)
        self.assertEqual(
            (record.branch, record.head, record.base, record.command, record.expect),
            (BRANCH, head, self.base, COMMAND, SYMPTOM),
        )

    def test_confirms_tests_that_the_base_holds_on_a_branch_that_changes_nothing(
        self,
    ) -> None:
        base = _commit(self.repo, {"scripts/test_double.py": TEST}, "test double")
        _git(self.repo, "update-ref", "refs/remotes/origin/dev", base)
        result = self.reproduce(COMMAND)
        self.assertTrue(result.confirmed, result.problems)
        self.assertEqual(result.tests, [])
        record, reasons = check.check_record(self.repo)
        self.assertEqual((record.base, record.tests, reasons), (base, {}, []))

    def test_a_record_stops_holding_on_another_branch_or_without_its_tests(
        self,
    ) -> None:
        _commit(self.repo, {"scripts/test_double.py": TEST}, "test double")
        self.assertTrue(self.reproduce(COMMAND).confirmed)
        self.assertEqual(check.check_record(self.repo)[1], [])
        _git(self.repo, "switch", "--quiet", "-c", "agents/issue-8-other")
        reasons = check.check_record(self.repo)[1]
        self.assertEqual(len(reasons), 1, reasons)
        self.assertIn(BRANCH, reasons[0])
        _git(self.repo, "switch", "--quiet", BRANCH)
        _git(self.repo, "reset", "--quiet", "--hard", self.base)
        reasons = check.check_record(self.repo)[1]
        self.assertEqual(len(reasons), 1, reasons)
        self.assertIn("scripts/test_double.py", reasons[0])

    def test_a_record_holds_while_only_production_code_beside_its_tests_changes(
        self,
    ) -> None:
        source = "pub fn one() -> u32 {\n    1\n}\n"
        crate = {"crate/Cargo.toml": '[package]\nname = "demo"\n'}
        base = _commit(self.repo, {**crate, "crate/src/lib.rs": source}, "add crate")
        _git(self.repo, "update-ref", "refs/remotes/origin/dev", base)
        declared = f"{source}\n#[cfg(test)]\nmod tests;\n"
        _commit(
            self.repo,
            {
                "crate/src/lib.rs": declared,
                "crate/src/tests.rs": "#[test]\nfn one() {}\n",
                "scripts/test_double.py": TEST,
            },
            "test double",
        )
        self.assertTrue(self.reproduce(COMMAND).confirmed)
        fixed = declared.replace("    1\n", "    2\n")
        _commit(self.repo, {"crate/src/lib.rs": fixed}, "change one")
        self.assertEqual(check.check_record(self.repo)[1], [])
        renamed = fixed.replace("mod tests;", "mod checks;")
        _commit(self.repo, {"crate/src/lib.rs": renamed}, "rename the tests")
        reasons = check.check_record(self.repo)[1]
        self.assertEqual(len(reasons), 1, reasons)
        self.assertIn("crate/src/lib.rs", reasons[0])

    def test_refuses_a_branch_that_changes_production_files(self) -> None:
        _commit(
            self.repo,
            {"scripts/test_double.py": TEST, "scripts/double.py": FIXED},
            "fix double",
        )
        with self.assertRaisesRegex(check.ReproductionError, "scripts/double.py"):
            self.reproduce(COMMAND)

    def test_rejects_tests_that_pass_or_fail_another_way(self) -> None:
        _commit(self.repo, {"scripts/test_double.py": TEST}, "test double")
        cases = {
            "passed in each of 1 run": [sys.executable, "-c", "print('ok')"],
            "no line of its output matches": [
                sys.executable,
                "-c",
                "import sys; print('ImportError'); sys.exit(1)",
            ],
        }
        for problem, command in cases.items():
            with self.subTest(problem=problem):
                result = self.reproduce(command)
                self.assertFalse(result.confirmed)
                self.assertIn(problem, result.problems[0])
                self.assertIsNone(result.record)

    def test_runs_an_intermittent_failure_until_it_fails(self) -> None:
        flaky = (
            "import sys\nfrom pathlib import Path\n"
            "counter = Path(sys.argv[1])\n"
            "count = int(counter.read_text()) + 1 if counter.exists() else 1\n"
            "counter.write_text(str(count))\n"
            "if count == 2:\n    print('double(2) is 6, not 4')\n    sys.exit(1)\n"
        )
        _commit(self.repo, {"scripts/test_double.py": flaky}, "test double")
        counter = self.root / "count"
        command = [sys.executable, "scripts/test_double.py", str(counter)]
        result = self.reproduce(command, runs=3)
        self.assertTrue(result.confirmed, result.problems)
        self.assertEqual([run.status for run in result.head_runs], [0, 1])

    def test_refuses_a_checkout_with_changes(self) -> None:
        _commit(self.repo, {"scripts/test_double.py": TEST}, "test double")
        (self.repo / "scratch.txt").write_text("scratch\n", encoding="utf-8")
        with self.assertRaisesRegex(check.ReproductionError, "scratch.txt"):
            self.reproduce(COMMAND)

    def test_refuses_a_command_that_names_the_checkout_by_its_absolute_path(
        self,
    ) -> None:
        _commit(self.repo, {"scripts/test_double.py": TEST}, "test double")
        script = self.repo / "scripts" / "test_double.py"
        for command in (
            [sys.executable, "-B", str(script)],
            [*COMMAND, f"--manifest-path={self.repo.as_posix()}/Cargo.toml"],
        ):
            with self.subTest(command=command):
                with self.assertRaisesRegex(check.ReproductionError, "absolute path"):
                    self.reproduce(command)
        self.assertTrue(self.reproduce([*COMMAND, f"{self.repo}-other"]).confirmed)

    def test_refuses_the_result_of_a_command_that_changes_the_checkout(
        self,
    ) -> None:
        head = _commit(self.repo, {"scripts/test_double.py": TEST}, "test double")
        changes = {
            "scripts/double.py": "Path('scripts/double.py').write_text('changed')",
            "leftover.txt": "Path('leftover.txt').write_text('left')",
            "moved HEAD": "subprocess.run(['git', 'commit', '--quiet', "
            "'--allow-empty', '-m', 'commit'], check=True)",
        }
        for change, code in changes.items():
            with self.subTest(change=change):
                script = (
                    f"import subprocess; from pathlib import Path; {code}; "
                    "print('double(2) is 6, not 4'); raise SystemExit(1)"
                )
                command = [sys.executable, "-B", "-c", script]
                try:
                    with self.assertRaisesRegex(check.ReproductionError, change):
                        self.reproduce(command)
                    with self.assertRaisesRegex(
                        check.ReproductionError, "no reproduction"
                    ):
                        check.read_record(self.repo)
                finally:
                    _git(self.repo, "reset", "--quiet", "--hard", head)
                    _git(self.repo, "clean", "--quiet", "--force")


class FixTests(unittest.TestCase):
    """fix, which runs the tests without the fix in a temporary worktree."""

    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.repository = IssueRepository(self.root)
        self.repo = self.repository.path
        self.base = _commit(self.repo, BASE, "add double")
        _git(self.repo, "update-ref", "refs/remotes/origin/dev", self.base)
        _git(self.repo, "switch", "--quiet", "-c", BRANCH)

    def fix(self, command: list[str] | None = None) -> check.Result:
        return check.check_fix(
            self.repo,
            command,
            None if command is None else SYMPTOM,
            output=io.StringIO(),
            git_runner=self.repository.runner,
        )

    def test_confirms_the_recorded_reproduction_passes_only_with_the_fix(self) -> None:
        _commit(self.repo, {"scripts/test_double.py": TEST}, "test double")
        reproduced = check.check_reproduction(
            self.repo, COMMAND, SYMPTOM, output=io.StringIO()
        )
        self.assertTrue(reproduced.confirmed, reproduced.problems)
        _commit(self.repo, {"scripts/double.py": FIXED}, "fix double")
        result = self.fix()
        self.assertTrue(result.confirmed, result.problems)
        self.assertEqual(result.production, ["scripts/double.py"])
        self.assertEqual([run.status for run in result.head_runs], [0])
        self.assertEqual(result.without_fix_runs[-1].matched, "double(2) is 6, not 4")
        worktrees = _git(self.repo, "worktree", "list", "--porcelain")
        self.assertEqual(worktrees.count("worktree "), 1)
        self.assertEqual(
            sorted(path.name for path in self.root.iterdir()),
            sorted(["nvx", "nvx-source", "openvmm-source"]),
        )

    def test_confirms_a_fix_of_a_bug_that_tests_of_the_base_show(self) -> None:
        base = _commit(self.repo, {"scripts/test_double.py": TEST}, "test double")
        _git(self.repo, "update-ref", "refs/remotes/origin/dev", base)
        reproduced = check.check_reproduction(
            self.repo, COMMAND, SYMPTOM, output=io.StringIO()
        )
        self.assertTrue(reproduced.confirmed, reproduced.problems)
        with self.assertRaisesRegex(check.ReproductionError, "changes nothing"):
            self.fix()
        _commit(self.repo, {"scripts/double.py": FIXED}, "fix double")
        result = self.fix()
        self.assertTrue(result.confirmed, result.problems)
        self.assertEqual((result.tests, result.production), ([], ["scripts/double.py"]))
        self.assertEqual(result.without_fix_runs[-1].matched, "double(2) is 6, not 4")

    def test_rejects_a_fix_that_fails_its_tests_or_tests_that_pass_without_it(
        self,
    ) -> None:
        _commit(
            self.repo,
            {"scripts/test_double.py": TEST, "scripts/double.py": BUGGY + "# x\n"},
            "change double without fixing it",
        )
        result = self.fix(COMMAND)
        self.assertFalse(result.confirmed)
        self.assertIn("at HEAD, so the fix does not pass its tests", result.problems[0])
        self.assertEqual(result.without_fix_runs, [])
        _commit(self.repo, {"scripts/double.py": FIXED}, "fix double")
        result = self.fix([sys.executable, "-c", "print('ok')"])
        self.assertFalse(result.confirmed)
        self.assertIn("without the fix, so the tests do not show", result.problems[0])

    def test_names_the_added_production_files_whose_tests_it_leaves_out(
        self,
    ) -> None:
        _commit(self.repo, {"scripts/test_double.py": TEST}, "test double")
        added = "pub fn triple(value: u32) -> u32 {\n    value * 3\n}\n"
        _commit(
            self.repo,
            {
                "scripts/double.py": FIXED,
                "crate/Cargo.toml": '[package]\nname = "demo"\n',
                "crate/src/triple.rs": f"{added}\n#[cfg(test)]\nmod tests;\n",
            },
            "fix double",
        )
        result = self.fix(COMMAND)
        self.assertTrue(result.confirmed, result.problems)
        self.assertTrue(
            any(
                warning.startswith("HEAD adds crate/src/triple.rs,")
                for warning in result.warnings
            ),
            result.warnings,
        )

    def test_refuses_the_result_of_a_command_that_changes_its_tree(self) -> None:
        _commit(self.repo, {"scripts/test_double.py": TEST}, "test double")
        _commit(self.repo, {"scripts/double.py": FIXED}, "fix double")
        # It passes at HEAD, and leaves a file behind wherever it fails.
        script = (
            "import subprocess, sys; from pathlib import Path; "
            "status = subprocess.call([sys.executable, '-B', 'scripts/test_double.py']); "
            "status and Path('leftover.txt').write_text('left'); sys.exit(status)"
        )
        leaves = [sys.executable, "-B", "-c", script]
        with self.assertRaisesRegex(
            check.ReproductionError, "without the fix changed leftover.txt"
        ):
            self.fix(leaves)
        worktrees = _git(self.repo, "worktree", "list", "--porcelain")
        self.assertEqual(worktrees.count("worktree "), 1)
        rewrites = [
            sys.executable,
            "-B",
            "-c",
            "from pathlib import Path; Path('scripts/double.py').write_text('changed')",
        ]
        with self.assertRaisesRegex(
            check.ReproductionError, "at HEAD changed scripts/double.py"
        ):
            self.fix(rewrites)

    def test_removes_its_worktree_when_openvmm_initialization_fails(self) -> None:
        _commit(self.repo, {"scripts/test_double.py": TEST}, "test double")
        _commit(self.repo, {"scripts/double.py": FIXED}, "fix double")

        def runner(repo: Path, *args: str) -> str:
            if args[:2] == ("submodule", "update"):
                raise GitError("OpenVMM is unreachable")
            return self.repository.runner(repo, *args)

        with self.assertRaisesRegex(GitError, "OpenVMM initialization failed"):
            check.check_fix(
                self.repo, COMMAND, SYMPTOM, output=io.StringIO(), git_runner=runner
            )
        worktrees = _git(self.repo, "worktree", "list", "--porcelain")
        self.assertEqual(worktrees.count("worktree "), 1)
        self.assertEqual(
            sorted(path.name for path in self.root.iterdir()),
            sorted(["nvx", "nvx-source", "openvmm-source"]),
        )


class RustTests(unittest.TestCase):
    """How a change to a Rust production file divides into tests and code."""

    BASE = "pub fn double(value: u32) -> u32 {\n    value * 3\n}\n"
    DECLARATION = "#[cfg(test)]\nmod tests;"

    def test_test_only_items_and_hooks_alone_are_test_changes(self) -> None:
        head = f"{self.BASE}\n{self.DECLARATION}\n"
        self.assertEqual(check.rust_change("a.rs", self.BASE, head), check.TEST)
        fixed = self.BASE.replace("* 3", "* 2")
        self.assertEqual(check.rust_change("a.rs", self.BASE, fixed), check.PRODUCTION)
        hooks = {
            "#[cfg_attr(test, derive(Debug))]\n": check.TEST,
            "#[cfg_attr(not(test), inline)]\n": check.PRODUCTION,
            "/// A comment, which no build compiles.\n": check.PRODUCTION,
        }
        for hook, role in hooks.items():
            with self.subTest(hook=hook):
                hooked = self.BASE.replace("pub fn", f"{hook}pub fn")
                self.assertEqual(check.rust_change("a.rs", self.BASE, hooked), role)

    def test_a_mixed_change_keeps_the_base_code_with_the_new_declaration(self) -> None:
        head = f"{self.BASE.replace('* 3', '* 2')}\n{self.DECLARATION}\n"
        self.assertEqual(check.rust_change("a.rs", self.BASE, head), check.MIXED)
        self.assertEqual(
            check.without_production_changes("a.rs", self.BASE, head),
            f"{self.BASE}\n{self.DECLARATION}\n",
        )
        nested = (
            "pub struct S;\nimpl S {\n    #[cfg(test)]\n    fn probe() {}\n"
            "    pub fn run() {}\n}\n"
        )
        changed = nested.replace("fn probe() {}", "fn probe() { run() }").replace(
            "pub fn run() {}", "pub fn run() { probe() }"
        )
        with self.assertRaisesRegex(check.ReproductionError, "a.rs changes both"):
            check.without_production_changes("a.rs", nested, changed)
        deleted = f"{self.BASE}\n{self.DECLARATION}\n"
        self.assertEqual(check.rust_change("a.rs", deleted, None), check.MIXED)
        with self.assertRaisesRegex(check.ReproductionError, "HEAD deletes a.rs"):
            check.without_production_changes("a.rs", deleted, None)


if __name__ == "__main__":
    unittest.main()
