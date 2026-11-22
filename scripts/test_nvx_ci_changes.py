#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import ast
import contextlib
import io
import itertools
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import nvx  # noqa: E402
from nvx_tools import (  # noqa: E402
    ci,
    guest_binaries,
)
from nvx_tools.build_constants import (  # noqa: E402
    BuildConstants,
    GuestRustBuildConstants,
)
from nvx_tools_testing import workflow_job as _workflow_job
from nvx_tools_testing import workflow_step as _workflow_step


def _nvx_command_modules() -> dict[str, set[str]]:
    """Map each nvx.py command to the scripts/nvx_tools modules that its parser
    configuration and handler, and the nvx.py functions that they call, name."""
    tree = ast.parse(
        (BuildConstants.REPO_ROOT / "scripts" / "nvx.py").read_text(encoding="utf-8")
    )
    imported: dict[str, str] = {}
    functions: dict[str, ast.FunctionDef] = {}
    for node in tree.body:
        if isinstance(node, ast.ImportFrom) and node.module is not None:
            package, _, module = node.module.partition(".")
            if package == "nvx_tools":
                for alias in node.names:
                    imported[alias.asname or alias.name] = module or alias.name
        elif isinstance(node, ast.FunctionDef):
            functions[node.name] = node
    parse_args = functions["parse_args"]
    functions.update(
        (node.name, node)
        for node in ast.walk(parse_args)
        if isinstance(node, ast.FunctionDef) and node is not parse_args
    )

    def names(node: ast.AST) -> set[str]:
        return {child.id for child in ast.walk(node) if isinstance(child, ast.Name)}

    def modules(node: ast.AST, seen: set[str]) -> set[str]:
        found: set[str] = set()
        for name in names(node):
            if name in imported:
                found.add(imported[name])
            elif name in functions and name not in seen:
                seen.add(name)
                found |= modules(functions[name], seen)
        return found

    parsers: dict[str, str] = {}
    commands: dict[str, set[str]] = {}
    for statement in parse_args.body:
        if (
            isinstance(statement, ast.Assign)
            and isinstance(statement.value, ast.Call)
            and isinstance(statement.value.func, ast.Attribute)
            and statement.value.func.attr == "add_parser"
            and isinstance(statement.value.func.value, ast.Name)
            and statement.value.func.value.id == "subparsers"
        ):
            [target] = statement.targets
            command = statement.value.args[0]
            assert isinstance(target, ast.Name)
            assert isinstance(command, ast.Constant)
            assert isinstance(command.value, str)
            parsers[target.id] = command.value
            commands[command.value] = set()
        for parser in names(statement) & parsers.keys():
            commands[parsers[parser]] |= modules(statement, set())
    return commands


