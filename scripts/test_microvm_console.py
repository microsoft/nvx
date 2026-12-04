#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import ast
import os
import queue
import re
import shlex
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from collections.abc import Callable
from pathlib import Path
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).parent))
from microvm_testing import (
    ExitingProcess as _ExitingProcess,
)
from microvm_testing import (
    posix_shell as _posix_shell,
)
from nvx_tools import (  # noqa: E402
    benchmark,
    microvm_tests,
    openvmm_process,
)


def _serve_boot_console(
    endpoint: str,
    serve: Callable[[Callable[[bytes], None], Callable[[], bytes]], None],
    errors: list[BaseException],
    *,
    delay: float = 0.0,
) -> threading.Thread:
    """Start a thread that listens at a boot console's endpoint after
    ``delay``, as OpenVMM does, on a named pipe on Windows and a Unix socket
    elsewhere, and calls ``serve`` with the send and the receive of its one
    client. It records what it raises in ``errors``."""

    def run() -> None:
        try:
            time.sleep(delay)
            if sys.platform == "win32":
                from multiprocessing.connection import Listener

                with Listener(endpoint.replace("/", "\\"), family="AF_PIPE") as pipe:
                    with pipe.accept() as peer:
                        serve(peer.send_bytes, peer.recv_bytes)
            else:
                with socket.socket(socket.AF_UNIX) as listener:
                    listener.bind(endpoint)
                    listener.listen(1)
                    peer, _ = listener.accept()
                    with peer:
                        serve(peer.sendall, lambda: peer.recv(4096))
        except BaseException as error:
            errors.append(error)

    server = threading.Thread(target=run, daemon=True)
    server.start()
    return server


class _EchoingGuestConsole:
    """A guest console whose input arrives in pieces of ``piece`` characters
    while commands run, as a slow guest's did in #785. The terminal echoes
    each piece as it arrives, into what the running command prints, before
    the newline of its line.

    The shell reads one line at a time and echoes it after its prompt, and it
    waits for the rest of a line that has not arrived. It runs ``echo``,
    ``cat >PATH <<'DELIMITER'``, ``. PATH``, and ``nvx-exit``, with ``; ``
    between commands, and ignores other commands.
    """

    def __init__(self, piece: int) -> None:
        self.process = _ExitingProcess()
        self.containment = None
        self._piece = piece
        self._input: queue.Queue[bytes] = queue.Queue()

    def write_input(self, data: bytes) -> None:
        self._input.put(data)

    def close(self) -> None:
        pass

    def read_output(self, chunks: queue.Queue[bytes | None]) -> None:
        chunks.put(b"NVX-GUEST-BOOT-OK: alpine\r\n")
        typed = self._input.get(timeout=5).decode()
        files: dict[str, list[str]] = {}
        arrived = 0
        consumed = 0

        def emit(text: str) -> None:
            if text:
                chunks.put(text.encode())

        def read_line(prompt: str) -> str:
            nonlocal arrived, consumed
            end = typed.index("\n", consumed)
            arrived = max(arrived, end + 1)
            line = typed[consumed:end]
            consumed = end + 1
            emit(f"{prompt}{line}\r\n")
            return line

        def run(line: str) -> bool:
            """Run the commands of ``line``, and return whether the guest
            still runs."""
            nonlocal arrived
            for command in line.split("; "):
                heredoc = re.fullmatch(r"cat >(\S+) <<'(\w+)'", command)
                if heredoc is not None:
                    # The shell reads the here-document before cat runs.
                    path, delimiter = heredoc.groups()
                    files[path] = []
                    while (body := read_line("> ")) != delimiter:
                        files[path].append(body)
                piece = typed[arrived : arrived + self._piece]
                arrived += len(piece)
                echo = piece.replace("\n", "\r\n")
                words = shlex.split(command, comments=True)
                if words[:1] == ["echo"]:
                    emit(" ".join(words[1:]) + echo + "\r\n")
                    continue
                emit(echo)
                if words[:1] == ["."]:
                    if not all(run(stored) for stored in files[words[1]]):
                        return False
                elif words[:1] == ["nvx-exit"]:
                    return False
            return True

        while consumed < len(typed) and run(read_line("/ # ")):
            pass
        self.process.exited = True
        chunks.put(None)


