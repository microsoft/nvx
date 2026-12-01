#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import errno
import functools
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from collections.abc import Collection, Sequence
from pathlib import Path
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).parent))
# When this process loaded the tests, on the monotonic clock.
from microvm_testing import (
    RecordedSockets as _RecordedSockets,
)
from microvm_testing import (
    posix_shell as _posix_shell,
)
from nvx_tools import (  # noqa: E402
    microvm_tests,
    openvmm_process,
)


def _fresh_openvmm_command(*_args: object, **_kwargs: object) -> list[str]:
    # A new list for every call, which the scenario extends with its policy.
    return ["openvmm"]


# The line that releases the private-network ingress guest after the host's
# probes.
PRIVATE_INGRESS_RELEASE = microvm_tests.PRIVATE_INGRESS_CHECKED + b"\n"


class _PortExclusionSockets:
    """Create sockets that refuse ports excluded per protocol, as Windows does."""

    def __init__(self, *, tcp: Collection[int] = (), udp: Collection[int] = ()) -> None:
        self._socket_type = socket.socket
        self._excluded: dict[int, Collection[int]] = {
            socket.SOCK_STREAM: tcp,
            socket.SOCK_DGRAM: udp,
        }
        self.created: dict[int, list[MagicMock]] = {
            socket.SOCK_STREAM: [],
            socket.SOCK_DGRAM: [],
        }
        self.errors: list[OSError] = []

    def __call__(self, _family: int, kind: int) -> MagicMock:
        endpoint = MagicMock(spec=self._socket_type)

        def bind(address: tuple[str, int]) -> None:
            if address[1] in self._excluded[kind]:
                error = PermissionError(errno.EACCES, f"port {address[1]} is excluded")
                self.errors.append(error)
                raise error

        endpoint.bind.side_effect = bind
        self.created[kind].append(endpoint)
        return endpoint


class _EphemeralPortSockets:
    """Create sockets to which the host assigns ``ports`` in turn on bind."""

    def __init__(self, ports: Collection[int]) -> None:
        self._socket_type = socket.socket
        self._ports = iter(ports)
        self.created: list[MagicMock] = []
        self.events: list[tuple[str, int]] = []

    def __call__(self, _family: int, _kind: int) -> MagicMock:
        endpoint = MagicMock(spec=self._socket_type)
        port = next(self._ports)

        def bind(_address: tuple[str, int]) -> None:
            self.events.append(("bind", port))

        def close() -> None:
            self.events.append(("close", port))

        endpoint.bind.side_effect = bind
        endpoint.close.side_effect = close
        endpoint.getsockname.return_value = ("127.0.0.1", port)
        self.created.append(endpoint)
        return endpoint


class HostLoopbackHttpFixtureTests(unittest.TestCase):
    def _exchange(self, pieces: list[bytes]) -> tuple[bytes, list[Exception]]:
        """Send the request in pieces with a gap, and return the reply and fixture errors."""
        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.addCleanup(listener.close)
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        errors: list[Exception] = []
        server = threading.Thread(
            target=microvm_tests._http_server,
            args=(listener, b"/proxy", b"NVX-BODY", 2.0, errors),
            daemon=True,
        )
        server.start()
        response = b""
        with socket.create_connection(listener.getsockname(), timeout=5) as client:
            for index, piece in enumerate(pieces):
                if index:
                    time.sleep(0.25)
                client.sendall(piece)
            while chunk := client.recv(4096):
                response += chunk
        server.join(5)
        return response, errors

    def test_a_single_send_request_is_answered(self) -> None:
        response, errors = self._exchange(
            [b"GET /proxy HTTP/1.1\r\nHost: localhost\r\n\r\n"]
        )
        self.assertTrue(response.startswith(b"HTTP/1.1 200 OK"), response)
        self.assertEqual(errors, [])

    def test_a_request_split_across_reads_is_answered(self) -> None:
        response, errors = self._exchange(
            [b"GET ", b"/proxy HTTP/1.1\r\nHost: localhost\r\n\r\n"]
        )
        self.assertTrue(response.startswith(b"HTTP/1.1 200 OK"), response)
        self.assertEqual(errors, [])


