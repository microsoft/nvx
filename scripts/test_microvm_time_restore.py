#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import io
import re
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).parent))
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
    openvmm_process,
    time_abi,
)


class TimeRestoreTests(unittest.TestCase):
    def _run_restore_downtime(
        self, results: list[openvmm_process.OpenvmmProcessResult]
    ) -> tuple[MagicMock, MagicMock, MagicMock, MagicMock, list[float]]:
        """Run the restore-downtime scenario on a fake clock, with the restores'
        `results` in order, and return the mocks of the boot command, the
        capture, OpenvmmProcess, and the simulated-year check, and the
        scenario's sleeps."""
        clock = [100.0]
        sleeps: list[float] = []

        def sleep(seconds: float) -> None:
            sleeps.append(seconds)
            clock[0] += seconds

        fake_time = MagicMock()
        fake_time.monotonic.side_effect = lambda: clock[0]
        fake_time.sleep.side_effect = sleep
        fake_time.time_ns.return_value = 7
        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(
                    microvm_tests,
                    "workload_boot_command",
                    return_value=["openvmm", "boot"],
                ) as boot_command,
                patch.object(microvm_tests, "capture_snapshot") as capture,
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(
                    microvm_tests, "simulated_year_report", return_value={"k": "v"}
                ),
                patch.object(
                    microvm_tests, "check_simulated_year", return_value="summary"
                ) as check,
                patch.object(microvm_tests, "time", fake_time),
                redirect_stdout(io.StringIO()),
            ):
                active = process.return_value.__enter__.return_value
                active.wait.side_effect = results
                microvm_tests.run_restore_downtime(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initrd"),
                    "kvm",
                    memory_mib=128,
                    timeout=60,
                    output_dir=Path(temporary),
                )
        return boot_command, capture, process, check, sleeps

    @staticmethod
    def _restore_downtime_results() -> list[openvmm_process.OpenvmmProcessResult]:
        """Return the results of the restores after the real downtime and after
        the simulated year, then of the first snapshot's restore one second
        beyond a year."""
        return [
            openvmm_process.OpenvmmProcessResult(0, _warp_probe_output(processors))
            for processors in (1, 1, 8, 8, 1, 1, 8, 8, 1)
        ]

    def test_restore_downtime_shares_one_window_and_waits_for_the_restore_marker(
        self,
    ):
        boot_command, capture, process, _, sleeps = self._run_restore_downtime(
            self._restore_downtime_results()
        )
        active = process.return_value.__enter__.return_value

        self.assertEqual(
            [
                (call.args[5], call.kwargs["processors"])
                for call in boot_command.call_args_list
            ],
            [
                ("quiet loglevel=0", 1),
                ("quiet loglevel=0 rcupdate.rcu_expedited=1", 1),
                ("quiet loglevel=0", 8),
                ("quiet loglevel=0 rcupdate.rcu_expedited=1", 8),
            ],
        )
        for call in capture.call_args_list:
            # Every capture boots with a large host clock correction, so that
            # the guest holds a large frequency correction at its request.
            self.assertEqual(
                call.args[0][:5],
                [
                    "openvmm",
                    "boot",
                    "--x-time-abi-test-hook",
                    f"host-rate-offset-ppm={microvm_tests.RESTORE_YEAR_HOST_PPM}",
                    "--snapshot-destination",
                ],
            )
            self.assertEqual(call.kwargs["teardown_mode"], "host-terminate")
            self.assertEqual(
                call.kwargs["post_restore_script"],
                time_abi.warp_probe_script() + time_abi.status_script(),
            )
            self.assertEqual(
                call.kwargs["pre_capture_script"],
                microvm_tests._read_script("restore-year-capture.sh"),
            )
            self.assertEqual(
                call.kwargs["pre_capture_seconds"],
                microvm_tests.RESTORE_YEAR_PREPARATION_SECONDS,
            )
        self.assertEqual(
            [
                (call.kwargs["online_cpus"], call.kwargs["generation"])
                for call in active.time_abi.require_restore.call_args_list
            ],
            [(1, 1), (1, 1), (8, 1), (8, 1)] * 2 + [(1, 1)],
        )
        self.assertEqual(active.time_abi.require_status.call_count, 9)
        # Every capture precedes one shared 30 s window.
        self.assertEqual(sleeps, [30.0, 0.0, 0.0, 0.0])
        self.assertEqual(
            [call.args[1].name for call in process.call_args_list[:4]],
            [
                "restore-downtime-1-vcpu.log",
                "restore-downtime-1-vcpu-expedited.log",
                "restore-downtime-8-vcpu.log",
                "restore-downtime-8-vcpu-expedited.log",
            ],
        )
        for call in process.call_args_list:
            self.assertEqual(
                call.kwargs["environment"],
                {"OPENVMM_LOG": "off,openvmm_core::worker::dispatch::time_abi=info"},
            )
            self.assertIn("--restore-snapshot", call.args[0])
        self.assertEqual(
            active.wait_for_time_abi.call_args_list[0].args, ("restore", 30.0)
        )
        self.assertEqual(
            [call.args[0] for call in active.wait_for_line.call_args_list[:2]],
            [benchmark.RESTORE_MARKER, b"NVX-RESTORE-DOWNTIME-OK"],
        )
        staged = active.send_bytes.call_args_list[0].args[0].decode()
        self.assertIn("sleep 2\n", staged)
        self.assertIn("minimum=30\n", staged)
        # The guest checks that boot time counted the downtime and monotonic
        # time did not.
        self.assertIn("paused_s=$paused", staged)

    def test_restore_downtime_restores_each_snapshot_after_a_simulated_year(self):
        _, _, process, check, _ = self._run_restore_downtime(
            self._restore_downtime_results()
        )
        active = process.return_value.__enter__.return_value

        # The restores after the simulated year follow those after the real
        # downtime, 30 s after the captures started, so the hook leaves the
        # margin below a year; the expedited cases simulate a reboot.
        simulated = 365 * 86_400 - 30 - 60
        year_calls = process.call_args_list[4:8]
        self.assertEqual(
            [call.args[1].name for call in year_calls],
            [
                "restore-downtime-1-vcpu-year.log",
                "restore-downtime-1-vcpu-expedited-year.log",
                "restore-downtime-8-vcpu-year.log",
                "restore-downtime-8-vcpu-expedited-year.log",
            ],
        )
        for call, utc in zip(year_calls, (False, True, False, True), strict=True):
            hooks = [
                call.args[0][index + 1]
                for index, argument in enumerate(call.args[0])
                if argument == "--x-time-abi-test-hook"
            ]
            self.assertEqual(
                hooks,
                [f"downtime-add-s={simulated}"] + (["boot-id-mismatch"] if utc else []),
            )
        self.assertEqual(
            [call.args[0] for call in active.wait_for_line.call_args_list[8:10]],
            [benchmark.RESTORE_MARKER, b"NVX-RESTORE-YEAR-OK"],
        )
        staged = active.send_bytes.call_args_list[4].args[0].decode()
        self.assertTrue(
            staged.startswith("cat >/tmp/nvx-restore-year <<'NVX_RESTORE_YEAR'\n")
        )
        self.assertIn("sleep 2\n", staged)
        # Then the first snapshot restores one second beyond a year, which the
        # time ABI no longer refuses, and passes the same checks. The real
        # downtime is at most the 30 s since the captures started.
        beyond = process.call_args_list[8]
        self.assertEqual(beyond.args[1].name, "restore-downtime-1-vcpu-beyond-year.log")
        self.assertEqual(
            beyond.args[0][-2:],
            ["--x-time-abi-test-hook", "downtime-add-s=31536001"],
        )
        self.assertEqual(
            [
                (
                    call.kwargs["simulated_seconds"],
                    call.kwargs["real_seconds"],
                    call.kwargs["source"],
                    call.kwargs["host_utc_ns"],
                )
                for call in check.call_args_list
            ],
            [
                (simulated, 30, "monotonic", 7),
                (simulated, 30, "utc", 7),
                (simulated, 30, "monotonic", 7),
                (simulated, 30, "utc", 7),
                (31_536_001, 30, "monotonic", 7),
            ],
        )

    def test_restore_downtime_requires_a_restore_beyond_a_year(self):
        # OpenVMM refused a downtime beyond a year until the time ABI moved to
        # reference time; a refusal now fails the scenario.
        refusal = openvmm_process.OpenvmmProcessResult(
            1, b"fatal error: [E_DOWNTIME_EXCESSIVE] downtime too long\r\n"
        )
        with self.assertRaisesRegex(
            RuntimeError,
            "^1-vcpu restore after a simulated 31536001 s downtime from monotonic: ",
        ):
            self._run_restore_downtime(
                [*self._restore_downtime_results()[:-1], refusal]
            )

    def test_restore_downtime_bounds_the_simulated_year_restore_s_readiness(self):
        clock = [100.0]
        restore_markers = [0]

        def wait_for_line(marker: bytes, timeout: float) -> None:
            # The year's restores, after the four of the real downtime, reach
            # their marker 11 s after they start.
            if marker == benchmark.RESTORE_MARKER:
                restore_markers[0] += 1
                if restore_markers[0] > 4:
                    clock[0] += 11.0

        fake_time = MagicMock()
        fake_time.monotonic.side_effect = lambda: clock[0]
        fake_time.sleep.return_value = None
        fake_time.time_ns.return_value = 0
        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(microvm_tests, "workload_boot_command", return_value=[]),
                patch.object(microvm_tests, "capture_snapshot"),
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(microvm_tests, "simulated_year_report", return_value={}),
                patch.object(microvm_tests, "check_simulated_year", return_value="ok"),
                patch.object(microvm_tests, "time", fake_time),
                redirect_stdout(io.StringIO()) as printed,
            ):
                active = process.return_value.__enter__.return_value
                active.wait.side_effect = self._restore_downtime_results()
                active.wait_for_line.side_effect = wait_for_line
                with self.assertRaisesRegex(
                    RuntimeError,
                    "^1-vcpu restore after a simulated .* s downtime from monotonic: "
                    "the restore printed its marker 11.0 s after its start, 11.0 s "
                    "later than after a 30 s downtime$",
                ):
                    microvm_tests.run_restore_downtime(
                        Path("openvmm"),
                        Path("vmlinux"),
                        Path("initrd"),
                        "kvm",
                        memory_mib=128,
                        timeout=60,
                        output_dir=Path(temporary),
                    )
        self.assertIn("ok; ready 11.0 s after its start", printed.getvalue())

    def test_restore_downtime_rejects_a_failed_check_or_warp_probe(self):
        fatal = "[E_REFTIME_UNSUPPORTED] failed to launch vm worker"
        context = "1-vcpu restore after a 0 s downtime"
        passed = openvmm_process.OpenvmmProcessResult(0, _warp_probe_output(1))
        cases = (
            (
                openvmm_process.OpenvmmProcessResult(99, b""),
                None,
                b"",
                "downtime: OpenVMM exited with status 99$",
            ),
            (
                openvmm_process.OpenvmmProcessResult(1, b""),
                fatal,
                b"",
                f"downtime: OpenVMM exited with status 1: {re.escape(fatal)}$",
            ),
            (
                openvmm_process.OpenvmmProcessResult(
                    0, _warp_probe_output(1).replace(b"conclusive=1", b"conclusive=0")
                ),
                None,
                b"",
                f"{context}: .*inconclusive",
            ),
            (passed, None, b"", f"{context}: nvx-time status did not finish"),
            (
                passed,
                None,
                _restore_status_output("mshv", 2),
                f"{context}: guest time ABI restore marker is invalid: cpus=2 is not 1",
            ),
        )
        for result, fatal_error, status, message in cases:
            with self.subTest(message=message):
                with tempfile.TemporaryDirectory() as temporary:
                    with (
                        patch.object(microvm_tests, "capture_snapshot"),
                        patch.object(microvm_tests, "OpenvmmProcess") as process,
                        patch.object(microvm_tests, "RESTORE_DOWNTIME_SECONDS", 0.0),
                    ):
                        active = process.return_value.__enter__.return_value
                        active.wait.return_value = result
                        active.time_abi = time_abi.TimeAbiMonitor()
                        active.time_abi.fatal = fatal_error
                        active.time_abi.feed(status)
                        with self.assertRaisesRegex(RuntimeError, message):
                            microvm_tests.run_restore_downtime(
                                Path("openvmm"),
                                Path("vmlinux"),
                                Path("initrd"),
                                "mshv",
                                memory_mib=128,
                                timeout=60,
                                output_dir=Path(temporary),
                            )

    def test_restore_downtime_script_rejects_stalls_and_a_frozen_clock(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        script = microvm_tests._render_script(
            "restore-downtime.sh.in", SETTLE_SECONDS="0", MIN_UPTIME_SECONDS="30"
        )
        for guest, host in (
            ("/sbin/nvx-time-probe clock --measure-ms 0", "nvx_time_probe"),
            ("nvx-exit", "nvx_exit"),
        ):
            self.assertIn(guest, script)
            script = script.replace(guest, host)
        # The uptime, which counts boot time, and the seconds by which boot
        # time ran ahead of monotonic time, which paused across the downtime.
        for stalls, uptime, paused, expected in (
            ("0", "41", "31", 0),
            ("1", "41", "31", 98),
            ("0", "12", "31", 99),
            # Monotonic time counted the downtime.
            ("0", "41", "0", 96),
            ("0", "41", "29", 96),
        ):
            with self.subTest(stalls=stalls, uptime=uptime, paused=paused):
                result = subprocess.run(
                    [shell],
                    input=(
                        "sleep() { :; }\n"
                        f"cat() {{ printf '%s\\n' '{stalls}'; }}\n"
                        f"cut() {{ printf '%s\\n' '{uptime}'; }}\n"
                        "nvx_time_probe() {\n"
                        "    printf 'CLOCK_MONOTONIC      10.250000000\\n'\n"
                        f"    printf 'CLOCK_BOOTTIME       {10 + int(paused)}"
                        ".750000000\\n'\n"
                        "}\n"
                        'nvx_exit() { printf "NVX-EXIT %s\\n" "$1"; }\n' + script
                    ),
                    text=True,
                    capture_output=True,
                    timeout=5,
                    check=False,
                )
                self.assertEqual(result.returncode, expected, result.stderr)
                self.assertIn(f"NVX-EXIT {expected}", result.stdout)
                self.assertIn(
                    f"NVX-RESTORE-DOWNTIME stalls={stalls} uptime_s={uptime} "
                    f"paused_s={paused}",
                    result.stdout,
                )
                self.assertEqual(
                    "NVX-RESTORE-DOWNTIME-OK" in result.stdout.splitlines(),
                    expected == 0,
                )

    # A restore after a simulated year: the hook's seconds, the real downtime
    # and the seconds that the guest ran between its reads of its clocks, the
    # seconds since the capture started, which bound the real downtime, and
    # the frequency correction that the guest held before the capture.
    _YEAR_SIMULATED = 31_535_910

    _YEAR_DOWNTIME_SECONDS = 70

    _YEAR_RUN_SECONDS = 3

    _YEAR_REAL_SECONDS = 80

    _YEAR_FREQUENCY_PPB = 155_300

    @staticmethod
    def _seconds(nanoseconds: int) -> str:
        return f"{nanoseconds // 1_000_000_000}.{nanoseconds % 1_000_000_000:09d}"

    def _year_report(self) -> tuple[dict[str, str], int]:
        """Return a consistent simulated-year report, as restore-year.sh.in
        prints it, and the host's UTC once it arrived."""
        second = 1_000_000_000
        simulated = self._YEAR_SIMULATED * second
        downtime = simulated + self._YEAR_DOWNTIME_SECONDS * second
        run = self._YEAR_RUN_SECONDS * second
        # The realtime clock, back on host UTC, counts the real downtime and
        # the run; the monotonic clocks only the run, raw monotonic time
        # without the frequency correction; and boot time the run and the
        # whole downtime, which the repair added to it.
        real = self._YEAR_DOWNTIME_SECONDS * second + run
        raw_run = run - run * self._YEAR_FREQUENCY_PPB // second
        realtime = 1_794_375_529_848_200_279
        monotonic = 1_683_905_063
        raw_before = 1_500_000_000
        boottime = 1_683_910_779
        boottime_after = boottime + run + downtime
        report = {
            "stalls": "0",
            "timer_s": "none",
            "uptime_s": f"{boottime_after // second}."
            f"{boottime_after % second // 10_000_000:02d}",
            "realtime_before": self._seconds(realtime),
            "monotonic_before": self._seconds(monotonic),
            "monotonic_raw_before": self._seconds(raw_before),
            "boottime_before": self._seconds(boottime),
            "realtime_after": self._seconds(realtime + real),
            "monotonic_after": self._seconds(monotonic + run),
            "monotonic_raw_after": self._seconds(raw_before + raw_run),
            "boottime_after": self._seconds(boottime_after),
            "ticks_before": "100",
            "ticks_frozen": "100",
            "ticks_thawed": "201",
            "usage_before": "1008498",
            "usage_frozen": "1008498",
            "usage_thawed": "2015162",
            "downtime_ns": str(downtime),
            "downtime_source": "monotonic",
            # The repair stepped realtime back by the simulated downtime that
            # it added, and by the guest's few milliseconds ahead of host UTC.
            "step_ns": str(-simulated - 2_280_000),
            "frequency_ppb": str(self._YEAR_FREQUENCY_PPB),
            "reaped_ticks": "212",
            "kernel_warnings": "0",
        }
        return report, realtime + real + 2 * second

    def _check_year(self, report: dict[str, str], host_utc_ns: int) -> str:
        return microvm_tests.check_simulated_year(
            report,
            simulated_seconds=self._YEAR_SIMULATED,
            real_seconds=self._YEAR_REAL_SECONDS,
            source="monotonic",
            host_utc_ns=host_utc_ns,
        )

    def test_simulated_year_check_accepts_clocks_that_count_it_as_a_suspend(self):
        report, host_utc_ns = self._year_report()
        # Boot time counts the whole downtime, and the monotonic clocks none
        # of it, whatever frequency correction the guest held before the
        # capture: raw monotonic time, which runs without it, falls behind
        # only over the guest's run.
        self.assertEqual(
            self._check_year(report, host_utc_ns),
            "downtime 31535980000000000 ns; against what the downtime gives them, "
            "monotonic_raw -465900 ns, monotonic +0 ns, boottime +0 ns, after "
            "155300 ppb before the capture; repair step -31535910002280000 ns; "
            "frozen workload +0 ticks and +0 us, then +101 ticks and +1006664 us "
            "in a second; the console shell's reaped children, among them the "
            "capture's requester, 212 ticks",
        )

    def test_simulated_year_check_bounds_each_clock_by_a_second(self):
        # Each clock may stand a second from what the downtime gives it
        # against realtime, but no farther.
        second = 1_000_000_000
        report, host_utc_ns = self._year_report()
        simulated = self._YEAR_SIMULATED * second
        downtime = int(report["downtime_ns"])
        real = microvm_tests._clock_ns(
            report["realtime_after"]
        ) - microvm_tests._clock_ns(report["realtime_before"])
        for clock, gain in (
            ("monotonic_raw", simulated - downtime),
            ("monotonic", simulated - downtime),
            ("boottime", simulated),
        ):
            exact = microvm_tests._clock_ns(report[f"{clock}_before"]) + real + gain
            for error, accepted in (
                (second, True),
                (-second, True),
                (second + 1, False),
                (-second - 1, False),
            ):
                with self.subTest(clock=clock, error=error):
                    shifted = {
                        **report,
                        f"{clock}_after": self._seconds(exact + error),
                    }
                    if accepted:
                        self._check_year(shifted, host_utc_ns)
                    else:
                        with self.assertRaisesRegex(
                            RuntimeError, f"{clock} time advanced "
                        ):
                            self._check_year(shifted, host_utc_ns)

    def test_simulated_year_check_names_every_failure(self):
        second = 1_000_000_000
        report, host_utc_ns = self._year_report()
        simulated = self._YEAR_SIMULATED * second
        downtime = int(report["downtime_ns"])
        realtime = microvm_tests._clock_ns(report["realtime_after"])

        def shifted(clock: str, nanoseconds: int) -> str:
            return self._seconds(
                microvm_tests._clock_ns(report[f"{clock}_after"]) + nanoseconds
            )

        cases: list[tuple[dict[str, str], int, str]] = [
            ({"stalls": "1"}, host_utc_ns, "rcu_stall_count is 1"),
            (
                {"kernel_warnings": "2"},
                host_utc_ns,
                "the kernel logged 2 warnings since the capture",
            ),
            (
                {"downtime_source": "utc"},
                host_utc_ns,
                "the downtime came from utc, not monotonic",
            ),
            ({"downtime_ns": str(simulated - 1)}, host_utc_ns, "the downtime is "),
            (
                {"downtime_ns": str(simulated + self._YEAR_REAL_SECONDS * second + 1)},
                host_utc_ns,
                "the downtime is ",
            ),
            # Monotonic clocks that counted the downtime, as boot time does.
            (
                {"monotonic_after": shifted("monotonic", downtime)},
                host_utc_ns,
                "monotonic time advanced ",
            ),
            (
                {"monotonic_raw_after": shifted("monotonic_raw", downtime)},
                host_utc_ns,
                "monotonic_raw time advanced ",
            ),
            # Boot time without the simulated downtime.
            (
                {"boottime_after": shifted("boottime", -simulated)},
                host_utc_ns,
                "boottime time advanced ",
            ),
            # Realtime a simulated year ahead of host UTC, unrepaired.
            ({}, realtime - simulated, "realtime stands "),
            (
                {"step_ns": "0"},
                host_utc_ns,
                "the repair stepped realtime by 0 ns, not back by the simulated "
                "downtime that it added, 31535910000000000 ns",
            ),
            # The monotonic clock's timer expired: it counted the downtime.
            (
                {"timer_s": "31535983.95"},
                host_utc_ns,
                "the one-hour timer armed on the monotonic clock before the capture "
                "fired at uptime 31535983.95 s",
            ),
            (
                {"usage_frozen": str(1008498 + simulated // 1000)},
                host_utc_ns,
                "the frozen workload gained 0 ticks of CPU time and 31535910000000 us",
            ),
            (
                {"ticks_frozen": "102", "ticks_thawed": "203"},
                host_utc_ns,
                "the frozen workload gained 2 ticks",
            ),
            (
                {"usage_thawed": "1008498"},
                host_utc_ns,
                "the thawed workload gained 101 ticks of CPU time and 0 us",
            ),
            # A requester that the kernel charged the downtime.
            (
                {"reaped_ticks": str(212 + simulated // 10_000_000)},
                host_utc_ns,
                "the console shell's reaped children, among them the capture's "
                "requester, used 3153591212 ticks",
            ),
            ({"step_ns": "fast"}, host_utc_ns, "the report is malformed"),
        ]
        for changes, utc, message in cases:
            with self.subTest(changes=changes, message=message):
                with self.assertRaisesRegex(
                    RuntimeError,
                    "^simulated one-year restore failed: .*" + re.escape(message),
                ):
                    self._check_year({**report, **changes}, utc)
        missing = dict(report)
        del missing["usage_thawed"]
        with self.assertRaisesRegex(RuntimeError, "malformed: 'usage_thawed'"):
            self._check_year(missing, host_utc_ns)

    def test_simulated_year_report_reads_the_report_line(self):
        output = (
            b'echo "NVX-RESTORE-YEAR stalls=$stalls"\r\n'
            b"NVX-RESTORE-YEAR stalls=0  timer_s=none\r\n"
        )
        self.assertEqual(
            microvm_tests.simulated_year_report(output),
            {"stalls": "0", "timer_s": "none"},
        )
        with self.assertRaisesRegex(RuntimeError, "printed no simulated one-year"):
            microvm_tests.simulated_year_report(b"NVX-RESTORE-YEAR-OK\r\n")
        with self.assertRaisesRegex(RuntimeError, "report is malformed"):
            microvm_tests.simulated_year_report(b"NVX-RESTORE-YEAR stalls\r\n")
        self.assertEqual(microvm_tests._clock_ns("12.5"), 12_500_000_000)
        self.assertEqual(microvm_tests._clock_ns("1.000000001"), 1_000_000_001)
        for malformed in ("12", "1.0000000001", "-1.5", "x.1"):
            with self.assertRaises(ValueError):
                microvm_tests._clock_ns(malformed)

    def test_simulated_year_report_script_reports_what_the_check_reads(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        report, host_utc_ns = self._year_report()
        for warning, warnings in (("", 0), ("WARNING: CPU: 0 at timer.c\n", 1)):
            with self.subTest(warnings=warnings):
                with tempfile.TemporaryDirectory() as temporary:
                    output = self._run_year_report_script(
                        shell, Path(temporary), report, warning
                    )
                self.assertEqual(
                    f"NVX-RESTORE-YEAR-KERNEL: [ 9.0] {warning.strip()}"
                    in output.splitlines(),
                    warnings == 1,
                    output,
                )
                self.assertIn("NVX-RESTORE-DOWNTIME stalls=0 uptime_s=", output)
                self.assertIn("NVX-EXIT 0", output)
                printed = microvm_tests.simulated_year_report(output.encode())
                self.assertEqual(printed, {**report, "kernel_warnings": str(warnings)})
                if not warnings:
                    self._check_year(printed, host_utc_ns)

    def test_simulated_year_report_counts_linux_7_3_hung_task_reports(self):
        # Linux 7.3 reports a task that hung in I/O wait as blocked in I/O wait
        # for more than the timeout (kernel/hung_task.c).
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        report, _ = self._year_report()
        for warning in (
            "INFO: task sh:42 blocked for more than 120 seconds.",
            "INFO: task sh:42 blocked in I/O wait for more than 120 seconds.",
        ):
            with (
                self.subTest(warning=warning),
                tempfile.TemporaryDirectory() as temporary,
            ):
                output = self._run_year_report_script(
                    shell, Path(temporary), report, warning + "\n"
                )
                self.assertIn(
                    f"NVX-RESTORE-YEAR-KERNEL: [ 9.0] {warning}", output.splitlines()
                )
                printed = microvm_tests.simulated_year_report(output.encode())
                self.assertEqual(printed["kernel_warnings"], "1")

    def _run_year_report_script(
        self, shell: str, root: Path, report: dict[str, str], warning: str
    ) -> str:
        """Run restore-year.sh.in in a host shell over files under `root` that
        hold what a restored guest's would to print `report`, with the kernel
        log `warning` since the capture, and return what it printed."""
        year = root / "year"
        workload = root / "workload"
        for directory in (year, workload, root / "proc" / "42", root / "proc" / "7"):
            directory.mkdir(parents=True)

        def clock_report(suffix: str) -> str:
            return (
                "nvx-time-probe 1.1 clock\n== clocks\n"
                + "".join(
                    f"CLOCK_{clock.upper():<14} {report[f'{clock}_{suffix}']}\n"
                    for clock in ("realtime", "monotonic", "monotonic_raw", "boottime")
                )
                + "TSC                  1 on cpu 0\n"
            )

        ticks = int(report["ticks_before"])
        files = {
            year / "busy.pid": "42\n",
            year / "ticks": f"{ticks - 1} 1\n",
            year / "usage": f"{report['usage_before']}\n",
            year / "dmesg": "2\n",
            year / "frequency": f"{report['frequency_ppb']}\n",
            year / "clock": clock_report("before"),
            root / "clock-after": clock_report("after"),
            workload / "cpu.stat": f"usage_usec {report['usage_frozen']}\n",
            root / "proc" / "42" / "stat": f"42 (sh) R {'0 ' * 10}"
            f"{int(report['ticks_frozen']) - 3} 3 0\n",
            # The console shell, whose reaped children ran the capture's request.
            root / "proc" / "7" / "stat": f"7 (sh) S {'0 ' * 10}0 0 "
            f"{int(report['reaped_ticks']) - 5} 5 0\n",
            root / "rcu_stall_count": f"{report['stalls']}\n",
            root / "uptime": f"{report['uptime_s']} 1.0\n",
            # The repair's step, beside the realtime clock's at it, which the
            # report does not read.
            root / "state": "generation=1\n"
            f"last_step_ns={report['step_ns']}\n"
            "last_step_realtime_ns=1794375602848200279\n"
            f"last_downtime_ns={report['downtime_ns']}\n"
            f"last_downtime_source={report['downtime_source']}\n",
        }
        # The capture's timer writes the uptime at which it fired, if it did.
        if report["timer_s"] != "none":
            files[year / "timer"] = f"{report['timer_s']}\n"
        for path, text in files.items():
            path.write_bytes(text.encode())
        posix = root.as_posix()
        script = microvm_tests._render_script("restore-year.sh.in", SETTLE_SECONDS="0")
        for guest, host in (
            ("/run/nvx-year", f"{posix}/year"),
            ("/sys/fs/cgroup/nvx-year-workload", f"{posix}/workload"),
            ("/run/nvx/time/state", f"{posix}/state"),
            ("/sys/kernel/rcu_stall_count", f"{posix}/rcu_stall_count"),
            ('"/proc/$1/stat"', f'"{posix}/proc/$1/stat"'),
            ('children "$PPID"', "children 7"),
            ("/proc/uptime", f"{posix}/uptime"),
            ("/sbin/nvx-time-probe clock --measure-ms 0", "nvx_time_probe"),
            ("nvx-exit", "nvx_exit"),
        ):
            self.assertIn(guest, script)
            script = script.replace(guest, host)
        thawed = f"42 (sh) R {'0 ' * 10}{int(report['ticks_thawed']) - 3} 3 0"
        prelude = (
            # The second's run of the thawed workload.
            'sleep() { [ "$1" != 1 ] || {\n'
            f"    printf '%s\\n' '{thawed}' >'{posix}/proc/42/stat'\n"
            f"    printf 'usage_usec %s\\n' '{report['usage_thawed']}' "
            f">'{posix}/workload/cpu.stat'\n"
            "}; }\n"
            "kill() { :; }\n"
            f"nvx_time_probe() {{ cat '{posix}/clock-after'; }}\n"
            # Two lines before the capture, the second a warning that the scan
            # does not count, then a record of the time ABI's own that names a
            # stall, which it skips, and the warning, if any.
            "dmesg() { printf '%s' '[ 1.0] boot\n"
            "[ 2.0] WARNING: CPU: 0 at kernel/time/clocksource.c\n"
            "[ 9.0] NVX-TIME-ABI: no stall\n"
            + "".join(f"[ 9.0] {line}\n" for line in warning.splitlines())
            + "'; }\n"
            'nvx_exit() { printf "NVX-EXIT %s\\n" "$1"; }\n'
        )
        result = subprocess.run(
            [shell],
            input=prelude + script,
            text=True,
            capture_output=True,
            # Each of the script's few dozen subprocesses forks slowly in
            # Windows' POSIX shells.
            timeout=120,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result.stdout

    def test_simulated_year_capture_leaves_a_slew_in_flight_after_it_records(self):
        # The preparation records the clocks and the frequency correction at
        # once, without waiting for the time daemon's next poll, and then
        # starts an adjtime slew, which it lets a second pass over before the
        # capture.
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            year = root / "year"
            year.mkdir()
            (year / "stat").write_bytes(f"42 (sh) R {'0 ' * 10}97 3 0\n".encode())
            (root / "state").write_bytes(
                b"generation=0\nsamples=1\nrejected_samples=0\nfrequency_ppb=-13553\n"
            )
            posix = root.as_posix()
            script = microvm_tests._read_script("restore-year-capture.sh")
            for guest, host in (
                ("/run/nvx-year", f"{posix}/year"),
                ("/sys/fs/cgroup/nvx-year-workload", f"{posix}/workload"),
                (
                    'mkdir "$workload"',
                    "mkdir \"$workload\" && printf 'frozen 1\\n' "
                    '>"$workload/cgroup.events" && '
                    "printf 'usage_usec 1008498\\n' >\"$workload/cpu.stat\"",
                ),
                ("sh -c 'while :; do :; done' &", ": &"),
                ('"/proc/$(cat "$year/busy.pid")/stat"', '"$year/stat"'),
                ("/run/nvx/time/state", f"{posix}/state"),
                ("/sbin/nvx-time-probe clock --measure-ms 0", "nvx_time_probe"),
                ("nvx-exit", "nvx_exit"),
            ):
                self.assertIn(guest, script)
                script = script.replace(guest, host)
            calls = root / "calls"
            prelude = (
                "mountpoint() { :; }\n"
                'sleep() { [ "$1" != 3600 ] || return 1; '
                f"echo \"sleep $1\" >>'{posix}/calls'; }}\n"
                f"adjtimex() {{ echo \"adjtimex $*\" >>'{posix}/calls'; }}\n"
                "dmesg() { printf '[ 1.0] boot\\n[ 2.0] clocksource: tsc\\n'; }\n"
                f"nvx_time_probe() {{ echo probe >>'{posix}/calls'; "
                "printf 'nvx-time-probe 1.1 clock\\n'; }\n"
                'nvx_exit() { printf "NVX-EXIT %s\\n" "$1"; }\n'
            )
            result = subprocess.run(
                [shell],
                input=prelude + script,
                text=True,
                capture_output=True,
                timeout=300,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertNotIn("NVX-RESTORE-YEAR-FAIL", result.stdout)
            self.assertEqual((year / "frequency").read_bytes(), b"-13553\n")
            self.assertEqual((year / "ticks").read_bytes(), b"97 3\n")
            self.assertEqual((year / "usage").read_bytes(), b"1008498\n")
            self.assertEqual((year / "dmesg").read_bytes().strip(), b"2")
            # The workload's second, the clocks, then the slew and the second
            # that lets it take hold: no wait for a poll.
            self.assertEqual(
                calls.read_text().split("\n")[:-1],
                ["sleep 1", "probe", "adjtimex -o 5000", "sleep 1.2"],
            )

    # A KVM restore of restore-tsc-rate at +2000 ppm: OpenVMM's records of the
    # restore's partition rates and of its clock, then the guest's report.
    TSC_RATE_RATES = (
        "   0.002805806s  INFO openvmm_core::worker::dispatch::time_abi:  time ABI "
        'reference-time rates hypervisor="kvm" cpu_profile="intel.alderlake.v2" '
        "tsc_hz=0xadf34000 lineage_tsc_hz=0xadf34000 apic_hz=0x3b9aca00"
    )
    TSC_RATE_CLOCK = (
        "   0.004341973s  INFO openvmm_core::worker::dispatch::time_abi:  time ABI "
        "reference-time restore clock reference_time=0x80d4d1 capture_tsc=0x92a52681 "
        "downtime_ns=62930487 source=HostMonotonic pairing_ns=0x139 "
        "resumed_tsc=0x92a5599f tsc_hz=0xae4c4ce0 lineage_tsc_hz=0xadf34000 "
        "restart_us=0x5e total_us=0xb8"
    )
    TSC_RATE_REPORT = (
        "NVX-RESTORE-TSC-RATE: msr_tsc_hz=2924236000 measured_tsc_hz=2924235007 "
        "kernel_tsc_hz=2918400000 measurements=1"
    )
    TSC_RATE_SAMPLES = (
        "NVX-RESTORE-TSC-RATE-SAMPLE: index=1 flags=0x08 generation=1 "
        "status=free-running utc_ns=1797316215722029863 reference_time=33292204 "
        "pairing_ns=100 disruption=0 correction=0 correction_bound=66 "
        "max_error_us=16000000 before=33292143 after=33292423 "
        "realtime_ns=1797316215722049020 theta_ns=3943 epsilon_ns=2447 frequency=0 "
        "frequency_limited=0",
        "NVX-RESTORE-TSC-RATE-SAMPLE: index=2 flags=0x08 generation=1 "
        "status=free-running utc_ns=1797316220725046839 reference_time=83322373 "
        "pairing_ns=100 disruption=0 correction=0 correction_bound=66 "
        "max_error_us=16000000 before=83322281 after=83322822 "
        "realtime_ns=1797316220725090020 theta_ns=3419 epsilon_ns=2994 frequency=0 "
        "frequency_limited=0",
    )
    TSC_RATE_REFUSAL = (
        b"fatal error: [E_TEST_HOOK] failed to launch vm worker\n"
        b"    1: [E_TEST_HOOK] WHP cannot run the guest TSC at another rate than the "
        b"hypervisor's\n"
    )
    # The replacements that make the samples those of a host whose time
    # service synchronizes host UTC and updated it between them: their maximum
    # error, 3000 us at the first, would otherwise have grown to at least
    # 5500 us in their 5 s.
    TSC_RATE_UPDATED = (
        ("status=free-running", "status=synchronized"),
        ("max_error_us=16000000 before=33292143", "max_error_us=3000 before=33292143"),
        ("max_error_us=16000000 before=83322281", "max_error_us=1000 before=83322281"),
    )

    def _tsc_rate_output(
        self, *replacements: tuple[str, str], drop: str | None = None
    ) -> bytes:
        """Return the output of the +2000 ppm restore, with each of
        ``replacements`` made, and without the lines that hold ``drop``."""
        lines = (
            self.TSC_RATE_RATES,
            self.TSC_RATE_CLOCK,
            self.TSC_RATE_REPORT,
            *self.TSC_RATE_SAMPLES,
            "OPENVMM-SNAPSHOT-RESTORE-OK",
        )
        text = "".join(
            f"{line}\r\n" for line in lines if drop is None or drop not in line
        )
        for old, new in replacements:
            self.assertIn(old, text)
            text = text.replace(old, new)
        return text.encode()

    def test_restore_tsc_rate_check_accepts_a_restore_at_the_scaled_rate(self):
        summary = microvm_tests.check_restore_tsc_rate(
            self._tsc_rate_output(), ppm=2000, context="scaled"
        )
        for fact in (
            "scaled: OpenVMM ran the guest TSC at 2924236000 Hz, +1999.7 ppm off the "
            "destination's 2918400000 Hz",
            "the guest measured 2924235007 Hz against its raw monotonic clock "
            "(-0.3 ppm)",
            "its time samples paired within 2994 ns",
            "host UTC ran at -2.0 ppm against its reference time (published +0.0 ppm)",
            "its kernel keeps the 2918400000 Hz",
        ):
            self.assertIn(fact, summary)
        # A restore without the hook, at a hypervisor's rate that is no whole
        # number of kHz, as WHP's.
        microvm_tests.check_restore_tsc_rate(
            self._tsc_rate_output(
                ("tsc_hz=0xadf34000 lineage", "tsc_hz=0xadf3421d lineage"),
                ("tsc_hz=0xae4c4ce0", "tsc_hz=0xadf3421d"),
                ("msr_tsc_hz=2924236000", "msr_tsc_hz=2918400541"),
                ("measured_tsc_hz=2924235007", "measured_tsc_hz=2918400657"),
            ),
            ppm=0,
            context="control",
        )
        # Samples latched anywhere within brackets of reads 9280 and 9541
        # ticks wide widen the rate check's allowance by 188.1 ppm, past the
        # 1081.8 ppm by which host UTC then runs from its published correction.
        microvm_tests.check_restore_tsc_rate(
            self._tsc_rate_output(
                ("before=33292143", "before=33283143"),
                ("after=83322822", "after=83331822"),
                ("correction=0 ", f"correction={900 << 16} "),
            ),
            ppm=2000,
            context="wide",
        )
        # A window between whose samples the host's time service updated host
        # UTC still times the rate when host UTC ran at its published
        # correction.
        microvm_tests.check_restore_tsc_rate(
            self._tsc_rate_output(*self.TSC_RATE_UPDATED),
            ppm=2000,
            context="updated",
        )

    def test_restore_tsc_rate_check_names_each_failure(self):
        unscaled = (
            ("tsc_hz=0xae4c4ce0", "tsc_hz=0xadf34000"),
            ("msr_tsc_hz=2924236000", "msr_tsc_hz=2918400000"),
            ("measured_tsc_hz=2924235007", "measured_tsc_hz=2918400038"),
        )
        # Within the 250 ppm in which KVM leaves a requested rate unscaled, the
        # MSR reads the requested rate while the TSC runs on at the host's, so
        # the guest's report measures it three times.
        tolerated = (
            ("tsc_hz=0xae4c4ce0", f"tsc_hz={2_918_983_000:#x}"),
            ("msr_tsc_hz=2924236000", "msr_tsc_hz=2918983000"),
            ("measured_tsc_hz=2924235007", "measured_tsc_hz=2918400038"),
            ("measurements=1", "measurements=3"),
        )
        # A reference TSC page that counted the TSC at its old rate ran the
        # guest's reference time 2000 ppm fast.
        old_rate = ("before=83322281 after=83322822", "before=83422281 after=83422822")
        cases = (
            (
                2000,
                self._tsc_rate_output(*unscaled),
                "OpenVMM ran VP 0's TSC at 2918400000 Hz, not the 2924236000 Hz of "
                "the destination's 2918400000 Hz +2000 ppm",
            ),
            (
                200,
                self._tsc_rate_output(*tolerated),
                "the guest measured its TSC at 2918400038 Hz against its raw "
                "monotonic clock, -199.7 ppm off its TSC rate MSR's 2918983000 Hz, "
                "beyond 100 ppm, in 3 measurements",
            ),
            (
                2000,
                self._tsc_rate_output(("msr_tsc_hz=2924236000", "msr_tsc_hz=1")),
                "the guest's TSC rate MSR reads 1 Hz, not the 2924236000 Hz at which "
                "OpenVMM ran its TSC",
            ),
            (
                2000,
                self._tsc_rate_output(
                    (
                        " theta_ns=3419 epsilon_ns=2994 frequency=0 frequency_limited=0",
                        "",
                    )
                ),
                "time sample 2 did not pair with the guest's clocks: index=2 "
                "flags=0x08",
            ),
            # A reference TSC page that counted the TSC at its old rate ran the
            # guest's reference time 2000 ppm fast.
            (
                2000,
                self._tsc_rate_output(old_rate),
                "host UTC ran at -1996.8 ppm against the guest's reference time in "
                "5.0 s, not at its published correction of +0.0 ppm, within "
                "1008.2 ppm",
            ),
            # The same rate between samples around an update of host UTC by the
            # host's time service, which may begin a slew of it, leaves the last
            # window inconclusive.
            (
                2000,
                self._tsc_rate_output(*self.TSC_RATE_UPDATED, old_rate),
                "the host's time service updated host UTC between the samples: its "
                "maximum error went from 3000 to 1000 us in 5 whole seconds, not to "
                "at least 5500 us, and host UTC ran at -1996.8 ppm against the "
                "guest's reference time in 5.0 s, not at its published correction "
                "of +0.0 ppm, within 1008.2 ppm, in 3 attempts",
            ),
            # Samples between which host UTC was stepped can't time the rate.
            (
                2000,
                self._tsc_rate_output(
                    (
                        "disruption=0 correction=0 correction_bound=66 "
                        "max_error_us=16000000 before=83322281",
                        "disruption=1 correction=0 correction_bound=66 "
                        "max_error_us=16000000 before=83322281",
                    )
                ),
                "host UTC's disruption counter went from 0 to 1 between the time "
                "samples, so they can't time the rate, in 3 attempts",
            ),
            # A sample whose latch the guest bracketed loosely, as when its
            # vCPU was descheduled, can't time the rate.
            (
                2000,
                self._tsc_rate_output(
                    ("before=83322281 after=83322822", "before=83302281 after=83322822")
                ),
                "the guest read its reference time 20541 ticks apart around a time "
                "sample, beyond the 10000 that the rate check allows, in 3 attempts",
            ),
            (
                2000,
                self._tsc_rate_output(drop="restore clock"),
                "OpenVMM logged no 'time ABI reference-time restore clock' record",
            ),
            (
                2000,
                self._tsc_rate_output(drop="index=2"),
                "the guest printed 1 time samples, not samples 1 and 2",
            ),
        )
        for ppm, output, message in cases:
            with (
                self.subTest(message=message),
                self.assertRaisesRegex(RuntimeError, f"^rate: {re.escape(message)}"),
            ):
                microvm_tests.check_restore_tsc_rate(output, ppm=ppm, context="rate")

    def test_restore_tsc_rate_refusal_needs_e_test_hook_before_the_guest(self):
        microvm_tests.check_restore_tsc_rate_refusal(
            1, self.TSC_RATE_REFUSAL, context="refused"
        )
        with self.assertRaisesRegex(
            RuntimeError,
            "^refused: OpenVMM exited with status 0; OpenVMM's output lacks "
            r"'fatal error: \[E_TEST_HOOK\]' and 'cannot run the guest TSC at "
            "another rate'; the restored guest reached its marker$",
        ):
            microvm_tests.check_restore_tsc_rate_refusal(
                0, b"OPENVMM-SNAPSHOT-RESTORE-OK\r\n", context="refused"
            )

    def _run_restore_tsc_rate(
        self, backend: str, refused: openvmm_process.OpenvmmProcessResult | None = None
    ) -> tuple[MagicMock, MagicMock, MagicMock, MagicMock]:
        """Run the restore-tsc-rate scenario on ``backend``, whose hooked
        restore, if OpenVMM runs one alone, gives ``refused``, and return the
        mocks of the capture, OpenvmmProcess, the measured restores, and the
        rate check."""
        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "capture_snapshot") as capture,
            patch.object(microvm_tests, "OpenvmmProcess") as process,
            patch.object(
                microvm_tests, "_measure_restore", return_value=b"restored"
            ) as measure,
            patch.object(microvm_tests, "_check_restore_warp"),
            patch.object(microvm_tests, "_check_restore_status"),
            patch.object(
                microvm_tests, "check_restore_tsc_rate", return_value="checked"
            ) as check,
            redirect_stdout(io.StringIO()),
        ):
            process.return_value.__enter__.return_value.wait.return_value = refused
            microvm_tests.run_restore_tsc_rate(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                backend,
                memory_mib=128,
                timeout=60,
                output_dir=Path(temporary),
            )
        return capture, process, measure, check

    def test_restore_tsc_rate_restores_faster_and_slower_on_kvm(self):
        capture, process, measure, check = self._run_restore_tsc_rate("kvm")
        captured = capture.call_args
        command = captured.args[0]
        self.assertEqual(command[command.index("--processors") + 1], "2")
        self.assertEqual(captured.kwargs["processors"], 2)
        self.assertEqual(
            captured.kwargs["post_restore_script"],
            time_abi.warp_probe_script()
            + time_abi.status_script()
            + microvm_tests.restore_tsc_rate_script(),
        )
        process.assert_not_called()
        commands = [call.args[0] for call in measure.call_args_list]
        self.assertEqual(
            [command[-2:] for command in commands],
            [
                ["--x-time-abi-test-hook", "dest-rate-offset-ppm=2000"],
                ["--x-time-abi-test-hook", "dest-rate-offset-ppm=-2000"],
            ],
        )
        for call in measure.call_args_list:
            self.assertIn("--restore-snapshot", call.args[0])
            self.assertEqual(
                call.kwargs["environment"]["OPENVMM_LOG"],
                microvm_tests.TIME_ABI_RESTORE_LOG_FILTER,
            )
        self.assertEqual(
            [(call.args, call.kwargs["ppm"]) for call in check.call_args_list],
            [((b"restored",), 2000), ((b"restored",), -2000)],
        )

    def test_restore_tsc_rate_is_refused_on_mshv_and_whp(self):
        refused = openvmm_process.OpenvmmProcessResult(1, self.TSC_RATE_REFUSAL)
        for backend in ("mshv", "whp"):
            with self.subTest(backend=backend):
                _, process, measure, check = self._run_restore_tsc_rate(
                    backend, refused
                )
                hooked = process.call_args.args[0]
                self.assertEqual(
                    hooked[-2:], ["--x-time-abi-test-hook", "dest-rate-offset-ppm=2000"]
                )
                # The snapshot then restores without the hook, at the
                # hypervisor's rate.
                self.assertEqual(measure.call_args.args[0], hooked[:-2])
                self.assertEqual(check.call_args.kwargs["ppm"], 0)
        with self.assertRaisesRegex(
            RuntimeError,
            r"^restore at a TSC rate \+2000 ppm off: OpenVMM exited with status 0",
        ):
            self._run_restore_tsc_rate(
                "whp",
                openvmm_process.OpenvmmProcessResult(
                    0, b"OPENVMM-SNAPSHOT-RESTORE-OK\r\n"
                ),
            )

    def _run_tsc_rate_script(
        self, samples: tuple[str, ...], measured: tuple[str, ...] = ("2924235007",)
    ) -> list[str]:
        """Run the restore-tsc-rate report on what nvx-time-probe clock
        prints after the restore, with ``measured`` as the rate that each of
        its measurements gives in turn, and ``samples`` as what each nvx-time
        sample prints in turn, and return its output's lines."""
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        script = microvm_tests.restore_tsc_rate_script()
        for guest, host in (
            ("nvx-time-probe clock --msr --measure-ms 1000", "nvx_time_probe"),
            ("nvx-time sample", "nvx_time_sample"),
        ):
            self.assertIn(guest, script)
            script = script.replace(guest, host)
        # What nvx-time-probe clock prints, in part, after the restore.
        probe = (
            "nvx-time-probe 1.1 clock\n== clocks\n"
            "TSC                  123 on cpu 0 (0.000000042 s; "
            "tsc_minus_monotonic_ns=1)\n"
            "tsc_hz=2918400000 tsc_hz_source=kmsg-detected-processor\n"
            "tsc_hz_measured=@MEASURED@ (over 1000 ms against CLOCK_MONOTONIC_RAW)\n"
            "== msr (cpu 0)\n"
            f"msr {0x40000020:#010x} {'HV_X64_MSR_TIME_REF_COUNT':<34} : read "
            "faulted (#GP)\n"
            f"msr {0x40000022:#010x} {'HV_X64_MSR_TSC_FREQUENCY':<34} = 0xae4c4ce0 "
            "(2924236000)\n"
            f"msr {0x40000023:#010x} {'HV_X64_MSR_APIC_FREQUENCY':<34} = 0x3b9aca00 "
            "(1000000000)\n"
            "NVX-TIME-PROBE clock clocksource=hyperv_clocksource_tsc_page "
            "tsc_hz=2918400000\n"
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for index, rate in enumerate(measured):
                (root / f"probe{index}").write_text(
                    probe.replace("@MEASURED@", rate), encoding="utf-8"
                )
            for index, sample in enumerate(samples):
                (root / f"sample{index}").write_text(f"{sample}\n", encoding="utf-8")
            posix = root.as_posix()
            prelude = (
                "nvx_time_probe() {\n"
                f"    probed=$(cat '{posix}/probed' 2>/dev/null || echo 0)\n"
                f"    echo $((probed + 1)) >'{posix}/probed'\n"
                f"    cat '{posix}/probe'$probed\n"
                "}\n"
                "nvx_time_sample() {\n"
                f"    taken=$(cat '{posix}/taken' 2>/dev/null || echo 0)\n"
                f"    echo $((taken + 1)) >'{posix}/taken'\n"
                f"    cat '{posix}/sample'$taken\n"
                "}\n"
                "sleep() { :; }\n"
            )
            result = subprocess.run(
                [shell],
                input=prelude + script,
                text=True,
                capture_output=True,
                timeout=60,
                check=False,
            )
            taken = int((root / "taken").read_text(encoding="utf-8"))
            probed = int((root / "probed").read_text(encoding="utf-8"))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(taken, len(samples))
        self.assertEqual(probed, len(measured))
        return result.stdout.splitlines()

    def test_restore_tsc_rate_script_reports_what_the_check_reads(self):
        first, second = (sample.split(" ", 2)[2] for sample in self.TSC_RATE_SAMPLES)
        # The sample that the report discards, then the two that it prints.
        lines = self._run_tsc_rate_script(("flags=0x08 discarded", first, second))
        self.assertEqual(lines, [self.TSC_RATE_REPORT, *self.TSC_RATE_SAMPLES])
        microvm_tests.check_restore_tsc_rate(
            "\n".join((self.TSC_RATE_RATES, self.TSC_RATE_CLOCK, *lines)).encode(),
            ppm=2000,
            context="script",
        )

    def test_restore_tsc_rate_script_retries_inconclusive_samples(self):
        first, second = (sample.split(" ", 2)[2] for sample in self.TSC_RATE_SAMPLES)
        wide = first.replace("before=33292143", "before=33192143")
        unpaired = second.split(" theta_ns=", 1)[0]
        disrupted = second.replace("disruption=0", "disruption=1")
        synchronized = [
            sample.replace("status=free-running", "status=synchronized")
            for sample in (first, second)
        ]
        # The host's time service updated host UTC between samples whose
        # maximum error, 3000 us at the first, grew by less than 500 us a
        # second in their 5 s, and not between those whose grew by that much.
        synced = synchronized[0].replace("max_error_us=16000000", "max_error_us=3000")
        updated, grown = (
            synchronized[1].replace("max_error_us=16000000", f"max_error_us={error}")
            for error in (5499, 5500)
        )
        # A window with a sample read around more than 10000 ticks, one that
        # failed to pair, or one between whose samples host UTC's disruption
        # counter changed or the host's time service updated host UTC takes
        # another, up to three.
        for samples, printed in (
            (("discarded", wide, second, first, second), (first, second)),
            (("discarded", first, unpaired, first, second), (first, second)),
            (("discarded", first, disrupted, first, second), (first, second)),
            (("discarded", synced, updated, synced, grown), (synced, grown)),
            (
                ("discarded", wide, second, first, unpaired, wide, unpaired),
                (wide, unpaired),
            ),
            (
                ("discarded", synced, updated, first, disrupted, synced, updated),
                (synced, updated),
            ),
        ):
            with self.subTest(samples=samples):
                self.assertEqual(
                    self._run_tsc_rate_script(samples),
                    [
                        self.TSC_RATE_REPORT,
                        *(
                            f"NVX-RESTORE-TSC-RATE-SAMPLE: index={index} {sample}"
                            for index, sample in enumerate(printed, 1)
                        ),
                    ],
                )

    def test_restore_tsc_rate_script_retries_skewed_measurements(self):
        first, second = (sample.split(" ", 2)[2] for sample in self.TSC_RATE_SAMPLES)
        # A measurement more than 100 ppm off the TSC rate MSR's 2924236000 Hz,
        # as a vCPU descheduled at one of its ends gives, takes another, up to
        # three; one within 100 ppm ends them.
        for measured, printed in (
            (("2924559000", "2924235007"), ("2924235007", 2)),
            (("2923900000", "2924528423"), ("2924528423", 2)),
            (("2923900000", "2924559000", "2924558000"), ("2924558000", 3)),
        ):
            with self.subTest(measured=measured):
                lines = self._run_tsc_rate_script(
                    ("discarded", first, second), measured
                )
                self.assertEqual(
                    lines[0],
                    "NVX-RESTORE-TSC-RATE: msr_tsc_hz=2924236000 measured_tsc_hz="
                    f"{printed[0]} kernel_tsc_hz=2918400000 measurements={printed[1]}",
                )


if __name__ == "__main__":
    unittest.main()
