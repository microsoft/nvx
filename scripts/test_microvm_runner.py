#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import argparse
import io
import itertools
import json
import re
import shlex
import subprocess
import sys
import tempfile
import unittest
from contextlib import ExitStack, redirect_stdout
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parent))
import nvx  # noqa: E402
from microvm_testing import (
    posix_shell as _posix_shell,
)
from microvm_testing import (
    read_report as _read_report,
)
from microvm_testing import (
    scenario_runners as _scenario_runners,
)
from nvx_tools import (  # noqa: E402
    benchmark,
    common,
    microvm_durations,
    microvm_tests,
    openvmm_process,
)
from nvx_tools.build_constants import (  # noqa: E402
    BuildConstants,
)


class MicrovmTestParserTests(unittest.TestCase):
    def test_parser_defaults_to_all_correctness_scenarios(self):
        args = nvx.parse_args(["test-microvm", "--backend", "mshv"])

        self.assertIsNone(args.scenario)
        self.assertEqual(args.processors, [1, 2, 4, 8])
        self.assertEqual(args.guest, "alpine")
        self.assertIsNone(args.memory_mib)
        self.assertEqual(args.timeout, 60.0)
        self.assertIs(args.handler, microvm_tests.run)

    def test_parser_accepts_selected_scenarios_and_processors(self):
        args = nvx.parse_args(
            [
                "test-microvm",
                "--backend",
                "whp",
                "--scenario",
                "smp",
                "--processors",
                "2",
                "8",
                "--output-dir",
                "results",
            ]
        )

        self.assertEqual(args.scenario, ["smp"])
        self.assertEqual(args.processors, [2, 8])
        self.assertEqual(args.output_dir, Path("results"))

    def test_parser_accepts_ubuntu_guest_profile(self):
        args = nvx.parse_args(
            [
                "test-microvm",
                "--backend",
                "whp",
                "--guest",
                "ubuntu",
                "--scenario",
                "guest-boot",
            ]
        )

        self.assertEqual(args.guest, "ubuntu")
        self.assertIsNone(args.memory_mib)

    def test_arm_boot_requires_observed_cpu_and_kernel_ram_not_requested_arguments(
        self,
    ):
        prefix = "NVX-GUEST-RESOURCES "
        valid = "online=2 memtotal_kib=120000 kernel_memory=131072K\n"
        for name, output, passing in (
            ("observed", prefix + valid, True),
            ("cpu", prefix + valid.replace("online=2", "online=1"), False),
            ("kernel-ram", prefix + valid.replace("131072K", "131071K"), False),
            ("usable-zero", prefix + valid.replace("120000", "0"), False),
            ("usable-over-total", prefix + valid.replace("120000", "131073"), False),
            ("missing", "", False),
        ):
            with (
                self.subTest(name=name),
                patch.object(
                    microvm_tests, "run_guest_script", return_value={"output": output}
                ),
            ):
                if passing:
                    microvm_tests.run_guest_boot(
                        Path("openvmm"),
                        Path("Image"),
                        Path("initrd"),
                        "whp",
                        microvm_tests.guest_descriptor("alpine"),
                        memory_mib=128,
                        timeout=30,
                        log_path=Path("owned.log"),
                        processors=2,
                        architecture="aarch64",
                    )
                else:
                    with self.assertRaises(RuntimeError):
                        microvm_tests.run_guest_boot(
                            Path("openvmm"),
                            Path("Image"),
                            Path("initrd"),
                            "whp",
                            microvm_tests.guest_descriptor("alpine"),
                            memory_mib=128,
                            timeout=30,
                            log_path=Path("owned.log"),
                            processors=2,
                            architecture="aarch64",
                        )

    def test_guest_architecture_never_defaults_to_the_native_host(self):
        with patch.object(microvm_tests.platform, "machine", return_value="ARM64"):
            args = nvx.parse_args(["test-microvm", "--backend", "whp"])
        self.assertEqual(args.architecture, "x86_64")
        self.assertFalse(args.cold_only)

    def test_arm_restore_selection_is_refused_before_artifact_admission(self):
        for scenario, cold_only in (
            ("filesystem-snapshot", True),
            ("filesystem-shares", False),
        ):
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--architecture",
                    "aarch64",
                    "--scenario",
                    scenario,
                    *(["--cold-only"] if cold_only else []),
                ]
            )
            with (
                self.subTest(scenario=scenario),
                patch.object(microvm_tests, "sys", SimpleNamespace(platform="win32")),
                patch.object(microvm_tests.platform, "machine", return_value="ARM64"),
                patch.object(
                    microvm_tests, "validate_openvmm_test_backend"
                ) as validate_backend,
                patch.object(microvm_tests, "require_file") as require_file,
            ):
                with self.assertRaisesRegex(common.ScriptError, "unsupported cold/ARM"):
                    microvm_tests.run(args)
                validate_backend.assert_called_once_with("whp")
                require_file.assert_not_called()

    def test_arm_mixed_projection_reports_its_deferred_tail(self):
        def admitted_file(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--architecture",
                    "aarch64",
                    "--scenario",
                    "filesystem-shares",
                    "--cold-only",
                    "--output-dir",
                    str(output),
                ]
            )
            with (
                patch.object(microvm_tests, "sys", SimpleNamespace(platform="win32")),
                patch.object(microvm_tests.platform, "machine", return_value="ARM64"),
                patch.object(
                    microvm_tests, "validate_openvmm_test_backend"
                ) as validate_backend,
                patch.object(microvm_tests, "require_file", side_effect=admitted_file),
                patch.object(microvm_tests, "_run_scenarios") as run_scenarios,
                redirect_stdout(io.StringIO()) as stdout,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            validate_backend.assert_called_once_with("whp")
            header = json.loads(
                (output / microvm_tests.REPORT_NAME).read_text().splitlines()[0]
            )
            self.assertEqual(
                (header["architecture"], header["scope"]), ("aarch64", "cold")
            )
            self.assertEqual(header["deferred_restore_tails"], ["filesystem-shares"])
            self.assertIn(
                "snapshot tails NOT RUN: filesystem-shares", stdout.getvalue()
            )
            self.assertEqual(run_scenarios.call_args.kwargs["kernel"].name, "Image")
            self.assertEqual(
                run_scenarios.call_args.kwargs["initrd"].parent.name, "aarch64"
            )


class RunnerTests(unittest.TestCase):
    def test_runner_dispatches_selected_scenarios_once(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary) / "logs"
            args = argparse.Namespace(
                backend="whp",
                guest="alpine",
                scenario=["smp", "smp", "smp-lapic", "smp-lapic"],
                processors=[2, 2, 8],
                memory_mib=128,
                timeout=60.0,
                output_dir=output_dir,
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(
                    microvm_tests,
                    "require_file",
                    side_effect=require,
                ),
                patch.object(microvm_tests, "run_lifecycle") as run_lifecycle,
                patch.object(microvm_tests, "run_smp") as run_smp,
            ):
                self.assertEqual(microvm_tests.run(args), 0)

        run_lifecycle.assert_not_called()
        self.assertEqual(
            [entry.args[4] for entry in run_smp.call_args_list],
            [2, 8, 2, 8],
        )
        self.assertEqual(
            [entry.kwargs["log_path"].name for entry in run_smp.call_args_list],
            ["smp-2.log", "smp-8.log", "smp-lapic-2.log", "smp-lapic-8.log"],
        )
        self.assertEqual(
            [entry.kwargs["counting_lapic"] for entry in run_smp.call_args_list],
            [False, False, True, True],
        )

    def test_runner_dispatches_public_managed_exec_configuration(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--scenario",
                    "managed-exec-config",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_managed_exec_configuration") as run,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            run.assert_called_once_with(
                "whp", timeout=args.timeout, output_dir=output_dir
            )

    def test_runner_dispatches_public_sandbox_lifecycle(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "mshv",
                    "--scenario",
                    "sandbox-lifecycle",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_sandbox_lifecycle") as run,
                patch.object(
                    microvm_tests, "run_managed_exec_configuration"
                ) as managed_exec,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            run.assert_called_once_with(
                "mshv", timeout=args.timeout, output_dir=output_dir
            )
            managed_exec.assert_not_called()

    def test_runner_dispatches_public_sandbox_proxy_only(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "kvm",
                    "--scenario",
                    "sandbox-proxy-only",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_sandbox_proxy_only") as run,
                patch.object(microvm_tests, "run_sandbox_lifecycle") as lifecycle,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            run.assert_called_once_with(
                "kvm", timeout=args.timeout, output_dir=output_dir
            )
            lifecycle.assert_not_called()

    def test_runner_dispatches_public_sandbox_ram_upper(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--scenario",
                    "sandbox-ram-upper",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_sandbox_ram_upper") as run,
                patch.object(microvm_tests, "run_sandbox_lifecycle") as lifecycle,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            run.assert_called_once_with(
                "whp", timeout=args.timeout, output_dir=output_dir
            )
            lifecycle.assert_not_called()

    def test_runner_dispatches_public_sandbox_gpt_layer(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "kvm",
                    "--scenario",
                    "sandbox-gpt-layer",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_sandbox_gpt_layer") as run,
                patch.object(microvm_tests, "run_sandbox_ram_upper") as ram_upper,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            # The guest that writes the GPT disk boots the run's artifacts.
            run.assert_called_once_with(
                microvm_tests.openvmm_binary_path(),
                microvm_tests.artifact_path("vmlinux"),
                microvm_tests.artifact_path("initramfs.cpio.gz"),
                "kvm",
                timeout=args.timeout,
                output_dir=output_dir,
            )
            ram_upper.assert_not_called()

    def test_runner_dispatches_public_vm_lifecycle(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "mshv",
                    "--scenario",
                    "vm-lifecycle",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_vm_lifecycle") as run,
                patch.object(microvm_tests, "run_sandbox_gpt_layer") as gpt_layer,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            # The VM of the nvx test boots the run's artifacts.
            run.assert_called_once_with(
                microvm_tests.openvmm_binary_path(),
                microvm_tests.artifact_path("vmlinux"),
                microvm_tests.artifact_path("initramfs.cpio.gz"),
                "mshv",
                timeout=args.timeout,
                output_dir=output_dir,
            )
            gpt_layer.assert_not_called()

    def test_runner_dispatches_public_snapshot_scenarios(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--scenario",
                    "snapshot-core",
                    "--scenario",
                    "snapshot-tiers",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_snapshot_core") as core,
                patch.object(microvm_tests, "run_snapshot_tiers") as tiers,
                patch.object(microvm_tests, "run_vm_lifecycle") as vm_lifecycle,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            core.assert_called_once_with(
                "whp", timeout=args.timeout, output_dir=output_dir
            )
            # The guest that writes the GPT disk boots the run's artifacts.
            tiers.assert_called_once_with(
                microvm_tests.openvmm_binary_path(),
                microvm_tests.artifact_path("vmlinux"),
                microvm_tests.artifact_path("initramfs.cpio.gz"),
                "whp",
                timeout=args.timeout,
                output_dir=output_dir,
            )
            vm_lifecycle.assert_not_called()
        # CI runs them in its guest and sandbox jobs, which take the Ubuntu
        # artifacts, and not on the debug kernel, which the CLI never boots.
        for scenario in ("snapshot-core", "snapshot-tiers"):
            self.assertIn(scenario, microvm_tests.PUBLIC_SANDBOX_SCENARIOS)
            self.assertIn(scenario, microvm_tests.SANDBOX_CONTROL_SCENARIOS)
            self.assertNotIn(scenario, microvm_tests.default_suite())
            self.assertNotIn(scenario, microvm_tests.DEBUG_KERNEL_SCENARIOS)

    def test_a_default_run_runs_the_public_sandbox_scenarios(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = nvx.parse_args(
                ["test-microvm", "--backend", "kvm", "--output-dir", temporary]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(
                    microvm_tests,
                    "MICROVM_TEST_SCENARIOS",
                    (
                        "managed-exec-config",
                        "sandbox-lifecycle",
                        "sandbox-proxy-only",
                        "sandbox-ram-upper",
                        "guest-boot",
                    ),
                ),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_guest_boot") as guest_boot,
                patch.object(microvm_tests, "run_sandbox_lifecycle") as lifecycle,
                patch.object(microvm_tests, "run_sandbox_proxy_only") as proxy_only,
                patch.object(microvm_tests, "run_sandbox_ram_upper") as ram_upper,
                patch.object(
                    microvm_tests, "run_managed_exec_configuration"
                ) as managed_exec,
                redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(microvm_tests.run(args), 0)

        guest_boot.assert_called_once()
        lifecycle.assert_called_once()
        proxy_only.assert_called_once()
        ram_upper.assert_called_once()
        managed_exec.assert_called_once()
        self.assertIn("sandbox-lifecycle", microvm_tests.SANDBOX_CONTROL_SCENARIOS)
        self.assertIn("sandbox-proxy-only", microvm_tests.SANDBOX_CONTROL_SCENARIOS)
        self.assertIn("sandbox-ram-upper", microvm_tests.SANDBOX_CONTROL_SCENARIOS)
        self.assertIn("sandbox-ram-upper", microvm_tests.PUBLIC_SANDBOX_SCENARIOS)

    def test_public_sandbox_scenarios_need_their_artifacts_before_any_runs(self):
        # Without the scratch template, a default run fails before its first
        # scenario, and says where the template comes from.
        template = microvm_tests.workload_artifact_paths()[-1][0]
        self.assertEqual(template.name, "ubuntu-smoke-scratch.ext4")

        def require(path: Path, description: str) -> Path:
            if path == template:
                raise common.ScriptError(f"{description} not found: {path}")
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = nvx.parse_args(
                ["test-microvm", "--backend", "kvm", "--output-dir", temporary]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(
                    microvm_tests,
                    "MICROVM_TEST_SCENARIOS",
                    ("guest-boot", "sandbox-lifecycle"),
                ),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_guest_boot") as guest_boot,
                patch.object(microvm_tests, "run_sandbox_lifecycle") as lifecycle,
                self.assertRaisesRegex(
                    common.ScriptError,
                    r"^sandbox scratch template not found: .*; sandbox-lifecycle "
                    r"reads .*: install them with `nvx download` .*"
                    r"`build-scratch-template`",
                ),
            ):
                microvm_tests.run(args)
            self.assertFalse((Path(temporary) / microvm_durations.REPORT_NAME).exists())

        guest_boot.assert_not_called()
        lifecycle.assert_not_called()

    def test_runner_uses_ubuntu_artifact_and_default_memory(self):
        requested: list[Path] = []

        def require(path: Path, _description: str) -> Path:
            requested.append(path)
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--guest",
                    "ubuntu",
                    "--scenario",
                    "guest-boot",
                    "--output-dir",
                    temporary,
                ]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_guest_boot") as run_guest_boot,
            ):
                self.assertEqual(microvm_tests.run(args), 0)

        self.assertIn(
            BuildConstants.BUILD_DIR / "initramfs-ubuntu.cpio.gz",
            requested,
        )
        self.assertEqual(run_guest_boot.call_args.kwargs["memory_mib"], 512)

    def test_runner_runs_time_host_correction_on_both_guest_images(self):
        def require(path: Path, _description: str) -> Path:
            return path

        for guest in ("alpine", "ubuntu"):
            descriptor = microvm_tests.guest_descriptor(guest)
            with self.subTest(guest=guest), tempfile.TemporaryDirectory() as temporary:
                args = nvx.parse_args(
                    [
                        "test-microvm",
                        "--backend",
                        "whp",
                        "--guest",
                        guest,
                        "--scenario",
                        "time-host-correction",
                        "--output-dir",
                        temporary,
                    ]
                )
                with (
                    patch.object(microvm_tests, "validate_openvmm_test_backend"),
                    patch.object(microvm_tests, "require_file", side_effect=require),
                    patch.object(
                        microvm_tests, "run_time_host_correction"
                    ) as run_time_host_correction,
                ):
                    self.assertEqual(microvm_tests.run(args), 0)

                run_time_host_correction.assert_called_once()
                self.assertEqual(
                    run_time_host_correction.call_args.args[2],
                    BuildConstants.BUILD_DIR / descriptor.initramfs_name,
                )
                self.assertEqual(
                    run_time_host_correction.call_args.kwargs["memory_mib"],
                    descriptor.default_memory_mib,
                )

    def test_runner_omits_console_snapshot_from_ubuntu_defaults(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--guest",
                    "ubuntu",
                    "--output-dir",
                    temporary,
                ]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(
                    microvm_tests,
                    "MICROVM_TEST_SCENARIOS",
                    ("console-snapshot", "guest-boot"),
                ),
                patch.object(
                    microvm_tests,
                    "require_file",
                    side_effect=require,
                ),
                patch.object(microvm_tests, "run_guest_boot") as guest_boot,
                patch.object(
                    microvm_tests,
                    "run_console_snapshot",
                ) as console_snapshot,
            ):
                self.assertEqual(microvm_tests.run(args), 0)

        guest_boot.assert_called_once()
        console_snapshot.assert_not_called()

    def test_runner_rejects_ubuntu_unsupported_scenarios(self):
        def require(path: Path, _description: str) -> Path:
            return path

        for scenario in (
            "console-snapshot",
            "sandbox-blocks",
            "scratch-snapshot",
            "snapshot-tiers",
            "virtio-features",
        ):
            with self.subTest(scenario=scenario):
                args = nvx.parse_args(
                    [
                        "test-microvm",
                        "--backend",
                        "whp",
                        "--guest",
                        "ubuntu",
                        "--scenario",
                        scenario,
                    ]
                )
                with (
                    patch.object(
                        microvm_tests,
                        "validate_openvmm_test_backend",
                    ),
                    patch.object(
                        microvm_tests,
                        "require_file",
                        side_effect=require,
                    ),
                    self.assertRaisesRegex(
                        common.ScriptError,
                        "Ubuntu guest does not support",
                    ),
                ):
                    microvm_tests.run(args)

    def test_runner_excludes_sandbox_scenarios_without_sandbox_control(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "kvm",
                    "--guest",
                    "azurelinux",
                    "--output-dir",
                    temporary,
                ]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(
                    microvm_tests,
                    "MICROVM_TEST_SCENARIOS",
                    ("sandbox-blocks", "guest-boot"),
                ),
                patch.object(
                    microvm_tests,
                    "require_file",
                    side_effect=require,
                ),
                patch.object(microvm_tests, "run_guest_boot") as guest_boot,
                patch.object(microvm_tests, "run_sandbox_blocks") as sandbox_blocks,
            ):
                self.assertEqual(microvm_tests.run(args), 0)

        guest_boot.assert_called_once()
        sandbox_blocks.assert_not_called()

    def test_runner_rejects_sandbox_scenarios_without_sandbox_control(self):
        def require(path: Path, _description: str) -> Path:
            return path

        args = nvx.parse_args(
            [
                "test-microvm",
                "--backend",
                "kvm",
                "--guest",
                "azurelinux",
                "--scenario",
                "sandbox-blocks",
            ]
        )
        with (
            patch.object(microvm_tests, "validate_openvmm_test_backend"),
            patch.object(microvm_tests, "require_file", side_effect=require),
            self.assertRaisesRegex(
                common.ScriptError,
                "Azure Linux guest does not support",
            ),
        ):
            microvm_tests.run(args)

    def test_debug_kernel_runs_the_same_host_restore_scenarios_on_vmlinux_debug(
        self,
    ):
        def require(path: Path, _description: str) -> Path:
            return path

        dispatch = {
            "smp": "run_smp",
            "smp-snapshot": "run_smp_snapshot",
            "restore-processors": "run_restore_processors",
            "restore-downtime": "run_restore_downtime",
        }
        self.assertEqual(tuple(dispatch), microvm_tests.DEBUG_KERNEL_SCENARIOS)
        with tempfile.TemporaryDirectory() as temporary:
            build = Path(temporary)
            config = build / "vmlinux-debug.config"
            config.write_text(
                "CONFIG_SOFTLOCKUP_DETECTOR=y\nCONFIG_DETECT_HUNG_TASK=y\n",
                encoding="utf-8",
            )
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "kvm",
                    "--debug-kernel",
                    "--processors",
                    "2",
                    "--output-dir",
                    str(build / "logs"),
                ]
            )
            with ExitStack() as stack:
                stack.enter_context(
                    patch.object(microvm_tests, "validate_openvmm_test_backend")
                )
                stack.enter_context(
                    patch.object(microvm_tests, "require_file", side_effect=require)
                )
                stack.enter_context(
                    patch.object(
                        microvm_tests,
                        "artifact_path",
                        side_effect=build.joinpath,
                    )
                )
                runs = {
                    scenario: stack.enter_context(patch.object(microvm_tests, runner))
                    for scenario, runner in dispatch.items()
                }
                self.assertEqual(microvm_tests.run(args), 0)
                for scenario, run in runs.items():
                    with self.subTest(scenario=scenario):
                        run.assert_called()
                        self.assertEqual(run.call_args.args[1], build / "vmlinux-debug")
                header = _read_report(build / "logs" / microvm_durations.REPORT_NAME)[0]
                self.assertEqual(
                    (header["kernel"], header["scenarios"]),
                    ("debug", list(microvm_tests.DEBUG_KERNEL_SCENARIOS)),
                )
                config.write_text("CONFIG_DETECT_HUNG_TASK=y\n", encoding="utf-8")
                with self.assertRaisesRegex(
                    common.ScriptError, "lacks CONFIG_SOFTLOCKUP_DETECTOR=y"
                ):
                    microvm_tests.run(args)

    def test_runner_passes_processor_counts_to_the_restore_scenarios(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--scenario",
                    "smp-snapshot",
                    "--scenario",
                    "restore-processors",
                    "--scenario",
                    "platform-restore-processors",
                    "--scenario",
                    "time-abi-conformance",
                    "--processors",
                    "2",
                    "4",
                    "--output-dir",
                    str(output_dir),
                ]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_smp_snapshot") as smp_snapshot,
                patch.object(microvm_tests, "run_restore_processors") as processors,
                patch.object(
                    microvm_tests, "run_platform_restore_processors"
                ) as platform_processors,
                patch.object(microvm_tests, "run_time_abi_conformance") as conformance,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
        for run in (smp_snapshot, processors, platform_processors):
            run.assert_called_once()
            self.assertEqual(run.call_args.args[4], [2, 4])
            self.assertEqual(run.call_args.kwargs["output_dir"], output_dir)
        # The exhaustive check runs once, on the most CPUs requested.
        conformance.assert_called_once()
        self.assertEqual(conformance.call_args.args[4], 4)
        with self.assertRaises(SystemExit), patch("sys.stderr"):
            nvx.parse_args(
                ["test-microvm", "--backend", "kvm", "--scenario", "restore-tsc-sync"]
            )

    def test_runner_dispatches_console_exit_for_each_requested_cpu_count(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = argparse.Namespace(
                backend="kvm",
                guest="alpine",
                scenario=["console-exit", "console-exit"],
                processors=[1, 2, 2, 4, 8],
                memory_mib=128,
                timeout=40.0,
                output_dir=Path(temporary),
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_console_exit") as run,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
        self.assertEqual([call.args[4] for call in run.call_args_list], [1, 2, 4, 8])

    def test_runner_flushes_each_progress_line_before_its_scenario(self):
        # CI timestamps each log line when it leaves the process, so every
        # scenario's progress line must leave stdout's buffer before the
        # scenario starts (#694).
        class FlushRecorder(io.StringIO):
            flushed = ""

            def flush(self) -> None:
                super().flush()
                self.flushed = self.getvalue()

        def require(path: Path, _description: str) -> Path:
            return path

        stdout = FlushRecorder()
        progress: list[str] = []

        def scenario(*_args: object, **_kwargs: object) -> None:
            self.assertEqual(stdout.flushed, stdout.getvalue())
            progress.append(stdout.flushed.splitlines()[-1])

        scenarios = (
            *microvm_tests.MICROVM_TEST_SCENARIOS,
            *microvm_tests.MICROVM_EXPLICIT_SCENARIOS,
        )
        with tempfile.TemporaryDirectory() as temporary, ExitStack() as stack:
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "kvm",
                    *(f"--scenario={scenario}" for scenario in scenarios),
                    "--guest-test-elf",
                    "guest-libtest",
                    "--processors",
                    "1",
                    "2",
                    "--output-dir",
                    temporary,
                ]
            )
            stack.enter_context(
                patch.object(microvm_tests, "validate_openvmm_test_backend")
            )
            stack.enter_context(
                patch.object(microvm_tests, "require_file", side_effect=require)
            )
            for name in _scenario_runners():
                stack.enter_context(
                    patch.object(microvm_tests, name, side_effect=scenario)
                )
            stack.enter_context(redirect_stdout(stdout))
            self.assertEqual(microvm_tests.run(args), 0)

        # console-exit, smp, and smp-lapic run once per processor count.
        self.assertEqual(len(progress), len(scenarios) + 3)
        for line in progress:
            self.assertRegex(line, r"^Running .+ on OpenVMM/kvm$")

    def test_runner_reports_every_scenario_execution(self):
        def require(path: Path, _description: str) -> Path:
            return path

        scenarios = (
            *microvm_tests.MICROVM_TEST_SCENARIOS,
            *microvm_tests.MICROVM_EXPLICIT_SCENARIOS,
        )
        with tempfile.TemporaryDirectory() as temporary, ExitStack() as stack:
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    *(f"--scenario={scenario}" for scenario in scenarios),
                    "--guest-test-elf",
                    "guest-libtest",
                    "--processors",
                    "2",
                    "1",
                    "2",
                    "--output-dir",
                    temporary,
                ]
            )
            stack.enter_context(
                patch.object(microvm_tests, "validate_openvmm_test_backend")
            )
            stack.enter_context(
                patch.object(microvm_tests, "require_file", side_effect=require)
            )
            for name in _scenario_runners():
                stack.enter_context(patch.object(microvm_tests, name))
            stack.enter_context(redirect_stdout(io.StringIO()))
            self.assertEqual(microvm_tests.run(args), 0)
            records = _read_report(Path(temporary) / microvm_durations.REPORT_NAME)

        header, setup, *executions, teardown = records
        self.assertEqual(header["record"], "run")
        self.assertEqual(
            (header["guest"], header["backend"], header["kernel"]),
            ("alpine", "whp", "default"),
        )
        self.assertEqual(header["processors"], [2, 1])
        self.assertEqual(header["scenarios"], list(scenarios))
        self.assertEqual((setup["record"], setup["outcome"]), ("setup", "passed"))
        self.assertEqual(
            (teardown["record"], teardown["outcome"]), ("teardown", "passed")
        )
        # Each execution names the processor counts that it covers, if any.
        expected: list[tuple[str, list[int] | None]] = []
        for scenario in scenarios:
            if scenario in ("console-exit", "smp", "smp-lapic"):
                expected.extend((scenario, [processors]) for processors in (2, 1))
            elif scenario in (
                "smp-snapshot",
                "restore-processors",
                "platform-restore-processors",
            ):
                expected.append((scenario, [2, 1]))
            elif scenario == "time-abi-conformance":
                expected.append((scenario, [2]))
            else:
                expected.append((scenario, None))
        self.assertCountEqual(
            [(record["scenario"], record["processors"]) for record in executions],
            expected,
        )
        for record in executions:
            self.assertEqual(
                (record["record"], record["guest"], record["backend"]),
                ("scenario", "alpine", "whp"),
            )
            self.assertEqual(
                (record["kernel"], record["outcome"], record["error"]),
                ("default", "passed", None),
            )
        # The spans follow one another, so they add up to the run's time.
        for record, following in itertools.pairwise(records[1:]):
            started = datetime.fromisoformat(record["started_at"][:-1])
            ended = datetime.fromisoformat(following["started_at"][:-1])
            self.assertAlmostEqual(
                (ended - started).total_seconds(), record["seconds"], delta=0.002
            )

    def test_runner_report_keeps_the_executions_before_a_failure(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "mshv",
                    "--scenario",
                    "virtio-net",
                    "--scenario",
                    "lifecycle",
                    "--output-dir",
                    temporary,
                ]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_lifecycle"),
                patch.object(
                    microvm_tests,
                    "run_virtio_net",
                    side_effect=RuntimeError("no virtio-net marker"),
                ),
                redirect_stdout(io.StringIO()),
                self.assertRaisesRegex(RuntimeError, "no virtio-net marker"),
            ):
                microvm_tests.run(args)
            records = _read_report(Path(temporary) / microvm_durations.REPORT_NAME)

        error = "RuntimeError: no virtio-net marker"
        self.assertEqual(
            [
                (record["record"], record.get("scenario"), record.get("outcome"))
                for record in records
            ],
            [
                ("run", None, None),
                ("setup", None, "passed"),
                ("scenario", "lifecycle", "passed"),
                ("scenario", "virtio-net", "failed"),
                ("teardown", None, "failed"),
            ],
        )
        self.assertEqual(
            [record.get("error") for record in records],
            [None, None, None, error, error],
        )


