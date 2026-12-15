#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import io
import os
import re
import struct
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).parent))
from microvm_testing import (
    guest_script_result as _guest_script_result,
)
from microvm_testing import (
    posix_shell as _posix_shell,
)
from microvm_testing import (
    warp_probe_output as _warp_probe_output,
)
from nvx_tools import (  # noqa: E402
    microvm_tests,
    openvmm_process,
    time_abi,
)


class TimeConformanceTests(unittest.TestCase):
    # The guest's report of a kernel that keeps the time ABI's contract.
    CONTRACT = (
        "NVX-TIME-ABI-CONTRACT: current=hyperv_clocksource_tsc_page "
        'available="hyperv_clocksource_tsc_page " tsc_unstable=1 privileges=1 '
        "tsc_reliable=0"
    )

    @classmethod
    def _exhaustive_report(
        cls,
        processors: int,
        *,
        exit_status: int = 0,
        failing: tuple[str, int] | None = None,
        skip: tuple[str, int] | None = None,
    ) -> str:
        lines = ['/sbin/nvx-time exhaustive; echo "NVX-EXHAUSTIVE-EXIT status=$?"']
        failures = 0
        for cpu in range(processors):
            for check in microvm_tests.TIME_ABI_EXHAUSTIVE_CHECKS:
                if (check, cpu) == skip:
                    continue
                status, detail = "pass", ""
                if (check, cpu) == failing:
                    status, detail = "fail", "MSR 0x40000118 accepted 2"
                    failures += 1
                lines.append(
                    f"NVX-TIME-ABI-EXHAUSTIVE: v=1 check={check} cpu={cpu} "
                    f'status={status} detail="{detail}"'
                )
        lines += [
            f"NVX-TIME-ABI-EXHAUSTIVE: v=1 status={'fail' if failures else 'ok'} "
            f"cpus={processors} failures={failures}",
            f"NVX-EXHAUSTIVE-EXIT status={exit_status}",
            cls.CONTRACT,
            "NVX-EXHAUSTIVE-DONE",
        ]
        return "\r\n".join(lines) + "\r\n"

    def test_exhaustive_report_requires_every_check_on_every_cpu(self):
        report = self._exhaustive_report(4)
        microvm_tests._check_exhaustive_report(report, processors=4)
        summary = "NVX-TIME-ABI-EXHAUSTIVE: v=1 status=ok cpus=4 failures=0\r\n"
        first = "NVX-TIME-ABI-EXHAUSTIVE: v=1 check=X1 cpu=0 status=pass"
        cases = (
            (
                self._exhaustive_report(4, failing=("X4", 2), exit_status=1),
                4,
                "X4 cpu=2 failed: MSR 0x40000118 accepted 2; summary reports "
                "status=fail failures=1 for 4 vCPUs; exit status 1$",
            ),
            (
                self._exhaustive_report(4, skip=("X2", 3)),
                4,
                "X2 reported nothing for cpu 3",
            ),
            (
                self._exhaustive_report(4, skip=("X7", 2)),
                4,
                "X7 reported nothing for cpu 2",
            ),
            (
                self._exhaustive_report(2),
                4,
                "X1 reported nothing for cpu 2, 3;.*summary reports cpus=2 for 4 vCPUs",
            ),
            (self._exhaustive_report(4, exit_status=1), 4, "exit status 1$"),
            (report.replace(summary, ""), 4, "no summary line"),
            (
                report.replace(first, first + "\r\n" + first),
                4,
                "X1 reported cpu=0 twice",
            ),
            (
                report.replace("status=pass", "status=fail"),
                4,
                "X1 cpu=0 failed: ;.*; 20 more failed checks",
            ),
            (
                report.replace("v=1 check=X3 cpu=1", "v=2 check=X3 cpu=1"),
                4,
                "malformed",
            ),
            (report.replace("check=X3 cpu=1 ", "check=X3 "), 4, "malformed"),
            (
                report.replace("NVX-EXHAUSTIVE-EXIT status=0\r\n", ""),
                4,
                "printed no exit status",
            ),
            (
                "nvx-time: unknown command\r\nNVX-EXHAUSTIVE-EXIT status=2\r\n",
                8,
                "status 2 and reported nothing; the guest image does not provide",
            ),
        )
        for text, processors, message in cases:
            with self.subTest(message=message):
                with self.assertRaisesRegex(RuntimeError, message):
                    microvm_tests._check_exhaustive_report(text, processors=processors)

    def test_conformance_runs_nvx_time_exhaustive_at_the_requested_vcpus(self):
        with patch.object(
            microvm_tests,
            "run_guest_script",
            return_value=_guest_script_result(self._exhaustive_report(8)),
        ) as run:
            microvm_tests.run_time_abi_conformance(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "mshv",
                8,
                memory_mib=128,
                timeout=60,
                log_path=Path("time-abi-conformance.log"),
            )
        command, script, marker = run.call_args.args
        self.assertEqual(command[command.index("--processors") + 1], "8")
        # The exhaustive check, then the report of the contract as the guest's
        # kernel shows it.
        self.assertEqual(
            script,
            '/sbin/nvx-time exhaustive; echo "NVX-EXHAUSTIVE-EXIT status=$?"\n'
            + microvm_tests._read_script("time-abi-contract.sh")
            + "echo NVX-EXHAUSTIVE-DONE; nvx-exit 0\n",
        )
        self.assertEqual(marker, b"NVX-EXHAUSTIVE-DONE")
        # The console echoes the input line, which must not complete the run.
        self.assertFalse(microvm_tests.contains_output_line(script.encode(), marker))
        # A guest whose kernel breaks the contract fails the scenario.
        broken = self._exhaustive_report(1).replace("tsc_reliable=0", "tsc_reliable=1")
        with (
            patch.object(
                microvm_tests,
                "run_guest_script",
                return_value=_guest_script_result(broken),
            ),
            self.assertRaisesRegex(
                RuntimeError, "^time ABI contract: 1 CPUs list the tsc_reliable flag$"
            ),
        ):
            microvm_tests.run_time_abi_conformance(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                1,
                memory_mib=128,
                timeout=60,
                log_path=Path("time-abi-conformance.log"),
            )

    def test_conformance_guest_line_reports_the_check_exit_status(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        with patch.object(
            microvm_tests,
            "run_guest_script",
            return_value=_guest_script_result(self._exhaustive_report(1)),
        ) as run:
            microvm_tests.run_time_abi_conformance(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                1,
                memory_mib=128,
                timeout=60,
                log_path=Path("time-abi-conformance.log"),
            )
        # The contract's report has its own test.
        script = (
            run.call_args.args[1]
            .replace(microvm_tests._read_script("time-abi-contract.sh"), "")
            .replace("/sbin/nvx-time", "nvx_time")
            .replace("nvx-exit", "nvx_exit")
        )
        for status in (0, 1):
            with self.subTest(status=status):
                result = subprocess.run(
                    [shell],
                    input=(
                        f'nvx_time() {{ echo "nvx-time $1"; return {status}; }}\n'
                        'nvx_exit() { printf "NVX-EXIT %s\\n" "$1"; }\n' + script
                    ),
                    text=True,
                    capture_output=True,
                    timeout=5,
                    check=False,
                )
                self.assertEqual(
                    result.stdout.splitlines(),
                    [
                        "nvx-time exhaustive",
                        f"NVX-EXHAUSTIVE-EXIT status={status}",
                        "NVX-EXHAUSTIVE-DONE",
                        "NVX-EXIT 0",
                    ],
                    result.stderr,
                )

    def test_contract_report_requires_the_reference_tsc_page_alone(self):
        microvm_tests._check_contract_report(f"{self.CONTRACT}\r\n")
        # The kernel may list the jiffies, which it never selects while another
        # clocksource exists.
        listed = 'available="hyperv_clocksource_tsc_page "'
        microvm_tests._check_contract_report(
            self.CONTRACT.replace(
                listed,
                'available="hyperv_clocksource_tsc_page jiffies refined-jiffies "',
            )
        )
        cases = (
            (
                self.CONTRACT.replace(
                    "current=hyperv_clocksource_tsc_page", "current=tsc"
                ),
                "the current clocksource is 'tsc'",
            ),
            (
                self.CONTRACT.replace(
                    listed, 'available="hyperv_clocksource_tsc_page tsc acpi_pm "'
                ),
                "clocksources acpi_pm, tsc are available",
            ),
            (
                self.CONTRACT.replace(listed, 'available="jiffies "'),
                "hyperv_clocksource_tsc_page is not an available clocksource",
            ),
            (
                self.CONTRACT.replace("tsc_unstable=1", "tsc_unstable=0"),
                "the kernel did not mark the TSC unstable for running on Hyper-V",
            ),
            (
                self.CONTRACT.replace("privileges=1", "privileges=0"),
                "the kernel did not read Hyper-V privileges 0xa60",
            ),
            (
                self.CONTRACT.replace("tsc_reliable=0", "tsc_reliable=8"),
                "8 CPUs list the tsc_reliable flag",
            ),
            ("", "the guest printed 0 contract reports"),
            (
                f"{self.CONTRACT}\n{self.CONTRACT}",
                "the guest printed 2 contract reports",
            ),
            (
                self.CONTRACT.replace(" privileges=1", ""),
                "malformed report .*: 'privileges'",
            ),
        )
        for text, message in cases:
            with (
                self.subTest(message=message),
                self.assertRaisesRegex(RuntimeError, f"^time ABI contract: {message}$"),
            ):
                microvm_tests._check_contract_report(text)

    def test_contract_script_reports_what_the_check_reads(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        boot_log = (
            "[    0.000000] Hyper-V: privilege flags low 0xa60, high 0x0, ext 0x0, "
            "hints 0x0, misc 0x100\n"
            "[    0.000000] tsc: Marking TSC unstable due to running on Hyper-V\n"
        )
        page = "hyperv_clocksource_tsc_page"
        for current, available, log, flags, message in (
            (page, f"{page} ", boot_log, "fpu tsc", None),
            (
                "tsc",
                f"tsc {page} ",
                boot_log,
                "fpu tsc",
                "the current clocksource is 'tsc'; clocksources tsc are available",
            ),
            (
                page,
                f"{page} ",
                "[    0.000000] tsc: Marking TSC unstable due to clocksource watchdog\n",
                "fpu tsc tsc_reliable",
                "the kernel did not mark the TSC unstable for running on Hyper-V; "
                "the kernel did not read Hyper-V privileges 0xa60; 2 CPUs list the "
                "tsc_reliable flag",
            ),
        ):
            with (
                self.subTest(current=current, flags=flags),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                (root / "current_clocksource").write_bytes(f"{current}\n".encode())
                (root / "available_clocksource").write_bytes(f"{available}\n".encode())
                (root / "cpuinfo").write_bytes(
                    "".join(
                        f"processor\t: {cpu}\nflags\t\t: {flags}\n\n" for cpu in (0, 1)
                    ).encode()
                )
                script = microvm_tests._read_script("time-abi-contract.sh")
                for guest, host in (
                    ("/sys/devices/system/clocksource/clocksource0", root.as_posix()),
                    ("/proc/cpuinfo", f"{root.as_posix()}/cpuinfo"),
                ):
                    self.assertIn(guest, script)
                    script = script.replace(guest, host)
                result = subprocess.run(
                    [shell],
                    input=f"dmesg() {{ printf '%s' '{log}'; }}\n{script}",
                    text=True,
                    capture_output=True,
                    timeout=30,
                    check=False,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                if message is None:
                    microvm_tests._check_contract_report(result.stdout)
                else:
                    with self.assertRaisesRegex(
                        RuntimeError, f"^time ABI contract: {message}$"
                    ):
                        microvm_tests._check_contract_report(result.stdout)

    # The report of a TSC write that the backend rejected, as busybox's dd
    # reports the msr driver's EIO.
    TSC_WRITE = (
        'NVX-TIME-TSC-WRITE: status=1 error="dd: /dev/cpu/0/msr: I/O error " '
        "tsc_before=6123456789 tsc_after=6125913245 uptime_before=2.31 "
        "uptime_after=2.32"
    )

    def test_tsc_write_report_requires_eio_and_still_clocks(self):
        self.assertEqual(
            microvm_tests.check_tsc_write_report(self.TSC_WRITE, context="write"),
            "write: the write failed with EIO, and the TSC advanced 2456456 cycles "
            "and boot time 0.01 s across it",
        )
        # GNU dd names EIO as glibc does.
        microvm_tests.check_tsc_write_report(
            self.TSC_WRITE.replace(
                "dd: /dev/cpu/0/msr: I/O error",
                "dd: error writing '/dev/cpu/0/msr': Input/output error",
            ),
            context="write",
        )
        no_gp = "the write exited 0 with '', not with EIO: it raised no #GP"
        cases = (
            # A write that took effect: 2^40 cycles from zero.
            (
                self.TSC_WRITE.replace("status=1", "status=0")
                .replace("dd: /dev/cpu/0/msr: I/O error ", "")
                .replace("tsc_after=6125913245", "tsc_after=1099511627776"),
                f"{no_gp}; the TSC moved 1093388170987 cycles across the write",
            ),
            (
                self.TSC_WRITE.replace("tsc_after=6125913245", "tsc_after=12"),
                "the TSC moved -6123456777 cycles across the write",
            ),
            (
                self.TSC_WRITE.replace("uptime_after=2.32", "uptime_after=368.31"),
                "boot time moved 366.00 s across the write",
            ),
            (
                self.TSC_WRITE.replace("I/O error", "Operation not permitted"),
                "the write exited 1 with 'dd: /dev/cpu/0/msr: Operation not "
                "permitted', not with EIO: it raised no #GP",
            ),
            (
                self.TSC_WRITE.replace("tsc_after=6125913245", "tsc_after="),
                "malformed report: ValueError",
            ),
            ("", "the guest printed 0 reports"),
            (
                f"{self.TSC_WRITE}\n{self.TSC_WRITE}",
                "the guest printed 2 reports",
            ),
        )
        for text, message in cases:
            with (
                self.subTest(message=message),
                self.assertRaisesRegex(RuntimeError, f"^write: {re.escape(message)}"),
            ):
                microvm_tests.check_tsc_write_report(text, context="write")

    # The report of a read of the reference counter, which the time ABI
    # withholds.
    REFERENCE_READ = (
        'NVX-TIME-REFERENCE-COUNTER: status=1 error="dd: /dev/cpu/0/msr: I/O error " '
        "bytes=0 unchecked=0"
    )

    def test_reference_counter_report_requires_eio_and_no_value(self):
        self.assertEqual(
            microvm_tests.check_reference_counter_report(
                self.REFERENCE_READ, context="read"
            ),
            "read: the read failed with EIO and read nothing",
        )
        cases = (
            (
                self.REFERENCE_READ.replace("status=1", "status=0")
                .replace("dd: /dev/cpu/0/msr: I/O error ", "")
                .replace("bytes=0", "bytes=8"),
                "the read exited 0 with '', not with EIO: it raised no #GP; the read "
                "returned 8 bytes",
            ),
            (
                self.REFERENCE_READ.replace("unchecked=0", "unchecked=1"),
                "the kernel logged 1 unchecked MSR accesses",
            ),
            (
                self.REFERENCE_READ.replace(" bytes=0", ""),
                "malformed report: KeyError('bytes')",
            ),
        )
        for text, message in cases:
            with (
                self.subTest(message=message),
                self.assertRaisesRegex(RuntimeError, f"^read: {re.escape(message)}$"),
            ):
                microvm_tests.check_reference_counter_report(text, context="read")

    # What a guest that P1 stopped leaves: its panic on the console, and
    # OpenVMM's record of the triple fault that the panic's reboot causes,
    # whose message follows its target after two spaces.
    PANIC = (
        b"[    3.141592] Kernel panic - not syncing: Hyper-V: the reference TSC "
        b"page is invalid and the reference counter is unavailable\r\n"
        b"   3.200000s ERROR vmm_core::partition_unit::vp_set:  triple fault "
        b"vtl=Vtl0 vp=0x0\n"
    )

    def test_reference_page_panic_requires_the_panic_and_the_triple_fault(self):
        microvm_tests.check_reference_page_panic(196, self.PANIC, context="page")
        # OpenVMM colors its log on a terminal.
        colored = self.PANIC.replace(
            b"   3.200000s ERROR vmm_core::partition_unit::vp_set: ",
            b"\x1b[2m   3.200000s\x1b[0m \x1b[31mERROR\x1b[0m "
            b"\x1b[2mvmm_core::partition_unit::vp_set\x1b[0m\x1b[2m:\x1b[0m ",
        )
        self.assertNotEqual(colored, self.PANIC)
        microvm_tests.check_reference_page_panic(196, colored, context="page")
        with self.assertRaisesRegex(
            RuntimeError,
            "^page: the guest's console shows no panic for an invalid reference TSC "
            "page; OpenVMM logged no triple fault; OpenVMM exited with status 0, not "
            "the 196 of a guest triple fault$",
        ):
            microvm_tests.check_reference_page_panic(0, b"", context="page")
        # A triple fault for another reason, or a halt that kept OpenVMM running
        # until the harness killed it.
        with self.assertRaisesRegex(RuntimeError, "^page: the guest's console shows"):
            microvm_tests.check_reference_page_panic(
                196, self.PANIC.split(b"\r\n", 1)[1], context="page"
            )
        with self.assertRaisesRegex(RuntimeError, "exited with status -9, not the 196"):
            microvm_tests.check_reference_page_panic(-9, self.PANIC, context="page")

    def _run_tsc_write(
        self, backend: str, result: openvmm_process.OpenvmmProcessResult
    ) -> tuple[MagicMock, str]:
        """Run the time-tsc-write scenario with OpenVMM's ``result``, and
        return the mock of OpenvmmProcess and what the scenario printed."""
        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "OpenvmmProcess") as process,
            redirect_stdout(io.StringIO()) as stdout,
        ):
            active = process.return_value.__enter__.return_value
            active.wait.return_value = result

            def exit_error(code: int) -> RuntimeError:
                return RuntimeError(f"OpenVMM exited with status {code}")

            active.time_abi.exit_error.side_effect = exit_error
            microvm_tests.run_time_tsc_write(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                backend,
                memory_mib=128,
                timeout=60,
                log_path=Path(temporary) / "time-tsc-write.log",
            )
        return process, stdout.getvalue()

    def test_tsc_write_is_rejected_on_kvm_and_whp(self):
        finished = f"{self.TSC_WRITE}\r\nNVX-TIME-TSC-WRITE-OK\r\n".encode()
        for backend in ("kvm", "whp"):
            with self.subTest(backend=backend):
                process, printed = self._run_tsc_write(
                    backend, openvmm_process.OpenvmmProcessResult(0, finished)
                )
                command = process.call_args.args[0]
                self.assertIn("quiet loglevel=1", " ".join(command))
                self.assertEqual(command[-2:], ["--guest-crash-action", "exit:196"])
                self.assertEqual(
                    process.call_args.kwargs["environment"],
                    {"OPENVMM_LOG": "off,vmm_core::partition_unit::vp_set=error"},
                )
                active = process.return_value.__enter__.return_value
                self.assertEqual(
                    active.wait_for.call_args.args[0], microvm_tests.BOOT_MARKER
                )
                # The guest writes the TSC, then its time ABI status must pass.
                staged = active.send_bytes.call_args.args[0].decode()
                self.assertEqual(
                    staged,
                    "cat >/tmp/nvx-time-tsc-write <<'NVX_TIME_TSC_WRITE'\n"
                    + microvm_tests._read_script("time-tsc-write.sh")
                    + time_abi.status_script()
                    + "echo NVX-TIME-TSC-WRITE-OK\nnvx-exit 0\n"
                    "NVX_TIME_TSC_WRITE\nsh /tmp/nvx-time-tsc-write\n",
                )
                active.time_abi.require_status.assert_called_once_with(
                    "guest TSC write"
                )
                self.assertIn("the write failed with EIO", printed)
        cases = (
            (
                openvmm_process.OpenvmmProcessResult(196, self.PANIC),
                "^guest TSC write: OpenVMM exited with status 196$",
            ),
            (
                openvmm_process.OpenvmmProcessResult(
                    0, f"{self.TSC_WRITE}\r\n".encode()
                ),
                "^guest TSC write: the guest did not finish its script$",
            ),
            (
                openvmm_process.OpenvmmProcessResult(
                    0,
                    finished.replace(b"status=1", b"status=0").replace(
                        b"I/O error", b""
                    ),
                ),
                "^guest TSC write: the write exited 0 with",
            ),
        )
        for result, message in cases:
            with (
                self.subTest(message=message),
                self.assertRaisesRegex(RuntimeError, message),
            ):
                self._run_tsc_write("kvm", result)

    def test_tsc_write_stops_the_guest_on_mshv(self):
        # MSHV's hypervisor cannot intercept the write, which invalidates the
        # reference TSC page: P1 panics at the next clock read.
        _, printed = self._run_tsc_write(
            "mshv", openvmm_process.OpenvmmProcessResult(196, self.PANIC)
        )
        self.assertIn(
            "guest TSC write: the guest panicked for an invalid reference TSC page",
            printed,
        )
        cases = (
            (
                openvmm_process.OpenvmmProcessResult(
                    0, f"{self.TSC_WRITE}\r\nNVX-TIME-TSC-WRITE-OK\r\n".encode()
                ),
                "^guest TSC write: the guest ran on after the write$",
            ),
            (
                openvmm_process.OpenvmmProcessResult(196, b""),
                "^guest TSC write: the guest's console shows no panic",
            ),
        )
        for result, message in cases:
            with (
                self.subTest(message=message),
                self.assertRaisesRegex(RuntimeError, message),
            ):
                self._run_tsc_write("mshv", result)

    def test_reference_counter_read_raises_gp_on_every_backend(self):
        output = f"{self.REFERENCE_READ}\r\nNVX-TIME-REFERENCE-COUNTER-OK\r\n"
        for backend in ("kvm", "mshv", "whp"):
            with (
                self.subTest(backend=backend),
                patch.object(
                    microvm_tests,
                    "run_guest_script",
                    return_value=_guest_script_result(output),
                ) as run,
                redirect_stdout(io.StringIO()) as stdout,
            ):
                microvm_tests.run_time_reference_counter(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initrd"),
                    backend,
                    memory_mib=128,
                    timeout=60,
                    log_path=Path("time-reference-counter.log"),
                )
                command, script, marker = run.call_args.args
                self.assertIn("quiet loglevel=1", " ".join(command))
                self.assertEqual(command[-2:], ["--guest-crash-action", "exit:196"])
                self.assertEqual(
                    script,
                    microvm_tests._read_script("time-reference-counter.sh")
                    + time_abi.status_script()
                    + "echo NVX-TIME-REFERENCE-COUNTER-OK\nnvx-exit 0\n",
                )
                self.assertEqual(marker, b"NVX-TIME-REFERENCE-COUNTER-OK")
                self.assertIn("the read failed with EIO", stdout.getvalue())
        with (
            patch.object(
                microvm_tests,
                "run_guest_script",
                return_value=_guest_script_result(
                    output.replace("status=1", "status=0")
                ),
            ),
            self.assertRaisesRegex(
                RuntimeError, "^guest reference counter read: the read exited 0"
            ),
        ):
            microvm_tests.run_time_reference_counter(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                log_path=Path("time-reference-counter.log"),
            )

    def _run_invalid_page(
        self, hooked: openvmm_process.OpenvmmProcessResult
    ) -> tuple[MagicMock, MagicMock, MagicMock, MagicMock, MagicMock]:
        """Run the time-invalid-page scenario, whose hooked restore gives
        ``hooked``, and return the mocks of the capture, OpenvmmProcess, the
        control restore, and its warp and status checks."""
        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "capture_snapshot") as capture,
            patch.object(microvm_tests, "OpenvmmProcess") as process,
            patch.object(
                microvm_tests, "_measure_restore", return_value=b"restored"
            ) as measure,
            patch.object(microvm_tests, "_check_restore_warp") as warp,
            patch.object(microvm_tests, "_check_restore_status") as status,
            redirect_stdout(io.StringIO()),
        ):
            process.return_value.__enter__.return_value.wait.return_value = hooked
            microvm_tests.run_time_invalid_page(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                output_dir=Path(temporary),
            )
        return capture, process, measure, warp, status

    def test_invalid_page_restore_panics_and_the_snapshot_restores_without_it(self):
        capture, process, measure, warp, status = self._run_invalid_page(
            openvmm_process.OpenvmmProcessResult(196, self.PANIC)
        )
        captured = capture.call_args
        self.assertIn("quiet loglevel=1", " ".join(captured.args[0]))
        self.assertEqual(captured.kwargs["processors"], 1)
        self.assertEqual(
            captured.kwargs["post_restore_script"],
            time_abi.warp_probe_script() + time_abi.status_script(),
        )
        # The hooked restore exits on the guest's triple fault.
        hooked = process.call_args.args[0]
        self.assertIn("--restore-snapshot", hooked)
        self.assertEqual(
            hooked[-4:],
            [
                "--x-time-abi-test-hook",
                "invalidate-reference-page",
                "--guest-crash-action",
                "exit:196",
            ],
        )
        self.assertEqual(
            process.call_args.kwargs["environment"],
            {"OPENVMM_LOG": "off,vmm_core::partition_unit::vp_set=error"},
        )
        # The same snapshot then restores without the hook and passes its
        # checks.
        control = measure.call_args.args[0]
        self.assertEqual(control, hooked[:-4])
        self.assertEqual(warp.call_args.args, (b"restored",))
        self.assertEqual(status.call_args.args, (b"restored", control))
        cases = (
            (
                openvmm_process.OpenvmmProcessResult(
                    196, self.PANIC + b"OPENVMM-SNAPSHOT-RESTORE-OK\r\n"
                ),
                "the restored guest reached its marker",
            ),
            (
                openvmm_process.OpenvmmProcessResult(0, b""),
                "the guest's console shows no panic",
            ),
        )
        for result, message in cases:
            with (
                self.subTest(message=message),
                self.assertRaisesRegex(
                    RuntimeError,
                    f"^restore with an invalidated reference TSC page: {message}",
                ),
            ):
                self._run_invalid_page(result)

    def _run_msr_script(
        self, name: str, root: Path, prelude: str, paths: dict[str, str]
    ) -> str:
        """Run the guest script ``name`` in the host's POSIX shell after
        ``prelude``, with each of its guest ``paths`` under ``root``, and return
        what it printed."""
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        script = microvm_tests._read_script(name)
        for guest, host in paths.items():
            self.assertIn(guest, script)
            script = script.replace(guest, f"{root.as_posix()}/{host}")
        result = subprocess.run(
            [shell],
            input=prelude + script,
            text=True,
            capture_output=True,
            timeout=60,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def test_tsc_write_script_reports_what_the_check_reads(self):
        paths = {
            "/dev/cpu/0/msr": "msr",
            "/tmp/nvx-time-tsc-write.err": "errors",
            "/proc/uptime": "uptime",
        }
        # A dd whose writes fail as the msr driver's do when the backend
        # raises #GP.
        rejecting = (
            "dd() {\n"
            "    case $* in\n"
            '    *of=*) cat >/dev/null; echo "dd: $msr: I/O error" >&2; return 1 ;;\n'
            "    esac\n"
            '    command dd "$@"\n'
            "}\n"
        )
        for prelude, message in (
            (rejecting, None),
            # A write that takes effect sets the TSC to 2^40.
            ("", "the TSC moved 1093388170987 cycles across the write"),
        ):
            with (
                self.subTest(rejecting=bool(prelude)),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                # The msr driver reads IA32_TSC, MSR 0x10, at offset 0x10.
                (root / "msr").write_bytes(struct.pack("<3Q", 1, 2, 6_123_456_789))
                (root / "uptime").write_bytes(b"2.31 1.20\n")
                output = self._run_msr_script("time-tsc-write.sh", root, prelude, paths)
                if message is None:
                    self.assertIn(
                        "the TSC advanced 0 cycles and boot time 0.00 s",
                        microvm_tests.check_tsc_write_report(output, context="write"),
                    )
                    self.assertEqual(
                        (root / "msr").read_bytes(),
                        struct.pack("<3Q", 1, 2, 6_123_456_789),
                    )
                else:
                    self.assertEqual(
                        (root / "msr").read_bytes(), struct.pack("<3Q", 1, 2, 1 << 40)
                    )
                    with self.assertRaisesRegex(RuntimeError, re.escape(message)):
                        microvm_tests.check_tsc_write_report(output, context="write")

    def test_reference_counter_script_reports_what_the_check_reads(self):
        paths = {
            "/dev/cpu/0/msr": "msr",
            "/tmp/nvx-time-reference-counter.err": "errors",
            "/tmp/nvx-time-reference-counter.value": "value",
        }

        def prelude(root: str, read: str, log: str) -> str:
            """A dd that records its arguments under ``root`` and then does
            ``read``, and the kernel log ``log``."""
            return (
                "dd() {\n"
                f'    echo "$*" >"{root}/arguments"\n'
                f"    {read}\n"
                "}\n"
                f"dmesg() {{ printf '%s' '{log}'; }}\n"
            )

        failing = ': >"$value"; echo "dd: /dev/cpu/0/msr: I/O error" >&2; return 1'
        unchecked = (
            "[    2.000000] unchecked MSR access error: RDMSR from 0x40000020 at "
            "rIP: 0xffffffff81001234\n"
        )
        for read, log, message in (
            (failing, "[    0.000000] Linux version\n", None),
            (
                'printf 12345678 >"$value"',
                "",
                "the read exited 0 with '', not with EIO: it raised no #GP; the "
                "read returned 8 bytes",
            ),
            (failing, unchecked, "the kernel logged 1 unchecked MSR accesses"),
        ):
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                posix = root.as_posix()
                output = self._run_msr_script(
                    "time-reference-counter.sh", root, prelude(posix, read, log), paths
                )
                # One 8-byte read at the MSR's index, 0x40000020.
                self.assertEqual(
                    (root / "arguments").read_text().split(),
                    [
                        f"if={posix}/msr",
                        f"of={posix}/value",
                        "bs=8",
                        "count=1",
                        f"skip={0x40000020 // 8}",
                    ],
                )
                if message is None:
                    microvm_tests.check_reference_counter_report(output, context="read")
                else:
                    with self.assertRaisesRegex(RuntimeError, re.escape(message)):
                        microvm_tests.check_reference_counter_report(
                            output, context="read"
                        )

    def test_time_abi_evidence_sums_up_the_guest_logs(self):
        runtime = (
            "NVX-TIME-ABI: v=1 phase=runtime status=synchronized generation={g} "
            "discontinuities={g} offset_ns=0 uncertainty_ns=900 rejected_samples=0 "
            "last_sample_error=none\r\n"
        )

        def line(phase: str, generation: int, elapsed: int) -> str:
            return (
                f"NVX-TIME-ABI: v=1 phase={phase} status=ok cpus=8 tsc_hz=2793437000 "
                f"lapic_hz=1000000000 generation={generation} elapsed_us={elapsed}\r\n"
            )

        def restored(elapsed: int) -> bytes:
            # A restored guest repeats its source's boot and capture lines.
            return (
                line("boot", 0, 10894)
                + line("capture", 0, 95)
                + line("restore", 1, elapsed)
                + runtime.format(g=1)
            ).encode()

        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            (output_dir / "smp-8.log").write_bytes(
                (line("boot", 0, 10894) + runtime.format(g=0)).encode()
                + _warp_probe_output(8, offset_ns=41)
            )
            (output_dir / "restore-downtime-8-vcpu.log").write_bytes(
                _warp_probe_output(8, offset_ns=3)
                + restored(1401)
                + b"NVX-RESTORE-DOWNTIME stalls=0 uptime_s=37\r\n"
            )
            (output_dir / "smp-snapshot-8-restore-0.log").write_bytes(restored(6410))
            (output_dir / "time-abi-conformance.log").write_bytes(
                (line("boot", 0, 1384) + runtime.format(g=0)).encode()
                + b'/ # /sbin/nvx-time exhaustive; echo "NVX-EXHAUSTIVE-EXIT status=$?"\r\n'
                b'NVX-TIME-ABI-EXHAUSTIVE: v=1 check=X1 cpu=0 status=pass detail=""\r\n'
                b"NVX-TIME-ABI-EXHAUSTIVE: v=1 status=ok cpus=8 failures=0\r\n"
            )
            # A phase line outside a status query is not counted.
            (output_dir / "lifecycle.log").write_text(line("boot", 0, 7))
            evidence = microvm_tests.time_abi_evidence(output_dir)
        self.assertEqual(
            evidence,
            {
                "warp_runs": "4",
                "warp_max_abs_offset_ns": "41",
                "warp_max_backward_ns": "0",
                "boot_markers": "2",
                "boot_elapsed_us": "1384-10894",
                "restore_markers": "2",
                "restore_elapsed_us": "1401-6410",
                "exhaustive": "ok/8/0",
                "downtime_stalls": "0",
            },
        )

    def test_time_abi_evidence_reports_cpu_time_against_the_budget(self):
        def query(phase: str, cpus: int, cpu_us: int | None) -> str:
            cpu = "" if cpu_us is None else f" cpu_us={cpu_us}"
            generation = 0 if phase == "boot" else 1
            return (
                f"NVX-TIME-ABI: v=1 phase={phase} status=ok cpus={cpus} "
                f"tsc_hz=2793437000 lapic_hz=1000000000 generation={generation} "
                f"elapsed_us=25000{cpu}\r\n"
                f"NVX-TIME-ABI: v=1 phase=runtime status=synchronized "
                f"generation={generation} discontinuities={generation} offset_ns=0 "
                "uncertainty_ns=900 rejected_samples=0 last_sample_error=none\r\n"
            )

        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            # KVM's restore budget at 1 CPU is its base.
            restore_budget = time_abi.CHECK_CPU_BUDGET_US["kvm"]["restore"][0]
            over = restore_budget + 500
            # Within KVM's budget (20 ms for a boot at 8 CPUs), over it for a
            # restore at 1 CPU, and an older image without cpu_us, which only
            # reports elapsed_us.
            (output_dir / "smp-8.log").write_text(query("boot", 8, 4600))
            (output_dir / "restore-1.log").write_text(query("restore", 1, over))
            (output_dir / "restore-8.log").write_text(query("restore", 8, 2000))
            (output_dir / "older.log").write_text(query("boot", 1, None))
            evidence = microvm_tests.time_abi_evidence(output_dir, "kvm")
            unknown = microvm_tests.time_abi_evidence(output_dir)
            # Each phase has its own budget: a larger restore budget absorbs
            # the 1-CPU restore.
            phased = {
                **time_abi.CHECK_CPU_BUDGET_US["kvm"],
                "restore": (over + 500, 0),
            }
            with patch.dict(time_abi.CHECK_CPU_BUDGET_US, {"kvm": phased}):
                per_phase = microvm_tests.time_abi_evidence(output_dir, "kvm")
        self.assertEqual(evidence["boot_markers"], "2")
        self.assertEqual(evidence["boot_cpu_us"], "4600-4600")
        self.assertEqual(evidence["boot_cpu_over_budget"], "0")
        self.assertEqual(evidence["restore_cpu_us"], f"2000-{over}")
        self.assertEqual(evidence["restore_cpu_over_budget"], "1")
        self.assertEqual(per_phase["restore_cpu_over_budget"], "0")
        self.assertEqual(per_phase["boot_cpu_over_budget"], "0")
        # Without a backend there is no budget to compare with.
        self.assertEqual(unknown["restore_cpu_us"], f"2000-{over}")
        self.assertNotIn("restore_cpu_over_budget", unknown)

    def test_time_abi_evidence_line_goes_to_the_log_and_the_job_summary(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary) / "out"
            output_dir.mkdir()
            empty = Path(temporary) / "empty"
            empty.mkdir()
            summary = Path(temporary) / "summary.md"
            (output_dir / "smp-2.log").write_bytes(_warp_probe_output(2, offset_ns=7))
            with (
                patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": str(summary)}),
                redirect_stdout(io.StringIO()) as stdout,
            ):
                line = microvm_tests.report_time_abi_evidence(
                    output_dir, backend="mshv", guest="alpine", debug_kernel=True
                )
                nothing = microvm_tests.report_time_abi_evidence(
                    empty, backend="kvm", guest="alpine", debug_kernel=False
                )
            self.assertEqual(
                line,
                "NVX-TIME-ABI-EVIDENCE: backend=mshv guest=alpine kernel=debug "
                "warp_runs=2 warp_max_abs_offset_ns=7 warp_max_backward_ns=0",
            )
            self.assertIsNone(nothing)
            self.assertEqual(stdout.getvalue(), f"{line}\n")
            self.assertEqual(summary.read_text(encoding="utf-8"), f"\n`{line}`\n")

    def test_removed_tsc_guards_stay_removed(self):
        # The warp probe replaced the restore-tsc-sync guard, its
        # clearcpuid=tsc_adjust kernel option, and the fresh-boot TSC control.
        self.assertNotIn("restore-tsc-sync", microvm_tests.MICROVM_TEST_SCENARIOS)
        for name in ("restore-tsc-sync.sh", "tsc-sync-control.sh.in"):
            self.assertFalse((microvm_tests.MICROVM_TEST_SCRIPTS_DIR / name).exists())
        for name in (
            "run_fresh_boot_tsc_control",
            "_tsc_control_verdict",
            "_host_invariant_tsc_note",
        ):
            self.assertFalse(hasattr(microvm_tests, name), name)


if __name__ == "__main__":
    unittest.main()
