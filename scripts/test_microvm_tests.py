#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import argparse
import ast
import base64
import errno
import functools
import hashlib
import io
import ipaddress
import itertools
import json
import os
import queue
import re
import shlex
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import uuid
import zlib
from collections.abc import Callable, Collection, Mapping, Sequence
from contextlib import ExitStack, nullcontext, redirect_stderr, redirect_stdout
from datetime import datetime
from pathlib import Path
from typing import Any, NamedTuple, cast
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).parent))
import nvx  # noqa: E402
from nvx_tools import (  # noqa: E402
    adversarial_executor,
    benchmark,
    common,
    managed_exec_tests,
    microvm_durations,
    microvm_shards,
    microvm_tests,
    nvx_cli,
    openvmm_process,
    sandbox_lifecycle_tests,
    sandbox_proxy_tests,
    sandbox_ram_upper_tests,
    snapshot_chain_tests,
    time_abi,
    workload_snapshot_chain_tests,
    workload_snapshot_tests,
)
from nvx_tools.build_constants import (  # noqa: E402
    BuildConstants,
)

# When this process loaded the tests, on the monotonic clock.
_LOADED = time.monotonic()


def _compile(policy: dict[str, object]) -> nvx_cli.EgressRules:
    """Compiles an egress policy with nvx, as nvx run compiles its
    --network-egress-policy-file."""
    with tempfile.TemporaryDirectory(prefix="nvx-egress-policy-") as temporary:
        path = Path(temporary) / "policy.json"
        path.write_text(json.dumps(policy), encoding="utf-8")
        return nvx_cli.compile_egress_policy(path)


# The nvx that a scenario runs, in place of the one that nvx_cli finds or
# builds, where the test compiles no egress policy, and the start of the
# command line of the scenario's public runs.
_FAKE_NVX = Path("nvx")
_FAKE_PUBLIC_RUN = [os.fspath(_FAKE_NVX), "--root", os.fspath(nvx_cli.ROOT), "run"]


def _posix_shell() -> str | None:
    shell = shutil.which("sh")
    if shell is None:
        git = shutil.which("git")
        git_shell = Path(git).parent.parent / "bin" / "sh.exe" if git else None
        if git_shell is not None and git_shell.is_file():
            shell = str(git_shell)
    return shell


class _ControlConsoleRun(NamedTuple):
    """What the interrupt-map script's traffic did with a control console."""

    returncode: int
    output: str
    attaches: int
    rebinds: int
    unbound: str | None
    bound: str | None


def _read_optional(path: Path) -> str | None:
    return path.read_text(encoding="ascii") if path.exists() else None


def _probe_environment(probe_dir: Path) -> dict[str, str]:
    """Return the environment of a run of an egress script in the host's
    shell, which then keeps its probes' results in `probe_dir`.

    The scripts keep the results in TMPDIR, or else in /tmp, which is private
    to a guest but shared on the host: runs there at once would delete and
    overwrite each other's results (#1007)."""
    return {**os.environ, "TMPDIR": str(probe_dir)}


def _bdi_stats(dirty: int, io: int = 0, more_io: int = 0) -> str:
    """Return a backing device's debugfs statistics whose writeback lists hold
    `dirty`, `io`, and `more_io` inodes, in the kernel's layout."""
    return (
        "BdiWriteback:                0 kB\n"
        f"BdiReclaimable:     {4 * (dirty + io + more_io):10d} kB\n"
        f"b_dirty:            {dirty:10d}\n"
        f"b_io:               {io:10d}\n"
        f"b_more_io:          {more_io:10d}\n"
        "b_dirty_time:                0\n"
    )


# A mount table with one host share, bound below its root and mounted whole,
# and a block device's mount, which is no host share.
_ONE_SHARE_MOUNTINFO = (
    "22 1 0:20 / /proc rw,nosuid shared:5 - proc proc rw\n"
    "30 25 0:42 /0 /work\\040space rw,nosuid,nodev - virtiofs microvm rw\n"
    "31 25 0:42 / /mnt/share rw,nosuid,nodev shared:9 - virtiofs microvm rw\n"
    "60 25 8:1 / /data rw - ext4 /dev/vda rw\n"
)
# The debugfs statistics of the share of _ONE_SHARE_MOUNTINFO.
_ONE_SHARE_STATS = "/sys/kernel/debug/bdi/0:42/stats"


# The line that releases the private-network ingress guest after the host's
# probes.
PRIVATE_INGRESS_RELEASE = microvm_tests.PRIVATE_INGRESS_CHECKED + b"\n"


# What `/usr/bin/env` prints in the emulated workload without a supplied environment
# or working directory.
WORKLOAD_DEFAULT_ENVIRONMENT = (
    b"PATH=/usr/sbin:/usr/bin:/sbin:/bin\n"
    b"TERM=linux\nHOME=/nonexistent\nUSER=nobody\nLOGNAME=nobody\n"
    b"SHLVL=1\nPWD=/\nnvx_workload_uid=65534\nnvx_hostname=nvx\n"
)


def _layered(environment: bytes, entries: list[str]) -> bytes:
    """Applies entries over an `env` listing the way the guest agent's putenv does."""
    variables: dict[str, str] = {}
    for entry in [*environment.decode().splitlines(), *entries]:
        name, _, value = entry.partition("=")
        variables[name] = value
    return "".join(f"{name}={value}\n" for name, value in variables.items()).encode()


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


def _scenario_runners() -> list[str]:
    """Return the names of the microVM test module's run_* functions, among
    them every scenario function that its runner calls."""
    return [
        name
        for name, value in vars(microvm_tests).items()
        if name.startswith("run_") and callable(value)
    ]


def _read_report(path: Path) -> list[dict[str, Any]]:
    """Return the records of a scenario duration report, in order."""
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]


# OpenVMM's warning of a cold boot whose --cpu-profile auto falls back to a
# host profile (openvmm_core's time_abi host_profile_warning), on stderr.
FALLBACK_WARNING = (
    "   0.012345s  WARN openvmm_core::worker::dispatch::time_abi: "
    "NVX-CPU-PROFILE-FALLBACK: no built-in CPU profile serves this host's CPU, "
    "GenuineIntel 6/106/6 (Intel(R) Xeon(R) Platinum 8370C CPU @ 2.80GHz), so "
    f"--cpu-profile auto fell back to intel.host.v1 (sha256:{'cd' * 32}), a "
    "profile derived from this host's kvm backend for development.\n"
    "It is not pinned: a microcode, firmware, hypervisor, or OS update can change "
    "it. Each cold boot fingerprints the backend first, which took 14.2 ms here, "
    "and its snapshots restore only on hosts of the same CPU model and stepping "
    "whose hypervisor supports it.\n"
    "Help NVX add a built-in profile for this CPU: run\n"
    "  openvmm --hypervisor kvm --cpu-fingerprint fingerprint.json\n"
    "and attach fingerprint.json to a CPU profile request:\n"
    f"  {time_abi.CPU_PROFILE_REQUEST_URL}&signature=GenuineIntel%206%2F106%2F6\n"
).encode()


def _declared(cpu_profile: bytes) -> bytes:
    """Return OpenVMM's record of the rates that a partition with
    ``cpu_profile`` declares, on stderr."""
    return (
        b"   0.023456s  INFO openvmm_core::worker::dispatch::time_abi: time ABI "
        b'rates declared hypervisor="kvm" cpu_profile="' + cpu_profile + b'" '
        b"msr_route=ExitToVmm sync=CommonOffset native_tsc_hz=0xa680b7c8\n"
    )


def _warp_probe_output(cpus: int, *, offset_ns: int = 40) -> bytes:
    """Return the console output of the idle-inducing warp schedule."""
    pairs = cpus * (cpus - 1) // 2
    probe_round = (
        f"NVX-TIME-PROBE warp max_backward_cycles=0 max_backward_ns=0 "
        f"max_abs_offset_ns={offset_ns} pairs={pairs} verdict=PASS bound_ns=1000\r\n"
        "NVX-TIME-PROBE warp-detail max_abs_offset_cycles=1.0 "
        "max_uncertainty_ns=30 max_skew_bound_ns=50 total_warps=0 "
        f"inconsistent_pairs=0 stalled_pairs=0 cpus=0-{cpus - 1} duration_ms=100 "
        "tsc_hz=2793437000 tsc_hz_source=cpuid conclusive=1\r\n"
    )
    return (probe_round * time_abi.warp_rounds(cpus) + "NVX-WARP-PROBE-OK\r\n").encode()


def _guest_script_result(
    output: str, *, transcript: str = ""
) -> microvm_tests.GuestScriptResult:
    """Return what run_guest_script returns for a staged script that printed
    ``output``, after the console printed ``transcript`` and the start line."""
    start = microvm_tests.GUEST_SCRIPT_START_MARKER.decode()
    return microvm_tests.GuestScriptResult(
        text=f"{transcript}{start}\r\n{output}",
        wall_ms=0.0,
        peak_rss_bytes=0,
        output=output,
    )


def _restore_status_output(
    backend: str, cpus: int, *, boot_cpus: int | None = None
) -> bytes:
    """Return what the post-restore ``nvx-time status`` query prints: every
    recorded phase, oldest first, with the values from when its check ran,
    then the runtime line."""
    boot_cpus = cpus if boot_cpus is None else boot_cpus
    rates = f"tsc_hz=2793437000 lapic_hz={time_abi.LAPIC_HZ[backend]}"
    return (
        f"NVX-TIME-ABI: v=1 phase=boot status=ok cpus={boot_cpus} {rates} "
        "generation=0 elapsed_us=2390\r\n"
        f"NVX-TIME-ABI: v=1 phase=capture status=ok cpus={boot_cpus} {rates} "
        "generation=0 elapsed_us=95\r\n"
        f"NVX-TIME-ABI: v=1 phase=restore status=ok cpus={cpus} {rates} "
        "generation=1 elapsed_us=310\r\n"
        "NVX-TIME-ABI: v=1 phase=runtime status=synchronized generation=1 "
        "discontinuities=1 offset_ns=-1200 uncertainty_ns=900 rejected_samples=0 "
        "last_sample_error=none\r\n"
        "NVX-TIME-STATUS-EXIT status=0\r\n"
    ).encode()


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


def _fresh_openvmm_command(*_args: object, **_kwargs: object) -> list[str]:
    # A new list for every call, which the scenario extends with its policy.
    return ["openvmm"]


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


class MicrovmTestParserTests(unittest.TestCase):
    def test_parser_defaults_to_all_correctness_scenarios(self):
        args = nvx.parse_args(["test-microvm", "--backend", "mshv"])

        self.assertIsNone(args.scenario)
        self.assertEqual(args.processors, [1, 2, 4, 8])
        self.assertEqual(args.guest, "alpine")
        self.assertIsNone(args.memory_mib)
        self.assertEqual(args.timeout, 60.0)
        self.assertIs(args.handler, microvm_tests.run)

    def test_parser_accepts_selected_scenarios_and_processors(self):
        args = nvx.parse_args(
            [
                "test-microvm",
                "--backend",
                "whp",
                "--scenario",
                "smp",
                "--processors",
                "2",
                "8",
                "--output-dir",
                "results",
            ]
        )

        self.assertEqual(args.scenario, ["smp"])
        self.assertEqual(args.processors, [2, 8])
        self.assertEqual(args.output_dir, Path("results"))

    def test_parser_accepts_ubuntu_guest_profile(self):
        args = nvx.parse_args(
            [
                "test-microvm",
                "--backend",
                "whp",
                "--guest",
                "ubuntu",
                "--scenario",
                "guest-boot",
            ]
        )

        self.assertEqual(args.guest, "ubuntu")
        self.assertIsNone(args.memory_mib)


class MicrovmCpuProfileTests(unittest.TestCase):
    def test_profile_reaches_cold_scenarios_but_not_the_fallback_probe(self):
        args = nvx.parse_args(
            ["test-microvm", "--backend", "kvm", "--cpu-profile", "host"]
        )
        self.assertEqual(args.cpu_profile, "host")
        with (
            patch.object(microvm_tests, "run_guest_script") as guest,
            patch.object(microvm_tests, "run_sandbox_lifecycle") as sandbox,
            patch.object(microvm_tests, "run_snapshot_core") as snapshot,
            patch.object(microvm_tests, "run_cpu_profile_fallback") as fallback,
        ):
            microvm_tests._run_scenarios(
                MagicMock(),
                args,
                (
                    "guest-boot",
                    "sandbox-lifecycle",
                    "snapshot-core",
                    "cpu-profile-fallback",
                ),
                descriptor=microvm_tests.guest_descriptor("alpine"),
                executable=Path("openvmm"),
                kernel=Path("kernel"),
                initrd=Path("initrd"),
                output_dir=Path("results"),
            )
        command = guest.call_args.args[0]
        self.assertEqual(command[command.index("--cpu-profile") + 1], "host")
        for scenario in (sandbox, snapshot):
            self.assertEqual(scenario.call_args.kwargs["cpu_profile"], "host")
        self.assertNotIn("cpu_profile", fallback.call_args.kwargs)
        restore = benchmark.snapshot_restore_command(
            Path("openvmm"), "kvm", Path("snap")
        )
        self.assertNotIn("--cpu-profile", restore)

    def test_public_launches_select_a_profile_and_restores_never_do(self):
        for arguments, expected in (
            (("run",), True),
            (("sandbox", "run"), True),
            (("sandbox", "provision"), True),
            (("snapshot", "capture", "base"), True),
            (("sandbox", "start"), False),
            (("sandbox", "exec"), False),
            (("snapshot", "restore", "base"), False),
            (("run", "--restore-snapshot", "base"), False),
        ):
            with (
                self.subTest(arguments=arguments),
                patch.object(nvx_cli, "require_binary", return_value=_FAKE_NVX),
            ):
                command = nvx_cli.command_line(arguments, cpu_profile="host")
            self.assertEqual("--cpu-profile" in command, expected)
            if expected:
                self.assertEqual(command[-2:], ["--cpu-profile", "host"])
        with patch.object(nvx_cli, "require_binary", return_value=_FAKE_NVX):
            command = nvx_cli.command_line(
                ("run", "--cpu-profile", "auto"), cpu_profile="host"
            )
        self.assertEqual(command.count("--cpu-profile"), 1)
        self.assertEqual(command[-1], "auto")

    def test_public_fixtures_forward_the_profile_to_creation_only(self):
        artifacts = managed_exec_tests.WorkloadArtifacts(
            Path("distro"), "layer-id", Path("scratch")
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            fixture = microvm_tests.SnapshotAcceptance(
                "kvm",
                timeout=10,
                output_dir=root,
                artifacts=artifacts,
                root=root,
                cpu_profile="host",
            )
            with (
                patch.object(nvx_cli, "require_binary", return_value=_FAKE_NVX),
                patch.object(
                    subprocess,
                    "run",
                    return_value=subprocess.CompletedProcess([], 0, b"", b""),
                ) as run,
                patch.object(fixture, "record"),
                patch.object(fixture, "save_evidence"),
            ):
                fixture.run_cli("provision", state=root)
                fixture.run_cli("start", state=root)
                fixture.nvx("capture", "snapshot", "capture", "base")
                fixture.nvx("restore", "snapshot", "restore", "base")
            self.assertEqual(
                ["--cpu-profile" in call.args[0] for call in run.call_args_list],
                [True, False, True, False],
            )


class PublicManagedExecAcceptanceTests(unittest.TestCase):
    def _run_acceptance(
        self,
        root: Path,
        *,
        bad_pwd_output: bool = False,
        malformed_outcome: bool = False,
        outcome_mutation: str | None = None,
        start_returncode: int = 0,
        stop_returncode: int = 0,
        default_environment: bytes = WORKLOAD_DEFAULT_ENVIRONMENT,
        layered_environment: bytes | None = None,
        working_environment: bytes | None = None,
        evidence_failure: bool = False,
        command_log: list[list[str]] | None = None,
    ) -> tuple[list[list[str]], list[dict[str, object]]]:
        distro = root / "ubuntu-distro.erofs"
        distro.write_bytes(b"distro")
        distro.with_name("ubuntu-distro.erofs.manifest.json").write_text(
            json.dumps({"uuid": "12345678-1234-1234-1234-123456789abc"}),
            encoding="utf-8",
        )
        scratch = root / "ubuntu-smoke-scratch.ext4"
        scratch.write_bytes(b"scratch")
        output_dir = root / "results"
        commands: list[list[str]] = command_log if command_log is not None else []
        options: list[dict[str, object]] = []
        real_copyfile = shutil.copyfile

        def artifact(name: str) -> Path:
            return {
                "ubuntu-distro.erofs": distro,
                "ubuntu-smoke-scratch.ext4": scratch,
            }[name]

        def require(path: Path, _description: str) -> Path:
            return path

        def copyfile(source: Path | str, destination: Path | str) -> Path | str:
            if (
                evidence_failure
                and Path(destination) == output_dir / "public-exec-openvmm.log"
            ):
                raise OSError("injected evidence failure")
            return real_copyfile(source, destination)

        def run(
            command: list[str], **kwargs: object
        ) -> subprocess.CompletedProcess[bytes]:
            commands.append(command)
            options.append(kwargs)
            operation = command[4]
            state = Path(command[command.index("--state-dir") + 1])
            if operation == "provision":
                state.mkdir(parents=True, exist_ok=True)
            if operation == "start":
                state.mkdir(parents=True, exist_ok=True)
                (state / "openvmm.log").write_text("bounded log\n", encoding="utf-8")
                if start_returncode:
                    return subprocess.CompletedProcess(
                        command, start_returncode, b"", b"start failed"
                    )
            if operation == "stop":
                return subprocess.CompletedProcess(
                    command, stop_returncode, b"", b"stop failed"
                )
            if operation == "deprovision":
                if stop_returncode:
                    return subprocess.CompletedProcess(
                        command,
                        1,
                        b"",
                        b"error[sandbox-running]: sandbox must be stopped before "
                        b"deprovision\n",
                    )
                shutil.rmtree(state)
            if operation != "exec":
                return subprocess.CompletedProcess(command, 0, b"", b"")

            cwd = command[command.index("--cwd") + 1] if "--cwd" in command else "/"
            timeout_ms = (
                command[command.index("--exec-timeout-ms") + 1]
                if "--exec-timeout-ms" in command
                else "0"
            )
            if not cwd.startswith("/"):
                return subprocess.CompletedProcess(
                    command,
                    1,
                    b"",
                    b"error[unsupported]: managed exec working directory must be an "
                    b"absolute path of at most 4096 bytes\n",
                )
            if int(timeout_ms) < 0 or int(timeout_ms) > 0xFFFFFFFF:
                return subprocess.CompletedProcess(
                    command,
                    2,
                    b"",
                    b"usage: nvx sandbox [{run,provision,start,exec,stop,"
                    b"deprovision}] [OPTIONS]\n"
                    b"nvx sandbox: error[argument-invalid]: argument "
                    b"--exec-timeout-ms: expected an ASCII decimal integer between 0 "
                    b"and 4294967295, not " + f'"{timeout_ms}"'.encode() + b"\n",
                )

            entrypoint = command[command.index("--entrypoint") + 1]
            stdout = b""
            stderr = b""
            returncode = 0
            category = "exit"
            if entrypoint == "/bin/pwd":
                stdout = (
                    b"x" * (managed_exec_tests.DIAGNOSTIC_LIMIT + 10)
                    if bad_pwd_output
                    else f"{cwd}\n".encode()
                )
            elif entrypoint == "/usr/bin/env":
                entries: list[str] | None = None
                if "--environment-file" in command:
                    environment_file = Path(
                        command[command.index("--environment-file") + 1]
                    )
                    entries = json.loads(environment_file.read_text(encoding="utf-8"))
                elif "--environment" in command:
                    entries = [
                        command[index + 1]
                        for index, value in enumerate(command)
                        if value == "--environment"
                    ]
                # Default and layered environments name the working directory in
                # PWD before any layered entry applies; a replacement controls it.
                if entries is None and "--cwd" not in command:
                    stdout = default_environment
                elif entries is None:
                    stdout = (
                        working_environment
                        if working_environment is not None
                        else _layered(default_environment, [f"PWD={cwd}"])
                    )
                elif "--inherit-default-environment" in command:
                    stdout = (
                        layered_environment
                        if layered_environment is not None
                        else _layered(
                            WORKLOAD_DEFAULT_ENVIRONMENT, [f"PWD={cwd}", *entries]
                        )
                    )
                else:
                    stdout = (
                        b"" if not entries else ("\n".join(entries) + "\n").encode()
                    )
            elif entrypoint == "/usr/bin/getent":
                stdout = b"nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n"
            elif entrypoint == "/bin/sleep":
                returncode = 124
                category = "timeout"
            elif cwd in ("/does-not-exist", "/etc/passwd", "/root"):
                returncode = 1
                stderr = (
                    b"error[exec-refused]: managed guest rejected exec "
                    b"(status=2, category=cwd-failed)\n"
                )
            elif entrypoint == "/bin/sh":
                stdout = b"public stdout"
                stderr = b"public stderr"
                returncode = 7

            if "--outcome-report" in command:
                report = Path(command[command.index("--outcome-report") + 1])
                payload: dict[str, object] = {
                    "schema_version": 1,
                    "operation_id": "1" * 32,
                    "outcome": {
                        "operation": "exec",
                        "category": category,
                        "status_code": True if malformed_outcome else returncode,
                    },
                }
                if outcome_mutation == "extra-top-level":
                    payload["extra"] = "unexpected"
                elif outcome_mutation == "missing-top-level":
                    del payload["operation_id"]
                elif outcome_mutation == "extra-outcome":
                    cast(dict[str, object], payload["outcome"])["extra"] = "unexpected"
                elif outcome_mutation == "missing-outcome":
                    del cast(dict[str, object], payload["outcome"])["category"]
                elif outcome_mutation == "float-schema":
                    payload["schema_version"] = 1.0
                elif outcome_mutation == "float-status":
                    cast(dict[str, object], payload["outcome"])["status_code"] = float(
                        returncode
                    )
                report.write_text(
                    json.dumps(payload),
                    encoding="utf-8",
                )
            return subprocess.CompletedProcess(command, returncode, stdout, stderr)

        with (
            patch.object(managed_exec_tests, "artifact_path", side_effect=artifact),
            patch.object(managed_exec_tests, "require_file", side_effect=require),
            patch.object(managed_exec_tests.subprocess, "run", side_effect=run),
            patch.object(managed_exec_tests.shutil, "copyfile", side_effect=copyfile),
            patch.object(
                managed_exec_tests.nvx_cli, "require_binary", return_value=Path("nvx")
            ),
        ):
            managed_exec_tests.run_managed_exec_configuration(
                "whp", timeout=2, output_dir=output_dir
            )
        return commands, options

    def test_public_acceptance_observes_full_cli_contract(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            commands, options = self._run_acceptance(root)
            records = json.loads(
                (root / "results" / "public-exec-checks.json").read_text(
                    encoding="utf-8"
                )
            )
            exit_outcome = json.loads(
                (root / "results" / "public-exec-exit-outcome.json").read_text(
                    encoding="utf-8"
                )
            )
            timeout_outcome = json.loads(
                (root / "results" / "public-exec-timeout-outcome.json").read_text(
                    encoding="utf-8"
                )
            )

        exec_commands = [command for command in commands if command[4] == "exec"]
        self.assertTrue(
            all(
                command[:4] == ["nvx", "--root", str(nvx_cli.ROOT), "sandbox"]
                for command in commands
            )
        )
        self.assertTrue(
            all(
                option
                == {
                    "cwd": BuildConstants.REPO_ROOT,
                    "capture_output": True,
                    "timeout": 12,
                }
                for option in options
            )
        )
        state_directories = {
            command[command.index("--state-dir") + 1] for command in commands
        }
        self.assertEqual(len(state_directories), 1)
        self.assertTrue(
            any(
                "--cwd" in command and command[command.index("--cwd") + 1] == "relative"
                for command in exec_commands
            )
        )
        for value in ("-1", str(0x100000000)):
            self.assertTrue(
                any(
                    "--exec-timeout-ms" in command
                    and command[command.index("--exec-timeout-ms") + 1] == value
                    for command in exec_commands
                )
            )
        self.assertTrue(any("--outcome-report" in command for command in exec_commands))
        self.assertTrue(
            any("--inherit-default-environment" in command for command in exec_commands)
        )
        self.assertEqual(
            [record["operation"] for record in records[:2]], ["provision", "start"]
        )
        self.assertEqual(records[-1]["operation"], "deprovision")
        self.assertTrue(all(record["state_exists"] for record in records[:-1]))
        self.assertFalse(records[-1]["state_exists"])
        self.assertTrue(all(isinstance(record.get("argv"), list) for record in records))
        recorded_argv = [value for record in records for value in record["argv"]]
        self.assertIn("<redacted>", recorded_argv)
        self.assertNotIn("SECOND=inline value", recorded_argv)
        self.assertNotIn("LAYERED=layered value", recorded_argv)
        self.assertEqual(exit_outcome["outcome"]["category"], "exit")
        self.assertEqual(exit_outcome["outcome"]["status_code"], 7)
        self.assertEqual(timeout_outcome["outcome"]["category"], "timeout")
        self.assertEqual(timeout_outcome["outcome"]["status_code"], 124)
        fixture_root = Path(state_directories.pop()).parent
        self.assertFalse(fixture_root.exists())

    def test_public_acceptance_rejects_unreadable_layer_manifest(self):
        with tempfile.TemporaryDirectory() as temporary:
            manifest = Path(temporary) / "ubuntu-distro.erofs.manifest.json"
            manifest.write_text("{", encoding="utf-8")
            paths = iter(
                (
                    Path(temporary) / "ubuntu-distro.erofs",
                    manifest,
                    Path(temporary) / "ubuntu-smoke-scratch.ext4",
                )
            )

            def artifact(_: str) -> Path:
                return next(paths)

            def require(path: Path, _: str) -> Path:
                return path

            with (
                patch.object(
                    managed_exec_tests,
                    "artifact_path",
                    side_effect=artifact,
                ),
                patch.object(
                    managed_exec_tests,
                    "require_file",
                    side_effect=require,
                ),
                self.assertRaisesRegex(
                    common.ScriptError, "invalid Ubuntu layer manifest"
                ),
            ):
                managed_exec_tests.run_managed_exec_configuration(
                    "whp", timeout=2, output_dir=Path(temporary) / "results"
                )

    def test_public_acceptance_preserves_test_and_cleanup_failures(self):
        commands: list[list[str]] = []
        fixture_root: Path | None = None
        try:
            with tempfile.TemporaryDirectory() as temporary:
                with self.assertRaisesRegex(
                    RuntimeError,
                    "unexpected output.*cleanup.*stop failed",
                ) as raised:
                    self._run_acceptance(
                        Path(temporary),
                        bad_pwd_output=True,
                        stop_returncode=9,
                        command_log=commands,
                    )
            fixture_root = Path(
                commands[0][commands[0].index("--state-dir") + 1]
            ).parent
            self.assertIn("10 bytes omitted", str(raised.exception))
            self.assertLess(
                len(str(raised.exception)), managed_exec_tests.DIAGNOSTIC_LIMIT + 512
            )
        finally:
            if fixture_root is None and commands:
                fixture_root = Path(
                    commands[0][commands[0].index("--state-dir") + 1]
                ).parent
            if fixture_root is not None and fixture_root.exists():
                shutil.rmtree(fixture_root)

    def test_public_acceptance_rejects_malformed_outcome_packet(self):
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError, "outcome has unexpected typed fields"
            ):
                self._run_acceptance(Path(temporary), malformed_outcome=True)

    def test_public_acceptance_rejects_outcome_shape_mutations(self):
        for mutation in (
            "extra-top-level",
            "missing-top-level",
            "extra-outcome",
            "missing-outcome",
            "float-schema",
            "float-status",
        ):
            with (
                self.subTest(mutation=mutation),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError, "outcome has unexpected typed fields"
                ):
                    self._run_acceptance(Path(temporary), outcome_mutation=mutation)

    def test_public_acceptance_rejects_default_environment_mutations(self):
        valid = {
            "PATH": "/usr/sbin:/usr/bin:/sbin:/bin",
            "TERM": "linux",
            "HOME": "/nonexistent",
            "USER": "nobody",
            "LOGNAME": "nobody",
            "SHLVL": "1",
            "PWD": "/",
            "nvx_workload_uid": "65534",
        }
        required_names = ("PATH", "TERM", "HOME", "USER", "LOGNAME", "PWD")
        mutations = [
            *[
                (f"wrong-{name}", {**valid, name: f"wrong-{value}"})
                for name, value in valid.items()
                if name in required_names
            ],
            *[
                (
                    f"missing-{missing}",
                    {name: value for name, value in valid.items() if name != missing},
                )
                for missing in required_names
            ],
            *[
                (f"leaked-{name}", {**valid, name: "leaked"})
                for name in (
                    "EMPTY",
                    "COMPLEX",
                    "SECOND",
                    "ORDER",
                    "LAYERED",
                )
            ],
        ]
        for mutation, environment in mutations:
            output = "".join(
                f"{name}={value}\n" for name, value in environment.items()
            ).encode()
            with (
                self.subTest(mutation=mutation),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError, "did not match workload defaults"
                ):
                    self._run_acceptance(Path(temporary), default_environment=output)

    def test_public_acceptance_allows_unrelated_bootstrap_environment(self):
        environment = (
            b"PATH=/usr/sbin:/usr/bin:/sbin:/bin\n"
            b"TERM=linux\nHOME=/nonexistent\nUSER=nobody\nLOGNAME=nobody\n"
            b"SHLVL=1\nPWD=/\nnvx_layer=distro\nnvx_workload_uid=65534\n"
            b"nvx_workload_gid=65534\nnvx_hostname=nvx\n"
        )
        with tempfile.TemporaryDirectory() as temporary:
            self._run_acceptance(Path(temporary), default_environment=environment)

    def test_public_acceptance_rejects_layered_environment_mutations(self):
        entries = ["LAYERED=layered value", "TERM=layered"]
        layered = _layered(WORKLOAD_DEFAULT_ENVIRONMENT, entries)
        mutations = {
            "replaced-defaults": ("\n".join(entries) + "\n").encode(),
            "kept-replaced-default": _layered(
                WORKLOAD_DEFAULT_ENVIRONMENT, entries[:1]
            ),
            "missing-entry": _layered(WORKLOAD_DEFAULT_ENVIRONMENT, entries[1:]),
            "wrong-entry": _layered(
                WORKLOAD_DEFAULT_ENVIRONMENT, ["LAYERED=other", "TERM=layered"]
            ),
            "leaked-earlier-entry": layered + b"SECOND=leaked\n",
        }
        for mutation, environment in mutations.items():
            with (
                self.subTest(mutation=mutation),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError, "did not layer entries over workload defaults"
                ):
                    self._run_acceptance(
                        Path(temporary), layered_environment=environment
                    )
        with tempfile.TemporaryDirectory() as temporary:
            self._run_acceptance(Path(temporary), layered_environment=layered)

    def test_public_acceptance_rejects_working_directory_environment_mutations(self):
        working = _layered(WORKLOAD_DEFAULT_ENVIRONMENT, ["PWD=/tmp"])
        mutations = {
            # With sandbox layers, the launch helper once left PWD at `/` (#373).
            "root-PWD": WORKLOAD_DEFAULT_ENVIRONMENT,
            "missing-PWD": working.replace(b"PWD=/tmp\n", b""),
            "replaced-defaults": b"PWD=/tmp\n",
        }
        for mutation, environment in mutations.items():
            with (
                self.subTest(mutation=mutation),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError, "did not point PWD at the working directory"
                ):
                    self._run_acceptance(
                        Path(temporary), working_environment=environment
                    )
        with tempfile.TemporaryDirectory() as temporary:
            self._run_acceptance(Path(temporary), working_environment=working)

    def test_evidence_failure_still_deprovisions_stopped_sandbox(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            commands: list[list[str]] = []
            with self.assertRaisesRegex(RuntimeError, "injected evidence failure"):
                self._run_acceptance(
                    root,
                    evidence_failure=True,
                    command_log=commands,
                )
            records = json.loads(
                (root / "results" / "public-exec-checks.json").read_text(
                    encoding="utf-8"
                )
            )

        self.assertIn("deprovision", [command[4] for command in commands])
        self.assertEqual(records[-1]["operation"], "deprovision")
        fixture_root = Path(commands[0][commands[0].index("--state-dir") + 1]).parent
        self.assertFalse(fixture_root.exists())

    def test_failed_start_deprovisions_safely_stopped_sandbox(self):
        with tempfile.TemporaryDirectory() as temporary:
            commands: list[list[str]] = []
            with self.assertRaisesRegex(RuntimeError, "start failed"):
                self._run_acceptance(
                    Path(temporary),
                    start_returncode=9,
                    command_log=commands,
                )

        self.assertIn("deprovision", [command[4] for command in commands])
        fixture_root = Path(commands[0][commands[0].index("--state-dir") + 1]).parent
        self.assertFalse(fixture_root.exists())

    def test_failed_stop_attempts_guarded_deprovision(self):
        with tempfile.TemporaryDirectory() as temporary:
            commands: list[list[str]] = []
            with self.assertRaisesRegex(
                RuntimeError,
                "stop failed.*sandbox must be stopped before deprovision.*"
                "managed fixture preserved for recovery",
            ) as raised:
                self._run_acceptance(
                    Path(temporary),
                    stop_returncode=9,
                    command_log=commands,
                )

        self.assertIn("deprovision", [command[4] for command in commands])
        fixture_root = Path(commands[0][commands[0].index("--state-dir") + 1]).parent
        self.assertIn(str(fixture_root), str(raised.exception))
        self.assertTrue((fixture_root / "state" / "openvmm.log").is_file())
        self.assertTrue((fixture_root / "scratch.ext4").is_file())
        shutil.rmtree(fixture_root)
        self.assertFalse(fixture_root.exists())


_LIFECYCLE_STATE_SCRIPT = 'printf \'%s\\n\' "$@" >"$0"'
_CliResult = tuple[int, bytes, bytes]
# Each part of a runtime identity, as nvx names it, its key in the runtime
# record, and the build provenance that names its digest, by its field.
_RUNTIME_PROVENANCE = (
    ("OpenVMM", "openvmm", "openvmm.provenance.json", "executable_sha256"),
    ("kernel", "kernel", "vmlinux.provenance.json", "kernel_sha256"),
    ("initramfs", "initramfs", "initramfs.provenance.json", "initramfs_sha256"),
)


class _FakeSandboxCli:
    """Emulates `nvx sandbox` and the OpenVMM processes that it starts.

    Each fault names one regression of the public lifecycle that the
    acceptance must detect.
    """

    def __init__(self, *faults: str) -> None:
        self.faults = set(faults)
        self.running: dict[int, bool] = {}
        self.endpoints: dict[int, str] = {}
        self.guest_files: dict[Path, dict[str, bytes]] = {}
        self.operations: list[str] = []
        self.capabilities: list[bytes] = []
        self.probed = False
        self.next_pid = 4000
        # Operations take effect one at a time, as the lifecycle lock makes
        # them, and without it, overlapping starts meet after their checks.
        self.lifecycle_lock = threading.Lock()
        self.race = threading.Barrier(2, timeout=1)

    def __call__(
        self, command: list[str], **_: object
    ) -> subprocess.CompletedProcess[bytes]:
        with (
            nullcontext()
            if "unserialized-starts" in self.faults
            else self.lifecycle_lock
        ):
            return self._dispatch(command)

    def _dispatch(self, command: list[str]) -> subprocess.CompletedProcess[bytes]:
        # The acceptance runs `nvx --root ROOT sandbox OPERATION`, under this
        # checkout, or under another artifact root, whose runtime identity may
        # differ from that of the sandbox's VM.
        position = command.index("sandbox")
        operation = command[position + 1]
        self.operations.append(operation)
        root = command[command.index("--root") + 1]
        values: dict[str, str] = (
            {} if root == os.fspath(nvx_cli.ROOT) else {"--root": root}
        )
        arguments: list[str] = []
        index = position + 2
        while index < len(command):
            if command[index].startswith("--arg="):
                arguments.append(command[index].removeprefix("--arg="))
                index += 1
            else:
                values[command[index]] = command[index + 1]
                index += 2
        state = Path(values["--state-dir"]) if "--state-dir" in values else None
        if (
            operation == "exec"
            and state is not None
            and (state / "config.json").is_file()
            and "exec-skips-lock" not in self.faults
        ):
            # Admission creates the exec lock before the exec finds the VM.
            (state / "exec.lock").touch()
        handlers: dict[
            str,
            Callable[[Path | None, dict[str, str], list[str]], _CliResult],
        ] = {
            "run": self._run,
            "provision": self._provision,
            "start": self._start,
            "exec": self._exec,
            "stop": self._stop,
            "deprovision": self._deprovision,
        }
        returncode, stdout, stderr = handlers[operation](state, values, arguments)
        return subprocess.CompletedProcess(command, returncode, stdout, stderr)

    @staticmethod
    def _error(code: str, message: str) -> _CliResult:
        return 1, b"", f"error[{code}]: {message}\n".encode()

    def _missing(self, state: Path) -> _CliResult | None:
        if not state.is_dir():
            return self._error(
                "sandbox-not-provisioned",
                f"sandbox state path is not a plain directory: {state}",
            )
        return None

    def _running(self, state: Path) -> tuple[dict[str, object], _CliResult | None]:
        refusal = self._missing(state)
        if refusal is not None:
            return {}, refusal
        if not (state / "runtime.json").is_file():
            return {}, self._error("sandbox-not-running", "sandbox is not running")
        runtime = json.loads((state / "runtime.json").read_text(encoding="utf-8"))
        if not self.running.get(runtime["process"]["pid"], False):
            # The transition that finds that OpenVMM exited clears its record.
            if "crash-keeps-runtime" not in self.faults:
                self._clear_runtime(state)
            return {}, self._error(
                "sandbox-exited",
                "sandbox runtime state is stale because the OpenVMM process is "
                "not running",
            )
        return runtime, None

    @staticmethod
    def _clear_runtime(state: Path) -> None:
        for name in ("control.capability", "control.sock", "runtime.json"):
            (state / name).unlink(missing_ok=True)

    def _differences(
        self, values: dict[str, str], runtime: dict[str, object]
    ) -> list[str]:
        """Returns the parts in which the runtime identity of the VM differs
        from that of the artifacts of the command's root, which nvx reads
        from their build provenance."""
        if "--root" not in values or "other-runtime-driven" in self.faults:
            return []
        recorded = cast(dict[str, str], runtime["runtime"])
        build = Path(values["--root"]) / "build"
        return [
            part
            for part, key, name, field in _RUNTIME_PROVENANCE
            if recorded[key]
            != "sha256:" + json.loads((build / name).read_text(encoding="utf-8"))[field]
        ]

    def _other_runtime(
        self, runtime: dict[str, object], parts: list[str]
    ) -> _CliResult:
        pid = cast(dict[str, object], runtime["process"])["pid"]
        return self._error(
            "runtime-mismatch",
            "sandbox runs under another runtime identity than these artifacts, "
            f"which differ in {', '.join(parts)}, so it is not driven: stop it to "
            f"terminate its OpenVMM process {pid} without a guest shutdown",
        )

    def _run(
        self, state: Path | None, values: dict[str, str], arguments: list[str]
    ) -> _CliResult:
        assert state is None
        assert values["--workload-user"] == sandbox_lifecycle_tests.UNAVAILABLE_IDENTITY
        assert arguments == ["init"]
        if "run-starts-workload" in self.faults:
            return (
                0,
                b">> openvmm\nNVX-UBUNTU-SANDBOX-PROFILE-OK uid=65534 gid=65534\n",
                b"",
            )
        # The guest refuses the identity before it is ready, as at a start.
        return (
            1,
            b">> openvmm\n",
            b"error[exited]: OpenVMM exited during startup: guest-exit status 125\n",
        )

    def _provision(
        self, state: Path | None, values: dict[str, str], _: list[str]
    ) -> _CliResult:
        assert state is not None
        if values.get("--workload-user") == "0:0":
            return (
                2,
                b"",
                b"nvx sandbox: error[argument-invalid]: argument --workload-user: "
                b"--workload-user UID must be between 1 and 4294967294\n",
            )
        if (state / "config.json").exists():
            return self._error("sandbox-provisioned", "sandbox is already provisioned")
        state.mkdir(parents=True, exist_ok=True)
        (state / "sandbox.lock").touch()
        (state / "config.json").write_text(
            json.dumps(
                {
                    "user": values.get("--workload-user", "65534:65534"),
                    "hypervisor": values["--hypervisor"],
                }
            ),
            encoding="utf-8",
        )
        return 0, b"", b""

    def _start(
        self, state: Path | None, values: dict[str, str], _: list[str]
    ) -> _CliResult:
        assert state is not None
        refusal = self._missing(state)
        if refusal is not None:
            return refusal
        runtime_path = state / "runtime.json"
        if runtime_path.exists() and "duplicate-start" not in self.faults:
            runtime = json.loads(runtime_path.read_text(encoding="utf-8"))
            if self.running.get(runtime["process"]["pid"], False):
                if parts := self._differences(values, runtime):
                    return self._other_runtime(runtime, parts)
                return self._error(
                    "sandbox-running",
                    "sandbox is already running or has stale runtime state",
                )
            # A start replaces the record of an OpenVMM that exited.
            self._clear_runtime(state)
        if "unserialized-starts" in self.faults:
            # Without the lock, both overlapping starts pass the check above
            # before either records its OpenVMM, and both launch one (#464).
            try:
                self.race.wait()
            except threading.BrokenBarrierError:
                self.race.reset()
            # Threads of one process cannot replace and remove the same files at
            # once on Windows, so the launches themselves take turns.
            with self.lifecycle_lock:
                return self._launch(state)
        return self._launch(state)

    def _launch(self, state: Path) -> _CliResult:
        (state / "outcome.json").unlink(missing_ok=True)
        with (state / "openvmm.log").open("a", encoding="utf-8", newline="\n") as log:
            if "noisy-log" in self.faults:
                log.write("noise\n" * 40_000)
            log.write("OpenVMM started\n")
        config = json.loads((state / "config.json").read_text(encoding="utf-8"))
        if config["user"] != "65534:65534":
            # The guest refuses the identity and powers off, and OpenVMM reports
            # its status before it exits.
            if "failed-start-kills-reporter" in self.faults:
                # OpenVMM ended while it published its report (issue #438).
                (state / ".tmpAbC123").write_text("{", encoding="utf-8")
            else:
                (state / "outcome.json").write_text(
                    json.dumps(
                        {
                            "schema_version": 1,
                            "outcome": sandbox_lifecycle_tests.MANAGED_REFUSAL,
                            "network_policy": {},
                            "teardown": {},
                        }
                    ),
                    encoding="utf-8",
                )
            if "failed-start-keeps-runtime" in self.faults:
                (state / "runtime.json").write_text("{}", encoding="utf-8")
            if "failed-start-hides-status" in self.faults:
                return self._error("endpoint-closed", "managed control endpoint closed")
            return self._error(
                "exited", "OpenVMM exited during startup: guest-exit status 125"
            )
        pid = self.next_pid
        self.next_pid += 1
        self.running[pid] = True
        endpoint = (
            f"//./pipe/openvmm-microvm-{pid}"
            if os.name == "nt"
            else str(state / "control.sock")
        )
        self.endpoints[pid] = endpoint
        if os.name != "nt":
            (state / "control.sock").touch()
        capability = os.urandom(32)
        self.capabilities.append(capability)
        (state / "control.capability").write_bytes(capability)
        (state / "runtime.json").write_text(
            json.dumps(
                {
                    "capability": list(capability),
                    "vmDir": str(state.resolve()),
                    "process": {"pid": pid, "startTime": pid * 7, "boot": "b" * 32},
                    "endpoint": endpoint,
                    "runtime": {
                        "openvmm": "sha256:" + "1" * 64,
                        "kernel": "sha256:" + "2" * 64,
                        "initramfs": "sha256:" + "3" * 64,
                        "compatibility": "nvx-boot-v5+nvxs-v1+nvx-microvm-v2-control-v2",
                    },
                }
            ),
            encoding="utf-8",
        )
        if "restart-loses-state" in self.faults:
            self.guest_files.pop(state, None)
        return 0, b"", b""

    def _exec(
        self, state: Path | None, values: dict[str, str], arguments: list[str]
    ) -> _CliResult:
        assert state is not None
        runtime, refusal = self._running(state)
        if refusal is not None:
            return refusal
        if parts := self._differences(values, runtime):
            return self._other_runtime(runtime, parts)
        report = (
            Path(values["--outcome-report"]) if "--outcome-report" in values else None
        )
        if (
            report is not None
            and report.exists()
            and "overwrite-report" not in self.faults
        ):
            return self._error(
                "outcome-report-exists", f"outcome report already exists: {report}"
            )
        files = self.guest_files.setdefault(state, {})
        entrypoint = values["--entrypoint"]
        returncode, category, stdout, stderr = 0, "exit", b"", b""
        if entrypoint == "/bin/sh" and arguments[:2] == ["-c", _LIFECYCLE_STATE_SCRIPT]:
            if "exec-loses-state" not in self.faults:
                files[arguments[2]] = "".join(
                    f"{argument}\n" for argument in arguments[3:]
                ).encode()
        elif entrypoint == "/bin/sh" and arguments[1].startswith("test ! -e "):
            returncode = int(arguments[1].removeprefix("test ! -e ") in files)
        elif entrypoint == "/bin/cat":
            if arguments[0] in files:
                stdout = files[arguments[0]]
            else:
                returncode, stderr = 1, b"cat: No such file or directory\n"
        elif entrypoint == "/bin/touch":
            files[arguments[0]] = b""
        elif entrypoint == sandbox_lifecycle_tests.PROBE:
            self.probed = True
            if "probe-interrupted" in self.faults:
                # SIGINT reaches the harness while it waits for the probe.
                raise KeyboardInterrupt
            if "probe-fails" in self.faults:
                returncode = 1
                stderr = b"NVX-UBUNTU-SANDBOX-FAIL: the workload shares a namespace\n"
            else:
                if arguments != ["init", "entry"]:
                    raise AssertionError(f"unexpected probe arguments {arguments}")
                stdout = (
                    b"NVX-UBUNTU-SANDBOX-PROFILE-OK uid=65534 gid=65534\n"
                    + b"NVX-UBUNTU-SANDBOX-ENTRY-OK\n"
                    + b"NVX-UBUNTU-SANDBOX-OK uid=65534 gid=65534\n"
                )
        elif entrypoint == "/usr/bin/head":
            size = int(arguments[1])
            if "capped-output" in self.faults:
                # The guest killed the workload at version 1's bound.
                returncode, category = 125, "output-limit"
                size = 1024 * 1024
            elif "short-output" in self.faults:
                size -= 32 * 1024
            stdout = bytes(size)
        elif entrypoint != "/bin/true":
            raise AssertionError(f"unexpected workload {entrypoint}")
        if report is not None:
            report.write_text(
                json.dumps(
                    {
                        "schema_version": 1,
                        "operation_id": "a" * 32,
                        "outcome": {
                            "operation": "exec",
                            "category": category,
                            "status_code": returncode,
                        },
                    }
                ),
                encoding="utf-8",
            )
        return returncode, stdout, stderr

    def _stop(
        self, state: Path | None, values: dict[str, str], _: list[str]
    ) -> _CliResult:
        assert state is not None
        runtime, refusal = self._running(state)
        if refusal is not None:
            return refusal
        if parts := self._differences(values, runtime):
            return self._terminate_other_runtime(state, runtime, parts)
        pid = cast(int, cast(dict[str, object], runtime["process"])["pid"])
        if "stop-leaks-process" not in self.faults:
            self.terminate(pid)
        (state / "runtime.json").unlink()
        if "stop-leaks-capability" not in self.faults:
            (state / "control.capability").unlink()
        (state / "control.sock").unlink(missing_ok=True)
        config = json.loads((state / "config.json").read_text(encoding="utf-8"))
        teardown = {name: True for name in microvm_tests.OUTCOME_TEARDOWN_FIELDS}
        if "stop-reports-incomplete-teardown" in self.faults:
            teardown["vm_stopped"] = False
        if "stop-reports-partial-teardown" in self.faults:
            # Every step that it names completed, but it names one of seven.
            teardown = {"vm_stopped": True}
        (state / "outcome.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "instance_id": "22" * 16,
                    "backend": (
                        "auto"
                        if "stop-reports-another-backend" in self.faults
                        else config["hypervisor"]
                    ),
                    "outcome": sandbox_lifecycle_tests.MANAGED_SUCCESS,
                    "network_policy": {
                        "status": (
                            "applied"
                            if "stop-reports-a-network-policy" in self.faults
                            else "not-requested"
                        )
                    },
                    "teardown": teardown,
                }
            ),
            encoding="utf-8",
        )
        return 0, b"", b""

    def _terminate_other_runtime(
        self, state: Path, runtime: dict[str, object], parts: list[str]
    ) -> _CliResult:
        # A VM of another runtime identity is asked nothing: its OpenVMM is
        # terminated, and publishes no outcome report.
        if "other-runtime-stop-refused" in self.faults:
            return self._other_runtime(runtime, parts)
        pid = cast(int, cast(dict[str, object], runtime["process"])["pid"])
        if "other-runtime-stop-leaks-process" not in self.faults:
            self.terminate(pid)
        if "other-runtime-stop-keeps-record" not in self.faults:
            self._clear_runtime(state)
        if "other-runtime-stop-is-silent" in self.faults:
            return 0, b"", b""
        return (
            0,
            b"",
            "warning: sandbox ran under another runtime identity than these "
            f"artifacts, which differ in {', '.join(parts)}: its OpenVMM process "
            f"{pid} was terminated without a guest shutdown\n".encode(),
        )

    def _deprovision(
        self, state: Path | None, _: dict[str, str], __: list[str]
    ) -> _CliResult:
        assert state is not None
        refusal = self._missing(state)
        if refusal is not None:
            return refusal
        runtime_path = state / "runtime.json"
        if runtime_path.is_file():
            runtime = json.loads(runtime_path.read_text(encoding="utf-8"))
            if self.running.get(runtime.get("process", {}).get("pid"), False):
                return self._error(
                    "sandbox-running", "sandbox must be stopped before deprovision"
                )
        if "cleanup-deprovision-fails" in self.faults and self.probed:
            return self._error("other", "injected deprovision failure")
        for name in (
            "launch.json",
            "runtime.json",
            "control.capability",
            "control.sock",
            "outcome.json",
            "openvmm.log",
            "config.json",
            "sandbox.lock",
            "exec.lock",
        ):
            (state / name).unlink(missing_ok=True)
        # The store owns the file in which OpenVMM stages its outcome report.
        for path in state.iterdir():
            if re.fullmatch(r"\.tmp[A-Za-z0-9]{6}", path.name):
                path.unlink(missing_ok=True)
        unknown = sorted(path.name for path in state.iterdir())
        if unknown and "deprovision-removes-foreign" not in self.faults:
            return self._error(
                "foreign-files",
                "sandbox state directory contains files not owned by NVX: "
                + ", ".join(unknown),
            )
        shutil.rmtree(state)
        self.guest_files.pop(state, None)
        return 0, b"", b""

    def processes(self, _: str) -> tuple[int, ...]:
        return tuple(sorted(pid for pid, running in self.running.items() if running))

    def endpoint_present(self, runtime: dict[str, object]) -> bool:
        return runtime["endpoint"] in self.endpoints.values()

    def terminate(self, pid: int) -> None:
        self.running[pid] = False
        self.endpoints.pop(pid, None)


class PublicSandboxLifecycleTests(unittest.TestCase):
    def test_runtime_reader_checks_the_exact_saved_vm_and_its_owned_files(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            state = root / "state"
            state.mkdir()
            (state / "config.json").write_text(
                json.dumps({"user": "65534:65534", "hypervisor": "whp"}),
                encoding="utf-8",
            )
            fake = _FakeSandboxCli()
            fake._launch(state)
            path = state / "runtime.json"
            saved = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(sandbox_lifecycle_tests.read_runtime(state), saved)
            other = root / "other"
            other.mkdir()
            old = {
                name: value
                for name, value in saved.items()
                if name not in ("capability", "vmDir")
            } | {"format": 4, "launch": "1" * 32}
            mismatched = saved["capability"].copy()
            mismatched[0] ^= 1
            for record, message in (
                (old, "unexpected fields"),
                (saved | {"vmDir": str(other)}, "another VM directory"),
                (saved | {"capability": [0] * 31}, "invalid capability"),
                (saved | {"capability": mismatched}, "differs from its owned file"),
            ):
                with self.subTest(message=message):
                    path.write_text(json.dumps(record), encoding="utf-8")
                    with self.assertRaisesRegex(RuntimeError, message):
                        sandbox_lifecycle_tests.read_runtime(state)

    EXPECTED_OPERATIONS = [
        # Identity admission.
        "provision",
        "run",
        "provision",
        "start",
        "deprovision",
        # Every operation fails before provision.
        "start",
        "exec",
        "stop",
        "deprovision",
        # Provision, and the operations that need a running sandbox.
        "provision",
        "provision",
        "exec",
        "stop",
        # A running sandbox.
        "start",
        "start",
        "exec",
        "exec",
        "exec",
        "exec",
        "exec",
        "exec",
        "deprovision",
        "exec",
        # Stop, and the operations that need a running sandbox.
        "stop",
        "exec",
        "stop",
        # Restart with overlapping starts.
        "start",
        "start",
        "exec",
        # The CLI of another runtime identity refuses to drive the VM, which
        # the CLI that started it still drives, and its stop terminates it.
        "exec",
        "start",
        "deprovision",
        "exec",
        "stop",
        "stop",
        # Start again, then a crash, which the next transition reports.
        "start",
        "exec",
        "stop",
        # Deprovision.
        "deprovision",
        "deprovision",
        "exec",
    ]

    # The checkout's build provenance, which names the identities that the
    # fake CLI records for the VMs that it starts.
    PROVENANCE = {
        name: {"format": 1, field: digit * 64}
        for (_, _, name, field), digit in zip(_RUNTIME_PROVENANCE, "123", strict=True)
    }

    def _run(self, root: Path, fake: _FakeSandboxCli) -> Path:
        distro = root / "ubuntu-distro.erofs"
        distro.write_bytes(b"distro")
        template = root / "ubuntu-smoke-scratch.ext4"
        template.write_bytes(bytes(4096))
        artifacts = managed_exec_tests.WorkloadArtifacts(
            distro, "12345678-1234-1234-1234-123456789abc", template
        )
        output_dir = root / "results"
        mkdtemp = tempfile.mkdtemp

        def fixture(prefix: str) -> str:
            return mkdtemp(prefix=prefix, dir=root)

        with (
            patch.object(
                sandbox_lifecycle_tests,
                "load_workload_artifacts",
                return_value=artifacts,
            ),
            patch.object(
                sandbox_lifecycle_tests.tempfile, "mkdtemp", side_effect=fixture
            ),
            patch.object(sandbox_lifecycle_tests.subprocess, "run", side_effect=fake),
            patch.object(
                sandbox_lifecycle_tests,
                "read_build_provenance",
                return_value=self.PROVENANCE,
            ),
            patch.object(
                sandbox_lifecycle_tests.nvx_cli,
                "require_binary",
                return_value=Path("nvx"),
            ),
            patch.object(
                sandbox_lifecycle_tests,
                "openvmm_processes",
                side_effect=fake.processes,
            ),
            patch.object(
                sandbox_lifecycle_tests,
                "control_endpoint_present",
                side_effect=fake.endpoint_present,
            ),
            patch.object(
                sandbox_lifecycle_tests,
                "terminate_process",
                side_effect=fake.terminate,
            ),
            # The fake's processes end at once, and name no process of this host.
            patch.object(
                sandbox_lifecycle_tests, "openvmm_threads_remain", return_value=False
            ),
        ):
            sandbox_lifecycle_tests.run_sandbox_lifecycle(
                "whp", timeout=2, output_dir=output_dir
            )
        return output_dir

    def test_acceptance_drives_the_complete_public_lifecycle(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            fake = _FakeSandboxCli()
            output_dir = self._run(root, fake)
            checks = json.loads(
                (output_dir / "sandbox-lifecycle-checks.json").read_text(
                    encoding="utf-8"
                )
            )
            evidence = {path.name: path.read_bytes() for path in output_dir.iterdir()}
            fixtures = list(root.glob("nvx-public-lifecycle-*"))

        self.assertEqual(fake.operations, self.EXPECTED_OPERATIONS)
        self.assertEqual(fixtures, [])
        self.assertFalse(any(fake.running.values()))
        self.assertEqual(
            set(evidence),
            {
                "sandbox-lifecycle-checks.json",
                "sandbox-lifecycle-identity-run.log",
                "sandbox-lifecycle-identity-openvmm.log",
                "sandbox-lifecycle-identity-outcome.json",
                "sandbox-lifecycle-runtime.json",
                "sandbox-lifecycle-probe.log",
                "sandbox-lifecycle-streamed-output-outcome.json",
                "sandbox-lifecycle-outcome.json",
                "sandbox-lifecycle-openvmm.log",
            },
        )
        self.assertEqual(
            [record["operation"] for record in checks], self.EXPECTED_OPERATIONS
        )
        for record in checks:
            self.assertEqual(
                set(record),
                {
                    "operation",
                    "argv",
                    "expected_returncode",
                    "returncode",
                    "error_code",
                    "stdout_bytes",
                    "stderr_bytes",
                    "state_entries",
                },
            )
        # Managed arguments keep their whitespace.
        self.assertTrue(
            any(
                [
                    f"--arg={argument}"
                    for argument in sandbox_lifecycle_tests.STATE_ARGUMENTS
                ]
                == record["argv"][-3:]
                for record in checks
            )
        )
        # The bounded reports hold neither workload output nor the capability.
        self.assertNotIn(
            b"NVX-UBUNTU-SANDBOX", evidence["sandbox-lifecycle-checks.json"]
        )
        for capability in fake.capabilities:
            for content in evidence.values():
                self.assertNotIn(capability, content)
                self.assertNotIn(capability.hex().encode(), content)
        saved_evidence = json.loads(evidence["sandbox-lifecycle-runtime.json"])
        self.assertNotIn("capability", saved_evidence)
        self.assertIn(
            saved_evidence["capabilitySha256"],
            [
                hashlib.sha256(capability).hexdigest()
                for capability in fake.capabilities
            ],
        )
        self.assertIn(
            b"NVX-UBUNTU-SANDBOX-ENTRY-OK", evidence["sandbox-lifecycle-probe.log"]
        )

    def test_acceptance_detects_lifecycle_regressions(self):
        regressions = {
            "run-starts-workload": "run returned 0, expected 1",
            "failed-start-keeps-runtime": (
                "after a refused managed start: the state directory holds "
                "['config.json', 'openvmm.log', 'outcome.json', 'runtime.json', "
                "'sandbox.lock']"
            ),
            "failed-start-hides-status": (
                "start returned 1, expected 1 with error 'exited' naming 'guest-exit'"
            ),
            # OpenVMM ended while it published its report (#438), which left
            # only the report's staging file.
            "failed-start-kills-reporter": (
                "the refused managed start published no outcome report"
            ),
            "duplicate-start": "start returned 0, expected 1",
            "exec-loses-state": "the state-reading request returned status 1",
            "probe-fails": "exec returned 1, expected 0",
            "capped-output": "exec returned 125, expected 0",
            "short-output": "the streamed output forwarded 2064384 stdout",
            "overwrite-report": "exec returned 0, expected 1",
            "stop-leaks-capability": "after stop: the state directory holds",
            "stop-leaks-process": "OpenVMM still runs after stop",
            "stop-reports-another-backend": "the managed report names backend 'auto'",
            "stop-reports-a-network-policy": (
                "the managed report has network policy status 'applied'"
            ),
            "stop-reports-incomplete-teardown": (
                "the managed report has incomplete teardown"
            ),
            "stop-reports-partial-teardown": (
                "the managed report has incomplete teardown: {'vm_stopped': True}"
            ),
            "restart-loses-state": "the restarted sandbox's state returned status 1",
            "unserialized-starts": "overlapping public starts returned status 0",
            "other-runtime-driven": "exec returned 0, expected 1",
            "other-runtime-stop-refused": "stop returned 1, expected 0",
            "other-runtime-stop-is-silent": (
                "the stop of another runtime printed stdout='', stderr=''"
            ),
            "other-runtime-stop-leaks-process": (
                "OpenVMM still runs after the stop of another runtime"
            ),
            "other-runtime-stop-keeps-record": (
                "after the stop of another runtime: the state directory holds"
            ),
            "crash-keeps-runtime": (
                "after exec of a crashed sandbox: the state directory holds"
            ),
            "exec-skips-lock": (
                "after exec before start: the state directory holds "
                "['config.json', 'sandbox.lock'], expected "
                "['config.json', 'exec.lock', 'sandbox.lock']"
            ),
            "deprovision-removes-foreign": "deprovision returned 0, expected 1",
        }
        for fault, message in regressions.items():
            with (
                self.subTest(fault=fault),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                fake = _FakeSandboxCli(fault)
                with self.assertRaisesRegex(RuntimeError, re.escape(message)):
                    self._run(root, fake)
                # Cleanup ends every OpenVMM process and removes the fixture.
                self.assertFalse(any(fake.running.values()))
                self.assertEqual(list(root.glob("nvx-public-lifecycle-*")), [])
                self.assertTrue(
                    (root / "results" / "sandbox-lifecycle-checks.json").is_file()
                )

    def test_evidence_keeps_the_end_of_long_logs(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = self._run(Path(temporary), _FakeSandboxCli("noisy-log"))
            log = (output_dir / "sandbox-lifecycle-openvmm.log").read_bytes()

        limit = sandbox_lifecycle_tests.EVIDENCE_LIMIT
        header, separator, tail = log.partition(b"\n")
        self.assertRegex(header, rb"^\.\.\. \(\d+ earlier bytes omitted\)$")
        self.assertEqual(separator, b"\n")
        self.assertEqual(len(tail), limit)
        self.assertTrue(tail.endswith(b"noise\nOpenVMM started\n"))

    def test_bounded_evidence_keeps_the_end_of_its_data(self):
        bounded = sandbox_lifecycle_tests.bounded_evidence
        limit = sandbox_lifecycle_tests.EVIDENCE_LIMIT
        self.assertEqual(bounded(b"short"), b"short")
        self.assertEqual(
            bounded(b"a" * 10 + b"b" * limit),
            b"... (10 earlier bytes omitted)\n" + b"b" * limit,
        )
        self.assertEqual(bounded(b"tail", 7), b"... (7 earlier bytes omitted)\ntail")

    def test_failed_cleanup_preserves_the_fixture(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            fake = _FakeSandboxCli("probe-fails", "cleanup-deprovision-fails")
            with self.assertRaisesRegex(
                RuntimeError,
                "(?s)exec returned 1, expected 0.*fixture preserved for recovery",
            ) as raised:
                self._run(root, fake)
            fixtures = list(root.glob("nvx-public-lifecycle-*"))

            self.assertEqual(len(fixtures), 1)
            self.assertIn(str(fixtures[0]), str(raised.exception))
            self.assertTrue((fixtures[0] / "state" / "config.json").is_file())
            self.assertFalse(any(fake.running.values()))
            self.assertTrue(
                (root / "results" / "sandbox-lifecycle-openvmm.log").is_file()
            )

    def test_an_interrupted_acceptance_stops_its_sandboxes(self):
        # A cancelled CI job interrupts the harness (#946), which stops the
        # sandboxes that the acceptance started, as a failure does, and still
        # reports the interruption, not a failure.
        for faults, preserved in (
            (("probe-interrupted",), False),
            (("probe-interrupted", "cleanup-deprovision-fails"), True),
        ):
            with (
                self.subTest(faults=faults),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                fake = _FakeSandboxCli(*faults)
                stderr = io.StringIO()
                with (
                    redirect_stderr(stderr),
                    self.assertRaises(KeyboardInterrupt),
                ):
                    self._run(root, fake)
                fixtures = list(root.glob("nvx-public-lifecycle-*"))

                # The cleanup stopped and deprovisioned the running sandbox.
                self.assertEqual(fake.operations[-3:], ["exec", "stop", "deprovision"])
                self.assertFalse(any(fake.running.values()))
                self.assertEqual(len(fixtures), int(preserved))
                self.assertTrue(
                    (root / "results" / "sandbox-lifecycle-checks.json").is_file()
                )
                if preserved:
                    self.assertIn(str(fixtures[0]), stderr.getvalue())
                    self.assertRegex(
                        stderr.getvalue(),
                        "^warning: cleanup after the interruption: .*"
                        "fixture preserved for recovery",
                    )
                else:
                    self.assertEqual(stderr.getvalue(), "")

    def test_kill_ends_the_recorded_process(self):
        child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])

        def processes(marker: str) -> tuple[int, ...]:
            # The scan finds the child under its fixture's name while it runs.
            self.assertEqual(marker, "nvx-public-lifecycle-kill")
            return (child.pid,) if child.poll() is None else ()

        start_time = 1
        if sys.platform != "win32":
            stat = Path(f"/proc/{child.pid}/stat").read_bytes()
            start_time = int(stat[stat.rindex(b")") + 1 :].split()[19])
        runtime: dict[str, object] = {
            "format": 4,
            "process": {"pid": child.pid, "startTime": start_time, "boot": "b" * 32},
            "endpoint": "unused",
        }
        try:
            with patch.object(
                sandbox_lifecycle_tests, "openvmm_processes", side_effect=processes
            ):
                self.assertTrue(
                    sandbox_lifecycle_tests.openvmm_running(
                        runtime, "nvx-public-lifecycle-kill"
                    )
                )
                sandbox_lifecycle_tests.kill_openvmm(
                    runtime, 30, "nvx-public-lifecycle-kill"
                )
                self.assertFalse(
                    sandbox_lifecycle_tests.openvmm_running(
                        runtime, "nvx-public-lifecycle-kill"
                    )
                )
                self.assertFalse(
                    sandbox_lifecycle_tests.openvmm_threads_remain(runtime)
                )
            self.assertNotEqual(child.wait(timeout=30), 0)
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=30)

    @unittest.skipIf(sys.platform == "win32", "Windows has no /proc")
    def test_a_killed_openvmm_runs_until_its_last_thread_exits(self):
        # As nvx tells, a process runs while a thread of it remains, even
        # once its main thread is a zombie, whose command line is empty.
        runtime: dict[str, object] = {
            "process": {"pid": 4242, "startTime": 99, "boot": "b" * 32}
        }

        def stat(state: str, start_time: int) -> bytes:
            fields = [state, *["0"] * 18, str(start_time), *["0"] * 30]
            return b"4242 (open vmm) " + " ".join(fields).encode()

        for line, threads, remain in (
            (stat("S", 99), 40, True),
            (stat("Z", 99), 3, True),
            (stat("Z", 99), 1, False),
            (stat("X", 99), 1, False),
            # Another process has the ID.
            (stat("S", 100), 40, False),
        ):
            with (
                self.subTest(line=line, threads=threads),
                patch.object(Path, "read_bytes", return_value=line),
                patch.object(
                    sandbox_lifecycle_tests.os, "listdir", return_value=["t"] * threads
                ),
            ):
                self.assertEqual(
                    sandbox_lifecycle_tests.openvmm_threads_remain(runtime), remain
                )
        with patch.object(Path, "read_bytes", side_effect=FileNotFoundError):
            self.assertFalse(sandbox_lifecycle_tests.openvmm_threads_remain(runtime))

    def test_control_endpoint_presence_follows_the_endpoint(self):
        if sys.platform == "win32":
            from multiprocessing.connection import Listener

            name = f"openvmm-microvm-test-{os.getpid()}"
            runtime: dict[str, object] = {"endpoint": f"//./pipe/{name}"}
            listener = Listener(rf"\\.\pipe\{name}", family="AF_PIPE")
            try:
                self.assertTrue(
                    sandbox_lifecycle_tests.control_endpoint_present(runtime)
                )
            finally:
                listener.close()
            self.assertFalse(sandbox_lifecycle_tests.control_endpoint_present(runtime))
            return
        with tempfile.TemporaryDirectory() as temporary:
            endpoint = Path(temporary) / "control.sock"
            runtime = {"endpoint": str(endpoint)}
            self.assertFalse(sandbox_lifecycle_tests.control_endpoint_present(runtime))
            endpoint.touch()
            self.assertTrue(sandbox_lifecycle_tests.control_endpoint_present(runtime))

    @unittest.skipUnless(sys.platform == "linux", "scans the Linux process table")
    def test_process_scan_finds_openvmm_processes_naming_the_fixture(self):
        shell = shutil.which("sh")
        assert shell is not None
        with tempfile.TemporaryDirectory() as temporary:
            openvmm = Path(temporary) / "openvmm"
            shutil.copyfile(shell, openvmm)
            openvmm.chmod(0o755)
            # The shell blocks in its read builtin, so it starts no other
            # process and keeps its arguments.
            child = subprocess.Popen(
                [str(openvmm), "-c", "read -r line", "nvx-public-lifecycle-scan"],
                stdin=subprocess.PIPE,
            )
            try:
                deadline = time.monotonic() + 30
                while child.pid not in sandbox_lifecycle_tests.openvmm_processes(
                    "nvx-public-lifecycle-scan"
                ):
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.05)
                self.assertEqual(
                    sandbox_lifecycle_tests.openvmm_processes("nvx-other-fixture"), ()
                )
            finally:
                child.kill()
                child.wait(timeout=30)
                if child.stdin is not None:
                    child.stdin.close()


class _FakeProxySandboxCli(_FakeSandboxCli):
    """Emulates `nvx sandbox` with the scenario's open and proxy-only
    networks, and the guest's probes, whose traffic reaches the host's
    listeners as OpenVMM would carry it: from the gateway to host loopback,
    and elsewhere unchanged.

    The open network lets every probe through unless an `open-blocks-NAME`
    fault names it, and the proxy-only network lets none through unless a
    fault names it: `leaks-NAME` connects and reports the connection, and
    `hides-NAME` connects or sends but reports what a denied probe reports.
    Each other fault names a regression of the planner or of the proxy that
    the acceptance must detect.
    """

    def __init__(self, *faults: str) -> None:
        super().__init__(*faults)
        # The network of each guest that probed, and the names of its probes.
        self.probe_runs: list[tuple[str, list[str]]] = []

    def _provision(
        self, state: Path | None, values: dict[str, str], _: list[str]
    ) -> _CliResult:
        gateway = sandbox_proxy_tests.GATEWAY
        proxy = values.get("--network-proxy")
        if proxy is None:
            assert values["--network-egress"] == "allow"
            assert values["--host-loopback"] == "allow"
            network = "open"
        elif (
            values["--network-egress"] != "deny" and "accepts-egress" not in self.faults
        ):
            return self._error(
                "unsupported",
                "a network proxy needs egress denied by default, since the proxy "
                "is the guest's only way out",
            )
        elif (
            not proxy.startswith(f"{gateway}:")
            and "accepts-other-address" not in self.faults
        ):
            return self._error(
                "unsupported",
                f"--network-proxy {proxy}: the address must be the guest's "
                f"gateway, {gateway}",
            )
        else:
            network = "proxy-only"
        result = super()._provision(state, values, _)
        if result[0] == 0:
            assert state is not None
            path = state / "config.json"
            config = json.loads(path.read_text(encoding="utf-8"))
            config["network"] = network
            path.write_text(json.dumps(config), encoding="utf-8")
        return result

    @staticmethod
    def _network(state: Path) -> str:
        config = json.loads((state / "config.json").read_text(encoding="utf-8"))
        return cast(str, config["network"])

    def _exec(
        self, state: Path | None, values: dict[str, str], arguments: list[str]
    ) -> _CliResult:
        assert state is not None
        _, refusal = self._running(state)
        if refusal is not None:
            return refusal
        assert values["--entrypoint"] == "/bin/sh"
        assert arguments[:3] == ["-c", sandbox_proxy_tests.PROBE_SCRIPT, "probe"]
        network = self._network(state)
        probes = arguments[5:]
        self.probe_runs.append((network, probes[1::4]))
        lines = [self._request(network, arguments[3], arguments[4])]
        for index in range(0, len(probes), 4):
            protocol, name, host, port = probes[index : index + 4]
            status = self._probe(network, protocol, name, host, int(port))
            lines.append(f"{name} {status}")
        return 0, "".join(f"{line}\n" for line in lines).encode(), b""

    def _request(self, network: str, proxy: str, target: str) -> str:
        if network == "proxy-only" and "proxy-unreachable" in self.faults:
            return "proxy 1 wget: can't connect to remote host: Connection refused"
        gateway, _, port = proxy.removeprefix("http://").rpartition(":")
        assert gateway == sandbox_proxy_tests.GATEWAY
        if "direct-request" in self.faults:
            target = "/probe"
        with socket.create_connection(("127.0.0.1", int(port)), timeout=2) as client:
            client.sendall(
                f"GET {target} HTTP/1.1\r\nHost: nvx-proxy-only.invalid\r\n"
                "Connection: close\r\n\r\n".encode()
            )
            response = b""
            while chunk := client.recv(4096):
                response += chunk
        body = response.partition(b"\r\n\r\n")[2].decode()
        return f"proxy 0 {body}"

    def _probe(
        self, network: str, protocol: str, name: str, host: str, port: int
    ) -> int:
        denied = 1 if protocol == "tcp" else 0
        hidden = network == "proxy-only" and f"hides-{name}" in self.faults
        if network == "open":
            reached = f"open-blocks-{name}" not in self.faults
        else:
            reached = hidden or f"leaks-{name}" in self.faults
        if not reached:
            return denied
        destination = {
            sandbox_proxy_tests.GATEWAY: "127.0.0.1",
            sandbox_proxy_tests.GATEWAY_IPV6: "::1",
        }.get(host, host)
        family = socket.AF_INET6 if ":" in destination else socket.AF_INET
        if protocol == "udp":
            with socket.socket(family, socket.SOCK_DGRAM) as sender:
                sender.sendto(f"{name}\n".encode(), (destination, port))
        else:
            with socket.create_connection((destination, port), timeout=2):
                pass
        return denied if hidden else 0

    def _stop(
        self, state: Path | None, values: dict[str, str], _: list[str]
    ) -> _CliResult:
        result = super()._stop(state, values, _)
        if result[0] == 0:
            assert state is not None
            network = self._network(state)
            path = state / "outcome.json"
            report = json.loads(path.read_text(encoding="utf-8"))
            policy = dict(
                sandbox_proxy_tests.OPEN_NETWORK_POLICY
                if network == "open"
                else sandbox_proxy_tests.NETWORK_POLICY
            )
            if network == "proxy-only" and "stop-reports-allowed-egress" in self.faults:
                policy["mode"] = "allow-all"
            report["network_policy"] = policy
            path.write_text(json.dumps(report), encoding="utf-8")
        return result


class PublicSandboxProxyOnlyTests(unittest.TestCase):
    # A loopback address stands in for the host's own address, which a test
    # cannot rely on.
    HOST_ADDRESS = "127.0.0.2"
    PROBES = ["gateway-port", "gateway-udp", "host-address"]
    EXPECTED_OPERATIONS = [
        # The planner refuses a proxy beside allowed egress, and one at an
        # address other than the gateway.
        "provision",
        "provision",
        # The open network, whose guest reaches every destination.
        "provision",
        "start",
        "exec",
        "stop",
        "deprovision",
        # The proxy-only network, whose guest reaches only the proxy.
        "provision",
        "start",
        "exec",
        "stop",
        "deprovision",
    ]

    def _run(
        self, root: Path, fake: _FakeProxySandboxCli, *, ipv6: bool = False
    ) -> Path:
        distro = root / "ubuntu-distro.erofs"
        distro.write_bytes(b"distro")
        template = root / "ubuntu-smoke-scratch.ext4"
        template.write_bytes(bytes(4096))
        artifacts = managed_exec_tests.WorkloadArtifacts(
            distro, "12345678-1234-1234-1234-123456789abc", template
        )
        output_dir = root / "results"
        mkdtemp = tempfile.mkdtemp

        def fixture(prefix: str) -> str:
            return mkdtemp(prefix=prefix, dir=root)

        with (
            patch.object(
                sandbox_proxy_tests, "load_workload_artifacts", return_value=artifacts
            ),
            patch.object(sandbox_proxy_tests.tempfile, "mkdtemp", side_effect=fixture),
            patch.object(sandbox_lifecycle_tests.subprocess, "run", side_effect=fake),
            patch.object(
                sandbox_lifecycle_tests,
                "openvmm_processes",
                side_effect=fake.processes,
            ),
            patch.object(
                sandbox_lifecycle_tests,
                "control_endpoint_present",
                side_effect=fake.endpoint_present,
            ),
            patch.object(
                sandbox_lifecycle_tests,
                "terminate_process",
                side_effect=fake.terminate,
            ),
            patch.object(
                sandbox_proxy_tests, "host_address", return_value=self.HOST_ADDRESS
            ),
            patch.object(sandbox_proxy_tests, "ipv6_loopback", return_value=ipv6),
            patch.object(
                sandbox_lifecycle_tests.nvx_cli,
                "require_binary",
                return_value=Path("nvx"),
            ),
        ):
            sandbox_proxy_tests.run_sandbox_proxy_only(
                "kvm", timeout=2, output_dir=output_dir
            )
        return output_dir

    def test_acceptance_reaches_only_the_proxy(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            fake = _FakeProxySandboxCli()
            output_dir = self._run(root, fake)
            checks = json.loads(
                (output_dir / "sandbox-proxy-only-checks.json").read_text(
                    encoding="utf-8"
                )
            )
            evidence = {path.name: path.read_bytes() for path in output_dir.iterdir()}
            fixtures = list(root.glob("nvx-public-proxy-*"))

        self.assertEqual(fake.operations, self.EXPECTED_OPERATIONS)
        self.assertEqual(fixtures, [])
        self.assertFalse(any(fake.running.values()))
        self.assertEqual(
            fake.probe_runs, [("open", self.PROBES), ("proxy-only", self.PROBES)]
        )
        self.assertEqual(
            set(evidence),
            {
                "sandbox-proxy-only-checks.json",
                "sandbox-proxy-only-runtime.json",
                *(
                    f"sandbox-proxy-only-{network}-{name}"
                    for network in ("open", "proxy-only")
                    for name in (
                        "probe.log",
                        "proxy.log",
                        "outcome.json",
                        "openvmm.log",
                    )
                ),
            },
        )
        self.assertEqual(
            [record["operation"] for record in checks], self.EXPECTED_OPERATIONS
        )
        egress, address, open_network, proxy_only = (
            record["argv"][record["argv"].index("--net") :]
            for record in (checks[0], checks[1], checks[2], checks[7])
        )
        port = proxy_only[-1].rpartition(":")[2]
        network = [
            "--net",
            "192.0.2.2/24",
            "--network-profile",
            "portable",
            "--network-egress",
            "deny",
            "--host-loopback",
            "deny",
            "--network-proxy",
            f"192.0.2.1:{port}",
        ]
        self.assertEqual(proxy_only, network)
        self.assertEqual(open_network[:8], [*network[:5], "allow", network[6], "allow"])
        self.assertEqual(len(open_network), 8)
        self.assertEqual(egress, [*network[:5], "allow", *network[6:]])
        self.assertEqual(address, [*network[:9], f"198.51.100.1:{port}"])
        for name in ("open", "proxy-only"):
            self.assertEqual(
                evidence[f"sandbox-proxy-only-{name}-proxy.log"],
                b"GET http://nvx-proxy-only.invalid/probe HTTP/1.1\n",
            )
        self.assertEqual(
            evidence["sandbox-proxy-only-open-probe.log"],
            b"proxy 0 NVX-PROXY-ONLY-RESPONSE\n"
            b"gateway-port 0\ngateway-udp 0\nhost-address 0\n",
        )
        self.assertEqual(
            evidence["sandbox-proxy-only-proxy-only-probe.log"],
            b"proxy 0 NVX-PROXY-ONLY-RESPONSE\n"
            b"gateway-port 1\ngateway-udp 0\nhost-address 1\n",
        )

    @unittest.skipUnless(
        sandbox_proxy_tests.ipv6_loopback(), "IPv6 loopback is unavailable"
    )
    def test_acceptance_probes_the_gateway_over_ipv6(self):
        for faults, message in (
            ((), None),
            (
                ("open-blocks-gateway-ipv6",),
                "the gateway-ipv6 probe to fd00::c000:201 port",
            ),
            (("hides-gateway-ipv6",), "the gateway-ipv6 probe reached the host"),
        ):
            with (
                self.subTest(faults=faults),
                tempfile.TemporaryDirectory() as temporary,
            ):
                fake = _FakeProxySandboxCli(*faults)
                if message is None:
                    self._run(Path(temporary), fake, ipv6=True)
                else:
                    with self.assertRaisesRegex(RuntimeError, re.escape(message)):
                        self._run(Path(temporary), fake, ipv6=True)
                self.assertEqual(fake.probe_runs[-1][1][-1], "gateway-ipv6")
                self.assertFalse(any(fake.running.values()))

    def test_acceptance_detects_proxy_regressions(self):
        regressions = {
            "accepts-egress": "provision returned 0, expected 1",
            "accepts-other-address": "provision returned 0, expected 1",
            "open-blocks-gateway-udp": (
                "the gateway-udp probe did not reach the host at port"
            ),
            "open-blocks-host-address": "the host-address probe to 127.0.0.2 port",
            "proxy-unreachable": (
                "the guest of the proxy-only network did not reach the proxy"
            ),
            "direct-request": (
                "the test proxy received [b'GET /probe HTTP/1.1'] in the open network"
            ),
            "leaks-gateway-port": "the gateway-port probe to 192.0.2.1 port",
            "hides-gateway-port": "the gateway-port probe reached the host",
            "hides-gateway-udp": "the gateway-udp probe reached the host at port",
            "hides-host-address": "the host-address probe reached the host",
            "stop-reports-allowed-egress": "the managed report has network policy",
        }
        for fault, message in regressions.items():
            with (
                self.subTest(fault=fault),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                fake = _FakeProxySandboxCli(fault)
                with self.assertRaisesRegex(RuntimeError, re.escape(message)):
                    self._run(root, fake)
                # Cleanup ends every OpenVMM process and removes the fixture.
                self.assertFalse(any(fake.running.values()))
                self.assertEqual(list(root.glob("nvx-public-proxy-*")), [])
                self.assertTrue(
                    (root / "results" / "sandbox-proxy-only-checks.json").is_file()
                )

    def test_probe_script_reports_each_status(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        result = subprocess.run(
            [
                shell,
                "-c",
                'wget() { [ "$http_proxy" = http://192.0.2.1:8443 ] && '
                '[ "$*" = "-T 5 -qO- http://nvx-proxy-only.invalid/probe" ] && '
                "printf NVX-PROXY-ONLY-RESPONSE; }\n"
                'nc() { case "$*" in\n'
                '"-z -w 2 192.0.2.1 8444") return 1 ;;\n'
                '"-u -w 1 192.0.2.1 8443") read -r datagram; '
                '[ "$datagram" = gateway-udp ] ;;\n'
                "*) return 127 ;;\n"
                "esac; }\n" + sandbox_proxy_tests.PROBE_SCRIPT,
                "probe",
                "http://192.0.2.1:8443",
                sandbox_proxy_tests.PROXY_TARGET,
                *("tcp", "gateway-port", "192.0.2.1", "8444"),
                *("udp", "gateway-udp", "192.0.2.1", "8443"),
                *("tcp", "host-address", "198.51.100.7", "8443"),
            ],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout,
            "proxy 0 NVX-PROXY-ONLY-RESPONSE\n"
            "gateway-port 1\n"
            "gateway-udp 0\n"
            "host-address 127\n",
        )


class _ExitingProcess:
    """An OpenVMM process that exits with status 0 once its console ends."""

    pid = 123

    def __init__(self) -> None:
        self.exited = False

    def poll(self) -> int | None:
        return 0 if self.exited else None

    def wait(self, timeout: float | None = None) -> int:
        del timeout
        self.exited = True
        return 0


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


class _FakeRamUpperSandboxCli(_FakeSandboxCli):
    """Emulates `nvx sandbox --upper ram` and its guest: no scratch image,
    a distro layer alone, the RAM upper's token, and an upper that each start
    begins empty.

    Each fault names a regression of the planner, the guest, or the record
    that the acceptance must detect.
    """

    SMOKE_RUN = (
        b"NVX-UBUNTU-SANDBOX-PROFILE-OK uid=65534 gid=65534\n"
        + b"NVX-UBUNTU-SANDBOX-ENTRY-OK\n"
        + b"NVX-UBUNTU-SANDBOX-OK uid=65534 gid=65534\n"
    )

    def _command_line(self) -> str:
        upper = (
            "nvx_scratch=0xd0006000,ext4"
            if "declares-scratch" in self.faults
            else sandbox_ram_upper_tests.RAM_UPPER_TOKEN
        )
        return f"nvx_sandbox=1 nvx_layer=distro,0xd0003000,erofs {upper}"

    def _run(
        self, state: Path | None, values: dict[str, str], arguments: list[str]
    ) -> _CliResult:
        assert state is None
        assert values["--upper"] == "ram"
        assert values["--entrypoint"] == sandbox_lifecycle_tests.PROBE
        assert arguments == ["init", "entry"]
        blocks = f"--microvm-sandbox-block distro:file:{values['--layer']},ro"
        if "attaches-scratch" in self.faults:
            blocks += " --microvm-sandbox-block scratch:file:scratch.ext4"
        command = f">> openvmm {blocks}"
        if "uses-lifecycle" in self.faults:
            command += " --microvm-lifecycle managed"
        # OpenVMM writes its report in the run's own VM directory, and the run
        # forwards it.
        command += " --microvm-report /tmp/nvx-sandbox-run-0/outcome.json"
        report = Path(values["--outcome-report"])
        outcome = (
            {"operation": "run", "category": "guest-exit", "status_code": 1}
            if "run-reports-failure" in self.faults
            else sandbox_ram_upper_tests.RUN_SUCCESS
        )
        teardown = dict.fromkeys(microvm_tests.OUTCOME_TEARDOWN_FIELDS, True)
        if "partial-teardown" in self.faults:
            del teardown["virtiofs_released"]
        if "incomplete-teardown" in self.faults:
            teardown["openvmm_process_terminated"] = False
        if "drops-report" not in self.faults:
            report.write_text(
                json.dumps(
                    {
                        "backend": values["--hypervisor"],
                        "outcome": outcome,
                        "teardown": teardown,
                    }
                ),
                encoding="utf-8",
            )
        cap = 51 if "other-cap" in self.faults else 50
        user = "" if "drops-fixture" in self.faults else f" {values['--cmdline']}"
        command += (
            f" --cmdline '{self._command_line()} nvx_ram_upper_percent={cap}"
            f" nvx_sandbox=1 nvx_mode=managed nvx_identity=65534:65534{user}'\n"
        )
        output = b"" if "probe-fails" in self.faults else self.SMOKE_RUN
        return 0, command.encode() + output, b""

    def _provision(
        self, state: Path | None, values: dict[str, str], _: list[str]
    ) -> _CliResult:
        if "--scratch" in values and "accepts-scratch" not in self.faults:
            return self._error(
                "unsupported",
                "--upper ram and --scratch are mutually exclusive: an upper in RAM "
                "has no scratch image",
            )
        result = super()._provision(state, values, _)
        if result[0] == 0:
            assert state is not None
            path = state / "config.json"
            config = json.loads(path.read_text(encoding="utf-8"))
            _role, image, identity = values["--layer"].split(",")
            config.update(
                format=10,
                image={"format": "erofs", "path": image, "identity": identity},
                upper={"kind": "ram", "max_memory_percent": 50},
                scratch_binding=None,
            )
            if "records-scratch" in self.faults:
                config["upper"] = {"kind": "scratch", "path": "scratch.ext4"}
            if "records-old-format" in self.faults:
                config["format"] = 9
            if "records-other-cap" in self.faults:
                config["upper"]["max_memory_percent"] = 51
            path.write_text(json.dumps(config), encoding="utf-8")
        return result

    def _start(
        self, state: Path | None, values: dict[str, str], _: list[str]
    ) -> _CliResult:
        if "--upper" in values and "start-takes-upper" not in self.faults:
            return self._error(
                "unsupported", "--upper is only valid for sandbox run or provision"
            )
        result = super()._start(state, values, _)
        # A RAM upper begins empty at each start.
        if result[0] == 0 and state is not None and "keeps-state" not in self.faults:
            self.guest_files.pop(state, None)
        return result

    def _exec(
        self, state: Path | None, values: dict[str, str], arguments: list[str]
    ) -> _CliResult:
        assert state is not None
        state_path = sandbox_ram_upper_tests.STATE_PATH
        if values["--entrypoint"] != "/bin/sh" or arguments[1].startswith("test ! -e "):
            return super()._exec(state, values, arguments)
        _, refusal = self._running(state)
        if refusal is not None:
            return refusal
        script = arguments[1]
        if script == sandbox_ram_upper_tests.VIEW_SCRIPT:
            devices = "vda\nvdb\n" if "has-scratch-device" in self.faults else "vda\n"
            return 0, f"loop0\n{devices}{self._command_line()}\n".encode(), b""
        if script == f"printf 'kept in RAM\\n' >{state_path}":
            self.guest_files.setdefault(state, {})[state_path] = (
                sandbox_ram_upper_tests.STATE_CONTENT
            )
            return 0, b"", b""
        raise AssertionError(f"unexpected script {script!r}")


class PublicSandboxRamUpperTests(unittest.TestCase):
    EXPECTED_OPERATIONS = [
        # The planner refuses a scratch image beside a RAM upper, and an upper
        # outside run and provision.
        "provision",
        "start",
        # A run, which keeps no state.
        "run",
        # A managed sandbox: the probe, the guest's view, and a written and a
        # read file.
        "provision",
        "start",
        "exec",
        "exec",
        "exec",
        "exec",
        "stop",
        # Its next start begins with an empty upper.
        "start",
        "exec",
        "stop",
        "deprovision",
    ]

    def _run(self, root: Path, fake: _FakeRamUpperSandboxCli) -> Path:
        distro = root / "ubuntu-distro.erofs"
        distro.write_bytes(b"distro")
        template = root / "ubuntu-smoke-scratch.ext4"
        template.write_bytes(bytes(4096))
        artifacts = managed_exec_tests.WorkloadArtifacts(
            distro, "12345678-1234-1234-1234-123456789abc", template
        )
        output_dir = root / "results"
        mkdtemp = tempfile.mkdtemp

        def fixture(prefix: str) -> str:
            return mkdtemp(prefix=prefix, dir=root)

        with (
            patch.object(
                sandbox_ram_upper_tests,
                "load_workload_artifacts",
                return_value=artifacts,
            ),
            patch.object(
                sandbox_ram_upper_tests.tempfile, "mkdtemp", side_effect=fixture
            ),
            patch.object(sandbox_lifecycle_tests.subprocess, "run", side_effect=fake),
            patch.object(
                sandbox_lifecycle_tests.nvx_cli,
                "require_binary",
                return_value=Path("nvx"),
            ),
            patch.object(
                sandbox_lifecycle_tests,
                "openvmm_processes",
                side_effect=fake.processes,
            ),
            patch.object(
                sandbox_lifecycle_tests,
                "control_endpoint_present",
                side_effect=fake.endpoint_present,
            ),
            patch.object(
                sandbox_lifecycle_tests,
                "terminate_process",
                side_effect=fake.terminate,
            ),
            patch.object(
                sandbox_lifecycle_tests, "openvmm_threads_remain", return_value=False
            ),
        ):
            sandbox_ram_upper_tests.run_sandbox_ram_upper(
                "mshv", timeout=2, output_dir=output_dir
            )
        return output_dir

    def test_acceptance_runs_sandboxes_whose_upper_is_in_ram(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            fake = _FakeRamUpperSandboxCli()
            output_dir = self._run(root, fake)
            checks = json.loads(
                (output_dir / "sandbox-ram-upper-checks.json").read_text(
                    encoding="utf-8"
                )
            )
            evidence = {path.name for path in output_dir.iterdir()}
            fixtures = list(root.glob("nvx-public-ram-upper-*"))

        self.assertEqual(fake.operations, self.EXPECTED_OPERATIONS)
        self.assertEqual(fixtures, [])
        self.assertFalse(any(fake.running.values()))
        self.assertEqual(
            evidence,
            {
                "sandbox-ram-upper-checks.json",
                "sandbox-ram-upper-runtime.json",
                "sandbox-ram-upper-run.log",
                "sandbox-ram-upper-run-outcome.json",
                "sandbox-ram-upper-probe.log",
                "sandbox-ram-upper-view.log",
                "sandbox-ram-upper-first-stop-outcome.json",
                "sandbox-ram-upper-second-stop-outcome.json",
            },
        )
        self.assertEqual(
            [record["operation"] for record in checks], self.EXPECTED_OPERATIONS
        )
        # Every launch keeps its upper in RAM, and only the refused one names a
        # scratch image.
        launches = [
            record["argv"]
            for record in checks
            if record["operation"] in {"run", "provision"}
        ]
        for argv in launches:
            self.assertEqual(argv[argv.index("--upper") + 1], "ram")
        self.assertEqual(
            ["--scratch" in argv for argv in launches], [True, False, False]
        )

    def test_acceptance_detects_ram_upper_regressions(self):
        regressions = {
            "accepts-scratch": "provision returned 0, expected 1",
            "start-takes-upper": "with error 'unsupported'",
            "attaches-scratch": "did not attach its distro layer alone",
            "declares-scratch": "does not declare the RAM upper alone",
            "drops-fixture": "the run's OpenVMM command does not name the fixture",
            "uses-lifecycle": "is not one that nvx-init manages",
            "other-cap": "is not one that nvx-init manages",
            "probe-fails": "the run's RAM-upper probe did not report",
            "drops-report": "the run forwarded no outcome report",
            "run-reports-failure": "the run reported",
            "partial-teardown": "the run's teardown is",
            "incomplete-teardown": "the run's teardown is",
            "records-scratch": "provision recorded the RAM upper as",
            "records-old-format": "provision recorded the RAM upper as",
            "records-other-cap": "provision recorded the RAM upper as",
            "has-scratch-device": "has the virtio block devices ['vda', 'vdb']",
            "keeps-state": "the restarted sandbox's empty upper returned status 1",
        }
        for fault, message in regressions.items():
            with (
                self.subTest(fault=fault),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                fake = _FakeRamUpperSandboxCli(fault)
                with self.assertRaisesRegex(RuntimeError, re.escape(message)):
                    self._run(root, fake)
                # Cleanup ends every OpenVMM process and removes the fixture.
                self.assertFalse(any(fake.running.values()))
                self.assertEqual(list(root.glob("nvx-public-ram-upper-*")), [])
                self.assertTrue(
                    (root / "results" / "sandbox-ram-upper-checks.json").is_file()
                )


class _FakeGptLayerSandboxCli(_FakeSandboxCli):
    """Emulates `nvx sandbox --layer-format gpt` and its guest, over a
    scratch upper and a RAM upper: the disk's layer token and the upper's on
    the kernel command line, the disk's layer partition as the lower
    directory of the root's overlay, and a scratch block device for a scratch
    upper alone.

    Each fault names a regression of the planner, the guest, or the record
    that the acceptance must detect.
    """

    @staticmethod
    def _upper(values: dict[str, str]) -> str:
        return "ram" if values.get("--upper") == "ram" else "scratch"

    def _command_line(self, guid: str, upper: str) -> str:
        image = "erofs" if "boots-erofs" in self.faults else "gpt"
        tokens = [f"nvx_layer=distro,0xd0003000,{image}:{guid}"]
        if "declares-both-uppers" in self.faults:
            tokens += [microvm_tests.SCRATCH_UPPER_TOKEN, microvm_tests.RAM_UPPER_TOKEN]
        elif upper == "ram":
            tokens += [microvm_tests.RAM_UPPER_TOKEN, "nvx_ram_upper_percent=50"]
        else:
            tokens += [microvm_tests.SCRATCH_UPPER_TOKEN, "nvx_scratch_journal=allowed"]
        return " ".join(
            (*tokens, "nvx_sandbox=1", "nvx_mode=managed", "nvx_identity=65534:65534")
        )

    def _run(
        self, state: Path | None, values: dict[str, str], arguments: list[str]
    ) -> _CliResult:
        assert state is None
        assert values["--layer-format"] == "gpt"
        assert values["--entrypoint"] == sandbox_lifecycle_tests.PROBE
        assert arguments == ["init", "entry"]
        _role, disk, guid = values["--layer"].split(",")
        upper = self._upper(values)
        blocks = f"--microvm-sandbox-block distro:file:{disk}"
        if "attaches-disk-writable" not in self.faults:
            blocks += ",ro"
        if upper == "scratch" or "attaches-scratch" in self.faults:
            scratch = values.get("--scratch", "scratch.ext4")
            blocks += f" --microvm-sandbox-block scratch:file:{scratch}"
        if "writes-disk" in self.faults:
            with Path(disk).open("r+b") as image:
                image.seek(microvm_tests.GPT_ALIGNMENT * microvm_tests.GPT_SECTOR)
                image.write(b"written")
        outcome = (
            {"operation": "run", "category": "guest-exit", "status_code": 1}
            if "run-reports-failure" in self.faults
            else sandbox_ram_upper_tests.RUN_SUCCESS
        )
        Path(values["--outcome-report"]).write_text(
            json.dumps(
                {
                    "backend": values["--hypervisor"],
                    "outcome": outcome,
                    "teardown": dict.fromkeys(
                        microvm_tests.OUTCOME_TEARDOWN_FIELDS, True
                    ),
                }
            ),
            encoding="utf-8",
        )
        command = (
            f">> openvmm {blocks} --cmdline '{self._command_line(guid, upper)}' "
            "--microvm-report /tmp/nvx-sandbox-run-0/outcome.json\n"
        )
        output = (
            b"" if "probe-fails" in self.faults else _FakeRamUpperSandboxCli.SMOKE_RUN
        )
        return 0, command.encode() + output, b""

    def _provision(
        self, state: Path | None, values: dict[str, str], _: list[str]
    ) -> _CliResult:
        result = super()._provision(state, values, _)
        if result[0] == 0:
            assert state is not None
            path = state / "config.json"
            config = json.loads(path.read_text(encoding="utf-8"))
            _role, disk, guid = values["--layer"].split(",")
            upper = self._upper(values)
            if "records-other-upper" in self.faults:
                upper = "ram" if upper == "scratch" else "scratch"
            image = "erofs" if "records-erofs" in self.faults else "gpt"
            config.update(
                format=10,
                image={"format": image, "path": disk, "identity": guid},
                upper=(
                    {"kind": "ram", "max_memory_percent": 50}
                    if upper == "ram"
                    else {"kind": "scratch", "path": values.get("--scratch", "")}
                ),
            )
            path.write_text(json.dumps(config), encoding="utf-8")
        return result

    def _exec(
        self, state: Path | None, values: dict[str, str], arguments: list[str]
    ) -> _CliResult:
        assert state is not None
        if values["--entrypoint"] != "/bin/sh":
            return super()._exec(state, values, arguments)
        _, refusal = self._running(state)
        if refusal is not None:
            return refusal
        assert arguments == ["-c", microvm_tests.GPT_VIEW_SCRIPT]
        config = json.loads((state / "config.json").read_text(encoding="utf-8"))
        upper = config["upper"]["kind"]
        devices = (
            "vda\nvdb\n"
            if upper == "scratch" or "has-scratch-device" in self.faults
            else "vda\n"
        )
        layer = "distro" if "lower-is-distro" in self.faults else "p2"
        view = (
            f"loop0\n{devices}lowerdir=/run/nvx/layers/{layer}\n"
            f"{self._command_line(config['image']['identity'], upper)}\n"
        )
        return 0, view.encode(), b""


class PublicSandboxGptLayerTests(unittest.TestCase):
    # A run of each upper, then a managed sandbox: the probe and the guest's
    # view.
    EXPECTED_OPERATIONS = [
        "run",
        "provision",
        "start",
        "exec",
        "exec",
        "stop",
        "deprovision",
    ] * 2

    def _run(self, root: Path, fake: _FakeGptLayerSandboxCli) -> tuple[Path, MagicMock]:
        distro = root / "ubuntu-distro.erofs"
        distro.write_bytes(b"distro")
        template = root / "ubuntu-smoke-scratch.ext4"
        template.write_bytes(bytes(4096))
        artifacts = managed_exec_tests.WorkloadArtifacts(
            distro, "12345678-1234-1234-1234-123456789abc", template
        )
        output_dir = root / "results"
        mkdtemp = tempfile.mkdtemp

        def fixture(prefix: str) -> str:
            return mkdtemp(prefix=prefix, dir=root)

        with (
            patch.object(
                microvm_tests, "load_workload_artifacts", return_value=artifacts
            ),
            patch.object(microvm_tests, "GPT_LAYER_MIN_BYTES", 1 << 20),
            patch.object(microvm_tests, "run_guest_script") as guest,
            patch.object(microvm_tests.tempfile, "mkdtemp", side_effect=fixture),
            patch.object(sandbox_lifecycle_tests.subprocess, "run", side_effect=fake),
            patch.object(
                sandbox_lifecycle_tests.nvx_cli,
                "require_binary",
                return_value=Path("nvx"),
            ),
            patch.object(
                sandbox_lifecycle_tests,
                "openvmm_processes",
                side_effect=fake.processes,
            ),
            patch.object(
                sandbox_lifecycle_tests,
                "control_endpoint_present",
                side_effect=fake.endpoint_present,
            ),
            patch.object(
                sandbox_lifecycle_tests,
                "terminate_process",
                side_effect=fake.terminate,
            ),
            patch.object(
                sandbox_lifecycle_tests, "openvmm_threads_remain", return_value=False
            ),
        ):
            microvm_tests.run_sandbox_gpt_layer(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initramfs.cpio.gz"),
                "kvm",
                timeout=2,
                output_dir=output_dir,
            )
        return output_dir, guest

    def test_acceptance_runs_the_cold_cells_of_a_gpt_disk(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            fake = _FakeGptLayerSandboxCli()
            output_dir, guest = self._run(root, fake)
            checks = json.loads(
                (output_dir / "sandbox-gpt-layer-checks.json").read_text(
                    encoding="utf-8"
                )
            )
            evidence = {path.name for path in output_dir.iterdir()}
            fixtures = list(root.glob("nvx-public-gpt-layer-*"))

        self.assertEqual(fake.operations, self.EXPECTED_OPERATIONS)
        self.assertEqual(fixtures, [])
        self.assertFalse(any(fake.running.values()))
        self.assertEqual(
            evidence,
            {
                f"sandbox-gpt-layer-{name}"
                for upper in ("scratch", "ram")
                for name in (
                    f"run-{upper}.log",
                    f"run-{upper}-outcome.json",
                    f"{upper}-probe.log",
                    f"{upper}-view.log",
                    f"{upper}-outcome.json",
                )
            }
            | {"sandbox-gpt-layer-checks.json", "sandbox-gpt-layer-runtime.json"},
        )
        # A guest of the control initramfs writes the layer, with the EROFS
        # layer as its distro block device and the disk as its scratch.
        guest.assert_called_once()
        command = guest.call_args.args[0]
        disk = next(
            argument.removeprefix("scratch:file:")
            for argument in command
            if argument.startswith("scratch:file:")
        )
        self.assertEqual(Path(disk).name, "distro.gpt")
        self.assertIn(f"distro:file:{root / 'ubuntu-distro.erofs'},ro", command)
        self.assertEqual(
            guest.call_args.args[1:],
            (
                microvm_tests.GPT_LAYER_SCRIPT,
                microvm_tests.GPT_LAYER_READY_MARKER,
            ),
        )
        # Each upper's run and provision name the disk's GUID in its format,
        # and a scratch image for a scratch upper alone.
        launches = [
            record["argv"]
            for record in checks
            if record["operation"] in {"run", "provision"}
        ]
        guids: set[str] = set()
        for argv, upper in zip(
            launches, ("scratch", "scratch", "ram", "ram"), strict=True
        ):
            role, path, guid = argv[argv.index("--layer") + 1].split(",")
            guids.add(guid)
            self.assertEqual((role, path), ("distro", disk))
            self.assertEqual(argv[argv.index("--layer-format") + 1], "gpt")
            self.assertEqual("--scratch" in argv, upper == "scratch")
            self.assertEqual("--upper" in argv, upper == "ram")
        self.assertEqual(len(guids), 1)

    def test_acceptance_detects_gpt_layer_regressions(self):
        regressions = {
            "boots-erofs": "the GPT/scratch run's OpenVMM command does not boot",
            "attaches-disk-writable": "the GPT/scratch run did not attach its disk",
            "declares-both-uppers": "does not boot the GPT disk over the scratch upper",
            "probe-fails": "the GPT/scratch run's probe did not report",
            "run-reports-failure": "the run reported",
            "records-erofs": "provision recorded the GPT/scratch root as",
            "records-other-upper": "provision recorded the GPT/scratch root as",
            "lower-is-distro": "and the root's 'lowerdir=/run/nvx/layers/distro'",
            "stop-reports-incomplete-teardown": "the managed report has incomplete",
            "attaches-scratch": "the GPT/ram run did not attach its disk and upper",
            "has-scratch-device": "of GPT/ram has the virtio block devices ['vda', 'vdb']",
            "writes-disk": "the GPT sandboxes modified their disk",
        }
        for fault, message in regressions.items():
            with (
                self.subTest(fault=fault),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                fake = _FakeGptLayerSandboxCli(fault)
                with self.assertRaisesRegex(RuntimeError, re.escape(message)):
                    self._run(root, fake)
                # Cleanup ends every OpenVMM process and removes the fixture.
                self.assertFalse(any(fake.running.values()))
                self.assertEqual(list(root.glob("nvx-public-gpt-layer-*")), [])
                self.assertTrue(
                    (root / "results" / "sandbox-gpt-layer-checks.json").is_file()
                )

    def test_the_disk_is_laid_out_as_uefi_lays_out_a_gpt_disk(self):
        sector = microvm_tests.GPT_SECTOR
        layer_bytes = 3 << 20
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "distro.gpt"
            guid = uuid.UUID(microvm_tests.write_gpt_disk(path, layer_bytes))
            disk = path.read_bytes()
        sectors = len(disk) // sector
        self.assertEqual(len(disk) % sector, 0)

        def block(lba: int, count: int = 1) -> bytes:
            return disk[lba * sector : (lba + count) * sector]

        # The protective MBR: one record of type 0xEE from LBA 1.
        mbr = block(0)
        self.assertEqual(mbr[510:], b"\x55\xaa")
        self.assertEqual(mbr[446 + 4], 0xEE)
        self.assertEqual(struct.unpack_from("<II", mbr, 446 + 8), (1, sectors - 1))
        self.assertEqual(mbr[446 + 16 : 510], bytes(48))

        def header(lba: int) -> tuple[Any, ...]:
            data = block(lba)
            fields = struct.unpack_from("<8sIIIIQQQQ16sQIII", data)
            checked = bytearray(data[:92])
            checked[16:20] = bytes(4)
            self.assertEqual(zlib.crc32(checked), fields[3])
            self.assertEqual(data[92:], bytes(sector - 92))
            return fields

        primary, backup = header(1), header(sectors - 1)
        self.assertEqual(primary[:3], (b"EFI PART", 0x0001_0000, 92))
        self.assertEqual(primary[4:9], (0, 1, sectors - 1, 34, sectors - 34))
        self.assertEqual(
            (uuid.UUID(bytes_le=primary[9]), primary[10:13]), (guid, (2, 128, 128))
        )
        self.assertEqual(backup[4:7], (0, sectors - 1, 1))
        self.assertEqual((backup[7:10], backup[10]), (primary[7:10], sectors - 33))
        entries = block(2, 32)
        self.assertEqual(block(sectors - 33, 32), entries)
        self.assertEqual(zlib.crc32(entries), primary[13])
        self.assertEqual(primary[13], backup[13])

        # Two partitions of Linux's filesystem data, each of its own GUID, on
        # 1 MiB boundaries in the usable blocks, and nothing after them.
        partitions = [
            struct.unpack_from("<16s16sQQQ", entries, index * 128) for index in range(2)
        ]
        self.assertEqual(entries[256:], bytes(126 * 128))
        linux_data = uuid.UUID("0fc63daf-8483-4772-8e79-3d69d8477de4")
        self.assertEqual(
            [uuid.UUID(bytes_le=kind) for kind, *_ in partitions], [linux_data] * 2
        )
        unique = {uuid.UUID(bytes_le=partition[1]) for partition in partitions}
        self.assertEqual(len(unique | {guid}), 3)
        self.assertEqual(
            [partition[2:] for partition in partitions],
            [(2048, 2055, 0), (4096, 4096 + layer_bytes // sector - 1, 0)],
        )
        self.assertLessEqual(partitions[1][3], sectors - 34)
        # The first partition holds its bytes, and the layer nothing yet.
        self.assertEqual(
            block(2048, 8).rstrip(b"\0"), microvm_tests.GPT_FIRST_PARTITION
        )
        self.assertEqual(block(4096, layer_bytes // sector), bytes(layer_bytes))

    def test_a_layer_of_part_of_a_sector_is_refused_before_the_disk_is_written(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "distro.gpt"
            for layer_bytes in (0, 1000):
                with (
                    self.subTest(layer_bytes=layer_bytes),
                    self.assertRaisesRegex(common.ScriptError, "whole sectors"),
                ):
                    microvm_tests.write_gpt_disk(path, layer_bytes)
                self.assertFalse(path.exists())


class _FakeVmLifecycleTest:
    """Emulates Cargo's run of the nvx test vm_lifecycle: it takes its
    inputs, and leaves the log and the outcome report of its VM, which
    reports `outcome`, and exits with `returncode`."""

    def __init__(
        self,
        returncode: int = 0,
        outcome: Mapping[str, object] = sandbox_lifecycle_tests.MANAGED_SUCCESS,
        log: bytes = b"OpenVMM started\n",
    ) -> None:
        self.returncode = returncode
        self.outcome = outcome
        self.log = log
        self.calls: list[tuple[list[str], dict[str, str]]] = []
        self.scratch = b""

    def __call__(self, command: list[str], *, cwd: Path, env: dict[str, str]) -> Any:
        self.calls.append((command, env))
        inputs = json.loads(env["NVX_VM_LIFECYCLE"])
        self.scratch = Path(inputs["scratch"]).read_bytes()
        vm_dir = Path(inputs["vm_dir"])
        vm_dir.mkdir()
        (vm_dir / "openvmm.log").write_bytes(self.log)
        (vm_dir / "outcome.json").write_text(
            json.dumps(
                {
                    "backend": inputs["backend"],
                    "outcome": self.outcome,
                    "network_policy": {"status": "not-requested"},
                    "teardown": dict.fromkeys(
                        microvm_tests.OUTCOME_TEARDOWN_FIELDS, True
                    ),
                }
            ),
            encoding="utf-8",
        )
        process = MagicMock()
        process.wait.return_value = self.returncode
        return process


class PublicVmLifecycleTests(unittest.TestCase):
    def _run(
        self,
        root: Path,
        test: _FakeVmLifecycleTest,
        processes: Sequence[tuple[int, ...]] = ((),),
        cargo: str | None = "cargo",
    ) -> tuple[Path, MagicMock]:
        distro = root / "ubuntu-distro.erofs"
        distro.write_bytes(b"distro")
        template = root / "ubuntu-smoke-scratch.ext4"
        template.write_bytes(b"scratch template")
        for name in ("openvmm", "vmlinux", "initramfs.cpio.gz"):
            (root / name).write_bytes(name.encode())
        artifacts = managed_exec_tests.WorkloadArtifacts(
            distro, "12345678-1234-1234-1234-123456789abc", template
        )
        output_dir = root / "results"
        mkdtemp = tempfile.mkdtemp

        def fixture(prefix: str) -> str:
            return mkdtemp(prefix=prefix, dir=root)

        listed = iter(processes)

        def listing(_marker: str) -> tuple[int, ...]:
            return next(listed, ())

        with (
            patch.object(microvm_tests.shutil, "which", return_value=cargo),
            patch.object(
                microvm_tests, "load_workload_artifacts", return_value=artifacts
            ),
            patch.object(microvm_tests.tempfile, "mkdtemp", side_effect=fixture),
            patch.object(microvm_tests.subprocess, "Popen", side_effect=test),
            patch.object(microvm_tests, "openvmm_processes", side_effect=listing),
            patch.object(microvm_tests, "terminate_process") as terminate,
            redirect_stdout(io.StringIO()),
        ):
            microvm_tests.run_vm_lifecycle(
                root / "openvmm",
                root / "vmlinux",
                root / "initramfs.cpio.gz",
                "mshv",
                timeout=2,
                output_dir=output_dir,
            )
        return output_dir, terminate

    def test_the_test_takes_its_inputs_and_leaves_a_successful_stop(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            test = _FakeVmLifecycleTest()
            output_dir, terminate = self._run(root, test)
            evidence = {path.name for path in output_dir.iterdir()}
            fixtures = list(root.glob("nvx-vm-lifecycle-*"))

        [(command, environment)] = test.calls
        self.assertEqual(
            command, microvm_tests.ignored_nvx_test_command("cargo", "vm_lifecycle")
        )
        inputs = json.loads(environment["NVX_VM_LIFECYCLE"])
        self.assertEqual(test.scratch, b"scratch template")
        self.assertEqual(inputs.pop("backend"), "mshv")
        self.assertEqual(inputs.pop("timeout_seconds"), 2)
        self.assertEqual(inputs.pop("image"), str(root / "ubuntu-distro.erofs"))
        self.assertEqual(
            inputs.pop("image_uuid"), "12345678-1234-1234-1234-123456789abc"
        )
        for name, path in (
            ("openvmm", "openvmm"),
            ("kernel", "vmlinux"),
            ("initramfs", "initramfs.cpio.gz"),
        ):
            self.assertEqual(inputs.pop(name), str(root / path))
            self.assertEqual(
                inputs.pop(f"{name}_sha256"),
                hashlib.sha256(path.encode()).hexdigest(),
            )
        scratch, vm_dir = Path(inputs.pop("scratch")), Path(inputs.pop("vm_dir"))
        self.assertEqual(inputs, {})
        self.assertEqual((scratch.name, vm_dir.name), ("scratch.ext4", "vm"))
        self.assertEqual(scratch.parent, vm_dir.parent)
        self.assertTrue(scratch.parent.name.startswith("nvx-vm-lifecycle-"))
        # The test keeps the capability, which nothing gives it or records.
        self.assertNotIn("capability", environment["NVX_VM_LIFECYCLE"])
        self.assertEqual(
            evidence, {"vm-lifecycle-openvmm.log", "vm-lifecycle-outcome.json"}
        )
        self.assertEqual(fixtures, [])
        terminate.assert_not_called()

    def test_a_failed_test_fails_the_scenario_and_keeps_the_evidence_of_its_vm(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            with self.assertRaisesRegex(RuntimeError, "failed with exit status 101"):
                self._run(root, _FakeVmLifecycleTest(returncode=101))
            self.assertTrue((root / "results" / "vm-lifecycle-openvmm.log").is_file())
            self.assertEqual(list(root.glob("nvx-vm-lifecycle-*")), [])

    def test_the_evidence_keeps_the_end_of_a_long_log(self):
        limit = sandbox_lifecycle_tests.EVIDENCE_LIMIT
        log = b"early\n" + bytes(range(256)) * (limit // 256) + b"the failure\n"
        with tempfile.TemporaryDirectory() as temporary:
            output_dir, _ = self._run(Path(temporary), _FakeVmLifecycleTest(log=log))
            evidence = (output_dir / "vm-lifecycle-openvmm.log").read_bytes()
        omitted = len(log) - limit
        self.assertEqual(
            evidence,
            f"... ({omitted} earlier bytes omitted)\n".encode() + log[omitted:],
        )

    def test_a_fixture_that_remains_fails_the_scenario(self):
        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests.shutil, "rmtree"),
            self.assertRaisesRegex(RuntimeError, "could not be removed"),
        ):
            self._run(Path(temporary), _FakeVmLifecycleTest())

    def test_a_failed_stop_fails_the_scenario(self):
        outcome = {"operation": "run", "category": "killed", "status_code": 137}
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(RuntimeError, "the managed outcome is"):
                self._run(Path(temporary), _FakeVmLifecycleTest(outcome=outcome))

    def test_a_vm_that_outlives_the_test_is_ended_and_fails_the_scenario(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            with self.assertRaisesRegex(
                RuntimeError, r"OpenVMM processes \[77\] outlived"
            ):
                self._run(root, _FakeVmLifecycleTest(), processes=((77,), ()))
            self.assertEqual(list(root.glob("nvx-vm-lifecycle-*")), [])

    def test_the_scenario_needs_cargo_before_it_starts_anything(self):
        with tempfile.TemporaryDirectory() as temporary:
            test = _FakeVmLifecycleTest()
            with self.assertRaisesRegex(common.ScriptError, "with Cargo"):
                self._run(Path(temporary), test, cargo=None)
        self.assertEqual(test.calls, [])


# The length of the fake scratch template, and so of the dormant scratch of
# the fake snapshots, in MiB.
_SNAPSHOT_SCRATCH_MIB = 1


def _probe_label(script: str) -> str:
    """Returns the label of the snapshot probe ``script``."""
    labelled = re.search(r"^report label (\S+)$", script, re.MULTILINE)
    assert labelled is not None
    return labelled[1]


class _FakeSnapshotCli:
    """Emulates the commands of `nvx` that the public snapshot scenarios
    run: `snapshot capture` and `snapshot restore`, `run --restore-snapshot`,
    and `sandbox exec`, `stop`, and `deprovision` of a restored sandbox, with
    the snapshot's lock, and the guests of the restores, which run the
    snapshot probe.

    Each fault names a regression of the capture, of the restores, or of
    their guests that the scenarios must detect.
    """

    def __init__(self, *faults: str) -> None:
        self.faults = set(faults)
        # The snapshot's lock, which the scenarios' one snapshot takes.
        self.lock = threading.Lock()
        self.records = threading.Lock()
        self.booted = 0.0
        self.running: dict[int, bool] = {}
        self.guests: dict[Path, dict[str, str]] = {}
        self.backends: dict[Path, str] = {}
        # The files that execs wrote in each sandbox's upper, and its share,
        # by its state, and the state of the newest managed restore.
        self.uppers: dict[Path, set[str]] = {}
        self.shares: dict[Path, Path] = {}
        self.newest: Path | None = None
        # The VMs that no termination ends, and those that cleanup ended
        # through their records.
        self.unkillable: set[int] = set()
        self.killed: list[int] = []
        self.next_pid = 7000
        self.commands: list[list[str]] = []

    def __call__(
        self, command: list[str], **_: object
    ) -> subprocess.CompletedProcess[bytes]:
        arguments = command[command.index("--root") + 2 :]
        with self.records:
            self.commands.append(arguments)
        returncode, stdout, stderr = self._dispatch(arguments)
        return subprocess.CompletedProcess(command, returncode, stdout, stderr)

    @staticmethod
    def _options(words: list[str]) -> tuple[dict[str, str], list[str]]:
        values: dict[str, str] = {}
        arguments: list[str] = []
        index = 0
        while index < len(words):
            if words[index].startswith("--arg="):
                arguments.append(words[index].removeprefix("--arg="))
                index += 1
            else:
                values[words[index]] = words[index + 1]
                index += 2
        return values, arguments

    @staticmethod
    def _error(code: str, message: str) -> _CliResult:
        return 1, b"", f"error[{code}]: {message}\n".encode()

    def _dispatch(self, arguments: list[str]) -> _CliResult:
        if arguments[:2] == ["snapshot", "capture"]:
            return self._capture(arguments[2], self._options(arguments[3:])[0])
        if arguments[:2] in (["snapshot", "restore"], ["run", "--restore-snapshot"]):
            values, workload = self._options(arguments[3:])
            return self._restore(
                arguments[2], values, workload, one_off=arguments[0] == "run"
            )
        assert arguments[0] == "sandbox"
        values, workload = self._options(arguments[2:])
        handlers: dict[str, Callable[[Path, dict[str, str], list[str]], _CliResult]]
        handlers = {
            "exec": self._exec,
            "stop": self._stop,
            "deprovision": self._deprovision,
        }
        return handlers[arguments[1]](Path(values["--state-dir"]), values, workload)

    def _capture(self, name: str, values: dict[str, str]) -> _CliResult:
        assert values["--scratch-mib"] == str(_SNAPSHOT_SCRATCH_MIB)
        assert values["--timeout"].isdigit()
        if {"capture-vm-runs", "capture-vm-survives"} & self.faults:
            # The capture fails, and its launch journal keeps naming its VM,
            # which still runs, and outlives every attempt to end it, too.
            pid = self._spawn()
            if "capture-vm-survives" in self.faults:
                self.unkillable.add(pid)
            journal = Path(values["--store-dir"]) / "capture"
            journal.mkdir(parents=True)
            (journal / microvm_tests.CAPTURE_JOURNAL).write_text(
                json.dumps({"process": {"pid": pid, "startTime": pid * 7}}),
                encoding="utf-8",
            )
            return self._error("timed-out", "the capture's VM did not exit in time")
        store = Path(values["--store-dir"])
        directory = microvm_tests.snapshot_directory(store, name)
        (directory / "openvmm").mkdir(parents=True)
        for entry in (
            "key.bin",
            "snapshot.json",
            "openvmm/manifest.bin",
            "openvmm/memory.bin",
            "openvmm/state.bin",
        ):
            (directory / entry).write_bytes(entry.encode())
        if "capture-leaves-its-vm" in self.faults:
            (store / "capture").mkdir()
        if "capture-publishes-more" in self.faults:
            (directory / "scratch.img").write_bytes(b"scratch")
        self.booted = time.time()
        return 0, b"Snapshot captured\n", b""

    def _restore(
        self, name: str, values: dict[str, str], workload: list[str], *, one_off: bool
    ) -> _CliResult:
        state = Path(values["--state-dir"])
        timeout = float(values["--timeout"])
        busy = self._error(
            "sandbox-busy",
            f"another command still holds the lock of the snapshot {name}",
        )
        # A restore opens the snapshot under its lock before it provisions.
        unlocked = "unserialized-restores" in self.faults or (
            "waiters-skip-the-lock" in self.faults and state.name.startswith("wait-")
        )
        if not unlocked:
            if not self.lock.acquire(timeout=timeout):
                return busy
            self.lock.release()
        # It refuses a scratch image that the snapshot cannot restore before it
        # provisions, and each start checks the image again.
        refusal = self._scratch_refusal(values)
        provisions_first = {"provisions-before-refusing", "launches-before-refusing"}
        if refusal is not None and not provisions_first & self.faults:
            return refusal
        state.mkdir()
        for entry in ("config.json", "sandbox.lock"):
            (state / entry).write_text("{}", encoding="utf-8")
        result = self._start(
            name, state, values, workload, one_off=one_off, unlocked=unlocked
        )
        if one_off and "run-keeps-its-sandbox" not in self.faults:
            shutil.rmtree(state)
        return result

    def _scratch_refusal(self, values: dict[str, str]) -> _CliResult | None:
        """Returns the CLI's refusal of the scratch image of ``values`` that
        is not as long as the dormant scratch, or ``None``."""
        scratch = values.get("--scratch")
        if scratch is None or "serves-any-scratch" in self.faults:
            return None
        length = Path(scratch).stat().st_size
        dormant = _SNAPSHOT_SCRATCH_MIB << 20
        if length == dormant:
            return None
        geometry = "BlockGeometry {{ length: {}, logical_block_size: 512 }}"
        return self._error(
            "unsupported",
            f"snapshot scratch geometry {geometry.format(length)} differs "
            f"from the dormant scratch's {geometry.format(dormant)}",
        )

    def _start(
        self,
        name: str,
        state: Path,
        values: dict[str, str],
        workload: list[str],
        *,
        one_off: bool,
        unlocked: bool,
    ) -> _CliResult:
        scratch = values.get("--scratch")
        zeroed = False
        if scratch is not None:
            refusal = self._scratch_refusal(values)
            if refusal is not None:
                if "launches-before-refusing" in self.faults:
                    # A VM starts and exits before the refusal, and leaves its
                    # log and outcome report in the sandbox's state.
                    self.terminate(self._spawn())
                    for entry in ("openvmm.log", "outcome.json"):
                        (state / entry).write_text("{}", encoding="utf-8")
                return refusal
            image = Path(scratch).read_bytes()
            zeroed = not any(image) and "mounts-zeroed-scratch" not in self.faults
        if not unlocked and not self.lock.acquire(timeout=float(values["--timeout"])):
            return self._error(
                "sandbox-busy",
                f"another command still holds the lock of the snapshot {name}",
            )
        locked = not unlocked
        if "waiters-share-the-lock" in self.faults and state.name.startswith("wait-"):
            # The waiters wait for the first restore, but not for each other.
            self.lock.release()
            locked = False
        try:
            (state / "openvmm").mkdir()
            directory = microvm_tests.snapshot_directory(
                Path(values["--store-dir"]), name
            )
            if one_off and "restore-changes-snapshot" in self.faults:
                with (directory / "openvmm" / "memory.bin").open("ab") as memory:
                    memory.write(b"changed")
            if one_off and "leaks-a-link" in self.faults:
                leftover = state.parent.parent / "leftover.bin"
                if not leftover.exists():
                    os.link(directory / "openvmm" / "memory.bin", leftover)
            if zeroed:
                # The guest cannot mount the zeroed scratch as its upper, so its
                # VM exits before the workload runs, and frees the lock, with
                # nvx-init's status of a root that does not assemble, which the
                # CLI reports with the restore's attribution.
                self.terminate(self._spawn())
                if "failure-keeps-the-lock" in self.faults:
                    locked = False
                if "unclassified-guest-failure" in self.faults:
                    return self._error(
                        "exited", "OpenVMM exited during startup: guest-exit status 125"
                    )
                attribution = (
                    "Io, attributed to the host"
                    if "misattributed-guest-failure" in self.faults
                    else "UnusableRoot, attributed to the request"
                )
                return self._error(
                    "exited",
                    "OpenVMM exited during startup: guest-exit status 54; restore "
                    f"failed during Connect: {attribution}",
                )
            guest = self._guest(values)
            self.guests[state] = guest
            self.backends[state] = values["--hypervisor"]
            assert values["--entrypoint"] == "/bin/sh" and workload[0] == "-c"
            script = workload[1]
            stdout = self._probe(script, guest)
            label = _probe_label(script)
            held = script == microvm_tests.snapshot_probe_script(label, hold=True)
            if not held:
                assert script == microvm_tests.snapshot_probe_script(label)
            # A held workload keeps the lock until its share releases it, but
            # for the first one's that ends at once.
            if held and not (label == "hold" and "holder-ends-early" in self.faults):
                share = self._share_path(values)
                assert share is not None
                release = share / microvm_tests.SNAPSHOT_RELEASE
                deadline = time.monotonic() + float(values["--timeout"])
                while not release.exists():
                    if time.monotonic() >= deadline:
                        return self._error("exited", "the workload timed out")
                    time.sleep(0.01)
        finally:
            if locked:
                self.lock.release()
        if not one_off:
            share = self._share_path(values)
            if share is not None:
                self.shares[state] = share
            self._launch(state)
        return 0, stdout, b""

    def _guest(self, values: dict[str, str]) -> dict[str, str]:
        """Returns what the guest of a restore of ``values`` keeps."""
        gpt = values.get("--layer-format") == "gpt"
        ram = values.get("--upper") == "ram" or "upper-in-ram" in self.faults
        return {
            "machine": (
                "0" * 32 if "shared-machine-id" in self.faults else uuid.uuid4().hex
            ),
            "host": (
                "nvx-sandbox"
                if "ignores-hostname" in self.faults
                else values.get("--hostname", "nvx-sandbox")
            ),
            "id": values.get("--workload-user", "65534:65534"),
            "lower": (
                "/run/nvx/layers/p2"
                if gpt and "gpt-root-is-distro" not in self.faults
                else "/run/nvx/layers/distro"
            ),
            "upper": ("/run/nvx/tmpfs/upper" if ram else "/run/nvx/scratch/upper"),
            "devices": "vda,vdb",
            "net": "eth0,lo" if "has-nic" in self.faults else "lo",
            "release": "ubuntu",
            "share": self._share(values),
        }

    @staticmethod
    def _share_path(values: dict[str, str]) -> Path | None:
        """Returns the host directory of the share of a restore of
        ``values``, if it has one."""
        if "--mount" not in values:
            return None
        target, path, mode = values["--mount"].rsplit(",", 2)
        assert (target, mode) == (microvm_tests.SNAPSHOT_SHARE_TARGET, "ro")
        return Path(path)

    def _share(self, values: dict[str, str]) -> str:
        """Returns the marker of the share of a restore of ``values``, or
        none."""
        path = self._share_path(values)
        if path is None:
            return "none"
        if "shares-one-export" in self.faults:
            path = path.with_name("hold-share")
        return (path / "marker").read_text(encoding="ascii")

    def _probe(self, script: str, guest: dict[str, str]) -> bytes:
        """Returns what the snapshot probe ``script`` prints in ``guest``."""
        label = _probe_label(script)
        wall = self.booted if "stale-clock" in self.faults else time.time()
        reused = "reused-entropy" in self.faults
        fields = {
            "label": label,
            "wall": f"{wall:.9f}",
            "uptime": (
                "0.01"
                if "uptime-restarts" in self.faults
                else f"{wall - self.booted:.2f}"
            ),
            "uuid": "1" * 8 + "-1111-1111-1111-" + "1" * 12
            if reused
            else str(uuid.uuid4()),
            "rng": "ab" * 32 if reused else os.urandom(32).hex(),
            "temp": f"tmp.{os.urandom(5).hex()}",
            **guest,
        }
        output = " ".join(f"{key}={value}" for key, value in fields.items())
        return f"NVX-SNAPSHOT-PROBE {output}\n".encode()

    def _spawn(self) -> int:
        """Returns the process ID of a new running VM."""
        with self.records:
            pid = self.next_pid
            self.next_pid += 1
            self.running[pid] = True
            return pid

    def _launch(self, state: Path) -> None:
        pid = self._spawn()
        with self.records:
            self.newest = state
        capability = os.urandom(32)
        (state / "control.capability").write_bytes(capability)
        (state / "runtime.json").write_text(
            json.dumps(
                {
                    "capability": list(capability),
                    "vmDir": str(state.resolve()),
                    "process": {"pid": pid, "startTime": pid * 7, "boot": "b" * 32},
                    "endpoint": str(state / "control.sock"),
                    "runtime": {},
                }
            ),
            encoding="utf-8",
        )

    def _pid(self, state: Path) -> int | None:
        path = state / "runtime.json"
        if not path.is_file():
            return None
        return json.loads(path.read_text(encoding="utf-8"))["process"]["pid"]

    def _exec(
        self, state: Path, values: dict[str, str], workload: list[str]
    ) -> _CliResult:
        pid = self._pid(state)
        if pid is None or not self.running[pid]:
            return self._error("sandbox-not-running", "sandbox is not running")
        # Without uppers of their own, the sandboxes' /tmp is the first's.
        upper = (
            next(iter(self.uppers.values()))
            if "shares-one-upper" in self.faults and self.uppers
            else self.uppers.setdefault(state, set())
        )
        if values["--entrypoint"] == "/bin/touch":
            upper.add(Path(workload[0]).name)
            return 0, b"", b""
        if workload == ["-c", microvm_tests.SNAPSHOT_VIEW_SCRIPT]:
            # Rebound shares all show the newest restore's.
            share = (
                self.shares[self.newest]
                if "rebinds-shares" in self.faults and self.newest is not None
                else self.shares[state]
            )
            marker = (share / "marker").read_text(encoding="ascii")
            files = sorted(upper) or ["nvx-upper-*"]
            lines = [f"share={marker}", *(f"file={name}" for name in files)]
            return 0, "".join(f"{line}\n" for line in lines).encode(), b""
        guest = dict(self.guests[state])
        if "exec-sees-another-root" in self.faults:
            guest["upper"] = "/run/nvx/other/upper"
        assert values["--entrypoint"] == "/bin/sh" and workload[0] == "-c"
        return 0, self._probe(workload[1], guest), b""

    def _stop(self, state: Path, _: dict[str, str], __: list[str]) -> _CliResult:
        pid = self._pid(state)
        if pid is None or not self.running[pid]:
            return self._error("sandbox-not-running", "sandbox is not running")
        self.terminate(pid)
        for name in ("runtime.json", "control.capability"):
            (state / name).unlink()
        outcome = (
            {"operation": "restore", "category": "guest-exit", "status_code": 1}
            if "stop-reports-failure" in self.faults
            else microvm_tests.RESTORED_SUCCESS
        )
        (state / "outcome.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "instance_id": "33" * 16,
                    "backend": self.backends[state],
                    "outcome": outcome,
                    "network_policy": {
                        "status": "not-requested",
                        "status_code": 0,
                        "mode": "none",
                        "allow_rule_count": 0,
                        "deny_rule_count": 0,
                        "host_loopback": "none",
                    },
                    "teardown": dict.fromkeys(
                        microvm_tests.OUTCOME_TEARDOWN_FIELDS, True
                    ),
                }
            ),
            encoding="utf-8",
        )
        return 0, b"", b""

    def _deprovision(
        self, state: Path, values: dict[str, str], _: list[str]
    ) -> _CliResult:
        pid = self._pid(state)
        if pid is not None and self.running[pid]:
            return self._error(
                "sandbox-running", "sandbox must be stopped before deprovision"
            )
        # Deprovision removes a restore's view under the snapshot's lock.
        if (state / "openvmm").is_dir():
            if not self.lock.acquire(timeout=float(values["--timeout"])):
                return self._error("sandbox-busy", "the snapshot's lock is busy")
            self.lock.release()
        shutil.rmtree(state)
        return 0, b"", b""

    def processes(self, _: str) -> tuple[int, ...]:
        with self.records:
            return tuple(sorted(pid for pid, up in self.running.items() if up))

    def terminate(self, pid: int) -> None:
        with self.records:
            if pid not in self.unkillable:
                self.running[pid] = False

    def kill(self, runtime: dict[str, Any], _timeout: float, _marker: str) -> None:
        pid = runtime["process"]["pid"]
        self.killed.append(pid)
        self.terminate(pid)
        if self.running[pid]:
            raise RuntimeError(f"OpenVMM process {pid} survived its kill")


class PublicSnapshotTests(unittest.TestCase):
    """The public snapshot scenarios, snapshot-core and snapshot-tiers, with
    a fake of the CLI and of the guests of its restores."""

    def _run(
        self, root: Path, fake: _FakeSnapshotCli, scenario: str = "snapshot-core"
    ) -> tuple[Path, MagicMock]:
        distro = root / "ubuntu-distro.erofs"
        distro.write_bytes(b"distro")
        template = root / "ubuntu-smoke-scratch.ext4"
        template.write_bytes(b"\x01" * (_SNAPSHOT_SCRATCH_MIB << 20))
        artifacts = managed_exec_tests.WorkloadArtifacts(
            distro, "12345678-1234-1234-1234-123456789abc", template
        )
        output_dir = root / "results"
        mkdtemp = tempfile.mkdtemp

        def fixture(prefix: str) -> str:
            return mkdtemp(prefix=prefix, dir=root)

        constants = {
            "SNAPSHOT_CORE_BUSY_TIMEOUT_SECONDS": 0.05,
            "SNAPSHOT_CORE_EXCLUSION_SECONDS": 0.2,
            "SNAPSHOT_CORE_DOWNTIME_MARGIN_SECONDS": 0.1,
            "SNAPSHOT_CLOCK_TOLERANCE_SECONDS": 0.1,
            "GPT_LAYER_MIN_BYTES": 1 << 20,
        }
        with ExitStack() as stack:
            for name, value in constants.items():
                stack.enter_context(patch.object(microvm_tests, name, value))
            stack.enter_context(
                patch.object(
                    microvm_tests, "load_workload_artifacts", return_value=artifacts
                )
            )
            stack.enter_context(
                patch.object(microvm_tests.tempfile, "mkdtemp", side_effect=fixture)
            )
            stack.enter_context(
                patch.object(microvm_tests.subprocess, "run", side_effect=fake)
            )
            stack.enter_context(
                patch.object(nvx_cli, "require_binary", return_value=_FAKE_NVX)
            )
            for module in (microvm_tests, sandbox_lifecycle_tests):
                stack.enter_context(
                    patch.object(
                        module, "openvmm_processes", side_effect=fake.processes
                    )
                )
                stack.enter_context(
                    patch.object(
                        module, "terminate_process", side_effect=fake.terminate
                    )
                )
            stack.enter_context(
                patch.object(microvm_tests, "kill_openvmm", side_effect=fake.kill)
            )
            guest = stack.enter_context(patch.object(microvm_tests, "run_guest_script"))
            if scenario == "snapshot-core":
                microvm_tests.run_snapshot_core("kvm", timeout=2, output_dir=output_dir)
            else:
                microvm_tests.run_snapshot_tiers(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initramfs.cpio.gz"),
                    "kvm",
                    timeout=2,
                    output_dir=output_dir,
                )
        return output_dir, guest

    @staticmethod
    def _option(arguments: list[str], name: str) -> str | None:
        return arguments[arguments.index(name) + 1] if name in arguments else None

    def test_snapshot_core_captures_and_restores_one_snapshot_again_and_again(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            journal = root / "pids.jsonl"
            fake = _FakeSnapshotCli()
            with patch.dict(
                os.environ, {"NVX_ADVERSARIAL_OPENVMM_PID_JOURNAL": str(journal)}
            ):
                output_dir, guest = self._run(root, fake)
            recorded = [
                json.loads(line)["pid"]
                for line in journal.read_text(encoding="utf-8").splitlines()
            ]
            evidence = {path.name for path in output_dir.iterdir()}
            fixtures = list(root.glob("nvx-snapshot-core-*"))

        self.assertEqual(fixtures, [])
        self.assertFalse(any(fake.running.values()))
        guest.assert_not_called()
        # The capture, two one-off restores, the managed restore that refuses
        # the short scratch before it provisions anything, the one-off restore
        # over the zeroed scratch, then three managed restores at once and a
        # one-off one that cannot wait for the lock, two execs in each managed
        # one, and its stop and its deprovision.
        labels = [arguments[1] for arguments in fake.commands]
        self.assertEqual(
            labels[:5],
            [
                "capture",
                "--restore-snapshot",
                "--restore-snapshot",
                "restore",
                "--restore-snapshot",
            ],
        )
        self.assertEqual(
            sorted(labels[5:9]),
            ["--restore-snapshot", "restore", "restore", "restore"],
        )
        self.assertEqual(labels[9:], ["exec"] * 6 + ["stop", "deprovision"] * 3)
        short = fake.commands[3]
        self.assertEqual(
            Path(str(self._option(short, "--state-dir"))).name, "short-scratch"
        )
        # The three managed restores at once each take a share of their own,
        # and the last a scratch upper.
        managed = [
            arguments
            for arguments in fake.commands
            if arguments[:2] == ["snapshot", "restore"] and "--mount" in arguments
        ]
        self.assertEqual(
            sorted(
                (
                    self._option(arguments, "--hostname"),
                    Path(str(self._option(arguments, "--mount")).split(",")[1]).name,
                    self._option(arguments, "--upper"),
                )
                for arguments in managed
            ),
            [
                ("hold", "hold-share", "ram"),
                ("wait-one", "wait-one-share", "ram"),
                ("wait-two", "wait-two-share", None),
            ],
        )
        runs = [arguments for arguments in fake.commands if arguments[0] == "run"]
        repeat_ram, repeat_scratch, zeroed = runs[:3]
        self.assertEqual(
            [
                self._option(repeat_ram, name)
                for name in ("--upper", "--hostname", "--workload-user")
            ],
            ["ram", "core-one", "65534:65534"],
        )
        self.assertIsNone(self._option(repeat_ram, "--scratch"))
        self.assertEqual(
            [
                self._option(repeat_scratch, name)
                for name in ("--upper", "--hostname", "--workload-user")
            ],
            [None, "core-two", "1:1"],
        )
        # Each scratch upper's image is a new copy of the template.
        scratches = [
            self._option(arguments, "--scratch")
            for arguments in (repeat_scratch, short, zeroed)
        ]
        self.assertEqual(len(set(scratches)), 3)
        busy = next(arguments for arguments in runs[3:])
        self.assertEqual(self._option(busy, "--timeout"), "0.05")
        # The VM of the restore over the zeroed scratch image, 7000, exited
        # by itself, and only the managed restores record theirs.
        self.assertEqual(sorted(recorded), [7001, 7002, 7003])
        names = {
            "capture",
            "repeat-ram",
            "repeat-scratch",
            "short-scratch",
            "zeroed-scratch",
            "busy",
            "checks.json",
        }
        for label in ("hold", "wait-one", "wait-two"):
            names |= {
                label,
                f"{label}-write",
                f"{label}-view",
                f"{label}-stop",
                f"{label}-deprovision",
                f"{label}-outcome.json",
            }
        self.assertEqual(
            evidence,
            {
                f"snapshot-core-{name}"
                if name.endswith(".json")
                else f"snapshot-core-{name}.log"
                for name in names
            },
        )

    def test_snapshot_core_detects_regressions_of_snapshots_and_their_restores(self):
        regressions = {
            "capture-leaves-its-vm": "the capture left its VM's directory",
            "capture-publishes-more": "the named snapshot holds ['key.bin', 'openvmm'",
            "stale-clock": "the repeat-ram restore's guest clock reads",
            "uptime-restarts": "the repeat-ram restore's guest booted at",
            "ignores-hostname": "reports host=nvx-sandbox, expected core-one",
            "has-nic": "reports net=eth0,lo, expected lo",
            "run-keeps-its-sandbox": "the repeat-ram run left its sandbox's state",
            "restore-changes-snapshot": "the repeat-ram restore changed the named",
            "leaks-a-link": "or left links to its files",
            "reused-entropy": "the repeated restores reused a kernel random UUID",
            "shared-machine-id": "the repeated restores reused a machine ID",
            # The guest then cannot mount the short scratch image either.
            "serves-any-scratch": (
                "short-scratch: nvx snapshot restore returned 1, expected 1 "
                "with error[unsupported]; stdout=''; stderr='error[exited]"
            ),
            # A restore that records its sandbox before it refuses the scratch
            # image leaves a sandbox that every start refuses.
            "provisions-before-refusing": (
                "the short-scratch restore left ['config.json', 'sandbox.lock'] in "
                "its sandbox's state"
            ),
            "launches-before-refusing": (
                "the short-scratch restore left ['config.json', 'openvmm.log', "
                "'outcome.json', 'sandbox.lock'] in its sandbox's state"
            ),
            "mounts-zeroed-scratch": (
                "zeroed-scratch: nvx run --restore-snapshot returned 0, expected 1 "
                "with error[exited]"
            ),
            # A guest that ends its VM with the generic status, or a CLI that
            # attributes the failure to another cause.
            "unclassified-guest-failure": (
                "zeroed-scratch: nvx run --restore-snapshot returned 1, expected 1 "
                "with error[exited]; stdout=''; stderr='error[exited]: OpenVMM exited "
                "during startup: guest-exit status 125"
            ),
            "misattributed-guest-failure": (
                "the zeroed-scratch restore does not attribute its unusable root to the "
                "request: 'OpenVMM exited during startup: guest-exit status 54; restore "
                "failed during Connect: Io, attributed to the host'"
            ),
            "unserialized-restores": (
                "busy: nvx run --restore-snapshot returned 0, expected 1 "
                "with error[sandbox-busy]"
            ),
            "waiters-skip-the-lock": (
                "restore linked its view of the snapshot while the hold restore "
                "held the snapshot's lock"
            ),
            # The first restore's workload does not wait for the scenario.
            "holder-ends-early": (
                "the hold restore ended before the scenario released it"
            ),
            "waiters-share-the-lock": (
                "restore linked its view of the snapshot while the wait-"
            ),
            # The next restore cannot have the lock.
            "failure-keeps-the-lock": (
                "hold: nvx snapshot restore returned 1, expected 0"
            ),
            "shares-one-export": "the wait-one restore's guest reports share=hold",
            "rebinds-shares": "the hold sandbox reads the share markers ['wait-",
            "shares-one-upper": (
                "the hold sandbox finds ['nvx-upper-hold', 'nvx-upper-wait-one', "
                "'nvx-upper-wait-two']"
            ),
            "stop-reports-failure": "the hold sandbox reported the outcome",
        }
        for fault, message in regressions.items():
            with (
                self.subTest(fault=fault),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                fake = _FakeSnapshotCli(fault)
                with self.assertRaisesRegex(RuntimeError, re.escape(message)):
                    self._run(root, fake)
                # Cleanup stops and deprovisions every restored sandbox, and
                # removes the fixture.
                self.assertFalse(any(fake.running.values()))
                self.assertEqual(list(root.glob("nvx-snapshot-core-*")), [])
                self.assertTrue(
                    (root / "results" / "snapshot-core-checks.json").is_file()
                )

    def test_snapshot_core_ends_the_vm_of_a_failed_capture_through_its_journal(
        self,
    ):
        # Cleanup ends the VM that the capture's launch journal names, as it
        # ends a sandbox's, and removes the fixture once that VM has exited.
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            fake = _FakeSnapshotCli("capture-vm-runs")
            with self.assertRaisesRegex(RuntimeError, "capture: nvx snapshot"):
                self._run(root, fake)
            self.assertEqual(fake.killed, [7000])
            self.assertFalse(any(fake.running.values()))
            self.assertEqual(list(root.glob("nvx-snapshot-core-*")), [])

    def test_snapshot_core_keeps_its_fixture_while_a_vm_may_survive(self):
        # Cleanup cannot end the VM of a failed capture, so the fixture, whose
        # store holds what recovers that VM, stays for recovery.
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            fake = _FakeSnapshotCli("capture-vm-survives")
            with self.assertRaisesRegex(
                RuntimeError,
                r"OpenVMM process 7000 survived its kill.*"
                r"fixture preserved for recovery",
            ):
                self._run(root, fake)
            fixtures = list(root.glob("nvx-snapshot-core-*"))
            self.assertEqual(len(fixtures), 1)
            self.assertTrue((fixtures[0] / "sandboxes").is_dir())
            self.assertTrue((fixtures[0] / "store" / "capture").is_dir())

    def test_snapshot_tiers_restores_each_image_format_over_each_upper(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            journal = root / "pids.jsonl"
            fake = _FakeSnapshotCli()
            with patch.dict(
                os.environ, {"NVX_ADVERSARIAL_OPENVMM_PID_JOURNAL": str(journal)}
            ):
                output_dir, guest = self._run(root, fake, "snapshot-tiers")
            recorded = journal.read_text(encoding="utf-8").splitlines()
            fixtures = list(root.glob("nvx-snapshot-tiers-*"))
            checks = json.loads(
                (output_dir / "snapshot-tiers-checks.json").read_text(encoding="utf-8")
            )

        self.assertEqual(fixtures, [])
        self.assertFalse(any(fake.running.values()))
        self.assertEqual(len(recorded), 4)
        # A guest of the control initramfs writes the GPT disk from the EROFS
        # layer.
        guest.assert_called_once()
        self.assertEqual(
            guest.call_args.args[1:],
            (microvm_tests.GPT_LAYER_SCRIPT, microvm_tests.GPT_LAYER_READY_MARKER),
        )
        self.assertEqual(
            [record["operation"] for record in checks],
            [
                "capture",
                *(
                    f"{image}-{upper}{step}"
                    for image in ("erofs", "gpt")
                    for upper in ("scratch", "ram")
                    for step in ("", "-exec", "-stop", "-deprovision")
                ),
            ],
        )
        restores = [
            arguments
            for arguments in fake.commands
            if arguments[:2] == ["snapshot", "restore"]
        ]
        self.assertEqual(
            [
                (
                    self._option(arguments, "--layer-format"),
                    self._option(arguments, "--upper"),
                    self._option(arguments, "--scratch") is not None,
                )
                for arguments in restores
            ],
            [
                (None, None, True),
                (None, "ram", False),
                ("gpt", None, True),
                ("gpt", "ram", False),
            ],
        )

    def test_snapshot_tiers_detects_regressions_of_the_restored_roots(self):
        regressions = {
            "gpt-root-is-distro": (
                "the gpt-scratch restore's guest reports lower=/run/nvx/layers/"
                "distro, expected /run/nvx/layers/p2"
            ),
            "upper-in-ram": (
                "the erofs-scratch restore's guest reports upper=/run/nvx/tmpfs/"
                "upper, expected /run/nvx/scratch/upper"
            ),
            "exec-sees-another-root": (
                "an exec in the erofs-scratch sandbox reports "
                "upper=/run/nvx/other/upper"
            ),
        }
        for fault, message in regressions.items():
            with (
                self.subTest(fault=fault),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                fake = _FakeSnapshotCli(fault)
                with self.assertRaisesRegex(RuntimeError, re.escape(message)):
                    self._run(root, fake, "snapshot-tiers")
                self.assertFalse(any(fake.running.values()))
                self.assertEqual(list(root.glob("nvx-snapshot-tiers-*")), [])

    def test_snapshot_probes_report_before_they_hold_and_take_plain_labels(self):
        hold_loop = "while [ ! -e /data/release ]; do\n    sleep 0.1\ndone\n"
        for hold in (False, True):
            with self.subTest(hold=hold):
                script = microvm_tests.snapshot_probe_script("hold", hold=hold)
                self.assertTrue(script.startswith("set -eu\n"))
                self.assertIn("report label hold\n", script)
                self.assertIn("if [ -r /data/marker ]; then\n", script)
                # A held probe waits for the host after its report.
                self.assertEqual(
                    script.endswith(f"printf '%s\\n' \"$line\"\n{hold_loop}"), hold
                )
                self.assertEqual(hold_loop in script, hold)
        for label in ("", "Hold", "wait one", "-hold", 'a"b'):
            with (
                self.subTest(label=label),
                self.assertRaisesRegex(ValueError, "invalid snapshot probe label"),
            ):
                microvm_tests.snapshot_probe_script(label)

    def test_snapshot_probe_reports_each_field_once_in_a_linux_shell(self):
        if sys.platform != "linux":
            self.skipTest("the probe reads Linux's /proc and /sys")
        result = subprocess.run(
            ["sh", "-c", microvm_tests.snapshot_probe_script("host")],
            capture_output=True,
            timeout=30,
            check=True,
        )
        report = microvm_tests.snapshot_probe_report(result.stdout, "host")
        self.assertEqual(report["id"], f"{os.getuid()}:{os.getgid()}")
        self.assertEqual(report["host"], socket.gethostname())
        self.assertIn("lo", report["net"].split(","))
        self.assertRegex(report["rng"], r"^[0-9a-f]{64}$")
        uuid.UUID(report["uuid"])
        self.assertLessEqual(abs(float(report["wall"]) - time.time()), 30)

    def test_snapshot_probe_reports_are_one_well_formed_line_by_label(self):
        fields = " ".join(
            f"{key}={'hold' if key == 'label' else 'x'}"
            for key in sorted(microvm_tests.SNAPSHOT_PROBE_FIELDS)
        )
        report = f"NVX-SNAPSHOT-PROBE {fields}"
        other = report.replace("label=hold", "label=wait-one")
        output = f"noise\r\n{report}\r\n{other}\n".encode()
        self.assertEqual(
            microvm_tests.snapshot_probe_report(output, "hold")["label"], "hold"
        )
        for broken, message in (
            (b"", "printed 0 reports, not 1"),
            (f"{report}\n{report}\n".encode(), "printed 2 reports, not 1"),
            (f"{report} uptime=1\n".encode(), "malformed report"),
            (report.replace(" temp=x", "").encode(), "malformed report"),
            (f"{report} extra\n".encode(), "malformed report"),
        ):
            with (
                self.subTest(message=message),
                self.assertRaisesRegex(RuntimeError, message),
            ):
                microvm_tests.snapshot_probe_report(broken, "hold")


class GuestIdentityScriptTests(unittest.TestCase):
    def test_guest_identity_checks_fail_before_success_markers(self):
        descriptor = microvm_tests.guest_descriptor("ubuntu")
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm"],
            ),
            patch.object(microvm_tests, "run_guest_script") as run_guest_script,
        ):
            for runner in (
                microvm_tests.run_guest_boot,
                microvm_tests.run_guest_identity,
            ):
                with self.subTest(runner=runner.__name__):
                    runner(
                        Path("openvmm"),
                        Path("kernel"),
                        Path("initrd"),
                        "whp",
                        descriptor,
                        memory_mib=256,
                        timeout=60,
                        log_path=Path("guest.log"),
                    )
                    self.assertTrue(
                        run_guest_script.call_args.args[1].startswith("set -e\n")
                    )
                    run_guest_script.reset_mock()


def _create_wsl_symlink(path: Path, target: str) -> None:
    """Create the WSL-style link that OpenVMM stores for a guest on Windows."""
    if sys.platform != "win32":
        raise unittest.SkipTest("WSL-style links exist only on Windows")
    import ctypes
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateFileW.restype = wintypes.HANDLE
    kernel32.CreateFileW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.HANDLE,
    ]
    kernel32.DeviceIoControl.restype = wintypes.BOOL
    kernel32.DeviceIoControl.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
        wintypes.LPVOID,
    ]
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    generic_write = 0x40000000
    create_new = 1
    open_reparse_point = 0x00200000
    fsctl_set_reparse_point = 0x000900A4
    handle = kernel32.CreateFileW(
        str(path), generic_write, 0, None, create_new, open_reparse_point, None
    )
    if handle in (None, wintypes.HANDLE(-1).value):
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        # Version 2 of the LX link layout stores the UTF-8 target after a
        # 32-bit version field.
        data = (2).to_bytes(4, "little") + target.encode()
        reparse = (
            microvm_tests.IO_REPARSE_TAG_LX_SYMLINK.to_bytes(4, "little")
            + len(data).to_bytes(2, "little")
            + bytes(2)
            + data
        )
        buffer = ctypes.create_string_buffer(reparse, len(reparse))
        returned = wintypes.DWORD()
        if not kernel32.DeviceIoControl(
            handle,
            fsctl_set_reparse_point,
            buffer,
            len(reparse),
            None,
            0,
            ctypes.byref(returned),
            None,
        ):
            raise ctypes.WinError(ctypes.get_last_error())
    finally:
        kernel32.CloseHandle(handle)


class GuestSymlinkTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.target = self.root / "target"
        self.target.write_text("host data\n", encoding="utf-8")

    @unittest.skipIf(sys.platform == "win32", "Windows hosts store WSL-style links")
    def test_posix_link_must_keep_the_exact_target(self):
        link = self.root / "link"
        link.symlink_to("../target")
        microvm_tests.assert_guest_symlink(link, "../target")

        with self.assertRaisesRegex(RuntimeError, "does not point to"):
            microvm_tests.assert_guest_symlink(link, "target")
        with self.assertRaisesRegex(RuntimeError, "does not point to"):
            microvm_tests.assert_guest_symlink(self.target, "target")

    @unittest.skipUnless(sys.platform == "win32", "WSL-style links exist on Windows")
    def test_windows_link_must_be_an_inert_wsl_link(self):
        link = self.root / "link"
        _create_wsl_symlink(link, "../target")
        self.assertEqual(microvm_tests.read_wsl_symlink(link), b"../target")
        microvm_tests.assert_guest_symlink(link, "../target")

        with self.assertRaisesRegex(RuntimeError, "does not point to"):
            microvm_tests.assert_guest_symlink(link, "target")
        with self.assertRaisesRegex(RuntimeError, "not a WSL-style link"):
            microvm_tests.assert_guest_symlink(self.target, "target")
        followable = self.root / "followable"
        try:
            followable.symlink_to(self.target)
        except OSError as error:
            self.skipTest(f"NT symbolic links are unavailable: {error}")
        with self.assertRaisesRegex(RuntimeError, "not a WSL-style link"):
            microvm_tests.assert_guest_symlink(followable, str(self.target))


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


class FilesystemOwnerTests(unittest.TestCase):
    def test_identity_capabilities_come_from_ambient_or_bounding_sets(self):
        def status(ambient: int, bounding: int) -> str:
            return (
                "Name:\tpython3\nCapInh:\t0000000000000000\n"
                f"CapAmb:\t{ambient:016x}\nCapBnd:\t{bounding:016x}\n"
            )

        both = (1 << 6) | (1 << 7)
        inherited = microvm_tests.identity_capabilities_inherited
        self.assertEqual(inherited(status(both, both), root=False), (True, True))
        self.assertEqual(inherited(status(1 << 7, both), root=False), (True, False))
        self.assertEqual(inherited(status(1 << 6, both), root=False), (False, True))
        self.assertEqual(inherited(status(0, both), root=False), (False, False))
        self.assertEqual(inherited(status(0, both), root=True), (True, True))
        self.assertEqual(inherited(status(both, 1 << 6), root=True), (False, True))
        self.assertEqual(inherited(status(both, 1 << 7), root=True), (True, False))

    def test_other_groups_exclude_the_effective_gid(self):
        with (
            patch.object(microvm_tests.sys, "platform", "linux"),
            patch.object(microvm_tests.os, "getegid", create=True, return_value=1000),
            patch.object(
                microvm_tests.os,
                "getgroups",
                create=True,
                return_value=[27, 1000, 4, 27],
            ),
        ):
            self.assertEqual(microvm_tests.openvmm_other_groups(), [4, 27])

    def _render(
        self,
        owner: str,
        foreign: str,
        root_result: str,
        foreign_result: str,
        other_group: str,
        share: Path,
    ) -> str:
        return (
            microvm_tests._render_script(
                "filesystem-owner.sh.in",
                OWNER=owner,
                FOREIGN=foreign,
                OTHER_GROUP=other_group,
                ROOT_RESULT=root_result,
                FOREIGN_RESULT=foreign_result,
            )
            .replace("share=/mnt/share", f"share={share.as_posix()}")
            .replace("nvx-exit", "nvx_exit")
        )

    def _run_script(self, script: str, stubs: str) -> subprocess.CompletedProcess[str]:
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        return subprocess.run(
            [shell, "-s"],
            input='nvx_exit() { exit "$1"; }\n' + stubs + script,
            text=True,
            capture_output=True,
            timeout=10,
            check=False,
        )

    def _run_in_share(
        self,
        owner: str,
        foreign: str,
        results: tuple[str, str],
        stubs: str,
        *,
        other_group: str = "none",
        read_only: bool = False,
    ) -> tuple[subprocess.CompletedProcess[str], Path]:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        share = Path(temporary.name)
        if read_only:
            share.chmod(0o500)
            self.addCleanup(share.chmod, 0o700)
        root_result, foreign_result = results
        script = self._render(
            owner, foreign, root_result, foreign_result, other_group, share
        )
        return self._run_script(script, stubs), share

    def test_script_checks_root_squash_and_both_foreign_results(self):
        if sys.platform != "linux":
            self.skipTest("the script uses Linux semantics")
        if os.geteuid() == 0:
            self.skipTest("root may chown and create device nodes")
        identity = f"{os.getuid()}:{os.getgid()}"

        # Without privilege, setpriv itself fails with EPERM, as OpenVMM does.
        denied, share = self._run_in_share(
            identity,
            "4242:4242",
            ("owned", "denied"),
            'setpriv() { echo "setpriv: Operation not permitted" >&2; return 1; }\n',
        )
        self.assertEqual(denied.returncode, 0, denied.stdout + denied.stderr)
        self.assertIn("NVX-FILESYSTEM-OWNER-OK", denied.stdout)
        self.assertTrue((share / "root-file").stat().st_mode & 0o4000)
        self.assertFalse((share / "foreign").exists())

        wrong_error, _ = self._run_in_share(
            identity,
            "4242:4242",
            ("owned", "denied"),
            'setpriv() { echo "Permission denied" >&2; return 1; }\n',
        )
        self.assertNotEqual(wrong_error.returncode, 0)
        self.assertNotIn("NVX-FILESYSTEM-OWNER-OK", wrong_error.stdout)

        wrong_owner, _ = self._run_in_share(
            "4242:4242", "4243:4243", ("owned", "denied"), "setpriv() { return 1; }\n"
        )
        self.assertEqual(wrong_owner.returncode, 100, wrong_owner.stdout)

        # Squashed root must not give a file one of OpenVMM's other groups.
        regrouped, _ = self._run_in_share(
            identity,
            "4242:4242",
            ("owned", "denied"),
            "chgrp() { return 0; }\nsetpriv() { return 1; }\n",
            other_group="4444",
        )
        self.assertEqual(regrouped.returncode, 119, regrouped.stdout)

        # The foreign caller here is this test's own identity, which may chown
        # to itself, so stub chown as the squashed root identity sees it.
        owned, share = self._run_in_share(
            identity,
            identity,
            ("owned", "owned"),
            "chown() { return 1; }\n"
            'setpriv() { while [ "$1" != -- ]; do shift; done; shift; "$@"; }\n',
        )
        self.assertEqual(owned.returncode, 0, owned.stdout + owned.stderr)
        self.assertTrue((share / "foreign" / "nested" / "file").is_file())
        self.assertEqual((share / "foreign").stat().st_mode & 0o777, 0o777)

    def test_script_requires_guest_root_to_fail_closed_when_denied(self):
        if sys.platform != "linux":
            self.skipTest("the script uses Linux semantics")
        if os.geteuid() == 0:
            self.skipTest("root may write to a read-only directory")
        identity = f"{os.getuid()}:{os.getgid()}"
        setpriv = (
            'setpriv() { echo "setpriv: Operation not permitted" >&2; return 1; }\n'
        )

        def stat(message: str) -> str:
            return f'stat() {{ echo "stat: {message}" >&2; return 1; }}\n'

        def run(
            stubs: str, *, read_only: bool = True
        ) -> tuple[subprocess.CompletedProcess[str], Path]:
            return self._run_in_share(
                identity,
                "4242:4242",
                ("denied", "denied"),
                setpriv + stubs,
                read_only=read_only,
            )

        # OpenVMM fails every request with EPERM, so nothing reaches the share.
        denied, share = run(stat("Operation not permitted"))
        self.assertEqual(denied.returncode, 0, denied.stdout + denied.stderr)
        self.assertIn("NVX-FILESYSTEM-OWNER-OK", denied.stdout)
        self.assertEqual(list(share.iterdir()), [])

        wrong_error, _ = run(stat("Permission denied"))
        self.assertEqual(wrong_error.returncode, 121, wrong_error.stdout)
        readable, _ = run("")
        self.assertEqual(readable.returncode, 120, readable.stdout)
        writable, _ = run(stat("Operation not permitted"), read_only=False)
        self.assertEqual(writable.returncode, 122, writable.stdout)

    def test_scenario_runs_as_caller_and_checks_host_ownership(self):
        if sys.platform == "linux":
            if os.geteuid() == 0:
                self.skipTest("root would chown the share to another owner")
        scripts: list[str] = []

        def guest(command: list[str], script: str, *_args: object, **_kwargs: object):
            scripts.append(script)
            mount = command[command.index("--mount") + 1]
            share = Path(mount.split(",")[1])
            (share / "root-file").write_text("root\n", encoding="utf-8")
            (share / "root-file").chmod(0o4755)
            (share / "root-directory").mkdir()

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "run_guest_script", side_effect=guest) as run,
            patch.object(microvm_tests, "OpenvmmProcess") as process,
            patch.object(
                microvm_tests,
                "openvmm_inherits_identity_capabilities",
                return_value=(False, False),
            ),
            patch.object(microvm_tests, "openvmm_other_groups", return_value=[]),
        ):
            expected = (
                b"must not be owned by UID 0 or GID 0"
                if sys.platform == "linux"
                else b"--mount-owner caller requires a Linux host"
            )
            process.return_value.__enter__.return_value.wait.return_value = (
                openvmm_process.OpenvmmProcessResult(2, expected + b"\n")
            )
            microvm_tests.run_filesystem_owner(
                Path("openvmm"),
                Path("kernel"),
                Path("initrd"),
                "kvm" if sys.platform == "linux" else "whp",
                memory_mib=128,
                timeout=40,
                output_dir=Path(temporary),
            )

        commands = [call.args[0] for call in run.call_args_list] + [
            call.args[0] for call in process.call_args_list
        ]
        self.assertTrue(commands)
        for command in commands:
            self.assertEqual(command[command.index("--mount-owner") + 1], "caller")
        if sys.platform != "linux":
            run.assert_not_called()
            self.assertEqual(process.call_count, 1)
            return
        self.assertEqual(len(scripts), 1)
        self.assertIn(f"owner={os.getuid()}:{os.getgid()}", scripts[0])
        self.assertIn("case owned in", scripts[0])
        self.assertIn("case denied in", scripts[0])
        self.assertIn("other_group=none", scripts[0])
        rejected = process.call_args_list[-1].args[0]
        self.assertEqual(rejected[rejected.index("--mount") + 1], "/mnt/share,/,ro")

    def test_scenario_requires_every_caller_to_fail_without_dropping_groups(self):
        if sys.platform != "linux":
            self.skipTest("caller ownership requires a Linux host")
        if os.geteuid() == 0:
            self.skipTest("root would chown the share to another owner")
        scripts: list[str] = []

        def run_scenario(*, guest_writes: bool) -> None:
            def guest(
                command: list[str], script: str, *_args: object, **_kwargs: object
            ):
                scripts.append(script)
                if guest_writes:
                    mount = command[command.index("--mount") + 1]
                    share = Path(mount.split(",")[1])
                    (share / "root-file").write_text("root\n", encoding="utf-8")

            with (
                tempfile.TemporaryDirectory() as temporary,
                patch.object(microvm_tests, "run_guest_script", side_effect=guest),
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(
                    microvm_tests,
                    "openvmm_inherits_identity_capabilities",
                    return_value=(False, False),
                ),
                patch.object(
                    microvm_tests, "openvmm_other_groups", return_value=[4444]
                ),
            ):
                process.return_value.__enter__.return_value.wait.return_value = (
                    openvmm_process.OpenvmmProcessResult(
                        2, b"must not be owned by UID 0 or GID 0\n"
                    )
                )
                microvm_tests.run_filesystem_owner(
                    Path("openvmm"),
                    Path("kernel"),
                    Path("initrd"),
                    "kvm",
                    memory_mib=128,
                    timeout=40,
                    output_dir=Path(temporary),
                )

        run_scenario(guest_writes=False)
        self.assertNotIn("case owned in", scripts[0])
        self.assertEqual(scripts[0].count("case denied in"), 2)
        self.assertIn("other_group=4444", scripts[0])
        with self.assertRaisesRegex(
            RuntimeError, "cannot drop its supplementary groups"
        ):
            run_scenario(guest_writes=True)

    def test_expectations_derive_guest_root_from_each_capability(self):
        expect = microvm_tests.filesystem_owner_expectations
        cases: list[
            tuple[
                tuple[int, int],
                tuple[int, int],
                tuple[bool, bool],
                list[int],
                tuple[bool, bool],
            ]
        ] = [
            # (export, openvmm, (cap_setuid, cap_setgid), groups, (root, foreign))
            # Export owned by OpenVMM's own identity.
            ((1000, 1000), (1000, 1000), (False, False), [4444], (False, False)),
            ((1000, 1000), (1000, 1000), (False, True), [4444], (True, False)),
            ((1000, 1000), (1000, 1000), (True, False), [4444], (False, False)),
            ((1000, 1000), (1000, 1000), (True, True), [4444], (True, True)),
            ((1000, 1000), (1000, 1000), (False, False), [], (True, False)),
            ((1000, 1000), (1000, 1000), (False, True), [], (True, False)),
            ((1000, 1000), (1000, 1000), (True, False), [], (True, False)),
            ((1000, 1000), (1000, 1000), (True, True), [], (True, True)),
            # Export owned by 65533:65533 while OpenVMM runs as root.
            ((65533, 65533), (0, 0), (False, False), [4444], (False, False)),
            ((65533, 65533), (0, 0), (False, True), [4444], (False, False)),
            ((65533, 65533), (0, 0), (True, False), [4444], (False, False)),
            ((65533, 65533), (0, 0), (True, True), [4444], (True, True)),
            ((65533, 65533), (0, 0), (False, False), [], (False, False)),
            ((65533, 65533), (0, 0), (False, True), [], (False, False)),
            ((65533, 65533), (0, 0), (True, False), [], (False, False)),
            ((65533, 65533), (0, 0), (True, True), [], (True, True)),
            # Only the export UID differs from OpenVMM's.
            ((65533, 1000), (1000, 1000), (False, False), [4444], (False, False)),
            ((65533, 1000), (1000, 1000), (False, True), [4444], (False, False)),
            ((65533, 1000), (1000, 1000), (True, False), [4444], (False, False)),
            ((65533, 1000), (1000, 1000), (True, True), [4444], (True, True)),
            ((65533, 1000), (1000, 1000), (False, False), [], (False, False)),
            ((65533, 1000), (1000, 1000), (False, True), [], (False, False)),
            ((65533, 1000), (1000, 1000), (True, False), [], (True, False)),
            ((65533, 1000), (1000, 1000), (True, True), [], (True, True)),
            # Only the export GID differs from OpenVMM's.
            ((1000, 65533), (1000, 1000), (False, False), [4444], (False, False)),
            ((1000, 65533), (1000, 1000), (False, True), [4444], (True, False)),
            ((1000, 65533), (1000, 1000), (True, False), [4444], (False, False)),
            ((1000, 65533), (1000, 1000), (True, True), [4444], (True, True)),
            ((1000, 65533), (1000, 1000), (False, False), [], (False, False)),
            ((1000, 65533), (1000, 1000), (False, True), [], (True, False)),
            ((1000, 65533), (1000, 1000), (True, False), [], (False, False)),
            ((1000, 65533), (1000, 1000), (True, True), [], (True, True)),
        ]
        for export, openvmm, caps, groups, expected in cases:
            with self.subTest(export=export, openvmm=openvmm, caps=caps, groups=groups):
                self.assertEqual(
                    expect(
                        export_uid=export[0],
                        export_gid=export[1],
                        openvmm_uid=openvmm[0],
                        openvmm_gid=openvmm[1],
                        cap_setuid=caps[0],
                        cap_setgid=caps[1],
                        supplementary_groups=groups,
                    ),
                    expected,
                )


class FilesystemSharesScenarioTests(unittest.TestCase):
    """The filesystem-shares scenario with OpenVMM and the guest simulated."""

    @staticmethod
    def _children(command: list[str]) -> list[str]:
        return [
            command[index + 1]
            for index, value in enumerate(command)
            if value == "--mount-child"
        ]

    @staticmethod
    def _host(child: str) -> Path:
        value = child.removesuffix(",file")
        return Path(value.split(",", 1)[1].rsplit(",", 1)[0])

    def _run(
        self,
        *,
        guest_writes_toolcache: bool = False,
        guest_links_children: bool = False,
        guest_writes_settings: bool = False,
    ) -> list[list[str]]:
        launched: list[list[str]] = []
        children = self._children
        host = self._host
        captured: dict[str, tuple[int, int]] = {}

        def identity(path: Path) -> tuple[int, int]:
            status = path.stat()
            return status.st_dev, status.st_ino

        def guest(
            command: list[str], script: str, marker: bytes, **_kwargs: object
        ) -> None:
            launched.append(command)
            self.assertEqual(marker, microvm_tests.FILESYSTEM_SHARES_MARKER)
            self.assertIn("touch /run/nvx/shares/1/mutation", script)
            self.assertIn("ln /run/nvx/shares/1/seed /run/nvx/shares/0/linked", script)
            self.assertIn("ls /run/nvx/shares/3/secret.json", script)
            workspace, toolcache, data, settings, output = (
                host(child) for child in children(command)
            )
            (workspace / "from-guest").write_bytes(b"NVX-GUEST-WRITE\n")
            (workspace / "guest-directory").mkdir()
            with (data / "notes one.txt").open("ab") as notes:
                notes.write(b"NVX-GUEST-NOTE\n")
            output.write_bytes(b"NVX-GUEST-OUTPUT\n")
            if guest_writes_toolcache:
                (toolcache / "mutation").write_bytes(b"")
            if guest_links_children:
                (workspace / "linked").write_bytes(b"NVX-TOOLCACHE")
            if guest_writes_settings:
                with settings.open("ab") as file:
                    file.write(b"append\n")

        class FakeProcess:
            def __init__(self, command: list[str], _log_path: Path) -> None:
                launched.append(command)
                self.command = command

            def __enter__(self) -> "FakeProcess":
                return self

            def __exit__(self, *_exception: object) -> None:
                return None

            def wait_for(self, _marker: bytes, _timeout: float) -> None:
                return None

            def send_bytes(self, _data: bytes) -> None:
                return None

            def wait(self, _timeout: float) -> openvmm_process.OpenvmmProcessResult:
                command = self.command
                requested = children(command)
                denied = [
                    command[index + 1]
                    for index, value in enumerate(command)
                    if value == "--mount-deny"
                ]
                if "--snapshot-destination" in command:
                    snapshot = Path(
                        command[command.index("--snapshot-destination") + 1]
                    )
                    snapshot.mkdir()
                    for name in ("manifest.bin", "state.bin", "memory.bin"):
                        (snapshot / name).write_bytes(name.encode())
                    (host(requested[0]) / "journal").write_bytes(b"NVX-BEFORE")
                    host(requested[4]).write_bytes(b"NVX-FILE-BEFORE")
                    captured["settings"] = identity(host(requested[3]))
                    return openvmm_process.OpenvmmProcessResult(
                        0, b"NVX-FILESYSTEM-SHARES-BEFORE\n"
                    )
                if "--restore-snapshot" in command:
                    names = [child.split(",", 1)[0] for child in requested]
                    if "--mount" in command:
                        error = (
                            b"requires the --mount-aggregate and --mount-child options"
                        )
                    elif (
                        len(requested) != 5
                        or host(requested[0]).name != "workspace"
                        or names != ["0", "1", "2", "3", "4"]
                    ):
                        error = b"do not match the snapshot contract"
                    elif identity(host(requested[3])) != captured["settings"]:
                        error = (
                            b"restore-time filesystem root identity does not match "
                            b"the snapshot attachment"
                        )
                    else:
                        with (host(requested[0]) / "journal").open("ab") as journal:
                            journal.write(b"NVX-AFTER")
                        with host(requested[4]).open("ab") as output:
                            output.write(b"NVX-FILE-AFTER")
                        return openvmm_process.OpenvmmProcessResult(
                            0, b"NVX-FILESYSTEM-SHARES-AFTER\n"
                        )
                    return openvmm_process.OpenvmmProcessResult(1, error + b"\n")
                if command.count("--mount") == 2:
                    error = b"the argument '--mount' cannot be used multiple times"
                elif "--mount" in command and "--mount-aggregate" in command:
                    error = b"'--mount-aggregate' cannot be used with '--mount'"
                elif "--mount" in command:
                    error = b"microVM filesystem root is not a plain directory"
                elif any(
                    child.endswith(",file") and host(child).is_dir()
                    for child in requested
                ):
                    error = b"microVM filesystem root is not a regular file"
                elif any(
                    not child.endswith(",file") and host(child).is_file()
                    for child in requested
                ):
                    error = b"microVM filesystem root is not a plain directory"
                elif "secrets" in denied:
                    error = b"--mount-deny requires an absolute host path"
                elif any(Path(path).name == "settings.json" for path in denied):
                    error = b"--mount-child 3 exposes the file settings.json"
                else:
                    error = b"host paths must not overlap"
                return openvmm_process.OpenvmmProcessResult(2, error + b"\n")

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "run_guest_script", side_effect=guest),
            patch.object(microvm_tests, "OpenvmmProcess", FakeProcess),
            patch.object(microvm_tests, "assert_guest_symlink") as symlink,
        ):
            microvm_tests.run_filesystem_shares(
                Path("openvmm"),
                Path("kernel"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=40,
                output_dir=Path(temporary),
            )
        link, target = symlink.call_args.args
        self.assertEqual(
            (link.name, target), ("toolcache-seed", "/opt/hostedtoolcache/seed")
        )
        return launched

    def test_scenario_attaches_every_share_and_restores_them_in_order(self):
        launched = self._run()
        boot = launched[0]
        self.assertNotIn("--mount", boot)
        self.assertEqual(boot[boot.index("--mount-aggregate") + 1], "/run/nvx/shares")
        workspace, toolcache, data, settings, output = self._children(boot)
        self.assertTrue(workspace.startswith("0,") and workspace.endswith(",rw"))
        self.assertTrue(toolcache.startswith("1,") and toolcache.endswith(",ro"))
        self.assertTrue(data.startswith("2,") and data.endswith(",rw"))
        # The files are children of their own, without their directories,
        # which OpenVMM must find to be regular files.
        self.assertTrue(
            settings.startswith("3,") and settings.endswith("settings.json,ro,file")
        )
        self.assertTrue(
            output.startswith("4,") and output.endswith("output.txt,rw,file")
        )
        cmdline = boot[boot.index("--cmdline") + 1]
        self.assertIn(
            "nvx_share=0,/workspace,rw nvx_share=1,/opt/hostedtoolcache,ro "
            "nvx_share=2,/srv/data,rw nvx_share=3,/config/settings.json,ro,file "
            "nvx_share=4,/results/output.txt,rw,file",
            cmdline,
        )

        def policy(command: list[str], option: str) -> list[str]:
            return [
                Path(command[index + 1]).name
                for index, value in enumerate(command)
                if value == option
            ]

        # The data directory's root hides everything but two paths, one of
        # them writable, and each other share hides its own denied path.
        self.assertEqual(
            policy(boot, "--mount-deny"), ["data", "secrets", "credentials"]
        )
        self.assertEqual(policy(boot, "--mount-allow"), ["public", "notes one.txt"])
        self.assertEqual(policy(boot, "--mount-write"), ["notes one.txt"])

        # Nine invalid sets fail before boot, then a capture with every share,
        # four invalid restores, the restore with every share in order, and a
        # restore after the host replaced the read-only file.
        self.assertEqual(len(launched), 1 + 9 + 1 + 5 + 1)
        self.assertEqual(launched[1].count("--mount"), 2)
        self.assertEqual(len(self._children(launched[2])), 2)
        # A file inside a directory child, a directory with the `file` flag, a
        # file without it, a file as a lone share, and a file child named by a
        # policy path.
        inside = self._children(launched[3])
        self.assertEqual(self._host(inside[1]), self._host(settings))
        self.assertEqual(self._host(inside[0]), self._host(settings).parent)
        self.assertEqual(
            self._children(launched[4]),
            [f"0,{self._host(settings).parent},ro,file"],
        )
        self.assertEqual(self._children(launched[5]), [f"0,{self._host(settings)},ro"])
        self.assertTrue(
            launched[6][launched[6].index("--mount") + 1].endswith("settings.json,ro")
        )
        self.assertEqual(
            policy(launched[9], "--mount-deny")[-1], self._host(settings).name
        )
        capture = launched[10]
        self.assertIn("--snapshot-destination", capture)
        every = [workspace, toolcache, data, settings, output]
        self.assertEqual(self._children(capture), every)
        self.assertEqual(self._children(launched[11]), [workspace, toolcache])
        self.assertEqual(
            [self._host(child).name for child in self._children(launched[12])],
            ["toolcache", "workspace", "data", "settings.json", "output.txt"],
        )
        # Renaming a child, with the same host directory, mode, and order, is
        # enough to fail.
        self.assertEqual(
            self._children(launched[13]),
            [workspace, toolcache, data.replace("2,", "data,", 1), settings, output],
        )
        self.assertIn("--mount", launched[14])
        self.assertEqual(self._children(launched[15]), every)
        self.assertEqual(self._children(launched[16]), every)

    def test_scenario_rejects_a_write_to_the_read_only_share(self):
        with self.assertRaisesRegex(RuntimeError, "modified the read-only share"):
            self._run(guest_writes_toolcache=True)

    def test_scenario_rejects_a_write_to_the_read_only_file(self):
        with self.assertRaisesRegex(RuntimeError, "changed the shared files"):
            self._run(guest_writes_settings=True)

    def test_scenario_rejects_a_hard_link_between_children(self):
        with self.assertRaisesRegex(RuntimeError, "hard link joined two children"):
            self._run(guest_links_children=True)

    def test_scenario_is_a_default_correctness_scenario(self):
        self.assertIn("filesystem-shares", microvm_tests.MICROVM_TEST_SCENARIOS)
        for name in ("filesystem-shares.sh", "filesystem-shares-snapshot.sh"):
            script = microvm_tests._read_script(name)
            self.assertIn("nvx-exit 0", script)


class FilesystemPolicyScenarioTests(unittest.TestCase):
    """The filesystem-policy scenario with OpenVMM and the guest simulated."""

    @staticmethod
    def _values(command: list[str], option: str) -> list[str]:
        return [
            command[index + 1] for index, value in enumerate(command) if value == option
        ]

    def _run(self, *, guest_writes_outside: bool = False) -> list[list[str]]:
        launched: list[list[str]] = []
        values = self._values

        def share_of(command: list[str]) -> Path:
            return Path(values(command, "--mount")[0].split(",", 2)[1])

        def guest(
            command: list[str], script: str, marker: bytes, **_kwargs: object
        ) -> None:
            launched.append(command)
            self.assertEqual(marker, microvm_tests.FILESYSTEM_POLICY_MARKER)
            self.assertIn("mount -t virtiofs microvm /mnt/second", script)
            share = share_of(command)
            (share / "out" / "from-guest").write_bytes(b"NVX-GUEST-WRITE\n")
            (share / "out" / "renamed").write_bytes(b"nested\n")
            with (share / "build.log").open("ab") as log:
                log.write(b"APPEND")
            if guest_writes_outside:
                (share / "logs" / "payloads" / "mutation").write_bytes(b"")

        class FakeProcess:
            def __init__(self, command: list[str], _log_path: Path) -> None:
                launched.append(command)
                self.command = command

            def __enter__(self) -> "FakeProcess":
                return self

            def __exit__(self, *_exception: object) -> None:
                return None

            def wait_for(self, _marker: bytes, _timeout: float) -> None:
                return None

            def send_bytes(self, _data: bytes) -> None:
                return None

            def wait(self, _timeout: float) -> openvmm_process.OpenvmmProcessResult:
                command = self.command
                share = share_of(command)
                policy = microvm_tests._policy_arguments(share)
                if "--snapshot-destination" in command:
                    snapshot = Path(
                        command[command.index("--snapshot-destination") + 1]
                    )
                    snapshot.mkdir()
                    for name in ("manifest.bin", "state.bin", "memory.bin"):
                        (snapshot / name).write_bytes(name.encode())
                    (share / "out" / "journal").write_bytes(b"NVX-BEFORE")
                    return openvmm_process.OpenvmmProcessResult(
                        0, b"NVX-FILESYSTEM-POLICY-BEFORE\n"
                    )
                if "--restore-snapshot" in command:
                    if tuple(command[-len(policy) :]) != policy:
                        return openvmm_process.OpenvmmProcessResult(
                            1,
                            b"restore-time filesystem access policy does not "
                            b"match the snapshot contract\n",
                        )
                    with (share / "out" / "journal").open("ab") as journal:
                        journal.write(b"NVX-AFTER")
                    return openvmm_process.OpenvmmProcessResult(
                        0, b"NVX-FILESYSTEM-POLICY-AFTER\n"
                    )
                writes = values(command, "--mount-write")
                if values(command, "--mount")[0].endswith(",ro"):
                    error = b"a read-only microVM filesystem cannot have writable paths"
                elif values(command, "--mount-allow"):
                    error = b"allowed path 'out' must be inside a denied path"
                elif values(command, "--mount-deny"):
                    error = b"writable path 'logs/gateway' is hidden by a denied path"
                elif len(writes) == 2:
                    error = b"microVM filesystem writable paths overlap"
                else:
                    error = b"writable path cannot be the complete filesystem export"
                return openvmm_process.OpenvmmProcessResult(2, error + b"\n")

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "run_guest_script", side_effect=guest),
            patch.object(microvm_tests, "OpenvmmProcess", FakeProcess),
            patch.object(microvm_tests, "assert_guest_symlink") as symlink,
        ):
            microvm_tests.run_filesystem_policy(
                Path("openvmm"),
                Path("kernel"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=40,
                output_dir=Path(temporary),
            )
        link, target = symlink.call_args.args
        self.assertEqual((link.name, target), ("seed-link", "../seed"))
        return launched

    def test_scenario_narrows_writes_and_restores_the_policy(self):
        launched = self._run()
        boot = launched[0]
        (mount,) = self._values(boot, "--mount")
        self.assertTrue(mount.startswith("/workspace,") and mount.endswith(",rw"))
        share = Path(mount.split(",", 2)[1])
        self.assertEqual(
            [
                Path(path).relative_to(share).as_posix()
                for path in self._values(boot, "--mount-deny")
            ],
            ["logs", "logs/payloads/private"],
        )
        self.assertEqual(
            [
                Path(path).relative_to(share).as_posix()
                for path in self._values(boot, "--mount-allow")
            ],
            ["logs/payloads"],
        )
        self.assertEqual(
            [
                Path(path).relative_to(share).as_posix()
                for path in self._values(boot, "--mount-write")
            ],
            ["out", "build.log"],
        )

        # Five invalid policies fail before boot, then a capture with the
        # policy, two restores with another policy, and the restore with it.
        self.assertEqual(len(launched), 1 + 5 + 1 + 3)
        capture = launched[6]
        self.assertIn("--snapshot-destination", capture)
        self.assertEqual(
            self._values(capture, "--mount-write"), self._values(boot, "--mount-write")
        )
        self.assertEqual(self._values(launched[7], "--mount-deny"), [])
        self.assertEqual(len(self._values(launched[8], "--mount-deny")), 1)
        self.assertEqual(
            self._values(launched[9], "--mount-allow"),
            self._values(boot, "--mount-allow"),
        )

    def test_scenario_rejects_a_write_outside_the_writable_paths(self):
        with self.assertRaisesRegex(RuntimeError, "outside its writable paths"):
            self._run(guest_writes_outside=True)

    def test_scenario_is_a_default_correctness_scenario(self):
        self.assertIn("filesystem-policy", microvm_tests.MICROVM_TEST_SCENARIOS)
        for name in ("filesystem-policy.sh", "filesystem-policy-snapshot.sh"):
            script = microvm_tests._read_script(name)
            self.assertIn("nvx-exit 0", script)


class FilesystemCommaPathsScenarioTests(unittest.TestCase):
    """The filesystem-comma-paths scenario with `nvx run` and the guest
    simulated."""

    @staticmethod
    def _values(command: list[str], option: str) -> list[str]:
        return [
            command[index + 1] for index, value in enumerate(command) if value == option
        ]

    def _run(
        self,
        *,
        guest_writes_read_only: bool = False,
        guest_skips_write: bool = False,
    ) -> list[tuple[list[str], str]]:
        launched: list[tuple[list[str], str]] = []

        def guest(
            command: list[str], script: str, marker: bytes, **kwargs: object
        ) -> None:
            launched.append((list(command), script))
            self.assertEqual(marker, microvm_tests.FILESYSTEM_COMMA_PATHS_MARKER)
            self.assertIs(kwargs["contain_process_tree"], True)
            for mount in self._values(command, "--mount"):
                # NVX and OpenVMM read the mode after the last comma.
                host, mode = mount.split(",", 1)[1].rsplit(",", 1)
                if mode == "rw" and not guest_skips_write:
                    (Path(host) / "from-guest").write_bytes(b"NVX-GUEST-WRITE\n")
                if mode == "ro" and guest_writes_read_only:
                    (Path(host) / "from-guest").write_bytes(b"")

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "run_guest_script", side_effect=guest),
            patch.object(nvx_cli, "require_binary", return_value=_FAKE_NVX),
        ):
            microvm_tests.run_filesystem_comma_paths(
                "kvm", memory_mib=128, timeout=1.0, output_dir=Path(temporary)
            )
        return launched

    def test_scenario_shares_each_directory_alone_and_both_together(self):
        launched = self._run()
        self.assertEqual(len(launched), 3)
        alpha = ("/mnt/alpha", "projects", "alpha,beta", "rw", "NVX-ALPHA-BETA")
        reports = ("/mnt/reports", "reports", "2026, final", "ro", "NVX-REPORTS")
        for (command, script), shares in zip(
            launched, ((alpha,), (reports,), (alpha, reports)), strict=True
        ):
            self.assertEqual(command[:4], _FAKE_PUBLIC_RUN)
            self.assertEqual(command[command.index("--hypervisor") + 1], "kvm")
            mounts = self._values(command, "--mount")
            denied = self._values(command, "--mount-deny")
            self.assertEqual(len(mounts), len(shares))
            for mount, deny, (target, parent, name, mode, seed) in zip(
                mounts, denied, shares, strict=True
            ):
                # Each value names the exact directory and ends in its mode,
                # beside the directory that the text before the last comma
                # names.
                self.assertTrue(mount.startswith(f"{target},"), mount)
                self.assertTrue(mount.endswith(f",{mode}"), mount)
                host = Path(mount[len(target) + 1 : -len(mode) - 1])
                self.assertEqual((host.parent.name, host.name), (parent, name))
                self.assertEqual(Path(deny), host / "secret")
                self.assertIn(f"{target}:{mode}:{seed}", script)
            export_mode = "rw" if any(share[3] == "rw" for share in shares) else "ro"
            self.assertIn("\naggregate=/run/nvx/hostfs/root\n", script)
            self.assertIn(f"\nexport_mode={export_mode}\n", script)
            self.assertIn('mount -o remount,rw "$aggregate"', script)
            self.assertIn('mount -o remount,bind,rw "$target"', script)
            self.assertNotIn("@", script)

    def test_scenario_rejects_a_write_to_the_read_only_directory(self):
        with self.assertRaisesRegex(RuntimeError, "changed more than"):
            self._run(guest_writes_read_only=True)

    def test_scenario_requires_the_write_to_the_read_write_directory(self):
        with self.assertRaisesRegex(RuntimeError, "changed more than"):
            self._run(guest_skips_write=True)

    def test_runner_dispatches_the_scenario_with_the_guest(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "validate_openvmm_test_backend"),
            patch.object(microvm_tests, "require_file", side_effect=require),
            patch.object(microvm_tests, "run_filesystem_comma_paths") as scenario,
        ):
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--scenario",
                    "filesystem-comma-paths",
                    "--output-dir",
                    temporary,
                ]
            )
            self.assertEqual(microvm_tests.run(args), 0)
            scenario.assert_called_once_with(
                "whp",
                memory_mib=128,
                timeout=60.0,
                output_dir=Path(temporary),
                guest="alpine",
            )
        self.assertIn("filesystem-comma-paths", microvm_tests.MICROVM_TEST_SCENARIOS)
        script = microvm_tests._read_script("filesystem-comma-paths.sh.in")
        self.assertIn("nvx-exit 0", script)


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


class _RecordedSockets:
    """Create real sockets, through ``socket_type``, that record each bind."""

    def __init__(self) -> None:
        self.bound: list[tuple[socket.socket, Any]] = []
        bound = self.bound

        class Recorded(socket.socket):
            def bind(self, address: Any, /) -> None:
                super().bind(address)
                bound.append((self, address))

        self.socket_type = Recorded


class _ByteChannelGuest:
    """An OpenVMM whose guest ends lifecycle.sh: once it gets its script, it
    writes the byte channel's bytes, which OpenVMM relays to its stderr, and
    prints the marker on the boot console, but stderr delivers only the first
    ``split`` bytes before the marker. In CI run 41973357177, it delivered 5
    (#1290).

    Its stderr shares the console stream, as InteractiveProcess's does by
    default, unless ``separate_stderr`` gives it a pipe of its own.
    """

    containment = None

    def __init__(
        self,
        split: int,
        *_args: object,
        separate_stderr: bool = False,
        **_kwargs: object,
    ) -> None:
        self.process = _ExitingProcess()
        self._split = split
        self._separate_stderr = separate_stderr
        self._stderr: benchmark.ChunkSink | None = None
        self._stderr_ready = threading.Event()
        self._typed = threading.Event()

    def read_stderr(self, chunks: benchmark.ChunkSink) -> None:
        self._stderr = chunks
        self._stderr_ready.set()

    def read_output(self, chunks: benchmark.ChunkSink) -> None:
        stderr = chunks
        if self._separate_stderr:
            self._stderr_ready.wait(5)
            assert self._stderr is not None
            stderr = self._stderr
        chunks.put(b"NVX-GUEST-BOOT-OK: alpine\r\n")
        self._typed.wait(5)
        written = microvm_tests.LIFECYCLE_BYTE_CHANNEL_OUTPUT
        for sink, chunk in (
            (chunks, b"NVX-GUEST-SCRIPT-START\r\n"),
            (stderr, written[: self._split]),
            (chunks, microvm_tests.LIFECYCLE_COMPLETION_MARKER + b"\r\n"),
            (stderr, written[self._split :]),
        ):
            if chunk:
                sink.put(chunk)
        self.process.exited = True
        if stderr is not chunks:
            stderr.put(None)
        chunks.put(None)

    def write_input(self, _data: bytes) -> None:
        self._typed.set()

    def close(self) -> None:
        pass


def _lifecycle_run(
    text: str, stderr: bytes = microvm_tests.LIFECYCLE_BYTE_CHANNEL_OUTPUT
) -> Callable[..., dict[str, str]]:
    """Return a fake of run_guest_script for lifecycle.sh, whose console
    printed ``text`` while OpenVMM wrote ``stderr``."""

    def run(
        *_args: object, on_stderr: Callable[[bytes], None], **_kwargs: object
    ) -> dict[str, str]:
        on_stderr(stderr)
        return {"text": text, "output": "NVX-LIFECYCLE-OK\n"}

    return run


class SnapshotChainScenarioTests(unittest.TestCase):
    def make_run(self, root: Path) -> snapshot_chain_tests.SnapshotChainRun:
        distro = root / "distro.erofs"
        distro.write_bytes(b"read-only layer")
        artifacts = managed_exec_tests.WorkloadArtifacts(
            distro, "layer", root / "scratch-template"
        )

        def script_factory(
            _upper: snapshot_chain_tests.Upper,
            _tier: snapshot_chain_tests.Tier,
            _barrier: str,
            _dense_mib: int,
        ) -> str:
            return "set -eu\n"

        with (
            patch.object(snapshot_chain_tests, "validate_requirements"),
            patch.object(
                snapshot_chain_tests, "load_workload_artifacts", return_value=artifacts
            ),
        ):
            return snapshot_chain_tests.SnapshotChainRun(
                Path("openvmm"),
                Path("kernel"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                output_dir=root / "results",
                cpu_profile="host",
                script_factory=script_factory,
            )

    def write_artifact(self, path: Path, value: bytes = b"snapshot") -> None:
        path.mkdir()
        for name in ("manifest.bin", "state.bin", "memory.bin"):
            (path / name).write_bytes(value + name.encode())

    def evidence_block(self, payload: bytes) -> bytes:
        return (
            snapshot_chain_tests.EVIDENCE_BEGIN
            + b"\n"
            + snapshot_chain_tests.EVIDENCE_BYTES
            + str(len(payload)).encode()
            + b"\n"
            + snapshot_chain_tests.EVIDENCE_DATA
            + base64.b64encode(payload)
            + b"\n"
            + snapshot_chain_tests.EVIDENCE_END
            + b"\n"
        )

    def test_generation_tier_and_destination_rendering(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            run = self.make_run(root)
            for case in (
                snapshot_chain_tests.ChainCase("none", "untiered"),
                snapshot_chain_tests.ChainCase("ram", "workload-start"),
                snapshot_chain_tests.ChainCase("scratch", "workload-start"),
                snapshot_chain_tests.ChainCase(
                    "scratch", "instance-checkpoint", "direct-claimed"
                ),
            ):
                with self.subTest(case=case):
                    directory = root / case.name
                    directory.mkdir()
                    generation = None if case.upper == "none" else uuid.UUID(int=1).hex
                    a = snapshot_chain_tests.ChainArtifact(
                        directory / "A", generation, 0, 1
                    )
                    b = run.successor(a, directory / "B", case)
                    cold = run.cold_command(case, a)
                    restore = run.restore_command(a, case, b)
                    self.assertNotIn("--single-process", cold)
                    self.assertNotIn("--single-process", restore)
                    self.assertEqual(cold[cold.index("--cpu-profile") + 1], "host")
                    self.assertEqual(
                        restore[restore.index("--snapshot-destination") + 1],
                        str(b.path),
                    )
                    self.assertEqual(
                        cold.count("--microvm-sandbox-block"),
                        0
                        if case.upper == "none"
                        else 2
                        if case.upper == "scratch"
                        else 1,
                    )
                    for flag in (
                        "--cpu-profile",
                        "--restore-processors",
                        "--restore-memory",
                        "--memory-capacity",
                        "--restore-absent-scratch",
                        "--restore-activation-record",
                        "--restore-network-policy",
                        "--mount",
                        "--mount-aggregate",
                        "--mount-child",
                        "--snapshot-tier",
                    ):
                        self.assertNotIn(flag, restore)
                    if case.upper == "none":
                        self.assertNotIn("--snapshot-tier", cold)
                        self.assertNotIn("--restore-generation-id", restore)
                    else:
                        self.assertEqual(
                            cold[cold.index("--snapshot-tier") + 1], case.tier
                        )
                        self.assertEqual(
                            restore[restore.index("--restore-generation-id") + 1],
                            generation,
                        )
                    if case.upper == "scratch":
                        self.assertNotEqual(b.generation, generation)
                        self.assertNotEqual(int(cast(str, b.generation), 16), 0)
                        self.assertEqual(
                            restore[restore.index("--snapshot-generation-id") + 1],
                            b.generation,
                        )
                    else:
                        self.assertEqual(b.generation, generation)
                        self.assertNotIn("--snapshot-generation-id", restore)
            ram = snapshot_chain_tests.ChainCase("ram", "workload-start")
            with self.assertRaisesRegex(ValueError, "inherits"):
                run.restore_command(
                    snapshot_chain_tests.ChainArtifact(root / "A", "11" * 16, 0, 1),
                    ram,
                    snapshot_chain_tests.ChainArtifact(root / "B", "22" * 16, 1, 2),
                )
            with self.assertRaisesRegex(ValueError, "fresh"):
                run.restore_command(
                    snapshot_chain_tests.ChainArtifact(root / "A", "11" * 16, 0, 1),
                    snapshot_chain_tests.ChainCase("scratch", "workload-start"),
                    snapshot_chain_tests.ChainArtifact(root / "B", "11" * 16, 1, 2),
                )
        for upper, tier, mode in (
            ("ram", "untiered", "private-copy"),
            ("none", "workload-start", "private-copy"),
            ("scratch", "workload-start", "direct-claimed"),
        ):
            with self.assertRaises(ValueError):
                snapshot_chain_tests.ChainCase(
                    cast(snapshot_chain_tests.Upper, upper),
                    cast(snapshot_chain_tests.Tier, tier),
                    cast(snapshot_chain_tests.ScratchMode, mode),
                )

    def test_generation_reservation_rejects_zero_and_the_predecessor(self):
        previous = uuid.UUID(int=1).hex
        with patch.object(
            snapshot_chain_tests.uuid,
            "uuid4",
            side_effect=[uuid.UUID(int=0), uuid.UUID(int=1), uuid.UUID(int=2)],
        ):
            self.assertEqual(
                snapshot_chain_tests.new_generation(previous), uuid.UUID(int=2).hex
            )
        with patch.object(
            snapshot_chain_tests.uuid, "uuid4", return_value=uuid.UUID(int=1)
        ):
            with self.assertRaisesRegex(RuntimeError, "fresh nonzero"):
                snapshot_chain_tests.new_generation(previous)

    def test_wrong_absent_duplicate_or_echoed_guest_success_markers_fail(self):
        marker = b"NVX-CHAIN-USABLE hop=2"
        for output in (
            b"",
            b"NVX-CHAIN-USABLE hop=1\n",
            b"echo NVX-CHAIN-USABLE hop=2\n",
            marker + b"\n" + marker + b"\n",
        ):
            with (
                self.subTest(output=output),
                self.assertRaisesRegex(RuntimeError, "exactly one guest marker"),
            ):
                snapshot_chain_tests.require_success(
                    openvmm_process.OpenvmmProcessResult(0, output),
                    marker=marker,
                )
        snapshot_chain_tests.require_success(
            openvmm_process.OpenvmmProcessResult(0, marker + b"\r\n"),
            marker=marker,
        )
        with self.assertRaisesRegex(RuntimeError, "exited with 42"):
            snapshot_chain_tests.require_success(
                openvmm_process.OpenvmmProcessResult(42, marker + b"\n"),
                marker=marker,
            )

    def test_artifact_mutation_is_detected_even_with_writable_claimed_scratch(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / "A"
            self.write_artifact(source)
            (source / "scratch.img").write_bytes(b"paired upper")
            before = snapshot_chain_tests.artifact_fingerprint(source)
            (source / "scratch.img").write_bytes(b"direct-claimed continuation")
            with self.assertRaisesRegex(RuntimeError, "modified snapshot"):
                snapshot_chain_tests.require_unchanged(source, before)
            snapshot_chain_tests.require_unchanged(
                source, before, writable_scratch=True
            )
            (source / "memory.bin").write_bytes(b"unexpected shared RAM mutation")
            with self.assertRaisesRegex(RuntimeError, "modified snapshot"):
                snapshot_chain_tests.require_unchanged(
                    source, before, writable_scratch=True
                )

    @unittest.skipIf(os.name == "nt", "requires POSIX artifact allocation")
    def test_independent_copy_and_source_deletion_order(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            run = self.make_run(root)
            case = snapshot_chain_tests.ChainCase("none", "untiered")
            events: list[str] = []

            def cold(
                _case: object, directory: Path, _label: str
            ) -> tuple[snapshot_chain_tests.ChainArtifact, dict[str, Any], bytes]:
                directory.mkdir()
                self.write_artifact(directory / "A", b"cold")
                events.append("A-exited")
                return (
                    snapshot_chain_tests.ChainArtifact(directory / "A", None, 0, 1),
                    {},
                    b"",
                )

            def capture(
                source: snapshot_chain_tests.ChainArtifact,
                destination: snapshot_chain_tests.ChainArtifact,
                *_: object,
            ) -> dict[str, Any]:
                self.assertTrue(source.path.exists())
                self.write_artifact(destination.path, destination.path.name.encode())
                events.append(destination.path.name + "-source-exited")
                return {}

            def sample(
                source: snapshot_chain_tests.ChainArtifact,
                *_: object,
                **_kwargs: object,
            ) -> dict[str, Any]:
                self.assertTrue(source.path.exists())
                self.assertFalse((source.path.parent / "A").exists())
                if source.path.name == "B-independent":
                    self.assertTrue((source.path.parent / "B").exists())
                    self.assertIn("C-source-exited", events)
                else:
                    self.assertEqual(source.path.name, "C")
                    self.assertFalse((source.path.parent / "B").exists())
                    self.assertFalse((source.path.parent / "B-independent").exists())
                events.append(source.path.name + "-restored")
                return {}

            def timed(_artifacts: object, _case: object) -> dict[str, Any]:
                events.append("timed")
                return {}

            with (
                patch.object(run, "cold_capture", side_effect=cold),
                patch.object(run, "capture_successor", side_effect=capture),
                patch.object(run, "restore_sample", side_effect=sample),
                patch.object(run, "timing", side_effect=timed),
            ):
                run.reusable(case)
            self.assertEqual(
                events,
                [
                    "A-exited",
                    "B-source-exited",
                    "C-source-exited",
                    "timed",
                    "B-independent-restored",
                    "C-restored",
                ],
            )
            self.assertFalse((run.root / case.name).exists())
            source = root / "copy-source"
            self.write_artifact(source)
            artifact = snapshot_chain_tests.ChainArtifact(source, None, 1, 1)
            copied = snapshot_chain_tests.independent_copy(artifact, root / "copy")
            self.assertEqual(
                snapshot_chain_tests.artifact_fingerprint(copied.path),
                snapshot_chain_tests.artifact_fingerprint(source),
            )
            inventories = {
                "source": snapshot_chain_tests.artifact_facts(source, case),
                "copy": snapshot_chain_tests.artifact_facts(copied.path, case),
            }
            snapshot_chain_tests.require_independent(inventories)
            inventories["copy"]["memory.bin"] = inventories["source"]["memory.bin"]
            with self.assertRaisesRegex(RuntimeError, "share an inode"):
                snapshot_chain_tests.require_independent(inventories)

    def test_phase_failure_stops_the_chain_and_persists_prior_evidence(self):
        with tempfile.TemporaryDirectory() as temporary:
            run = self.make_run(Path(temporary))
            calls = 0

            def phase(_case: object):
                nonlocal calls
                calls += 1
                if calls == 2:
                    raise RuntimeError("worker export failed")
                run.summary["reusable"].append({"completed": "A"})

            with (
                patch.object(run, "reusable", side_effect=phase),
                patch.object(run, "instances") as instances,
                patch.object(run, "dense_ram") as dense,
                self.assertRaisesRegex(RuntimeError, "worker export failed"),
            ):
                run.run()
            self.assertEqual(calls, 2)
            instances.assert_not_called()
            dense.assert_not_called()
            report = json.loads(
                (run.output / "snapshot-chain-summary.json").read_text(encoding="utf-8")
            )
            self.assertEqual(report["status"], "failed")
            self.assertEqual(report["reusable"], [{"completed": "A"}])
            self.assertTrue(run.root.is_dir())

    def test_cleanup_signals_only_exact_owned_pid_generations(self):
        original = snapshot_chain_tests.OwnedPid(110, 10, Path("owned-openvmm"))
        reused = snapshot_chain_tests.OwnedPid(120, 20, Path("owned-openvmm"))
        live = {
            110: original,
            120: snapshot_chain_tests.OwnedPid(120, 21, Path("unrelated-process")),
        }
        signaled: list[tuple[int, int]] = []

        def kill(identity: snapshot_chain_tests.OwnedPid) -> bool:
            signaled.append((identity.pid, 9))
            live.pop(identity.pid, None)
            return True

        def identity(pid: int) -> snapshot_chain_tests.OwnedPid | None:
            return live.get(pid)

        with (
            patch.object(
                snapshot_chain_tests,
                "pid_identity",
                side_effect=identity,
            ),
            patch.object(snapshot_chain_tests, "signal_owned_pid", side_effect=kill),
            patch.object(snapshot_chain_tests.time, "monotonic", side_effect=[0, 2, 3]),
        ):
            killed = snapshot_chain_tests.cleanup_owned_pids([original, reused])
        self.assertEqual(killed, [110])
        self.assertEqual(signaled, [(110, 9)])
        self.assertIn(120, live)

    def test_worker_signal_is_bound_to_the_checked_pidfd(self):
        identity = snapshot_chain_tests.OwnedPid(110, 10, Path("owned-openvmm"))
        for current in (
            identity,
            snapshot_chain_tests.OwnedPid(110, 11, Path("unrelated-process")),
        ):
            with (
                self.subTest(current=current),
                patch.object(
                    snapshot_chain_tests.os, "pidfd_open", return_value=72, create=True
                ) as opened,
                patch.object(
                    snapshot_chain_tests.signal, "pidfd_send_signal", create=True
                ) as sent,
                patch.object(snapshot_chain_tests.os, "close") as closed,
                patch.object(
                    snapshot_chain_tests, "pid_identity", return_value=current
                ),
            ):
                self.assertEqual(
                    snapshot_chain_tests.signal_owned_pid(identity), current == identity
                )
                opened.assert_called_once_with(110, 0)
                closed.assert_called_once_with(72)
                if current == identity:
                    sent.assert_called_once_with(72, 9, None, 0)
                else:
                    sent.assert_not_called()

    @unittest.skipUnless(
        sys.platform.startswith("linux") and hasattr(os, "pidfd_open"),
        "requires Linux pidfds",
    )
    def test_exact_pidfd_cleanup_terminates_and_reaps_only_its_owned_child(self):
        child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
        try:
            identity = snapshot_chain_tests.pid_identity(child.pid)
            self.assertIsNotNone(identity)
            assert identity is not None
            self.assertEqual(
                snapshot_chain_tests.cleanup_owned_pids([identity]), [child.pid]
            )
            self.assertEqual(child.wait(timeout=5), -9)
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=5)

    def test_publication_crash_kills_the_exact_owned_restored_vmm(self):
        with tempfile.TemporaryDirectory() as temporary:
            run = self.make_run(Path(temporary))
            case = snapshot_chain_tests.ChainCase("ram", "instance-checkpoint")
            directory = run.root / f"{case.name}-crash"
            directory.mkdir()
            self.write_artifact(directory / "A")
            (directory / "A" / "resume.claim").write_bytes(b"spent once")
            a = snapshot_chain_tests.ChainArtifact(directory / "A", "11" * 16, 0, 1)
            process = MagicMock()
            process.__enter__.return_value = process
            process.vm.process.pid = 54321
            process.vm.process.wait.return_value = -9

            def capture_command(_command: str) -> None:
                self.write_artifact(directory / ".B.staging-54321-0-0")
                (directory / "publication.pause").touch()

            process.vm.send_line.side_effect = capture_command
            process.timing = {}
            with (
                patch.object(run, "cold_capture", return_value=(a, {}, b"")),
                patch.object(run, "launch", return_value=process),
                patch.object(run, "ready"),
                patch.object(run, "refusal") as refused,
                patch.object(run, "claim_retry", return_value={"claim": "preserved"}),
                patch.object(snapshot_chain_tests, "artifact_facts", return_value={}),
                patch.object(snapshot_chain_tests.os, "kill") as global_kill,
            ):
                report = run.publication_failure(case, crash=True)
            process.vm.process.kill.assert_called_once_with()
            process.vm.process.wait.assert_called_once_with(timeout=10)
            global_kill.assert_not_called()
            self.assertEqual(report["killed_vmm_pid"], 54321)
            self.assertFalse(report["B_exists"])
            self.assertIn(".B.staging-54321-0-0", report["leftovers"])
            self.assertEqual(
                Path(report["staging_at_pause"]["path"]).name,
                ".B.staging-54321-0-0",
            )
            refused.assert_called_once()
            self.assertFalse((directory / "publication.pause").exists())

    def test_private_copy_duration_comes_from_its_actual_file_lifetime(self):
        with tempfile.TemporaryDirectory() as temporary:
            trace = Path(temporary) / "copy.trace"
            trace.write_text(
                '71 100.000000 openat(AT_FDCWD, "/owned/.openvmm-private-scratch-X/scratch.img", O_RDWR|O_CREAT|O_EXCL, 0600) = 9 <0.000020>\n'
                "71 100.003000 fsync(9) = 0 <0.001000>\n"
                "72 100.090000 close(9) = 0 <0.000010>\n"
                "71 100.005000 close(9) = 0 <0.000010>\n",
                encoding="ascii",
            )
            measurement = snapshot_chain_tests.private_copy_measurement(trace)
            self.assertAlmostEqual(measurement["duration_ms"], 5.01, places=4)
            self.assertEqual(measurement["host_pid"], 71)
            trace.write_text(
                trace.read_text(encoding="ascii").replace(
                    "71 100.005000 close", "73 100.005000 close"
                ),
                encoding="ascii",
            )
            with self.assertRaisesRegex(RuntimeError, "completed private"):
                snapshot_chain_tests.private_copy_measurement(trace)

    def test_restore_fingerprints_stay_outside_ready_and_usable_timing(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            run = self.make_run(root)
            source_path = root / "A"
            self.write_artifact(source_path)
            source = snapshot_chain_tests.ChainArtifact(source_path, "11" * 16, 0, 1)
            case = snapshot_chain_tests.ChainCase("ram", "workload-start")
            events: list[str] = []
            process = MagicMock()
            process.__enter__.return_value = process
            process.started = 0.0
            process.timing = {}
            process.vm.output = (
                b"NVX-TIME-SUPPRESSION ready owner=1:2:restore "
                b"acknowledged=1 monotonic_ns=50 actor_pid=90\n"
                b"NVX-CHAIN-USABLE hop=1\n"
            )
            process.vm.wait.return_value = openvmm_process.OpenvmmProcessResult(
                0, process.vm.output
            )

            def launch(_command: object, _label: object, **_kwargs: object):
                events.append("launch")
                return process

            def fingerprint(_path: Path) -> dict[str, str]:
                events.append("fingerprint")
                return {}

            def marker(_marker: bytes, _timeout: float):
                events.append("usable")

            with (
                patch.object(run, "launch", side_effect=launch),
                patch.object(run, "check", return_value={"private": "absent"}),
                patch.object(
                    snapshot_chain_tests,
                    "artifact_fingerprint",
                    side_effect=fingerprint,
                ),
                patch.object(snapshot_chain_tests, "artifact_facts", return_value={}),
            ):
                process.vm.wait_for_line.side_effect = marker
                run.restore_sample(source, case, "timed")
            self.assertEqual(events, ["fingerprint", "launch", "usable", "fingerprint"])

    def test_direct_claimed_restore_rejects_an_actual_private_copy(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            run = self.make_run(root)
            private = root / ".openvmm-private-scratch-unexpected"
            private.mkdir()
            (private / "scratch.img").write_bytes(b"wrong private backing")
            source = snapshot_chain_tests.ChainArtifact(root / "A", "11" * 16, 0, 1)
            process = MagicMock()
            process.started = 0.0
            process.timing = {}
            process.vm.output = (
                b"NVX-TIME-SUPPRESSION ready owner=1:2:restore "
                b"acknowledged=1 monotonic_ns=50 actor_pid=90\n"
                b"NVX-CHAIN-USABLE hop=1\n"
            )
            with self.assertRaisesRegex(RuntimeError, "direct-claimed restore"):
                run.ready(
                    process,
                    source,
                    snapshot_chain_tests.ChainCase(
                        "scratch", "instance-checkpoint", "direct-claimed"
                    ),
                )

    def test_reusable_capture_costs_are_untraced_and_single_use_copy_is_qualified(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            run = self.make_run(root)
            for tier in ("workload-start", "instance-checkpoint"):
                with self.subTest(tier=tier):
                    case = snapshot_chain_tests.ChainCase(
                        "scratch", cast(snapshot_chain_tests.Tier, tier)
                    )
                    source = snapshot_chain_tests.ChainArtifact(
                        root / f"{tier}-A", "11" * 16, 0, 1
                    )
                    destination = snapshot_chain_tests.ChainArtifact(
                        root / f"{tier}-B", "22" * 16, 1, 2
                    )
                    process = MagicMock()
                    process.__enter__.return_value = process
                    process.timing = {}
                    process.vm.output = b""
                    process.vm.wait.return_value = openvmm_process.OpenvmmProcessResult(
                        0,
                        b"OPENVMM_SNAPSHOT_PROFILE_V1 operation=capture "
                        b"phase=memory_export exclusive=1 duration_ns=100 "
                        b"process_elapsed_ns=200 pid=3\n",
                    )

                    def send(command: str, target: Path = destination.path) -> None:
                        if command == "capture":
                            target.mkdir()

                    process.vm.send_line.side_effect = send

                    def facts(
                        path: Path, _case: object, original: Path = source.path
                    ) -> dict[str, dict[str, int]]:
                        first = 10 if path == original else 20
                        return {
                            "memory.bin": {"st_dev": 1, "st_ino": first},
                            "scratch.img": {
                                "st_dev": 1,
                                "st_ino": first + 1,
                                "allocated_bytes": 8,
                            },
                        }

                    with (
                        patch.object(run, "launch", return_value=process) as launch,
                        patch.object(run, "ready"),
                        patch.object(run, "check", return_value={"private": "absent"}),
                        patch.object(
                            snapshot_chain_tests,
                            "artifact_fingerprint",
                            return_value={},
                        ),
                        patch.object(
                            snapshot_chain_tests, "artifact_facts", side_effect=facts
                        ),
                        patch.object(
                            snapshot_chain_tests,
                            "private_copy_measurement",
                            return_value={"duration_ms": 1.0},
                        ) as copied,
                    ):
                        result = run.capture_successor(source, destination, case, tier)
                    expected = tier == "instance-checkpoint"
                    self.assertEqual(launch.call_args.kwargs["trace_copy"], expected)
                    self.assertEqual(result["capture_traced"], expected)
                    if expected:
                        copied.assert_called_once()
                    else:
                        copied.assert_not_called()

    def test_traced_failure_before_ready_discovers_owned_tracees_before_launcher_exit(
        self,
    ):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            run = self.make_run(root)
            native = MagicMock()
            native.process.pid = 110
            native.process.returncode = -9
            native.process.poll.return_value = None
            launcher = snapshot_chain_tests.OwnedPid(110, 10, Path("strace"))
            controller = snapshot_chain_tests.OwnedPid(120, 11, Path("openvmm"))
            worker = snapshot_chain_tests.OwnedPid(130, 12, Path("openvmm"))
            order: list[str] = []

            def children(_pid: int) -> list[snapshot_chain_tests.OwnedPid]:
                order.append("discover")
                return [controller, worker]

            def close(*_args: object) -> None:
                order.append("launcher-exit")

            def cleanup(owned: Sequence[snapshot_chain_tests.OwnedPid]) -> list[int]:
                self.assertEqual(list(owned), [controller, worker])
                order.append("cleanup")
                return [120, 130]

            native.__exit__.side_effect = close
            with (
                patch.object(
                    snapshot_chain_tests.shutil, "which", return_value="/usr/bin/strace"
                ),
                patch.object(
                    snapshot_chain_tests, "OpenvmmProcess", return_value=native
                ) as launched,
                patch.object(
                    snapshot_chain_tests, "pid_identity", return_value=launcher
                ),
                patch.object(
                    snapshot_chain_tests, "owned_children", side_effect=children
                ),
                patch.object(
                    snapshot_chain_tests, "cleanup_owned_pids", side_effect=cleanup
                ),
                self.assertRaisesRegex(RuntimeError, "before ready"),
            ):
                with run.launch(["openvmm"], "early", trace_copy=True) as owned:
                    self.assertEqual(owned.children, [])
                    raise RuntimeError("phase failed before ready")
            self.assertIn("--kill-on-exit", launched.call_args.args[0])
            self.assertEqual(order, ["discover", "launcher-exit", "cleanup"])
            resource = json.loads(
                (run.output / "early.resources.json").read_text(encoding="utf-8")
            )
            self.assertEqual(
                [row["pid"] for row in resource["owned_children"]], [120, 130]
            )
            self.assertEqual(resource["cleanup_killed_pids"], [120, 130])

    def test_completed_launcher_pid_is_not_reused_for_descendant_discovery(self):
        with tempfile.TemporaryDirectory() as temporary:
            process = MagicMock()
            process.process.pid = 110
            process.process.returncode = 0
            process.process.poll.return_value = 0
            owned = snapshot_chain_tests.ChainVm(
                process, 0.0, Path(temporary) / "resources.json"
            )
            with (
                patch.object(snapshot_chain_tests, "pid_identity") as identity,
                patch.object(snapshot_chain_tests, "owned_children") as discover,
                patch.object(
                    snapshot_chain_tests, "cleanup_owned_pids", return_value=[]
                ),
            ):
                owned.__exit__(None, None, None)
            identity.assert_not_called()
            discover.assert_not_called()

    def test_collected_evidence_ignores_live_console_records_and_rejects_bad_frames(
        self,
    ):
        payload = b"NVX-TIME-SUPPRESSION release owner=2:4:running\n"
        block = self.evidence_block(payload)
        live = b"NVX-TIME-SUPPRESSION release owner=1:2:running\n"
        noisy = (
            live
            + block.replace(
                snapshot_chain_tests.EVIDENCE_DATA,
                live + snapshot_chain_tests.EVIDENCE_DATA,
            )
            + live
        )
        self.assertEqual(snapshot_chain_tests.collected_evidence(noisy), payload)
        for invalid in (
            payload,
            block + block,
            block.replace(
                snapshot_chain_tests.EVIDENCE_BYTES + str(len(payload)).encode(),
                snapshot_chain_tests.EVIDENCE_BYTES + str(len(payload) + 1).encode(),
                1,
            ),
            block.replace(snapshot_chain_tests.EVIDENCE_END, b"wrong-end"),
            block.replace(base64.b64encode(payload), b"not*base64"),
        ):
            with self.subTest(invalid=invalid), self.assertRaises(RuntimeError):
                snapshot_chain_tests.collected_evidence(invalid)

    def test_rollback_requires_the_measured_non_adoptable_release_owner(self):
        output = (
            self.measured_ordering_output()
            .replace(b"name=after-B", b"name=rollback-usable")
            .replace(b"generation=2", b"generation=1")
            .replace(b"owner=2:4:running", b"owner=1:4:running")
        )
        with self.assertRaisesRegex(RuntimeError, "rollback release owner"):
            snapshot_chain_tests.ordering_evidence(
                self.evidence_block(output), "queued", rollback=True
            )
        accepted = snapshot_chain_tests.ordering_evidence(
            self.evidence_block(
                output.replace(b"owner=1:4:running", b"owner=1:4:rollback")
            ),
            "queued",
            rollback=True,
        )
        self.assertEqual(accepted["detector_release"]["owner"], "1:4:rollback")

    def test_chain_platform_gate_names_the_host_and_backend(self):
        def require(path: Path, _description: str) -> Path:
            return path

        for platform, backend in (("win32", "kvm"), ("linux", "whp"), ("linux", "kvm")):
            with (
                self.subTest(platform=platform, backend=backend),
                tempfile.TemporaryDirectory() as temporary,
            ):
                args = nvx.parse_args(
                    [
                        "test-microvm",
                        "--backend",
                        backend,
                        "--scenario",
                        "snapshot-chain",
                        "--output-dir",
                        temporary,
                    ]
                )
                with (
                    patch.object(microvm_tests.sys, "platform", platform),
                    patch.object(microvm_tests, "validate_openvmm_test_backend"),
                    patch.object(microvm_tests, "require_file", side_effect=require),
                    patch.object(microvm_tests, "validate_snapshot_chain_requirements"),
                    patch.object(
                        microvm_tests, "workload_artifact_paths", return_value=[]
                    ),
                    patch.object(microvm_tests, "_run_scenarios") as run,
                    patch.object(
                        microvm_durations, "process_age_seconds", return_value=0.0
                    ),
                ):
                    if platform == "linux" and backend == "kvm":
                        self.assertEqual(microvm_tests.run(args), 0)
                        run.assert_called_once()
                    else:
                        with self.assertRaisesRegex(
                            common.ScriptError, f"host={platform}, backend={backend}"
                        ):
                            microvm_tests.run(args)
                        run.assert_not_called()

    def test_requirements_fail_before_any_default_scenario_runs(self):
        for memory, missing, message in (
            (256, None, "--memory-mib 128"),
            (128, "strace", "strace"),
            (128, "debugfs", "debugfs"),
        ):
            with (
                self.subTest(memory=memory, missing=missing),
                tempfile.TemporaryDirectory() as temporary,
            ):
                args = nvx.parse_args(
                    [
                        "test-microvm",
                        "--backend",
                        "kvm",
                        "--memory-mib",
                        str(memory),
                        "--output-dir",
                        temporary,
                    ]
                )

                def tool(name: str, absent: str | None = missing) -> str | None:
                    return None if name == absent else name

                def require(path: Path, _description: str) -> Path:
                    return path

                with (
                    patch.object(microvm_tests.sys, "platform", "linux"),
                    patch.object(microvm_tests, "validate_openvmm_test_backend"),
                    patch.object(microvm_tests, "require_file", side_effect=require),
                    patch.object(
                        snapshot_chain_tests.shutil, "which", side_effect=tool
                    ),
                    patch.object(microvm_tests, "_run_scenarios") as run,
                    self.assertRaisesRegex(common.ScriptError, message),
                ):
                    microvm_tests.run(args)
                run.assert_not_called()

    def test_phase_failure_survives_exact_worker_cleanup_failure(self):
        with tempfile.TemporaryDirectory() as temporary:
            process = MagicMock()
            vm = snapshot_chain_tests.ChainVm(
                process, 0.0, Path(temporary) / "resources.json"
            )
            original = RuntimeError("capture export failed")
            with (
                patch.object(
                    snapshot_chain_tests,
                    "cleanup_owned_pids",
                    side_effect=RuntimeError("worker cleanup failed"),
                ),
                self.assertRaisesRegex(
                    RuntimeError, "capture export failed.*"
                ) as raised,
            ):
                vm.__exit__(RuntimeError, original, None)
            self.assertIn("worker cleanup failed", str(raised.exception))

    def measured_ordering_output(self, *, releasing: bool = False) -> bytes:
        point = "release-lock-held" if releasing else "queued"
        adopted = 0 if releasing else 1
        elapsed = 100000 if releasing else 500
        outcome = "released" if releasing else "superseded"
        owner = "1:3:capture" if releasing else "1:3:capture;1:2:restore/none/50"
        output = (
            "NVX-TIME-SUPPRESSION-OBS name=original monotonic_ns=1 record_present=0 rcu=0 watchdog=absent hung_task=absent generation=0 restore_status=none\n"
            "NVX-TIME-SUPPRESSION-OBS name=before-B monotonic_ns=10 record_present=1 rcu=1 watchdog=absent hung_task=absent generation=1 restore_status=none\n"
            "NVX-TIME-SUPPRESSION-OBS name=after-B monotonic_ns=200000000 record_present=0 rcu=0 watchdog=absent hung_task=absent generation=2 restore_status=ok\n"
            f"owner={owner} actor_pid=90 adopted={adopted} elapsed_us={elapsed} cpu_us=400 ready_to_start_us=1000\n"
            f"hit=point={point} owner=1:2:restore actor_pid=41 monotonic_ns=10\n"
            f"done=point={point} owner=1:2:restore actor_pid=41 outcome={outcome} done_ns=100\n"
            "owner=2:4:running actor_pid=144 monotonic_ns=190000000 record_present=0 frozen=0\n"
        )
        if releasing:
            output += (
                "NVX-TIME-FLOCK-WAITER pid=90 inode=25 device_major=0 device_minor=16 observed_ns=10000000\n"
                "released=point=release-lock-held requested_ns=90000000\n"
            )
        return output.encode()

    def test_observation_files_preserve_their_sampling_point_despite_async_console_output(
        self,
    ):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        source = microvm_tests._read_script("snapshot-chain.sh.in")
        observation = source.split("observe() {\n", 1)[1].split("\n}\n", 1)[0]
        collection = source.split("evidence() {\n", 1)[1].split("\n}\n", 1)[0]
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "io").mkdir()
            script = (
                "set -eu\nstate=$1\nreading=before\n"
                'nvx_time() { if [ "$2" = suppression-observe ]; then '
                'printf "name=%s reading=%s\\n" "$3" "$reading"; fi; }\n'
                "observe() {\n"
                + observation.replace("/sbin/nvx-time", "nvx_time")
                + "\n}\nevidence() {\n"
                + collection.replace("/sbin/nvx-time", "nvx_time")
                + "\n}\n"
                "observe before-B\n"
                "echo NVX-CHAIN-USABLE\nreading=after\n"
                "echo NVX-TIME-SUPPRESSION barrier-hit asynchronous\n"
                "evidence\n"
            )
            result = subprocess.run(
                [shell, "-s", "--", str(root)],
                input=script,
                text=True,
                capture_output=True,
                timeout=5,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(
                (root / "io" / "observation-before-B").read_text(encoding="ascii"),
                "name=before-B reading=before\n",
            )
            collected = snapshot_chain_tests.collected_evidence(result.stdout.encode())
            self.assertIn(b"name=before-B reading=before\n", collected)
            self.assertNotIn(b"name=before-B reading=after", collected)

    def test_ordering_uses_measured_release_actors_and_real_lock_contention(self):
        queued = self.measured_ordering_output()
        evidence = snapshot_chain_tests.ordering_evidence(
            self.evidence_block(queued), "queued", rollback=False
        )
        self.assertEqual(evidence["preparation"]["elapsed_us"], "500")
        for invalid, message in (
            (
                queued.replace(
                    b"record_present=0 rcu=0 watchdog",
                    b"record_present=1 rcu=0 watchdog",
                ),
                "before completing",
            ),
            (
                queued.replace(b"monotonic_ns=190000000", b"monotonic_ns=210000000"),
                "after the usable",
            ),
            (
                queued
                + b"NVX-TIME-SUPPRESSION release owner=1:2:running actor_pid=41 monotonic_ns=50\n",
                "superseded worker released",
            ),
            (
                queued.replace(b"actor_pid=41 outcome", b"actor_pid=42 outcome"),
                "barrier actor",
            ),
        ):
            with (
                self.subTest(message=message),
                self.assertRaisesRegex(RuntimeError, message),
            ):
                snapshot_chain_tests.ordering_evidence(
                    self.evidence_block(invalid), "queued", rollback=False
                )
        releasing = self.measured_ordering_output(releasing=True)
        measured = snapshot_chain_tests.ordering_evidence(
            self.evidence_block(releasing), "release-lock-held", rollback=False
        )
        self.assertEqual(measured["contended_hold_us"], 80000)
        for invalid, message in (
            (
                releasing.replace(b"NVX-TIME-FLOCK-WAITER ", b"UNRELATED-WAITER "),
                "no real blocked FLOCK",
            ),
            (
                releasing.replace(b"pid=90 inode", b"pid=91 inode"),
                "not B's preparation",
            ),
            (
                releasing.replace(b"elapsed_us=100000", b"elapsed_us=50000"),
                "measured lock contention",
            ),
        ):
            with (
                self.subTest(message=message),
                self.assertRaisesRegex(RuntimeError, message),
            ):
                snapshot_chain_tests.ordering_evidence(
                    self.evidence_block(invalid), "release-lock-held", rollback=False
                )

    def test_registration_and_shared_fixture_rendering(self):
        name = "snapshot-chain"
        self.assertIn(name, microvm_tests.MICROVM_TEST_SCENARIOS)
        self.assertIn(name, microvm_tests.SANDBOX_CONTROL_SCENARIOS)
        self.assertIn(name, microvm_tests.PUBLIC_SANDBOX_SCENARIOS)
        self.assertNotIn(name, microvm_tests.default_suite())
        args = nvx.parse_args(
            [
                "test-microvm",
                "--backend",
                "kvm",
                "--cpu-profile",
                "host",
                "--scenario",
                name,
            ]
        )
        with patch.object(microvm_tests, "run_snapshot_chain") as dispatched:
            microvm_tests._run_scenarios(
                MagicMock(),
                args,
                (name,),
                descriptor=microvm_tests.guest_descriptor("alpine"),
                executable=Path("openvmm"),
                kernel=Path("kernel"),
                initrd=Path("initrd"),
                output_dir=Path("results"),
            )
        self.assertEqual(dispatched.call_args.kwargs["cpu_profile"], "host")
        with patch.object(microvm_tests, "_run_snapshot_chain") as raw:
            microvm_tests.run_snapshot_chain(
                Path("openvmm"),
                Path("kernel"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                output_dir=Path("results"),
            )
        factory = raw.call_args.kwargs["script_factory"]
        for upper in ("none", "ram", "scratch"):
            script = factory(
                upper, "untiered" if upper == "none" else "workload-start", "queued", 0
            )
            self.assertNotRegex(script, r"@[A-Z_]+@")
            self.assertIn(f"selected_upper={upper}", script)
            self.assertIn("NVX-CHAIN-USABLE", script)
            self.assertIn("cgroup.procs", script)


class WorkloadSnapshotScenarioTests(unittest.TestCase):
    def _run_upper(
        self, upper: str, *, fault: str | None = None
    ) -> tuple[list[list[str]], list[bytes], list[list[str]], dict[str, Any]]:
        commands: list[list[str]] = []
        staged: list[bytes] = []
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            distro = root / "ubuntu-distro.erofs"
            distro.write_bytes(b"fixture lower" * 512)
            artifacts = managed_exec_tests.WorkloadArtifacts(
                distro, "layer-id", root / "scratch-template"
            )
            output_dir = root / "logs"
            capture_path = root
            restore_index = 0

            class Process:
                def __init__(self, command: list[str], log_path: Path) -> None:
                    nonlocal capture_path, restore_index
                    commands.append(command)
                    self.restore = "--restore-snapshot" in command
                    self.index = restore_index
                    if self.restore:
                        restore_index += 1
                        self.output = (
                            microvm_tests.WORKLOAD_UPPER_HOOK_MARKER
                            + b"\n"
                            + microvm_tests.WORKLOAD_UPPER_RESTORED_MARKER
                            + b"\n"
                        )
                        if fault == "private-scratch":
                            (
                                capture_path.parent / ".openvmm-private-scratch-leak"
                            ).touch()
                    else:
                        capture_path = Path(
                            command[command.index("--snapshot-destination") + 1]
                        )
                        capture_path.mkdir()
                        files = ["manifest.bin", "state.bin", "memory.bin"]
                        if upper == "scratch":
                            files.append("scratch.img")
                        for name in files:
                            (capture_path / name).write_bytes(name.encode() * 32)
                        self.output = (
                            microvm_tests.BOOT_MARKER
                            + b" alpine\n"
                            + microvm_tests.WORKLOAD_UPPER_FREEZER_MARKER
                            + b"\n"
                        )
                        if fault == "source-boundary":
                            self.output += (
                                microvm_tests.WORKLOAD_UPPER_SOURCE_MARKER + b"\n"
                            )
                    log_path.write_bytes(self.output)

                def wait_for(self, marker: bytes, _timeout: float) -> None:
                    if marker not in self.output:
                        raise RuntimeError(f"missing fake guest marker: {marker!r}")

                def wait_for_line(self, marker: bytes, timeout: float) -> None:
                    self.wait_for(marker, timeout)

                def send_bytes(self, data: bytes) -> None:
                    staged.append(data)

                def send_line(self, clone: str) -> None:
                    machine = f"{self.index + 1:032x}"
                    private = "present" if fault == "private-state" else "absent"
                    after = 1 if fault == "stalled-descendant" else 2
                    self.output += (
                        f"NVX-UPPER-STATE clone={clone} live=live-shell-state "
                        f"cwd=/nvx-work upper=captured-upper private={private} "
                        f"machine={machine} parent=1:2 detached=1:{after}\n"
                    ).encode()
                    self.output += microvm_tests.WORKLOAD_UPPER_VERIFIED_MARKER + b"\n"

                def wait(self, _timeout: float) -> openvmm_process.OpenvmmProcessResult:
                    if self.restore and fault == "artifact-mutation":
                        (capture_path / "memory.bin").write_bytes(b"private dirty page")
                    return openvmm_process.OpenvmmProcessResult(0, self.output)

                def __enter__(self) -> "Process":
                    return self

                def __exit__(self, *_args: object) -> None:
                    pass

            with (
                patch.object(
                    microvm_tests, "load_workload_artifacts", return_value=artifacts
                ),
                patch.object(microvm_tests, "OpenvmmProcess", Process),
                patch.object(microvm_tests, "_expect_process_failure") as rejected,
            ):
                microvm_tests.run_workload_upper_snapshot(
                    Path("openvmm"),
                    Path("kernel"),
                    Path("initrd"),
                    "kvm",
                    upper=upper,
                    memory_mib=128,
                    timeout=30,
                    output_dir=output_dir,
                    cpu_profile="host",
                )
            summary = json.loads(
                (output_dir / f"{upper}-upper-snapshot-summary.json").read_text(
                    encoding="utf-8"
                )
            )
            negatives = [entry.args[0] for entry in rejected.call_args_list]
        return commands, staged, negatives, summary

    def test_upper_commands_and_restore_artifact_isolation(self):
        for upper in ("ram", "scratch"):
            with self.subTest(upper=upper):
                commands, staged, negatives, summary = self._run_upper(upper)
                capture, *restores = commands
                self.assertEqual(len(restores), 12)
                self.assertEqual(capture[capture.index("--cpu-profile") + 1], "host")
                self.assertEqual(
                    capture[capture.index("--snapshot-tier") + 1], "workload-start"
                )
                self.assertEqual(
                    capture.count("--microvm-sandbox-block"), 1 if upper == "ram" else 2
                )
                cmdline = capture[capture.index("--cmdline") + 1].split()
                self.assertEqual("nvx_overlay_upper=ramfs" in cmdline, upper == "ram")
                self.assertEqual(
                    "--snapshot-scratch-restore-mode" in capture, upper == "scratch"
                )
                for command in (*restores, *negatives):
                    self.assertIn("--restore-snapshot", command)
                    self.assertNotIn("--cpu-profile", command)
                    self.assertNotIn("--cmdline", command)
                for command in restores:
                    self.assertEqual(command.count("--microvm-sandbox-block"), 1)
                    block = command[command.index("--microvm-sandbox-block") + 1]
                    self.assertTrue(
                        block.startswith("distro:file:") and block.endswith(",ro")
                    )
                    self.assertEqual(
                        command[command.index("--restore-generation-id") + 1],
                        microvm_tests.WORKLOAD_UPPER_GENERATION,
                    )
                self.assertTrue(
                    any(
                        "--restore-generation-id" not in command
                        for command in negatives
                    )
                )
                self.assertTrue(
                    any(
                        microvm_tests.WORKLOAD_UPPER_OTHER_GENERATION in command
                        for command in negatives
                    )
                )
                self.assertTrue(
                    any("--restore-absent-scratch" in command for command in negatives)
                )
                self.assertTrue(
                    any(
                        "wrong-length.erofs" in " ".join(command)
                        for command in negatives
                    )
                )
                if upper == "ram":
                    self.assertTrue(
                        any(
                            command.count("--microvm-sandbox-block") == 2
                            for command in negatives
                        )
                    )
                    self.assertTrue(
                        any(
                            "--snapshot-scratch-restore-mode" in command
                            for command in negatives
                        )
                    )
                self.assertEqual(len(staged), 1)
                self.assertIn(f"selected_upper={upper}".encode(), staged[0])
                self.assertNotIn(b"@UPPER@", staged[0])
                self.assertEqual(summary["restores"], 12)
                self.assertEqual(summary["isolation_checks"], 12)
                self.assertEqual(len(summary["restore_ms"]), 10)
                self.assertEqual(len(summary["warmup_ms"]), 2)

    def test_scenarios_refuse_state_leaks_and_incoherent_restores(self):
        for upper, fault, message in (
            ("ram", "private-scratch", "materialized private scratch"),
            ("ram", "source-boundary", "source crossed"),
            ("ram", "artifact-mutation", "modified snapshot artifacts"),
            ("scratch", "artifact-mutation", "modified snapshot artifacts"),
            ("scratch", "private-state", "lost isolated private state"),
            ("ram", "stalled-descendant", "detached counter did not advance"),
        ):
            with (
                self.subTest(upper=upper, fault=fault),
                self.assertRaisesRegex(RuntimeError, message),
            ):
                self._run_upper(upper, fault=fault)

    def test_runtime_hook_refuses_membership_in_the_workload_cgroup(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        source = microvm_tests._read_script("workload-upper-snapshot.sh.in")
        hook = source.split("<<'NVX_HOOK'\n", 1)[1].split("\nNVX_HOOK\n", 1)[0]
        for original, replacement in (
            ("state=/run/nvx/upper-fixture", 'state="$root/state"'),
            ("cg=/sys/fs/cgroup/container", 'cg="$root/cgroup"'),
            ("/run/nvx/container.pid", '"$root/container.pid"'),
            ("/proc/self/cgroup", '"$root/self.cgroup"'),
        ):
            hook = hook.replace(original, replacement)
        for inside in (False, True):
            with (
                self.subTest(inside=inside),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                (root / "state" / "io").mkdir(parents=True)
                (root / "cgroup").mkdir()
                (root / "container.pid").write_text("101\n", encoding="ascii")
                (root / "state" / "io" / "parent.pid").write_text(
                    "102\n", encoding="ascii"
                )
                (root / "state" / "io" / "detached.pid").write_text(
                    "103\n", encoding="ascii"
                )
                (root / "cgroup" / "cgroup.procs").write_text(
                    "101\n102\n103\n", encoding="ascii"
                )
                (root / "cgroup" / "cgroup.events").write_text(
                    "populated 1\nfrozen 1\n", encoding="ascii"
                )
                (root / "self.cgroup").write_text(
                    "0::/container\n" if inside else "0::/\n", encoding="ascii"
                )
                result = subprocess.run(
                    [shell, "-s", "--", str(root)],
                    input="root=$1\n" + hook,
                    text=True,
                    capture_output=True,
                    timeout=5,
                )
                self.assertEqual(
                    result.returncode, 1 if inside else 0, result.stdout + result.stderr
                )
                self.assertEqual("NVX-UPPER-HOOK-FROZEN" in result.stdout, not inside)
                if inside:
                    self.assertIn(
                        "hook is in the frozen workload cgroup", result.stderr
                    )

    def test_guest_reports_the_observed_private_state_before_mutation(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        source = microvm_tests._read_script("workload-upper-snapshot.sh.in")
        workload = source.split("<<'NVX_WORKLOAD'\n", 1)[1].split(
            "\nNVX_WORKLOAD\n", 1
        )[0]
        observation = (
            "captured="
            + workload.split("\ncaptured=", 1)[1].split("\nmachine=", 1)[0]
            + "\n"
        )
        report_start = workload.index("printf 'NVX-UPPER-STATE")
        report = workload[report_start : workload.index("\nkill ", report_start)] + "\n"
        script = (
            'set -eu\nbusybox() { "$@"; }\n'
            "LIVE_MARK=live-shell-state\nPWD=/nvx-work\nclone=clone-7\n"
            "machine=112233445566778899aabbccddeeff00\n"
            "parent_before=1\nparent_after=2\ndetached_before=1\ndetached_after=2\n"
            + observation.replace("/bin/busybox", "busybox")
            + "printf 'clone-7\\n' >private-file\n"
            + report
        )
        for present in (False, True):
            with (
                self.subTest(present=present),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                (root / "upper-file").write_text("captured-upper\n", encoding="ascii")
                if present:
                    (root / "private-file").write_text(
                        "another clone\n", encoding="ascii"
                    )
                result = subprocess.run(
                    [shell, "-s"],
                    input=script,
                    cwd=root,
                    text=True,
                    capture_output=True,
                    timeout=5,
                )
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                if present:
                    self.assertIn("private=present", result.stdout)
                    with self.assertRaisesRegex(
                        RuntimeError, "lost isolated private state"
                    ):
                        microvm_tests._workload_upper_identity(
                            result.stdout.encode(), "clone-7"
                        )
                else:
                    self.assertEqual(
                        microvm_tests._workload_upper_identity(
                            result.stdout.encode(), "clone-7"
                        ),
                        "112233445566778899aabbccddeeff00",
                    )

    @unittest.skipIf(os.name == "nt", "requires POSIX executable script fixtures")
    def test_workload_shell_keeps_console_input_while_the_controller_waits(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        source = microvm_tests._read_script("workload-upper-snapshot.sh.in")
        launch = source[source.index("exec 3<&0\n") : source.index("read -r ready <")]
        launch = launch.replace(
            "/run/nvx/container.pid", '"$root/runtime/container.pid"'
        ).replace("/sys/fs/cgroup/container/cgroup.procs", '"$root/cgroup.procs"')
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "runtime").mkdir()
            (root / "bin").mkdir()
            chroot = root / "bin" / "chroot"
            chroot.write_text(
                "#!/bin/sh\nset -eu\n"
                '[ "$(cat "$root/runtime/container.pid")" = "$$" ]\n'
                '[ "$(cat "$root/cgroup.procs")" = "$$" ]\n'
                "IFS= read -r clone\n"
                'printf "%s\\n" "$clone" >"$root/received"\n',
                encoding="ascii",
            )
            chroot.chmod(0o755)
            script = root / "controller.sh"
            script.write_text(
                "set -eu\nroot=$1\nexport root\nstate=$root\n"
                f'{launch}\nwait "$workload"\n',
                encoding="ascii",
            )
            result = subprocess.run(
                [shell, str(script), str(root)],
                input="clone-7\n",
                text=True,
                capture_output=True,
                timeout=5,
                env={
                    **os.environ,
                    "PATH": f"{root / 'bin'}{os.pathsep}{os.environ['PATH']}",
                },
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(
                (root / "received").read_text(encoding="ascii"), "clone-7\n"
            )

    def test_scenarios_use_ubuntu_preflight_and_dispatch_outside_default_shards(self):
        scenarios = ("ram-upper-snapshot", "scratch-upper-snapshot")
        for name in scenarios:
            self.assertIn(name, microvm_tests.MICROVM_TEST_SCENARIOS)
            self.assertIn(name, microvm_tests.PUBLIC_SANDBOX_SCENARIOS)
            self.assertIn(name, microvm_tests.SANDBOX_CONTROL_SCENARIOS)
            self.assertNotIn(name, microvm_tests.default_suite())
        args = nvx.parse_args(
            ["test-microvm", "--backend", "kvm", "--cpu-profile", "host"]
        )
        with patch.object(microvm_tests, "run_workload_upper_snapshot") as run:
            microvm_tests._run_scenarios(
                MagicMock(),
                args,
                scenarios,
                descriptor=microvm_tests.guest_descriptor("alpine"),
                executable=Path("openvmm"),
                kernel=Path("kernel"),
                initrd=Path("initrd"),
                output_dir=Path("results"),
            )
        self.assertEqual(
            [call.kwargs["upper"] for call in run.call_args_list], ["ram", "scratch"]
        )
        self.assertTrue(
            all(call.kwargs["cpu_profile"] == "host" for call in run.call_args_list)
        )


class WorkloadRootedSnapshotTests(unittest.TestCase):
    def test_scenario_runs_only_the_rust_session_and_preserves_its_evidence(self):
        for returncode in (0, 7):
            with (
                self.subTest(returncode=returncode),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary).resolve()
                output = root / "results"
                artifacts = managed_exec_tests.WorkloadArtifacts(
                    root / "distro.erofs", str(uuid.UUID(int=1)), root / "scratch.ext4"
                )
                calls: list[tuple[list[str], dict[str, str]]] = []

                def start(
                    command: list[str],
                    recorded: list[tuple[list[str], dict[str, str]]] = calls,
                    status: int = returncode,
                    **options: Any,
                ) -> MagicMock:
                    environment = cast(dict[str, str], options["env"])
                    recorded.append((command, environment))
                    inputs = json.loads(environment["NVX_WORKLOAD_ROOTED_SNAPSHOT"])
                    vm_dir = Path(inputs["vm_dir"])
                    vm_dir.mkdir()
                    for name in (
                        "openvmm.log",
                        "outcome.json",
                        "placement.txt",
                        "guest.log",
                        "evidence.json",
                    ):
                        (vm_dir / name).write_bytes(name.encode())
                    child = MagicMock()
                    child.wait.return_value = status
                    return child

                with (
                    patch.object(microvm_tests.shutil, "which", return_value="cargo"),
                    patch.object(
                        microvm_tests, "load_workload_artifacts", return_value=artifacts
                    ),
                    patch.object(microvm_tests.BuildConstants, "REPO_ROOT", root),
                    patch.object(microvm_tests.subprocess, "Popen", side_effect=start),
                    patch.object(
                        microvm_tests, "end_openvmm_processes", return_value=()
                    ),
                    redirect_stdout(io.StringIO()),
                ):
                    if returncode:
                        with self.assertRaisesRegex(
                            RuntimeError, "failed with status 7"
                        ):
                            microvm_tests.run_workload_rooted_snapshot(
                                root / "openvmm",
                                root / "kernel",
                                root / "initrd",
                                "kvm",
                                memory_mib=128,
                                timeout=60,
                                output_dir=output,
                                cpu_profile="host",
                            )
                    else:
                        microvm_tests.run_workload_rooted_snapshot(
                            root / "openvmm",
                            root / "kernel",
                            root / "initrd",
                            "kvm",
                            memory_mib=128,
                            timeout=60,
                            output_dir=output,
                            cpu_profile="host",
                        )
                [(command, environment)] = calls
                self.assertEqual(
                    command[-4:],
                    [
                        "--ignored",
                        "--nocapture",
                        "--exact",
                        "host::session::tests::workload_rooted_snapshot::workload_rooted_snapshot",
                    ],
                )
                inputs = json.loads(environment["NVX_WORKLOAD_ROOTED_SNAPSHOT"])
                self.assertEqual(inputs["cpu_profile"], "host")
                self.assertEqual(inputs["memory_mib"], 128)
                self.assertEqual(
                    inputs["scratch_template"], os.fspath(artifacts.scratch_template)
                )
                self.assertTrue(Path(inputs["vm_dir"]).is_absolute())
                self.assertFalse(Path(inputs["vm_dir"]).exists())
                for name in (
                    "openvmm.log",
                    "outcome.json",
                    "placement.txt",
                    "guest.log",
                    "evidence.json",
                ):
                    self.assertEqual(
                        (output / f"workload-rooted-{name}").read_bytes(), name.encode()
                    )

    def test_scenario_dispatches_with_host_profile_and_ubuntu_artifact_preflight(self):
        name = "workload-rooted-snapshot"
        self.assertIn(name, microvm_tests.PUBLIC_SANDBOX_SCENARIOS)
        self.assertIn(name, microvm_tests.SANDBOX_CONTROL_SCENARIOS)
        self.assertNotIn(name, microvm_tests.default_suite())
        args = nvx.parse_args(
            ["test-microvm", "--backend", "kvm", "--cpu-profile", "host"]
        )
        with patch.object(microvm_tests, "run_workload_rooted_snapshot") as run:
            microvm_tests._run_scenarios(
                MagicMock(),
                args,
                (name,),
                descriptor=microvm_tests.guest_descriptor("alpine"),
                executable=Path("openvmm"),
                kernel=Path("kernel"),
                initrd=Path("initrd"),
                output_dir=Path("results"),
            )
        self.assertEqual(run.call_args.kwargs["cpu_profile"], "host")
        self.assertEqual(run.call_count, 1)


class ManagedWorkloadChainTests(unittest.TestCase):
    def acceptance(
        self, root: Path
    ) -> workload_snapshot_chain_tests.WorkloadChainAcceptance:
        artifacts = managed_exec_tests.WorkloadArtifacts(
            root / "distro.erofs",
            "11111111-1111-1111-1111-111111111111",
            root / "scratch.ext4",
        )
        return workload_snapshot_chain_tests.WorkloadChainAcceptance(
            "kvm",
            timeout=60,
            output_dir=root,
            artifacts=artifacts,
            root=root,
            cpu_profile="host",
        )

    def test_real_restore_argv_checks_keep_input_output_and_generation_distinct(self):
        state = Path("state")
        common = [
            "--restore-snapshot",
            str(state / "openvmm"),
            "--snapshot-destination",
            str(state / "openvmm-capture"),
            "--restore-generation-id",
            "source",
        ]
        check = workload_snapshot_chain_tests.validate_restore_arguments
        check(common, state, "ram", "source", "source")
        scratch = [*common, "--snapshot-generation-id", "successor"]
        check(scratch, state, "scratch", "source", "successor")
        for arguments, upper in [
            ([*common, "--restore-memory", "256M"], "ram"),
            ([*common, "--mount-owner", "vmm"], "ram"),
            (scratch, "ram"),
            ([*common, "--snapshot-generation-id", "source"], "scratch"),
            ([*common[:-1], "wrong-source"], "ram"),
        ]:
            with self.assertRaises(RuntimeError):
                check(arguments, state, upper, "source", "successor")

    def test_registration_dispatch_and_preflight_are_host_independent(self):
        name = "workload-snapshot-chain"
        self.assertIn(name, microvm_tests.MICROVM_TEST_SCENARIOS)
        self.assertIn(name, microvm_tests.PUBLIC_SANDBOX_SCENARIOS)
        self.assertIn(name, microvm_tests.SANDBOX_CONTROL_SCENARIOS)
        self.assertNotIn(name, microvm_tests.default_suite())
        args = nvx.parse_args(
            ["test-microvm", "--backend", "kvm", "--cpu-profile", "host"]
        )
        with (
            patch.object(sys, "platform", "linux"),
            patch.object(microvm_tests, "run_workload_snapshot_chain") as run,
        ):
            microvm_tests._run_scenarios(
                MagicMock(),
                args,
                (name,),
                descriptor=microvm_tests.guest_descriptor("alpine"),
                executable=Path("openvmm"),
                kernel=Path("kernel"),
                initrd=Path("initrd"),
                output_dir=Path("results"),
            )
        run.assert_called_once_with(
            "kvm",
            timeout=60,
            output_dir=Path("results"),
            cpu_profile="host",
        )
        for platform, backend in [("win32", "kvm"), ("linux", "whp")]:
            with patch.object(sys, "platform", platform):
                reason = workload_snapshot_chain_tests.support_error(backend)
            assert reason is not None
            self.assertIn(f"host={platform}", reason)
            self.assertIn(f"backend={backend}", reason)
        with (
            patch.object(sys, "platform", "linux"),
            patch.object(
                workload_snapshot_chain_tests.shutil, "which", return_value=None
            ),
        ):
            with self.assertRaisesRegex(common.ScriptError, "debugfs"):
                workload_snapshot_chain_tests.validate_requirements("kvm", timeout=60)

    def test_immediate_chain_checkpoints_are_the_next_cli_operation(self):
        with tempfile.TemporaryDirectory(prefix="nvx-chain-test-") as directory:
            acceptance = self.acceptance(Path(directory))
            operations: list[tuple[str, str, int | None]] = []

            def restore(name: str, *args: Any, **kwargs: Any) -> int:
                operations.append(("restore", name, None))
                return 123

            def capture(name: str, *, upper: str, ready: int | None = None) -> None:
                operations.append(("capture", name, ready))

            with (
                patch.object(acceptance, "initial", return_value=(Path(directory), {})),
                patch.object(acceptance, "restore", side_effect=restore),
                patch.object(acceptance, "capture", side_effect=capture),
                patch.object(acceptance, "verify_state"),
                patch.object(acceptance, "identity"),
                patch.object(acceptance, "shell", return_value=b"3\n"),
                patch.object(acceptance, "stop_and_deprovision"),
                patch.object(workload_snapshot_chain_tests.time, "sleep") as sleep,
            ):
                acceptance.immediate_chain("ram", "r")
            self.assertEqual(
                operations[:5],
                [
                    ("capture", "r-immediate-A", None),
                    ("restore", "r-immediate-A", None),
                    ("capture", "r-immediate-B", 123),
                    ("restore", "r-immediate-B", None),
                    ("capture", "r-immediate-C", 123),
                ],
            )
            sleep.assert_not_called()

    def test_rollback_requires_actual_adoption_owner_and_frozen_release_evidence(self):
        prepared = b"owner=1:3:capture adopted=1 finished_ns=100"
        released = b"owner=1:4:rollback monotonic_ns=200 record_present=0 frozen=1"
        proof = workload_snapshot_chain_tests.rollback_proof(prepared, released)
        self.assertEqual(
            proof["release_while_workload_frozen"]["owner"], "1:4:rollback"
        )
        for before, after in [
            (prepared.replace(b"adopted=1", b"adopted=0"), released),
            (prepared, released.replace(b":rollback", b":restore")),
            (prepared, released.replace(b"record_present=0", b"record_present=1")),
            (prepared, released.replace(b"frozen=1", b"frozen=0")),
            (prepared, released.replace(b"monotonic_ns=200", b"monotonic_ns=50")),
        ]:
            with self.assertRaises(RuntimeError):
                workload_snapshot_chain_tests.rollback_proof(before, after)

    def test_fixture_arms_existing_guest_test_commands_without_new_boot_tokens(self):
        import gzip

        init = 'before\n    exec /sbin/nvx-init "$@"\nafter\n'
        output = workload_snapshot_chain_tests.append_test_initramfs(
            b"original",
            init,
            b"observer",
        )
        archive = gzip.decompress(output[len(b"original") :])
        self.assertTrue(output.startswith(b"original"))
        self.assertIn(b"nvx-time test suppression-barrier arm queued 10000", archive)
        self.assertIn(
            b"nvx-time test suppression-barrier arm release-lock-held 200", archive
        )
        self.assertIn(b"sbin/nvx-chain-observer\0", archive)
        self.assertNotIn(b"nvx_time_test=", archive)
        with self.assertRaisesRegex(RuntimeError, "entry point"):
            workload_snapshot_chain_tests.append_test_initramfs(b"", "bad", b"")


class WorkloadSnapshotAcceptanceTests(unittest.TestCase):
    def test_registered_scenarios_use_ubuntu_preflight_and_never_raw_shards(self):
        args = nvx.parse_args(
            ["test-microvm", "--backend", "kvm", "--cpu-profile", "host"]
        )
        for name in ("workload-snapshot-lifecycle", "workload-snapshot-egress"):
            self.assertIn(name, microvm_tests.MICROVM_TEST_SCENARIOS)
            self.assertIn(name, microvm_tests.PUBLIC_SANDBOX_SCENARIOS)
            self.assertIn(name, microvm_tests.SANDBOX_CONTROL_SCENARIOS)
            self.assertNotIn(name, microvm_tests.default_suite())
            with patch.object(microvm_tests, "run_workload_snapshot") as run:
                microvm_tests._run_scenarios(
                    MagicMock(),
                    args,
                    (name,),
                    descriptor=microvm_tests.guest_descriptor("alpine"),
                    executable=Path("openvmm"),
                    kernel=Path("kernel"),
                    initrd=Path("initrd"),
                    output_dir=Path("results"),
                )
            run.assert_called_once_with(
                "kvm",
                egress=name.endswith("-egress"),
                timeout=args.timeout,
                output_dir=Path("results"),
                cpu_profile="host",
            )

    def test_provision_is_opted_in_but_restore_uses_only_the_named_source(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            artifacts = managed_exec_tests.WorkloadArtifacts(
                root / "distro.erofs",
                "11111111-1111-1111-1111-111111111111",
                root / "scratch.ext4",
            )
            acceptance = workload_snapshot_tests.WorkloadSnapshotAcceptance(
                "kvm",
                timeout=10,
                output_dir=root,
                artifacts=artifacts,
                root=root,
                cpu_profile="host",
            )
            ram = acceptance.provision_options("ram", "")
            scratch = acceptance.provision_options(
                "scratch", workload_snapshot_tests.HOOK
            )
            self.assertIn("--workload-snapshots", ram)
            self.assertIn("--workload-snapshot-hook=", ram)
            self.assertIn("--upper", ram)
            self.assertNotIn("--scratch", ram)
            self.assertIn("--scratch", scratch)
            self.assertNotIn("--upper", scratch)
            with (
                patch.object(nvx_cli, "require_binary", return_value=_FAKE_NVX),
                patch.object(workload_snapshot_tests.subprocess, "run") as run,
            ):
                run.return_value = subprocess.CompletedProcess([], 0, b"", b"")
                acceptance.snapshot_restore("ready")
            command = run.call_args.args[0]
            self.assertEqual(command[3:5], ["snapshot", "restore"])
            for forbidden in (
                "--layer",
                "--upper",
                "--scratch",
                "--memory-mib",
                "--cpu-profile",
                "--network-profile",
                "--workload-snapshots",
                "--entrypoint",
            ):
                self.assertNotIn(forbidden, command)

    def test_egress_fixture_reconnects_a_captured_descriptor_through_real_egress(self):
        options = workload_snapshot_tests.NETWORK
        self.assertEqual(options[options.index("--network-egress") + 1], "allow")
        self.assertEqual(options[options.index("--network-ingress") + 1], "deny")
        self.assertEqual(options[options.index("--host-loopback") + 1], "deny")
        self.assertNotIn("--host-loopback-forward", options)
        script = (
            workload_snapshot_tests.SCRIPTS / "workload-egress-tree.sh.in"
        ).read_text(encoding="utf-8")
        self.assertIn("setsid /bin/bash", script)
        self.assertIn("exec 3<>/dev/tcp/@HOST@/@PORT@", script)
        self.assertLess(script.index("'open\\n'"), script.index('"$d/probe"'))
        self.assertLess(script.index("'old\\n'"), script.index("exec 4<>"))
        self.assertIn("exec 5<>", script)
        self.assertIn('2>"$d/stderr"', script)

    @unittest.skipUnless(sys.platform == "linux", "the fixture is a Linux x86-64 ELF")
    def test_getrandom_fixture_returns_independent_sixteen_byte_samples(self):
        encoded = workload_snapshot_tests.random_program()
        binary = bytes(int(byte, 8) for byte in encoded.split("\\")[1:])
        with tempfile.TemporaryDirectory(dir=Path(__file__).parent) as temporary:
            path = Path(temporary) / "nvx-getrandom-probe"
            path.write_bytes(binary)
            path.chmod(0o700)
            first = subprocess.run([str(path)], capture_output=True, check=True).stdout
            second = subprocess.run([str(path)], capture_output=True, check=True).stdout
        self.assertEqual(len(first), 16)
        self.assertEqual(len(second), 16)
        self.assertNotEqual(first, second)


class MicrovmTests(unittest.TestCase):
    @staticmethod
    def _managed_report(backend: str = "kvm") -> dict[str, object]:
        return {
            "schema_version": 1,
            "instance_id": "33" * 16,
            "backend": backend,
            "outcome": {
                "operation": "managed",
                "category": "success",
                "status_code": 0,
            },
            "network_policy": {
                "status": "not-requested",
                "status_code": 0,
                "mode": "none",
                "allow_rule_count": 0,
                "deny_rule_count": 0,
                "host_loopback": False,
            },
            "teardown": {name: True for name in microvm_tests.OUTCOME_TEARDOWN_FIELDS},
        }

    def _run_managed_lifecycle(
        self,
        output_dir: Path,
        *,
        returncode: int = 0,
        console: bytes = b"NVX-GUEST-BOOT-OK: managed\n",
        report: dict[str, object] | None = None,
        rejected: int = 1,
    ) -> list[tuple[list[str], dict[str, str], object]]:
        """Runs the scenario with a stand-in for the nvx test, which leaves
        `console`, `report`, and `returncode` as the real one would."""
        runs: list[tuple[list[str], dict[str, str], object]] = []

        def start_test(
            command: list[str], *, cwd: object, env: dict[str, str]
        ) -> MagicMock:
            runs.append((command, env, cwd))
            openvmm = cast(list[str], json.loads(env["NVX_MANAGED_LIFECYCLE_COMMAND"]))
            # The test copies the guest console into the output directory.
            output_dir = Path(env["NVX_MANAGED_LIFECYCLE_OUTPUT_DIR"])
            (output_dir / "managed-lifecycle-guest.log").write_bytes(console)
            report_path = Path(openvmm[openvmm.index("--microvm-report") + 1])
            report_path.write_text(
                json.dumps(self._managed_report() if report is None else report),
                encoding="utf-8",
            )
            test = MagicMock()
            test.wait.return_value = returncode
            return test

        with (
            patch.object(microvm_tests.shutil, "which", return_value="cargo"),
            patch.object(microvm_tests.subprocess, "Popen", side_effect=start_test),
            patch.object(microvm_tests, "OpenvmmProcess") as process,
        ):
            process.return_value.__enter__.return_value.wait.return_value = (
                openvmm_process.OpenvmmProcessResult(rejected, b"")
            )
            microvm_tests.run_managed_lifecycle(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initramfs.cpio.gz"),
                "kvm",
                memory_mib=256,
                timeout=5,
                output_dir=output_dir,
            )
        return runs

    def test_managed_lifecycle_runs_the_nvx_test_and_checks_what_it_leaves(self):
        # The unit test of nvx's host control session in
        # src/host/session/tests/managed_lifecycle.rs drives the session; the
        # scenario hands it OpenVMM's command, then checks the outcome report
        # and the guest console.
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            runs = self._run_managed_lifecycle(output_dir)
            preserved = json.loads(
                (output_dir / "managed-outcome.json").read_text(encoding="utf-8")
            )
            # An adversarial campaign requires this report, with its teardown.
            reports, teardown_complete = adversarial_executor._inventory_outcomes(
                output_dir,
                required_names=adversarial_executor._REQUIRED_OUTCOME_REPORTS[
                    "managed-lifecycle"
                ],
            )

        self.assertTrue(teardown_complete, reports)
        self.assertEqual(
            [report["path"] for report in reports], ["managed-outcome.json"]
        )
        self.assertEqual(len(runs), 1)
        command, environment, cwd = runs[0]
        self.assertEqual(
            command,
            [
                "cargo",
                "test",
                "--manifest-path",
                os.fspath(BuildConstants.REPO_ROOT / "nvx" / "Cargo.toml"),
                "--locked",
                "--features",
                "cli",
                "--lib",
                "--",
                "--ignored",
                "--nocapture",
                "--exact",
                "host::session::tests::managed_lifecycle::"
                "a_managed_guest_runs_request_scoped_workloads_until_it_stops",
            ],
        )
        # The repository root selects the pinned Rust release.
        self.assertEqual(cwd, BuildConstants.REPO_ROOT)
        self.assertEqual(environment["OPENVMM_LOG"], "off")
        self.assertEqual(environment["NVX_MANAGED_LIFECYCLE_TIMEOUT"], "5")
        self.assertEqual(
            environment["NVX_MANAGED_LIFECYCLE_OUTPUT_DIR"],
            os.fspath(output_dir.resolve()),
        )
        openvmm = json.loads(environment["NVX_MANAGED_LIFECYCLE_COMMAND"])
        # Cargo runs the test in the nvx directory, so every path is absolute.
        for option in ("--kernel", "--initrd", "--microvm-report"):
            self.assertTrue(Path(openvmm[openvmm.index(option) + 1]).is_absolute())
        self.assertTrue(Path(openvmm[0]).is_absolute())
        # The microVM console listens on a Unix socket beside the control
        # endpoint, or a named pipe of its own, never on TCP, which guests
        # could reach through host loopback (#551), at the endpoint that the
        # test copies it from.
        console = environment["NVX_MANAGED_LIFECYCLE_CONSOLE"]
        self.assertEqual(
            openvmm[openvmm.index("--virtio-console") + 1], f"listen={console}"
        )
        if os.name == "nt":
            self.assertRegex(console, r"\A//\./pipe/openvmm-microvm-[0-9a-f]{32}\Z")
        else:
            report = Path(openvmm[openvmm.index("--microvm-report") + 1])
            self.assertEqual(Path(console), report.parent / "console.sock")
        self.assertNotEqual(console, environment["NVX_MANAGED_LIFECYCLE_ENDPOINT"])
        self.assertEqual(
            openvmm[openvmm.index("--microvm-control-console") + 1],
            f"listen={environment['NVX_MANAGED_LIFECYCLE_ENDPOINT']}",
        )
        for option, value in (
            ("--microvm-workload-identity", "65534:65534"),
            ("--microvm-lifecycle", "managed"),
        ):
            self.assertEqual(openvmm[openvmm.index(option) + 1], value)
        # The guest's init takes the lifecycle and the identity from the CLI's
        # tokens, not from those that OpenVMM's options append.
        self.assertEqual(
            openvmm[openvmm.index("--cmdline") + 1].split()[-2:],
            ["nvx_mode=managed", "nvx_identity=65534:65534"],
        )
        self.assertIn("--microvm-control-auth-stdin", openvmm)
        self.assertEqual(preserved, self._managed_report())

    def test_managed_lifecycle_hands_the_test_an_absolute_pid_journal(self):
        # The nvx test records OpenVMM in an adversarial campaign's journal
        # from the nvx directory, so a relative journal resolves here.
        variable = "NVX_ADVERSARIAL_OPENVMM_PID_JOURNAL"
        relative = os.path.join("journal", "openvmm-pids.jsonl")
        for value, expected in (
            (relative, os.path.abspath(relative)),
            (os.path.abspath(relative), os.path.abspath(relative)),
            (None, None),
        ):
            with (
                self.subTest(value=value),
                tempfile.TemporaryDirectory() as temporary,
                patch.dict(os.environ),
            ):
                os.environ.pop(variable, None)
                if value is not None:
                    os.environ[variable] = value
                runs = self._run_managed_lifecycle(Path(temporary))
                self.assertEqual(runs[0][1].get(variable), expected)

    def test_managed_lifecycle_requires_cargo(self):
        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests.shutil, "which", return_value=None),
            patch.object(microvm_tests.subprocess, "Popen") as popen,
            self.assertRaisesRegex(
                common.ScriptError,
                "runs the nvx test host::session::tests::managed_lifecycle::"
                "a_managed_guest_runs_request_scoped_workloads_until_it_stops with "
                "Cargo, which is not on PATH",
            ),
        ):
            microvm_tests.run_managed_lifecycle(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initramfs.cpio.gz"),
                "kvm",
                memory_mib=256,
                timeout=5,
                output_dir=Path(temporary),
            )
        popen.assert_not_called()

    def test_an_interrupted_managed_lifecycle_ends_the_test_and_its_openvmm(self):
        # A SIGINT that reaches nvx.py alone leaves Cargo's descendants, the
        # test and its OpenVMM, running; the scenario ends and reaps the whole
        # tree while the temporary directory that they use still exists.
        test = MagicMock()
        test.wait.side_effect = KeyboardInterrupt
        roots: list[Path] = []

        def start_test(command: list[str], **options: Any) -> MagicMock:
            openvmm = json.loads(options["env"]["NVX_MANAGED_LIFECYCLE_COMMAND"])
            roots.append(Path(openvmm[openvmm.index("--microvm-report") + 1]).parent)
            return test

        def terminate(process: object, *, process_group: bool) -> None:
            self.assertIs(process, test)
            self.assertFalse(process_group)
            self.assertTrue(roots[0].is_dir())

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests.shutil, "which", return_value="cargo"),
            patch.object(microvm_tests.subprocess, "Popen", side_effect=start_test),
            patch.object(
                microvm_tests, "terminate_process_tree", side_effect=terminate
            ) as terminate_tree,
            patch.object(microvm_tests, "OpenvmmProcess") as process,
            self.assertRaises(KeyboardInterrupt),
        ):
            microvm_tests.run_managed_lifecycle(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initramfs.cpio.gz"),
                "kvm",
                memory_mib=256,
                timeout=5,
                output_dir=Path(temporary),
            )
        terminate_tree.assert_called_once()
        self.assertFalse(roots[0].exists())
        # The scenario ended there, before its other boot.
        process.assert_not_called()

    def test_managed_lifecycle_fails_with_the_test_and_with_the_report(self):
        violation = f"{time_abi.VIOLATION_PREFIX}code=bogus\n".encode()
        failures: tuple[tuple[dict[str, Any], type[Exception], str], ...] = (
            (
                {"returncode": 101},
                RuntimeError,
                "the managed lifecycle test host::session::tests::managed_lifecycle::"
                "a_managed_guest_runs_request_scoped_workloads_until_it_stops failed "
                "with exit status 101",
            ),
            # The guest's own explanation comes before the test's failure.
            (
                {"returncode": 101, "console": violation},
                time_abi.TimeAbiFailure,
                "guest reported time ABI violation",
            ),
            (
                {"report": self._managed_report(backend="whp")},
                RuntimeError,
                "managed lifecycle outcome report was invalid",
            ),
            (
                {"report": {**self._managed_report(), "teardown": {}}},
                RuntimeError,
                "structured outcome report has an invalid teardown outcome",
            ),
            (
                {"rejected": 0},
                RuntimeError,
                "managed lifecycle without a control endpoint was not rejected",
            ),
        )
        for options, error, message in failures:
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
                self.assertRaisesRegex(error, re.escape(message)),
            ):
                self._run_managed_lifecycle(Path(temporary), **options)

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

    @staticmethod
    def _outcome_report(
        backend: str,
        *,
        outcome: dict[str, object],
        policy: dict[str, object],
    ) -> dict[str, object]:
        return {
            "schema_version": 1,
            "instance_id": "11" * 16,
            "backend": backend,
            "outcome": outcome,
            "network_policy": policy,
            "teardown": {name: True for name in microvm_tests.OUTCOME_TEARDOWN_FIELDS},
        }

    # The results of the scenario's first three boots, which run the probe as
    # its identity, refuse an identity that the guest lacks, and reject root.
    WORKLOAD_IDENTITY_CHECKS = (
        openvmm_process.OpenvmmProcessResult(
            0, microvm_tests.WORKLOAD_IDENTITY_MARKER + b"\n"
        ),
        openvmm_process.OpenvmmProcessResult(
            125, b"configured workload UID is unavailable\n"
        ),
        openvmm_process.OpenvmmProcessResult(
            2, b"microVM workload UID must be nonzero\n"
        ),
    )
    WORKLOAD_IDENTITY_REFUSED = openvmm_process.OpenvmmProcessResult(
        125,
        b"NVX-WORKLOAD-ERROR: " + microvm_tests.OPENVMM_IDENTITY_REFUSAL + b"\n",
    )

    def _run_workload_identity(
        self, results: list[openvmm_process.OpenvmmProcessResult]
    ) -> MagicMock:
        with tempfile.TemporaryDirectory() as temporary:
            with patch.object(microvm_tests, "OpenvmmProcess") as process:
                process.return_value.__enter__.return_value.wait.side_effect = results
                microvm_tests.run_workload_identity(
                    Path("openvmm"),
                    Path("kernel"),
                    Path("initrd"),
                    "whp",
                    memory_mib=128,
                    timeout=40,
                    output_dir=Path(temporary),
                )
        return process

    def test_workload_identity_scenario_checks_enforcement_and_rejection(self):
        process = self._run_workload_identity(
            [*self.WORKLOAD_IDENTITY_CHECKS, *[self.WORKLOAD_IDENTITY_REFUSED] * 2]
        )

        self.assertEqual(process.call_count, 5)
        commands = [call.args[0] for call in process.call_args_list]
        self.assertEqual(
            [
                command[command.index("--microvm-workload-identity") + 1]
                for command in commands
            ],
            ["65534:65534", "12345:12345", "0:0", "65534:65534", "12345:12345"],
        )
        self.assertTrue(
            all(
                "nvx_exec=/sbin/nvx-identity-probe"
                in command[command.index("--cmdline") + 1]
                for command in commands
            )
        )
        # The guest's init takes the identity from the CLI's token, which
        # names the identity of OpenVMM's option, but for the last two boots,
        # which must fail closed: one without the CLI's token, and one with
        # another identity.
        self.assertEqual(
            [
                command[command.index("--cmdline") + 1].split()[-1]
                for command in commands
            ],
            [
                "nvx_identity=65534:65534",
                "nvx_identity=12345:12345",
                "nvx_identity=0:0",
                "nvx_exec=/sbin/nvx-identity-probe",
                "nvx_identity=65534:65534",
            ],
        )

    def test_workload_identity_scenario_fails_a_guest_that_does_not_fail_closed(self):
        ran = openvmm_process.OpenvmmProcessResult(
            0, microvm_tests.WORKLOAD_IDENTITY_MARKER + b"\n"
        )
        for results, message in (
            (
                [openvmm_process.OpenvmmProcessResult(80, b"")],
                "a boot with no CLI workload identity did not fail closed",
            ),
            (
                [self.WORKLOAD_IDENTITY_REFUSED, ran],
                "a boot with another CLI workload identity did not fail closed",
            ),
        ):
            with self.subTest(message=message):
                with self.assertRaisesRegex(RuntimeError, message):
                    self._run_workload_identity(
                        [*self.WORKLOAD_IDENTITY_CHECKS, *results]
                    )

    def test_structured_outcome_scenario_covers_exit_policy_and_rejection(self):
        applied = self._outcome_report(
            "whp",
            outcome={
                "operation": "run",
                "category": "guest-exit",
                "status_code": 37,
            },
            policy={
                "status": "applied",
                "status_code": 0,
                "mode": "rules",
                "allow_rule_count": 2,
                "deny_rule_count": 1,
                "host_loopback": "deny",
            },
        )
        rejected = self._outcome_report(
            "whp",
            outcome={
                "operation": "run",
                "category": "vmm-failure",
                "status_code": 1,
            },
            policy={
                "status": "failed",
                "status_code": 1,
                "mode": "rules",
                "allow_rule_count": 1,
                "deny_rule_count": 0,
                "host_loopback": "allow",
            },
        )
        with tempfile.TemporaryDirectory() as temporary:
            with (
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(
                    microvm_tests,
                    "_read_outcome_report",
                    side_effect=(applied, rejected),
                ),
            ):
                active = process.return_value.__enter__.return_value
                active.wait.side_effect = (
                    openvmm_process.OpenvmmProcessResult(
                        37, b"sensitive-output-value\n"
                    ),
                    openvmm_process.OpenvmmProcessResult(
                        2, b"--network-egress is required\n"
                    ),
                )
                microvm_tests.run_structured_outcome(
                    Path("openvmm"),
                    Path("kernel"),
                    Path("initrd"),
                    "whp",
                    memory_mib=128,
                    timeout=40,
                    output_dir=Path(temporary),
                )

        self.assertEqual(process.call_count, 2)
        applied_command = process.call_args_list[0].args[0]
        self.assertIn("--microvm-report", applied_command)
        self.assertEqual(
            applied_command.count("--network-egress-allow"),
            2,
        )
        self.assertEqual(
            applied_command.count("--network-egress-deny"),
            1,
        )
        self.assertEqual(
            applied_command[applied_command.index("--host-loopback") + 1],
            "deny",
        )
        rejected_command = process.call_args_list[1].args[0]
        self.assertNotIn("--network-egress", rejected_command)
        self.assertIn("--network-egress-allow", rejected_command)
        active.send_line.assert_called_once_with(
            "printf 'sensitive-output-value\\n'; /sbin/nvx-exit 37"
        )

    def test_structured_outcome_rejects_boolean_schema_version(self):
        report = self._outcome_report(
            "whp",
            outcome={
                "operation": "run",
                "category": "guest-exit",
                "status_code": 0,
            },
            policy={
                "status": "applied",
                "status_code": 0,
                "mode": "rules",
                "allow_rule_count": 0,
                "deny_rule_count": 0,
                "host_loopback": "deny",
            },
        )
        report["schema_version"] = True
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "outcome.json"
            path.write_text(json.dumps(report), encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "unsupported version"):
                microvm_tests._read_outcome_report(path)

    def test_structured_outcome_preserves_invalid_primary_report(self):
        report = self._outcome_report(
            "whp",
            outcome={
                "operation": "run",
                "category": "guest-exit",
                "status_code": 37,
            },
            policy={
                "status": "applied",
                "status_code": 0,
                "mode": "rules",
                "allow_rule_count": 2,
                "deny_rule_count": 1,
                "host_loopback": "deny",
            },
        )
        teardown = cast(dict[str, object], report["teardown"])
        teardown[next(iter(teardown))] = False
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            with (
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(
                    microvm_tests,
                    "_read_outcome_report",
                    return_value=report,
                ),
            ):
                active = process.return_value.__enter__.return_value
                active.wait.return_value = openvmm_process.OpenvmmProcessResult(
                    37, b"sensitive-output-value\n"
                )
                with self.assertRaisesRegex(RuntimeError, "incomplete teardown"):
                    microvm_tests.run_structured_outcome(
                        Path("openvmm"),
                        Path("kernel"),
                        Path("initrd"),
                        "whp",
                        memory_mib=128,
                        timeout=40,
                        output_dir=output,
                    )
            preserved = json.loads(
                (output / "structured-outcome.json").read_text(encoding="utf-8")
            )
        self.assertEqual(preserved, report)

    def test_structured_outcome_preserves_invalid_rejection_report(self):
        applied = self._outcome_report(
            "whp",
            outcome={
                "operation": "run",
                "category": "guest-exit",
                "status_code": 37,
            },
            policy={
                "status": "applied",
                "status_code": 0,
                "mode": "rules",
                "allow_rule_count": 2,
                "deny_rule_count": 1,
                "host_loopback": "deny",
            },
        )
        rejected = self._outcome_report(
            "whp",
            outcome={
                "operation": "run",
                "category": "vmm-failure",
                "status_code": 1,
            },
            policy={
                "status": "failed",
                "status_code": 1,
                "mode": "rules",
                "allow_rule_count": 1,
                "deny_rule_count": 0,
                "host_loopback": "allow",
            },
        )
        teardown = cast(dict[str, object], rejected["teardown"])
        teardown[next(iter(teardown))] = False
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            with (
                patch.object(microvm_tests, "OpenvmmProcess") as process,
                patch.object(
                    microvm_tests,
                    "_read_outcome_report",
                    side_effect=(applied, rejected),
                ),
            ):
                active = process.return_value.__enter__.return_value
                active.wait.side_effect = (
                    openvmm_process.OpenvmmProcessResult(
                        37, b"sensitive-output-value\n"
                    ),
                    openvmm_process.OpenvmmProcessResult(
                        2, b"--network-egress is required\n"
                    ),
                )
                with self.assertRaisesRegex(RuntimeError, "leaked host resources"):
                    microvm_tests.run_structured_outcome(
                        Path("openvmm"),
                        Path("kernel"),
                        Path("initrd"),
                        "whp",
                        memory_mib=128,
                        timeout=40,
                        output_dir=output,
                    )
            preserved = json.loads(
                (output / "structured-outcome-rejected.json").read_text(
                    encoding="utf-8"
                )
            )
        self.assertEqual(preserved, rejected)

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

    def _run_workload_snapshot(
        self,
        tier: str,
        *,
        scratch: bool = False,
        mounted: bool = True,
        freezer: bool = True,
        timeout: bool = False,
        hook: bool = True,
        restored: bool = False,
        thaw_failure: bool = False,
        cancel_failure: bool = False,
        cancel_status: int = 1,
    ) -> tuple[int, str, list[str], str | None]:
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        source = (
            Path(__file__).parents[1] / "guest" / "common" / "nvx-snapshot"
        ).read_text(encoding="utf-8")
        for original, replacement in (
            ("/run/nvx", "$root/runtime"),
            ("/sys/fs/cgroup/container", "$root/cgroup"),
            ("/proc/cmdline", '"$root/cmdline"'),
            ("/etc/machine-id", '"$root/machine-id"'),
            ("/sbin/nvx-time", "nvx_time"),
            ("/sbin/nvx-reseed", "nvx_reseed"),
            ("/sbin/nvx-exit", "nvx_exit"),
            (">/dev/console", '>>"$root/console"'),
        ):
            source = source.replace(original, replacement)
        source = source.replace(
            "configured_snapshot_tier=",
            "write_back_host_shares() { record shares; }\nconfigured_snapshot_tier=",
            1,
        )
        prelude = r"""
root=$NVX_SNAPSHOT_FIXTURE_ROOT
export root
record() {
    value=$(cat "$root/cgroup/cgroup.freeze" 2>/dev/null || echo missing)
    printf '%s freeze=%s\n' "$*" "$value" >>"$root/calls"
}
mountpoint() { [ "$NVX_FIXTURE_MOUNTED" = true ]; }
sync() { record sync; }
sleep() { :; }
grep() {
    case "$*" in
        *cgroup.events*)
            record frozen
            [ "$NVX_FIXTURE_TIMEOUT" = false ] || return 1
            ;;
    esac
    command grep "$@"
}
fsfreeze() {
    record "fsfreeze $1"
    [ "$1:$NVX_FIXTURE_THAW_FAILURE" != -u:true ]
}
nvx_exit() {
    if [ "$1" = 1 ]; then record terminate; else record "terminate $1"; fi
}
nvx_reseed() { printf '112233445566778899aabbccddeeff00\n'; }
hostname() { :; }
nsenter() { record identity; }
nvx_time() {
    case "$1" in
        generation-id) printf '00112233445566778899aabbccddeeff\n' ;;
        pre-capture)
            [ "$2" = --owner-output ] || return 1
            record pre-capture
            printf '0:1:capture;-\n'
            ;;
        cancel-capture)
            [ "$2:$3" = '--owner:0:1:capture;-' ] || return 1
            record cancel
            if [ "$NVX_FIXTURE_CANCEL_FAILURE" = true ]; then
                return "$NVX_FIXTURE_CANCEL_STATUS"
            fi
            ;;
        restore-finish) record acknowledge ;;
        capture)
            [ "$5:$6" = '--owner:0:1:capture;-' ] || return 1
            record capture
            printf 'entropy\n' >"$root/runtime/restore-entropy"
            echo $$ >"$root/runtime/container.pid"
            printf '%s\n' "$NVX_FIXTURE_METADATA"
            ;;
    esac
}
"""
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "runtime").mkdir()
            (root / "cgroup").mkdir()
            freeze = root / "cgroup" / "cgroup.freeze"
            if freezer:
                freeze.write_text("0\n", encoding="ascii")
            (root / "cgroup" / "cgroup.events").write_text(
                "populated 1\nfrozen 1\n", encoding="ascii"
            )
            (root / "runtime" / "workload-machine-id").write_text(
                "captured\n", encoding="ascii"
            )
            if hook:
                runtime_hook = root / "runtime" / "runtime-post-restore"
                runtime_hook.write_text(
                    '#!/bin/sh\nprintf "hook\\n" >>"$root/calls"\n',
                    encoding="ascii",
                )
                runtime_hook.chmod(0o755)
            tokens = [] if tier == "legacy" else [f"nvx_snapshot_tier={tier}"]
            if scratch:
                tokens.append("virtio_mmio.device=0x1000@0xd0006000:22")
            (root / "cmdline").write_text(" ".join(tokens) + "\n", encoding="ascii")
            result = subprocess.run(
                [shell, "-s", "--", *([] if tier == "legacy" else ["--tier", tier])],
                input=prelude + source,
                text=True,
                capture_output=True,
                timeout=10,
                env={
                    **os.environ,
                    "NVX_SNAPSHOT_FIXTURE_ROOT": str(root),
                    "NVX_FIXTURE_MOUNTED": str(scratch and mounted).lower(),
                    "NVX_FIXTURE_TIMEOUT": str(timeout).lower(),
                    "NVX_FIXTURE_THAW_FAILURE": str(thaw_failure).lower(),
                    "NVX_FIXTURE_CANCEL_FAILURE": str(cancel_failure).lower(),
                    "NVX_FIXTURE_CANCEL_STATUS": str(cancel_status),
                    "NVX_FIXTURE_METADATA": (
                        "1 4 0 0 112233445566778899aabbccddeeff00 - 0"
                        if restored
                        else "0"
                    ),
                },
            )
            return (
                result.returncode,
                result.stderr,
                (root / "calls").read_text(encoding="ascii").splitlines()
                if (root / "calls").exists()
                else [],
                freeze.read_text(encoding="ascii").strip() if freeze.exists() else None,
            )

    def test_ram_workload_snapshot_freezes_without_scratch(self):
        for tier in ("workload-start", "instance-checkpoint"):
            with self.subTest(tier=tier):
                status, stderr, calls, freeze = self._run_workload_snapshot(tier)
                self.assertEqual((status, stderr, freeze), (0, "", "0"))
                self.assertEqual(
                    calls,
                    [
                        "pre-capture freeze=0",
                        "frozen freeze=1",
                        "shares freeze=1",
                        "capture freeze=1",
                        "cancel freeze=1",
                    ],
                )
                status, stderr, calls, _ = self._run_workload_snapshot(
                    tier, freezer=False
                )
                self.assertEqual(status, 1)
                self.assertIn("workload cgroup freezer is unavailable", stderr)
                self.assertEqual(
                    calls, ["pre-capture freeze=missing", "cancel freeze=missing"]
                )
        status, stderr, calls, freeze = self._run_workload_snapshot(
            "workload-start", timeout=True
        )
        self.assertEqual((status, freeze), (1, "0"))
        self.assertIn("timed out freezing the workload cgroup", stderr)
        self.assertNotIn("capture freeze=1", calls)
        self.assertLess(len(calls), 600)
        self.assertEqual(calls[-1], "cancel freeze=1")

    def test_scratch_workload_snapshot_freezes_in_order_and_unwinds(self):
        for restored in (False, True):
            with self.subTest(restored=restored):
                status, stderr, calls, freeze = self._run_workload_snapshot(
                    "workload-start", scratch=True, restored=restored
                )
                self.assertEqual((status, stderr, freeze), (0, "", "0"))
                preparation = [
                    "pre-capture freeze=0",
                    "frozen freeze=1",
                    "sync freeze=1",
                    "fsfreeze -f freeze=1",
                    "shares freeze=1",
                    "capture freeze=1",
                ]
                self.assertEqual(calls[: len(preparation)], preparation)
                self.assertIn("fsfreeze -u freeze=1", calls)
                if restored:
                    self.assertLess(
                        calls.index("hook"), calls.index("acknowledge freeze=1")
                    )
                    self.assertLess(
                        calls.index("acknowledge freeze=1"),
                        calls.index("fsfreeze -u freeze=1"),
                    )
                    self.assertNotIn("cancel freeze=0", calls)
                else:
                    self.assertEqual(
                        calls[-2:], ["cancel freeze=1", "fsfreeze -u freeze=1"]
                    )
        status, stderr, calls, freeze = self._run_workload_snapshot(
            "workload-start", scratch=True, thaw_failure=True
        )
        self.assertEqual((status, freeze), (1, "1"))
        self.assertIn(
            "failed to thaw the scratch filesystem; terminating the VM", stderr
        )
        self.assertEqual(calls[-1], "terminate freeze=1")
        self.assertNotIn("cancel freeze=0", calls)

    def test_takeover_rollback_failure_never_thaws_or_reports_usable(self):
        status, stderr, calls, freeze = self._run_workload_snapshot(
            "workload-start", scratch=True, cancel_failure=True
        )
        self.assertEqual((status, freeze), (1, "1"))
        self.assertIn("failed to complete time repair before rollback", stderr)
        self.assertEqual(calls[-2:], ["cancel freeze=1", "terminate freeze=1"])
        self.assertNotIn("fsfreeze -u freeze=1", calls)

    def test_takeover_rollback_violation_keeps_its_time_status_before_any_thaw(self):
        for expected in (193, 195):
            with self.subTest(status=expected):
                status, stderr, calls, freeze = self._run_workload_snapshot(
                    "workload-start",
                    scratch=True,
                    cancel_failure=True,
                    cancel_status=expected,
                )
                self.assertEqual((status, freeze), (expected, "1"))
                self.assertIn("failed to complete time repair before rollback", stderr)
                self.assertEqual(
                    calls[-2:], ["cancel freeze=1", f"terminate {expected} freeze=1"]
                )
                self.assertNotIn("fsfreeze -u freeze=1", calls)

    def test_workload_snapshot_requires_runtime_hook_with_either_upper(self):
        for scratch in (False, True):
            with self.subTest(scratch=scratch):
                status, stderr, calls, freeze = self._run_workload_snapshot(
                    "workload-start", scratch=scratch, hook=False
                )
                self.assertEqual((status, calls, freeze), (1, [], "0"))
                self.assertIn("workload-start capture requires a runtime hook", stderr)
                self.assertEqual(
                    self._run_workload_snapshot("workload-start", scratch=scratch)[0], 0
                )
        status, stderr, calls, _ = self._run_workload_snapshot(
            "workload-start", scratch=True, mounted=False
        )
        self.assertEqual((status, calls), (1, []))
        self.assertIn("paired capture requires mounted scratch", stderr)
        status, stderr, calls, _ = self._run_workload_snapshot("platform", scratch=True)
        self.assertEqual((status, calls), (1, []))
        self.assertIn("fresh-scratch capture requires unmounted scratch", stderr)

    def test_workload_freeze_preserves_legacy_and_platform_preparation(self):
        for tier, scratch, expected in (
            ("legacy", False, False),
            ("legacy", True, True),
            ("platform", True, False),
        ):
            with self.subTest(tier=tier, scratch=scratch):
                status, stderr, calls, freeze = self._run_workload_snapshot(
                    tier, scratch=scratch, mounted=tier != "platform"
                )
                self.assertEqual((status, stderr, freeze), (0, "", "0"))
                self.assertEqual("frozen freeze=1" in calls, expected)
                self.assertEqual("fsfreeze -f freeze=1" in calls, expected)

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
        pre_capture = snapshot.index(
            "preparation_owner=$(/sbin/nvx-time pre-capture --owner-output) || exit 1"
        )
        freeze = snapshot.index('echo 1 >"$container_cgroup/cgroup.freeze"')
        capture = snapshot.index("/sbin/nvx-time capture")
        self.assertLess(pre_capture, freeze)
        self.assertLess(freeze, capture)
        # A takeover rollback completes time repair before it thaws either barrier.
        cleanup_start = snapshot.index("cleanup() {")
        cleanup = snapshot[cleanup_start : snapshot.index("\n}\n", cleanup_start)]
        self.assertLess(
            cleanup.index("nvx-time cancel-capture"), cleanup.index("cgroup.freeze")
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
                "fail_closed_status",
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

    def _run_host_share_write_back(
        self,
        mountinfo: str,
        stats: Sequence[str | None],
        *,
        failing_sync: int | None = None,
        pass_limit: int | None = None,
        prelude: str = "",
        script: str = "write_back_host_shares\n",
    ) -> tuple[int, str, list[str]]:
        """Run nvx-snapshot's write-back of the host shares that `mountinfo`
        mounts, and return the shell's status, its stderr, and the calls of
        the stand-ins of debugfs and sync(1), which record them in order.

        Pass N reads `stats[N - 1]`, and cannot read a missing or None entry.
        The `failing_sync`th sync fails, and `pass_limit` replaces the limit of
        1,024 passes. `prelude` runs before the functions are defined, and
        `script` after the stand-ins are."""
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        snapshot = (
            Path(__file__).parents[1] / "guest" / "common" / "nvx-snapshot"
        ).read_text(encoding="utf-8")
        start = snapshot.index("list_host_shares() {")
        end = snapshot.index("\n}\n", snapshot.index("write_back_host_shares() {")) + 3
        functions = snapshot[start:end].replace(
            "/proc/self/mountinfo", '"$root/mountinfo"'
        )
        if pass_limit is not None:
            limit = '[ "$passes" -ge 1024 ]'
            self.assertIn(limit, functions)
            functions = functions.replace(limit, f'[ "$passes" -ge {pass_limit} ]')
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "mountinfo").write_text(mountinfo, encoding="ascii", newline="\n")
            for index, text in enumerate(stats, 1):
                if text is not None:
                    (root / f"stats-{index}").write_text(
                        text, encoding="ascii", newline="\n"
                    )
            if failing_sync is not None:
                (root / f"sync-fail-{failing_sync}").touch()
            result = subprocess.run(
                [shell, "-s", "--", temporary],
                input=(
                    "set -eu\n"
                    'root="$1"\n'
                    'echo 0 >"$root/passes"\n'
                    'echo 0 >"$root/syncs"\n'
                    ': >"$root/calls"\n'
                    f"{prelude}"
                    f"{functions}"
                    "read_writeback_stats() {\n"
                    '    pass=$(($(cat "$root/passes") + 1))\n'
                    '    echo "$pass" >"$root/passes"\n'
                    '    printf \'%s\\n\' "stats $*" >>"$root/calls"\n'
                    '    cat "$root/stats-$pass" 2>/dev/null\n'
                    "}\n"
                    "sync() {\n"
                    '    count=$(($(cat "$root/syncs") + 1))\n'
                    '    echo "$count" >"$root/syncs"\n'
                    '    printf \'%s\\n\' "sync $*" >>"$root/calls"\n'
                    '    [ ! -e "$root/sync-fail-$count" ]\n'
                    "}\n"
                    f"{script}"
                ),
                text=True,
                capture_output=True,
                timeout=30,
                check=False,
            )
            calls = (root / "calls").read_text(encoding="ascii").splitlines()
        return result.returncode, result.stderr, calls

    def test_host_share_write_back_repeats_until_no_inode_is_dirty(self):
        status, stderr, calls = self._run_host_share_write_back(
            _ONE_SHARE_MOUNTINFO,
            [_bdi_stats(2, io=1), _bdi_stats(0, more_io=1), _bdi_stats(0)],
        )
        self.assertEqual((status, stderr), (0, ""))
        # Each pass syncs the share through its whole mount, and so does the
        # pass that counts no dirty inode, whose sync waits for the writes
        # still in flight.
        self.assertEqual(calls, [f"stats {_ONE_SHARE_STATS}", "sync -f /mnt/share"] * 3)

    def test_host_share_write_back_skips_a_guest_without_host_shares(self):
        status, stderr, calls = self._run_host_share_write_back(
            "22 1 0:20 / /proc rw - proc proc rw\n"
            "60 25 8:1 / /data rw - ext4 /dev/vda rw\n",
            [],
        )
        self.assertEqual((status, stderr, calls), (0, "", []))

    def test_host_share_write_back_names_one_mount_of_each_share(self):
        status, stderr, calls = self._run_host_share_write_back(
            # A share mounted whole, and one mounted only below its root, whose
            # mount points mountinfo escapes and one of which holds a newline.
            "31 25 0:42 / /mnt/share rw - virtiofs microvm rw\n"
            "40 25 0:50 /child /bound\\012line rw - virtiofs microvm rw\n"
            "41 25 0:50 /child /srv/my\\040data\\134x rw - virtiofs microvm rw\n"
            "42 25 0:42 /0 /mnt/share/again rw - virtiofs microvm rw\n",
            [_bdi_stats(1) + _bdi_stats(0), _bdi_stats(0) + _bdi_stats(0)],
        )
        self.assertEqual((status, stderr), (0, ""))
        stats = "/sys/kernel/debug/bdi/0:42/stats /sys/kernel/debug/bdi/0:50/stats"
        self.assertEqual(
            calls,
            [f"stats {stats}", "sync -f /mnt/share", "sync -f /srv/my data\\x"] * 2,
        )

        status, stderr, calls = self._run_host_share_write_back(
            "50 25 0:60 /x /only\\012newline rw - virtiofs microvm rw\n",
            [_bdi_stats(0)],
        )
        self.assertEqual(
            (status, stderr, calls),
            (1, "nvx-snapshot: no mount point of host share 0:60 can be named\n", []),
        )

    def test_host_share_write_back_continues_while_passes_make_progress(self):
        counts = [5, 3, 3, 2, 0]
        status, stderr, calls = self._run_host_share_write_back(
            _ONE_SHARE_MOUNTINFO, [_bdi_stats(count) for count in counts]
        )
        self.assertEqual((status, stderr), (0, ""))
        self.assertEqual(
            calls, [f"stats {_ONE_SHARE_STATS}", "sync -f /mnt/share"] * len(counts)
        )

    def test_host_share_write_back_fails_when_passes_stall(self):
        # Three passes in a row that count no fewer dirty inodes than the pass
        # before each fail, however many passes made progress before them.
        for counts in ([4, 4, 4, 4], [1, 2, 3, 4], [2, 1, 1, 1, 1]):
            status, stderr, calls = self._run_host_share_write_back(
                _ONE_SHARE_MOUNTINFO,
                [_bdi_stats(count) for count in counts] + [_bdi_stats(0)],
            )
            self.assertEqual(
                (status, stderr),
                (
                    1,
                    "nvx-snapshot: the host shares kept dirty pages through "
                    f"{len(counts)} write-back passes\n",
                ),
                counts,
            )
            self.assertEqual(
                calls,
                [f"stats {_ONE_SHARE_STATS}", "sync -f /mnt/share"] * len(counts),
                counts,
            )

    def test_host_share_write_back_bounds_its_passes(self):
        # Counts that fall in every other pass never stall three times in a
        # row, so only the limit of passes ends them.
        status, stderr, calls = self._run_host_share_write_back(
            _ONE_SHARE_MOUNTINFO,
            [_bdi_stats(count) for count in [2, 1] * 4],
            pass_limit=6,
        )
        self.assertEqual(
            (status, stderr),
            (
                1,
                "nvx-snapshot: the host shares kept dirty pages through 6 "
                "write-back passes\n",
            ),
        )
        self.assertEqual(calls.count("sync -f /mnt/share"), 6)

    def test_host_share_write_back_refuses_unreadable_or_malformed_lists(self):
        for stats in (
            None,
            "b_dirty: 1\nb_io: 0\n",
            "b_dirty: 1\nb_io: x\nb_more_io: 0\n",
            "b_dirty: -1\nb_io: 0\nb_more_io: 0\n",
            "b_dirty:\nb_io: 0\nb_more_io: 0\n",
            "b_dirty: 1\nb_io: 0\nb_more_io: 0\nb_io: 0\n",
        ):
            status, stderr, calls = self._run_host_share_write_back(
                _ONE_SHARE_MOUNTINFO, [stats, _bdi_stats(0)]
            )
            self.assertEqual(
                (status, stderr, calls),
                (
                    1,
                    "nvx-snapshot: cannot read the writeback lists of the host "
                    "shares\n",
                    [f"stats {_ONE_SHARE_STATS}"],
                ),
                stats,
            )

    def test_host_share_write_back_refuses_a_failed_sync(self):
        # The sync of the pass that counts no dirty inode waits for the
        # writes in flight, so its failure refuses the capture too.
        for failing_sync in (1, 2):
            status, stderr, calls = self._run_host_share_write_back(
                _ONE_SHARE_MOUNTINFO,
                [_bdi_stats(1), _bdi_stats(0)],
                failing_sync=failing_sync,
            )
            self.assertEqual(
                (status, stderr),
                (
                    1,
                    "nvx-snapshot: failed to write back the host share at /mnt/share\n",
                ),
            )
            self.assertEqual(
                calls,
                [f"stats {_ONE_SHARE_STATS}", "sync -f /mnt/share"] * failing_sync,
            )

    def test_failed_host_share_write_back_thaws_and_requests_no_capture(self):
        snapshot = (
            Path(__file__).parents[1] / "guest" / "common" / "nvx-snapshot"
        ).read_text(encoding="utf-8")
        # Every capture writes the shares back after the cleanup trap and the
        # paired barriers are in place, and before the request.
        write_back = snapshot.index("write_back_host_shares || exit 1")
        self.assertLess(snapshot.index("trap cleanup EXIT"), write_back)
        self.assertLess(snapshot.index('fsfreeze -f "$scratch_mount"'), write_back)
        self.assertLess(write_back, snapshot.index("/sbin/nvx-time capture"))

        helpers_start = snapshot.index("console_status() {")
        cleanup_end = snapshot.index("\n}\n", snapshot.index("cleanup() {")) + 3
        helpers = (
            snapshot[helpers_start:cleanup_end]
            .replace(">/dev/console", '>>"$root/console"')
            .replace("/sbin/nvx-exit", "nvx_exit")
            .replace("/sbin/nvx-time", "nvx_time")
        )
        status, stderr, calls = self._run_host_share_write_back(
            _ONE_SHARE_MOUNTINFO,
            [None],
            prelude=(
                'container_cgroup="$root/cgroup"\n'
                'scratch_mount="$root/scratch"\n'
                'mkdir "$container_cgroup"\n'
                'echo 1 >"$container_cgroup/cgroup.freeze"\n'
                "container_frozen=true\n"
                "scratch_frozen=true\n"
                "stall_detectors_suppressed=true\n"
                "preparation_owner='0:1:capture;-'\n"
                "post_restore_pending=false\n"
                "fsfreeze() {\n"
                '    printf \'%s\\n\' "fsfreeze $1" >>"$root/calls"\n'
                "}\n"
                "nvx_time() {\n"
                '    freeze=$(cat "$container_cgroup/cgroup.freeze")\n'
                '    printf \'%s\\n\' "nvx-time $* freeze=$freeze" >>"$root/calls"\n'
                "}\n"
                "nvx_exit() {\n"
                '    printf \'%s\\n\' "nvx-exit $*" >>"$root/calls"\n'
                "}\n"
                f"{helpers}"
            ),
            script=(
                "trap cleanup EXIT\n"
                "write_back_host_shares || exit 1\n"
                "nvx_time capture\n"
            ),
        )
        # The guest requests no capture and repairs time before thawing scratch/workload.
        self.assertEqual(
            (status, stderr),
            (1, "nvx-snapshot: cannot read the writeback lists of the host shares\n"),
        )
        self.assertEqual(
            calls,
            [
                f"stats {_ONE_SHARE_STATS}",
                "nvx-time cancel-capture --owner 0:1:capture;- freeze=1",
                "fsfreeze -u",
            ],
        )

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
            "TimeAbiMonitor(command)",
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

    def test_lifecycle_uses_one_vcpu_linux_guest(self):
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ) as boot_command,
            patch.object(
                microvm_tests,
                "run_guest_script",
                side_effect=_lifecycle_run(
                    "NVX-GUEST-BOOT-OK: alpine\nNVX-LIFECYCLE-OK\n"
                ),
            ) as run_guest_script,
        ):
            microvm_tests.run_lifecycle(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=45,
                log_path=Path("lifecycle.log"),
            )

        # The builder's default attaches the boot console, whose kernel console
        # must replace the early console.
        boot_command.assert_called_once_with(
            Path("openvmm"),
            "kvm",
            Path("vmlinux"),
            Path("initrd"),
            128,
            "quiet loglevel=0",
            cpu_profile=None,
        )
        self.assertEqual(run_guest_script.call_args.args[0], ["openvmm", "boot"])
        script = run_guest_script.call_args.args[1]
        self.assertIn("NVX-LIFECYCLE-OK", script)
        self.assertIn("/^LOC:/", script)
        self.assertEqual(
            run_guest_script.call_args.args[2],
            microvm_tests.LIFECYCLE_COMPLETION_MARKER,
        )
        self.assertEqual(run_guest_script.call_args.kwargs["timeout"], 45)
        self.assertEqual(
            run_guest_script.call_args.kwargs["log_path"],
            Path("lifecycle.log"),
        )

    def test_lifecycle_requires_a_quiet_console(self):
        # OpenVMM's log, the guest's markers, and the echo of the staged
        # script, which names a kernel log message but is not one.
        quiet = (
            '   0.000632698s  INFO openvmm_entry:  version="0.4.0"\r\n'
            "NVX-GUEST-BOOT-OK: alpine\r\n"
            "> case \"$log\" in *'bootconsole [earlyxe90] enabled'*) ;; esac\r\n"
            "NVX-LIFECYCLE-OK\r\n"
        )
        microvm_tests.check_quiet_console(quiet)
        printed = "[    0.000000] Linux version 6.18.38 (root@buildkitsandbox)\r\n"
        written = microvm_tests.LIFECYCLE_BYTE_CHANNEL_OUTPUT
        for text, stderr in (
            (printed + quiet, written),
            (quiet.replace("NVX-GUEST", printed + "NVX-GUEST"), written),
            # The early console prints on the byte channel, on OpenVMM's stderr.
            (quiet, printed.encode() + written),
        ):
            with self.subTest(text=text, stderr=stderr):
                with (
                    patch.object(
                        microvm_tests, "workload_boot_command", return_value=["vmm"]
                    ),
                    patch.object(
                        microvm_tests,
                        "run_guest_script",
                        side_effect=_lifecycle_run(text, stderr),
                    ),
                    self.assertRaisesRegex(
                        RuntimeError,
                        r"quiet loglevel=0 printed the kernel log line "
                        r"'\[    0\.000000\] Linux version 6\.18\.38 "
                        r"\(root@buildkitsandbox\)'$",
                    ),
                ):
                    microvm_tests.run_lifecycle(
                        Path("openvmm"),
                        Path("vmlinux"),
                        Path("initrd"),
                        "kvm",
                        memory_mib=128,
                        timeout=45,
                        log_path=Path("lifecycle.log"),
                    )

    def test_lifecycle_finds_its_marker_whatever_order_its_streams_arrive_in(self):
        # OpenVMM relays the byte channel and the boot console with no order
        # between them, so the byte channel's bytes can reach the harness on
        # either side of the marker, which in CI run 41973357177 split them
        # after 5 of 6 (#1290).
        written = microvm_tests.LIFECYCLE_BYTE_CHANNEL_OUTPUT
        for split in range(len(written) + 1):
            with (
                self.subTest(split=split),
                tempfile.TemporaryDirectory() as temporary,
                patch.object(
                    microvm_tests, "workload_boot_command", return_value=["vmm"]
                ),
                patch.object(
                    benchmark,
                    "InteractiveProcess",
                    side_effect=functools.partial(_ByteChannelGuest, split),
                ) as spawn,
                patch.object(benchmark, "_try_peak_rss", return_value=1024),
            ):
                log_path = Path(temporary) / "lifecycle.log"
                microvm_tests.run_lifecycle(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initrd"),
                    "whp",
                    memory_mib=128,
                    timeout=5,
                    log_path=log_path,
                )
                self.assertIs(spawn.call_args.kwargs["separate_stderr"], True)
                # The log holds the byte channel's lines whole, where each
                # one ended.
                before = written[: written.rfind(b"\n", 0, split) + 1]
                self.assertEqual(
                    log_path.read_bytes(),
                    b"NVX-GUEST-BOOT-OK: alpine\r\nNVX-GUEST-SCRIPT-START\r\n"
                    + before
                    + b"NVX-LIFECYCLE-OK\r\n"
                    + written[len(before) :],
                )

    def test_lifecycle_requires_the_byte_channels_bytes_in_order(self):
        written = microvm_tests.LIFECYCLE_BYTE_CHANNEL_OUTPUT
        console = "NVX-GUEST-BOOT-OK: alpine\r\nNVX-LIFECYCLE-OK\r\n"
        for stderr, passes in (
            # OpenVMM writes its own warnings to stderr too.
            (FALLBACK_WARNING + written, True),
            (b"", False),
            # A terminal's output processing ends each line with CR LF.
            (written.replace(b"\n", b"\r\n"), False),
            (written[3:] + written[:3], False),
        ):
            with (
                self.subTest(stderr=stderr),
                patch.object(
                    microvm_tests, "workload_boot_command", return_value=["vmm"]
                ),
                patch.object(
                    microvm_tests,
                    "run_guest_script",
                    side_effect=_lifecycle_run(console, stderr),
                ),
                nullcontext()
                if passes
                else self.assertRaisesRegex(
                    RuntimeError,
                    "^OpenVMM's stderr lacks the byte channel's bytes "
                    "00 0d 0a 7f ff 0a, in order; it ends with ",
                ),
            ):
                microvm_tests.run_lifecycle(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initrd"),
                    "kvm",
                    memory_mib=128,
                    timeout=45,
                    log_path=Path("lifecycle.log"),
                )

    def test_lifecycle_script_exits_on_unexpected_command_failure(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")

        script = microvm_tests._read_script("lifecycle.sh")
        prologue, separator, _ = script.partition("\nprintf '\\013' | dd")
        self.assertTrue(separator)
        prologue = prologue.replace("nvx-exit", "record_exit")
        result = subprocess.run(
            [shell],
            input=(
                "record_exit() { printf 'NVX-EXIT %s\\n' \"$1\"; }\n"
                f"{prologue}\n"
                "false\n"
            ),
            text=True,
            capture_output=True,
            timeout=5,
            check=False,
        )

        self.assertEqual(result.returncode, 1)
        self.assertEqual(
            result.stdout.splitlines(),
            ["NVX-LIFECYCLE-FAIL code=1", "NVX-EXIT 1"],
        )

    def test_lifecycle_script_writes_the_bytes_that_the_scenario_checks(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        script = microvm_tests._read_script("lifecycle.sh")
        tail = script[script.index("for octal in") : script.index("nvx-exit 0")]
        # With dd as cat, the bytes that the script writes to the byte
        # channel reach stdout, before its marker.
        result = subprocess.run(
            [shell],
            input=b"dd() { cat; }\n" + tail.encode(),
            capture_output=True,
            timeout=10,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout,
            microvm_tests.LIFECYCLE_BYTE_CHANNEL_OUTPUT
            + microvm_tests.LIFECYCLE_COMPLETION_MARKER
            + b"\n",
        )

    def test_lifecycle_script_checks_the_early_console(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        script = microvm_tests._read_script("lifecycle.sh")
        # The scenario runs the function that this test runs.
        self.assertIn("\ncheck_early_console\n", script)
        start = script.index("check_early_console() {\n")
        end = script.index("\n}\n", start) + len("\n}\n")
        function = script[start:end]

        def unknown(parameters: str) -> str:
            return (
                f'Unknown kernel command line parameters "{parameters}", '
                "will be passed to user space."
            )

        enabled = "printk: legacy bootconsole [earlyxe90] enabled"
        disabled = "printk: legacy bootconsole [earlyxe90] disabled"
        others = unknown("nvx_lifecycle=oneshot")
        passed_on = unknown("earlycon=xe9 nvx_lifecycle=oneshot")
        for lines, code in (
            ((enabled, others, disabled), None),
            ((others, disabled), 44),
            ((enabled, others), 45),
            ((enabled, passed_on, disabled), 46),
        ):
            with self.subTest(code=code):
                log = "".join(f"[    0.000000] {line}\n" for line in lines)
                result = subprocess.run(
                    [shell],
                    input=(
                        "set -eu\n"
                        'fail() { echo "NVX-LIFECYCLE-FAIL code=$1"; exit "$1"; }\n'
                        f"dmesg() {{ cat <<'NVX_LOG'\n{log}NVX_LOG\n}}\n"
                        f"{function}check_early_console\n"
                        "echo NVX-EARLY-CONSOLE-OK\n"
                    ),
                    text=True,
                    capture_output=True,
                    timeout=10,
                    check=False,
                )
                if code is None:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(
                        result.stdout.splitlines(), ["NVX-EARLY-CONSOLE-OK"]
                    )
                else:
                    self.assertEqual(result.returncode, code, result.stderr)
                    self.assertEqual(
                        result.stdout.splitlines(),
                        [f"NVX-LIFECYCLE-FAIL code={code}"],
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
            cpu_profile=None,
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
        self.assertEqual(microvm_tests.MICROVM_EXPLICIT_SCENARIOS, ("smp-lapic",))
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
            cpu_profile=None,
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

    def test_command_line_limit_fills_the_guest_kernel_buffer(self):
        self.assertIn("command-line-limit", microvm_tests.MICROVM_TEST_SCENARIOS)
        # The tokens that OpenVMM reports around the caller's, ending with its
        # network bootstrap.
        head = "earlycon=xe9 console=hvc0 reboot=t panic=-1 quiet loglevel=0"
        tail = (
            "nr_cpus=1 virtio_mmio.device=0x1000@0xd0000000:16 virtnet_ip=10.0.0.2 "
            "virtnet_mask=255.255.255.0 virtnet_gw=10.0.0.1 "
            "virtnet_ip6=fd00::a00:2/120 virtnet_gw6=fd00::a00:1"
        )

        def line(padding: int) -> str:
            return f"{head} cmdline_limit.padding={'x' * padding} {tail}"

        padding = 2048 - len(line(1))
        self.assertEqual(len(line(padding)), 2047)
        refused = openvmm_process.OpenvmmProcessResult(
            1, b"Error: " + microvm_tests.COMMAND_LINE_LIMIT_ERROR + b"\n"
        )

        def guest(text: str) -> microvm_tests.GuestScriptResult:
            return _guest_script_result(
                f"NVX-COMMAND-LINE: {text}\r\nNVX-COMMAND-LINE-LIMIT-OK\r\n",
                # The echo of the staged script, cut before its marker.
                transcript='NVX-COMMAND-LINE: %s\\n\' "$(cat /proc/cmdline)"\r\n',
            )

        def run_scenario(
            longest: str, over: openvmm_process.OpenvmmProcessResult
        ) -> tuple[MagicMock, MagicMock]:
            with (
                tempfile.TemporaryDirectory() as temporary,
                patch.object(
                    microvm_tests,
                    "run_guest_script",
                    side_effect=[guest(line(1)), guest(longest)],
                ) as run_guest_script,
                patch.object(microvm_tests, "OpenvmmProcess") as process,
            ):
                process.return_value.__enter__.return_value.wait.return_value = over
                microvm_tests.run_command_line_limit(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initrd"),
                    "whp",
                    memory_mib=128,
                    timeout=60,
                    output_dir=Path(temporary),
                )
            return run_guest_script, process

        run_guest_script, process = run_scenario(line(padding), refused)
        commands = [call.args[0] for call in run_guest_script.call_args_list]
        commands.append(process.call_args.args[0])
        self.assertEqual(
            [command[command.index("--cmdline") + 1] for command in commands],
            [
                f"quiet loglevel=0 cmdline_limit.padding={'x' * length}"
                for length in (1, padding, padding + 1)
            ],
        )
        for command in commands:
            self.assertEqual(command[command.index("--net") + 1], "10.0.0.2/24")
        for call in run_guest_script.call_args_list:
            self.assertEqual(
                call.args[1:],
                (
                    microvm_tests._read_script("command-line-limit.sh"),
                    microvm_tests.COMMAND_LINE_LIMIT_COMPLETION_MARKER,
                ),
            )
        self.assertEqual(
            [call.kwargs["log_path"].name for call in run_guest_script.call_args_list],
            ["command-line-limit-shortest.log", "command-line-limit.log"],
        )

        # A guest that lost a token, or an OpenVMM that boots or fails
        # otherwise one byte over the limit, fails the scenario.
        for longest, over, message in (
            (line(padding)[:-1], refused, "not the expected 2047-byte one"),
            (
                line(padding),
                openvmm_process.OpenvmmProcessResult(
                    0, microvm_tests.BOOT_MARKER + b" alpine\n"
                ),
                "did not refuse",
            ),
            (
                line(padding),
                openvmm_process.OpenvmmProcessResult(1, b"Error: other\n"),
                "did not refuse",
            ),
        ):
            with (
                self.subTest(message=message),
                self.assertRaisesRegex(RuntimeError, message),
            ):
                run_scenario(longest, over)

    def test_command_line_limit_script_requires_the_last_token_route(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        route = (
            "00000000000000000000000000000000 00 00000000000000000000000000000000 00 "
            "fd00000000000000000000000a000001 00000400 00000001 00000000 00000003 "
            "eth0\n"
        )
        command_line = "console=hvc0 virtnet_gw6=fd00::a00:1"
        for name, table, status, expected in (
            ("route", route, 0, "NVX-COMMAND-LINE-LIMIT-OK"),
            ("no-route", "", 20, "NVX-COMMAND-LINE-LIMIT-FAIL code=20"),
        ):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                (root / "proc" / "net").mkdir(parents=True)
                (root / "proc" / "cmdline").write_text(
                    command_line + "\n", encoding="ascii"
                )
                (root / "proc" / "net" / "ipv6_route").write_text(
                    table, encoding="ascii"
                )
                path = root / "command-line-limit.sh"
                path.write_text(
                    "nvx_exit() { :; }\n"
                    + microvm_tests._read_script("command-line-limit.sh")
                    .replace("nvx-exit", "nvx_exit")
                    .replace("/proc/", f"{root.as_posix()}/proc/"),
                    encoding="utf-8",
                    newline="\n",
                )
                result = subprocess.run(
                    [shell, path.as_posix()],
                    capture_output=True,
                    text=True,
                    timeout=10,
                    check=False,
                )
                self.assertEqual(
                    result.returncode, status, result.stdout + result.stderr
                )
                self.assertIn(f"NVX-COMMAND-LINE: {command_line}\n", result.stdout)
                self.assertIn(expected, result.stdout)

    def test_runner_runs_the_command_line_limit_scenario(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = nvx.parse_args(
                ["test-microvm", "--backend", "mshv", "--output-dir", temporary]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(
                    microvm_tests, "MICROVM_TEST_SCENARIOS", ("command-line-limit",)
                ),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_command_line_limit") as run,
            ):
                self.assertEqual(microvm_tests.run(args), 0)

        run.assert_called_once()
        self.assertEqual(run.call_args.args[3], "mshv")
        self.assertEqual(run.call_args.kwargs["output_dir"], Path(temporary))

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

    def test_ipv6_egress_identity_embeds_the_directional_network(self):
        prefix = int(ipaddress.IPv6Address("fd00::"))
        for ipv4, ipv6 in (
            (
                microvm_tests.DIRECTIONAL_NETWORK_GUEST_IPV4,
                microvm_tests.DIRECTIONAL_NETWORK_GUEST_IPV6,
            ),
            (
                microvm_tests.DIRECTIONAL_NETWORK_GATEWAY_IPV4,
                microvm_tests.DIRECTIONAL_NETWORK_GATEWAY_IPV6,
            ),
        ):
            self.assertEqual(
                ipaddress.IPv6Address(prefix | int(ipaddress.IPv4Address(ipv4))),
                ipaddress.IPv6Address(ipv6),
            )
        ipv4_prefix_length = int(microvm_tests.DIRECTIONAL_NETWORK_CIDR.split("/")[1])
        self.assertEqual(
            microvm_tests.DIRECTIONAL_NETWORK_IPV6_PREFIX_LENGTH,
            96 + ipv4_prefix_length,
        )
        self.assertEqual(
            microvm_tests._ipv6_identity_values(),
            {
                "GUEST_IPV6": "fd00::c000:202",
                "GATEWAY_IPV6": "fd00::c000:201",
                "PREFIX_LENGTH": "120",
                "GUEST_IPV6_HEX": "fd0000000000000000000000c0000202",
                "GATEWAY_IPV6_HEX": "fd0000000000000000000000c0000201",
                "PREFIX_LENGTH_HEX": "78",
                "ANY_IPV6_HEX": "0" * 32,
            },
        )

    def test_ipv6_egress_cases_cover_families_and_precedence(self):
        cases = microvm_tests._ipv6_egress_cases(
            "192.0.2.1", "fd00::c000:201", 20000, 20001
        )
        gateway = "fd00::c000:201/128"
        named_tcp = f"{gateway}:tcp:20000"
        every_probe = set(microvm_tests.IPV6_EGRESS_PROBES)
        lowered = {}
        for case in cases:
            compiled = _compile({"allow": list(case.allow), "deny": list(case.deny)})
            lowered[case.name] = (
                case.default,
                compiled.allow,
                compiled.deny,
                set(case.reached),
                case.dns,
            )
        # The guest names the IPv4 gateway as its DNS server when the policy
        # allows DNS to it, and otherwise the IPv6 gateway when it allows DNS
        # to that one.
        self.assertEqual(
            lowered,
            {
                "allow-all": ("allow", (), (), every_probe, "192.0.2.1"),
                "deny-all": ("deny", (), (), set(), None),
                "allow-ipv6-tcp-port": (
                    "deny",
                    (named_tcp,),
                    (),
                    {"tcp6-named"},
                    None,
                ),
                # The range lowers to one native range rule.
                "allow-ipv6-tcp-range": (
                    "deny",
                    (f"{gateway}:tcp:20000-20001",),
                    (),
                    {"tcp6-named", "tcp6-other"},
                    None,
                ),
                "allow-ipv6-udp-icmp": (
                    "deny",
                    (f"{gateway}:icmp", f"{gateway}:udp"),
                    (),
                    {"udp6-named", "icmp6"},
                    "fd00::c000:201",
                ),
                "deny-ipv6-tcp-port": (
                    "deny",
                    ("::/0",),
                    (named_tcp,),
                    {"tcp6-other", "udp6-named", "icmp6"},
                    "fd00::c000:201",
                ),
                "allow-tcp-port-without-to": (
                    "deny",
                    ("0.0.0.0/0:tcp:20000", "::/0:tcp:20000"),
                    (),
                    {"tcp6-named", "tcp4-named"},
                    None,
                ),
                "allow-ipv4-only": (
                    "deny",
                    ("0.0.0.0/0",),
                    (),
                    {"tcp4-named"},
                    "192.0.2.1",
                ),
                "deny-ipv6-only": (
                    "allow",
                    (),
                    ("fd00::/8",),
                    {"tcp4-named"},
                    "192.0.2.1",
                ),
            },
        )

    def _run_ipv6_egress(
        self,
        output_dir: Path,
        *,
        leaked: tuple[str, str] | None = None,
        guest_report: tuple[str, str, str] | None = None,
        dns_report: tuple[str, str] | None = None,
        changed_restore: bytes = b"restore-time egress policy does not match",
        snapshot_reached: frozenset[str] = frozenset(("tcp6-named",)),
    ) -> tuple[MagicMock, MagicMock]:
        endpoints = {
            name: MagicMock(spec=socket.socket)
            for name in ("tcp6-named", "tcp6-other", "udp6-named", "tcp4-named")
        }
        for name, endpoint in endpoints.items():
            endpoint.getsockname.return_value = (
                "::1",
                20001 if name == "tcp6-other" else 20000,
            )
        cases = {
            case.name: case
            for case in microvm_tests._ipv6_egress_cases(
                microvm_tests.DIRECTIONAL_NETWORK_GATEWAY_IPV4,
                microvm_tests.DIRECTIONAL_NETWORK_GATEWAY_IPV6,
                20000,
                20001,
            )
        }
        current: list[str] = []

        def guest(
            command: list[str], _script: str, _marker: bytes, **_kwargs: object
        ) -> microvm_tests.GuestScriptResult:
            policy = Path(command[command.index("--network-egress-policy-file") + 1])
            name = policy.name.removeprefix("ipv6-egress-").removesuffix("-policy.json")
            current.append(name)
            reports = {
                probe: "sent"
                if probe.startswith("udp")
                else "reached"
                if probe in cases[name].reached
                else "blocked"
                for probe in microvm_tests.IPV6_EGRESS_PROBES
            }
            if guest_report is not None and guest_report[0] == name:
                reports[guest_report[1]] = guest_report[2]
            dns = cases[name].dns or "none"
            if dns_report is not None and dns_report[0] == name:
                dns = dns_report[1]
            text = f"NVX-IPV6-EGRESS-DNS {dns}\r\n"
            text += "".join(
                f"NVX-L3-L4-PROBE {probe}={value}\r\n"
                for probe, value in reports.items()
            )
            return _guest_script_result(
                text + "NVX-IPV6-EGRESS-OK\r\n",
                # The tty echoes script lines, which must not count as reports.
                transcript='> echo "NVX-IPV6-EGRESS-DNS ${dns:-none}"\r\n',
            )

        class FakeServer:
            def __init__(
                self, served: dict[str, socket.socket], _timeout: float
            ) -> None:
                self.snapshot = list(served) == ["tcp6-named"]
                if self.snapshot:
                    assert served["tcp6-named"] is endpoints["tcp6-named"]
                else:
                    assert served == endpoints

            def __enter__(self) -> "FakeServer":
                return self

            def __exit__(self, *_: object) -> None:
                pass

            def finish(self) -> frozenset[str]:
                if self.snapshot:
                    return snapshot_reached
                name = current[-1]
                reached = set(cases[name].reached - {"icmp6"})
                if leaked is not None and leaked[0] == name:
                    reached.add(leaked[1])
                return frozenset(reached)

        with (
            patch.object(
                microvm_tests, "_bind_ipv6_egress_ports", return_value=endpoints
            ),
            patch.object(microvm_tests, "_EgressProbeServer", FakeServer),
            patch.object(
                microvm_tests, "run_guest_script", side_effect=guest
            ) as run_guest_script,
            patch.object(microvm_tests, "OpenvmmProcess") as openvmm_process,
        ):
            wait = openvmm_process.return_value.__enter__.return_value.wait
            wait.side_effect = (
                MagicMock(returncode=0, output=b"NVX-IPV6-EGRESS-BEFORE\r\n"),
                MagicMock(returncode=1, output=changed_restore),
                MagicMock(returncode=0, output=b"NVX-IPV6-EGRESS-AFTER\r\n"),
                MagicMock(
                    returncode=2,
                    output=b"IPv6 prefix /129 is outside the supported range",
                ),
            )
            try:
                microvm_tests.run_ipv6_egress_policy(
                    Path("openvmm"),
                    Path("vmlinux"),
                    Path("initramfs"),
                    "whp",
                    memory_mib=128,
                    timeout=1,
                    output_dir=output_dir,
                )
            finally:
                for endpoint in endpoints.values():
                    endpoint.close.assert_called_once_with()
        return run_guest_script, openvmm_process

    def test_ipv6_egress_policy_runs_every_case_through_public_nvx_run(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            run_guest_script, openvmm_process = self._run_ipv6_egress(output_dir)

            cases = microvm_tests._ipv6_egress_cases(
                microvm_tests.DIRECTIONAL_NETWORK_GATEWAY_IPV4,
                microvm_tests.DIRECTIONAL_NETWORK_GATEWAY_IPV6,
                20000,
                20001,
            )
            self.assertEqual(run_guest_script.call_count, len(cases))
            public_run = nvx_cli.command_line(("run",))
            for call, case in zip(run_guest_script.call_args_list, cases, strict=True):
                policy_path = output_dir / f"ipv6-egress-{case.name}-policy.json"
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
                        case.default,
                        "--network-ingress",
                        "deny",
                        "--network-egress-policy-file",
                        str(policy_path),
                        "--cmdline",
                        "quiet loglevel=0",
                    ],
                )
                self.assertEqual(
                    json.loads(policy_path.read_text(encoding="utf-8")),
                    {"allow": list(case.allow), "deny": list(case.deny)},
                )
                script = call.args[1]
                self.assertNotIn("@", script)
                self.assertIn("'http://[fd00::c000:201]:20000/tcp6-named' &\n", script)
                self.assertIn("'http://[fd00::c000:201]:20001/tcp6-other' &\n", script)
                self.assertIn("'http://192.0.2.1:20000/tcp4-named' &\n", script)
                self.assertEqual(
                    call.args[2], microvm_tests.IPV6_EGRESS_COMPLETION_MARKER
                )
                self.assertIs(call.kwargs["contain_process_tree"], True)

            launched = [call.args[0] for call in openvmm_process.call_args_list]
            self.assertEqual(len(launched), 4)
            capture, changed, restore, invalid = launched
            ipv6_rule = "fd00::c000:201/128:tcp:20000"
            self.assertEqual(
                capture[capture.index("--snapshot-destination") + 2 :],
                ["--network-egress", "deny", "--network-egress-allow", ipv6_rule],
            )
            self.assertEqual(
                capture[capture.index("--net") + 1],
                microvm_tests.DIRECTIONAL_NETWORK_CIDR,
            )
            for restored, rule in (
                (changed, "192.0.2.1/32:tcp:20000"),
                (restore, ipv6_rule),
            ):
                self.assertIn("--restore-snapshot", restored)
                self.assertNotIn("--net", restored)
                self.assertEqual(
                    restored[restored.index("--network-profile") :],
                    [
                        "--network-profile",
                        "portable",
                        "--virtio-console",
                        "console",
                        "--network-egress",
                        "deny",
                        "--network-egress-allow",
                        rule,
                    ],
                )
            self.assertEqual(
                invalid[-4:],
                [
                    "--network-egress",
                    "deny",
                    "--network-egress-allow",
                    "fd00::c000:201/129",
                ],
            )
            process = openvmm_process.return_value.__enter__.return_value
            process.wait_for.assert_any_call(microvm_tests.BOOT_MARKER, 1)
            process.wait_for.assert_any_call(microvm_tests.IPV6_EGRESS_AFTER_MARKER, 1)
            staged = process.send_bytes.call_args.args[0].decode()
            self.assertIn("http://[fd00::c000:201]:20000/tcp6-named", staged)
            self.assertIn("nvx-snapshot\n", staged)

            results = json.loads(
                (output_dir / "ipv6-egress-policy-results.json").read_text(
                    encoding="utf-8"
                )
            )
            self.assertEqual(results["guest_ipv6"], "fd00::c000:202/120")
            self.assertEqual(results["gateway_ipv6"], "fd00::c000:201")
            self.assertEqual(results["ports"], {"named": 20000, "other": 20001})
            by_case = {case["case"]: case for case in results["cases"]}
            self.assertEqual(list(by_case), [case.name for case in cases])
            self.assertEqual(
                by_case["deny-ipv6-tcp-port"]["host_reached"],
                ["tcp6-other", "udp6-named"],
            )
            self.assertEqual(by_case["deny-ipv6-tcp-port"]["guest"]["icmp6"], "reached")
            self.assertEqual(by_case["allow-ipv4-only"]["host_reached"], ["tcp4-named"])
            self.assertEqual(by_case["deny-all"]["host_reached"], [])
            tcp_range = by_case["allow-ipv6-tcp-range"]
            self.assertEqual(tcp_range["host_reached"], ["tcp6-named", "tcp6-other"])
            self.assertEqual(
                tcp_range["native_rules"],
                {"allow": ["fd00::c000:201/128:tcp:20000-20001"], "deny": []},
            )
            # A rule without destinations reaches both families.
            without_to = by_case["allow-tcp-port-without-to"]
            self.assertEqual(without_to["host_reached"], ["tcp4-named", "tcp6-named"])
            self.assertEqual(
                without_to["native_rules"],
                {"allow": ["0.0.0.0/0:tcp:20000", "::/0:tcp:20000"], "deny": []},
            )
            self.assertEqual(by_case["deny-ipv6-only"]["default"], "allow")
            self.assertEqual(
                {name: case["dns"] for name, case in by_case.items()},
                {
                    "allow-all": "192.0.2.1",
                    "deny-all": "none",
                    "allow-ipv6-tcp-port": "none",
                    "allow-ipv6-tcp-range": "none",
                    "allow-ipv6-udp-icmp": "fd00::c000:201",
                    "deny-ipv6-tcp-port": "fd00::c000:201",
                    "allow-tcp-port-without-to": "none",
                    "allow-ipv4-only": "192.0.2.1",
                    "deny-ipv6-only": "192.0.2.1",
                },
            )

    def test_ipv6_egress_policy_requires_the_expected_dns_server(self):
        for name, reported, expected in (
            ("allow-ipv6-udp-icmp", "none", "fd00::c000:201"),
            ("allow-ipv6-udp-icmp", "192.0.2.1", "fd00::c000:201"),
            ("allow-ipv6-tcp-port", "fd00::c000:201", "none"),
            ("allow-all", "fd00::c000:201", "192.0.2.1"),
        ):
            with (
                self.subTest(name=name, reported=reported),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError,
                    re.escape(
                        f"{name}: the guest named {reported!r} as its DNS server "
                        f"instead of {expected!r}"
                    ),
                ):
                    self._run_ipv6_egress(Path(temporary), dns_report=(name, reported))

    def test_ipv6_egress_policy_rejects_leaks_and_missed_traffic(self):
        failures: tuple[
            tuple[tuple[str, str] | None, tuple[str, str, str] | None, str], ...
        ] = (
            (
                ("allow-ipv6-tcp-port", "tcp6-other"),
                None,
                "L3/L4 IPv6 egress case allow-ipv6-tcp-port: tcp6-other",
            ),
            (("deny-all", "tcp6-named"), None, "deny-all: tcp6-named"),
            (
                ("allow-ipv6-tcp-range", "udp6-named"),
                None,
                "allow-ipv6-tcp-range: udp6-named",
            ),
            (
                None,
                ("allow-ipv6-tcp-range", "tcp6-other", "blocked"),
                "allow-ipv6-tcp-range: tcp6-other should be reached",
            ),
            (("allow-ipv4-only", "udp6-named"), None, "allow-ipv4-only: udp6-named"),
            (("deny-ipv6-only", "tcp6-named"), None, "deny-ipv6-only: tcp6-named"),
            (
                None,
                ("allow-all", "icmp6", "blocked"),
                "allow-all: icmp6 should be reached",
            ),
            (
                None,
                ("allow-ipv4-only", "tcp6-named", "reached"),
                "allow-ipv4-only: tcp6-named should be blocked",
            ),
            (
                None,
                ("allow-tcp-port-without-to", "tcp4-named", "blocked"),
                "allow-tcp-port-without-to: tcp4-named should be reached",
            ),
            (
                None,
                ("deny-ipv6-tcp-port", "tcp4-named", "unexpected"),
                "deny-ipv6-tcp-port: tcp4-named",
            ),
        )
        for leaked, guest_report, message in failures:
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
            ):
                output_dir = Path(temporary)
                with self.assertRaisesRegex(RuntimeError, re.escape(message)):
                    self._run_ipv6_egress(
                        output_dir, leaked=leaked, guest_report=guest_report
                    )
                self.assertFalse(
                    (output_dir / "ipv6-egress-policy-results.json").exists()
                )

    def test_ipv6_egress_policy_requires_the_restored_policy_and_flow(self):
        with (
            tempfile.TemporaryDirectory() as temporary,
            self.assertRaisesRegex(
                RuntimeError, "restore with a changed rule was not rejected"
            ),
        ):
            self._run_ipv6_egress(Path(temporary), changed_restore=b"restored")
        with (
            tempfile.TemporaryDirectory() as temporary,
            self.assertRaisesRegex(
                RuntimeError, "snapshot probes did not reach the host"
            ),
        ):
            self._run_ipv6_egress(Path(temporary), snapshot_reached=frozenset())

    def _run_ipv6_guest_script(
        self,
        shell: str,
        root: Path,
        name: str,
        stubs: str,
        **values: str,
    ) -> subprocess.CompletedProcess[str]:
        script = (
            microvm_tests._render_script(name, **values)
            .replace("nvx-exit", "record_exit")
            .replace("nvx-snapshot", "record_snapshot")
            .replace("/proc/", f"{root.as_posix()}/proc/")
            .replace("/etc/resolv.conf", f"{root.as_posix()}/etc/resolv.conf")
        )
        # The root's tmp stands for the guest's /tmp, where the probes keep
        # their results.
        (root / "tmp").mkdir(exist_ok=True)
        return subprocess.run(
            [shell],
            input="record_exit() { printf 'NVX-EXIT %s\\n' \"$1\"; }\n"
            + stubs
            + script,
            text=True,
            capture_output=True,
            timeout=10,
            check=False,
            env=_probe_environment(root / "tmp"),
        )

    def test_ipv6_egress_script_checks_the_identity_and_reports_each_probe(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        values = {
            **microvm_tests._ipv6_identity_values(),
            "GATEWAY_IPV4": "192.0.2.1",
            "NAMED_PORT": "20000",
            "OTHER_PORT": "20001",
        }
        any_ipv6 = "0" * 32
        route = (
            f"{any_ipv6} 00 {any_ipv6} 00 fd0000000000000000000000c0000201 "
            "00000400 00000001 00000000 00000003     eth0\n"
        )
        address = "fd0000000000000000000000c0000202 02 78 00 80     eth0\n"
        stubs = (
            "wget() {\n"
            "    for url; do :; done\n"
            '    case "$url" in\n'
            "    *]:20000/tcp6-named) printf NVX-EGRESS-PROBE-tcp6-named ;;\n"
            "    */tcp6-other) return 1 ;;\n"
            "    */tcp4-named) printf WRONG ;;\n"
            "    esac\n"
            "}\n"
            "nc() {\n"
            "    cat >/dev/null\n"
            '    [ "$4" = fd00::c000:201 ] && [ "$5" = 20000 ] || return 2\n'
            "}\n"
            'ping() { [ "$5" = fd00::c000:201 ]; }\n'
        )
        ipv6_dns = " virtnet_dns=fd00::c000:201"
        resolver = "nameserver fd00::c000:201\n"
        # Each case: kernel tables, DNS token and resolver, and the exit status
        # with the reported DNS server.
        cases: tuple[tuple[str, str, str, str, str, int, str], ...] = (
            ("complete", address, route, ipv6_dns, resolver, 0, "fd00::c000:201"),
            ("no dns", address, route, "", "", 0, "none"),
            (
                "stale resolver",
                address,
                route,
                ipv6_dns,
                "nameserver 192.0.2.1\n",
                64,
                "",
            ),
            ("no address", "", route, "", "", 62, ""),
            ("other prefix", address.replace(" 78 ", " 40 "), route, "", "", 62, ""),
            ("no route", address, "", "", "", 63, ""),
        )
        for label, if_inet6, ipv6_route, dns, resolv, status, reported in cases:
            with self.subTest(label), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                (root / "proc" / "net").mkdir(parents=True)
                (root / "etc").mkdir()
                (root / "tmp").mkdir()
                (root / "tmp" / "nvx-egress-stale").write_text(
                    "stale\n", encoding="utf-8"
                )
                (root / "proc" / "cmdline").write_text(
                    "quiet virtnet_ip=192.0.2.2 virtnet_mask=255.255.255.0 "
                    f"virtnet_gw=192.0.2.1{dns} virtnet_ip6=fd00::c000:202/120 "
                    "virtnet_gw6=fd00::c000:201\n",
                    encoding="utf-8",
                )
                (root / "proc" / "net" / "if_inet6").write_text(
                    if_inet6, encoding="utf-8"
                )
                (root / "proc" / "net" / "ipv6_route").write_text(
                    ipv6_route, encoding="utf-8"
                )
                (root / "etc" / "resolv.conf").write_text(resolv, encoding="utf-8")
                result = self._run_ipv6_guest_script(
                    shell, root, "ipv6-egress-policy.sh.in", stubs, **values
                )
                self.assertEqual(result.returncode, status, result.stderr)
                if status:
                    self.assertEqual(
                        result.stdout.splitlines(),
                        [f"NVX-IPV6-EGRESS-FAIL code={status}", f"NVX-EXIT {status}"],
                    )
                    continue
                self.assertEqual(
                    result.stdout.splitlines(),
                    [
                        f"NVX-IPV6-EGRESS-DNS {reported}",
                        "NVX-L3-L4-PROBE tcp6-named=reached",
                        "NVX-L3-L4-PROBE tcp6-other=blocked",
                        "NVX-L3-L4-PROBE udp6-named=sent",
                        "NVX-L3-L4-PROBE icmp6=reached",
                        "NVX-L3-L4-PROBE tcp4-named=unexpected",
                        "NVX-IPV6-EGRESS-OK",
                        "NVX-EXIT 0",
                    ],
                )
                # The run replaced the stale result in the root's tmp with its
                # probes'.
                self.assertEqual(
                    sorted(path.name for path in (root / "tmp").iterdir()),
                    [
                        "nvx-egress-icmp6",
                        "nvx-egress-tcp4-named",
                        "nvx-egress-tcp6-named",
                        "nvx-egress-tcp6-other",
                        "nvx-egress-udp6-named",
                    ],
                )

    def test_ipv6_egress_snapshot_script_probes_across_the_snapshot(self):
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        for label, wget, expected in (
            (
                "reached",
                "printf NVX-EGRESS-PROBE-tcp6-named",
                [
                    "NVX-IPV6-EGRESS-BEFORE",
                    "SNAPSHOT",
                    "NVX-IPV6-EGRESS-AFTER",
                    "NVX-EXIT 0",
                ],
            ),
            (
                "blocked after restore",
                '[ ! -e "$restored" ] && printf NVX-EGRESS-PROBE-tcp6-named',
                [
                    "NVX-IPV6-EGRESS-BEFORE",
                    "SNAPSHOT",
                    "NVX-IPV6-EGRESS-FAIL code=81",
                    "NVX-EXIT 81",
                ],
            ),
        ):
            with self.subTest(label), tempfile.TemporaryDirectory() as temporary:
                restored = (Path(temporary) / "restored").as_posix()
                stubs = (
                    f"restored={restored}\n"
                    "wget() {\n"
                    '    [ "$4" = "http://[fd00::c000:201]:20000/tcp6-named" ] ||'
                    " return 9\n"
                    f"    {wget}\n"
                    "}\n"
                    'record_snapshot() { echo SNAPSHOT; : >"$restored"; }\n'
                )
                result = self._run_ipv6_guest_script(
                    shell,
                    Path(temporary),
                    "ipv6-egress-snapshot.sh.in",
                    stubs,
                    GATEWAY_IPV6="fd00::c000:201",
                    NAMED_PORT="20000",
                )
                self.assertEqual(result.stdout.splitlines(), expected, result.stderr)

    def test_ipv6_egress_ports_reserve_both_loopback_families(self):
        try:
            endpoints = microvm_tests._bind_ipv6_egress_ports()
        except RuntimeError as error:
            self.skipTest(str(error))
        try:
            ports = {
                name: endpoint.getsockname()[:2] for name, endpoint in endpoints.items()
            }
            named = ports["tcp6-named"][1]
            self.assertEqual(
                ports,
                {
                    "tcp6-named": ("::1", named),
                    "tcp6-other": ("::1", named + 1),
                    "udp6-named": ("::1", named),
                    "tcp4-named": ("127.0.0.1", named),
                },
            )
            self.assertEqual(endpoints["udp6-named"].type, socket.SOCK_DGRAM)
        finally:
            for endpoint in endpoints.values():
                endpoint.close()

    def test_ipv6_egress_ports_require_host_ipv6_loopback(self):
        unavailable = MagicMock(spec=socket.socket)
        unavailable.__enter__.return_value = unavailable
        unavailable.bind.side_effect = OSError("address family not supported")
        with (
            patch.object(microvm_tests.socket, "socket", return_value=unavailable),
            self.assertRaisesRegex(RuntimeError, "no IPv6 loopback address"),
        ):
            microvm_tests._bind_ipv6_egress_ports()

    def test_runner_dispatches_ipv6_egress_policy(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "validate_openvmm_test_backend"),
            patch.object(microvm_tests, "require_file", side_effect=require),
            patch.object(
                microvm_tests, "run_ipv6_egress_policy"
            ) as run_ipv6_egress_policy,
        ):
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "kvm",
                    "--scenario",
                    "ipv6-egress-policy",
                    "--output-dir",
                    temporary,
                ]
            )
            self.assertEqual(microvm_tests.run(args), 0)

            run_ipv6_egress_policy.assert_called_once_with(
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
        self.assertIn("ipv6-egress-policy", microvm_tests.MICROVM_TEST_SCENARIOS)

    def test_sandbox_blocks_use_fixed_roles_and_access(self):
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ),
            patch.object(microvm_tests, "run_guest_script") as run_guest_script,
        ):
            microvm_tests.run_sandbox_blocks(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "whp",
                memory_mib=128,
                timeout=60,
                log_path=Path("sandbox-blocks.log"),
            )

        command = run_guest_script.call_args.args[0]
        values = [
            command[index + 1]
            for index, value in enumerate(command)
            if value == "--microvm-sandbox-block"
        ]
        self.assertEqual(len(values), 2)
        self.assertTrue(values[0].startswith("distro:file:"))
        self.assertTrue(values[0].endswith(",ro"))
        self.assertTrue(values[1].startswith("scratch:file:"))
        self.assertFalse(values[1].endswith(",ro"))
        self.assertEqual(
            run_guest_script.call_args.args[2],
            microvm_tests.SANDBOX_BLOCKS_COMPLETION_MARKER,
        )

    @staticmethod
    def _virtio_report(
        devices: dict[int, tuple[int, Collection[int]]],
    ) -> str:
        """Returns the guest's report of `devices`, by the base of their MMIO
        windows, as the virtio-features scenario's script prints it, with
        128-character feature strings and the console's carriage returns."""
        lines = ["NVX-GUEST-SCRIPT-START echo is not a report"]
        for base, (device_id, features) in devices.items():
            bits = "".join("1" if bit in features else "0" for bit in range(128))
            lines.append(
                f"NVX-VIRTIO-FEATURES base={base:#x} device={device_id:#06x} "
                f"features={bits}\r"
            )
        lines.append("NVX-VIRTIO-FEATURES-OK\r")
        return "\n".join(lines) + "\n"

    @staticmethod
    def _documented_devices() -> dict[int, tuple[int, Collection[int]]]:
        return {
            base: (device.device_id, device.features)
            for base, device in microvm_tests.MICROVM_VIRTIO_DEVICES.items()
        }

    def test_virtio_features_attach_every_fixed_device(self):
        report = self._virtio_report(self._documented_devices())
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ) as boot_command,
            patch.object(
                microvm_tests,
                "run_guest_script",
                return_value={"text": report, "output": report},
            ) as run_guest_script,
        ):
            microvm_tests.run_virtio_features(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                log_path=Path("virtio-features.log"),
            )

        self.assertEqual(
            boot_command.call_args.kwargs["network"],
            microvm_tests.VIRTIO_FEATURES_NETWORK,
        )
        command = run_guest_script.call_args.args[0]
        self.assertNotIn("boot_console", boot_command.call_args.kwargs)
        self.assertEqual(command[2:4], ["--microvm-control-console", "none"])
        blocks = [
            command[index + 1]
            for index, value in enumerate(command)
            if value == "--microvm-sandbox-block"
        ]
        self.assertEqual(len(blocks), 2)
        self.assertTrue(blocks[0].startswith("distro:file:"))
        self.assertTrue(blocks[0].endswith(",ro"))
        self.assertTrue(blocks[1].startswith("scratch:file:"))
        self.assertFalse(blocks[1].endswith(",ro"))
        self.assertEqual(
            run_guest_script.call_args.args[2],
            microvm_tests.VIRTIO_FEATURES_COMPLETION_MARKER,
        )

    def test_virtio_features_fail_on_the_features_of_microvm_abi_2(self):
        # ABI 2 offered access-platform on every device but the NIC, and the
        # console size on both consoles.
        devices = self._documented_devices()
        for base, (device_id, features) in list(devices.items()):
            if device_id != 1:
                devices[base] = (device_id, {*features, 33})
            if device_id == 3:
                devices[base] = (device_id, {*devices[base][1], 0})
        report = self._virtio_report(devices)
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ),
            patch.object(
                microvm_tests,
                "run_guest_script",
                return_value={"text": report, "output": report},
            ),
            self.assertRaises(RuntimeError) as raised,
        ):
            microvm_tests.run_virtio_features(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "whp",
                memory_mib=128,
                timeout=60,
                log_path=Path("virtio-features.log"),
            )
        message = str(raised.exception)
        self.assertIn(
            "Host filesystem at 0xd0001000 negotiated feature bits 33 besides its "
            "documented ones",
            message,
        )
        self.assertIn(
            "Boot console at 0xd0002000 negotiated feature bits 0, 33 besides",
            message,
        )
        self.assertIn(
            "Control console at 0xd0007000 negotiated feature bits 0, 33 besides",
            message,
        )
        self.assertIn(
            "`distro` block at 0xd0003000 negotiated feature bits 33", message
        )
        self.assertIn(
            "`scratch` block at 0xd0006000 negotiated feature bits 33", message
        )
        self.assertNotIn("Network", message)

    def test_virtio_features_name_each_departure_from_the_guide(self):
        accepted = self._virtio_report(self._documented_devices())
        microvm_tests.check_virtio_features(accepted)
        cases: list[tuple[str, dict[int, tuple[int, Collection[int]]], str]] = []
        missing = self._documented_devices()
        del missing[0xD000_0000]
        cases.append(("missing", missing, "no Network is reported at 0xd0000000"))
        unknown = self._documented_devices()
        unknown[0xD000_4000] = (2, {28, 29, 32})
        cases.append(
            ("unknown", unknown, "an unexpected virtio device 2 is at 0xd0004000")
        )
        kind = self._documented_devices()
        kind[0xD000_2000] = (2, kind[0xD000_2000][1])
        cases.append(
            (
                "kind",
                kind,
                "Boot console at 0xd0002000 is virtio device 2, not 3",
            )
        )
        lacking = self._documented_devices()
        lacking[0xD000_3000] = (2, {2, 6, 9, 10, 28, 29, 32})
        cases.append(
            (
                "lacking",
                lacking,
                "`distro` block at 0xd0003000 lacks feature bits 5",
            )
        )
        for name, devices, problem in cases:
            with (
                self.subTest(name=name),
                self.assertRaisesRegex(RuntimeError, re.escape(problem)),
            ):
                microvm_tests.check_virtio_features(self._virtio_report(devices))
        with self.assertRaisesRegex(RuntimeError, "is reported twice"):
            microvm_tests.check_virtio_features(accepted + accepted)
        for line in (
            "NVX-VIRTIO-FEATURES base=0xd0000000 device=0x0001",
            "NVX-VIRTIO-FEATURES base=0xd0000000 device=0x0001 features=01x",
            "NVX-VIRTIO-FEATURES base=d0000000z device=0x0001 features=01",
            "NVX-VIRTIO-FEATURES base",
        ):
            with (
                self.subTest(line=line),
                self.assertRaisesRegex(RuntimeError, "malformed virtio device report"),
            ):
                microvm_tests.check_virtio_features(accepted + line + "\n")

    def test_virtio_devices_are_the_architecture_guides(self):
        # Table 2.7 places each fixed device, and Table 2.8 lists its device ID
        # and its feature bits, by number and by name.
        guide = (
            BuildConstants.REPO_ROOT
            / "doc"
            / "design"
            / "2.5-device-topology-transport-and-discovery.md"
        ).read_text(encoding="utf-8")

        def table(number: str) -> list[list[str]]:
            caption = f"**Table {number}.**"
            lines = guide[guide.index(caption) :].splitlines()[2:]
            rows: list[list[str]] = []
            for line in lines[2:]:
                if not line.startswith("|"):
                    break
                rows.append([cell.strip() for cell in line.strip("|").split("|")])
            return rows

        names = {
            "VIRTIO_NET_F_MAC": 5,
            "VIRTIO_BLK_F_SEG_MAX": 2,
            "VIRTIO_BLK_F_RO": 5,
            "VIRTIO_BLK_F_BLK_SIZE": 6,
            "VIRTIO_BLK_F_FLUSH": 9,
            "VIRTIO_BLK_F_TOPOLOGY": 10,
            "VIRTIO_F_INDIRECT_DESC": 28,
            "VIRTIO_F_EVENT_IDX": 29,
            "VIRTIO_F_VERSION_1": 32,
        }
        bases = {
            row[0]: int(row[2].strip("`").split("..")[0], 16) for row in table("2.7")
        }
        irqs = {row[0]: int(row[3]) for row in table("2.7")}
        documented: dict[int, microvm_tests.MicrovmVirtioDevice] = {}
        for device, device_id, bits, features in table("2.8"):
            numbers = frozenset(int(bit) for bit in bits.split(", "))
            self.assertEqual(
                frozenset(names[name.strip("`")] for name in features.split(", ")),
                numbers,
                device,
            )
            documented[bases[device]] = microvm_tests.MicrovmVirtioDevice(
                device, int(device_id), numbers, irqs[device]
            )
        self.assertEqual(documented, microvm_tests.MICROVM_VIRTIO_DEVICES)
        # The device of window n, n windows of 4 KiB past 0xd0000000, has IOAPIC
        # input 16 + n, past the ISA IRQs.
        for base, device in documented.items():
            self.assertEqual(device.irq, 16 + (base - 0xD000_0000) // 0x1000, device)

    @staticmethod
    def _interrupt_report(
        steps: dict[str, dict[int, tuple[str, int, int]]],
        *,
        chip: str = "IO-APIC",
        trigger: str = "edge",
        shared: str = "",
        unhandled: Mapping[int, int] | None = None,
        errors: tuple[int, int, int] | None = (0, 0, 0),
    ) -> str:
        """Returns the interrupt-map scenario's report of `steps`: after each
        step, each device by the base of its window, with its name, interrupt,
        interrupt count, and count of interrupts that found no work, which
        `unhandled` gives by base and is otherwise 0, as the scenario's script
        prints it, with the console's carriage returns."""
        lines = ["NVX-GUEST-SCRIPT-START echo is not a report"]
        for step, devices in steps.items():
            for base, (name, irq, count) in devices.items():
                actions = name + (f",{shared}" if shared else "")
                lines.append(
                    f"NVX-INTERRUPT-MAP step={step} base={base:#x} device={name} "
                    f"irq={irq} chip={chip} hwirq={irq} type={trigger} "
                    f"actions={actions} count={count} "
                    f"unhandled={(unhandled or {}).get(base, 0)}\r"
                )
        if errors is not None:
            lines.append(
                f"NVX-INTERRUPT-MAP-ERRORS err={errors[0]} mis={errors[1]} "
                f"spu={errors[2]}\r"
            )
        lines.append("NVX-INTERRUPT-MAP-OK\r")
        return "\n".join(lines) + "\n"

    @staticmethod
    def _documented_interrupts(
        bases: Collection[int], step: str, count: int
    ) -> dict[str, dict[int, tuple[str, int, int]]]:
        return {
            step: {
                base: (
                    f"virtio{index}",
                    microvm_tests.MICROVM_VIRTIO_DEVICES[base].irq,
                    count,
                )
                for index, base in enumerate(sorted(bases))
            }
        }

    def _check_interrupts(self, report: str) -> None:
        steps, errors = microvm_tests.parse_interrupt_map(report)
        microvm_tests.check_interrupt_map(
            steps, errors, microvm_tests.MICROVM_VIRTIO_DEVICES, before="boot"
        )

    def test_interrupt_map_names_each_departure_from_the_guide(self):
        bases = microvm_tests.MICROVM_VIRTIO_DEVICES
        accepted = {
            **self._documented_interrupts(bases, "boot", 1),
            **self._documented_interrupts(bases, "traffic", 5),
        }
        self._check_interrupts(self._interrupt_report(accepted))
        # Interrupts that found no work are reported, not checked: a console's
        # driver polls for its output, so nearly all of its interrupts find
        # none, and the NIC's polling can leave one too.
        self._check_interrupts(
            self._interrupt_report(
                accepted,
                unhandled={0xD000_0000: 1, 0xD000_2000: 4177, 0xD000_7000: 1},
            )
        )

        # ABI 2 put each device on an ISA IRQ, and the NIC on 10 on KVM.
        isa = {0xD000_0000: 10, 0xD000_1000: 6, 0xD000_2000: 7}
        abi_2 = {
            step: {
                base: (name, isa.get(base, irq), count)
                for base, (name, irq, count) in devices.items()
            }
            for step, devices in accepted.items()
        }
        with self.assertRaises(RuntimeError) as raised:
            self._check_interrupts(self._interrupt_report(abi_2))
        message = str(raised.exception)
        self.assertIn("Network at 0xd0000000 interrupts on IRQ 10, not 16", message)
        self.assertIn(
            "Host filesystem at 0xd0001000 interrupts on IRQ 6, not 17", message
        )
        self.assertIn("Boot console at 0xd0002000 interrupts on IRQ 7, not 18", message)
        self.assertNotIn("`distro` block", message)

        quiet = {
            **accepted,
            "traffic": {
                base: (name, irq, 1 if base == 0xD000_6000 else count)
                for base, (name, irq, count) in accepted["traffic"].items()
            },
        }
        missing = {
            step: {
                base: entry for base, entry in devices.items() if base != 0xD000_3000
            }
            for step, devices in accepted.items()
        }
        unknown = {
            step: {**devices, 0xD000_4000: ("virtio9", 20, 1)}
            for step, devices in accepted.items()
        }
        for name, report, problem in (
            (
                "level",
                self._interrupt_report(accepted, trigger="level"),
                "Network's IRQ 16 is level-triggered",
            ),
            (
                "pic",
                self._interrupt_report(accepted, chip="XT-PIC"),
                "Network's IRQ 16 is input 16 of XT-PIC, not the IOAPIC input of "
                "its number",
            ),
            (
                "shared",
                self._interrupt_report(accepted, shared="rtc0"),
                "Control console shares IRQ 23, whose handlers are virtio5,rtc0",
            ),
            (
                "quiet",
                self._interrupt_report(quiet),
                "`scratch` block's IRQ 22 fired 1 times after step boot and 1 "
                "after step traffic",
            ),
            (
                "missing",
                self._interrupt_report(missing),
                "no `distro` block is reported at 0xd0003000 after step boot",
            ),
            (
                "unknown",
                self._interrupt_report(unknown),
                "an unexpected device virtio9 at 0xd0004000 is reported after step "
                "boot",
            ),
            (
                "errors",
                self._interrupt_report(accepted, errors=(2, 1, 0)),
                "/proc/interrupts counts 2 APIC errors or spurious PIC interrupts "
                "(ERR), 1 misrouted IOAPIC interrupts (MIS), and 0 spurious APIC "
                "interrupts (SPU)",
            ),
            (
                "spurious",
                self._interrupt_report(accepted, errors=(0, 0, 3)),
                "and 3 spurious APIC interrupts (SPU)",
            ),
            (
                "no errors",
                self._interrupt_report(accepted, errors=None),
                "the guest reported no ERR, MIS, and SPU counts",
            ),
            (
                "no traffic",
                self._interrupt_report({"boot": accepted["boot"]}),
                "no device is reported after step traffic",
            ),
        ):
            with (
                self.subTest(name=name),
                self.assertRaisesRegex(RuntimeError, re.escape(problem)),
            ):
                self._check_interrupts(report)
        for line in (
            "NVX-INTERRUPT-MAP step=boot base=0xd0000000 device=virtio0 irq=16",
            "NVX-INTERRUPT-MAP step=boot base=0xd0000000 device=virtio0 irq=x "
            "chip=IO-APIC hwirq=16 type=edge actions=virtio0 count=1 unhandled=0",
            "NVX-INTERRUPT-MAP step=boot base=0xd0000000 device=virtio0 irq=16 "
            "chip=IO-APIC hwirq=16 type=edge actions=virtio0 count=1",
            "NVX-INTERRUPT-MAP-ERRORS err=0 mis=0",
        ):
            with (
                self.subTest(line=line),
                self.assertRaisesRegex(RuntimeError, "malformed interrupt-map report"),
            ):
                microvm_tests.parse_interrupt_map(line + "\n")
        report = self._interrupt_report(accepted)
        with self.assertRaisesRegex(RuntimeError, "is reported twice after step boot"):
            microvm_tests.parse_interrupt_map(report + report)

    def test_interrupt_map_boots_every_device_and_restores_the_nic_share_and_console(
        self,
    ):
        bases = microvm_tests.MICROVM_VIRTIO_DEVICES
        snapshot_bases = microvm_tests.INTERRUPT_MAP_SNAPSHOT_DEVICES
        cold = self._interrupt_report(
            {
                **self._documented_interrupts(bases, "boot", 1),
                **self._documented_interrupts(bases, "traffic", 5),
            }
        )
        captured = self._interrupt_report(
            self._documented_interrupts(snapshot_bases, "boot", 3), errors=None
        ).replace("NVX-INTERRUPT-MAP-OK", "NVX-INTERRUPT-MAP-CAPTURE")
        # The NIC's polling can leave an interrupt without work after a
        # restore, which the comparison with the capture ignores.
        restored = self._interrupt_report(
            {
                **self._documented_interrupts(snapshot_bases, "restore", 3),
                **self._documented_interrupts(snapshot_bases, "traffic", 9),
            },
            unhandled={0xD000_0000: 1},
        )
        launched: list[list[str]] = []
        staged: list[str] = []

        class FakeProcess:
            def __init__(self, command: list[str], _log_path: Path) -> None:
                launched.append(command)
                self.command = command

            def __enter__(self) -> "FakeProcess":
                return self

            def __exit__(self, *_exception: object) -> None:
                return None

            def wait_for(self, _marker: bytes, _timeout: float) -> None:
                return None

            def send_bytes(self, data: bytes) -> None:
                staged.append(data.decode())

            def wait(self, _timeout: float) -> openvmm_process.OpenvmmProcessResult:
                output = restored if "--restore-snapshot" in self.command else captured
                return openvmm_process.OpenvmmProcessResult(0, output.encode())

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(
                microvm_tests,
                "run_guest_script",
                return_value={"text": cold, "output": cold},
            ) as run_guest_script,
            patch.object(microvm_tests, "OpenvmmProcess", FakeProcess),
        ):
            microvm_tests.run_interrupt_map(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "whp",
                memory_mib=128,
                timeout=60,
                output_dir=Path(temporary),
            )

        command, script, marker = run_guest_script.call_args.args
        self.assertEqual(marker, microvm_tests.INTERRUPT_MAP_COMPLETION_MARKER)
        self.assertIn("--net", command)
        self.assertTrue(command[command.index("--mount") + 1].startswith("/mnt/share,"))
        self.assertEqual(
            command[command.index("--virtio-console") + 1 :][:3],
            ["console", "--microvm-control-console", "none"],
        )
        self.assertEqual(command.count("--microvm-sandbox-block"), 2)
        self.assertIn('[ "$(bound_devices)" -eq 6 ]', script)
        self.assertNotIn("nvx-snapshot", script)
        capture, restore = launched
        self.assertIn("--snapshot-destination", capture)
        self.assertNotIn("--microvm-sandbox-block", capture)
        self.assertEqual(capture[capture.index("--virtio-console") + 1], "console")
        self.assertEqual(restore[restore.index("--virtio-console") + 1], "console")
        self.assertEqual(
            restore[restore.index("--mount") + 1], capture[capture.index("--mount") + 1]
        )
        self.assertEqual(restore[restore.index("--network-profile") + 1], "portable")
        self.assertIn('[ "$(bound_devices)" -eq 3 ]', staged[0])
        self.assertIn(
            "echo NVX-INTERRUPT-MAP-CAPTURE\nnvx-snapshot\nreport restore\n", staged[0]
        )

        # A restore whose interrupts differ from those before the capture fails.
        restored = restored.replace("irq=17 ", "irq=21 ").replace(
            "hwirq=17", "hwirq=21"
        )
        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(
                microvm_tests,
                "run_guest_script",
                return_value={"text": cold, "output": cold},
            ),
            patch.object(microvm_tests, "OpenvmmProcess", FakeProcess),
            self.assertRaisesRegex(
                RuntimeError, "Host filesystem at 0xd0001000 interrupts on IRQ 21"
            ),
        ):
            microvm_tests.run_interrupt_map(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                output_dir=Path(temporary),
            )

    def test_interrupt_map_attaches_the_control_console_to_its_broker(self):
        # The control console's driver can take back every buffer of its
        # output before the device reads its used event, which skips the
        # interrupt of every write (#1400). The guest therefore makes the
        # console interrupt with input: the broker's answer to the bootstrap
        # GuestAttach record, whose bytes are OpenVMM's vector.
        vectors = (
            BuildConstants.REPO_ROOT
            / "nvx"
            / "tests"
            / "vectors"
            / "openvmm"
            / "control_session_protocol_vectors.txt"
        )
        (guest_attach,) = (
            bytes.fromhex(line.split("|")[1])
            for line in vectors.read_text(encoding="utf-8").splitlines()
            if line.startswith("GUEST_ATTACH|")
        )
        self.assertEqual(microvm_tests.INTERRUPT_MAP_GUEST_ATTACH, guest_attach)

        for devices in (
            len(microvm_tests.MICROVM_VIRTIO_DEVICES),
            len(microvm_tests.INTERRUPT_MAP_SNAPSHOT_DEVICES),
        ):
            script = microvm_tests._interrupt_map_script(devices, capture="")
            self.assertNotIn("@", script)
            # Each attach of the control console's step writes the record to
            # the console held open, raw, and silent until its interrupt.
            steps = re.findall(
                r"\{ stty raw -echo <&3 && printf '([^']*)' >&3 &&\n"
                r' +await_irq "\$irq" "\$fired" &&\n',
                script,
            )
            self.assertEqual(len(steps), 1)
            self.assertRegex(steps[0], r"^(\\[0-7]{3})+$")
            written = bytes(
                int(escape, 8) for escape in re.findall(r"\\([0-7]{3})", steps[0])
            )
            self.assertEqual(written, guest_attach)
            self.assertEqual(script.count("/dev/hvc2"), 1)

    def _run_control_console_traffic(
        self, interrupting_attach: int | None
    ) -> _ControlConsoleRun:
        """Run the interrupt-map script's traffic through a control console
        whose attach `interrupting_attach` is the first to interrupt, or none
        if None, and return what the guest printed, how many times it
        attached and rebound the console's driver, and its exit status."""
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        script = microvm_tests._interrupt_map_script(
            len(microvm_tests.MICROVM_VIRTIO_DEVICES), capture=""
        )
        functions = script[: script.index("\ntries=0\n")]
        functions = functions.replace(
            "/sys/bus/virtio/devices/virtio*", '"$root"/devices/virtio*'
        )
        functions = functions.replace("/dev/hvc2", '"$root/hvc2"')
        functions = functions.replace("nvx-exit", "nvx_exit")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            driver = root / "devices" / "virtio5" / "driver"
            driver.mkdir(parents=True)
            for name in ("count", "attaches", "rebinds"):
                (root / name).write_text("0\n", encoding="ascii")
            result = subprocess.run(
                [shell, "-s", "--", temporary, str(interrupting_attach or 0)],
                input=(
                    "root=$1\nfire_at=$2\n"
                    f"{functions}\n"
                    "nvx_exit() { :; }\n"
                    "device_base() { echo d0007000; }\n"
                    "device_irq() { echo 23; }\n"
                    'irq_count() { cat "$root/count"; }\n'
                    # The attach `fire_at` interrupts; await_irq returns at
                    # once.
                    "await_irq() {\n"
                    '    if [ "$fire_at" -gt 0 ] &&\n'
                    '        [ "$(cat "$root/attaches")" -ge "$fire_at" ]; then\n'
                    '        echo 1 >"$root/count"\n'
                    "    fi\n"
                    "}\n"
                    "stty() {\n"
                    '    [ "$*" = "raw -echo" ] || return 0\n'
                    '    echo $(($(cat "$root/attaches") + 1)) >"$root/attaches"\n'
                    "}\n"
                    # Each rebind resets the console, which the bind records.
                    'rebound() { echo $(($(cat "$root/rebinds") + 1)) >"$root/rebinds"; }\n'
                    "traffic\n"
                ).replace(
                    'echo "$name" >"$driver/bind"',
                    'echo "$name" >"$driver/bind" && rebound',
                ),
                text=True,
                capture_output=True,
                timeout=30,
                check=False,
            )
            return _ControlConsoleRun(
                returncode=result.returncode,
                output=result.stdout + result.stderr,
                attaches=int((root / "attaches").read_text(encoding="ascii")),
                rebinds=int((root / "rebinds").read_text(encoding="ascii")),
                unbound=_read_optional(driver / "unbind"),
                bound=_read_optional(driver / "bind"),
            )

    def test_interrupt_map_reattaches_a_control_console_that_did_not_interrupt(self):
        # The driver can take the broker's answer by polling before the
        # device reads the used event, and the device then rightly skips the
        # interrupt (#1825). The broker answers once per device reset, so the
        # guest rebinds the console's driver and attaches again until an
        # attach interrupts.
        run = self._run_control_console_traffic(3)
        self.assertEqual(run.returncode, 0, run.output)
        self.assertEqual((run.attaches, run.rebinds), (3, 2), run.output)
        self.assertEqual((run.unbound, run.bound), ("virtio5\n", "virtio5\n"))
        quiet = re.findall(
            r"^NVX-INTERRUPT-MAP-CONTROL-QUIET attach=(\d+) status=0x\S+ "
            r"answer=\S+$",
            run.output,
            re.MULTILINE,
        )
        self.assertEqual(quiet, ["1", "2"], run.output)
        self.assertNotIn("NVX-INTERRUPT-MAP-FAIL", run.output)

        run = self._run_control_console_traffic(1)
        self.assertEqual(run.returncode, 0, run.output)
        self.assertEqual((run.attaches, run.rebinds), (1, 0), run.output)
        self.assertNotIn("NVX-INTERRUPT-MAP-CONTROL-QUIET", run.output)

    def test_interrupt_map_fails_a_control_console_that_never_interrupts(self):
        # A control console whose interrupt reaches no handler of its own
        # never interrupts, however many times the guest attaches.
        run = self._run_control_console_traffic(None)
        self.assertEqual(run.returncode, 37, run.output)
        self.assertEqual((run.attaches, run.rebinds), (8, 7), run.output)
        self.assertIn(
            "NVX-INTERRUPT-MAP-QUIET base=0xd0007000 device=virtio5 irq=23 count=0\n",
            run.output,
        )
        self.assertIn("NVX-INTERRUPT-MAP-FAIL code=37\n", run.output)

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
        # The cold boot takes the test hook, and its log keeps the time ABI's
        # warning and declared rates beside the capture's records.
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
            "openvmm_core::worker::dispatch::time_abi=info",
        )
        # The restore takes auto, without the hook.
        restore = measure_once.call_args
        self.assertNotIn("--x-time-abi-test-hook", restore.args[0])
        self.assertNotIn("--cpu-profile", restore.args[0])
        self.assertEqual(
            restore.kwargs["environment"]["OPENVMM_LOG"],
            microvm_tests.TIME_ABI_RESTORE_LOG_FILTER,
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
                "restore target 4: cross-vCPU TSC skew check failed in round 1: "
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

    def test_platform_zero_fill_script_digests_the_reads_around_the_image_end(self):
        capacity = microvm_tests.PLATFORM_ZERO_FILL_CAPACITY
        sectors = microvm_tests.PLATFORM_ZERO_FILL_IMAGE_SECTORS
        image = microvm_tests._zero_fill_image(sectors)
        # Every sector differs from its neighbors and from zeros.
        self.assertEqual(len(image), sectors * 512)
        self.assertEqual(image[:512], b"\x01" * 512)
        self.assertEqual(image[-512:], bytes((600 % 251 + 1,)) * 512)
        self.assertNotIn(0, image)
        script = microvm_tests.platform_zero_fill_script(
            image, capacity, microvm_tests.PLATFORM_ZERO_FILL_SCRATCH
        )
        self.assertNotRegex(script, r"@[A-Z0-9_]+@")

        # The device that the clone's guest reads: the image, then zeros.
        device = image + bytes(capacity - len(image))

        def digest(data: bytes) -> str:
            return hashlib.sha256(data).hexdigest()

        self.assertIn(f'= {capacity} ] || fail "distro size', script)
        self.assertIn(
            f'digest /dev/vda 512 0 {sectors})" = {digest(device[: sectors * 512])}',
            script,
        )
        # The image ends in the page of sectors 600 to 607.
        self.assertIn(
            f'digest /dev/vda 4096 75 1)" = {digest(device[75 * 4096 : 76 * 4096])}',
            script,
        )
        self.assertIn(
            f'digest /dev/vda 512 {sectors} {capacity // 512 - sectors})" = '
            f"{digest(device[sectors * 512 :])}",
            script,
        )
        scratch = digest(bytes(microvm_tests.PLATFORM_ZERO_FILL_SCRATCH))
        self.assertEqual(script.count(f'digest /dev/vdb 4096 0 256)" = {scratch}'), 2)
        for marker in (
            microvm_tests.PLATFORM_ZERO_FILL_IMAGE_MARKER,
            microvm_tests.PLATFORM_ZERO_FILL_SCRATCH_MARKER,
        ):
            self.assertIn(f"\necho {marker.decode()}\n", script)

        for invalid in (image[:-256], image[:512] * 8, bytes(capacity)):
            with self.assertRaises(ValueError):
                microvm_tests.platform_zero_fill_script(invalid, capacity, 4096)

    def _run_platform_zero_fill(
        self,
        output_dir: Path,
        measure_once: MagicMock,
        *,
        fingerprints: Sequence[tuple[str, str, str, str | None]] | None = None,
        capture: Callable[..., None] | None = None,
        refused: Callable[..., None] | None = None,
    ) -> tuple[MagicMock, MagicMock, MagicMock, MagicMock]:
        fingerprint = ("manifest", "state", "memory", None)
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ) as workload_boot_command,
            patch.object(
                microvm_tests, "capture_snapshot", side_effect=capture
            ) as capture_snapshot,
            patch.object(microvm_tests, "measure_once", measure_once),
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
            microvm_tests.run_platform_zero_fill(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                output_dir=output_dir,
            )
        return (
            workload_boot_command,
            capture_snapshot,
            expect_failure,
            expect_boot_failure,
        )

    @staticmethod
    def _zero_fill_measure(
        output: bytes | None = None,
        on_restore: Callable[[list[str]], None] | None = None,
    ) -> MagicMock:
        def measure(command: list[str], **kwargs: object) -> None:
            if on_restore is not None:
                on_restore(command)
            log_path = cast(Path, kwargs["log_path"])
            log_path.parent.mkdir(parents=True, exist_ok=True)
            log_path.write_bytes(
                output
                if output is not None
                else microvm_tests.PLATFORM_POST_RESTORE_MARKER
                + b"\r\n"
                + microvm_tests.PLATFORM_ZERO_FILL_IMAGE_MARKER
                + b"\r\n"
                + microvm_tests.PLATFORM_ZERO_FILL_SCRATCH_MARKER
                + b"\r\n"
                + benchmark.RESTORE_MARKER
                + b"\r\n"
            )

        return MagicMock(side_effect=measure)

    def test_platform_zero_fill_restores_a_shorter_image_with_an_absent_scratch(
        self,
    ):
        def blocks(command: list[str]) -> list[str]:
            return [
                command[index + 1]
                for index, argument in enumerate(command)
                if argument == "--microvm-sandbox-block"
            ]

        def block_path(block: str) -> Path:
            return Path(block.split(":file:", 1)[1].removesuffix(",ro"))

        capacity = microvm_tests.PLATFORM_ZERO_FILL_CAPACITY
        image = microvm_tests._zero_fill_image(
            microvm_tests.PLATFORM_ZERO_FILL_IMAGE_SECTORS
        )
        sizes: dict[str, int] = {}
        restore_images: list[bytes] = []

        def capture(command: list[str], *_args: object, **_kwargs: object) -> None:
            distro, scratch = blocks(command)
            sizes["placeholder"] = block_path(distro).stat().st_size
            sizes["capture-scratch"] = block_path(scratch).stat().st_size

        def on_restore(command: list[str]) -> None:
            (distro,) = blocks(command)
            restore_images.append(block_path(distro).read_bytes())

        def refused(command: list[str], *_args: object, **_kwargs: object) -> None:
            # The first refused restore is the longer image's.
            sizes.setdefault(
                "longer-image", block_path(blocks(command)[0]).stat().st_size
            )

        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary) / "logs"
            measure_once = self._zero_fill_measure(on_restore=on_restore)
            (
                workload_boot_command,
                capture_snapshot,
                expect_failure,
                expect_boot_failure,
            ) = self._run_platform_zero_fill(
                output_dir, measure_once, capture=capture, refused=refused
            )
            logs = sorted(path.name for path in output_dir.iterdir())

        self.assertIn("platform-zero-fill", microvm_tests.MICROVM_TEST_SCENARIOS)
        self.assertIn("platform-zero-fill", microvm_tests.SANDBOX_CONTROL_SCENARIOS)
        # A platform command line carries no caller tokens.
        self.assertEqual(workload_boot_command.call_args.args[5], "")
        capture_command = capture_snapshot.call_args.args[0]
        self.assertEqual(
            capture_command[capture_command.index("--snapshot-tier") + 1], "platform"
        )
        capture_blocks = blocks(capture_command)
        self.assertEqual(len(capture_blocks), 2)
        self.assertRegex(capture_blocks[0], r"^distro:file:.+,ro$")
        self.assertRegex(capture_blocks[1], r"^scratch:file:.+(?<!,ro)$")
        self.assertEqual(capture_snapshot.call_args.kwargs["processors"], 1)
        self.assertEqual(
            capture_snapshot.call_args.kwargs["post_restore_script"],
            microvm_tests.platform_zero_fill_script(
                image, capacity, microvm_tests.PLATFORM_ZERO_FILL_SCRATCH
            ),
        )
        # The placeholder fixes the capacity, and the longer image exceeds it.
        self.assertEqual(
            sizes,
            {
                "placeholder": capacity,
                "capture-scratch": microvm_tests.PLATFORM_ZERO_FILL_SCRATCH,
                "longer-image": capacity + 512,
            },
        )

        # One clone restores the shorter image with its scratch absent.
        measure_once.assert_called_once()
        restore = measure_once.call_args.args[0]
        (restore_distro,) = blocks(restore)
        self.assertRegex(restore_distro, r"^distro:file:.+,ro$")
        self.assertNotEqual(restore_distro, capture_blocks[0])
        self.assertIn("--restore-absent-scratch", restore)
        self.assertEqual(restore_images, [image])
        self.assertEqual(
            measure_once.call_args.kwargs["environment"]["OPENVMM_LOG"], "off"
        )
        self.assertTrue(measure_once.call_args.kwargs["guest_exit_prequeued"])
        self.assertEqual(
            measure_once.call_args.kwargs["failure_marker"],
            microvm_tests.PLATFORM_ZERO_FILL_FAILURE_MARKER,
        )
        self.assertEqual(logs, ["platform-zero-fill-restore.log"])

        # OpenVMM refuses the other restores before the guest runs.
        self.assertEqual(
            [entry.args[3] for entry in expect_failure.call_args_list],
            [reason for _, reason in microvm_tests.PLATFORM_ZERO_FILL_REJECTED],
        )
        longer, absent_and_file, no_scratch = (
            entry.args[0] for entry in expect_failure.call_args_list
        )
        self.assertEqual(len(blocks(longer)), 2)
        self.assertNotIn("--restore-absent-scratch", longer)
        self.assertEqual(len(blocks(absent_and_file)), 2)
        self.assertIn("--restore-absent-scratch", absent_and_file)
        self.assertEqual(blocks(no_scratch), [restore_distro])
        self.assertNotIn("--restore-absent-scratch", no_scratch)
        for entry in expect_failure.call_args_list:
            self.assertIn("--restore-snapshot", entry.args[0])
            self.assertEqual(
                entry.kwargs["forbidden_markers"], (benchmark.RESTORE_MARKER,)
            )
        # A cold boot has no captured scratch to declare absent.
        cold_boot = expect_boot_failure.call_args.args[0]
        self.assertEqual(cold_boot[:2], ["openvmm", "boot"])
        self.assertIn("--restore-absent-scratch", cold_boot)
        self.assertNotIn("--restore-snapshot", cold_boot)
        self.assertEqual(expect_boot_failure.call_args.args[3], b"--restore-snapshot")

    def test_platform_zero_fill_requires_both_checks_and_the_platform_repair(self):
        complete = (
            microvm_tests.PLATFORM_POST_RESTORE_MARKER,
            microvm_tests.PLATFORM_ZERO_FILL_IMAGE_MARKER,
            microvm_tests.PLATFORM_ZERO_FILL_SCRATCH_MARKER,
        )
        for missing in complete:
            output = b"".join(
                marker + b"\r\n" for marker in complete if marker != missing
            )
            with (
                self.subTest(missing=missing),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError,
                    "^platform zero-fill restore did not report "
                    + re.escape(repr(missing.decode()))
                    + "$",
                ):
                    self._run_platform_zero_fill(
                        Path(temporary), self._zero_fill_measure(output)
                    )

    def test_platform_zero_fill_reports_guest_failures(self):
        failure = benchmark.GuestFailureReported(
            "NVX-ZERO-FILL-FAIL distro reads past the image's end", "tail"
        )
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaises(RuntimeError) as raised:
                self._run_platform_zero_fill(
                    Path(temporary), MagicMock(side_effect=failure)
                )
        self.assertEqual(
            str(raised.exception),
            "platform zero-fill restore: guest reported "
            "NVX-ZERO-FILL-FAIL distro reads past the image's end\n"
            "--- OpenVMM output ---\ntail",
        )

    def test_platform_zero_fill_keeps_the_image_and_the_snapshot_intact(self):
        def overwrite_image(command: list[str]) -> None:
            image = command[command.index("--microvm-sandbox-block") + 1]
            Path(image.split(":file:", 1)[1].removesuffix(",ro")).write_bytes(b"x")

        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError,
                "^platform zero-fill restore changed the distro image$",
            ):
                self._run_platform_zero_fill(
                    Path(temporary),
                    self._zero_fill_measure(on_restore=overwrite_image),
                )

        original = ("manifest", "state", "memory", None)
        changed = ("manifest", "state", "changed", None)
        for fingerprints, message in (
            # The capture, then the clone.
            ([original, changed], "^platform zero-fill restore modified snapshot"),
            # The capture, the clone, then the refused restores.
            (
                [original, original, changed],
                "^a refused platform zero-fill restore modified snapshot",
            ),
        ):
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(RuntimeError, message):
                    self._run_platform_zero_fill(
                        Path(temporary),
                        self._zero_fill_measure(),
                        fingerprints=fingerprints,
                    )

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
                self.assertIn("--restore-snapshot", command)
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
        self.assertEqual(
            Path(plain_restore[plain_restore.index("--restore-snapshot") + 1]).name,
            "plain-deny-all",
        )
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
        self.assertNotIn("--restore-snapshot", cold_boot)
        self.assertEqual(
            calls["expect_boot_failure"].call_args.args[3], b"--restore-snapshot"
        )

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
            arguments: Sequence[str], *, timeout: float, cpu_profile: str | None = None
        ) -> subprocess.CompletedProcess[bytes]:
            del timeout
            self.assertIsNone(cpu_profile)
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

    def test_platform_filesystem_script_uses_the_share_that_the_restore_attaches(
        self,
    ):
        script = microvm_tests._read_script("platform-filesystem.sh")
        self.assertIn("\nmount -t virtiofs microvm /mnt/late ||", script)
        self.assertIn('seed="$(cat /mnt/late/host-seed)"', script)
        self.assertIn(
            f'[ "$seed" = {microvm_tests.PLATFORM_FILESYSTEM_HOST_SEED.decode()} ]',
            script,
        )
        self.assertIn(
            f"\nprintf {microvm_tests.PLATFORM_FILESYSTEM_GUEST_RESULT.decode()} "
            ">/mnt/late/guest-result ||",
            script,
        )
        self.assertIn(
            f'echo "{microvm_tests.PLATFORM_FILESYSTEM_FAILURE_MARKER.decode()} $1"',
            script,
        )
        self.assertTrue(
            script.endswith(
                f"\necho {microvm_tests.PLATFORM_FILESYSTEM_MARKER.decode()}\n"
            )
        )

    def _run_platform_filesystem(
        self,
        output_dir: Path,
        measure_once: MagicMock,
        *,
        fingerprints: Sequence[tuple[str, str, str, str | None]] | None = None,
        capture: Callable[..., None] | None = None,
    ) -> tuple[MagicMock, MagicMock]:
        fingerprint = ("manifest", "state", "memory", None)
        with (
            patch.object(
                microvm_tests,
                "workload_boot_command",
                return_value=["openvmm", "boot"],
            ) as workload_boot_command,
            patch.object(
                microvm_tests, "capture_snapshot", side_effect=capture
            ) as capture_snapshot,
            patch.object(microvm_tests, "measure_once", measure_once),
            patch.object(
                microvm_tests,
                "_scratch_snapshot_fingerprint",
                side_effect=fingerprints or itertools.repeat(fingerprint),
            ),
        ):
            microvm_tests.run_platform_filesystem(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                output_dir=output_dir,
            )
        return workload_boot_command, capture_snapshot

    @staticmethod
    def _platform_filesystem_share(command: list[str]) -> Path:
        mount = command[command.index("--mount") + 1]
        guest_target, rest = mount.split(",", 1)
        host_path, mode = rest.rsplit(",", 1)
        if (guest_target, mode) != ("/mnt/late", "rw"):
            raise AssertionError(f"unexpected --mount {mount!r}")
        return Path(host_path)

    @classmethod
    def _platform_filesystem_measure(
        cls,
        output: bytes | None = None,
        *,
        result: bytes | None = microvm_tests.PLATFORM_FILESYSTEM_GUEST_RESULT,
        on_restore: Callable[[list[str]], None] | None = None,
    ) -> MagicMock:
        def measure(command: list[str], **kwargs: object) -> None:
            if on_restore is not None:
                on_restore(command)
            if result is not None:
                share = cls._platform_filesystem_share(command)
                (share / "guest-result").write_bytes(result)
            log_path = cast(Path, kwargs["log_path"])
            log_path.parent.mkdir(parents=True, exist_ok=True)
            log_path.write_bytes(
                output
                if output is not None
                else microvm_tests.PLATFORM_POST_RESTORE_MARKER
                + b"\r\n"
                + microvm_tests.PLATFORM_FILESYSTEM_MARKER
                + b"\r\n"
                + benchmark.RESTORE_MARKER
                + b"\r\n"
            )

        return MagicMock(side_effect=measure)

    def test_platform_filesystem_attaches_the_share_at_the_restore(self):
        def blocks(command: list[str]) -> list[str]:
            return [
                command[index + 1]
                for index, argument in enumerate(command)
                if argument == "--microvm-sandbox-block"
            ]

        seeds: list[bytes] = []

        def on_restore(command: list[str]) -> None:
            share = self._platform_filesystem_share(command)
            seeds.append((share / "host-seed").read_bytes())

        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary) / "logs"
            measure_once = self._platform_filesystem_measure(on_restore=on_restore)
            workload_boot_command, capture_snapshot = self._run_platform_filesystem(
                output_dir, measure_once
            )
            logs = sorted(path.name for path in output_dir.iterdir())

        self.assertIn("platform-filesystem", microvm_tests.MICROVM_TEST_SCENARIOS)
        self.assertIn("platform-filesystem", microvm_tests.SANDBOX_CONTROL_SCENARIOS)
        # A platform command line carries no caller tokens.
        self.assertEqual(workload_boot_command.call_args.args[5], "")
        # The capture leaves the filesystem slot dormant.
        capture_command = capture_snapshot.call_args.args[0]
        self.assertNotIn("--mount", capture_command)
        self.assertEqual(
            capture_command[capture_command.index("--snapshot-tier") + 1], "platform"
        )
        capture_blocks = blocks(capture_command)
        self.assertEqual(len(capture_blocks), 2)
        self.assertRegex(capture_blocks[0], r"^distro:file:.+,ro$")
        self.assertRegex(capture_blocks[1], r"^scratch:file:.+(?<!,ro)$")
        self.assertEqual(capture_snapshot.call_args.kwargs["processors"], 1)
        self.assertEqual(
            capture_snapshot.call_args.kwargs["post_restore_script"],
            microvm_tests._read_script("platform-filesystem.sh"),
        )

        # One clone restores the snapshot with a fresh scratch and attaches the
        # share, which holds the host's seed, to the dormant slot.
        measure_once.assert_called_once()
        restore = measure_once.call_args.args[0]
        self.assertIn("--restore-snapshot", restore)
        restore_blocks = blocks(restore)
        self.assertEqual(restore_blocks[0], capture_blocks[0])
        self.assertRegex(restore_blocks[1], r"^scratch:file:.+(?<!,ro)$")
        self.assertNotEqual(restore_blocks[1], capture_blocks[1])
        self.assertEqual(seeds, [microvm_tests.PLATFORM_FILESYSTEM_HOST_SEED])
        self.assertEqual(
            measure_once.call_args.kwargs["environment"]["OPENVMM_LOG"], "off"
        )
        self.assertTrue(measure_once.call_args.kwargs["guest_exit_prequeued"])
        self.assertEqual(
            measure_once.call_args.kwargs["failure_marker"],
            microvm_tests.PLATFORM_FILESYSTEM_FAILURE_MARKER,
        )
        self.assertEqual(logs, ["platform-filesystem-restore.log"])

    def test_platform_filesystem_requires_the_platform_repair_and_the_guest_check(
        self,
    ):
        complete = (
            microvm_tests.PLATFORM_POST_RESTORE_MARKER,
            microvm_tests.PLATFORM_FILESYSTEM_MARKER,
        )
        for missing in complete:
            output = b"".join(
                marker + b"\r\n" for marker in complete if marker != missing
            )
            with (
                self.subTest(missing=missing),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError,
                    "^platform filesystem restore did not report "
                    + re.escape(repr(missing.decode()))
                    + "$",
                ):
                    self._run_platform_filesystem(
                        Path(temporary), self._platform_filesystem_measure(output)
                    )

    def test_platform_filesystem_requires_the_guest_result_on_the_host(self):
        for result in (None, b"NVX-GUEST-TO-HOS"):
            with (
                self.subTest(result=result),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError,
                    "^platform filesystem restore did not write the guest's result$",
                ):
                    self._run_platform_filesystem(
                        Path(temporary),
                        self._platform_filesystem_measure(result=result),
                    )

    def test_platform_filesystem_reports_guest_failures(self):
        failure = benchmark.GuestFailureReported(
            "NVX-PLATFORM-FILESYSTEM-FAIL read", "tail"
        )
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaises(RuntimeError) as raised:
                self._run_platform_filesystem(
                    Path(temporary), MagicMock(side_effect=failure)
                )
        self.assertEqual(
            str(raised.exception),
            "platform filesystem restore: guest reported "
            "NVX-PLATFORM-FILESYSTEM-FAIL read\n"
            "--- OpenVMM output ---\ntail",
        )

    def test_platform_filesystem_keeps_the_snapshot_intact(self):
        original = ("manifest", "state", "memory", None)
        changed = ("manifest", "state", "changed", None)
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(
                RuntimeError,
                "^platform filesystem restore modified snapshot artifacts$",
            ):
                self._run_platform_filesystem(
                    Path(temporary),
                    self._platform_filesystem_measure(),
                    # The capture, then the clone.
                    fingerprints=[original, changed],
                )

    def test_platform_aggregate_export_script_mounts_and_checks_the_aggregate(self):
        script = microvm_tests._read_script("platform-aggregate-export.sh")
        # The clone keeps its captured command line, which discovers the slot
        # but names no filesystem, so the guest mounts the aggregate itself.
        self.assertIn(
            "\ngrep -q 'virtio_mmio.device=0x1000@0xd0001000:17' /proc/cmdline ||",
            script,
        )
        self.assertIn(
            "\nif grep -Eq '(^| )(virtfs_|nvx_share=)' /proc/cmdline;", script
        )
        self.assertIn('\nmount -t virtiofs microvm "$shares" ||', script)
        self.assertIn(r"""[ "$(ls "$shares" | tr '\n' ' ')" = "0 1 2 3 4 " ]""", script)
        # It checks every child of the aggregate, and binds a directory and a
        # file child where it needs them.
        for child in range(5):
            self.assertIn(f'"$shares/{child}', script)
        self.assertIn('\nmount --bind "$shares/0" /workspace ||', script)
        self.assertIn('\nmount --bind "$shares/3" /config/settings.json ||', script)
        self.assertIn(
            "\n    echo "
            f'"{microvm_tests.PLATFORM_AGGREGATE_FAILURE_MARKER.decode()} $1"\n',
            script,
        )
        self.assertTrue(
            script.endswith(
                f"\necho {microvm_tests.PLATFORM_AGGREGATE_MARKER.decode()}\n"
            )
        )

    def _run_platform_aggregate_export(
        self,
        output_dir: Path,
        measure_once: MagicMock,
        *,
        fingerprints: Sequence[tuple[str, str, str, str | None]] | None = None,
        refused: Callable[..., None] | None = None,
        platform: str = "linux",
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
            patch.object(
                microvm_tests, "_expect_process_failure", side_effect=refused
            ) as expect_failure,
            patch.object(microvm_tests.sys, "platform", platform),
        ):
            microvm_tests.run_platform_aggregate_export(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=128,
                timeout=60,
                output_dir=output_dir,
            )
        return workload_boot_command, capture_snapshot, expect_failure

    @staticmethod
    def _aggregate_children(command: list[str]) -> list[tuple[str, Path, str]]:
        """Return the name, host path, and flags of each `--mount-child` of
        `command`, in order."""
        children: list[tuple[str, Path, str]] = []
        for index, argument in enumerate(command):
            if argument == "--mount-child":
                name, rest = command[index + 1].split(",", 1)
                host_path, flags = rest.split(",", 1) if "," in rest else (rest, "")
                children.append((name, Path(host_path), flags))
        return children

    @staticmethod
    def _option_values(command: list[str], option: str) -> list[str]:
        return [
            command[index + 1]
            for index, argument in enumerate(command)
            if argument == option
        ]

    @staticmethod
    def _aggregate_guest(children: list[tuple[str, Path, str]]) -> None:
        """Change the host trees as the clone's guest does through the
        aggregate."""
        roots = {name: host_path for name, host_path, _ in children}
        (roots["0"] / "from-guest").write_bytes(b"NVX-GUEST-WRITE\n")
        (roots["0"] / "guest-directory").mkdir()
        with (roots["2"] / "notes one.txt").open("ab") as notes:
            notes.write(b"NVX-GUEST-NOTE\n")
        roots["4"].write_bytes(b"NVX-GUEST-OUTPUT\n")

    @classmethod
    def _platform_aggregate_measure(
        cls,
        output: bytes | None = None,
        *,
        guest: Callable[[list[tuple[str, Path, str]]], None] | None = None,
        on_restore: Callable[[list[str]], None] | None = None,
    ) -> MagicMock:
        def measure(command: list[str], **kwargs: object) -> None:
            if on_restore is not None:
                on_restore(command)
            (guest or cls._aggregate_guest)(cls._aggregate_children(command))
            log_path = cast(Path, kwargs["log_path"])
            log_path.parent.mkdir(parents=True, exist_ok=True)
            log_path.write_bytes(
                output
                if output is not None
                else microvm_tests.PLATFORM_POST_RESTORE_MARKER
                + b"\r\n"
                + microvm_tests.PLATFORM_AGGREGATE_MARKER
                + b"\r\n"
                + benchmark.RESTORE_MARKER
                + b"\r\n"
            )

        return MagicMock(side_effect=measure)

    def test_platform_aggregate_export_attaches_an_aggregate_at_the_restore(self):
        def blocks(command: list[str]) -> list[str]:
            return self._option_values(command, "--microvm-sandbox-block")

        trees: dict[str, dict[str, bytes | None]] = {}

        def on_restore(command: list[str]) -> None:
            for name, host_path, flags in self._aggregate_children(command):
                trees[name] = (
                    {"": host_path.read_bytes()}
                    if flags.endswith("file")
                    else microvm_tests._tree_contents(host_path)
                )

        # Each refused restore requests an aggregate that a cold boot refuses
        # for the reason that the scenario expects.
        refusals: list[str] = []

        def refused(command: list[str], *args: object, **_kwargs: object) -> None:
            reason = cast(bytes, args[2])
            children = self._aggregate_children(command)
            roots = [host_path for _, host_path, _ in children]
            denied = [
                Path(path) for path in self._option_values(command, "--mount-deny")
            ]
            if reason == b"must not overlap":
                (_, first, _), (_, second, _) = children
                self.assertTrue(second.is_relative_to(first))
                refusals.append(
                    "overlap" if first.is_dir() and second.is_dir() else "file"
                )
            elif reason == b"not a regular file":
                ((_, host_path, flags),) = children
                self.assertTrue(host_path.is_dir())
                self.assertEqual(flags, "ro,file")
                refusals.append("directory-as-file")
            elif reason == b"not a plain directory":
                ((_, host_path, flags),) = children
                self.assertTrue(host_path.is_file())
                self.assertEqual(flags, "ro")
                refusals.append("file-as-directory")
            elif reason == b"not unique":
                self.assertEqual([name for name, _, _ in children], ["same", "same"])
                self.assertTrue(all(root.is_dir() for root in roots))
                refusals.append("repeated-name")
            elif reason == b"exposes the file":
                file_children = [
                    host_path
                    for _, host_path, flags in children
                    if flags.endswith("file")
                ]
                self.assertIn(denied[-1], file_children)
                refusals.append("file-policy")
            elif reason == b"outside the filesystem export roots":
                self.assertTrue(denied[-1].is_dir())
                self.assertFalse(any(denied[-1].is_relative_to(root) for root in roots))
                refusals.append("outside-policy")
            elif reason == b"absolute host path":
                self.assertFalse(denied[-1].is_absolute())
                refusals.append("relative-policy")
            else:
                self.fail(f"unexpected refusal {reason!r}")

        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary) / "logs"
            measure_once = self._platform_aggregate_measure(on_restore=on_restore)
            (
                workload_boot_command,
                capture_snapshot,
                expect_failure,
            ) = self._run_platform_aggregate_export(
                output_dir, measure_once, refused=refused
            )
            logs = sorted(path.name for path in output_dir.iterdir())

        self.assertIn("platform-aggregate-export", microvm_tests.MICROVM_TEST_SCENARIOS)
        self.assertIn(
            "platform-aggregate-export", microvm_tests.SANDBOX_CONTROL_SCENARIOS
        )
        # A platform command line carries no caller tokens, and the capture
        # leaves the filesystem slot dormant.
        self.assertEqual(workload_boot_command.call_args.args[5], "")
        capture_command = capture_snapshot.call_args.args[0]
        self.assertNotIn("--mount", capture_command)
        self.assertNotIn("--mount-aggregate", capture_command)
        self.assertEqual(
            capture_command[capture_command.index("--snapshot-tier") + 1], "platform"
        )
        capture_blocks = blocks(capture_command)
        self.assertEqual(len(capture_blocks), 2)
        self.assertRegex(capture_blocks[0], r"^distro:file:.+,ro$")
        self.assertRegex(capture_blocks[1], r"^scratch:file:.+(?<!,ro)$")
        self.assertEqual(capture_snapshot.call_args.kwargs["processors"], 1)
        self.assertEqual(
            capture_snapshot.call_args.kwargs["post_restore_script"],
            microvm_tests._read_script("platform-aggregate-export.sh"),
        )

        # One clone restores the snapshot with a fresh scratch and attaches the
        # aggregate of the filesystem-shares scenario to the dormant slot.
        measure_once.assert_called_once()
        restore = measure_once.call_args.args[0]
        self.assertIn("--restore-snapshot", restore)
        restore_blocks = blocks(restore)
        self.assertEqual(restore_blocks[0], capture_blocks[0])
        self.assertRegex(restore_blocks[1], r"^scratch:file:.+(?<!,ro)$")
        self.assertNotEqual(restore_blocks[1], capture_blocks[1])
        self.assertEqual(
            self._option_values(restore, "--mount-aggregate"), ["/run/nvx/shares"]
        )
        children = self._aggregate_children(restore)
        self.assertEqual(
            [(name, flags) for name, _, flags in children],
            [("0", "rw"), ("1", "ro"), ("2", "rw"), ("3", "ro,file"), ("4", "rw,file")],
        )
        workspace, toolcache, data, settings, output = (
            host_path for _, host_path, _ in children
        )
        self.assertEqual(
            self._option_values(restore, "--mount-deny"),
            [str(data), str(workspace / "secrets"), str(toolcache / "credentials")],
        )
        self.assertEqual(
            self._option_values(restore, "--mount-allow"),
            [str(data / "public"), str(data / "notes one.txt")],
        )
        self.assertEqual(
            self._option_values(restore, "--mount-write"), [str(data / "notes one.txt")]
        )
        self.assertNotIn("--mount-owner", restore)
        self.assertEqual(
            trees,
            {
                "0": {
                    "secrets": None,
                    "secrets/token": b"NVX-SECRET",
                    "seed": b"NVX-WORKSPACE",
                },
                "1": {
                    "credentials": None,
                    "credentials/token": b"NVX-CREDENTIAL",
                    "seed": b"NVX-TOOLCACHE",
                    "tools": None,
                    "tools/node": b"NVX-TOOL",
                },
                "2": {
                    "notes one.txt": b"NVX-NOTES\n",
                    "private.txt": b"NVX-PRIVATE",
                    "public": None,
                    "public/readme": b"NVX-PUBLIC",
                },
                "3": {"": b"NVX-SETTINGS"},
                "4": {"": b"NVX-OUTPUT\n"},
            },
        )
        # Neither file child shares its directory, which holds another file.
        self.assertEqual(settings.name, "settings.json")
        self.assertEqual(output.name, "output.txt")
        self.assertEqual(
            measure_once.call_args.kwargs["environment"]["OPENVMM_LOG"], "off"
        )
        self.assertTrue(measure_once.call_args.kwargs["guest_exit_prequeued"])
        self.assertEqual(
            measure_once.call_args.kwargs["failure_marker"],
            microvm_tests.PLATFORM_AGGREGATE_FAILURE_MARKER,
        )
        self.assertEqual(logs, ["platform-aggregate-export-restore.log"])

        # OpenVMM refuses the other restores before the guest runs.
        self.assertEqual(
            [entry.args[3] for entry in expect_failure.call_args_list],
            [reason for _, reason in microvm_tests.PLATFORM_AGGREGATE_REJECTED],
        )
        self.assertEqual(
            [entry.args[1].name for entry in expect_failure.call_args_list],
            [
                f"platform-aggregate-export-rejected-{name}.log"
                for name, _ in microvm_tests.PLATFORM_AGGREGATE_REJECTED
            ],
        )
        self.assertEqual(
            refusals,
            [
                "overlap",
                "file",
                "directory-as-file",
                "file-as-directory",
                "repeated-name",
                "file-policy",
                "outside-policy",
                "relative-policy",
            ],
        )
        for entry in expect_failure.call_args_list:
            self.assertIn("--restore-snapshot", entry.args[0])
            self.assertEqual(blocks(entry.args[0]), restore_blocks)
            self.assertNotIn("--mount-owner", entry.args[0])
            self.assertEqual(
                entry.kwargs["forbidden_markers"],
                (
                    microvm_tests.PLATFORM_POST_RESTORE_MARKER,
                    microvm_tests.PLATFORM_AGGREGATE_MARKER,
                    benchmark.RESTORE_MARKER,
                ),
            )

    def test_platform_aggregate_export_refuses_caller_ownership_on_windows(self):
        with tempfile.TemporaryDirectory() as temporary:
            _, _, expect_failure = self._run_platform_aggregate_export(
                Path(temporary), self._platform_aggregate_measure(), platform="win32"
            )
        rejected = len(microvm_tests.PLATFORM_AGGREGATE_REJECTED)
        self.assertEqual(len(expect_failure.call_args_list), rejected + 1)
        owner = expect_failure.call_args_list[-1]
        self.assertEqual(
            owner.args[3], microvm_tests.PLATFORM_AGGREGATE_OWNER_REJECTION
        )
        self.assertEqual(
            owner.args[1].name, "platform-aggregate-export-rejected-caller-owner.log"
        )
        # The restore is the clone's, with caller ownership.
        self.assertEqual(owner.args[0][-2:], ["--mount-owner", "caller"])
        self.assertEqual(len(self._aggregate_children(owner.args[0])), 5)

    def test_platform_aggregate_export_requires_the_platform_repair_and_the_check(
        self,
    ):
        complete = (
            microvm_tests.PLATFORM_POST_RESTORE_MARKER,
            microvm_tests.PLATFORM_AGGREGATE_MARKER,
        )
        for missing in complete:
            output = b"".join(
                marker + b"\r\n" for marker in complete if marker != missing
            )
            with (
                self.subTest(missing=missing),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError,
                    "^platform aggregate export restore did not report "
                    + re.escape(repr(missing.decode()))
                    + "$",
                ):
                    self._run_platform_aggregate_export(
                        Path(temporary), self._platform_aggregate_measure(output)
                    )

    def test_platform_aggregate_export_requires_exactly_the_guest_changes(self):
        def guest_then(
            change: Callable[[dict[str, Path]], object],
        ) -> Callable[[list[tuple[str, Path, str]]], None]:
            def guest(children: list[tuple[str, Path, str]]) -> None:
                self._aggregate_guest(children)
                change({name: host_path for name, host_path, _ in children})

            return guest

        def skip_write(children: list[tuple[str, Path, str]]) -> None:
            roots = {name: host_path for name, host_path, _ in children}
            (roots["0"] / "guest-directory").mkdir()

        def skip_directory(children: list[tuple[str, Path, str]]) -> None:
            roots = {name: host_path for name, host_path, _ in children}
            (roots["0"] / "from-guest").write_bytes(b"NVX-GUEST-WRITE\n")

        for name, guest, message in (
            ("missing write", skip_write, "did not write to the read-write directory"),
            (
                "missing directory",
                skip_directory,
                "did not create the guest's directory",
            ),
            (
                "denied path",
                guest_then(
                    lambda roots: (roots["0"] / "secrets" / "token").write_bytes(b"x")
                ),
                "changed a denied path",
            ),
            (
                "read-only directory",
                guest_then(lambda roots: (roots["1"] / "mutation").write_bytes(b"x")),
                "changed the read-only directory",
            ),
            (
                "data beyond the notes",
                guest_then(
                    lambda roots: (roots["2"] / "private.txt").write_bytes(b"x")
                ),
                "changed the data directory beyond its writable path",
            ),
            (
                "read-only file",
                guest_then(lambda roots: roots["3"].write_bytes(b"x")),
                "changed the shared files' directories",
            ),
            (
                "file's directory",
                guest_then(
                    lambda roots: (roots["4"].parent / "added").write_bytes(b"x")
                ),
                "changed the shared files' directories",
            ),
        ):
            with (
                self.subTest(name=name),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError, "^platform aggregate export restore " + message
                ):
                    self._run_platform_aggregate_export(
                        Path(temporary), self._platform_aggregate_measure(guest=guest)
                    )

    def test_platform_aggregate_export_reports_guest_failures(self):
        failure = benchmark.GuestFailureReported(
            "NVX-PLATFORM-AGGREGATE-FAIL mount", "tail"
        )
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaises(RuntimeError) as raised:
                self._run_platform_aggregate_export(
                    Path(temporary), MagicMock(side_effect=failure)
                )
        self.assertEqual(
            str(raised.exception),
            "platform aggregate export restore: guest reported "
            "NVX-PLATFORM-AGGREGATE-FAIL mount\n"
            "--- OpenVMM output ---\ntail",
        )

    def test_platform_aggregate_export_keeps_the_snapshot_and_the_trees_intact(self):
        original = ("manifest", "state", "memory", None)
        changed = ("manifest", "state", "changed", None)
        for fingerprints, message in (
            # The capture, then the clone.
            (
                [original, changed],
                "^platform aggregate export restore modified snapshot artifacts$",
            ),
            # The capture, the clone, then the refused restores.
            (
                [original, original, changed],
                "^a refused platform aggregate export restore modified snapshot "
                "artifacts$",
            ),
        ):
            with (
                self.subTest(message=message),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(RuntimeError, message):
                    self._run_platform_aggregate_export(
                        Path(temporary),
                        self._platform_aggregate_measure(),
                        fingerprints=fingerprints,
                    )

        def refused_then(
            change: Callable[[dict[str, Path]], object],
        ) -> Callable[..., None]:
            def refused(command: list[str], *_args: object, **_kwargs: object) -> None:
                # A refused restore of the whole aggregate that reached the
                # guest might write to a share.
                children = self._aggregate_children(command)
                if len(children) == 5:
                    change({name: host_path for name, host_path, _ in children})

            return refused

        changes: tuple[tuple[str, Callable[[dict[str, Path]], object]], ...] = (
            (
                "workspace",
                lambda roots: (roots["0"] / "secrets" / "token").write_bytes(b"x"),
            ),
            ("data", lambda roots: (roots["2"] / "private.txt").write_bytes(b"x")),
        )
        for tree, change in changes:
            with (
                self.subTest(tree=tree),
                tempfile.TemporaryDirectory() as temporary,
            ):
                with self.assertRaisesRegex(
                    RuntimeError,
                    "^a refused platform aggregate export restore changed a shared "
                    "tree$",
                ):
                    self._run_platform_aggregate_export(
                        Path(temporary),
                        self._platform_aggregate_measure(),
                        refused=refused_then(change),
                    )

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
        the simulated year, then the refused restore beyond the bound."""
        return [
            openvmm_process.OpenvmmProcessResult(0, _warp_probe_output(processors))
            for processors in (1, 1, 8, 8, 1, 1, 8, 8)
        ] + [
            openvmm_process.OpenvmmProcessResult(
                1, b"fatal error: [E_DOWNTIME_EXCESSIVE] downtime too long\r\n"
            )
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
            [(1, 1), (1, 1), (8, 1), (8, 1)] * 2,
        )
        self.assertEqual(active.time_abi.require_status.call_count, 8)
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
        for call in process.call_args_list[:8]:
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

    def test_restore_downtime_restores_each_snapshot_after_a_simulated_year(self):
        _, _, process, check, _ = self._run_restore_downtime(
            self._restore_downtime_results()
        )
        active = process.return_value.__enter__.return_value

        # The restores after the simulated year follow those after the real
        # downtime, 30 s after the captures started, so the hook leaves the
        # margin below the bound; the expedited cases simulate a reboot.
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
        self.assertEqual(
            [
                (
                    call.kwargs["simulated_seconds"],
                    call.kwargs["source"],
                    call.kwargs["host_utc_ns"],
                )
                for call in check.call_args_list
            ],
            [
                (simulated, "monotonic", 7),
                (simulated, "utc", 7),
                (simulated, "monotonic", 7),
                (simulated, "utc", 7),
            ],
        )
        # Then OpenVMM refuses the bound plus one second before the guest runs.
        refused = process.call_args_list[8]
        self.assertEqual(refused.args[1].name, "restore-downtime-1-vcpu-excessive.log")
        self.assertEqual(
            refused.args[0][-2:],
            ["--x-time-abi-test-hook", "downtime-add-s=31536001"],
        )

    def test_restore_downtime_requires_the_refusal_beyond_the_bound(self):
        results = self._restore_downtime_results()
        for refusal, message in (
            (
                openvmm_process.OpenvmmProcessResult(0, b""),
                "OpenVMM unexpectedly accepted invalid restore",
            ),
            (
                openvmm_process.OpenvmmProcessResult(1, b"fatal error: [E_TEST_HOOK]"),
                "did not contain",
            ),
            (
                openvmm_process.OpenvmmProcessResult(
                    1,
                    b"OPENVMM-SNAPSHOT-RESTORE-OK\r\n"
                    b"fatal error: [E_DOWNTIME_EXCESSIVE] downtime too long\r\n",
                ),
                "entered the guest",
            ),
        ):
            with self.subTest(message=message):
                with self.assertRaisesRegex(RuntimeError, message):
                    self._run_restore_downtime([*results[:-1], refusal])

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
        fatal = "[E_TSC_SYNC_UNSUPPORTED] failed to launch vm worker"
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
        ).replace("nvx-exit", "nvx_exit")
        for stalls, uptime, expected in (
            ("0", "41", 0),
            ("1", "41", 98),
            ("0", "12", 99),
        ):
            with self.subTest(stalls=stalls, uptime=uptime):
                result = subprocess.run(
                    [shell],
                    input=(
                        "sleep() { :; }\n"
                        f"cat() {{ printf '%s\\n' '{stalls}'; }}\n"
                        f"cut() {{ printf '%s\\n' '{uptime}'; }}\n"
                        'nvx_exit() { printf "NVX-EXIT %s\\n" "$1"; }\n' + script
                    ),
                    text=True,
                    capture_output=True,
                    timeout=5,
                    check=False,
                )
                self.assertEqual(result.returncode, expected, result.stderr)
                self.assertIn(f"NVX-EXIT {expected}", result.stdout)
                self.assertEqual(
                    "NVX-RESTORE-DOWNTIME-OK" in result.stdout.splitlines(),
                    expected == 0,
                )

    # A restore after a simulated year: the hook's seconds, a TSC rate whose kHz
    # truncate 476 Hz, the frequency correction that the guest held before the
    # capture, which it held at the declared rate through it, and how far, in
    # ns, the monotonic and boot-time clocks stand short of the downtime, as the
    # kernel's multiplier truncates the declared rate.
    _YEAR_SIMULATED = 31_535_910
    _YEAR_TSC_HZ = 2_299_999_476
    _YEAR_FREQUENCY_PPB = 55_300
    _YEAR_SHORT_NS = 1_735_000_000

    @staticmethod
    def _seconds(nanoseconds: int) -> str:
        return f"{nanoseconds // 1_000_000_000}.{nanoseconds % 1_000_000_000:09d}"

    def _year_report(self) -> tuple[dict[str, str], int]:
        """Return a consistent simulated-year report, as restore-year.sh.in
        prints it, and the host's UTC once it arrived."""
        second = 1_000_000_000
        simulated = self._YEAR_SIMULATED * second
        raw = simulated * self._YEAR_TSC_HZ // 2_299_999_000
        held = simulated - self._YEAR_SHORT_NS
        real = 73 * second
        realtime = 1_794_375_529_848_200_279
        monotonic = 1_683_905_063
        boottime = 1_683_910_779
        raw_before = 1_500_000_000
        step_realtime = realtime + real - 2_280_000_000
        boottime_after = boottime + real + held
        stepped = boottime_after - (realtime + real - step_realtime)
        report = {
            "stalls": "0",
            "timer_s": f"{(stepped + 5_000_000) // 10_000_000 / 100:.2f}",
            "uptime_s": f"{(boottime_after + 999_999_999) // second}.00",
            "realtime_before": self._seconds(realtime),
            "monotonic_before": self._seconds(monotonic),
            "monotonic_raw_before": self._seconds(raw_before),
            "boottime_before": self._seconds(boottime),
            "realtime_after": self._seconds(realtime + real),
            "monotonic_after": self._seconds(monotonic + real + held),
            "monotonic_raw_after": self._seconds(raw_before + real + raw),
            "boottime_after": self._seconds(boottime_after),
            "ticks_before": "100",
            "ticks_frozen": "100",
            "ticks_thawed": "201",
            "usage_before": "1008498",
            "usage_frozen": "1008498",
            "usage_thawed": "2015162",
            "downtime_ns": str(simulated + 70 * second),
            "downtime_source": "monotonic",
            "step_realtime_ns": str(step_realtime),
            "tsc_hz": str(self._YEAR_TSC_HZ),
            "frequency_ppb": str(self._YEAR_FREQUENCY_PPB),
            "reaped_ticks": "212",
            "kernel_warnings": "0",
        }
        return report, realtime + real + 2 * second

    def _check_year(self, report: dict[str, str], host_utc_ns: int) -> str:
        return microvm_tests.check_simulated_year(
            report,
            simulated_seconds=self._YEAR_SIMULATED,
            source="monotonic",
            host_utc_ns=host_utc_ns,
        )

    def test_simulated_year_check_accepts_clocks_at_their_rates(self):
        report, host_utc_ns = self._year_report()
        summary = self._check_year(report, host_utc_ns)
        # Raw time counts the TSC at the declared rate to the kHz, 476 Hz slow,
        # and the monotonic and boot-time clocks the downtime itself, whatever
        # frequency correction the guest held before the capture.
        self.assertTrue(
            summary.startswith(
                "downtime 31535980000000000 ns; beyond the simulated downtime, "
                "monotonic_raw +6526565081 ns, monotonic -1735000000 ns, "
                "boottime -1735000000 ns at 2299999476 Hz, after 55300 ppb "
                "before the capture; timer "
            ),
            summary,
        )
        self.assertTrue(
            summary.endswith(
                "frozen workload +0 ticks and +0 us, then +101 ticks and "
                "+1006664 us in a second; the console shell's reaped children, "
                "among them the capture's requester, 212 ticks"
            ),
            summary,
        )

    def test_simulated_year_check_bounds_the_monotonic_clocks_by_the_multiplier(self):
        # The monotonic and boot-time clocks may stand a second and 1 ppm of the
        # simulated downtime from it, as the kernel's multiplier truncates the
        # declared rate, but no farther.
        second = 1_000_000_000
        report, host_utc_ns = self._year_report()
        simulated = self._YEAR_SIMULATED * second
        real = microvm_tests._clock_ns(
            report["realtime_after"]
        ) - microvm_tests._clock_ns(report["realtime_before"])
        limit = second + simulated // 1_000_000
        for clock in ("monotonic", "boottime"):
            before = microvm_tests._clock_ns(report[f"{clock}_before"])
            for error, accepted in (
                (limit, True),
                (-limit, True),
                (limit + 1, False),
                (-limit - 1, False),
            ):
                with self.subTest(clock=clock, error=error):
                    shifted = {
                        **report,
                        f"{clock}_after": self._seconds(
                            before + real + simulated + error
                        ),
                    }
                    if clock == "boottime":
                        # The timer's delay counts from the boot-time clock.
                        shifted["timer_s"] = self._seconds(
                            microvm_tests._clock_ns(report["timer_s"])
                            + error
                            + self._YEAR_SHORT_NS
                        )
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
        before = microvm_tests._clock_ns(report["monotonic_before"])
        realtime = microvm_tests._clock_ns(report["realtime_after"])
        stepped = microvm_tests._clock_ns(report["timer_s"])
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
                {"downtime_ns": str(365 * 86_400 * second + 1)},
                host_utc_ns,
                "the downtime is ",
            ),
            # Monotonic time that advanced at the frequency correction that the
            # guest held before the capture, as when its kernel counts the
            # downtime at it, not at the declared rate: 55 ppm of a year.
            (
                {
                    "monotonic_after": self._seconds(
                        before
                        + 73 * second
                        + simulated
                        + simulated * self._YEAR_FREQUENCY_PPB // second
                    )
                },
                host_utc_ns,
                "monotonic time advanced ",
            ),
            (
                {
                    "monotonic_raw_after": self._seconds(
                        microvm_tests._clock_ns(report["monotonic_raw_after"])
                        + 20 * second
                    )
                },
                host_utc_ns,
                "monotonic_raw time advanced ",
            ),
            (
                {
                    "boottime_after": self._seconds(
                        microvm_tests._clock_ns(report["boottime_after"]) - 200 * second
                    )
                },
                host_utc_ns,
                "boottime time advanced ",
            ),
            # Realtime a simulated year ahead of host UTC, unrepaired.
            ({}, realtime - simulated, "realtime stands "),
            ({"timer_s": "none"}, host_utc_ns, "the timer armed before the capture"),
            (
                {"timer_s": self._seconds(stepped + 11 * second)},
                host_utc_ns,
                "the timer fired 1",
            ),
            (
                {"timer_s": self._seconds(stepped - 11 * second)},
                host_utc_ns,
                "ns before the restore's step",
            ),
            # A timer that fired before the capture, an hour too soon.
            ({"timer_s": "1.00"}, host_utc_ns, "ns before the restore's step"),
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
            ({"tsc_hz": "fast"}, host_utc_ns, "the report is malformed"),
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
            year / "timer": f"{report['timer_s']}\n",
            root / "clock-after": clock_report("after"),
            workload / "cpu.stat": f"usage_usec {report['usage_frozen']}\n",
            root / "proc" / "42" / "stat": f"42 (sh) R {'0 ' * 10}"
            f"{int(report['ticks_frozen']) - 3} 3 0\n",
            # The console shell, whose reaped children ran the capture's request.
            root / "proc" / "7" / "stat": f"7 (sh) S {'0 ' * 10}0 0 "
            f"{int(report['reaped_ticks']) - 5} 5 0\n",
            root / "rcu_stall_count": f"{report['stalls']}\n",
            root / "uptime": f"{report['uptime_s']} 1.0\n",
            root / "state": "generation=1\n"
            f"tsc_hz={report['tsc_hz']}\n"
            f"last_step_realtime_ns={report['step_realtime_ns']}\n"
            f"last_downtime_ns={report['downtime_ns']}\n"
            f"last_downtime_source={report['downtime_source']}\n",
        }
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
            # Two lines before the capture, then one of the time ABI's own
            # records, which the scan skips, and the warning, if any.
            "dmesg() { printf '%s' '[ 1.0] boot\n[ 2.0] rcu: stall suppressed\n"
            "[ 9.0] NVX-TIME-ABI: rcu stall release\n"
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

    @staticmethod
    def _exhaustive_report(
        processors: int,
        *,
        exit_status: int = 0,
        failing: tuple[str, int] | None = None,
        skip: tuple[str, int] | None = None,
    ) -> str:
        lines = [
            '/sbin/nvx-time exhaustive; echo "NVX-EXHAUSTIVE-EXIT status=$?"; '
            "echo NVX-EXHAUSTIVE-DONE; nvx-exit 0"
        ]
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
        self.assertEqual(
            script,
            '/sbin/nvx-time exhaustive; echo "NVX-EXHAUSTIVE-EXIT status=$?"; '
            "echo NVX-EXHAUSTIVE-DONE; nvx-exit 0\n",
        )
        self.assertEqual(marker, b"NVX-EXHAUSTIVE-DONE")
        # The console echoes the input line, which must not complete the run.
        self.assertFalse(microvm_tests.contains_output_line(script.encode(), marker))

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
        script = (
            run.call_args.args[1]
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

    def test_runner_dispatches_selected_scenarios_once(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary) / "logs"
            args = argparse.Namespace(
                backend="whp",
                guest="alpine",
                scenario=["smp", "smp", "smp-lapic", "smp-lapic"],
                processors=[2, 2, 8],
                memory_mib=128,
                timeout=60.0,
                output_dir=output_dir,
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(
                    microvm_tests,
                    "require_file",
                    side_effect=require,
                ),
                patch.object(microvm_tests, "run_lifecycle") as run_lifecycle,
                patch.object(microvm_tests, "run_smp") as run_smp,
            ):
                self.assertEqual(microvm_tests.run(args), 0)

        run_lifecycle.assert_not_called()
        self.assertEqual(
            [entry.args[4] for entry in run_smp.call_args_list],
            [2, 8, 2, 8],
        )
        self.assertEqual(
            [entry.kwargs["log_path"].name for entry in run_smp.call_args_list],
            ["smp-2.log", "smp-8.log", "smp-lapic-2.log", "smp-lapic-8.log"],
        )
        self.assertEqual(
            [entry.kwargs["counting_lapic"] for entry in run_smp.call_args_list],
            [False, False, True, True],
        )

    def test_runner_dispatches_public_managed_exec_configuration(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--scenario",
                    "managed-exec-config",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_managed_exec_configuration") as run,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            run.assert_called_once_with(
                "whp", timeout=args.timeout, output_dir=output_dir
            )

    def test_runner_dispatches_public_sandbox_lifecycle(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "mshv",
                    "--scenario",
                    "sandbox-lifecycle",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_sandbox_lifecycle") as run,
                patch.object(
                    microvm_tests, "run_managed_exec_configuration"
                ) as managed_exec,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            run.assert_called_once_with(
                "mshv", timeout=args.timeout, output_dir=output_dir
            )
            managed_exec.assert_not_called()

    def test_runner_dispatches_public_sandbox_proxy_only(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "kvm",
                    "--scenario",
                    "sandbox-proxy-only",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_sandbox_proxy_only") as run,
                patch.object(microvm_tests, "run_sandbox_lifecycle") as lifecycle,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            run.assert_called_once_with(
                "kvm", timeout=args.timeout, output_dir=output_dir
            )
            lifecycle.assert_not_called()

    def test_runner_dispatches_public_sandbox_ram_upper(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--scenario",
                    "sandbox-ram-upper",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_sandbox_ram_upper") as run,
                patch.object(microvm_tests, "run_sandbox_lifecycle") as lifecycle,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            run.assert_called_once_with(
                "whp", timeout=args.timeout, output_dir=output_dir
            )
            lifecycle.assert_not_called()

    def test_runner_dispatches_public_sandbox_gpt_layer(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "kvm",
                    "--scenario",
                    "sandbox-gpt-layer",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_sandbox_gpt_layer") as run,
                patch.object(microvm_tests, "run_sandbox_ram_upper") as ram_upper,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            # The guest that writes the GPT disk boots the run's artifacts.
            run.assert_called_once_with(
                microvm_tests.openvmm_binary_path(),
                microvm_tests.artifact_path("vmlinux"),
                microvm_tests.artifact_path("initramfs.cpio.gz"),
                "kvm",
                timeout=args.timeout,
                output_dir=output_dir,
            )
            ram_upper.assert_not_called()

    def test_runner_dispatches_public_vm_lifecycle(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "mshv",
                    "--scenario",
                    "vm-lifecycle",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_vm_lifecycle") as run,
                patch.object(microvm_tests, "run_sandbox_gpt_layer") as gpt_layer,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            # The VM of the nvx test boots the run's artifacts.
            run.assert_called_once_with(
                microvm_tests.openvmm_binary_path(),
                microvm_tests.artifact_path("vmlinux"),
                microvm_tests.artifact_path("initramfs.cpio.gz"),
                "mshv",
                timeout=args.timeout,
                output_dir=output_dir,
            )
            gpt_layer.assert_not_called()

    def test_runner_dispatches_public_snapshot_scenarios(self):
        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--scenario",
                    "snapshot-core",
                    "--scenario",
                    "snapshot-tiers",
                    "--output-dir",
                    str(output_dir),
                ]
            )

            def require(path: Path, _description: str) -> Path:
                return path

            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_snapshot_core") as core,
                patch.object(microvm_tests, "run_snapshot_tiers") as tiers,
                patch.object(microvm_tests, "run_vm_lifecycle") as vm_lifecycle,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
            core.assert_called_once_with(
                "whp", timeout=args.timeout, output_dir=output_dir
            )
            # The guest that writes the GPT disk boots the run's artifacts.
            tiers.assert_called_once_with(
                microvm_tests.openvmm_binary_path(),
                microvm_tests.artifact_path("vmlinux"),
                microvm_tests.artifact_path("initramfs.cpio.gz"),
                "whp",
                timeout=args.timeout,
                output_dir=output_dir,
            )
            vm_lifecycle.assert_not_called()
        # CI runs them in its guest and sandbox jobs, which take the Ubuntu
        # artifacts, and not on the debug kernel, which the CLI never boots.
        for scenario in ("snapshot-core", "snapshot-tiers"):
            self.assertIn(scenario, microvm_tests.PUBLIC_SANDBOX_SCENARIOS)
            self.assertIn(scenario, microvm_tests.SANDBOX_CONTROL_SCENARIOS)
            self.assertNotIn(scenario, microvm_tests.default_suite())
            self.assertNotIn(scenario, microvm_tests.DEBUG_KERNEL_SCENARIOS)

    def test_a_default_run_runs_the_public_sandbox_scenarios(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = nvx.parse_args(
                ["test-microvm", "--backend", "kvm", "--output-dir", temporary]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(
                    microvm_tests,
                    "MICROVM_TEST_SCENARIOS",
                    (
                        "managed-exec-config",
                        "sandbox-lifecycle",
                        "sandbox-proxy-only",
                        "sandbox-ram-upper",
                        "guest-boot",
                    ),
                ),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_guest_boot") as guest_boot,
                patch.object(microvm_tests, "run_sandbox_lifecycle") as lifecycle,
                patch.object(microvm_tests, "run_sandbox_proxy_only") as proxy_only,
                patch.object(microvm_tests, "run_sandbox_ram_upper") as ram_upper,
                patch.object(
                    microvm_tests, "run_managed_exec_configuration"
                ) as managed_exec,
                redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(microvm_tests.run(args), 0)

        guest_boot.assert_called_once()
        lifecycle.assert_called_once()
        proxy_only.assert_called_once()
        ram_upper.assert_called_once()
        managed_exec.assert_called_once()
        self.assertIn("sandbox-lifecycle", microvm_tests.SANDBOX_CONTROL_SCENARIOS)
        self.assertIn("sandbox-proxy-only", microvm_tests.SANDBOX_CONTROL_SCENARIOS)
        self.assertIn("sandbox-ram-upper", microvm_tests.SANDBOX_CONTROL_SCENARIOS)
        self.assertIn("sandbox-ram-upper", microvm_tests.PUBLIC_SANDBOX_SCENARIOS)

    def test_public_sandbox_scenarios_need_their_artifacts_before_any_runs(self):
        # Without the scratch template, a default run fails before its first
        # scenario, and says where the template comes from.
        template = microvm_tests.workload_artifact_paths()[-1][0]
        self.assertEqual(template.name, "ubuntu-smoke-scratch.ext4")

        def require(path: Path, description: str) -> Path:
            if path == template:
                raise common.ScriptError(f"{description} not found: {path}")
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = nvx.parse_args(
                ["test-microvm", "--backend", "kvm", "--output-dir", temporary]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(
                    microvm_tests,
                    "MICROVM_TEST_SCENARIOS",
                    ("guest-boot", "sandbox-lifecycle"),
                ),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_guest_boot") as guest_boot,
                patch.object(microvm_tests, "run_sandbox_lifecycle") as lifecycle,
                self.assertRaisesRegex(
                    common.ScriptError,
                    r"^sandbox scratch template not found: .*; sandbox-lifecycle "
                    r"reads .*: install them with `nvx download` .*"
                    r"`build-scratch-template`",
                ),
            ):
                microvm_tests.run(args)
            self.assertFalse((Path(temporary) / microvm_durations.REPORT_NAME).exists())

        guest_boot.assert_not_called()
        lifecycle.assert_not_called()

    def test_runner_uses_ubuntu_artifact_and_default_memory(self):
        requested: list[Path] = []

        def require(path: Path, _description: str) -> Path:
            requested.append(path)
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--guest",
                    "ubuntu",
                    "--scenario",
                    "guest-boot",
                    "--output-dir",
                    temporary,
                ]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_guest_boot") as run_guest_boot,
            ):
                self.assertEqual(microvm_tests.run(args), 0)

        self.assertIn(
            BuildConstants.BUILD_DIR / "initramfs-ubuntu.cpio.gz",
            requested,
        )
        self.assertEqual(run_guest_boot.call_args.kwargs["memory_mib"], 512)

    def test_runner_runs_time_host_correction_on_both_guest_images(self):
        def require(path: Path, _description: str) -> Path:
            return path

        for guest in ("alpine", "ubuntu"):
            descriptor = microvm_tests.guest_descriptor(guest)
            with self.subTest(guest=guest), tempfile.TemporaryDirectory() as temporary:
                args = nvx.parse_args(
                    [
                        "test-microvm",
                        "--backend",
                        "whp",
                        "--guest",
                        guest,
                        "--scenario",
                        "time-host-correction",
                        "--output-dir",
                        temporary,
                    ]
                )
                with (
                    patch.object(microvm_tests, "validate_openvmm_test_backend"),
                    patch.object(microvm_tests, "require_file", side_effect=require),
                    patch.object(
                        microvm_tests, "run_time_host_correction"
                    ) as run_time_host_correction,
                ):
                    self.assertEqual(microvm_tests.run(args), 0)

                run_time_host_correction.assert_called_once()
                self.assertEqual(
                    run_time_host_correction.call_args.args[2],
                    BuildConstants.BUILD_DIR / descriptor.initramfs_name,
                )
                self.assertEqual(
                    run_time_host_correction.call_args.kwargs["memory_mib"],
                    descriptor.default_memory_mib,
                )

    def test_runner_omits_console_snapshot_from_ubuntu_defaults(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--guest",
                    "ubuntu",
                    "--output-dir",
                    temporary,
                ]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(
                    microvm_tests,
                    "MICROVM_TEST_SCENARIOS",
                    ("console-snapshot", "guest-boot"),
                ),
                patch.object(
                    microvm_tests,
                    "require_file",
                    side_effect=require,
                ),
                patch.object(microvm_tests, "run_guest_boot") as guest_boot,
                patch.object(
                    microvm_tests,
                    "run_console_snapshot",
                ) as console_snapshot,
            ):
                self.assertEqual(microvm_tests.run(args), 0)

        guest_boot.assert_called_once()
        console_snapshot.assert_not_called()

    def test_runner_rejects_ubuntu_unsupported_scenarios(self):
        def require(path: Path, _description: str) -> Path:
            return path

        for scenario in (
            "console-snapshot",
            "sandbox-blocks",
            "scratch-snapshot",
            "snapshot-tiers",
            "virtio-features",
        ):
            with self.subTest(scenario=scenario):
                args = nvx.parse_args(
                    [
                        "test-microvm",
                        "--backend",
                        "whp",
                        "--guest",
                        "ubuntu",
                        "--scenario",
                        scenario,
                    ]
                )
                with (
                    patch.object(
                        microvm_tests,
                        "validate_openvmm_test_backend",
                    ),
                    patch.object(
                        microvm_tests,
                        "require_file",
                        side_effect=require,
                    ),
                    self.assertRaisesRegex(
                        common.ScriptError,
                        "Ubuntu guest does not support",
                    ),
                ):
                    microvm_tests.run(args)

    def test_runner_excludes_sandbox_scenarios_without_sandbox_control(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "kvm",
                    "--guest",
                    "azurelinux",
                    "--output-dir",
                    temporary,
                ]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(
                    microvm_tests,
                    "MICROVM_TEST_SCENARIOS",
                    ("sandbox-blocks", "guest-boot"),
                ),
                patch.object(
                    microvm_tests,
                    "require_file",
                    side_effect=require,
                ),
                patch.object(microvm_tests, "run_guest_boot") as guest_boot,
                patch.object(microvm_tests, "run_sandbox_blocks") as sandbox_blocks,
            ):
                self.assertEqual(microvm_tests.run(args), 0)

        guest_boot.assert_called_once()
        sandbox_blocks.assert_not_called()

    def test_runner_rejects_sandbox_scenarios_without_sandbox_control(self):
        def require(path: Path, _description: str) -> Path:
            return path

        args = nvx.parse_args(
            [
                "test-microvm",
                "--backend",
                "kvm",
                "--guest",
                "azurelinux",
                "--scenario",
                "sandbox-blocks",
            ]
        )
        with (
            patch.object(microvm_tests, "validate_openvmm_test_backend"),
            patch.object(microvm_tests, "require_file", side_effect=require),
            self.assertRaisesRegex(
                common.ScriptError,
                "Azure Linux guest does not support",
            ),
        ):
            microvm_tests.run(args)

    def test_debug_kernel_runs_the_same_host_restore_scenarios_on_vmlinux_debug(
        self,
    ):
        def require(path: Path, _description: str) -> Path:
            return path

        dispatch = {
            "smp": "run_smp",
            "smp-snapshot": "run_smp_snapshot",
            "restore-processors": "run_restore_processors",
            "restore-downtime": "run_restore_downtime",
        }
        self.assertEqual(tuple(dispatch), microvm_tests.DEBUG_KERNEL_SCENARIOS)
        with tempfile.TemporaryDirectory() as temporary:
            build = Path(temporary)
            config = build / "vmlinux-debug.config"
            config.write_text(
                "CONFIG_SOFTLOCKUP_DETECTOR=y\nCONFIG_DETECT_HUNG_TASK=y\n",
                encoding="utf-8",
            )
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "kvm",
                    "--debug-kernel",
                    "--processors",
                    "2",
                    "--output-dir",
                    str(build / "logs"),
                ]
            )
            with ExitStack() as stack:
                stack.enter_context(
                    patch.object(microvm_tests, "validate_openvmm_test_backend")
                )
                stack.enter_context(
                    patch.object(microvm_tests, "require_file", side_effect=require)
                )
                stack.enter_context(
                    patch.object(
                        microvm_tests,
                        "artifact_path",
                        side_effect=build.joinpath,
                    )
                )
                runs = {
                    scenario: stack.enter_context(patch.object(microvm_tests, runner))
                    for scenario, runner in dispatch.items()
                }
                self.assertEqual(microvm_tests.run(args), 0)
                for scenario, run in runs.items():
                    with self.subTest(scenario=scenario):
                        run.assert_called()
                        self.assertEqual(run.call_args.args[1], build / "vmlinux-debug")
                header = _read_report(build / "logs" / microvm_durations.REPORT_NAME)[0]
                self.assertEqual(
                    (header["kernel"], header["scenarios"]),
                    ("debug", list(microvm_tests.DEBUG_KERNEL_SCENARIOS)),
                )
                config.write_text("CONFIG_DETECT_HUNG_TASK=y\n", encoding="utf-8")
                with self.assertRaisesRegex(
                    common.ScriptError, "lacks CONFIG_SOFTLOCKUP_DETECTOR=y"
                ):
                    microvm_tests.run(args)

    def test_runner_passes_processor_counts_to_the_restore_scenarios(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            output_dir = Path(temporary)
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "whp",
                    "--scenario",
                    "smp-snapshot",
                    "--scenario",
                    "restore-processors",
                    "--scenario",
                    "platform-restore-processors",
                    "--scenario",
                    "time-abi-conformance",
                    "--processors",
                    "2",
                    "4",
                    "--output-dir",
                    str(output_dir),
                ]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_smp_snapshot") as smp_snapshot,
                patch.object(microvm_tests, "run_restore_processors") as processors,
                patch.object(
                    microvm_tests, "run_platform_restore_processors"
                ) as platform_processors,
                patch.object(microvm_tests, "run_time_abi_conformance") as conformance,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
        for run in (smp_snapshot, processors, platform_processors):
            run.assert_called_once()
            self.assertEqual(run.call_args.args[4], [2, 4])
            self.assertEqual(run.call_args.kwargs["output_dir"], output_dir)
        # The exhaustive check runs once, on the most CPUs requested.
        conformance.assert_called_once()
        self.assertEqual(conformance.call_args.args[4], 4)
        with self.assertRaises(SystemExit), patch("sys.stderr"):
            nvx.parse_args(
                ["test-microvm", "--backend", "kvm", "--scenario", "restore-tsc-sync"]
            )

    def test_runner_dispatches_console_exit_for_each_requested_cpu_count(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = argparse.Namespace(
                backend="kvm",
                guest="alpine",
                scenario=["console-exit", "console-exit"],
                processors=[1, 2, 2, 4, 8],
                memory_mib=128,
                timeout=40.0,
                output_dir=Path(temporary),
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_console_exit") as run,
            ):
                self.assertEqual(microvm_tests.run(args), 0)
        self.assertEqual([call.args[4] for call in run.call_args_list], [1, 2, 4, 8])

    def test_runner_flushes_each_progress_line_before_its_scenario(self):
        # CI timestamps each log line when it leaves the process, so every
        # scenario's progress line must leave stdout's buffer before the
        # scenario starts (#694).
        class FlushRecorder(io.StringIO):
            flushed = ""

            def flush(self) -> None:
                super().flush()
                self.flushed = self.getvalue()

        def require(path: Path, _description: str) -> Path:
            return path

        stdout = FlushRecorder()
        progress: list[str] = []

        def scenario(*_args: object, **_kwargs: object) -> None:
            self.assertEqual(stdout.flushed, stdout.getvalue())
            progress.append(stdout.flushed.splitlines()[-1])

        scenarios = (
            *microvm_tests.MICROVM_TEST_SCENARIOS,
            *microvm_tests.MICROVM_EXPLICIT_SCENARIOS,
        )
        with tempfile.TemporaryDirectory() as temporary, ExitStack() as stack:
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "kvm",
                    *(f"--scenario={scenario}" for scenario in scenarios),
                    "--processors",
                    "1",
                    "2",
                    "--output-dir",
                    temporary,
                ]
            )
            stack.enter_context(
                patch.object(microvm_tests, "validate_openvmm_test_backend")
            )
            stack.enter_context(patch.object(microvm_tests.sys, "platform", "linux"))
            stack.enter_context(
                patch.object(microvm_tests, "validate_snapshot_chain_requirements")
            )
            stack.enter_context(
                patch.object(microvm_tests, "require_file", side_effect=require)
            )
            for name in _scenario_runners():
                stack.enter_context(
                    patch.object(microvm_tests, name, side_effect=scenario)
                )
            stack.enter_context(redirect_stdout(stdout))
            self.assertEqual(microvm_tests.run(args), 0)

        # console-exit, smp, and smp-lapic run once per processor count.
        self.assertEqual(len(progress), len(scenarios) + 3)
        for line in progress:
            self.assertRegex(line, r"^Running .+ on OpenVMM/kvm$")

    def test_runner_reports_every_scenario_execution(self):
        def require(path: Path, _description: str) -> Path:
            return path

        scenarios = (
            *microvm_tests.MICROVM_TEST_SCENARIOS,
            *microvm_tests.MICROVM_EXPLICIT_SCENARIOS,
        )
        with tempfile.TemporaryDirectory() as temporary, ExitStack() as stack:
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "kvm",
                    *(f"--scenario={scenario}" for scenario in scenarios),
                    "--processors",
                    "2",
                    "1",
                    "2",
                    "--output-dir",
                    temporary,
                ]
            )
            stack.enter_context(
                patch.object(microvm_tests, "validate_openvmm_test_backend")
            )
            stack.enter_context(patch.object(microvm_tests.sys, "platform", "linux"))
            stack.enter_context(
                patch.object(microvm_tests, "validate_snapshot_chain_requirements")
            )
            stack.enter_context(
                patch.object(microvm_tests, "require_file", side_effect=require)
            )
            for name in _scenario_runners():
                stack.enter_context(patch.object(microvm_tests, name))
            stack.enter_context(redirect_stdout(io.StringIO()))
            self.assertEqual(microvm_tests.run(args), 0)
            records = _read_report(Path(temporary) / microvm_durations.REPORT_NAME)

        header, setup, *executions, teardown = records
        self.assertEqual(header["record"], "run")
        self.assertEqual(
            (header["guest"], header["backend"], header["kernel"]),
            ("alpine", "kvm", "default"),
        )
        self.assertEqual(header["processors"], [2, 1])
        self.assertEqual(header["scenarios"], list(scenarios))
        self.assertEqual((setup["record"], setup["outcome"]), ("setup", "passed"))
        self.assertEqual(
            (teardown["record"], teardown["outcome"]), ("teardown", "passed")
        )
        # Each execution names the processor counts that it covers, if any.
        expected: list[tuple[str, list[int] | None]] = []
        for scenario in scenarios:
            if scenario in ("console-exit", "smp", "smp-lapic"):
                expected.extend((scenario, [processors]) for processors in (2, 1))
            elif scenario in (
                "smp-snapshot",
                "restore-processors",
                "platform-restore-processors",
            ):
                expected.append((scenario, [2, 1]))
            elif scenario == "time-abi-conformance":
                expected.append((scenario, [2]))
            else:
                expected.append((scenario, None))
        self.assertCountEqual(
            [(record["scenario"], record["processors"]) for record in executions],
            expected,
        )
        for record in executions:
            self.assertEqual(
                (record["record"], record["guest"], record["backend"]),
                ("scenario", "alpine", "kvm"),
            )
            self.assertEqual(
                (record["kernel"], record["outcome"], record["error"]),
                ("default", "passed", None),
            )
        # The spans follow one another, so they add up to the run's time.
        for record, following in itertools.pairwise(records[1:]):
            started = datetime.fromisoformat(record["started_at"][:-1])
            ended = datetime.fromisoformat(following["started_at"][:-1])
            self.assertAlmostEqual(
                (ended - started).total_seconds(), record["seconds"], delta=0.002
            )

    def test_runner_report_keeps_the_executions_before_a_failure(self):
        def require(path: Path, _description: str) -> Path:
            return path

        with tempfile.TemporaryDirectory() as temporary:
            args = nvx.parse_args(
                [
                    "test-microvm",
                    "--backend",
                    "mshv",
                    "--scenario",
                    "virtio-net",
                    "--scenario",
                    "lifecycle",
                    "--output-dir",
                    temporary,
                ]
            )
            with (
                patch.object(microvm_tests, "validate_openvmm_test_backend"),
                patch.object(microvm_tests, "require_file", side_effect=require),
                patch.object(microvm_tests, "run_lifecycle"),
                patch.object(
                    microvm_tests,
                    "run_virtio_net",
                    side_effect=RuntimeError("no virtio-net marker"),
                ),
                redirect_stdout(io.StringIO()),
                self.assertRaisesRegex(RuntimeError, "no virtio-net marker"),
            ):
                microvm_tests.run(args)
            records = _read_report(Path(temporary) / microvm_durations.REPORT_NAME)

        error = "RuntimeError: no virtio-net marker"
        self.assertEqual(
            [
                (record["record"], record.get("scenario"), record.get("outcome"))
                for record in records
            ],
            [
                ("run", None, None),
                ("setup", None, "passed"),
                ("scenario", "lifecycle", "passed"),
                ("scenario", "virtio-net", "failed"),
                ("teardown", None, "failed"),
            ],
        )
        self.assertEqual(
            [record.get("error") for record in records],
            [None, None, None, error, error],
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


class TimeHostCorrectionTests(unittest.TestCase):
    """The time-host-correction scenario and its guest report."""

    # Host UTC of the first sample, and the declared TSC rate; the samples are
    # 5 s of the guest TSC apart.
    UTC_NS = 1_790_841_600_000_000_000
    TSC_HZ = 2_000_000_000

    def report(
        self,
        *,
        frequency_ppb: int = 199_500,
        correction_ppb: int = 200_000,
        limited: int = 0,
        samples: Sequence[tuple[int, int]] = ((1_000, 13_107_200), (1_500, 13_107_200)),
        host_ppm: float | Sequence[float] = 200.0,
        flags: str = "0x08",
        tsc_hz: int | None = None,
        disruptions: Sequence[int] | None = None,
        epsilons: Sequence[int] | None = None,
        max_errors: Sequence[int | str] | None = None,
        host_status: str = "synchronized",
        held_test_hooks: int | None = None,
        failures: Collection[int] = (),
        state_windows: Sequence[
            tuple[
                dict[str, str | int],
                dict[str, str | int],
                dict[str, str | int],
            ]
        ]
        | None = None,
    ) -> str:
        """Return the console output of a guest report whose state holds
        ``frequency_ppb`` for the host's ``correction_ppb``, from a sample that
        carried the test-hook flag if ``held_test_hooks`` is 1, by default when
        the report's samples carry it, and whose samples, 5 s of the guest TSC
        apart, read ``(theta_ns, correction)`` each, with the uncertainties
        ``epsilons``, 700 ns by default, and the maximum errors ``max_errors``
        of host UTC, unknown by default, while host UTC, whose status is
        ``host_status``, runs ``host_ppm`` against the TSC, or in each window
        at the rate that a sequence gives. The samples whose indices
        ``failures`` holds failed to pair, as ``nvx-time sample`` then reports
        them."""
        tsc_hz = self.TSC_HZ if tsc_hz is None else tsc_hz
        if held_test_hooks is None:
            held_test_hooks = int(
                int(flags, 16) & microvm_tests.TIME_SAMPLE_TEST_HOOKS != 0
            )
        state: dict[str, str | int] = {
            "version": 1,
            "generation": 0,
            "tsc_hz": tsc_hz,
            "frequency_ppb": frequency_ppb,
            "frequency_limited": limited,
            "host_status": host_status,
            "host_correction_ppb": correction_ppb,
            "host_correction_bound_ppb": 2,
            "host_test_hooks": held_test_hooks,
            "discontinuities": 0,
            "last_step_realtime_ns": 0,
            "samples": 17,
        }
        disruptions = disruptions or (0,) * len(samples)
        epsilons = epsilons or (700,) * len(samples)
        max_errors = max_errors or ("unknown",) * len(samples)
        windows = max(1, (len(samples) + 1) // 2)
        rates = (
            (host_ppm,) * windows if isinstance(host_ppm, (int, float)) else host_ppm
        )
        sample_lines: list[str] = []
        for index, ((theta, correction), disruption, epsilon, max_error) in enumerate(
            zip(samples, disruptions, epsilons, max_errors, strict=True)
        ):
            # Host UTC runs at the rate of the window that each 5 s ends in.
            utc = self.UTC_NS + round(
                sum(5e9 * (1 + rates[step // 2] / 1e6) for step in range(1, index + 1))
            )
            tsc = 1_000_000 + index * 5 * tsc_hz
            line = (
                f"{microvm_tests.TIME_HOST_CORRECTION_SAMPLE_PREFIX}index={index + 1} "
                f"flags={flags} generation=0 status={host_status} "
                f"utc_ns={utc} tsc={tsc} pairing_ns=640 "
                f"disruption={disruption} correction={correction} correction_bound=66 "
                f"max_error_us={max_error} before={tsc - 100} after={tsc + 100} "
                f"realtime_ns={utc - theta}"
            )
            if index not in failures:
                line += (
                    f" theta_ns={theta} epsilon_ns={epsilon} "
                    f"frequency=13103527 frequency_limited={limited}"
                )
            sample_lines.append(line)
        if state_windows is None:
            state_windows = tuple(({}, {}, {}) for _ in range(windows))
        if len(state_windows) != windows:
            raise ValueError(
                f"{len(state_windows)} state windows for {windows} windows"
            )

        def format_state(values: dict[str, str | int]) -> str:
            return " ".join(f"{name}={value}" for name, value in values.items())

        lines: list[str] = []
        for window, (initial_changes, before_changes, after_changes) in enumerate(
            state_windows, start=1
        ):
            initial = state.copy()
            initial.update(initial_changes)
            before = state.copy()
            before.update(before_changes)
            after = state.copy()
            after.update(after_changes)
            lines.append(
                f"{microvm_tests.TIME_HOST_CORRECTION_STATE_PREFIX}attempt={window} "
                f"point=initial {format_state(initial)}"
            )
            lines.append(
                f"{microvm_tests.TIME_HOST_CORRECTION_STATE_PREFIX}attempt={window} "
                f"point=before {format_state(before)}"
            )
            lines.extend(sample_lines[2 * (window - 1) : 2 * window])
            lines.append(
                f"{microvm_tests.TIME_HOST_CORRECTION_STATE_PREFIX}attempt={window} "
                f"point=after {format_state(after)}"
            )
        return "\r\n".join(lines) + "\r\n"

    def check(self, output: str, *, limit: bool = False) -> str:
        return microvm_tests.check_time_host_correction(
            output, context="phase", limit=limit
        )

    def slewed_cold_boot(self, *, retried: bool) -> str:
        """Return the report of #1229's cold boot on azure-mshv-1, in CI run
        41414381235 of #1199: its +244 ppm hook published +200.304 and +199.891
        ppm at samples 5 s apart, between which chronyd updated host UTC, as
        their maximum errors of 3583 and 2699 us show, and slewed it, so that
        host UTC ran at +82.554 ppm against the TSC. ``retried`` adds the next
        window, in which host UTC runs at the published +200.304 ppm."""
        slewed = ((-3_114, 13_127_107), (-594_195, 13_100_028))
        stable = ((-594_195, 13_127_107),) * 2
        return self.report(
            frequency_ppb=200_061,
            correction_ppb=200_304,
            tsc_hz=2_299_998_559,
            samples=(*slewed, *stable) if retried else slewed,
            epsilons=(13_894, 13_808) * (2 if retried else 1),
            max_errors=(3_583, 2_699, 5_199, 7_699) if retried else (3_583, 2_699),
            host_ppm=(82.554, 200.304) if retried else 82.554,
        )

    def run_script(self, report: str) -> str:
        """Run the guest's report in the host's POSIX shell, where the time
        state is ``report``'s first and ``nvx-time sample`` prints ``report``'s
        samples in turn, after one that the script discards, and return what
        it prints."""
        shell = _posix_shell()
        if shell is None:
            self.skipTest("POSIX shell is unavailable")
        state_prefix = microvm_tests.TIME_HOST_CORRECTION_STATE_PREFIX
        sample_prefix = microvm_tests.TIME_HOST_CORRECTION_SAMPLE_PREFIX
        lines = report.splitlines()
        state = next(line for line in lines if line.startswith(state_prefix))
        # Each sample as nvx-time prints it, without the report's index.
        samples = [
            line.removeprefix(sample_prefix).split(" ", 1)[1]
            for line in lines
            if line.startswith(sample_prefix)
        ]
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            files = {
                "state": "".join(
                    f"{field}\n"
                    for field in state.removeprefix(state_prefix).split()[2:]
                ),
                "samples": "".join(f"{sample}\n" for sample in (samples[0], *samples)),
                "taken": "0\n",
            }
            for name, text in files.items():
                (directory / name).write_text(text, encoding="utf-8", newline="\n")
            paths = {name: shlex.quote((directory / name).as_posix()) for name in files}
            script = directory / "report.sh"
            script.write_text(
                "sleep() { :; }\n"
                "nvx_exit() { :; }\n"
                "nvx_time() {\n"
                '    if [ "$1" = sample ]; then\n'
                f"        taken=$(($(cat {paths['taken']}) + 1))\n"
                f'        echo "$taken" >{paths["taken"]}\n'
                f'        sed -n "${{taken}}p" {paths["samples"]}\n'
                "    fi\n"
                "}\n"
                + microvm_tests.time_host_correction_script()
                .replace("/run/nvx/time/state", paths["state"])
                .replace("nvx-time ", "nvx_time ")
                .replace("nvx-exit ", "nvx_exit "),
                encoding="utf-8",
                newline="\n",
            )
            result = subprocess.run(
                [shell, script.as_posix()],
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def test_a_guest_that_holds_the_published_correction_passes(self):
        # The guest's clock lost 500 ns on host UTC in 5 s, so it ran at
        # 199.9 ppm against its TSC, within 1 ppm and the 120 ns of its two
        # realtime pairings.
        summary = self.check(self.report())
        self.assertEqual(
            summary,
            "phase: host_correction_ppb=200000 frequency_ppb=199500 "
            "guest_ppm=+199.900 host_ppm=+200.000 published_ppm=+200.000 in 5.0 s",
        )
        script = microvm_tests.time_host_correction_script()
        self.assertNotIn("@", script)
        self.assertIn("sleep 5\n", script)
        self.assertIn(
            "sleep 0\n", microvm_tests.time_host_correction_script(spacing_seconds=0)
        )
        self.assertIn('while [ "$attempt" -le 3 ]', script)
        self.assertNotIn("/sbin/adjtimex", script)
        self.assertLess(script.index("initial_state="), script.index("clear-phase"))
        self.assertLess(script.index("clear-phase"), script.index("sleep 2"))
        self.assertLess(script.index("sleep 2"), script.index("before_state="))
        self.assertIn(
            "sleep 0\n", microvm_tests.time_host_correction_script(settle_seconds=0)
        )
        self.assertIn("last_step_realtime_ns samples", script)
        self.assertIn("first_disruption=", script)
        # The script retries a window whose samples the discipline would reject.
        self.assertIn('[ "$epsilon" -le 100000 ]', script)
        self.assertIn('within_bound "$first" && within_bound "$second"', script)
        # A discarded sample precedes the report's samples.
        self.assertLess(
            script.index("nvx-time sample >/dev/null 2>&1 || true\n"),
            script.index("first=$(nvx-time sample 2>&1)"),
        )

    def test_a_sub_ghz_tsc_gets_its_full_khz_rounding_allowance(self):
        # The ABI admits 500 MHz. At 500,000,999 Hz, a +200 ppm host
        # correction becomes +198,002 ppb after Linux rounds the TSC rate down
        # to the kHz: 1,998 ppb away, which the old 1,001 ppb allowance rejected.
        tsc_hz = 500_000_999
        report = self.report(
            frequency_ppb=198_002,
            correction_ppb=200_000,
            tsc_hz=tsc_hz,
        )
        self.assertIn("frequency_ppb=198002", self.check(report))
        self.assertGreaterEqual(
            microvm_tests.time_host_correction_frequency_allowance_ppb(tsc_hz, 200_000),
            1_998,
        )

    def test_a_guest_that_does_not_run_at_the_published_rate_fails(self):
        with self.assertRaisesRegex(
            RuntimeError,
            "holds a frequency correction of 0 ppb, not the host's correction of "
            "200000 ppb",
        ):
            self.check(self.report(frequency_ppb=0))
        # A guest whose clock doesn't run at the frequency correction that it
        # holds drifts from host UTC by the hook's rate: 200 ppm over 5 s is
        # 1 ms.
        with self.assertRaisesRegex(
            RuntimeError,
            r"the guest's clock ran at -0\.200 ppm against its TSC in 5\.0 s, not at "
            r"the host's correction of \+200\.000 ppm that it holds, within 1\.024 ppm",
        ):
            self.check(self.report(samples=((0, 13_107_200), (1_001_000, 13_107_200))))
        # The limit is 1 ppm plus the uncertainty of the two realtime pairings,
        # 0.024 ppm, so a guest that ran 1.2 ppm off fails.
        with self.assertRaisesRegex(RuntimeError, r"ran at \+198\.800 ppm"):
            self.check(self.report(samples=((0, 13_107_200), (6_000, 13_107_200))))

    def test_host_utc_must_run_at_its_published_correction(self):
        # A hook that skewed the correction but not host UTC leaves the guest,
        # which holds the correction, 1 ms behind host UTC in 5 s.
        with self.assertRaisesRegex(
            RuntimeError,
            r"host UTC ran at \+0\.000 ppm against the guest TSC in 5\.0 s, not at its "
            r"published correction of \+200\.000 ppm, within 75\.256 ppm",
        ):
            self.check(
                self.report(
                    samples=((0, 13_107_200), (-1_000_000, 13_107_200)), host_ppm=0.0
                )
            )
        # The time service may slew host UTC between the samples, as the guest's
        # discipline absorbs.
        slewed = self.report(
            samples=((0, 13_107_200), (-350_000, 13_107_200)), host_ppm=130.0
        )
        self.assertIn("host_ppm=+130.000 published_ppm=+200.000", self.check(slewed))

    def test_a_host_utc_disruption_retries_the_measurement_window(self):
        correction = 13_107_200
        samples = ((1_000, correction),) * 4
        retried = self.report(
            samples=samples,
            disruptions=(0, 1, 1, 1),
        )
        self.assertIn(
            "guest_ppm=+200.000 host_ppm=+200.000",
            self.check(retried),
        )
        with self.assertRaisesRegex(
            RuntimeError,
            "no measurement window was stable and conclusive: "
            "window 1: host UTC's disruption counter changed; window 2: host "
            "UTC's disruption counter changed; window 3: host UTC's disruption "
            "counter changed",
        ):
            self.check(
                self.report(
                    samples=((1_000, correction),) * 6,
                    disruptions=(0, 1, 1, 2, 2, 3),
                )
            )

    def test_a_slew_after_a_time_service_update_retries_the_measurement_window(
        self,
    ):
        # While a time service synchronizes host UTC, Linux grows its maximum
        # error by 500 us a second, and the service sets it at each update:
        # samples 5 s apart must show 2,500 us of growth, or the service updated
        # host UTC between them, as chronyd does every 8 s on NVX's Linux
        # runners. A window whose host UTC ran at its correction counts anyway.
        correction = 13_107_200
        updated, steady = (1_152, 3_651), (1_152, 3_652)
        self.assertIn(
            "host_ppm=+200.000",
            self.check(self.report(max_errors=updated)),
        )
        # The update may begin a slew that neither sample shows: here host UTC
        # ran at +100 ppm, not at its published +200 ppm, so the window is
        # retried, and the next one counts.
        slewed = ((0, correction), (-500_000, correction))
        update = (
            "the host's time service updated host UTC between the samples: its "
            "maximum error went from 1152 to 3651 us in 5 whole seconds, not to at "
            r"least 3652 us, and host UTC ran at \+100\.000 ppm against the guest TSC "
            r"in 5\.0 s, not at its published correction of \+200\.000 ppm, within "
            r"75\.256 ppm"
        )
        with self.assertRaisesRegex(
            RuntimeError,
            f"no measurement window was stable and conclusive: window 1: {update}$",
        ):
            self.check(self.report(samples=slewed, max_errors=updated, host_ppm=100.0))
        retried = self.report(
            samples=(*slewed, (-500_000, correction), (-500_000, correction)),
            max_errors=(*updated, *steady),
            host_ppm=(100.0, 200.0),
        )
        self.assertIn("guest_ppm=+200.000 host_ppm=+200.000", self.check(retried))
        # A hook that skewed host UTC alone fails every window, with or without
        # an update.
        with self.assertRaisesRegex(
            RuntimeError, f"window 1: {update}; window 2: {update}; window 3: {update}$"
        ):
            self.check(
                self.report(samples=slewed * 3, max_errors=updated * 3, host_ppm=100.0)
            )
        # Without an update, which Windows, reporting no maximum error, and a
        # free-running host never show, nothing explains it.
        for max_errors, host_status in (
            (steady, "synchronized"),
            (("unknown", "unknown"), "synchronized"),
            ((16_000_000, 16_000_000), "free-running"),
        ):
            with (
                self.subTest(max_errors=max_errors, host_status=host_status),
                self.assertRaisesRegex(
                    RuntimeError, r"^phase: host UTC ran at \+100\.000 ppm"
                ),
            ):
                self.check(
                    self.report(
                        samples=slewed,
                        max_errors=max_errors,
                        host_status=host_status,
                        host_ppm=100.0,
                    )
                )

    def test_the_slewed_cold_boot_of_1229_retries_its_window(self):
        # The slew began and ended between the samples, so neither sample's
        # correction shows it, but the update of host UTC that began it shows
        # in their maximum errors: the window is retried rather than failing
        # the host-rate check, which allowed 78.678 ppm in CI.
        with self.assertRaisesRegex(
            RuntimeError,
            "no measurement window was stable and conclusive: window 1: the host's "
            "time service updated host UTC between the samples: its maximum error "
            "went from 3583 to 2699 us in 5 whole seconds, not to at least 6083 us, "
            r"and host UTC ran at \+82\.554 ppm against the guest TSC in 5\.0 s, not "
            r"at its published correction of \+200\.097 ppm, within 75\.\d{3} ppm$",
        ):
            self.check(self.slewed_cold_boot(retried=False))
        self.assertIn(
            "host_correction_ppb=200304 frequency_ppb=200061",
            self.check(self.slewed_cold_boot(retried=True)),
        )

    def test_the_guest_script_retries_a_window_that_the_time_service_updated(self):
        # The guest's script takes another window after an update, which the
        # checker discards when host UTC ran off its correction: after the
        # samples of #1229's slewed cold boot, the next window.
        output = self.run_script(self.slewed_cold_boot(retried=True))
        self.assertEqual(output.count(" point=initial "), 2)
        self.assertIn("host_correction_ppb=200304", self.check(output))
        # The script can't tell whether host UTC ran at its correction after an
        # update, so it takes another window even when it did, and the checker
        # uses the first.
        updated = self.report(
            samples=((1_000, 13_107_200),) * 4, max_errors=(1_152, 3_651, 1_152, 3_652)
        )
        output = self.run_script(updated)
        self.assertEqual(output.count(" point=initial "), 2)
        self.assertIn("host_ppm=+200.000", self.check(output))
        # Samples whose maximum error grew by 500 us a second end the report.
        output = self.run_script(self.report(max_errors=(1_152, 3_652)))
        self.assertEqual(output.count(" point=initial "), 1)
        self.assertIn("host_ppm=+200.000", self.check(output))

    def test_an_uncertain_sample_retries_the_measurement_window(self):
        bound = microvm_tests.TIME_HOST_CORRECTION_SAMPLE_BOUND_NS
        self.assertEqual(bound, 100_000)
        correction = 13_107_200
        # A guest that holds +200 ppm but whose clock runs at 0 ppm against its
        # TSC falls 1 ms behind host UTC in 5 s. Two samples uncertain by
        # 1,001,640 ns each would allow 401.4 ppm, so the window is retried
        # rather than passed.
        ignored = ((0, correction), (1_000_000, correction))
        with self.assertRaisesRegex(
            RuntimeError,
            "no measurement window was stable and conclusive: window 1: a "
            "sample's uncertainty of 1001640 ns exceeds the 100000 ns bound",
        ):
            self.check(self.report(samples=ignored, epsilons=(700, 1_001_640)))
        # The next window's samples lie within the bound, which then checks the
        # guest's rate.
        with self.assertRaisesRegex(
            RuntimeError,
            r"the guest's clock ran at \+0\.000 ppm against its TSC in 5\.0 s, not "
            r"at the host's correction of \+200\.000 ppm that it holds, within "
            r"1\.024 ppm",
        ):
            self.check(
                self.report(
                    samples=(*ignored, *ignored),
                    epsilons=(1_001_640, 700, 700, 700),
                )
            )
        retried = self.report(
            samples=((1_000, correction),) * 4,
            epsilons=(bound + 1, 700, 700, bound),
        )
        self.assertIn("guest_ppm=+200.000 host_ppm=+200.000", self.check(retried))
        # Every window's reason names what made it unusable.
        unchanged: dict[str, str | int] = {}
        polled: dict[str, str | int] = {"samples": 18}
        with self.assertRaisesRegex(
            RuntimeError,
            "window 1: host UTC's disruption counter changed; window 2: a sample's "
            "uncertainty of 100001 ns exceeds the 100000 ns bound; window 3: the "
            "discipline changed",
        ):
            self.check(
                self.report(
                    samples=((1_000, correction),) * 6,
                    disruptions=(0, 1, 1, 1, 1, 1),
                    epsilons=(700, 700, 700, bound + 1, 700, 700),
                    state_windows=(
                        (unchanged, unchanged, unchanged),
                        (unchanged, unchanged, unchanged),
                        (unchanged, unchanged, polled),
                    ),
                )
            )

    def test_a_failed_pairing_retries_the_measurement_window(self):
        correction = 13_107_200
        # nvx-time sample reports a sample that its TSC bracket rejects without
        # theta_ns or epsilon_ns, and the guest script retries that window, so
        # the checker takes the next one.
        for failures in ((0,), (1,)):
            with self.subTest(failures=failures):
                retried = self.report(
                    samples=((1_000, correction),) * 4, failures=failures
                )
                self.assertIn(
                    "guest_ppm=+200.000 host_ppm=+200.000", self.check(retried)
                )
        with self.assertRaisesRegex(
            RuntimeError,
            "no measurement window was stable and conclusive: window 1: nvx-time "
            "sample failed: index=1 flags=0x08 generation=0 .* realtime_ns=[0-9]+; "
            "window 2: nvx-time sample failed: index=4 ",
        ):
            self.check(self.report(samples=((1_000, correction),) * 4, failures=(0, 3)))
        # The limited phase takes one sample, which the script does not retry.
        with self.assertRaisesRegex(
            RuntimeError, "phase: nvx-time sample failed: index=1 "
        ):
            self.check(
                self.report(
                    frequency_ppb=500_000,
                    correction_ppb=900_000,
                    limited=1,
                    samples=((0, 58_982_400),),
                    failures=(0,),
                ),
                limit=True,
            )

    def test_an_allowance_beyond_half_the_held_correction_fails(self):
        # Within the bound, two samples 5 s apart allow at most 41 ppm, below
        # half of the smallest hook's 150 ppm. A correction near 0, which only a
        # host near OpenVMM's hook range could leave, can't tell a guest that
        # ignored it from one that applied it.
        correction = round(2 * 65_536)
        with self.assertRaisesRegex(
            RuntimeError,
            r"the allowance of 1\.024 ppm for the guest's clock in 5\.0 s is not "
            r"below 1\.000 ppm, half the host's correction of \+2\.000 ppm that it "
            "holds, so its rate check is inconclusive",
        ):
            self.check(
                self.report(
                    frequency_ppb=1_500,
                    correction_ppb=2_000,
                    samples=((1_000, correction), (1_000, correction)),
                    host_ppm=2.0,
                )
            )

    def test_a_discipline_update_retries_with_fresh_state(self):
        correction = 16_384_000
        unchanged: dict[str, str | int] = {}
        held: dict[str, str | int] = {
            "frequency_ppb": 249_500,
            "host_correction_ppb": 250_000,
        }
        retried = self.report(
            frequency_ppb=199_500,
            correction_ppb=200_000,
            samples=((1_000, correction),) * 4,
            host_ppm=250.0,
            state_windows=((unchanged, unchanged, held), (held, held, held)),
        )
        self.assertIn(
            "host_correction_ppb=250000 frequency_ppb=249500 "
            "guest_ppm=+250.000 host_ppm=+250.000",
            self.check(retried),
        )

    def test_a_phase_only_poll_retries_the_measurement_window(self):
        correction = 13_107_200
        unchanged: dict[str, str | int] = {}
        polled: dict[str, str | int] = {"samples": 18}
        for first_window in (
            # A poll during the measurement changes only its accepted-sample count.
            (unchanged, unchanged, polled),
            # A poll between the initial state and phase cancellation is caught too.
            (unchanged, polled, polled),
        ):
            with self.subTest(first_window=first_window):
                retried = self.report(
                    samples=((1_000, correction),) * 4,
                    state_windows=(first_window, (polled, polled, polled)),
                )
                self.assertIn(
                    "guest_ppm=+200.000 host_ppm=+200.000",
                    self.check(retried),
                )

    def test_a_wandering_host_widens_the_allowance(self):
        # The host's correction moved from 100 to 300 ppm between the samples:
        # host UTC ran at their average, and half the change widens the limit
        # by 100 ppm. The guest holds the first sample's 100 ppm.
        wandering = ((0, 6_553_600), (500_000, 19_660_800))
        self.assertIn(
            "guest_ppm=+100.000 host_ppm=+200.000 published_ppm=+200.000",
            self.check(
                self.report(
                    frequency_ppb=99_500, correction_ppb=100_000, samples=wandering
                )
            ),
        )
        with self.assertRaisesRegex(RuntimeError, r"within 175\.256 ppm"):
            self.check(
                self.report(
                    frequency_ppb=99_500,
                    correction_ppb=100_000,
                    samples=((0, 6_553_600), (1_400_000, 19_660_800)),
                    host_ppm=380.0,
                )
            )

    def test_a_stale_held_correction_fails(self):
        # A repair that kept the guest's old correction, here 0 from a capture
        # that no hook altered, runs the guest at it while the samples publish,
        # and host UTC runs at, -150 ppm: both rate checks pass, but the state
        # shows that no hook altered the sample that the correction came from.
        stale = (
            r"the guest holds the host's correction of 0 ppb from a sample that "
            r"OpenVMM's hook did not alter \(host_test_hooks=0\): its boot step or "
            "restore repair kept a stale correction"
        )
        with self.assertRaisesRegex(RuntimeError, stale):
            self.check(
                self.report(
                    frequency_ppb=0,
                    correction_ppb=0,
                    samples=((0, -9_830_400), (-750_000, -9_830_400)),
                    host_ppm=-150.0,
                    held_test_hooks=0,
                )
            )
        # So does a restore beyond Linux's limit that kept it.
        with self.assertRaisesRegex(RuntimeError, stale):
            self.check(
                self.report(
                    frequency_ppb=0,
                    correction_ppb=0,
                    samples=((0, 58_982_400),),
                    held_test_hooks=0,
                ),
                limit=True,
            )
        # The host's own correction may have moved since the boot step or the
        # repair: here by 60 ppm, which the guest's discipline follows later.
        moved = self.report(
            samples=((0, 17_039_360), (300_000, 17_039_360)), host_ppm=260.0
        )
        self.assertIn("guest_ppm=+200.000 host_ppm=+260.000", self.check(moved))
        # A state that doesn't say where its correction came from is malformed.
        with self.assertRaisesRegex(
            RuntimeError, r"malformed guest report: KeyError\('host_test_hooks'\)"
        ):
            self.check(self.report().replace(" host_test_hooks=1", ""))

    def test_the_slewed_restore_of_1229_holds_a_fresh_correction(self):
        # #1229's restore on azure-kvm-1, in CI run 41552686892 of #1189's merge
        # group: chronyd was slewing host UTC at the repair, whose sample
        # published +29.715 ppm, the +151 ppm hook on the host's own -121.267
        # ppm. The slew had ended by the first sample, 2.1 s later, which
        # published +147.729 ppm, 118 ppm away, as did the second. The guest
        # held the correction of the repair's sample, which the hook altered,
        # and its clock ran at it.
        report = self.report(
            frequency_ppb=29_715,
            correction_ppb=29_715,
            tsc_hz=2_793_439_000,
            samples=((141_060, 9_681_567), (732_482, 9_681_567)),
            epsilons=(5_241, 5_225),
            max_errors=(1_152, 3_652),
            host_ppm=147.729,
        )
        self.assertIn(
            "host_correction_ppb=29715 frequency_ppb=29715", self.check(report)
        )

    def test_the_limit_holds_and_is_reported(self):
        limit = self.report(
            frequency_ppb=500_000,
            correction_ppb=900_000,
            limited=1,
            samples=((0, 58_982_400),),
        )
        self.assertEqual(
            self.check(limit, limit=True),
            "phase: host_correction_ppb=900000 frequency_ppb=500000 frequency_limited=1",
        )
        for frequency_ppb, limited in ((500_000, 0), (499_000, 1)):
            with (
                self.subTest(frequency_ppb=frequency_ppb, limited=limited),
                self.assertRaisesRegex(RuntimeError, "exceeds its limit"),
            ):
                self.check(
                    self.report(
                        frequency_ppb=frequency_ppb,
                        correction_ppb=900_000,
                        limited=limited,
                        samples=((0, 58_982_400),),
                    ),
                    limit=True,
                )
        negative = self.report(
            frequency_ppb=-500_000,
            correction_ppb=-650_000,
            limited=1,
            samples=((0, -42_598_400),),
        )
        self.assertIn("frequency_limited=1", self.check(negative, limit=True))
        # The limit phase must exercise the limit: a host correction of
        # -450 ppm and a +900 ppm hook would leave +450 ppm, unclamped.
        unclamped = self.report(
            frequency_ppb=449_500,
            correction_ppb=450_000,
            samples=((0, 29_491_200), (0, 29_491_200)),
            host_ppm=450.0,
        )
        self.assertIn("guest_ppm=+450.000", self.check(unclamped))
        with self.assertRaisesRegex(
            RuntimeError,
            r"Linux's required correction of \+450\.000 ppm is within its limit, "
            "so this phase does not exercise it",
        ):
            self.check(
                self.report(
                    frequency_ppb=449_500,
                    correction_ppb=450_000,
                    samples=((0, 29_491_200),),
                    host_ppm=450.0,
                ),
                limit=True,
            )
        # And the other phases must not reach it, which leaves no rate to check.
        with self.assertRaisesRegex(
            RuntimeError,
            r"reaches its limit \(frequency_limited=1\), so this phase cannot "
            "check the guest's rate",
        ):
            self.check(limit)

    def test_a_report_without_the_hook_or_a_sample_fails(self):
        with self.assertRaisesRegex(RuntimeError, "lack the test-hook flag"):
            self.check(self.report(flags="0x00"))
        with self.assertRaisesRegex(
            RuntimeError, "reported 1 time samples for 1 measurement windows, not 2"
        ):
            self.check(self.report(samples=((0, 13_107_200),)))
        with self.assertRaisesRegex(RuntimeError, "malformed guest report: KeyError"):
            self.check(self.report().replace(f"tsc_hz={self.TSC_HZ} ", ""))
        with self.assertRaisesRegex(RuntimeError, "no time state or sample"):
            self.check("NVX-TIME-HOST-CORRECTION-SAMPLE: index=1 theta_ns=0\n")
        failed = (
            f"{microvm_tests.TIME_HOST_CORRECTION_STATE_PREFIX}frequency_ppb=0\n"
            f"{microvm_tests.TIME_HOST_CORRECTION_SAMPLE_PREFIX}index=1 "
            "nvx-time: portb\n"
        )
        with self.assertRaisesRegex(RuntimeError, "phase: "):
            self.check(failed)

    def test_the_probe_reads_the_hosts_own_correction(self):
        probe = self.phase_report(-12.5, flags="0x00")
        self.assertEqual(
            microvm_tests.time_host_correction_host_ppm(probe, context="probe"), -12.5
        )
        with self.assertRaisesRegex(
            RuntimeError,
            "probe: time sample flags 0x08 carry the test-hook flag, so a hook "
            "altered the host's own correction",
        ):
            microvm_tests.time_host_correction_host_ppm(self.report(), context="probe")
        failed = self.report(flags="0x00", failures=(0, 1))
        with self.assertRaisesRegex(
            RuntimeError,
            "probe: no measurement window was stable and conclusive: window 1: "
            "nvx-time sample failed: index=1 flags=0x00 ",
        ):
            microvm_tests.time_host_correction_host_ppm(failed, context="probe")

    def test_the_hooks_keep_the_ordinary_corrections_within_the_limit(self):
        def hooks(host_ppm: float, tsc_hz: int = self.TSC_HZ) -> tuple[int, int, int]:
            return microvm_tests.time_host_correction_hooks(host_ppm, tsc_hz)

        self.assertEqual(hooks(0.0), (-200, -150, 900))
        self.assertEqual(hooks(-12.4), (212, 162, -900))
        self.assertEqual(hooks(400.0), (-600, -550, 900))
        self.assertEqual(hooks(-400.0), (600, 550, -900))
        # At OpenVMM's +/-10,000 ppm hook limit, use the boundary instead of
        # generating the invalid -10,200 or +10,200 ppm hooks.
        self.assertEqual(hooks(10_000.0), (-10_000, -10_000, 900))
        self.assertEqual(hooks(-10_000.0), (10_000, 10_000, -900))
        for host_ppm in (-499.9, -250.0, -150.0, -0.4, 0.4, 150.0, 250.0, 499.9):
            boot, restore, limit = hooks(host_ppm)
            for hook, size in ((boot, 200), (restore, 150)):
                with self.subTest(host_ppm=host_ppm, hook=hook):
                    # The published correction has the size, to the hook's
                    # rounding, against the host's sign, and the hook is at
                    # least as large.
                    published = microvm_tests.time_host_correction_composed_ppm(
                        host_ppm, hook
                    )
                    self.assertLessEqual(abs(abs(published) - size), 0.5)
                    self.assertLess(published * host_ppm, 0)
                    self.assertGreaterEqual(abs(hook), size)
            with self.subTest(host_ppm=host_ppm, hook=limit):
                # The limit phase's hook has the host's sign, and takes the
                # published correction beyond Linux's limit.
                self.assertGreater(limit * host_ppm, 0)
                self.assertGreater(
                    abs(
                        microvm_tests.time_host_correction_composed_ppm(host_ppm, limit)
                    ),
                    500,
                )
                self.assertLessEqual(
                    abs(limit), microvm_tests.OPENVMM_HOST_RATE_OFFSET_LIMIT_PPM
                )
        # Multiplication makes +10,500 with a -10,000 hook publish +395
        # ppm, so it remains a valid ordinary phase. The negative boundary is
        # asymmetric: -10,400 composed with +10,000 publishes -504 ppm.
        self.assertEqual(hooks(10_500.0), (-10_000, -10_000, 900))
        self.assertAlmostEqual(
            microvm_tests.time_host_correction_composed_ppm(10_500.0, -10_000),
            395.0,
        )
        self.assertEqual(hooks(-10_396.0), (10_000, 10_000, -900))
        # At the ABI's minimum TSC rate, Linux's kHz rounding turns the
        # otherwise valid -499.96 ppm boundary into -501.957 ppm.
        with self.assertRaisesRegex(RuntimeError, "guest -501.957 ppm at 500000999 Hz"):
            hooks(-10_396.0, 500_000_999)
        # The opposite boundary publishes +500.930 ppm but needs only
        # +498.931 ppm from Linux, so both the solver and checker accept it.
        tsc_hz = 500_000_999
        self.assertEqual(hooks(10_607.0, tsc_hz), (-10_000, -10_000, 900))
        published = microvm_tests.time_host_correction_composed_ppm(10_607.0, -10_000)
        required = microvm_tests.time_host_correction_guest_ppm(published, tsc_hz)
        self.assertAlmostEqual(published, 500.93, places=3)
        self.assertAlmostEqual(required, 498.931, places=3)
        correction = round(published * 65_536)
        boundary = self.report(
            frequency_ppb=round(required * 1000),
            correction_ppb=round(published * 1000),
            samples=((1_000, correction), (1_000, correction)),
            host_ppm=published,
            tsc_hz=tsc_hz,
        )
        self.assertIn("frequency_ppb=498931", self.check(boundary))
        for host_ppm in (10_607.0, -10_400.0):
            with (
                self.subTest(host_ppm=host_ppm),
                self.assertRaisesRegex(
                    RuntimeError,
                    "cannot be composed with Linux's rounded TSC rate below its "
                    "500 ppm limit within OpenVMM's",
                ),
            ):
                hooks(host_ppm)

    def test_the_scenario_hooks_its_boot_and_each_restore(self):
        # An unhooked cold boot's sample gives the host's own correction, against
        # whose sign the cold boot and the first restore publish 200 and 150 ppm,
        # within Linux's limit even on a host at 400 ppm, and with whose sign the
        # limit phase's hook extends it past that limit.
        for host_ppm, hooks in (
            (0.0, (-200, -150, 900)),
            (-100.0, (300, 250, -900)),
            (400.0, (-600, -550, 900)),
            (-400.0, (600, 550, -900)),
            (10_000.0, (-10_000, -10_000, 900)),
            (-10_000.0, (10_000, 10_000, -900)),
            (10_500.0, (-10_000, -10_000, 900)),
        ):
            with self.subTest(host_ppm=host_ppm):
                self.run_scenario(host_ppm, hooks)

    def phase_report(self, ppm: float, *, flags: str = "0x08") -> str:
        """Return the report of a guest that holds the published correction of
        ``ppm``, within Linux's limit, and whose clock and host UTC run at it."""
        correction = round(ppm * 65_536)
        return self.report(
            frequency_ppb=round(ppm * 1000) - 500,
            correction_ppb=round(ppm * 1000),
            samples=((1_000, correction), (1_000, correction)),
            host_ppm=ppm,
            flags=flags,
        )

    def run_scenario(self, host_ppm: float, hooks: tuple[int, int, int]) -> None:
        commands: list[list[str]] = []
        scripts: list[str] = []
        limit_ppm = hooks[2]
        limit_correction = round(
            microvm_tests.time_host_correction_composed_ppm(host_ppm, limit_ppm)
            * 65_536
        )
        held = 500_000 if limit_correction > 0 else -500_000

        def published(command: Sequence[str]) -> float:
            hook = command[command.index("--x-time-abi-test-hook") + 1]
            return microvm_tests.time_host_correction_composed_ppm(
                host_ppm, int(hook.removeprefix("host-rate-offset-ppm="))
            )

        def boot(
            command: Sequence[str], script: str, *_args: object, **_kwargs: object
        ) -> dict[str, str]:
            commands.append(list(command))
            scripts.append(script)
            if "--x-time-abi-test-hook" not in command:
                return {"output": self.phase_report(host_ppm, flags="0x00")}
            return {"output": self.phase_report(published(command))}

        def restore(command: Sequence[str], **_kwargs: object) -> bytes:
            commands.append(list(command))
            if f"host-rate-offset-ppm={limit_ppm}" in command:
                return self.report(
                    frequency_ppb=held,
                    correction_ppb=round(limit_correction * 1000 / 65_536),
                    limited=1,
                    samples=((0, limit_correction),),
                ).encode()
            return self.phase_report(published(command)).encode()

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "run_guest_script", side_effect=boot),
            patch.object(microvm_tests, "capture_snapshot") as capture,
            patch.object(microvm_tests, "_measure_restore", side_effect=restore),
            patch.object(microvm_tests, "_check_restore_warp") as warp,
            patch.object(microvm_tests, "_check_restore_status") as status,
            redirect_stdout(io.StringIO()) as stdout,
        ):
            microvm_tests.run_time_host_correction(
                Path("openvmm"),
                Path("vmlinux"),
                Path("initrd"),
                "kvm",
                memory_mib=256,
                timeout=60,
                output_dir=Path(temporary),
            )
        # The probe boots without the hook and takes its samples at once.
        self.assertEqual(len(commands), 4)
        self.assertNotIn("--x-time-abi-test-hook", commands[0])
        self.assertIn("sleep 0\n", scripts[0])
        self.assertIn("sleep 5\n", scripts[1])
        self.assertEqual(
            [
                command[command.index("--x-time-abi-test-hook") + 1]
                for command in commands[1:]
            ],
            [f"host-rate-offset-ppm={hook}" for hook in hooks],
        )
        # The capture runs without the hook, and its guest reports again after
        # every restore, then runs the restore checks.
        captured = capture.call_args.args[0]
        self.assertNotIn("--x-time-abi-test-hook", captured)
        self.assertTrue(
            capture.call_args.kwargs["post_restore_script"].startswith(
                microvm_tests.time_host_correction_script()
            )
        )
        self.assertIn("--restore-snapshot", commands[2])
        self.assertEqual((warp.call_count, status.call_count), (2, 2))
        self.assertIn(
            f"the host's own correction is {host_ppm:+.3f} ppm", stdout.getvalue()
        )
        self.assertIn(f"frequency_ppb={held} frequency_limited=1", stdout.getvalue())


class DurationReportTests(unittest.TestCase):
    # 2027-01-15T08:00:00Z on the wall clock, which the tests' monotonic
    # clock reads as 100.
    EPOCH = 1_800_000_000.0
    GITHUB = {
        "GITHUB_ACTIONS": "true",
        "GITHUB_REPOSITORY": "microsoft/nvx",
        "GITHUB_WORKFLOW": "CI",
        "GITHUB_RUN_ID": "39585909588",
        "GITHUB_RUN_ATTEMPT": "2",
        "GITHUB_JOB": "test",
        "GITHUB_EVENT_NAME": "pull_request",
        "GITHUB_REF": "refs/pull/694/merge",
        "GITHUB_SHA": "919a774c6" + "0" * 31,
        "RUNNER_NAME": "azure-kvm-2",
        "RUNNER_OS": "Linux",
    }

    def _report(
        self, path: Path, readings: list[float]
    ) -> microvm_durations.DurationReport:
        """Open a report on a run that started at 100 on a clock that
        returns `readings`, the first when the report opens."""
        return microvm_durations.DurationReport(
            path,
            backend="kvm",
            guest="alpine",
            kernel="debug",
            processors=[1, 8, 1],
            scenarios=("smp", "lifecycle"),
            clock=iter(readings).__next__,
            wall_clock=lambda: self.EPOCH + readings[0] - 100,
            started=100.0,
        )

    def test_spans_cover_the_run_from_the_process_start_without_gaps(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / microvm_durations.REPORT_NAME
            written: list[int] = []
            with (
                patch.dict(os.environ, self.GITHUB),
                redirect_stdout(io.StringIO()) as stdout,
            ):
                with self._report(path, [101.5, 102, 105.25, 110, 110.5]) as report:
                    # Each record is on disk as soon as its span ends.
                    written.append(len(_read_report(path)))
                    report.start("smp", "Running smp", processors=[8, 8])
                    written.append(len(_read_report(path)))
                    report.start("lifecycle", "Running lifecycle")
                    written.append(len(_read_report(path)))
                    report.finish()
                    written.append(len(_read_report(path)))
            records = _read_report(path)
            raw = path.read_bytes()

        self.assertEqual(written, [1, 2, 3, 4])
        self.assertNotIn(b"\r", raw)
        self.assertEqual(stdout.getvalue(), "Running smp\nRunning lifecycle\n")
        dimensions = {"guest": "alpine", "backend": "kvm", "kernel": "debug"}
        passed = {"outcome": "passed", "error": None}
        self.assertEqual(
            records,
            [
                {
                    "record": "run",
                    "schema": "nvx-microvm-durations",
                    "schema_version": 1,
                    "started_at": "2027-01-15T08:00:00.000Z",
                    **dimensions,
                    "processors": [1, 8],
                    "scenarios": ["smp", "lifecycle"],
                    "github": {
                        "repository": "microsoft/nvx",
                        "workflow": "CI",
                        "run_id": "39585909588",
                        "run_attempt": "2",
                        "job": "test",
                        "event_name": "pull_request",
                        "ref": "refs/pull/694/merge",
                        "sha": self.GITHUB["GITHUB_SHA"],
                        "runner_name": "azure-kvm-2",
                        "runner_os": "Linux",
                    },
                },
                {
                    "record": "setup",
                    "started_at": "2027-01-15T08:00:00.000Z",
                    "seconds": 2.0,
                    **passed,
                },
                {
                    "record": "scenario",
                    "scenario": "smp",
                    **dimensions,
                    "processors": [8],
                    "started_at": "2027-01-15T08:00:02.000Z",
                    "seconds": 3.25,
                    **passed,
                },
                {
                    "record": "scenario",
                    "scenario": "lifecycle",
                    **dimensions,
                    "processors": None,
                    "started_at": "2027-01-15T08:00:05.250Z",
                    "seconds": 4.75,
                    **passed,
                },
                {
                    "record": "teardown",
                    "started_at": "2027-01-15T08:00:10.000Z",
                    "seconds": 0.5,
                    **passed,
                },
            ],
        )
        self.assertEqual(sum(record["seconds"] for record in records[1:]), 10.5)

    def test_a_failure_ends_its_scenario_and_the_run(self):
        for error, outcome, message in (
            (RuntimeError("no marker\nin the log"), "failed", None),
            (TimeoutError(), "failed", "TimeoutError"),
            (RuntimeError("x" * 5000), "failed", "RuntimeError: " + "x" * 986),
            (KeyboardInterrupt(), "interrupted", None),
        ):
            with (
                self.subTest(error=type(error).__name__),
                tempfile.TemporaryDirectory() as temporary,
            ):
                path = Path(temporary) / microvm_durations.REPORT_NAME
                with (
                    redirect_stdout(io.StringIO()),
                    self.assertRaises(type(error)) as raised,
                    self._report(path, [101, 102, 103, 104, 105]) as report,
                ):
                    report.start("smp", "Running smp", processors=[1])
                    report.start("lifecycle", "Running lifecycle")
                    raise error
                records = _read_report(path)
                self.assertIs(raised.exception, error)
                if message is None and outcome == "failed":
                    message = f"RuntimeError: {error}"
                self.assertEqual(
                    [
                        (record["record"], record.get("scenario"), record["seconds"])
                        for record in records[1:]
                    ],
                    [
                        ("setup", None, 2),
                        ("scenario", "smp", 1),
                        ("scenario", "lifecycle", 1),
                        ("teardown", None, 1),
                    ],
                )
                self.assertEqual(
                    [(record["outcome"], record["error"]) for record in records[1:]],
                    [
                        ("passed", None),
                        ("passed", None),
                        (outcome, message),
                        (outcome, message),
                    ],
                )
                self.assertLessEqual(
                    len(records[-1]["error"] or ""),
                    microvm_durations.ERROR_CHARACTERS,
                )

    def test_a_failure_before_the_first_scenario_ends_the_setup(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / microvm_durations.REPORT_NAME
            with (
                self.assertRaisesRegex(ValueError, "no counts"),
                self._report(path, [101, 102, 103]),
            ):
                raise ValueError("no counts")
            records = _read_report(path)
        self.assertEqual(
            [
                (record["record"], record["seconds"], record["outcome"])
                for record in records[1:]
            ],
            [("setup", 2, "failed"), ("teardown", 1, "failed")],
        )

    def test_a_run_without_scenarios_has_only_setup_and_teardown(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / microvm_durations.REPORT_NAME
            with self._report(path, [101, 102, 103]) as report:
                report.finish()
            records = _read_report(path)
        self.assertEqual(
            [
                (record["record"], record["seconds"], record["outcome"])
                for record in records[1:]
            ],
            [("setup", 2, "passed"), ("teardown", 1, "passed")],
        )

    def test_a_report_replaces_the_previous_runs_report(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / microvm_durations.REPORT_NAME
            path.write_text('{"record":"stale"}\n' * 3, encoding="utf-8")
            with self._report(path, [101, 102, 103]) as report:
                report.finish()
            records = _read_report(path)
        self.assertEqual(
            [record["record"] for record in records], ["run", "setup", "teardown"]
        )

    def test_a_report_that_cannot_end_keeps_the_runs_own_error(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary) / "logs"
            directory.mkdir()
            path = directory / microvm_durations.REPORT_NAME
            with (
                redirect_stdout(io.StringIO()),
                patch("sys.stderr", new_callable=io.StringIO) as stderr,
                self.assertRaisesRegex(RuntimeError, "no marker"),
                self._report(path, [101, 102, 103, 104]) as report,
            ):
                report.start("smp", "Running smp")
                shutil.rmtree(directory)
                raise RuntimeError("no marker")
            self.assertIn(f"warning: could not complete {path}: ", stderr.getvalue())
            # Without an error of the run's own, the report's error stands.
            directory.mkdir()
            with (
                self.assertRaises(OSError),
                self._report(path, [101, 102]),
            ):
                shutil.rmtree(directory)

    def test_github_identifies_the_job_only_in_github_actions(self):
        self.assertIsNone(microvm_durations.github_job({}))
        self.assertIsNone(
            microvm_durations.github_job({**self.GITHUB, "GITHUB_ACTIONS": "false"})
        )
        self.assertEqual(
            microvm_durations.github_job(
                {"GITHUB_ACTIONS": "true", "GITHUB_RUN_ID": "39585909588"}
            ),
            {
                name: "39585909588" if name == "run_id" else None
                for name, _ in common.GITHUB_VARIABLES
            },
        )

    def test_proc_start_follows_any_command_name(self):
        # The command name may hold spaces and parentheses; starttime is the
        # 22nd field.
        fields = ["S", *map(str, range(4, 22)), "4321", *["0"] * 30]
        stat = "1234 (nvx) (python 3) " + " ".join(fields) + "\n"
        self.assertEqual(microvm_durations.proc_start_seconds(stat, 100), 43.21)

    @unittest.skipUnless(sys.platform in ("linux", "win32"), "needs Linux or Windows")
    def test_process_age_counts_from_the_process_start(self):
        loaded = time.monotonic() - _LOADED
        age = microvm_durations.process_age_seconds()
        assert age is not None
        # The process started before it loaded the tests, and not long ago.
        self.assertGreaterEqual(age, loaded)
        self.assertLess(age, 24 * 3600)


def _write_durations(
    path: Path,
    backend: str,
    executions: list[tuple[str, float, str]],
    *,
    guest: str = "alpine",
    kernel: str = "default",
    processors: list[int] | None = None,
    run: str | None = "39792079980-1",
    teardown: bool = True,
) -> Path:
    """Write a scenario duration report of (scenario, seconds, outcome)
    executions, as test-microvm writes it."""
    run_id, _, attempt = (run or "").partition("-")
    records: list[dict[str, object]] = [
        {
            "record": "run",
            "schema": microvm_durations.SCHEMA,
            "schema_version": microvm_durations.SCHEMA_VERSION,
            "started_at": "2026-10-22T14:10:03.792Z",
            "guest": guest,
            "backend": backend,
            "kernel": kernel,
            "processors": [1, 2, 4, 8] if processors is None else processors,
            "scenarios": list(dict.fromkeys(name for name, _, _ in executions)),
            "github": (
                None
                if run is None
                else {"run_id": run_id, "run_attempt": attempt, "job": "test"}
            ),
        },
        {"record": "setup", "seconds": 0.25, "outcome": "passed", "error": None},
        *(
            {
                "record": "scenario",
                "scenario": name,
                "guest": guest,
                "backend": backend,
                "kernel": kernel,
                "seconds": seconds,
                "outcome": outcome,
                "error": None,
            }
            for name, seconds, outcome in executions
        ),
    ]
    if teardown:
        records.append(
            {"record": "teardown", "seconds": 0.1, "outcome": "passed", "error": None}
        )
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        "".join(json.dumps(record) + "\n" for record in records), encoding="utf-8"
    )
    return path


class MicrovmShardTests(unittest.TestCase):
    """The checked-in partition of the default suite into the shards that CI
    runs in parallel, the planner that writes it, and test-microvm --shard
    (#696)."""

    def _replace(
        self, backend: str, shards: tuple[tuple[str, ...], ...]
    ) -> microvm_shards.Partition:
        """Return the checked-in partition with other shards of a backend."""
        partition = microvm_shards.load_partition()
        old = partition.backends[backend]
        return microvm_shards.Partition(
            partition.runs,
            {
                **partition.backends,
                backend: microvm_shards.BackendShards(old.seconds, shards),
            },
        )

    def _run_shard(
        self,
        output: Path,
        *options: str,
        partition: microvm_shards.Partition | None = None,
    ) -> list[str]:
        """Run test-microvm with every scenario stubbed, and return the
        scenarios that its report times."""
        args = nvx.parse_args(["test-microvm", *options, "--output-dir", str(output)])

        def require(path: Path, _description: str) -> Path:
            return path

        with ExitStack() as stack:
            stack.enter_context(
                patch.object(microvm_tests, "validate_openvmm_test_backend")
            )
            stack.enter_context(
                patch.object(microvm_tests, "require_file", side_effect=require)
            )
            runners = [
                stack.enter_context(patch.object(microvm_tests, name))
                for name in _scenario_runners()
            ]
            if partition is not None:
                stack.enter_context(
                    patch.object(
                        microvm_tests, "load_partition", return_value=partition
                    )
                )
            stack.enter_context(redirect_stdout(io.StringIO()))
            stack.enter_context(
                patch.object(microvm_tests, "validate_snapshot_chain_requirements")
            )
            self.assertEqual(microvm_tests.run(args), 0)
            self.assertTrue(any(runner.called for runner in runners))
        records = _read_report(output / microvm_durations.REPORT_NAME)
        executed = {
            record["scenario"] for record in records if record["record"] == "scenario"
        }
        self.assertEqual(executed, set(records[0]["scenarios"]))
        return records[0]["scenarios"]

    def test_partition_puts_each_default_scenario_in_one_shard_of_each_backend(
        self,
    ):
        partition = microvm_shards.load_partition()
        suite = microvm_tests.default_suite()
        self.assertEqual(microvm_shards.partition_problems(partition, suite), [])
        self.assertEqual(tuple(partition.backends), microvm_tests.OPENVMM_TEST_BACKENDS)
        self.assertTrue(partition.runs)
        for backend, shards in partition.backends.items():
            with self.subTest(backend=backend):
                self.assertGreaterEqual(len(shards.shards), 2)
                self.assertTrue(all(shards.shards))
                self.assertEqual(
                    sorted(scenario for shard in shards.shards for scenario in shard),
                    sorted(suite),
                )
                self.assertEqual(set(shards.seconds), set(suite))

    def test_partition_is_the_balanced_plan_of_its_durations(self):
        # The file is the planner's output for its own durations: no move or
        # swap shortens a longest shard by MINIMUM_GAIN_TENTHS, and each
        # shard's duration is the sum of its scenarios'.
        partition = microvm_shards.load_partition()
        self.assertEqual(
            microvm_shards.PARTITION_PATH.read_text(encoding="utf-8"),
            microvm_shards.partition_json(partition),
        )
        self.assertEqual(
            microvm_shards.plan_partition(
                partition,
                microvm_tests.default_suite(),
                samples={},
                runs=(),
                estimates={},
                counts={},
            ),
            partition,
        )

    def test_a_default_run_selects_the_default_suite_and_the_public_scenarios(self):
        # CI runs the public sandbox scenarios beside the Ubuntu artifacts that
        # they read, in its guest and sandbox jobs, and the rest of a default
        # run in the shards of the default suite.
        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests.sys, "platform", "linux"),
        ):
            selected = self._run_shard(Path(temporary), "--backend", "kvm")
        self.assertEqual(selected, list(microvm_tests.MICROVM_TEST_SCENARIOS))
        self.assertEqual(
            set(selected) - set(microvm_tests.default_suite()),
            microvm_tests.PUBLIC_SANDBOX_SCENARIOS,
        )
        self.assertIn("managed-exec-config", selected)
        self.assertNotIn("smp-lapic", selected)

    def test_shards_run_each_default_scenario_once_on_each_backend(self):
        partition = microvm_shards.load_partition()
        suite = microvm_tests.default_suite()
        for backend, shards in partition.backends.items():
            ran: list[str] = []
            for index, shard in enumerate(shards.shards, 1):
                spec = f"{index}/{len(shards.shards)}"
                with (
                    self.subTest(backend=backend, shard=spec),
                    tempfile.TemporaryDirectory() as temporary,
                ):
                    selected = self._run_shard(
                        Path(temporary), "--backend", backend, "--shard", spec
                    )
                    # In suite order, as an unsharded run orders them.
                    self.assertEqual(
                        selected, [scenario for scenario in suite if scenario in shard]
                    )
                    ran.extend(selected)
            with self.subTest(backend=backend):
                self.assertEqual(sorted(ran), sorted(suite))

    def test_shard_fails_before_any_scenario_unless_each_is_in_one_shard(self):
        partition = microvm_shards.load_partition()
        first, second, *_ = partition.backends["kvm"].shards
        scenarios = microvm_tests.MICROVM_TEST_SCENARIOS
        cases: list[tuple[str, dict[str, Any], str, str]] = [
            # A new default scenario that no shard runs.
            (
                "new scenario",
                {"scenarios": (*scenarios, "brand-new")},
                "1/2",
                r"kvm: brand-new is in no shard; .*whp: brand-new is in no shard",
            ),
            # A scenario that a change removes but a shard still lists.
            (
                "removed scenario",
                {"scenarios": tuple(s for s in scenarios if s != "lifecycle")},
                "1/2",
                r"kvm: lifecycle is not a default scenario",
            ),
            (
                "scenario in two shards",
                {"partition": self._replace("kvm", (first, (*second, first[0])))},
                "2/2",
                rf"kvm: {first[0]} is in more than one shard: 1, 2",
            ),
            (
                "scenario in no shard",
                {"partition": self._replace("kvm", (first[1:], second))},
                "1/2",
                rf"kvm: {first[0]} is in no shard",
            ),
            (
                "empty shard",
                {"partition": self._replace("kvm", (first, second, ()))},
                "1/3",
                r"kvm shard 3 is empty",
            ),
            # CI runs fewer or more jobs than the backend has shards.
            ("fewer jobs", {}, "1/1", r"splits the kvm suite into 2 shards, but"),
            ("more jobs", {}, "3/3", r"this run is shard 3 of 3"),
        ]

        def require(path: Path, _description: str) -> Path:
            return path

        for name, changes, spec, message in cases:
            with (
                self.subTest(case=name),
                tempfile.TemporaryDirectory() as temporary,
                ExitStack() as stack,
            ):
                if "scenarios" in changes:
                    stack.enter_context(
                        patch.object(
                            microvm_tests,
                            "MICROVM_TEST_SCENARIOS",
                            changes["scenarios"],
                        )
                    )
                if "partition" in changes:
                    stack.enter_context(
                        patch.object(
                            microvm_tests,
                            "load_partition",
                            return_value=changes["partition"],
                        )
                    )
                stack.enter_context(
                    patch.object(microvm_tests, "validate_openvmm_test_backend")
                )
                stack.enter_context(
                    patch.object(microvm_tests, "require_file", side_effect=require)
                )
                runners = [
                    stack.enter_context(patch.object(microvm_tests, runner))
                    for runner in _scenario_runners()
                ]
                args = nvx.parse_args(
                    [
                        "test-microvm",
                        "--backend",
                        "kvm",
                        "--shard",
                        spec,
                        "--output-dir",
                        temporary,
                    ]
                )
                with self.assertRaisesRegex(common.ScriptError, message) as raised:
                    microvm_tests.run(args)
                self.assertFalse(any(runner.called for runner in runners))
                self.assertFalse(
                    (Path(temporary) / microvm_durations.REPORT_NAME).exists()
                )
                if spec != "1/1" and spec != "3/3":
                    self.assertIn("plan-microvm-shards", str(raised.exception))

    def test_shard_takes_only_the_default_alpine_suite(self):
        for options in (
            ("--scenario", "smp"),
            ("--debug-kernel",),
            ("--guest", "ubuntu"),
        ):
            with self.subTest(options=options):
                args = nvx.parse_args(
                    ["test-microvm", "--backend", "kvm", "--shard", "1/2", *options]
                )
                with (
                    patch.object(microvm_tests, "validate_openvmm_test_backend"),
                    patch.object(microvm_tests, "require_file") as require,
                    self.assertRaisesRegex(
                        common.ScriptError, "--shard runs a shard of the default"
                    ),
                ):
                    microvm_tests.run(args)
                require.assert_not_called()
        self.assertEqual(
            nvx.parse_args(
                ["test-microvm", "--backend", "whp", "--shard", "2/2"]
            ).shard,
            (2, 2),
        )
        self.assertIsNone(nvx.parse_args(["test-microvm", "--backend", "whp"]).shard)
        for value in ("0/2", "3/2", "1", "1/0", "a/b", "1/2/3", "", "01/2"):
            with (
                self.subTest(value=value),
                self.assertRaises(SystemExit),
                patch("sys.stderr", new_callable=io.StringIO),
            ):
                nvx.parse_args(["test-microvm", "--backend", "kvm", "--shard", value])

    def test_plan_balances_the_shards_of_the_previous_partition(self):
        seconds = {"a": 10.0, "b": 9.0, "c": 2.0, "d": 1.0}
        # The best change swaps a and c, which ties with swapping b and d.
        self.assertEqual(
            microvm_shards.plan_shards(seconds, 2, [("a", "b"), ("c", "d")]),
            (("b", "c"), ("a", "d")),
        )
        # The order in which durations and shards list scenarios is no input.
        self.assertEqual(
            microvm_shards.plan_shards(
                dict(reversed(seconds.items())), 2, [("b", "a"), ("d", "c")]
            ),
            (("b", "c"), ("a", "d")),
        )

    def test_plan_keeps_shards_that_no_change_shortens_by_a_second(self):
        # Moving c shortens the longest shard by 0.8 s only.
        self.assertEqual(
            microvm_shards.plan_shards(
                {"a": 10.0, "b": 9.0, "c": 0.8}, 2, [("a", "c"), ("b",)]
            ),
            (("a", "c"), ("b",)),
        )
        # By 1 s, it moves; the move comes before the swap of a and b that
        # balances the shards as well.
        self.assertEqual(
            microvm_shards.plan_shards(
                {"a": 10.0, "b": 9.0, "c": 1.2}, 2, [("a", "c"), ("b",)]
            ),
            (("a",), ("b", "c")),
        )

    def test_plan_places_scenarios_without_a_shard_longest_first(self):
        # x is no longer a scenario; c, d, and e have no shard yet.
        self.assertEqual(
            microvm_shards.plan_shards(
                {"a": 5.0, "b": 4.0, "c": 3.0, "d": 3.0, "e": 1.0},
                2,
                [("x", "a"), ("b",)],
            ),
            (("a", "d"), ("b", "c", "e")),
        )
        # A new plan starts from no shards at all.
        self.assertEqual(
            microvm_shards.plan_shards({"a": 5.0, "b": 4.0, "c": 3.0, "d": 2.0}, 2),
            (("a", "d"), ("b", "c")),
        )

    def test_plan_fills_added_shards_and_rejects_more_than_scenarios(self):
        seconds = {"a": 3.0, "b": 3.0, "c": 3.0}
        self.assertEqual(
            microvm_shards.plan_shards(seconds, 3, [("a", "b", "c")]),
            (("c",), ("a",), ("b",)),
        )
        self.assertEqual(
            microvm_shards.plan_shards(seconds, 1, [("a",), ("b",), ("c",)]),
            (("a", "b", "c"),),
        )
        for count in (0, 4):
            with (
                self.subTest(count=count),
                self.assertRaisesRegex(common.ScriptError, "cannot split 3 scenarios"),
            ):
                microvm_shards.plan_shards(seconds, count)

    def test_plan_fills_every_shard_where_no_move_shortens_one_enough(self):
        # No move of a scenario that takes no time, or less than a second,
        # into an empty shard shortens a shard by a second, yet each shard
        # takes one: the longest of the longest shard that has more than one.
        self.assertEqual(
            microvm_shards.plan_shards(
                {"a": 5.0, "b": 0.5, "c": 0.0, "d": 0.3}, 4, [("a", "b", "c", "d")]
            ),
            (("c",), ("a",), ("b",), ("d",)),
        )
        # As many shards as the checked-in partition has scenarios.
        partition = microvm_shards.load_partition()
        suite = microvm_tests.default_suite()
        planned = microvm_shards.plan_partition(
            partition,
            suite,
            samples={},
            runs=(),
            estimates={},
            counts=dict.fromkeys(partition.backends, len(suite)),
        )
        self.assertEqual(microvm_shards.partition_problems(planned, suite), [])
        for backend, shards in planned.backends.items():
            with self.subTest(backend=backend):
                self.assertEqual(
                    [len(shard) for shard in shards.shards], [1] * len(suite)
                )

    def test_reports_give_samples_of_the_default_suite_only(self):
        suite = ("console-exit", "smp", "lifecycle")
        console_exit = [("console-exit", 2.0, "passed")] * 4
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            first = _write_durations(
                root / "1" / microvm_durations.REPORT_NAME,
                "kvm",
                [*console_exit, ("smp", 5.0, "passed"), ("lifecycle", 3.0, "failed")],
                run="1-1",
            )
            _write_durations(
                root / "2" / "shard" / microvm_durations.REPORT_NAME,
                "kvm",
                [
                    ("console-exit", 3.0, "passed"),
                    ("console-exit", 3.0, "passed"),
                    ("console-exit", 3.0, "passed"),
                    ("console-exit", 3.0, "passed"),
                    ("smp", 7.0, "passed"),
                    ("lifecycle", 1.5, "passed"),
                ],
                run="2-1",
            )
            # A console-exit that failed at its second processor count.
            _write_durations(
                root / "3" / microvm_durations.REPORT_NAME,
                "kvm",
                [("console-exit", 2.0, "passed"), ("console-exit", 9.0, "failed")],
                run="3-1",
            )
            # Reports of other runs than the default suite's, and of a run
            # that was killed.
            smp = [("smp", 99.0, "passed")]
            _write_durations(
                root / "debug" / microvm_durations.REPORT_NAME,
                "kvm",
                smp,
                kernel="debug",
            )
            _write_durations(
                root / "ubuntu" / microvm_durations.REPORT_NAME,
                "kvm",
                smp,
                guest="ubuntu",
            )
            _write_durations(
                root / "one-processor" / microvm_durations.REPORT_NAME,
                "kvm",
                smp,
                processors=[1],
            )
            _write_durations(
                root / "killed" / microvm_durations.REPORT_NAME,
                "kvm",
                smp,
                teardown=False,
            )
            _write_durations(
                root / "whp" / microvm_durations.REPORT_NAME,
                "whp",
                [("smp", 9.0, "passed"), ("managed-exec-config", 5.0, "passed")],
                run=None,
            )
            samples, runs = microvm_shards.read_reports(
                # The same report, found twice, counts once.
                [root, first],
                suite=suite,
                processors=(1, 2, 4, 8),
            )
            self.assertEqual(
                {
                    backend: {name: sorted(values) for name, values in found.items()}
                    for backend, found in samples.items()
                },
                {
                    "kvm": {
                        "console-exit": [8.0, 12.0],
                        "smp": [5.0, 7.0],
                        "lifecycle": [1.5],
                    },
                    "whp": {"smp": [9.0]},
                },
            )
            self.assertEqual(runs, {"1-1", "2-1"})

            (root / "other").mkdir()
            (root / "other" / microvm_durations.REPORT_NAME).write_text(
                '{"record":"run","schema":"other","schema_version":1}\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(common.ScriptError, "is not a scenario"):
                microvm_shards.read_reports([root], suite=suite, processors=(1,))
            with self.assertRaisesRegex(common.ScriptError, "neither a report"):
                microvm_shards.read_reports(
                    [root / "missing"], suite=suite, processors=(1,)
                )

    def test_plan_command_writes_and_updates_a_partition(self):
        scenarios = ("console-exit", "smp", "lifecycle", "managed-exec-config")

        def plan(*options: str) -> str:
            args = nvx.parse_args(
                ["plan-microvm-shards", "--partition", str(path), *options]
            )
            with redirect_stdout(io.StringIO()) as stdout:
                self.assertEqual(args.handler(args), 0)
            return stdout.getvalue()

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.object(microvm_tests, "MICROVM_TEST_SCENARIOS", scenarios),
        ):
            root = Path(temporary)
            path = root / "shards.json"
            reports = root / "reports"
            for run, factor in (("7-1", 1.0), ("8-2", 1.5), ("9-1", 2.0)):
                for backend in ("kvm", "mshv", "whp"):
                    _write_durations(
                        reports / run / backend / microvm_durations.REPORT_NAME,
                        backend,
                        [
                            *[("console-exit", 2.0 * factor, "passed")] * 4,
                            ("smp", 6.0 * factor, "passed"),
                            ("lifecycle", 1.0 * factor, "passed"),
                        ],
                        run=run,
                    )
            with self.assertRaisesRegex(
                common.ScriptError, "the partition has no kvm shards"
            ):
                plan("--report", str(reports))
            output = plan(
                "--report",
                str(reports),
                "--shards",
                "kvm=2",
                "--shards",
                "mshv=1",
                "--shards",
                "whp=2",
            )
            self.assertIn("kvm: 2 shards, 22.5 s in all", output)
            text = path.read_text(encoding="utf-8")
            self.assertNotIn("\r", text)
            partition = microvm_shards.load_partition(path)
            self.assertEqual(partition.runs, ("7-1", "8-2", "9-1"))
            for backend, count in (("kvm", 2), ("mshv", 1), ("whp", 2)):
                shards = partition.backends[backend]
                self.assertEqual(
                    dict(shards.seconds),
                    {"console-exit": 12.0, "smp": 9.0, "lifecycle": 1.5},
                )
                self.assertEqual(len(shards.shards), count)
            self.assertEqual(
                partition.backends["kvm"].shards,
                (("console-exit",), ("lifecycle", "smp")),
            )
            self.assertEqual(partition.backends["kvm"].shard_seconds(), (12.0, 10.5))

            # Without reports, the plan keeps the durations, runs, and shards.
            plan()
            self.assertEqual(path.read_text(encoding="utf-8"), text)
            # An estimate replaces a duration on every backend.
            output = plan("--seconds", "smp=20")
            partition = microvm_shards.load_partition(path)
            self.assertEqual(
                {
                    backend: shards.seconds["smp"]
                    for backend, shards in partition.backends.items()
                },
                {"kvm": 20.0, "mshv": 20.0, "whp": 20.0},
            )
            self.assertEqual(
                partition.backends["kvm"].shards,
                (("console-exit", "lifecycle"), ("smp",)),
            )
            self.assertIn("  lifecycle: shard 2 -> shard 1", output)

            # A scenario that nothing measures needs an estimate.
            with patch.object(
                microvm_tests, "MICROVM_TEST_SCENARIOS", (*scenarios, "brand-new")
            ):
                with self.assertRaisesRegex(
                    common.ScriptError,
                    "no report measures, and the partition has no duration of, "
                    "brand-new on kvm, brand-new on mshv, brand-new on whp",
                ):
                    plan()
                output = plan("--seconds", "brand-new=4")
                self.assertIn("  brand-new: new -> shard", output)
            for options, message in (
                (("--seconds", "unknown=1"), "outside the default suite: unknown"),
                (("--report", str(root / "empty")), "neither a report"),
            ):
                with (
                    self.subTest(options=options),
                    self.assertRaisesRegex(common.ScriptError, message),
                ):
                    plan(*options)
            (root / "empty").mkdir()
            with self.assertRaisesRegex(common.ScriptError, "no report of the default"):
                plan("--report", str(root / "empty"))
        for value in ("kvm", "kvm=0", "arm=2", "kvm=x"):
            with (
                self.subTest(shards=value),
                self.assertRaises(SystemExit),
                patch("sys.stderr", new_callable=io.StringIO),
            ):
                nvx.parse_args(["plan-microvm-shards", "--shards", value])
        for value in ("smp", "smp=-1", "=2", "smp=x", "smp=inf", "smp=nan"):
            with (
                self.subTest(seconds=value),
                self.assertRaises(SystemExit),
                patch("sys.stderr", new_callable=io.StringIO),
            ):
                nvx.parse_args(["plan-microvm-shards", "--seconds", value])

    def test_partition_rejects_malformed_files(self):
        valid = json.loads(microvm_shards.PARTITION_PATH.read_text(encoding="utf-8"))
        cases: list[tuple[str, str, str]] = [
            ("not JSON", "{", "is not valid JSON"),
            (
                "duplicate key",
                '{"schema": 1, "schema": 2}',
                "duplicate JSON property: schema",
            ),
            (
                "other schema",
                json.dumps({**valid, "schema_version": 2}),
                "schema version 1",
            ),
            (
                "malformed shard",
                json.dumps(
                    {
                        **valid,
                        "backends": {
                            **valid["backends"],
                            "kvm": {
                                **valid["backends"]["kvm"],
                                "shards": [{"seconds": 1, "scenarios": [1]}],
                            },
                        },
                    }
                ),
                "malformed partition of kvm",
            ),
            (
                "negative duration",
                json.dumps(
                    {
                        **valid,
                        "backends": {
                            **valid["backends"],
                            "whp": {
                                **valid["backends"]["whp"],
                                "seconds": {"smp": -1},
                            },
                        },
                    }
                ),
                "malformed partition of whp",
            ),
        ]
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "shards.json"
            with self.assertRaisesRegex(common.ScriptError, "does not exist"):
                microvm_shards.load_partition(path)
            for name, text, message in cases:
                with self.subTest(case=name):
                    path.write_text(text, encoding="utf-8")
                    with self.assertRaisesRegex(common.ScriptError, message):
                        microvm_shards.load_partition(path)


if __name__ == "__main__":
    unittest.main()