class GuestConsoleEchoTests(unittest.TestCase):
    """The guest's terminal echoes console input that arrives while a command
    runs into what the command prints (#785); no scenario may parse it."""

    # Typed line by line, this script printed its DNS marker while the guest
    # was still receiving the UDP probe's line, as in CI.
    ECHOED_SCRIPT = (
        "set -eu\n"
        "echo NVX-IPV6-EGRESS-DNS none\n"
        "probe_udp udp6-named fd00::c000:201 20000 &\n"
        "probe_icmp icmp6 fd00::c000:201 &\n"
        "echo NVX-IPV6-EGRESS-OK\n"
        "nvx-exit 0\n"
    )
    # The piece that arrives while the script's first line runs ends where
    # CI's did, inside the UDP probe's port.
    ECHOED_PIECE = ECHOED_SCRIPT.index("0000 &") - len("set -eu\n")

    def test_typed_script_lets_the_echo_cut_into_its_dns_marker(self):
        console = _EchoingGuestConsole(self.ECHOED_PIECE)
        with patch.object(benchmark, "InteractiveProcess", return_value=console):
            result = benchmark.run_guest_script(
                ["nvx", "run"],
                self.ECHOED_SCRIPT,
                microvm_tests.IPV6_EGRESS_COMPLETION_MARKER,
                timeout=5,
                boot_marker=microvm_tests.BOOT_MARKER,
            )
        self.assertIn("NVX-IPV6-EGRESS-DNS none0000 &\r\n", result["text"])
        self.assertEqual(
            microvm_tests._ipv6_egress_dns_report(result["text"]), "none0000 &"
        )

    def test_staged_script_keeps_the_echo_out_of_its_output(self):
        console = _EchoingGuestConsole(self.ECHOED_PIECE)
        with patch.object(benchmark, "InteractiveProcess", return_value=console):
            result = microvm_tests.run_guest_script(
                ["nvx", "run"],
                self.ECHOED_SCRIPT,
                microvm_tests.IPV6_EGRESS_COMPLETION_MARKER,
                timeout=5,
            )
        self.assertEqual(
            result["output"], "NVX-IPV6-EGRESS-DNS none\r\nNVX-IPV6-EGRESS-OK\r\n"
        )
        self.assertEqual(
            microvm_tests._ipv6_egress_dns_report(result["output"]), "none"
        )
        # The terminal still echoed the input that arrived while cat ran, but
        # before the start line.
        before, _, _ = result["text"].partition("NVX-GUEST-SCRIPT-START\r\n")
        self.assertIn('\r\necho NVX-GUEST-SCRIPT-"START"; . /tmp/', before)

    def test_scripts_run_once_the_guest_has_consumed_them(self):
        script = 'echo "NVX-OUT ${value:-none}"\necho NVX-DONE\nnvx-exit 0\n'
        transcript = (
            "NVX-GUEST-BOOT-OK: alpine\r\n"
            # An echoed fragment of the staged script, cut before a marker.
            "NVX-DONE\r\n"
            '/ # echo NVX-GUEST-SCRIPT-"START"; . /tmp/nvx-guest-script\r\n'
            "NVX-GUEST-SCRIPT-START\r\n"
            "NVX-OUT none\r\n"
            "NVX-DONE\r\n"
        )
        with patch.object(
            microvm_tests,
            "_run_guest_script",
            return_value={"text": transcript, "wall_ms": 5.0, "peak_rss_bytes": 7},
        ) as run:
            result = microvm_tests.run_guest_script(
                ["openvmm"],
                script,
                b"NVX-DONE",
                timeout=30,
                log_path=Path("guest.log"),
                contain_process_tree=True,
            )
        run.assert_called_once_with(
            ["openvmm"],
            "cat >/tmp/nvx-guest-script <<'NVX_GUEST_SCRIPT'\n"
            + script
            + "NVX_GUEST_SCRIPT\n"
            + 'echo NVX-GUEST-SCRIPT-"START"; . /tmp/nvx-guest-script\n',
            b"NVX-DONE",
            timeout=30,
            windows_cpus=None,
            teardown_mode="guest-exit",
            log_path=Path("guest.log"),
            boot_marker=microvm_tests.BOOT_MARKER,
            contain_process_tree=True,
            time_abi_status=True,
            on_stderr=None,
        )
        self.assertEqual(result["output"], "NVX-OUT none\r\nNVX-DONE\r\n")
        self.assertEqual(result["text"], transcript)
        self.assertEqual((result["wall_ms"], result["peak_rss_bytes"]), (5.0, 7))

    def test_staged_input_sources_the_script_in_the_console_shell(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        script = 'value=staged\necho "NVX-OUT $value"\n'
        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(
                microvm_tests,
                "_run_guest_script",
                return_value={
                    "text": "NVX-GUEST-SCRIPT-START\nNVX-OUT staged\n",
                    "wall_ms": 0.0,
                    "peak_rss_bytes": 0,
                },
            ) as run,
        ):
            microvm_tests.run_guest_script(
                ["openvmm"], script, b"NVX-OUT staged", timeout=1
            )
            staged = run.call_args.args[1].replace(
                microvm_tests.GUEST_SCRIPT_PATH,
                (Path(temporary) / "script").as_posix(),
            )
            # The shell that reads the input keeps the script's variables.
            result = subprocess.run(
                [shell],
                input=(staged + 'echo "NVX-AFTER $value"\n').encode(),
                capture_output=True,
                timeout=10,
                check=False,
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.decode().replace("\r\n", "\n"),
            "NVX-GUEST-SCRIPT-START\nNVX-OUT staged\nNVX-AFTER staged\n",
        )

    def test_scripts_cannot_end_their_staging_early(self):
        for script, message in (
            ("echo NVX-DONE", "must end with a newline"),
            ("echo one\nNVX_GUEST_SCRIPT\necho NVX-DONE\n", "cannot hold the line"),
        ):
            with (
                self.subTest(message=message),
                patch.object(microvm_tests, "_run_guest_script") as run,
                self.assertRaisesRegex(ValueError, message),
            ):
                microvm_tests.run_guest_script(
                    ["openvmm"], script, b"NVX-DONE", timeout=1
                )
            run.assert_not_called()

    def test_markers_count_only_after_the_start_line(self):
        for text, message in (
            (
                "NVX-DONE\r\nNVX-GUEST-SCRIPT-START\r\nNVX-OTHER\r\n",
                "did not print 'NVX-DONE' after its start line",
            ),
            ('NVX-GUEST-SCRIPT-"START"\r\nNVX-DONE\r\n', "never printed the start"),
        ):
            with (
                self.subTest(message=message),
                patch.object(
                    microvm_tests,
                    "_run_guest_script",
                    return_value={"text": text, "wall_ms": 0.0, "peak_rss_bytes": 0},
                ),
                self.assertRaisesRegex(RuntimeError, message),
            ):
                microvm_tests.run_guest_script(
                    ["openvmm"], "echo NVX-DONE\n", b"NVX-DONE", timeout=1
                )

    def test_scripts_awaiting_a_release_turn_the_echo_off_first(self):
        # The host's release arrives while the script runs.
        for name, ready, release in (
            (
                "directional-network-policy.sh.in",
                'echo NVX-DIRECTIONAL-INGRESS-"READY"',
                "read -r ingress_release",
            ),
            (
                "host-loopback-policy.sh.in",
                f"echo {microvm_tests.HOST_LOOPBACK_INGRESS_READY_MARKER.decode()}",
                "read -r release",
            ),
            (
                "private-network-ingress.sh.in",
                f"echo {microvm_tests.PRIVATE_INGRESS_LISTENING_MARKER.decode()}",
                "read -r release",
            ),
            (
                "platform-network-policy.sh.in",
                f"echo {microvm_tests.PLATFORM_NETWORK_LISTENING_MARKER.decode()}",
                "read -r release exchange",
            ),
        ):
            with self.subTest(name=name):
                script = microvm_tests._read_script(name)
                self.assertEqual(script.count("stty -echo"), 1)
                self.assertLess(script.index("stty -echo"), script.index(ready))
                self.assertLess(script.index(ready), script.index(release))


