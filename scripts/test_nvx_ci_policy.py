#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import itertools
import re
import sys
import unittest
from collections.abc import Callable, Mapping
from pathlib import Path
from typing import Any, cast

import yaml

sys.path.insert(0, str(Path(__file__).parent))
from nvx_tools import (  # noqa: E402
    ci,
)
from nvx_tools.build_constants import (  # noqa: E402
    BuildConstants,
)
from nvx_tools_testing import (
    expression_conjuncts as _expression_conjuncts,
)
from nvx_tools_testing import (
    outer_parentheses_enclose as _outer_parentheses_enclose,
)
from nvx_tools_testing import workflow_job as _workflow_job

_EXPRESSION_TOKEN = re.compile(
    r"\s*(?:(?P<number>[0-9]+(?:\.[0-9]+)?)|(?P<string>'(?:[^']|'')*')|"
    r"(?P<operator>==|!=|<=|>=|&&|\|\||[!<>().,\[\]])|"
    r"(?P<name>[A-Za-z_][A-Za-z0-9_-]*))"
)


def _expression_truthy(value: Any) -> bool:
    """Return whether GitHub treats a value as true: all but false, 0, NaN,
    the empty string, and null."""
    if value is None or value is False or value == "":
        return False
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return value == value and value != 0
    return True


def _expression_number(value: Any) -> float:
    if value is None:
        return 0.0
    if isinstance(value, (bool, int, float)):
        return float(value)
    if isinstance(value, str):
        try:
            return float(value) if value.strip() else 0.0
        except ValueError:
            return float("nan")
    return float("nan")


def _expressions_equal(left: Any, right: Any) -> bool:
    """Compare as GitHub's `==` does: strings ignoring case, values of one
    type directly, and values of different types as numbers."""
    if isinstance(left, str) and isinstance(right, str):
        return left.casefold() == right.casefold()
    if type(left) is type(right):
        return left == right
    return _expression_number(left) == _expression_number(right)


def _evaluate_expression(
    text: str,
    context: Mapping[str, Any],
    functions: Mapping[str, Callable[..., Any]],
) -> Any:
    """Evaluate a GitHub Actions expression, as far as the CI workflow's job
    conditions and settings use one: literals, contexts and their properties,
    `!`, `==` and `!=`, `&&` and `||`, which return an operand as GitHub's do,
    parentheses, and calls of `functions`."""
    expression = " ".join(text.split())
    if expression.startswith("${{") and expression.endswith("}}"):
        expression = expression[3:-2].strip()
    tokens: list[tuple[str, str]] = []
    position = 0
    while position < len(expression):
        match = _EXPRESSION_TOKEN.match(expression, position)
        if match is None or match.lastgroup is None:
            raise AssertionError(f"cannot read {expression[position:]!r}")
        tokens.append((match.lastgroup, match.group(match.lastgroup)))
        position = match.end()
    index = 0

    def peek() -> str | None:
        return tokens[index][1] if index < len(tokens) else None

    def take(expected: str | None = None) -> tuple[str, str]:
        nonlocal index
        if index == len(tokens):
            raise AssertionError(f"{expression!r} ends early")
        token = tokens[index]
        if expected is not None and token[1] != expected:
            raise AssertionError(f"expected {expected!r} in {expression!r}")
        index += 1
        return token

    def primary() -> Any:
        kind, value = take()
        if value == "(":
            result = disjunction()
            take(")")
            return result
        if kind == "number":
            return float(value)
        if kind == "string":
            return value[1:-1].replace("''", "'")
        if kind != "name":
            raise AssertionError(f"unexpected {value!r} in {expression!r}")
        if value in ("true", "false"):
            return value == "true"
        if value == "null":
            return None
        if peek() == "(":
            take("(")
            arguments: list[Any] = []
            while peek() != ")":
                if arguments:
                    take(",")
                arguments.append(disjunction())
            take(")")
            return functions[value](*arguments)
        result: Any = context.get(value)
        while peek() in (".", "["):
            if take()[1] == ".":
                key: Any = take()[1]
            else:
                key = disjunction()
                take("]")
            result = (
                cast(Mapping[Any, Any], result).get(key)
                if isinstance(result, Mapping)
                else None
            )
        return result

    def unary() -> Any:
        if peek() == "!":
            take("!")
            return not _expression_truthy(unary())
        return primary()

    def comparison() -> Any:
        left = unary()
        if peek() in ("==", "!="):
            operator = take()[1]
            equal = _expressions_equal(left, unary())
            return equal if operator == "==" else not equal
        return left

    def conjunction() -> Any:
        result = comparison()
        while peek() == "&&":
            take("&&")
            right = comparison()
            result = right if _expression_truthy(result) else result
        return result

    def disjunction() -> Any:
        result = conjunction()
        while peek() == "||":
            take("||")
            right = conjunction()
            result = result if _expression_truthy(result) else right
        return result

    result = disjunction()
    if index != len(tokens):
        raise AssertionError(f"unexpected {tokens[index][1]!r} in {expression!r}")
    return result


