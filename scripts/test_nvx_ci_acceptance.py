#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import contextlib
import json
import os
import re
import shlex
import signal
import subprocess
import sys
import tempfile
import time
import unittest
import uuid
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any

import yaml

sys.path.insert(0, str(Path(__file__).parent))
import nvx  # noqa: E402
from nvx_tools import (  # noqa: E402
    ci,
    microvm_durations,
    microvm_shards,
    performance,
    performance_history,
)
from nvx_tools.build_constants import (  # noqa: E402
    BuildConstants,
    KernelBuildConstants,
)
from nvx_tools.microvm_tests import (  # noqa: E402
    MICROVM_PROCESSOR_COUNTS,
    default_suite,
)
from nvx_tools_testing import (
    MICROVM_RUN_DIRECTORY,
)
from nvx_tools_testing import (
    composite_action_script as _composite_action_script,
)
from nvx_tools_testing import (
    composite_action_step as _composite_action_step,
)
from nvx_tools_testing import (
    expression_conjuncts as _expression_conjuncts,
)
from nvx_tools_testing import matrix_legs as _matrix_legs
from nvx_tools_testing import (
    outer_parentheses_enclose as _outer_parentheses_enclose,
)
from nvx_tools_testing import workflow_job as _workflow_job
from nvx_tools_testing import workflow_step as _workflow_step
from nvx_tools_testing import (
    yaml_scalar as _yaml_scalar,
)
from powershell_testing import run_powershell  # noqa: E402

_FORWARD_SIGNALS_SOURCE = 'source "${GITHUB_ACTION_PATH}/forward-signals.sh"\n'


def _harness_in_foreground(script: str) -> str:
    """Return a Linux run-benchmark step script whose run_harness runs the
    harness in the foreground, so that a test can stub the harness with a
    shell function, which the exec in forward-signals.sh would bypass."""
    if script.count(_FORWARD_SIGNALS_SOURCE) != 1:
        raise AssertionError(f"the step doesn't source forward-signals.sh:\n{script}")
    return script.replace(_FORWARD_SIGNALS_SOURCE, 'run_harness() { "$@"; }\n')


_FORWARD_SIGNALS = (
    BuildConstants.REPO_ROOT
    / ".github"
    / "actions"
    / "run-benchmark"
    / "forward-signals.sh"
)


# A harness for run_harness that handles SIGTERM as SIGINT, as nvx.py does,
# and cleans up when either one interrupts it, unless it ignores both. Its
# arguments are the files that it creates as it starts and as it cleans up,
# how long it then runs, its exit status, and "handle" or "ignore".
_CANCELLABLE_HARNESS = (
    "import pathlib, signal, sys, time\n"
    "signal.signal(signal.SIGTERM, signal.default_int_handler)\n"
    "if sys.argv[5] == 'ignore':\n"
    "    signal.signal(signal.SIGINT, signal.SIG_IGN)\n"
    "    signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
    "try:\n"
    "    pathlib.Path(sys.argv[1]).touch()\n"
    "    time.sleep(float(sys.argv[3]))\n"
    "except KeyboardInterrupt:\n"
    "    pathlib.Path(sys.argv[2]).touch()\n"
    "    sys.exit(130)\n"
    "sys.exit(int(sys.argv[4]))\n"
)


def _workflow_steps(workflow: str, job_name: str) -> list[str]:
    lines = _workflow_job(workflow, job_name).splitlines()
    starts = [index for index, line in enumerate(lines) if line.startswith("      - ")]
    return [
        "\n".join(lines[start:end])
        for start, end in zip(starts, starts[1:] + [len(lines)], strict=True)
    ]


def _resolve_inputs(text: str, inputs: Mapping[str, Any]) -> str:
    """Resolve the input expressions of a reusable workflow's step: an input,
    `inputs.NAME && 'VALUE' || 'OTHER'`, and `inputs.NAME && format(...)
    || 'OTHER'` with inputs as the arguments."""

    def value(name: str) -> Any:
        return inputs[name.removeprefix("inputs.")]

    def formatted(match: re.Match[str]) -> str:
        if not value(match.group(1)):
            return match.group(4)
        arguments = [str(value(name.strip())) for name in match.group(3).split(",")]
        return match.group(2).format(*arguments)

    text = re.sub(
        r"\$\{\{ (inputs\.[a-z-]+) && format\('([^']*)', ([^)]*)\) "
        r"\|\| '([^']*)' \}\}",
        formatted,
        text,
    )
    text = re.sub(
        r"\$\{\{ (inputs\.[a-z-]+) && '([^']*)' \|\| '([^']*)' \}\}",
        lambda match: match.group(2 if value(match.group(1)) else 3),
        text,
    )
    return re.sub(
        r"\$\{\{ (inputs\.[a-z-]+) \}\}", lambda match: str(value(match.group(1))), text
    )


# The CI steps that validate each shell-snapshot restore attempt and remeasure
# an unstable one once: their suite, processor counts, and scenarios of
# validation statuses and benchmark exit status.
RESTORE_REMEASUREMENT_STEPS = (
    (
        "performance suite",
        "performance",
        (1,),
        (
            ("first-success", (0,), 0),
            ("remeasured-success", (75, 0), 0),
            ("both-unstable", (75, 75), 0),
            ("invalid-data", (2,), 0),
            ("unstable-then-invalid", (75, 2), 0),
            ("benchmark-failure", (), 42),
        ),
    ),
    (
        "multi-vCPU shell restore",
        "shell-snapshot-restore",
        (2, 4, 8),
        (
            ("first-success", (0, 0, 0), 0),
            ("remeasured-success", (0, 75, 0, 0), 0),
            ("both-unstable", (0, 75, 75), 0),
            ("invalid-data", (0, 2), 0),
            ("unstable-then-invalid", (75, 2), 0),
            ("benchmark-failure", (), 42),
        ),
    ),
)


def _expected_restore_remeasurement(
    platform: str,
    suite: str,
    processor_counts: Sequence[int],
    statuses: Sequence[int],
    benchmark_status: int,
) -> tuple[int, list[str], dict[tuple[int, int], int], dict[int, int]]:
    """Return the exit status of a restore remeasurement step, the lines that
    its stubbed commands print, the benchmark number of each measured
    (processors, attempt), and the benchmark number that each processor count
    publishes."""
    lines: list[str] = []
    measured: dict[tuple[int, int], int] = {}
    published: dict[int, int] = {}
    validations = iter(statuses)
    for processors in processor_counts:
        run_dir = f"data/runs/{platform}/{MICROVM_RUN_DIRECTORY}/{processors}vcpu"
        for attempt in (1, 2):
            attempt_dir = f"{run_dir}/{suite}-attempt-{attempt}"
            measured[processors, attempt] = len(measured) + 1
            lines.append(f"benchmark {suite} {processors} {attempt_dir}")
            if benchmark_status:
                return benchmark_status, lines, measured, published
            lines.append(f"validate {platform} {attempt_dir}")
            status = next(validations)
            if status == 0:
                published[processors] = measured[processors, attempt]
                break
            if status != 75 or attempt == 2:
                return status, lines, measured, published
            vcpus = "" if suite == "performance" else f" with {processors} vCPUs"
            lines.append(
                f"::warning::Shell-snapshot restore{vcpus} was unstable on attempt "
                f"{attempt}; remeasuring once"
            )
    return 0, lines, measured, published


