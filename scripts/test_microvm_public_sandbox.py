#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import hashlib
import io
import json
import os
import re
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
from collections.abc import Callable
from contextlib import nullcontext, redirect_stderr
from pathlib import Path
from typing import Any, cast
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).parent))
from microvm_testing import CliResult as _CliResult
from microvm_testing import (
    posix_shell as _posix_shell,
)
from nvx_tools import (  # noqa: E402
    common,
    managed_exec_tests,
    microvm_tests,
    nvx_cli,
    sandbox_lifecycle_tests,
    sandbox_proxy_tests,
    sandbox_ram_upper_tests,
)

_LIFECYCLE_STATE_SCRIPT = 'printf \'%s\\n\' "$@" >"$0"'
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
        config: dict[str, object] = {
            "user": values.get("--workload-user", "65534:65534"),
            "hypervisor": values["--hypervisor"],
        }
        image = Path(values["--layer"].split(",")[1])
        if image.parent.name == "restage-image":
            binding = {
                "image": {"mtime_ns": image.stat().st_mtime_ns},
                "policy": {"revision": 1, "result": "accepted"},
            }
            if "restage-keeps-binding" in self.faults and hasattr(
                self, "first_restage_binding"
            ):
                binding = self.first_restage_binding
            elif not hasattr(self, "first_restage_binding"):
                self.first_restage_binding = binding
            config["image"] = {"path": str(image)}
            config["distro_binding"] = binding
        (state / "config.json").write_text(
            json.dumps(config),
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
        config = json.loads((state / "config.json").read_text(encoding="utf-8"))
        if "distro_binding" in config and "ignores-stale-layer" not in self.faults:
            image = Path(config["image"]["path"])
            if (
                image.stat().st_mtime_ns
                != config["distro_binding"]["image"]["mtime_ns"]
            ):
                return self._error(
                    "unavailable",
                    f"{image} changed after its distro binding was made: its modification time "
                    "differs; deprovision the sandbox and provision it again",
                )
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
                    "version": 2,
                    "architecture": "x86_64",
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
            for architecture in ("x86_64", "aarch64"):
                with self.subTest(architecture=architecture):
                    record = saved | {"architecture": architecture}
                    path.write_text(json.dumps(record), encoding="utf-8")
                    self.assertEqual(
                        sandbox_lifecycle_tests.read_runtime(state), record
                    )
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
                (saved | {"unknown": True}, "unexpected fields"),
                (
                    {name: value for name, value in saved.items() if name != "version"},
                    "unexpected fields",
                ),
                (
                    {
                        name: value
                        for name, value in saved.items()
                        if name != "architecture"
                    },
                    "unexpected fields",
                ),
                (saved | {"version": 1}, "invalid version"),
                (saved | {"version": True}, "invalid version"),
                (saved | {"version": 2.0}, "invalid version"),
                (saved | {"version": "2"}, "invalid version"),
                (saved | {"version": None}, "invalid version"),
                (saved | {"architecture": "x86"}, "invalid architecture"),
                (saved | {"architecture": []}, "invalid architecture"),
                (saved | {"architecture": None}, "invalid architecture"),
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
        # A changed owned image refuses, then its new binding boots and stops.
        "provision",
        "start",
        "exec",
        "deprovision",
        # Provision, and the operations that need a running sandbox.
        "provision",
        "start",
        "exec",
        "stop",
        "exec",
        "stop",
        "deprovision",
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
                "sandbox-lifecycle-restage-before-config.json",
                "sandbox-lifecycle-restage-after-config.json",
                "sandbox-lifecycle-restage-refusal.log",
                "sandbox-lifecycle-restage-probe.log",
                "sandbox-lifecycle-restage-outcome.json",
                "sandbox-lifecycle-restage-source.json",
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
            "probe-fails": "the restaged image's guest probe failed",
            "ignores-stale-layer": "the changed layer start returned 0",
            "restage-keeps-binding": "re-provision kept the stale distro binding",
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
                "after restaged guest exec: the state directory holds "
                f"{sorted(sandbox_lifecycle_tests.RUNNING_ENTRIES)}, expected "
                f"{sorted(sandbox_lifecycle_tests.RUNNING_ENTRIES | {sandbox_lifecycle_tests.EXEC_LOCK})}"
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
                "(?s)the restaged image's guest probe failed.*fixture preserved for recovery",
            ) as raised:
                self._run(root, fake)
            fixtures = list(root.glob("nvx-public-lifecycle-*"))

            self.assertEqual(len(fixtures), 1)
            fixture = fixtures[0].resolve() if sys.platform == "win32" else fixtures[0]
            self.assertIn(str(fixture), str(raised.exception))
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
                    fixture = (
                        fixtures[0].resolve()
                        if sys.platform == "win32"
                        else fixtures[0]
                    )
                    self.assertIn(str(fixture), stderr.getvalue())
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
        if (
            values["--entrypoint"] == sandbox_lifecycle_tests.PROBE
            and "ram-fill" in arguments
        ):
            _, refusal = self._running(state)
            if refusal is not None:
                return refusal
            fill = b"" if "drops-fill" in self.faults else self.SMOKE_FILL
            if "fill-never-enospc" in self.faults:
                fill = fill.replace(b"dd_status=1", b"dd_status=0")
            if "fill-bad-accounting" in self.faults:
                fill = fill.replace(b"written=134213632", b"written=134217729")
            if "fill-no-recovery" in self.faults:
                fill = fill.replace(b"after=nvx-ram-upper", b"after=wrong")
            return 0, self.SMOKE_RUN + fill, b""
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

    SMOKE_FILL = (
        sandbox_ram_upper_tests.RAM_FILL_MARKER
        + b" page=4096 memory=268435456 total=134217728 available=134213632"
        + b" written=134213632 dd_status=1 error=ENOSPC after=nvx-ram-upper"
        + b" cleanup=complete\n"
    )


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
                "sandbox-ram-upper-ram-fill.json",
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
            "drops-fill": "0 complete observations",
            "fill-never-enospc": "did not prove ENOSPC and recovery",
            "fill-bad-accounting": "byte accounting exceeds its original slack",
            "fill-no-recovery": "did not prove ENOSPC and recovery",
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

    def test_arm_gpt_threads_isa_through_disk_boot_and_public_root_options(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            distro = root / "distro.erofs"
            distro.write_bytes(b"owned fixture")
            artifacts = managed_exec_tests.WorkloadArtifacts(
                distro, "12345678-1234-1234-1234-123456789abc", root / "scratch"
            )
            acceptance = microvm_tests.GptLayerAcceptance(
                "whp",
                timeout=30,
                output_dir=root / "results",
                artifacts=artifacts,
                root=root,
                executable=Path("openvmm"),
                kernel=Path("Image"),
                initrd=Path("initrd"),
                architecture="aarch64",
            )
            with (
                patch.object(
                    microvm_tests, "write_gpt_disk", return_value="owned-guid"
                ),
                patch.object(microvm_tests, "run_guest_script") as guest,
            ):
                acceptance.write_disk()
            self.assertEqual(guest.call_args.kwargs["architecture"], "aarch64")
            boot = guest.call_args.args[0]
            self.assertEqual(boot[boot.index("--cpu-profile") + 1], "auto")
            options = acceptance.options("ram", "unused")
            self.assertEqual(options[options.index("--architecture") + 1], "aarch64")


if __name__ == "__main__":
    unittest.main()
