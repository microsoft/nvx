#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import io
import itertools
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Callable, Sequence
from contextlib import redirect_stdout
from pathlib import Path
from typing import Any
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).parent))
import nvx  # noqa: E402
from microvm_testing import (  # noqa: E402
    FAKE_NVX as _FAKE_NVX,
)
from nvx_tools import (  # noqa: E402
    benchmark,
    managed_exec_tests,
    microvm_tests,
    nvx_cli,
    openvmm_process,
)


class RestoreNetworkTests(unittest.TestCase):
    def test_platform_network_policy_script_probes_both_services_and_serves_the_host(
        self,
    ):
        script = microvm_tests.platform_network_policy_script(
            allowed_port=40001, other_port=40002, guest_port=18080
        )
        self.assertNotRegex(script, r"@[A-Z0-9_]+@")
        self.assertIn('"http://10.0.0.1:$2/$1"', script)
        self.assertIn("wget -T 2 -qO /tmp/nvx-platform-network-probe", script)
        self.assertIn("\nprobe allowed 40001\n", script)
        self.assertIn("\nprobe other 40002\n", script)
        # The guest's server answers the host's exchange through a forward.
        ack = microvm_tests.HOST_LOOPBACK_TCP_ACK.decode().removesuffix("\n")
        self.assertIn(f"printf '{ack}\\n' |\n    nc -l -p 18080 -w 20", script)
        self.assertIn("printf '%04X' 18080", script)
        self.assertIn(
            "grep -qx "
            + microvm_tests.HOST_LOOPBACK_TCP_REQUEST.decode().strip()
            + " /tmp/nvx-platform-network-inbound",
            script,
        )
        # After an exchange through a forward, the guest waits for the host's
        # request, which the release may overtake, before it stops its server.
        self.assertIn("read -r release exchange ||", script)
        self.assertIn(
            "forward)\n    tries=0\n    while ! grep -qx "
            + microvm_tests.HOST_LOOPBACK_TCP_REQUEST.decode().strip()
            + " /tmp/nvx-platform-network-inbound",
            script,
        )
        self.assertLess(
            script.index("forward)\n    tries=0"), script.index('kill "$listener"')
        )
        for marker in (
            microvm_tests.PLATFORM_NETWORK_LISTENING_MARKER,
            microvm_tests.PLATFORM_NETWORK_CHECKED,
        ):
            self.assertIn(marker.decode(), script)
        self.assertIn(
            'echo "NVX-PLATFORM-NETWORK-IDENTITY mac=$mac ipv4=$ipv4 ipv6=$ipv6"',
            script,
        )
        self.assertIn(
            'echo "'
            + microvm_tests.PLATFORM_NETWORK_PROBE_PREFIX.decode()
            + 'allowed=$allowed other=$other inbound=$inbound"',
            script,
        )
        self.assertIn(
            'echo "' + microvm_tests.PLATFORM_NETWORK_FAILURE_MARKER.decode() + ' $1"',
            script,
        )

    def test_platform_network_clones_reach_what_their_policies_admit(self):
        clones = microvm_tests.platform_network_clones(
            allowed_port=40001, other_port=40002, host_port=40003, guest_port=18080
        )
        self.assertEqual(
            [
                (clone.name, clone.allowed, clone.other, clone.forward)
                for clone in clones
            ],
            [
                ("deny-all", False, False, False),
                ("egress-rules", True, False, False),
                ("forward", True, True, True),
                ("proxy", False, True, False),
            ],
        )
        deny_all, rules, forward, proxy = clones
        # A clone without connectivity keeps the template's own policy.
        self.assertEqual(
            deny_all.policy, microvm_tests.PLATFORM_NETWORK_TEMPLATE_POLICY
        )
        self.assertEqual(
            microvm_tests.PLATFORM_NETWORK_TEMPLATE_POLICY,
            ("--network-egress", "deny", "--host-loopback", "deny"),
        )
        self.assertEqual(
            rules.policy,
            (
                "--network-egress",
                "deny",
                "--network-egress-allow",
                "10.0.0.1/32:tcp:40001",
            ),
        )
        self.assertEqual(
            forward.policy,
            (
                "--network-egress",
                "allow",
                "--host-loopback",
                "allow",
                "--host-loopback-forward",
                "tcp:40003:18080",
                "--network-ingress",
                "allow",
            ),
        )
        self.assertEqual(
            proxy.policy,
            (
                "--network-egress",
                "deny",
                "--host-loopback",
                "deny",
                "--network-proxy",
                "10.0.0.1:40002",
            ),
        )
        self.assertEqual(
            [clone.probe_report() for clone in clones],
            [
                b"NVX-PLATFORM-NETWORK-PROBE allowed=denied other=denied inbound=none",
                b"NVX-PLATFORM-NETWORK-PROBE allowed=reached other=denied inbound=none",
                b"NVX-PLATFORM-NETWORK-PROBE allowed=reached other=reached "
                b"inbound=reached",
                b"NVX-PLATFORM-NETWORK-PROBE allowed=denied other=reached inbound=none",
            ],
        )

    @staticmethod
    def _platform_network_reaches(policy: Sequence[str], port: int) -> bool:
        """Return whether OpenVMM lets a clone under ``policy`` reach a host
        service at ``port`` of the gateway."""

        def value(option: str) -> str | None:
            return policy[policy.index(option) + 1] if option in policy else None

        return (
            value("--network-egress") == "allow"
            or value("--network-egress-allow") == f"10.0.0.1/32:tcp:{port}"
            or value("--network-proxy") == f"10.0.0.1:{port}"
        )

    def _simulate_platform_network_guest(
        self, command: list[str], ports: dict[str, int]
    ) -> list[bytes]:
        """Return the lines of the clone that ``command`` restores, after it
        requests each host service in ``ports`` that its policy admits."""
        policy = command[command.index("--restore-network-policy") + 1 :]
        reached = {
            name: self._platform_network_reaches(policy, port)
            for name, port in ports.items()
        }
        for name, port in ports.items():
            if not reached[name]:
                continue
            with socket.create_connection(("127.0.0.1", port), timeout=5) as client:
                client.sendall(
                    f"GET /{name} HTTP/1.1\r\nHost: 10.0.0.1\r\n\r\n".encode()
                )
                answer = b""
                while chunk := client.recv(4096):
                    answer += chunk
            self.assertTrue(
                answer.endswith(f"\r\n\r\nNVX-PLATFORM-NETWORK-{name}".encode())
            )
        clone = microvm_tests.PlatformNetworkClone(
            "",
            tuple(policy),
            allowed=reached["allowed"],
            other=reached["other"],
            forward="--host-loopback-forward" in policy,
        )
        return [
            microvm_tests.PLATFORM_POST_RESTORE_MARKER,
            microvm_tests.PLATFORM_NETWORK_IDENTITY,
            clone.probe_report(),
            benchmark.RESTORE_MARKER,
        ]

    def _run_platform_network_policy(
        self,
        output_dir: Path,
        *,
        guest: Callable[[list[str], dict[str, int]], list[bytes]] | None = None,
        fingerprints: Sequence[tuple[str, str, str, str | None]] | None = None,
    ) -> dict[str, Any]:
        """Run the scenario with a simulated OpenVMM, whose clones request the
        scenario's real host services as their policies admit, and return its
        calls."""
        captures: list[tuple[list[str], dict[str, Any]]] = []
        restores: list[list[str]] = []
        releases: list[str] = []
        ports: dict[str, int] = {}
        busy: list[bool] = []

        def capture(command: list[str], *_args: object, **kwargs: Any) -> None:
            captures.append((command, kwargs))
            script = kwargs["post_restore_script"]
            if script is not None:
                for name in ("allowed", "other"):
                    match = re.search(rf"\nprobe {name} (\d+)\n", script)
                    assert match is not None
                    ports[name] = int(match[1])

        simulated_guest = guest or self._simulate_platform_network_guest

        class FakeProcess:
            def __init__(self, command: list[str], log_path: Path) -> None:
                restores.append(command)
                self.command = command
                self.log_path = log_path
                self.lines: list[bytes] = []
                self.released = False

            def __enter__(self) -> "FakeProcess":
                return self

            def __exit__(self, *_exception: object) -> None:
                return None

            def wait_for_line(self, marker: bytes, _timeout: float) -> None:
                assert marker == microvm_tests.PLATFORM_NETWORK_LISTENING_MARKER
                self.lines = simulated_guest(self.command, ports)

            def send_line(self, line: str) -> None:
                releases.append(line)
                self.released = True

            def wait(self, _timeout: float) -> openvmm_process.OpenvmmProcessResult:
                assert self.released
                output = b"".join(line + b"\r\n" for line in self.lines)
                self.log_path.write_bytes(output)
                return openvmm_process.OpenvmmProcessResult(0, output)

        def refused(command: list[str], *_args: object, **_kwargs: object) -> None:
            if "--host-loopback-forward" in command:
                port = int(
                    command[command.index("--host-loopback-forward") + 1].split(":")[1]
                )
                with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
                    try:
                        probe.bind(("127.0.0.1", port))
                    except OSError:
                        busy.append(True)
                    else:
                        busy.append(False)

        fingerprint = ("manifest", "state", "memory", None)
        output_dir.mkdir(parents=True, exist_ok=True)
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ) as workload_boot_command,
            patch.object(microvm_tests, "capture_snapshot", side_effect=capture),
            patch.object(microvm_tests, "OpenvmmProcess", FakeProcess),
            patch.object(microvm_tests, "_host_loopback_tcp_exchange") as exchange,
            patch.object(
                microvm_tests,
                "_scratch_snapshot_fingerprint",
                side_effect=fingerprints or itertools.repeat(fingerprint),
            ),
            patch.object(
                microvm_tests, "_expect_process_failure", side_effect=refused
            ) as expect_failure,
            patch.object(microvm_tests, "_expect_boot_failure") as expect_boot_failure,
        ):
            microvm_tests.run_platform_network_policy(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                output_dir=output_dir,
            )
        return {
            "workload_boot_command": workload_boot_command,
            "captures": captures,
            "restores": restores,
            "releases": releases,
            "exchange": exchange,
            "expect_failure": expect_failure,
            "expect_boot_failure": expect_boot_failure,
            "ports": ports,
            "busy": busy,
        }

    def test_platform_network_policy_restores_one_template_with_four_policies(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary) / "logs"
            calls = self._run_platform_network_policy(output_dir)
            logs = sorted(path.name for path in output_dir.iterdir())

        self.assertIn("platform-network-policy", microvm_tests.MICROVM_TEST_SCENARIOS)
        self.assertIn(
            "platform-network-policy", microvm_tests.SANDBOX_CONTROL_SCENARIOS
        )
        # A platform command line carries no caller tokens, and the template
        # has a NIC.
        boot_call = calls["workload_boot_command"].call_args
        self.assertEqual(boot_call.args[5], "")
        self.assertEqual(
            boot_call.kwargs["network"], microvm_tests.PLATFORM_NETWORK_CIDR
        )

        # The template and the plain deny-all snapshot are platform captures
        # with sandbox blocks, and only the template's clones run the checks.
        (template, template_kwargs), (plain, plain_kwargs) = calls["captures"]
        for command in (template, plain):
            self.assertEqual(command[:2], ["openvmm", "boot"])
            self.assertEqual(command[command.index("--snapshot-tier") + 1], "platform")
            self.assertEqual(command.count("--microvm-sandbox-block"), 2)
        policy = template.index("--network-egress")
        self.assertEqual(
            template[policy : policy + 4],
            list(microvm_tests.PLATFORM_NETWORK_TEMPLATE_POLICY),
        )
        self.assertNotIn("--host-loopback", plain)
        self.assertEqual(plain[plain.index("--network-egress") + 1], "deny")
        ports = calls["ports"]
        self.assertEqual(
            template_kwargs["post_restore_script"],
            microvm_tests.platform_network_policy_script(
                allowed_port=ports["allowed"],
                other_port=ports["other"],
                guest_port=microvm_tests.PLATFORM_NETWORK_GUEST_PORT,
            ),
        )
        self.assertIsNone(plain_kwargs["post_restore_script"])
        self.assertEqual(template_kwargs["processors"], 1)

        # Each clone restores the template with its own policy.
        restores = calls["restores"]
        self.assertEqual(len(restores), 4)
        forward_port = None
        for command, name in zip(
            restores, ("deny-all", "egress-rules", "forward", "proxy"), strict=True
        ):
            with self.subTest(clone=name):
                self.assertIn("--restore", command)
                self.assertEqual(
                    command[command.index("--network-profile") + 1], "portable"
                )
                self.assertIn("--restore-absent-scratch", command)
                self.assertEqual(command.count("--microvm-sandbox-block"), 1)
                self.assertRegex(
                    command[command.index("--microvm-sandbox-block") + 1],
                    r"^distro:file:.+,ro$",
                )
                self.assertIn("--restore-network-policy", command)
                if "--host-loopback-forward" in command:
                    forward_port = int(
                        command[command.index("--host-loopback-forward") + 1].split(
                            ":"
                        )[1]
                    )
        self.assertIsNotNone(forward_port)
        calls["exchange"].assert_called_once_with("127.0.0.1", forward_port, 60)
        # Each release tells the guest whether the host exchanged a line with
        # it through a forward, which only the forward clone has.
        self.assertEqual(
            calls["releases"],
            [
                "NVX-PLATFORM-NETWORK-CHECKED none",
                "NVX-PLATFORM-NETWORK-CHECKED none",
                "NVX-PLATFORM-NETWORK-CHECKED forward",
                "NVX-PLATFORM-NETWORK-CHECKED none",
            ],
        )
        self.assertEqual(
            logs,
            sorted(
                f"platform-network-policy-{name}.log"
                for name in ("deny-all", "egress-rules", "forward", "proxy")
            ),
        )

        # OpenVMM refuses the other restores before the guest runs.
        failures = calls["expect_failure"].call_args_list
        self.assertEqual(
            [entry.args[3] for entry in failures],
            [
                *(reason for _, reason in microvm_tests.PLATFORM_NETWORK_REJECTED),
                microvm_tests.PLATFORM_NETWORK_BUSY_FORWARD_REJECTION,
                microvm_tests.PLATFORM_NETWORK_NOT_TEMPLATE_REJECTION,
            ],
        )
        (
            kept_policy,
            kept_host_loopback,
            readdressed,
            foreign_proxy,
            busy_forward,
            plain_restore,
        ) = (entry.args[0] for entry in failures)
        self.assertNotIn("--restore-network-policy", kept_policy)
        self.assertNotIn("--restore-network-policy", kept_host_loopback)
        self.assertEqual(
            kept_host_loopback[kept_host_loopback.index("--host-loopback") + 1],
            "allow",
        )
        self.assertEqual(readdressed[readdressed.index("--net") + 1], "10.1.0.2/24")
        self.assertTrue(
            foreign_proxy[foreign_proxy.index("--network-proxy") + 1].startswith(
                "10.0.0.9:"
            )
        )
        # The busy forward's host port was held while OpenVMM bound it.
        self.assertEqual(calls["busy"], [True])
        for command in (readdressed, foreign_proxy, busy_forward, plain_restore):
            self.assertIn("--restore-network-policy", command)
        snapshot, kind = (
            plain_restore[plain_restore.index("--restore") + 1]
            .removeprefix("path=")
            .split(",kind=")
        )
        self.assertEqual((Path(snapshot).name, kind), ("plain-deny-all", "clone"))
        for entry in failures:
            self.assertEqual(
                entry.kwargs["forbidden_markers"],
                microvm_tests.PLATFORM_NETWORK_GUEST_MARKERS,
            )
        # A refusal must come before the clone's guest prints anything, from
        # its platform repair's report on.
        self.assertEqual(
            microvm_tests.PLATFORM_NETWORK_GUEST_MARKERS,
            (
                microvm_tests.PLATFORM_POST_RESTORE_MARKER,
                microvm_tests.PLATFORM_NETWORK_LISTENING_MARKER,
                benchmark.RESTORE_MARKER,
            ),
        )
        # A cold boot has no captured policy to replace.
        cold_boot = calls["expect_boot_failure"].call_args.args[0]
        self.assertEqual(cold_boot[:2], ["openvmm", "boot"])
        self.assertIn("--restore-network-policy", cold_boot)
        self.assertNotIn("--restore", cold_boot)
        self.assertEqual(calls["expect_boot_failure"].call_args.args[3], b"--restore <")

    def test_platform_network_policy_requires_what_each_policy_admits(self):
        def guest_reporting(
            replace: bytes, by: bytes
        ) -> Callable[[list[str], dict[str, int]], list[bytes]]:
            def guest(command: list[str], ports: dict[str, int]) -> list[bytes]:
                return [
                    line.replace(replace, by)
                    for line in self._simulate_platform_network_guest(command, ports)
                ]

            return guest

        for replace, by, message in (
            # A clone whose NIC changed its identity.
            (
                b"mac=52:54:00:00:00:02",
                b"mac=52:54:00:00:00:03",
                "did not report 'NVX-PLATFORM-NETWORK-IDENTITY",
            ),
            # A clone without its platform repair.
            (b"tier=platform", b"tier=workload-start", "did not report 'NVX-POST"),
            # A clone that the template's deny-all let reach a service.
            (
                b"allowed=denied other=denied",
                b"allowed=reached other=denied",
                "^platform network policy clone deny-all did not report",
            ),
        ):
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(RuntimeError, message):
                    self._run_platform_network_policy(
                        Path(temporary), guest=guest_reporting(replace, by)
                    )

        # The host services must receive exactly the requests that a policy
        # admits, whatever the guest reports.
        def guest_reaching_more(
            command: list[str], ports: dict[str, int]
        ) -> list[bytes]:
            lines = self._simulate_platform_network_guest(command, ports)
            with socket.create_connection(
                ("127.0.0.1", ports["other"]), timeout=5
            ) as client:
                client.sendall(b"GET /other HTTP/1.1\r\n\r\n")
                while client.recv(4096):
                    pass
            return lines

        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError,
                r"^platform network policy clone deny-all: the allowed and other "
                r"host services received \(0, 1\) requests, not \(0, 0\)$",
            ):
                self._run_platform_network_policy(
                    Path(temporary), guest=guest_reaching_more
                )

    def test_platform_network_refusal_rejects_an_expected_error_after_guest_entry(
        self,
    ):
        error = (
            microvm_tests.PLATFORM_NETWORK_BUSY_FORWARD_REJECTION
            + b"failed to launch vm worker"
        )

        def refuse(output: bytes) -> None:
            process = MagicMock()
            process.__enter__.return_value.wait.return_value = (
                openvmm_process.OpenvmmProcessResult(1, output)
            )
            with (
                tempfile.TemporaryDirectory() as temporary,
                patch.object(microvm_tests, "OpenvmmProcess", return_value=process),
            ):
                microvm_tests._expect_process_failure(
                    ["openvmm", "restore"],
                    Path(temporary) / "refused.log",
                    60,
                    microvm_tests.PLATFORM_NETWORK_BUSY_FORWARD_REJECTION,
                    forbidden_markers=microvm_tests.PLATFORM_NETWORK_GUEST_MARKERS,
                )

        # OpenVMM refused the restore before its guest printed anything.
        refuse(error + b"\r\n")
        # The same error after any line of a guest that ran fails the check.
        for marker in microvm_tests.PLATFORM_NETWORK_GUEST_MARKERS:
            with (
                self.subTest(marker=marker),
                self.assertRaisesRegex(
                    RuntimeError, "^invalid restore entered the guest before failing$"
                ),
            ):
                refuse(marker + b"\r\n" + error + b"\r\n")

    def test_platform_network_policy_reports_guest_failures(self):
        def failing_guest(command: list[str], _ports: dict[str, int]) -> list[bytes]:
            log_path = output_dir / "platform-network-policy-deny-all.log"
            log_path.write_bytes(
                b"NVX-PLATFORM-NETWORK-FAIL the TCP server did not listen\r\n"
            )
            raise TimeoutError("line marker was not observed")

        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            with self.assertRaises(RuntimeError) as raised:
                self._run_platform_network_policy(output_dir, guest=failing_guest)
        self.assertEqual(
            str(raised.exception),
            "platform network policy clone deny-all failed: "
            "NVX-PLATFORM-NETWORK-FAIL the TCP server did not listen; see "
            f"{output_dir / 'platform-network-policy-deny-all.log'}",
        )
        self.assertIsInstance(raised.exception.__cause__, TimeoutError)

    def test_platform_network_policy_keeps_the_template_intact(self):
        original = ("manifest", "state", "memory", None)
        changed = ("manifest", "state", "changed", None)
        for fingerprints, message in (
            # The capture, then the first clone.
            ([original, original, changed], "^clone deny-all modified the NIC"),
            # The capture and the four clones, then the refused restores.
            (
                [original] * 6 + [changed],
                "^a refused restore modified the NIC template$",
            ),
        ):
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(RuntimeError, message):
                    self._run_platform_network_policy(
                        Path(temporary), fingerprints=fingerprints
                    )

    def test_untiered_network_policy_script_reports_the_policy_and_serves_the_host(
        self,
    ):
        script = microvm_tests.untiered_network_policy_script(
            allowed_port=40001, other_port=40002, guest_port=50001, timeout=59.5
        )
        self.assertNotRegex(script, r"@[A-Z0-9_]+@")
        # The workload takes the number of the host's exchanges.
        self.assertIn("\nexchanges=$1\n", script)
        # The workload reports the resolver and the announcer that its
        # activation set up, and probes both host services.
        self.assertIn("' /etc/resolv.conf 2>/dev/null) ||\n    resolver=none", script)
        self.assertIn("if busybox pidof nvx-ingress >/dev/null; then", script)
        self.assertIn('wget -T 2 -qO- "http://192.0.2.1:$2/$1"', script)
        self.assertIn("\nprobe allowed 40001\n", script)
        self.assertIn("\nprobe other 40002\n", script)
        self.assertIn(
            'echo "'
            + microvm_tests.UNTIERED_NETWORK_REPORT_PREFIX.decode()
            + 'resolver=$resolver announcer=$announcer allowed=$allowed other=$other"',
            script,
        )
        # The workload's server answers each client that the host exchanges a
        # line with, which it waits for up to the scenario's timeout, or
        # without one, holds its port while the host checks that nothing
        # publishes it.
        ack = microvm_tests.HOST_LOOPBACK_TCP_ACK.decode().removesuffix("\n")
        self.assertIn('while [ "$client" -lt "$exchanges" ]; do', script)
        self.assertIn(
            f"printf '{ack}\\n' |\n                busybox nc -l -p 50001 -w 60 ",
            script,
        )
        self.assertIn("busybox nc -l -p 50001 </dev/null >/dev/null 2>&1 &", script)
        self.assertIn("printf '%04X' 50001", script)
        self.assertIn(
            f"\n    sleep {microvm_tests.UNTIERED_NETWORK_HOLD_SECONDS}\n", script
        )
        # It checks each client's line once its server has served them all.
        request = microvm_tests.HOST_LOOPBACK_TCP_REQUEST.decode().strip()
        listening = microvm_tests.UNTIERED_NETWORK_LISTENING_MARKER.decode()
        self.assertLess(
            script.index(f"echo {listening}"), script.index('wait "$server"')
        )
        self.assertLess(
            script.index('wait "$server"'),
            script.index(f'grep -qx {request} "$inbound/$client"'),
        )
        self.assertTrue(
            script.endswith(
                'echo "'
                + microvm_tests.UNTIERED_NETWORK_INBOUND_PREFIX.decode()
                + '$exchanges"\n'
            )
        )
        self.assertIn(
            'echo "' + microvm_tests.UNTIERED_NETWORK_FAILURE_MARKER.decode() + ' $1"',
            script,
        )

    def test_untiered_network_policy_script_fits_one_argument_of_an_exec_request(
        self,
    ):
        # A restore sends its workload as an exec request, whose arguments
        # hold at most 4096 bytes each, so the longest script that the
        # scenario renders must fit one.
        script = microvm_tests.untiered_network_policy_script(
            allowed_port=65535, other_port=65535, guest_port=65535, timeout=3600
        )
        self.assertLessEqual(len(script.encode()), 4096)

    def test_untiered_network_restores_name_what_their_policies_give_the_guest(self):
        restores = microvm_tests.untiered_network_restores(
            allowed_port=40001, host_port=40003, guest_port=50001
        )
        self.assertEqual(
            [
                (
                    restore.name,
                    restore.dns_server,
                    restore.announces,
                    restore.allowed,
                    restore.other,
                    restore.forward,
                    restore.publication,
                    restore.exchanges,
                    restore.one_off,
                )
                for restore in restores
            ],
            [
                ("deny-all", None, False, False, False, False, None, 0, False),
                ("egress-dns", "192.0.2.1", False, True, False, False, None, 0, True),
                (
                    "host-loopback",
                    "fd00::c000:201",
                    True,
                    False,
                    False,
                    True,
                    "host-loopback",
                    2,
                    True,
                ),
                (
                    "private-ingress",
                    "192.0.2.1",
                    True,
                    True,
                    True,
                    False,
                    "private-networks",
                    1,
                    False,
                ),
            ],
        )
        deny_all, egress_dns, host_loopback, private_ingress = restores
        # A restore without connectivity keeps the template's own policy.
        self.assertEqual(
            deny_all.policy, microvm_tests.PLATFORM_NETWORK_TEMPLATE_POLICY
        )
        self.assertEqual(
            egress_dns.policy,
            (
                "--network-egress",
                "deny",
                "--network-egress-allow",
                "192.0.2.1/32:udp:53",
                "--network-egress-allow",
                "192.0.2.1/32:tcp:40001",
            ),
        )
        self.assertEqual(
            host_loopback.policy,
            (
                "--network-egress",
                "deny",
                "--network-egress-allow",
                "fd00::c000:201/128:udp:53",
                "--host-loopback",
                "allow",
                "--host-loopback-forward",
                "tcp:40003:50001",
            ),
        )
        self.assertEqual(
            private_ingress.policy,
            (
                "--network-egress",
                "allow",
                "--network-ingress",
                "allow",
                "--host-loopback",
                "allow",
            ),
        )
        # Each restore's expectations are what OpenVMM gives its policy.
        for restore in restores:
            with self.subTest(restore=restore.name):
                self.assertEqual(
                    self._untiered_network_settings(restore.policy, 40001),
                    (
                        restore.dns_server,
                        restore.announces,
                        restore.allowed,
                        restore.other,
                    ),
                )

    def test_untiered_network_reports_hold_what_each_policy_gives_the_guest(self):
        restores = {
            restore.name: restore
            for restore in microvm_tests.untiered_network_restores(
                allowed_port=40001, host_port=40003, guest_port=50001
            )
        }

        def line(fields: str) -> bytes:
            return (
                microvm_tests.UNTIERED_NETWORK_REPORT_PREFIX + fields.encode() + b"\r\n"
            )

        report = microvm_tests._untiered_network_report(
            b"NVX-POST-RESTORE-OK: tier=legacy\r\n"
            + line("resolver=192.0.2.1 announcer=none allowed=reached other=denied"),
            "restore egress-dns",
        )
        self.assertEqual(
            report,
            {
                "resolver": "192.0.2.1",
                "announcer": "none",
                "allowed": "reached",
                "other": "denied",
            },
        )
        microvm_tests._check_untiered_network_report(
            restores["egress-dns"], report, "restore egress-dns"
        )
        # Without a DNS server, the resolver keeps the image's own, which may
        # name a local resolver but never a gateway.
        for resolver in ("none", "127.0.0.53"):
            microvm_tests._check_untiered_network_report(
                restores["deny-all"],
                {
                    "resolver": resolver,
                    "announcer": "none",
                    "allowed": "denied",
                    "other": "denied",
                },
                "restore deny-all",
            )

        def fields(
            resolver: str, announcer: str, allowed: str, other: str
        ) -> dict[str, str]:
            return {
                "resolver": resolver,
                "announcer": announcer,
                "allowed": allowed,
                "other": other,
            }

        for name, report, message in (
            (
                "egress-dns",
                fields("none", "none", "reached", "denied"),
                r"names none, not 192\.0\.2\.1$",
            ),
            (
                "egress-dns",
                fields("192.0.2.1,127.0.0.53", "none", "reached", "denied"),
                r"names 192\.0\.2\.1,127\.0\.0\.53, not 192\.0\.2\.1$",
            ),
            (
                "deny-all",
                fields("192.0.2.1", "none", "denied", "denied"),
                "although the policy names no DNS server$",
            ),
            (
                "deny-all",
                fields("127.0.0.53,fd00::c000:201", "none", "denied", "denied"),
                "although the policy names no DNS server$",
            ),
            (
                "host-loopback",
                fields("fd00::c000:201", "none", "denied", "denied"),
                "reported announcer=none$",
            ),
            (
                "egress-dns",
                fields("192.0.2.1", "running", "reached", "denied"),
                "reported announcer=running$",
            ),
            (
                "private-ingress",
                fields("192.0.2.1", "running", "reached", "denied"),
                "reported other=denied$",
            ),
        ):
            with (
                self.subTest(name=name, report=report),
                self.assertRaisesRegex(RuntimeError, f"^restore {name}: .*{message}"),
            ):
                microvm_tests._check_untiered_network_report(
                    restores[name], report, f"restore {name}"
                )

        valid = line("resolver=none announcer=none allowed=denied other=denied")
        for output, message in (
            (b"", "printed 0 network reports, not 1$"),
            (valid + valid, "printed 2 network reports, not 1$"),
            (line("resolver=none announcer=none allowed=denied"), "malformed report"),
            (
                line("resolver=none announcer=none allowed=denied other=a other=b"),
                "malformed report",
            ),
            (
                line("resolver announcer=none allowed=denied other=denied"),
                "malformed report",
            ),
        ):
            with (
                self.subTest(output=output),
                self.assertRaisesRegex(RuntimeError, f"^restore deny-all .*{message}"),
            ):
                microvm_tests._untiered_network_report(output, "restore deny-all")

    @staticmethod
    def _untiered_network_settings(
        policy: Sequence[str], allowed_port: int
    ) -> tuple[str | None, bool, bool, bool]:
        """Return what OpenVMM gives the guest of a restore under ``policy``:
        the DNS server, as its gateway_dns_server derives it, whether the guest
        announces its listeners, and whether the guest reaches the host service
        at ``allowed_port`` of the gateway and the other host service."""

        def values(option: str) -> list[str]:
            return [
                policy[index + 1]
                for index, value in enumerate(policy)
                if value == option
            ]

        allow_all = values("--network-egress") == ["allow"]
        rules = values("--network-egress-allow")
        if allow_all or "192.0.2.1/32:udp:53" in rules:
            dns_server: str | None = "192.0.2.1"
        elif "fd00::c000:201/128:udp:53" in rules:
            dns_server = "fd00::c000:201"
        else:
            dns_server = None
        announces = values("--network-ingress") == ["allow"] or values(
            "--host-loopback"
        ) == ["allow"]
        allowed = allow_all or f"192.0.2.1/32:tcp:{allowed_port}" in rules
        return dns_server, announces, allowed, allow_all

    def _simulate_untiered_network_guest(
        self, command: list[str], ports: dict[str, int]
    ) -> list[bytes]:
        """Return the lines that the workload of the restore that ``command``
        runs prints before it listens, after it requests each host service in
        ``ports`` that its policy, the network options between
        `--network-profile portable` and its `--entrypoint`, admits."""
        policy = command[
            command.index("--network-profile") + 2 : command.index("--entrypoint")
        ]
        dns_server, announces, allowed, other = self._untiered_network_settings(
            policy, ports["allowed"]
        )
        for name, reached in (("allowed", allowed), ("other", other)):
            if not reached:
                continue
            with socket.create_connection(
                ("127.0.0.1", ports[name]), timeout=5
            ) as client:
                client.sendall(
                    f"GET /{name} HTTP/1.1\r\nHost: 192.0.2.1\r\n\r\n".encode()
                )
                answer = b""
                while chunk := client.recv(4096):
                    answer += chunk
            self.assertTrue(
                answer.endswith(f"\r\n\r\nNVX-PLATFORM-NETWORK-{name}".encode())
            )
        return [
            microvm_tests.UNTIERED_NETWORK_REPORT_PREFIX
            + (
                f"resolver={dns_server or 'none'} "
                f"announcer={'running' if announces else 'none'} "
                f"allowed={'reached' if allowed else 'denied'} "
                f"other={'reached' if other else 'denied'}"
            ).encode()
        ]

    def _run_untiered_network_policy(
        self,
        root: Path,
        *,
        guest: Callable[[list[str], dict[str, int]], list[bytes]] | None = None,
        cli: Callable[[tuple[str, ...]], subprocess.CompletedProcess[bytes] | None]
        | None = None,
        fingerprints: Sequence[tuple[str, str, str]] | None = None,
        processes: Sequence[tuple[int, ...]] | None = None,
        host_addresses: Sequence[str] = ("192.0.2.10",),
        accepts_tcp: bool = False,
        exchange: Callable[[str, int, float], None] | None = None,
        hold: Callable[..., None] | None = None,
        record: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Run the scenario in ``root``, with a simulated nvx, whose
        restores' workloads request the scenario's real host services as their
        policies admit, and which ``cli`` may answer first, on a host whose
        OpenVMM processes are ``processes``, whose addresses other than
        loopback are ``host_addresses``, through which a TCP connection
        completes if ``accepts_tcp``, with ``exchange`` standing for each
        exchange with the workload's server, and ``hold`` for the check that
        the host checked a port within the guest's hold of it, which passes
        unless given; return its calls, which ``record`` also receives, even
        when the scenario fails.

        The scenario's sandboxes and logs go to ``root``'s `fixture` and
        `logs`."""
        calls: list[tuple[str, ...]] = []
        restores: list[list[str]] = []
        awaited: list[tuple[str, bytes]] = []
        ports: dict[str, int] = {}
        fixture = root / "fixture"
        output_dir = root / "logs"
        simulated_guest = guest or self._simulate_untiered_network_guest

        def run_cli(
            arguments: Sequence[str], *, timeout: float
        ) -> subprocess.CompletedProcess[bytes]:
            del timeout
            call = tuple(arguments)
            calls.append(call)
            if cli is not None and (result := cli(call)) is not None:
                return result
            if call[:2] == ("snapshot", "capture"):
                return subprocess.CompletedProcess(call, 0, b"Snapshot captured\n", b"")
            if call[:2] == ("sandbox", "deprovision"):
                shutil.rmtree(call[call.index("--state-dir") + 1])
            if call[0] == "sandbox":
                return subprocess.CompletedProcess(call, 0, b"", b"")
            refusal = next(
                message
                for name, _, _, message in microvm_tests.UNTIERED_NETWORK_REJECTED
                if os.fspath(fixture / name) in call
            )
            return subprocess.CompletedProcess(
                call, 1, b"", f"error[unsupported]: {refusal}\n".encode()
            )

        class FakeProcess:
            def __init__(self, command: list[str], log_path: Path) -> None:
                restores.append(command)
                script = command[command.index("--arg=-c") + 1].removeprefix("--arg=")
                for name in ("allowed", "other"):
                    match = re.search(rf"\nprobe {name} (\d+)\n", script)
                    assert match is not None
                    ports[name] = int(match[1])
                match = re.search(r"nc -l -p (\d+) ", script)
                assert match is not None
                ports["guest"] = int(match[1])
                self.command = command
                self.log_path = log_path
                self.lines: list[bytes] = []

            def __enter__(self) -> "FakeProcess":
                return self

            def __exit__(self, *_exception: object) -> None:
                return None

            def wait_for_line(self, marker: bytes, _timeout: float) -> None:
                state = Path(self.command[self.command.index("--state-dir") + 1])
                awaited.append((state.name, marker))
                if marker != microvm_tests.UNTIERED_NETWORK_LISTENING_MARKER:
                    # Without a client, the guest holds its port until it
                    # reports that it received no line.
                    assert self.lines, marker
                    assert (
                        marker == microvm_tests.UNTIERED_NETWORK_INBOUND_PREFIX + b"0"
                    )
                    return
                # The restore provisions its sandbox in its state directory.
                state.mkdir()
                self.lines = [*simulated_guest(self.command, ports), marker]

            def wait(self, _timeout: float) -> openvmm_process.OpenvmmProcessResult:
                exchanges = self.command[-1].removeprefix("--arg=").encode()
                lines = [
                    *self.lines,
                    microvm_tests.UNTIERED_NETWORK_INBOUND_PREFIX + exchanges,
                ]
                output = b"".join(line + b"\r\n" for line in lines)
                self.log_path.write_bytes(output)
                # `run --restore-snapshot` removes its sandbox once its workload
                # has exited.
                if "--restore-snapshot" in self.command:
                    shutil.rmtree(self.command[self.command.index("--state-dir") + 1])
                return openvmm_process.OpenvmmProcessResult(0, output)

        fingerprint = ("manifest", "state", "memory")
        root.mkdir(parents=True, exist_ok=True)
        observed: dict[str, Any] = {} if record is None else record
        observed.update(
            calls=calls,
            restores=restores,
            awaited=awaited,
            ports=ports,
            fixture=fixture,
            output_dir=output_dir,
        )
        with (
            patch.object(
                microvm_tests,
                "load_workload_artifacts",
                return_value=managed_exec_tests.WorkloadArtifacts(
                    Path("distro.erofs"),
                    "11111111-1111-1111-1111-111111111111",
                    Path("scratch.ext4"),
                ),
            ),
            patch.object(microvm_tests.tempfile, "mkdtemp", return_value=str(fixture)),
            patch.object(nvx_cli, "require_binary", return_value=_FAKE_NVX),
            patch.object(microvm_tests, "_untiered_network_cli", side_effect=run_cli),
            patch.object(microvm_tests, "OpenvmmProcess", FakeProcess),
            patch.object(
                microvm_tests, "_host_loopback_tcp_exchange", side_effect=exchange
            ) as exchange_mock,
            patch.object(microvm_tests, "_wait_until") as wait_until,
            patch.object(
                microvm_tests, "_holds_loopback", return_value=False
            ) as holds_loopback,
            patch.object(
                microvm_tests, "_host_ipv4_addresses", return_value=list(host_addresses)
            ),
            patch.object(
                microvm_tests, "_accepts_tcp", return_value=accepts_tcp
            ) as accepts_tcp_mock,
            patch.object(
                microvm_tests, "_check_untiered_network_hold", side_effect=hold
            ) as hold_check,
            patch.object(
                microvm_tests,
                "_snapshot_fingerprint",
                side_effect=fingerprints or itertools.repeat(fingerprint),
            ) as snapshot_fingerprint,
            patch.object(
                microvm_tests,
                "openvmm_processes",
                side_effect=itertools.chain(processes or (), itertools.repeat(())),
            ),
            patch.object(microvm_tests, "terminate_process") as terminate,
        ):
            observed.update(
                exchange=exchange_mock,
                wait_until=wait_until,
                holds_loopback=holds_loopback,
                accepts_tcp=accepts_tcp_mock,
                hold_check=hold_check,
                snapshot_fingerprint=snapshot_fingerprint,
                terminate=terminate,
            )
            fixture.mkdir()
            microvm_tests.run_untiered_network_policy(
                "kvm", timeout=60, output_dir=output_dir
            )
        return observed

    def test_untiered_network_policy_restores_one_named_template_with_four_policies(
        self,
    ):
        with tempfile.TemporaryDirectory() as temporary:
            calls = self._run_untiered_network_policy(Path(temporary))
            logs = sorted(path.name for path in calls["output_dir"].iterdir())
            fixture_removed = not calls["fixture"].exists()

        # A public scenario, which reads the Ubuntu layer, and which CI runs in
        # its guest and sandbox jobs.
        self.assertIn("untiered-network-policy", microvm_tests.MICROVM_TEST_SCENARIOS)
        self.assertIn("untiered-network-policy", microvm_tests.PUBLIC_SANDBOX_SCENARIOS)
        self.assertIn(
            "untiered-network-policy", microvm_tests.SANDBOX_CONTROL_SCENARIOS
        )
        self.assertNotIn("untiered-network-policy", microvm_tests.default_suite())
        fixture: Path = calls["fixture"]
        store = os.fspath(fixture / "store")

        # The template is a named snapshot of a VM whose NIC the capture gives
        # the complete deny-all policy.
        capture, *rest = calls["calls"]
        self.assertEqual(
            capture,
            (
                "snapshot",
                "capture",
                microvm_tests.UNTIERED_NETWORK_SNAPSHOT,
                "--store-dir",
                store,
                "--hypervisor",
                "kvm",
                "--net",
                microvm_tests.UNTIERED_NETWORK_CIDR,
                "--timeout",
                "60",
            ),
        )
        template = (
            fixture
            / "store"
            / "snapshots"
            / microvm_tests.UNTIERED_NETWORK_SNAPSHOT.encode().hex()
            / "openvmm"
        )
        self.assertEqual(
            {entry.args for entry in calls["snapshot_fingerprint"].call_args_list},
            {(template,)},
        )

        def sandbox(state: str) -> list[str]:
            return [
                "--store-dir",
                store,
                "--state-dir",
                os.fspath(fixture / state),
                "--hypervisor",
                "kvm",
                "--layer",
                "distro,distro.erofs,11111111-1111-1111-1111-111111111111",
                "--upper",
                "ram",
                "--timeout",
                "60",
            ]

        # Each restore installs its own policy on the template's NIC, without
        # naming its address, through `snapshot restore` or a one-off `run`,
        # and runs the scenario's checks as its workload.
        ports = calls["ports"]
        script = microvm_tests.untiered_network_policy_script(
            allowed_port=ports["allowed"],
            other_port=ports["other"],
            guest_port=ports["guest"],
            timeout=60,
        )
        restores = microvm_tests.untiered_network_restores(
            allowed_port=ports["allowed"],
            host_port=0,
            guest_port=ports["guest"],
        )
        forward_port = None
        for command, restore in zip(calls["restores"], restores, strict=True):
            with self.subTest(restore=restore.name):
                head = (
                    ["run", "--restore-snapshot"]
                    if restore.one_off
                    else ["snapshot", "restore"]
                )
                self.assertEqual(
                    command[:3],
                    [os.fspath(_FAKE_NVX), "--root", os.fspath(nvx_cli.ROOT)],
                )
                policy = command[
                    command.index("--network-profile") + 2 : command.index(
                        "--entrypoint"
                    )
                ]
                if "--host-loopback-forward" in policy:
                    forward = policy[policy.index("--host-loopback-forward") + 1]
                    forward_port = int(forward.split(":")[1])
                    self.assertEqual(forward, f"tcp:{forward_port}:{ports['guest']}")
                else:
                    self.assertEqual(tuple(policy), restore.policy)
                self.assertEqual(
                    command[3:],
                    [
                        *head,
                        microvm_tests.UNTIERED_NETWORK_SNAPSHOT,
                        *sandbox(restore.name),
                        "--network-profile",
                        "portable",
                        *policy,
                        "--entrypoint",
                        "/bin/sh",
                        "--arg=-c",
                        f"--arg={script}",
                        "--arg=untiered-network-policy",
                        f"--arg={restore.exchanges}",
                    ],
                )
                self.assertNotIn("--net", command)
        self.assertIsNotNone(forward_port)
        self.assertNotEqual(forward_port, ports["guest"])
        # The scenario stops and deprovisions the sandboxes of `snapshot
        # restore`, which run on once their workloads have exited, and then
        # the CLI refuses a restore without the profile of a policy, and one
        # that names an address for the NIC, before either provisions anything.
        self.assertEqual(
            rest,
            [
                *(
                    (
                        "sandbox",
                        operation,
                        "--state-dir",
                        os.fspath(fixture / name),
                        "--timeout",
                        "60",
                    )
                    for name in ("deny-all", "private-ingress")
                    for operation in ("stop", "deprovision")
                ),
                (
                    "snapshot",
                    "restore",
                    microvm_tests.UNTIERED_NETWORK_SNAPSHOT,
                    *sandbox("without-profile"),
                    "--entrypoint",
                    "/bin/true",
                ),
                (
                    "run",
                    "--restore-snapshot",
                    microvm_tests.UNTIERED_NETWORK_SNAPSHOT,
                    *sandbox("readdressed"),
                    "--net",
                    microvm_tests.UNTIERED_NETWORK_CIDR,
                    "--network-profile",
                    "portable",
                    "--entrypoint",
                    "/bin/true",
                ),
            ],
        )
        # The host reaches the workload's server through the forward and the
        # port that a policy publishes, on host loopback alone, which no other
        # host address reaches, or through another host address for
        # private-network ingress, and finds it on no host loopback port when
        # the policy publishes nothing.
        self.assertEqual(
            [entry.args for entry in calls["exchange"].call_args_list],
            [
                ("127.0.0.1", forward_port, 60),
                ("127.0.0.1", ports["guest"], 60),
                ("192.0.2.10", ports["guest"], 60),
            ],
        )
        self.assertEqual(
            [entry.args for entry in calls["accepts_tcp"].call_args_list],
            [("192.0.2.10", ports["guest"])],
        )
        self.assertEqual(calls["wait_until"].call_count, 2)
        self.assertEqual(
            [entry.args for entry in calls["holds_loopback"].call_args_list],
            [(socket.AF_INET, socket.SOCK_STREAM, ports["guest"])] * 2,
        )
        # Without a client, the host waits for the end of the guest's hold of
        # its port, and checks that its check of the port fell within it.
        listening = microvm_tests.UNTIERED_NETWORK_LISTENING_MARKER
        held = microvm_tests.UNTIERED_NETWORK_INBOUND_PREFIX + b"0"
        self.assertEqual(
            calls["awaited"],
            [
                ("deny-all", listening),
                ("deny-all", held),
                ("egress-dns", listening),
                ("egress-dns", held),
                ("host-loopback", listening),
                ("private-ingress", listening),
            ],
        )
        self.assertEqual(
            [
                (entry.args, sorted(entry.kwargs))
                for entry in calls["hold_check"].call_args_list
            ],
            [((ports["guest"],), ["checked", "held", "listening"])] * 2,
        )
        for entry in calls["hold_check"].call_args_list:
            times = entry.kwargs
            self.assertLessEqual(times["listening"], times["checked"])
            self.assertLessEqual(times["checked"], times["held"])
        names = ("deny-all", "egress-dns", "host-loopback", "private-ingress")
        self.assertEqual(
            logs,
            sorted(
                [
                    "untiered-network-policy-capture.log",
                    *(f"untiered-network-policy-{name}.log" for name in names),
                    *(
                        f"untiered-network-policy-{name}-{operation}.log"
                        for name in ("deny-all", "private-ingress")
                        for operation in ("stop", "deprovision")
                    ),
                    *(
                        f"untiered-network-policy-rejected-{name}.log"
                        for name, *_ in microvm_tests.UNTIERED_NETWORK_REJECTED
                    ),
                ]
            ),
        )
        calls["terminate"].assert_not_called()
        self.assertTrue(fixture_removed)

    def test_untiered_network_policy_requires_what_each_policy_gives_the_guest(self):
        def guest_reporting(
            replace: bytes, by: bytes
        ) -> Callable[[list[str], dict[str, int]], list[bytes]]:
            def guest(command: list[str], ports: dict[str, int]) -> list[bytes]:
                return [
                    line.replace(replace, by)
                    for line in self._simulate_untiered_network_guest(command, ports)
                ]

            return guest

        for guest, message in (
            # A guest whose activation did not name the policy's DNS server.
            (
                guest_reporting(b"resolver=192.0.2.1", b"resolver=none"),
                r"^untiered network policy restore egress-dns: the guest's "
                r"resolver names none, not 192\.0\.2\.1$",
            ),
            # A guest whose activation started no announcer.
            (
                guest_reporting(b"announcer=running", b"announcer=none"),
                "^untiered network policy restore host-loopback: the guest "
                "reported announcer=none$",
            ),
        ):
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(RuntimeError, message):
                    self._run_untiered_network_policy(Path(temporary), guest=guest)

        # The host services must receive exactly the requests that a policy
        # admits, whatever the guest reports.
        def guest_reaching_more(
            command: list[str], ports: dict[str, int]
        ) -> list[bytes]:
            lines = self._simulate_untiered_network_guest(command, ports)
            with socket.create_connection(
                ("127.0.0.1", ports["other"]), timeout=5
            ) as client:
                client.sendall(b"GET /other HTTP/1.1\r\n\r\n")
                while client.recv(4096):
                    pass
            return lines

        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError,
                r"^untiered network policy restore deny-all: the allowed and "
                r"other host services received \(0, 1\) requests, not \(0, 0\)$",
            ):
                self._run_untiered_network_policy(
                    Path(temporary), guest=guest_reaching_more
                )

    def test_untiered_network_policy_reports_guest_failures(self):
        def failing_guest(_command: list[str], _ports: dict[str, int]) -> list[bytes]:
            log_path = root / "logs" / "untiered-network-policy-deny-all.log"
            log_path.write_bytes(
                b"NVX-UNTIERED-NETWORK-FAIL the TCP server did not listen\r\n"
            )
            raise TimeoutError("line marker was not observed")

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            with self.assertRaises(RuntimeError) as raised:
                self._run_untiered_network_policy(root, guest=failing_guest)
            log_path = root / "logs" / "untiered-network-policy-deny-all.log"
        self.assertEqual(
            str(raised.exception),
            "untiered network policy restore deny-all failed: "
            "NVX-UNTIERED-NETWORK-FAIL the TCP server did not listen (line marker "
            f"was not observed); see {log_path}",
        )
        self.assertIsInstance(raised.exception.__cause__, TimeoutError)

    def test_untiered_network_policy_stops_and_removes_what_a_failure_leaves(self):
        def failing_guest(command: list[str], _ports: dict[str, int]) -> list[bytes]:
            state = Path(command[command.index("--state-dir") + 1])
            (state / "openvmm.log").write_bytes(b"the VM's log\n")
            raise TimeoutError("line marker was not observed")

        # The sandbox that the failed restore provisioned is stopped, the
        # OpenVMM process that names the fixture ends, then the sandbox's VM
        # log is kept and the sandbox is deprovisioned, and the fixture goes.
        record: dict[str, Any] = {}
        killed_before_deprovision: list[bool] = []

        def deprovision(
            arguments: tuple[str, ...],
        ) -> subprocess.CompletedProcess[bytes] | None:
            if arguments[:2] == ("sandbox", "deprovision"):
                killed_before_deprovision.append(record["terminate"].called)
            return None

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            with self.assertRaisesRegex(
                RuntimeError,
                r"^untiered network policy restore deny-all failed \(line marker "
                r"was not observed\); see ",
            ) as raised:
                self._run_untiered_network_policy(
                    root,
                    guest=failing_guest,
                    cli=deprovision,
                    processes=[(), (4242,)],
                    record=record,
                )
            fixture_exists = (root / "fixture").exists()
            vm_log = (
                root / "logs" / "untiered-network-policy-deny-all-openvmm.log"
            ).read_bytes()
        self.assertNotIn("cleanup", str(raised.exception))
        state = os.fspath(root / "fixture" / "deny-all")
        self.assertEqual(
            record["calls"][1:],
            [
                ("sandbox", operation, "--state-dir", state, "--timeout", "60")
                for operation in ("stop", "deprovision")
            ],
        )
        record["terminate"].assert_called_once_with(4242)
        self.assertEqual(killed_before_deprovision, [True])
        self.assertEqual(vm_log, b"the VM's log\n")
        self.assertFalse(fixture_exists)

        # A sandbox that its deprovision cannot remove keeps the fixture,
        # which the error names.
        def refusing_deprovision(
            arguments: tuple[str, ...],
        ) -> subprocess.CompletedProcess[bytes] | None:
            if arguments[:2] != ("sandbox", "deprovision"):
                return None
            return subprocess.CompletedProcess(
                arguments, 1, b"", b"error[sandbox-running]: still running\n"
            )

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            with self.assertRaisesRegex(
                RuntimeError,
                r"^untiered network policy restore deny-all failed \(.*\); see .*; "
                "cleanup: .*cannot deprovision .*still running.*fixture preserved "
                "for recovery",
            ):
                self._run_untiered_network_policy(
                    root, guest=failing_guest, cli=refusing_deprovision
                )
            self.assertTrue((root / "fixture" / "deny-all").is_dir())

    def test_untiered_network_policy_checks_where_ingress_publishes_the_guest_port(
        self,
    ):
        def loopback_only(address: str, port: int, _timeout: float) -> None:
            # A listener on host loopback alone, which the wildcard bind probe
            # cannot tell from one on every host address.
            if address != "127.0.0.1":
                raise TimeoutError(f"{address}:{port} did not answer")

        cases: tuple[tuple[dict[str, Any], str, str], ...] = (
            # Private-network ingress that published the guest's port on host
            # loopback alone.
            (
                {"exchange": loopback_only},
                "private-ingress",
                r"^192\.0\.2\.10:\d+ did not answer$",
            ),
            # Host-loopback access that published the guest's port on another
            # host address too.
            (
                {"accepts_tcp": True},
                "host-loopback",
                r"^host-loopback access published guest port \d+ on 192\.0\.2\.10$",
            ),
            # A host without an address through which to reach the port that
            # private-network ingress publishes.
            (
                {"host_addresses": ()},
                "private-ingress",
                "^the host has no known IPv4 address other than loopback, ",
            ),
        )
        for options, restore, cause in cases:
            with (
                self.subTest(restore=restore, cause=cause),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError,
                    rf"^untiered network policy restore {restore} failed \(.+\); see ",
                ) as raised:
                    self._run_untiered_network_policy(Path(temporary), **options)
                self.assertRegex(str(raised.exception.__cause__), cause)

    def test_untiered_network_exchanges_check_first_that_nothing_publishes_the_port(
        self,
    ):
        deny_all, _, host_loopback, _ = microvm_tests.untiered_network_restores(
            allowed_port=40001, host_port=40003, guest_port=50001
        )

        def exchanges(restore: microvm_tests.UntieredNetworkRestore) -> int:
            return microvm_tests._untiered_network_exchanges(
                restore, host_port=40003, guest_port=50001, timeout=60
            )

        with patch.object(microvm_tests, "_holds_loopback", return_value=False):
            self.assertEqual(exchanges(deny_all), 0)
        with patch.object(microvm_tests, "_holds_loopback", return_value=True):
            with self.assertRaisesRegex(
                RuntimeError, "^guest port 50001 was published without ingress$"
            ):
                exchanges(deny_all)
        # A guest that the host reaches serves until the host's exchanges.
        with (
            patch.object(microvm_tests, "_host_loopback_tcp_exchange") as exchange,
            patch.object(microvm_tests, "_wait_until"),
            patch.object(microvm_tests, "_host_ipv4_addresses", return_value=[]),
        ):
            self.assertEqual(exchanges(host_loopback), 2)
        self.assertEqual(exchange.call_count, 2)

    def test_untiered_network_hold_must_cover_the_hosts_check(self):
        hold = microvm_tests.UNTIERED_NETWORK_HOLD_SECONDS
        third = hold / 3
        # The host checked at once, and saw the hold end most of it later.
        microvm_tests._check_untiered_network_hold(
            50001, listening=10.0, checked=10.1, held=10.0 + hold
        )
        for times, message in (
            # The host checked a third of the hold after it saw the guest
            # listen, which it may have seen late too.
            (
                {"listening": 10.0, "checked": 10.1 + third, "held": 10.0 + 2 * hold},
                f"the host checked guest port 50001 {third + 0.1:.1f}s after it "
                "saw the guest listen, too late",
            ),
            # Both markers reached the host at once, as a late listening
            # marker does, so the hold may have ended before the check.
            (
                {"listening": 10.0, "checked": 10.1, "held": 10.2},
                "the host saw the guest's hold of port 50001 end 0.1s after its "
                "check, too soon",
            ),
        ):
            with (
                self.subTest(message=message),
                self.assertRaisesRegex(RuntimeError, f"^{re.escape(message)}"),
            ):
                microvm_tests._check_untiered_network_hold(50001, **times)

    def test_untiered_network_policy_fails_on_markers_that_reach_the_host_late(self):
        # The simulated guest's markers reach the host at once, so the host
        # cannot tell that its check fell within the guest's hold.
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError,
                r"^untiered network policy restore deny-all failed \(the host saw "
                r"the guest's hold of port \d+ end \d+\.\ds after its check, too soon ",
            ):
                self._run_untiered_network_policy(
                    Path(temporary), hold=microvm_tests._check_untiered_network_hold
                )

    def test_untiered_network_policy_keeps_the_template_intact(self):
        original = ("manifest", "state", "memory")
        changed = ("manifest", "state", "changed")
        for fingerprints, message in (
            # The capture, then the first restore.
            ([original, original, changed], "^restore deny-all modified the NIC"),
            # The capture and the four restores, then the refused restores.
            (
                [original] * 6 + [changed],
                "^a refused restore modified the NIC template$",
            ),
        ):
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(RuntimeError, message):
                    self._run_untiered_network_policy(
                        Path(temporary), fingerprints=fingerprints
                    )

    def test_untiered_network_policy_leaves_no_openvmm_process_or_sandbox(self):
        # An OpenVMM process that outlives a restore.
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError, r"^OpenVMM processes \[4242\] outlived restore egress-dns"
            ):
                self._run_untiered_network_policy(
                    Path(temporary), processes=[(), (), (4242,), ()]
                )

        # A sandbox that a deprovision reports removed, and keeps.
        def keeping_deprovision(
            arguments: tuple[str, ...],
        ) -> subprocess.CompletedProcess[bytes] | None:
            if arguments[:2] != ("sandbox", "deprovision"):
                return None
            return subprocess.CompletedProcess(arguments, 0, b"", b"")

        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError, "^restore deny-all left its sandbox .*deny-all"
            ):
                self._run_untiered_network_policy(
                    Path(temporary), cli=keeping_deprovision
                )

    def test_untiered_network_policy_requires_the_clis_refusals(self):
        # A restore without the profile of a policy that the CLI provisions.
        def provisioning(
            arguments: tuple[str, ...],
        ) -> subprocess.CompletedProcess[bytes] | None:
            if arguments[:2] != ("snapshot", "restore"):
                return None
            return subprocess.CompletedProcess(arguments, 0, b"", b"")

        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError,
                "^the CLI did not refuse restore without-profile with "
                "'needs --network-profile': status 0; see ",
            ):
                self._run_untiered_network_policy(Path(temporary), cli=provisioning)

    def test_runner_dispatches_public_untiered_network_policy(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "mshv",
                    "--scenario",
                    "untiered-network-policy",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_untiered_network_policy") as run,
                redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            run.assert_called_once_with(
                "mshv", timeout=args.timeout, output_dir=output_dir
            )


if __name__ == "__main__":
    unittest.main()
