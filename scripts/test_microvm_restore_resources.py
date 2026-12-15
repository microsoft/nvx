#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import itertools
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import cast
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).parent))
from microvm_testing import (  # noqa: E402
    posix_shell as _posix_shell,
)
from microvm_testing import (
    restore_status_output as _restore_status_output,
)
from microvm_testing import (
    warp_probe_output as _warp_probe_output,
)
from nvx_tools import (  # noqa: E402
    benchmark,
    microvm_tests,
    time_abi,
)


def _vp_binding_profile(vp_indices: list[int]) -> bytes:
    fields = "duration_ns=1 process_elapsed_ns=2 pid=3"
    phases = [
        "vp_bind_bsp" if index == 0 else f"vp_bind_ap_{index}" for index in vp_indices
    ]
    lines = [
        f"OPENVMM_SNAPSHOT_PROFILE_V1 operation=startup phase={phase} "
        f"exclusive=0 {fields}"
        for phase in phases
    ]
    lines.append(
        "OPENVMM_SNAPSHOT_PROFILE_V1 operation=startup phase=vp_thread_bind "
        f"exclusive=1 {fields}"
    )
    return "".join(f"{line}\r\n" for line in lines).encode()


def _restore_target(command: list[str]) -> int | None:
    if "--restore-processors" not in command:
        return None
    return int(command[command.index("--restore-processors") + 1])


def _restore_processors_measure(
    backend: str,
    *,
    mshv_prefix: bool = True,
    warp_offset_ns: int = 40,
    capacity: int = 8,
    prefix: bytes = b"",
) -> MagicMock:
    def measure(command: list[str], **kwargs: object) -> None:
        target = _restore_target(command)
        online = 1 if target is None else target
        vp_count = capacity
        if mshv_prefix and backend == "mshv" and target is not None:
            vp_count = target
        log_path = cast(Path, kwargs["log_path"])
        log_path.parent.mkdir(parents=True, exist_ok=True)
        log_path.write_bytes(
            prefix
            + f"NVX-RESTORE-PROCESSORS-OK count={online}\r\n".encode()
            + _warp_probe_output(online, offset_ns=warp_offset_ns)
            # The snapshot's guest booted with one online CPU.
            + _restore_status_output(backend, online, boot_cpus=1)
            + benchmark.RESTORE_MARKER
            + b"\r\n"
            + _vp_binding_profile(list(range(vp_count)))
        )

    return MagicMock(side_effect=measure)