class LayeredBootScenarioTests(unittest.TestCase):
    def _run(
        self, *, ignored: bool = False, wrong_name: bool = False
    ) -> list[list[str]]:
        commands: list[list[str]] = []
        scripts: list[str] = []

        class FakeProcess:
            def __init__(
                self, command: list[str], _path: Path, **options: object
            ) -> None:
                self.command = command
                commands.append(command)
                self.options = options

            def __enter__(self) -> "FakeProcess":
                return self

            def __exit__(self, *_exception: object) -> None:
                pass

            def wait_for(self, marker: bytes, _timeout: float) -> None:
                if marker != b"# ":
                    raise AssertionError(marker)

            def send_bytes(self, data: bytes) -> None:
                scripts.append(data.decode())

            def wait(self, _timeout: float) -> openvmm_process.OpenvmmProcessResult:
                script = scripts[-1]
                report_path = Path(
                    self.command[self.command.index("--microvm-report") + 1]
                )
                report_path.write_text("{}", encoding="utf-8")
                found = re.search(r"--exact (guest::init::boot::tests::\w+)", script)
                if found is None:
                    raise AssertionError(script)
                name = "another_test" if wrong_name else found.group(1)
                result = (
                    "test result: ok. 0 passed; 0 failed; 1 ignored;"
                    if ignored
                    else "test result: ok. 1 passed; 0 failed; 0 ignored;"
                )
                return openvmm_process.OpenvmmProcessResult(
                    0,
                    (
                        f"test {name} ... ok\n{result}\n"
                        "NVX-GUEST-RESOURCES online=1 memtotal_kib=500000 kernel_memory=524288K\n"
                    ).encode(),
                )

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            elf, distro, scratch = (
                root / name for name in ("test-elf", "distro", "scratch")
            )
            for path in (elf, distro, scratch):
                path.write_bytes(b"owned unit fixture")
            output = root / "logs"
            output.mkdir()
            artifacts = microvm_tests.WorkloadArtifacts(
                distro, "1af08ed4-4bd0-41a3-a6c1-7f6a90d4345b", scratch
            )
            with (
                patch.object(microvm_tests, "check_static_executables") as check_elf,
                patch.object(
                    microvm_tests, "load_workload_artifacts", return_value=artifacts
                ),
                patch.object(microvm_tests, "OpenvmmProcess", FakeProcess),
                patch.object(microvm_tests, "_read_outcome_report") as report,
                patch.object(microvm_tests, "check_run_report") as check_report,
            ):
                microvm_tests.run_layered_boot(
                    Path("openvmm"),
                    Path("Image"),
                    Path("initrd"),
                    "whp",
                    test_elf=elf,
                    timeout=30,
                    output_dir=output,
                    architecture="aarch64",
                )
                check_elf.assert_called_once_with([elf], expected_machine=183)
                self.assertEqual(report.call_count, 4)
                self.assertEqual(check_report.call_count, 4)
            self.assertEqual(len(list(output.glob("*.inputs.json"))), 4)
        self.assertEqual(len(commands), 4)
        self.assertEqual(
            len(
                {
                    Path(command[command.index("--microvm-report") + 1]).name
                    for command in commands
                }
            ),
            4,
        )
        for command, script in zip(commands, scripts, strict=True):
            self.assertEqual(command[command.index("--processors") + 1], "1")
            self.assertEqual(command[command.index("--memory") + 1], "512M")
            self.assertEqual(
                command[command.index("--microvm-control-console") + 1], "none"
            )
            self.assertIn("rdinit=/bin/sh", command[command.index("--cmdline") + 1])
            self.assertNotIn("--restore-snapshot", command)
            self.assertIn("NVX_LAYERED_BOOT_TEST=1", script)
            self.assertIn(
                "--ignored --exact guest::init::boot::tests::layered_cold_boot_", script
            )
            self.assertIn("/sbin/nvx-time boot", script)
            self.assertIn("/sbin/nvx-time status", script)
        return commands

    def test_explicit_fixture_keeps_both_real_tests_and_separate_roots(self):
        commands = self._run()
        scratch = [
            command
            for command in commands
            if "nvx_scratch=" in command[command.index("--cmdline") + 1]
        ]
        ram = [command for command in commands if command not in scratch]
        self.assertEqual(len(scratch), 2)
        self.assertEqual(len(ram), 2)
        self.assertTrue(
            all(command.count("--microvm-sandbox-block") == 2 for command in scratch)
        )
        self.assertTrue(
            all(
                microvm_tests.SCRATCH_UPPER_TOKEN
                in command[command.index("--cmdline") + 1].split()
                for command in scratch
            )
        )
        self.assertTrue(
            all(command.count("--microvm-sandbox-block") == 1 for command in ram)
        )
        self.assertEqual(sum("--mount-aggregate" in command for command in commands), 2)
        self.assertEqual(sum("--mount" in command for command in commands), 2)
        self.assertIn("layered-boot", microvm_tests.MICROVM_EXPLICIT_SCENARIOS)
        self.assertNotIn("layered-boot", microvm_tests.MICROVM_TEST_SCENARIOS)
        self.assertIn("layered-boot", microvm_tests.COLD_EXPLICIT_SCENARIOS)
        self.assertNotIn("layered-boot", microvm_tests.COLD_ONLY_SCENARIOS)

    def test_an_ignored_test_is_not_an_executed_pass(self):
        with self.assertRaisesRegex(RuntimeError, "did not execute and pass"):
            self._run(ignored=True)

    def test_a_different_test_name_is_not_the_requested_test(self):
        with self.assertRaisesRegex(RuntimeError, "did not execute and pass"):
            self._run(wrong_name=True)


