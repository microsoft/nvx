#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import json
import os
import re
import sys
import unittest
from collections.abc import Mapping
from pathlib import Path, PurePosixPath
from typing import Any
from unittest.mock import patch

import yaml

sys.path.insert(0, str(Path(__file__).parent))
from nvx_tools import (  # noqa: E402
    ci,
    guest_artifact_reuse,
    guests,
    nvx_cli,
    release,
)
from nvx_tools.build_constants import (  # noqa: E402
    AlpineBuildConstants,
    AzureLinuxBuildConstants,
    BuildConstants,
    DockerBuildConstants,
    InitramfsBuildConstants,
    KernelBuildConstants,
    ReleaseBuildConstants,
    UbuntuBuildConstants,
)
from nvx_tools.microvm_tests import (  # noqa: E402
    PUBLIC_SANDBOX_SCENARIOS,
)
from nvx_tools_testing import REUSE_JOBS as _REUSE_JOBS
from nvx_tools_testing import (
    composite_action_step as _composite_action_step,
)
from nvx_tools_testing import composite_action_steps as _composite_action_steps
from nvx_tools_testing import (
    expression_conjuncts as _expression_conjuncts,
)
from nvx_tools_testing import guest_uploads as _guest_uploads
from nvx_tools_testing import matrix_legs as _matrix_legs
from nvx_tools_testing import (
    outer_parentheses_enclose as _outer_parentheses_enclose,
)
from nvx_tools_testing import workflow_job as _workflow_job
from nvx_tools_testing import workflow_step as _workflow_step
from nvx_tools_testing import yaml_field as _yaml_field
from nvx_tools_testing import (
    yaml_scalar as _yaml_scalar,
)