class RestoreResourcesTests(unittest.TestCase):
    def test_restore_processors_uses_capacity_eight_and_each_target(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary) / "logs"
            measure_once = _restore_processors_measure("mshv")
            with (
                patch.object(
                    microvm_tests,
                    "workload_boot_command",
                    return_value=["openvmm", "boot"],
                ) as workload_boot_command,
                patch.object(microvm_tests, "capture_snapshot") as capture_snapshot,
                patch.object(microvm_tests, "measure_once", measure_once),
                patch.object(
                    microvm_tests,
                    "_snapshot_fingerprint",
                    return_value=("manifest", "state", "memory"),
                ),
            ):
                microvm_tests.run_restore_processors(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initrd"),
                    "mshv",
                    [1, 2, 4, 8],
                    memory_mib=128,
                    timeout=60,
                    output_dir=output_dir,
                )
            logs = sorted(path.name for path in output_dir.iterdir())

        self.assertEqual(workload_boot_command.call_args.kwargs["processors"], 8)
        self.assertEqual(
            workload_boot_command.call_args.args[5], "quiet loglevel=0 maxcpus=1"
        )
        self.assertEqual(capture_snapshot.call_args.kwargs["processors"], 1)
        self.assertEqual(measure_once.call_count, 5)
        self.assertTrue(
            all(
                entry.kwargs["guest_exit_prequeued"]
                for entry in measure_once.call_args_list
            )
        )
        self.assertTrue(
            all(
                entry.kwargs["environment"][benchmark.SNAPSHOT_PROFILE_ENV] == "1"
                for entry in measure_once.call_args_list
            )
        )
        self.assertEqual(
            [_restore_target(entry.args[0]) for entry in measure_once.call_args_list],
            [1, 2, 4, 8, None],
        )
        # Each restore runs to the end of its post-restore script, so the log
        # holds the processor check and the warp probe for every CPU.
        for entry in measure_once.call_args_list:
            self.assertEqual(entry.kwargs["marker"], benchmark.RESTORE_MARKER)
            self.assertEqual(
                entry.kwargs["failure_marker"], b"NVX-RESTORE-PROCESSORS-FAIL"
            )
        script = capture_snapshot.call_args.kwargs["post_restore_script"]
        self.assertEqual(
            script,
            microvm_tests._read_script("restore-processors.sh")
            + time_abi.warp_probe_script()
            + time_abi.status_script(),
        )
        self.assertEqual(
            logs,
            [
                "restore-processors-1.log",
                "restore-processors-2.log",
                "restore-processors-4.log",
                "restore-processors-8.log",
                "restore-processors-untargeted.log",
            ],
        )

    def test_restore_processors_rejects_full_capacity_mshv_prefix(self):
        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(microvm_tests, "capture_snapshot"),
                patch.object(
                    microvm_tests,
                    "measure_once",
                    _restore_processors_measure("mshv", mshv_prefix=False),
                ),
                patch.object(
                    microvm_tests,
                    "_snapshot_fingerprint",
                    return_value=("manifest", "state", "memory"),
                ),
            ):
                with self.assertRaisesRegex(
                    RuntimeError,
                    r"restore target 2 bound VPs \[0, 1, 2, 3, 4, 5, 6, 7\] on mshv; "
                    r"expected exactly VPs 0\.\.1 of capacity 8",
                ):
                    microvm_tests.run_restore_processors(
                        Path("openvmm"),
                        Path("vmlinux"),
                        Path("initrd"),
                        "mshv",
                        [2],
                        memory_mib=128,
                        timeout=60,
                        output_dir=Path(temporary),
                    )

    def test_restore_processors_requires_full_capacity_off_mshv(self):
        for backend in ("kvm", "whp"):
            with self.subTest(backend=backend):
                with tempfile.TemporaryDirectory() as temporary:

                    def measure(
                        command: list[str], backend: str = backend, **kwargs: object
                    ) -> None:
                        log_path = cast(Path, kwargs["log_path"])
                        log_path.write_bytes(
                            b"NVX-RESTORE-PROCESSORS-OK count=2\r\n"
                            + _warp_probe_output(2)
                            + _restore_status_output(backend, 2, boot_cpus=1)
                            + _vp_binding_profile([0, 1])
                        )

                    with (
                        patch.object(microvm_tests, "capture_snapshot"),
                        patch.object(
                            microvm_tests, "measure_once", side_effect=measure
                        ),
                        patch.object(
                            microvm_tests,
                            "_snapshot_fingerprint",
                            return_value=("manifest", "state", "memory"),
                        ),
                    ):
                        with self.assertRaisesRegex(
                            RuntimeError,
                            rf"restore target 2 bound VPs \[0, 1\] on {backend}; "
                            r"expected exactly VPs 0\.\.7 of capacity 8",
                        ):
                            microvm_tests.run_restore_processors(
                                Path("openvmm"),
                                Path("vmlinux"),
                                Path("initrd"),
                                backend,
                                [2],
                                memory_mib=128,
                                timeout=60,
                                output_dir=Path(temporary),
                            )

    def test_restore_vp_bindings_require_one_complete_record_set(self):
        profile = _vp_binding_profile([0, 1])
        self.assertEqual(microvm_tests._restore_vp_bindings(profile), [0, 1])
        self.assertEqual(
            microvm_tests._restore_vp_bindings(b"guest output\n" + profile),
            [0, 1],
        )
        self.assertEqual(
            microvm_tests._restore_vp_bindings(
                profile.replace(
                    b"operation=startup phase=vp_thread_bind",
                    b"phase=vp_thread_bind operation=startup",
                )
            ),
            [0, 1],
        )
        self.assertEqual(
            microvm_tests._restore_vp_bindings(
                profile + profile.replace(b"operation=startup", b"operation=restore")
            ),
            [0, 1],
        )
        microvm_tests._check_restore_vp_bindings(profile, "mshv", target=2, capacity=8)
        with self.assertRaisesRegex(RuntimeError, r"bound VPs \[0, 1, 1\]"):
            microvm_tests._check_restore_vp_bindings(
                _vp_binding_profile([0, 1, 1]), "mshv", target=2, capacity=8
            )
        with self.assertRaisesRegex(RuntimeError, r"untargeted restore bound VPs"):
            microvm_tests._check_restore_vp_bindings(
                profile, "mshv", target=None, capacity=8
            )
        with self.assertRaisesRegex(RuntimeError, r"found 0"):
            microvm_tests._restore_vp_bindings(b"")
        with self.assertRaisesRegex(RuntimeError, r"found 2"):
            microvm_tests._restore_vp_bindings(profile + profile)
        with self.assertRaisesRegex(RuntimeError, r"malformed VP binding"):
            microvm_tests._restore_vp_bindings(
                profile.replace(b"vp_bind_ap_1", b"vp_bind_ap_x")
            )
        with self.assertRaises(ValueError):
            microvm_tests._restore_vp_bindings(
                profile.replace(b"exclusive=0", b"exclusive=2")
            )

    def test_restore_processors_script_checks_activation_without_the_kernel_log(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")

        script = microvm_tests._read_script("restore-processors.sh").replace(
            "nvx-exit", "nvx_exit"
        )
        self.assertNotIn("dmesg", script)
        for online, expected_status in (("0-3", 0), ("0-2", 93)):
            with self.subTest(online=online):
                result = subprocess.run(
                    [shell],
                    input=(
                        "getconf() { printf '4\\n'; }\n"
                        f"cat() {{ printf '%s\\n' '{online}'; }}\n"
                        'taskset() { printf "%s\\n" "$2"; }\n'
                        'nvx_exit() { printf "NVX-EXIT %s\\n" "$1"; }\n' + script
                    ),
                    text=True,
                    capture_output=True,
                    timeout=5,
                    check=False,
                )

                self.assertEqual(result.returncode, expected_status, result.stderr)
                if expected_status == 0:
                    self.assertIn(
                        "NVX-RESTORE-PROCESSOR-OK count=4 cpu=3", result.stdout
                    )
                    self.assertIn("NVX-RESTORE-PROCESSORS-OK count=4", result.stdout)
                    self.assertNotIn("NVX-EXIT", result.stdout)
                else:
                    self.assertIn(
                        "NVX-RESTORE-PROCESSORS-FAIL expected=0-3 actual=0-2",
                        result.stdout,
                    )
                    # A failed check powers the guest off with its status.
                    self.assertIn("NVX-EXIT 93", result.stdout)
                    self.assertNotIn("NVX-RESTORE-PROCESSORS-OK", result.stdout)

    def test_restore_processors_fail_fast_and_record_time_abi_logs(self):
        measure = _restore_processors_measure("mshv")
        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(microvm_tests, "capture_snapshot") as capture,
                patch.object(microvm_tests, "measure_once", measure),
                patch.object(
                    microvm_tests,
                    "_snapshot_fingerprint",
                    return_value=("manifest", "state", "memory"),
                ),
            ):
                microvm_tests.run_restore_processors(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initrd"),
                    "mshv",
                    [2, 8],
                    memory_mib=128,
                    timeout=60,
                    output_dir=Path(temporary),
                )

        command = capture.call_args.args[0]
        # No test-only CPU feature mask and no clock tuning on the command line.
        self.assertEqual(
            command[command.index("--cmdline") + 1], "quiet loglevel=0 maxcpus=1"
        )
        self.assertEqual(measure.call_count, 3)
        for entry in measure.call_args_list:
            self.assertEqual(
                entry.kwargs["failure_marker"],
                b"NVX-RESTORE-PROCESSORS-FAIL",
            )
            environment = entry.kwargs["environment"]
            self.assertEqual(
                environment["OPENVMM_LOG"],
                "off,openvmm_core::worker::dispatch::time_abi=info",
            )
            self.assertEqual(environment[benchmark.SNAPSHOT_PROFILE_ENV], "1")

    def test_restore_processors_require_the_count_and_a_passing_warp_probe(self):
        def wrong_count(command: list[str], **kwargs: object) -> None:
            _restore_processors_measure("kvm")(command, **kwargs)
            log_path = cast(Path, kwargs["log_path"])
            log_path.write_bytes(
                log_path.read_bytes().replace(
                    b"PROCESSORS-OK count=4", b"PROCESSORS-OK count=2"
                )
            )

        cases = (
            (wrong_count, "restore target 4 did not report"),
            (
                _restore_processors_measure("kvm", warp_offset_ns=1500),
                "restore target 4: cross-vCPU clock skew check failed in round 1: "
                "max_abs_offset_ns=1500 exceeds 1000",
            ),
        )
        for measure, message in cases:
            with self.subTest(message=message):
                with tempfile.TemporaryDirectory() as temporary:
                    with (
                        patch.object(microvm_tests, "capture_snapshot"),
                        patch.object(
                            microvm_tests, "measure_once", side_effect=measure
                        ),
                        patch.object(
                            microvm_tests,
                            "_snapshot_fingerprint",
                            return_value=("manifest", "state", "memory"),
                        ),
                        self.assertRaisesRegex(RuntimeError, message),
                    ):
                        microvm_tests.run_restore_processors(
                            Path("openvmm"),
                            Path("vmlinux"),
                            Path("initrd"),
                            "kvm",
                            [4],
                            memory_mib=128,
                            timeout=60,
                            output_dir=Path(temporary),
                        )

    def test_restore_processors_report_guest_failures_with_the_target(self):
        failure = benchmark.GuestFailureReported(
            "NVX-RESTORE-PROCESSORS-FAIL expected=0-3 actual=0-2", "tail"
        )
        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(microvm_tests, "capture_snapshot"),
                patch.object(microvm_tests, "measure_once", side_effect=failure),
                patch.object(
                    microvm_tests,
                    "_snapshot_fingerprint",
                    return_value=("manifest", "state", "memory"),
                ),
            ):
                with self.assertRaises(RuntimeError) as raised:
                    microvm_tests.run_restore_processors(
                        Path("openvmm"),
                        Path("vmlinux"),
                        Path("initrd"),
                        "kvm",
                        [4],
                        memory_mib=128,
                        timeout=60,
                        output_dir=Path(temporary),
                    )

        self.assertEqual(
            str(raised.exception),
            "restore target 4: guest reported "
            "NVX-RESTORE-PROCESSORS-FAIL expected=0-3 actual=0-2\n"
            "--- OpenVMM output ---\ntail",
        )
        self.assertIs(raised.exception.__cause__, failure)

    def _run_platform_restore_processors(
        self,
        backend: str,
        processor_counts: list[int],
        output_dir: Path,
        measure_once: MagicMock,
        *,
        fingerprints: list[tuple[str, str, str, str | None]] | None = None,
    ) -> tuple[MagicMock, MagicMock, MagicMock]:
        fingerprint = ("manifest", "state", "memory", None)
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ) as workload_boot_command,
            patch.object(microvm_tests, "capture_snapshot") as capture_snapshot,
            patch.object(microvm_tests, "measure_once", measure_once),
            patch.object(
                microvm_tests,
                "_scratch_snapshot_fingerprint",
                side_effect=fingerprints or itertools.repeat(fingerprint),
            ),
            patch.object(microvm_tests, "_expect_process_failure") as expect_failure,
        ):
            microvm_tests.run_platform_restore_processors(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                backend,
                processor_counts,
                memory_mib=128,
                timeout=60,
                output_dir=output_dir,
            )
        return workload_boot_command, capture_snapshot, expect_failure

    def test_platform_restore_processors_activate_each_target_of_one_capture(self):
        def blocks(command: list[str]) -> list[str]:
            return [
                command[index + 1]
                for index, argument in enumerate(command)
                if argument == "--microvm-sandbox-block"
            ]

        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary) / "logs"
            measure_once = _restore_processors_measure(
                "mshv",
                capacity=4,
                prefix=microvm_tests.PLATFORM_POST_RESTORE_MARKER + b"\r\n",
            )
            workload_boot_command, capture_snapshot, expect_failure = (
                self._run_platform_restore_processors(
                    "mshv", [1, 2, 4, 8], output_dir, measure_once
                )
            )
            logs = sorted(path.name for path in output_dir.iterdir())

        self.assertIn(
            "platform-restore-processors", microvm_tests.MICROVM_TEST_SCENARIOS
        )
        self.assertIn(
            "platform-restore-processors", microvm_tests.SANDBOX_CONTROL_SCENARIOS
        )
        self.assertEqual(workload_boot_command.call_args.kwargs["processors"], 4)
        # A platform command line carries no tenant configuration, so the
        # boot-online count is the capture's only caller token.
        self.assertEqual(workload_boot_command.call_args.args[5], "maxcpus=1")
        capture = capture_snapshot.call_args.args[0]
        self.assertEqual(capture[capture.index("--snapshot-tier") + 1], "platform")
        capture_blocks = blocks(capture)
        self.assertEqual(len(capture_blocks), 2)
        self.assertRegex(capture_blocks[0], r"^distro:file:.+,ro$")
        self.assertRegex(capture_blocks[1], r"^scratch:file:.+(?<!,ro)$")
        self.assertEqual(capture_snapshot.call_args.kwargs["processors"], 1)
        self.assertEqual(
            capture_snapshot.call_args.kwargs["post_restore_script"],
            microvm_tests._read_script("restore-processors.sh")
            + time_abi.warp_probe_script()
            + time_abi.status_script(),
        )
        # Counts above the capacity of 4 are not restore targets.
        self.assertEqual(
            [_restore_target(entry.args[0]) for entry in measure_once.call_args_list],
            [1, 2, 4, None],
        )
        restore_scratches: list[str] = []
        for entry in measure_once.call_args_list:
            command = entry.args[0]
            self.assertEqual(command[command.index("--processors") + 1], "4")
            restore_blocks = blocks(command)
            self.assertEqual(restore_blocks[0], capture_blocks[0])
            self.assertRegex(restore_blocks[1], r"^scratch:file:.+(?<!,ro)$")
            restore_scratches.append(restore_blocks[1])
            self.assertEqual(entry.kwargs["marker"], benchmark.RESTORE_MARKER)
            self.assertTrue(entry.kwargs["guest_exit_prequeued"])
            self.assertEqual(
                entry.kwargs["environment"][benchmark.SNAPSHOT_PROFILE_ENV], "1"
            )
        self.assertNotIn(capture_blocks[1], restore_scratches)
        self.assertEqual(len(set(restore_scratches)), len(restore_scratches))
        self.assertEqual(
            [
                (_restore_target(entry.args[0]), entry.args[3])
                for entry in expect_failure.call_args_list
            ],
            [
                (0, b"restore-online VP count 0 is not supported"),
                (3, b"restore-online VP count 3 is not supported"),
                (8, b"restore-online VP count 8 exceeds VP capacity 4"),
            ],
        )
        for entry in expect_failure.call_args_list:
            self.assertEqual(
                entry.kwargs["forbidden_markers"], (benchmark.RESTORE_MARKER,)
            )
        self.assertEqual(
            logs,
            [
                "platform-restore-processors-1.log",
                "platform-restore-processors-2.log",
                "platform-restore-processors-4.log",
                "platform-restore-processors-untargeted.log",
            ],
        )

    def test_platform_restore_processors_require_the_platform_repair(self):
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError,
                r"^platform restore target 2 did not run the platform repair$",
            ):
                self._run_platform_restore_processors(
                    "kvm",
                    [2],
                    Path(temporary),
                    _restore_processors_measure("kvm", capacity=4),
                )

    def test_platform_restore_processors_check_the_mshv_prefix(self):
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError,
                r"restore target 2 bound VPs \[0, 1, 2, 3\] on mshv; "
                r"expected exactly VPs 0\.\.1 of capacity 4",
            ):
                self._run_platform_restore_processors(
                    "mshv",
                    [2],
                    Path(temporary),
                    _restore_processors_measure(
                        "mshv",
                        mshv_prefix=False,
                        capacity=4,
                        prefix=microvm_tests.PLATFORM_POST_RESTORE_MARKER + b"\r\n",
                    ),
                )

    def test_platform_restore_processors_keep_the_snapshot_intact(self):
        original = ("manifest", "state", "memory", None)
        changed = ("manifest", "state", "changed", None)
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError,
                "^a refused platform restore modified snapshot artifacts$",
            ):
                self._run_platform_restore_processors(
                    "whp",
                    [1],
                    Path(temporary),
                    _restore_processors_measure(
                        "whp",
                        capacity=4,
                        prefix=microvm_tests.PLATFORM_POST_RESTORE_MARKER + b"\r\n",
                    ),
                    # The capture, the restore of 1, the untargeted restore,
                    # and the refused restores.
                    fingerprints=[original, original, original, changed],
                )

    def test_restore_memory_reuses_one_base_snapshot_for_all_targets(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            output_dir = root / "logs"
            snapshot_memory = root / "snapshot" / "memory.bin"
            snapshot_memory.parent.mkdir()
            with snapshot_memory.open("wb") as memory:
                memory.truncate(512 * 1024 * 1024)

            def fingerprint(snapshot_path: Path) -> tuple[str, str, str]:
                return ("manifest", "state", str(snapshot_path / "memory.bin"))

            def measure(command: list[str], **kwargs: object) -> None:
                target = int(
                    command[command.index("--restore-memory") + 1].removesuffix("M")
                )
                added = (target - 512) * 1024 * 1024
                log_path = cast(Path, kwargs["log_path"])
                log_path.parent.mkdir(parents=True, exist_ok=True)
                log_path.write_bytes(
                    f"NVX-MEMORY-ONLINE-OK: added_bytes={added} "
                    "memtotal_kib=1 elapsed_us=1\n"
                    "NVX-RESTORE-MEMORY-WORKLOAD-OK\n".encode()
                )

            with (
                patch.object(
                    microvm_tests,
                    "workload_boot_command",
                    return_value=["openvmm", "boot"],
                ),
                patch.object(microvm_tests, "capture_snapshot") as capture_snapshot,
                patch.object(
                    microvm_tests, "measure_once", side_effect=measure
                ) as measure_once,
                patch.object(
                    microvm_tests,
                    "_snapshot_fingerprint",
                    side_effect=fingerprint,
                ),
                patch.object(
                    microvm_tests,
                    "require_file",
                    return_value=snapshot_memory,
                ),
            ):
                microvm_tests.run_restore_memory(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initrd"),
                    "whp",
                    timeout=60,
                    output_dir=output_dir,
                )

        capture_command = capture_snapshot.call_args.args[0]
        self.assertEqual(
            capture_command[capture_command.index("--memory-capacity") + 1],
            "2048M",
        )
        self.assertEqual(measure_once.call_count, 3)
        self.assertTrue(
            all(
                entry.kwargs["guest_exit_prequeued"]
                for entry in measure_once.call_args_list
            )
        )
        self.assertEqual(
            [
                entry.args[0][entry.args[0].index("--restore-memory") + 1]
                for entry in measure_once.call_args_list
            ],
            ["512M", "1024M", "2048M"],
        )


if __name__ == "__main__":
    unittest.main()