class CiConfigurationTests(unittest.TestCase):
    def test_ci_jobs_follow_their_change_detector_output(self):
        # Each job that the change detector selects runs when its output is
        # true, or when the detector did not succeed, so that a failed
        # classification runs the full matrix. Required status check passes
        # every output to check-required-ci, the release and the performance
        # persistence read whether the OpenVMM CI check runs, and no other job
        # reads one.
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        selections = {
            ci.REQUIRED_CI_ARTIFACT_JOB: "run-guest-artifacts",
            ci.REQUIRED_CI_DISTRO_ARTIFACT_JOB: "run-guest-artifacts",
            ci.REQUIRED_CI_DEBUG_KERNEL_JOB: "run-guest-artifacts",
            ci.REQUIRED_CI_GUEST_ARTIFACT_REUSE_JOB: "run-guest-artifacts",
            **dict.fromkeys(ci.REQUIRED_CI_BUILD_JOBS, "run-openvmm-binaries"),
            ci.REQUIRED_CI_OPENVMM_CI_JOB: "run-openvmm-ci-check",
            **dict.fromkeys(
                (
                    *ci.REQUIRED_CI_MICROVM_TEST_JOBS,
                    *ci.REQUIRED_CI_MICROVM_DEBUG_JOBS,
                    *ci.REQUIRED_CI_MICROVM_DEBUG_PUSH_JOBS,
                ),
                "run-microvm-tests",
            ),
            **dict.fromkeys(
                (*ci.REQUIRED_CI_PLATFORM_JOBS, *ci.REQUIRED_CI_PACKAGE_JOBS),
                "run-benchmarks",
            ),
            "artifacts-arm64": "run-guest-artifacts",
            "build-openvmm-windows-arm64": "run-openvmm-binaries",
            "nvx-microvm-tests-whp-arm64": "run-microvm-tests",
            "nvx-microvm-debug-whp-arm64": "run-microvm-tests",
            "package-whp-arm64": "run-benchmarks",
        }
        self.assertEqual(set(selections.values()), set(ci.CI_CHANGE_OUTPUTS))
        for job_name, output in selections.items():
            with self.subTest(job=job_name):
                job = _workflow_job(workflow, job_name)
                needs = re.search(r"^    needs: \[(.+)\]$", job, re.MULTILINE)
                assert needs is not None
                self.assertIn("openvmm-changes", needs.group(1).split(", "))
                self.assertIn(
                    "        (\n"
                    "          needs.openvmm-changes.result != 'success' ||\n"
                    f"          needs.openvmm-changes.outputs.{output} == 'true'\n"
                    "        )\n",
                    job,
                )
                self.assertEqual(
                    re.findall(r"needs\.openvmm-changes\.outputs\.([a-z-]+)", job),
                    [output],
                )
        # The release and the recording of the performance results accept a
        # skipped OpenVMM CI check only when the change selected none (#690).
        gates = ("release", "performance-record")
        for job_name in gates:
            with self.subTest(job=job_name):
                self.assertEqual(
                    re.findall(
                        r"needs\.openvmm-changes\.outputs\.([a-z-]+)",
                        _workflow_job(workflow, job_name),
                    ),
                    ["run-openvmm-ci-check"],
                )
        jobs = re.findall(
            r"^  ([A-Za-z0-9_-]+):$", workflow.split("\njobs:\n", 1)[1], re.MULTILINE
        )
        self.assertEqual(
            {
                job_name
                for job_name in jobs
                if "needs.openvmm-changes.outputs." in _workflow_job(workflow, job_name)
            },
            set(selections) | {"required-status-check", *gates},
        )
        # The detector checks and forwards exactly the classifier's outputs.
        script = _workflow_step(workflow, "openvmm-changes", "Detect relevant changes")
        listed = re.search(r"\n +outputs=\(([^)]*)\)\n", script)
        assert listed is not None
        self.assertEqual(tuple(listed.group(1).split()), ci.CI_CHANGE_OUTPUTS)

    def test_ci_full_runs_short_circuit_change_detection(self):
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        step = _workflow_step(workflow, "openvmm-changes", "Detect relevant changes")
        full_run = (
            'if [[ "${EVENT_NAME}" == "schedule" ||\n'
            '                "${EVENT_NAME}" == "workflow_dispatch" ]]; then'
        )

        self.assertIn(full_run, step)
        self.assertIn(
            'run_everything "The ${EVENT_NAME} event runs the full matrix '
            'without change classification."',
            step,
        )
        self.assertLess(
            step.index(full_run),
            step.index('if [[ -z "${BASE_SHA}" || "${BASE_SHA}" =~ ^0+$ ]]'),
        )
        self.assertLess(
            step.index(full_run),
            step.index("python3 scripts/nvx.py classify-ci-changes"),
        )

    def test_ci_change_classification_selects_suites_by_input(self):
        guest, binaries, openvmm_ci, microvm, benchmarks = ci.CI_CHANGE_OUTPUTS

        def select(*outputs: str) -> ci.CiChanges:
            return ci.CiChanges(*(output in outputs for output in ci.CI_CHANGE_OUTPUTS))

        everything = select(*ci.CI_CHANGE_OUTPUTS)
        microvm_and_benchmarks = select(guest, binaries, microvm, benchmarks)
        microvm_only = select(guest, binaries, microvm)
        benchmarks_only = select(guest, binaries, benchmarks)
        openvmm_ci_only = select(openvmm_ci)
        openvmm_ci_and_benchmarks = select(guest, binaries, openvmm_ci, benchmarks)
        # Each class of changed path, the outputs that a pull request selects,
        # and those that a push selects when they differ: a push runs the
        # platform and package jobs, and the jobs that build their artifacts,
        # for every
        # change but documentation.
        cases: tuple[tuple[tuple[str, ...], ci.CiChanges, ci.CiChanges | None], ...] = (
            # An empty diff runs the platform and package jobs, as it ran every
            # workload.
            ((), benchmarks_only, None),
            (("doc/ci.md", "README.md", "DOC/Guide.MD"), select(), None),
            # Documentation selects no suite, even in a suite's directory.
            (("scripts/setup/README.md",), select(), None),
            (("nvx/README.md",), select(), None),
            (
                ("scripts/setup/README.md", "scripts/test_nvx_ci_changes.py"),
                select(),
                benchmarks_only,
            ),
            # Inputs of every suite and of the OpenVMM CI check: the OpenVMM
            # pin, the workflow, the CLI, and the modules that the check runs.
            (("openvmm",), everything, None),
            ((".github/workflows/ci.yml",), everything, None),
            (("scripts/nvx.py",), everything, None),
            (("scripts/nvx_tools/__init__.py",), everything, None),
            (("scripts/nvx_tools/build_constants.py",), everything, None),
            (("scripts/nvx_tools/common.py",), everything, None),
            # Inputs of every suite but the check, which builds nothing: the
            # Rust pin, the runners, the actions that the suites' jobs use, and
            # the CLI modules that they run.
            (("rust-toolchain.toml",), microvm_and_benchmarks, None),
            (("scripts/setup/setup-windows-whp.ps1",), microvm_and_benchmarks, None),
            (("scripts/setup/azure/build_package.py",), microvm_and_benchmarks, None),
            (
                (".github/actions/validate-runner/action.yml",),
                microvm_and_benchmarks,
                None,
            ),
            (
                (".github/actions/checkout-openvmm/action.yml",),
                microvm_and_benchmarks,
                None,
            ),
            ((".github/actions/sccache/action.yml",), microvm_and_benchmarks, None),
            (
                (".github/actions/setup-curl/curl-shim.rs",),
                microvm_and_benchmarks,
                None,
            ),
            (("scripts/nvx_tools/ci.py",), microvm_and_benchmarks, None),
            # Inputs of the guests, which the microVM tests and the platform
            # jobs boot.
            ((".dockerignore",), microvm_and_benchmarks, None),
            (("docker/Dockerfile",), microvm_and_benchmarks, None),
            (("SOURCE-MANIFEST.json",), microvm_and_benchmarks, None),
            (("scripts/nvx_tools/build.py",), microvm_and_benchmarks, None),
            (("scripts/nvx_tools/guests.py",), microvm_and_benchmarks, None),
            (("kernel/config-microvm",), microvm_and_benchmarks, None),
            (("kernel/patches/0001-example.patch",), microvm_and_benchmarks, None),
            (("guest/common/init",), microvm_and_benchmarks, None),
            (
                (".github/actions/build-guest-artifacts/action.yml",),
                microvm_and_benchmarks,
                None,
            ),
            (("guest/ubuntu/nvx-bashrc",), microvm_and_benchmarks, None),
            (("ubuntu/packages.lock.json",), microvm_and_benchmarks, None),
            (("azurelinux/packages.lock.json",), microvm_and_benchmarks, None),
            # Inputs of the OpenVMM binaries, and the modules and attributes
            # that the microVM tests and the platform and package jobs take.
            (
                (".github/workflows/build-openvmm-binary.yml",),
                microvm_and_benchmarks,
                None,
            ),
            (
                (".github/actions/build-openvmm/action.yml",),
                microvm_and_benchmarks,
                None,
            ),
            (("scripts/nvx_tools/benchmark.py",), microvm_and_benchmarks, None),
            (
                ("scripts/nvx_tools/benchmark_scripts/guest-exit.sh",),
                microvm_and_benchmarks,
                None,
            ),
            (("scripts/nvx_tools/doctor.py",), microvm_and_benchmarks, None),
            (("scripts/nvx_tools/host_time_probe.rs",), microvm_and_benchmarks, None),
            (
                ("scripts/nvx_tools/process_supervisor.py",),
                microvm_and_benchmarks,
                None,
            ),
            (("scripts/nvx_tools/release.py",), microvm_and_benchmarks, None),
            ((".gitattributes",), microvm_and_benchmarks, None),
            # Every nvx change: the microVM tests run the nvx CLI, every
            # package ships it, and the guest images carry its guest binaries.
            (("nvx/src/lib.rs",), microvm_and_benchmarks, None),
            (("nvx/Cargo.lock",), microvm_and_benchmarks, None),
            (("nvx/src/guest/exit.rs",), microvm_and_benchmarks, None),
            (("nvx/src/bin/nvx-time.rs",), microvm_and_benchmarks, None),
            (("nvx/src/host/cli/args.rs",), microvm_and_benchmarks, None),
            (("nvx/src/bin/nvx.rs",), microvm_and_benchmarks, None),
            (("nvx/tests/cli.rs",), microvm_and_benchmarks, None),
            # Inputs of the microVM tests alone, such as the planner of their
            # shards (#691).
            (
                ("scripts/nvx_tools/microvm_tests.py",),
                microvm_only,
                microvm_and_benchmarks,
            ),
            (
                ("scripts/nvx_tools/microvm_durations.py",),
                microvm_only,
                microvm_and_benchmarks,
            ),
            (
                ("scripts/nvx_tools/microvm_shards.py",),
                microvm_only,
                microvm_and_benchmarks,
            ),
            (
                ("scripts/nvx_tools/microvm_shards.json",),
                microvm_only,
                microvm_and_benchmarks,
            ),
            (
                ("scripts/nvx_tools/shard_plans.py",),
                microvm_only,
                microvm_and_benchmarks,
            ),
            (
                ("scripts/nvx_tools/openvmm_process.py",),
                microvm_only,
                microvm_and_benchmarks,
            ),
            (
                ("scripts/nvx_tools/microvm_test_scripts/lifecycle.sh",),
                microvm_only,
                microvm_and_benchmarks,
            ),
            (
                (".github/workflows/run-nvx-microvm-tests.yml",),
                microvm_only,
                microvm_and_benchmarks,
            ),
            # Inputs of the OpenVMM CI check alone: the module that checks, and
            # the GitHub client that it shares with the nightly report.
            (
                ("scripts/nvx_tools/openvmm_ci.py",),
                openvmm_ci_only,
                openvmm_ci_and_benchmarks,
            ),
            (
                ("scripts/nvx_tools/nightly_ci.py",),
                openvmm_ci_only,
                openvmm_ci_and_benchmarks,
            ),
            # Inputs of the platform jobs, package jobs, and regression gate alone.
            (("scripts/nvx_tools/performance.py",), benchmarks_only, None),
            ((".github/workflows/run-platform.yml",), benchmarks_only, None),
            ((".github/workflows/package-platform.yml",), benchmarks_only, None),
            ((".github/actions/run-benchmark/action.yml",), benchmarks_only, None),
            ((".github/actions/package-release/action.yml",), benchmarks_only, None),
            ((".github/actions/gate-performance/action.yml",), benchmarks_only, None),
            (
                (".github/actions/prepare-performance-results/action.yml",),
                benchmarks_only,
                None,
            ),
            (("data/linux-kvm-virtual-machine.csv",), benchmarks_only, None),
            (("data/windows-whp-virtual-machine-host.json",), benchmarks_only, None),
            (("VERSION",), benchmarks_only, None),
            (("LICENSE",), benchmarks_only, None),
            # Inputs of jobs that every change runs, or that only a push runs,
            # after the platform and package jobs, or only a full run.
            ((".github/actions/validate-nvx/action.yml",), select(), benchmarks_only),
            ((".github/actions/check-quality/action.yml",), select(), benchmarks_only),
            (
                (".github/actions/persist-performance-results/action.yml",),
                select(),
                benchmarks_only,
            ),
            (
                (".github/actions/publish-development-release/action.yml",),
                select(),
                benchmarks_only,
            ),
            (("scripts/publish_development_release.py",), select(), benchmarks_only),
            (("scripts/test_nvx_ci_changes.py",), select(), benchmarks_only),
            (("scripts/nvx_tools/adversarial.py",), select(), benchmarks_only),
            (
                ("scripts/nvx_tools/adversarial_cases/guest-isolation.json",),
                select(),
                benchmarks_only,
            ),
            (("scripts/test_nightly_ci.py",), select(), benchmarks_only),
            ((".github/workflows/nightly-ci-report.yml",), select(), benchmarks_only),
            # Only the merge groups' GitHub-hosted job that cancels the runs
            # of superseded groups runs the merge queue module.
            (("scripts/nvx_tools/merge_queue.py",), select(), benchmarks_only),
            # Only the full runs' job that persists the performance results
            # that the dev pushes recorded runs the performance history module.
            (("scripts/nvx_tools/performance_history.py",), select(), benchmarks_only),
            (("scripts/nvx_tools/crate_release.py",), select(), benchmarks_only),
            (("scripts/publish_nvx_crate.py",), select(), benchmarks_only),
            (("scripts/test_crate_release.py",), select(), benchmarks_only),
            (("requirements-dev.txt",), select(), benchmarks_only),
            ((".github/workflows/copilot-setup-steps.yml",), select(), benchmarks_only),
            # A change selects the union of its paths' suites.
            (
                ("scripts/nvx_tools/microvm_tests.py", "kernel/config-microvm"),
                microvm_and_benchmarks,
                None,
            ),
            (
                (
                    "scripts/nvx_tools/openvmm_ci.py",
                    "scripts/nvx_tools/microvm_tests.py",
                ),
                select(guest, binaries, openvmm_ci, microvm),
                everything,
            ),
            (
                (
                    "scripts/nvx_tools/microvm_tests.py",
                    "scripts/nvx_tools/performance.py",
                ),
                microvm_and_benchmarks,
                None,
            ),
        )
        for changed_files, pull_request, push in cases:
            with self.subTest(changed_files=changed_files):
                self.assertEqual(
                    ci.classify_ci_changes("pull_request", changed_files),
                    pull_request,
                )
                # A merge group checks its pull request's change as the
                # pull request's run did, on the latest dev.
                self.assertEqual(
                    ci.classify_ci_changes("merge_group", changed_files),
                    pull_request,
                )
                self.assertEqual(
                    ci.classify_ci_changes("push", changed_files),
                    push or pull_request,
                )
        self.assertEqual(
            ci.classify_ci_changes("pull_request", ["openvmm", ""]),
            ci.classify_ci_changes("pull_request", ["openvmm"]),
        )
        for event_name in ci.CI_FULL_RUN_EVENTS:
            with (
                self.subTest(event_name=event_name),
                self.assertRaisesRegex(ValueError, "unsupported CI event"),
            ):
                ci.classify_ci_changes(event_name, ["openvmm"])

    def test_ci_change_classification_builds_artifacts_for_the_jobs_that_use_them(self):
        # The guest artifacts and the OpenVMM binaries have no use of their
        # own: each is built exactly when a job that uses it runs, so no job
        # waits for an artifact that its run skips.
        paths = (
            "openvmm",
            "doc/ci.md",
            "kernel/config-microvm",
            "guest/ubuntu/nvx-bashrc",
            "nvx/src/host/mod.rs",
            "scripts/nvx_tools/ci.py",
            "scripts/nvx_tools/microvm_tests.py",
            "scripts/nvx_tools/performance.py",
            "scripts/test_nvx_ci_changes.py",
            ".github/actions/validate-nvx/action.yml",
        )
        for count in range(len(paths) + 1):
            for changed_files in itertools.combinations(paths, count):
                for event_name in ci.CI_CLASSIFIED_EVENTS:
                    changes = ci.classify_ci_changes(event_name, changed_files)
                    with self.subTest(event_name=event_name, files=changed_files):
                        self.assertEqual(
                            changes.run_guest_artifacts,
                            changes.run_microvm_tests or changes.run_benchmarks,
                        )
                        self.assertEqual(
                            changes.run_openvmm_binaries,
                            changes.run_microvm_tests or changes.run_benchmarks,
                        )

    def test_ci_change_classification_covers_each_suite_input(self):
        github = BuildConstants.REPO_ROOT / ".github"
        tools = BuildConstants.REPO_ROOT / "scripts" / "nvx_tools"
        workflow = (github / "workflows" / "ci.yml").read_text(encoding="utf-8")

        def local_actions(configuration: str) -> set[str]:
            names = set(
                re.findall(r"uses: \./\.github/actions/([a-z0-9-]+)", configuration)
            )
            pending = list(names)
            while pending:
                action = (github / "actions" / pending.pop() / "action.yml").read_text(
                    encoding="utf-8"
                )
                for name in local_actions(action) - names:
                    names.add(name)
                    pending.append(name)
            return names

        def imported_modules(module: str) -> set[str]:
            modules = {module}
            pending = [module]
            while pending:
                tree = ast.parse(
                    (tools / f"{pending.pop()}.py").read_text(encoding="utf-8")
                )
                for node in ast.walk(tree):
                    if not isinstance(node, ast.ImportFrom) or node.level != 1:
                        continue
                    names = (
                        [node.module.split(".")[0]]
                        if node.module
                        else [alias.name for alias in node.names]
                    )
                    for name in set(names) - modules:
                        modules.add(name)
                        pending.append(name)
            return modules

        # Every cache key input of every guest that the microVM tests and the
        # platform jobs boot.
        guest_action = (
            github / "actions" / "build-guest-artifacts" / "action.yml"
        ).read_text(encoding="utf-8")
        guest_inputs = {
            match.group(1): {
                path.replace("**", "example").replace("*", "example")
                for path in re.findall(r"'([^']+)'", match.group(2))
                if not path.startswith("!")
            }
            for match in re.finditer(
                r"^\s+([A-Z_]+)_INPUT_HASH: \$\{\{ hashFiles\((.+)\) \}\}$",
                guest_action,
                re.MULTILINE,
            )
        }
        self.assertEqual(
            set(guest_inputs),
            {"KERNEL", "DEBUG_KERNEL", "ALPINE", "UBUNTU", "AZURELINUX"},
        )
        # The Alpine key also ends with the source identity of the Rust guest
        # binaries, whose every file is an input of the image too.
        self.assertIn(
            'echo "alpine=alpine-image-v2-${ALPINE_VERSION}-${ALPINE_INPUT_HASH}'
            '-${rust_source_identity}"',
            guest_action,
        )
        guest_binary_inputs = {
            path.relative_to(BuildConstants.REPO_ROOT).as_posix()
            for path in guest_binaries.guest_binary_source_files()
        }

        # The NVX microVM tests and the platform and package jobs take every
        # input of the
        # jobs that they run and of the jobs that build the artifacts that they
        # use: those jobs' workflows, the reusable workflows and actions that
        # they reach, the files that the cache keys there hash, the files of the
        # guest binaries' source identity, with which every guest image key
        # ends, the modules of the nvx.py commands that they run, with every
        # module that those import and every file that those read beside them,
        # and what every self-hosted job takes: the OpenVMM pin, the Rust pin
        # that validate-runner checks, the runner setup scripts, and the
        # attributes that check out their scripts on Windows.
        command_modules = _nvx_command_modules()

        def module_files(module: str) -> set[str]:
            source = (tools / f"{module}.py").read_text(encoding="utf-8")
            files = {f"scripts/nvx_tools/{module}.py"}
            for name in re.findall(r'Path\(__file__\)\.with_name\("([^"]+)"\)', source):
                data = tools / name
                self.assertTrue(data.exists(), data)
                files.add(
                    f"scripts/nvx_tools/{name}{'/example' if data.is_dir() else ''}"
                )
            return files

        closures: dict[str, set[str]] = {}

        def command_files(command: str) -> set[str]:
            files: set[str] = set()
            for module in command_modules[command]:
                if module not in closures:
                    closures[module] = set[str]().union(
                        *map(module_files, imported_modules(module))
                    )
                files |= closures[module]
            return files

        def job_inputs(
            *jobs: str, tests_only: frozenset[str] = frozenset()
        ) -> set[str]:
            configurations: list[str] = []
            inputs = {
                "scripts/nvx.py",
                "scripts/nvx_tools/__init__.py",
                ".github/workflows/ci.yml",
            }
            for job in jobs:
                definition = _workflow_job(workflow, job)
                configurations.append(definition)
                for reusable in re.findall(
                    r"uses: \./\.github/workflows/([a-z0-9-]+\.yml)", definition
                ):
                    inputs.add(f".github/workflows/{reusable}")
                    configurations.append(
                        (github / "workflows" / reusable).read_text(encoding="utf-8")
                    )
            # Actions whose effect on the job's outputs is none, such as the
            # CLI tests, contribute neither their files nor their commands.
            actions = set[str]().union(*map(local_actions, configurations))
            for name in actions - tests_only:
                inputs.add(f".github/actions/{name}/action.yml")
                configurations.append(
                    (github / "actions" / name / "action.yml").read_text(
                        encoding="utf-8"
                    )
                )
                if name == "checkout-openvmm":
                    inputs.add("openvmm")
                # Every self-hosted job validates its runner first.
                if name == "validate-runner":
                    inputs |= {
                        "rust-toolchain.toml",
                        "scripts/setup/setup-linux.sh",
                        ".gitattributes",
                    }
            commands: set[str] = set()
            for configuration in configurations:
                for expression in re.findall(r"hashFiles\(([^)]*)\)", configuration):
                    inputs |= {
                        path.replace("**", "example").replace("*", "example")
                        for path in re.findall(r"'([^']+)'", expression)
                        if not path.startswith("!")
                    }
                # A PowerShell wrapper passes its commands on as @args, and
                # every step that uses one repeats its commands on Linux.
                commands.update(
                    re.findall(
                        r"scripts[/\\]nvx\.py[ \t]+([a-z][a-z0-9-]*)", configuration
                    )
                )
            return inputs.union(*map(command_files, commands))

        # Every job that runs nvx or ships it takes the executable that the
        # nvx build jobs build from the nvx crate with the pinned Rust
        # release, and its provenance.
        nvx_inputs = job_inputs(*ci.REQUIRED_CI_NVX_BUILD_JOBS) | {
            "nvx/example",
            "rust-toolchain.toml",
        }
        for job in ci.REQUIRED_CI_NVX_BUILD_JOBS:
            with self.subTest(job=job):
                definition = _workflow_job(workflow, job)
                self.assertIn("rust-toolchain.toml", definition)
                self.assertIn("--manifest-path nvx/Cargo.toml", definition)
        all_guest_inputs = (
            set[str]().union(*guest_inputs.values()) | guest_binary_inputs
        )
        microvm_inputs = (
            job_inputs(
                *ci.REQUIRED_CI_MICROVM_TEST_JOBS,
                *ci.REQUIRED_CI_MICROVM_DEBUG_JOBS,
                *ci.REQUIRED_CI_MICROVM_DEBUG_PUSH_JOBS,
                ci.REQUIRED_CI_ARTIFACT_JOB,
                ci.REQUIRED_CI_DISTRO_ARTIFACT_JOB,
                ci.REQUIRED_CI_DEBUG_KERNEL_JOB,
                *ci.REQUIRED_CI_BUILD_JOBS,
            )
            | nvx_inputs
            | all_guest_inputs
        )
        # The platform jobs check their history's expected host in data/, the
        # package jobs name their packages with VERSION and ship LICENSE, and
        # the regression gate reads the platform jobs' results. Pushes alone
        # publish and persist them, after every change but documentation.
        run_benchmark = (github / "actions" / "run-benchmark" / "action.yml").read_text(
            encoding="utf-8"
        )
        self.assertIn("--history-dir data", run_benchmark)
        self.assertIn(
            "cat VERSION",
            (github / "actions" / "package-release" / "action.yml").read_text(
                encoding="utf-8"
            ),
        )
        self.assertIn(
            '("LICENSE", "README.md", "THIRD_PARTY_NOTICES.md")',
            (tools / "release.py").read_text(encoding="utf-8"),
        )
        benchmark_inputs = (
            job_inputs(
                *ci.REQUIRED_CI_PLATFORM_JOBS,
                *ci.REQUIRED_CI_PACKAGE_JOBS,
                "performance-gate",
                ci.REQUIRED_CI_ARTIFACT_JOB,
                ci.REQUIRED_CI_DISTRO_ARTIFACT_JOB,
                *ci.REQUIRED_CI_BUILD_JOBS,
            )
            | nvx_inputs
            | all_guest_inputs
            | {"data/example", "VERSION", "LICENSE"}
        )
        self.assertLessEqual(
            {
                "scripts/nvx_tools/microvm_tests.py",
                "scripts/nvx_tools/microvm_durations.py",
                "scripts/nvx_tools/microvm_test_scripts/example",
                "scripts/nvx_tools/microvm_shards.py",
                "scripts/nvx_tools/microvm_shards.json",
                "scripts/nvx_tools/doctor.py",
                "scripts/nvx_tools/host_time_probe.rs",
                "scripts/nvx_tools/benchmark_scripts/example",
                "scripts/nvx_tools/process_supervisor.py",
                "scripts/nvx_tools/release.py",
                ".github/actions/build-openvmm/action.yml",
                ".github/workflows/build-openvmm-binary.yml",
                ".github/workflows/run-nvx-microvm-tests.yml",
            },
            microvm_inputs,
        )
        self.assertLessEqual(
            {
                "scripts/nvx_tools/performance.py",
                "scripts/nvx_tools/benchmark_scripts/example",
                ".github/actions/gate-performance/action.yml",
                ".github/actions/package-release/action.yml",
                ".github/workflows/package-platform.yml",
                ".github/workflows/run-platform.yml",
            },
            benchmark_inputs,
        )
        for inputs in (microvm_inputs, benchmark_inputs, nvx_inputs):
            self.assertNotIn(".github/actions/validate-nvx/action.yml", inputs)
        self.assertNotIn("scripts/nvx_tools/performance.py", microvm_inputs)
        for path in (
            "scripts/nvx_tools/microvm_durations.py",
            "scripts/nvx_tools/microvm_shards.py",
            "scripts/nvx_tools/microvm_shards.json",
            "scripts/nvx_tools/microvm_tests.py",
            "scripts/nvx_tools/shard_plans.py",
        ):
            self.assertNotIn(path, benchmark_inputs)
        for inputs in (microvm_inputs, benchmark_inputs):
            self.assertNotIn("scripts/nvx_tools/nightly_ci.py", inputs)
            self.assertNotIn("scripts/nvx_tools/crate_release.py", inputs)
            self.assertNotIn("scripts/nvx_tools/merge_queue.py", inputs)
            self.assertNotIn("scripts/nvx_tools/performance_history.py", inputs)
            self.assertNotIn("scripts/nvx_tools/openvmm_ci.py", inputs)
        # The OpenVMM CI check reads the pin from the checkout's index, and
        # its command's modules read the public OpenVMM repository's runs.
        openvmm_ci_inputs = job_inputs(ci.REQUIRED_CI_OPENVMM_CI_JOB) | {"openvmm"}
        self.assertLessEqual(
            {
                "scripts/nvx_tools/openvmm_ci.py",
                "scripts/nvx_tools/nightly_ci.py",
                "scripts/nvx_tools/common.py",
            },
            openvmm_ci_inputs,
        )
        for pattern, inputs in (
            (ci.OPENVMM_CI_CHECK_INPUT_PATHS, openvmm_ci_inputs),
            (ci.MICROVM_TEST_INPUT_PATHS, microvm_inputs),
            (ci.BENCHMARK_INPUT_PATHS, benchmark_inputs),
        ):
            for path in sorted(inputs):
                with self.subTest(pattern=pattern.pattern, path=path):
                    self.assertIsNotNone(pattern.match(path))

    def test_only_guest_binary_inputs_rebuild_the_guest_images(self):
        # The guest images carry only the Rust guest binaries of nvx, so a
        # change to a file that their build reads rebuilds every guest image,
        # and no other nvx change does. The NVX microVM tests run the nvx
        # CLI, and every package ships it, so every nvx change runs them and
        # the platform and package jobs, and so the jobs that build their
        # artifacts, which restore unchanged guest images from the cache.
        root = BuildConstants.REPO_ROOT
        identity = {
            path.relative_to(root).as_posix()
            for path in guest_binaries.guest_binary_source_files()
        }
        crate: set[str] = set()
        for directory, names, files in os.walk(root / "nvx"):
            if Path(directory) == root / "nvx":
                names[:] = [name for name in names if name != "target"]
            crate.update(
                (Path(directory) / name).relative_to(root).as_posix() for name in files
            )
        self.assertLessEqual({"nvx/src/host/mod.rs", "nvx/src/lib.rs"}, crate)
        for path in sorted(crate | identity):
            with self.subTest(path=path):
                self.assertIsNotNone(ci.MICROVM_TEST_INPUT_PATHS.match(path))
                self.assertIsNotNone(ci.BENCHMARK_INPUT_PATHS.match(path))
                if path in crate:
                    self.assertIsNone(ci.OPENVMM_CI_CHECK_INPUT_PATHS.match(path))
                self.assertEqual(
                    GuestRustBuildConstants.SOURCE_PATTERN.fullmatch(path) is not None,
                    path in identity,
                )
        # A new module counts unless it belongs to the host side or the tests,
        # and a file beside an input doesn't.
        for path, selected in (
            ("nvx/src/added.rs", True),
            ("nvx/src/guest/added/mod.rs", True),
            ("nvx/.cargo/config.toml", True),
            ("nvx/src/host/added.rs", False),
            ("nvx/src/protocol/added/tests.rs", False),
            ("nvx/Cargo.toml.orig", False),
            ("nvx/src/bin/nvx-time.rs.orig", False),
        ):
            with self.subTest(path=path):
                self.assertIsNotNone(ci.MICROVM_TEST_INPUT_PATHS.match(path))
                self.assertIsNotNone(ci.BENCHMARK_INPUT_PATHS.match(path))
                self.assertEqual(
                    GuestRustBuildConstants.SOURCE_PATTERN.fullmatch(path) is not None,
                    selected,
                )

        # The guest image keys hash no nvx file and end with the identity.
        action = (
            root / ".github" / "actions" / "build-guest-artifacts" / "action.yml"
        ).read_text(encoding="utf-8")
        image_patterns = [
            re.compile(
                "".join(
                    ".*"
                    if part == "**"
                    else "[^/]*"
                    if part == "*"
                    else re.escape(part)
                    for part in re.split(r"(\*\*|\*)", pattern)
                )
            )
            for match in re.finditer(
                r"^\s+(ALPINE|UBUNTU|AZURELINUX)_INPUT_HASH: "
                r"\$\{\{ hashFiles\((.+)\) \}\}$",
                action,
                re.MULTILINE,
            )
            for pattern in re.findall(r"'([^']+)'", match.group(2))
        ]
        self.assertTrue(image_patterns)
        for path in sorted(crate):
            with self.subTest(hashed=path):
                self.assertFalse(
                    any(pattern.fullmatch(path) for pattern in image_patterns)
                )
        for key in ("alpine", "ubuntu", "ubuntu-distro", "azurelinux"):
            with self.subTest(key=key):
                line = next(
                    line.strip()
                    for line in action.splitlines()
                    if line.strip().startswith(f'echo "{key}=')
                )
                self.assertTrue(line.endswith('-${rust_source_identity}"'))

        host_side = (
            "nvx/src/host/cli/args.rs",
            "nvx/src/host/mod.rs",
            "nvx/src/testing/fake_openvmm.rs",
            "nvx/src/bin/nvx.rs",
            "nvx/src/bin/nvx-fake-openvmm.rs",
            "nvx/src/protocol/nvxs/tests/host.rs",
            "nvx/src/guest/managed_agent/tests/loopback.rs",
            "nvx/tests/guest_tools.rs",
        )
        guest_side = (
            "nvx/Cargo.toml",
            "nvx/Cargo.lock",
            "nvx/src/lib.rs",
            "nvx/src/protocol/nvxs/host.rs",
            "nvx/src/guest/time/checks.rs",
            "nvx/src/bin/nvx-managed-agent.rs",
        )
        with tempfile.TemporaryDirectory() as temporary:
            # A checkout that holds only the identity's files and the changed
            # ones has the identity of this one.
            checkout = Path(temporary)
            for path in (*identity, *host_side):
                destination = checkout / path
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(root / path, destination)
            original = guest_binaries.guest_binary_source_sha256(checkout)
            self.assertEqual(original, guest_binaries.guest_binary_source_sha256())
            for paths, guest in (
                *(((path,), False) for path in host_side),
                (host_side, False),
                *(((path,), True) for path in guest_side),
                (("nvx/src/host/mod.rs", "nvx/src/guest/mod.rs"), True),
            ):
                for event_name in ("pull_request", "push"):
                    with self.subTest(changed=paths, event_name=event_name):
                        changes = ci.classify_ci_changes(event_name, paths)
                        self.assertEqual(
                            changes,
                            ci.CiChanges(True, True, False, True, True),
                        )
                        expected = ci.required_ci_expected_results(
                            event_name, same_repository=True, changes=changes
                        )
                        for job in (
                            ci.REQUIRED_CI_ARTIFACT_JOB,
                            ci.REQUIRED_CI_DISTRO_ARTIFACT_JOB,
                            *ci.REQUIRED_CI_BUILD_JOBS,
                            *ci.REQUIRED_CI_MICROVM_TEST_JOBS,
                            *ci.REQUIRED_CI_PLATFORM_JOBS,
                            *ci.REQUIRED_CI_PACKAGE_JOBS,
                        ):
                            self.assertEqual(expected[job], "success", job)
                        self.assertEqual(
                            expected[ci.REQUIRED_CI_OPENVMM_CI_JOB], "skipped"
                        )
                with self.subTest(changed=paths):
                    contents = {path: (checkout / path).read_bytes() for path in paths}
                    for path, data in contents.items():
                        (checkout / path).write_bytes(data + b"\n// changed\n")
                    self.assertEqual(
                        guest_binaries.guest_binary_source_sha256(checkout) != original,
                        guest,
                    )
                    for path, data in contents.items():
                        (checkout / path).write_bytes(data)

    def test_ci_change_summary_explains_each_decision(self):
        changed_files = [
            "scripts/nvx_tools/microvm_tests.py",
            "guest/common/init",
            "guest/common/README.md",
            "guest/common/nvx-hostmount",
            "guest/common/nvx-snapshot",
            "guest/common/nvx-identity-probe",
        ]
        changes = ci.classify_ci_changes("pull_request", changed_files)
        summary = ci.describe_ci_changes("pull_request", changed_files, changes)
        self.assertEqual(
            re.findall(r"^### (.+): (?:run|skip)$", summary, re.MULTILINE),
            [
                "Guest artifacts",
                "OpenVMM binaries",
                "OpenVMM CI check",
                "NVX microVM tests",
                "Platform benchmarks and packages",
            ],
        )
        self.assertIn(
            "### Guest artifacts: run\nJobs that use them run: the NVX microVM "
            "tests and the platform benchmarks and packages.\n",
            summary,
        )
        self.assertIn(
            "### OpenVMM binaries: run\nJobs that use them run: the NVX microVM "
            "tests and the platform benchmarks and packages.\n",
            summary,
        )
        self.assertIn("### OpenVMM CI check: skip\nNo input changed.\n", summary)
        self.assertIn(
            "### NVX microVM tests: run\nInputs changed: "
            "`scripts/nvx_tools/microvm_tests.py`, `guest/common/init`, "
            "`guest/common/nvx-hostmount`, and 2 more.\n",
            summary,
        )
        pin = ci.describe_ci_changes(
            "pull_request",
            ["openvmm"],
            ci.classify_ci_changes("pull_request", ["openvmm"]),
        )
        self.assertIn("### OpenVMM CI check: run\nInputs changed: `openvmm`.\n", pin)
        push = ci.describe_ci_changes(
            "push", changed_files, ci.classify_ci_changes("push", changed_files)
        )
        self.assertEqual(push, summary)

        def describe(event_name: str, files: list[str]) -> str:
            return ci.describe_ci_changes(
                event_name, files, ci.classify_ci_changes(event_name, files)
            )

        tests_only = describe("pull_request", ["scripts/test_nvx_ci_changes.py"])
        self.assertEqual(
            describe("merge_group", ["scripts/test_nvx_ci_changes.py"]), tests_only
        )
        self.assertIn(
            "### Guest artifacts: skip\nNo job that uses them runs.\n", tests_only
        )
        self.assertIn(
            "### Platform benchmarks and packages: skip\nNo input changed.\n",
            tests_only,
        )
        push = describe("push", ["scripts/test_nvx_ci_changes.py"])
        self.assertIn(
            "### OpenVMM binaries: run\nJobs that use them run: the platform "
            "benchmarks and packages.\n",
            push,
        )
        self.assertIn(
            "### Platform benchmarks and packages: run\nA push runs the platform "
            "and package jobs for every change but documentation, so that a "
            "`dev` push publishes its development "
            "release and records its performance results.\n",
            push,
        )
        self.assertIn("### NVX microVM tests: skip\nNo input changed.\n", push)
        documentation = describe("pull_request", ["doc/ci.md"])
        self.assertEqual(describe("push", ["doc/ci.md"]), documentation)
        self.assertIn(
            "### Guest artifacts: skip\nNo job that uses them runs.\n", documentation
        )
        self.assertIn(
            "### OpenVMM CI check: skip\nOnly documentation files changed.\n",
            documentation,
        )
        self.assertIn(
            "### Platform benchmarks and packages: skip\n"
            "Only documentation files changed.\n",
            documentation,
        )
        empty = describe("pull_request", [])
        self.assertIn("### NVX microVM tests: skip\nNo file changed.\n", empty)
        self.assertIn(
            "### Platform benchmarks and packages: run\nNo file changed, so the "
            "platform and package jobs run.\n",
            empty,
        )

    def test_classify_ci_changes_command_prints_every_output(self):
        with tempfile.TemporaryDirectory() as temporary:
            changed_files = Path(temporary) / "changed-files"
            changed_files.write_text(
                "scripts/nvx_tools/microvm_tests.py\n", encoding="utf-8"
            )
            summary = Path(temporary) / "summary.md"
            summary.write_text("before\n", encoding="utf-8")
            args = nvx.parse_args(
                [
                    "classify-ci-changes",
                    "--event-name",
                    "pull_request",
                    "--changed-files",
                    os.fspath(changed_files),
                    "--summary",
                    os.fspath(summary),
                ]
            )
            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                args.handler(args)
            self.assertEqual(
                stdout.getvalue().splitlines(),
                [
                    "run-guest-artifacts=true",
                    "run-openvmm-binaries=true",
                    "run-openvmm-ci-check=false",
                    "run-microvm-tests=true",
                    "run-benchmarks=false",
                ],
            )
            self.assertEqual(
                [line.split("=", 1)[0] for line in stdout.getvalue().splitlines()],
                list(ci.CI_CHANGE_OUTPUTS),
            )
            text = summary.read_text(encoding="utf-8")
            self.assertTrue(text.startswith("before\n### "))
            self.assertIn("### NVX microVM tests: run\n", text)
            self.assertIn("### Platform benchmarks and packages: skip\n", text)

    def test_classify_ci_changes_command_reads_null_delimited_paths(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            changed_files = root / "changed-files"
            changed_files.write_bytes(
                "doc/notes.md\0kernel/patches/é\r\n.patch\0".encode()
            )
            args = nvx.parse_args(
                [
                    "classify-ci-changes",
                    "--event-name",
                    "pull_request",
                    "--changed-files",
                    os.fspath(changed_files),
                    "--null",
                    "--summary",
                    os.fspath(root / "summary"),
                ]
            )
            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                args.handler(args)
            self.assertEqual(
                stdout.getvalue().splitlines(),
                [
                    "run-guest-artifacts=true",
                    "run-openvmm-binaries=true",
                    "run-openvmm-ci-check=false",
                    "run-microvm-tests=true",
                    "run-benchmarks=true",
                ],
            )
            summary = (root / "summary").read_bytes().decode("utf-8")
            self.assertIn("kernel/patches/é\r\n.patch", summary)

    @unittest.skipUnless(os.name == "posix", "requires bash and POSIX filenames")
    def test_ci_change_detector_classifies_real_git_paths(self):
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        step = _workflow_step(workflow, "openvmm-changes", "Detect relevant changes")
        lines = step.splitlines()
        start = lines.index("        run: |") + 1
        script = "\n".join(line[10:] for line in lines[start:])
        classifier = BuildConstants.REPO_ROOT / "scripts" / "nvx.py"
        shim = (
            f"python3() {{ {shlex.quote(sys.executable)} "
            f'{shlex.quote(os.fspath(classifier))} "${{@:2}}"; }}\n'
        )
        cases = (
            ("rename", "doc/input.patch", True),
            ("delete", None, True),
            ("unicode", "kernel/patches/é.patch", True),
            ("newline", "kernel/patches/line\nbreak.patch", True),
            ("documentation", "doc/notes.md", False),
        )
        for name, destination, test_input in cases:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)

                def git(*arguments: str, directory: Path = root) -> str:
                    result = subprocess.run(
                        ["git", *arguments],
                        cwd=directory,
                        capture_output=True,
                        text=True,
                        check=True,
                    )
                    return result.stdout.strip()

                git("init", "--quiet")
                git("config", "user.name", "Reproduction")
                git("config", "user.email", "repro@example.invalid")
                git("config", "commit.gpgsign", "false")
                source = root / "kernel" / "patches" / "input.patch"
                source.parent.mkdir(parents=True)
                source.write_text("suite input\n", encoding="utf-8")
                git("add", ".")
                git("commit", "--quiet", "-m", "baseline")
                base = git("rev-parse", "HEAD")
                if name == "delete":
                    source.unlink()
                else:
                    assert destination is not None
                    target = root / destination
                    target.parent.mkdir(parents=True, exist_ok=True)
                    if name == "rename":
                        source.rename(target)
                    else:
                        target.write_text("new input\n", encoding="utf-8")
                git("add", "--all")
                git("commit", "--quiet", "-m", "changed paths")
                for event in ci.CI_CLASSIFIED_EVENTS:
                    with self.subTest(event=event):
                        output = root / f"output-{event}"
                        environment = os.environ.copy()
                        environment.update(
                            EVENT_NAME=event,
                            BASE_SHA=base,
                            HEAD_SHA=git("rev-parse", "HEAD"),
                            GITHUB_OUTPUT=os.fspath(output),
                            GITHUB_STEP_SUMMARY=os.fspath(root / "summary"),
                            RUNNER_TEMP=temporary,
                        )
                        result = subprocess.run(
                            ["bash", "-c", shim + script],
                            cwd=root,
                            env=environment,
                            capture_output=True,
                            text=True,
                            check=False,
                        )
                        self.assertEqual(result.returncode, 0, result.stderr)
                        actual = dict(
                            line.split("=", 1)
                            for line in output.read_text(encoding="utf-8").splitlines()
                        )
                        # A kernel patch is an input of every suite but the
                        # OpenVMM CI check, and documentation of none.
                        expected = {
                            output: str(
                                test_input and output != "run-openvmm-ci-check"
                            ).lower()
                            for output in ci.CI_CHANGE_OUTPUTS
                        }
                        self.assertEqual(actual, expected)

    @unittest.skipUnless(os.name == "posix", "requires bash")
    def test_ci_change_detector_runs_the_full_matrix_unless_classified(self):
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        step = _workflow_step(workflow, "openvmm-changes", "Detect relevant changes")
        lines = step.splitlines()
        start = lines.index("        run: |") + 1
        script = "\n".join(line[10:] for line in lines[start:])
        stub = """
git() {
    case "$1" in
    cat-file) return "${GIT_CAT_FILE_STATUS}" ;;
    diff)
        printf '%b' "${CHANGED_FILES}"
        return "${GIT_DIFF_STATUS}"
        ;;
    esac
    echo "unexpected git command: $*" >&2
    return 1
}
python3() {
    if [[ -n "${CLASSIFIER:-}" ]]; then
        "${CLASSIFIER}" "$@"
        return
    fi
    printf '%b' "${CLASSIFICATION}"
    return "${CLASSIFIER_STATUS}"
}
"""
        # The classification of a change only to the microVM tests.
        classified = {
            "run-guest-artifacts": "true",
            "run-openvmm-binaries": "true",
            "run-openvmm-ci-check": "false",
            "run-microvm-tests": "true",
            "run-benchmarks": "false",
        }
        self.assertEqual(list(classified), list(ci.CI_CHANGE_OUTPUTS))
        complete = "".join(
            f"{output}={value}\\n" for output, value in classified.items()
        )
        everything = dict.fromkeys(ci.CI_CHANGE_OUTPUTS, "true")
        cases = (
            (
                "schedule",
                {"EVENT_NAME": "schedule", "GIT_CAT_FILE_STATUS": "1"},
                everything,
            ),
            (
                "workflow_dispatch",
                {"EVENT_NAME": "workflow_dispatch", "GIT_CAT_FILE_STATUS": "1"},
                everything,
            ),
            ("missing base", {"BASE_SHA": ""}, everything),
            ("zero base", {"BASE_SHA": "0" * 40}, everything),
            ("missing commit", {"GIT_CAT_FILE_STATUS": "1"}, everything),
            ("failed diff", {"GIT_DIFF_STATUS": "128"}, everything),
            ("failed classifier", {"CLASSIFIER_STATUS": "1"}, everything),
            # Every output must appear exactly once.
            *(
                (
                    f"missing {output}",
                    {"CLASSIFICATION": complete.replace(f"{output}={value}\\n", "")},
                    everything,
                )
                for output, value in classified.items()
            ),
            *(
                (
                    f"duplicate {output}",
                    {
                        "CLASSIFICATION": complete
                        + f"{output}={'false' if value == 'true' else 'true'}\\n"
                    },
                    everything,
                )
                for output, value in classified.items()
            ),
            (
                "malformed output",
                {"CLASSIFICATION": complete.replace("=true", "=yes", 1)},
                everything,
            ),
            (
                "classified",
                {"CLASSIFICATION": "notice: ignored\\n" + complete},
                classified,
            ),
            (
                "real classifier",
                {
                    "CLASSIFIER": sys.executable,
                    "CHANGED_FILES": "scripts/nvx_tools/microvm_tests.py\\0",
                },
                classified,
            ),
        )
        for name, overrides, expected in cases:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                environment = os.environ.copy()
                environment.update(
                    {
                        "EVENT_NAME": "pull_request",
                        "BASE_SHA": "1" * 40,
                        "HEAD_SHA": "2" * 40,
                        "GITHUB_OUTPUT": os.fspath(root / "output"),
                        "GITHUB_STEP_SUMMARY": os.fspath(root / "summary"),
                        "RUNNER_TEMP": temporary,
                        "GIT_CAT_FILE_STATUS": "0",
                        "GIT_DIFF_STATUS": "0",
                        "CHANGED_FILES": "openvmm\\0",
                        "CLASSIFICATION": complete,
                        "CLASSIFIER_STATUS": "0",
                    }
                )
                environment.update(overrides)
                result = subprocess.run(
                    ["bash", "-c", stub + script],
                    cwd=BuildConstants.REPO_ROOT,
                    env=environment,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                output = (root / "output").read_text(encoding="utf-8").splitlines()
                self.assertEqual(len(output), len(expected), output)
                self.assertEqual(dict(line.split("=", 1) for line in output), expected)
                summary = (root / "summary").read_text(encoding="utf-8")
                if expected is everything:
                    self.assertIn("### Full matrix: run\n", summary)
                    if name in ("schedule", "workflow_dispatch"):
                        self.assertIn(
                            f"The {name} event runs the full matrix without "
                            "change classification.",
                            summary,
                        )
                else:
                    self.assertNotIn("Full matrix", summary)


if __name__ == "__main__":
    unittest.main()
