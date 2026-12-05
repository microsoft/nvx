"""Raw, self-contained OpenVMM snapshot chains and measured N1 ordering."""

from __future__ import annotations

import base64
import ctypes
import errno
import json
import math
import os
import random
import re
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from stat import S_ISREG
from types import TracebackType
from typing import Any, Literal, cast

from .benchmark import (
    SNAPSHOT_PROFILE_ENV,
    append_cleanup_failures,
    combined_failure,
    parse_snapshot_profile_line,
    run_cleanup,
    snapshot_restore_command,
    workload_boot_command,
)
from .common import ScriptError, require_file, sha256_file
from .managed_exec_tests import load_workload_artifacts
from .openvmm_process import OpenvmmProcess, OpenvmmProcessResult

Upper = Literal["none", "ram", "scratch"]
Tier = Literal["untiered", "workload-start", "instance-checkpoint"]
ScratchMode = Literal["private-copy", "direct-claimed"]
ScriptFactory = Callable[[Upper, Tier, str, int], str]
WRITE_MIB = 8
WARMUPS = 2
TIMED_RESTORES = 10
READY_PREFIX = b"NVX-TIME-SUPPRESSION ready "
BOOT_MARKER = b"NVX-GUEST-BOOT-OK:"
COLD_READY = b"NVX-CHAIN-COLD-READY"
EVIDENCE_END = b"NVX-CHAIN-EVIDENCE-END"
EVIDENCE_BEGIN = b"NVX-CHAIN-EVIDENCE-BEGIN"
EVIDENCE_BYTES = b"NVX-CHAIN-EVIDENCE-BYTES "
EVIDENCE_DATA = b"NVX-CHAIN-EVIDENCE-DATA "


def support_error(backend: str) -> str | None:
    if backend != "kvm" or not sys.platform.startswith("linux"):
        return (
            "snapshot-chain requires a Linux host with the kvm backend "
            f"(host={sys.platform}, backend={backend})"
        )
    return None


