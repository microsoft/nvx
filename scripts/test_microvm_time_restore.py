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


if __name__ == "__main__":
    unittest.main()
