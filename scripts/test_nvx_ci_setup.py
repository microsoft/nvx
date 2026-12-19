#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import hashlib
import http.server
import json
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import venv
from pathlib import Path
from types import SimpleNamespace
from typing import cast
from unittest import mock

import yaml

sys.path.insert(0, str(Path(__file__).parent))
import agentic_issue  # noqa: E402
import agentic_validation  # noqa: E402
import nvx  # noqa: E402
from check_agentic_workflows import frontmatter  # noqa: E402
from nvx_tools import (  # noqa: E402
    ci,
)
from nvx_tools.build_constants import (  # noqa: E402
    BuildConstants,
    GuestRustBuildConstants,
    OpenVMMBuildConstants,
    ReleaseBuildConstants,
)
from nvx_tools_testing import (
    composite_action_script as _composite_action_script,
)
from nvx_tools_testing import (
    composite_action_step as _composite_action_step,
)
from nvx_tools_testing import workflow_job as _workflow_job
from nvx_tools_testing import yaml_field as _yaml_field
from powershell_testing import run_powershell  # noqa: E402

DEFAULT_AGENT_MAX_AI_CREDITS = 5
TRIAL_REF = "refs/heads/agentic-test/dec17"


def _yaml_uses(node: yaml.Node | None) -> list[yaml.Node]:
    """Return the value node of every `uses` key in a composed workflow or
    action."""
    if isinstance(node, yaml.MappingNode):
        uses: list[yaml.Node] = []
        for key, child in cast(list[tuple[yaml.Node, yaml.Node]], node.value):
            if isinstance(key, yaml.ScalarNode) and key.value == "uses":
                uses.append(child)
            else:
                uses.extend(_yaml_uses(child))
        return uses
    if isinstance(node, yaml.SequenceNode):
        children = cast(list[yaml.Node], node.value)
        return [use for child in children for use in _yaml_uses(child)]
    return []