class CiConfigurationTests(unittest.TestCase):
    def test_ci_runs_debug_kernel_on_mshv_for_prs_and_all_for_non_prs(self):
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        microvm_workflow = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "workflows"
            / "run-nvx-microvm-tests.yml"
        ).read_text(encoding="utf-8")

        artifacts = _workflow_job(workflow, "artifacts")
        self.assertNotIn("debug-kernel", artifacts)
        self.assertNotIn("vmlinux-debug", artifacts)
        # The debug kernel builds on GitHub-hosted capacity beside the shared
        # artifacts, under the same condition, and only the debug jobs wait.
        debug_build = _workflow_job(workflow, "debug-kernel")
        self.assertIn("runs-on: ubuntu-latest", debug_build)
        self.assertIn("components: debug-kernel\n", debug_build)
        self.assertIn("name: guest-debug-kernel", debug_build)
        for name in (
            KernelBuildConstants.DEBUG_BINARY_NAME,
            KernelBuildConstants.DEBUG_CONFIG_NAME,
        ):
            self.assertIn(f"build/{name}\n", debug_build)

        def condition(job: str) -> str:
            return job[job.index("    if: >-\n") : job.index("    runs-on:")]

        self.assertEqual(condition(debug_build), condition(artifacts))
        # So do the Ubuntu and Azure Linux images, so that no job waits for a
        # guest artifact job behind another one.
        for producer in ("artifacts", "distro-artifacts", "debug-kernel"):
            with self.subTest(producer=producer):
                job = _workflow_job(workflow, producer)
                self.assertIn("    needs: [openvmm-changes]\n", job)
                self.assertIn("    runs-on: ubuntu-latest\n", job)
                self.assertEqual(condition(job), condition(artifacts))
        for consumer in ("release", "performance-record"):
            with self.subTest(consumer=consumer):
                job = _workflow_job(workflow, consumer)
                self.assertIn("      - debug-kernel\n", job)
                self.assertIn("needs.debug-kernel.result == 'success' &&", job)
        # Pull requests run the debug kernel on MSHV alone, merge groups run it
        # on KVM alone, and dev pushes and full runs run it on every backend.
        self.assertEqual(ci.REQUIRED_CI_MICROVM_DEBUG_JOBS, ("nvx-microvm-debug-mshv",))
        self.assertEqual(
            ci.REQUIRED_CI_MICROVM_DEBUG_MERGE_GROUP_JOBS,
            ("nvx-microvm-debug-kvm",),
        )
        self.assertEqual(
            ci.REQUIRED_CI_MICROVM_DEBUG_PUSH_JOBS,
            ("nvx-microvm-debug-kvm", "nvx-microvm-debug-whp"),
        )
        mshv = _workflow_job(workflow, "nvx-microvm-debug-mshv")
        self.assertIn("github.event.pull_request.head.repo.full_name", mshv)
        self.assertIn("github.event.pull_request.draft == false", mshv)
        self.assertIn("github.event_name != 'merge_group' &&", mshv)
        self.assertNotIn("github.event_name != 'pull_request' &&", mshv)
        self.assertIn(
            '      runner: \'["self-hosted", "linux", "mshv", '
            '"virtual-machine", "general"]\'\n',
            mshv,
        )
        kvm = _workflow_job(workflow, "nvx-microvm-debug-kvm")
        self.assertIn("github.event_name != 'pull_request' &&", kvm)
        self.assertNotIn("github.event_name != 'merge_group' &&", kvm)
        self.assertNotIn("github.event.pull_request", kvm)
        whp = _workflow_job(workflow, "nvx-microvm-debug-whp")
        self.assertIn("github.event_name != 'pull_request' &&", whp)
        self.assertIn("github.event_name != 'merge_group' &&", whp)
        self.assertNotIn("github.event.pull_request", whp)
        for job_name in dict.fromkeys(
            (
                *ci.REQUIRED_CI_MICROVM_DEBUG_JOBS,
                *ci.REQUIRED_CI_MICROVM_DEBUG_MERGE_GROUP_JOBS,
                *ci.REQUIRED_CI_MICROVM_DEBUG_PUSH_JOBS,
            )
        ):
            with self.subTest(job=job_name):
                job = _workflow_job(workflow, job_name)
                self.assertIn("debug-kernel: true", job)
                self.assertIn("needs.debug-kernel.result == 'success' &&", job)
                self.assertIn(job_name, ci.REQUIRED_CI_RESULT_ENVIRONMENTS)
                for consumer in ("release", "performance-record"):
                    self.assertIn(
                        f"needs.{job_name}.result == 'success' ||\n"
                        f"          needs.{job_name}.result == 'skipped'",
                        _workflow_job(workflow, consumer),
                    )

        self.assertIn("      debug-kernel:\n", microvm_workflow)
        self.assertIn("        type: boolean\n", microvm_workflow)
        download = _workflow_step(
            microvm_workflow, "test", "Download guest debug kernel"
        )
        self.assertIn("\n          name: guest-debug-kernel\n", download)
        self.assertEqual(_yaml_scalar(download, "if"), "inputs.debug-kernel")
        debug_flag = "${{ inputs.debug-kernel && '--debug-kernel' || '' }}"
        self.assertEqual(microvm_workflow.count(debug_flag), 2)
        # The debug run replaces every production-kernel workload rather than
        # adding to it: each step that drives nvx.py without the debug kernel
        # flag boots build/vmlinux, so it must skip the debug jobs (#371).
        guard = " && !inputs.debug-kernel"
        debug_steps: list[str] = []
        production_steps: list[str] = []
        for step in _workflow_steps(microvm_workflow, "test"):
            try:
                script = _yaml_scalar(step, "run")
            except AssertionError:
                continue
            if "nvx.py" not in script:
                continue
            name = _yaml_scalar(step, "name")
            try:
                step_condition = _yaml_scalar(step, "if")
            except AssertionError:
                step_condition = ""
            with self.subTest(step=name):
                if debug_flag in script:
                    debug_steps.append(name)
                    self.assertNotIn("debug-kernel", step_condition)
                    continue
                production_steps.append(name)
                self.assertTrue(step_condition.endswith(guard), step_condition)
                selector = step_condition.removesuffix(guard)
                if "||" in selector:
                    self.assertTrue(
                        _outer_parentheses_enclose(selector), step_condition
                    )
        self.assertEqual(len(debug_steps), 2)
        self.assertTrue(production_steps)

    def test_ci_runs_the_steps_after_the_default_microvm_suite_beside_it(self):
        # #695: the WHP job ran four minutes of guest smoke and sandbox steps
        # after its ten-minute default suite. Each backend now runs them in a
        # second job beside the suite, on the same runner pool and with the
        # same OpenVMM and nvx builds. Of the two, only that job reads the
        # Ubuntu and Azure Linux artifacts, so only it downloads and waits for
        # them. Together, the two jobs run every step of the former single job
        # exactly once, and the debug-kernel jobs, which never set the
        # selector, run as before.
        workflows = BuildConstants.REPO_ROOT / ".github" / "workflows"
        jobs = yaml.safe_load((workflows / "ci.yml").read_text(encoding="utf-8"))[
            "jobs"
        ]
        microvm = yaml.safe_load(
            (workflows / "run-nvx-microvm-tests.yml").read_text(encoding="utf-8")
        )
        # PyYAML reads the `on` key as true.
        selector = microvm[True]["workflow_call"]["inputs"]["guests-and-sandboxes"]
        self.assertEqual(selector["type"], "boolean")
        self.assertIs(selector["default"], False)
        backends = {
            "kvm": "Linux / KVM",
            "mshv": "Linux / MSHV",
            "whp": "Windows / WHP",
        }
        self.assertEqual(
            {
                name
                for name, job in jobs.items()
                if job.get("uses") == "./.github/workflows/run-nvx-microvm-tests.yml"
            },
            {
                f"nvx-microvm-{kind}-{backend}"
                for kind in ("tests", "guests", "debug")
                for backend in backends
            },
        )
        for backend, label in backends.items():
            suite = jobs[f"nvx-microvm-tests-{backend}"]
            guests = jobs[f"nvx-microvm-guests-{backend}"]
            debug = jobs[f"nvx-microvm-debug-{backend}"]
            name = f"{label} / Guests and sandboxes"
            shard = "Shard ${{ matrix.shard }} of ${{ strategy.job-total }}"
            with self.subTest(backend=backend):
                self.assertEqual(
                    suite["name"], f"NVX microVM tests / {label} / {shard}"
                )
                self.assertEqual(suite["needs"][0], "artifacts")
                self.assertNotIn("distro-artifacts", suite["needs"])
                # The guest and sandbox job also waits for the Ubuntu and Azure
                # Linux artifacts, and otherwise equals the suite's job but for
                # its name, the selector, and the suite's shards
                # (test_ci_runs_each_default_microvm_suite_in_its_shards).
                conjuncts = _expression_conjuncts(suite["if"])
                after = conjuncts.index("needs.artifacts.result == 'success'") + 1
                unsharded = {
                    key: value for key, value in suite.items() if key != "strategy"
                }
                inputs = {
                    key: value
                    for key, value in suite["with"].items()
                    if key not in ("shard", "shard-count")
                }
                self.assertEqual(
                    guests | {"if": _expression_conjuncts(guests["if"])},
                    unsharded
                    | {
                        "name": f"NVX microVM tests / {name}",
                        "needs": ["artifacts", "distro-artifacts", *suite["needs"][1:]],
                        "if": [
                            *conjuncts[:after],
                            "needs.distro-artifacts.result == 'success'",
                            *conjuncts[after:],
                        ],
                        "with": inputs
                        | {"display-name": name, "guests-and-sandboxes": True},
                    },
                )
                self.assertNotIn("guests-and-sandboxes", suite["with"])
                self.assertNotIn("guests-and-sandboxes", debug["with"])
                self.assertIs(debug["with"]["debug-kernel"], True)

        steps = microvm["jobs"]["test"]["steps"]
        names = [step["name"] for step in steps]
        setup = names[: names.index("Validate runner") + 1]
        downloads = {
            step["name"]: step["with"]["name"]
            for step in steps
            if str(step.get("uses", "")).startswith("actions/download-artifact@")
            and str(step["with"]["name"]).startswith("guest-")
        }
        uploads = [
            step
            for step in steps
            if str(step.get("uses", "")).startswith("actions/upload-artifact@")
        ]

        def selected(backend: str, *, debug: bool, guests: bool | None) -> list[str]:
            # A selector of None stands for the single job that ran every step
            # before the split: it ignores the guests-and-sandboxes conjuncts.
            # Only the default-suite jobs run a shard; the single job, the
            # guest and sandbox jobs, and the debug-kernel jobs pass none.
            windows = backend == "whp"
            sharded = guests is False and not debug
            values = {
                "runner.os != 'Windows'": not windows,
                "runner.os == 'Windows'": windows,
                "inputs.backend == 'kvm'": backend == "kvm",
                "inputs.debug-kernel": debug,
                "!inputs.debug-kernel": not debug,
                "inputs.guests-and-sandboxes": guests is not False,
                "!inputs.guests-and-sandboxes": guests is not True,
                "!inputs.shard": not sharded,
            }
            chosen: list[str] = []
            for step in steps:
                if step in uploads:
                    continue
                if "if" not in step:
                    chosen.append(step["name"])
                    continue
                conjuncts = _expression_conjuncts(str(step["if"]))
                for conjunct in conjuncts:
                    self.assertIn(conjunct, values, step["name"])
                if all(values[conjunct] for conjunct in conjuncts):
                    chosen.append(step["name"])
            return chosen

        def downloaded(selection: list[str]) -> set[str]:
            return {downloads[name] for name in selection if name in downloads}

        for backend in backends:
            system = "Windows" if backend == "whp" else "Linux"
            single = selected(backend, debug=False, guests=None)
            suite_steps = selected(backend, debug=False, guests=False)
            guest_steps = selected(backend, debug=False, guests=True)
            with self.subTest(backend=backend):
                # Both jobs take the same builds and validate the runner the
                # same way, and every other step of the single job runs in
                # exactly one of them. Each downloads the guest artifacts that
                # its steps read (test_ci_jobs_download_exactly_the_guest_
                # artifacts_that_they_read): the default suite only the kernel
                # and the Alpine initramfs, and the guest and sandbox steps
                # every guest artifact that the single job downloaded.
                for step_name in setup:
                    if step_name in downloads:
                        continue
                    self.assertEqual(step_name in suite_steps, step_name in single)
                    self.assertEqual(step_name in guest_steps, step_name in single)
                self.assertEqual(
                    downloaded(suite_steps), {"guest-kernel", "guest-alpine"}
                )
                self.assertEqual(downloaded(guest_steps), downloaded(single))
                self.assertEqual(
                    sorted(
                        step_name
                        for step_name in suite_steps + guest_steps
                        if step_name not in setup
                    ),
                    sorted(step_name for step_name in single if step_name not in setup),
                )
                self.assertEqual(
                    [step_name for step_name in suite_steps if step_name not in setup],
                    [f"Run NVX microVM tests on {system}"],
                )
                for step_name in (
                    f"Run public managed sandbox acceptance on {system}",
                    f"Run Ubuntu guest smoke tests on {system}",
                    f"Run Azure Linux guest smoke tests on {system}",
                    f"Run Ubuntu sandbox layer smoke test on {system}",
                ):
                    self.assertIn(step_name, guest_steps)
                self.assertEqual(
                    "Run extended Ubuntu guest tests on Linux/KVM" in guest_steps,
                    backend == "kvm",
                )
                self.assertEqual(
                    selected(backend, debug=True, guests=False),
                    selected(backend, debug=True, guests=None),
                )

        # A second upload of an artifact name in a run fails, so each shard of
        # the default suite, the guest and sandbox job, and the debug-kernel
        # job of every backend upload under names of their own.
        defaults = {
            name: definition.get("default")
            for name, definition in microvm[True]["workflow_call"]["inputs"].items()
        }
        legs = [
            {**defaults, **leg}
            for job in jobs.values()
            if job.get("uses") == "./.github/workflows/run-nvx-microvm-tests.yml"
            for leg in _matrix_legs(job)
        ]
        self.assertTrue(uploads)
        for upload in uploads:
            uploaded = [_resolve_inputs(upload["with"]["name"], leg) for leg in legs]
            with self.subTest(upload=upload["name"]):
                self.assertNotIn("inputs.", " ".join(uploaded))
                self.assertEqual(len(set(uploaded)), len(uploaded), uploaded)
        failure_logs = next(
            step
            for step in uploads
            if step["name"] == "Upload NVX microVM failure logs"
        )
        shards = len(microvm_shards.load_partition().backends["kvm"].shards)
        self.assertEqual(
            sorted(
                _resolve_inputs(failure_logs["with"]["name"], leg)
                for leg in legs
                if leg["backend"] == "kvm"
            ),
            [
                "nvx-microvm-tests-kvm-debug",
                "nvx-microvm-tests-kvm-guests",
                *(
                    f"nvx-microvm-tests-kvm-shard-{index}"
                    for index in range(1, shards + 1)
                ),
            ],
        )

    def test_ci_runs_each_default_microvm_suite_in_its_shards(self):
        # #696: each backend runs its default suite in the shards that
        # microvm_shards.json plans, one leg of the default-suite job's matrix
        # each, so that the WHP suite no longer bounds the runs that skip both
        # OpenVMM suites. The legs run every shard once, so every default
        # scenario runs exactly once per backend, on the Alpine guest and the
        # default kernel with every processor count, and the job's result,
        # which the required status check, the release, and the persistence
        # read, fails when a shard fails. Neither the guest and sandbox jobs
        # nor the debug-kernel jobs are sharded.
        workflows = BuildConstants.REPO_ROOT / ".github" / "workflows"
        jobs = yaml.safe_load((workflows / "ci.yml").read_text(encoding="utf-8"))[
            "jobs"
        ]
        microvm = yaml.safe_load(
            (workflows / "run-nvx-microvm-tests.yml").read_text(encoding="utf-8")
        )
        inputs = microvm[True]["workflow_call"]["inputs"]
        for name in ("shard", "shard-count"):
            with self.subTest(input=name):
                self.assertEqual(inputs[name]["type"], "number")
                self.assertEqual(inputs[name]["default"], 0)
                self.assertIs(inputs[name]["required"], False)
        defaults = {
            name: definition.get("default") for name, definition in inputs.items()
        }
        steps = microvm["jobs"]["test"]["steps"]
        sharded = {
            step["name"]: str(step["run"])
            for step in steps
            if "inputs.shard" in str(step.get("run", ""))
        }
        self.assertEqual(
            set(sharded),
            {"Run NVX microVM tests on Linux", "Run NVX microVM tests on Windows"},
        )
        partition = microvm_shards.load_partition()
        suite = default_suite()
        shard = "Shard ${{ matrix.shard }} of ${{ strategy.job-total }}"
        backends = {
            "kvm": "Linux / KVM",
            "mshv": "Linux / MSHV",
            "whp": "Windows / WHP",
        }
        for backend, label in backends.items():
            job = jobs[f"nvx-microvm-tests-{backend}"]
            count = len(partition.backends[backend].shards)
            system = "Windows" if backend == "whp" else "Linux"
            with self.subTest(backend=backend):
                # A failed shard does not cancel the others, which keep their
                # logs and durations; GitHub expands the matrix after it
                # evaluates the condition, so the shards run together or not
                # at all.
                self.assertEqual(
                    job["strategy"],
                    {
                        "fail-fast": False,
                        "matrix": {"shard": list(range(1, count + 1))},
                    },
                )
                self.assertNotIn("matrix.", job["if"])
                self.assertEqual(job["name"], f"NVX microVM tests / {label} / {shard}")
                self.assertEqual(job["with"]["display-name"], f"{label} / {shard}")
                self.assertEqual(job["with"]["shard"], "${{ matrix.shard }}")
                self.assertEqual(
                    job["with"]["shard-count"], "${{ strategy.job-total }}"
                )
                for kind in ("guests", "debug"):
                    other = jobs[f"nvx-microvm-{kind}-{backend}"]
                    self.assertNotIn("strategy", other)
                    self.assertFalse({"shard", "shard-count"} & set(other["with"]))

                legs = [{**defaults, **leg} for leg in _matrix_legs(job)]
                self.assertEqual(
                    [(leg["shard"], leg["shard-count"]) for leg in legs],
                    [(index, count) for index in range(1, count + 1)],
                )
                ran: list[str] = []
                for leg in legs:
                    command = _resolve_inputs(
                        sharded[f"Run NVX microVM tests on {system}"], leg
                    )
                    self.assertNotIn("${{", command)
                    args = nvx.parse_args(
                        shlex.split(command.split("nvx.py ", 1)[1].replace("\\", "/"))
                    )
                    self.assertEqual(
                        (args.backend, args.shard, args.scenario, args.debug_kernel),
                        (backend, (leg["shard"], count), None, False),
                    )
                    self.assertEqual(args.guest, "alpine")
                    self.assertEqual(args.processors, list(MICROVM_PROCESSOR_COUNTS))
                    ran.extend(
                        microvm_shards.shard_scenarios(
                            partition, backend, args.shard, suite
                        )
                    )
                self.assertEqual(sorted(ran), sorted(suite))
        # The guest and sandbox and debug-kernel jobs run test-microvm without
        # a shard.
        for kind in ("guests", "debug"):
            for backend in backends:
                leg = {**defaults, **jobs[f"nvx-microvm-{kind}-{backend}"]["with"]}
                for step_name, run in sharded.items():
                    with self.subTest(job=f"{kind}-{backend}", step=step_name):
                        self.assertNotIn("--shard", _resolve_inputs(run, leg))

    def test_benchmarks_rely_on_the_microvm_correctness_jobs(self):
        # #286: the benchmark action ran a second smp-lapic gate before
        # acceptance. The microVM correctness jobs already gate the required
        # status, the development release, and performance persistence.
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "run-benchmark"
            / "action.yml"
        ).read_text(encoding="utf-8")

        self.assertNotIn("test-microvm", action)
        self.assertNotIn("lapic-correctness", action)
        for job_name in ci.REQUIRED_CI_MICROVM_TEST_JOBS:
            with self.subTest(job=job_name):
                self.assertIn(job_name, ci.REQUIRED_CI_RESULT_ENVIRONMENTS)
                for consumer in ("release", "performance-record"):
                    job = _workflow_job(workflow, consumer)
                    self.assertIn(f"      - {job_name}\n", job)
                    self.assertIn(
                        f"needs.{job_name}.result == 'success' ||\n"
                        f"          needs.{job_name}.result == 'skipped'",
                        job,
                    )

    def test_ci_measures_each_performance_series_on_its_benchmark_runner(self):
        # Each backend's pool mixes VMs whose results differ by more than the
        # run-to-run noise (#383, #415). The platform jobs, and only they,
        # require the label of the one runner per pool and CPU vendor that
        # measures a series. They also require the vendor of their series'
        # CPUs, since a selector cannot exclude the other vendor's runner that
        # carries `benchmark`: `intel`, or `amd` for an `-amd` series (#410).
        github = BuildConstants.REPO_ROOT / ".github"
        workflow = (github / "workflows" / "ci.yml").read_text(encoding="utf-8")
        platform_workflow = (github / "workflows" / "run-platform.yml").read_text(
            encoding="utf-8"
        )
        pools = {
            "platform-kvm": ("linux", "kvm", "intel", "linux-kvm-virtual-machine"),
            "platform-mshv": ("linux", "mshv", "intel", "linux-mshv-virtual-machine"),
            "platform-whp": ("windows", "whp", "intel", "windows-whp-virtual-machine"),
            "platform-kvm-amd": (
                "linux",
                "kvm",
                "amd",
                "linux-kvm-virtual-machine-amd",
            ),
            "platform-mshv-amd": (
                "linux",
                "mshv",
                "amd",
                "linux-mshv-virtual-machine-amd",
            ),
            "platform-whp-amd": (
                "windows",
                "whp",
                "amd",
                "windows-whp-virtual-machine-amd",
            ),
        }
        self.assertEqual(set(pools), set(ci.REQUIRED_CI_PLATFORM_JOBS))
        jobs = re.findall(
            r"^  ([a-z0-9-]+):$", workflow.split("\njobs:\n", 1)[1], re.MULTILINE
        )
        self.assertLessEqual(set(pools), set(jobs))
        for job_name in jobs:
            job = _workflow_job(workflow, job_name)
            runners = [
                json.loads(labels)
                for labels in re.findall(r"^ +runner: '(.+)'$", job, re.MULTILINE)
            ]
            with self.subTest(job=job_name):
                if job_name in pools:
                    operating_system, backend, vendor, platform = pools[job_name]
                    self.assertIn(
                        "    uses: ./.github/workflows/run-platform.yml\n", job
                    )
                    self.assertEqual(
                        runners,
                        [
                            [
                                "self-hosted",
                                operating_system,
                                *(["X64"] if operating_system == "windows" else []),
                                backend,
                                "virtual-machine",
                                "benchmark",
                                vendor,
                            ]
                        ],
                    )
                    self.assertIn(f"      backend: {backend}\n", job)
                    self.assertIn(f"      benchmark-platform: {platform}\n", job)
                    self.assertEqual(performance.OPENVMM_BACKENDS[platform], backend)
                    self.assertIn(platform, performance.PLATFORM_NAMES)
                else:
                    self.assertNotIn("run-platform.yml", job)
                    for labels in runners:
                        self.assertNotIn("benchmark", labels)
                        if {"kvm", "mshv", "whp"} & set(labels):
                            self.assertIn("general", labels)
        self.assertIn(
            "    runs-on: ${{ fromJSON(inputs.runner) }}\n", platform_workflow
        )
        actionlint = (github / "actionlint.yaml").read_text(encoding="utf-8")
        for label in ("benchmark", "general", "intel", "amd"):
            with self.subTest(label=label):
                self.assertIn(f"    - {label}\n", actionlint)

    def test_benchmark_diagnostics_preserve_each_workflow_attempt(self):
        action = (
            Path(__file__).parents[1]
            / ".github"
            / "actions"
            / "run-benchmark"
            / "action.yml"
        ).read_text(encoding="utf-8")
        diagnostics = _composite_action_step(action, "Upload benchmark diagnostics")
        name = (
            "benchmark-diagnostics-${{ inputs.platform }}-${{ github.run_id }}"
            "-attempt-${{ github.run_attempt }}"
        )

        self.assertIn("      if: always()", diagnostics)
        self.assertIn("      uses: actions/upload-artifact@", diagnostics)
        self.assertIn("        path: data/runs/${{ inputs.platform }}", diagnostics)
        self.assertIn(f"        name: {name}", diagnostics)
        self.assertIn("        if-no-files-found: error", diagnostics)
        self.assertIn("        overwrite: false", diagnostics)
        self.assertIn("        retention-days: 1", diagnostics)
        self.assertLess(
            action.index("- name: Upload benchmark diagnostics"),
            action.index("- name: Upload benchmark results"),
        )

        artifacts: dict[str, tuple[str, int]] = {}
        for attempt in (1, 2):
            for platform in (
                "linux-kvm-virtual-machine",
                "linux-mshv-virtual-machine",
                "windows-whp-virtual-machine",
            ):
                artifact = (
                    name.replace("${{ inputs.platform }}", platform)
                    .replace("${{ github.run_id }}", "35771477786")
                    .replace("${{ github.run_attempt }}", str(attempt))
                )
                self.assertNotIn("${{", artifact)
                self.assertNotIn(artifact, artifacts)
                artifacts[artifact] = (platform, attempt)
        self.assertEqual(len(artifacts), 6)

    def test_benchmark_result_handoff_keeps_run_scoped_names(self):
        github = Path(__file__).parents[1] / ".github"
        actions = github / "actions"
        action = (actions / "run-benchmark" / "action.yml").read_text(encoding="utf-8")
        prepare = (actions / "prepare-performance-results" / "action.yml").read_text(
            encoding="utf-8"
        )
        results = _composite_action_step(action, "Upload benchmark results")
        name = "benchmark-${{ inputs.platform }}-${{ github.run_id }}"

        self.assertIn(f"        name: {name}", results)
        self.assertIn("        path: data/runs/${{ inputs.platform }}", results)
        self.assertIn("        overwrite: true", results)
        self.assertNotIn("github.run_attempt", results)
        self.assertNotIn("github.run_attempt", prepare)
        # Every series that a platform job measures reaches the gate and the
        # recording, the Intel and the AMD ones alike.
        series = re.findall(
            r"^ +benchmark-platform: (\S+)$",
            (github / "workflows" / "ci.yml").read_text(encoding="utf-8"),
            re.MULTILINE,
        )
        self.assertEqual(len(series), len(ci.REQUIRED_CI_PLATFORM_JOBS))
        collect = _composite_action_step(prepare, "Collect p50 results")
        for platform in series:
            with self.subTest(platform=platform):
                artifact = name.replace("${{ inputs.platform }}", platform)
                self.assertIn(f"        name: {artifact}\n", prepare)
                self.assertIn(f"        path: data/runs/{platform}\n", prepare)
                self.assertRegex(collect, rf"(?m)^ +{re.escape(platform)}( \\|; do)$")

    def test_benchmarks_check_the_expected_host_before_measuring(self):
        # A series' history comes from the host in data/<platform>-host.json,
        # so a platform job refuses another host before it measures (#526).
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "run-benchmark"
            / "action.yml"
        ).read_text(encoding="utf-8")
        steps = re.findall(r"^    - name: (.+)$", action, re.MULTILINE)
        output = (
            '--output "data/runs/${{ inputs.platform }}/'
            '${{ inputs.platform }}-host.json"'
        )

        self.assertEqual(steps[0], "Check Linux benchmark host")
        self.assertLess(
            steps.index("Prepare Windows benchmark scratch"),
            steps.index("Check Windows benchmark host"),
        )
        for operating_system, condition in (
            ("Linux", "runner.os != 'Windows'"),
            ("Windows", "runner.os == 'Windows'"),
        ):
            check = f"Check {operating_system} benchmark host"
            with self.subTest(step=check):
                self.assertIn(
                    f"      if: {condition}", _composite_action_step(action, check)
                )
                script = _composite_action_script(action, check)
                self.assertEqual(script.count("performance check-host"), 1)
                self.assertIn('--platform "${{ inputs.platform }}"', script)
                self.assertIn("--history-dir data", script)
                self.assertIn(output, script)
                self.assertIn("--summary", script)
                measuring = [
                    step
                    for step in steps
                    if step.startswith(f"Run {operating_system} ")
                ]
                self.assertTrue(measuring)
                for step in measuring:
                    self.assertLess(steps.index(check), steps.index(step))
        windows = _composite_action_script(action, "Check Windows benchmark host")
        self.assertIn(
            '$ScratchArgs = @("--scratch-dir", $env:NVX_BENCHMARK_SCRATCH_DIR)',
            windows,
        )
        self.assertIn("@ScratchArgs", windows)
        self.assertTrue(
            windows.rstrip().endswith("if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }")
        )
        self.assertIn(
            "set -euo pipefail",
            _composite_action_script(action, "Check Linux benchmark host"),
        )

    def test_performance_history_tracks_the_expected_hosts(self):
        github = BuildConstants.REPO_ROOT / ".github"
        actions = github / "actions"
        workflow = (github / "workflows" / "ci.yml").read_text(encoding="utf-8")
        persist = (actions / "persist-performance-results" / "action.yml").read_text(
            encoding="utf-8"
        )
        gate = (actions / "gate-performance" / "action.yml").read_text(encoding="utf-8")

        # dev refuses results whose recorded host differs from data/: the push
        # that measures them checks them against its history, and the full run
        # that persists them against the hosts of their commit.
        check = _workflow_step(
            workflow, "performance-record", "Check the results against the history"
        )
        self.assertIn('cp data/*.csv data/*-host.json "${history}/"', check)
        self.assertIn(
            '            --history-dir "${history}" \\\n            --require-host\n',
            check,
        )
        command = _composite_action_step(persist, "Persist results")
        self.assertIn("persist-recorded-performance", command)
        self.assertIn("            --history-dir data \\\n", command)
        self.assertIn("            --require-host \\\n", command)
        # The gate compares the pull request's expected hosts with the base
        # branch's, so that a new host must reset its series.
        load = _composite_action_script(gate, "Load base branch performance history")
        self.assertIn("done < <(git ls-tree --name-only FETCH_HEAD data/)", load)
        self.assertIn("data/*-host.json)", load)
        self.assertIn(
            'git show "FETCH_HEAD:${path}" > "data/baseline/${path#data/}"', load
        )
        command = _composite_action_step(gate, "Gate on performance regressions")
        self.assertIn("--baseline-dir data/baseline", command)
        self.assertIn("--history-reset-dir data", command)

    def test_dev_pushes_record_the_results_that_full_runs_persist(self):
        # Every push to dev outside the merge queue rebuilds every queued
        # merge group, so a dev push uploads its performance results, and a
        # full run of dev commits those that the history lacks (#1053).
        github = BuildConstants.REPO_ROOT / ".github"
        text = (github / "workflows" / "ci.yml").read_text(encoding="utf-8")
        jobs = yaml.safe_load(text)["jobs"]
        record = jobs["performance-record"]
        self.assertEqual(record["permissions"], {"contents": "read"})
        self.assertNotIn("secrets.", _workflow_job(text, "performance-record"))
        steps = {step["name"]: step for step in record["steps"]}
        self.assertEqual(
            steps["Prepare performance results"]["uses"],
            "./.github/actions/prepare-performance-results",
        )
        self.assertEqual(
            steps["Upload performance results"]["with"],
            {
                "name": performance_history.RESULTS_ARTIFACT_PREFIX
                + "${{ github.run_id }}",
                "path": "data/results",
                "if-no-files-found": "error",
                "overwrite": True,
                "retention-days": performance_history.RESULTS_RETENTION_DAYS,
            },
        )
        persist = jobs["performance-persist"]
        self.assertEqual(
            persist["permissions"], {"actions": "read", "contents": "read"}
        )
        checkout, persistence = persist["steps"]
        self.assertEqual(checkout["with"]["ref"], "dev")
        self.assertEqual(
            checkout["with"]["ssh-key"],
            "${{ secrets.PERFORMANCE_PERSIST_DEPLOY_KEY }}",
        )
        self.assertEqual(
            persistence["uses"], "./.github/actions/persist-performance-results"
        )
        self.assertEqual(
            persistence["with"], {"branch": "dev", "token": "${{ github.token }}"}
        )
        # Only the persistence holds the key that pushes to dev.
        self.assertEqual(
            [
                name
                for name in jobs
                if "PERFORMANCE_PERSIST_DEPLOY_KEY" in _workflow_job(text, name)
            ],
            ["performance-persist"],
        )
        action = github / "actions" / "persist-performance-results" / "action.yml"
        script = _composite_action_script(
            action.read_text(encoding="utf-8"), "Persist results"
        )
        self.assertIn('--download-dir "${downloads}"', script)
        self.assertIn('--message "${message}" || status=$?', script)
        self.assertIn('git commit --no-verify -F "${message}"', script)
        self.assertNotIn("prepare-performance-results", action.read_text("utf-8"))

    def test_ci_remeasures_only_unstable_lifecycle_results(self):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "run-benchmark"
            / "action.yml"
        ).read_text(encoding="utf-8")

        self.assertEqual(action.count("performance validate-openvmm"), 2)
        for step, loop, unstable in (
            (
                "Run Linux acceptance test",
                "for attempt in 1 2; do",
                '"${validation_status}" -ne 75',
            ),
            (
                "Run Windows acceptance test",
                "foreach ($Attempt in 1, 2)",
                "$ValidationStatus -ne 75",
            ),
        ):
            with self.subTest(step=step):
                script = _composite_action_script(action, step)
                self.assertEqual(script.count("performance validate-openvmm"), 1)
                self.assertEqual(script.count(loop), 1)
                self.assertEqual(script.count(unstable), 1)
                self.assertEqual(
                    script.count("Lifecycle snapshot generation was unstable"),
                    1,
                )
                self.assertEqual(script.count("--attempt-log"), 1)
                self.assertIn("acceptance-attempts.json", script)
        # Publication names the attempt that supplied the lifecycle metrics.
        for step, log in (
            (
                "Publish Linux performance results",
                '--lifecycle-attempt-log "${run_dir}/acceptance-attempts.json"',
            ),
            (
                "Publish Windows performance results",
                '--lifecycle-attempt-log "$RunDir/acceptance-attempts.json"',
            ),
        ):
            with self.subTest(step=step):
                script = _composite_action_script(action, step)
                self.assertEqual(script.count(log), 1)
                self.assertLess(script.index("--lifecycle-input"), script.index(log))

    def test_ci_remeasures_only_unstable_restore_results(self):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "run-benchmark"
            / "action.yml"
        ).read_text(encoding="utf-8")

        self.assertEqual(action.count("performance validate-workload"), 4)
        for operating_system, loop, unstable, attempt_dir in (
            (
                "Linux",
                "for attempt in 1 2; do",
                '"${validation_status}" -ne 75',
                'attempt_dir="${run_dir}/{suite}-attempt-${attempt}"',
            ),
            (
                "Windows",
                "foreach ($Attempt in 1, 2)",
                "$ValidationStatus -ne 75",
                '$AttemptDir = "$RunDir/{suite}-attempt-$Attempt"',
            ),
        ):
            for step, suite, _, _ in RESTORE_REMEASUREMENT_STEPS:
                with self.subTest(step=f"Run {operating_system} {step}"):
                    script = _composite_action_script(
                        action, f"Run {operating_system} {step}"
                    )
                    self.assertEqual(script.count("performance validate-workload"), 1)
                    self.assertEqual(script.count(loop), 1)
                    self.assertEqual(script.count(unstable), 1)
                    self.assertEqual(script.count("was unstable on attempt"), 1)
                    self.assertIn(attempt_dir.replace("{suite}", suite), script)
                    # The suite writes only to its attempt's directory, which
                    # validation then checks.
                    self.assertEqual(script.count("--output-dir"), 1)
                    self.assertIn("--input-dir", script)
                    self.assertLess(
                        script.index("--output-dir"),
                        script.index("performance validate-workload"),
                    )

    def test_failed_windows_benchmarks_keep_the_jobs_storage_events(self):
        github = BuildConstants.REPO_ROOT / ".github"
        action = (github / "actions" / "run-benchmark" / "action.yml").read_text(
            encoding="utf-8"
        )
        platform = (github / "workflows" / "run-platform.yml").read_text(
            encoding="utf-8"
        )

        # The window starts with the job, which records its start first.
        start = _workflow_steps(platform, "run")[0]
        self.assertTrue(start.startswith("      - name: Record Windows job start\n"))
        self.assertIn("        if: runner.os == 'Windows'", start)
        self.assertIn(
            "\"NVX_JOB_STARTED_AT=$([DateTime]::UtcNow.ToString('o'))\"", start
        )
        self.assertIn("Out-File -FilePath $env:GITHUB_ENV", start)
        save = _composite_action_step(action, "Save Windows storage events")
        self.assertIn("      if: failure() && runner.os == 'Windows'", save)
        script = _composite_action_script(action, "Save Windows storage events")
        self.assertIn("python scripts\\nvx.py performance storage-events", script)
        self.assertIn("--since $env:NVX_JOB_STARTED_AT", script)
        self.assertIn(
            '--output-dir "data/runs/${{ inputs.platform }}/storage-events"', script
        )
        # The scratch directory still exists, and names its volume.
        self.assertIn(
            '$ScratchArgs = @("--scratch-dir", $env:NVX_BENCHMARK_SCRATCH_DIR)',
            script,
        )
        # The diagnostics upload, which runs whatever failed, keeps the events,
        # and both uploads precede the scratch removal, which a stalled volume
        # can hold up past the job's timeout, when no later step runs.
        steps = [
            action.index(f"- name: {name}")
            for name in (
                "Save Windows storage events",
                "Upload benchmark diagnostics",
                "Upload benchmark results",
                "Remove Windows benchmark scratch",
            )
        ]
        self.assertEqual(steps, sorted(steps))
        upload = _composite_action_step(action, "Upload benchmark diagnostics")
        self.assertIn("      if: always()", upload)
        self.assertIn("        path: data/runs/${{ inputs.platform }}", upload)

    def test_windows_benchmarks_use_provisioned_data_volume_scratch(self):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "run-benchmark"
            / "action.yml"
        ).read_text(encoding="utf-8")
        setup = (
            BuildConstants.REPO_ROOT / "scripts" / "setup" / "setup-windows-whp.ps1"
        ).read_text(encoding="utf-8")
        prepare = _composite_action_step(action, "Prepare Windows benchmark scratch")
        cleanup = _composite_action_step(action, "Remove Windows benchmark scratch")

        self.assertIn('$BenchmarkScratchVariable = "NVX_BENCHMARK_SCRATCH"', setup)
        self.assertIn(
            '[Environment]::GetEnvironmentVariable("NVX_BENCHMARK_SCRATCH", "Machine")',
            prepare,
        )
        self.assertIn('"NVX_BENCHMARK_SCRATCH_DIR=$Scratch"', prepare)
        self.assertIn("::warning::NVX_BENCHMARK_SCRATCH is not provisioned", prepare)
        self.assertIn("      if: always() && runner.os == 'Windows'", cleanup)
        # The cleanup follows the uploads, as a stalled volume can hold it up.
        self.assertLess(
            action.index("- name: Upload benchmark results"),
            action.index("- name: Remove Windows benchmark scratch"),
        )
        for step in (
            "Run Windows acceptance test",
            "Run Windows performance suite",
            "Run Windows multi-vCPU shell restore",
            "Run Windows device operation rates",
        ):
            with self.subTest(step=step):
                script = _composite_action_script(action, step)
                self.assertIn(
                    '$ScratchArgs = @("--scratch-dir", $env:NVX_BENCHMARK_SCRATCH_DIR)',
                    script,
                )
                self.assertIn("@ScratchArgs", script)
                self.assertLess(
                    action.index("- name: Prepare Windows benchmark scratch"),
                    action.index(f"- name: {step}"),
                )
        self.assertIn(
            "    Configure-SccacheEnvironment\n    Configure-BenchmarkScratch\n",
            setup,
        )
        self.assertIn(
            "Assert-ServiceDirectoryAcl -Path $SccacheDirectory -Writable\n"
            "        Assert-BenchmarkScratch\n",
            setup,
        )

    @unittest.skipUnless(os.name == "nt", "requires Windows PowerShell")
    def test_windows_acceptance_forwards_benchmark_scratch(self):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "run-benchmark"
            / "action.yml"
        ).read_text(encoding="utf-8")
        script = _composite_action_script(action, "Run Windows acceptance test")
        for name, value in (
            ("backend", "whp"),
            ("platform", "windows-whp-virtual-machine"),
            ("warmups", "1"),
            ("runs", "10"),
            ("teardown-mode", "guest-exit"),
        ):
            script = script.replace("${{ inputs." + name + " }}", value)
        stub = """
function python {
    $global:LASTEXITCODE = 0
    if ($args[1] -ne "benchmark") {
        return
    }
    $output = $args[[Array]::IndexOf($args, "--output") + 1]
    $index = [Array]::IndexOf($args, "--scratch-dir")
    $scratch = ""
    if ($index -ge 0) {
        $scratch = $args[$index + 1]
    }
    New-Item -ItemType Directory -Path (Split-Path $output) -Force | Out-Null
    Set-Content -LiteralPath $output -Encoding UTF8 -Value (
        ConvertTo-Json -Compress @{ scratch = $scratch }
    )
}
"""
        for scratch in ("", r"F:\nvx-benchmark-scratch\job"):
            with (
                self.subTest(scratch=scratch),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary).resolve()
                environment = os.environ.copy()
                environment.pop("NVX_BENCHMARK_SCRATCH_DIR", None)
                if scratch:
                    environment["NVX_BENCHMARK_SCRATCH_DIR"] = scratch
                result = run_powershell(
                    [
                        "powershell.exe",
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        stub + script,
                    ],
                    cwd=root,
                    env=environment,
                )

                self.assertEqual(result.returncode, 0, result.stderr)
                accepted = (
                    root
                    / "data"
                    / "runs"
                    / "windows-whp-virtual-machine"
                    / MICROVM_RUN_DIRECTORY
                    / "1vcpu"
                    / "acceptance.json"
                )
                self.assertEqual(
                    json.loads(accepted.read_text(encoding="utf-8-sig")),
                    {"scratch": scratch},
                )

    @unittest.skipUnless(os.name == "nt", "requires Windows PowerShell")
    def test_windows_storage_events_steps_save_the_jobs_window(self):
        github = BuildConstants.REPO_ROOT / ".github"
        action = (github / "actions" / "run-benchmark" / "action.yml").read_text(
            encoding="utf-8"
        )
        platform = yaml.safe_load(
            (github / "workflows" / "run-platform.yml").read_text(encoding="utf-8")
        )
        record = next(
            step["run"]
            for step in platform["jobs"]["run"]["steps"]
            if step.get("name") == "Record Windows job start"
        )
        save = _composite_action_script(action, "Save Windows storage events")
        output_argument = '"data/runs/${{ inputs.platform }}/storage-events"'
        self.assertEqual(save.count(output_argument), 1)

        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / "storage-events"
            github_env = Path(temporary) / "github-env"
            environment = dict(os.environ)
            # The step's python is the interpreter that runs these tests.
            environment["PATH"] = os.pathsep.join(
                (str(Path(sys.executable).parent), environment.get("PATH", ""))
            )
            environment["GITHUB_ENV"] = str(github_env)
            environment["NVX_BENCHMARK_SCRATCH_DIR"] = temporary

            def run(script: str) -> subprocess.CompletedProcess[str]:
                return run_powershell(
                    [
                        "powershell.exe",
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        script,
                    ],
                    cwd=BuildConstants.REPO_ROOT,
                    env=environment,
                    # The save step queries the host's event logs for up to
                    # 120 s each, so it gets longer than the shared limit.
                    timeout=300,
                )

            recorded = run(record)
            self.assertEqual(recorded.returncode, 0, recorded.stderr)
            name, _, started = (
                github_env.read_text(encoding="utf-8-sig").strip().partition("=")
            )
            self.assertEqual(name, "NVX_JOB_STARTED_AT")
            environment[name] = started
            saved = run(save.replace(output_argument, f'"{output}"'))
            summary = (output / "storage-events.txt").read_text(encoding="utf-8")

        self.assertEqual(saved.returncode, 0, saved.stdout + saved.stderr)
        self.assertRegex(
            summary.splitlines()[0], r"^Storage events from \d{4}-\d\d-\d\dT"
        )
        self.assertIn(f"storage events in {output}", saved.stdout)

    @unittest.skipUnless(os.name == "nt", "requires Windows PowerShell")
    def test_windows_benchmark_scratch_steps_manage_per_job_directories(self):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "run-benchmark"
            / "action.yml"
        ).read_text(encoding="utf-8")
        machine_lookup = (
            '[Environment]::GetEnvironmentVariable("NVX_BENCHMARK_SCRATCH", "Machine")'
        )
        prepare = _composite_action_script(
            action, "Prepare Windows benchmark scratch"
        ).replace("${{ inputs.platform }}", "windows-whp-virtual-machine")
        cleanup = _composite_action_script(action, "Remove Windows benchmark scratch")
        self.assertIn(machine_lookup, prepare)

        def run_step(script: str, environment: dict[str, str]):
            return run_powershell(
                ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", script],
                env=environment,
            )

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve() / "scratch"
            root.mkdir()
            stale = root / "windows-whp-virtual-machine-1-1"
            fresh = root / "windows-whp-virtual-machine-2-1"
            for directory in (stale, fresh):
                directory.mkdir()
                (directory / "memory.bin").write_bytes(b"ram")
            old = time.time() - 7 * 60 * 60
            os.utime(stale, (old, old))
            github_env = Path(temporary) / "github-env.txt"
            github_env.write_text("", encoding="utf-8")
            environment = os.environ.copy()
            environment.update(
                {
                    "GITHUB_ENV": str(github_env),
                    "GITHUB_RUN_ID": "35805840174",
                    "GITHUB_RUN_ATTEMPT": "2",
                }
            )

            result = run_step(
                prepare.replace(machine_lookup, f"'{root}'"),
                environment,
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            scratch = root / "windows-whp-virtual-machine-35805840174-2"
            self.assertTrue(scratch.is_dir())
            self.assertFalse(stale.exists())
            self.assertTrue(fresh.is_dir())
            self.assertEqual(
                github_env.read_text(encoding="utf-8-sig").splitlines(),
                [f"NVX_BENCHMARK_SCRATCH_DIR={scratch}"],
            )

            locked = scratch / "locked.bin"
            with locked.open("wb"):
                result = run_step(
                    cleanup,
                    {**environment, "NVX_BENCHMARK_SCRATCH_DIR": str(scratch)},
                )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(
                "::warning::Could not remove benchmark scratch", result.stdout
            )

            result = run_step(
                cleanup,
                {**environment, "NVX_BENCHMARK_SCRATCH_DIR": str(scratch)},
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertFalse(scratch.exists())

            github_env.write_text("", encoding="utf-8")
            result = run_step(prepare.replace(machine_lookup, "''"), environment)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(
                "::warning::NVX_BENCHMARK_SCRATCH is not provisioned", result.stdout
            )
            self.assertEqual(github_env.read_text(encoding="utf-8"), "")

    @unittest.skipUnless(os.name == "nt", "requires Windows PowerShell")
    def test_windows_setup_selects_largest_data_volume_for_benchmark_scratch(self):
        setup = BuildConstants.REPO_ROOT / "scripts" / "setup" / "setup-windows-whp.ps1"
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
foreach ($name in "Test-SystemVolumePath", "Get-BenchmarkScratchDirectory") {{
    $definition = $ast.Find({{
            param($node)
            $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
            $node.Name -eq $name
        }}, $true)
    . ([scriptblock]::Create($definition.Extent.Text))
}}
$BenchmarkScratchVariable = "NVX_TEST_UNSET_{uuid.uuid4().hex}"
$BenchmarkScratchName = "nvx-benchmark-scratch"
$BenchmarkScratchDirectory = $null
$env:SystemDrive = "C:"
$Volumes = @(
    [pscustomobject]@{{ DriveLetter = [char]"C"; DriveType = "Fixed"; FileSystem = "NTFS"; Size = 900GB }},
    [pscustomobject]@{{ DriveLetter = [char]"D"; DriveType = "Fixed"; FileSystem = "NTFS"; Size = 64GB }},
    [pscustomobject]@{{ DriveLetter = $null; DriveType = "Fixed"; FileSystem = "NTFS"; Size = 2TB }},
    [pscustomobject]@{{ DriveLetter = [char]"E"; DriveType = "CD-ROM"; FileSystem = ""; Size = 1TB }},
    [pscustomobject]@{{ DriveLetter = [char]"F"; DriveType = "Fixed"; FileSystem = "NTFS"; Size = 512GB }},
    [pscustomobject]@{{ DriveLetter = [char]"G"; DriveType = "Fixed"; FileSystem = "FAT32"; Size = 1TB }}
)
function Get-Volume {{
    $script:Volumes
}}
Write-Output (Get-BenchmarkScratchDirectory)
$Volumes = @($Volumes[0])
Write-Output ("none=" + ($null -eq (Get-BenchmarkScratchDirectory)))
$BenchmarkScratchDirectory = "H:\\explicit\\scratch"
Write-Output (Get-BenchmarkScratchDirectory)
"""

        result = run_powershell(
            ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", harness]
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.splitlines(),
            [
                r"F:\nvx-benchmark-scratch",
                "none=True",
                r"H:\explicit\scratch",
            ],
        )

    def test_ci_runs_the_public_sandbox_acceptance_on_every_backend(self):
        workflows = BuildConstants.REPO_ROOT / ".github" / "workflows"
        workflow = (workflows / "ci.yml").read_text(encoding="utf-8")
        microvm_workflow = (workflows / "run-nvx-microvm-tests.yml").read_text(
            encoding="utf-8"
        )
        for backend in ("kvm", "mshv", "whp"):
            with self.subTest(backend=backend):
                # The acceptance runs in the job beside the default suite.
                job = _workflow_job(workflow, f"nvx-microvm-guests-{backend}")
                self.assertIn(
                    "uses: ./.github/workflows/run-nvx-microvm-tests.yml", job
                )
                self.assertIn(f"backend: {backend}", job)
                self.assertIn("guests-and-sandboxes: true", job)
                self.assertNotIn("debug-kernel: true", job)
        for system in ("Linux", "Windows"):
            with self.subTest(system=system):
                acceptance = _workflow_step(
                    microvm_workflow,
                    "test",
                    f"Run public managed sandbox acceptance on {system}",
                )
                self.assertIn(
                    "inputs.guests-and-sandboxes && !inputs.debug-kernel", acceptance
                )
                self.assertIn("--scenario managed-exec-config", acceptance)
                self.assertIn("--scenario sandbox-lifecycle", acceptance)
                self.assertIn("--scenario sandbox-proxy-only", acceptance)
                self.assertIn("--scenario sandbox-ram-upper", acceptance)
                self.assertIn("--scenario sandbox-gpt-layer", acceptance)
                self.assertIn("--scenario vm-lifecycle", acceptance)
                self.assertIn("--scenario snapshot-core", acceptance)
                self.assertIn("--scenario snapshot-tiers", acceptance)
                self.assertIn("--scenario untiered-network-policy", acceptance)
                self.assertIn(
                    '--output-dir "build/test-results/public-exec-${{ inputs.backend }}"',
                    acceptance,
                )
                smoke = _workflow_step(
                    microvm_workflow,
                    "test",
                    f"Run Ubuntu sandbox layer smoke test on {system}",
                )
                self.assertIn("--entrypoint /sbin/nvx-sandbox-smoke", smoke)
                # The VM is the limit of the sandbox's workload.
                for option in ("--arg limits", "--memory-max", "--pids-max"):
                    self.assertNotIn(option, smoke)
        upload = _workflow_step(
            microvm_workflow, "test", "Upload NVX microVM failure logs"
        )
        self.assertIn("build/test-results/public-exec-${{ inputs.backend }}", upload)

    def test_every_microvm_job_uploads_its_scenario_durations(self):
        # Each microVM job, the guest and sandbox and debug-kernel ones and
        # each shard of a default suite too, keeps the duration report of
        # every test-microvm step whether it passes, fails, or is cancelled,
        # under a name of its own in each attempt (#694, #695, #696).
        workflows = BuildConstants.REPO_ROOT / ".github" / "workflows"
        steps = {
            step["name"]: step
            for step in yaml.safe_load(
                (workflows / "run-nvx-microvm-tests.yml").read_text(encoding="utf-8")
            )["jobs"]["test"]["steps"]
        }
        upload = steps["Upload NVX microVM scenario durations"]
        self.assertEqual(upload["if"], "always()")
        self.assertRegex(upload["uses"], r"^actions/upload-artifact@")
        self.assertEqual(
            upload["with"]["path"],
            f"build/test-results/*/{microvm_durations.REPORT_NAME}",
        )
        # The path's pattern finds the report of every test-microvm step.
        microvm_runs = [
            step["run"]
            for step in steps.values()
            if "nvx.py test-microvm" in step.get("run", "")
        ]
        self.assertTrue(microvm_runs)
        for run in microvm_runs:
            with self.subTest(run=run):
                self.assertEqual(
                    len(re.findall(r'--output-dir "build/test-results/[^"/*]+"', run)),
                    1,
                )
        # The failure logs keep their upload, only when a step fails.
        self.assertEqual(steps["Upload NVX microVM failure logs"]["if"], "failure()")

        kernel = "${{ inputs.debug-kernel && 'debug' || 'default' }}"
        part = "${{ inputs.guests-and-sandboxes && '-guests' || '' }}"
        shard = "${{ inputs.shard && format('-shard-{0}', inputs.shard) || '' }}"
        name = upload["with"]["name"]
        self.assertEqual(
            name,
            "nvx-microvm-durations-${{ runner.os }}-${{ inputs.backend }}-"
            + kernel
            + part
            + shard
            + "-${{ github.run_id }}-${{ github.run_attempt }}",
        )
        jobs = {
            job_name: job
            for job_name, job in yaml.safe_load(
                (workflows / "ci.yml").read_text(encoding="utf-8")
            )["jobs"].items()
            if job.get("uses") == "./.github/workflows/run-nvx-microvm-tests.yml"
        }
        self.assertEqual(
            set(jobs),
            {
                *ci.REQUIRED_CI_MICROVM_TEST_JOBS,
                *ci.REQUIRED_CI_MICROVM_DEBUG_JOBS,
                *ci.REQUIRED_CI_MICROVM_DEBUG_PUSH_JOBS,
            },
        )
        artifacts: set[str] = set()
        legs = 0
        for job_name, job in jobs.items():
            # Each shard of a default suite is a leg of its job's matrix.
            for inputs in _matrix_legs(job):
                legs += 1
                system = (
                    "Windows" if "windows" in json.loads(inputs["runner"]) else "Linux"
                )
                debug = inputs.get("debug-kernel", False) is True
                guests = inputs.get("guests-and-sandboxes", False) is True
                index = inputs.get("shard", 0)
                for attempt in (1, 2):
                    artifact = (
                        name.replace("${{ runner.os }}", system)
                        .replace("${{ inputs.backend }}", inputs["backend"])
                        .replace(kernel, "debug" if debug else "default")
                        .replace(part, "-guests" if guests else "")
                        .replace(shard, f"-shard-{index}" if index else "")
                        .replace("${{ github.run_id }}", "39585909588")
                        .replace("${{ github.run_attempt }}", str(attempt))
                    )
                    with self.subTest(job=job_name, shard=index, attempt=attempt):
                        self.assertNotIn("${{", artifact)
                        self.assertNotIn(artifact, artifacts)
                        artifacts.add(artifact)
        self.assertIn("nvx-microvm-durations-Linux-kvm-debug-39585909588-2", artifacts)
        # Each shard of a backend's default suite and its guest and sandbox
        # steps keep their own reports.
        self.assertLessEqual(
            {
                "nvx-microvm-durations-Windows-whp-default-shard-1-39585909588-1",
                "nvx-microvm-durations-Windows-whp-default-shard-2-39585909588-1",
                "nvx-microvm-durations-Windows-whp-default-guests-39585909588-1",
            },
            artifacts,
        )
        self.assertEqual(len(artifacts), 2 * legs)

    @unittest.skipUnless(os.name == "nt", "requires Windows PowerShell")
    def test_windows_acceptance_preserves_attempts_and_publishes_only_valid_data(self):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "run-benchmark"
            / "action.yml"
        ).read_text(encoding="utf-8")
        script = _composite_action_script(action, "Run Windows acceptance test")
        for name, value in (
            ("backend", "whp"),
            ("platform", "windows-whp-virtual-machine"),
            ("warmups", "1"),
            ("runs", "10"),
            ("teardown-mode", "guest-exit"),
        ):
            script = script.replace("${{ inputs." + name + " }}", value)
        stub = """
$BenchmarkCount = 0
$ValidationCount = 0
function python {
    if ($args[1] -eq "benchmark") {
        $script:BenchmarkCount += 1
        $output = $args[[Array]::IndexOf($args, "--output") + 1]
        New-Item -ItemType Directory -Path (Split-Path $output) -Force | Out-Null
        Set-Content -LiteralPath $output -Encoding UTF8 -Value (
            '{"attempt":' + $script:BenchmarkCount + '}'
        )
        $global:LASTEXITCODE = $script:BenchmarkStatus
    }
    elseif ($args[1] -eq "performance") {
        $log = $args[[Array]::IndexOf($args, "--attempt-log") + 1]
        Add-Content -LiteralPath "attempt-logs.txt" -Value $log
        $global:LASTEXITCODE = $script:ValidationStatuses[$script:ValidationCount]
        $script:ValidationCount += 1
    }
    else {
        throw "unexpected command: $args"
    }
}
"""
        for name, statuses, benchmark_status in (
            ("first-success", (0,), 0),
            ("remeasured-success", (75, 0), 0),
            ("both-unstable", (75, 75), 0),
            ("invalid-data", (1,), 0),
            ("benchmark-failure", (0,), 42),
        ):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary).resolve()
                output = (
                    root
                    / "data"
                    / "runs"
                    / "windows-whp-virtual-machine"
                    / MICROVM_RUN_DIRECTORY
                    / "1vcpu"
                )
                output.mkdir(parents=True)
                accepted = output / "acceptance.json"
                accepted.write_text('{"attempt":"stale"}', encoding="utf-8")
                # A rerun in the same directory must not keep a previous
                # run's attempt log or later attempts.
                attempt_log = output / "acceptance-attempts.json"
                attempt_log.write_text('{"attempts":"stale"}', encoding="utf-8")
                (output / "acceptance-attempt-2.json").write_text(
                    '{"attempt":"stale"}', encoding="utf-8"
                )
                setup = (
                    "$ValidationStatuses = @("
                    + ", ".join(str(status) for status in statuses)
                    + f")\n$BenchmarkStatus = {benchmark_status}\n"
                )
                result = run_powershell(
                    [
                        "powershell.exe",
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        setup + stub + script,
                    ],
                    cwd=root,
                )
                expected_status = benchmark_status or statuses[-1]
                self.assertEqual(result.returncode, expected_status, result.stderr)
                self.assertFalse(attempt_log.exists())
                validations = root / "attempt-logs.txt"
                self.assertEqual(
                    (
                        validations.read_text(encoding="utf-8").splitlines()
                        if validations.exists()
                        else []
                    ),
                    [
                        f"data/runs/windows-whp-virtual-machine/{MICROVM_RUN_DIRECTORY}/1vcpu/"
                        "acceptance-attempts.json"
                    ]
                    * (0 if benchmark_status else len(statuses)),
                )
                self.assertEqual(
                    sorted(path.name for path in output.glob("acceptance-attempt-*")),
                    [
                        f"acceptance-attempt-{index}.json"
                        for index in range(1, len(statuses) + 1)
                    ],
                )
                for index in range(1, len(statuses) + 1):
                    attempt = output / f"acceptance-attempt-{index}.json"
                    self.assertEqual(
                        json.loads(attempt.read_text(encoding="utf-8-sig")),
                        {"attempt": index},
                    )
                self.assertEqual(accepted.exists(), expected_status == 0)
                if expected_status == 0:
                    self.assertEqual(
                        json.loads(accepted.read_text(encoding="utf-8-sig")),
                        {"attempt": len(statuses)},
                    )

    @unittest.skipUnless(os.name == "posix", "requires bash")
    def test_linux_acceptance_preserves_attempts_and_publishes_only_valid_data(self):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "run-benchmark"
            / "action.yml"
        ).read_text(encoding="utf-8")
        script = _harness_in_foreground(
            _composite_action_script(action, "Run Linux acceptance test")
        )
        platform = "linux-kvm-virtual-machine"
        for name, value in (
            ("backend", "kvm"),
            ("platform", platform),
            ("warmups", "1"),
            ("runs", "10"),
            ("teardown-mode", "guest-exit"),
        ):
            script = script.replace("${{ inputs." + name + " }}", value)
        stub = """
benchmark_count=0
validation_count=0
python3() {
    local argument output="" input="" platform="" attempt_log="" previous=""
    for argument in "$@"; do
        case "${previous}" in
        --output) output="${argument}" ;;
        --input) input="${argument}" ;;
        --platform) platform="${argument}" ;;
        --attempt-log) attempt_log="${argument}" ;;
        esac
        previous="${argument}"
    done
    if [[ "${2-}" == benchmark ]]; then
        benchmark_count=$((benchmark_count + 1))
        echo "benchmark ${platform} ${output}"
        mkdir -p "$(dirname "${output}")"
        printf '{"attempt":%d}' "${benchmark_count}" >"${output}"
        return "${BENCHMARK_STATUS}"
    fi
    if [[ "${2-} ${3-}" == "performance validate-openvmm" ]]; then
        validation_count=$((validation_count + 1))
        echo "validate ${platform} ${input} ${attempt_log}"
        return "${VALIDATION_STATUSES[validation_count - 1]}"
    fi
    echo "unexpected command: $*" >&2
    return 1
}
"""
        environment = os.environ.copy()
        environment.update(
            {
                "NVX_BENCHMARK_CPUS": "0-7",
                "NVX_BENCHMARK_HOST_CPU_RESERVE": "0",
                "NVX_BENCHMARK_MARKER_TIMEOUT": "40",
            }
        )
        run_dir = f"data/runs/{platform}/{MICROVM_RUN_DIRECTORY}/1vcpu"
        for name, statuses, benchmark_status in (
            ("first-success", (0,), 0),
            ("remeasured-success", (75, 0), 0),
            ("both-unstable", (75, 75), 0),
            ("invalid-data", (2,), 0),
            ("unstable-then-invalid", (75, 2), 0),
            ("benchmark-failure", (0,), 42),
        ):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary).resolve()
                output = root / run_dir
                output.mkdir(parents=True)
                accepted = output / "acceptance.json"
                accepted.write_text('{"attempt":"stale"}', encoding="utf-8")
                # A rerun in the same directory must not keep a previous
                # run's attempt log or later attempts.
                attempt_log = output / "acceptance-attempts.json"
                attempt_log.write_text('{"attempts":"stale"}', encoding="utf-8")
                (output / "acceptance-attempt-2.json").write_text(
                    '{"attempt":"stale"}', encoding="utf-8"
                )
                setup = (
                    "VALIDATION_STATUSES=("
                    + " ".join(str(status) for status in statuses)
                    + f")\nBENCHMARK_STATUS={benchmark_status}\n"
                )
                result = subprocess.run(
                    [
                        "bash",
                        "--noprofile",
                        "--norc",
                        "-eo",
                        "pipefail",
                        "-c",
                        setup + stub + script,
                    ],
                    cwd=root,
                    env=environment,
                    capture_output=True,
                    text=True,
                    timeout=30,
                    check=False,
                )
                expected_status = benchmark_status or statuses[-1]
                self.assertEqual(result.returncode, expected_status, result.stderr)
                self.assertFalse(attempt_log.exists())
                expected_stdout: list[str] = []
                for index in range(1, len(statuses) + 1):
                    attempt = f"{run_dir}/acceptance-attempt-{index}.json"
                    if index > 1:
                        expected_stdout.append(
                            "::warning::Lifecycle snapshot generation was unstable "
                            f"on attempt {index - 1}; remeasuring once"
                        )
                    expected_stdout.append(f"benchmark {platform} {attempt}")
                    if not benchmark_status:
                        expected_stdout.append(
                            f"validate {platform} {attempt} "
                            f"{run_dir}/acceptance-attempts.json"
                        )
                self.assertEqual(result.stdout.splitlines(), expected_stdout)
                self.assertEqual(
                    sorted(path.name for path in output.glob("acceptance-attempt-*")),
                    [
                        f"acceptance-attempt-{index}.json"
                        for index in range(1, len(statuses) + 1)
                    ],
                )
                for index in range(1, len(statuses) + 1):
                    attempt = output / f"acceptance-attempt-{index}.json"
                    self.assertEqual(
                        json.loads(attempt.read_text(encoding="utf-8")),
                        {"attempt": index},
                    )
                self.assertEqual(accepted.exists(), expected_status == 0)
                if expected_status == 0:
                    self.assertEqual(
                        json.loads(accepted.read_text(encoding="utf-8")),
                        {"attempt": len(statuses)},
                    )

    def _assert_restore_attempts(
        self,
        root: Path,
        platform: str,
        suite: str,
        processor_counts: Sequence[int],
        measured: dict[tuple[int, int], int],
        published: dict[int, int],
    ) -> None:
        for processors in processor_counts:
            run_dir = root / "data" / "runs" / platform / MICROVM_RUN_DIRECTORY
            run_dir /= f"{processors}vcpu"
            attempts = sorted(
                attempt for count, attempt in measured if count == processors
            )
            # Every attempt keeps its logs, and none survives from an earlier run.
            self.assertEqual(
                sorted(path.name for path in run_dir.glob(f"{suite}-attempt-*")),
                [f"{suite}-attempt-{attempt}" for attempt in attempts],
            )
            for attempt in attempts:
                log = run_dir / f"{suite}-attempt-{attempt}" / f"{suite}.log"
                self.assertEqual(
                    log.read_text(encoding="utf-8-sig").strip(),
                    f"attempt {measured[processors, attempt]}",
                )
            # Only a validated attempt is published for collection.
            self.assertEqual(
                (run_dir / f"{suite}.log").exists(), processors in published
            )
            self.assertEqual(
                (run_dir / "benchmark-metadata.json").exists(),
                processors in published,
            )
            if processors in published:
                self.assertEqual(
                    (run_dir / f"{suite}.log").read_text(encoding="utf-8-sig").strip(),
                    f"attempt {published[processors]}",
                )
                self.assertEqual(
                    json.loads(
                        (run_dir / "benchmark-metadata.json").read_text(
                            encoding="utf-8-sig"
                        )
                    ),
                    {"attempt": published[processors]},
                )

    @unittest.skipUnless(os.name == "posix", "requires bash")
    def test_linux_restore_suites_preserve_attempts_and_publish_only_valid_data(
        self,
    ):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "run-benchmark"
            / "action.yml"
        ).read_text(encoding="utf-8")
        platform = "linux-mshv-virtual-machine"
        stub = r"""