class CiConfigurationTests(unittest.TestCase):
    def test_ci_jobs_download_exactly_the_guest_artifacts_that_they_read(self):
        # Each guest artifact component is its own workflow artifact. A job
        # that reads any file of a component must download that component and
        # wait for the job that uploads it, so no job lacks an artifact that it
        # boots, and a job downloads and waits for nothing else.
        github = BuildConstants.REPO_ROOT / ".github"

        def load(name: str) -> Any:
            return yaml.safe_load(
                (github / "workflows" / name).read_text(encoding="utf-8")
            )

        jobs: dict[str, dict[str, Any]] = load("ci.yml")["jobs"]
        # ARM has one namespaced handoff, checked by test_arm_ci; retain the
        # original independent x86 component/consumer equality below.
        arm_jobs = {
            "artifacts-arm64",
            "build-nvx-windows-arm64",
            "nvx-cli-windows-arm64",
            "build-openvmm-windows-arm64",
            "nvx-microvm-tests-whp-arm64",
            "nvx-microvm-debug-whp-arm64",
            "package-whp-arm64",
        }
        self.assertTrue(arm_jobs <= jobs.keys())
        jobs = {name: job for name, job in jobs.items() if name not in arm_jobs}
        scratch = UbuntuBuildConstants.SCRATCH_TEMPLATE_NAME
        components = {
            "guest-kernel": {
                KernelBuildConstants.BINARY_NAME,
                KernelBuildConstants.CONFIG_NAME,
                KernelBuildConstants.PROVENANCE_NAME,
            },
            "guest-alpine": {
                AlpineBuildConstants.INITRAMFS_NAME,
                AlpineBuildConstants.PACKAGE_MANIFEST_NAME,
                InitramfsBuildConstants.PROVENANCE_NAME,
            },
            "guest-ubuntu": {
                UbuntuBuildConstants.INITRAMFS_NAME,
                UbuntuBuildConstants.PACKAGE_MANIFEST_NAME,
            },
            # The sandbox scratch template is cached with the distro layer.
            "guest-ubuntu-distro": {
                UbuntuBuildConstants.DISTRO_NAME,
                UbuntuBuildConstants.DISTRO_MANIFEST_NAME,
                scratch,
            },
            "guest-azurelinux": {
                AzureLinuxBuildConstants.INITRAMFS_NAME,
                AzureLinuxBuildConstants.PACKAGE_MANIFEST_NAME,
            },
            "guest-debug-kernel": set(DockerBuildConstants.DEBUG_KERNEL_ARTIFACT_NAMES),
        }
        guest_files = set[str]().union(*components.values())
        # Every file that the guest builds produce is handed over.
        self.assertEqual(
            guest_files,
            {
                *DockerBuildConstants.ALL_GUEST_ARTIFACT_NAMES,
                *DockerBuildConstants.DEBUG_KERNEL_ARTIFACT_NAMES,
            },
        )

        producers: dict[str, str] = {}
        for job_name, job in jobs.items():
            for step in job.get("steps", []):
                arguments = step.get("with", {})
                if not str(step.get("uses", "")).startswith(
                    "actions/upload-artifact@"
                ) or not str(arguments.get("name")).startswith("guest-"):
                    continue
                name = arguments["name"]
                with self.subTest(upload=name):
                    self.assertNotIn(name, producers)
                    producers[name] = job_name
                    paths = str(arguments["path"]).split()
                    self.assertTrue(all(path.startswith("build/") for path in paths))
                    self.assertEqual(
                        {PurePosixPath(path).name for path in paths}, components[name]
                    )
                    self.assertEqual(arguments["if-no-files-found"], "error")
        self.assertEqual(set(producers), set(components))
        # Each guest artifact job builds exactly the components that it
        # uploads, and no component builds in two jobs.
        uploads = {
            "kernel": {"guest-kernel"},
            "alpine": {"guest-alpine"},
            "ubuntu": {"guest-ubuntu", "guest-ubuntu-distro"},
            "azurelinux": {"guest-azurelinux"},
            "debug-kernel": {"guest-debug-kernel"},
        }
        built: dict[str, str] = {}
        for job_name, job in jobs.items():
            for step in job.get("steps", []):
                if step.get("uses") != "./.github/actions/build-guest-artifacts":
                    continue
                selected = str(step.get("with", {}).get("components", "")).split()
                with self.subTest(producer=job_name):
                    self.assertTrue(selected)
                    for component in selected:
                        self.assertIn(component, uploads)
                        self.assertNotIn(component, built)
                        built[component] = job_name
                    self.assertEqual(
                        {
                            name
                            for name, producer in producers.items()
                            if producer == job_name
                        },
                        set[str]().union(*(uploads[name] for name in selected)),
                    )
        self.assertEqual(set(built), set(uploads))

        kernel_alpine = {
            KernelBuildConstants.BINARY_NAME,
            AlpineBuildConstants.INITRAMFS_NAME,
        }
        # The public sandbox scenarios run workloads from the Ubuntu layer
        # (managed_exec_tests.load_workload_artifacts).
        workload = {
            UbuntuBuildConstants.DISTRO_NAME,
            UbuntuBuildConstants.DISTRO_MANIFEST_NAME,
            scratch,
        }
        release_files = {
            *ReleaseBuildConstants.GUEST_ARTIFACT_NAMES,
            KernelBuildConstants.PROVENANCE_NAME,
            InitramfsBuildConstants.PROVENANCE_NAME,
        }
        actions = {
            "./.github/actions/checkout-openvmm": set[str](),
            "./.github/actions/setup-curl": set[str](),
            "./.github/actions/sccache": set[str](),
            # The doctor's preflight (H3) and guest warp probe (H6) boot its
            # default kernel and initramfs.
            "./.github/actions/validate-runner": kernel_alpine,
            "./.github/actions/run-benchmark": kernel_alpine,
            "./.github/actions/package-release": release_files,
        }
        # nvx.py commands, which boot the kernel and the Alpine initramfs
        # unless test-microvm selects another guest or the debug kernel.
        commands = {
            "setup-cross-os-cache": set[str](),
            "verify": set[str](),
            "test-openvmm": kernel_alpine,
            # A sandbox boots the Alpine control initramfs under its layers.
            "sandbox": kernel_alpine,
        }

        def reads(step: dict[str, Any], context: Mapping[str, object]) -> set[str]:
            uses = str(step.get("uses", ""))
            if uses.startswith("./"):
                self.assertIn(uses, actions)
                if (
                    uses == "./.github/actions/validate-runner"
                    and step.get("with", {}).get("verify-openvmm") != "true"
                ):
                    return set()
                return actions[uses]
            if uses:
                self.assertTrue(uses.startswith("actions/"), uses)
                return set()
            script = str(step["run"])
            files = {
                name
                for name in re.findall(r"\bbuild[/\\]([\w.-]+)", script)
                if name in guest_files
            }
            for command in re.findall(
                r"(?:nvx\.py|nvx[/\\]target[/\\]release[/\\]nvx(?:\.exe)?"
                r"|Invoke-Nvx)\s+([a-z][a-z-]*)",
                script,
            ):
                if command == "test-microvm":
                    guest = re.search(r"--guest (\S+)", script)
                    descriptor = guests.guest_descriptor(
                        guest.group(1) if guest else "alpine"
                    )
                    files.add(descriptor.initramfs_name)
                    if "inputs.debug-kernel && '--debug-kernel'" in script:
                        debug = context["inputs.debug-kernel"] is True
                    else:
                        debug = "--debug-kernel" in script
                    files |= (
                        {
                            KernelBuildConstants.DEBUG_BINARY_NAME,
                            KernelBuildConstants.DEBUG_CONFIG_NAME,
                        }
                        if debug
                        else {KernelBuildConstants.BINARY_NAME}
                    )
                    scenarios = set(re.findall(r"--scenario (\S+)", script))
                    if "inputs.shard && format('--shard" in script:
                        sharded = bool(context["inputs.shard"])
                    else:
                        sharded = "--shard" in script
                    # A default run of a guest that controls sandboxes runs
                    # the public sandbox scenarios too, but no shard does.
                    default_run = not (scenarios or debug or sharded)
                    if scenarios & PUBLIC_SANDBOX_SCENARIOS or (
                        default_run and descriptor.sandbox_control
                    ):
                        files |= workload
                else:
                    self.assertIn(command, commands)
                    files |= commands[command]
            return files

        def holds(condition: object, context: Mapping[str, object]) -> bool:
            # The conjunctions of atoms that the steps that read or download
            # guest artifacts use; anything else fails the test.
            for term in _expression_conjuncts(str(condition or "true")):
                if term == "true":
                    continue
                match = re.fullmatch(
                    r"(!?)\s*([\w.-]+)(?:\s*(==|!=)\s*'([^']*)')?", term
                )
                self.assertIsNotNone(match, term)
                assert match is not None
                negated, name, operator, literal = match.groups()
                value = context[name]
                result = (
                    bool(value)
                    if operator is None
                    else (str(value) == literal) == (operator == "==")
                )
                if result == bool(negated):
                    return False
            return True

        def consume(
            steps: list[dict[str, Any]], context: Mapping[str, object]
        ) -> tuple[set[str], set[str]] | None:
            # The guest artifacts that a job downloads and the guest files that
            # its steps read, or None if it downloads none; such a job reads
            # none from its build directory either.
            downloads: set[str] = set()
            for step in steps:
                arguments = step.get("with", {})
                if str(step.get("uses", "")).startswith(
                    "actions/download-artifact@"
                ) and str(arguments.get("name", arguments.get("pattern"))).startswith(
                    "guest-"
                ):
                    if not holds(step.get("if"), context):
                        continue
                    self.assertNotIn("pattern", arguments)
                    self.assertEqual(arguments["path"], "build")
                    downloads.add(arguments["name"])
            if not downloads:
                return None
            read: set[str] = set()
            for step in steps:
                if str(step.get("uses", "")).startswith("actions/download-artifact@"):
                    continue
                files = reads(step, context)
                if files and holds(step.get("if"), context):
                    read |= files
            return downloads, read

        consumers: set[str] = set()
        for job_name, job in jobs.items():
            callee = str(job.get("uses", ""))
            if callee.startswith("./.github/workflows/"):
                workflow = load(callee.removeprefix("./.github/workflows/"))
                triggers = workflow.get(True, workflow.get("on"))
                defaults = {
                    name: definition.get("default")
                    for name, definition in triggers["workflow_call"]["inputs"].items()
                }
                # Each leg of a matrix, such as each shard of a default
                # microVM suite, with the inputs that it passes.
                contexts: list[dict[str, object]] = []
                for leg in _matrix_legs(job):
                    inputs = {**defaults, **leg}
                    contexts.append(
                        {
                            "runner.os": (
                                "Windows"
                                if "windows" in json.loads(inputs["runner"])
                                else "Linux"
                            ),
                            **{
                                f"inputs.{name}": value
                                for name, value in inputs.items()
                            },
                        }
                    )
                steps = [
                    step
                    for definition in workflow["jobs"].values()
                    for step in definition["steps"]
                ]
            else:
                legs = job.get("strategy", {}).get("matrix", {}).get("include", [{}])
                contexts = [
                    {
                        "runner.os": (
                            "Windows"
                            if "windows" in json.loads(leg.get("runner", "[]"))
                            else "Linux"
                        ),
                        **{f"matrix.{name}": value for name, value in leg.items()},
                    }
                    for leg in legs
                ]
                steps = job.get("steps", [])
            for context in contexts:
                downloads = consume(steps, context)
                if downloads is None:
                    continue
                consumers.add(job_name)
                downloaded, read = downloads
                expected = {name for name, files in components.items() if files & read}
                with self.subTest(job=job_name, context=context):
                    self.assertEqual(downloaded, expected)
                    needs = job.get("needs", [])
                    needs = [needs] if isinstance(needs, str) else needs
                    self.assertEqual(
                        set(needs) & set(producers.values()),
                        {producers[name] for name in expected},
                    )
                    for producer in {producers[name] for name in expected}:
                        self.assertIn(
                            f"needs.{producer}.result == 'success'",
                            _expression_conjuncts(str(job["if"])),
                        )
        self.assertEqual(
            consumers,
            {
                *ci.REQUIRED_CI_MICROVM_TEST_JOBS,
                *ci.REQUIRED_CI_MICROVM_DEBUG_JOBS,
                *ci.REQUIRED_CI_MICROVM_DEBUG_PUSH_JOBS,
                *ci.REQUIRED_CI_PLATFORM_JOBS,
                *ci.REQUIRED_CI_PACKAGE_JOBS,
            },
        )
        # The microVM workflow's own default, an unsharded default run, which
        # no job of ci.yml selects, runs the public sandbox scenarios too, so
        # it downloads the Ubuntu distro layer that they read.
        microvm = load("run-nvx-microvm-tests.yml")
        microvm_inputs = microvm.get(True, microvm.get("on"))["workflow_call"]["inputs"]
        microvm_steps = [
            step
            for definition in microvm["jobs"].values()
            for step in definition["steps"]
        ]
        for system, backend in (("Linux", "kvm"), ("Windows", "whp")):
            context: dict[str, object] = {
                "runner.os": system,
                **{
                    f"inputs.{name}": definition.get("default", name)
                    for name, definition in microvm_inputs.items()
                },
                "inputs.backend": backend,
            }
            with self.subTest(unsharded=system):
                self.assertEqual(context["inputs.shard"], 0)
                result = consume(microvm_steps, context)
                assert result is not None
                downloaded, read = result
                self.assertEqual(
                    downloaded,
                    {name for name, files in components.items() if files & read},
                )
                self.assertIn("guest-ubuntu-distro", downloaded)

        # test-openvmm boots the kernel and the Alpine initramfs.
        requested: list[str] = []

        class Stop(Exception):
            pass

        def artifact(name: str) -> Path:
            requested.append(name)
            return Path(name)

        def present(path: Path, _description: str) -> Path:
            return path

        with (
            patch.object(ci, "validate_openvmm_test_backend"),
            patch.object(ci, "require_file", side_effect=present),
            patch.object(ci, "require_tool", return_value="tool"),
            patch.object(ci, "artifact_path", side_effect=artifact),
            patch.object(ci, "_prepare_openvmm_test_environment", side_effect=Stop),
            self.assertRaises(Stop),
        ):
            ci.run_openvmm_tests("kvm")
        self.assertEqual(set(requested), commands["test-openvmm"])

    def test_guest_cache_keys_hash_the_docker_build_context_filter(self):
        # Docker excludes files by .dockerignore before COPY, so a change to that
        # file changes the guest build even when no other input changes.
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "build-guest-artifacts"
            / "action.yml"
        )
        expressions = re.findall(
            r"hashFiles\(([^)]*)\)", action.read_text(encoding="utf-8")
        )
        hashed = [
            expression
            for expression in expressions
            if "docker/Dockerfile" in expression
        ]
        self.assertTrue(hashed)
        for expression in hashed:
            with self.subTest(expression=expression[:60]):
                self.assertIn("'.dockerignore'", expression)

    def test_ci_shares_openvmm_inputs_and_binary_artifacts(self):
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        build_workflow = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "workflows"
            / "build-openvmm-binary.yml"
        ).read_text(encoding="utf-8")
        microvm_workflow = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "workflows"
            / "run-nvx-microvm-tests.yml"
        ).read_text(encoding="utf-8")
        platform_workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "run-platform.yml"
        ).read_text(encoding="utf-8")
        package_workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "package-platform.yml"
        ).read_text(encoding="utf-8")
        build_action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "build-openvmm"
            / "action.yml"
        ).read_text(encoding="utf-8")

        # The binary builds cache the downloads of flowey, which only they run,
        # and the Cargo registry. A dev push whose build missed the binary
        # cache saves both, under the keys and paths that the builds restore,
        # since no other job builds OpenVMM.
        self.assertIn(
            "openvmm/flowey-persist/flowey_lib_common__download_gh_release",
            build_action,
        )
        self.assertIn("openvmm/flowey-persist/flowey_lib_common__cache", build_action)
        self.assertIn(
            "openvmm-inputs-v1-${{ runner.os }}-${{ runner.arch }}-", build_action
        )
        self.assertNotIn("flowey-persist", workflow)
        for system in ("Linux", "Windows"):
            for name, restore_id in (
                ("OpenVMM inputs", f"restore-openvmm-inputs-{system.lower()}"),
                ("shared Cargo cache", f"restore-cargo-{system.lower()}"),
            ):
                with self.subTest(system=system, cache=name):
                    restore = _composite_action_step(
                        build_action, f"Restore {name} on {system}"
                    )
                    save = _composite_action_step(
                        build_action, f"Save {name} on {system}"
                    )
                    self.assertEqual(_yaml_field(restore, "id"), [restore_id])
                    for field in ("key", "path"):
                        self.assertEqual(
                            _yaml_field(save, field), _yaml_field(restore, field)
                        )
                    self.assertEqual(
                        _expression_conjuncts(_yaml_scalar(save, "if")),
                        [
                            "success()",
                            "github.event_name == 'push'",
                            "github.ref == 'refs/heads/dev'",
                            f"runner.os {'!=' if system == 'Linux' else '=='} "
                            "'Windows'",
                            f"steps.restore-openvmm-binary-{system.lower()}.outputs."
                            "cache-hit != 'true'",
                            f"steps.{restore_id}.outputs.cache-hit != 'true'",
                        ],
                    )
        producers = {
            "build-openvmm-linux-gnu": (
                "kvm",
                "openvmm-linux-gnu",
            ),
            "build-openvmm-linux-musl": (
                "mshv",
                "openvmm-linux-musl",
            ),
            "build-openvmm-windows-msvc": (
                "whp",
                "openvmm-windows-msvc",
            ),
        }
        self.assertEqual(
            workflow.count("uses: ./.github/workflows/build-openvmm-binary.yml"),
            len(producers) + 1,
        )
        for job_name, (backend, artifact) in producers.items():
            with self.subTest(producer=job_name):
                job = _workflow_job(workflow, job_name)
                self.assertIn(f"backend: {backend}", job)
                self.assertIn(f"artifact: {artifact}", job)
                self.assertNotIn("target:", job)
                self.assertNotIn("build-mode:", job)
                self.assertNotIn("strategy:", job)
                self.assertNotIn("architecture:", job)

        arm_producer = "build-openvmm-windows-arm64"
        arm_job = _workflow_job(workflow, arm_producer)
        self.assertIn("architecture: aarch64", arm_job)
        self.assertIn("backend: whp", arm_job)
        self.assertIn("artifact: openvmm-windows-arm64", arm_job)
        self.assertIn('"ARM64"', arm_job)
        self.assertIn("artifacts-arm64", arm_job)
        arm_microvm = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "run-arm64-whp.yml"
        ).read_text(encoding="utf-8")
        for job_name in ("nvx-microvm-tests-whp-arm64", "nvx-microvm-debug-whp-arm64"):
            arm_consumer = _workflow_job(workflow, job_name)
            self.assertIn(arm_producer, arm_consumer)
            self.assertIn("build-nvx-windows-arm64", arm_consumer)
            self.assertIn("uses: ./.github/workflows/run-arm64-whp.yml", arm_consumer)
            for x86_producer in producers:
                self.assertNotIn(x86_producer, arm_consumer)
        for suffix in ("executable", "provenance"):
            self.assertIn(f"name: openvmm-windows-arm64-{suffix}", arm_microvm)
        arm_package = _workflow_job(workflow, "package-whp-arm64")
        self.assertIn(arm_producer, arm_package)
        self.assertIn("openvmm-artifact: openvmm-windows-arm64", arm_package)

        consumers = {
            "nvx-microvm-tests-kvm": (
                "build-openvmm-linux-gnu",
                "openvmm-linux-gnu",
                "run-nvx-microvm-tests.yml",
            ),
            "nvx-microvm-tests-mshv": (
                "build-openvmm-linux-gnu",
                "openvmm-linux-gnu",
                "run-nvx-microvm-tests.yml",
            ),
            "nvx-microvm-tests-whp": (
                "build-openvmm-windows-msvc",
                "openvmm-windows-msvc",
                "run-nvx-microvm-tests.yml",
            ),
            "nvx-microvm-guests-kvm": (
                "build-openvmm-linux-gnu",
                "openvmm-linux-gnu",
                "run-nvx-microvm-tests.yml",
            ),
            "nvx-microvm-guests-mshv": (
                "build-openvmm-linux-gnu",
                "openvmm-linux-gnu",
                "run-nvx-microvm-tests.yml",
            ),
            "nvx-microvm-guests-whp": (
                "build-openvmm-windows-msvc",
                "openvmm-windows-msvc",
                "run-nvx-microvm-tests.yml",
            ),
            "nvx-microvm-debug-kvm": (
                "build-openvmm-linux-gnu",
                "openvmm-linux-gnu",
                "run-nvx-microvm-tests.yml",
            ),
            "nvx-microvm-debug-mshv": (
                "build-openvmm-linux-gnu",
                "openvmm-linux-gnu",
                "run-nvx-microvm-tests.yml",
            ),
            "nvx-microvm-debug-whp": (
                "build-openvmm-windows-msvc",
                "openvmm-windows-msvc",
                "run-nvx-microvm-tests.yml",
            ),
            "platform-kvm": (
                "build-openvmm-linux-gnu",
                "openvmm-linux-gnu",
                "run-platform.yml",
            ),
            "platform-mshv": (
                "build-openvmm-linux-musl",
                "openvmm-linux-musl",
                "run-platform.yml",
            ),
            "platform-whp": (
                "build-openvmm-windows-msvc",
                "openvmm-windows-msvc",
                "run-platform.yml",
            ),
            "platform-kvm-amd": (
                "build-openvmm-linux-gnu",
                "openvmm-linux-gnu",
                "run-platform.yml",
            ),
            "platform-mshv-amd": (
                "build-openvmm-linux-musl",
                "openvmm-linux-musl",
                "run-platform.yml",
            ),
            "platform-whp-amd": (
                "build-openvmm-windows-msvc",
                "openvmm-windows-msvc",
                "run-platform.yml",
            ),
            "package-kvm": (
                "build-openvmm-linux-gnu",
                "openvmm-linux-gnu",
                "package-platform.yml",
            ),
            "package-mshv": (
                "build-openvmm-linux-musl",
                "openvmm-linux-musl",
                "package-platform.yml",
            ),
            "package-whp": (
                "build-openvmm-windows-msvc",
                "openvmm-windows-msvc",
                "package-platform.yml",
            ),
        }
        for job_name, (producer, artifact, reusable_workflow) in consumers.items():
            with self.subTest(consumer=job_name):
                job = _workflow_job(workflow, job_name)
                # Each waits for the nvx build of its OS, which it runs or
                # packages, but not for the CLI tests that run with it; the
                # platform jobs, which neither run nor package it, wait for
                # neither.
                nvx_cli = (
                    "build-nvx-windows-msvc, "
                    if producer == "build-openvmm-windows-msvc"
                    else "build-nvx-linux-musl, "
                )
                # Only the jobs that boot or ship the Ubuntu or Azure Linux
                # images wait for them: the default suites and the platform
                # jobs boot the kernel and the Alpine initramfs alone, and the
                # debug-kernel jobs the debug kernel.
                if job_name.startswith("nvx-microvm-debug-"):
                    guest_producer = "debug-kernel, "
                elif job_name.startswith("nvx-microvm-tests-"):
                    guest_producer = ""
                elif job_name.startswith("platform-"):
                    guest_producer = ""
                    nvx_cli = ""
                else:
                    guest_producer = "distro-artifacts, "
                self.assertIn(
                    f"needs: [artifacts, {guest_producer}{producer}, {nvx_cli}"
                    "openvmm-changes]",
                    job,
                )
                self.assertIn(f"needs.{producer}.result == 'success'", job)
                if nvx_cli:
                    self.assertIn(
                        f"needs.{nvx_cli.removesuffix(', ')}.result == 'success'", job
                    )
                self.assertNotIn("nvx-cli", job)
                self.assertIn(f"uses: ./.github/workflows/{reusable_workflow}", job)
                self.assertIn(f"openvmm-artifact: {artifact}", job)
                for unrelated_producer in producers.keys() - {producer}:
                    self.assertNotIn(unrelated_producer, job)

        self.assertIn("build/openvmm.provenance.json", build_workflow)
        self.assertIn(
            "name: ${{ inputs.artifact }}-executable",
            build_workflow,
        )
        self.assertIn(
            "name: ${{ inputs.artifact }}-provenance",
            build_workflow,
        )
        self.assertEqual(
            build_workflow.count("uses: ./.github/actions/build-openvmm"),
            1,
        )
        self.assertIn("backend: ${{ inputs.backend }}", build_workflow)
        self.assertNotIn("target: ${{ inputs.target }}", build_workflow)
        self.assertNotIn("build-mode: ${{ inputs.build-mode }}", build_workflow)
        self.assertEqual(build_workflow.count("overwrite: true"), 2)
        self.assertEqual(build_workflow.count("retention-days: 1"), 2)
        # The microVM workflow also downloads nvx, which the benchmarks
        # don't run, the debug kernel, which neither the platform nor package
        # jobs read, and the Ubuntu distro layer a second time for an
        # unsharded default run. The platform jobs download only what they
        # boot, and the package jobs every image that a package ships; their
        # action downloads nvx.
        for consumer_workflow, download_count in (
            (microvm_workflow, 10),
            (platform_workflow, 4),
            (package_workflow, 7),
        ):
            self.assertIn("path: openvmm/target/release", consumer_workflow)
            self.assertIn("path: build", consumer_workflow)
            if consumer_workflow == package_workflow:
                downloads = [
                    step
                    for step in yaml.safe_load(package_workflow)["jobs"]["package"][
                        "steps"
                    ]
                    if str(step.get("uses", "")).startswith(
                        "actions/download-artifact@"
                    )
                ]
                self.assertEqual(
                    sum(
                        step.get("if") != "inputs.architecture == 'aarch64'"
                        for step in downloads
                    ),
                    download_count,
                )
                arm_downloads = [
                    step
                    for step in downloads
                    if step.get("if") != "inputs.architecture == 'x86_64'"
                ]
                self.assertEqual(
                    {step["with"]["name"] for step in arm_downloads},
                    {
                        "guest-aarch64",
                        "${{ inputs.openvmm-artifact }}-executable",
                        "${{ inputs.openvmm-artifact }}-provenance",
                    },
                )
            else:
                self.assertEqual(
                    consumer_workflow.count("uses: actions/download-artifact@"),
                    download_count,
                )
            self.assertIn(
                "run: chmod +x openvmm/target/release/openvmm",
                consumer_workflow,
            )
        for configuration in (
            workflow,
            build_workflow,
            microvm_workflow,
            platform_workflow,
            package_workflow,
        ):
            self.assertNotIn("path: .", configuration)
        self.assertIn("openvmm-binary-v6-${{ inputs.backend }}-", build_action)
        self.assertNotIn("openvmm-binary-v5-", build_action)
        self.assertNotIn("inputs.target", build_action)
        self.assertNotIn("inputs.build-mode", build_action)
        self.assertNotIn("rustup target add", build_action)
        self.assertNotIn("X86_64_UNKNOWN_LINUX_MUSL", build_action)
        self.assertEqual(
            build_action.count(
                'python3 scripts/nvx.py build-openvmm --backend "${{ inputs.backend }}"'
            ),
            1,
        )
        self.assertEqual(
            build_action.count(
                'python scripts\\nvx.py build-openvmm --backend "${{ inputs.backend }}"'
            ),
            1,
        )
        self.assertIn("Verify OpenVMM provenance on Linux", build_action)
        self.assertIn("Verify OpenVMM provenance on Windows", build_action)
        self.assertNotIn("nvx-microvm-tests-v1", workflow)
        self.assertNotIn("cargo-v2-", build_action)
        self.assertNotIn("openvmm-tests-v2-", workflow)
        self.assertNotIn("Restore OpenVMM test build", workflow)
        self.assertNotIn("Save OpenVMM test build", workflow)
        self.assertEqual(
            build_workflow.count("uses: ./.github/actions/sccache"),
            2,
        )
        # Only the binary builds compile OpenVMM, through build-openvmm:
        # OpenVMM's own CI runs its tests (doc/ci.md#openvmm-ci), so no job of
        # ci.yml starts sccache or caches OpenVMM's inputs itself.
        self.assertNotIn("uses: ./.github/actions/sccache", workflow)
        self.assertNotIn("actions/cache/", workflow)
        self.assertNotIn("openvmm-inputs-v1-", workflow)
        self.assertNotIn("openvmm-cargo-v1-", workflow)
        self.assertNotIn("uses: actions/cache@", workflow)
        self.assertNotIn("uses: actions/cache@", build_workflow)
        self.assertNotIn("uses: actions/cache@", build_action)

        release_job = _workflow_job(workflow, "release")
        performance_gate_job = _workflow_job(workflow, "performance-gate")
        performance_record_job = _workflow_job(workflow, "performance-record")
        for job_name in consumers:
            self.assertIn(f"      - {job_name}", release_job)
            self.assertIn(f"needs.{job_name}.result", release_job)
            self.assertIn(f"      - {job_name}", performance_record_job)
            self.assertIn(f"needs.{job_name}.result", performance_record_job)
        for job_name in ci.REQUIRED_CI_PLATFORM_JOBS:
            self.assertIn(job_name, performance_gate_job)
            self.assertIn(f"needs.{job_name}.result", performance_gate_job)

    def test_copilot_setup_restores_ci_cache_entries(self):
        github = BuildConstants.REPO_ROOT / ".github"
        setup = (github / "workflows" / "copilot-setup-steps.yml").read_text(
            encoding="utf-8"
        )
        workflow = (github / "workflows" / "ci.yml").read_text(encoding="utf-8")
        build_workflow = (github / "workflows" / "build-openvmm-binary.yml").read_text(
            encoding="utf-8"
        )
        build_action = (github / "actions" / "build-openvmm" / "action.yml").read_text(
            encoding="utf-8"
        )
        checkout_action = (
            github / "actions" / "checkout-openvmm" / "action.yml"
        ).read_text(encoding="utf-8")

        # Guest artifact keys stay in sync because both sides use one action.
        guest_artifacts = _workflow_step(
            setup, "copilot-setup-steps", "Restore guest artifacts built by CI"
        )
        self.assertEqual(
            _yaml_field(guest_artifacts, "uses"),
            ["./.github/actions/build-guest-artifacts"],
        )
        self.assertEqual(_yaml_field(guest_artifacts, "restore-only"), ['"true"'])

        # The OpenVMM binary restore repeats the cache entry that the Linux GNU
        # producer saves. A different key, path list, or compression method
        # would make every session miss it without failing setup.
        producer = _workflow_job(workflow, "build-openvmm-linux-gnu")
        [backend] = _yaml_field(producer, "backend")
        [binary] = _yaml_field(producer, "binary")
        self.assertIn("binary-path: ${{ inputs.binary }}", build_workflow)
        saved = _composite_action_step(build_action, "Save OpenVMM binary on Linux")
        restored = _workflow_step(
            setup, "copilot-setup-steps", "Restore the OpenVMM binary built by CI"
        )
        self.assertEqual(
            _yaml_field(restored, "key"),
            [
                key.replace("${{ inputs.backend }}", backend).replace(
                    "steps.openvmm.outputs.sha", "steps.openvmm-cache.outputs.sha"
                )
                for key in _yaml_field(saved, "key")
            ],
        )
        self.assertEqual(
            _yaml_field(restored, "path"),
            [
                path.replace("${{ inputs.binary-path }}", binary)
                for path in _yaml_field(saved, "path")
            ],
        )

        prepare = _workflow_step(
            setup, "copilot-setup-steps", "Prepare OpenVMM cache restore"
        )
        self.assertIn(
            'sha=$(git -c "safe.directory=${GITHUB_WORKSPACE}" '
            '-C "${GITHUB_WORKSPACE}" rev-parse :openvmm)',
            checkout_action,
        )
        self.assertIn("sha=$(git rev-parse :openvmm)", prepare)

        def tool_links(configuration: str) -> list[str]:
            return [
                line.strip()
                for line in configuration.splitlines()
                if line.strip().startswith("ln -sf ")
            ]

        self.assertEqual(
            _yaml_field(saved, "PATH"),
            ["${{ steps.cache-tools-linux.outputs.path }}"],
        )
        self.assertEqual(
            _yaml_field(restored, "PATH"),
            ["${{ steps.openvmm-cache.outputs.path }}"],
        )
        self.assertEqual(
            tool_links(prepare),
            tool_links(
                _composite_action_step(build_action, "Prepare Linux cache tools")
            ),
        )

    def test_guest_artifact_restore_only_guards_builds_and_cache_saves(self):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "build-guest-artifacts"
            / "action.yml"
        ).read_text(encoding="utf-8")
        steps = _composite_action_steps(action)
        guarded_steps = [
            step
            for step in steps
            if "docker build" in step or "uses: actions/cache/save@" in step
        ]

        self.assertTrue(guarded_steps)
        for step in guarded_steps:
            try:
                name = _yaml_scalar(step, "name")
            except AssertionError:
                name = "<unnamed>"
            with self.subTest(step=name):
                condition = _yaml_scalar(step, "if")
                guard = "inputs.restore-only != 'true' && "
                self.assertTrue(condition.startswith(guard), condition)
                cache_condition = condition.removeprefix(guard)
                self.assertIn("cache-hit != 'true'", cache_condition)
                if "||" in cache_condition:
                    self.assertTrue(
                        _outer_parentheses_enclose(cache_condition),
                        cache_condition,
                    )

    def test_guest_artifact_restore_only_leaves_restore_steps_active(self):
        action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "build-guest-artifacts"
            / "action.yml"
        ).read_text(encoding="utf-8")
        steps = _composite_action_steps(action)
        restore_steps = [
            step for step in steps if "uses: actions/cache/restore@" in step
        ]

        self.assertTrue(restore_steps)
        # The distro layer's cache entry holds the scratch template, which no
        # step formats on its own any more.
        self.assertNotIn("mkfs", action)
        for step in restore_steps:
            try:
                name = _yaml_scalar(step, "name")
            except AssertionError:
                name = "<unnamed>"
            with self.subTest(step=name):
                # Other inputs, such as debug-kernel, may select these steps,
                # but restore-only must leave them active.
                try:
                    condition = _yaml_scalar(step, "if")
                except AssertionError:
                    continue
                self.assertNotIn("restore-only", condition)

    def test_guest_artifact_jobs_record_their_components(self):
        github = BuildConstants.REPO_ROOT / ".github"
        action = yaml.safe_load(
            (github / "actions" / "build-guest-artifacts" / "action.yml").read_text(
                encoding="utf-8"
            )
        )
        steps = action["runs"]["steps"]
        # The cache entries of each recorded component, as its restore steps
        # name them, hold exactly its files under exactly the keys that its
        # record gives.
        restored: dict[str, tuple[set[str], set[str]]] = {}
        for step in steps:
            if not str(step.get("uses", "")).startswith("actions/cache/restore@"):
                continue
            [component] = re.findall(
                r"steps\.components\.outputs\.([a-z-]+) == 'true'", step["if"]
            )
            key = re.fullmatch(
                r"\$\{\{ steps\.guest-cache-keys\.outputs\.([a-z-]+) \}\}",
                step["with"]["key"],
            )
            assert key is not None
            keys, files = restored.setdefault(component, (set(), set()))
            keys.add(key.group(1))
            files.update(
                PurePosixPath(path).name for path in step["with"]["path"].split()
            )
        self.assertEqual(
            {
                component: entry
                for component, entry in restored.items()
                if component != "debug-kernel"
            },
            {
                component: (
                    set(keys),
                    set(release.GUEST_ARTIFACT_COMPONENTS[component]),
                )
                for component, keys in guest_artifact_reuse.COMPONENT_CACHE_KEYS.items()
            },
        )
        # The record follows every build, and restore-only, which builds
        # nothing, records nothing.
        record, upload = steps[-2:]
        self.assertEqual(record["name"], "Record guest artifact keys and digests")
        self.assertEqual(
            _expression_conjuncts(record["if"]),
            ["inputs.restore-only != 'true'", "inputs.record-artifact != ''"],
        )
        self.assertEqual(
            record["env"],
            {
                "COMPONENTS": "${{ inputs.components }}",
                "GUEST_CACHE_KEYS": "${{ toJSON(steps.guest-cache-keys.outputs) }}",
            },
        )
        self.assertEqual(
            record["run"].split(),
            [
                "python3",
                "scripts/nvx.py",
                "record-guest-artifacts",
                "--components",
                '"${COMPONENTS}"',
                "--keys",
                '"${GUEST_CACHE_KEYS}"',
            ],
        )
        self.assertEqual(upload["name"], "Upload guest artifact record")
        self.assertEqual(upload["if"], record["if"])
        self.assertRegex(upload["uses"], r"^actions/upload-artifact@")
        # It expires with the components' artifacts.
        self.assertEqual(
            upload["with"],
            {
                "name": "${{ inputs.record-artifact }}",
                "path": f"build/{guest_artifact_reuse.RECORD_NAME}",
                "if-no-files-found": "error",
                "retention-days": 1,
            },
        )

        # Each job that builds recorded components records them under a name
        # of its own, which the guest-* names of the handoff never take; the
        # debug kernel job records nothing.
        workflow = yaml.safe_load(
            (github / "workflows" / "ci.yml").read_text(encoding="utf-8")
        )
        records: dict[str, tuple[str, ...]] = {}
        for job_name, job in workflow["jobs"].items():
            for step in job.get("steps", []):
                if step.get("uses") != "./.github/actions/build-guest-artifacts":
                    continue
                arguments = step["with"]
                with self.subTest(job=job_name):
                    if arguments["components"].split() == ["debug-kernel"]:
                        self.assertNotIn("record-artifact", arguments)
                        continue
                    name = arguments["record-artifact"]
                    self.assertFalse(name.startswith("guest-"), name)
                    self.assertNotIn(name, records)
                    records[name] = guest_artifact_reuse.parse_components(
                        arguments["components"]
                    )
        self.assertEqual(
            records,
            {
                "kernel-alpine-record": ("kernel", "alpine"),
                "ubuntu-azurelinux-record": ("ubuntu", "azurelinux"),
            },
        )
        self.assertEqual(tuple(records.values()), _REUSE_JOBS)

    def test_dev_pushes_reuse_the_guest_artifacts_of_their_pull_requests(self):
        github = BuildConstants.REPO_ROOT / ".github"
        workflow = yaml.safe_load(
            (github / "workflows" / "ci.yml").read_text(encoding="utf-8")
        )
        jobs = workflow["jobs"]
        # Reading runs and downloading their artifacts needs actions: read,
        # which no other job but the rehearsal, the release, and the
        # persistence of the performance results that the dev pushes recorded
        # gets, and cancelling the runs of superseded merge groups actions:
        # write.
        self.assertEqual(workflow["permissions"], {"contents": "read"})
        self.assertEqual(
            {
                name: job["permissions"]["actions"]
                for name, job in jobs.items()
                if "actions" in (job.get("permissions") or {})
            },
            {
                "artifacts": "read",
                "distro-artifacts": "read",
                "guest-artifact-reuse": "read",
                "release": "read",
                "performance-persist": "read",
                "cancel-superseded-merge-groups": "write",
            },
        )
        reusing: set[str] = set()
        for job_name, job in jobs.items():
            for step in job.get("steps", []):
                if step.get("uses") != "./.github/actions/build-guest-artifacts":
                    continue
                arguments = step["with"]
                with self.subTest(job=job_name):
                    if "record-artifact" not in arguments:
                        self.assertNotIn("reuse", arguments)
                        continue
                    reusing.add(job_name)
                    self.assertEqual(
                        job["permissions"], {"actions": "read", "contents": "read"}
                    )
                    # Only pushes and merge groups reuse, since neither can
                    # restore the pull request's caches; pull requests and full
                    # runs build what misses the cache, as before.
                    self.assertEqual(
                        arguments["reuse"],
                        "${{ github.event_name == 'merge_group' || "
                        "github.event_name == 'push' }}",
                    )
        self.assertEqual(reusing, {"artifacts", "distro-artifacts"})

        action = yaml.safe_load(
            (github / "actions" / "build-guest-artifacts" / "action.yml").read_text(
                encoding="utf-8"
            )
        )
        self.assertEqual(action["inputs"]["reuse"]["default"], "false")
        steps = action["runs"]["steps"]
        position = next(
            index for index, step in enumerate(steps) if step.get("id") == "reuse"
        )
        reuse = steps[position]
        self.assertEqual(
            reuse["name"], "Reuse the merged pull request's guest artifacts"
        )
        # A failure falls back to building rather than failing the run.
        self.assertIs(reuse["continue-on-error"], True)
        self.assertEqual(
            _expression_conjuncts(reuse["if"]),
            [
                "inputs.restore-only != 'true'",
                "inputs.reuse == 'true'",
                "inputs.record-artifact != ''",
            ],
        )
        self.assertEqual(
            reuse["env"],
            {
                "GH_TOKEN": "${{ github.token }}",
                "COMPONENTS": "${{ inputs.components }}",
                "GUEST_CACHE_KEYS": "${{ toJSON(steps.guest-cache-keys.outputs) }}",
                "RECORD_ARTIFACT": "${{ inputs.record-artifact }}",
            },
        )
        self.assertEqual(
            reuse["run"].split(),
            [
                "python3",
                "scripts/nvx.py",
                "reuse-guest-artifacts",
                "--repository",
                '"${GITHUB_REPOSITORY}"',
                "--workflow-ref",
                '"${GITHUB_WORKFLOW_REF}"',
                "--commit",
                '"${GITHUB_SHA}"',
                "--components",
                '"${COMPONENTS}"',
                "--record-artifact",
                '"${RECORD_ARTIFACT}"',
                "--keys",
                '"${GUEST_CACHE_KEYS}"',
            ],
        )
        # Reuse fills in what the restores of the recorded components missed,
        # before any of their builds, which then skip. The saves still cache
        # what it installed, and the debug kernel never comes from it.
        restores = [
            index
            for index, step in enumerate(steps)
            if str(step.get("uses", "")).startswith("actions/cache/restore@")
            and "debug" not in step["name"]
        ]
        builds = [
            index
            for index, step in enumerate(steps)
            if "docker build" in str(step.get("run", ""))
            and "debug" not in step["name"]
        ]

        def required(expression: str) -> list[str]:
            # The conditions that an expression ANDs, through parentheses.
            conditions: list[str] = []
            for conjunct in _expression_conjuncts(expression):
                if _outer_parentheses_enclose(conjunct):
                    conditions.extend(required(conjunct.strip()[1:-1]))
                else:
                    conditions.append(conjunct)
            return conditions

        self.assertEqual(len(restores), 5)
        self.assertEqual(len(builds), 6)
        self.assertLess(max(restores), position)
        self.assertLess(position, min(builds))
        for index in builds:
            with self.subTest(step=steps[index]["name"]):
                self.assertIn(
                    "steps.reuse.outputs.reused != 'true'",
                    required(steps[index]["if"]),
                )
        for step in steps:
            if step is not reuse and (
                "debug" in step["name"]
                or str(step.get("uses", "")).startswith("actions/")
            ):
                with self.subTest(step=step["name"]):
                    self.assertNotIn("steps.reuse", str(step.get("if", "")))

    def test_pull_requests_rehearse_guest_artifact_reuse(self):
        github = BuildConstants.REPO_ROOT / ".github"
        workflow = yaml.safe_load(
            (github / "workflows" / "ci.yml").read_text(encoding="utf-8")
        )
        jobs = workflow["jobs"]
        rehearsal = jobs[ci.REQUIRED_CI_GUEST_ARTIFACT_REUSE_JOB]
        self.assertEqual(rehearsal["name"], "Rehearse guest artifact reuse")
        self.assertEqual(
            rehearsal["needs"], ["openvmm-changes", "artifacts", "distro-artifacts"]
        )
        # Same-repository pull requests only, once both guest artifact jobs
        # succeeded: a push reuses for real, and a fork's run never qualifies.
        self.assertEqual(
            _expression_conjuncts(rehearsal["if"]),
            [
                "always()",
                "!cancelled()",
                "github.event_name == 'pull_request'",
                "github.event.pull_request.head.repo.full_name == github.repository",
                "needs.artifacts.result == 'success'",
                "needs.distro-artifacts.result == 'success'",
                "( needs.openvmm-changes.result != 'success' || "
                "needs.openvmm-changes.outputs.run-guest-artifacts == 'true' )",
            ],
        )
        self.assertEqual(rehearsal["runs-on"], "ubuntu-latest")
        self.assertEqual(
            rehearsal["permissions"], {"actions": "read", "contents": "read"}
        )
        # One step for each guest artifact job, which checks that job's
        # record and artifacts with that job's keys.
        steps = [step for step in rehearsal["steps"] if "run" in step]
        records: dict[str, str] = {}
        for job_name in ("artifacts", "distro-artifacts"):
            job = jobs[job_name]
            build = next(
                step
                for step in job["steps"]
                if step.get("uses") == "./.github/actions/build-guest-artifacts"
            )
            records[job_name] = build["with"]["record-artifact"]
            # It compares the record with the keys that the action resolved.
            self.assertEqual(
                job["outputs"],
                {"guest-cache-keys": "${{ steps.guest-artifacts.outputs.cache-keys }}"},
            )
        self.assertEqual(len(steps), 2)
        for step, job_name in zip(
            steps, ("artifacts", "distro-artifacts"), strict=True
        ):
            build = next(
                step
                for step in jobs[job_name]["steps"]
                if step.get("uses") == "./.github/actions/build-guest-artifacts"
            )
            with self.subTest(job=job_name):
                self.assertEqual(
                    step["env"],
                    {
                        "GH_TOKEN": "${{ github.token }}",
                        "GUEST_CACHE_KEYS": (
                            f"${{{{ needs.{job_name}.outputs.guest-cache-keys }}}}"
                        ),
                        "HEAD_SHA": "${{ github.event.pull_request.head.sha }}",
                    },
                )
                run = step["run"].split()
                components = run[run.index("--components") + 1 :]
                components = components[: components.index("--record-artifact")]
                self.assertEqual(
                    " ".join(components).strip('"'), build["with"]["components"]
                )
                self.assertEqual(
                    run,
                    [
                        "python3",
                        "scripts/nvx.py",
                        "reuse-guest-artifacts",
                        "--dry-run",
                        "--repository",
                        '"${GITHUB_REPOSITORY}"',
                        "--workflow-ref",
                        '"${GITHUB_WORKFLOW_REF}"',
                        "--head-sha",
                        '"${HEAD_SHA}"',
                        "--components",
                        *components,
                        "--record-artifact",
                        records[job_name],
                        "--keys",
                        '"${GUEST_CACHE_KEYS}"',
                    ],
                )
        action = yaml.safe_load(
            (github / "actions" / "build-guest-artifacts" / "action.yml").read_text(
                encoding="utf-8"
            )
        )
        self.assertEqual(
            action["outputs"]["cache-keys"]["value"],
            "${{ toJSON(steps.guest-cache-keys.outputs) }}",
        )
        # The required status check takes its result; no other job waits for
        # it.
        for name, job in jobs.items():
            with self.subTest(job=name):
                if name == "required-status-check":
                    self.assertIn(ci.REQUIRED_CI_GUEST_ARTIFACT_REUSE_JOB, job["needs"])
                else:
                    self.assertNotIn(
                        ci.REQUIRED_CI_GUEST_ARTIFACT_REUSE_JOB,
                        str(job.get("needs", "")),
                    )
        # A change to the reuse, its record, or their commands rehearses it.
        for path in (
            "scripts/nvx_tools/guest_artifact_reuse.py",
            "scripts/nvx_tools/release.py",
            "scripts/nvx.py",
            ".github/actions/build-guest-artifacts/action.yml",
        ):
            with self.subTest(path=path):
                self.assertTrue(
                    ci.classify_ci_changes("pull_request", [path]).run_guest_artifacts
                )

    def test_reuse_downloads_the_artifacts_of_each_recorded_component(self):
        # The artifacts that reuse downloads for each component are those in
        # which the job that builds it hands its files over, and together they
        # hold every file of the component; the debug kernel is in none.
        github = BuildConstants.REPO_ROOT / ".github"
        workflow = yaml.safe_load(
            (github / "workflows" / "ci.yml").read_text(encoding="utf-8")
        )
        builders: dict[str, str] = {}
        for job_name, job in workflow["jobs"].items():
            for step in job.get("steps", []):
                if step.get("uses") == "./.github/actions/build-guest-artifacts":
                    for component in step["with"]["components"].split():
                        builders[component] = job_name
        uploads = _guest_uploads()
        arm_uploads = {
            name: files
            for name, files in uploads.items()
            if files[0] == "artifacts-arm64"
        }
        self.assertEqual(set(arm_uploads), {"guest-aarch64"})
        self.assertEqual(
            set(guest_artifact_reuse.COMPONENT_ARTIFACTS),
            set(release.GUEST_ARTIFACT_COMPONENTS),
        )
        handed_over: set[str] = set()
        for component, names in guest_artifact_reuse.COMPONENT_ARTIFACTS.items():
            with self.subTest(component=component):
                files: list[str] = []
                for name in names:
                    job_name, members = uploads[name]
                    self.assertEqual(job_name, builders[component])
                    files.extend(members)
                    handed_over.add(name)
                self.assertEqual(
                    sorted(files),
                    sorted(release.GUEST_ARTIFACT_COMPONENTS[component]),
                )
        self.assertTrue(set(arm_uploads).isdisjoint(handed_over))
        self.assertEqual(
            set(uploads) - set(arm_uploads) - handed_over, {"guest-debug-kernel"}
        )

    def test_ci_compares_the_copies_of_openvmm_data_in_the_cli_jobs(self):
        # nvx's protocol tests read copies of OpenVMM's control-session
        # protocol vectors, and nvx run a copy of the identities of its
        # built-in CPU profiles, because the nvx job cannot check out
        # OpenVMM. Each NVX CLI job checks it out, and runs the ignored tests
        # that compare the copies with the submodule's files.
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        for step_name, test_name in (
            ("Compare OpenVMM's protocol vectors", "openvmm_vectors"),
            ("Compare OpenVMM's CPU profiles", "openvmm_cpu_profiles"),
        ):
            test = BuildConstants.REPO_ROOT / "nvx" / "tests" / f"{test_name}.rs"
            self.assertIn("#[ignore", test.read_text(encoding="utf-8"))
            for job_name in ci.REQUIRED_CI_CLI_JOBS:
                with self.subTest(job=job_name, step=step_name):
                    job = _workflow_job(workflow, job_name)
                    step = _workflow_step(workflow, job_name, step_name)
                    command = " ".join(
                        _yaml_scalar(step, "run").replace("`", " ").split()
                    )
                    for argument in (
                        "cargo test --locked",
                        "--manifest-path nvx/Cargo.toml",
                        f"--test {test_name} -- --ignored",
                    ):
                        self.assertIn(argument, command)
                    for prerequisite in (
                        "uses: ./.github/actions/checkout-openvmm",
                        "rustup toolchain install",
                    ):
                        self.assertLess(
                            job.index(prerequisite),
                            job.index(f"- name: {step_name}"),
                        )

    def test_ci_hands_nvx_to_the_microvm_and_package_jobs(self):
        # The microVM scenarios and steps run nvx, and find it where
        # `cargo build --release` puts it. One GitHub-hosted job per OS builds
        # it, records its provenance, and hands both to the microVM jobs,
        # which run it, to the package jobs, which package it for each
        # platform, and to the NVX CLI job of its OS, which tests with it, as
        # the OpenVMM build jobs hand over OpenVMM. The platform jobs, which
        # only measure, don't take it.
        github = BuildConstants.REPO_ROOT / ".github"
        workflow = (github / "workflows" / "ci.yml").read_text(encoding="utf-8")
        microvm = (github / "workflows" / "run-nvx-microvm-tests.yml").read_text(
            encoding="utf-8"
        )
        platform = (github / "workflows" / "run-platform.yml").read_text(
            encoding="utf-8"
        )
        packaging = (github / "workflows" / "package-platform.yml").read_text(
            encoding="utf-8"
        )
        package = (github / "actions" / "package-release" / "action.yml").read_text(
            encoding="utf-8"
        )
        builds = {
            "build-nvx-linux-musl": (
                "nvx-cli-linux",
                "nvx-linux-musl",
                "nvx/target/release/nvx",
                "x86_64-unknown-linux-musl",
            ),
            "build-nvx-windows-msvc": (
                "nvx-cli-windows",
                "nvx-windows-msvc",
                "nvx/target/release/nvx.exe",
                "x86_64-pc-windows-msvc",
            ),
        }
        self.assertEqual(ci.REQUIRED_CI_NVX_BUILD_JOBS, tuple(builds))
        current = builds[
            "build-nvx-windows-msvc" if os.name == "nt" else "build-nvx-linux-musl"
        ]
        self.assertEqual(
            nvx_cli.binary_path().relative_to(BuildConstants.REPO_ROOT).as_posix(),
            current[2],
        )
        # Packages ship the build for the release target of their OS.
        self.assertEqual(nvx_cli.release_target(), current[3])
        self.assertEqual(
            set(nvx_cli.RELEASE_TARGETS.values()),
            {target for *_, target in builds.values()},
        )
        for job_name, (cli, artifact, path, target) in builds.items():
            with self.subTest(job=job_name):
                job = _workflow_job(workflow, job_name)
                self.assertIn(job_name, ci.REQUIRED_CI_RESULT_ENVIRONMENTS)
                # It waits for no job, and runs whenever the CLI job does.
                self.assertNotIn("    needs:", job)
                self.assertIn(
                    "github.event.pull_request.head.repo.full_name "
                    "== github.repository",
                    job,
                )
                build = _workflow_step(workflow, job_name, "Build nvx")
                record = _workflow_step(workflow, job_name, "Record nvx provenance")
                upload = _workflow_step(workflow, job_name, "Upload nvx executable")
                provenance = _workflow_step(workflow, job_name, "Upload nvx provenance")
                for option in ("--release", "--locked", "--features cli"):
                    self.assertIn(option, build)
                self.assertIn("--manifest-path nvx/Cargo.toml", build)
                self.assertIn(
                    f"record-nvx-provenance --target {target}",
                    _yaml_scalar(record, "run"),
                )
                self.assertIn(f"name: {artifact}-executable\n", upload)
                self.assertIn(f"path: {path}\n", upload)
                self.assertIn(f"name: {artifact}-provenance\n", provenance)
                self.assertIn(f"path: build/{nvx_cli.PROVENANCE_NAME}\n", provenance)
                for step in (upload, provenance):
                    self.assertIn("if-no-files-found: error", step)
                # The build is recorded as it is built, and leaves the job
                # with its provenance without waiting for any test.
                self.assertLess(
                    job.index("- name: Build nvx"),
                    job.index("- name: Record nvx provenance"),
                )
                for step_name in (
                    "Upload nvx executable",
                    "Upload nvx provenance",
                ):
                    self.assertLess(
                        job.index("- name: Record nvx provenance"),
                        job.index(f"- name: {step_name}"),
                    )
                for unrelated in ("validate-nvx", "checkout-openvmm", "cargo test"):
                    self.assertNotIn(unrelated, job)

                # The CLI job of its OS tests with the build that it hands
                # over, which it downloads where the build put it, with its
                # provenance, before the tests.
                cli_job = _workflow_job(workflow, cli)
                validate = cli_job.index("uses: ./.github/actions/validate-nvx")
                executable = _workflow_step(workflow, cli, "Download nvx executable")
                record_download = _workflow_step(
                    workflow, cli, "Download nvx provenance"
                )
                self.assertIn(f"name: {artifact}-executable\n", executable)
                self.assertIn("path: nvx/target/release\n", executable)
                self.assertIn(f"name: {artifact}-provenance\n", record_download)
                self.assertIn("path: build\n", record_download)
                for step_name in (
                    "Download nvx executable",
                    "Download nvx provenance",
                ):
                    self.assertLess(cli_job.index(f"- name: {step_name}"), validate)
        # Self-contained executables run on every self-hosted runner.
        linux = _workflow_step(workflow, "build-nvx-linux-musl", "Build nvx")
        self.assertEqual(linux.count("x86_64-unknown-linux-musl"), 3)
        self.assertIn("rust-toolchain.toml", linux)
        self.assertIn(
            "install -D -m 0755 nvx/target/x86_64-unknown-linux-musl/release/"
            "nvx \\\n            nvx/target/release/nvx",
            linux,
        )
        windows = _workflow_job(workflow, "build-nvx-windows-msvc")
        windows_build = _workflow_step(workflow, "build-nvx-windows-msvc", "Build nvx")
        self.assertIn("RUSTFLAGS: -C target-feature=+crt-static", windows_build)
        self.assertLess(
            windows.index("- name: Install the pinned Rust release"),
            windows.index("- name: Build nvx"),
        )
        # The tests that run nvx directly need NVX to name the build,
        # which loses its executable permission on its way to Linux.
        linux_cli = _workflow_job(workflow, "nvx-cli-linux")
        self.assertIn(
            "    env:\n      NVX: ${{ github.workspace }}/nvx/target/release/nvx\n",
            linux_cli,
        )
        self.assertIn(
            "    env:\n"
            "      NVX: ${{ github.workspace }}\\nvx\\target\\release\\"
            "nvx.exe\n",
            _workflow_job(workflow, "nvx-cli-windows"),
        )
        self.assertIn(
            "run: chmod +x nvx/target/release/nvx\n",
            _workflow_step(workflow, "nvx-cli-linux", "Make nvx executable"),
        )
        self.assertLess(
            linux_cli.index("- name: Download nvx executable"),
            linux_cli.index("- name: Make nvx executable"),
        )
        self.assertLess(
            linux_cli.index("- name: Make nvx executable"),
            linux_cli.index("uses: ./.github/actions/validate-nvx"),
        )

        for job_name in (
            *ci.REQUIRED_CI_MICROVM_TEST_JOBS,
            *ci.REQUIRED_CI_MICROVM_DEBUG_JOBS,
            *ci.REQUIRED_CI_MICROVM_DEBUG_PUSH_JOBS,
            *ci.REQUIRED_CI_PACKAGE_JOBS,
        ):
            nvx_build = (
                "build-nvx-windows-msvc"
                if job_name.endswith("-whp")
                else "build-nvx-linux-musl"
            )
            with self.subTest(consumer=job_name):
                job = _workflow_job(workflow, job_name)
                self.assertIn(
                    "uses: ./.github/workflows/package-platform.yml"
                    if job_name in ci.REQUIRED_CI_PACKAGE_JOBS
                    else "uses: ./.github/workflows/run-nvx-microvm-tests.yml",
                    job,
                )
                needs = re.search(r"^    needs: \[(.+)\]$", job, re.MULTILINE)
                assert needs is not None
                self.assertIn(nvx_build, needs.group(1).split(", "))
                self.assertIn(
                    f"        needs.{nvx_build}.result == 'success' &&\n", job
                )
                for other in set(ci.REQUIRED_CI_NVX_BUILD_JOBS) - {nvx_build}:
                    self.assertNotIn(other, job)
                self.assertEqual(
                    re.findall(r"^      nvx-artifact: (\S+)$", job, re.MULTILINE),
                    [builds[nvx_build][1]],
                )
        # The platform jobs neither build nor download nvx.
        cli = r"build-nvx-|nvx-(artifact|linux-musl|windows-msvc)|nvx/"
        for job_name in ci.REQUIRED_CI_PLATFORM_JOBS:
            with self.subTest(platform=job_name):
                self.assertNotRegex(_workflow_job(workflow, job_name), cli)
        self.assertNotRegex(platform, cli)
        # Only a pushed commit whose builds succeeded is released or recorded.
        for consumer in ("release", "performance-record", "required-status-check"):
            job = _workflow_job(workflow, consumer)
            for nvx_build in ci.REQUIRED_CI_NVX_BUILD_JOBS:
                with self.subTest(consumer=consumer, build=nvx_build):
                    self.assertIn(f"      - {nvx_build}\n", job)
                    if consumer != "required-status-check":
                        self.assertIn(
                            f"        needs.{nvx_build}.result == 'success' &&\n",
                            job,
                        )

        for configuration in (microvm, packaging):
            self.assertIn(
                "      nvx-artifact:\n"
                "        description: Base name of the nvx artifacts for the "
                "runner's OS\n"
                "        required: true\n"
                "        type: string\n",
                configuration,
            )
        download = microvm.index("      - name: Download nvx executable\n")
        self.assertRegex(
            microvm[download:],
            r"        uses: actions/download-artifact@[^\n]+\n"
            + re.escape(
                "        with:\n"
                "          name: ${{ inputs.nvx-artifact }}-executable\n"
                "          path: nvx/target/release\n"
            ),
        )
        chmod = microvm.index("      - name: Make nvx executable\n")
        self.assertIn(
            "        if: runner.os != 'Windows'\n"
            "        shell: bash\n"
            "        run: chmod +x nvx/target/release/nvx\n",
            microvm[chmod:],
        )
        self.assertLess(download, chmod)
        self.assertLess(chmod, microvm.index("scripts/nvx.py"))

        # The package jobs package nvx with its provenance: they download
        # both where nvx.py package looks for them, before they package.
        self.assertIn(
            "          nvx-artifact: ${{ inputs.nvx-artifact }}",
            _workflow_step(packaging, "package", "Package release").splitlines(),
        )
        steps = _composite_action_steps(package)
        names = [_yaml_scalar(step, "name") for step in steps]
        executable = steps[names.index("Download nvx executable")]
        provenance = steps[names.index("Download nvx provenance")]
        self.assertIn("name: ${{ inputs.nvx-artifact }}-executable\n", executable)
        self.assertIn("path: nvx/target/release\n", executable)
        self.assertIn("name: ${{ inputs.nvx-artifact }}-provenance\n", provenance)
        self.assertIn("path: build\n", provenance)
        self.assertIn(
            "run: chmod +x nvx/target/release/nvx",
            steps[names.index("Make nvx executable")],
        )
        for name in ("Package Linux release", "Package Windows release"):
            self.assertLess(names.index("Download nvx executable"), names.index(name))
            self.assertLess(names.index("Download nvx provenance"), names.index(name))
            self.assertLess(names.index("Make nvx executable"), names.index(name))


if __name__ == "__main__":
    unittest.main()
