#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import json
import re
import socket
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Callable
from pathlib import Path
from typing import Any, cast
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).parent))
import nvx  # noqa: E402
from microvm_testing import (  # noqa: E402
    FAKE_NVX as _FAKE_NVX,
)
from microvm_testing import (
    FAKE_PUBLIC_RUN as _FAKE_PUBLIC_RUN,
)
from microvm_testing import (
    RecordedSockets as _RecordedSockets,
)

# When this process loaded the tests, on the monotonic clock.
from microvm_testing import (
    compile_egress_policy as _compile,
)
from microvm_testing import (
    guest_script_result as _guest_script_result,
)
from microvm_testing import (
    posix_shell as _posix_shell,
)
from microvm_testing import (
    probe_environment as _probe_environment,
)
from nvx_tools import (  # noqa: E402
    microvm_tests,
    nvx_cli,
)


class NetworkEgressTests(unittest.TestCase):
    def test_directional_network_commands_map_generic_default_actions(self):
        with patch.object(
            microvm_tests,
            "workload_boot_command",
            side_effect=[["openvmm", "boot"], ["openvmm", "boot"]],
        ) as boot_command:
            allow = microvm_tests._directional_network_command(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "whp",
                128,
                egress="allow",
                ingress="deny",
            )
            deny = microvm_tests._directional_network_command(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "whp",
                128,
                egress="deny",
                ingress="deny",
            )

        self.assertEqual(boot_command.call_count, 2)
        self.assertEqual(
            allow[-4:],
            ["--network-egress", "allow", "--network-ingress", "deny"],
        )
        self.assertEqual(
            deny[-4:],
            ["--network-egress", "deny", "--network-ingress", "deny"],
        )
        with self.assertRaisesRegex(ValueError, "actions must be"):
            microvm_tests._directional_network_command(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "whp",
                128,
                egress="block",
                ingress="deny",
            )

    def test_egress_port_reservation_closes_tcp_when_udp_fails(self):
        endpoints = [MagicMock(spec=socket.socket) for _ in range(5)]
        with (
            patch.object(
                microvm_tests,
                "_bind_consecutive_ports",
                side_effect=[endpoints, RuntimeError("UDP unavailable")],
            ),
            patch.object(microvm_tests, "compile_egress_policy") as compile_policy,
            self.assertRaisesRegex(RuntimeError, "UDP unavailable"),
        ):
            microvm_tests.run_l3_l4_egress_policy(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initramfs"),
                "whp",
                memory_mib=128,
                timeout=1,
                output_dir=Path("."),
            )
        for endpoint in endpoints:
            endpoint.close.assert_called_once_with()
        compile_policy.assert_not_called()

    def test_bounded_egress_acceptance_policy_lowers_ranges_and_exclusions(self):
        policy = microvm_tests._bounded_egress_policy(
            "192.0.2.1",
            (21001, 21002, 21003),
            (22001, 22002, 22003),
        )

        # The excluded gateway's own rule fills the exclusion, so each range
        # lowers to one rule for the whole subnet.
        self.assertEqual(
            policy.allow,
            ("192.0.2.0/24:tcp:21001-21003", "192.0.2.0/24:udp:22001-22003"),
        )
        self.assertIn("192.0.2.0/24:tcp:21002", policy.deny)
        self.assertIn("192.0.2.0/24:udp:22002", policy.deny)
        self.assertIn("192.0.2.128/25:tcp:21001-21003", policy.deny)
        self.assertIn("192.0.2.128/25:udp:22001-22003", policy.deny)

    def test_l3_l4_egress_acceptance_invokes_public_nvx_policy_file(self):
        class ImmediateThread:
            def __init__(
                self, *, target: Callable[[], None], **_kwargs: object
            ) -> None:
                self.target = target

            def start(self) -> None:
                self.target()

            def join(self, _timeout: float | None = None, **_kwargs: object) -> None:
                pass

            def is_alive(self) -> bool:
                return False

        for guest, memory_mib in (("alpine", 128), ("ubuntu", 256)):
            with self.subTest(guest=guest):
                tcp = [MagicMock(spec=socket.socket) for _ in range(5)]
                udp = [MagicMock(spec=socket.socket) for _ in range(5)]
                for index, endpoint in enumerate(tcp):
                    endpoint.getsockname.return_value = ("0.0.0.0", 21000 + index)
                for index, endpoint in enumerate(udp):
                    endpoint.getsockname.return_value = ("0.0.0.0", 22000 + index)
                for endpoint in (tcp[0], tcp[2], tcp[4]):
                    endpoint.accept.side_effect = TimeoutError
                for endpoint in (udp[0], udp[2], udp[4]):
                    endpoint.recvfrom.side_effect = TimeoutError
                for endpoint in (tcp[1], tcp[3]):
                    connection = MagicMock(spec=socket.socket)
                    connection.recv.return_value = b"GET /allowed HTTP/1.1\r\n\r\n"
                    endpoint.accept.return_value = (connection, ("127.0.0.1", 1))
                udp[1].recvfrom.return_value = (
                    b"NVX-L3-L4-UDP-ALLOW-START",
                    ("127.0.0.1", 1),
                )
                udp[3].recvfrom.return_value = (
                    b"NVX-L3-L4-UDP-ALLOW-END",
                    ("127.0.0.1", 1),
                )

                with (
                    tempfile.TemporaryDirectory() as temporary,
                    patch.object(
                        microvm_tests,
                        "_bind_egress_ports",
                        return_value=(tcp, udp),
                    ),
                    patch.object(microvm_tests, "run_guest_script") as run_guest_script,
                    patch.object(microvm_tests, "OpenvmmProcess") as openvmm_process,
                    patch.object(
                        microvm_tests,
                        "compile_egress_policy",
                        return_value=nvx_cli.EgressRules(allow=(), deny=()),
                    ),
                    patch.object(
                        microvm_tests.threading,
                        "Thread",
                        side_effect=ImmediateThread,
                    ),
                    patch.object(nvx_cli, "require_binary", return_value=_FAKE_NVX),
                ):
                    wait = openvmm_process.return_value.__enter__.return_value.wait
                    wait.side_effect = (
                        MagicMock(
                            returncode=1,
                            output=b"--network-egress is required",
                        ),
                        MagicMock(
                            returncode=1,
                            output=b"invalid egress transport",
                        ),
                    )
                    output_dir = Path(temporary)
                    microvm_tests.run_l3_l4_egress_policy(
                        Path("openvmm"),
                        Path("vmlinux"),
                        Path("initramfs"),
                        "whp",
                        memory_mib=memory_mib,
                        timeout=1,
                        output_dir=output_dir,
                        guest=guest,
                    )

                    policy_path = output_dir / "l3-l4-requested-policy.json"
                    self.assertEqual(
                        run_guest_script.call_args.args[0],
                        [
                            *_FAKE_PUBLIC_RUN,
                            "--guest",
                            guest,
                            "--hypervisor",
                            "whp",
                            "--memory-mib",
                            str(memory_mib),
                            "--net",
                            microvm_tests.DIRECTIONAL_NETWORK_CIDR,
                            "--network-profile",
                            "portable",
                            "--network-egress",
                            "deny",
                            "--network-ingress",
                            "deny",
                            "--network-egress-policy-file",
                            str(policy_path),
                            "--cmdline",
                            "quiet loglevel=0",
                        ],
                    )
                    self.assertIs(
                        run_guest_script.call_args.kwargs["contain_process_tree"],
                        True,
                    )
                    requested = json.loads(policy_path.read_text(encoding="utf-8"))
                    self.assertEqual(requested["allow"][0]["port"], 21001)
                    self.assertEqual(requested["allow"][0]["endPort"], 21003)
                    self.assertEqual(requested["deny"][1]["port"], 21002)
                    results = json.loads(
                        (output_dir / "l3-l4-egress-policy-results.json").read_text(
                            encoding="utf-8"
                        )
                    )
                    self.assertEqual(results["interface"], "nvx run")
                    self.assertEqual(
                        results["observed"]["allowed"],
                        ["tcp:start", "tcp:end", "udp:start", "udp:end"],
                    )
                    self.assertEqual(
                        results["observed"]["blocked"],
                        [
                            "tcp:adjacent-low",
                            "tcp:interior",
                            "tcp:adjacent-high",
                            "udp:adjacent-low",
                            "udp:interior",
                            "udp:adjacent-high",
                        ],
                    )

    def test_l3_l4_egress_does_not_report_unobserved_success(self):
        class ControlledThread:
            run_target = False

            def __init__(
                self, *, target: Callable[[], None], **_kwargs: object
            ) -> None:
                self.target = target

            def start(self) -> None:
                if self.run_target:
                    self.target()

            def join(self, _timeout: float | None = None, **_kwargs: object) -> None:
                pass

            def is_alive(self) -> bool:
                return False

        for failure in ("absent-positive", "unexpected-connection"):
            with self.subTest(failure=failure):
                tcp = [MagicMock(spec=socket.socket) for _ in range(5)]
                udp = [MagicMock(spec=socket.socket) for _ in range(5)]
                for index, endpoint in enumerate(tcp):
                    endpoint.getsockname.return_value = ("0.0.0.0", 21000 + index)
                for index, endpoint in enumerate(udp):
                    endpoint.getsockname.return_value = ("0.0.0.0", 22000 + index)
                for endpoint in (tcp[0], tcp[2], tcp[4]):
                    endpoint.accept.side_effect = TimeoutError
                for endpoint in (udp[0], udp[2], udp[4]):
                    endpoint.recvfrom.side_effect = TimeoutError

                ControlledThread.run_target = failure == "unexpected-connection"
                if ControlledThread.run_target:
                    for endpoint in (tcp[1], tcp[3]):
                        connection = MagicMock(spec=socket.socket)
                        connection.recv.return_value = b"GET /allowed HTTP/1.1\r\n\r\n"
                        endpoint.accept.return_value = (
                            connection,
                            ("127.0.0.1", 1),
                        )
                    udp[1].recvfrom.return_value = (
                        b"NVX-L3-L4-UDP-ALLOW-START",
                        ("127.0.0.1", 1),
                    )
                    udp[3].recvfrom.return_value = (
                        b"NVX-L3-L4-UDP-ALLOW-END",
                        ("127.0.0.1", 1),
                    )
                    tcp[0].accept.side_effect = None
                    tcp[0].accept.return_value = (
                        MagicMock(spec=socket.socket),
                        ("127.0.0.1", 1),
                    )

                with tempfile.TemporaryDirectory() as temporary:
                    output_dir = Path(temporary)
                    with (
                        patch.object(
                            microvm_tests,
                            "_bind_egress_ports",
                            return_value=(tcp, udp),
                        ),
                        patch.object(microvm_tests, "run_guest_script"),
                        patch.object(
                            microvm_tests,
                            "compile_egress_policy",
                            return_value=nvx_cli.EgressRules(allow=(), deny=()),
                        ),
                        patch.object(
                            microvm_tests.threading,
                            "Thread",
                            side_effect=ControlledThread,
                        ),
                        self.assertRaises(RuntimeError),
                    ):
                        microvm_tests.run_l3_l4_egress_policy(
                            Path("openvmm"),
                            Path("vmlinux"),
                            Path("initramfs"),
                            "whp",
                            memory_mib=128,
                            timeout=1,
                            output_dir=output_dir,
                        )
                    self.assertFalse(
                        (output_dir / "l3-l4-egress-policy-results.json").exists()
                    )

    def test_runner_dispatches_public_l3_l4_egress_acceptance(self):
        def require(path: Path, _description: str) -> Path:
            return path

        for guest, memory_mib in (("alpine", 128), ("ubuntu", 512)):
            with (
                self.subTest(guest=guest),
                tempfile.TemporaryDirectory() as temporary,
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(
                    microvm_tests, "run_l3_l4_egress_policy"
                ) as run_l3_l4_egress_policy,
            ):
                args = nvx.parse_args(
                    [
                        "test-microvm",
                        "--backend",
                        "whp",
                        "--guest",
                        guest,
                        "--scenario",
                        "l3-l4-egress-policy",
                        "--output-dir",
                        temporary,
                    ]
                )
                self.assertEqual(microvm_tests.run(args), 0)

                run_l3_l4_egress_policy.assert_called_once_with(
                    microvm_tests.openvmm_binary_path(),
                    microvm_tests.artifact_path(
                        microvm_tests.KernelBuildConstants.BINARY_NAME
                    ),
                    microvm_tests.artifact_path(
                        microvm_tests.guest_descriptor(guest).initramfs_name
                    ),
                    "whp",
                    memory_mib=memory_mib,
                    timeout=60.0,
                    output_dir=Path(temporary),
                    guest=guest,
                )

    def test_egress_protocol_cases_cover_each_selector_as_allow_and_deny(self):
        cases = {
            case.name: case
            for case in microvm_tests._egress_protocol_cases("192.0.2.1", 20000)
        }
        every_probe = frozenset(microvm_tests.L3_L4_EGRESS_PROBES)
        expected = {
            "tcp": ({"protocol": "tcp"}, {"tcp-named", "tcp-other"}),
            "udp": ({"protocol": "udp"}, {"udp-named", "udp-other"}),
            "icmp": ({"protocol": "icmp"}, {"icmp"}),
            "any-port": (
                {"protocol": "any", "port": 20000},
                {"tcp-named", "udp-named"},
            ),
            "any": ({"protocol": "any"}, set(every_probe)),
        }
        self.assertEqual(
            set(cases),
            {f"{action}-{name}" for action in ("allow", "deny") for name in expected},
        )
        for name, (selector, matched) in expected.items():
            rule = {"cidr": "192.0.2.1/32", **selector}
            with self.subTest(selector=name):
                allow = cases[f"allow-{name}"]
                self.assertEqual((allow.allow, allow.deny), ((rule,), ()))
                self.assertEqual(allow.reached, matched)
                deny = cases[f"deny-{name}"]
                self.assertEqual(
                    (deny.allow, deny.deny), (({"cidr": "192.0.2.1/32"},), (rule,))
                )
                self.assertEqual(deny.reached, every_probe - matched)

    def _run_egress_protocols(
        self,
        output_dir: Path,
        *,
        leaked: tuple[str, str] | None = None,
        guest_report: tuple[str, str, str] | None = None,
    ) -> tuple[MagicMock, MagicMock]:
        tcp = [MagicMock(spec=socket.socket) for _ in range(2)]
        udp = [MagicMock(spec=socket.socket) for _ in range(2)]
        for index, endpoint in enumerate((*tcp, *udp)):
            endpoint.getsockname.return_value = ("0.0.0.0", 20000 + index % 2)
        cases = {
            case.name: case
            for case in microvm_tests._egress_protocol_cases(
                microvm_tests.DIRECTIONAL_NETWORK_GATEWAY_IPV4, 20000
            )
        }
        current: list[str] = []

        def guest(
            command: list[str], _script: str, _marker: bytes, **_kwargs: object
        ) -> microvm_tests.GuestScriptResult:
            policy = Path(command[command.index("--network-egress-policy-file") + 1])
            name = policy.name.removeprefix("l3-l4-egress-").removesuffix(
                "-policy.json"
            )
            current.append(name)
            reports = {
                probe: "sent"
                if probe.startswith("udp")
                else "reached"
                if probe in cases[name].reached
                else "blocked"
                for probe in microvm_tests.L3_L4_EGRESS_PROBES
            }
            if guest_report is not None and guest_report[0] == name:
                reports[guest_report[1]] = guest_report[2]
            text = "".join(
                f"NVX-L3-L4-PROBE {probe}={value}\r\n"
                for probe, value in reports.items()
            )
            return _guest_script_result(
                text + "NVX-L3-L4-EGRESS-PROTOCOLS-OK\r\n",
                # The tty echoes script lines, which must not count as reports.
                transcript='> echo "NVX-L3-L4-PROBE icmp=echoed"\r\n',
            )

        class FakeServer:
            def __init__(
                self, endpoints: dict[str, socket.socket], _timeout: float
            ) -> None:
                assert list(endpoints.values()) == [*tcp, *udp]
                assert list(endpoints) == list(microvm_tests.L3_L4_EGRESS_PROBES[:4])

            def __enter__(self) -> "FakeServer":
                return self

            def __exit__(self, *_: object) -> None:
                pass

            def finish(self) -> frozenset[str]:
                name = current[-1]
                reached = set(cases[name].reached - {"icmp"})
                if leaked is not None and leaked[0] == name:
                    reached.add(leaked[1])
                return frozenset(reached)

        with (
            patch.object(
                microvm_tests, "_bind_dual_protocol_ports", return_value=(tcp, udp)
            ),
            patch.object(microvm_tests, "_EgressProbeServer", FakeServer),
            patch.object(
                microvm_tests, "run_guest_script", side_effect=guest
            ) as run_guest_script,
            patch.object(microvm_tests, "OpenvmmProcess") as openvmm_process,
        ):
            wait = openvmm_process.return_value.__enter__.return_value.wait
            wait.side_effect = (
                MagicMock(returncode=2, output=b"ICMP egress rules do not take a port"),
                MagicMock(returncode=2, output=b"invalid egress transport 'any'"),
            )
            try:
                microvm_tests.run_l3_l4_egress_protocols(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initramfs"),
                    "whp",
                    memory_mib=128,
                    timeout=1,
                    output_dir=output_dir,
                )
            finally:
                for endpoint in (*tcp, *udp):
                    endpoint.close.assert_called_once_with()
        return run_guest_script, openvmm_process

    def test_l3_l4_egress_protocols_run_every_case_through_public_nvx_run(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            run_guest_script, openvmm_process = self._run_egress_protocols(output_dir)

            names = [
                case.name
                for case in microvm_tests._egress_protocol_cases(
                    microvm_tests.DIRECTIONAL_NETWORK_GATEWAY_IPV4, 20000
                )
            ]
            self.assertEqual(run_guest_script.call_count, len(names))
            public_run = nvx_cli.command_line(("run",))
            for call, name in zip(run_guest_script.call_args_list, names, strict=True):
                policy_path = output_dir / f"l3-l4-egress-{name}-policy.json"
                self.assertEqual(
                    call.args[0],
                    [
                        *public_run,
                        "--guest",
                        "alpine",
                        "--hypervisor",
                        "whp",
                        "--memory-mib",
                        "128",
                        "--net",
                        microvm_tests.DIRECTIONAL_NETWORK_CIDR,
                        "--network-profile",
                        "portable",
                        "--network-egress",
                        "deny",
                        "--network-ingress",
                        "deny",
                        "--network-egress-policy-file",
                        str(policy_path),
                        "--cmdline",
                        "quiet loglevel=0",
                    ],
                )
                self.assertNotIn("@", call.args[1])
                self.assertIn(" 20000 &\n", call.args[1])
                self.assertIn(" 20001 &\n", call.args[1])
                self.assertEqual(
                    call.args[2], microvm_tests.L3_L4_EGRESS_PROTOCOLS_COMPLETION_MARKER
                )
                self.assertIs(call.kwargs["contain_process_tree"], True)

            requested = json.loads(
                (output_dir / "l3-l4-egress-allow-any-port-policy.json").read_text(
                    encoding="utf-8"
                )
            )
            self.assertEqual(
                requested,
                {
                    "allow": [
                        {"cidr": "192.0.2.1/32", "protocol": "any", "port": 20000}
                    ],
                    "deny": [],
                },
            )
            rejected = [call.args[0][-1] for call in openvmm_process.call_args_list]
            self.assertEqual(rejected, ["192.0.2.1:icmp:443", "192.0.2.1:any"])

            results = json.loads(
                (output_dir / "l3-l4-egress-protocols-results.json").read_text(
                    encoding="utf-8"
                )
            )
            self.assertEqual(results["ports"], {"named": 20000, "other": 20001})
            by_case = {case["case"]: case for case in results["cases"]}
            self.assertEqual(list(by_case), names)
            self.assertEqual(
                by_case["deny-tcp"]["host_reached"], ["udp-named", "udp-other"]
            )
            self.assertEqual(by_case["deny-tcp"]["guest"]["icmp"], "reached")
            self.assertEqual(by_case["allow-icmp"]["host_reached"], [])
            self.assertEqual(by_case["allow-icmp"]["guest"]["icmp"], "reached")

    def test_l3_l4_egress_protocols_reject_leaks_and_missed_traffic(self):
        failures: tuple[
            tuple[tuple[str, str] | None, tuple[str, str, str] | None, str], ...
        ] = (
            (("allow-tcp", "udp-named"), None, "allow-tcp: udp-named"),
            (("deny-any-port", "tcp-named"), None, "deny-any-port: tcp-named"),
            (
                None,
                ("deny-icmp", "icmp", "reached"),
                "deny-icmp: icmp should be blocked",
            ),
            (
                None,
                ("allow-any", "tcp-other", "blocked"),
                "allow-any: tcp-other should be reached",
            ),
            (None, ("allow-udp", "udp-named", "failed-2"), "allow-udp: udp-named"),
            (None, ("allow-tcp", "tcp-named", "unexpected"), "allow-tcp: tcp-named"),
        )
        for leaked, guest_report, message in failures:
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
            ):
                output_dir = Path(temporary)
                with self.assertRaisesRegex(RuntimeError, re.escape(message)):
                    self._run_egress_protocols(
                        output_dir, leaked=leaked, guest_report=guest_report
                    )
                self.assertFalse(
                    (output_dir / "l3-l4-egress-protocols-results.json").exists()
                )

    def _run_egress_script(
        self, shell: str, script: str
    ) -> tuple[subprocess.CompletedProcess[str], list[str]]:
        """Run an L3/L4 egress script in the host's shell with a TMPDIR of its
        own, which holds a stale result, and return the shell's result and the
        names of the files that the run left in that TMPDIR."""
        with tempfile.TemporaryDirectory() as temporary:
            probe_dir = Path(temporary)
            (probe_dir / "nvx-egress-stale").write_text("stale\n", encoding="utf-8")
            result = subprocess.run(
                [shell],
                input=script,
                text=True,
                capture_output=True,
                timeout=10,
                check=False,
                env=_probe_environment(probe_dir),
            )
            return result, sorted(path.name for path in probe_dir.iterdir())

    def test_l3_l4_egress_protocol_script_reports_each_probe(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")

        script = microvm_tests._render_script(
            "l3-l4-egress-protocols.sh.in",
            GATEWAY_IPV4="192.0.2.1",
            NAMED_PORT="20000",
            OTHER_PORT="20001",
        ).replace("nvx-exit", "record_exit")
        stubs = (
            "record_exit() { printf 'NVX-EXIT %s\\n' \"$1\"; }\n"
            "wget() {\n"
            "    for url; do :; done\n"
            '    case "$url" in\n'
            "    */tcp-named) printf NVX-EGRESS-PROBE-tcp-named ;;\n"
            "    */tcp-other) printf WRONG ;;\n"
            "    esac\n"
            "}\n"
            "nc() {\n"
            "    cat >/dev/null\n"
            "    for port; do :; done\n"
            '    [ "$port" = 20000 ] || return 2\n'
            "}\n"
            "ping() { return 1; }\n"
        )
        result, probes = self._run_egress_script(shell, stubs + script)

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.splitlines(),
            [
                "NVX-L3-L4-PROBE tcp-named=reached",
                "NVX-L3-L4-PROBE tcp-other=unexpected",
                "NVX-L3-L4-PROBE udp-named=sent",
                "NVX-L3-L4-PROBE udp-other=failed-2",
                "NVX-L3-L4-PROBE icmp=blocked",
                "NVX-L3-L4-EGRESS-PROTOCOLS-OK",
                "NVX-EXIT 0",
            ],
        )
        # The run replaced the stale result in its TMPDIR with its probes'.
        self.assertEqual(
            probes,
            [
                "nvx-egress-icmp",
                "nvx-egress-tcp-named",
                "nvx-egress-tcp-other",
                "nvx-egress-udp-named",
                "nvx-egress-udp-other",
            ],
        )

    def test_egress_probe_server_records_only_matching_probes(self):
        tcp, udp = microvm_tests._bind_dual_protocol_ports(2, "127.0.0.1")
        try:
            named, other = (int(endpoint.getsockname()[1]) for endpoint in tcp)
            self.assertEqual(other, named + 1)
            self.assertEqual(
                [int(endpoint.getsockname()[1]) for endpoint in udp], [named, other]
            )
            endpoints = {
                "tcp-named": tcp[0],
                "tcp-other": tcp[1],
                "udp-named": udp[0],
                "udp-other": udp[1],
            }

            with microvm_tests._EgressProbeServer(endpoints, 5) as server:
                with socket.create_connection(
                    ("127.0.0.1", named), timeout=5
                ) as client:
                    client.sendall(b"GET /tcp-named HTTP/1.1\r\nHost: test\r\n\r\n")
                    response = b""
                    while chunk := client.recv(4096):
                        response += chunk
                with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client:
                    client.sendto(b"NVX-EGRESS-PROBE-udp-other", ("127.0.0.1", other))
                reached = server.finish()
            self.assertTrue(response.startswith(b"HTTP/1.1 200 OK\r\n"))
            self.assertTrue(response.endswith(b"\r\n\r\nNVX-EGRESS-PROBE-tcp-named"))
            self.assertEqual(reached, {"tcp-named", "udp-other"})

            with microvm_tests._EgressProbeServer(endpoints, 5) as server:
                with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client:
                    client.sendto(b"NVX-EGRESS-PROBE-udp-other", ("127.0.0.1", named))
                with self.assertRaisesRegex(RuntimeError, "probe server failed"):
                    server.finish()
        finally:
            for endpoint in (*tcp, *udp):
                endpoint.close()

    def test_dual_protocol_port_reservation_skips_partially_free_ports(self):
        socket_type = socket.socket
        created: list[MagicMock] = []

        def endpoint(_family: int, kind: int) -> MagicMock:
            reserved = MagicMock(spec=socket_type)

            def bind(address: tuple[str, int]) -> None:
                if kind == socket.SOCK_DGRAM and address[1] == 20001:
                    raise OSError("address in use")

            reserved.bind.side_effect = bind
            created.append(reserved)
            return reserved

        with patch.object(microvm_tests.socket, "socket", side_effect=endpoint):
            tcp, udp = microvm_tests._bind_dual_protocol_ports(2)
        reserved_endpoints = cast(list[MagicMock], [*tcp, *udp])

        self.assertEqual(
            [
                call.args[0][1]
                for reserved in reserved_endpoints
                for call in reserved.bind.call_args_list
            ],
            [20002, 20003, 20002, 20003],
        )
        for reserved in created:
            if reserved in reserved_endpoints:
                reserved.close.assert_not_called()
            else:
                reserved.close.assert_called_once_with()
        self.assertEqual(len(created), 10)

    def test_egress_scenario_ports_listen_on_host_loopback_alone(self):
        # The guest reaches these ports at its gateway, which maps to host
        # loopback, so no other host address may reach them (#1663).
        reserved: list[socket.socket] = []
        try:
            for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
                reserved += microvm_tests._bind_consecutive_ports(kind, 2)
            for endpoints in microvm_tests._bind_dual_protocol_ports(2):
                reserved += endpoints

            self.assertEqual(len(reserved), 8)
            self.assertEqual(
                {endpoint.getsockname()[0] for endpoint in reserved}, {"127.0.0.1"}
            )
        finally:
            for endpoint in reserved:
                endpoint.close()

    def test_network_scenario_listeners_listen_on_host_loopback_alone(self):
        # The guest reaches these listeners at its gateway, which maps to host
        # loopback, so no other host address may reach them (#1663).
        for run in (
            microvm_tests.run_directional_network_policy,
            microvm_tests.run_network_snapshot,
        ):
            sockets = _RecordedSockets()
            with (
                self.subTest(scenario=run.__name__),
                tempfile.TemporaryDirectory() as temporary,
                patch.object(microvm_tests.socket, "socket", sockets.socket_type),
                patch.object(
                    microvm_tests,
                    "OpenvmmProcess",
                    side_effect=RuntimeError("stopped before boot"),
                ),
            ):
                with self.assertRaisesRegex(RuntimeError, "stopped before boot"):
                    run(
                        Path("openvmm"),
                        Path("kernel"),
                        Path("initrd"),
                        "whp",
                        memory_mib=128,
                        timeout=0.5,
                        output_dir=Path(temporary),
                    )
                self.assertEqual(
                    {address[0] for _, address in sockets.bound}, {"127.0.0.1"}
                )

    def test_runner_dispatches_l3_l4_egress_protocols(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "validate_openvmm_test_backend"),
            patch.object(microvm_tests, "require_file", side_effect=require),
            patch.object(
                microvm_tests, "run_l3_l4_egress_protocols"
            ) as run_l3_l4_egress_protocols,
        ):
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--scenario",
                    "l3-l4-egress-protocols",
                    "--output-dir",
                    temporary,
                ]
            )
            self.assertEqual(microvm_tests.run(args), 0)

            run_l3_l4_egress_protocols.assert_called_once_with(
                microvm_tests.openvmm_binary_path(),
                microvm_tests.artifact_path(
                    microvm_tests.KernelBuildConstants.BINARY_NAME
                ),
                microvm_tests.artifact_path(
                    microvm_tests.guest_descriptor("alpine").initramfs_name
                ),
                "whp",
                memory_mib=128,
                timeout=60.0,
                output_dir=Path(temporary),
                guest="alpine",
            )
        self.assertIn("l3-l4-egress-protocols", microvm_tests.MICROVM_TEST_SCENARIOS)

    def test_egress_port_range_cases_cover_each_range_as_allow_and_deny(self):
        cases = {
            case.name: case
            for case in microvm_tests._egress_port_range_cases(
                "192.0.2.1", 20001, 20002, 20003
            )
        }
        every_probe = frozenset(microvm_tests.L3_L4_EGRESS_RANGE_PROBES)
        self.assertEqual(
            microvm_tests.L3_L4_EGRESS_RANGE_PROBES,
            tuple(
                f"{protocol}-{position}"
                for protocol in ("tcp", "udp")
                for position in ("below", "first", "inside", "last", "above")
            ),
        )

        def in_range(protocol: str) -> set[str]:
            return {
                f"{protocol}-{position}" for position in ("first", "inside", "last")
            }

        expected = {
            "tcp": in_range("tcp"),
            "udp": in_range("udp"),
            "any": in_range("tcp") | in_range("udp"),
        }
        self.assertEqual(
            set(cases),
            {f"{action}-{name}" for action in ("allow", "deny") for name in expected}
            | {"allow-tcp-deny-inside"},
        )
        destination = [{"cidr": "192.0.2.1/32"}]
        for name, matched in expected.items():
            rule = {
                "to": destination,
                "ports": [{"protocol": name, "port": 20001, "endPort": 20003}],
            }
            with self.subTest(protocol=name):
                allow = cases[f"allow-{name}"]
                self.assertEqual((allow.allow, allow.deny), ((rule,), ()))
                self.assertEqual(allow.reached, matched)
                deny = cases[f"deny-{name}"]
                self.assertEqual(
                    (deny.allow, deny.deny), (({"to": destination},), (rule,))
                )
                self.assertEqual(deny.reached, every_probe - matched)
        inside = cases["allow-tcp-deny-inside"]
        self.assertEqual(
            inside.deny,
            ({"to": destination, "ports": [{"protocol": "tcp", "port": 20002}]},),
        )
        self.assertEqual(inside.reached, {"tcp-first", "tcp-last"})

    def test_egress_port_range_cases_lower_each_range_to_one_native_rule(self):
        tcp = "192.0.2.1/32:tcp:20001-20003"
        udp = "192.0.2.1/32:udp:20001-20003"
        expected = {
            "allow-tcp": ((tcp,), ()),
            "deny-tcp": (("192.0.2.1/32",), (tcp,)),
            "allow-udp": ((udp,), ()),
            "deny-udp": (("192.0.2.1/32",), (udp,)),
            "allow-any": ((tcp, udp), ()),
            "deny-any": (("192.0.2.1/32",), (tcp, udp)),
            "allow-tcp-deny-inside": ((tcp,), ("192.0.2.1/32:tcp:20002",)),
        }
        for case in microvm_tests._egress_port_range_cases(
            "192.0.2.1", 20001, 20002, 20003
        ):
            with self.subTest(case=case.name):
                compiled = _compile(
                    {"allow": list(case.allow), "deny": list(case.deny)}
                )
                self.assertEqual((compiled.allow, compiled.deny), expected[case.name])

    def _run_egress_port_ranges(
        self,
        output_dir: Path,
        *,
        leaked: tuple[str, str] | None = None,
        guest_report: tuple[str, str, str] | None = None,
        openvmm_accepts: str | None = None,
        nvx_accepts: str | None = None,
    ) -> tuple[MagicMock, MagicMock, MagicMock]:
        tcp = [MagicMock(spec=socket.socket) for _ in range(5)]
        udp = [MagicMock(spec=socket.socket) for _ in range(5)]
        for index, endpoint in enumerate((*tcp, *udp)):
            endpoint.getsockname.return_value = ("0.0.0.0", 20000 + index % 5)
        cases = {
            case.name: case
            for case in microvm_tests._egress_port_range_cases(
                microvm_tests.DIRECTIONAL_NETWORK_GATEWAY_IPV4, 20001, 20002, 20003
            )
        }
        current: list[str] = []

        def policy_name(command: list[str]) -> str:
            policy = Path(command[command.index("--network-egress-policy-file") + 1])
            return policy.name.removeprefix("l3-l4-egress-range-").removesuffix(
                "-policy.json"
            )

        def guest(
            command: list[str], _script: str, _marker: bytes, **_kwargs: object
        ) -> microvm_tests.GuestScriptResult:
            name = policy_name(command)
            current.append(name)
            reports = {
                probe: "sent"
                if probe.startswith("udp")
                else "reached"
                if probe in cases[name].reached
                else "blocked"
                for probe in microvm_tests.L3_L4_EGRESS_RANGE_PROBES
            }
            if guest_report is not None and guest_report[0] == name:
                reports[guest_report[1]] = guest_report[2]
            text = "".join(
                f"NVX-L3-L4-PROBE {probe}={value}\r\n"
                for probe, value in reports.items()
            )
            return _guest_script_result(
                text + "NVX-L3-L4-EGRESS-PORT-RANGES-OK\r\n",
                # The tty echoes script lines, which must not count as reports.
                transcript='> echo "NVX-L3-L4-PROBE tcp-first=echoed"\r\n',
            )

        class FakeServer:
            def __init__(
                self, endpoints: dict[str, socket.socket], _timeout: float
            ) -> None:
                assert list(endpoints.values()) == [*tcp, *udp]
                assert list(endpoints) == list(microvm_tests.L3_L4_EGRESS_RANGE_PROBES)

            def __enter__(self) -> "FakeServer":
                return self

            def __exit__(self, *_: object) -> None:
                pass

            def finish(self) -> frozenset[str]:
                name = current[-1]
                reached = set(cases[name].reached)
                if leaked is not None and leaked[0] == name:
                    reached ^= {leaked[1]}
                return frozenset(reached)

        def openvmm_result(name: str, output: bytes) -> MagicMock:
            if openvmm_accepts == name:
                return MagicMock(returncode=0, output=microvm_tests.BOOT_MARKER)
            return MagicMock(returncode=2, output=output)

        run_process = subprocess.run

        def public_dry_run(command: list[str], **kwargs: Any) -> object:
            if "--dry-run" not in command:
                # nvx, which compiles each policy.
                return cast(object, run_process(command, **kwargs))
            if nvx_accepts == policy_name(command):
                return MagicMock(returncode=0, stderr=b"")
            path = Path(command[command.index("--network-egress-policy-file") + 1])
            try:
                nvx_cli.compile_egress_policy(path)
            except nvx_cli.NvxError as error:
                return MagicMock(
                    returncode=1, stderr=f"error[{error.code}]: {error}\n".encode()
                )
            return MagicMock(returncode=0, stderr=b"")

        with (
            patch.object(
                microvm_tests, "_bind_dual_protocol_ports", return_value=(tcp, udp)
            ),
            patch.object(microvm_tests, "_EgressProbeServer", FakeServer),
            patch.object(
                microvm_tests, "run_guest_script", side_effect=guest
            ) as run_guest_script,
            patch.object(microvm_tests, "OpenvmmProcess") as openvmm_process,
            patch.object(
                microvm_tests.subprocess, "run", side_effect=public_dry_run
            ) as nvx_run,
        ):
            wait = openvmm_process.return_value.__enter__.return_value.wait
            wait.side_effect = (
                openvmm_result(
                    "reversed-range",
                    b"egress port range 20003-20001 ends below its first port",
                ),
                openvmm_result(
                    "missing-first-port",
                    b"invalid egress port range '-20003'; expected <FIRST>-<LAST>",
                ),
            )
            try:
                microvm_tests.run_l3_l4_egress_port_ranges(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initramfs"),
                    "whp",
                    memory_mib=128,
                    timeout=1,
                    output_dir=output_dir,
                )
            finally:
                for endpoint in (*tcp, *udp):
                    endpoint.close.assert_called_once_with()
        return run_guest_script, openvmm_process, nvx_run

    def test_l3_l4_egress_port_ranges_run_every_case_through_public_nvx_run(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            run_guest_script, openvmm_process, nvx_run = self._run_egress_port_ranges(
                output_dir
            )

            names = [
                case.name
                for case in microvm_tests._egress_port_range_cases(
                    microvm_tests.DIRECTIONAL_NETWORK_GATEWAY_IPV4, 20001, 20002, 20003
                )
            ]
            self.assertEqual(run_guest_script.call_count, len(names))
            public_run = [
                *nvx_cli.command_line(("run",)),
                "--guest",
                "alpine",
                "--hypervisor",
                "whp",
                "--memory-mib",
                "128",
                "--net",
                microvm_tests.DIRECTIONAL_NETWORK_CIDR,
                "--network-profile",
                "portable",
                "--network-egress",
                "deny",
                "--network-ingress",
                "deny",
            ]
            for call, name in zip(run_guest_script.call_args_list, names, strict=True):
                policy_path = output_dir / f"l3-l4-egress-range-{name}-policy.json"
                self.assertEqual(
                    call.args[0],
                    [
                        *public_run,
                        "--network-egress-policy-file",
                        str(policy_path),
                        "--cmdline",
                        "quiet loglevel=0",
                    ],
                )
                self.assertNotIn("@", call.args[1])
                for port in range(20000, 20005):
                    self.assertIn(f" {port} &\n", call.args[1])
                self.assertEqual(
                    call.args[2],
                    microvm_tests.L3_L4_EGRESS_PORT_RANGES_COMPLETION_MARKER,
                )
                self.assertIs(call.kwargs["contain_process_tree"], True)

            requested = json.loads(
                (
                    output_dir / "l3-l4-egress-range-allow-tcp-deny-inside-policy.json"
                ).read_text(encoding="utf-8")
            )
            destination = [{"cidr": "192.0.2.1/32"}]
            self.assertEqual(
                requested,
                {
                    "allow": [
                        {
                            "to": destination,
                            "ports": [
                                {"protocol": "tcp", "port": 20001, "endPort": 20003}
                            ],
                        }
                    ],
                    "deny": [
                        {
                            "to": destination,
                            "ports": [{"protocol": "tcp", "port": 20002}],
                        }
                    ],
                },
            )
            rejected = [call.args[0][-1] for call in openvmm_process.call_args_list]
            self.assertEqual(
                rejected, ["192.0.2.1:tcp:20003-20001", "192.0.2.1:udp:-20003"]
            )
            # The other calls are nvx, which compiles each case's policy.
            dry_runs = [
                call.args[0]
                for call in nvx_run.call_args_list
                if "--dry-run" in call.args[0]
            ]
            self.assertEqual(len(dry_runs), 2)
            for command, name in zip(
                dry_runs, ("reversed-end-port", "end-port-without-port"), strict=True
            ):
                self.assertEqual(
                    command,
                    [
                        *public_run,
                        "--network-egress-policy-file",
                        str(output_dir / f"l3-l4-egress-range-{name}-policy.json"),
                        "--dry-run",
                    ],
                )

            results = json.loads(
                (output_dir / "l3-l4-egress-port-ranges-results.json").read_text(
                    encoding="utf-8"
                )
            )
            self.assertEqual(
                results["ports"],
                {
                    "below": 20000,
                    "first": 20001,
                    "inside": 20002,
                    "last": 20003,
                    "above": 20004,
                },
            )
            by_case = {case["case"]: case for case in results["cases"]}
            self.assertEqual(list(by_case), names)
            self.assertEqual(
                by_case["allow-any"]["native_rules"],
                {
                    "allow": [
                        "192.0.2.1/32:tcp:20001-20003",
                        "192.0.2.1/32:udp:20001-20003",
                    ],
                    "deny": [],
                },
            )
            self.assertEqual(
                by_case["allow-tcp-deny-inside"]["host_reached"],
                ["tcp-first", "tcp-last"],
            )
            self.assertEqual(
                by_case["deny-udp"]["host_reached"],
                [
                    "tcp-above",
                    "tcp-below",
                    "tcp-first",
                    "tcp-inside",
                    "tcp-last",
                    "udp-above",
                    "udp-below",
                ],
            )
            self.assertEqual(by_case["allow-udp"]["guest"]["udp-below"], "sent")

    def test_l3_l4_egress_port_ranges_reject_leaks_and_missed_traffic(self):
        failures: tuple[
            tuple[tuple[str, str] | None, tuple[str, str, str] | None, str], ...
        ] = (
            (
                ("allow-tcp", "tcp-above"),
                None,
                "allow-tcp: tcp-above should be blocked",
            ),
            (
                ("allow-tcp", "tcp-below"),
                None,
                "allow-tcp: tcp-below should be blocked",
            ),
            (("allow-udp", "udp-last"), None, "allow-udp: udp-last should be reached"),
            (
                ("allow-udp", "tcp-first"),
                None,
                "allow-udp: tcp-first should be blocked",
            ),
            (
                ("allow-tcp-deny-inside", "tcp-inside"),
                None,
                "allow-tcp-deny-inside: tcp-inside should be blocked",
            ),
            (("deny-any", "udp-first"), None, "deny-any: udp-first should be blocked"),
            (
                None,
                ("allow-tcp", "tcp-first", "blocked"),
                "allow-tcp: tcp-first should be reached",
            ),
            (
                None,
                ("deny-tcp", "tcp-last", "reached"),
                "deny-tcp: tcp-last should be blocked",
            ),
            (None, ("allow-any", "udp-inside", "failed-2"), "allow-any: udp-inside"),
        )
        for leaked, guest_report, message in failures:
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
            ):
                output_dir = Path(temporary)
                with self.assertRaisesRegex(
                    RuntimeError, "port-range case " + re.escape(message)
                ):
                    self._run_egress_port_ranges(
                        output_dir, leaked=leaked, guest_report=guest_report
                    )
                self.assertFalse(
                    (output_dir / "l3-l4-egress-port-ranges-results.json").exists()
                )

    def test_l3_l4_egress_port_ranges_require_rejection_before_launch(self):
        # Each case lets OpenVMM, or the public run, accept one invalid range.
        for openvmm_accepts, nvx_accepts, message in (
            (
                "reversed-range",
                None,
                "port range reversed-range was not rejected before boot",
            ),
            (
                "missing-first-port",
                None,
                "port range missing-first-port was not rejected before boot",
            ),
            (
                None,
                "reversed-end-port",
                "policy reversed-end-port was not rejected before launch",
            ),
            (
                None,
                "end-port-without-port",
                "policy end-port-without-port was not rejected before launch",
            ),
        ):
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
            ):
                output_dir = Path(temporary)
                with self.assertRaisesRegex(RuntimeError, re.escape(message)):
                    self._run_egress_port_ranges(
                        output_dir,
                        openvmm_accepts=openvmm_accepts,
                        nvx_accepts=nvx_accepts,
                    )
                self.assertFalse(
                    (output_dir / "l3-l4-egress-port-ranges-results.json").exists()
                )

    def test_l3_l4_egress_port_range_script_reports_each_probe(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")

        script = microvm_tests._render_script(
            "l3-l4-egress-port-ranges.sh.in",
            GATEWAY_IPV4="192.0.2.1",
            BELOW_PORT="20000",
            FIRST_PORT="20001",
            INSIDE_PORT="20002",
            LAST_PORT="20003",
            ABOVE_PORT="20004",
        ).replace("nvx-exit", "record_exit")
        stubs = (
            "record_exit() { printf 'NVX-EXIT %s\\n' \"$1\"; }\n"
            "wget() {\n"
            "    for url; do :; done\n"
            '    case "$url" in\n'
            "    *:20001/tcp-first) printf NVX-EGRESS-PROBE-tcp-first ;;\n"
            "    *:20002/tcp-inside) printf WRONG ;;\n"
            "    *) return 4 ;;\n"
            "    esac\n"
            "}\n"
            "nc() {\n"
            "    cat >/dev/null\n"
            "    for port; do :; done\n"
            '    case "$port" in\n'
            "    20000) return 1 ;;\n"
            "    20004) return 2 ;;\n"
            "    esac\n"
            "}\n"
        )
        result, probes = self._run_egress_script(shell, stubs + script)

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.splitlines(),
            [
                "NVX-L3-L4-PROBE tcp-below=blocked",
                "NVX-L3-L4-PROBE tcp-first=reached",
                "NVX-L3-L4-PROBE tcp-inside=unexpected",
                "NVX-L3-L4-PROBE tcp-last=blocked",
                "NVX-L3-L4-PROBE tcp-above=blocked",
                "NVX-L3-L4-PROBE udp-below=sent",
                "NVX-L3-L4-PROBE udp-first=sent",
                "NVX-L3-L4-PROBE udp-inside=sent",
                "NVX-L3-L4-PROBE udp-last=sent",
                "NVX-L3-L4-PROBE udp-above=failed-2",
                "NVX-L3-L4-EGRESS-PORT-RANGES-OK",
                "NVX-EXIT 0",
            ],
        )
        # The run replaced the stale result in its TMPDIR with its probes'.
        self.assertEqual(
            probes,
            [
                "nvx-egress-tcp-above",
                "nvx-egress-tcp-below",
                "nvx-egress-tcp-first",
                "nvx-egress-tcp-inside",
                "nvx-egress-tcp-last",
                "nvx-egress-udp-above",
                "nvx-egress-udp-below",
                "nvx-egress-udp-first",
                "nvx-egress-udp-inside",
                "nvx-egress-udp-last",
            ],
        )

    def test_runner_dispatches_l3_l4_egress_port_ranges(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "validate_openvmm_test_backend"),
            patch.object(microvm_tests, "require_file", side_effect=require),
            patch.object(
                microvm_tests, "run_l3_l4_egress_port_ranges"
            ) as run_l3_l4_egress_port_ranges,
        ):
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "kvm",
                    "--scenario",
                    "l3-l4-egress-port-ranges",
                    "--output-dir",
                    temporary,
                ]
            )
            self.assertEqual(microvm_tests.run(args), 0)

            run_l3_l4_egress_port_ranges.assert_called_once_with(
                microvm_tests.openvmm_binary_path(),
                microvm_tests.artifact_path(
                    microvm_tests.KernelBuildConstants.BINARY_NAME
                ),
                microvm_tests.artifact_path(
                    microvm_tests.guest_descriptor("alpine").initramfs_name
                ),
                "kvm",
                memory_mib=128,
                timeout=60.0,
                output_dir=Path(temporary),
                guest="alpine",
            )
        self.assertIn("l3-l4-egress-port-ranges", microvm_tests.MICROVM_TEST_SCENARIOS)


if __name__ == "__main__":
    unittest.main()