benchmark_count=0
validation_count=0
python3() {
    local argument previous="" suite="" processors="" output_dir="" input_dir=""
    local platform=""
    for argument in "$@"; do
        case "${previous}" in
        --suite) suite="${argument}" ;;
        --processors) processors="${argument}" ;;
        --output-dir) output_dir="${argument}" ;;
        --input-dir) input_dir="${argument}" ;;
        --platform) platform="${argument}" ;;
        esac
        previous="${argument}"
    done
    if [[ "${2-}" == benchmark ]]; then
        benchmark_count=$((benchmark_count + 1))
        echo "benchmark ${suite} ${processors} ${output_dir}"
        mkdir -p "${output_dir}"
        printf 'attempt %d\n' "${benchmark_count}" >"${output_dir}/${suite}.log"
        printf '{"attempt":%d}' "${benchmark_count}" \
            >"${output_dir}/benchmark-metadata.json"
        return "${BENCHMARK_STATUS}"
    fi
    if [[ "${2-} ${3-}" == "performance validate-workload" ]]; then
        validation_count=$((validation_count + 1))
        echo "validate ${platform} ${input_dir}"
        return "${VALIDATION_STATUSES[validation_count - 1]}"
    fi
    echo "unexpected command: $*" >&2
    return 1
}
"""
        environment = os.environ.copy()
        environment.update(
            {
                "NVX_BENCHMARK_CPUS": "0-7",
                "NVX_BENCHMARK_HOST_CPU_RESERVE": "0",
                "NVX_BENCHMARK_MARKER_TIMEOUT": "40",
            }
        )
        for step, suite, processor_counts, scenarios in RESTORE_REMEASUREMENT_STEPS:
            script = _harness_in_foreground(
                _composite_action_script(action, f"Run Linux {step}")
            )
            for name, value in (
                ("backend", "mshv"),
                ("platform", platform),
                ("warmups", "1"),
                ("runs", "10"),
                ("teardown-mode", "guest-exit"),
            ):
                script = script.replace("${{ inputs." + name + " }}", value)
            for name, statuses, benchmark_status in scenarios:
                with (
                    self.subTest(step=step, name=name),
                    tempfile.TemporaryDirectory() as temporary,
                ):
                    root = Path(temporary).resolve()
                    # A rerun in the same directory must not keep an attempt
                    # of the previous run.
                    stale = root / "data" / "runs" / platform / MICROVM_RUN_DIRECTORY
                    stale /= f"{processor_counts[0]}vcpu/{suite}-attempt-2"
                    stale.mkdir(parents=True)
                    (stale / f"{suite}.log").write_text("stale\n", encoding="utf-8")
                    setup = (
                        "VALIDATION_STATUSES=("
                        + " ".join(str(status) for status in statuses)
                        + f")\nBENCHMARK_STATUS={benchmark_status}\n"
                    )
                    result = subprocess.run(
                        [
                            "bash",
                            "--noprofile",
                            "--norc",
                            "-eo",
                            "pipefail",
                            "-c",
                            setup + stub + script,
                        ],
                        cwd=root,
                        env=environment,
                        capture_output=True,
                        text=True,
                        timeout=30,
                        check=False,
                    )

                    expected_status, lines, measured, published = (
                        _expected_restore_remeasurement(
                            platform,
                            suite,
                            processor_counts,
                            statuses,
                            benchmark_status,
                        )
                    )
                    self.assertEqual(result.returncode, expected_status, result.stderr)
                    self.assertEqual(result.stdout.splitlines(), lines)
                    self._assert_restore_attempts(
                        root, platform, suite, processor_counts, measured, published
                    )

    def test_a_cancellation_reaches_the_linux_test_harness(self):
        # #946: the runner signals only a cancelled step's shell, and Bash
        # runs a trap only once its foreground command ends, so the harness
        # ran on until the runner's orphan cleanup killed it, which left its
        # scratch directories behind. Each Linux step execs the harness, or
        # runs it with run_harness, which passes a cancellation on to it.
        github = BuildConstants.REPO_ROOT / ".github"
        workflow = yaml.safe_load(
            (github / "workflows" / "run-nvx-microvm-tests.yml").read_text(
                encoding="utf-8"
            )
        )
        harness = "python3 scripts/nvx.py test-microvm"
        steps = [
            step
            for job in workflow["jobs"].values()
            for step in job["steps"]
            if step.get("shell") == "bash" and harness in step.get("run", "")
        ]
        self.assertTrue(steps)
        for step in steps:
            with self.subTest(step=step["name"]):
                self.assertTrue(step["run"].startswith(f"exec {harness} "))

        action = yaml.safe_load(
            (github / "actions" / "run-benchmark" / "action.yml").read_text(
                encoding="utf-8"
            )
        )
        harness = "python3 scripts/nvx.py benchmark"
        scripts = {
            step["name"]: step["run"]
            for step in action["runs"]["steps"]
            if step.get("shell") == "bash" and harness in step.get("run", "")
        }
        self.assertEqual(
            set(scripts),
            {
                "Run Linux acceptance test",
                "Run Linux performance suite",
                "Run Linux multi-vCPU shell restore",
                "Run Linux device operation rates",
            },
        )
        for name, script in scripts.items():
            with self.subTest(step=name):
                commands = [
                    line.strip() for line in script.splitlines() if harness in line
                ]
                if commands == [f"exec {harness} \\"]:
                    continue
                self.assertTrue(commands)
                self.assertTrue(
                    all(command == f"run_harness {harness} \\" for command in commands)
                )
                self.assertLess(
                    script.index(_FORWARD_SIGNALS_SOURCE), script.index("run_harness")
                )
        # The quality checks lint the file that the steps source.
        quality = (github / "actions" / "check-quality" / "action.yml").read_text(
            encoding="utf-8"
        )
        for linter in ("${SHELLCHECK} --shell=bash", "${SHFMT} -d -ln bash"):
            with self.subTest(linter=linter):
                checked = quality.split(linter, 1)[1].split("\n\n", 1)[0]
                checked = checked.split("${", 1)[0]
                self.assertIn(
                    ".github/actions/run-benchmark/forward-signals.sh", checked
                )

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux signals")
    def test_run_harness_passes_a_cancellation_on_to_the_harness(self):
        if signal.getsignal(signal.SIGINT) == signal.SIG_IGN:
            self.skipTest("Bash cannot trap a SIGINT that this process ignores")
        for name, signum, delay, status, mode, expected in (
            # The runner's SIGINT, and its SIGTERM, reach the harness, which
            # cleans up, and the step then fails with the status of the
            # signal.
            ("sigint", signal.SIGINT, 60, 0, "handle", 130),
            ("sigterm", signal.SIGTERM, 60, 0, "handle", 143),
            # Without a cancellation, run_harness returns the harness's
            # status, which set -e turns into the step's.
            ("success", None, 0, 0, "handle", 0),
            ("failure", None, 0, 3, "handle", 3),
            # A cancellation that doesn't stop the harness, as one that
            # arrives as it exits, still ends the step once it exits.
            ("late", signal.SIGINT, 1, 0, "ignore", 130),
            # A cancellation between two harness runs ends the step.
            ("between", signal.SIGINT, 0, 0, "handle", 130),
        ):
            with (
                self.subTest(name=name),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                started, cleaned = root / "started", root / "cleaned"
                waiting, finished = root / "waiting", root / "finished"
                run = shlex.join(
                    [
                        "run_harness",
                        sys.executable,
                        "-c",
                        _CANCELLABLE_HARNESS,
                        str(started),
                        str(cleaned),
                        str(delay),
                        str(status),
                        mode,
                    ]
                )
                script = (
                    "set -euo pipefail\n"
                    f"source {shlex.quote(str(_FORWARD_SIGNALS))}\n"
                    + (
                        f"{run}\ntouch {shlex.quote(str(waiting))}\nsleep 2\n"
                        if name == "between"
                        else ""
                    )
                    + f"{run}\ntouch {shlex.quote(str(finished))}\n"
                )
                shell = subprocess.Popen(
                    ["bash", "--noprofile", "--norc", "-c", script]
                )
                try:
                    if signum is not None:
                        ready = waiting if name == "between" else started
                        deadline = time.monotonic() + 30
                        while not ready.exists():
                            self.assertLess(time.monotonic(), deadline)
                            time.sleep(0.01)
                        if name == "between":
                            started.unlink()
                        shell.send_signal(signum)
                    self.assertEqual(shell.wait(timeout=30), expected)
                finally:
                    if shell.poll() is None:
                        shell.kill()
                        shell.wait()
                self.assertEqual(finished.exists(), expected == 0)
                if name in ("sigint", "sigterm"):
                    self.assertTrue(cleaned.exists())
                if name == "between":
                    # The step ended before it started the second harness.
                    self.assertFalse(started.exists())

    def test_run_harness_passes_on_a_cancellation_that_arrives_as_it_starts(self):
        # A cancellation that arrived once run_harness had started the
        # harness, but before it knew the harness's PID, ended the step at
        # once and left the harness to run on. Passed on as SIGINT, it would
        # also be lost on a harness that had yet to restore the SIGINT that
        # Bash ignores in a background command.
        if sys.platform != "linux":
            self.skipTest("Linux signals")
        if signal.getsignal(signal.SIGINT) == signal.SIG_IGN:
            self.skipTest("Bash cannot trap a SIGINT that this process ignores")
        for signum, expected in ((signal.SIGINT, 130), (signal.SIGTERM, 143)):
            with (
                self.subTest(signal=signum.name),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                started, cleaned = root / "started", root / "cleaned"
                recorded, finished = root / "harness-pid", root / "finished"
                # With functrace, a DEBUG trap runs before each command of
                # run_harness too, so the shell signals itself right after it
                # starts the harness, before the first command that runs once
                # $! holds the harness's PID.
                script = (
                    "set -euo pipefail\n"
                    f"source {shlex.quote(str(_FORWARD_SIGNALS))}\n"
                    "cancel() {\n"
                    f'    if [[ -n "${{!:-}}" && ! -e {shlex.quote(str(recorded))} ]]; then\n'
                    f'        echo "$!" >{shlex.quote(str(recorded))}\n'
                    f'        kill -{signum.name.removeprefix("SIG")} "$$"\n'
                    "    fi\n"
                    "}\n"
                    "set -T\n"
                    "trap cancel DEBUG\n"
                    + shlex.join(
                        [
                            "run_harness",
                            sys.executable,
                            "-c",
                            _CANCELLABLE_HARNESS,
                            str(started),
                            str(cleaned),
                            "60",
                            "0",
                            "handle",
                        ]
                    )
                    + f"\ntouch {shlex.quote(str(finished))}\n"
                )
                shell = subprocess.Popen(
                    ["bash", "--noprofile", "--norc", "-c", script]
                )
                try:
                    # Unless the signal reached it, the harness runs for a
                    # minute.
                    self.assertEqual(shell.wait(timeout=30), expected)
                finally:
                    if shell.poll() is None:
                        shell.kill()
                        shell.wait()
                    outlived = False
                    if recorded.exists():
                        pid = int(recorded.read_text(encoding="utf-8"))
                        with contextlib.suppress(ProcessLookupError):
                            os.kill(pid, 0)
                            outlived = True
                            os.kill(pid, signal.SIGKILL)
                self.assertTrue(recorded.exists(), "the shell never cancelled itself")
                # The step ended only once the harness had exited.
                self.assertFalse(outlived)
                self.assertFalse(finished.exists())
                # The signal stopped the harness as it started, or it cleaned up.
                self.assertTrue(cleaned.exists() or not started.exists())

    @unittest.skipUnless(os.name == "nt", "requires Windows PowerShell")
    def test_windows_restore_suites_preserve_attempts_and_publish_only_valid_data(
        self,
    ):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "run-benchmark"
            / "action.yml"
        ).read_text(encoding="utf-8")
        platform = "windows-whp-virtual-machine"
        stub = """