class RawArmEvidenceTests(unittest.TestCase):
    def test_explicit_arm_capture_binds_inputs_and_requests_a_fresh_report(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            executable = root / "openvmm.exe"
            kernel = root / "Image"
            initrd = root / "initramfs.cpio.gz"
            for path in (executable, kernel, initrd):
                path.write_bytes(path.name.encode())
            command = [
                str(executable),
                "--kernel",
                str(kernel),
                f"--initrd={initrd}",
            ]
            log = root / "evidence" / "guest.log"
            captured = benchmark.prepare_arm_vm_evidence(command, log, "aarch64")
            self.assertEqual(list(captured[:-2]), command)
            self.assertEqual(captured[-2], "--microvm-report")
            report = Path(captured[-1])
            self.assertEqual(report.parent, log.parent)
            self.assertFalse(report.exists())
            record = json.loads(next(log.parent.glob("*.launch.json")).read_bytes())
            self.assertEqual(record["command"], captured)
            self.assertEqual(record["report_path"], str(report))
            for role, path in (
                ("executable", executable),
                ("kernel", kernel),
                ("initrd", initrd),
            ):
                self.assertEqual(
                    record["inputs"][role],
                    {
                        "path": str(path.resolve()),
                        "sha256": benchmark.sha256_file(path),
                    },
                )
            again = benchmark.prepare_arm_vm_evidence(command, log, "aarch64")
            self.assertNotEqual(again[-1], captured[-1])

    def test_capture_preserves_x86_and_scenario_owned_report_commands(self):
        with tempfile.TemporaryDirectory() as temporary:
            log = Path(temporary) / "evidence" / "guest.log"
            command = ["openvmm", "--kernel", "deliberately-missing"]
            self.assertIs(
                benchmark.prepare_arm_vm_evidence(command, log, "x86_64"), command
            )
            for report in (
                ["--microvm-report", "scenario-owned.json"],
                ["--microvm-report=scenario-owned.json"],
            ):
                owned = [*command, *report]
                self.assertIs(
                    benchmark.prepare_arm_vm_evidence(owned, log, "aarch64"), owned
                )
            self.assertFalse(log.parent.exists())


class LayeredBootBootstrapTests(unittest.TestCase):
    def setUp(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        self.shell = shell
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        device = shlex.quote((Path(temporary.name) / "device").as_posix())
        probe = subprocess.run(
            [
                shell,
                "-c",
                f"ln -s /dev/null {device} && [ -c {device} ] && : >{device}",
            ],
            text=True,
            capture_output=True,
            timeout=10,
        )
        if probe.returncode:
            self.skipTest(
                "POSIX character-device link/open is unavailable: " + probe.stderr
            )

    def _run(
        self, failed: str = "", *, architecture: str = "aarch64", fallback: bool = False
    ) -> tuple[subprocess.CompletedProcess[str], list[str]]:
        rendered = microvm_tests._render_script(
            "layered-boot.sh.in",
            TEST_ELF="/test-elf",
            TEST_NAME="test",
            RESOURCE_SCRIPT=":",
        )
        # Stop before kernel settings or guest programs could touch the host.
        bootstrap = rendered.split(
            "\nif [ -e /proc/sys/kernel/modules_disabled ]; then", 1
        )[0]
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            device = shlex.quote((root / "nvx-platform").as_posix())
            mounts = root / "mounts"
            script = (
                f"uname() {{ echo {shlex.quote(architecture)}; }}\n"
                "expose_device() {\n"
                f"  ln -s /dev/null {device} && [ -c {device} ] && : >{device} "
                "|| return 89\n"
                "  echo DEVICE-READY\n"
                "}\n"
                "mount() {\n"
                f"  printf '%s\\n' \"$2\" >>{shlex.quote(mounts.as_posix())}\n"
                '  if [ "$2" = devtmpfs ]; then\n'
                f"    {'return 1' if fallback else 'expose_device'}\n"
                "    return\n"
                "  fi\n"
                f'  [ "$2" != {shlex.quote(failed)} ]\n'
                "}\n"
                "mdev() { expose_device; }\n"
                "stat() { echo tmpfs; }\n"
                "test_exit() {\n"
                f"  device={device if architecture == 'aarch64' else '/dev/null'}\n"
                '  [ -c "$device" ] && : >"$device" || {\n'
                "    echo PLATFORM-DEVICE-MISSING\n"
                "    return 89\n"
                "  }\n"
                '  echo "EXIT $1"\n'
                '  exit "$1"\n'
                "}\n"
                + bootstrap.replace("/bin/busybox uname", "uname").replace(
                    "/sbin/nvx-exit", "test_exit"
                )
                + "\necho CONTINUED\n"
            )
            result = subprocess.run(
                [self.shell, "-c", script],
                text=True,
                capture_output=True,
                timeout=10,
            )
            return result, mounts.read_text(encoding="utf-8").splitlines()

    def test_arm_early_failures_expose_a_character_device_before_shutdown(self):
        for failed in ("proc", "sysfs"):
            for fallback in (False, True):
                with self.subTest(filesystem=failed, mdev_fallback=fallback):
                    result, mounts = self._run(failed, fallback=fallback)
                    self.assertEqual(
                        result.returncode, 1, result.stdout + result.stderr
                    )
                    self.assertEqual(result.stdout, "DEVICE-READY\nEXIT 1\n")
                    self.assertIn(f"BOOTSTRAP-FAIL {failed}", result.stderr)
                    self.assertEqual(mounts.count("devtmpfs"), 1)

    def test_successful_bootstrap_keeps_the_normal_mount_order(self):
        for architecture in ("x86_64", "aarch64"):
            with self.subTest(architecture=architecture):
                result, mounts = self._run(architecture=architecture)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(result.stdout, "DEVICE-READY\nCONTINUED\n")
                self.assertEqual(
                    mounts, ["proc", "sysfs", "devtmpfs", "tmpfs", "tmpfs"]
                )

    def test_x86_early_failure_does_not_add_an_arm_device_mount(self):
        for failed in ("proc", "sysfs"):
            with self.subTest(filesystem=failed):
                result, mounts = self._run(failed, architecture="x86_64")
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertEqual(result.stdout, "EXIT 1\n")
                self.assertNotIn("devtmpfs", mounts)


if __name__ == "__main__":
    unittest.main()