class NetworkHostTests(unittest.TestCase):
    def test_host_loopback_port_candidates_are_spread_across_the_dynamic_range(self):
        first, last = microvm_tests.HOST_LOOPBACK_PORT_RANGE
        candidates = microvm_tests._host_loopback_port_candidates()

        self.assertEqual(
            len(set(candidates)), microvm_tests.HOST_LOOPBACK_PORT_BIND_ATTEMPTS
        )
        self.assertTrue(all(first <= port <= last for port in candidates))
        # Consecutive candidates could all fall in one 100-port exclusion (#473).
        # Independent draws fit in 100 ports with a probability below 1e-30.
        self.assertGreaterEqual(max(candidates) - min(candidates), 100)

    def test_host_loopback_listener_pair_escapes_a_tcp_only_exclusion_block(self):
        # Windows excludes ports per protocol, usually 100 at a time, so a block
        # that excludes only TCP can outlast the attempt budget (#473).
        excluded = range(58912, 59012)
        attempts = microvm_tests.HOST_LOOPBACK_PORT_BIND_ATTEMPTS
        self.assertGreater(len(excluded), attempts)
        candidates = [*excluded[: attempts - 1], 61000]
        sockets = _PortExclusionSockets(tcp=excluded)

        with (
            patch.object(
                microvm_tests,
                "_host_loopback_port_candidates",
                return_value=candidates,
            ),
            patch.object(microvm_tests.socket, "socket", side_effect=sockets),
        ):
            tcp_listener, udp_listener = microvm_tests._bind_tcp_udp_listener_pair(
                5.0, microvm_tests.NETWORK_NEGATIVE_OBSERVATION_TIMEOUT_SECONDS
            )

        udp_sockets = sockets.created[socket.SOCK_DGRAM]
        tcp_sockets = sockets.created[socket.SOCK_STREAM]
        self.assertEqual(
            [endpoint.bind.call_args.args[0] for endpoint in udp_sockets],
            [("127.0.0.1", port) for port in candidates],
        )
        self.assertEqual(
            [endpoint.bind.call_args.args[0] for endpoint in tcp_sockets],
            [("127.0.0.1", port) for port in candidates],
        )
        self.assertIs(tcp_listener, tcp_sockets[-1])
        self.assertIs(udp_listener, udp_sockets[-1])
        for partial in (*udp_sockets[:-1], *tcp_sockets[:-1]):
            partial.close.assert_called_once_with()
        tcp_sockets[-1].close.assert_not_called()
        udp_sockets[-1].close.assert_not_called()
        tcp_sockets[-1].listen.assert_called_once_with(1)
        tcp_sockets[-1].settimeout.assert_called_once_with(5.0)
        udp_sockets[-1].settimeout.assert_called_once_with(
            microvm_tests.NETWORK_NEGATIVE_OBSERVATION_TIMEOUT_SECONDS
        )

    def test_host_loopback_listener_pair_reports_every_refused_port(self):
        attempts = microvm_tests.HOST_LOOPBACK_PORT_BIND_ATTEMPTS
        candidates = [50000, *range(58912, 58912 + attempts - 1)]
        sockets = _PortExclusionSockets(tcp=range(58912, 59012), udp=(50000,))

        with (
            patch.object(
                microvm_tests,
                "_host_loopback_port_candidates",
                return_value=candidates,
            ),
            patch.object(microvm_tests.socket, "socket", side_effect=sockets),
            self.assertRaises(RuntimeError) as raised,
        ):
            microvm_tests._bind_tcp_udp_listener_pair(5.0, 1.0)

        refused = ", ".join(["50000/udp", *(f"{port}/tcp" for port in candidates[1:])])
        self.assertEqual(
            str(raised.exception),
            "failed to allocate a port available to both TCP and UDP after "
            f"{attempts} attempts; refused {refused}; "
            f"last error: {sockets.errors[-1]}",
        )
        self.assertIs(raised.exception.__cause__, sockets.errors[-1])
        self.assertEqual(len(sockets.errors), attempts)
        for endpoint in (
            *sockets.created[socket.SOCK_DGRAM],
            *sockets.created[socket.SOCK_STREAM],
        ):
            endpoint.close.assert_called_once_with()

    def test_host_loopback_rejections_cover_snapshots_narrow_networks_and_denial(
        self,
    ):
        with tempfile.TemporaryDirectory() as temporary:
            with patch.object(microvm_tests, "OpenvmmProcess") as process:
                process.return_value.__enter__.return_value.wait.side_effect = [
                    openvmm_process.OpenvmmProcessResult(2, message)
                    for message in (
                        b"microVM snapshots do not support --host-loopback allow",
                        b"--host-loopback allow requires an IPv4 network of "
                        b"/29 or larger",
                        b"--host-loopback-forward requires explicit --host-loopback allow",
                        b"must match the guest gateway",
                    )
                ]
                microvm_tests.run_host_loopback_rejections(
                    Path("openvmm"),
                    Path("kernel"),
                    Path("initrd"),
                    "whp",
                    memory_mib=128,
                    timeout=40,
                    output_dir=Path(temporary),
                )
        commands = [call.args[0] for call in process.call_args_list]
        self.assertEqual(len(commands), 4)
        self.assertEqual(
            [command[command.index("--host-loopback") + 1] for command in commands],
            ["allow", "allow", "deny", "deny"],
        )
        self.assertEqual(
            [command[command.index("--net") + 1] for command in commands],
            ["192.0.2.2/24", "192.0.2.2/30", "192.0.2.2/24", "192.0.2.2/24"],
        )
        self.assertIn("--snapshot-destination", commands[0])
        self.assertIn("--pidfile", commands[0])
        self.assertNotIn("--host-loopback-forward", commands[0])
        self.assertNotIn("--snapshot-destination", commands[1])
        self.assertNotIn("--host-loopback-forward", commands[1])
        self.assertIn("--host-loopback-forward", commands[2])
        self.assertIn("--network-proxy", commands[3])

    def test_host_loopback_rejection_requires_diagnostic_and_no_boot(self):
        diagnostic = b"microVM snapshots do not support --host-loopback allow"
        for result in (
            openvmm_process.OpenvmmProcessResult(0, diagnostic),
            openvmm_process.OpenvmmProcessResult(2, b"failed to create pidfile"),
            openvmm_process.OpenvmmProcessResult(
                2, diagnostic + b"\n" + microvm_tests.BOOT_MARKER
            ),
        ):
            with self.subTest(result=result):
                with tempfile.TemporaryDirectory() as temporary:
                    with patch.object(microvm_tests, "OpenvmmProcess") as process:
                        process.return_value.__enter__.return_value.wait.return_value = result
                        with self.assertRaisesRegex(RuntimeError, "before boot"):
                            microvm_tests.run_host_loopback_rejections(
                                Path("openvmm"),
                                Path("kernel"),
                                Path("initrd"),
                                "whp",
                                memory_mib=128,
                                timeout=40,
                                output_dir=Path(temporary),
                            )

    def test_host_loopback_scenario_detects_udp_proxy_leak(self):
        def send_forbidden_udp(
            command: list[str], script: str, *_args: object, **_kwargs: object
        ):
            if "--host-loopback" not in command:
                with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sender:
                    ports = {
                        int(line.split()[5])
                        for line in script.splitlines()
                        if line.strip().startswith("nc -u -w 1")
                    }
                    for port in ports:
                        sender.sendto(
                            b"NVX-HOST-LOOPBACK-UDP-CONTROL",
                            ("127.0.0.1", port),
                        )
                return
            self.assertEqual(command[command.index("--network-egress") + 1], "allow")
            self.assertEqual(command[command.index("--host-loopback") + 1], "deny")
            proxy = command[command.index("--network-proxy") + 1]
            port = int(proxy.rsplit(":", 1)[1])
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sender:
                sender.sendto(b"forbidden-proxy-udp", ("127.0.0.1", port))

        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(microvm_tests, "_http_server"),
                patch.object(
                    microvm_tests, "run_guest_script", side_effect=send_forbidden_udp
                ),
            ):
                with self.assertRaisesRegex(RuntimeError, "reached a host UDP service"):
                    microvm_tests.run_host_loopback_policy(
                        Path("openvmm"),
                        Path("kernel"),
                        Path("initrd"),
                        "whp",
                        memory_mib=128,
                        timeout=40,
                        output_dir=Path(temporary),
                    )

    def test_host_loopback_scenario_requires_observed_udp_control(self):
        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(microvm_tests, "_http_server"),
                patch.object(microvm_tests, "run_guest_script") as guest,
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(microvm_tests.socket, "create_connection"),
                patch.object(microvm_tests.time, "sleep"),
                patch.object(microvm_tests, "run_host_loopback_rejections"),
            ):
                process.return_value.__enter__.return_value.wait.return_value = (
                    openvmm_process.OpenvmmProcessResult(0, b"")
                )
                with self.assertRaisesRegex(RuntimeError, "UDP positive control"):
                    microvm_tests.run_host_loopback_policy(
                        Path("openvmm"),
                        Path("kernel"),
                        Path("initrd"),
                        "whp",
                        memory_mib=128,
                        timeout=5,
                        output_dir=Path(temporary),
                    )
                self.assertEqual(guest.call_count, 1)
                self.assertNotIn("--host-loopback", guest.call_args.args[0])
                process.assert_not_called()

    def _run_private_ingress_script(
        self,
        *,
        ingress: str,
        expect: str,
        cmdline: str,
        ingress_running: bool,
        tcp_request: bool,
        udp_request: bool,
        outbound_status: int = 1,
        outbound_port: str = "0",
    ) -> subprocess.CompletedProcess[str]:
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        header = "  sl  local_address rem_address st\n"
        tcp6 = header + (
            f"   0: {'0' * 32}:1F90 {'0' * 32}:0000 0A 00000000:00000000 00:00000000\n"
        )
        udp6 = header + (
            f"   0: {'0' * 32}:1F90 {'0' * 32}:0000 07 00000000:00000000 00:00000000\n"
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "proc" / "net").mkdir(parents=True)
            (root / "proc" / "cmdline").write_text(cmdline + "\n", encoding="utf-8")
            for name, table in (
                ("tcp", header),
                ("tcp6", tcp6),
                ("udp", header),
                ("udp6", udp6),
            ):
                (root / "proc" / "net" / name).write_text(table, encoding="utf-8")
            script = (
                microvm_tests._render_script(
                    "private-network-ingress.sh.in",
                    INGRESS=ingress,
                    EXPECT=expect,
                    TCP_PORT="8080",
                    UDP_PORT="8080",
                    GATEWAY_IPV4="192.0.2.1",
                    OUTBOUND_PORT=outbound_port,
                    COMPLETION_MARKER="NVX-TEST-OK",
                )
                .replace("nvx-exit", "nvx_exit")
                .replace("/proc/", f"{root.as_posix()}/proc/")
                .replace("/tmp/nvx-ingress-", f"{root.as_posix()}/nvx-ingress-")
            )
            tcp = "echo NVX-PRIVATE-INGRESS-TCP-REQUEST" if tcp_request else ":"
            udp = "echo NVX-PRIVATE-INGRESS-UDP-REQUEST" if udp_request else ":"
            # The stubbed servers finish at once; wait for their output before
            # releasing the guest.
            script = script.replace("read -r release", "wait; read -r release")
            path = root / "private-network-ingress.sh"
            path.write_text(
                "sleep() { :; }\n"
                # The script's input is a pipe here, not the guest's terminal.
                'stty() { [ "$*" = -echo ]; }\n'
                f"pidof() {{ return {0 if ingress_running else 1}; }}\n"
                'nc() { case "$*" in\n'
                f"'-l -p '*) {tcp} ;;\n"
                f"'-u -l -p '*) {udp} ;;\n"
                f"*) return {outbound_status} ;;\n"
                "esac; }\n"
                'nvx_exit() { exit "$1"; }\n' + script,
                encoding="utf-8",
                newline="\n",
            )
            result = subprocess.run(
                [shell, path.as_posix()],
                input=PRIVATE_INGRESS_RELEASE,
                capture_output=True,
                timeout=10,
                check=False,
            )
            return subprocess.CompletedProcess(
                result.args,
                result.returncode,
                result.stdout.decode(errors="replace"),
                result.stderr.decode(errors="replace"),
            )

    def test_private_network_ingress_script_checks_policy_and_traffic(self):
        token = "console=hvc0 virtnet_ip=192.0.2.2 virtnet_ingress=allow"
        plain = "console=hvc0 virtnet_ip=192.0.2.2"
        for label, run, expected in (
            (
                "reached",
                functools.partial(
                    self._run_private_ingress_script,
                    ingress="allow",
                    expect="reached",
                    cmdline=token,
                    ingress_running=True,
                    tcp_request=True,
                    udp_request=True,
                    outbound_port="4000",
                ),
                0,
            ),
            (
                "unpublished",
                functools.partial(
                    self._run_private_ingress_script,
                    ingress="deny",
                    expect="unreached",
                    cmdline=plain,
                    ingress_running=False,
                    tcp_request=False,
                    udp_request=False,
                ),
                0,
            ),
            (
                "token-missing",
                functools.partial(
                    self._run_private_ingress_script,
                    ingress="allow",
                    expect="reached",
                    cmdline=plain,
                    ingress_running=True,
                    tcp_request=True,
                    udp_request=True,
                ),
                72,
            ),
            (
                "announcer-missing",
                functools.partial(
                    self._run_private_ingress_script,
                    ingress="allow",
                    expect="reached",
                    cmdline=token,
                    ingress_running=False,
                    tcp_request=True,
                    udp_request=True,
                ),
                71,
            ),
            (
                "announcer-unexpected",
                functools.partial(
                    self._run_private_ingress_script,
                    ingress="deny",
                    expect="unreached",
                    cmdline=plain,
                    ingress_running=True,
                    tcp_request=False,
                    udp_request=False,
                ),
                73,
            ),
            (
                "tcp-missed",
                functools.partial(
                    self._run_private_ingress_script,
                    ingress="allow",
                    expect="reached",
                    cmdline=token,
                    ingress_running=True,
                    tcp_request=False,
                    udp_request=True,
                ),
                78,
            ),
            (
                "udp-leaked",
                functools.partial(
                    self._run_private_ingress_script,
                    ingress="allow",
                    expect="unreached",
                    cmdline=token,
                    ingress_running=True,
                    tcp_request=False,
                    udp_request=True,
                ),
                81,
            ),
            (
                "outbound-opened",
                functools.partial(
                    self._run_private_ingress_script,
                    ingress="allow",
                    expect="reached",
                    cmdline=token,
                    ingress_running=True,
                    tcp_request=True,
                    udp_request=True,
                    outbound_status=0,
                    outbound_port="4000",
                ),
                83,
            ),
            (
                "outbound-failed-to-run",
                functools.partial(
                    self._run_private_ingress_script,
                    ingress="allow",
                    expect="reached",
                    cmdline=token,
                    ingress_running=True,
                    tcp_request=True,
                    udp_request=True,
                    outbound_status=127,
                    outbound_port="4000",
                ),
                84,
            ),
        ):
            with self.subTest(label):
                result = run()
                output = result.stdout + result.stderr
                self.assertEqual(result.returncode, expected, output)
                # Policy mismatches fail before the servers start.
                self.assertEqual(
                    "NVX-PRIVATE-INGRESS-LISTENING" in result.stdout,
                    expected not in (71, 72, 73),
                    output,
                )
                if expected:
                    self.assertNotIn("NVX-TEST-OK", result.stdout)
                else:
                    self.assertIn("NVX-TEST-OK", result.stdout)

    def test_private_network_ingress_scenario_covers_three_policies(self):
        # Make the ephemeral outbound listener take the first ingress candidate.
        first_port = microvm_tests._private_ingress_port()
        candidates = [first_port, *microvm_tests._host_loopback_port_candidates()]
        bind = socket.socket.bind

        def bind_port(sock: socket.socket, address: tuple[str, int]) -> None:
            if address == ("127.0.0.1", 0):
                address = ("127.0.0.1", first_port)
            bind(sock, address)

        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(socket.socket, "bind", bind_port),
                patch.object(
                    microvm_tests,
                    "_host_loopback_port_candidates",
                    return_value=candidates,
                ),
                patch.object(microvm_tests, "_run_private_ingress_guest") as guest,
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(
                    microvm_tests,
                    "_host_loopback_publication_port",
                    return_value=50001,
                ),
                patch.object(
                    microvm_tests,
                    "workload_boot_command",
                    side_effect=_fresh_openvmm_command,
                ),
            ):
                process.return_value.__enter__.return_value.wait.return_value = (
                    openvmm_process.OpenvmmProcessResult(
                        2, b"microVM snapshots do not support --network-ingress allow"
                    )
                )
                microvm_tests.run_private_network_ingress(
                    Path("openvmm"),
                    Path("kernel"),
                    Path("initrd"),
                    "whp",
                    memory_mib=128,
                    timeout=5,
                    output_dir=Path(temporary),
                )
        self.assertEqual(guest.call_count, 3)
        allowed = guest.call_args_list[0].kwargs
        self.assertEqual(allowed["outbound_port"], first_port)
        self.assertNotEqual(allowed["port"], allowed["outbound_port"])
        policies = [
            (
                call.args[0][call.args[0].index("--network-egress") + 1],
                call.args[0][call.args[0].index("--network-ingress") + 1],
                call.args[0][call.args[0].index("--host-loopback") + 1]
                if "--host-loopback" in call.args[0]
                else None,
                call.kwargs["ingress"],
                call.kwargs["expect"],
                call.kwargs["outbound_port"] != 0,
            )
            for call in guest.call_args_list
        ]
        self.assertEqual(
            policies,
            [
                ("deny", "allow", "allow", "allow", "reached", True),
                ("deny", "allow", "deny", "allow", "unreached", False),
                ("allow", "deny", None, "deny", "unreached", False),
            ],
        )
        snapshot = process.call_args.args[0]
        self.assertIn("--snapshot-destination", snapshot)
        self.assertEqual(snapshot[snapshot.index("--network-ingress") + 1], "allow")

    def test_private_network_ingress_snapshot_must_be_rejected_before_boot(self):
        diagnostic = b"microVM snapshots do not support --network-ingress allow"
        for result in (
            openvmm_process.OpenvmmProcessResult(0, diagnostic),
            openvmm_process.OpenvmmProcessResult(2, b"other failure"),
            openvmm_process.OpenvmmProcessResult(
                2, diagnostic + b"\n" + microvm_tests.BOOT_MARKER
            ),
        ):
            with (
                self.subTest(result=result),
                tempfile.TemporaryDirectory() as temporary,
                patch.object(microvm_tests, "_run_private_ingress_guest"),
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(
                    microvm_tests,
                    "_host_loopback_publication_port",
                    return_value=50001,
                ),
                patch.object(
                    microvm_tests,
                    "workload_boot_command",
                    side_effect=_fresh_openvmm_command,
                ),
            ):
                process.return_value.__enter__.return_value.wait.return_value = result
                with self.assertRaisesRegex(RuntimeError, "before boot"):
                    microvm_tests.run_private_network_ingress(
                        Path("openvmm"),
                        Path("kernel"),
                        Path("initrd"),
                        "whp",
                        memory_mib=128,
                        timeout=5,
                        output_dir=Path(temporary),
                    )

    def test_publication_probe_detects_a_held_port(self):
        holder = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            holder.bind(("0.0.0.0", 0))
            port = int(holder.getsockname()[1])
            self.assertTrue(microvm_tests._publishes(port, socket.SOCK_STREAM))
        finally:
            holder.close()
        self.assertFalse(microvm_tests._publishes(port, socket.SOCK_STREAM))
        port = microvm_tests._private_ingress_port()
        self.assertFalse(microvm_tests._publishes(port, socket.SOCK_STREAM))
        self.assertFalse(microvm_tests._publishes(port, socket.SOCK_DGRAM))

    def test_publication_probe_detects_a_held_ipv6_port(self):
        holder = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
        try:
            holder.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
            holder.bind(("::", 0))
        except OSError:
            holder.close()
            self.skipTest("IPv6 is unavailable")
        try:
            port = int(holder.getsockname()[1])
            self.assertTrue(
                microvm_tests._publishes(port, socket.SOCK_STREAM, socket.AF_INET6)
            )
        finally:
            holder.close()
        self.assertFalse(
            microvm_tests._publishes(port, socket.SOCK_STREAM, socket.AF_INET6)
        )

    def _serve_connections(
        self, listener: socket.socket, behaviors: Sequence[tuple[float, bytes]]
    ) -> None:
        """Serve the connections to `listener`, one behavior each, in order:
        hold the connection for the delay, send the bytes, and close it. Each
        connection waits on its own, so a long delay does not hold up the ones
        behind it."""

        def hold(connection: socket.socket, delay: float, data: bytes) -> None:
            with connection:
                try:
                    time.sleep(delay)
                    if data:
                        connection.sendall(data)
                except OSError:
                    pass  # the probe gave up and closed its end

        def serve() -> None:
            try:
                for delay, data in behaviors:
                    connection, _ = listener.accept()
                    threading.Thread(
                        target=hold, args=(connection, delay, data), daemon=True
                    ).start()
            except OSError:
                pass  # the test closed the listener

        threading.Thread(target=serve, daemon=True).start()

    def test_refused_connection_probe_accepts_prompt_resets(self):
        with socket.create_server(("127.0.0.1", 0)) as listener:
            port = int(listener.getsockname()[1])
            self._serve_connections(listener, [(0, b"")] * 4)
            microvm_tests._verify_refused_connections(
                "127.0.0.1", port, 5, attempts=4, reset_seconds=5, late_resets=0
            )

    def test_refused_connection_probe_tolerates_late_resets_up_to_its_limit(self):
        with socket.create_server(("127.0.0.1", 0)) as listener:
            port = int(listener.getsockname()[1])
            # One reset outlasts the bound, as on a runner that stalled.
            self._serve_connections(listener, [(3, b""), (0, b""), (0, b""), (0, b"")])
            microvm_tests._verify_refused_connections(
                "127.0.0.1", port, 5, attempts=4, reset_seconds=1, late_resets=1
            )

    def test_refused_connection_probe_rejects_resets_that_wait_for_a_wakeup(self):
        with socket.create_server(("127.0.0.1", 0)) as listener:
            port = int(listener.getsockname()[1])
            # The first connection resets at once, and those behind it wait.
            self._serve_connections(listener, [(0, b"")] + [(3, b"")] * 2)
            with self.assertRaisesRegex(
                RuntimeError, "did not reset 2 of 3 refused connections"
            ):
                microvm_tests._verify_refused_connections(
                    "127.0.0.1", port, 5, attempts=3, reset_seconds=1, late_resets=1
                )

    def test_refused_connection_probe_counts_a_reset_during_connect(self):
        with patch.object(
            socket, "create_connection", side_effect=ConnectionResetError
        ) as connect:
            microvm_tests._verify_refused_connections(
                "127.0.0.1", 1, 5, attempts=3, late_resets=0
            )
        self.assertEqual(connect.call_count, 3)

    def test_refused_connection_probe_rejects_a_refused_connect(self):
        # The published port is gone, which a reset is not.
        with patch.object(
            socket, "create_connection", side_effect=ConnectionRefusedError
        ):
            with self.assertRaises(ConnectionRefusedError):
                microvm_tests._verify_refused_connections("127.0.0.1", 1, 5)

    def test_refused_connection_probe_rejects_a_connection_that_reaches_the_guest(
        self,
    ):
        with socket.create_server(("127.0.0.1", 0)) as listener:
            port = int(listener.getsockname()[1])
            self._serve_connections(listener, [(0, b"NVX-REPLY\n")])
            with self.assertRaisesRegex(RuntimeError, "reached the guest"):
                microvm_tests._verify_refused_connections(
                    "127.0.0.1", port, 5, attempts=1, reset_seconds=5
                )

    def test_host_loopback_udp_probes_reject_failed_sender(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        for mode, status, expected in (
            ("udp-control", 1, 99),
            ("udp-control", 127, 99),
            ("deny", 126, 99),
            ("deny", 127, 99),
            ("deny", 1, 0),
        ):
            with (
                self.subTest(mode=mode, status=status),
                tempfile.TemporaryDirectory() as temporary,
            ):
                cmdline = Path(temporary) / "cmdline"
                cmdline.write_text(
                    "console=hvc0 virtnet_ip=192.0.2.2\n", encoding="utf-8"
                )
                script = (
                    microvm_tests._render_script(
                        "host-loopback-policy.sh.in",
                        MODE=mode,
                        GATEWAY_IPV4="10.0.0.1",
                        GATEWAY_IPV6="fd00::a00:1",
                        GENERAL_PORT="8444",
                        PROXY_PORT="8443",
                        GUEST_PORT="0",
                        PRIVATE_GUEST_PORT="0",
                        UDP_IPV6_GUEST_PORT="0",
                        UDP_ECHO_PORT="0",
                        UDP_ECHO_IPV6_PORT="0",
                    )
                    .replace("nvx-exit", "nvx_exit")
                    .replace("/proc/cmdline", cmdline.as_posix())
                )
                result = subprocess.run(
                    [shell, "-s"],
                    input=(
                        f"nc() {{ return {status}; }}\n"
                        "pidof() { return 1; }\n"
                        'wget() { case "$*" in\n'
                        "*/general) return 1 ;;\n"
                        "*/proxy) echo NVX-HOST-LOOPBACK-PROXY ;;\n"
                        "esac; }\n"
                        'nvx_exit() { exit "$1"; }\n' + script
                    ),
                    text=True,
                    capture_output=True,
                    timeout=5,
                    check=False,
                )
                self.assertEqual(
                    result.returncode, expected, result.stdout + result.stderr
                )
                self.assertNotIn("UDP-CONTROL-OK", result.stdout)
                if expected:
                    self.assertNotIn("DENY-OK", result.stdout)

    def test_host_loopback_deny_requires_no_publication(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        for label, cmdline, announcer in (
            ("token", "virtnet_ip=192.0.2.2 virtnet_ingress=host-loopback", 1),
            ("announcer", "virtnet_ip=192.0.2.2", 0),
        ):
            with self.subTest(label), tempfile.TemporaryDirectory() as temporary:
                path = Path(temporary) / "cmdline"
                path.write_text(cmdline + "\n", encoding="utf-8")
                script = (
                    microvm_tests._render_script(
                        "host-loopback-policy.sh.in",
                        MODE="deny",
                        GATEWAY_IPV4="10.0.0.1",
                        GATEWAY_IPV6="fd00::a00:1",
                        GENERAL_PORT="8444",
                        PROXY_PORT="8443",
                        GUEST_PORT="0",
                        PRIVATE_GUEST_PORT="0",
                        UDP_IPV6_GUEST_PORT="0",
                        UDP_ECHO_PORT="0",
                        UDP_ECHO_IPV6_PORT="0",
                    )
                    .replace("nvx-exit", "nvx_exit")
                    .replace("/proc/cmdline", path.as_posix())
                )
                result = subprocess.run(
                    [shell, "-s"],
                    input=(
                        "nc() { return 1; }\n"
                        f"pidof() {{ return {announcer}; }}\n"
                        'wget() { case "$*" in\n'
                        "*/general) return 1 ;;\n"
                        "*/proxy) echo NVX-HOST-LOOPBACK-PROXY ;;\n"
                        "esac; }\n"
                        'nvx_exit() { exit "$1"; }\n' + script
                    ),
                    text=True,
                    capture_output=True,
                    timeout=5,
                    check=False,
                )
                self.assertEqual(result.returncode, 89, result.stdout + result.stderr)
                self.assertNotIn("DENY-OK", result.stdout)

    def test_host_loopback_script_probes_udp_on_proxy_and_general_ports(self):
        script = microvm_tests._render_script(
            "host-loopback-policy.sh.in",
            MODE="deny",
            GATEWAY_IPV4="10.0.0.1",
            GATEWAY_IPV6="fd00::a00:1",
            GENERAL_PORT="8444",
            PROXY_PORT="8443",
            GUEST_PORT="0",
            PRIVATE_GUEST_PORT="0",
            UDP_IPV6_GUEST_PORT="0",
            UDP_ECHO_PORT="0",
            UDP_ECHO_IPV6_PORT="0",
        )
        self.assertNotRegex(script, "@[A-Z0-9_]+@")
        self.assertIn("nc -u -w 1 10.0.0.1 8443", script)
        self.assertIn("nc -u -w 1 10.0.0.1 8444", script)
        self.assertIn("http://10.0.0.1:8443/proxy", script)

    def _run_host_loopback_allow_script(
        self,
        *,
        cmdline: str = "virtnet_ip=192.0.2.2 virtnet_ingress=host-loopback",
        announcer: bool = True,
        tcp_request: bool = True,
        udp_request: bool = True,
        udp_ipv6_request: bool = True,
        private_request: bool = False,
        listeners: bool = True,
        udp_ipv6_listener: bool = True,
        private_listeners: bool = True,
        udp_echo: bool = True,
        udp_echo_ipv6: bool = True,
    ) -> subprocess.CompletedProcess[str]:
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        header = "  sl  local_address rem_address st\n"
        tail = " 00000000:00000000 00:00000000\n"
        tcp = header
        tcp6 = header
        udp6 = header
        if listeners:
            tcp6 += f"   0: {'0' * 32}:1F90 {'0' * 32}:0000 0A{tail}"
            udp6 += f"   0: {'0' * 32}:1F90 {'0' * 32}:0000 07{tail}"
        if udp_ipv6_listener:
            udp6 += f"   1: {'0' * 32}:1F92 {'0' * 32}:0000 07{tail}"
        if private_listeners:
            tcp += f"   0: 0100007F:1F91 00000000:0000 0A{tail}"
            tcp6 += f"   1: {'0' * 24}01000000:1F91 {'0' * 32}:0000 0A{tail}"
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "proc" / "net").mkdir(parents=True)
            (root / "proc" / "cmdline").write_text(cmdline + "\n", encoding="utf-8")
            for name, table in (
                ("tcp", tcp),
                ("tcp6", tcp6),
                ("udp", header),
                ("udp6", udp6),
            ):
                (root / "proc" / "net" / name).write_text(table, encoding="utf-8")
            script = (
                microvm_tests._render_script(
                    "host-loopback-policy.sh.in",
                    MODE="allow",
                    GATEWAY_IPV4="10.0.0.1",
                    GATEWAY_IPV6="fd00::a00:1",
                    GENERAL_PORT="8444",
                    PROXY_PORT="0",
                    GUEST_PORT="8080",
                    PRIVATE_GUEST_PORT="8081",
                    UDP_IPV6_GUEST_PORT="8082",
                    UDP_ECHO_PORT="8083",
                    UDP_ECHO_IPV6_PORT="8084",
                )
                .replace("nvx-exit", "nvx_exit")
                .replace("/proc/", f"{root.as_posix()}/proc/")
                .replace(
                    "/tmp/nvx-host-loopback-", f"{root.as_posix()}/nvx-host-loopback-"
                )
                # Fixture inputs never change, so repeated polling only adds
                # process-launch overhead, especially with Git's Windows shell.
                .replace('[ "$tries" -lt 100 ]', '[ "$tries" -lt 1 ]')
                # The stubbed servers finish at once; wait for their output
                # before releasing the guest.
                .replace("read -r release", "wait; read -r release")
            )
            tcp_server = "echo NVX-HOST-LOOPBACK-INBOUND" if tcp_request else ":"
            udp_server = "echo NVX-HOST-LOOPBACK-UDP" if udp_request else ":"
            udp_ipv6_server = "echo NVX-HOST-LOOPBACK-UDP" if udp_ipv6_request else ":"
            private_server = (
                "echo NVX-HOST-LOOPBACK-INBOUND" if private_request else ":"
            )
            echo_reply = "echo NVX-HOST-LOOPBACK-UDP-ECHO-REPLY"
            udp_echo_server = echo_reply if udp_echo else ":"
            udp_echo_ipv6_server = echo_reply if udp_echo_ipv6 else ":"
            path = root / "host-loopback-policy.sh"
            path.write_text(
                "sleep() { :; }\n"
                # The script's input is a pipe here, not the guest's terminal.
                'stty() { [ "$*" = -echo ]; }\n'
                f"pidof() {{ return {0 if announcer else 1}; }}\n"
                "wget() { echo NVX-HOST-LOOPBACK-GENERAL; }\n"
                'nc() { case "$*" in\n'
                f"'-l -p '*) {tcp_server} ;;\n"
                f"'-u -l -p 8082 '*) {udp_ipv6_server} ;;\n"
                f"'-u -l -p '*) {udp_server} ;;\n"
                f"'-l -s '*) {private_server} ;;\n"
                f"'-u -w 2 10.0.0.1 8083') {udp_echo_server} ;;\n"
                f"'-u -w 2 fd00::a00:1 8084') {udp_echo_ipv6_server} ;;\n"
                "*) return 1 ;;\n"
                "esac; }\n"
                'nvx_exit() { exit "$1"; }\n' + script,
                encoding="utf-8",
                newline="\n",
            )
            result = subprocess.run(
                [shell, path.as_posix()],
                input=microvm_tests.HOST_LOOPBACK_CHECKED + b"\n",
                capture_output=True,
                timeout=10,
                check=False,
            )
            return subprocess.CompletedProcess(
                result.args,
                result.returncode,
                result.stdout.decode(errors="replace"),
                result.stderr.decode(errors="replace"),
            )

    def test_host_loopback_probe_reports_held_loopback_ports(self):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as held:
            held.bind(("127.0.0.1", 0))
            port = int(held.getsockname()[1])
            self.assertTrue(
                microvm_tests._holds_loopback(socket.AF_INET, socket.SOCK_STREAM, port)
            )
        self.assertFalse(
            microvm_tests._holds_loopback(socket.AF_INET, socket.SOCK_STREAM, port)
        )

    def test_host_loopback_publication_port_skips_ports_held_on_loopback(self):
        # Windows lets the probes of every address bind a port that a socket
        # holds on loopback alone, which _holds_loopback then reports held.
        # The draw probes ::1 at every candidate, so it needs IPv6 loopback.
        try:
            with socket.socket(socket.AF_INET6, socket.SOCK_STREAM) as probe:
                probe.bind(("::1", 0))
        except OSError:
            self.skipTest("IPv6 loopback is unavailable")
        for family, address in (
            (socket.AF_INET, "127.0.0.1"),
            (socket.AF_INET6, "::1"),
        ):
            for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
                with (
                    self.subTest(address=address, kind=kind.name),
                    socket.socket(family, kind) as held,
                ):
                    held.bind((address, 0))
                    port = int(held.getsockname()[1])
                    candidates = [port, *microvm_tests._host_loopback_port_candidates()]
                    with patch.object(
                        microvm_tests,
                        "_host_loopback_port_candidates",
                        return_value=candidates,
                    ):
                        drawn = microvm_tests._host_loopback_publication_port()
                    self.assertNotEqual(drawn, port)
                    self.assertFalse(
                        microvm_tests._holds_loopback(
                            socket.AF_INET, socket.SOCK_STREAM, drawn
                        )
                    )

    def test_private_ingress_port_skips_ports_held_on_ipv4_loopback(self):
        # The scenario reaches the published port at 127.0.0.1, where a socket
        # on loopback alone would answer instead of OpenVMM's listener.
        for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
            with (
                self.subTest(kind=kind.name),
                socket.socket(socket.AF_INET, kind) as held,
            ):
                held.bind(("127.0.0.1", 0))
                port = int(held.getsockname()[1])
                candidates = [port, *microvm_tests._host_loopback_port_candidates()]
                with patch.object(
                    microvm_tests,
                    "_host_loopback_port_candidates",
                    return_value=candidates,
                ):
                    drawn = microvm_tests._private_ingress_port()
                self.assertNotEqual(drawn, port)

    def test_host_loopback_tcp_exchange_retries_until_the_guest_answers(self):
        listener = socket.create_server(("127.0.0.1", 0))
        port = int(listener.getsockname()[1])
        received: list[bytes] = []

        def serve() -> None:
            # The first client closes before the server's line, as between
            # two of the guest's servers.
            first, _ = listener.accept()
            first.close()
            second, _ = listener.accept()
            with second:
                second.sendall(microvm_tests.HOST_LOOPBACK_TCP_ACK)
                data = b""
                while not data.endswith(b"\n"):
                    chunk = second.recv(64)
                    if not chunk:
                        break
                    data += chunk
                received.append(data)

        server = threading.Thread(target=serve, daemon=True)
        server.start()
        try:
            with patch.object(microvm_tests.time, "sleep"):
                microvm_tests._host_loopback_tcp_exchange("127.0.0.1", port, 10)
            server.join(10)
        finally:
            listener.close()
        self.assertEqual(received, [microvm_tests.HOST_LOOPBACK_TCP_REQUEST])

    def test_host_loopback_tcp_exchange_rejects_an_unexpected_reply(self):
        listener = socket.create_server(("127.0.0.1", 0))
        port = int(listener.getsockname()[1])

        def serve() -> None:
            client, _ = listener.accept()
            with client:
                client.sendall(b"UNEXPECTED\n")

        server = threading.Thread(target=serve, daemon=True)
        server.start()
        try:
            with self.assertRaisesRegex(RuntimeError, "unexpected guest TCP reply"):
                microvm_tests._host_loopback_tcp_exchange("127.0.0.1", port, 10)
            server.join(10)
        finally:
            listener.close()

    def test_host_loopback_udp_exchange_repeats_until_the_guest_answers(self):
        for address, family in (
            ("127.0.0.1", socket.AF_INET),
            ("::1", socket.AF_INET6),
        ):
            with self.subTest(address):
                server = socket.socket(family, socket.SOCK_DGRAM)
                try:
                    server.bind((address, 0))
                except OSError:
                    server.close()
                    continue
                port = int(server.getsockname()[1])
                received: list[bytes] = []

                def serve(
                    server: socket.socket = server,
                    received: list[bytes] = received,
                ) -> None:
                    # The guest misses the first request, as while it resolves
                    # the address at which it sees the host.
                    server.recvfrom(64)
                    data, peer = server.recvfrom(64)
                    received.append(data)
                    server.sendto(microvm_tests.HOST_LOOPBACK_UDP_REPLY, peer)

                thread = threading.Thread(target=serve, daemon=True)
                thread.start()
                try:
                    microvm_tests._host_loopback_udp_exchange(address, port, 10)
                    thread.join(10)
                finally:
                    server.close()
                self.assertEqual(received, [microvm_tests.HOST_LOOPBACK_UDP_REQUEST])

    def test_host_loopback_udp_exchange_rejects_unexpected_replies(self):
        for label, reply, other_port in (
            ("payload", b"UNEXPECTED\n", False),
            ("source", microvm_tests.HOST_LOOPBACK_UDP_REPLY, True),
        ):
            with (
                self.subTest(label),
                socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as server,
                socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as other,
            ):
                server.bind(("127.0.0.1", 0))
                other.bind(("127.0.0.1", 0))
                port = int(server.getsockname()[1])

                def serve(
                    server: socket.socket = server,
                    sender: socket.socket = other if other_port else server,
                    reply: bytes = reply,
                ) -> None:
                    _, peer = server.recvfrom(64)
                    sender.sendto(reply, peer)

                thread = threading.Thread(target=serve, daemon=True)
                thread.start()
                with self.assertRaisesRegex(RuntimeError, "unexpected guest UDP reply"):
                    microvm_tests._host_loopback_udp_exchange("127.0.0.1", port, 10)
                thread.join(10)

    def test_host_loopback_udp_exchange_times_out_without_an_answer(self):
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as server:
            server.bind(("127.0.0.1", 0))
            port = int(server.getsockname()[1])
            with self.assertRaisesRegex(TimeoutError, "did not answer"):
                microvm_tests._host_loopback_udp_exchange("127.0.0.1", port, 0)

    def test_udp_echo_server_answers_each_request(self):
        for address, family in (
            ("127.0.0.1", socket.AF_INET),
            ("::1", socket.AF_INET6),
        ):
            with self.subTest(address):
                server = socket.socket(family, socket.SOCK_DGRAM)
                try:
                    server.bind((address, 0))
                except OSError:
                    server.close()
                    continue
                stop = threading.Event()
                errors: list[Exception] = []
                thread = threading.Thread(
                    target=microvm_tests._udp_echo_server,
                    args=(server, stop, errors),
                    daemon=True,
                )
                thread.start()
                try:
                    with socket.socket(family, socket.SOCK_DGRAM) as client:
                        client.settimeout(5)
                        client.connect(server.getsockname()[:2])
                        for _ in range(2):
                            client.send(microvm_tests.HOST_LOOPBACK_UDP_ECHO_REQUEST)
                            self.assertEqual(
                                client.recv(64),
                                microvm_tests.HOST_LOOPBACK_UDP_ECHO_REPLY,
                            )
                finally:
                    stop.set()
                    thread.join(10)
                    server.close()
                self.assertFalse(thread.is_alive())
                self.assertEqual(errors, [])

    def test_udp_echo_server_rejects_an_unexpected_request(self):
        with (
            socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as server,
            socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client,
        ):
            server.bind(("127.0.0.1", 0))
            errors: list[Exception] = []
            thread = threading.Thread(
                target=microvm_tests._udp_echo_server,
                args=(server, threading.Event(), errors),
                daemon=True,
            )
            thread.start()
            client.sendto(b"UNEXPECTED\n", server.getsockname())
            thread.join(10)
            self.assertFalse(thread.is_alive())
        self.assertEqual(len(errors), 1)
        self.assertRegex(str(errors[0]), "unexpected host-loopback UDP echo request")

    def test_host_loopback_udp_echo_avoids_the_published_guest_ports(self):
        # The probes that drew the guest ports released them, so ephemeral binds
        # can draw them. Each rejected socket holds its port until one is free.
        sockets = _EphemeralPortSockets((8080, 8082, 50000))

        with patch.object(microvm_tests.socket, "socket", side_effect=sockets):
            udp_echo = microvm_tests._bind_host_loopback_udp_echo(
                socket.AF_INET6, "::1", (8080, 8082)
            )

        self.assertIs(udp_echo, sockets.created[-1])
        self.assertEqual(
            sockets.events,
            [
                ("bind", 8080),
                ("bind", 8082),
                ("bind", 50000),
                ("close", 8080),
                ("close", 8082),
            ],
        )
        for endpoint in sockets.created:
            endpoint.setsockopt.assert_called_once_with(
                socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1
            )
            endpoint.bind.assert_called_once_with(("::1", 0))

    def test_host_loopback_udp_echo_gives_up_after_the_attempt_budget(self):
        attempts = microvm_tests.HOST_LOOPBACK_PORT_BIND_ATTEMPTS
        published = range(50000, 50000 + attempts)
        sockets = _EphemeralPortSockets(published)

        with (
            patch.object(microvm_tests.socket, "socket", side_effect=sockets),
            self.assertRaises(RuntimeError) as raised,
        ):
            microvm_tests._bind_host_loopback_udp_echo(
                socket.AF_INET, "127.0.0.1", published
            )

        self.assertEqual(
            str(raised.exception),
            "failed to bind a UDP port on 127.0.0.1 outside guest ports "
            f"{list(published)} after {attempts} attempts",
        )
        self.assertEqual(len(sockets.created), attempts)
        for endpoint in sockets.created:
            endpoint.setsockopt.assert_not_called()
            endpoint.close.assert_called_once_with()

    def test_host_loopback_udp_echoes_avoid_both_published_guest_ports(self):
        # The guest's UDP servers are dual-stack, so OpenVMM publishes both of
        # their ports on both loopback addresses.
        def answer_udp_control(
            command: list[str], script: str, *_args: object, **_kwargs: object
        ) -> None:
            if "--host-loopback" in command:
                return
            ports = {
                int(line.split()[5])
                for line in script.splitlines()
                if line.strip().startswith("nc -u -w 1")
            }
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sender:
                for port in ports:
                    sender.sendto(b"NVX-HOST-LOOPBACK-UDP-CONTROL", ("127.0.0.1", port))

        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(microvm_tests, "_http_server"),
                patch.object(microvm_tests, "_udp_echo_server"),
                patch.object(
                    microvm_tests, "run_guest_script", side_effect=answer_udp_control
                ),
                patch.object(
                    microvm_tests,
                    "_host_loopback_publication_port",
                    side_effect=range(50001, 50101),
                ),
                patch.object(
                    microvm_tests, "_bind_host_loopback_udp_echo"
                ) as bind_udp_echo,
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(
                    microvm_tests, "_verify_host_loopback_publication"
                ) as verify,
                patch.object(microvm_tests, "run_host_loopback_rejections"),
            ):
                bind_udp_echo.return_value.getsockname.return_value = (
                    "127.0.0.1",
                    40000,
                )
                process.return_value.__enter__.return_value.wait.return_value = (
                    openvmm_process.OpenvmmProcessResult(0, b"")
                )
                microvm_tests.run_host_loopback_policy(
                    Path("openvmm"),
                    Path("kernel"),
                    Path("initrd"),
                    "whp",
                    memory_mib=128,
                    timeout=5,
                    output_dir=Path(temporary),
                )

        published = tuple(verify.call_args.args[:2])
        self.assertEqual(
            [bound.args for bound in bind_udp_echo.call_args_list],
            [
                (socket.AF_INET, "127.0.0.1", published),
                (socket.AF_INET6, "::1", published),
            ],
        )

    def test_host_loopback_scenario_serves_on_host_loopback_alone(self):
        # The guest reaches the host services at its gateway, which maps to
        # host loopback, so no other host address may reach them (#1663).
        sockets = _RecordedSockets()
        general_ports: list[int] = []
        drawn = iter(range(50001, 50101))

        def publication_port() -> int:
            # Windows lets the probe bind every address at a port that a
            # loopback listener holds, such as the general service's.
            if not general_ports:
                general = sockets.bound[-1][0]
                self.assertEqual(general.type, socket.SOCK_STREAM)
                general_ports.append(int(general.getsockname()[1]))
                return general_ports[0]
            return next(drawn)

        def answer_udp_control(
            command: list[str], script: str, *_args: object, **_kwargs: object
        ) -> None:
            if "--host-loopback" in command:
                return
            ports = {
                int(line.split()[5])
                for line in script.splitlines()
                if line.strip().startswith("nc -u -w 1")
            }
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sender:
                for port in ports:
                    sender.sendto(b"NVX-HOST-LOOPBACK-UDP-CONTROL", ("127.0.0.1", port))

        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(microvm_tests.socket, "socket", sockets.socket_type),
                patch.object(microvm_tests, "_http_server"),
                patch.object(microvm_tests, "_udp_echo_server"),
                patch.object(
                    microvm_tests, "run_guest_script", side_effect=answer_udp_control
                ),
                patch.object(
                    microvm_tests,
                    "_host_loopback_publication_port",
                    side_effect=publication_port,
                ),
                patch.object(
                    microvm_tests, "_bind_host_loopback_udp_echo"
                ) as bind_udp_echo,
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(
                    microvm_tests, "_verify_host_loopback_publication"
                ) as verify,
                patch.object(microvm_tests, "run_host_loopback_rejections"),
            ):
                bind_udp_echo.return_value.getsockname.return_value = (
                    "127.0.0.1",
                    40000,
                )
                process.return_value.__enter__.return_value.wait.return_value = (
                    openvmm_process.OpenvmmProcessResult(0, b"")
                )
                microvm_tests.run_host_loopback_policy(
                    Path("openvmm"),
                    Path("kernel"),
                    Path("initrd"),
                    "whp",
                    memory_mib=128,
                    timeout=5,
                    output_dir=Path(temporary),
                )

        self.assertEqual({address[0] for _, address in sockets.bound}, {"127.0.0.1"})
        # OpenVMM cannot publish a guest port that the general service holds.
        self.assertNotIn(general_ports[0], verify.call_args.args[:2])

    def test_host_loopback_allow_script_checks_publication_and_traffic(self):
        run = self._run_host_loopback_allow_script
        for label, check, expected in (
            ("published", run, 0),
            (
                "token-missing",
                functools.partial(run, cmdline="virtnet_ip=192.0.2.2"),
                86,
            ),
            (
                "ingress-token",
                functools.partial(
                    run, cmdline="virtnet_ip=192.0.2.2 virtnet_ingress=allow"
                ),
                86,
            ),
            ("announcer-missing", functools.partial(run, announcer=False), 87),
            ("listener-missing", functools.partial(run, listeners=False), 95),
            (
                "private-listener-missing",
                functools.partial(run, private_listeners=False),
                96,
            ),
            ("tcp-unreached", functools.partial(run, tcp_request=False), 97),
            ("udp-unreached", functools.partial(run, udp_request=False), 97),
            (
                "udp-ipv6-listener-missing",
                functools.partial(run, udp_ipv6_listener=False),
                95,
            ),
            (
                "udp-ipv6-unreached",
                functools.partial(run, udp_ipv6_request=False),
                97,
            ),
            ("private-reached", functools.partial(run, private_request=True), 96),
            ("udp-echo-unanswered", functools.partial(run, udp_echo=False), 84),
            (
                "udp-echo-ipv6-unanswered",
                functools.partial(run, udp_echo_ipv6=False),
                85,
            ),
        ):
            with self.subTest(label):
                result = check()
                self.assertEqual(
                    result.returncode, expected, result.stdout + result.stderr
                )
                if expected:
                    self.assertIn(
                        f"NVX-HOST-LOOPBACK-FAIL code={expected}", result.stdout
                    )
                    self.assertNotIn("NVX-HOST-LOOPBACK-ALLOW-OK", result.stdout)
                else:
                    self.assertIn("NVX-HOST-LOOPBACK-INGRESS-READY", result.stdout)
                    self.assertIn("NVX-HOST-LOOPBACK-ALLOW-OK", result.stdout)

    def test_endpoint_policy_arguments_are_repeatable_and_ordered(self):
        command = ["openvmm"]
        microvm_tests._append_endpoint_policy(command, microvm_tests.ENDPOINT_POLICY)

        self.assertEqual(
            command,
            [
                "openvmm",
                "--allow-endpoint",
                "10.0.0.9:8443",
                "--allow-endpoint",
                "192.0.2.7:443",
                "--allow-endpoint",
                "10.0.0.9:443",
            ],
        )

    def test_network_snapshot_script_renders_host_ports(self):
        script = microvm_tests._render_script(
            "network-snapshot.sh.in",
            HTTP_PORT="1234",
            UDP_PORT="5678",
        )

        self.assertIn("10.0.0.1:1234/hold", script)
        self.assertIn("10.0.0.1 5678", script)
        self.assertNotIn("@HTTP_PORT@", script)
        self.assertNotIn("@UDP_PORT@", script)

    def test_virtio_net_uses_portable_endpoint_policy(self):
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ) as boot_command,
            patch.object(microvm_tests, "run_guest_script") as run_guest_script,
        ):
            microvm_tests.run_virtio_net(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "whp",
                memory_mib=128,
                timeout=60,
                log_path=Path("virtio-net.log"),
            )

        boot_command.assert_called_once_with(
            Path("openvmm"),
            "whp",
            Path("vmlinux"),
            Path("initrd"),
            128,
            "quiet loglevel=0",
            network="10.0.0.2/24",
        )
        command = run_guest_script.call_args.args[0]
        self.assertEqual(command.count("--allow-endpoint"), 3)
        self.assertIn("192.0.2.7:443", command)
        script = run_guest_script.call_args.args[1]
        self.assertIn("virtnet_ip=10.0.0.2", script)
        self.assertIn("10.0.0.10", script)
        self.assertEqual(
            run_guest_script.call_args.args[2],
            microvm_tests.VIRTIO_NET_COMPLETION_MARKER,
        )


if __name__ == "__main__":
    unittest.main()