$BenchmarkCount = 0
$ValidationCount = 0
function python {
    $Options = @{}
    for ($Index = 2; $Index -lt $args.Count - 1; $Index++) {
        $Options["$($args[$Index])"] = "$($args[$Index + 1])"
    }
    if ($args[1] -eq "benchmark") {
        $script:BenchmarkCount += 1
        $Output = $Options["--output-dir"]
        $Suite = $Options["--suite"]
        Write-Output "benchmark $Suite $($Options['--processors']) $Output"
        New-Item -ItemType Directory -Path $Output -Force | Out-Null
        Set-Content -LiteralPath "$Output/$Suite.log" `
            -Value "attempt $($script:BenchmarkCount)"
        Set-Content -LiteralPath "$Output/benchmark-metadata.json" `
            -Value ('{"attempt":' + $script:BenchmarkCount + '}')
        $global:LASTEXITCODE = $script:BenchmarkStatus
    }
    elseif ("$($args[1]) $($args[2])" -eq "performance validate-workload") {
        Write-Output "validate $($Options['--platform']) $($Options['--input-dir'])"
        $global:LASTEXITCODE = $script:ValidationStatuses[$script:ValidationCount]
        $script:ValidationCount += 1
    }
    else {
        throw "unexpected command: $args"
    }
}
"""
        for step, suite, processor_counts, scenarios in RESTORE_REMEASUREMENT_STEPS:
            script = _composite_action_script(action, f"Run Windows {step}")
            for name, value in (
                ("backend", "whp"),
                ("platform", platform),
                ("warmups", "1"),
                ("runs", "10"),
                ("teardown-mode", "guest-exit"),
            ):
                script = script.replace("${{ inputs." + name + " }}", value)
            for name, statuses, benchmark_status in scenarios:
                with (
                    self.subTest(step=step, name=name),
                    tempfile.TemporaryDirectory() as temporary,
                ):
                    root = Path(temporary).resolve()
                    # A rerun in the same directory must not keep an attempt
                    # of the previous run.
                    stale = root / "data" / "runs" / platform / MICROVM_RUN_DIRECTORY
                    stale /= f"{processor_counts[0]}vcpu/{suite}-attempt-2"
                    stale.mkdir(parents=True)
                    (stale / f"{suite}.log").write_text("stale\n", encoding="utf-8")
                    setup = (
                        "$ValidationStatuses = @("
                        + ", ".join(str(status) for status in statuses)
                        + f")\n$BenchmarkStatus = {benchmark_status}\n"
                    )
                    result = run_powershell(
                        [
                            "powershell.exe",
                            "-NoProfile",
                            "-NonInteractive",
                            "-Command",
                            setup + stub + script,
                        ],
                        cwd=root,
                    )

                    expected_status, lines, measured, published = (
                        _expected_restore_remeasurement(
                            platform,
                            suite,
                            processor_counts,
                            statuses,
                            benchmark_status,
                        )
                    )
                    self.assertEqual(result.returncode, expected_status, result.stderr)
                    self.assertEqual(result.stdout.splitlines(), lines)
                    self._assert_restore_attempts(
                        root, platform, suite, processor_counts, measured, published
                    )


if __name__ == "__main__":
    unittest.main()