def _expression_string(value: Any) -> str:
    """Return a value as GitHub writes it into a string."""
    if value is None:
        return ""
    if isinstance(value, bool):
        return str(value).lower()
    if isinstance(value, float) and value.is_integer():
        return str(int(value))
    return str(value)


def _interpolate_expressions(
    text: str,
    context: Mapping[str, Any],
    functions: Mapping[str, Callable[..., Any]],
) -> Any:
    """Return the value of a workflow setting: that of its expression when the
    setting is one, and otherwise its text with each expression replaced by
    its value."""
    pieces = re.split(r"\$\{\{(.*?)\}\}", text.strip(), flags=re.DOTALL)
    if len(pieces) == 3 and not pieces[0] and not pieces[2]:
        return _evaluate_expression(pieces[1], context, functions)
    return "".join(
        _expression_string(_evaluate_expression(piece, context, functions))
        if index % 2
        else piece
        for index, piece in enumerate(pieces)
    )


def _job_status_functions(succeeded: bool) -> dict[str, Callable[[], Any]]:
    """Return the status functions of a job's condition in a run that nobody
    cancels and whose jobs never fail, once the jobs that it needs ended."""
    return {
        "always": lambda: True,
        "cancelled": lambda: False,
        "failure": lambda: False,
        "success": lambda: succeeded,
    }


def _simulate_workflow_jobs(
    workflow: Mapping[str, Any],
    github: Mapping[str, Any],
    outputs: Mapping[str, Mapping[str, str]],
) -> dict[str, str]:
    """Return the result of each job of a workflow run whose jobs all succeed
    when they run: `success` for each job whose condition holds once the jobs
    that it needs have their results, and `skipped` for the others. `outputs`
    gives the outputs of jobs by name."""
    jobs: Mapping[str, Mapping[str, Any]] = workflow["jobs"]

    def needs(name: str) -> list[str]:
        value = jobs[name].get("needs", [])
        return [value] if isinstance(value, str) else list(value)

    results: dict[str, str] = {}
    pending = list(jobs)
    while pending:
        name = next(
            (name for name in pending if all(need in results for need in needs(name))),
            None,
        )
        if name is None:
            raise AssertionError(f"these jobs wait for one another: {pending}")
        pending.remove(name)
        condition = " ".join(str(jobs[name].get("if", "success()")).split())
        if condition.startswith("${{") and condition.endswith("}}"):
            condition = condition[3:-2].strip()
        # A condition without a status function also needs every job that it
        # needs to succeed.
        if not re.search(r"\b(?:always|success|failure|cancelled)\(\)", condition):
            condition = f"success() && ({condition})"
        none: dict[str, str] = {}
        needed: dict[str, dict[str, Any]] = {
            need: {
                "result": results[need],
                "outputs": (
                    outputs.get(need, none) if results[need] == "success" else none
                ),
            }
            for need in needs(name)
        }
        context: dict[str, Any] = {"github": github, "needs": needed}
        functions = _job_status_functions(
            all(results[need] == "success" for need in needs(name))
        )
        runs = _expression_truthy(_evaluate_expression(condition, context, functions))
        results[name] = "success" if runs else "skipped"
    return results


