#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path
from typing import Any, cast
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parent))
from microvm_testing import (  # noqa: E402
    posix_shell as _posix_shell,
)
from nvx_tools import (  # noqa: E402
    microvm_tests,
    openvmm_process,
    time_abi,
)


def _canceled_capture_output(
    backend: str,
    *,
    rcu: str | None = "0",
    restored: bool = False,
    generation: int = 0,
    status: int | None = 0,
) -> bytes:
    """Return what the guest prints for the checks after a released snapshot
    request: the status query's lines, then the RCU suppression flag."""
    rates = f"tsc_hz=2793437000 lapic_hz={time_abi.LAPIC_HZ[backend]}"
    lines = [
        f"NVX-TIME-ABI: v=1 phase=boot status=ok cpus=1 {rates} "
        f"generation={generation} elapsed_us=2390"
    ]
    if restored:
        lines.append(
            f"NVX-TIME-ABI: v=1 phase=restore status=ok cpus=1 {rates} "
            "generation=1 elapsed_us=310"
        )
    lines.append(
        "NVX-TIME-ABI: v=1 phase=runtime status=synchronized generation=0 "
        "discontinuities=0 offset_ns=-1200 uncertainty_ns=900 rejected_samples=0 "
        "last_sample_error=none"
    )
    if status is not None:
        lines.append(f"NVX-TIME-STATUS-EXIT status={status}")
    if rcu is not None:
        lines.append(f"NVX-CANCELED-CAPTURE-RCU {rcu}")
    lines.append("NVX-CANCELED-CAPTURE-DONE")
    return "".join(f"{line}\r\n" for line in lines).encode()


