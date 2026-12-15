#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import cast
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).parent))
import nvx  # noqa: E402
from microvm_testing import FALLBACK_WARNING  # noqa: E402
from microvm_testing import (
    guest_script_result as _guest_script_result,
)
from microvm_testing import (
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


def _declared(cpu_profile: bytes) -> bytes:
    """Return OpenVMM's record of the reference-time rates of a partition
    with ``cpu_profile``, on stderr."""
    return (
        b"   0.023456s  INFO openvmm_core::worker::dispatch::time_abi: time ABI "
        b'reference-time rates hypervisor="kvm" cpu_profile="' + cpu_profile + b'" '
        b"tsc_hz=0xa680b7c8 lineage_tsc_hz=0xa680b7c8 apic_hz=0x3b9aca00\n"
    )


class ProcessorTests(unittest.TestCase):
    def test_smp_worker_requires_bounded_local_timer_progress(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        worker = (
            benchmark.smp_probe_script(2)
            .split("<<'NVX_SMP_WORKER'\n", 1)[1]
            .split("\nNVX_SMP_WORKER", 1)[0]
        )
        worker = worker.replace("/proc/interrupts", "interrupts").replace(
            "timer_attempts=10000", "timer_attempts=8"
        )
        for name, initial, advanced, advance_read, actual, status, reads in (
            ("frozen", "LOC: 100 100", "LOC: 100 100", 3, 1, 88, 9),
            ("other-cpu", "LOC: 100 100", "LOC: 101 100", 3, 1, 88, 9),
            ("delayed", "LOC: 100 100", "LOC: 100 101", 4, 1, 0, 4),
            ("last-attempt", "LOC: 100 100", "LOC: 100 101", 9, 1, 0, 9),
            ("too-late", "LOC: 100 100", "LOC: 100 101", 10, 1, 88, 9),
            ("backwards", "LOC: 100 100", "LOC: 100 99", 3, 1, 88, 9),
            ("missing", "RES: 1 1", "RES: 1 1", 0, 1, 87, 2),
            ("wrong-cpu", "LOC: 100 100", "LOC: 100 101", 3, 0, 87, 0),
        ):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                (root / "interrupts").write_text(initial + "\n", encoding="ascii")
                result = subprocess.run(
                    [shell, "-s", "--", "1", "result", "1"],
                    cwd=root,
                    input=(
                        "loc_reads=0\n"
                        "trap 'echo NVX-LAPIC-READS-$loc_reads' EXIT\n"
                        f"awk() {{ echo {actual}; }}\n"
                        "read() {\n"
                        "    loc_reads=$((loc_reads + 1))\n"
                        f'    if [ "$loc_reads" -eq {advance_read} ]; then\n'
                        f"        printf '%s\\n' '{advanced}' >interrupts\n"
                        "    fi\n"
                        '    command read "$@"\n'
                        "}\n" + worker + "\n"
                    ),
                    text=True,
                    capture_output=True,
                    timeout=5,
                    check=False,
                )

                self.assertEqual(
                    result.returncode, status, result.stdout + result.stderr
                )
                self.assertIn(f"NVX-LAPIC-READS-{reads}\n", result.stdout)
                if status:
                    self.assertFalse((root / "result").exists())
                    self.assertIn(
                        "SMP-WORKER-FAIL" if name == "wrong-cpu" else "SMP-LAPIC-FAIL",
                        result.stdout,
                    )
                else:
                    self.assertEqual(
                        (root / "result").read_text(encoding="ascii").split(),
                        ["1", "101", "1"],
                    )

    def test_interrupt_readers_take_linux_7_3_rows_by_their_labels(self):
        # Linux 7.3 right-aligns each row's label in a column of at least four
        # characters, counts each row per processor, and prints the rows of
        # SPU and ERR only once they count an interrupt (kernel/irq/proc.c,
        # arch/x86/kernel/irq.c).
        def row(label: str, counts: tuple[int, ...], text: str) -> str:
            return (
                f"{label:>4}:"
                + "".join(f" {count:>10}" for count in counts)
                + f"  {text}\n"
            )

        header = " " * 12 + "CPU0       CPU1       \n"
        irqs = header + row("16", (120, 37), "IO-APIC    16-edge      virtio0")
        timers = row("NMI", (0, 0), "Non-maskable interrupts") + row(
            "LOC", (1520, 1388), "Local timer interrupts"
        )
        ipis = row("RES", (17, 25), "Rescheduling interrupts") + row(
            "CAL", (301, 288), "Function call interrupts"
        )
        quiet = irqs + timers + ipis
        noisy = (
            irqs
            + timers
            + row("SPU", (0, 3), "Spurious interrupts")
            + ipis
            + row("ERR", (1, 0), "PIC/APIC error interrupts")
        )
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")

        def reader(script: str, variable: str) -> str:
            (line,) = (
                line.strip()
                for line in script.splitlines()
                if line.strip().startswith(f"{variable}=")
                and "/proc/interrupts" in line
            )
            return line

        probe = benchmark.smp_probe_script(2)
        interrupt_map = microvm_tests._interrupt_map_script(
            len(microvm_tests.MICROVM_VIRTIO_DEVICES), capture=""
        )
        total = interrupt_map[interrupt_map.index("interrupt_total() {") :]
        total = total[: total.index("\n}\n") + 2]
        report = interrupt_map[interrupt_map.index('echo "NVX-INTERRUPT-MAP-ERRORS"') :]
        report = report[: report.index("\n# The whole map")]
        program = "\n".join(
            (
                "expected=2",
                "cpu=1",
                reader(probe, "loc_before"),
                reader(probe, "ipi"),
                reader(microvm_tests._read_script("lifecycle.sh"), "local_timer"),
                'echo "loc=$loc_before ipi=$ipi timer=$local_timer"',
                total,
                report,
            )
        ).replace("/proc/interrupts", "interrupts")
        for name, interrupts, errors in (
            ("quiet", quiet, {"err": 0, "mis": 0, "spu": 0}),
            ("noisy", noisy, {"err": 1, "mis": 0, "spu": 3}),
        ):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temporary:
                (Path(temporary) / "interrupts").write_text(
                    interrupts, encoding="ascii"
                )
                result = subprocess.run(
                    [shell, "-s"],
                    cwd=temporary,
                    input=program + "\n",
                    text=True,
                    capture_output=True,
                    timeout=10,
                    check=False,
                )

                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                # The probe's CPU 1 had 25 rescheduling and 288 function-call IPIs.
                self.assertIn("loc=1520 1388 ipi=313 timer=1520\n", result.stdout)
                self.assertEqual(
                    microvm_tests.parse_interrupt_map(result.stdout)[1], errors
                )

    def test_smp_uses_requested_processor_count(self):
        text = (
            b"NVX-SMP-PROBE-OK\r\n" + _warp_probe_output(4) + b"nvx-exit 0\r\n"
        ).decode()
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ) as boot_command,
            patch.object(
                microvm_tests,
                "smp_probe_script",
                return_value="probe\n",
            ) as smp_probe_script,
            patch.object(
                microvm_tests,
                "run_guest_script",
                return_value=_guest_script_result(text),
            ) as run_guest_script,
        ):
            microvm_tests.run_smp(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "mshv",
                4,
                memory_mib=256,
                timeout=90,
                log_path=Path("smp-4.log"),
            )

        boot_command.assert_called_once_with(
            Path("openvmm"),
            "mshv",
            Path("vmlinux"),
            Path("initrd"),
            256,
            "quiet loglevel=0",
            processors=4,
        )
        smp_probe_script.assert_called_once_with(4, exit_guest=False)
        run_guest_script.assert_called_once_with(
            ["openvmm", "boot"],
            "probe\n" + time_abi.warp_probe_script() + "nvx-exit 0\n",
            time_abi.WARP_PROBE_COMPLETION_MARKER,
            timeout=90,
            log_path=Path("smp-4.log"),
        )

    def test_smp_requires_the_probe_marker_and_a_passing_warp_probe(self):
        cases = (
            (_warp_probe_output(4).decode(), "without the SMP probe marker"),
            (
                "NVX-SMP-PROBE-OK\n" + _warp_probe_output(2).decode(),
                "measured 1 CPU pairs instead of 6",
            ),
            (
                "NVX-SMP-PROBE-OK\n" + _warp_probe_output(4, offset_ns=1001).decode(),
                "max_abs_offset_ns=1001 exceeds 1000",
            ),
        )
        for text, message in cases:
            with self.subTest(message=message):
                with patch.object(
                    microvm_tests,
                    "run_guest_script",
                    return_value=_guest_script_result(text),
                ):
                    with self.assertRaisesRegex(RuntimeError, message):
                        microvm_tests.run_smp(
                            Path("openvmm"),
                            Path("vmlinux"),
                            Path("initrd"),
                            "kvm",
                            4,
                            memory_mib=128,
                            timeout=60,
                            log_path=Path("smp-4.log"),
                        )

    def test_smp_exercises_the_counting_lapic_without_a_duplicate_scenario(self):
        # The time ABI hides TSC-deadline on every backend, so the ordinary
        # smp scenario already exercises the one-shot counting LAPIC, and no
        # default suite also runs smp-lapic (#286).
        self.assertNotIn("smp-lapic", microvm_tests.MICROVM_TEST_SCENARIOS)
        self.assertNotIn("smp-lapic", microvm_tests.DEBUG_KERNEL_SCENARIOS)
        text = (b"NVX-SMP-PROBE-OK\r\n" + _warp_probe_output(4)).decode()
        with patch.object(
            microvm_tests, "run_guest_script", return_value=_guest_script_result(text)
        ) as run:
            microvm_tests.run_smp(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "whp",
                4,
                memory_mib=128,
                timeout=60,
                log_path=Path("smp-4.log"),
            )
        command, script, marker = run.call_args.args
        self.assertEqual(command[command.index("--cmdline") + 1], "quiet loglevel=0")
        self.assertTrue(
            script.startswith(benchmark.smp_probe_script(4, exit_guest=False))
        )
        self.assertNotIn("tsc_deadline_timer", script)
        self.assertEqual(marker, time_abi.WARP_PROBE_COMPLETION_MARKER)

    def test_smp_lapic_remains_an_explicit_scenario(self):
        # #286 keeps `test-microvm --scenario smp-lapic` for local use.
        self.assertEqual(
            microvm_tests.MICROVM_EXPLICIT_SCENARIOS, ("restore-tsc-rate", "smp-lapic")
        )
        args = nvx.parse_args(
            ["test-microvm", "--backend", "kvm", "--scenario", "smp-lapic"]
        )
        self.assertEqual(args.scenario, ["smp-lapic"])

    def test_smp_lapic_asserts_the_counting_lapic_facts(self):
        rates = f"tsc_hz=2793437000 lapic_hz={time_abi.LAPIC_HZ['kvm']}"
        # The status query runs before the staged script, which prints the
        # markers.
        status = (
            f"NVX-TIME-ABI: v=1 phase=boot status=ok cpus=4 {rates} "
            "generation=0 elapsed_us=2390\r\n"
            "NVX-TIME-ABI: v=1 phase=runtime status=synchronized generation=0 "
            "discontinuities=0 offset_ns=-1200 uncertainty_ns=900 "
            "rejected_samples=0 last_sample_error=none\r\n"
            "NVX-TIME-STATUS-EXIT status=0\r\n"
        )
        counting = "NVX-SMP-LAPIC-COUNTING-OK\r\n"
        output = counting + "NVX-SMP-PROBE-OK\r\n" + _warp_probe_output(4).decode()

        def run_smp_lapic(transcript: str, output: str) -> MagicMock:
            with patch.object(
                microvm_tests,
                "run_guest_script",
                return_value=_guest_script_result(output, transcript=transcript),
            ) as run:
                microvm_tests.run_smp(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initrd"),
                    "kvm",
                    4,
                    memory_mib=128,
                    timeout=60,
                    log_path=Path("smp-lapic-4.log"),
                    counting_lapic=True,
                )
            return run

        command, script, marker = run_smp_lapic(status, output).call_args.args
        self.assertEqual(command[command.index("--cmdline") + 1], "quiet loglevel=0")
        self.assertTrue(script.startswith(microvm_tests.counting_lapic_script(4)))
        self.assertIn(benchmark.smp_probe_script(4, exit_guest=False), script)
        self.assertEqual(marker, time_abi.WARP_PROBE_COMPLETION_MARKER)
        for label, transcript, printed, message in (
            (
                "missing",
                status,
                output.replace(counting, ""),
                "without the counting-LAPIC marker",
            ),
            # Only the script's own output counts.
            (
                "before the start line",
                status + counting,
                output.replace(counting, ""),
                "without the counting-LAPIC marker",
            ),
            (
                "two CPUs",
                status.replace("cpus=4 tsc_hz", "cpus=2 tsc_hz"),
                output,
                "cpus=2 is not 4",
            ),
        ):
            with (
                self.subTest(label),
                self.assertRaisesRegex(RuntimeError, message),
            ):
                run_smp_lapic(transcript, printed)

    def test_counting_lapic_check_requires_the_counting_lapic_on_every_cpu(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        script = (
            microvm_tests.counting_lapic_script(2)
            .replace("/proc/cpuinfo", "cpuinfo")
            .replace("/sys/devices/system/clockevents/", "clockevents/")
        )
        for name, flags, devices, status, expected in (
            ("counting", "fpu tsc apic", ("lapic", "lapic"), 0, "COUNTING-OK"),
            (
                "deadline-flag",
                "fpu tsc_deadline_timer apic",
                ("lapic", "lapic"),
                89,
                "SMP-LAPIC-FAIL tsc-deadline-exposed",
            ),
            (
                "deadline-device",
                "fpu tsc apic",
                ("lapic", "lapic-deadline"),
                89,
                "SMP-LAPIC-FAIL cpu=1 clockevent=lapic-deadline",
            ),
            (
                "missing-device",
                "fpu tsc apic",
                ("lapic",),
                89,
                "SMP-LAPIC-FAIL cpu=1 clockevent=none",
            ),
        ):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                (root / "cpuinfo").write_text(
                    f"processor\t: 0\nflags\t\t: {flags}\n", encoding="ascii"
                )
                for cpu, device in enumerate(devices):
                    directory = root / "clockevents" / f"clockevent{cpu}"
                    directory.mkdir(parents=True)
                    (directory / "current_device").write_text(
                        device + "\n", encoding="ascii"
                    )
                result = subprocess.run(
                    [shell],
                    cwd=root,
                    input=script,
                    text=True,
                    capture_output=True,
                    timeout=10,
                    check=False,
                )
                self.assertEqual(
                    result.returncode, status, result.stdout + result.stderr
                )
                self.assertIn(expected, result.stdout)

    def test_smp_snapshot_runs_the_warp_probe_after_each_restore(self):
        def measure(command: list[str], **kwargs: object) -> None:
            processors = int(command[command.index("--processors") + 1])
            log_path = cast(Path, kwargs["log_path"])
            log_path.parent.mkdir(parents=True, exist_ok=True)
            log_path.write_bytes(
                _warp_probe_output(processors)
                + _restore_status_output("whp", processors)
            )

        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary) / "logs"
            with (
                patch.object(
                    microvm_tests,
                    "workload_boot_command",
                    return_value=["openvmm", "boot"],
                ),
                patch.object(
                    microvm_tests,
                    "smp_probe_script",
                    return_value="probe\n",
                ) as smp_probe_script,
                patch.object(microvm_tests, "capture_snapshot") as capture_snapshot,
                patch.object(
                    microvm_tests, "measure_once", side_effect=measure
                ) as measure_once,
                patch.object(
                    microvm_tests,
                    "_snapshot_fingerprint",
                    return_value=("manifest", "state", "memory"),
                ),
            ):
                microvm_tests.run_smp_snapshot(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initrd"),
                    "whp",
                    [1, 2, 2, 4, 8],
                    memory_mib=128,
                    timeout=60,
                    output_dir=output_dir,
                )
            logs = sorted(path.name for path in output_dir.iterdir())

        self.assertEqual(
            [call.kwargs["processors"] for call in capture_snapshot.call_args_list],
            [1, 2, 4, 8],
        )
        self.assertEqual(
            [call.args for call in smp_probe_script.call_args_list],
            [(1,), (2,), (4,), (8,)],
        )
        self.assertTrue(
            all(
                call.kwargs["post_restore_script"]
                == "probe\n" + time_abi.warp_probe_script() + time_abi.status_script()
                for call in capture_snapshot.call_args_list
            )
        )
        # The first snapshot is restored twice.
        self.assertEqual(
            [
                int(call.args[0][call.args[0].index("--processors") + 1])
                for call in measure_once.call_args_list
            ],
            [1, 1, 2, 4, 8],
        )
        for entry in measure_once.call_args_list:
            self.assertTrue(entry.kwargs["guest_exit_prequeued"])
            self.assertEqual(entry.kwargs["marker"], benchmark.RESTORE_MARKER)
            self.assertEqual(
                entry.kwargs["failure_marker"], time_abi.WARP_PROBE_FAILURE_MARKER
            )
        self.assertEqual(
            logs,
            [
                "smp-snapshot-1-restore-0.log",
                "smp-snapshot-1-restore-1.log",
                "smp-snapshot-2-restore-0.log",
                "smp-snapshot-4-restore-0.log",
                "smp-snapshot-8-restore-0.log",
            ],
        )

    def test_smp_snapshot_rejects_a_restore_without_a_passing_warp_probe(self):
        def writer(output: bytes):
            def measure(_command: list[str], **kwargs: object) -> None:
                cast(Path, kwargs["log_path"]).write_bytes(output)

            return measure

        cases = (
            (b"", "did not finish its warp probe"),
            (_warp_probe_output(4, offset_ns=5000), "max_abs_offset_ns=5000"),
            (
                _warp_probe_output(4),
                "nvx-time status did not finish before the restore checks",
            ),
            (
                _warp_probe_output(4) + _restore_status_output("kvm", 2),
                "restore marker is invalid: cpus=2 is not 4",
            ),
            (
                _warp_probe_output(4)
                + _restore_status_output("kvm", 4).replace(
                    b"generation=1", b"generation=2"
                ),
                "restore marker is invalid: generation=2 is not 1",
            ),
            (
                _warp_probe_output(4) + b"NVX-TIME-STATUS-EXIT status=0\r\n",
                "did not report an NVX-TIME-ABI restore marker",
            ),
        )
        for output, message in cases:
            with self.subTest(message=message):
                with tempfile.TemporaryDirectory() as temporary:
                    with (
                        patch.object(microvm_tests, "capture_snapshot"),
                        patch.object(
                            microvm_tests, "measure_once", side_effect=writer(output)
                        ),
                        patch.object(
                            microvm_tests,
                            "_snapshot_fingerprint",
                            return_value=("manifest", "state", "memory"),
                        ),
                        self.assertRaisesRegex(
                            RuntimeError, rf"4-vCPU SMP restore 0: .*{message}"
                        ),
                    ):
                        microvm_tests.run_smp_snapshot(
                            Path("openvmm"),
                            Path("vmlinux"),
                            Path("initrd"),
                            "kvm",
                            [4],
                            memory_mib=128,
                            timeout=60,
                            output_dir=Path(temporary),
                        )

    def _run_cpu_profile_fallback(
        self, capture_log: bytes, restore_log: bytes
    ) -> tuple[MagicMock, MagicMock]:
        """Run the CPU profile fallback scenario on KVM, with a capture and a
        restore whose OpenVMM logs are ``capture_log`` and ``restore_log``."""

        def capture(_command: list[str], _snapshot: Path, **kwargs: object) -> None:
            cast(Path, kwargs["log_path"]).write_bytes(capture_log)

        def measure(_command: list[str], **kwargs: object) -> None:
            cast(Path, kwargs["log_path"]).write_bytes(restore_log)

        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(
                    microvm_tests,
                    "workload_boot_command",
                    return_value=["openvmm", "boot"],
                ),
                patch.object(
                    microvm_tests, "capture_snapshot", side_effect=capture
                ) as capture_snapshot,
                patch.object(
                    microvm_tests, "measure_once", side_effect=measure
                ) as measure_once,
            ):
                microvm_tests.run_cpu_profile_fallback(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initrd"),
                    "kvm",
                    memory_mib=128,
                    timeout=60,
                    output_dir=Path(temporary),
                )
        return capture_snapshot, measure_once

    def test_cpu_profile_fallback_boots_and_restores_on_the_host_profile(self):
        capture_snapshot, measure_once = self._run_cpu_profile_fallback(
            FALLBACK_WARNING + _declared(b"intel.host.v1"),
            _declared(b"intel.host.v1")
            + _warp_probe_output(1)
            + _restore_status_output("kvm", 1),
        )
        # The cold boot takes the test hook, and its log keeps the CPU
        # profile's warning and the time ABI's reference-time rates beside
        # the capture's records.
        capture = capture_snapshot.call_args
        self.assertEqual(
            capture.args[0],
            [
                "openvmm",
                "boot",
                "--x-time-abi-test-hook",
                "host-cpu-unknown",
                "--snapshot-destination",
                str(capture.args[1]),
            ],
        )
        self.assertEqual(capture.kwargs["processors"], 1)
        self.assertEqual(
            capture.kwargs["post_restore_script"],
            time_abi.warp_probe_script() + time_abi.status_script(),
        )
        self.assertEqual(
            capture.kwargs["log_filter"],
            f"{benchmark.CAPTURE_LOG_FILTER},"
            "openvmm_core::worker::dispatch::cpu_profile=info,"
            "openvmm_core::worker::dispatch::time_abi=info",
        )
        # The restore takes auto, without the hook, and its log keeps the CPU
        # profile's fallback warning, which it must not log.
        restore = measure_once.call_args
        self.assertNotIn("--x-time-abi-test-hook", restore.args[0])
        self.assertNotIn("--cpu-profile", restore.args[0])
        self.assertEqual(
            restore.kwargs["environment"]["OPENVMM_LOG"],
            f"{microvm_tests.TIME_ABI_RESTORE_LOG_FILTER},"
            "openvmm_core::worker::dispatch::cpu_profile=info",
        )
        self.assertTrue(restore.kwargs["guest_exit_prequeued"])
        self.assertEqual(
            restore.kwargs["failure_marker"], time_abi.WARP_PROBE_FAILURE_MARKER
        )

    def test_cpu_profile_fallback_rejects_a_missing_or_wrong_fallback(self):
        restored = (
            _declared(b"intel.host.v1")
            + _warp_probe_output(1)
            + _restore_status_output("kvm", 1)
        )
        cases = (
            (
                _declared(b"intel.icelake-sp.v1"),
                restored,
                "CPU profile fallback cold boot: OpenVMM logged no "
                "NVX-CPU-PROFILE-FALLBACK: warning",
            ),
            (
                FALLBACK_WARNING + FALLBACK_WARNING + _declared(b"intel.host.v1"),
                restored,
                "logged 2 NVX-CPU-PROFILE-FALLBACK: warnings",
            ),
            (
                FALLBACK_WARNING.replace(
                    time_abi.CPU_PROFILE_REQUEST_URL.encode(), b"https://example.com"
                )
                + _declared(b"intel.host.v1"),
                restored,
                "the warning does not link to",
            ),
            (
                FALLBACK_WARNING + _declared(b"intel.icelake-sp.v1"),
                restored,
                r"cold boot declared CPU profiles \['intel.icelake-sp.v1'\], not "
                "intel.host.v1",
            ),
            (
                FALLBACK_WARNING + _declared(b"intel.host.v1"),
                FALLBACK_WARNING + restored,
                "CPU profile fallback restore fell back to a host profile again",
            ),
            (
                FALLBACK_WARNING + _declared(b"intel.host.v1"),
                restored.replace(b"intel.host.v1", b"intel.icelake-sp.v1"),
                r"restore declared CPU profiles \['intel.icelake-sp.v1'\], not the "
                "snapshot's intel.host.v1",
            ),
            (
                FALLBACK_WARNING + _declared(b"intel.host.v1"),
                _warp_probe_output(1),
                "CPU profile fallback restore: nvx-time status did not finish",
            ),
        )
        for capture_log, restore_log, message in cases:
            with (
                self.subTest(message=message),
                self.assertRaisesRegex(RuntimeError, message),
            ):
                self._run_cpu_profile_fallback(capture_log, restore_log)


if __name__ == "__main__":
    unittest.main()