def validate_requirements(backend: str, *, memory_mib: int, timeout: float) -> None:
    reason = support_error(backend)
    if reason is not None:
        raise ScriptError(reason)
    if memory_mib != 128:
        raise ScriptError("snapshot-chain requires --memory-mib 128")
    if not math.isfinite(timeout) or timeout <= 0:
        raise ScriptError("snapshot-chain requires a finite positive --timeout")
    tools = {name: shutil.which(name) for name in ("strace", "debugfs")}
    missing = [name for name, path in tools.items() if path is None]
    if missing:
        raise ScriptError(
            "snapshot-chain requires tools on PATH: "
            + ", ".join(missing)
            + "; provide them or select other scenarios with --scenario"
        )
    if not callable(getattr(os, "pidfd_open", None)) or not callable(
        getattr(signal, "pidfd_send_signal", None)
    ):
        raise ScriptError("snapshot-chain requires Python with Linux pidfd support")
    tracer = tools["strace"]
    assert tracer is not None
    try:
        probe = subprocess.run(
            [
                tracer,
                "--kill-on-exit",
                "-e",
                "trace=none",
                "--",
                sys.executable,
                "-c",
                "pass",
            ],
            capture_output=True,
            timeout=5,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        raise ScriptError(
            "snapshot-chain could not verify strace --kill-on-exit support"
        ) from error
    if probe.returncode:
        raise ScriptError(
            "snapshot-chain requires working strace --kill-on-exit support; "
            "provide a compatible strace or select other scenarios with --scenario"
        )


@dataclass(frozen=True)
class ChainCase:
    upper: Upper
    tier: Tier
    scratch_mode: ScratchMode = "private-copy"

    def __post_init__(self) -> None:
        if (self.upper == "none") != (self.tier == "untiered"):
            raise ValueError(
                "only blockless untiered or fixed workload upper chains are supported"
            )
        if self.scratch_mode == "direct-claimed" and (
            self.upper != "scratch" or self.tier != "instance-checkpoint"
        ):
            raise ValueError(
                "direct-claimed is only a raw paired-scratch instance checkpoint"
            )

    @property
    def name(self) -> str:
        return f"{self.tier}-{self.upper}-{self.scratch_mode}"


@dataclass(frozen=True)
class ChainArtifact:
    path: Path
    generation: str | None
    hop: int
    payloads: int


def new_generation(previous: str | None = None) -> str:
    for _ in range(8):
        generation = uuid.uuid4().hex
        if int(generation, 16) and generation != previous:
            return generation
    raise RuntimeError("could not reserve a fresh nonzero snapshot generation")


def artifact_fingerprint(path: Path) -> dict[str, str]:
    return {
        entry.name: sha256_file(entry)
        for entry in sorted(path.iterdir())
        if entry.name != "resume.claim" and entry.is_file()
    }


def artifact_facts(path: Path, case: ChainCase) -> dict[str, dict[str, int]]:
    expected = {"manifest.bin", "state.bin", "memory.bin"}
    if case.upper == "scratch":
        expected.add("scratch.img")
    actual = {entry.name for entry in path.iterdir()}
    if case.tier == "instance-checkpoint" and "resume.claim" in actual:
        expected.add("resume.claim")
    if actual != expected:
        raise RuntimeError(f"{path.name}: wrong snapshot artifacts: {sorted(actual)}")
    result: dict[str, dict[str, int]] = {}
    for name in sorted(actual):
        metadata = (path / name).lstat()
        if not S_ISREG(metadata.st_mode):
            raise RuntimeError(f"{path.name}: artifact {name} is not a regular file")
        blocks = getattr(metadata, "st_blocks", None)
        if blocks is None:
            raise RuntimeError("raw snapshot allocation measurements need st_blocks")
        result[name] = {
            "logical_bytes": metadata.st_size,
            "allocated_bytes": int(blocks) * 512,
            "st_dev": metadata.st_dev,
            "st_ino": metadata.st_ino,
        }
    return result


def require_independent(
    inventories: Mapping[str, Mapping[str, Mapping[str, int]]],
    *,
    shared_scratch: bool = False,
):
    identities: dict[tuple[int, int], str] = {}
    for label, files in inventories.items():
        for name, facts in files.items():
            if shared_scratch and name == "scratch.img":
                continue
            identity = facts["st_dev"], facts["st_ino"]
            if identity in identities:
                raise RuntimeError(
                    f"snapshot hops share an inode: {identities[identity]} and "
                    f"{label}/{name}"
                )
            identities[identity] = f"{label}/{name}"


def independent_copy(source: ChainArtifact, destination: Path) -> ChainArtifact:
    shutil.copytree(source.path, destination, copy_function=shutil.copy2)
    if artifact_fingerprint(destination) != artifact_fingerprint(source.path):
        raise RuntimeError("the disposable successor copy lost artifact contents")
    for entry in source.path.iterdir():
        before, after = entry.stat(), (destination / entry.name).stat()
        if (before.st_dev, before.st_ino) == (after.st_dev, after.st_ino):
            raise RuntimeError("the disposable successor copy shares a source inode")
    return ChainArtifact(destination, source.generation, source.hop, source.payloads)


def require_unchanged(
    path: Path, before: Mapping[str, str], *, writable_scratch: bool = False
) -> None:
    after = artifact_fingerprint(path)
    expected = dict(before)
    if writable_scratch:
        after.pop("scratch.img", None)
        expected.pop("scratch.img", None)
    if after != expected:
        raise RuntimeError(f"{path.name}: restore modified snapshot artifacts")


def lines(output: bytes) -> list[bytes]:
    return [line.removesuffix(b"\r") for line in output.splitlines()]


def require_success(
    result: OpenvmmProcessResult, *, marker: bytes | None = None
) -> None:
    if result.returncode:
        raise RuntimeError(f"raw snapshot phase exited with {result.returncode}")
    if marker is not None and lines(result.output).count(marker) != 1:
        raise RuntimeError(
            f"raw snapshot phase needs exactly one guest marker {marker!r}"
        )


def field_records(output: bytes, prefix: bytes) -> list[dict[str, str]]:
    records: list[dict[str, str]] = []
    for line in lines(output):
        if not line.startswith(prefix):
            continue
        fields: dict[str, str] = {}
        for word in line[len(prefix) :].decode("ascii").split():
            name, separator, value = word.partition("=")
            if not separator or not name or not value or name in fields:
                raise RuntimeError(f"malformed measured guest evidence: {line!r}")
            fields[name] = value
        records.append(fields)
    return records


def collected_evidence(output: bytes) -> bytes:
    body: list[bytes] | None = None
    expected: int | None = None
    payload: bytes | None = None
    for line in lines(output):
        if line == EVIDENCE_BEGIN:
            if body is not None or payload is not None:
                raise RuntimeError("the guest reported duplicate evidence blocks")
            body = []
        elif line == EVIDENCE_END:
            if body is None or expected is None:
                raise RuntimeError("the guest reported an incomplete evidence block")
            try:
                payload = base64.b64decode(b"".join(body), validate=True)
            except ValueError as error:
                raise RuntimeError(
                    "the collected evidence encoding is corrupt"
                ) from error
            if len(payload) != expected:
                raise RuntimeError("the collected evidence length does not match")
            body = None
        elif body is not None:
            if line.startswith(EVIDENCE_BYTES):
                if expected is not None:
                    raise RuntimeError("the evidence block repeats its length")
                try:
                    expected = int(line[len(EVIDENCE_BYTES) :])
                except ValueError as error:
                    raise RuntimeError(
                        "the evidence block has an invalid length"
                    ) from error
                if not 0 < expected <= 1 << 20:
                    raise RuntimeError("the evidence block exceeds its size bound")
            elif line.startswith(EVIDENCE_DATA):
                body.append(line[len(EVIDENCE_DATA) :])
    if payload is None or body is not None:
        raise RuntimeError(
            "the guest did not report a complete collected evidence block"
        )
    return payload


def state_record(
    output: bytes, artifact: ChainArtifact, case: ChainCase
) -> dict[str, str]:
    records = field_records(output, b"NVX-CHAIN-STATE ")
    if len(records) != 1:
        raise RuntimeError("the guest must report its chain state exactly once")
    state = records[0]
    if set(state) != {
        "hop",
        "payloads",
        "private",
        "controller",
        "live",
        "cwd",
        "parent",
        "detached",
        "machine",
    }:
        raise RuntimeError("the guest reported unexpected chain state fields")
    if state["hop"] != str(artifact.hop) or state["payloads"] != str(artifact.payloads):
        raise RuntimeError("the guest lost its saved hop counter or nonzero payloads")
    if state["controller"] != "preserved-controller":
        raise RuntimeError("the captured controller lost its shell variable")
    if case.upper != "none":
        if state["live"] != "preserved-live-process" or state["cwd"] != "/nvx-work":
            raise RuntimeError("the live workload lost its shell variable or cwd")
        if re.fullmatch("[0-9a-f]{32}", state["machine"]) is None:
            raise RuntimeError("the live workload reported a malformed machine ID")
        for name in ("parent", "detached"):
            try:
                before, after = (int(value) for value in state[name].split(":"))
            except ValueError as error:
                raise RuntimeError(
                    "the live workload reported a malformed counter"
                ) from error
            if before <= 0 or after <= before:
                raise RuntimeError(f"the restored {name} counter did not advance")
    return state


def profile_records(output: bytes) -> list[dict[str, object]]:
    return [
        record
        for line in lines(output)
        if (record := parse_snapshot_profile_line(line)) is not None
    ]


def private_copy_measurement(trace: Path) -> dict[str, Any]:
    """Measure the actual create-to-close copy, including its fsync, off V8 timers."""
    opened: tuple[str, int, float, str] | None = None
    for line in trace.read_text(encoding="utf-8").splitlines():
        match = re.match(r"\s*(\d+)\s+(\d+\.\d+)\s+(.*)", line)
        if match is None:
            continue
        pid, timestamp, syscall = match.groups()
        if (
            ".openvmm-private-scratch-" in syscall
            and "/scratch.img" in syscall
            and "O_CREAT" in syscall
        ):
            fd = re.search(r"=\s+(\d+)\s+<", syscall)
            path = re.search(r'"([^"]+/scratch\.img)"', syscall)
            if fd is not None and path is not None:
                if opened is not None:
                    raise RuntimeError(
                        "the restore made more than one private scratch copy"
                    )
                opened = pid, int(fd[1]), float(timestamp), path[1]
        elif opened is not None and pid == opened[0]:
            close = re.match(rf"close\({opened[1]}\)\s+=\s+0\s+<([\d.]+)>", syscall)
            if close is not None:
                duration = float(timestamp) + float(close[1]) - opened[2]
                if duration <= 0:
                    raise RuntimeError("the private scratch copy clock did not advance")
                return {
                    "duration_ms": duration * 1000,
                    "host_pid": int(pid),
                    "private_path": opened[3],
                    "source": str(trace),
                    "interval": "private scratch O_CREAT through close, including fsync",
                    "traced": True,
                }
    raise RuntimeError("the trace did not measure a completed private scratch copy")


@dataclass(frozen=True)
class OwnedPid:
    pid: int
    start_ticks: int
    executable: Path


def pid_identity(pid: int, *, parent_pid: int | None = None) -> OwnedPid | None:
    if not sys.platform.startswith("linux"):
        return None
    try:
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()
        if fields[0] == "Z" or (
            parent_pid is not None and int(fields[1]) != parent_pid
        ):
            return None
        return OwnedPid(
            pid, int(fields[19]), Path(f"/proc/{pid}/exe").resolve(strict=True)
        )
    except (FileNotFoundError, ProcessLookupError):
        return None


def owned_children(pid: int) -> list[OwnedPid]:
    result: list[OwnedPid] = []
    try:
        tasks = list(Path(f"/proc/{pid}/task").iterdir())
    except FileNotFoundError:
        return result
    children: set[int] = set()
    for task in tasks:
        try:
            children.update(
                int(value) for value in (task / "children").read_text().split()
            )
        except FileNotFoundError:
            continue
    for child in sorted(children):
        identity = pid_identity(child, parent_pid=pid)
        if identity is not None:
            result.append(identity)
            result.extend(owned_children(child))
    return result


def signal_owned_pid(identity: OwnedPid) -> bool:
    open_pidfd = cast(Callable[[int, int], int] | None, getattr(os, "pidfd_open", None))
    send = cast(
        Callable[[int, int, None, int], None] | None,
        getattr(signal, "pidfd_send_signal", None),
    )
    if open_pidfd is None or send is None:
        raise RuntimeError("exact raw VMM worker cleanup requires Linux pidfds")
    try:
        descriptor = open_pidfd(identity.pid, 0)
    except ProcessLookupError:
        return False
    try:
        if pid_identity(identity.pid) != identity:
            return False
        try:
            send(descriptor, 9, None, 0)
        except ProcessLookupError:
            return False
        return True
    finally:
        os.close(descriptor)


def cleanup_owned_pids(identities: Sequence[OwnedPid]) -> list[int]:
    killed: list[int] = []
    deadline = time.monotonic() + 1
    while time.monotonic() < deadline and any(
        pid_identity(identity.pid) == identity for identity in identities
    ):
        time.sleep(0.01)
    for identity in reversed(identities):
        if pid_identity(identity.pid) == identity and signal_owned_pid(identity):
            killed.append(identity.pid)
    deadline = time.monotonic() + 5
    while any(pid_identity(identity.pid) == identity for identity in identities):
        if time.monotonic() >= deadline:
            raise RuntimeError("an exact owned VMM worker outlived cleanup")
        time.sleep(0.01)
    return killed


class ChainVm:
    def __init__(self, process: OpenvmmProcess, started: float, resource_log: Path):
        self.vm = process
        self.started = started
        self.resource_log = resource_log
        self.children: list[OwnedPid] = []
        self.launcher_identity: OwnedPid | None = None
        self.timing: dict[str, Any] = {}
        self.worker_process_required = True

    def observe_children(self) -> None:
        self.launcher_identity = pid_identity(self.vm.process.pid)
        self.children = owned_children(self.vm.process.pid)
        if self.worker_process_required and not self.children:
            raise RuntimeError(
                "snapshot-chain requires a real out-of-process VM worker"
            )

    def __enter__(self) -> ChainVm:
        self.vm.__enter__()
        return self

    def __exit__(
        self,
        kind: type[BaseException] | None,
        error: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        primary = error
        discovery_error: BaseException | None = None
        try:
            if self.vm.process.poll() is None:
                self.launcher_identity = (
                    pid_identity(self.vm.process.pid) or self.launcher_identity
                )
                self.children = list(
                    dict.fromkeys(
                        [*self.children, *owned_children(self.vm.process.pid)]
                    )
                )
        except BaseException as failure:
            discovery_error = failure
        try:
            self.vm.__exit__(kind, error, traceback)
        except BaseException as close_error:
            primary = close_error
        finally:
            try:
                killed = cleanup_owned_pids(self.children)
                self.resource_log.write_text(
                    json.dumps(
                        {
                            "launcher_pid": self.vm.process.pid,
                            "launcher_returncode": self.vm.process.returncode,
                            "launcher_start_ticks": self.launcher_identity.start_ticks
                            if self.launcher_identity is not None
                            else None,
                            "launcher_executable": str(
                                self.launcher_identity.executable
                            )
                            if self.launcher_identity is not None
                            else None,
                            "owned_children": [
                                {
                                    "pid": child.pid,
                                    "start_ticks": child.start_ticks,
                                    "executable": str(child.executable),
                                }
                                for child in self.children
                            ],
                            "cleanup_killed_pids": killed,
                            "surviving_owned_children": [],
                            "discovery_error": str(discovery_error)
                            if discovery_error is not None
                            else None,
                        },
                        indent=2,
                    )
                    + "\n",
                    encoding="utf-8",
                )
            except BaseException as cleanup_error:
                if primary is None:
                    raise
                raise append_cleanup_failures(primary, [cleanup_error]) from primary
        if discovery_error is not None:
            if primary is not None:
                primary = append_cleanup_failures(primary, [discovery_error])
            else:
                raise discovery_error
        if primary is not None and primary is not error:
            raise primary


class SnapshotChainRun:
    def __init__(
        self,
        executable: Path,
        kernel: Path,
        initrd: Path,
        backend: str,
        *,
        memory_mib: int,
        timeout: float,
        output_dir: Path,
        cpu_profile: str | None,
        script_factory: ScriptFactory,
    ) -> None:
        validate_requirements(backend, memory_mib=memory_mib, timeout=timeout)
        self.executable = executable
        self.kernel = kernel
        self.initrd = initrd
        self.backend = backend
        self.timeout = timeout
        self.output = output_dir
        self.cpu_profile = cpu_profile
        self.script_factory = script_factory
        self.distro = require_file(
            load_workload_artifacts().distro, "Ubuntu workload layer"
        )
        self.output.mkdir(parents=True, exist_ok=True)
        self.root = Path(tempfile.mkdtemp(prefix="nvx-chain-")).resolve()
        self.summary: dict[str, Any] = {
            "status": "running",
            "fixture": str(self.root),
            "backend": backend,
            "processors": 1,
            "memory_mib": 128,
            "reusable": [],
            "instances": [],
            "ordering": [],
            "dense_ram": None,
        }

    def save(self) -> None:
        (self.output / "snapshot-chain-summary.json").write_text(
            json.dumps(self.summary, indent=2) + "\n",
            encoding="utf-8",
        )

    def preserve_fixture_evidence(self) -> None:
        destination = self.output / f"{self.root.name}-evidence"
        destination.mkdir(parents=True, exist_ok=True)
        inventory: list[dict[str, Any]] = []
        for path in sorted(self.root.rglob("*")):
            metadata = path.lstat()
            relative = path.relative_to(self.root)
            copied = False
            diagnostic = path.name in ("manifest.bin", "state.bin", "resume.claim")
            diagnostic = diagnostic or path.suffix in (".log", ".json")
            if S_ISREG(metadata.st_mode) and diagnostic and metadata.st_size <= 1 << 20:
                target = destination / relative
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(path, target)
                copied = True
            inventory.append(
                {
                    "path": str(relative),
                    "bytes": metadata.st_size,
                    "mode": metadata.st_mode,
                    "copied": copied,
                }
            )
        (destination / "fixture-inventory.json").write_text(
            json.dumps(inventory, indent=2) + "\n", encoding="utf-8"
        )
        self.summary["fixture_evidence"] = str(destination)

    def finish_fixture(self, error: BaseException | None = None) -> None:
        failures = run_cleanup(self.preserve_fixture_evidence)
        if error is None and not failures:
            failures += run_cleanup(lambda: shutil.rmtree(self.root))
        self.summary["fixture_removed"] = not self.root.exists()
        if failures:
            self.summary["status"] = "failed"
            self.summary["cleanup_errors"] = [str(failure) for failure in failures]
        failures += run_cleanup(self.save)
        if failures:
            if error is not None:
                raise append_cleanup_failures(error, failures) from error
            raise combined_failure(failures)

    def launch(
        self, command: list[str], label: str, *, trace_copy: bool = False
    ) -> ChainVm:
        if trace_copy:
            tracer = shutil.which("strace")
            if tracer is None:
                raise RuntimeError(
                    "private-copy diagnostics require an available strace"
                )
            command = [
                tracer,
                "--kill-on-exit",
                "-f",
                "-qq",
                "-ttt",
                "-T",
                "-e",
                "trace=openat,close,fsync,fdatasync",
                "-o",
                str(self.output / f"{label}.trace"),
                *command,
            ]
        (self.output / f"{label}.command.json").write_text(
            json.dumps(command, indent=2) + "\n",
            encoding="utf-8",
        )
        started = time.perf_counter()
        process = OpenvmmProcess(
            command,
            self.output / f"{label}.log",
            environment={SNAPSHOT_PROFILE_ENV: "1", "OPENVMM_LOG": "off"},
        )
        return ChainVm(process, started, self.output / f"{label}.resources.json")

    def cold_command(
        self,
        case: ChainCase,
        artifact: ChainArtifact,
        *,
        memory_mib: int = 128,
    ) -> list[str]:
        cmdline = "quiet loglevel=0"
        if case.upper == "ram":
            cmdline += " nvx_overlay_upper=ramfs"
        command = [
            word
            for word in workload_boot_command(
                self.executable,
                self.backend,
                self.kernel,
                self.initrd,
                memory_mib,
                cmdline,
                cpu_profile=self.cpu_profile,
            )
            if word != "--single-process"
        ]
        command.extend(("--snapshot-destination", str(artifact.path)))
        if case.tier != "untiered":
            assert artifact.generation is not None
            command.extend(
                (
                    "--snapshot-tier",
                    case.tier,
                    "--snapshot-generation-id",
                    artifact.generation,
                    "--microvm-sandbox-block",
                    f"distro:file:{self.distro},ro",
                )
            )
        if case.upper == "scratch":
            scratch = artifact.path.parent / "source-scratch.img"
            with scratch.open("xb") as stream:
                stream.truncate(64 << 20)
            command.extend(
                (
                    "--microvm-sandbox-block",
                    f"scratch:file:{scratch}",
                    "--snapshot-scratch-restore-mode",
                    case.scratch_mode,
                )
            )
        return command

    def successor(
        self, source: ChainArtifact, path: Path, case: ChainCase, *, writes: int = 1
    ):
        generation = source.generation
        if case.upper == "scratch":
            generation = new_generation(source.generation)
        return ChainArtifact(path, generation, source.hop + 1, source.payloads + writes)

    def restore_command(
        self,
        source: ChainArtifact,
        case: ChainCase,
        destination: ChainArtifact | None = None,
        *,
        pause: Path | None = None,
    ) -> list[str]:
        command = [
            word
            for word in snapshot_restore_command(
                self.executable,
                self.backend,
                source.path,
            )
            if word != "--single-process"
        ]
        if case.upper != "none":
            assert source.generation is not None
            command.extend(
                (
                    "--microvm-sandbox-block",
                    f"distro:file:{self.distro},ro",
                    "--restore-generation-id",
                    source.generation,
                )
            )
        if destination is not None:
            if case.upper != "scratch" and destination.generation != source.generation:
                raise ValueError(
                    "a scratch-free successor inherits its storage generation"
                )
            command.extend(("--snapshot-destination", str(destination.path)))
            if case.upper == "scratch":
                assert destination.generation is not None
                if destination.generation == source.generation:
                    raise ValueError("a scratch successor needs a fresh generation")
                command.extend(("--snapshot-generation-id", destination.generation))
                if case.scratch_mode == "direct-claimed":
                    command.extend(
                        ("--snapshot-scratch-restore-mode", "direct-claimed")
                    )
        if pause is not None:
            command.extend(("--x-snapshot-publish-pause", str(pause)))
        return command

    def ready(self, process: ChainVm, source: ChainArtifact, case: ChainCase) -> None:
        vm = process.vm
        vm.wait_for(READY_PREFIX, self.timeout)
        ready_ms = (time.perf_counter() - process.started) * 1000
        vm.wait_for_line(
            f"NVX-CHAIN-USABLE hop={source.hop + 1}".encode(), self.timeout
        )
        usable_ms = (time.perf_counter() - process.started) * 1000
        ready = field_records(vm.output, READY_PREFIX)
        if len(ready) != 1 or ready[0].get("acknowledged") != (
            "0" if case.tier == "untiered" else "1"
        ):
            raise RuntimeError(
                "the guest did not report the actual restore acknowledgement"
            )
        process.timing.update(
            {
                "restore_to_ack_ms": None if case.tier == "untiered" else ready_ms,
                "restore_to_ungated_ready_ms": ready_ms
                if case.tier == "untiered"
                else None,
                "restore_to_usable_ms": usable_ms,
                "ready_evidence": ready[0],
            }
        )
        process.observe_children()
        private = list(
            source.path.parent.glob(".openvmm-private-scratch-*/scratch.img")
        )
        if case.upper != "scratch" and private:
            raise RuntimeError("a scratch-free restore materialized private scratch")
        if case.scratch_mode == "direct-claimed" and private:
            raise RuntimeError("a direct-claimed restore materialized private scratch")
        if case.upper == "scratch" and case.scratch_mode == "private-copy":
            if len(private) != 1:
                raise RuntimeError("the scratch restore needs exactly one private copy")
            metadata = private[0].stat()
            process.timing["private_scratch_allocated_bytes"] = (
                int(getattr(metadata, "st_blocks", 0)) * 512
            )

    def check(
        self, vm: OpenvmmProcess, artifact: ChainArtifact, case: ChainCase
    ) -> dict[str, str]:
        vm.send_line("check")
        vm.wait_for_line(f"NVX-CHAIN-CHECKED hop={artifact.hop}".encode(), self.timeout)
        state = state_record(vm.output, artifact, case)
        if artifact.hop:
            vm.time_abi.require_restore(
                "snapshot-chain guest continuation",
                online_cpus=1,
                generation=artifact.hop,
            )
        return state

    def cold_capture(
        self,
        case: ChainCase,
        directory: Path,
        label: str,
        *,
        barrier: str = "none",
        dense_mib: int = 0,
    ) -> tuple[ChainArtifact, dict[str, Any], bytes]:
        directory.mkdir()
        source = ChainArtifact(
            directory / "A",
            None if case.tier == "untiered" else new_generation(),
            0,
            1,
        )
        command = self.cold_command(case, source, memory_mib=1024 if dense_mib else 128)
        with self.launch(command, label) as process:
            vm = process.vm
            vm.wait_for(BOOT_MARKER, self.timeout)
            script = self.script_factory(case.upper, case.tier, barrier, dense_mib)
            vm.send_bytes(
                (
                    "cat >/run/nvx/snapshot-chain.sh <<'NVX_CHAIN_SCRIPT'\n"
                    + script
                    + "NVX_CHAIN_SCRIPT\nsh /run/nvx/snapshot-chain.sh\n"
                ).encode()
            )
            vm.wait_for_line(COLD_READY, self.timeout)
            process.observe_children()
            vm.send_line("write")
            vm.wait_for_line(b"NVX-CHAIN-WRITTEN hop=0 payloads=1", self.timeout)
            started = time.perf_counter()
            vm.send_line("capture")
            result = vm.wait(self.timeout)
            capture_ms = (time.perf_counter() - started) * 1000
            require_success(result)
        if any(line.startswith(b"NVX-CHAIN-USABLE ") for line in lines(result.output)):
            raise RuntimeError("the source crossed its successful capture boundary")
        facts = artifact_facts(source.path, case)
        evidence = {
            "artifact": source.path.name,
            "generation": source.generation,
            "capture_ms": capture_ms,
            "artifacts": facts,
            "profiles": profile_records(result.output),
            "log": f"{label}.log",
        }
        return source, evidence, result.output

    def capture_successor(
        self,
        source: ChainArtifact,
        destination: ChainArtifact,
        case: ChainCase,
        label: str,
        *,
        clone: str | None = None,
    ) -> dict[str, Any]:
        before = artifact_fingerprint(source.path)
        traced = (
            case.upper == "scratch"
            and case.tier == "instance-checkpoint"
            and case.scratch_mode == "private-copy"
        )
        with self.launch(
            self.restore_command(source, case, destination), label, trace_copy=traced
        ) as process:
            vm = process.vm
            self.ready(process, source, case)
            resumed = ChainArtifact(
                source.path, source.generation, source.hop + 1, source.payloads
            )
            state = self.check(vm, resumed, case)
            if state["private"] != "absent":
                raise RuntimeError(
                    "a source clone inherited another clone's private write"
                )
            if destination.payloads > source.payloads:
                vm.send_line("write")
                vm.wait_for_line(
                    f"NVX-CHAIN-WRITTEN hop={resumed.hop} payloads={destination.payloads}".encode(),
                    self.timeout,
                )
            if clone is not None:
                vm.send_line(clone)
                vm.wait_for_line(
                    f"NVX-CHAIN-CLONED value={clone}".encode(), self.timeout
                )
            if destination.path.exists() or any(
                record.get("phase") == "memory_export"
                for record in profile_records(vm.output)
            ):
                raise RuntimeError(
                    "the restore acknowledgement published its successor"
                )
            started = time.perf_counter()
            vm.send_line("capture")
            result = vm.wait(self.timeout)
            capture_ms = (time.perf_counter() - started) * 1000
            require_success(result)
        facts = artifact_facts(destination.path, case)
        require_unchanged(
            source.path,
            before,
            writable_scratch=case.tier == "instance-checkpoint"
            and case.scratch_mode == "direct-claimed",
        )
        require_independent(
            {
                "source": artifact_facts(source.path, case),
                "successor": facts,
            },
            shared_scratch=case.scratch_mode == "direct-claimed",
        )
        profiles = profile_records(result.output)
        exports = [
            record
            for record in profiles
            if record.get("operation") == "capture"
            and record.get("phase") == "memory_export"
        ]
        if len(exports) != 1:
            raise RuntimeError("the successor needs one real worker memory export")
        require_cow_m2_profiles(profiles)
        return {
            "artifact": destination.path.name,
            "generation": destination.generation,
            **process.timing,
            "capture_ms": capture_ms,
            "capture_traced": traced,
            "artifacts": facts,
            "state_before_capture": state,
            "profiles": profiles,
            "private_copy": private_copy_measurement(self.output / f"{label}.trace")
            if traced
            else None,
            "scratch_allocated_bytes": facts.get("scratch.img", {}).get(
                "allocated_bytes"
            ),
            "log": f"{label}.log",
        }

    def restore_sample(
        self,
        source: ChainArtifact,
        case: ChainCase,
        label: str,
        *,
        private: str = "absent",
        traced: bool = False,
    ) -> dict[str, Any]:
        before = artifact_fingerprint(source.path)
        destination = self.successor(
            source, source.path.parent / f"unused-{label}", case, writes=0
        )
        with self.launch(
            self.restore_command(source, case, destination), label, trace_copy=traced
        ) as process:
            vm = process.vm
            self.ready(process, source, case)
            resumed = ChainArtifact(
                source.path, source.generation, source.hop + 1, source.payloads
            )
            state = self.check(vm, resumed, case)
            if state["private"] != private:
                raise RuntimeError("the restored clone lost its private state")
            vm.send_line("stop")
            result = vm.wait(self.timeout)
            require_success(
                result, marker=f"NVX-CHAIN-USABLE hop={resumed.hop}".encode()
            )
        require_unchanged(
            source.path,
            before,
            writable_scratch=case.tier == "instance-checkpoint"
            and case.scratch_mode == "direct-claimed",
        )
        if destination.path.exists() or any(
            record.get("phase") == "memory_export"
            for record in profile_records(result.output)
        ):
            raise RuntimeError("a restore without a request exported or published RAM")
        facts = artifact_facts(source.path, case)
        return {
            **process.timing,
            "state": state,
            "profiles": profile_records(result.output),
            "artifacts": facts,
            "log": f"{label}.log",
            "private_copy": private_copy_measurement(self.output / f"{label}.trace")
            if traced
            else None,
            "scratch_allocated_bytes": facts.get("scratch.img", {}).get(
                "allocated_bytes"
            ),
        }

    def refusal(
        self,
        source: ChainArtifact,
        case: ChainCase,
        label: str,
        expected: bytes | None = None,
    ):
        with self.launch(self.restore_command(source, case), label) as process:
            result = process.vm.wait(self.timeout)
        if result.returncode == 0 or any(
            line.startswith(b"NVX-CHAIN-USABLE ") for line in lines(result.output)
        ):
            raise RuntimeError("a refused snapshot was usable")
        if expected is not None and expected not in result.output:
            raise RuntimeError(
                f"the snapshot was refused for the wrong reason: {expected!r}"
            )

    def claim_retry(
        self, source: ChainArtifact, case: ChainCase, label: str
    ) -> dict[str, Any]:
        claim = require_file(source.path / "resume.claim", "durable resume claim")
        before = claim.read_bytes(), claim.stat().st_dev, claim.stat().st_ino
        self.refusal(source, case, label, b"already been claimed")
        after = claim.read_bytes(), claim.stat().st_dev, claim.stat().st_ino
        if before != after:
            raise RuntimeError("a refused retry changed or removed the durable claim")
        return {
            "log": f"{label}.log",
            "claim_st_dev": after[1],
            "claim_st_ino": after[2],
        }

    def scratch_contents(self, artifact: ChainArtifact) -> dict[str, Any]:
        evidence: dict[str, Any] = {}
        for index in range(artifact.payloads):
            result = subprocess.run(
                [
                    "debugfs",
                    "-R",
                    f"cat /upper/nvx-work/payload-{index}",
                    str(artifact.path / "scratch.img"),
                ],
                capture_output=True,
                check=True,
                timeout=self.timeout,
            )
            if len(result.stdout) != WRITE_MIB << 20 or result.stdout.count(
                b"X"
            ) != len(result.stdout):
                raise RuntimeError(
                    "the successor scratch artifact lost nonzero upper writes"
                )
            evidence[f"payload-{index}"] = {
                "bytes": len(result.stdout),
                "nonzero_X_bytes": result.stdout.count(b"X"),
            }
        return evidence

    def reusable(self, case: ChainCase) -> None:
        directory = self.root / case.name
        a, cold, _ = self.cold_capture(case, directory, f"{case.name}-A")
        b = self.successor(a, directory / "B", case)
        c = self.successor(b, directory / "C", case)
        hops = [
            cold,
            self.capture_successor(a, b, case, f"{case.name}-B"),
            self.capture_successor(b, c, case, f"{case.name}-C"),
        ]
        artifacts = (a, b, c)
        inventories = {
            source.path.name: artifact_facts(source.path, case) for source in artifacts
        }
        require_independent(inventories)
        row: dict[str, Any] = {
            "case": case.name,
            "hops": hops,
            "simultaneous_inventories": inventories,
        }
        self.summary["reusable"].append(row)
        self.save()
        if case.upper == "ram":
            # Faulting a tmpfs source can allocate its holes after publication.
            growth = (
                hops[2]["artifacts"]["memory.bin"]["allocated_bytes"]
                - hops[1]["artifacts"]["memory.bin"]["allocated_bytes"]
            )
            if growth < (WRITE_MIB - 2) << 20:
                raise RuntimeError(
                    "exported RAM hops B/C did not retain the written state growth"
                )
            row["exported_B_to_C_growth_bytes"] = growth
            row["allocation_noise_allowance_bytes"] = 2 << 20
        if case.upper == "scratch":
            row["scratch_contents"] = {
                source.path.name: self.scratch_contents(source) for source in artifacts
            }
        if case.upper != "none":
            baseline = artifact_fingerprint(b.path)
            clones: list[dict[str, Any]] = []
            first: ChainArtifact | None = None
            first_baseline: dict[str, str] | None = None
            for name in ("clone-one", "clone-two"):
                clone = self.successor(b, directory / name, case, writes=0)
                capture = self.capture_successor(
                    b, clone, case, f"{case.name}-{name}-capture", clone=name
                )
                require_unchanged(b.path, baseline)
                if first is not None and first_baseline is not None:
                    require_unchanged(first.path, first_baseline)
                restored = self.restore_sample(
                    clone, case, f"{case.name}-{name}-restore", private=name
                )
                clones.append({"clone": name, "capture": capture, "restored": restored})
                if first is None:
                    first, first_baseline = clone, artifact_fingerprint(clone.path)
            assert first is not None and first_baseline is not None
            sibling_check = self.restore_sample(
                first, case, f"{case.name}-other-clone-unchanged", private="clone-one"
            )
            require_unchanged(first.path, first_baseline)
            require_unchanged(b.path, baseline)
            row["isolated_clones"] = clones
            row["other_clone_after_second_write"] = sibling_check
            for name in ("clone-one", "clone-two"):
                shutil.rmtree(directory / name)
        row["timing"] = self.timing(artifacts, case)
        if case.upper == "scratch":
            # Tracing a whole VMM perturbs its export; copy diagnostics use separate clones.
            row["private_copy_diagnostics"] = {
                source.path.name: self.restore_sample(
                    source,
                    case,
                    f"{case.name}-{source.path.name}-copy-diagnostic",
                    traced=True,
                )
                for source in artifacts
            }
        self.save()
        disposable = independent_copy(b, directory / "B-independent")
        deletions: list[str] = []
        row["deletion_order"] = deletions
        shutil.rmtree(a.path)
        deletions.append("A deleted after all source VMMs exited")
        row["B_without_A"] = self.restore_sample(
            disposable,
            case,
            f"{case.name}-B-without-A",
            traced=case.upper == "scratch",
        )
        shutil.rmtree(b.path)
        shutil.rmtree(disposable.path)
        deletions.append("B and its independent copy deleted after their VMMs exited")
        row["C_without_B"] = self.restore_sample(
            c,
            case,
            f"{case.name}-C-without-B",
            traced=case.upper == "scratch",
        )
        self.save()
        shutil.rmtree(directory)

    def timing(
        self, artifacts: Sequence[ChainArtifact], case: ChainCase
    ) -> dict[str, Any]:
        seed = int(uuid.uuid4().hex[:16], 16)
        rng = random.Random(seed)
        samples: dict[str, list[dict[str, Any]]] = {
            source.path.name: [] for source in artifacts
        }
        order: list[str] = []
        for index in range(WARMUPS + TIMED_RESTORES):
            selected = list(artifacts)
            rng.shuffle(selected)
            for source in selected:
                order.append(source.path.name)
                sample = self.restore_sample(
                    source, case, f"{case.name}-timing-{index:02}-{source.path.name}"
                )
                sample["warmup"] = index < WARMUPS
                samples[source.path.name].append(sample)
        result: dict[str, Any] = {"seed": seed, "order": order, "artifacts": {}}
        for name, rows in samples.items():
            timed = [float(row["restore_to_usable_ms"]) for row in rows[WARMUPS:]]
            result["artifacts"][name] = {
                "warmups": WARMUPS,
                "timed_restores": len(timed),
                "p50_ms": statistics.median(timed),
                "min_ms": min(timed),
                "max_ms": max(timed),
                "samples": rows,
            }
        print(
            f"snapshot-chain {case.name}: "
            + ", ".join(
                f"{name} p50={values['p50_ms']:.3f} ms [{values['min_ms']:.3f}, {values['max_ms']:.3f}]"
                for name, values in result["artifacts"].items()
            ),
            flush=True,
        )
        return result

    def instances(self, case: ChainCase) -> None:
        directory = self.root / case.name
        a, cold, _ = self.cold_capture(case, directory, f"{case.name}-A")
        b = self.successor(a, directory / "B", case)
        c = self.successor(b, directory / "C", case)
        row: dict[str, Any] = {"case": case.name, "hops": [cold], "retries": []}
        spent_writes: dict[str, Any] = {}
        self.summary["instances"].append(row)
        for source, destination in ((a, b), (b, c)):
            row["hops"].append(
                self.capture_successor(
                    source, destination, case, f"{case.name}-{destination.path.name}"
                )
            )
            row["retries"].append(
                self.claim_retry(
                    source, case, f"{case.name}-{source.path.name}-claimed"
                )
            )
            if case.scratch_mode == "direct-claimed":
                spent_writes[source.path.name] = self.scratch_contents(
                    ChainArtifact(
                        source.path,
                        source.generation,
                        source.hop,
                        destination.payloads,
                    )
                )
                self.refusal(
                    destination,
                    case,
                    f"{case.name}-{destination.path.name}-scratch-still-linked",
                    b"scratch.img requires nlink == 1",
                )
                if (destination.path / "resume.claim").exists():
                    raise RuntimeError("linked scratch refusal claimed the successor")
                inventories = {
                    artifact.path.name: artifact_facts(artifact.path, case)
                    for artifact in (source, destination)
                }
                require_independent(inventories, shared_scratch=True)
                row.setdefault("simultaneous_inventory_pairs", []).append(inventories)
                retire_spent_instance(source)
            self.save()
        if spent_writes:
            row["writes_in_spent_direct_claimed_predecessors"] = spent_writes
        if case.scratch_mode != "direct-claimed":
            inventories = {
                source.path.name: artifact_facts(source.path, case)
                for source in (a, b, c)
            }
            require_independent(inventories)
            row["simultaneous_inventories"] = inventories
        row["C_restore"] = self.restore_sample(
            c,
            case,
            f"{case.name}-C-restore",
            traced=case.upper == "scratch" and case.scratch_mode == "private-copy",
        )
        row["retries"].append(self.claim_retry(c, case, f"{case.name}-C-claimed"))
        self.save()
        shutil.rmtree(directory)
        row["publication_failures"] = [
            self.publication_failure(case, crash=False),
            self.publication_failure(case, crash=True),
        ]
        self.save()

    def publication_failure(self, case: ChainCase, *, crash: bool) -> dict[str, Any]:
        label = f"{case.name}-{'crash' if crash else 'rollback'}"
        directory = self.root / label
        a, _, _ = self.cold_capture(case, directory, f"{label}-A")
        b = self.successor(a, directory / "B", case, writes=0)
        pause = directory / "publication.pause"
        if not crash:
            pause.write_text(
                "existing marker forces publication rollback\n", encoding="ascii"
            )
        killed_pid: int | None = None
        baseline_entries = {path.name for path in directory.iterdir()}
        staged_at_pause: dict[str, Any] | None = None
        try:
            with self.launch(
                self.restore_command(a, case, b, pause=pause), label
            ) as process:
                vm = process.vm
                self.ready(process, a, case)
                vm.send_line("capture")
                if crash:
                    deadline = time.monotonic() + self.timeout
                    while not pause.exists():
                        if (
                            vm.process.poll() is not None
                            or time.monotonic() >= deadline
                        ):
                            raise RuntimeError(
                                "the restored VMM did not reach its publication pause"
                            )
                        time.sleep(0.005)
                    if b.path.exists():
                        raise RuntimeError(
                            "B committed before the pre-publication crash point"
                        )
                    staging = list(directory.glob(f".{b.path.name}.staging-*"))
                    if len(staging) != 1:
                        raise RuntimeError(
                            "the publication pause has no unique staged successor"
                        )
                    staged_at_pause = {
                        "path": str(staging[0]),
                        "artifacts": artifact_facts(staging[0], case),
                    }
                    require_file(a.path / "resume.claim", "spent predecessor claim")
                    killed_pid = vm.process.pid
                    vm.process.kill()
                    if vm.process.wait(timeout=10) != -9:
                        raise RuntimeError(
                            "the owned restored VMM was not killed by SIGKILL"
                        )
                else:
                    vm.wait_for_line(b"NVX-CHAIN-ROLLBACK hop=1", self.timeout)
                    vm.time_abi.require_restore(
                        "raw publication rollback", online_cpus=1, generation=1
                    )
                    vm.send_line("evidence")
                    vm.wait_for_line(EVIDENCE_END, self.timeout)
                    observations = field_records(
                        collected_evidence(vm.output), b"NVX-TIME-SUPPRESSION-OBS "
                    )
                    usable = [
                        value
                        for value in observations
                        if value.get("name") == "rollback-usable"
                    ]
                    if len(usable) != 1 or usable[0].get("record_present") != "0":
                        raise RuntimeError(
                            "publication rollback reported a suppressed guest as usable"
                        )
                    vm.send_line("stop")
                    require_success(vm.wait(self.timeout))
            if b.path.exists():
                raise RuntimeError("failed publication left a committed successor")
            require_cow_m2_profiles(profile_records(process.vm.output))
            self.refusal(b, case, f"{label}-B-not-openable")
            retry = self.claim_retry(a, case, f"{label}-A-still-claimed")
            row = {
                "case": label,
                "killed_vmm_pid": killed_pid,
                "B_exists": b.path.exists(),
                "claim": retry,
                "restore": process.timing,
                "leftovers": sorted(
                    path.name
                    for path in directory.iterdir()
                    if path.name not in baseline_entries and path != pause
                ),
                "staging_at_pause": staged_at_pause,
                "pause_outside_snapshots": str(pause),
            }
        finally:
            pause.unlink(missing_ok=True)
        shutil.rmtree(directory)
        return row

    def ordering(self, case: ChainCase, point: str, *, rollback: bool) -> None:
        label = f"N1-{case.upper}-{point}-{'rollback' if rollback else 'successor'}"
        directory = self.root / label
        a, cold_receipt, cold_output = self.cold_capture(
            case, directory, f"{label}-A", barrier=point
        )
        before = artifact_fingerprint(a.path)
        b = self.successor(a, directory / "B", case, writes=0)
        traced = case.upper == "scratch"
        successor_restore: dict[str, Any] | None = None
        pause = directory / "publication.pause"
        if rollback:
            pause.write_text(
                "existing marker forces publication rollback\n", encoding="ascii"
            )
        try:
            with self.launch(
                self.restore_command(a, case, b, pause=pause if rollback else None),
                f"{label}-A-restore",
                trace_copy=traced,
            ) as process:
                vm = process.vm
                self.ready(process, a, case)
                if point == "release-lock-held":
                    vm.wait_for_line(b"NVX-CHAIN-FLOCK-BLOCKED", self.timeout)
                    time.sleep(0.080)
                    vm.send_line("release")
                if rollback:
                    vm.wait_for_line(EVIDENCE_END, self.timeout)
                    vm.time_abi.require_restore(
                        "N1 rollback detector release", online_cpus=1, generation=1
                    )
                    vm.send_line("stop")
                result = vm.wait(self.timeout)
                require_success(result)
                ready_ms = (
                    process.timing.get("restore_to_ack_ms")
                    or process.timing["restore_to_ungated_ready_ms"]
                )
                ready_to_exit_ms = (
                    time.perf_counter() - process.started
                ) * 1000 - ready_ms
            output = cold_output + result.output
            capture_profiles = profile_records(result.output)
            require_cow_m2_profiles(capture_profiles)
            if rollback:
                if b.path.exists():
                    raise RuntimeError("taken-over publication failure committed B")
            else:
                artifact_facts(b.path, case)
                destination = self.successor(b, directory / "unused-C", case, writes=0)
                with self.launch(
                    self.restore_command(b, case, destination),
                    f"{label}-B-restore",
                    trace_copy=traced,
                ) as restored:
                    vm = restored.vm
                    self.ready(restored, b, case)
                    vm.wait_for_line(EVIDENCE_END, self.timeout)
                    vm.time_abi.require_restore(
                        "N1 successor detector release", generation=2, online_cpus=1
                    )
                    vm.send_line("stop")
                    result = vm.wait(self.timeout)
                    require_success(result)
                successor_restore = {
                    **restored.timing,
                    "private_copy": private_copy_measurement(
                        self.output / f"{label}-B-restore.trace"
                    )
                    if traced
                    else None,
                }
                output += result.output
            require_unchanged(a.path, before)
            inventories = {"A": artifact_facts(a.path, case)}
            if b.path.exists():
                inventories["B"] = artifact_facts(b.path, case)
                require_independent(inventories)
            row = ordering_evidence(output, point, rollback=rollback)
            row.update(
                {
                    "case": label,
                    "restore": process.timing,
                    "successor_restore": successor_restore,
                    "cold_capture": cold_receipt,
                    "B_exists": b.path.exists(),
                    "artifacts": inventories,
                    "ready_to_capture_exit_ms": ready_to_exit_ms,
                    "capture_profiles": capture_profiles,
                    "private_copy": private_copy_measurement(
                        self.output / f"{label}-A-restore.trace"
                    )
                    if traced
                    else None,
                }
            )
            self.summary["ordering"].append(row)
            self.save()
            print(
                f"snapshot-chain {label}: preparation {row['preparation']['elapsed_us']} us",
                flush=True,
            )
        finally:
            pause.unlink(missing_ok=True)
        shutil.rmtree(directory)

    def dense_ram(self) -> None:
        case = ChainCase("none", "untiered")
        directory = self.root / "dense-1GiB"
        a, cold, _ = self.cold_capture(case, directory, "dense-1GiB-A", dense_mib=768)
        b = self.successor(a, directory / "B", case)
        exported = self.capture_successor(a, b, case, "dense-1GiB-B")
        if exported["artifacts"]["memory.bin"]["allocated_bytes"] < 768 << 20:
            raise RuntimeError(
                "the diagnostic guest did not densely write 75% of its RAM"
            )
        self.summary["dense_ram"] = {
            "memory_mib": 1024,
            "nonzero_written_mib": 768,
            "cold_capture": cold,
            "restored_capture": exported,
            "diagnostic_only": True,
        }
        self.save()
        print(
            f"snapshot-chain dense 1GiB capture: {exported['capture_ms']:.3f} ms",
            flush=True,
        )
        shutil.rmtree(directory)

    def run(self) -> None:
        try:
            self.save()
            for case in (
                ChainCase("none", "untiered"),
                ChainCase("ram", "workload-start"),
                ChainCase("scratch", "workload-start"),
            ):
                self.reusable(case)
            for case in (
                ChainCase("ram", "instance-checkpoint"),
                ChainCase("scratch", "instance-checkpoint"),
                ChainCase("scratch", "instance-checkpoint", "direct-claimed"),
            ):
                self.instances(case)
            self.ordering(ChainCase("none", "untiered"), "queued", rollback=False)
            for upper in ("ram", "scratch"):
                case = ChainCase(upper, "workload-start")
                for point in ("queued", "worker-entered"):
                    self.ordering(case, point, rollback=False)
                    self.ordering(case, point, rollback=True)
                self.ordering(case, "release-lock-held", rollback=False)
            self.dense_ram()
        except BaseException as error:
            self.summary.update(
                status="failed", error=f"{type(error).__name__}: {error}"
            )
            self.finish_fixture(error)
            raise
        self.summary["status"] = "passed"
        self.finish_fixture()


def require_in_place_memory(
    source: Mapping[str, Mapping[str, int]],
    successor: Mapping[str, Mapping[str, int]],
) -> None:
    keys = ("st_dev", "st_ino", "logical_bytes")
    if tuple(source["memory.bin"][key] for key in keys) != tuple(
        successor["memory.bin"][key] for key in keys
    ):
        raise RuntimeError("direct instance recapture changed the RAM inode or length")


def require_cow_m2_profiles(profiles: Sequence[Mapping[str, Any]]) -> None:
    phases = [record.get("phase") for record in profiles]
    if phases.count("memory_export_m2") != 1 or any(
        phase in ("memory_export_m2_failed", "memory_export_m1") for phase in phases
    ):
        raise RuntimeError(
            "copy-on-write recapture requires successful M2 without M1 fallback"
        )


def require_direct_rollback_cleanup(
    source: ChainArtifact,
    destination: ChainArtifact,
    case: ChainCase | None = None,
) -> dict[str, int]:
    require_file(source.path / "resume.claim", "spent rollback source")
    names = (
        ("memory.bin", "scratch.img")
        if case is not None and case.upper == "scratch"
        else ("memory.bin",)
    )
    links = {name: (source.path / name).stat().st_nlink for name in names}
    if (
        any(count != 1 for count in links.values())
        or destination.path.exists()
        or list(destination.path.parent.glob(f".{destination.path.name}.staging-*"))
    ):
        raise RuntimeError(
            "direct rollback did not remove and sync its staged RAM alias"
        )
    return links


def require_cold_rollback_cleanup(memory: Path, destination: Path) -> int:
    links = memory.stat().st_nlink
    if (
        links != 1
        or destination.exists()
        or list(destination.parent.glob(f".{destination.name}.staging-*"))
    ):
        raise RuntimeError("cold rollback left a successor or staged RAM alias")
    return links


def require_direct_aliases(
    path: Path, case: ChainCase, expected: int
) -> dict[str, int]:
    names = (
        ("memory.bin", "scratch.img") if case.upper == "scratch" else ("memory.bin",)
    )
    links = {name: (path / name).stat().st_nlink for name in names}
    if any(count != expected for count in links.values()):
        raise RuntimeError(
            f"wrong direct alias inventory: {links}, expected {expected}"
        )
    return links


def require_direct_capture_profiles(
    profiles: Sequence[Mapping[str, Any]],
    *,
    restored: bool,
    scratch: bool = False,
    captures: int = 1,
) -> None:
    phases = {str(record.get("phase")) for record in profiles}
    if any(phase.startswith("memory_export") for phase in phases):
        raise RuntimeError("direct instance capture used a memory exporter")
    if "mapped_memory_flush" in phases:
        raise RuntimeError("private instance capture used a shared RAM flush")
    memory_phase = "memory_overlay_in_place" if restored else "memory_copy_out_memfd"
    wrong_phase = "memory_copy_out_memfd" if restored else "memory_overlay_in_place"
    if wrong_phase in phases:
        raise RuntimeError("capture used the wrong RAM source engine")
    required = {memory_phase, "memory_handle_flush", "publication_memory"}
    if restored:
        required.add("direct_claimed_section_create")
    if scratch:
        required.add("publication_scratch")
        if restored:
            required.add("scratch_handle_flush")
    if not required <= phases:
        raise RuntimeError(
            "private instance capture lacks overlay/flush/link profiles: "
            + ", ".join(sorted(required - phases))
        )
    for phase in (
        memory_phase,
        "memory_handle_flush",
        "publication_memory",
    ):
        if sum(record.get("phase") == phase for record in profiles) != captures:
            raise RuntimeError(
                f"private instance flush/link profile count is wrong: {phase}"
            )


def retire_spent_instance(source: ChainArtifact) -> None:
    require_file(source.path / "resume.claim", "spent instance claim")
    shutil.rmtree(source.path)
    descriptor = os.open(
        source.path.parent, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0)
    )
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


class InstanceCheckpointChainRun(SnapshotChainRun):
    """Two-upper in-place continuation and publication-loss matrix."""

    single_process = False

    def save(self) -> None:
        (self.output / "instance-checkpoint-chain-summary.json").write_text(
            json.dumps(self.summary, indent=2) + "\n", encoding="utf-8"
        )

    def launch(
        self, command: list[str], label: str, *, trace_copy: bool = False
    ) -> ChainVm:
        if self.single_process:
            command = [*command, "--single-process"]
        process = super().launch(command, label, trace_copy=trace_copy)
        process.worker_process_required = not self.single_process
        return process

    def restore_command(
        self,
        source: ChainArtifact,
        case: ChainCase,
        destination: ChainArtifact | None = None,
        *,
        pause: Path | None = None,
    ) -> list[str]:
        return [
            *super().restore_command(source, case, destination, pause=pause),
            "--snapshot-memory-restore-mode",
            "direct-claimed",
        ]

    def capture_direct_successor(
        self,
        source: ChainArtifact,
        destination: ChainArtifact,
        case: ChainCase,
        label: str,
    ) -> dict[str, Any]:
        before = artifact_facts(source.path, case)
        with self.launch(
            self.restore_command(source, case, destination), label
        ) as process:
            vm = process.vm
            self.ready(process, source, case)
            resumed = ChainArtifact(
                source.path, source.generation, source.hop + 1, source.payloads
            )
            state = self.check(vm, resumed, case)
            vm.send_line("write")
            vm.wait_for_line(
                f"NVX-CHAIN-WRITTEN hop={resumed.hop} payloads={destination.payloads}".encode(),
                self.timeout,
            )
            if destination.path.exists():
                raise RuntimeError(
                    "the acknowledgement published an instance successor"
                )
            started = time.perf_counter()
            vm.send_line("capture")
            result = vm.wait(self.timeout)
            capture_ms = (time.perf_counter() - started) * 1000
            require_success(result)
        facts = artifact_facts(destination.path, case)
        require_in_place_memory(before, facts)
        if case.upper == "scratch":
            if tuple(
                before["scratch.img"][key]
                for key in ("st_dev", "st_ino", "logical_bytes")
            ) != tuple(
                facts["scratch.img"][key]
                for key in ("st_dev", "st_ino", "logical_bytes")
            ):
                raise RuntimeError("direct recapture changed the scratch inode")
            if destination.generation == source.generation:
                raise RuntimeError("scratch recapture reused its storage generation")
        aliases = require_direct_aliases(source.path, case, 2)
        require_direct_aliases(destination.path, case, 2)
        profiles = profile_records(result.output)
        require_direct_capture_profiles(
            profiles, restored=True, scratch=case.upper == "scratch"
        )
        return {
            "artifact": destination.path.name,
            "generation": destination.generation,
            "artifacts": facts,
            "memory_links_before_retirement": aliases["memory.bin"],
            "alias_links_before_retirement": aliases,
            "state_before_capture": state,
            "capture_ms": capture_ms,
            "profiles": profiles,
            "log": f"{label}.log",
            **process.timing,
        }

    def direct_chain(self, label: str, case: ChainCase | None = None) -> dict[str, Any]:
        case = case or ChainCase("ram", "instance-checkpoint")
        directory = self.root / label
        a, cold, _ = self.cold_capture(case, directory, f"{label}-A")
        require_direct_capture_profiles(
            cold["profiles"], restored=False, scratch=case.upper == "scratch"
        )
        if case.upper == "scratch":
            external = (directory / "source-scratch.img").stat()
            captured = (a.path / "scratch.img").stat()
            if (external.st_dev, external.st_ino) == (captured.st_dev, captured.st_ino):
                raise RuntimeError(
                    "cold external scratch was promoted into an instance"
                )
            cold["cold_external_scratch_inode"] = [external.st_dev, external.st_ino]
        b = self.successor(a, directory / "B", case)
        c = self.successor(b, directory / "C", case)
        row: dict[str, Any] = {
            "worker_mode": "single" if self.single_process else "worker",
            "upper": case.upper,
            "hops": [cold],
            "spent_refusals": [],
            "linked_successor_refusals": [],
            "retirements": [],
        }
        self.summary["chains"].append(row)
        for source, destination in ((a, b), (b, c)):
            row["hops"].append(
                self.capture_direct_successor(
                    source, destination, case, f"{label}-{destination.path.name}"
                )
            )
            row["spent_refusals"].append(
                self.claim_retry(source, case, f"{label}-{source.path.name}-spent")
            )
            refusal = f"{label}-{destination.path.name}-still-linked"
            self.refusal(destination, case, refusal, b"nlink == 1")
            if (destination.path / "resume.claim").exists():
                raise RuntimeError("a linked successor refusal claimed the successor")
            row["linked_successor_refusals"].append({"log": f"{refusal}.log"})
            retire_spent_instance(source)
            require_direct_aliases(destination.path, case, 1)
            row["retirements"].append(source.path.name)
            self.save()
        unused = self.successor(c, directory / "unused-D", case, writes=0)
        with self.launch(
            self.restore_command(c, case, unused), f"{label}-C-restore"
        ) as process:
            self.ready(process, c, case)
            state = self.check(
                process.vm,
                ChainArtifact(c.path, c.generation, c.hop + 1, c.payloads),
                case,
            )
            process.vm.send_line("stop")
            result = process.vm.wait(self.timeout)
            require_success(result)
        if unused.path.exists() or any(
            str(profile.get("phase")).startswith("memory_export")
            for profile in profile_records(result.output)
        ):
            raise RuntimeError(
                "a direct restore without capture published or exported RAM"
            )
        row["C_restore"] = {"state": state, **process.timing}
        row["spent_refusals"].append(self.claim_retry(c, case, f"{label}-C-spent"))
        self.save()
        shutil.rmtree(directory)
        return row

    def rollback_and_continue(
        self, label: str, case: ChainCase | None = None
    ) -> dict[str, Any]:
        case = case or ChainCase("ram", "instance-checkpoint")
        directory = self.root / f"{label}-rollback-retry"
        a, _, _ = self.cold_capture(case, directory, f"{label}-rollback-cold")
        b = self.successor(a, directory / "B", case)
        pause = directory / "publication.pause"
        pause.write_text("force failure after staging\n", encoding="ascii")
        try:
            with self.launch(
                self.restore_command(a, case, b, pause=pause), f"{label}-rollback-retry"
            ) as process:
                vm = process.vm
                self.ready(process, a, case)
                identity = pid_identity(vm.process.pid)
                if identity is None:
                    raise RuntimeError("rollback source has no process identity")
                vm.send_line("capture")
                vm.wait_for_line(b"NVX-CHAIN-ROLLBACK hop=1", self.timeout)
                vm.time_abi.require_restore(
                    "direct RAM publication rollback", online_cpus=1, generation=1
                )
                rollback_links = require_direct_rollback_cleanup(a, b, case)
                if pid_identity(vm.process.pid) != identity:
                    raise RuntimeError("publication rollback replaced or lost the VM")
                resumed = ChainArtifact(a.path, a.generation, 1, a.payloads)
                self.check(vm, resumed, case)
                pause.unlink()
                vm.send_line("write")
                vm.wait_for_line(b"NVX-CHAIN-WRITTEN hop=1 payloads=2", self.timeout)
                vm.send_line("capture")
                deadline = time.monotonic() + self.timeout
                while not pause.exists():
                    if vm.process.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError(
                            "retry did not stage its direct RAM successor"
                        )
                    time.sleep(0.005)
                staged_links = require_direct_aliases(a.path, case, 2)
                if b.path.exists():
                    raise RuntimeError(
                        "retry did not hold exactly one staged RAM alias"
                    )
                pause.unlink()
                result = vm.wait(self.timeout)
                require_success(result)
            require_in_place_memory(
                artifact_facts(a.path, case), artifact_facts(b.path, case)
            )
            profiles = profile_records(result.output)
            require_direct_capture_profiles(
                profiles, restored=True, scratch=case.upper == "scratch", captures=2
            )
            retired = self.claim_retry(a, case, f"{label}-rollback-A-spent")
            retire_spent_instance(a)
            unused = self.successor(b, directory / "unused-C", case, writes=0)
            with self.launch(
                self.restore_command(b, case, unused), f"{label}-rollback-B-restore"
            ) as restored:
                self.ready(restored, b, case)
                state = self.check(
                    restored.vm,
                    ChainArtifact(b.path, b.generation, 2, b.payloads),
                    case,
                )
                restored.vm.send_line("stop")
                require_success(restored.vm.wait(self.timeout))
            row = {
                "worker_mode": "single" if self.single_process else "worker",
                "upper": case.upper,
                "same_controller_pid": identity.pid,
                "same_controller_start_ticks": identity.start_ticks,
                "rollback_memory_links": rollback_links["memory.bin"],
                "retry_staged_memory_links": staged_links["memory.bin"],
                "rollback_alias_links": rollback_links,
                "retry_alias_links": staged_links,
                "A_retired": not a.path.exists(),
                "B_restore_state": state,
                "claim": retired,
                "profiles": profiles,
                "log": f"{label}-rollback-retry.log",
            }
        finally:
            pause.unlink(missing_ok=True)
        shutil.rmtree(directory)
        return row

    def kill_after_claim(
        self, label: str, case: ChainCase | None = None
    ) -> dict[str, Any]:
        case = case or ChainCase("ram", "instance-checkpoint")
        directory = self.root / f"{label}-claim-kill"
        a, _, _ = self.cold_capture(case, directory, f"{label}-kill-cold")
        b = self.successor(a, directory / "B", case)
        marker = directory / "after-claim.pause"
        command = [
            *self.restore_command(a, case, b),
            "--x-snapshot-restore-pause-after-claim",
            str(marker),
        ]
        try:
            with self.launch(command, f"{label}-kill-after-claim") as process:
                vm = process.vm
                deadline = time.monotonic() + self.timeout
                while not marker.exists():
                    if vm.process.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError(
                            "direct restore did not reach its after-claim pause"
                        )
                    time.sleep(0.005)
                require_file(a.path / "resume.claim", "durable claim before mapping")
                if b.path.exists() or any(
                    record.get("phase")
                    in (
                        "direct_claimed_section_create",
                        "cow_section_create",
                        "worker_launch",
                    )
                    for record in profile_records(vm.output)
                ):
                    raise RuntimeError(
                        "RAM mapping or worker launch preceded the claim pause"
                    )
                process.observe_children()
                killed = vm.process.pid
                vm.process.kill()
                result = vm.wait(self.timeout)
                if result.returncode != -9:
                    raise RuntimeError("the exact claimed controller was not killed")
            if b.path.exists():
                raise RuntimeError("kill after claim published B")
            retry = self.claim_retry(a, case, f"{label}-kill-A-spent")
            self.refusal(b, case, f"{label}-kill-B-absent")
            row = {
                "worker_mode": "single" if self.single_process else "worker",
                "upper": case.upper,
                "killed_controller_pid": killed,
                "claim": retry,
                "B_exists": False,
                "log": f"{label}-kill-after-claim.log",
            }
        finally:
            marker.unlink(missing_ok=True)
        shutil.rmtree(directory)
        return row

    def publication_fault(
        self, label: str, case: ChainCase, phase: str, target: str
    ) -> dict[str, Any]:
        directory = self.root / f"{label}-{phase}-{target}"
        prefix = directory.name
        a, _, _ = self.cold_capture(case, directory, f"{prefix}-A")
        b = self.successor(a, directory / "B", case, writes=0)
        marker = directory / "publication.pause"
        flag = {
            "mid-overlay": "--x-snapshot-memory-overlay-pause",
            "before-staging": "--x-snapshot-publish-pause-before-staging",
            "after-staging": "--x-snapshot-publish-pause",
            "after-rename": "--x-snapshot-publish-pause-after-rename",
        }[phase]
        command = [*self.restore_command(a, case, b), flag, str(marker)]
        committed = phase == "after-rename"
        try:
            with self.launch(command, prefix) as process:
                vm = process.vm
                self.ready(process, a, case)
                if phase == "mid-overlay":
                    vm.send_line("write")
                    vm.wait_for_line(
                        b"NVX-CHAIN-WRITTEN hop=1 payloads=2", self.timeout
                    )
                vm.send_line("capture")
                deadline = time.monotonic() + self.timeout
                while not marker.exists():
                    if vm.process.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError(f"publication did not reach {phase}")
                    time.sleep(0.005)
                links = require_direct_aliases(
                    a.path, case, 1 if phase in ("before-staging", "mid-overlay") else 2
                )
                staging = list(directory.glob(".B.staging-*"))
                if b.path.exists() != committed or len(staging) != (
                    1 if phase == "after-staging" else 0
                ):
                    raise RuntimeError(
                        "publication pause is at the wrong commit boundary"
                    )
                staged = artifact_facts(staging[0], case) if staging else None
                before = artifact_facts(a.path, case)
                if staged is not None:
                    require_in_place_memory(before, staged)
                    if (
                        case.upper == "scratch"
                        and before["scratch.img"]["st_ino"]
                        != staged["scratch.img"]["st_ino"]
                    ):
                        raise RuntimeError("staged direct scratch inode changed")
                if target == "worker":
                    if self.single_process or len(process.children) != 1:
                        raise RuntimeError(
                            "worker-loss case needs one exact remote VM worker"
                        )
                    victim = process.children[0]
                    if not signal_owned_pid(victim):
                        raise RuntimeError(
                            "the exact VM worker exited before its fault"
                        )
                    killed = victim.pid
                else:
                    killed = vm.process.pid
                    vm.process.kill()
                result = vm.wait(self.timeout)
                if result.returncode == 0:
                    raise RuntimeError("publication loss unexpectedly reported success")
            profiles = profile_records(process.vm.output)
            if any(
                str(record.get("phase")).startswith("memory_export")
                for record in profiles
            ):
                raise RuntimeError(
                    "direct publication-loss case used a memory exporter"
                )
            if b.path.exists() != committed:
                raise RuntimeError(
                    "publication loss crossed the canonical commit boundary"
                )
            retry = self.claim_retry(a, case, f"{prefix}-A-spent")
            after: dict[str, Any] | None = None
            if committed:
                after = artifact_facts(b.path, case)
                require_in_place_memory(before, after)
                if case.upper == "scratch":
                    if (
                        before["scratch.img"]["st_ino"]
                        != after["scratch.img"]["st_ino"]
                    ):
                        raise RuntimeError("committed scratch inode changed")
                self.refusal(b, case, f"{prefix}-B-linked", b"nlink == 1")
                retire_spent_instance(a)
                require_direct_aliases(b.path, case, 1)
                unused = self.successor(b, directory / "unused-C", case, writes=0)
                with self.launch(
                    self.restore_command(b, case, unused), f"{prefix}-B-restore"
                ) as restored:
                    self.ready(restored, b, case)
                    self.check(
                        restored.vm,
                        ChainArtifact(b.path, b.generation, 2, b.payloads),
                        case,
                    )
                    restored.vm.send_line("stop")
                    require_success(restored.vm.wait(self.timeout))
            else:
                self.refusal(b, case, f"{prefix}-B-absent")
            row = {
                "upper": case.upper,
                "worker_mode": "single" if self.single_process else "worker",
                "phase": phase,
                "target": target,
                "killed_pid": killed,
                "canonical_B": committed,
                "source_artifacts_at_pause": before,
                "source_alias_links_at_pause": links,
                "staging_at_pause": staged,
                "committed_artifacts": after,
                "generation_A": a.generation,
                "generation_B": b.generation,
                "claim": retry,
                "log": f"{prefix}.log",
                "profiles": profiles,
                "leftovers_after_exit": sorted(
                    path.name for path in directory.iterdir()
                ),
            }
        finally:
            marker.unlink(missing_ok=True)
        shutil.rmtree(directory)
        return row

    def run(self) -> None:
        self.summary.update(
            scenario="instance-checkpoint-chain",
            memory_restore_mode="direct-claimed",
            chains=[],
            kill_after_claim=[],
            rollback_and_continue=[],
            publication_faults=[],
        )
        try:
            self.save()
            for single in (True, False):
                self.single_process = single
                for case in (
                    ChainCase("ram", "instance-checkpoint"),
                    ChainCase("scratch", "instance-checkpoint", "direct-claimed"),
                ):
                    label = f"{'single' if single else 'worker'}-{case.upper}"
                    self.direct_chain(label, case)
                    self.summary["kill_after_claim"].append(
                        self.kill_after_claim(label, case)
                    )
                    self.summary["rollback_and_continue"].append(
                        self.rollback_and_continue(label, case)
                    )
                    for phase in (
                        "mid-overlay",
                        "before-staging",
                        "after-staging",
                        "after-rename",
                    ):
                        for target in (
                            ("controller",) if single else ("controller", "worker")
                        ):
                            self.summary["publication_faults"].append(
                                self.publication_fault(label, case, phase, target)
                            )
                            self.save()
                    self.save()
        except BaseException as error:
            self.summary.update(
                status="failed", error=f"{type(error).__name__}: {error}"
            )
            self.finish_fixture(error)
            raise
        self.summary["status"] = "passed"
        self.finish_fixture()


def cache_state(path: Path) -> dict[str, int] | None:
    """Unprivileged Linux cachestat; unavailable kernels report no counters."""
    bounds = (ctypes.c_uint64 * 2)(0, 0)
    counters = (ctypes.c_uint64 * 5)()
    libc = ctypes.CDLL(None, use_errno=True)
    libc.syscall.restype = ctypes.c_long
    with path.open("rb") as stream:
        result = libc.syscall(
            451, stream.fileno(), ctypes.byref(bounds), ctypes.byref(counters), 0
        )
    if result:
        code = ctypes.get_errno()
        if code in (
            errno.ENOSYS,
            errno.EOPNOTSUPP,
            errno.EINVAL,
            errno.EPERM,
            errno.EACCES,
        ):
            return None
        raise OSError(code, os.strerror(code))
    return dict(
        zip(
            ("resident", "dirty", "writeback", "evicted", "recently_evicted"),
            counters,
            strict=True,
        )
    )


def live_ram_observation(
    process: ChainVm, fallback: Path | None = None
) -> dict[str, Any]:
    worker = process.children[0].pid if process.children else process.vm.process.pid
    smaps = Path(f"/proc/{worker}/smaps").read_text()
    expected = fallback.stat() if fallback is not None else None
    major = cast(Callable[[int], int] | None, getattr(os, "major", None))
    minor = cast(Callable[[int], int] | None, getattr(os, "minor", None))
    if major is None or minor is None:
        raise RuntimeError("live RAM observation requires Linux device IDs")
    groups: dict[tuple[int, int, int], list[str]] = {}
    for section in re.split(r"(?m)^(?=[0-9a-f]+-[0-9a-f]+ )", smaps):
        if not section.splitlines():
            continue
        fields = section.splitlines()[0].split()
        if len(fields) < 5 or "-" not in fields[0]:
            continue
        device = tuple(int(value, 16) for value in fields[3].split(":"))
        inode = int(fields[4])
        if "memfd:guest-ram" in section.splitlines()[0] or (
            expected is not None
            and inode == expected.st_ino
            and device == (major(expected.st_dev), minor(expected.st_dev))
        ):
            groups.setdefault((device[0], device[1], inode), []).append(section)
    if len(groups) != 1:
        raise RuntimeError("cannot identify the complete live RAM backing")
    identity, sections = next(iter(groups.items()))
    fd_path = None
    fd_target = ""
    for candidate in Path(f"/proc/{worker}/fd").iterdir():
        try:
            metadata = candidate.stat()
            if (
                major(metadata.st_dev),
                minor(metadata.st_dev),
                metadata.st_ino,
            ) == identity:
                fd_path = candidate
                fd_target = os.readlink(candidate)
                break
        except FileNotFoundError:
            continue
    if fd_path is None:
        raise RuntimeError("live RAM descriptor is missing")
    counters = {
        key: sum(
            int(value)
            for section in sections
            for value in re.findall(rf"(?m)^{key}:\s+(\d+)", section)
        )
        for key in ("Rss", "Anonymous", "FilePmdMapped", "ShmemPmdMapped", "Swap")
    }
    flag_sets: list[set[str]] = []
    for section in sections:
        match = re.search(r"(?m)^VmFlags:\s*(.*)", section)
        if match is None:
            raise RuntimeError("live RAM smaps flags are missing")
        flag_sets.append(set(match[1].split()))
    flags = flag_sets[0].intersection(*flag_sets[1:])
    cache = cache_state(fd_path)
    return {
        "worker_pid": worker,
        "fd_path": str(fd_path),
        "fd_target": fd_target,
        "inode": identity[2],
        "device": list(identity[:2]),
        "permissions": sorted({section.split()[1] for section in sections}),
        "flags": sorted(flags),
        "memfd": fd_target.startswith("/memfd:"),
        "smaps_kib": counters,
        "cache": cache,
        "resident_bytes": None
        if cache is None
        else counters["Anonymous"] * 1024 + cache["resident"] * 4096,
    }


def capture_with_peak(
    process: ChainVm,
    live: Mapping[str, Any],
    destination: Path,
    timeout: float,
) -> tuple[OpenvmmProcessResult, float, dict[str, Any]]:
    """Observe cache without retaining the memfd after the worker exits."""
    stopped = threading.Event()
    samples: list[dict[str, Any]] = []
    errors: list[str] = []
    peak = 0
    started = time.perf_counter()

    def sample() -> None:
        nonlocal peak
        while not stopped.is_set():
            try:
                source_cache = cache_state(Path(live["fd_path"]))
                target_cache = cache_state(destination)
                if source_cache is not None and target_cache is not None:
                    resident = (
                        live["smaps_kib"]["Anonymous"] * 1024
                        + (source_cache["resident"] + target_cache["resident"]) * 4096
                    )
                    peak = max(peak, resident)
                    if len(samples) < 2048:
                        samples.append(
                            {
                                "elapsed_ms": (time.perf_counter() - started) * 1000,
                                "source_bytes": source_cache["resident"] * 4096,
                                "destination_bytes": target_cache["resident"] * 4096,
                                "resident_bytes": resident,
                            }
                        )
            except (FileNotFoundError, ProcessLookupError):
                break
            except OSError as error:
                errors.append(str(error))
                break
            stopped.wait(0.005)

    thread = threading.Thread(target=sample, name="cold-copy-peak")
    thread.start()
    try:
        started = time.perf_counter()
        process.vm.send_line("capture")
        result = process.vm.wait(timeout)
        elapsed = (time.perf_counter() - started) * 1000
    finally:
        stopped.set()
        thread.join()
    return (
        result,
        elapsed,
        {
            "peak_resident_bytes": peak,
            "samples": samples,
            "errors": errors,
            "gated": False,
        },
    )


def runtime_sample(process: ChainVm, ram: Path | None) -> dict[str, Any]:
    identities = [process.launcher_identity, *process.children]
    io: dict[str, dict[str, int]] = {}
    for identity in identities:
        if identity is None or pid_identity(identity.pid) != identity:
            raise RuntimeError("runtime-writeback source identity disappeared")
        values: dict[str, int] = {}
        for line in Path(f"/proc/{identity.pid}/io").read_text().splitlines():
            name, number = line.split(":")
            values[name] = int(number)
        stat = Path(f"/proc/{identity.pid}/stat").read_text().rsplit(")", 1)[1].split()
        values.update(
            minflt=int(stat[7]),
            majflt=int(stat[9]),
            utime_ticks=int(stat[11]),
            stime_ticks=int(stat[12]),
        )
        io[str(identity.pid)] = values
    result: dict[str, Any] = {"time": time.monotonic(), "io": io}
    sysconf = cast(Callable[[str], int] | None, getattr(os, "sysconf", None))
    result["clock_ticks"] = None if sysconf is None else sysconf("SC_CLK_TCK")
    if ram is not None:
        metadata = ram.stat()
        blocks = getattr(metadata, "st_blocks", None)
        if blocks is None:
            raise RuntimeError("runtime-writeback requires allocated-block counters")
        result["ram"] = {
            "inode": metadata.st_ino,
            "device": metadata.st_dev,
            "mtime_ns": metadata.st_mtime_ns,
            "blocks": blocks,
            "cache": cache_state(ram),
        }
    return result


def require_runtime_writeback(
    samples: Sequence[Mapping[str, Any]], *, private: bool, seconds: float
) -> int:
    if len(samples) < 2 or samples[-1]["time"] - samples[0]["time"] < seconds:
        raise RuntimeError("runtime-writeback dwell was too short")
    initial = samples[0]["io"]
    if not initial:
        raise RuntimeError("runtime-writeback process counters are missing")
    total = 0
    for pid, counters in initial.items():
        previous = counters["write_bytes"]
        for sample in samples[1:]:
            if set(sample["io"]) != set(initial):
                raise RuntimeError("runtime-writeback process counters are missing")
            current = sample["io"][pid]["write_bytes"]
            if current < previous:
                raise RuntimeError("runtime-writeback process counters reset")
            previous = current
        total += previous - counters["write_bytes"]
    if private:
        if total > 256 * 1024:
            raise RuntimeError(f"private RAM runtime writes exceed bound: {total}")
        if "ram" in samples[0]:
            before = samples[0]["ram"]
            for sample in samples:
                ram = sample["ram"]
                if any(
                    ram[key] != before[key]
                    for key in ("inode", "device", "mtime_ns", "blocks")
                ):
                    raise RuntimeError("private RAM inode changed during dwell")
                if ram["cache"] is not None and (
                    ram["cache"]["dirty"] or ram["cache"]["writeback"]
                ):
                    raise RuntimeError(
                        "private RAM has dirty/writeback page-cache pages"
                    )
    elif total <= 256 * 1024:
        raise RuntimeError(
            "shared RAM positive control did not exceed the writeback bound"
        )
    return total


class SnapshotPrivateRuntimeRun(InstanceCheckpointChainRun):
    """Private cold/restored writeback gate with same-job positive controls."""

    def save(self) -> None:
        (self.output / "snapshot-private-runtime-summary.json").write_text(
            json.dumps(self.summary, indent=2) + "\n", encoding="utf-8"
        )

    def runtime_cell(
        self,
        label: str,
        *,
        restored: bool,
        explicit: bool = False,
        memfd: bool = False,
        verify: bool = False,
    ) -> dict[str, Any]:
        directory = self.root / label
        case = ChainCase("ram", "instance-checkpoint")
        if restored:
            source, cold, _ = self.cold_capture(case, directory, f"{label}-seed")
            destination = self.successor(source, directory / "B", case)
            command = (
                [
                    *SnapshotChainRun.restore_command(self, source, case, destination),
                    "--x-snapshot-memory-export",
                    "verify",
                ]
                if verify
                else self.restore_command(source, case, destination)
            )
        else:
            directory.mkdir()
            source = ChainArtifact(directory / "A", new_generation(), 0, 1)
            destination = source
            command = self.cold_command(case, source)
            cold = {}
            if explicit:
                command[command.index("--memory") + 1] = (
                    f"size=128M,file={directory / 'explicit-ram'}"
                )
            if memfd:
                for flag in (
                    "--snapshot-destination",
                    "--snapshot-tier",
                    "--snapshot-generation-id",
                ):
                    offset = command.index(flag)
                    del command[offset : offset + 2]
        with self.launch(command, label) as process:
            vm = process.vm
            if restored:
                self.ready(process, source, case)
            else:
                vm.wait_for(BOOT_MARKER, self.timeout)
                script = self.script_factory(case.upper, case.tier, "none", 0)
                vm.send_bytes(
                    (
                        "cat >/run/nvx/snapshot-chain.sh <<'NVX_CHAIN_SCRIPT'\n"
                        + script
                        + "NVX_CHAIN_SCRIPT\nsh /run/nvx/snapshot-chain.sh\n"
                    ).encode()
                )
                vm.wait_for_line(COLD_READY, self.timeout)
                process.observe_children()
            ready_ms = (time.perf_counter() - process.started) * 1000
            ram = (
                None
                if memfd
                else source.path / "memory.bin"
                if restored
                else directory / "explicit-ram"
                if explicit
                else next(directory.glob(".openvmm-microvm-memory-*"))
            )
            ready_observation = runtime_sample(process, ram)
            ready_live_ram = live_ram_observation(process, ram)
            vm.send_line("write")
            hop, payloads = (1, 2) if restored else (0, 1)
            vm.wait_for_line(
                f"NVX-CHAIN-WRITTEN hop={hop} payloads={payloads}".encode(),
                self.timeout,
            )
            self.check(
                vm, ChainArtifact(source.path, source.generation, hop, payloads), case
            )
            live_ram = live_ram_observation(process, ram)
            worker = live_ram["worker_pid"]
            maps = Path(f"/proc/{worker}/smaps").read_text()
            ram_smaps = live_ram["smaps_kib"]
            if not explicit and not memfd:
                expected_permissions = "rw-p" if restored else "rw-s"
                if (
                    live_ram["permissions"] != [expected_permissions]
                    or "dc" not in live_ram["flags"]
                ):
                    raise RuntimeError("runtime RAM is not the original DONTFORK view")
                if not restored and not live_ram["memfd"]:
                    raise RuntimeError("automatic cold RAM is not memfd-backed")
            if ram_smaps["Swap"]:
                raise RuntimeError("invalid runtime fixture: guest RAM is swapped")
            seconds = 0.05 if verify or memfd else 75.0
            samples = [runtime_sample(process, ram)]
            start = time.monotonic()
            while time.monotonic() - start < seconds:
                time.sleep(min(1.0, max(0.0, seconds - (time.monotonic() - start))))
                samples.append(runtime_sample(process, ram))
            written = require_runtime_writeback(
                samples, private=not explicit, seconds=seconds
            )
            (self.output / f"{label}-smaps.txt").write_text(maps, encoding="utf-8")
            started = time.perf_counter()
            vm.send_line("stop" if memfd else "capture")
            result = vm.wait(self.timeout)
            require_success(result)
            capture_ms = (time.perf_counter() - started) * 1000
        profiles = profile_records(result.output)
        if not memfd:
            if verify:
                require_cow_m2_profiles(profiles)
                if not any(
                    record["phase"] == "memory_export_verify" for record in profiles
                ):
                    raise RuntimeError("M2 verify did not compare the paused VM")
            elif not explicit:
                require_direct_capture_profiles(profiles, restored=restored)
            if restored:
                if verify:
                    require_independent(
                        {
                            "A": artifact_facts(source.path, case),
                            "B": artifact_facts(destination.path, case),
                        }
                    )
                else:
                    require_in_place_memory(
                        artifact_facts(source.path, case),
                        artifact_facts(destination.path, case),
                    )
                retire_spent_instance(source)
            follow = self.successor(destination, directory / "unused-C", case, writes=0)
            with self.launch(
                self.restore_command(destination, case, follow), f"{label}-successor"
            ) as continued:
                self.ready(continued, destination, case)
                self.check(
                    continued.vm,
                    ChainArtifact(
                        destination.path,
                        destination.generation,
                        destination.hop + 1,
                        destination.payloads,
                    ),
                    case,
                )
                continued.vm.send_line("stop")
                require_success(continued.vm.wait(self.timeout))
        return {
            "label": label,
            "restored": restored,
            "explicit_shared": explicit,
            "memfd": memfd,
            "worker_mode": "single" if self.single_process else "worker",
            "write_bytes": written,
            "samples": samples,
            "cold_ready_ms": ready_ms if not restored else None,
            "ready_observation": ready_observation,
            "ready_live_ram": ready_live_ram,
            "live_ram": live_ram,
            "restore_timing": process.timing,
            "ram_smaps_kib": ram_smaps,
            "capture_ms": capture_ms,
            "profiles": profiles,
            "seed_capture": cold,
        }

    def cold_copy_loss(self, label: str, target: str) -> dict[str, Any]:
        directory = self.root / label
        directory.mkdir()
        case = ChainCase("ram", "instance-checkpoint")
        artifact = ChainArtifact(directory / "A", new_generation(), 0, 1)
        marker = directory / "copy.pause"
        command = [
            *self.cold_command(case, artifact),
            "--x-snapshot-memory-copy-pause",
            str(marker),
        ]
        try:
            with self.launch(command, label) as process:
                vm = process.vm
                vm.wait_for(BOOT_MARKER, self.timeout)
                script = self.script_factory(case.upper, case.tier, "none", 0)
                vm.send_bytes(
                    (
                        "cat >/run/nvx/snapshot-chain.sh <<'NVX_CHAIN_SCRIPT'\n"
                        + script
                        + "NVX_CHAIN_SCRIPT\nsh /run/nvx/snapshot-chain.sh\n"
                    ).encode()
                )
                vm.wait_for_line(COLD_READY, self.timeout)
                process.observe_children()
                vm.send_line("write")
                vm.wait_for_line(b"NVX-CHAIN-WRITTEN hop=0 payloads=1", self.timeout)
                vm.send_line("capture")
                deadline = time.monotonic() + self.timeout
                while not marker.exists():
                    if vm.process.poll() is not None or time.monotonic() > deadline:
                        raise RuntimeError("cold RAM did not reach mid-overlay pause")
                    time.sleep(0.005)
                if artifact.path.exists() or list(directory.glob(".A.staging-*")):
                    raise RuntimeError(
                        "cold snapshot published before overlay completed"
                    )
                if target == "worker":
                    if len(process.children) != 1 or not signal_owned_pid(
                        process.children[0]
                    ):
                        raise RuntimeError("cold fault requires one exact worker")
                else:
                    vm.process.kill()
                    for child in process.children:
                        signal_owned_pid(child)
                result = vm.wait(self.timeout)
                if result.returncode == 0:
                    raise RuntimeError("cold overlay loss reported success")
            if artifact.path.exists():
                raise RuntimeError("cold overlay loss published a snapshot")
            return {
                "label": label,
                "target": target,
                "worker_mode": "single" if self.single_process else "worker",
                "canonical_A": False,
            }
        finally:
            marker.unlink(missing_ok=True)

    def run(self) -> None:
        self.summary.update(
            scenario="snapshot-private-runtime", cells=[], cold_copy_faults=[]
        )
        try:
            for single in (True, False):
                self.single_process = single
                mode = "single" if single else "worker"
                for suffix, options in (
                    ("cold", {"restored": False}),
                    ("restored", {"restored": True}),
                    ("memfd", {"restored": False, "memfd": True}),
                    ("m2-verify", {"restored": True, "verify": True}),
                ):
                    self.summary["cells"].append(
                        self.runtime_cell(f"{mode}-{suffix}", **options)
                    )
                    self.save()
                for target in ("controller",) if single else ("controller", "worker"):
                    self.summary["cold_copy_faults"].append(
                        self.cold_copy_loss(f"{mode}-cold-loss-{target}", target)
                    )
                    self.save()
            self.single_process = True
            self.summary["cells"].append(
                self.runtime_cell("shared-positive", restored=False, explicit=True)
            )
            self.summary["status"] = "passed"
            self.finish_fixture()
        except BaseException as error:
            self.summary.update(
                status="failed", error=f"{type(error).__name__}: {error}"
            )
            self.finish_fixture(error)
            raise


def cold_memory_guest_script(script: str) -> str:
    original = "size=50%,mode=0755,nosuid,nodev"
    if script.count(original) != 1:
        raise RuntimeError("cold characterization RAM tmpfs recipe changed")
    return script.replace(original, "size=90%,mode=0755,nosuid,nodev")


def cold_footprint_results(rows: Sequence[Mapping[str, Any]]) -> list[dict[str, Any]]:
    results: list[dict[str, Any]] = []
    cells = {(row["worker_mode"], row["memory_mib"], row["dense_mib"]) for row in rows}
    for mode, memory_mib, dense_mib in sorted(cells):
        samples = [
            row
            for row in rows
            if (row["worker_mode"], row["memory_mib"], row["dense_mib"])
            == (mode, memory_mib, dense_mib)
        ]
        controls = [row for row in samples if row["control"]]
        captures = [row for row in samples if not row["control"]]
        if len(controls) < 3 or len(captures) != len(controls):
            raise RuntimeError("cold footprint requires >=3 complete matched trials")
        baseline = statistics.median(row["ready"]["resident_bytes"] for row in controls)
        measured = statistics.median(row["ready"]["resident_bytes"] for row in captures)
        limit = baseline + max(8 << 20, baseline * 0.05)
        if measured > limit:
            raise RuntimeError(
                f"cold Ready footprint exceeds memfd control: {measured} > {limit}"
            )
        for row in captures:
            cache = row["destination_ready_cache"]
            if (
                not row["ready"]["memfd"]
                or row["destination_ready_blocks"]
                or cache is None
                or any(cache[key] for key in ("resident", "dirty", "writeback"))
            ):
                raise RuntimeError(
                    "cold disk destination has pre-copy residency/allocation"
                )
        results.append(
            {
                "worker_mode": mode,
                "memory_mib": memory_mib,
                "dense_mib": dense_mib,
                "trials_per_arm": len(controls),
                "control_ready_bytes": baseline,
                "capture_ready_bytes": measured,
                "footprint_limit_bytes": limit,
                "capture_median_ms": statistics.median(
                    row["capture_ms"] for row in captures
                ),
                "peak_capture_bytes": max(
                    row["peak"]["peak_resident_bytes"] for row in captures
                ),
                "peak_gated": False,
            }
        )
    return results


class SnapshotColdMemoryRun(InstanceCheckpointChainRun):
    """Small footprint seal or separately requested full characterization."""

    def save(self) -> None:
        (self.output / "snapshot-cold-memory-summary.json").write_text(
            json.dumps(self.summary, indent=2) + "\n", encoding="utf-8"
        )

    def cold_cell(
        self, label: str, *, memory_mib: int, dense_mib: int, control: bool
    ) -> dict[str, Any]:
        directory = self.root / label
        directory.mkdir()
        case = ChainCase("ram", "instance-checkpoint")
        artifact = ChainArtifact(directory / "A", new_generation(), 0, 1)
        # The arm, not the runner's --memory-mib, selects its actual RAM size.
        command = self.cold_command(case, artifact, memory_mib=memory_mib)
        if control:
            for flag in (
                "--snapshot-destination",
                "--snapshot-tier",
                "--snapshot-generation-id",
            ):
                offset = command.index(flag)
                del command[offset : offset + 2]
        with self.launch(command, label) as process:
            vm = process.vm
            vm.wait_for(BOOT_MARKER, self.timeout)
            boot_ready_ms = (time.perf_counter() - process.started) * 1000
            process.observe_children()
            automatic = (
                None if control else next(directory.glob(".openvmm-microvm-memory-*"))
            )
            boot_resources = runtime_sample(process, automatic)
            boot = live_ram_observation(process, automatic)
            script = cold_memory_guest_script(
                self.script_factory(case.upper, case.tier, "none", dense_mib)
            )
            vm.send_bytes(
                (
                    "cat >/run/nvx/snapshot-chain.sh <<'NVX_CHAIN_SCRIPT'\n"
                    + script
                    + "NVX_CHAIN_SCRIPT\nsh /run/nvx/snapshot-chain.sh\n"
                ).encode()
            )
            vm.wait_for_line(COLD_READY, self.timeout)
            ready_ms = (time.perf_counter() - process.started) * 1000
            ready = live_ram_observation(process, automatic)
            ready_resources = runtime_sample(process, automatic)
            if ready["resident_bytes"] is None:
                raise RuntimeError(
                    "footprint gate requires cachestat, not RSS-only fallback"
                )
            if ready["smaps_kib"]["Swap"]:
                raise RuntimeError("cold characterization fixture is swapped")
            destination_cache = None if automatic is None else cache_state(automatic)
            destination_blocks = (
                0 if automatic is None else getattr(automatic.stat(), "st_blocks", None)
            )
            vm.send_line("write")
            vm.wait_for_line(b"NVX-CHAIN-WRITTEN hop=0 payloads=1", self.timeout)
            before_capture = live_ram_observation(process, automatic)
            if control:
                vm.send_line("stop")
                result = vm.wait(self.timeout)
                capture_ms, peak = None, {}
            else:
                assert automatic is not None
                result, capture_ms, peak = capture_with_peak(
                    process, before_capture, automatic, self.timeout
                )
            require_success(result)
        profiles = profile_records(result.output)
        allocated = None
        post_exit_cache = None
        if not control:
            require_direct_capture_profiles(profiles, restored=False)
            allocated = artifact_facts(artifact.path, case)["memory.bin"][
                "allocated_bytes"
            ]
            post_exit_cache = cache_state(artifact.path / "memory.bin")
            follow = self.successor(artifact, directory / "unused-B", case, writes=0)
            with self.launch(
                self.restore_command(artifact, case, follow), f"{label}-restore"
            ) as resumed:
                self.ready(resumed, artifact, case)
                self.check(
                    resumed.vm,
                    ChainArtifact(artifact.path, artifact.generation, 1, 1),
                    case,
                )
                resumed.vm.send_line("stop")
                require_success(resumed.vm.wait(self.timeout))
        row = {
            "label": label,
            "worker_mode": "single" if self.single_process else "worker",
            "memory_mib": memory_mib,
            "dense_mib": dense_mib,
            "control": control,
            "recorded_command": command,
            "boot_ready_ms": boot_ready_ms,
            "fixture_ready_ms": ready_ms,
            "boot": boot,
            "boot_resources": boot_resources,
            "ready": ready,
            "ready_resources": ready_resources,
            "before_capture": before_capture,
            "destination_ready_cache": destination_cache,
            "destination_ready_blocks": destination_blocks,
            "capture_ms": capture_ms,
            "allocated_bytes": allocated,
            "post_exit_cache": post_exit_cache,
            "profiles": profiles,
            "peak": peak,
        }
        shutil.rmtree(directory)
        return row

    def run(self, *, characterize: bool = False, cli_memory_mib: int = 128) -> None:
        recipes = ((128, 0), (1024, 0), (1024, 768)) if characterize else ((128, 0),)
        trials = 5 if characterize else 3
        self.summary.update(
            scenario="snapshot-cold-memory",
            characterization=characterize,
            cli_memory_mib=cli_memory_mib,
            trials_per_arm=trials,
            cells=[],
        )
        try:
            for single in (True, False):
                self.single_process = single
                mode = "single" if single else "worker"
                for memory_mib, dense_mib in recipes:
                    for trial in range(trials):
                        # Alternate the arm order to avoid a fixed cold/control bias.
                        for control in (
                            (False, True) if trial % 2 == 0 else (True, False)
                        ):
                            label = f"{mode}-{memory_mib}-{dense_mib}-{trial}-{'control' if control else 'capture'}"
                            self.summary["cells"].append(
                                self.cold_cell(
                                    label,
                                    memory_mib=memory_mib,
                                    dense_mib=dense_mib,
                                    control=control,
                                )
                            )
                            self.save()
            self.summary["results"] = cold_footprint_results(self.summary["cells"])
        except BaseException as error:
            self.summary.update(
                status="failed", error=f"{type(error).__name__}: {error}"
            )
            self.finish_fixture(error)
            raise
        self.summary["status"] = "passed"
        self.finish_fixture()


def ordering_evidence(output: bytes, point: str, *, rollback: bool) -> dict[str, Any]:
    output = collected_evidence(output)
    observations = {
        value["name"]: value
        for value in field_records(output, b"NVX-TIME-SUPPRESSION-OBS ")
    }
    original, before = observations["original"], observations["before-B"]
    final = observations["rollback-usable" if rollback else "after-B"]
    if before["record_present"] != "1" or before["rcu"] != "1":
        raise RuntimeError("B did not observe the original suppression")
    if any(before[name] not in ("0", "absent") for name in ("watchdog", "hung_task")):
        raise RuntimeError("B observed an enabled original detector")
    if final["record_present"] != "0" or final["restore_status"] != "ok":
        raise RuntimeError(
            "the guest reported usable before completing detector release"
        )
    if any(final[name] != original[name] for name in ("rcu", "watchdog", "hung_task")):
        raise RuntimeError("the successor did not restore the original detector values")
    # The unprefixed file body starts with owner=, which is part of its first field.
    preparations = [
        value
        for value in field_records(
            b"\n".join(
                b"file " + line for line in lines(output) if line.startswith(b"owner=")
            ),
            b"file ",
        )
        if "adopted" in value and value["owner"].startswith("1:")
    ]
    if not preparations:
        raise RuntimeError("the actual preparation evidence file was not read")
    preparation = preparations[-1]
    elapsed = int(preparation["elapsed_us"])
    adopted = point != "release-lock-held"
    if preparation["adopted"] != ("1" if adopted else "0"):
        raise RuntimeError(
            "the measured preparation did not have the required owner ordering"
        )
    if adopted and elapsed >= 150_000:
        raise RuntimeError("takeover waited for the deferred step-7 interval")
    if point == "queued" and not 0 <= int(preparation["ready_to_start_us"]) < 150_000:
        raise RuntimeError(
            "queued recapture was not requested immediately after readiness"
        )
    if point == "worker-entered" and ":running/" not in preparation["owner"]:
        raise RuntimeError("the captured worker was not running before takeover")
    events = [
        {"file_kind": kind, **value}
        for kind in ("hit", "done")
        for value in field_records(output, f"{kind}=".encode())
        if value.get("point") == point and value.get("owner", "").startswith("1:")
    ]
    expected = "superseded" if adopted else "released"
    hits = [event for event in events if event["file_kind"] == "hit"]
    done = [event for event in events if event.get("outcome") == expected]
    if (
        len(hits) != 1
        or len(done) != 1
        or hits[0].get("actor_pid") != done[0].get("actor_pid")
        or hits[0].get("owner") != done[0].get("owner")
    ):
        raise RuntimeError(
            "the real barrier actor did not confirm its owner disposition"
        )
    release_events = field_records(output, b"NVX-TIME-SUPPRESSION release ")
    if adopted and any(
        event["owner"].startswith("1:")
        and (not rollback or ":rollback" not in event["owner"])
        for event in release_events
    ):
        raise RuntimeError("a superseded worker released the taken-over detectors")
    releases = [
        value
        for value in field_records(
            b"\n".join(
                b"file " + line for line in lines(output) if line.startswith(b"owner=")
            ),
            b"file ",
        )
        if "record_present" in value
    ]
    if not releases:
        raise RuntimeError("the actual detector release evidence file was not read")
    release = releases[-1]
    gap = (int(final["monotonic_ns"]) - int(release["monotonic_ns"])) / 1000
    if (
        gap < 0
        or release["record_present"] != "0"
        or not release["owner"].startswith(final["generation"] + ":")
    ):
        raise RuntimeError("detector release occurred after the usable observation")
    if rollback and ":rollback" not in release["owner"]:
        raise RuntimeError(
            "rollback evidence needs its non-adoptable rollback release owner"
        )
    row: dict[str, Any] = {
        "preparation_source": "/run/nvx/time-test-preparation",
        "preparation": preparation,
        "original_detectors": original,
        "before_B": before,
        "final_observation": final,
        "barrier_files": events,
        "release_events": release_events,
        "detector_release": release,
        "release_to_usable_us": gap,
    }
    if not adopted:
        waiters = field_records(output, b"NVX-TIME-FLOCK-WAITER ")
        requests = field_records(output, b"released=")
        if not waiters or not requests:
            raise RuntimeError("releasing-first has no real blocked FLOCK waiter")
        waiter, request = waiters[-1], requests[-1]
        if waiter["pid"] != preparation["actor_pid"]:
            raise RuntimeError("the contended waiter is not B's preparation process")
        held = (int(request["requested_ns"]) - int(waiter["observed_ns"])) / 1000
        if held < 50_000 or elapsed < held:
            raise RuntimeError(
                "B's preparation did not cover its measured lock contention"
            )
        row.update(
            blocked_flock_waiter=waiter, release_request=request, contended_hold_us=held
        )
    return row


def run_snapshot_chain(
    executable: Path,
    kernel: Path,
    initrd: Path,
    backend: str,
    *,
    memory_mib: int,
    timeout: float,
    output_dir: Path,
    cpu_profile: str | None,
    script_factory: ScriptFactory,
) -> None:
    SnapshotChainRun(
        executable,
        kernel,
        initrd,
        backend,
        memory_mib=memory_mib,
        timeout=timeout,
        output_dir=output_dir,
        cpu_profile=cpu_profile,
        script_factory=script_factory,
    ).run()