class LiveExchangeTests(unittest.TestCase):
    @staticmethod
    def _layout(root: Path, files: tuple[str, str], entries: tuple[str, str]) -> Path:
        root.mkdir()
        for name, marker in zip(("exchange-a", "exchange-b"), files, strict=True):
            (root / name).write_bytes(f"NVX-EXCHANGE-{marker}".encode())
        for name, marker in zip(
            ("exchange-dir-a", "exchange-dir-b"), entries, strict=True
        ):
            (root / name).mkdir()
            (root / name / "entry").write_bytes(f"NVX-EXCHANGE-DIR-{marker}".encode())
        return root

    def test_each_host_requires_the_outcome_of_its_platform(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            swapped = self._layout(root / "swapped", ("B", "A"), ("B", "A"))
            kept = self._layout(root / "kept", ("A", "B"), ("A", "B"))
            # Only the files traded names.
            files_only = self._layout(root / "files-only", ("B", "A"), ("A", "B"))
            if sys.platform == "linux":
                expected, other, wrong = swapped, kept, "exchange-dir-a/entry"
            else:
                expected, other, wrong = kept, swapped, "exchange-a"
            microvm_tests.assert_live_exchange(expected)
            with self.assertRaisesRegex(RuntimeError, "left exchange-a with"):
                microvm_tests.assert_live_exchange(other)
            with self.assertRaisesRegex(RuntimeError, f"left {wrong} with"):
                microvm_tests.assert_live_exchange(files_only)


class ConsoleTests(unittest.TestCase):
    def test_console_exit_preserves_full_output_and_guest_status(self):
        expected = (
            b"x" * microvm_tests.CONSOLE_EXIT_PAYLOAD_BYTES
            + b"\n"
            + microvm_tests.CONSOLE_EXIT_COMPLETION_MARKER
            + b"\n"
        )
        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(microvm_tests, "capture_snapshot") as capture,
                patch.object(microvm_tests, "OpenvmmProcess") as process,
            ):
                process.return_value.__enter__.return_value.wait.side_effect = [
                    openvmm_process.OpenvmmProcessResult(
                        code, expected.replace(b"\n", b"\r\n")
                    )
                    for code in (0, 37)
                ]
                microvm_tests.run_console_exit(
                    Path("openvmm"),
                    Path("kernel"),
                    Path("initrd"),
                    "mshv",
                    2,
                    memory_mib=512,
                    timeout=40,
                    output_dir=Path(temporary),
                )

        self.assertEqual(capture.call_count, 2)
        self.assertEqual(process.call_count, 2)
        # The boot console carries the first run's output, and the byte channel
        # the second's.
        for call, (code, console) in zip(
            capture.call_args_list, ((0, "hvc1"), (37, "hvc0")), strict=True
        ):
            self.assertEqual(call.kwargs["processors"], 2)
            self.assertIn(
                f"\nexec >/dev/{console}\n", call.kwargs["post_restore_script"]
            )
            self.assertIn("head -c 65536", call.kwargs["post_restore_script"])
            self.assertIn(
                f"/sbin/nvx-exit {code}\n", call.kwargs["post_restore_script"]
            )
        for call in process.call_args_list:
            self.assertEqual(call.kwargs["output_read_delay"], 2.0)
            self.assertIn("--restore-snapshot", call.args[0])
            self.assertEqual(call.args[0][call.args[0].index("--processors") + 1], "2")
        for call in (*capture.call_args_list, *process.call_args_list):
            command = call.args[0]
            self.assertEqual(command.count("--virtio-console"), 1)
            self.assertEqual(command[command.index("--virtio-console") + 1], "console")

    def test_console_exit_rejects_truncation_even_if_marker_survives(self):
        marker = b"\n" + microvm_tests.CONSOLE_EXIT_COMPLETION_MARKER + b"\n"
        for output in (
            marker,
            b"x" * (microvm_tests.CONSOLE_EXIT_PAYLOAD_BYTES - 1) + marker,
            b"y" * microvm_tests.CONSOLE_EXIT_PAYLOAD_BYTES + marker,
            b"x" * microvm_tests.CONSOLE_EXIT_PAYLOAD_BYTES,
        ):
            with self.subTest(length=len(output)):
                with tempfile.TemporaryDirectory() as temporary:
                    with (
                        patch.object(microvm_tests, "capture_snapshot"),
                        patch.object(microvm_tests, "OpenvmmProcess") as process,
                    ):
                        process.return_value.__enter__.return_value.wait.return_value = openvmm_process.OpenvmmProcessResult(
                            0, output
                        )
                        with self.assertRaisesRegex(
                            RuntimeError, "truncated or corrupt console output"
                        ):
                            microvm_tests.run_console_exit(
                                Path("openvmm"),
                                Path("kernel"),
                                Path("initrd"),
                                "kvm",
                                2,
                                memory_mib=128,
                                timeout=40,
                                output_dir=Path(temporary),
                            )

    def test_console_exit_rejects_wrong_guest_status(self):
        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(microvm_tests, "capture_snapshot"),
                patch.object(microvm_tests, "OpenvmmProcess") as process,
            ):
                process.return_value.__enter__.return_value.wait.return_value = (
                    openvmm_process.OpenvmmProcessResult(1, b"")
                )
                with self.assertRaisesRegex(
                    RuntimeError, "expected exit status 0, got 1"
                ):
                    microvm_tests.run_console_exit(
                        Path("openvmm"),
                        Path("kernel"),
                        Path("initrd"),
                        "whp",
                        2,
                        memory_mib=128,
                        timeout=40,
                        output_dir=Path(temporary),
                    )

    def test_output_read_delay_precedes_reader_start(self):
        events: list[tuple[str, float | None]] = []

        def record_delay(delay: float) -> None:
            events.append(("delay", delay))

        def record_reader_start() -> None:
            events.append(("reader", None))

        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(openvmm_process, "InteractiveProcess") as interaction,
                patch.object(openvmm_process.threading, "Thread") as thread,
                patch.object(
                    openvmm_process.time,
                    "sleep",
                    side_effect=record_delay,
                ),
            ):
                interaction.return_value.process.poll.return_value = 0
                thread.return_value.start.side_effect = record_reader_start
                with openvmm_process.OpenvmmProcess(
                    ["openvmm"],
                    Path(temporary) / "output.log",
                    output_read_delay=2,
                ):
                    pass
        self.assertEqual(events, [("delay", 2), ("reader", None)])

    def test_negative_output_read_delay_does_not_start_process(self):
        with patch.object(openvmm_process, "InteractiveProcess") as interaction:
            with self.assertRaisesRegex(ValueError, "cannot be negative"):
                openvmm_process.OpenvmmProcess(
                    ["openvmm"], Path("unused.log"), output_read_delay=-1
                )
        interaction.assert_not_called()

    def test_time_abi_monitor_failure_does_not_start_process(self):
        # #720: the monitor is built before OpenVMM starts, so that its
        # failure cannot leave OpenVMM running outside the cleanup.
        with tempfile.TemporaryDirectory() as temporary:
            log_path = Path(temporary) / "output.log"
            with (
                patch.object(
                    openvmm_process,
                    "TimeAbiMonitor",
                    side_effect=RuntimeError("synthetic monitor failure"),
                ),
                patch.object(openvmm_process, "InteractiveProcess") as interaction,
                self.assertRaisesRegex(RuntimeError, "synthetic monitor failure"),
            ):
                openvmm_process.OpenvmmProcess(["openvmm"], log_path)
            self.assertFalse(log_path.exists())
        interaction.assert_not_called()

    def test_console_log_persists_buffered_and_completed_output(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            connection, peer = socket.socketpair()
            console = openvmm_process.BootConsole(connection)
            peer.sendall(b"failure diagnostic\n")
            peer.close()

            failure_log = root / "failure.log"
            output = microvm_tests._persist_console_log(console, b"", failure_log)
            self.assertEqual(output, b"failure diagnostic\n")
            self.assertEqual(failure_log.read_bytes(), output)

            success_log = root / "success.log"
            output = microvm_tests._persist_console_log(
                None,
                b"completed output\n",
                success_log,
            )
            self.assertEqual(output, b"completed output\n")
            self.assertEqual(success_log.read_bytes(), output)

            connection_failure_log = root / "connection-failure.log"
            output = microvm_tests._persist_console_log(
                None,
                b"",
                connection_failure_log,
            )
            self.assertEqual(output, b"")
            self.assertEqual(connection_failure_log.read_bytes(), b"")

    def test_process_wait_reads_final_chunks_after_process_exit(self):
        with tempfile.TemporaryDirectory() as temporary:
            log_path = Path(temporary) / "output.log"
            with (
                patch.object(openvmm_process, "InteractiveProcess") as interaction,
                patch.object(openvmm_process.threading, "Thread"),
                patch.object(openvmm_process.queue, "Queue") as queues,
            ):
                interaction.return_value.process.poll.return_value = 0
                interaction.return_value.process.wait.return_value = 0
                queues.return_value.get.side_effect = [
                    b"BEGIN-",
                    queue.Empty,
                    b"END\n",
                    None,
                ]
                queues.return_value.get_nowait.side_effect = queue.Empty
                with openvmm_process.OpenvmmProcess(["openvmm"], log_path) as process:
                    result = process.wait(1)
                self.assertEqual(result.returncode, 0)
                self.assertEqual(result.output, b"BEGIN-END\n")
                self.assertEqual(log_path.read_bytes(), result.output)
                self.assertEqual(queues.return_value.get.call_count, 4)

    def test_process_transcript_grows_while_the_process_runs(self):
        with tempfile.TemporaryDirectory() as temporary:
            log_path = Path(temporary) / "output.log"
            with (
                patch.object(openvmm_process, "InteractiveProcess") as interaction,
                patch.object(openvmm_process.threading, "Thread"),
                patch.object(openvmm_process.queue, "Queue") as queues,
            ):
                interaction.return_value.process.poll.return_value = None
                interaction.return_value.process.wait.return_value = 0
                queues.return_value.get.side_effect = [b"BOOT\n", None]
                queues.return_value.get_nowait.side_effect = queue.Empty
                with openvmm_process.OpenvmmProcess(["openvmm"], log_path) as process:
                    process.wait_for(b"BOOT", 1)
                    # Consumed bytes are on disk while OpenVMM is still running.
                    self.assertEqual(log_path.read_bytes(), b"BOOT\n")
                    process.wait(1)
                self.assertEqual(log_path.read_bytes(), b"BOOT\n")

    def test_process_transcript_open_failure_surfaces_before_start(self):
        with tempfile.TemporaryDirectory() as temporary:
            log_path = Path(temporary) / "output.log"
            log_path.mkdir()
            with patch.object(openvmm_process, "InteractiveProcess") as interaction:
                with self.assertRaises(OSError):
                    openvmm_process.OpenvmmProcess(["openvmm"], log_path)
            interaction.assert_not_called()

    def test_process_close_writes_output_delivered_after_the_last_wait(self):
        with tempfile.TemporaryDirectory() as temporary:
            log_path = Path(temporary) / "output.log"
            with (
                patch.object(openvmm_process, "InteractiveProcess") as interaction,
                patch.object(openvmm_process.threading, "Thread"),
                patch.object(openvmm_process.queue, "Queue") as queues,
            ):
                interaction.return_value.process.poll.return_value = None
                queues.return_value.get_nowait.side_effect = [b"LATE\n", queue.Empty]
                process = openvmm_process.OpenvmmProcess(["openvmm"], log_path)
                process.close()
            self.assertEqual(log_path.read_bytes(), b"LATE\n")

    def test_process_close_keeps_output_queued_during_interaction_close(self):
        with tempfile.TemporaryDirectory() as temporary:
            log_path = Path(temporary) / "output.log"
            closed: list[bool] = []
            with (
                patch.object(openvmm_process, "InteractiveProcess") as interaction,
                patch.object(openvmm_process.threading, "Thread"),
                patch.object(openvmm_process.queue, "Queue") as queues,
            ):
                interaction.return_value.process.poll.return_value = None
                interaction.return_value.close.side_effect = lambda: closed.append(True)

                pending = [b"LAST\n"]

                def get_nowait() -> bytes:
                    # The reader queues its last chunk only while the interaction shuts down.
                    if closed and pending:
                        return pending.pop()
                    raise queue.Empty

                queues.return_value.get_nowait.side_effect = get_nowait
                process = openvmm_process.OpenvmmProcess(["openvmm"], log_path)
                process.close()
                self.assertEqual(process.output, b"LAST\n")
            self.assertEqual(log_path.read_bytes(), b"LAST\n")

    def test_process_close_keeps_queued_output_when_interaction_close_fails(self):
        with tempfile.TemporaryDirectory() as temporary:
            log_path = Path(temporary) / "output.log"
            with (
                patch.object(openvmm_process, "InteractiveProcess") as interaction,
                patch.object(openvmm_process.threading, "Thread"),
                patch.object(openvmm_process.queue, "Queue") as queues,
            ):
                interaction.return_value.process.poll.return_value = None
                interaction.return_value.close.side_effect = OSError("reader stuck")
                queues.return_value.get_nowait.side_effect = [b"QUEUED\n", queue.Empty]
                process = openvmm_process.OpenvmmProcess(["openvmm"], log_path)
                with self.assertRaises(OSError):
                    process.close()
                self.assertEqual(process.output, b"QUEUED\n")
            self.assertEqual(log_path.read_bytes(), b"QUEUED\n")

    def test_process_close_releases_resources_when_the_transcript_write_fails(self):
        with tempfile.TemporaryDirectory() as temporary:
            log_path = Path(temporary) / "output.log"
            with (
                patch.object(openvmm_process, "InteractiveProcess") as interaction,
                patch.object(openvmm_process.threading, "Thread"),
                patch.object(openvmm_process.queue, "Queue") as queues,
            ):
                interaction.return_value.process.poll.return_value = None
                queues.return_value.get_nowait.side_effect = [b"LATE\n", queue.Empty]
                process = openvmm_process.OpenvmmProcess(["openvmm"], log_path)
                failing = MagicMock()
                failing.closed = False
                failing.write.side_effect = OSError("no space left on device")
                process._log.close()
                process._log = failing
                with self.assertRaises(OSError):
                    process.close()
            interaction.return_value.close.assert_called_once_with()
            failing.close.assert_called_once_with()

    def test_process_close_keeps_every_queued_chunk_when_the_transcript_write_fails(
        self,
    ):
        with tempfile.TemporaryDirectory() as temporary:
            log_path = Path(temporary) / "output.log"
            with (
                patch.object(openvmm_process, "InteractiveProcess") as interaction,
                patch.object(openvmm_process.threading, "Thread"),
                patch.object(openvmm_process.queue, "Queue") as queues,
            ):
                interaction.return_value.process.poll.return_value = None
                queues.return_value.get_nowait.side_effect = [
                    b"FIRST\n",
                    b"SECOND\n",
                    b"THIRD\n",
                    queue.Empty,
                ]
                process = openvmm_process.OpenvmmProcess(["openvmm"], log_path)
                failing = MagicMock()
                failing.closed = False
                failing.write.side_effect = OSError("no space left on device")
                process._log.close()
                process._log = failing
                with self.assertRaises(OSError):
                    process.close()
                self.assertEqual(bytes(process._output), b"FIRST\nSECOND\nTHIRD\n")
            interaction.return_value.close.assert_called_once_with()
            failing.close.assert_called_once_with()

    def test_process_wait_clamps_elapsed_process_timeout(self):
        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(openvmm_process, "InteractiveProcess") as interaction,
                patch.object(openvmm_process.threading, "Thread"),
                patch.object(openvmm_process.queue, "Queue") as queues,
                patch.object(
                    openvmm_process.time,
                    "monotonic",
                    side_effect=[0.0, 0.25, 2.0],
                ),
            ):
                interaction.return_value.process.poll.return_value = 0
                interaction.return_value.process.wait.return_value = 0
                queues.return_value.get.return_value = None
                queues.return_value.get_nowait.side_effect = queue.Empty
                with openvmm_process.OpenvmmProcess(
                    ["openvmm"], Path(temporary) / "output.log"
                ) as process:
                    process.wait(1.0)
                interaction.return_value.process.wait.assert_called_once_with(
                    timeout=0.0
                )

    def test_process_wait_for_accepts_marker_after_process_exit(self):
        with tempfile.TemporaryDirectory() as temporary:
            log_path = Path(temporary) / "output.log"
            with (
                patch.object(openvmm_process, "InteractiveProcess") as interaction,
                patch.object(openvmm_process.threading, "Thread"),
                patch.object(openvmm_process.queue, "Queue") as queues,
            ):
                interaction.return_value.process.poll.return_value = 0
                queues.return_value.get.side_effect = [
                    b"MAR",
                    queue.Empty,
                    b"KER\n",
                ]
                queues.return_value.get_nowait.side_effect = queue.Empty
                with openvmm_process.OpenvmmProcess(["openvmm"], log_path) as process:
                    process.wait_for(b"MARKER", 1)
                self.assertEqual(log_path.read_bytes(), b"MARKER\n")

    def test_process_wait_for_line_ignores_marker_inside_echoed_script(self):
        with tempfile.TemporaryDirectory() as temporary:
            log_path = Path(temporary) / "output.log"
            with (
                patch.object(openvmm_process, "InteractiveProcess") as interaction,
                patch.object(openvmm_process.threading, "Thread"),
                patch.object(openvmm_process.queue, "Queue") as queues,
            ):
                interaction.return_value.process.poll.return_value = None
                queues.return_value.get.side_effect = [
                    b"echo NVX-READY\n",
                    b"NVX-READY\n",
                ]
                queues.return_value.get_nowait.side_effect = queue.Empty
                with openvmm_process.OpenvmmProcess(["openvmm"], log_path) as process:
                    process.wait_for_line(b"NVX-READY", 1)
                self.assertEqual(
                    log_path.read_bytes(),
                    b"echo NVX-READY\nNVX-READY\n",
                )

    def test_process_wait_bounds_missing_output_eof_after_exit(self):
        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(openvmm_process, "InteractiveProcess") as interaction,
                patch.object(openvmm_process.threading, "Thread"),
                patch.object(openvmm_process.queue, "Queue") as queues,
                patch.object(
                    openvmm_process.time,
                    "monotonic",
                    side_effect=[0.0, 0.0, 1.0],
                ),
            ):
                interaction.return_value.process.poll.return_value = 0
                interaction.return_value.process.wait.return_value = 0
                queues.return_value.get.side_effect = queue.Empty
                queues.return_value.get_nowait.side_effect = queue.Empty
                with openvmm_process.OpenvmmProcess(
                    ["openvmm"], Path(temporary) / "output.log"
                ) as process:
                    with self.assertRaisesRegex(TimeoutError, "did not reach EOF"):
                        process.wait(0.5)

    def test_openvmm_process_preserves_buffered_sequential_markers(self):
        class FakeProcess:
            pid = 123
            returncode = 0

            def poll(self):
                return 0

            def wait(self, timeout: float | None = None):
                del timeout
                return 0

        class FakeInteraction:
            def __init__(self):
                self.process = FakeProcess()

            def read_output(self, chunks: queue.Queue[bytes | None]) -> None:
                chunks.put(b"FIRST\nSECOND\n")
                chunks.put(None)

            def write_input(self, _data: bytes) -> None:
                pass

            def close(self) -> None:
                pass

        with tempfile.TemporaryDirectory() as temporary:
            log_path = Path(temporary) / "process.log"
            with patch.object(
                openvmm_process,
                "InteractiveProcess",
                return_value=FakeInteraction(),
            ):
                with openvmm_process.OpenvmmProcess(["openvmm"], log_path) as process:
                    process.wait_for(b"FIRST", 1)
                    process.wait_for(b"SECOND", 1)
                    result = process.wait(1)

            self.assertEqual(result.returncode, 0)
            self.assertEqual(log_path.read_bytes(), b"FIRST\nSECOND\n")

    def test_boot_console_line_marker_ignores_echoed_command(self):
        connection, peer = socket.socketpair()
        console = openvmm_process.BootConsole(connection)
        marker = b"NVX-CONSOLE-RX-READY"
        output = b"> echo " + marker + b"\r\n" + marker + b"\r\n"
        peer.sendall(output)

        console.wait_for_line(marker, 1.0)

        self.assertEqual(console.output, output)
        console.close()
        peer.close()

    def test_console_endpoints_are_unix_sockets_or_named_pipes(self):
        # A boot console never listens on TCP, which guests could reach
        # through the host-loopback mapping of their gateways (#551). A
        # listener's socket is beside the snapshot that records it, and a
        # Windows pipe is in the namespace that OpenVMM requires of a microVM
        # console.
        directory = Path("snapshot-parent")
        first = microvm_tests._console_endpoint(directory)
        second = microvm_tests._console_endpoint(directory)
        if os.name == "nt":
            pattern = r"\A//\./pipe/openvmm-microvm-[0-9a-f]{32}\Z"
            self.assertRegex(first, pattern)
            self.assertRegex(second, pattern)
            self.assertNotEqual(first, second)
        else:
            self.assertEqual(Path(first).parent, directory)
            self.assertEqual(first, second)

    def test_boot_console_connects_once_the_endpoint_listens(self):
        # The console waits for OpenVMM to listen, reads what the guest
        # prints, sends what the scenario types, and ends with the endpoint.
        with tempfile.TemporaryDirectory() as temporary:
            endpoint = microvm_tests._console_endpoint(Path(temporary))
            received: list[bytes] = []
            errors: list[BaseException] = []

            def serve(
                send: Callable[[bytes], None], receive: Callable[[], bytes]
            ) -> None:
                send(b"/ # ")
                received.append(receive())

            server = _serve_boot_console(endpoint, serve, errors, delay=0.3)
            try:
                console = openvmm_process.BootConsole.connect(endpoint, 10.0)
                console.wait_for(b"/ # ", 10.0)
                console.send_bytes(b"echo ready\n")
                server.join(10.0)
                self.assertEqual(console.finish(), b"/ # ")
            finally:
                server.join(10.0)
            self.assertEqual(errors, [])
            self.assertEqual(received, [b"echo ready\n"])

    def test_boot_console_connect_times_out_without_a_listener(self):
        with tempfile.TemporaryDirectory() as temporary:
            endpoint = microvm_tests._console_endpoint(Path(temporary))
            with self.assertRaisesRegex(TimeoutError, "boot console at"):
                openvmm_process.BootConsole.connect(endpoint, 0.2)

    @unittest.skipIf(sys.platform == "win32", "Windows boot consoles are named pipes")
    def test_boot_console_connect_closes_a_socket_that_failed_to_connect(self):
        failed = MagicMock()
        failed.connect.side_effect = ConnectionRefusedError("not listening yet")
        connected = MagicMock()
        connected.recv.return_value = b""
        with patch.object(
            openvmm_process.socket, "socket", side_effect=(failed, connected)
        ):
            console = openvmm_process.BootConsole.connect("console.sock", 1.0)

        failed.close.assert_called_once_with()
        console.close()
        connected.close.assert_called_once_with()

    def test_boot_console_connect_gives_up_on_a_listener_whose_backlog_is_full(self):
        # A blocking connection to a Unix listener whose backlog is full waits
        # until the listener accepts, so only attempts that do not block keep
        # the wait within its timeout.
        if sys.platform == "win32":
            self.skipTest("Windows boot consoles are named pipes")
        with tempfile.TemporaryDirectory() as temporary:
            endpoint = microvm_tests._console_endpoint(Path(temporary))
            errors: list[BaseException] = []

            def attempt() -> None:
                try:
                    openvmm_process.BootConsole.connect(endpoint, 0.2)
                except BaseException as error:
                    errors.append(error)

            with (
                socket.socket(socket.AF_UNIX) as listener,
                socket.socket(socket.AF_UNIX) as queued,
            ):
                listener.bind(endpoint)
                listener.listen(0)
                queued.connect(endpoint)
                connecting = threading.Thread(target=attempt, daemon=True)
                connecting.start()
                connecting.join(10.0)
                self.assertFalse(connecting.is_alive(), "the connection blocked")
            self.assertEqual(len(errors), 1)
            self.assertIsInstance(errors[0], TimeoutError)

    def test_boot_console_write_gives_up_when_the_guest_takes_no_input(self):
        # A guest that stops taking input fails a write within its timeout,
        # on a socket and on a pipe alike, instead of holding the scenario.
        with tempfile.TemporaryDirectory() as temporary:
            endpoint = microvm_tests._console_endpoint(Path(temporary))
            errors: list[BaseException] = []
            outcome: list[BaseException] = []
            release = threading.Event()

            def serve(_send: Callable[[bytes], None], _: Callable[[], bytes]) -> None:
                release.wait(30.0)

            server = _serve_boot_console(endpoint, serve, errors)
            try:
                with patch.object(
                    openvmm_process, "_CONSOLE_WRITE_TIMEOUT_SECONDS", 0.2
                ):
                    console = openvmm_process.BootConsole.connect(endpoint, 10.0)

                    def write() -> None:
                        try:
                            console.send_bytes(bytes(8 * 1024 * 1024))
                        except BaseException as error:
                            outcome.append(error)

                    writing = threading.Thread(target=write, daemon=True)
                    writing.start()
                    writing.join(10.0)
                    blocked = writing.is_alive()
                console.close()
            finally:
                release.set()
                server.join(10.0)
            self.assertFalse(blocked, "the write blocked")
            self.assertEqual(len(outcome), 1)
            self.assertIsInstance(outcome[0], TimeoutError)
            self.assertRegex(str(outcome[0]), "took no input")
            self.assertEqual(errors, [])

    def test_boot_console_pipe_lets_its_server_only_identify_the_harness(self):
        # A process that took a console pipe's name could otherwise act as
        # the harness's account: the harness lets a pipe's server identify it
        # and no more.
        if sys.platform != "win32":
            self.skipTest("named pipes exist only on Windows")
        import _winapi
        import ctypes
        from ctypes import wintypes

        advapi32 = ctypes.WinDLL("advapi32", use_last_error=True)
        advapi32.ImpersonateNamedPipeClient.argtypes = [wintypes.HANDLE]
        advapi32.ImpersonateNamedPipeClient.restype = wintypes.BOOL
        advapi32.OpenThreadToken.argtypes = [
            wintypes.HANDLE,
            wintypes.DWORD,
            wintypes.BOOL,
            ctypes.POINTER(wintypes.HANDLE),
        ]
        advapi32.OpenThreadToken.restype = wintypes.BOOL
        advapi32.GetTokenInformation.argtypes = [
            wintypes.HANDLE,
            ctypes.c_int,
            wintypes.LPVOID,
            wintypes.DWORD,
            ctypes.POINTER(wintypes.DWORD),
        ]
        advapi32.GetTokenInformation.restype = wintypes.BOOL
        advapi32.RevertToSelf.restype = wintypes.BOOL
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.GetCurrentThread.restype = wintypes.HANDLE
        kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
        token_query = 0x0008
        token_impersonation_level = 9
        security_identification = 1
        level = ctypes.c_int(-1)
        with tempfile.TemporaryDirectory() as temporary:
            endpoint = microvm_tests._console_endpoint(Path(temporary))
            # A byte pipe, as OpenVMM's are: PIPE_TYPE_BYTE and
            # PIPE_READMODE_BYTE are zero.
            server = _winapi.CreateNamedPipe(
                endpoint.replace("/", "\\"),
                _winapi.PIPE_ACCESS_DUPLEX,
                _winapi.PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                _winapi.NULL,
            )
            try:
                connection = openvmm_process.NamedPipeConnection(endpoint)
                try:
                    # A server impersonates its client only once it has read.
                    connection.sendall(b"x")
                    _winapi.ReadFile(server, 1)
                    if not advapi32.ImpersonateNamedPipeClient(server):
                        raise ctypes.WinError(ctypes.get_last_error())
                    try:
                        token = wintypes.HANDLE()
                        if not advapi32.OpenThreadToken(
                            kernel32.GetCurrentThread(),
                            token_query,
                            True,
                            ctypes.byref(token),
                        ):
                            raise ctypes.WinError(ctypes.get_last_error())
                        try:
                            returned = wintypes.DWORD()
                            if not advapi32.GetTokenInformation(
                                token,
                                token_impersonation_level,
                                ctypes.byref(level),
                                ctypes.sizeof(level),
                                ctypes.byref(returned),
                            ):
                                raise ctypes.WinError(ctypes.get_last_error())
                        finally:
                            kernel32.CloseHandle(token)
                    finally:
                        advapi32.RevertToSelf()
                finally:
                    connection.close()
            finally:
                _winapi.CloseHandle(server)
        self.assertEqual(level.value, security_identification)

    def test_boot_console_reads_what_the_guest_prints_while_the_scenario_waits(
        self,
    ):
        # A socket or a pipe holds much less unread output than TCP did, and a
        # guest stops at its next write until it is read, so the console reads
        # while the scenario waits for OpenVMM rather than for a marker.
        with tempfile.TemporaryDirectory() as temporary:
            endpoint = microvm_tests._console_endpoint(Path(temporary))
            output = bytes(range(256)) * (32 * 1024)
            errors: list[BaseException] = []
            written = threading.Event()

            def serve(send: Callable[[bytes], None], _: Callable[[], bytes]) -> None:
                send(output)
                written.set()

            server = _serve_boot_console(endpoint, serve, errors)
            try:
                console = openvmm_process.BootConsole.connect(endpoint, 10.0)
                self.assertTrue(written.wait(10.0))
                server.join(10.0)
                self.assertEqual(console.finish(), output)
            finally:
                server.join(10.0)
            self.assertEqual(errors, [])

    def test_tcp_boot_consoles_must_be_refused_before_boot(self):
        # A guest reaches host loopback through its gateway, so OpenVMM must
        # refuse a boot console on TCP, as a listener or a client, with a
        # network and without one (#551).
        commands: list[list[str]] = []

        def check(result: openvmm_process.OpenvmmProcessResult) -> None:
            def start(command: list[str], log_path: Path) -> MagicMock:
                commands.append(command)
                process = MagicMock()
                process.__enter__.return_value.wait.return_value = result
                return process

            with (
                tempfile.TemporaryDirectory() as temporary,
                patch.object(microvm_tests, "OpenvmmProcess", side_effect=start),
            ):
                microvm_tests.check_tcp_boot_console_refused(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initramfs.cpio.gz"),
                    "kvm",
                    memory_mib=256,
                    timeout=5,
                    output_dir=Path(temporary),
                )

        check(
            openvmm_process.OpenvmmProcessResult(
                1, b"error: " + microvm_tests.CONSOLE_TCP_REFUSED + b"\n"
            )
        )
        consoles = [
            command[command.index("--virtio-console") + 1] for command in commands
        ]
        self.assertEqual(len(consoles), 3)
        self.assertRegex(consoles[0], r"\Alisten=tcp:127\.0\.0\.1:[0-9]+\Z")
        self.assertEqual(consoles[1], consoles[0])
        self.assertEqual(consoles[2], consoles[0].replace("listen=", "connect=", 1))
        self.assertEqual([command.count("--net") for command in commands], [0, 1, 1])
        # Neither a launch nor a failure for another reason passes.
        for accepted in (
            openvmm_process.OpenvmmProcessResult(0, b""),
            openvmm_process.OpenvmmProcessResult(1, b"failed to connect\n"),
        ):
            with self.assertRaisesRegex(
                RuntimeError, "did not refuse the boot console"
            ):
                check(accepted)

    def test_every_openvmm_process_success_path_waits(self):
        # close() never raises, so a late violation or a 193-195 power-off is
        # only caught by wait(), which scans the output to EOF and checks the
        # exit status. Every scenario's OpenVMM context must therefore reach
        # wait() on its success path: unconditionally, with no early exit.
        source = Path(microvm_tests.__file__).read_text(encoding="utf-8")
        blocks = 0
        for node in ast.walk(ast.parse(source)):
            if not isinstance(node, ast.With):
                continue
            for item in node.items:
                call = item.context_expr
                if not (
                    isinstance(call, ast.Call)
                    and ast.unparse(call.func) == "OpenvmmProcess"
                ):
                    continue
                blocks += 1
                assert isinstance(item.optional_vars, ast.Name)
                name = item.optional_vars.id
                statements = list(node.body)
                # A try body whose only handler is finally is unconditional.
                while (
                    len(statements) == 1
                    and isinstance(statements[0], ast.Try)
                    and not statements[0].handlers
                ):
                    statements = list(statements[0].body)
                with self.subTest(line=node.lineno):
                    self.assertTrue(
                        any(
                            f"{name}.wait(" in ast.unparse(statement)
                            and not isinstance(
                                statement, (ast.If, ast.For, ast.While, ast.Try)
                            )
                            for statement in statements
                        )
                    )
                    self.assertFalse(
                        any(
                            isinstance(sub, (ast.Return, ast.Break, ast.Continue))
                            for sub in ast.walk(node)
                        )
                    )
        self.assertGreater(blocks, 30)

    def test_every_boot_console_is_monitored_and_cold_boot_shells_are_queried(self):
        tree = ast.parse(Path(microvm_tests.__file__).read_text(encoding="utf-8"))
        connects = [
            {keyword.arg: ast.unparse(keyword.value) for keyword in node.keywords}
            for node in ast.walk(tree)
            if isinstance(node, ast.Call)
            and ast.unparse(node.func) == "BootConsole.connect"
        ]
        # The console-snapshot capture and restore.
        self.assertEqual(len(connects), 2)
        for keywords in connects:
            self.assertRegex(
                keywords.get("monitor", ""), r"^TimeAbiMonitor\(\w*command\)$"
            )
        # The managed lifecycle's console is a file, which the same monitor
        # scans once the nvx test that drives the guest has ended.
        managed = next(
            node
            for node in ast.walk(tree)
            if isinstance(node, ast.FunctionDef)
            and node.name == "run_managed_lifecycle"
        )
        self.assertIn(
            "TimeAbiMonitor(command, **architecture_kwargs(architecture))",
            [
                ast.unparse(node)
                for node in ast.walk(managed)
                if isinstance(node, ast.Call)
            ],
        )
        # Only the cold boots whose shell is on the virtio console ask for
        # nvx-time status. Restores never ask, and in the managed lifecycle
        # init starts the managed agent instead of a shell.
        self.assertEqual(
            [k["monitor"] for k in connects if k.get("time_abi_status") == "True"],
            ["TimeAbiMonitor(capture_command)"],
        )

    def test_guest_runner_persists_full_output_on_failure(self):
        class FakeProcess:
            pid = 123

            def poll(self):
                return 0

            def wait(self):
                return 0

        class FakeInteraction:
            def __init__(self):
                self.process = FakeProcess()

            def read_output(self, chunks: queue.Queue[bytes | None]) -> None:
                chunks.put(b"complete raw output\n")
                chunks.put(None)

            def write_input(self, _data: bytes) -> None:
                raise AssertionError("input should not be sent without a boot marker")

            def close(self) -> None:
                pass

        with tempfile.TemporaryDirectory() as temporary:
            log_path = Path(temporary) / "failure.log"
            with (
                patch.object(
                    benchmark,
                    "InteractiveProcess",
                    return_value=FakeInteraction(),
                ),
                patch.object(benchmark, "terminate"),
            ):
                with self.assertRaisesRegex(RuntimeError, "boot marker"):
                    benchmark.run_guest_script(
                        ["openvmm"],
                        "echo test\n",
                        b"DONE",
                        timeout=1,
                        log_path=log_path,
                    )

            self.assertEqual(log_path.read_bytes(), b"complete raw output\n")


if __name__ == "__main__":
    unittest.main()