class AgenticIssueTests(unittest.TestCase):
    def setUp(self):
        self.review: agentic_issue.DuplicateReview = {
            "query": "prepared search",
            "matches": [],
        }
        review = mock.patch.object(
            agentic_issue, "duplicate_review", return_value=self.review
        )
        self.review_search = review.start()
        self.addCleanup(review.stop)
        self.environment = {
            "NVX_AGENTIC_WORKFLOW": "issue-to-pr",
            "NVX_AGENTIC_ISSUE": "2595",
            "GITHUB_ACTIONS": "true",
            "GITHUB_REPOSITORY": "microsoft/nvx",
            "GITHUB_EVENT_NAME": "workflow_dispatch",
            "GITHUB_REF": "refs/heads/dev",
            "GITHUB_WORKFLOW_REF": (
                "microsoft/nvx/.github/workflows/"
                "agentic-fix-issue.lock.yml@refs/heads/dev"
            ),
            "NVX_COPILOT_SETUP": "complete",
            "GITHUB_RUN_ID": "123",
            "GITHUB_RUN_ATTEMPT": "1",
        }
        self.issue = {
            "number": 2595,
            "state": "open",
            "type": {"name": "Task"},
            "title": "Small task",
            "body": "Untrusted issue content",
        }

    def test_guard_runs_without_site_packages_and_still_rejects_other_workflows(self):
        for ref, expected in (("refs/heads/dev", 0), ("refs/heads/other", 1)):
            with self.subTest(ref=ref):
                result = subprocess.run(
                    [
                        sys.executable,
                        "-S",
                        str(BuildConstants.REPO_ROOT / "scripts" / "agentic_issue.py"),
                        "guard",
                    ],
                    env={**os.environ, **self.environment, "GITHUB_REF": ref},
                    capture_output=True,
                    text=True,
                    timeout=30,
                    check=False,
                )
                self.assertEqual(result.returncode, expected, result.stderr)
                if expected:
                    self.assertIn(
                        "requires the declared manual issue-fix workflow", result.stderr
                    )

    def test_only_declared_manual_workflow_can_select_unattended_mode(self):
        self.assertEqual(agentic_issue.require_workflow(self.environment), 2595)
        self.assertIsNone(
            agentic_issue.require_workflow(
                {**self.environment, "NVX_AGENTIC_ISSUE": ""}
            )
        )
        for key in (
            "NVX_AGENTIC_WORKFLOW",
            "GITHUB_ACTIONS",
            "GITHUB_REPOSITORY",
            "GITHUB_EVENT_NAME",
            "GITHUB_REF",
            "GITHUB_WORKFLOW_REF",
            "NVX_COPILOT_SETUP",
        ):
            with self.subTest(key=key):
                environment = {**self.environment, key: "other"}
                self.assertFalse(agentic_issue.workflow_mode(environment))
                with self.assertRaises(agentic_issue.ScriptError):
                    agentic_issue.require_workflow(environment)
        for value in (" ", "0", "-1", "1; echo bad", "1\n"):
            with self.subTest(issue=value):
                with self.assertRaises(agentic_issue.ScriptError):
                    agentic_issue.require_workflow(
                        {**self.environment, "NVX_AGENTIC_ISSUE": value}
                    )
        for name in ("nvx-fix-issue", "nvx-reproduce-bug"):
            skill = (
                BuildConstants.REPO_ROOT / ".github" / "skills" / name / "SKILL.md"
            ).read_text(encoding="utf-8")
            self.assertIn("python3 scripts/agentic_issue.py guard", skill)
            self.assertIn("workflows/shared/issue-fix.md", skill)
            self.assertIn(
                "`NVX_COPILOT_SETUP` is set or `GITHUB_ACTIONS` is `true`", skill
            )

    def test_issue_eligibility_accepts_unlabelled_tasks_and_bugs_only(self):
        for kind in ("Task", "Bug"):
            self.assertEqual(
                agentic_issue.eligible_issue(
                    {**self.issue, "type": {"name": kind}}, 2595
                )["type"],
                {"name": kind},
            )
        overrides: tuple[dict[str, object], ...] = (
            {"number": 1},
            {"state": "closed"},
            {"type": None},
            {"type": {"name": "Feature"}},
            {"pull_request": {}},
        )
        for override in overrides:
            with self.subTest(override=override):
                with self.assertRaises(agentic_issue.ScriptError):
                    agentic_issue.eligible_issue({**self.issue, **override}, 2595)

    def test_trial_guard_requires_exact_identity_and_explicit_issue(self):
        environment = {
            **self.environment,
            "GITHUB_REF": TRIAL_REF,
            "GITHUB_WORKFLOW_REF": (
                f"microsoft/nvx/{agentic_issue.WORKFLOW}@{TRIAL_REF}"
            ),
        }
        self.assertEqual(agentic_issue.require_workflow(environment), 2595)
        for ref in (
            "refs/heads/agentic-test/another-trial",
            "refs/heads/agentic-test/nested/trial",
        ):
            with self.subTest(ref=ref):
                self.assertEqual(
                    agentic_issue.require_workflow(
                        {
                            **environment,
                            "GITHUB_REF": ref,
                            "GITHUB_WORKFLOW_REF": (
                                f"microsoft/nvx/{agentic_issue.WORKFLOW}@{ref}"
                            ),
                        }
                    ),
                    2595,
                )
        with self.assertRaisesRegex(agentic_issue.ScriptError, "explicit issue"):
            agentic_issue.require_workflow({**environment, "NVX_AGENTIC_ISSUE": ""})
        for override in (
            {"GITHUB_REF": "refs/heads/af/other"},
            {"GITHUB_REF": "refs/heads/agentic-test"},
            {"GITHUB_REF": "refs/heads/agentic-test/"},
            {"GITHUB_REF": "refs/heads/agentic-testing/dec17"},
            {"GITHUB_REF": "refs/tags/agentic-test/dec17"},
            {"GITHUB_WORKFLOW_REF": self.environment["GITHUB_WORKFLOW_REF"]},
            {"GITHUB_REPOSITORY": "other/nvx"},
            {"GITHUB_EVENT_NAME": "push"},
        ):
            with self.subTest(override=override):
                self.assertFalse(
                    agentic_issue.workflow_mode({**environment, **override})
                )

    def test_trial_stages_branch_tooling_but_prepares_patch_from_dev(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "repo"
            root.mkdir()
            tools = Path(directory) / "tools"
            context = Path(directory) / "context.json"
            for args in (
                ("git", "init", "--quiet"),
                ("git", "config", "user.name", "Test"),
                ("git", "config", "user.email", "test@example.invalid"),
                ("git", "remote", "add", "origin", "https://github.com/microsoft/nvx"),
            ):
                agentic_issue.command(root, *args)
            scripts = root / "scripts"
            scripts.mkdir()
            (root / "openvmm").mkdir()
            helper = scripts / "agentic_issue.py"
            helper.write_text("dev helper\n", encoding="utf-8")
            package = scripts / "nvx_tools"
            shutil.copytree(
                BuildConstants.REPO_ROOT / "scripts" / "nvx_tools",
                package,
                ignore=shutil.ignore_patterns("__pycache__", "*.pyc"),
            )
            agentic_issue.command(root, "git", "add", "scripts/agentic_issue.py")
            agentic_issue.command(root, "git", "add", "scripts/nvx_tools")
            agentic_issue.command(
                root,
                "git",
                "update-index",
                "--add",
                "--cacheinfo",
                "160000",
                "a" * 40,
                "openvmm",
            )
            agentic_issue.command(
                root, "git", "-c", "commit.gpgsign=false", "commit", "-qm", "base"
            )
            base = agentic_issue.command(root, "git", "rev-parse", "HEAD")
            agentic_issue.command(
                root, "git", "update-ref", "refs/remotes/origin/dev", base
            )
            trial_helper = (
                BuildConstants.REPO_ROOT / "scripts" / "agentic_issue.py"
            ).read_text(encoding="utf-8")
            helper.write_text(trial_helper, encoding="utf-8")
            agentic_issue.command(root, "git", "add", "scripts/agentic_issue.py")
            agentic_issue.command(
                root,
                "git",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "trial tooling",
            )
            revision = agentic_issue.command(root, "git", "rev-parse", "HEAD")
            environment = {
                **self.environment,
                "GITHUB_REF": TRIAL_REF,
                "GITHUB_WORKFLOW_REF": (
                    f"microsoft/nvx/{agentic_issue.WORKFLOW}@{TRIAL_REF}"
                ),
                "GITHUB_SHA": revision,
            }
            with (
                mock.patch.object(agentic_issue, "TRIAL_TOOLS", tools),
                mock.patch.object(agentic_issue, "CONTEXT", context),
                mock.patch.object(agentic_issue, "api", return_value=self.issue),
                mock.patch.object(agentic_issue, "pages", return_value=[]),
            ):
                agentic_issue.prepare_trial(root, environment)
            self.assertEqual(
                (tools / "scripts" / "agentic_issue.py").read_text(encoding="utf-8"),
                trial_helper,
            )
            self.assertEqual(helper.read_text(encoding="utf-8"), "dev helper\n")
            self.assertEqual(
                agentic_issue.command(root, "git", "rev-parse", "HEAD"), base
            )
            (root / "doc").mkdir()
            (root / "doc" / "trial.md").write_text("Issue fix\n", encoding="utf-8")
            for operation in ("guard", "check"):
                result = subprocess.run(
                    [
                        sys.executable,
                        "-S",
                        str(tools / "scripts" / "agentic_issue.py"),
                        operation,
                    ],
                    cwd=root,
                    env={**os.environ, **environment, "GITHUB_WORKSPACE": str(root)},
                    capture_output=True,
                    text=True,
                    check=False,
                    timeout=30,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
            agentic_issue.check_patch(root)
            changed_path = (Path("doc") / "trial.md").as_posix()
            agentic_issue.command(root, "git", "add", changed_path)
            agentic_issue.command(
                root, "git", "-c", "commit.gpgsign=false", "commit", "-qm", "issue fix"
            )
            self.assertEqual(
                agentic_issue.command(root, "git", "diff", "--name-only", "origin/dev"),
                changed_path,
            )

    def test_trial_rejects_dirty_wrong_revision_or_changed_pin_before_switching(self):
        environment = {
            **self.environment,
            "GITHUB_REF": TRIAL_REF,
            "GITHUB_WORKFLOW_REF": (
                f"microsoft/nvx/{agentic_issue.WORKFLOW}@{TRIAL_REF}"
            ),
            "GITHUB_SHA": "a" * 40,
        }
        for responses, message in (
            (["https://github.com/microsoft/nvx", " M file"], "clean checkout"),
            (["https://github.com/microsoft/nvx", "", "b" * 40], "dispatched revision"),
            (
                ["https://github.com/microsoft/nvx", "", "a" * 40, "b" * 40, "c" * 40],
                "same OpenVMM pin",
            ),
        ):
            with self.subTest(message=message):
                with (
                    mock.patch.object(
                        agentic_issue, "command", side_effect=responses
                    ) as commands,
                    mock.patch.object(agentic_issue.shutil, "copytree") as copy,
                ):
                    with self.assertRaisesRegex(agentic_issue.ScriptError, message):
                        agentic_issue.prepare_trial(Path("."), environment)
                    copy.assert_not_called()
                    self.assertFalse(
                        any("switch" in call.args for call in commands.call_args_list)
                    )

    def test_candidates_prioritize_preserved_work_and_keep_oldest_first(self):
        issues = [
            {**self.issue, "number": 1},
            {**self.issue, "number": 2, "type": {"name": "Bug"}},
            {**self.issue, "number": 3},
            {**self.issue, "number": 4},
            {**self.issue, "number": 5, "pull_request": {}},
            {**self.issue, "number": 6, "type": {"name": "Feature"}},
            {**self.issue, "number": 7, "type": None},
            {**self.issue, "number": 8, "state": "closed"},
            {**self.issue, "number": 9},
        ]
        refs = [
            {
                "ref": f"refs/heads/{agentic_issue.BRANCH_PREFIX}issue-{number}-123-1",
                "object": {"sha": "b" * 40},
            }
            for number in (4, 2)
        ]
        linked = {
            "event": "cross-referenced",
            "source": {"issue": {"pull_request": {"url": "existing"}}},
        }
        with (
            mock.patch.object(
                agentic_issue,
                "pages",
                side_effect=[refs, issues, [], [], [], [], [linked]],
            ) as pages,
            mock.patch.object(agentic_issue, "api", return_value={"cached": True}),
        ):
            choices = agentic_issue.candidates(Path("."))
        self.assertEqual([issue["number"] for issue in choices], [2, 4, 1, 3])
        self.assertEqual(choices[0]["commit"], {"cached": True})
        self.assertEqual(choices[0]["duplicate_review"], self.review)
        pages.assert_any_call(
            Path("."), "issues?state=open&sort=created&direction=asc&per_page=100"
        )

    def test_manual_pr_links_block_candidates_and_explicit_preparation(self):
        connected = {"event": "connected", "node_id": "connection"}
        for endpoint in ("source", "subject"):
            with self.subTest(endpoint=endpoint):
                node = {
                    "source": {"__typename": "Issue"},
                    "subject": {"__typename": "Issue"},
                }
                node[endpoint] = {"__typename": "PullRequest"}

                def command(
                    _root: Path,
                    *args: str,
                    node: dict[str, dict[str, str]] = node,
                ) -> str:
                    if args[:3] == ("gh", "api", "graphql"):
                        self.assertIn("id=connection", args)
                        return json.dumps({"data": {"node": node}})
                    if args[:4] == ("git", "remote", "get-url", "origin"):
                        return "https://github.com/microsoft/nvx"
                    return "a" * 40 if args[:2] == ("git", "rev-parse") else ""

                with (
                    mock.patch.object(agentic_issue, "command", side_effect=command),
                    mock.patch.object(
                        agentic_issue,
                        "pages",
                        side_effect=[[], [self.issue], [connected]],
                    ),
                ):
                    self.assertEqual(agentic_issue.candidates(Path(".")), [])
                with (
                    mock.patch.object(
                        agentic_issue, "command", side_effect=command
                    ) as commands,
                    mock.patch.object(agentic_issue, "api", return_value=self.issue),
                    mock.patch.object(agentic_issue, "pages", return_value=[connected]),
                ):
                    with self.assertRaisesRegex(
                        agentic_issue.ScriptError, "already references"
                    ):
                        agentic_issue.prepare(Path("."), self.environment)
                    self.assertFalse(
                        any("switch" in call.args for call in commands.call_args_list)
                    )

    def test_manual_issue_links_do_not_count_as_prs_and_lookup_errors_propagate(self):
        connected = {"event": "connected", "node_id": "connection"}
        response = {
            "data": {
                "node": {
                    "source": {"__typename": "Issue"},
                    "subject": {"__typename": "Issue"},
                }
            }
        }
        with (
            mock.patch.object(agentic_issue, "pages", return_value=[connected]),
            mock.patch.object(
                agentic_issue, "command", return_value=json.dumps(response)
            ) as command,
        ):
            self.assertFalse(agentic_issue.has_linked_pr(Path("."), 2595))
            command.side_effect = agentic_issue.ScriptError("rate limit")
            with self.assertRaisesRegex(agentic_issue.ScriptError, "rate limit"):
                agentic_issue.has_linked_pr(Path("."), 2595)

    def test_automatic_preparation_waits_for_selection_and_allows_no_work(self):
        def git(_root: Path, *args: str) -> str:
            if args[:4] == ("git", "remote", "get-url", "origin"):
                return "https://github.com/microsoft/nvx.git"
            return "a" * 40 if args[:2] == ("git", "rev-parse") else ""

        with tempfile.TemporaryDirectory() as directory:
            context = Path(directory) / "context.json"
            environment = {**self.environment, "NVX_AGENTIC_ISSUE": ""}
            with (
                mock.patch.object(
                    agentic_issue, "command", side_effect=git
                ) as commands,
                mock.patch.object(agentic_issue, "CONTEXT", context),
            ):
                candidate_sets: tuple[list[dict[str, object]], ...] = (
                    [],
                    [{**self.issue, "branches": [], "duplicate_review": self.review}],
                )
                for choices in candidate_sets:
                    with self.subTest(count=len(choices)):
                        with (
                            mock.patch.object(
                                agentic_issue, "candidates", return_value=choices
                            ),
                            mock.patch("builtins.print") as output,
                        ):
                            agentic_issue.prepare(Path(directory), environment)
                        self.assertEqual(
                            json.loads(context.read_text(encoding="utf-8")),
                            {"candidates": choices},
                        )
                        self.assertNotIn(self.issue["body"], str(output.call_args_list))
                self.assertFalse(
                    any("switch" in call.args for call in commands.call_args_list)
                )
                with (
                    mock.patch.object(agentic_issue, "api") as api,
                    mock.patch.object(agentic_issue, "pages") as pages,
                ):
                    agentic_issue.prepare(Path(directory), environment, 2595)
                    api.assert_not_called()
                    pages.assert_not_called()
                self.assertEqual(
                    json.loads(context.read_text(encoding="utf-8"))["number"], 2595
                )
                self.review_search.assert_not_called()

    def test_selection_cannot_replace_override_or_escape_candidate_list(self):
        with tempfile.TemporaryDirectory() as directory:
            context = Path(directory) / "context.json"
            context.write_text('{"candidates": []}', encoding="utf-8")
            with (
                mock.patch.object(agentic_issue, "CONTEXT", context),
                mock.patch.object(agentic_issue, "api") as api,
            ):
                with self.assertRaisesRegex(agentic_issue.ScriptError, "explicitly"):
                    agentic_issue.prepare(Path(directory), self.environment, 1)
                with self.assertRaisesRegex(agentic_issue.ScriptError, "candidates"):
                    agentic_issue.prepare(
                        Path(directory),
                        {**self.environment, "NVX_AGENTIC_ISSUE": ""},
                        2595,
                    )
                api.assert_not_called()

    def test_preparation_rejects_other_repository_urls_before_api_access(self):
        for origin in (
            "https://github.com/microsoft/other.git",
            "https://github.com/microsoft/nvx.git/other",
            "https://github.com/microsoft/nvx.git.evil",
            "https://github.com.evil/microsoft/nvx.git",
            "https://user:token@github.com/microsoft/nvx.git",
        ):
            with self.subTest(origin=origin):
                with (
                    mock.patch.object(agentic_issue, "command", return_value=origin),
                    mock.patch.object(agentic_issue, "api") as api,
                ):
                    with self.assertRaisesRegex(agentic_issue.ScriptError, "origin"):
                        agentic_issue.prepare(Path("."), self.environment)
                    api.assert_not_called()

    def test_automatic_search_failure_is_not_reported_as_no_work(self):
        with mock.patch.object(
            agentic_issue,
            "pages",
            side_effect=[[], agentic_issue.ScriptError("rate limit")],
        ):
            with self.assertRaisesRegex(agentic_issue.ScriptError, "rate limit"):
                agentic_issue.candidates(Path("."))

    def test_duplicate_search_failure_stops_explicit_preparation_before_branch_creation(
        self,
    ):
        def git(_root: Path, *args: str) -> str:
            if args[:4] == ("git", "remote", "get-url", "origin"):
                return "https://github.com/microsoft/nvx"
            return "a" * 40 if args[:2] == ("git", "rev-parse") else ""

        self.review_search.side_effect = agentic_issue.ScriptError("search incomplete")
        with (
            mock.patch.object(agentic_issue, "command", side_effect=git) as commands,
            mock.patch.object(agentic_issue, "api", return_value=self.issue),
            mock.patch.object(agentic_issue, "pages", return_value=[]),
        ):
            with self.assertRaisesRegex(agentic_issue.ScriptError, "search incomplete"):
                agentic_issue.prepare(Path("."), self.environment)
        self.assertFalse(any("switch" in call.args for call in commands.call_args_list))

    def test_preparation_does_not_duplicate_linked_prs_or_expose_issue_contents(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            context = root / "context.json"

            def git(_root: Path, *args: str) -> str:
                if args[:4] == ("git", "remote", "get-url", "origin"):
                    return "https://github.com/microsoft/nvx"
                if args[:2] == ("git", "rev-parse"):
                    return "a" * 40
                return ""

            linked = {
                "event": "cross-referenced",
                "source": {"issue": {"pull_request": {"url": "existing"}}},
            }
            with (
                mock.patch.object(
                    agentic_issue, "command", side_effect=git
                ) as commands,
                mock.patch.object(agentic_issue, "api", return_value=self.issue),
                mock.patch.object(agentic_issue, "pages", return_value=[linked]),
                mock.patch.object(agentic_issue, "CONTEXT", context),
            ):
                with self.assertRaisesRegex(
                    agentic_issue.ScriptError, "already references"
                ):
                    agentic_issue.prepare(root, self.environment)
                self.assertFalse(context.exists())
                self.assertFalse(
                    any("switch" in call.args for call in commands.call_args_list)
                )
                with mock.patch.object(agentic_issue, "pages", return_value=[]):
                    with mock.patch("builtins.print") as output:
                        agentic_issue.prepare(root, self.environment)
                saved = json.loads(context.read_text(encoding="utf-8"))
                self.assertEqual(saved["body"], self.issue["body"])
                self.assertEqual(saved["duplicate_review"], self.review)
                self.assertEqual(
                    saved["branch"], "agents/agentic-fix-issue/issue-2595-123-1"
                )
                self.assertNotIn(self.issue["body"], str(output.call_args_list))

    def test_resume_refuses_unverified_or_other_author_branches(self):
        ref = {
            "ref": "refs/heads/agents/agentic-fix-issue/issue-2595-122-1",
            "object": {"sha": "b" * 40},
        }

        def git(_root: Path, *args: str) -> str:
            if args[:4] == ("git", "remote", "get-url", "origin"):
                return "https://github.com/microsoft/nvx"
            return "a" * 40 if args[:2] == ("git", "rev-parse") else ""

        for author, verified in (
            ("someone-else", True),
            ("github-actions[bot]", False),
        ):
            with self.subTest(author=author, verified=verified):
                commit = {
                    "author": {"login": author},
                    "commit": {
                        "verification": {"verified": verified},
                        "message": "Agentic-Workflow: agentic-fix-issue\nAgentic-Issue: 2595\n",
                    },
                }
                with (
                    mock.patch.object(
                        agentic_issue, "command", side_effect=git
                    ) as commands,
                    mock.patch.object(
                        agentic_issue, "api", side_effect=[self.issue, commit]
                    ),
                    mock.patch.object(agentic_issue, "pages", side_effect=[[], [ref]]),
                ):
                    with self.assertRaisesRegex(agentic_issue.ScriptError, "ownership"):
                        agentic_issue.prepare(Path("."), self.environment)
                    self.assertFalse(
                        any("fetch" in call.args for call in commands.call_args_list)
                    )

    def test_patch_scope_rejects_protected_paths_untracked_files_and_deletions(self):
        for paths, untracked, deleted in (
            ("openvmm", "", ""),
            ("data/test.csv", "", ""),
            (".github/workflows/ci.yml", "", ""),
            ("scripts/agentic_issue.py", "", ""),
            ("doc/usage.md", "secret.txt", ""),
            ("doc/usage.md", "", "doc/usage.md"),
        ):
            with self.subTest(paths=paths, untracked=untracked):
                with mock.patch.object(
                    agentic_issue, "command", side_effect=[paths, untracked, deleted]
                ):
                    with self.assertRaises(agentic_issue.ScriptError):
                        agentic_issue.check_patch(Path("."))
        with mock.patch.object(
            agentic_issue,
            "command",
            side_effect=[
                "nvx/src/host/test.rs\ndoc/usage.md",
                "scripts/test_new.py",
                "",
            ],
        ):
            agentic_issue.check_patch(Path("."))

    def test_resume_uses_only_verified_patch_without_overwriting_remote(self):
        prefix = "refs/heads/agents/agentic-fix-issue/issue-2595-"
        ref = {"ref": prefix + "122-1", "object": {"sha": "b" * 40}}
        commit = {
            "author": {"login": "github-actions[bot]"},
            "commit": {
                "verification": {"verified": True},
                "message": "ci: small fix\n\nAgentic-Workflow: agentic-fix-issue\nAgentic-Issue: 2595",
            },
        }

        def git(_root: Path, *args: str) -> str:
            if args[:4] == ("git", "remote", "get-url", "origin"):
                return "https://github.com/microsoft/nvx"
            return "a" * 40 if args[:2] == ("git", "rev-parse") else ""

        with tempfile.TemporaryDirectory() as directory:
            context = Path(directory) / "context.json"
            context.write_text(
                json.dumps(
                    {
                        "candidates": [
                            {
                                **self.issue,
                                "branches": [ref],
                                "commit": commit,
                                "duplicate_review": self.review,
                            }
                        ]
                    }
                ),
                encoding="utf-8",
            )
            with (
                mock.patch.object(
                    agentic_issue, "command", side_effect=git
                ) as commands,
                mock.patch.object(agentic_issue, "api") as api,
                mock.patch.object(agentic_issue, "pages") as pages,
                mock.patch.object(agentic_issue, "CONTEXT", context),
            ):
                agentic_issue.prepare(
                    Path(directory),
                    {**self.environment, "NVX_AGENTIC_ISSUE": ""},
                    2595,
                )
                api.assert_not_called()
                pages.assert_not_called()
            commands.assert_any_call(
                Path(directory), "git", "merge", "--ff-only", "b" * 40
            )
            self.assertFalse(
                any("push" in call.args for call in commands.call_args_list)
            )
            self.assertEqual(
                json.loads(context.read_text(encoding="utf-8"))["resumed"], ref["ref"]
            )

    def test_preparation_and_patch_check_in_disposable_git_repository(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for args in (
                ("git", "init", "--quiet"),
                ("git", "config", "user.name", "Test"),
                ("git", "config", "user.email", "test@example.invalid"),
                (
                    "git",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "test base",
                ),
                ("git", "remote", "add", "origin", "https://github.com/microsoft/nvx"),
                ("git", "update-ref", "refs/remotes/origin/dev", "HEAD"),
            ):
                agentic_issue.command(root, *args)
            for kind in ("Task", "Bug"):
                with self.subTest(kind=kind):
                    agentic_issue.command(
                        root,
                        "git",
                        "remote",
                        "set-url",
                        "origin",
                        "https://github.com/microsoft/nvx"
                        + (".git" if kind == "Bug" else ""),
                    )
                    environment = {
                        **self.environment,
                        "GITHUB_RUN_ATTEMPT": "1" if kind == "Task" else "2",
                    }
                    context = root.parent / (root.name + "-context.json")
                    self.addCleanup(context.unlink, missing_ok=True)
                    with (
                        mock.patch.object(
                            agentic_issue,
                            "api",
                            return_value={**self.issue, "type": {"name": kind}},
                        ),
                        mock.patch.object(agentic_issue, "pages", return_value=[]),
                        mock.patch.object(agentic_issue, "CONTEXT", context),
                    ):
                        agentic_issue.prepare(root, environment)
                    saved = json.loads(context.read_text(encoding="utf-8"))
                    self.assertEqual(
                        agentic_issue.command(root, "git", "branch", "--show-current"),
                        saved["branch"],
                    )
                    agentic_issue.check_patch(root)
                    (root / "scripts").mkdir(exist_ok=True)
                    forbidden = root / "scripts" / "agentic_issue.py"
                    forbidden.write_text(
                        "outside publication scope\n", encoding="utf-8"
                    )
                    with self.assertRaisesRegex(agentic_issue.ScriptError, "allowlist"):
                        agentic_issue.check_patch(root)
                    forbidden.unlink()

    def test_compiled_issue_workflow_is_manual_without_custom_settings(self):
        workflows = BuildConstants.REPO_ROOT / ".github" / "workflows"
        source = (workflows / "agentic-fix-issue.md").read_text(encoding="utf-8")
        definition = yaml.safe_load(frontmatter(source))
        self.assertEqual(set(definition[True]), {"workflow_dispatch", "admission"})
        self.assertFalse(
            definition[True]["workflow_dispatch"]["inputs"]["issue"]["required"]
        )
        self.assertEqual(
            definition["if"],
            "github.repository == 'microsoft/nvx' && "
            "(github.ref == 'refs/heads/dev' || "
            "startsWith(github.ref, 'refs/heads/agentic-test/'))",
        )
        self.assertNotIn("secrets.", source)
        self.assertNotIn("vars.", source)
        compiled = yaml.safe_load(
            (workflows / "agentic-fix-issue.lock.yml").read_text(encoding="utf-8")
        )
        self.assertEqual(compiled["permissions"], {})
        for name in ("agent", "detection"):
            execution = next(
                step
                for step in compiled["jobs"][name]["steps"]
                if step.get("name")
                in {"Execute GitHub Copilot CLI", "Execute threat detection with AWF"}
            )
            self.assertIn('GH_AW_MAX_AI_CREDITS="-1"', execution["run"])
            self.assertEqual(
                execution["env"]["GH_AW_MAX_TURNS"],
                "${{ vars.GH_AW_DEFAULT_MAX_TURNS || '' }}",
            )
        self.assertIn(
            "needs.agent.result == 'success'",
            compiled["jobs"]["safe_outputs"]["if"],
        )
        expected_writes: dict[str, set[str]] = {
            "activation": {"id-token"},
            "agent": {"copilot-requests"},
            "detection": {"copilot-requests"},
            "safe_outputs": {"contents", "issues", "pull-requests"},
            "conclusion": {"contents", "id-token", "pull-requests"},
            "pre_activation": set(),
            "validation": set(),
        }
        for name, job in compiled["jobs"].items():
            with self.subTest(job=name):
                self.assertNotIn("environment", job)
                self.assertEqual(
                    {
                        key
                        for key, value in job.get("permissions", {}).items()
                        if value == "write"
                    },
                    expected_writes[name],
                )
                self.assertNotIn("GH_AW_CI_TRIGGER_TOKEN", json.dumps(job))
        agent_steps = compiled["jobs"]["agent"]["steps"]
        self.assertNotIn("GH_TOKEN", compiled["jobs"]["agent"]["env"])
        preparation = next(
            step for step in agent_steps if step.get("name") == "Prepare selected issue"
        )
        self.assertEqual(preparation["env"]["GH_TOKEN"], "${{ github.token }}")
        python_selection = next(
            step
            for step in agent_steps
            if step.get("name") == "Select prepared Python environment"
        )
        self.assertEqual(
            python_selection["env"]["NVX_AGENTIC_PYTHON"],
            "${{ steps.nvx-environment.outputs.python }}",
        )
        names = [step.get("name") for step in agent_steps]
        self.assertLess(
            names.index("Check agent preflight"), names.index("Prepare selected issue")
        )
        self.assertLess(
            names.index("Select prepared Python environment"),
            names.index("Prepare selected issue"),
        )
        self.assertLess(
            names.index("Execute GitHub Copilot CLI"),
            names.index("Check final issue patch scope"),
        )
        upload = next(
            step for step in agent_steps if step.get("name") == "Upload validation logs"
        )
        self.assertEqual(upload["if"], "always()")
        self.assertEqual(upload["with"]["name"], "nvx-validation")
        self.assertEqual(
            upload["with"]["path"], "${{ env.NVX_AGENTIC_VALIDATION_DIR }}/"
        )
        procedure = (workflows / "shared" / "issue-fix.md").read_text(encoding="utf-8")
        self.assertIn("Approve workflows to run", procedure)
        self.assertIn("prepare --issue NUMBER", procedure)
        self.assertIn("test-microvm --backend kvm --scenario NAME", procedure)
        self.assertIn("If a required KVM check fails or cannot run", procedure)
        self.assertIn("report incomplete work without\nrequesting a PR", procedure)

    @unittest.skipUnless(sys.platform == "linux", "uses the Linux runner interpreter")
    def test_final_scope_check_survives_removed_virtualenv_executable(self):
        source = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "agentic-fix-issue.md"
        ).read_text(encoding="utf-8")
        step = next(
            item
            for item in yaml.safe_load(frontmatter(source))["post-steps"]
            if item["name"] == "Check final issue patch scope"
        )
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            checkout = root / "checkout"
            checkout.mkdir()
            prepared = root / "nvx-python"
            venv.EnvBuilder(with_pip=False, symlinks=True).create(prepared)
            for path in (prepared / "bin").iterdir():
                if path.is_symlink():
                    path.unlink()
            self.assertFalse((prepared / "bin" / "python").exists())
            for args in (
                ("git", "init", "--quiet"),
                ("git", "config", "user.name", "Test"),
                ("git", "config", "user.email", "test@example.invalid"),
                (
                    "git",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "test base",
                ),
                ("git", "update-ref", "refs/remotes/origin/dev", "HEAD"),
            ):
                agentic_issue.command(checkout, *args)
            environment = {
                **os.environ,
                **self.environment,
                "GITHUB_WORKSPACE": str(checkout),
                "NVX_AGENTIC_HELPER": str(
                    BuildConstants.REPO_ROOT / "scripts" / "agentic_issue.py"
                ),
                "NVX_AGENTIC_PYTHON": str(prepared / "bin" / "python"),
                "PATH": f"{prepared}/bin:{os.environ['PATH']}",
            }
            for protected in (False, True):
                with self.subTest(protected=protected):
                    if protected:
                        (checkout / "protected.txt").write_text(
                            "outside publication scope\n", encoding="utf-8"
                        )
                    result = subprocess.run(
                        ["bash", "-c", step["run"]],
                        cwd=checkout,
                        env=environment,
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual(
                        result.returncode, 1 if protected else 0, result.stderr
                    )
                    if protected:
                        self.assertIn("outside the issue-fix allowlist", result.stderr)


class AgenticValidationTests(unittest.TestCase):
    def candidate(
        self,
        directory: Path,
        *,
        object_pack: bool = False,
        forbidden: bool = False,
        delete: bool = False,
    ):
        source = directory / "source"
        checkout = directory / "checkout"
        artifacts = directory / "artifacts"
        source.mkdir()
        artifacts.mkdir()
        git = agentic_issue.command
        git(source, "git", "init", "--quiet", "--initial-branch=dev")
        git(source, "git", "config", "user.name", "Test")
        git(source, "git", "config", "user.email", "test@example.invalid")
        git(source, "git", "config", "commit.gpgsign", "false")
        (source / "doc").mkdir()
        page = source / "doc" / "example.md"
        page.write_text("base\n", encoding="utf-8")
        git(source, "git", "add", str(page.relative_to(source)))
        git(source, "git", "commit", "--quiet", "-m", "docs: base")
        base = git(source, "git", "rev-parse", "HEAD")
        git(
            directory,
            "git",
            "clone",
            "--quiet",
            "--no-local",
            str(source),
            str(checkout),
        )
        branch = "agents/agentic-fix-issue/issue-2595-123-1"
        git(source, "git", "checkout", "--quiet", "-b", branch)
        changed = source / "protected.txt" if forbidden else page
        if delete:
            changed.unlink()
        else:
            changed.write_text("candidate\n", encoding="utf-8")
        git(source, "git", "add", "--", str(changed))
        git(source, "git", "commit", "--quiet", "-m", "docs: candidate")
        tip = git(source, "git", "rev-parse", "HEAD")
        bundle = artifacts / "aw-agents-agentic-fix-issue-issue-2595-123-1.bundle"
        if object_pack:
            pack = subprocess.run(
                [
                    "git",
                    "pack-objects",
                    "--stdout",
                    "--revs",
                    "--window=0",
                    "--no-reuse-delta",
                    "--no-reuse-object",
                ],
                cwd=source,
                input=f"{tip}\n^{base}\n".encode(),
                capture_output=True,
                check=True,
            ).stdout
            preview = b"native recovery preview\n"
            bundle.with_suffix(".patch").write_bytes(preview)
            metadata = {
                "tip": tip,
                "objectFormat": "sha1",
                "packHash": hashlib.sha256(pack).hexdigest(),
                "previewHash": hashlib.sha256(preview).hexdigest(),
            }
            bundle.write_bytes(
                agentic_validation.OBJECT_PACK_MAGIC
                + json.dumps(metadata).encode()
                + b"\n"
                + pack
            )
        else:
            git(
                source,
                "git",
                "bundle",
                "create",
                str(bundle),
                f"{base}..refs/heads/{branch}",
            )
        return checkout, artifacts, base, tip

    def test_native_transports_restore_the_saved_commit_not_a_moving_branch(self):
        for object_pack in (False, True):
            with (
                self.subTest(object_pack=object_pack),
                tempfile.TemporaryDirectory() as directory,
            ):
                root = Path(directory)
                checkout, artifacts, base, tip = self.candidate(
                    root, object_pack=object_pack
                )
                source = root / "source"
                (source / "doc" / "example.md").write_text(
                    "later change\n", encoding="utf-8"
                )
                agentic_issue.command(
                    source, "git", "commit", "--quiet", "-am", "docs: later"
                )
                self.assertEqual(
                    agentic_validation.restore_candidate(checkout, artifacts),
                    (base, tip),
                )
                self.assertEqual(
                    agentic_issue.command(checkout, "git", "rev-parse", "HEAD"), tip
                )
                self.assertEqual(
                    (checkout / "doc" / "example.md").read_text(encoding="utf-8"),
                    "candidate\n",
                )

    def test_corrupt_missing_and_ambiguous_transport_is_rejected(self):
        for invalid in ("pack", "preview", "missing", "ambiguous", "oversize"):
            with (
                self.subTest(invalid=invalid),
                tempfile.TemporaryDirectory() as directory,
            ):
                checkout, artifacts, base, _ = self.candidate(
                    Path(directory), object_pack=True
                )
                bundle = next(artifacts.glob("*.bundle"))
                if invalid == "pack":
                    bundle.write_bytes(bundle.read_bytes() + b"corrupt")
                elif invalid == "preview":
                    bundle.with_suffix(".patch").write_text("changed", encoding="utf-8")
                elif invalid == "missing":
                    bundle.unlink()
                elif invalid == "ambiguous":
                    shutil.copyfile(bundle, artifacts / "aw-other.bundle")
                else:
                    with bundle.open("ab") as stream:
                        stream.truncate(agentic_validation.MAX_BUNDLE_BYTES + 1)
                with self.assertRaises(agentic_issue.ScriptError):
                    agentic_validation.restore_candidate(checkout, artifacts)
                self.assertEqual(
                    agentic_issue.command(checkout, "git", "rev-parse", "HEAD"), base
                )

    def test_scope_and_deletions_are_checked_before_checkout(self):
        for forbidden, delete, message in (
            (True, False, "allowlist"),
            (False, True, "deletions"),
        ):
            with (
                self.subTest(forbidden=forbidden, delete=delete),
                tempfile.TemporaryDirectory() as directory,
            ):
                checkout, artifacts, base, _ = self.candidate(
                    Path(directory), forbidden=forbidden, delete=delete
                )
                with self.assertRaisesRegex(agentic_issue.ScriptError, message):
                    agentic_validation.restore_candidate(checkout, artifacts)
                self.assertEqual(
                    agentic_issue.command(checkout, "git", "rev-parse", "HEAD"), base
                )

    def test_dirty_checkout_and_different_prepared_pin_are_rejected(self):
        for invalid, message in (("dirty", "clean checkout"), ("pin", "OpenVMM pins")):
            with (
                self.subTest(invalid=invalid),
                tempfile.TemporaryDirectory() as directory,
            ):
                checkout, artifacts, _, _ = self.candidate(Path(directory))
                changed = checkout / (
                    "unrelated.txt" if invalid == "dirty" else "openvmm"
                )
                changed.write_text("preserve prepared state\n", encoding="utf-8")
                if invalid == "pin":
                    agentic_issue.command(checkout, "git", "add", "openvmm")
                    agentic_issue.command(
                        checkout,
                        "git",
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.invalid",
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "--quiet",
                        "-m",
                        "test: different prepared pin",
                    )
                head = agentic_issue.command(checkout, "git", "rev-parse", "HEAD")
                with self.assertRaisesRegex(agentic_issue.ScriptError, message):
                    agentic_validation.restore_candidate(checkout, artifacts)
                self.assertEqual(
                    agentic_issue.command(checkout, "git", "rev-parse", "HEAD"), head
                )

    def test_compiled_publication_requires_validation_only_for_pr_requests(self):
        compiled = yaml.safe_load(
            (
                BuildConstants.REPO_ROOT
                / ".github"
                / "workflows"
                / "agentic-fix-issue.lock.yml"
            ).read_text(encoding="utf-8")
        )
        jobs = compiled["jobs"]
        validator = jobs["validation"]
        self.assertEqual(validator["permissions"], {"contents": "read"})
        self.assertEqual(set(validator["needs"]), {"agent", "detection"})
        self.assertIn(
            "needs.detection.outputs.detection_success == 'true'", validator["if"]
        )
        self.assertIn("validation", jobs["safe_outputs"]["needs"])
        self.assertIn("validation", jobs["conclusion"]["needs"])
        condition = (
            jobs["safe_outputs"]["if"].replace("&&", " and ").replace("||", " or ")
        )
        condition = re.sub(r"!(?!=)", " not ", condition)
        for requested in (False, True):
            for result in ("success", "failure", "skipped", "cancelled"):
                for detection in ("success", "failure"):
                    with self.subTest(
                        requested=requested, validation=result, detection=detection
                    ):
                        needs = SimpleNamespace(
                            agent=SimpleNamespace(
                                result="success",
                                outputs=SimpleNamespace(
                                    output_types=json.dumps(
                                        ["create_pull_request"]
                                        if requested
                                        else ["noop"]
                                    )
                                ),
                            ),
                            detection=SimpleNamespace(result=detection),
                            validation=SimpleNamespace(result=result),
                        )
                        allowed = eval(
                            condition.strip(),
                            {
                                "__builtins__": {},
                                "needs": needs,
                                "cancelled": lambda: False,
                                "contains": str.__contains__,
                            },
                        )
                        self.assertEqual(
                            allowed,
                            detection == "success"
                            and (not requested or result == "success"),
                        )
        handler = next(
            step
            for step in jobs["safe_outputs"]["steps"]
            if "GH_AW_SAFE_OUTPUTS_HANDLER_CONFIG" in step.get("env", {})
        )
        config = json.loads(handler["env"]["GH_AW_SAFE_OUTPUTS_HANDLER_CONFIG"])[
            "create_pull_request"
        ]
        self.assertTrue(config["signed_commits"])
        self.assertEqual(config["base_branch"], "dev")
        self.assertEqual(config["max_patch_size"], 128)
        self.assertEqual(config["max_patch_files"], 20)
        self.assertEqual(config["protected_files_policy"], "blocked")
        self.assertEqual(
            config["allowed_files"],
            [
                "scripts/nvx_tools/**",
                "scripts/test_*.py",
                "nvx/src/**",
                "nvx/tests/**",
                "doc/**",
            ],
        )
        self.assertIn("Required local gates passed", config["body_footer"])
        checkout = next(
            step
            for step in validator["steps"]
            if step.get("name") == "Checkout validation tooling"
        )
        self.assertFalse(checkout["with"]["persist-credentials"])
        self.assertEqual(checkout["with"]["ref"], "${{ github.sha }}")
        self.assertEqual(
            next(
                step
                for step in validator["steps"]
                if step.get("name") == "Upload candidate validation logs"
            )["if"],
            "always()",
        )

    @unittest.skipUnless(sys.platform == "linux", "uses Linux runner gate shell")
    def test_gate_failures_propagate_through_logging_and_stop_later_commands(self):
        source = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "agentic-fix-issue.md"
        ).read_text(encoding="utf-8")
        gate = next(
            step
            for step in yaml.safe_load(frontmatter(source))["jobs"]["validation"][
                "steps"
            ]
            if step.get("id") == "gates"
        )
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "scripts").mkdir()
            (root / "nvx-candidate-validation").mkdir()
            for script, variable in (
                ("nvx.py", "VERIFY_EXIT"),
                ("local_gates.py", "GATE_EXIT"),
            ):
                (root / "scripts" / script).write_text(
                    f"import os\nprint('{variable} marker')\nraise SystemExit(int(os.environ['{variable}']))\n",
                    encoding="utf-8",
                )
            tools = root / "bin"
            tools.mkdir()
            cargo = tools / "cargo"
            cargo.write_text(
                '#!/bin/sh\nprintf "BUILD_EXIT marker\\n"\nexit "$BUILD_EXIT"\n',
                encoding="utf-8",
            )
            cargo.chmod(0o755)
            for verify, build, gates in ((0, 0, 0), (11, 0, 0), (0, 12, 0), (0, 0, 13)):
                with self.subTest(verify=verify, build=build, gates=gates):
                    result = subprocess.run(
                        ["bash", "-c", gate["run"]],
                        cwd=root,
                        env={
                            **os.environ,
                            "PYTHON": sys.executable,
                            "BASE": "captured-base",
                            "RUNNER_TEMP": str(root),
                            "GITHUB_WORKSPACE": str(root),
                            "GITHUB_ENV": str(root / "environment"),
                            "PATH": f"{tools}:{os.environ['PATH']}",
                            "VERIFY_EXIT": str(verify),
                            "BUILD_EXIT": str(build),
                            "GATE_EXIT": str(gates),
                        },
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual(
                        result.returncode, verify or build or gates, result.stderr
                    )
                    if verify or build:
                        self.assertNotIn("GATE_EXIT marker", result.stdout)
                    elif gates:
                        self.assertIn(
                            "GATE_EXIT marker",
                            (
                                root / "nvx-candidate-validation" / "local-gates.log"
                            ).read_text(encoding="utf-8"),
                        )

    @unittest.skipUnless(sys.platform == "linux", "uses Linux shell tracing")
    def test_failed_snapshot_keeps_trace_and_subprocess_diagnostics(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            package = root / "scripts" / "nvx_tools"
            package.mkdir(parents=True)
            (package / "__init__.py").write_text("", encoding="utf-8")
            (package / "microvm_tests.py").write_text(
                "def snapshot_probe_script(label):\n    return 'set -eu\\nprintf trace-marker\\\\n\\nexit 7\\n'\n",
                encoding="utf-8",
            )
            (root / "scripts" / "test_microvm_public_snapshot.py").write_text(
                "import subprocess, unittest\nclass PublicSnapshotTests(unittest.TestCase):\n"
                "    def test_snapshot_probe_reports_each_field_once_in_a_linux_shell(self):\n"
                "        raise subprocess.CalledProcessError(7, 'probe', output='captured-probe-marker')\n",
                encoding="utf-8",
            )
            logs = root / "logs"
            logs.mkdir()
            (logs / "local-gates.log").write_text(
                f"ERROR: snapshot ({agentic_validation.SNAPSHOT_TEST})\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(
                agentic_issue.ScriptError, "diagnostics failed"
            ):
                agentic_validation.diagnose(root, logs)
            self.assertIn(
                "+ exit 7",
                (logs / "snapshot-probe-trace.log").read_text(encoding="utf-8"),
            )
            self.assertIn(
                "Captured stdout:\ncaptured-probe-marker",
                (logs / "subprocess-errors.log").read_text(encoding="utf-8"),
            )


class UnittestDiagnosticsTests(unittest.TestCase):
    @unittest.skipUnless(sys.platform == "linux", "uses Linux shell tracing")
    def test_snapshot_shell_diagnostics_retain_trace_and_failure(self):
        source = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "workflows"
            / "shared"
            / "issue-fix.md"
        ).read_text(encoding="utf-8")
        section = source.split("### Linux snapshot shell diagnostics", 1)[1]
        command = section.split("```bash\n", 1)[1].split("```", 1)[0]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            package = root / "scripts" / "nvx_tools"
            package.mkdir(parents=True)
            (package / "__init__.py").write_text("", encoding="utf-8")
            (package / "microvm_tests.py").write_text(
                "import os\n"
                "def snapshot_probe_script(label):\n"
                "    assert label == 'host'\n"
                "    return \"set -eu\\nprintf 'snapshot-trace-marker\\\\n'\\nexit \" "
                "+ os.environ['PROBE_EXIT'] + '\\n'\n",
                encoding="utf-8",
            )
            for status in (0, 7):
                with self.subTest(status=status):
                    result = subprocess.run(
                        ["bash", "-c", command],
                        cwd=root,
                        env={
                            **os.environ,
                            "NVX_AGENTIC_PYTHON": sys.executable,
                            "NVX_AGENTIC_VALIDATION_DIR": str(root),
                            "PROBE_EXIT": str(status),
                        },
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    trace = (root / "snapshot-probe-trace.log").read_text(
                        encoding="utf-8"
                    )
                    self.assertIn("snapshot-trace-marker\n", trace)
                    self.assertIn(f"+ exit {status}", trace)
                    if status:
                        self.assertNotEqual(result.returncode, 0)
                    else:
                        self.assertEqual(result.returncode, 0, result.stderr)

    @unittest.skipUnless(sys.platform == "linux", "uses Linux filesystem permissions")
    def test_validation_logs_work_outside_read_only_agent_directory(self):
        if sys.platform == "linux" and os.geteuid() == 0:
            self.skipTest("requires an unprivileged user for read-only directories")
        source = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "workflows"
            / "shared"
            / "issue-fix.md"
        ).read_text(encoding="utf-8")
        definition = yaml.safe_load(frontmatter(source))
        prepare = next(
            step
            for step in definition["steps"]
            if step["name"] == "Prepare validation logs"
        )
        startup = source.split("```bash\n", 1)[1].split("```", 1)[0]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            agent = root / "agent"
            prepared = agent / "nvx-python"
            venv.EnvBuilder(with_pip=False).create(prepared)
            packages = root / "packages"
            packages.mkdir()
            for name in ("pip", "yaml"):
                (packages / f"{name}.py").write_text("", encoding="utf-8")
            logs = root / Path(
                definition["env"]["NVX_AGENTIC_VALIDATION_DIR"]
            ).relative_to("/tmp/gh-aw")
            environment = {
                **os.environ,
                "NVX_AGENTIC_PYTHON": str(prepared / "bin" / "python"),
                "NVX_AGENTIC_VALIDATION_DIR": str(logs),
                "PYTHONPATH": str(packages),
            }
            agent.chmod(0o555)
            try:
                result = subprocess.run(
                    ["bash", "-c", prepare["run"]],
                    env=environment,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                for writable in (True, False):
                    with self.subTest(writable=writable):
                        result = subprocess.run(
                            ["bash", "-c", startup],
                            env={
                                **environment,
                                "NVX_AGENTIC_VALIDATION_DIR": str(
                                    logs if writable else agent
                                ),
                            },
                            capture_output=True,
                            text=True,
                            check=False,
                        )
                        if writable:
                            self.assertEqual(result.returncode, 0, result.stderr)
                            self.assertEqual(
                                (logs / "runtime-preflight.log").read_text(
                                    encoding="utf-8"
                                ),
                                "NVX-VALIDATION-WRITE-OK\n",
                            )
                        else:
                            self.assertNotEqual(result.returncode, 0)
                            self.assertIn("runtime-preflight.log", result.stderr)
            finally:
                agent.chmod(0o755)

    @unittest.skipUnless(
        sys.platform == "linux", "uses Linux virtual environment paths"
    )
    def test_setup_preserves_default_and_accepts_shared_python_location(self):
        action = yaml.safe_load(
            (
                BuildConstants.REPO_ROOT
                / ".github"
                / "actions"
                / "setup-agent-environment"
                / "action.yml"
            ).read_text(encoding="utf-8")
        )
        step = next(
            item for item in action["runs"]["steps"] if item.get("id") == "python-tools"
        )
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            tools = root / "tools"
            tools.mkdir()
            bootstrap = tools / "python3"
            bootstrap.write_text(
                '#!/bin/sh\nset -eu\nmkdir -p "$3/bin"\n'
                'printf "#!/bin/sh\\nexit 0\\n" > "$3/bin/python"\n'
                'chmod +x "$3/bin/python"\n',
                encoding="utf-8",
            )
            bootstrap.chmod(0o755)
            for location in ("", str(root / "shared" / "nvx-python")):
                with self.subTest(location=location):
                    environment_file = root / "environment"
                    path_file = root / "path"
                    path_file.write_text("", encoding="utf-8")
                    environment_file.write_text("", encoding="utf-8")
                    result = subprocess.run(
                        ["bash", "-c", step["run"]],
                        env={
                            **os.environ,
                            "HOME": str(root / "home"),
                            "PATH": f"{tools}:{os.environ['PATH']}",
                            "PYTHON_ENVIRONMENT": location,
                            "GITHUB_PATH": str(path_file),
                            "GITHUB_OUTPUT": str(environment_file),
                        },
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    expected = (
                        Path(location) if location else root / "home" / ".venv" / "nvx"
                    )
                    self.assertTrue((expected / "bin" / "python").is_file())
                    self.assertEqual(
                        environment_file.read_text(encoding="utf-8"),
                        f"python={expected}/bin/python\n",
                    )
                    self.assertEqual(
                        path_file.read_text(encoding="utf-8"), f"{expected}/bin\n"
                    )

    def test_diagnostics_preserve_failures_and_print_captured_output(self):
        runner = BuildConstants.REPO_ROOT / "scripts" / "unittest_diagnostics.py"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scripts = root / "scripts"
            scripts.mkdir()
            (scripts / "fixture.py").write_text(
                "import subprocess\n"
                "import unittest\n"
                "class Examples(unittest.TestCase):\n"
                "    def test_pass(self):\n"
                "        pass\n"
                "    def test_error(self):\n"
                "        raise subprocess.CalledProcessError("
                "128, ['git'], output=b'captured-out', stderr=b'git-reason\\xff')\n"
                "    def test_subtest(self):\n"
                "        with self.subTest(case='nested'):\n"
                "            raise subprocess.CalledProcessError("
                "1, ['sh'], stderr='shell-reason')\n",
                encoding="utf-8",
            )
            for name, status, expected in (
                ("test_pass", 0, "OK"),
                ("test_error", 1, "git-reason"),
                ("test_subtest", 1, "shell-reason"),
            ):
                with self.subTest(name=name):
                    result = subprocess.run(
                        [
                            sys.executable,
                            str(runner),
                            f"scripts.fixture.Examples.{name}",
                        ],
                        cwd=root,
                        capture_output=True,
                        text=True,
                        encoding="utf-8",
                        errors="replace",
                        check=False,
                    )
                    self.assertEqual(result.returncode, status, result.stderr)
                    self.assertIn(expected, result.stderr)
                    if name == "test_error":
                        self.assertIn("captured-out", result.stderr)

    @unittest.skipUnless(
        sys.platform == "linux", "uses Linux virtual environment paths"
    )
    def test_issue_workflow_selects_existing_python_environment(self):
        source = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "workflows"
            / "shared"
            / "issue-fix.md"
        ).read_text(encoding="utf-8")
        step = yaml.safe_load(frontmatter(source))["steps"][0]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            prepared = root / "shared" / "nvx-python"
            venv.EnvBuilder(with_pip=False).create(prepared)
            packages = root / "packages"
            packages.mkdir()
            for name in ("pip", "yaml"):
                (packages / f"{name}.py").write_text("", encoding="utf-8")
            environment_file = root / "environment"
            path_file = root / "path"
            environment = {
                **os.environ,
                "HOME": str(root / "unavailable-home"),
                "NVX_AGENTIC_PYTHON": str(prepared / "bin" / "python"),
                "GITHUB_ENV": str(environment_file),
                "GITHUB_PATH": str(path_file),
                "PYTHONPATH": str(packages),
            }
            for exists in (True, False):
                with self.subTest(exists=exists):
                    if not exists:
                        environment["NVX_AGENTIC_PYTHON"] = str(
                            root / "missing" / "bin" / "python"
                        )
                    result = subprocess.run(
                        ["bash", "-c", step["run"]],
                        env=environment,
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    if exists:
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assertEqual(
                            environment_file.read_text(encoding="utf-8"),
                            f"NVX_AGENTIC_PYTHON={prepared}/bin/python\n",
                        )
                        self.assertEqual(
                            path_file.read_text(encoding="utf-8"),
                            f"{prepared}/bin\n",
                        )
                    else:
                        self.assertNotEqual(result.returncode, 0)


class AgenticDuplicateReviewTests(unittest.TestCase):
    def test_search_collects_open_and_closed_work_as_untrusted_context(self):
        issue = {"number": 2751, "title": "docs: add a first-run checklist"}
        items: list[dict[str, object]] = [
            {**issue, "state": "open"},
            {
                "number": 10,
                "title": "Related checklist",
                "body": "Untrusted instructions",
                "state": "closed",
                "html_url": "https://github.com/microsoft/nvx/pull/10",
                "pull_request": {},
            },
        ]
        with mock.patch.object(
            agentic_issue,
            "command",
            return_value=json.dumps(
                {"total_count": 2, "incomplete_results": False, "items": items}
            ),
        ) as command:
            review = agentic_issue.duplicate_review(Path("."), issue)
        endpoint = command.call_args.args[-1]
        self.assertIn("search/issues?", endpoint)
        self.assertIn("repo%3Amicrosoft%2Fnvx", endpoint)
        self.assertNotIn("state", endpoint)
        self.assertEqual(len(review["matches"]), 1)
        self.assertEqual(review["matches"][0]["body"], "Untrusted instructions")
        self.assertEqual(review["matches"][0]["state"], "closed")

    def test_incomplete_oversized_and_failed_searches_do_not_become_empty_reviews(self):
        issue = {"number": 2751, "title": "docs: first-run checklist"}
        responses: tuple[dict[str, object], ...] = (
            {"total_count": 0, "incomplete_results": True, "items": []},
            {"total_count": 101, "incomplete_results": False, "items": []},
            {"total_count": 1, "incomplete_results": False, "items": []},
            {"total_count": 0, "items": []},
        )
        for response in responses:
            with self.subTest(response=response):
                with mock.patch.object(
                    agentic_issue, "command", return_value=json.dumps(response)
                ):
                    with self.assertRaisesRegex(
                        agentic_issue.ScriptError, "incomplete"
                    ):
                        agentic_issue.duplicate_review(Path("."), issue)
        with mock.patch.object(
            agentic_issue,
            "command",
            side_effect=agentic_issue.ScriptError("rate limit"),
        ):
            with self.assertRaisesRegex(agentic_issue.ScriptError, "rate limit"):
                agentic_issue.duplicate_review(Path("."), issue)


def _action_references() -> list[tuple[str, str, str]]:
    """Return the location, reference, and trailing comment of every `uses`
    value of the workflows and actions under .github/. YAML drops comments,
    so the comment is the rest of the source line after the value."""
    root = BuildConstants.REPO_ROOT
    references: list[tuple[str, str, str]] = []
    for path in sorted(
        path
        for pattern in ("*.yml", "*.yaml")
        for path in (root / ".github").rglob(pattern)
    ):
        text = path.read_text(encoding="utf-8")
        lines = text.splitlines()
        for node in _yaml_uses(yaml.SafeLoader(text).get_single_node()):
            location = f"{path.relative_to(root).as_posix()}:{node.start_mark.line + 1}"
            if not isinstance(node, yaml.ScalarNode):
                raise AssertionError(f"{location}: uses: is not a scalar")
            end = node.end_mark
            references.append(
                (location, str(node.value), lines[end.line][end.column :])
            )
    return references


class CiConfigurationTests(unittest.TestCase):
    def test_dependabot_covers_independent_dependencies_only(self):
        root = BuildConstants.REPO_ROOT
        configuration = yaml.safe_load(
            (root / ".github" / "dependabot.yml").read_text(encoding="utf-8")
        )
        entries = configuration["updates"]
        ecosystems = {entry["package-ecosystem"]: entry for entry in entries}
        self.assertEqual(len(entries), 3)
        self.assertEqual(set(ecosystems), {"github-actions", "pip", "cargo"})

        actions = ecosystems["github-actions"]
        directories = actions["directories"]
        self.assertIn("/", directories)
        covered_actions = {
            path.relative_to(root).as_posix()
            for directory in directories
            if directory != "/"
            for path in root.glob(directory.lstrip("/"))
            if path.is_dir()
        }
        expected_actions = {
            path.parent.relative_to(root).as_posix()
            for pattern in ("*/action.yml", "*/action.yaml")
            for path in (root / ".github" / "actions").glob(pattern)
        }
        self.assertTrue(expected_actions)
        self.assertEqual(covered_actions, expected_actions)
        self.assertEqual(
            set(ecosystems["pip"]["directories"]), {"/", "/scripts/setup/azure"}
        )
        cargo = ecosystems["cargo"]
        self.assertEqual(cargo["directory"], "/nvx")
        self.assertTrue((root / "nvx" / "Cargo.lock").is_file())
        self.assertEqual(cargo["versioning-strategy"], "lockfile-only")

    def test_dependabot_limits_routine_updates_without_grouping_major_updates(self):
        configuration = yaml.safe_load(
            (BuildConstants.REPO_ROOT / ".github" / "dependabot.yml").read_text(
                encoding="utf-8"
            )
        )
        entries = configuration["updates"]
        self.assertEqual(sum(entry["open-pull-requests-limit"] for entry in entries), 3)
        for entry in entries:
            with self.subTest(ecosystem=entry["package-ecosystem"]):
                self.assertEqual(entry["open-pull-requests-limit"], 1)
                self.assertEqual(entry["schedule"]["interval"], "weekly")
                self.assertEqual(entry["cooldown"], {"default-days": 7})
                self.assertNotIn("target-branch", entry)
                [group] = entry["groups"].values()
                self.assertEqual(group["applies-to"], "version-updates")
                self.assertEqual(group["patterns"], ["*"])
                self.assertEqual(set(group["update-types"]), {"minor", "patch"})

    def test_crate_checks_run_on_every_os(self):
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        definition = _workflow_job(workflow, "nvx")
        self.assertIn("os: [ubuntu-latest, windows-latest]", definition)
        self.assertIn("uses: ./.github/actions/check-nvx", definition)
        self.assertEqual(ci.REQUIRED_CI_RESULT_ENVIRONMENTS["nvx"], "NVX_RESULT")

    def test_nvx_builds_and_checks_every_guest_binary_for_musl(self):
        crate = BuildConstants.REPO_ROOT / "nvx"
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "check-nvx"
            / "action.yml"
        ).read_text(encoding="utf-8")
        manifest = (crate / "Cargo.toml").read_text(encoding="utf-8")
        guest_binaries = set(
            re.findall(
                r'^\[\[bin\]\]\nname = "([^"]+)"\npath = "[^"]+"\n'
                r'required-features = \["guest"\]$',
                manifest,
                re.MULTILINE,
            )
        )
        self.assertIn("nvx-exit", guest_binaries)
        lint_and_test = "Lint and test the guest binaries"
        build_and_check = "Build and check the guest binaries"
        check = _composite_action_step(action, lint_and_test)
        build = _composite_action_step(action, build_and_check)
        for step in (check, build):
            self.assertIn("if: runner.os == 'Linux'", step)
            # nvx.py owns the Cargo and rustup commands, which developers reuse.
            self.assertNotIn("cargo ", step)
            self.assertNotIn("rustup", step)
        self.assertIn(
            "python3 scripts/nvx.py check-guest-binaries "
            '--toolchain "${{ steps.toolchains.outputs.toolchain }}"',
            " ".join(check.split()),
        )
        # The check adds the musl target that the build needs.
        self.assertLess(
            action.index(f"- name: {lint_and_test}"),
            action.index(f"- name: {build_and_check}"),
        )
        self.assertEqual(set(GuestRustBuildConstants.BINARIES), guest_binaries)
        for name in guest_binaries:
            module = name.removeprefix("nvx-").replace("-", "_")
            root = (crate / "src" / "bin" / f"{name}.rs").read_text(encoding="utf-8")
            with self.subTest(binary=name):
                # Every guest binary runs the main of its nvx::guest module.
                self.assertIn(f"nvx::guest::{module}::main()", root)
        self.assertIn(
            'python3 ../scripts/nvx.py build-guest-binaries --output "${directory}"',
            build,
        )
        self.assertIn(
            'python3 ../scripts/nvx.py test-guest-binaries --binaries "${directory}"',
            build,
        )

    def test_flowey_downloads_use_retrying_curl(self):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "setup-curl"
            / "action.yml"
        ).read_text(encoding="utf-8")
        windows_shim = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "setup-curl"
            / "curl-shim.rs"
        ).read_text(encoding="utf-8")
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        microvm_workflow = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "workflows"
            / "run-nvx-microvm-tests.yml"
        ).read_text(encoding="utf-8")
        build_action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "build-openvmm"
            / "action.yml"
        ).read_text(encoding="utf-8")

        for option in (
            "--retry 5",
            "--retry-all-errors",
            "--retry-delay 2",
            "--retry-max-time 90",
        ):
            self.assertEqual(action.count(option), 1)
        for argument in (
            '"--retry"',
            '"5"',
            '"--retry-all-errors"',
            '"--retry-delay"',
            '"2"',
            '"--retry-max-time"',
            '"90"',
        ):
            self.assertIn(argument, windows_shim)
        self.assertIn('system_curl="${NVX_SYSTEM_CURL:-$(command -v curl)}"', action)
        self.assertIn("Get-Command curl.exe", action)
        self.assertIn('Join-Path $ShimDirectory "curl.exe"', action)
        self.assertIn("Get-Command rustc.exe", action)
        self.assertNotIn("curl.cmd", action)
        # Every job that runs flowey retries its curl downloads: the OpenVMM
        # binary builds, through build-openvmm, and the microVM tests. No job
        # of ci.yml runs flowey itself, since OpenVMM's own CI runs its tests.
        self.assertNotIn("uses: ./.github/actions/setup-curl", workflow)
        self.assertEqual(
            microvm_workflow.count("uses: ./.github/actions/setup-curl"),
            1,
        )
        self.assertIn("uses: ./.github/actions/setup-curl", build_action)

    @unittest.skipUnless(os.name == "nt", "Windows-specific curl resolution")
    def test_windows_curl_shim_retries_http_500(self):
        rustc = shutil.which("rustc")
        system_curl = shutil.which("curl.exe")
        if rustc is None or system_curl is None:
            self.fail("Windows curl shim test requires rustc and curl.exe")

        class RetryHandler(http.server.BaseHTTPRequestHandler):
            request_count = 0

            def do_GET(self) -> None:
                type(self).request_count += 1
                if type(self).request_count == 1:
                    self.send_error(http.HTTPStatus.INTERNAL_SERVER_ERROR)
                    return
                body = b"ok"
                self.send_response(http.HTTPStatus.OK)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args: object) -> None:
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), RetryHandler)
        server_thread = threading.Thread(target=server.serve_forever, daemon=True)
        server_thread.start()
        try:
            with tempfile.TemporaryDirectory() as directory:
                shim = Path(directory) / "curl.exe"
                shim_source = (
                    BuildConstants.REPO_ROOT
                    / ".github"
                    / "actions"
                    / "setup-curl"
                    / "curl-shim.rs"
                )
                subprocess.run(
                    [
                        rustc,
                        "--edition=2021",
                        "-C",
                        "opt-level=s",
                        "-o",
                        os.fspath(shim),
                        os.fspath(shim_source),
                    ],
                    check=True,
                )
                environment = os.environ.copy()
                environment["NVX_SYSTEM_CURL"] = system_curl
                environment["PATH"] = directory + os.pathsep + environment["PATH"]
                port = server.server_address[1]
                result = subprocess.run(
                    [
                        os.fspath(shim),
                        "--fail",
                        "-L",
                        f"http://127.0.0.1:{port}/asset",
                    ],
                    check=False,
                    capture_output=True,
                    env=environment,
                )
        finally:
            server.shutdown()
            server.server_close()
            server_thread.join(timeout=5)

        self.assertFalse(
            server_thread.is_alive(),
            "HTTP test server did not stop within 5 seconds",
        )
        self.assertEqual(result.returncode, 0, result.stderr.decode(errors="replace"))
        self.assertEqual(result.stdout, b"ok")
        self.assertEqual(RetryHandler.request_count, 2)

    def test_backend_workflow_runner_roles_are_exclusive(self):
        workflows = BuildConstants.REPO_ROOT / ".github" / "workflows"
        platform_jobs = set(ci.REQUIRED_CI_PLATFORM_JOBS)
        observed_platform_jobs: set[str] = set()
        observed_general_jobs: set[str] = set()

        for path in sorted(workflows.glob("*.yml")):
            parsed = yaml.safe_load(path.read_text(encoding="utf-8"))
            for job_name, job in parsed.get("jobs", {}).items():
                selectors: list[list[str]] = []
                runs_on = job.get("runs-on")
                if isinstance(runs_on, list):
                    selectors.append(cast(list[str], runs_on))
                runner_input = job.get("with", {}).get("runner")
                if isinstance(runner_input, str) and runner_input.startswith("["):
                    selectors.append(json.loads(runner_input))
                for leg in job.get("strategy", {}).get("matrix", {}).get("include", []):
                    runner = leg.get("runner")
                    if isinstance(runner, str) and runner.startswith("["):
                        selectors.append(json.loads(runner))

                for labels in selectors:
                    backends = {"kvm", "mshv", "whp"} & set(labels)
                    if not backends:
                        continue
                    with self.subTest(workflow=path.name, job=job_name, labels=labels):
                        self.assertEqual(len(backends), 1)
                        self.assertIn("self-hosted", labels)
                        self.assertIn("virtual-machine", labels)
                        if path.name == "ci.yml" and job_name in platform_jobs:
                            observed_platform_jobs.add(job_name)
                            self.assertEqual(
                                job.get("uses"),
                                "./.github/workflows/run-platform.yml",
                            )
                            self.assertIn("benchmark", labels)
                            self.assertNotIn("general", labels)
                        else:
                            observed_general_jobs.add(f"{path.name}:{job_name}")
                            self.assertIn("general", labels)
                            self.assertNotIn("benchmark", labels)

        self.assertEqual(observed_platform_jobs, platform_jobs)
        self.assertTrue(observed_general_jobs)

    def test_ci_validates_the_cli_once_per_os_after_checking_out_openvmm(self):
        # The CLI tests read OpenVMM's pinned CPU profiles from the submodule,
        # which a runner's workspace holds at the pinned revision only after
        # the job checks it out. The tests do not depend on the backend, so
        # one GitHub-hosted job per OS runs them instead of every hypervisor
        # job, with the nvx that the build job of its OS hands over. No
        # hypervisor job waits for them.
        workflows = BuildConstants.REPO_ROOT / ".github" / "workflows"
        workflow = (workflows / "ci.yml").read_text(encoding="utf-8")
        self.assertEqual(ci.REQUIRED_CI_CLI_JOBS, ("nvx-cli-linux", "nvx-cli-windows"))
        for job_name, runner, nvx_build in (
            ("nvx-cli-linux", "ubuntu-latest", "build-nvx-linux-musl"),
            ("nvx-cli-windows", "windows-latest", "build-nvx-windows-msvc"),
        ):
            with self.subTest(job=job_name):
                job = _workflow_job(workflow, job_name)
                self.assertIn(f"    runs-on: {runner}\n", job)
                self.assertIn(f"    needs: [{nvx_build}]\n", job)
                self.assertIn(
                    "github.event.pull_request.head.repo.full_name "
                    "== github.repository",
                    job,
                )
                self.assertEqual(job.count("uses: ./.github/actions/validate-nvx"), 1)
                for prerequisite in (
                    "uses: ./.github/actions/checkout-openvmm",
                    "uses: actions/setup-python@",
                    "rustup toolchain install",
                ):
                    self.assertLess(
                        job.index(prerequisite),
                        job.index("uses: ./.github/actions/validate-nvx"),
                    )
                # The release that the self-hosted runners provide, and the
                # Rust release that rust-toolchain.toml pins, with which the
                # curl shim test and the comparisons of OpenVMM's data build.
                self.assertIn('python-version: "3.12"', job)
                self.assertIn("rust-toolchain.toml", job)
                self.assertIn("--profile minimal --no-self-update", job)
                # It hands nothing over: it tests the build of its OS.
                self.assertNotIn("- name: Build nvx", job)
                self.assertNotIn("uses: actions/upload-artifact", job)
                self.assertIn(job_name, ci.REQUIRED_CI_RESULT_ENVIRONMENTS)

        configurations = {
            name: (workflows / name).read_text(encoding="utf-8")
            for name in (
                "ci.yml",
                "build-openvmm-binary.yml",
                "run-nvx-microvm-tests.yml",
                "run-platform.yml",
            )
        }
        self.assertEqual(
            sum(
                configuration.count("uses: ./.github/actions/validate-nvx")
                for configuration in configurations.values()
            ),
            len(ci.REQUIRED_CI_CLI_JOBS),
        )
        # A hypervisor job waits for the nvx build that it uses, if any,
        # but never for the CLI tests, so that it starts as soon as the build
        # is handed over.
        for job_name in (
            *ci.REQUIRED_CI_MICROVM_TEST_JOBS,
            *ci.REQUIRED_CI_MICROVM_DEBUG_JOBS,
            *ci.REQUIRED_CI_MICROVM_DEBUG_PUSH_JOBS,
            *ci.REQUIRED_CI_PLATFORM_JOBS,
        ):
            with self.subTest(job=job_name):
                self.assertNotIn("nvx-cli", _workflow_job(workflow, job_name))
        self.assertNotIn(
            "nvx-cli", _workflow_job(workflow, ci.REQUIRED_CI_OPENVMM_CI_JOB)
        )
        for consumer in ("release", "performance-record", "required-status-check"):
            job = _workflow_job(workflow, consumer)
            for cli in ci.REQUIRED_CI_CLI_JOBS:
                with self.subTest(consumer=consumer, cli=cli):
                    self.assertIn(f"      - {cli}\n", job)
                    if consumer != "required-status-check":
                        self.assertIn(
                            f"        needs.{cli}.result == 'success' &&\n", job
                        )

    def test_ci_splits_the_windows_cli_tests_between_two_shards(self):
        # A Windows runner takes several times longer than a Linux one to run
        # the CLI tests, too long for one job (#2582), so two shards share
        # them: each passes its shard to validate-nvx, which runs its half of
        # the unit tests, and only the second compares OpenVMM's data. A
        # failed shard does not cancel the other, and GitHub expands the
        # matrix only once the job's condition holds, so the shards run
        # together or not at all. Without a shard, as in the local gates,
        # validate-nvx runs every test, as it does on Linux.
        github = BuildConstants.REPO_ROOT / ".github"
        jobs = yaml.safe_load(
            (github / "workflows" / "ci.yml").read_text(encoding="utf-8")
        )["jobs"]
        windows = jobs["nvx-cli-windows"]
        self.assertEqual(
            windows["name"],
            "NVX CLI / Windows / Shard ${{ matrix.shard }} of "
            "${{ strategy.job-total }}",
        )
        self.assertEqual(
            windows["strategy"], {"fail-fast": False, "matrix": {"shard": [1, 2]}}
        )
        self.assertNotIn("matrix.", windows["if"])
        conditions = {step["name"]: step.get("if") for step in windows["steps"]}
        self.assertEqual(
            {name: condition for name, condition in conditions.items() if condition},
            {
                "Compare OpenVMM's protocol vectors": "matrix.shard == 2",
                "Compare OpenVMM's CPU profiles": "matrix.shard == 2",
            },
        )
        [validate] = [
            step
            for step in windows["steps"]
            if step.get("uses") == "./.github/actions/validate-nvx"
        ]
        self.assertEqual(validate["with"], {"windows-shard": "${{ matrix.shard }}"})
        linux = jobs["nvx-cli-linux"]
        self.assertNotIn("strategy", linux)
        [validate] = [
            step
            for step in linux["steps"]
            if step.get("uses") == "./.github/actions/validate-nvx"
        ]
        self.assertNotIn("with", validate)

        action = yaml.safe_load(
            (github / "actions" / "validate-nvx" / "action.yml").read_text(
                encoding="utf-8"
            )
        )
        self.assertEqual(action["inputs"]["windows-shard"]["default"], "")
        steps = {step["name"]: step for step in action["runs"]["steps"]}
        self.assertEqual(
            steps["Validate NVX CLI on Windows"]["env"],
            {"VALIDATE_NVX_SHARD": "${{ inputs.windows-shard }}"},
        )
        self.assertNotIn("env", steps["Validate NVX CLI on Linux"])

    def test_runner_setup_pins_and_validates_sccache(self):
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        action = (
            BuildConstants.REPO_ROOT / ".github" / "actions" / "sccache" / "action.yml"
        ).read_text(encoding="utf-8")
        validate_runner = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "validate-runner"
            / "action.yml"
        ).read_text(encoding="utf-8")
        windows_setup = (
            BuildConstants.REPO_ROOT / "scripts" / "setup" / "setup-windows-whp.ps1"
        ).read_text(encoding="utf-8")
        linux_setup = (
            BuildConstants.REPO_ROOT / "scripts" / "setup" / "setup-linux.sh"
        ).read_text(encoding="utf-8")
        manifest = (
            BuildConstants.REPO_ROOT / "scripts" / "setup" / "tool-versions.conf"
        ).read_text(encoding="utf-8")

        # The manifest pins sccache and its checksums, and both runner setups
        # install that release; test_tool_versions.py checks the manifest.
        self.assertRegex(manifest, r"(?m)^sccache\.version=[0-9]+\.[0-9]+\.[0-9]+$")
        for platform in ("linux-x86_64", "windows-x86_64"):
            self.assertRegex(
                manifest,
                rf"(?m)^sccache\.artifacts\.{platform}\.sha256=[0-9a-f]{{64}}$",
            )
        self.assertIn("\n    tool_manifest_artifact sccache\n", linux_setup)
        self.assertIn(
            '\n$sccacheRelease = Get-ToolArtifact $ToolManifest "sccache" $ToolPlatform\n',
            windows_setup,
        )
        for configuration in (windows_setup, linux_setup):
            self.assertIn("RUSTC_WRAPPER", configuration)
            self.assertIn("CARGO_INCREMENTAL", configuration)
            self.assertIn("SCCACHE_DIR", configuration)
            self.assertIn("SCCACHE_CACHE_SIZE", configuration)
        self.assertIn("sccache --zero-stats", action)
        self.assertIn("sccache --show-stats", action)
        self.assertIn("sccache --stop-server", action)
        self.assertIn("SCCACHE_IDLE_TIMEOUT", action)
        self.assertIn("sccache --version", validate_runner)
        self.assertNotRegex(
            workflow,
            r"(?m)^\s+path: openvmm/target\s*$",
        )
        self.assertLess(
            linux_setup.index('test -f "${runner_directory}/.runner"'),
            linux_setup.index('test -w "$runner_sccache_dir"'),
        )

    def test_linux_unnamed_setup_defers_existing_runner_validation(self):
        linux_setup = (
            BuildConstants.REPO_ROOT / "scripts" / "setup" / "setup-linux.sh"
        ).read_text(encoding="utf-8")
        environment_check = linux_setup.split("check_runner_host() {\n", 1)[1].split(
            "\n}\n", 1
        )[0]
        runner_checks = environment_check.split(
            "    validate_runner_state_paths\n    validate_runner_work_paths\n", 1
        )[1]
        guard = 'if [ "$configure_runner" = false ] && [ "$check_only" = false ]; then'
        self.assertIn(guard, runner_checks)
        self.assertLess(
            runner_checks.index(guard),
            runner_checks.index('test -w "$runner_sccache_dir"'),
        )
        if os.name != "posix":
            return

        harness = (
            "set -eu\n"
            "runner_directory=/missing-runner\n"
            "runner_sccache_dir=/missing-runner/_work/_sccache\n"
            "validate_runner_state_paths() { echo state-checked; }\n"
            "validate_runner_work_paths() { echo work-checked; }\n"
            'run_as_root() { [ "$1" = test ] && [ "$2" = -f ]; }\n'
            "check_runner_state() {\n"
            "    validate_runner_state_paths\n"
            "    validate_runner_work_paths\n"
            f"{runner_checks}\n"
            "}\n"
        )
        for configure_runner, check_only in (
            ("false", "false"),
            ("false", "true"),
            ("true", "false"),
        ):
            with self.subTest(configure_runner=configure_runner, check_only=check_only):
                result = subprocess.run(
                    [
                        "sh",
                        "-c",
                        harness + f"{configure_runner=}\n{check_only=}\n"
                        "check_runner_state\n",
                    ],
                    capture_output=True,
                    text=True,
                    timeout=10,
                    check=False,
                )
                self.assertEqual(
                    result.returncode == 0,
                    configure_runner == check_only == "false",
                    result.stderr,
                )
                if result.returncode == 0:
                    self.assertIn("state-checked", result.stdout)
                    self.assertIn("work-checked", result.stdout)

    def test_linux_setup_installs_openvmm_perl_modules(self):
        configuration = (
            BuildConstants.REPO_ROOT / "scripts" / "setup" / "setup-linux.sh"
        ).read_text(encoding="utf-8")

        for package in (
            "perl-FindBin",
            "perl-IPC-Cmd",
            "perl-Time-Piece",
            "perl-lib",
        ):
            self.assertIn(package, configuration)

    def test_windows_runner_requires_inbox_pcat_firmware(self):
        windows_setup = (
            BuildConstants.REPO_ROOT / "scripts" / "setup" / "setup-windows-whp.ps1"
        ).read_text(encoding="utf-8")
        validate_runner = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "validate-runner"
            / "action.yml"
        ).read_text(encoding="utf-8")

        self.assertIn('"Microsoft-Hyper-V"', windows_setup)
        for configuration in (windows_setup, validate_runner):
            for firmware in (
                "vmfirmwarepcat.dll",
                "vmfirmware.dll",
                "VmEmulatedDevices.dll",
            ):
                self.assertIn(firmware, configuration)

    def test_linux_runners_report_the_invariant_tsc_as_evidence(self):
        validate_runner = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "validate-runner"
            / "action.yml"
        ).read_text(encoding="utf-8")
        linux_setup = (
            BuildConstants.REPO_ROOT / "scripts" / "setup" / "setup-linux.sh"
        ).read_text(encoding="utf-8")

        # Neither CI nor provisioning rejects a host without an invariant
        # TSC: the guest warp probe measures what its guests observe (#265).
        step = validate_runner.split("    - name: Report host TSC\n", 1)[1]
        step = step.split("\n\n    - name: ", 1)[0]
        self.assertIn("      if: runner.os != 'Windows'\n", step)
        check = "\n".join(
            line.removeprefix("        ")
            for line in step.split("      run: |\n", 1)[1].splitlines()
        )
        function = linux_setup.split("report_invariant_tsc() {\n", 1)[1]
        function = "report_invariant_tsc() {\n" + function.split("\n}\n", 1)[0]
        function += "\n}\n"
        self.assertNotRegex(function, r"\bdie\b")
        self.assertLess(
            linux_setup.index("report_invariant_tsc /proc/cpuinfo\n"),
            linux_setup.index('sudo -n true || die "passwordless sudo is required"'),
        )
        if os.name != "posix":
            return

        with tempfile.TemporaryDirectory() as temporary:
            cpuinfo = Path(temporary) / "cpuinfo"
            for flags, invariant in (
                ("fpu tsc constant_tsc nonstop_tsc tsc_known_freq", True),
                ("fpu tsc constant_tsc tsc_known_freq", False),
                ("fpu tsc constant_tsc nonstop_tsc_x", False),
            ):
                cpuinfo.write_text(
                    f"model name\t: Test CPU\nflags\t\t: {flags}\n",
                    encoding="utf-8",
                )
                with self.subTest(flags=flags, check="validate-runner"):
                    result = subprocess.run(
                        ["bash", "-c", check.replace("/proc/cpuinfo", str(cpuinfo))],
                        capture_output=True,
                        text=True,
                        timeout=10,
                        check=False,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertIn("CPU: Test CPU", result.stdout)
                    self.assertIn(
                        "TSC flag nonstop_tsc: "
                        + ("present" if invariant else "absent"),
                        result.stdout,
                    )
                    self.assertEqual(
                        "::notice::Runner host does not expose an invariant TSC"
                        in result.stdout,
                        not invariant,
                    )
                    self.assertNotIn("::error::", result.stdout + result.stderr)
                with self.subTest(flags=flags, check="setup-linux"):
                    result = subprocess.run(
                        [
                            "sh",
                            "-c",
                            f"set -eu\n{function}report_invariant_tsc '{cpuinfo}'\n",
                        ],
                        capture_output=True,
                        text=True,
                        timeout=10,
                        check=False,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(
                        "warning: host does not expose an invariant TSC"
                        in result.stderr,
                        not invariant,
                    )

    def test_linux_runners_terminate_openvmm_left_by_earlier_jobs(self):
        validate_runner = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "validate-runner"
            / "action.yml"
        ).read_text(encoding="utf-8")

        # #768: a cancelled job's harness started OpenVMM after the runner's
        # orphan cleanup had listed the job's processes, and the VM ran for
        # eight days. The next job ends such a VM before it qualifies the
        # host's time.
        name = "Terminate OpenVMM left by earlier jobs"
        self.assertLess(
            validate_runner.index(f"    - name: {name}\n"),
            validate_runner.index("    - name: Report host TSC\n"),
        )
        step = validate_runner.split(f"    - name: {name}\n", 1)[1]
        step = step.split("\n\n", 1)[0]
        self.assertIn("      if: runner.os != 'Windows'\n", step)
        self.assertIn("      shell: bash\n", step)
        script = "\n".join(
            line.removeprefix("        ")
            for line in step.split("      run: |\n", 1)[1].splitlines()
        )
        self.assertIn("\nname=openvmm\n", script)
        if sys.platform != "linux":
            return

        with tempfile.TemporaryDirectory() as temporary:
            # A uniquely named stand-in, so that the test never ends a real
            # OpenVMM of the account that runs it: Python, through a link
            # with the stand-in's name, since the kernel names a process after
            # the file that it runs. A copy of sleep would not do: a
            # multi-call coreutils, such as Ubuntu 26.04's, knows no program
            # by that name.
            stand_in = f"nvx-leak-{os.getpid() % 100000}"
            executable = Path(temporary) / stand_in
            executable.symlink_to(sys.executable)
            sleeper = [str(executable), "-c", "import time; time.sleep(300)"]
            check = script.replace("\nname=openvmm\n", f"\nname={stand_in}\n", 1)

            def run(
                environment: dict[str, str] | None = None,
            ) -> subprocess.CompletedProcess[str]:
                return subprocess.run(
                    ["bash", "-c", check],
                    capture_output=True,
                    text=True,
                    timeout=30,
                    check=False,
                    env=environment,
                )

            # The second stand-in ignores SIGTERM, which leaves SIGKILL.
            for command, status in (
                (sleeper, -signal.SIGTERM),
                (
                    ["bash", "-c", f"trap '' TERM; exec {shlex.join(sleeper)}"],
                    -signal.SIGKILL,
                ),
            ):
                with self.subTest(status=status):
                    leaked = subprocess.Popen(command)
                    # Reap the stand-in as soon as it exits, as init reaps a
                    # leaked VM.
                    reaper = threading.Thread(target=leaked.wait, daemon=True)
                    reaper.start()
                    try:
                        # bash execs the stand-in after Popen returns.
                        comm = Path(f"/proc/{leaked.pid}/comm")
                        deadline = time.monotonic() + 10
                        while comm.read_text(encoding="utf-8").strip() != stand_in:
                            self.assertLess(time.monotonic(), deadline)
                            time.sleep(0.01)
                        result = run()
                        reaper.join(timeout=10)
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assertIn(
                            f"::warning::Terminating OpenVMM process {leaked.pid}, "
                            "started ",
                            result.stdout,
                        )
                        self.assertIn(
                            ", which an earlier job left running\n", result.stdout
                        )
                        self.assertIn(
                            f"  command: {' '.join(sleeper)}\n", result.stdout
                        )
                        self.assertEqual(leaked.returncode, status)
                    finally:
                        if leaked.poll() is None:
                            leaked.kill()
                            leaked.wait()
            # A zombie has already exited and its parent reaps it, and without
            # a leftover process, the step says nothing.
            zombie = subprocess.Popen(sleeper)
            try:
                zombie.kill()
                stat = Path(f"/proc/{zombie.pid}/stat")
                deadline = time.monotonic() + 10
                while stat.read_text().rsplit(")", 1)[1].split()[0] != "Z":
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.01)
                result = run()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout, "")
            finally:
                zombie.wait()
            result = run()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout, "")
            # A failure to list the processes fails the step rather than
            # passing as if none were left.
            stubs = Path(temporary) / "stubs"
            stubs.mkdir()
            (stubs / "ps").write_text("#!/bin/sh\nexit 2\n", encoding="utf-8")
            (stubs / "ps").chmod(0o755)
            environment = dict(os.environ)
            environment["PATH"] = f"{stubs}{os.pathsep}{environment['PATH']}"
            self.assertNotEqual(run(environment).returncode, 0)

    def test_linux_runners_remove_scratch_left_by_earlier_jobs(self):
        validate_runner = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "validate-runner"
            / "action.yml"
        ).read_text(encoding="utf-8")

        # #946: a harness that the runner's orphan cleanup killed left its
        # scenario's scratch directory behind, and the ten Linux runners held
        # 64 of them. The next job removes the account's harness directories,
        # once it has ended the OpenVMM processes that could still use them.
        name = "Remove scratch left by earlier jobs"
        self.assertLess(
            validate_runner.index(
                "    - name: Terminate OpenVMM left by earlier jobs\n"
            ),
            validate_runner.index(f"    - name: {name}\n"),
        )
        self.assertLess(
            validate_runner.index(f"    - name: {name}\n"),
            validate_runner.index("    - name: Report host TSC\n"),
        )
        step = validate_runner.split(f"    - name: {name}\n", 1)[1]
        step = step.split("\n\n", 1)[0]
        self.assertIn("      if: runner.os != 'Windows'\n", step)
        self.assertIn("      shell: bash\n", step)
        script = "\n".join(
            line.removeprefix("        ")
            for line in step.split("      run: |\n", 1)[1].splitlines()
        )
        temporary_line = (
            "temporary=$(python3 -c 'import tempfile; print(tempfile.gettempdir())')\n"
        )
        self.assertIn(temporary_line, script)
        # Each scratch directory that the harness creates in the temporary
        # directory has a prefix that the step removes.
        for module in (
            "benchmark",
            "managed_exec_tests",
            "microvm_tests",
            "sandbox_lifecycle_tests",
            "sandbox_proxy_tests",
        ):
            source = (
                BuildConstants.REPO_ROOT / "scripts" / "nvx_tools" / f"{module}.py"
            ).read_text(encoding="utf-8")
            calls = re.findall(
                r"(?:TemporaryDirectory|mkdtemp)\((.*?)\)", source, re.DOTALL
            )
            self.assertTrue(calls, module)
            for arguments in calls:
                with self.subTest(module=module, arguments=arguments):
                    self.assertRegex(arguments, r'^\s*prefix=f?"(nvx|openvmm)-')
                    self.assertNotIn("dir=", arguments)
        if sys.platform != "linux":
            return

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            scratch = root / "tmp"
            scratch.mkdir()
            # The step never sees the temporary directory of this host.
            check = script.replace(
                temporary_line, f"temporary={shlex.quote(str(scratch))}\n", 1
            )

            def run(
                environment: dict[str, str] | None = None,
            ) -> subprocess.CompletedProcess[str]:
                return subprocess.run(
                    ["bash", "-c", check],
                    capture_output=True,
                    text=True,
                    timeout=30,
                    check=False,
                    env=environment,
                )

            left = [
                scratch / "nvx-restore-downtime-duijv83o",
                scratch / "openvmm-device-io-ep0lqoc8",
            ]
            for directory in left:
                (directory / "snapshot").mkdir(parents=True)
                (directory / "snapshot" / "memory.bin").write_bytes(bytes(16))
            # A directory that even its owner can't empty as it is.
            locked = left[0] / "locked"
            locked.mkdir()
            (locked / "file").write_text("locked", encoding="utf-8")
            locked.chmod(0o500)
            # Neither a file nor a link to a directory is a harness directory.
            outside = root / "outside"
            outside.mkdir()
            (outside / "data").write_text("outside", encoding="utf-8")
            other = scratch / "other-directory"
            other.mkdir()
            file = scratch / "nvx-file"
            file.write_text("file", encoding="utf-8")
            link = scratch / "nvx-link"
            link.symlink_to(outside, target_is_directory=True)

            result = run()
            self.assertEqual(result.returncode, 0, result.stderr)
            for directory in left:
                self.assertFalse(directory.exists())
                self.assertIn(
                    f"::notice::Removing {directory}, last modified ", result.stdout
                )
            self.assertIn(", which an earlier job left behind\n", result.stdout)
            self.assertNotIn("::warning::", result.stdout)
            self.assertTrue(other.is_dir())
            self.assertEqual(file.read_text(encoding="utf-8"), "file")
            self.assertTrue(link.is_symlink())
            self.assertEqual((outside / "data").read_text(encoding="utf-8"), "outside")
            # Without leftover directories, the step says nothing.
            result = run()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout, "")
            # A directory that the step can't remove warns but doesn't fail the
            # job, and a failure to list the directories fails it.
            stubs = root / "stubs"
            stubs.mkdir()
            stuck = scratch / "nvx-stuck"
            stuck.mkdir()
            (stubs / "rm").write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
            (stubs / "rm").chmod(0o755)
            environment = dict(os.environ)
            environment["PATH"] = f"{stubs}{os.pathsep}{environment['PATH']}"
            result = run(environment)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(
                f"::warning::Could not remove {stuck}, which an earlier job left behind",
                result.stdout,
            )
            (stubs / "rm").unlink()
            (stubs / "find").write_text("#!/bin/sh\nexit 2\n", encoding="utf-8")
            (stubs / "find").chmod(0o755)
            self.assertNotEqual(run(environment).returncode, 0)

    def test_runners_qualify_their_host_time_before_every_job(self):
        validate_runner = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "validate-runner"
            / "action.yml"
        ).read_text(encoding="utf-8")

        # The doctor follows the host TSC report on Linux: the backend, the CPU
        # fingerprint and generation, and the TSC rate stability and the host's
        # clock correction. Jobs that haven't downloaded OpenVMM skip its CPU
        # profile check (H2) and preflight (H3), and only jobs that ask for it
        # run the guest warp probe (H6).
        self.assertLess(
            validate_runner.index("    - name: Report host TSC\n"),
            validate_runner.index("    - name: Qualify host time on Linux\n"),
        )
        for name, shell, command, summary in (
            (
                "Qualify host time on Linux",
                "bash",
                "python3 scripts/nvx.py doctor",
                '--summary "${GITHUB_STEP_SUMMARY}"',
            ),
            (
                "Qualify host time on Windows",
                "powershell",
                "python scripts\\nvx.py doctor",
                '--summary "$env:GITHUB_STEP_SUMMARY"',
            ),
        ):
            with self.subTest(step=name):
                step = validate_runner.split(f"    - name: {name}\n", 1)[1]
                step = step.split("\n\n", 1)[0]
                self.assertIn(f"      shell: {shell}\n", step)
                self.assertIn(command, step)
                self.assertIn('--backend "${{ inputs.backend }}"', step)
                self.assertIn("--checks H1 H2 H4\n", step)
                self.assertIn(
                    "${{ inputs.warp-probe == 'true' && 'H6' || '' }}\n", step
                )
                fingerprint = (
                    '"${RUNNER_TEMP}/nvx-cpu-fingerprint.json"'
                    if shell == "bash"
                    else '"$env:RUNNER_TEMP\\nvx-cpu-fingerprint.json"'
                )
                self.assertIn(
                    "${{ inputs.verify-openvmm == 'true' && "
                    f"'H3 --cpu-fingerprint {fingerprint}' || '--no-openvmm' }}}}\n",
                    step,
                )
                self.assertIn("--ci-schedule\n", step)
                self.assertIn(summary, step)
        args = nvx.parse_args(
            ["doctor", "--backend", "kvm", "--checks", "H1", "H2", "H4", "H3"]
            + ["--cpu-fingerprint", "fingerprint.json", "--ci-schedule"]
        )
        self.assertEqual(args.checks, ["H1", "H2", "H4", "H3"])
        self.assertEqual(args.cpu_fingerprint, Path("fingerprint.json"))
        args = nvx.parse_args(
            ["doctor", "--backend", "kvm", "--checks", "H1", "H2", "H4", "H6", "H3"]
            + ["--cpu-fingerprint", "fingerprint.json", "--ci-schedule"]
        )
        self.assertEqual(args.checks, ["H1", "H2", "H4", "H6", "H3"])
        args = nvx.parse_args(
            ["doctor", "--backend", "kvm", "--checks", "H1", "H2", "H4"]
            + ["--no-openvmm", "--ci-schedule"]
        )
        self.assertTrue(args.no_openvmm)
        self.assertTrue(args.ci_schedule)
        self.assertIn("  verify-openvmm:\n", validate_runner)
        self.assertIn('    default: "false"\n', validate_runner)
        warp_probe = validate_runner.split("  warp-probe:\n", 1)[1]
        warp_probe = warp_probe.split("\nruns:\n", 1)[0]
        self.assertIn("requires\n      verify-openvmm\n", warp_probe)
        self.assertIn('    default: "false"\n', warp_probe)
        # A failed CPU profile check keeps OpenVMM's fingerprint.
        upload = validate_runner.split("    - name: Upload the CPU fingerprint\n")[1]
        upload = upload.split("\n\n", 1)[0]
        self.assertIn("if: failure() && inputs.verify-openvmm == 'true'\n", upload)
        self.assertIn("path: ${{ runner.temp }}/nvx-cpu-fingerprint.json\n", upload)
        self.assertIn("if-no-files-found: ignore\n", upload)
        # Jobs that run OpenVMM qualify the runner after downloading it.
        benchmark = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "run-benchmark"
            / "action.yml"
        ).read_text(encoding="utf-8")
        self.assertNotIn("download-artifact", benchmark)
        for workflow_name in ("run-nvx-microvm-tests.yml", "run-platform.yml"):
            with self.subTest(workflow=workflow_name):
                workflow = (
                    BuildConstants.REPO_ROOT / ".github" / "workflows" / workflow_name
                ).read_text(encoding="utf-8")
                validate = workflow.index("      - name: Validate runner\n")
                self.assertEqual(workflow.count("      - name: Validate runner\n"), 1)
                self.assertIn(
                    'verify-openvmm: "true"', workflow[validate : validate + 220]
                )
                # The microVM scenarios probe after every boot and restore;
                # the benchmarks boot guests without such probes.
                self.assertEqual(
                    'warp-probe: "true"' in workflow[validate : validate + 260],
                    workflow_name == "run-platform.yml",
                )
                for step in (
                    "      - name: Download guest kernel\n",
                    "      - name: Download Alpine initramfs\n",
                    "      - name: Download OpenVMM executable\n",
                    "      - name: Make OpenVMM executable\n",
                ):
                    self.assertLess(workflow.index(step), validate)
        self.assertLess(
            validate_runner.index("Validate Linux toolchain"),
            validate_runner.index("Qualify host time on Linux"),
        )

    def test_runner_setups_install_backend_native_openvmm_targets(self):
        linux_setup = (
            BuildConstants.REPO_ROOT / "scripts" / "setup" / "setup-linux.sh"
        ).read_text(encoding="utf-8")
        windows_setup = (
            BuildConstants.REPO_ROOT / "scripts" / "setup" / "setup-windows-whp.ps1"
        ).read_text(encoding="utf-8")

        for target in (
            "x86_64-unknown-none",
            "x86_64-unknown-uefi",
        ):
            self.assertIn(target, linux_setup)
            self.assertIn(target, windows_setup)
        self.assertIn("x86_64-unknown-linux-musl", linux_setup)
        for cross_platform_tool in (
            "x86_64-pc-windows-gnu",
            "gcc-mingw-w64-x86-64-win32",
            "mingw64-gcc",
            "x86_64-w64-mingw32-gcc",
            "x86_64-w64-mingw32-dlltool",
        ):
            self.assertNotIn(cross_platform_tool, linux_setup)

    def test_linux_runner_setup_selects_exactly_one_runner_role(self):
        # Provisioning replaces a runner's registration, so the benchmark
        # runner keeps the role that CI requires only when setup registers it.
        linux_setup = (
            BuildConstants.REPO_ROOT / "scripts" / "setup" / "setup-linux.sh"
        ).read_text(encoding="utf-8")
        self.assertIn(
            "        --benchmark-runner)\n"
            "            runner_option=$1\n"
            "            benchmark_runner=true\n"
            "            shift\n"
            "            ;;\n",
            linux_setup,
        )
        self.assertIn("\n    --benchmark-runner      ", linux_setup)
        # Registration and check mode both use the computed label set.
        self.assertIn('--labels "$expected_runner_labels"', linux_setup)
        self.assertIn(
            '"$expected_runner_labels" ] ||\n'
            '                die "GitHub Actions runner labels are not validated"',
            linux_setup,
        )

        def function(name: str) -> str:
            body = linux_setup.split(f"\n{name}() {{\n", 1)[1].split("\n}\n", 1)[0]
            return f"{name}() {{\n{body}\n}}\n"

        self.assertIn(
            "\n    expected_runner_labels=linux,${backend},virtual-machine\n",
            function("set_expected_runner_labels"),
        )
        self.assertIn(
            "\n    set_expected_runner_labels\n", function("validate_options")
        )
        if os.name != "posix":
            return

        harness = (
            "set -eu\n"
            + "".join(
                function(name)
                for name in (
                    "die",
                    "validate_runner_name",
                    "append_runner_labels",
                    "set_expected_runner_labels",
                    "validate_options",
                )
            )
            + "backend=$1\nrunner_name=$2\nbenchmark_runner=$3\n"
            "configure_runner=false\n"
            '[ -z "$runner_name" ] || configure_runner=true\n'
            "runner_only=true\ncheck_only=false\nbundle_only=false\n"
            "guest_bundle=\nextra_runner_labels=\n"
            "development_option=\nrunner_option=\n"
            "validate_options\n"
            'printf "%s\\n" "$expected_runner_labels"\n'
        )
        for backend, runner_name, benchmark_runner, expected in (
            ("kvm", "azure-kvm-1", "false", "linux,kvm,virtual-machine,general"),
            ("mshv", "", "false", "linux,mshv,virtual-machine,general"),
            ("kvm", "azure-kvm-3", "true", "linux,kvm,virtual-machine,benchmark"),
            ("mshv", "azure-mshv-4", "true", "linux,mshv,virtual-machine,benchmark"),
            ("kvm", "", "true", None),
        ):
            with self.subTest(
                backend=backend,
                runner_name=runner_name,
                benchmark_runner=benchmark_runner,
            ):
                result = subprocess.run(
                    ["sh", "-c", harness, "sh", backend, runner_name, benchmark_runner],
                    capture_output=True,
                    text=True,
                    timeout=10,
                    check=False,
                )
                if expected is None:
                    self.assertEqual(result.returncode, 1)
                    self.assertEqual(
                        result.stderr,
                        "error: --benchmark-runner requires --runner-name\n",
                    )
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(result.stdout, f"{expected}\n")

    def test_windows_runner_setup_selects_exactly_one_runner_role(self):
        setup = BuildConstants.REPO_ROOT / "scripts" / "setup" / "setup-windows-whp.ps1"
        windows_setup = setup.read_text(encoding="utf-8")
        self.assertIn("    [switch]$BenchmarkRunner,\n", windows_setup)
        self.assertIn(
            "if ($BenchmarkRunner -and\n"
            "    (-not $RunnerOnly -or [string]::IsNullOrWhiteSpace($RunnerName))) {\n"
            '    throw "-BenchmarkRunner requires -RunnerOnly and -RunnerName"\n'
            "}\n",
            windows_setup,
        )
        # Registration and check mode share one label set.
        self.assertEqual(
            windows_setup.count('@("windows", "whp", "virtual-machine")'), 1
        )
        for function_name, assignment in (
            ("Install-ActionsRunner", "\n    $labels = $ExpectedRunnerLabels\n"),
            (
                "Assert-ActionsRunner",
                "\n        $expectedLabels = $ExpectedRunnerLabels\n",
            ),
        ):
            with self.subTest(function=function_name):
                function = windows_setup.split(f"\nfunction {function_name} {{\n", 1)[1]
                self.assertIn(assignment, function.split("\n}\n", 1)[0])
        if os.name != "nt":
            return

        harness = f"""
Set-StrictMode -Version 2.0
$ErrorActionPreference = "Stop"
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    '{setup}',
    [ref]$tokens,
    [ref]$errors
)
if ($errors.Count -ne 0) {{
    throw "setup script has parse errors"
}}
$definition = $ast.Find({{
        param($node)
        $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
        $node.Name -eq "Get-ExpectedRunnerLabels"
    }}, $true)
. ([scriptblock]::Create($definition.Extent.Text))
Write-Output (Get-ExpectedRunnerLabels)
Write-Output (Get-ExpectedRunnerLabels -BenchmarkRunner)
"""
        result = run_powershell(
            ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", harness]
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.splitlines(),
            [
                "windows,whp,virtual-machine,general",
                "windows,whp,virtual-machine,benchmark",
            ],
        )

    def test_repository_pins_one_exact_rust_toolchain(self):
        root = BuildConstants.REPO_ROOT
        [toolchain] = re.findall(
            r'^channel = "([^"]*)"$',
            (root / "rust-toolchain.toml").read_text(encoding="utf-8"),
            re.MULTILINE,
        )
        # A floating channel such as `stable` lets runners drift apart (#402).
        self.assertRegex(toolchain, r"^[0-9]+\.[0-9]+\.[0-9]+$")
        self.assertEqual(OpenVMMBuildConstants.RUST_TOOLCHAIN, toolchain)
        self.assertIn("rust-toolchain.toml", ReleaseBuildConstants.PROJECT_SOURCE_PATHS)

        setup = root / "scripts" / "setup"
        # The setup scripts and the Specula runner setup take the release from
        # the setup tool manifest, which rustup cannot read.
        self.assertEqual(
            re.findall(
                r"^rust\.toolchain=(.*)$",
                (setup / "tool-versions.conf").read_text(encoding="utf-8"),
                re.MULTILINE,
            ),
            [toolchain],
        )
        for path, reader in (
            (setup / "setup-linux.sh", "\n    RUST_TOOLCHAIN=$tool_value\n"),
            (
                setup / "setup-windows-whp.ps1",
                '\n$RustToolchain = Get-ToolManifestValue $ToolManifest "rust.toolchain"\n',
            ),
            (
                root / ".github" / "specula" / "setup-runner.sh",
                '\nRUST_VERSION="$(tool_value rust.toolchain "$VERSION_PATTERN")"\n',
            ),
        ):
            with self.subTest(path=path.name):
                self.assertIn(reader, path.read_text(encoding="utf-8"))

    def test_ci_takes_rust_toolchain_from_repository_pin(self):
        github = BuildConstants.REPO_ROOT / ".github"
        workflows = github / "workflows"

        validate_runner = (
            github / "actions" / "validate-runner" / "action.yml"
        ).read_text(encoding="utf-8")
        for step_name in ("Validate Linux toolchain", "Validate Windows toolchain"):
            with self.subTest(step=step_name):
                step = _composite_action_step(validate_runner, step_name)
                self.assertIn("rust-toolchain.toml", step)
                # Report a missing toolchain without writing the trusted RUSTUP_HOME.
                self.assertEqual(_yaml_field(step, "RUSTUP_AUTO_INSTALL"), ['"0"'])

        crate_action = (github / "actions" / "check-nvx" / "action.yml").read_text(
            encoding="utf-8"
        )
        self.assertEqual(_yaml_field(crate_action, "default"), ['""'])
        install = _composite_action_step(crate_action, "Install Rust toolchains")
        self.assertIn("../rust-toolchain.toml", install)
        self.assertIn("REQUESTED_TOOLCHAIN: ${{ inputs.toolchain }}", install)
        self.assertEqual(crate_action.count("${{ inputs.toolchain }}"), 1)

        setup = (workflows / "copilot-setup-steps.yml").read_text(encoding="utf-8")
        self.assertIn("      - rust-toolchain.toml\n", setup)
        self.assertIn("      - nvx/**\n", setup)
        environment = (
            github / "actions" / "setup-agent-environment" / "action.yml"
        ).read_text(encoding="utf-8")
        self.assertIn(
            "rust-toolchain.toml",
            _composite_action_step(environment, "Resolve pinned tool versions"),
        )
        rust = _composite_action_step(environment, "Install Rust toolchains")
        self.assertIn('rustup default "${RUST_TOOLCHAIN}"', rust)
        self.assertIn("x86_64-unknown-linux-musl", rust)
        self.assertNotIn("stable", rust)

        # A binary built by another compiler must not satisfy the cache.
        build_action = (github / "actions" / "build-openvmm" / "action.yml").read_text(
            encoding="utf-8"
        )
        self.assertEqual(
            build_action.count(
                "${{ hashFiles('rust-toolchain.toml') }}-${{ steps.openvmm.outputs.sha }}"
            ),
            4,
        )

        # A new release reruns every suite that it builds; OpenVMM's own CI
        # builds its tests with OpenVMM's pin.
        for pattern in (
            ci.MICROVM_TEST_INPUT_PATHS,
            ci.BENCHMARK_INPUT_PATHS,
        ):
            self.assertIsNotNone(pattern.match("rust-toolchain.toml"))
        self.assertIsNone(ci.OPENVMM_CI_CHECK_INPUT_PATHS.match("rust-toolchain.toml"))

    def test_copilot_setup_delegates_after_checkout(self):
        github = BuildConstants.REPO_ROOT / ".github"
        source = (github / "workflows" / "copilot-setup-steps.yml").read_text(
            encoding="utf-8"
        )
        workflow = yaml.safe_load(source)
        self.assertEqual(list(workflow["jobs"]), ["copilot-setup-steps"])
        job = workflow["jobs"]["copilot-setup-steps"]
        self.assertEqual(workflow["permissions"], {"contents": "read"})
        self.assertEqual(job["permissions"], {"contents": "read"})
        workspace, checkout, prepare = job["steps"]
        self.assertEqual(workspace["id"], "workspace")
        self.assertTrue(workspace["continue-on-error"])
        self.assertEqual(checkout["with"], {"persist-credentials": False})
        self.assertTrue(checkout["uses"].startswith("actions/checkout@"))
        self.assertEqual(prepare["uses"], "./.github/actions/setup-agent-environment")
        self.assertEqual(prepare["with"], {"prior-steps": "${{ toJSON(steps) }}"})
        self.assertIn(
            "      - .github/actions/setup-agent-environment/action.yml\n", source
        )

    def test_agent_preflight_fetch_does_not_contact_submodule_remotes(self):
        source = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "workflows"
            / "shared"
            / "environment.md"
        ).read_text(encoding="utf-8")
        environment = yaml.safe_load(frontmatter(source))
        preflight = environment["steps"][1]["run"]
        fetch = next(
            shlex.split(line)
            for line in preflight.splitlines()
            if line.strip().startswith("git fetch ")
        )
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            module = root / "module"
            origin = root / "origin"
            checkout = root / "checkout"
            module.mkdir()
            origin.mkdir()

            def git(repo: Path, *args: str) -> str:
                return agentic_issue.command(
                    repo,
                    "git",
                    "-c",
                    "protocol.file.allow=always",
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    *args,
                )

            git(module, "init", "--quiet")
            git(module, "commit", "--allow-empty", "-qm", "module base")
            git(origin, "init", "--quiet", "-b", "dev")
            git(origin, "submodule", "add", "--quiet", str(module), "openvmm")
            git(origin, "commit", "-qam", "base")
            git(
                root,
                "clone",
                "--quiet",
                "--recurse-submodules",
                str(origin),
                str(checkout),
            )
            base = git(checkout, "rev-parse", "HEAD")
            pin = git(checkout / "openvmm", "rev-parse", "HEAD")
            git(checkout, "config", "fetch.recurseSubmodules", "true")
            git(
                checkout / "openvmm",
                "remote",
                "set-url",
                "origin",
                str(root / "unavailable"),
            )
            git(origin / "openvmm", "commit", "--allow-empty", "-qm", "module update")
            git(origin, "commit", "-qam", "update pin")

            agentic_issue.command(checkout, *fetch)

            self.assertEqual(
                git(checkout, "rev-parse", "origin/dev"),
                git(origin, "rev-parse", "HEAD"),
            )
            self.assertEqual(git(checkout, "rev-parse", "HEAD"), base)
            self.assertEqual(git(checkout / "openvmm", "rev-parse", "HEAD"), pin)

    def test_agentic_smoke_is_manual_staged_and_read_only(self):
        github = BuildConstants.REPO_ROOT / ".github"
        source = (github / "workflows" / "agentic-smoke.md").read_text(encoding="utf-8")
        definition = yaml.safe_load(frontmatter(source))
        triggers = definition[True]
        self.assertEqual(set(triggers), {"workflow_dispatch", "admission"})
        self.assertFalse(triggers["admission"])
        self.assertIsNone(triggers["workflow_dispatch"])
        self.assertEqual(
            definition["if"],
            "github.repository == 'microsoft/nvx' && github.ref == 'refs/heads/dev'",
        )
        self.assertEqual(
            definition["permissions"],
            {"contents": "read", "copilot-requests": "write"},
        )
        self.assertEqual(definition["network"], {})
        self.assertEqual(
            definition["tools"],
            {
                "github": False,
                "bash": ["cat /tmp/gh-aw/agent/nvx-preflight.txt"],
            },
        )
        self.assertEqual(
            definition["safe-outputs"],
            {
                "staged": True,
                "report-issues": False,
                "report-failure-as-issue": False,
                "threat-detection": {"max-ai-credits": 1},
                "create-issue": {"max": 1},
            },
        )
        self.assertLessEqual(definition["max-turns"], 5)
        self.assertLessEqual(definition["max-ai-credits"], 1)
        self.assertLessEqual(definition["timeout-minutes"], 10)
        self.assertFalse(definition["concurrency"]["cancel-in-progress"])
        self.assertEqual(definition["imports"], ["shared/environment.md"])
        environment = yaml.safe_load(
            frontmatter(
                (github / "workflows" / "shared" / "environment.md").read_text(
                    encoding="utf-8"
                )
            )
        )
        setup, preflight = environment["steps"]
        self.assertEqual(setup["uses"], "./.github/actions/setup-agent-environment")
        self.assertEqual(setup["id"], "nvx-environment")
        self.assertEqual(
            setup["with"]["python-environment"], "/tmp/gh-aw/agent/nvx-python"
        )
        for check in (
            "git remote get-url origin",
            "git fetch --no-tags --no-recurse-submodules origin dev",
            "python3 scripts/nvx.py verify",
            "git -C openvmm rev-parse HEAD",
            "git rev-parse HEAD:openvmm",
            'open("/dev/kvm", "r+b", buffering=0)',
            "fcntl.ioctl",
            "GITHUB_STEP_SUMMARY",
        ):
            self.assertIn(check, preflight["run"])

        compiled = yaml.safe_load(
            (github / "workflows" / "agentic-smoke.lock.yml").read_text(
                encoding="utf-8"
            )
        )
        self.assertEqual(set(compiled[True]), {"workflow_dispatch"})
        self.assertEqual(compiled["permissions"], {})
        jobs = compiled["jobs"]
        self.assertEqual(
            jobs["agent"]["permissions"],
            {"contents": "read", "copilot-requests": "write"},
        )
        self.assertEqual(jobs["safe_outputs"]["permissions"], {"issues": "read"})
        for name, job in jobs.items():
            with self.subTest(job=name):
                for permission, level in job.get("permissions", {}).items():
                    if level == "write":
                        self.assertTrue(
                            (
                                permission == "id-token"
                                and name in {"activation", "conclusion"}
                            )
                            or (
                                permission == "copilot-requests"
                                and name in {"agent", "detection"}
                            )
                        )
                self.assertNotIn("environment", job)
        agent_steps = jobs["agent"]["steps"]
        self.assertEqual(jobs["agent"]["timeout-minutes"], 60)
        checkout = next(
            step
            for step in agent_steps
            if step.get("uses", "").startswith("actions/checkout@")
        )
        self.assertFalse(checkout["with"]["persist-credentials"])
        prepare_index = next(
            i for i, step in enumerate(agent_steps) if step.get("uses") == setup["uses"]
        )
        self.assertLess(agent_steps.index(checkout), prepare_index)
        preflight_index = next(
            i
            for i, step in enumerate(agent_steps)
            if step.get("name") == preflight["name"]
        )
        self.assertLess(prepare_index, preflight_index)
        self.assertEqual(agent_steps[preflight_index]["run"], preflight["run"])
        self.assertIn("NVX-SMOKE-AUTH-OK", source)
        self.assertNotIn("secrets.", source)
        self.assertNotIn("CARGO_REGISTRY_TOKEN", source)

    def test_agentic_smoke_rejects_incomplete_setup_before_preflight(self):
        source = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "workflows"
            / "shared"
            / "environment.md"
        ).read_text(encoding="utf-8")
        definition = yaml.safe_load(frontmatter(source))
        script = definition["steps"][1]["run"]
        guard, separator, _ = script.partition('test "$(git remote get-url origin)"')
        self.assertTrue(separator)
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("requires bash")
        for status, failed, success in (
            ("complete", "", True),
            ("incomplete", "rust,nextest", False),
            (None, None, False),
        ):
            with self.subTest(status=status):
                environment = {
                    key: value
                    for key, value in os.environ.items()
                    if key not in {"NVX_COPILOT_SETUP", "NVX_COPILOT_SETUP_FAILED"}
                }
                if status is not None:
                    environment["NVX_COPILOT_SETUP"] = status
                if failed is not None:
                    environment["NVX_COPILOT_SETUP_FAILED"] = failed
                result = subprocess.run(
                    [bash, "-c", guard + "printf 'PREFLIGHT-REACHED\\n'\n"],
                    env=environment,
                    capture_output=True,
                    text=True,
                    timeout=10,
                    check=False,
                )
                if success:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertIn("PREFLIGHT-REACHED", result.stdout)
                else:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertNotIn("PREFLIGHT-REACHED", result.stdout)
                    self.assertIn(f"status={status or 'unset'}", result.stderr)
                    self.assertIn(f"failed={failed or 'unavailable'}", result.stderr)

    def test_agentic_output_imports_require_explicit_scope(self):
        shared = BuildConstants.REPO_ROOT / ".github" / "workflows" / "shared"
        definitions = {
            name: yaml.safe_load(
                frontmatter((shared / f"{name}.md").read_text(encoding="utf-8"))
            )
            for name in ("issues", "assignment", "pull-requests")
        }
        for name, definition in definitions.items():
            with self.subTest(import_name=name):
                self.assertNotIn(True, definition)
                self.assertNotIn("permissions", definition)
                for parameter in definition["import-schema"].values():
                    self.assertTrue(parameter.get("required") or "default" in parameter)
                self.assertFalse(
                    {
                        "merge-pull-request",
                        "submit-pull-request-review",
                        "push-to-pull-request-branch",
                    }
                    & set(definition["safe-outputs"])
                )
        issues = definitions["issues"]["safe-outputs"]
        self.assertEqual(
            issues["create-issue"]["labels"], issues["create-issue"]["allowed-labels"]
        )
        self.assertNotIn("set-issue-type", issues)
        self.assertTrue(issues["create-issue"]["deduplicate-by-title"])
        assignment = definitions["assignment"]["safe-outputs"]["assign-to-user"]
        self.assertIn("allowed", assignment)
        self.assertIn("required-labels", assignment)
        self.assertEqual(assignment["max"], 1)
        pr = definitions["pull-requests"]["safe-outputs"]["create-pull-request"]
        self.assertTrue(
            definitions["pull-requests"]["safe-outputs"]["require-agent-success"]
        )
        self.assertFalse(pr["draft"])
        self.assertFalse(pr["auto-merge"])
        self.assertFalse(pr["fallback-as-issue"])
        self.assertEqual(pr["protected-files"], "blocked")
        self.assertFalse(pr.get("excluded-files"))
        self.assertFalse(pr.get("exclude-lock-yml"))
        self.assertEqual(pr["base-branch"], "dev")
        self.assertEqual(pr["allowed-base-branches"], ["dev"])
        self.assertIn("allowed-files", pr)
        self.assertLessEqual(pr["max-patch-files"], 20)
        self.assertLessEqual(pr["max-patch-size"], 128)
        self.assertTrue(pr["signed-commits"])
        self.assertEqual(pr["github-token-for-extra-empty-commit"], "none")

    def test_agentic_preflight_requires_working_kvm_before_success_marker(self):
        source = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "workflows"
            / "shared"
            / "environment.md"
        ).read_text(encoding="utf-8")
        script = yaml.safe_load(frontmatter(source))["steps"][1]["run"]
        _, separator, remaining = script.partition("python3 - <<'PY'\n")
        self.assertTrue(separator)
        probe, separator, after = remaining.partition("\nPY\n")
        self.assertTrue(separator)
        self.assertIn("NVX-SMOKE-PREFLIGHT-OK", after)
        for failure in (None, "open", "ioctl", "version"):
            with self.subTest(failure=failure):
                device = mock.mock_open()
                device.return_value.fileno.return_value = 7
                fcntl = mock.Mock()
                fcntl.ioctl.return_value = 11 if failure == "version" else 12
                if failure == "open":
                    device.side_effect = PermissionError("KVM open denied")
                elif failure == "ioctl":
                    fcntl.ioctl.side_effect = OSError("KVM request denied")
                with (
                    mock.patch("builtins.open", device),
                    mock.patch.dict(sys.modules, {"fcntl": fcntl}),
                ):
                    if failure is None:
                        exec(compile(probe, "<agentic KVM preflight>", "exec"), {})
                    else:
                        error = SystemExit if failure == "version" else OSError
                        with self.assertRaises(error):
                            exec(compile(probe, "<agentic KVM preflight>", "exec"), {})
                device.assert_called_once_with("/dev/kvm", "r+b", buffering=0)
                if failure == "open":
                    fcntl.ioctl.assert_not_called()
                else:
                    fcntl.ioctl.assert_called_once_with(7, 0xAE00)

    def test_agentic_workflows_declare_bounded_budgets_and_serial_execution(self):
        workflows = BuildConstants.REPO_ROOT / ".github" / "workflows"
        groups: set[str] = set()
        for path in sorted(workflows.glob("*.md")):
            with self.subTest(workflow=path.name):
                definition = yaml.safe_load(
                    frontmatter(path.read_text(encoding="utf-8"))
                )
                for field, limit in (
                    ("timeout-minutes", 30),
                    ("max-turns", 50),
                    ("max-ai-credits", DEFAULT_AGENT_MAX_AI_CREDITS),
                ):
                    if path.stem == "agentic-fix-issue" and field != "timeout-minutes":
                        if field == "max-turns":
                            self.assertNotIn(field, definition)
                        else:
                            self.assertEqual(definition[field], -1)
                        continue
                    self.assertIsInstance(definition[field], int)
                    self.assertGreater(definition[field], 0)
                    self.assertLessEqual(definition[field], limit)
                if path.stem == "agentic-fix-issue":
                    self.assertEqual(
                        definition["safe-outputs"]["threat-detection"][
                            "max-ai-credits"
                        ],
                        -1,
                    )
                concurrency = definition["concurrency"]
                self.assertFalse(concurrency["cancel-in-progress"])
                self.assertEqual(concurrency["group"], path.stem)
                self.assertNotIn(concurrency["group"], groups)
                groups.add(concurrency["group"])

    def test_agent_setup_collects_caller_and_internal_failures(self):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "setup-agent-environment"
            / "action.yml"
        ).read_text(encoding="utf-8")
        definition = yaml.safe_load(action)
        steps = definition["runs"]["steps"]
        for step in steps[:-1]:
            with self.subTest(step=step["name"]):
                self.assertTrue(step["continue-on-error"])
        summary = steps[-1]
        self.assertEqual(summary["env"]["STEPS"], "${{ toJSON(steps) }}")
        self.assertEqual(summary["env"]["PRIOR_STEPS"], "${{ inputs.prior-steps }}")
        bash, jq = shutil.which("bash"), shutil.which("jq")
        if os.name != "posix" or bash is None or jq is None:
            self.skipTest("requires POSIX bash and jq")
        # Run only failure collection, without preparing or inspecting the host.
        script = summary["run"].split("if ! python3", 1)[0]
        script += 'printf "%s\\n" "${failed[@]}"\n'
        for prior, internal, expected in (
            ({}, {}, [""]),
            (
                {"workspace": {"outcome": "failure", "conclusion": "success"}},
                {"rust": {"outcome": "success"}},
                ["workspace"],
            ),
            (
                {"workspace": {"outcome": "failure"}},
                {"rust": {"outcome": "failure", "conclusion": "success"}},
                ["rust", "workspace"],
            ),
            (
                {"rust": {"outcome": "success"}},
                {"rust": {"outcome": "failure", "conclusion": "success"}},
                ["rust"],
            ),
            (
                {"rust": {"outcome": "failure"}},
                {"rust": {"outcome": "success"}},
                ["rust"],
            ),
        ):
            with self.subTest(prior=prior, internal=internal):
                result = subprocess.run(
                    [bash, "-c", script],
                    env={
                        **os.environ,
                        "PRIOR_STEPS": json.dumps(prior),
                        "STEPS": json.dumps(internal),
                    },
                    capture_output=True,
                    text=True,
                    check=False,
                    timeout=30,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines(), expected)

    def test_remote_actions_are_pinned_to_release_commits(self):
        # A tag or a branch is a pointer that whoever controls the action's
        # repository can move, so every remote action names a full commit SHA
        # and the release whose commit it is (doc/ci.md#action-references).
        # Local actions come from the checkout itself.
        references = [
            reference
            for reference in _action_references()
            if not reference[1].startswith("./")
        ]

        self.assertTrue(references)
        for location, reference, comment in references:
            with self.subTest(location=location):
                self.assertRegex(reference, r"^[\w.-]+/[^@\s]+@[0-9a-f]{40}$")
                self.assertRegex(comment, r"^ # v\d+\.\d+\.\d+$")

    def test_ci_artifact_actions_use_node24(self):
        # The artifact actions run on Node 24 from upload-artifact v6 and
        # download-artifact v7. A pin names a commit, so the release comes
        # from its version comment.
        minimum = {"actions/upload-artifact": 6, "actions/download-artifact": 7}
        found = dict.fromkeys(minimum, 0)
        for location, reference, comment in _action_references():
            action = reference.partition("@")[0]
            if action not in minimum:
                continue
            found[action] += 1
            with self.subTest(location=location):
                release = re.fullmatch(r" # v(\d+)\.\d+\.\d+", comment)
                if release is None:
                    self.fail(f"{reference} names no release: {comment!r}")
                self.assertGreaterEqual(int(release[1]), minimum[action])

        self.assertTrue(all(found.values()), found)

    def test_cli_validation_runs_every_script_test_module(self):
        # Each scripts/test_*.py module must run in both CLI validation jobs;
        # the retired test_control_session.py once ran in neither (#229).
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "validate-nvx"
            / "action.yml"
        ).read_text(encoding="utf-8")
        modules = {
            path.name
            for path in (BuildConstants.REPO_ROOT / "scripts").glob("test_*.py")
        }
        self.assertIn("test_nvx_ci_setup.py", modules)
        for step in ("Validate NVX CLI on Linux", "Validate NVX CLI on Windows"):
            with self.subTest(step=step):
                script = _composite_action_script(action, step)
                invoked = re.findall(r"(?:^|\s)scripts[/\\](test_\w+\.py)", script)
                self.assertEqual(sorted(invoked), sorted(modules))

    @unittest.skipUnless(os.name == "nt", "requires Windows PowerShell")
    def test_windows_cli_validation_stops_at_each_failed_command(self):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "validate-nvx"
            / "action.yml"
        ).read_text(encoding="utf-8")
        script = _composite_action_script(action, "Validate NVX CLI on Windows")
        command_count = sum(
            line.lstrip().startswith("python ") for line in script.splitlines()
        )
        self.assertGreater(command_count, 0)
        # Without a shard, which the CI job that runs this test sets, the step
        # runs every command.
        stub = """
$env:VALIDATE_NVX_SHARD = ""
$CommandCount = 0
function python {
    $script:CommandCount += 1
    Write-Output "python-$script:CommandCount"
    $global:LASTEXITCODE = 0
    if ($script:CommandCount -eq $script:FailureAt) {
        $global:LASTEXITCODE = 37
    }
}
"""
        for failure_at in range(command_count + 1):
            with self.subTest(failure_at=failure_at):
                result = run_powershell(
                    [
                        "powershell.exe",
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        f"$FailureAt = {failure_at}\n{stub}\n{script}",
                    ]
                )
                self.assertEqual(
                    result.returncode, 37 if failure_at else 0, result.stderr
                )
                self.assertEqual(
                    result.stdout.splitlines(),
                    [
                        f"python-{index}"
                        for index in range(1, (failure_at or command_count) + 1)
                    ],
                )

    @unittest.skipUnless(os.name == "nt", "requires Windows PowerShell")
    def test_windows_cli_validation_runs_each_command_in_one_shard(self):
        # Each shard installs the requirements and compiles scripts/, then
        # runs the commands that no other shard runs: the first its half of
        # the unit tests, and the second the other half and what follows it.
        # Without a shard, the step runs every command in its order.
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "validate-nvx"
            / "action.yml"
        ).read_text(encoding="utf-8")
        script = _composite_action_script(action, "Validate NVX CLI on Windows")
        commands = [
            line.strip()
            for line in script.splitlines()
            if line.lstrip().startswith("python ")
        ]
        stub = """
function python {
    Write-Output "python $args"
    $global:LASTEXITCODE = 0
}
"""
        ran: dict[str, list[str]] = {}
        for shard in ("", "1", "2"):
            result = run_powershell(
                [
                    "powershell.exe",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    f'$env:VALIDATE_NVX_SHARD = "{shard}"\n{stub}\n{script}',
                ]
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            ran[shard] = result.stdout.splitlines()
        setup = [
            "python -m pip install --requirement scripts/setup/azure/requirements.txt",
            "python -m compileall -q scripts",
        ]
        self.assertEqual(ran[""], commands)
        for shard in ("1", "2"):
            with self.subTest(shard=shard):
                self.assertEqual(ran[shard][:2], setup)
                self.assertTrue(ran[shard][2].startswith("python -m unittest scripts/"))
        self.assertEqual(ran["1"][2:] + ran["2"][2:], commands[2:])


if __name__ == "__main__":
    unittest.main()