class SnapshotTests(unittest.TestCase):
    def test_snapshot_restore_runs_the_time_abi_steps_through_nvx_time(self):
        snapshot = (
            Path(__file__).parents[1] / "guest" / "common" / "nvx-snapshot"
        ).read_text(encoding="utf-8")

        self.assertIn(
            "generation_id=$(/sbin/nvx-time generation-id)",
            snapshot,
        )
        self.assertIn(
            '/sbin/nvx-time capture "$capture_request" "$generation_id" "$entropy"',
            snapshot,
        )
        # An untiered restore with nothing to activate finishes inside the
        # capture helper (metadata 2), so no second process starts.
        self.assertIn(
            '[ "$snapshot_tier" = legacy ] && finish_option=--finish', snapshot
        )
        self.assertIn('${finish_option:+"$finish_option"}', snapshot)
        self.assertIn("2) stall_detectors_suppressed=false ;;", snapshot)
        self.assertIn(
            'generation_id=$(/sbin/nvx-reseed "$entropy" "$generation_id")',
            snapshot,
        )
        self.assertIn(
            '/sbin/nvx-reseed --generation-only "$entropy" "$generation_id"',
            snapshot,
        )
        self.assertIn('export NVX_VM_GENERATION_ID="$generation_id"', snapshot)
        self.assertNotIn("/dev/port", snapshot)
        self.assertIn('[ "$range_count" -eq 0 ]', snapshot)
        self.assertIn("PACKET_ACK_REQUIRED=4", snapshot)
        self.assertIn(
            '/sbin/nvx-time restore-finish --ack --new-cpus "$restore_new_cpus"',
            snapshot,
        )
        self.assertIn('console_status "NVX-SNAPSHOT-ERROR: $*"', snapshot)
        for stage in (
            "packet",
            "network",
            "entropy",
            "identity",
            "runtime-hook",
            "acknowledge",
        ):
            self.assertIn(
                f'console_status "NVX-POST-RESTORE-STAGE: {stage}"',
                snapshot,
            )
        self.assertIn(
            '"NVX-MEMORY-ONLINE-OK: added_bytes=0 '
            'memtotal_kib=$memtotal_kib elapsed_us=0"',
            snapshot,
        )
        # Guest preparation steps 1 and 2 (doc/design/5.3-snapshot-protocol.md)
        # precede the barriers and the request.
        pre_capture = snapshot.index("/sbin/nvx-time pre-capture || exit 1")
        freeze = snapshot.index('echo 1 >"$container_cgroup/cgroup.freeze"')
        capture = snapshot.index("/sbin/nvx-time capture")
        self.assertLess(pre_capture, freeze)
        self.assertLess(freeze, capture)
        # A rejected capture thaws the barriers before it restores the stall
        # detectors.
        cleanup_start = snapshot.index("cleanup() {")
        cleanup = snapshot[cleanup_start : snapshot.index("\n}\n", cleanup_start)]
        self.assertLess(
            cleanup.index("cgroup.freeze"), cleanup.index("nvx-time cancel-capture")
        )

    def test_snapshot_console_diagnostics_are_nonfatal_and_ordered(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        snapshot = (
            Path(__file__).parents[1] / "guest" / "common" / "nvx-snapshot"
        ).read_text(encoding="utf-8")

        markers = [
            'console_status "NVX-POST-RESTORE-STAGE: packet"',
            'console_status "NVX-POST-RESTORE-STAGE: network"',
            'console_status "NVX-POST-RESTORE-STAGE: entropy"',
            'console_status "NVX-POST-RESTORE-STAGE: identity"',
            'console_status "NVX-POST-RESTORE-STAGE: runtime-hook"',
            'console_status "NVX-POST-RESTORE-STAGE: acknowledge"',
        ]
        positions = [snapshot.index(marker) for marker in markers]
        self.assertEqual(positions, sorted(positions))

        functions_start = snapshot.index("console_status() {")
        functions_end = snapshot.index("\n}\n\ncleanup()", functions_start) + 3
        functions = snapshot[functions_start:functions_end]
        functions = functions.replace(">/dev/console", '>"$console_target"')
        functions = functions.replace("/sbin/nvx-exit", "nvx_exit")

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            console_target = root / "console-directory"
            console_target.mkdir()
            exit_record = root / "exit-record"
            result = subprocess.run(
                [shell, "-s", "--", str(console_target), str(exit_record)],
                input=(
                    "set -eu\n"
                    "console_target=$1\n"
                    "exit_record=$2\n"
                    "post_restore_pending=false\n"
                    'nvx_exit() { printf "%s\\n" "$1" >"$exit_record"; }\n'
                    f"{functions}\n"
                    'console_status "unavailable console is non-fatal"\n'
                    'fail_closed "synthetic restore failure"\n'
                ),
                text=True,
                capture_output=True,
                timeout=5,
                check=False,
            )

            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertEqual(exit_record.read_text(encoding="ascii"), "1\n")
            self.assertEqual(
                result.stderr,
                "nvx-snapshot: synthetic restore failure; terminating the VM\n",
            )

    def test_plain_untiered_restore_prints_nothing(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        snapshot = (
            Path(__file__).parents[1] / "guest" / "common" / "nvx-snapshot"
        ).read_text(encoding="utf-8")
        helpers_start = snapshot.index("console_status() {")
        helpers_end = snapshot.index("\n}\n\ncleanup()", helpers_start) + 3
        restore_start = snapshot.index("post_restore() {")
        restore_end = snapshot.index("\n}\n", snapshot.index("finish_restore() {")) + 3
        functions = (
            snapshot[helpers_start:helpers_end] + snapshot[restore_start:restore_end]
        )
        functions = functions.replace(">/dev/console", '>>"$console_log"')
        functions = functions.replace("/sbin/nvx-exit", "nvx_exit")
        functions = functions.replace("/sbin/nvx-time", "nvx_time")
        generation_id = "0123456789abcdef0123456789abcdef"

        def restore(flags: int) -> tuple[str, str, str]:
            with tempfile.TemporaryDirectory() as temporary:
                result = subprocess.run(
                    [shell, "-s", "--", temporary],
                    input=(
                        "set -eu\n"
                        'console_log="$1/console"\n'
                        'calls="$1/nvx-time"\n'
                        ': >"$console_log"\n'
                        ': >"$calls"\n'
                        "snapshot_tier=legacy\n"
                        "PACKET_MEMORY_TARGET=2\n"
                        "PACKET_ACK_REQUIRED=4\n"
                        "restore_new_cpus=none\n"
                        "post_restore_pending=false\n"
                        "nvx_exit() { :; }\n"
                        'nvx_time() { printf "%s\\n" "$*" >>"$calls"; }\n'
                        'activate_restore_memory() { echo "memory $*"; }\n'
                        f"{functions}\n"
                        f"post_restore {flags} 0 0 {generation_id} - 0\n"
                        'echo "pending=$post_restore_pending"\n'
                    ),
                    text=True,
                    capture_output=True,
                    timeout=5,
                    check=False,
                )
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                root = Path(temporary)
                return (
                    (root / "console").read_text(encoding="ascii"),
                    result.stdout,
                    (root / "nvx-time").read_text(encoding="ascii"),
                )

        # No processors or memory to add: no console bytes on the restore path.
        self.assertEqual(
            restore(0), ("", "pending=false\n", "restore-finish --new-cpus none\n")
        )
        self.assertEqual(
            restore(4),
            ("", "pending=false\n", "restore-finish --ack --new-cpus none\n"),
        )
        # A memory target keeps its stage and completion lines.
        console, stdout, calls = restore(2)
        self.assertEqual(
            console,
            "NVX-POST-RESTORE-STAGE: packet\nNVX-POST-RESTORE-STAGE: acknowledge\n",
        )
        self.assertEqual(
            stdout, "memory 0\nNVX-POST-RESTORE-OK: tier=legacy\npending=false\n"
        )
        self.assertEqual(calls, "restore-finish --new-cpus none\n")

    def test_capture_metadata_2_leaves_no_restore_work_to_the_shell(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        snapshot = (
            Path(__file__).parents[1] / "guest" / "common" / "nvx-snapshot"
        ).read_text(encoding="utf-8")
        start = snapshot.index('case "${1:-}" in\n    0) ;;')
        dispatch = snapshot[start : snapshot.index("\nesac\n", start) + 6]
        generation_id = "0123456789abcdef0123456789abcdef"

        def dispatch_metadata(metadata: str) -> tuple[int, str]:
            result = subprocess.run(
                [shell, "-s"],
                input=(
                    "set -eu\n"
                    "stall_detectors_suppressed=true\n"
                    'post_restore() { echo "post_restore $*"; }\n'
                    'fail_closed() { echo "fail_closed $*"; exit 1; }\n'
                    f"set -- {metadata}\n"
                    f"{dispatch}"
                    'echo "suppressed=$stall_detectors_suppressed"\n'
                ),
                text=True,
                capture_output=True,
                timeout=5,
                check=False,
            )
            return result.returncode, result.stdout

        # No restore: the cleanup trap restores the stall detectors.
        self.assertEqual(dispatch_metadata("0"), (0, "suppressed=true\n"))
        # nvx-time finished the restore and handed it to the daemon.
        self.assertEqual(
            dispatch_metadata(f"2 4 0 0 {generation_id} - 0"),
            (0, "suppressed=false\n"),
        )
        self.assertEqual(
            dispatch_metadata(f"1 4 2 0 {generation_id} 10.0.0.1 1"),
            (
                0,
                f"post_restore 4 2 0 {generation_id} 10.0.0.1 1\nsuppressed=false\n",
            ),
        )
        self.assertEqual(
            dispatch_metadata("3"),
            (1, "fail_closed snapshot capture metadata is invalid\n"),
        )

    def test_untiered_restore_applies_its_network_settings_before_the_acknowledgement(
        self,
    ):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        snapshot = (
            Path(__file__).parents[1] / "guest" / "common" / "nvx-snapshot"
        ).read_text(encoding="utf-8")

        def function(name: str) -> str:
            start = snapshot.index(f"{name}() {{")
            return snapshot[start : snapshot.index("\n}\n", start) + 3]

        functions = "".join(
            function(name)
            for name in (
                "console_status",
                "fail_closed",
                "cmdline_value",
                "apply_restore_network",
                "post_restore",
                "finish_restore",
            )
        )
        for code, stand_in in (
            (">/dev/console", '>>"$console_log"'),
            ("/sbin/nvx-exit", "nvx_exit"),
            ("/sbin/nvx-time", "nvx_time"),
            ("</proc/cmdline", '<"$cmdline_file"'),
            (">/etc/resolv.conf", '>"$resolver"'),
            ("[ -x /sbin/nvx-ingress ]", '[ -x "$ingress" ]'),
            ('/sbin/nvx-ingress start "$gateway"', '"$ingress" start "$gateway"'),
        ):
            self.assertIn(code, functions)
            functions = functions.replace(code, stand_in)
        generation_id = "0123456789abcdef0123456789abcdef"

        def restore(
            dns_server: str,
            announce: str,
            *,
            command_line: str = "virtnet_ip=10.0.0.2 virtnet_gw=10.0.0.1",
            ingress: int | None = 0,
            resolver: str = "resolv.conf",
        ) -> tuple[int, str, str, str, str, str]:
            """Run the repair of a restore whose packet names ``dns_server``
            and asks for the announcement of the guest's listeners when
            ``announce`` is 1, with a stand-in for nvx-ingress that exits with
            ``ingress``, or none, and return the shell's status, stdout, and
            stderr, the console, the calls of nvx-ingress and of nvx-time in
            order, and the resolver file."""
            with tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                (root / "cmdline").write_text(command_line + "\n", encoding="ascii")
                if ingress is not None:
                    program = root / "nvx-ingress"
                    program.write_text(
                        "#!/bin/sh\n"
                        f'printf "nvx-ingress %s\\n" "$*" >>"{root}/nvx-time"\n'
                        f"exit {ingress}\n",
                        encoding="ascii",
                    )
                    program.chmod(0o755)
                result = subprocess.run(
                    [shell, "-s", "--", temporary, resolver],
                    input=(
                        "set -eu\n"
                        'console_log="$1/console"\n'
                        'calls="$1/nvx-time"\n'
                        'cmdline_file="$1/cmdline"\n'
                        'resolver="$1/$2"\n'
                        'ingress="$1/nvx-ingress"\n'
                        ': >"$console_log"\n'
                        ': >"$calls"\n'
                        "snapshot_tier=legacy\n"
                        "PACKET_MEMORY_TARGET=2\n"
                        "PACKET_ACK_REQUIRED=4\n"
                        "restore_new_cpus=none\n"
                        "post_restore_pending=false\n"
                        'nvx_exit() { echo "exit $1"; }\n'
                        # The acknowledgement records what the resolver
                        # names by then.
                        "nvx_time() {\n"
                        '    printf "%s resolver=%s\\n" "$*" \\\n'
                        '        "$(cat "$resolver" 2>/dev/null)" >>"$calls"\n'
                        "}\n"
                        f"{functions}\n"
                        f"post_restore 4 0 0 {generation_id} {dns_server} {announce}\n"
                        'echo "pending=$post_restore_pending"\n'
                    ),
                    text=True,
                    capture_output=True,
                    timeout=5,
                    check=False,
                )
                return (
                    result.returncode,
                    result.stdout,
                    result.stderr,
                    (root / "console").read_text(encoding="ascii"),
                    (root / "nvx-time").read_text(encoding="ascii"),
                    (
                        (root / "resolv.conf").read_text(encoding="ascii")
                        if (root / "resolv.conf").exists()
                        else ""
                    ),
                )

        stages = (
            "NVX-POST-RESTORE-STAGE: packet\n"
            "NVX-POST-RESTORE-STAGE: network\n"
            "NVX-POST-RESTORE-STAGE: acknowledge\n"
        )
        # The resolver names the DNS server, and nvx-ingress starts the
        # announcer to the IPv4 gateway, before the acknowledgement.
        self.assertEqual(
            restore("10.0.0.1", "1"),
            (
                0,
                "NVX-POST-RESTORE-OK: tier=legacy\npending=false\n",
                "",
                stages,
                "nvx-ingress start 10.0.0.1\n"
                "restore-finish --ack --new-cpus none resolver=nameserver 10.0.0.1\n",
                "nameserver 10.0.0.1\n",
            ),
        )
        # Either setting alone.
        self.assertEqual(
            restore("fd00::a00:1", "0")[3:],
            (
                stages,
                "restore-finish --ack --new-cpus none "
                "resolver=nameserver fd00::a00:1\n",
                "nameserver fd00::a00:1\n",
            ),
        )
        self.assertEqual(
            restore("-", "1")[3:],
            (
                stages,
                "nvx-ingress start 10.0.0.1\n"
                "restore-finish --ack --new-cpus none resolver=\n",
                "",
            ),
        )
        # Settings that ask for nothing leave a plain restore quiet.
        self.assertEqual(
            restore("-", "0"),
            (
                0,
                "pending=false\n",
                "",
                "",
                "restore-finish --ack --new-cpus none resolver=\n",
                "",
            ),
        )

        # A failure fails the restore, which is never acknowledged. An
        # announcer that does not start, as when no privileged source port is
        # free for its socket, is one.
        failures: tuple[tuple[tuple[str, str, dict[str, Any]], str, str], ...] = (
            (
                ("-", "1", {"command_line": "virtnet_ip=10.0.0.2"}),
                "listener announcements need an IPv4 gateway",
                "",
            ),
            (
                ("-", "1", {"ingress": None}),
                "listener announcements need /sbin/nvx-ingress",
                "",
            ),
            (
                ("10.0.0.1", "1", {"ingress": 1}),
                "failed to start nvx-ingress",
                "nvx-ingress start 10.0.0.1\n",
            ),
            (
                ("10.0.0.1", "0", {"resolver": "missing/resolv.conf"}),
                "failed to name the DNS server in /etc/resolv.conf",
                "",
            ),
            (("-", "2", {}), "restore packet metadata is invalid", ""),
            (("10.0.0.z", "0", {}), "restore packet metadata is invalid", ""),
        )
        for (dns_server, announce, options), error, started in failures:
            status, stdout, stderr, _, calls, _ = restore(
                dns_server, announce, **options
            )
            self.assertEqual(status, 1, (error, stdout, stderr))
            self.assertIn("exit 1\n", stdout)
            self.assertIn(f"nvx-snapshot: {error}; terminating the VM\n", stderr)
            self.assertEqual(calls, started)

    def test_canceled_capture_checks_query_status_and_rcu_suppression(self):
        script = microvm_tests.canceled_capture_checks()
        query = time_abi.status_script().removesuffix("\n") + "; "
        self.assertTrue(script.startswith(query))
        # One console line, which the shell reads whole before it runs any of
        # it, so that the terminal echoes none of it into the status lines.
        self.assertEqual(script.count("\n"), 1)
        self.assertTrue(script.endswith("\n"))
        self.assertIn(
            "$(cat /sys/module/rcupdate/parameters/rcu_cpu_stall_suppress)", script
        )
        # The command never contains a whole marker, so the console's echo of
        # it, wrapped or not, can't stand in for the guest's answers.
        for marker in (
            microvm_tests.CANCELED_CAPTURE_RCU_PREFIX,
            microvm_tests.CANCELED_CAPTURE_DONE_MARKER,
        ):
            self.assertNotIn(marker.decode().strip(), script)
        # The shell prints both markers whole.
        shell = shutil.which("sh")
        if shell is None:
            self.skipTest("no POSIX shell")
        answers = subprocess.run(
            [shell, "-c", script.removeprefix(query)],
            capture_output=True,
            check=True,
        ).stdout
        lines = answers.splitlines()
        self.assertEqual(lines[-1], microvm_tests.CANCELED_CAPTURE_DONE_MARKER)
        self.assertTrue(lines[0].startswith(microvm_tests.CANCELED_CAPTURE_RCU_PREFIX))

    def test_canceled_capture_requires_generation_zero_and_no_suppression(self):
        command = ["openvmm", "--hypervisor", "kvm", "--kernel", "vmlinux"]
        checks = microvm_tests.canceled_capture_checks().encode()
        echoed = b"~ # " + checks.replace(b"\n", b"\r\n")
        microvm_tests.check_canceled_capture(
            echoed + _canceled_capture_output("kvm"), command
        )
        for output, message in (
            (_canceled_capture_output("kvm", rcu="1"), "rcu_cpu_stall_suppress is '1'"),
            (
                _canceled_capture_output("kvm", restored=True),
                "reported a restore at generation=1",
            ),
            (
                _canceled_capture_output("kvm", generation=1),
                "generation=1 is not 0 at cold boot",
            ),
            (_canceled_capture_output("kvm", status=1), "nvx-time status exited 1"),
            (
                _canceled_capture_output("kvm", status=None),
                "nvx-time status did not finish",
            ),
            (
                _canceled_capture_output("kvm", rcu=None),
                "expected exactly one b'NVX-CANCELED-CAPTURE-RCU ' marker, found 0",
            ),
        ):
            with self.subTest(message=message):
                with self.assertRaisesRegex(RuntimeError, re.escape(message)) as raised:
                    microvm_tests.check_canceled_capture(output, command)
                self.assertTrue(
                    str(raised.exception).startswith(
                        "after the released snapshot request: "
                    )
                )

    def test_snapshot_request_line_prints_its_markers_whole(self):
        status = microvm_tests.SNAPSHOT_ROLLBACK_STATUS_PREFIX
        done = microvm_tests.SNAPSHOT_ROLLBACK_CONTINUED_MARKER
        line = microvm_tests.snapshot_request_line(status, done)
        self.assertTrue(line.startswith("nvx-snapshot; "))
        self.assertNotIn("\n", line)
        # The line never contains a whole marker, so the console's echo of
        # it, wrapped or not, can't stand in for the guest's answers.
        for marker in (status, done):
            self.assertNotIn(marker.decode(), line)
        shell = shutil.which("sh")
        if shell is None:
            self.skipTest("no POSIX shell")
        for request, code in (("true", b"0"), ("false", b"1")):
            with self.subTest(request=request):
                answers = subprocess.run(
                    [shell, "-c", line.replace("nvx-snapshot", request, 1)],
                    capture_output=True,
                    check=True,
                ).stdout
                self.assertEqual(answers.splitlines(), [status + code, done])

    def test_capture_profile_phases_find_records_that_share_a_line(self):
        record = b"OPENVMM_SNAPSHOT_PROFILE_V1 operation=%s phase=%s exclusive=1 pid=7"
        output = (
            record % (b"capture", b"input_gate")
            + b"\n~ # "
            + record % (b"capture", b"quiesce")
            + b"guest bytes\r\n"
            + record % (b"restore", b"artifact_open")
            + b"\n"
            + record % (b"capture", b"save_state")
            + b"\n"
        )
        self.assertEqual(
            microvm_tests.capture_profile_phases(output),
            ["input_gate", "quiesce", "save_state"],
        )
        self.assertEqual(microvm_tests.capture_profile_phases(b"~ # quiesce\n"), [])

    def _run_snapshot_rollback(
        self,
        *,
        status: int = 0,
        failed_phases: Sequence[str] = (
            "input_gate",
            "quiesce",
            "save_state",
            "memory_handle_flush",
        ),
        source_continues: bool = False,
    ) -> list[tuple[str, object]]:
        """Run snapshot-rollback against fake OpenVMM processes and return
        what the scenario did, in order.

        The source's first request fails after `failed_phases` and returns
        with `status`; its second publishes a snapshot, unless
        `source_continues` makes it return in the source.
        """
        events: list[tuple[str, object]] = []
        boot_command = [
            "openvmm",
            "--hypervisor",
            "kvm",
            "--memory",
            "128M",
            "--kernel",
            "vmlinux",
        ]

        def profile(*phases: str) -> bytes:
            return b"".join(
                b"OPENVMM_SNAPSHOT_PROFILE_V1 operation=capture phase=%s "
                b"exclusive=1 duration_ns=1 process_elapsed_ns=2 pid=3\n"
                % phase.encode()
                for phase in phases
            )

        class FakeProcess:
            def __init__(
                self,
                command: Sequence[str],
                log_path: Path,
                *,
                environment: Mapping[str, str] | None = None,
            ) -> None:
                self.command = list(command)
                self.console = bytearray()
                events.append(("start", log_path.name))
                if "--snapshot-destination" in command:
                    destination = command[command.index("--snapshot-destination") + 1]
                    self.destination: Path | None = Path(destination)
                    events.append(("environment", environment))
                    events.append(("memory", command[command.index("--memory") + 1]))
                else:
                    self.destination = None
                    restored = microvm_tests.SNAPSHOT_ROLLBACK_RESTORED_STATUS_PREFIX
                    self.console.extend(
                        restored
                        + b"0\r\n"
                        + microvm_tests.SNAPSHOT_ROLLBACK_RESTORED_MARKER
                        + b"\r\n"
                    )

            def __enter__(self):
                return self

            def __exit__(
                self,
                _exception_type: type[BaseException] | None,
                _exception: BaseException | None,
                _traceback: object | None,
            ) -> None:
                return None

            @property
            def output(self) -> bytes:
                return bytes(self.console)

            def wait_for(self, expected: bytes, _timeout: float) -> None:
                events.append(("wait_for", expected))

            def wait_for_line(self, expected: bytes, _timeout: float) -> None:
                events.append(("wait_for_line", expected))

            def send_line(self, line: str) -> None:
                assert self.destination is not None
                parent = self.destination.parent
                events.append(("send_line", line))
                events.append(
                    ("parent", sorted(parent.iterdir()) if parent.exists() else None)
                )
                if (
                    microvm_tests.SNAPSHOT_ROLLBACK_CONTINUED_MARKER.decode()[4:]
                    in line
                ):
                    self.console.extend(
                        profile(*failed_phases)
                        + microvm_tests.SNAPSHOT_ROLLBACK_STATUS_PREFIX
                        + str(status).encode()
                        + b"\r\n"
                        + microvm_tests.SNAPSHOT_ROLLBACK_CONTINUED_MARKER
                        + b"\r\n"
                    )
                elif source_continues:
                    self.console.extend(
                        profile("input_gate", "quiesce", "save_state")
                        + microvm_tests.SNAPSHOT_ROLLBACK_RESTORED_STATUS_PREFIX
                        + b"0\r\n"
                        + microvm_tests.SNAPSHOT_ROLLBACK_RESTORED_MARKER
                        + b"\r\n"
                    )
                else:
                    self.destination.mkdir()
                    self.console.extend(
                        profile(
                            "input_gate",
                            "quiesce",
                            "save_state",
                            "publication_commit",
                            "publication",
                        )
                    )

            def send_bytes(self, data: bytes) -> None:
                events.append(("send_bytes", data.decode()))
                self.console.extend(_canceled_capture_output("kvm"))

            def wait(self, _timeout: float) -> openvmm_process.OpenvmmProcessResult:
                events.append(("wait", None))
                return openvmm_process.OpenvmmProcessResult(0, bytes(self.console))

        with (
            patch.object(
                microvm_tests, "workload_boot_command", return_value=boot_command
            ),
            patch.object(microvm_tests, "OpenvmmProcess", side_effect=FakeProcess),
        ):
            microvm_tests.run_snapshot_rollback(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initramfs"),
                "kvm",
                memory_mib=128,
                timeout=1,
                output_dir=Path("logs"),
            )
        return events

    def test_snapshot_rollback_fails_a_capture_after_its_quiesce_and_captures_again(
        self,
    ):
        events = self._run_snapshot_rollback()

        memory = cast(str, dict(events)["memory"])
        self.assertTrue(memory.startswith("size=128M,file="), memory)
        # The RAM file lies outside the destination's parent.
        self.assertEqual(
            Path(memory.removeprefix("size=128M,file=")).name, "memory.bin"
        )
        first = microvm_tests.snapshot_request_line(
            microvm_tests.SNAPSHOT_ROLLBACK_STATUS_PREFIX,
            microvm_tests.SNAPSHOT_ROLLBACK_CONTINUED_MARKER,
        )
        second = (
            microvm_tests.snapshot_request_line(
                microvm_tests.SNAPSHOT_ROLLBACK_RESTORED_STATUS_PREFIX,
                microvm_tests.SNAPSHOT_ROLLBACK_RESTORED_MARKER,
            )
            + "; nvx-exit 0"
        )
        self.assertEqual(
            events,
            [
                ("start", "snapshot-rollback-capture.log"),
                ("environment", {"OPENVMM_STARTUP_PROFILE": "1"}),
                ("memory", memory),
                ("wait_for", microvm_tests.BOOT_MARKER),
                # The parent is gone when the guest requests the first capture.
                ("send_line", first),
                ("parent", None),
                ("wait_for_line", microvm_tests.SNAPSHOT_ROLLBACK_CONTINUED_MARKER),
                ("send_bytes", microvm_tests.canceled_capture_checks()),
                ("wait_for_line", microvm_tests.CANCELED_CAPTURE_DONE_MARKER),
                # It is back, and empty, for the second.
                ("send_line", second),
                ("parent", []),
                ("wait", None),
                ("start", "snapshot-rollback-restore.log"),
                ("wait_for_line", microvm_tests.SNAPSHOT_ROLLBACK_RESTORED_MARKER),
                ("wait", None),
            ],
        )

    def test_snapshot_rollback_requires_a_rollback_after_a_complete_quiesce(self):
        run = self._run_snapshot_rollback
        cases: tuple[tuple[Callable[[], object], str], ...] = (
            (
                lambda: run(status=1),
                "the snapshot request that OpenVMM rolled back exited with 1",
            ),
            (
                lambda: run(failed_phases=("input_gate", "output_flush")),
                "the failed capture did not quiesce and save the VM once",
            ),
            (
                lambda: run(
                    failed_phases=(
                        "input_gate",
                        "quiesce",
                        "save_state",
                        "publication_commit",
                    )
                ),
                "the failed capture published a snapshot",
            ),
            (
                lambda: run(source_continues=True),
                "snapshot source crossed its terminal capture boundary",
            ),
        )
        for case, message in cases:
            with self.subTest(message=message):
                with self.assertRaisesRegex(RuntimeError, re.escape(message)):
                    case()

    def test_snapshot_marker_parsers_require_single_well_formed_values(self):
        output = b"PREFIX-12\r\nPAIR-4-5\n"
        self.assertEqual(
            microvm_tests._single_marker_value(output, b"PREFIX-"),
            b"12",
        )
        self.assertEqual(
            microvm_tests._single_framed_marker_value(
                b"FRAME-17-END[kernel output]\n",
                b"FRAME-",
                b"-END",
            ),
            b"17",
        )
        with self.assertRaisesRegex(RuntimeError, "exactly one"):
            microvm_tests._single_marker_value(b"X-1\nX-2\n", b"X-")
        with self.assertRaisesRegex(RuntimeError, "exactly one"):
            microvm_tests._single_framed_marker_value(
                b"FRAME-17-ENDFRAME-34-END",
                b"FRAME-",
                b"-END",
            )
        with self.assertRaisesRegex(RuntimeError, "malformed"):
            microvm_tests._single_framed_marker_value(
                b"FRAME-17",
                b"FRAME-",
                b"-END",
            )

    def test_console_snapshot_script_preserves_backend_specific_rx_and_tx(self):
        kvm, kvm_count, kvm_rx = microvm_tests._console_snapshot_script("kvm")
        mshv, mshv_count, mshv_rx = microvm_tests._console_snapshot_script("mshv")
        whp, whp_count, whp_rx = microvm_tests._console_snapshot_script("whp")

        self.assertEqual((kvm_count, mshv_count, whp_count), (10_000, 100, 1_000))
        self.assertEqual(kvm_rx, bytes((0, 1, 2, 127, 255)))
        self.assertEqual(whp_rx, kvm_rx)
        self.assertEqual(mshv_rx, b"NVX-CONSOLE-RX\n")
        self.assertIn("NVX-CONSOLE-RX-RESTORED", kvm)
        self.assertNotIn("NVX-CONSOLE-RX-RESTORED", mshv)
        self.assertIn("NVX-CONSOLE-TX-DONE", whp)
        self.assertIn("stty -F /dev/hvc1 raw -echo", whp)
        self.assertIn("nvx-console-pending /dev/hvc1", whp)
        self.assertIn(f'[ "$pending" -lt {len(whp_rx)} ]', whp)
        self.assertIn(f'[ "$pending" -lt {len(mshv_rx)} ]', mshv)
        self.assertIn(f'[ "$pending" -eq $(({len(whp_rx)} + 1)) ] || fail 54', whp)
        self.assertNotIn("/dev/port", whp)
        self.assertNotIn("sleep 1", whp)

    def test_console_snapshot_waits_until_rx_is_queued_before_snapshot(self):
        events: list[tuple[str, bytes] | tuple[str, bytes, float]] = []

        class RecordingConsole:
            def send_bytes(self, data: bytes) -> None:
                events.append(("send", data))

            def wait_for_line(self, marker: bytes, timeout: float) -> None:
                events.append(("wait", marker, timeout))

        console = cast(openvmm_process.BootConsole, RecordingConsole())
        queued_rx = bytes((0, 1, 2, 127, 255))
        microvm_tests._queue_console_rx_and_request_snapshot(
            console,
            queued_rx,
            3.0,
        )

        self.assertEqual(
            events,
            [
                ("send", queued_rx),
                ("wait", microvm_tests.CONSOLE_RX_QUEUED_MARKER, 3.0),
                ("send", microvm_tests.CONSOLE_SNAPSHOT_TRIGGER),
            ],
        )


if __name__ == "__main__":
    unittest.main()
