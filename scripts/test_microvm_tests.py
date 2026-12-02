#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import argparse
import ast
import functools
import hashlib
import io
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
from collections.abc import Callable, Mapping, Sequence
from contextlib import ExitStack, nullcontext, redirect_stderr, redirect_stdout
from datetime import datetime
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
from microvm_testing import FALLBACK_WARNING  # noqa: E402
from microvm_testing import (
    guest_script_result as _guest_script_result,
)
from microvm_testing import (
    posix_shell as _posix_shell,
)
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
    time_abi,
)
from nvx_tools.build_constants import (  # noqa: E402
    BuildConstants,
)

# When this process loaded the tests, on the monotonic clock.
_LOADED = time.monotonic()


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
        geometry = "{} bytes in 512-byte logical and 4096-byte physical blocks"
        return self._error(
            "unsupported",
            "snapshot scratch geometry differs from the dormant scratch's: "
            f"{geometry.format(length)}, not {geometry.format(dormant)}",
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
                    "whp",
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
            ("alpine", "whp", "default"),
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
                ("scenario", "alpine", "whp"),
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
        with tempfile.TemporaryDirectory() as temporary:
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