class CiConfigurationTests(unittest.TestCase):
    def test_ci_needs_reference_declared_jobs(self):
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        jobs = set(
            re.findall(
                r"^  ([A-Za-z0-9_-]+):$",
                workflow.split("jobs:\n", 1)[1],
                re.MULTILINE,
            )
        )
        for job_name in sorted(jobs):
            job = _workflow_job(workflow, job_name)
            match = re.search(r"^    needs:(.*)$", job, re.MULTILINE)
            if match is None:
                continue
            inline = match.group(1).strip()
            if inline:
                dependencies = {name.strip() for name in inline.strip("[]").split(",")}
            else:
                dependencies = set(
                    re.findall(
                        r"^      - ([A-Za-z0-9_-]+)$",
                        job.split("    if:", 1)[0],
                        re.MULTILINE,
                    )
                )
            with self.subTest(job=job_name):
                self.assertLessEqual(
                    dependencies,
                    jobs,
                    f"undefined job dependencies: {dependencies - jobs}",
                )
        required = _workflow_job(workflow, "required-status-check")
        self.assertIn("      - nvx\n", required)
        self.assertIn("${{ needs.nvx.result }}", required)

    def test_required_ci_result_policy(self):
        always_successful = {
            "quality",
            "nvx",
            "openvmm-changes",
        }
        # Jobs that succeed whenever the repository's jobs run.
        repository = (
            always_successful
            | set(ci.REQUIRED_CI_NVX_BUILD_JOBS)
            | set(ci.REQUIRED_CI_CLI_JOBS)
        )
        builds = set(ci.REQUIRED_CI_BUILD_JOBS)
        # The check of OpenVMM's CI needs no secret and no artifact, so it runs
        # whenever its flag is set, for a pull request from a fork too.
        openvmm_ci = {ci.REQUIRED_CI_OPENVMM_CI_JOB}
        microvm_tests = set(ci.REQUIRED_CI_MICROVM_TEST_JOBS)
        debug_kernel_pull_request = set(ci.REQUIRED_CI_MICROVM_DEBUG_JOBS)
        debug_kernel_merge_group = set(ci.REQUIRED_CI_MICROVM_DEBUG_MERGE_GROUP_JOBS)
        debug_kernel_push = set(ci.REQUIRED_CI_MICROVM_DEBUG_PUSH_JOBS)
        artifacts = {
            ci.REQUIRED_CI_ARTIFACT_JOB,
            ci.REQUIRED_CI_DISTRO_ARTIFACT_JOB,
            ci.REQUIRED_CI_DEBUG_KERNEL_JOB,
        }
        # Each platform's package job runs whenever its platform job does.
        platforms = set(ci.REQUIRED_CI_PLATFORM_JOBS) | set(ci.REQUIRED_CI_PACKAGE_JOBS)
        # A same-repository pull request that builds the guest artifacts also
        # rehearses their reuse.
        rehearsal = {ci.REQUIRED_CI_GUEST_ARTIFACT_REUSE_JOB}
        microvm_pull_request = microvm_tests | debug_kernel_pull_request
        microvm_merge_group = microvm_tests | debug_kernel_merge_group
        microvm_full = microvm_tests | debug_kernel_pull_request | debug_kernel_push
        full_matrix = (
            repository | artifacts | builds | openvmm_ci | microvm_full | platforms
        )
        gate = {"performance-gate"}
        # Event, same repository, the change detector's outputs (guest
        # artifacts, OpenVMM binaries, OpenVMM CI check, NVX microVM tests,
        # platform benchmarks and packages), and the jobs that must succeed;
        # every other required job must be skipped.
        everything = (True, True, True, True, True)
        cases = (
            # Documentation, or a change to no suite's inputs.
            ("pull_request", True, (False,) * 5, repository),
            # Only the benchmarks or the packages change.
            (
                "pull_request",
                True,
                (True, True, False, False, True),
                repository | artifacts | rehearsal | builds | platforms | gate,
            ),
            # Only the microVM tests change.
            (
                "pull_request",
                True,
                (True, True, False, True, False),
                repository | artifacts | rehearsal | builds | microvm_pull_request,
            ),
            # Only the OpenVMM CI check, which needs nothing built.
            (
                "pull_request",
                True,
                (False, False, True, False, False),
                repository | openvmm_ci,
            ),
            (
                "pull_request",
                True,
                everything,
                repository
                | artifacts
                | rehearsal
                | builds
                | openvmm_ci
                | microvm_pull_request
                | platforms
                | gate,
            ),
            # A pull request that changes neither the pin nor the check.
            (
                "pull_request",
                True,
                (True, True, False, True, True),
                repository
                | artifacts
                | rehearsal
                | builds
                | microvm_pull_request
                | platforms
                | gate,
            ),
            # A job runs only when the jobs that build its artifacts run, as
            # its condition in ci.yml says, whatever the flags claim.
            (
                "pull_request",
                True,
                (False, True, True, True, True),
                repository | builds | openvmm_ci,
            ),
            (
                "pull_request",
                True,
                (True, False, False, True, True),
                repository | artifacts | rehearsal,
            ),
            ("pull_request", False, (False,) * 5, always_successful),
            (
                "pull_request",
                False,
                (True, True, False, False, True),
                always_successful | artifacts,
            ),
            (
                "pull_request",
                False,
                (False, False, True, False, False),
                always_successful | openvmm_ci,
            ),
            (
                "pull_request",
                False,
                everything,
                always_successful | artifacts | openvmm_ci,
            ),
            # A merge group runs a same-repository pull request's jobs, whatever
            # repository its pull requests come from, but not the rehearsal of
            # the guest artifact reuse, which its pull request's run made.
            ("merge_group", True, (False,) * 5, repository),
            (
                "merge_group",
                True,
                (True, True, False, False, True),
                repository | artifacts | builds | platforms | gate,
            ),
            (
                "merge_group",
                True,
                (True, True, False, True, False),
                repository | artifacts | builds | microvm_merge_group,
            ),
            (
                "merge_group",
                True,
                (False, False, True, False, False),
                repository | openvmm_ci,
            ),
            (
                "merge_group",
                True,
                everything,
                repository
                | artifacts
                | builds
                | openvmm_ci
                | microvm_merge_group
                | platforms
                | gate,
            ),
            (
                "merge_group",
                False,
                everything,
                repository
                | artifacts
                | builds
                | openvmm_ci
                | microvm_merge_group
                | platforms
                | gate,
            ),
            ("push", True, (False,) * 5, repository),
            (
                "push",
                True,
                (True, True, False, False, True),
                repository | artifacts | builds | platforms,
            ),
            (
                "push",
                True,
                (True, True, False, True, True),
                repository | artifacts | builds | microvm_full | platforms,
            ),
            (
                "push",
                True,
                (False, False, True, False, False),
                repository | openvmm_ci,
            ),
            ("push", True, everything, full_matrix),
            ("schedule", False, everything, full_matrix),
            ("workflow_dispatch", False, everything, full_matrix),
        )
        for event_name, same_repository, flags, successful_jobs in cases:
            changes = ci.CiChanges(*flags)
            with self.subTest(
                event_name=event_name,
                same_repository=same_repository,
                changes=changes,
            ):
                expected = ci.required_ci_expected_results(
                    event_name,
                    same_repository=same_repository,
                    changes=changes,
                )
                self.assertEqual(set(expected), set(ci.REQUIRED_CI_RESULT_ENVIRONMENTS))
                self.assertEqual(
                    {job for job, result in expected.items() if result == "success"},
                    successful_jobs,
                )
                self.assertEqual(
                    ci.required_ci_failures(
                        event_name,
                        same_repository=same_repository,
                        changes=changes,
                        results=expected,
                    ),
                    [],
                )

                for job, expected_result in expected.items():
                    unexpected = expected.copy()
                    unexpected[job] = (
                        "skipped" if expected_result == "success" else "success"
                    )
                    with self.subTest(job=job, actual=unexpected[job]):
                        self.assertEqual(
                            ci.required_ci_failures(
                                event_name,
                                same_repository=same_repository,
                                changes=changes,
                                results=unexpected,
                            ),
                            [
                                f"{job}: expected {expected_result}, "
                                f"got {unexpected[job]}"
                            ],
                        )

                for job in expected:
                    failed = expected.copy()
                    failed[job] = "failure"
                    with self.subTest(job=job, actual="failure"):
                        self.assertEqual(
                            ci.required_ci_failures(
                                event_name,
                                same_repository=same_repository,
                                changes=changes,
                                results=failed,
                            ),
                            [f"{job}: expected {expected[job]}, got failure"],
                        )

    def test_required_ci_job_uses_tested_policy(self):
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        job = _workflow_job(workflow, "required-status-check")

        self.assertIn("python3 scripts/nvx.py check-required-ci", job)
        self.assertIn('--same-repository "${SAME_REPOSITORY}"', job)
        self.assertIn(
            "github.event.pull_request.head.repo.full_name == github.repository",
            job,
        )
        self.assertLess(
            job.index("uses: actions/checkout@"),
            job.index("python3 scripts/nvx.py check-required-ci"),
        )
        self.assertIn("persist-credentials: false", job)
        # Each job that the policy checks reaches it as its own result.
        for job_name, environment in ci.REQUIRED_CI_RESULT_ENVIRONMENTS.items():
            with self.subTest(environment=environment):
                self.assertIn(f"      - {job_name}\n", job)
                self.assertIn(
                    f"          {environment}: ${{{{ needs.{job_name}.result }}}}\n",
                    job,
                )
        # Every suite flag reaches the policy as the detector reported it.
        detector = _workflow_job(workflow, "openvmm-changes")
        for output in ci.CI_CHANGE_OUTPUTS:
            environment = output.upper().replace("-", "_")
            with self.subTest(output=output):
                self.assertIn(
                    f"      {output}: ${{{{ steps.changes.outputs.{output} }}}}",
                    detector,
                )
                self.assertIn(
                    f"          {environment}: "
                    f"${{{{ needs.openvmm-changes.outputs.{output} }}}}",
                    job,
                )
                self.assertIn(f'--{output} "${{{environment}}}"', job)

    def test_ci_full_run_triggers_and_concurrency_are_separate(self):
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        header = workflow.split("\njobs:\n", 1)[0]

        self.assertIn('  schedule:\n    - cron: "17 5 * * *"\n', header)
        self.assertIn("  workflow_dispatch:\n\nconcurrency:\n", header)
        self.assertIn(
            "(github.event_name == 'schedule' || "
            "github.event_name == 'workflow_dispatch') && "
            "format('full-{0}', github.run_id) || "
            "github.event_name == 'merge_group' && "
            "format('merge-group-{0}', github.run_id) || "
            "github.event.pull_request.number || github.ref",
            header,
        )
        self.assertIn(
            "cancel-in-progress: ${{ github.event_name == 'pull_request' }}",
            header,
        )

    def test_ci_runs_pull_requests_of_any_base(self):
        # A pull request stacked on another's branch gets its own checks, and
        # keeps them when GitHub retargets it to dev. GitHub reports a retarget
        # as an `edited` event, like each edit of a title or a body, so a run
        # for it would cancel the run in progress or replace its result with a
        # placeholder (doc/ci.md#stacked-pull-requests).
        workflow = yaml.safe_load(
            (BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(
                encoding="utf-8"
            )
        )
        # PyYAML reads the `on` key as true.
        self.assertEqual(
            workflow[True]["pull_request"],
            {"types": ["opened", "synchronize", "reopened", "ready_for_review"]},
        )

    def test_ci_runs_the_merge_groups_of_dev(self):
        # The merge queue waits for the required check of each of its groups,
        # which only a run of this workflow for the group reports
        # (doc/ci.md#merge-queue).
        text = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        workflow = yaml.safe_load(text)
        # PyYAML reads the `on` key as true.
        triggers = workflow[True]
        self.assertEqual(
            triggers["merge_group"],
            {"types": ["checks_requested"], "branches": ["dev"]},
        )
        self.assertEqual(triggers["push"]["branches"], ["dev", "feature/nvx-refactor"])

        # The detector compares a merge group's head with the commit on which
        # the queue built it: dev, or the group of the pull request ahead.
        detector = next(
            step
            for step in workflow["jobs"]["openvmm-changes"]["steps"]
            if step.get("id") == "changes"
        )
        base, head, before, parent, tip = (
            "1" * 40,
            "2" * 40,
            "3" * 40,
            "4" * 40,
            "5" * 40,
        )
        group = f"refs/heads/gh-readonly-queue/dev/pr-7-{parent}"
        events = {
            "pull_request": (
                {
                    "sha": tip,
                    "event": {
                        "pull_request": {"base": {"sha": base}, "head": {"sha": head}}
                    },
                },
                base,
                head,
            ),
            "merge_group": (
                {
                    "sha": tip,
                    "ref": group,
                    "event": {
                        "merge_group": {
                            "base_sha": parent,
                            "head_sha": tip,
                            "head_ref": group,
                            "base_ref": "refs/heads/dev",
                        }
                    },
                },
                parent,
                tip,
            ),
            "push": ({"sha": tip, "event": {"before": before}}, before, tip),
        }
        for event_name, (github, expected_base, expected_head) in events.items():
            with self.subTest(event_name=event_name):
                context = {"github": {"event_name": event_name, **github}}
                for variable, expected in (
                    ("BASE_SHA", expected_base),
                    ("HEAD_SHA", expected_head),
                ):
                    self.assertEqual(
                        _evaluate_expression(detector["env"][variable], context, {}),
                        expected,
                    )

        # Each group's run has a concurrency group of its own, which neither
        # waits for nor cancels another run. A pull request that returns to
        # the queue on the same base gets its earlier group's ref again, whose
        # run must not hold the new group's.
        concurrency = workflow["concurrency"]

        def format_expression(template: str, *values: object) -> str:
            return template.format(*values)

        functions: dict[str, Callable[..., Any]] = {"format": format_expression}

        def settings(github: Mapping[str, Any], run_id: int) -> tuple[Any, ...]:
            context: dict[str, Any] = {
                "github": {"workflow": "CI", "run_id": run_id, **github}
            }
            return tuple(
                _interpolate_expressions(str(concurrency[key]), context, functions)
                for key in ("group", "cancel-in-progress", "queue")
            )

        def merge_group(ref: str, head: str) -> dict[str, Any]:
            return {
                "event_name": "merge_group",
                "ref": ref,
                "event": {"merge_group": {"head_ref": ref, "head_sha": head}},
            }

        first = settings(merge_group(group, tip), 101)
        # The returning group's run, on the same ref with another head, and a
        # second run of one group, which shares its ref and its head.
        returned = settings(merge_group(group, before), 102)
        repeated = settings(merge_group(group, tip), 103)
        push = settings({"event_name": "push", "ref": "refs/heads/dev"}, 104)
        # A push to feature/nvx-refactor queues as dev's do, in a group of its
        # own (doc/ci.md#feature-branch-pushes).
        feature_push = settings(
            {"event_name": "push", "ref": "refs/heads/feature/nvx-refactor"}, 106
        )
        pull_request = settings(
            {
                "event_name": "pull_request",
                "ref": "refs/pull/7/merge",
                "event": {"pull_request": {"number": 7}},
            },
            105,
        )
        self.assertEqual(first, ("ci-CI-merge-group-101", False, "max"))
        self.assertEqual(push, ("ci-CI-refs/heads/dev", False, "max"))
        self.assertEqual(
            feature_push, ("ci-CI-refs/heads/feature/nvx-refactor", False, "max")
        )
        self.assertEqual(pull_request, ("ci-CI-7", True, "single"))
        self.assertEqual(
            len(
                {
                    first[0],
                    returned[0],
                    repeated[0],
                    push[0],
                    feature_push[0],
                    pull_request[0],
                }
            ),
            6,
        )

    def test_ci_job_conditions_follow_the_required_result_policy(self):
        # Each job's condition, evaluated for each event and each selection of
        # the change detector in a run whose jobs succeed when they run, runs
        # exactly the jobs that check-required-ci expects, so that a condition
        # that a merge group, which no pull request's run exercises, would
        # take wrongly fails here rather than in the merge queue.
        workflow = yaml.safe_load(
            (BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(
                encoding="utf-8"
            )
        )
        repository = "microsoft/nvx"

        def pull_request(full_name: str, base: str = "dev") -> dict[str, Any]:
            return {
                "ref": "refs/pull/7/merge",
                "base_ref": base,
                "event": {
                    "pull_request": {
                        "number": 7,
                        "draft": False,
                        "base": {"ref": base},
                        "head": {"repo": {"full_name": full_name}},
                    }
                },
            }

        # A pull request stacked on another's branch runs as one to dev does.
        scenarios: tuple[tuple[str, bool, dict[str, Any]], ...] = (
            ("pull_request", True, pull_request(repository)),
            ("pull_request", False, pull_request("contributor/nvx")),
            ("pull_request", True, pull_request(repository, "feature")),
            ("pull_request", False, pull_request("contributor/nvx", "feature")),
            (
                "merge_group",
                True,
                {
                    "ref": f"refs/heads/gh-readonly-queue/dev/pr-7-{'1' * 40}",
                    "event": {"merge_group": {"base_ref": "refs/heads/dev"}},
                },
            ),
            ("push", True, {"ref": "refs/heads/dev", "event": {}}),
            # A push to feature/nvx-refactor runs as a dev push does, but
            # publishes and records nothing (doc/ci.md#feature-branch-pushes).
            ("push", True, {"ref": "refs/heads/feature/nvx-refactor", "event": {}}),
            ("schedule", True, {"ref": "refs/heads/dev", "event": {}}),
            ("workflow_dispatch", True, {"ref": "refs/heads/dev", "event": {}}),
        )
        for event_name, same_repository, github in scenarios:
            selections = (
                itertools.product((False, True), repeat=len(ci.CI_CHANGE_OUTPUTS))
                if event_name in ci.CI_CLASSIFIED_EVENTS
                else [(True,) * len(ci.CI_CHANGE_OUTPUTS)]
            )
            context = {"event_name": event_name, "repository": repository, **github}
            for flags in selections:
                changes = ci.CiChanges(*flags)
                outputs = {
                    "openvmm-changes": {
                        output: str(selected).lower()
                        for output, selected in changes.outputs().items()
                    }
                }
                with self.subTest(
                    event_name=event_name,
                    same_repository=same_repository,
                    changes=changes,
                ):
                    results = _simulate_workflow_jobs(workflow, context, outputs)
                    expected = ci.required_ci_expected_results(
                        event_name, same_repository=same_repository, changes=changes
                    )
                    self.assertEqual({job: results[job] for job in expected}, expected)
                    self.assertEqual(results["required-status-check"], "success")
                    # Only a dev push publishes its release and records its
                    # performance results, and only once its platform jobs
                    # ran; only a full run publishes the crate and persists the
                    # results that the pushes recorded.
                    published = (
                        "success"
                        if event_name == "push"
                        and github["ref"] == "refs/heads/dev"
                        and expected["platform-kvm"] == "success"
                        else "skipped"
                    )
                    self.assertEqual(results["release"], published)
                    self.assertEqual(results["performance-record"], published)
                    self.assertEqual(
                        results["performance-persist"],
                        "success" if event_name in ci.CI_FULL_RUN_EVENTS else "skipped",
                    )
                    self.assertEqual(
                        results["crate-package"],
                        "success" if event_name in ci.CI_FULL_RUN_EVENTS else "skipped",
                    )
                    # Only a merge group cancels the runs of superseded groups.
                    self.assertEqual(
                        results["cancel-superseded-merge-groups"],
                        "success" if event_name == "merge_group" else "skipped",
                    )

    def test_ci_dev_pushes_queue_while_pull_requests_cancel(self):
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        header = workflow.split("\njobs:\n", 1)[0]
        concurrency = header.split("\nconcurrency:\n", 1)[1].split("\n\n", 1)[0]

        # GitHub rejects `queue: max` with `cancel-in-progress: true`, so a
        # static queue mode would stop every pull-request run from starting.
        self.assertIn(
            "\n  cancel-in-progress: ${{ github.event_name == 'pull_request' }}\n",
            concurrency,
        )
        self.assertIn(
            "\n  queue: ${{ github.event_name == 'pull_request' && "
            "'single' || 'max' }}",
            concurrency,
        )
        self.assertNotRegex(concurrency, r"(?m)^\s*queue:\s*['\"]?max")

    def test_ci_repository_jobs_run_for_every_non_pull_request_event(self):
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        repository_gate = (
            "github.event_name != 'pull_request' ||\n"
            "          github.event.pull_request.head.repo.full_name "
            "== github.repository"
        )
        gated_jobs = (
            *ci.REQUIRED_CI_NVX_BUILD_JOBS,
            *ci.REQUIRED_CI_CLI_JOBS,
            *ci.REQUIRED_CI_BUILD_JOBS,
            *ci.REQUIRED_CI_MICROVM_TEST_JOBS,
            *ci.REQUIRED_CI_MICROVM_DEBUG_JOBS,
            *ci.REQUIRED_CI_PLATFORM_JOBS,
            *ci.REQUIRED_CI_PACKAGE_JOBS,
        )
        for job_name in gated_jobs:
            with self.subTest(job=job_name):
                self.assertIn(repository_gate, _workflow_job(workflow, job_name))
        # The check of OpenVMM's CI needs no secret, so a pull request from a
        # fork runs it too.
        self.assertNotIn(
            repository_gate, _workflow_job(workflow, ci.REQUIRED_CI_OPENVMM_CI_JOB)
        )
        qualification = _workflow_job(workflow, "verify-static-runtime-x86_64")
        self.assertNotIn(
            "github.event_name == 'push' ||", workflow.replace(qualification, "", 1)
        )
        qualifier_job = yaml.safe_load(workflow)["jobs"]["verify-static-runtime-x86_64"]
        self.assertNotIn("github.event_name", qualifier_job["if"])
        for job_name in ci.REQUIRED_CI_MICROVM_DEBUG_PUSH_JOBS:
            with self.subTest(job=job_name):
                job = _workflow_job(workflow, job_name)
                self.assertIn("github.event_name != 'pull_request' &&", job)
                if job_name in ci.REQUIRED_CI_MICROVM_DEBUG_MERGE_GROUP_JOBS:
                    self.assertNotIn("github.event_name != 'merge_group' &&", job)
                else:
                    self.assertIn("github.event_name != 'merge_group' &&", job)
                self.assertNotIn("github.event_name == 'push'", job)

    def test_ci_full_runs_do_not_publish_record_or_save_caches(self):
        github = BuildConstants.REPO_ROOT / ".github"
        workflow = (github / "workflows" / "ci.yml").read_text(encoding="utf-8")
        push_to_dev = (
            "github.event_name == 'push' &&\n        github.ref == 'refs/heads/dev' &&"
        )
        for job_name in ("release", "performance-record"):
            with self.subTest(job=job_name):
                self.assertIn(push_to_dev, _workflow_job(workflow, job_name))
        # A full run of dev persists the results that the dev pushes recorded,
        # whatever its own jobs do, and never its own results.
        persist = yaml.safe_load(workflow)["jobs"]["performance-persist"]
        self.assertEqual(
            _expression_conjuncts(persist["if"]),
            [
                "( github.event_name == 'schedule' || "
                "github.event_name == 'workflow_dispatch' )",
                "github.ref == 'refs/heads/dev'",
            ],
        )
        self.assertNotIn("needs", persist)
        gate = yaml.safe_load(workflow)["jobs"]["performance-gate"]
        self.assertEqual(
            _expression_conjuncts(gate["if"])[:2],
            [
                "( github.event_name == 'pull_request' || "
                "github.event_name == 'merge_group' )",
                "( github.event_name != 'pull_request' || "
                "github.event.pull_request.draft == false )",
            ],
        )

        # Every cache write in ci.yml, and in the actions and reusable
        # workflows that it reaches, runs only for dev pushes or only while a
        # save-cache input is true, which only pushes and pull requests set.
        # setup-python saves its cache whenever it misses, so its cache input
        # follows save-cache too.
        save_cache = (
            "${{ github.event_name == 'pull_request' || github.event_name == 'push' }}"
        )
        writes: dict[str, int] = {}
        save_cache_actions: set[str] = set()
        calls: list[tuple[str, str, dict[str, object]]] = []
        visited: set[str] = set()
        pending = ["workflows/ci.yml"]
        while pending:
            source = pending.pop()
            if source in visited:
                continue
            visited.add(source)
            parsed = yaml.safe_load((github / source).read_text(encoding="utf-8"))
            if "save-cache" in parsed.get("inputs", {}):
                save_cache_actions.add(source)
            if "runs" in parsed:
                entries = list(parsed["runs"]["steps"])
            else:
                entries = [
                    entry
                    for job in parsed["jobs"].values()
                    for entry in ([job] if "uses" in job else job["steps"])
                ]
            for entry in entries:
                uses = str(entry.get("uses", ""))
                arguments = entry.get("with", {})
                name = f"{source}: {entry.get('name', uses)}"
                if uses.startswith("./.github/"):
                    callee = uses.removeprefix("./.github/")
                    if not callee.endswith(".yml"):
                        callee = f"{callee}/action.yml"
                    calls.append((name, callee, arguments))
                    pending.append(callee)
                    continue
                with self.subTest(step=name):
                    self.assertFalse(
                        uses.startswith("actions/cache@"),
                        "actions/cache saves after every miss",
                    )
                    if uses.startswith("actions/cache/save@"):
                        conjuncts = _expression_conjuncts(str(entry.get("if", "")))
                        for conjunct in conjuncts:
                            if "||" in conjunct:
                                self.assertTrue(
                                    _outer_parentheses_enclose(conjunct), conjunct
                                )
                        self.assertTrue(
                            "inputs.save-cache == 'true'" in conjuncts
                            or {
                                "github.event_name == 'push'",
                                "github.ref == 'refs/heads/dev'",
                            }
                            <= set(conjuncts),
                            conjuncts,
                        )
                    elif uses.startswith("actions/setup-") and "cache" in arguments:
                        self.assertRegex(
                            str(arguments["cache"]),
                            r"^\$\{\{ inputs\.save-cache == 'true' && '[a-z]+' "
                            r"\|\| '' \}\}$",
                        )
                    else:
                        # Only cache writes follow save-cache, so builds still
                        # run when an artifact misses the cache.
                        self.assertNotIn("save-cache", str(entry))
                        continue
                writes[source] = writes.get(source, 0) + 1

        self.assertEqual(
            writes,
            {
                "actions/build-openvmm/action.yml": 6,
                "actions/build-guest-artifacts/action.yml": 6,
                "actions/check-quality/action.yml": 1,
            },
        )
        self.assertEqual(
            save_cache_actions,
            {
                "actions/build-guest-artifacts/action.yml",
                "actions/check-quality/action.yml",
            },
        )
        save_cache_calls = [
            (name, arguments)
            for name, callee, arguments in calls
            if callee in save_cache_actions
        ]
        self.assertEqual(len(save_cache_calls), 4)
        for name, arguments in save_cache_calls:
            with self.subTest(call=name):
                self.assertEqual(arguments.get("save-cache"), save_cache)
        # No other push-only job condition is allowed in this workflow: only
        # the release, performance persistence, the four save-cache arguments,
        # and the two reuse arguments name the push event; ci.yml itself writes
        # no cache.
        qualification = _workflow_job(workflow, "verify-static-runtime-x86_64")
        self.assertEqual(
            workflow.replace(qualification, "", 1).count("github.event_name == 'push'"),
            8,
        )
        self.assertEqual(qualification.count("github.event_name == 'push'"), 4)
        self.assertEqual(qualification.count("github.event_name == 'push' ||"), 4)
        qualifier_job = yaml.safe_load(workflow)["jobs"]["verify-static-runtime-x86_64"]
        producer_steps = (
            "Download guest kernel",
            "Download Alpine initramfs",
            "Record static qualification",
            "Upload static qualification",
        )
        steps = {step["name"]: step for step in qualifier_job["steps"]}
        self.assertEqual(
            {
                step["name"]
                for step in qualifier_job["steps"]
                if "github.event_name" in str(step.get("if", ""))
            },
            set(producer_steps),
        )
        for name in producer_steps:
            with self.subTest(step=name):
                self.assertEqual(
                    _expression_conjuncts(steps[name]["if"]),
                    [
                        "github.ref == 'refs/heads/dev'",
                        "(github.event_name == 'push' || github.event_name == 'workflow_dispatch')",
                    ],
                )

    def test_ci_checks_openvmm_ci_instead_of_running_openvmm_tests(self):
        workflow_text = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        workflow = yaml.safe_load(workflow_text)
        # OpenVMM's own checkin gates test the pinned revision
        # (doc/ci.md#openvmm-ci), so no job builds or runs OpenVMM's tests.
        for command in (
            "test-openvmm",
            "test-openvmm-unit",
            "build-openvmm-tests",
            "check-openvmm-tests",
            "reuse-openvmm-tests",
            "openvmm-test-cache-key",
        ):
            with self.subTest(command=command):
                self.assertNotRegex(workflow_text, rf"nvx\.py {command}(?![\w-])")
        job = workflow["jobs"]["openvmm-ci"]
        text = _workflow_job(workflow_text, "openvmm-ci")
        self.assertEqual(job["name"], "OpenVMM CI of the pinned revision")
        self.assertEqual(job["needs"], ["openvmm-changes"])
        self.assertEqual(job["runs-on"], "ubuntu-latest")
        self.assertIn(
            "needs.openvmm-changes.outputs.run-openvmm-ci-check == 'true'", text
        )
        # It reads only the public OpenVMM repository's runs, so it needs
        # neither an OpenVMM checkout nor a secret, and a pull request from a
        # fork runs it too.
        self.assertNotIn("secrets.", text)
        self.assertNotIn("checkout-openvmm", text)
        self.assertNotIn("head.repo.full_name", text)
        checkout, check = job["steps"]
        self.assertRegex(checkout["uses"], r"^actions/checkout@")
        self.assertEqual(checkout["with"], {"persist-credentials": False})
        self.assertEqual(check["env"]["GH_TOKEN"], "${{ github.token }}")
        self.assertEqual(
            check["run"],
            'python3 scripts/nvx.py check-openvmm-ci --wait-minutes "${WAIT_MINUTES}" '
            '--summary "${GITHUB_STEP_SUMMARY}"',
        )
        # A pull request, whose pin promotion passes once OpenVMM's CI does,
        # and a manual run wait for the gates; the other events check pins
        # that passed before they merged, and the dev pushes and merge groups
        # that queue behind them must not wait for theirs.
        waits = {
            event: _interpolate_expressions(
                check["env"]["WAIT_MINUTES"], {"github": {"event_name": event}}, {}
            )
            for event in ci.CI_EVENTS
        }
        self.assertEqual(
            waits,
            {
                "pull_request": "300",
                "merge_group": "0",
                "push": "0",
                "schedule": "0",
                "workflow_dispatch": "300",
            },
        )
        self.assertGreater(job["timeout-minutes"], 300)


if __name__ == "__main__":
    unittest.main()
