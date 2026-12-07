"""Public CLI workload capture, activation-free restore, and outbound reconnects."""

from __future__ import annotations

import contextlib
import json
import os
import select
import shutil
import signal
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable, Generator
from pathlib import Path
from typing import Any

from . import nvx_cli
from .build_constants import BuildConstants
from .common import sha256_file
from .managed_exec_tests import bounded_text, load_workload_artifacts
from .sandbox_lifecycle_tests import (
    CONFIG,
    LOG,
    OUTCOME,
    RUNTIME,
    LifecycleAcceptance,
    Refusal,
    kill_openvmm,
    managed_report,
    openvmm_running,
    openvmm_threads_remain,
    read_runtime,
    recorded_pid,
    run_acceptance,
)
from .sandbox_proxy_tests import host_address

SCRIPTS = Path(__file__).with_name("microvm_test_scripts")
HOSTNAME = "nvx-workload-clone"
HOOK = (
    "d=/dev/shm/nvx-v9;a=$(cat $d/parent);b=$(cat $d/grandchild);"
    'sleep .02;test "$a $b" = "$(cat $d/parent) $(cat $d/grandchild)" || exit 1;'
    'printf \'%s %s\\n\' "$a" "$b" >$d/hook'
)
RESTORES_PER_UPPER = 10
NETWORK = [
    "--net",
    "192.0.2.2/24",
    "--network-profile",
    "portable",
    "--network-egress",
    "allow",
    "--network-ingress",
    "deny",
    "--host-loopback",
    "deny",
    "--network-egress-deny",
    "198.18.0.0/15:tcp",
]


def random_program() -> str:
    """A static x86-64 ELF using getrandom directly, without a device or a hash."""
    code = bytes.fromhex(
        "4883ec10b83e0100004889e7be1000000031d20f054883f810751d"
        "b801000000bf010000004889e6ba100000000f0531ffb83c0000000f05"
        "bf01000000b83c0000000f05"
    )
    elf = bytearray(120)
    elf[:7] = b"\x7fELF\x02\x01\x01"
    for offset, value in [(16, 2), (18, 62), (52, 64), (54, 56), (56, 1)]:
        struct.pack_into("<H", elf, offset, value)
    struct.pack_into("<I", elf, 20, 1)
    for offset, value in [
        (24, 0x400078),
        (32, 64),
        (80, 0x400000),
        (96, 120 + len(code)),
        (104, 120 + len(code)),
        (112, 4096),
    ]:
        struct.pack_into("<Q", elf, offset, value)
    struct.pack_into("<II", elf, 64, 1, 5)
    return "".join(f"\\{byte:03o}" for byte in elf + code)


class WorkloadSnapshotAcceptance(LifecycleAcceptance):
    evidence_prefix = "workload-snapshot-lifecycle-"

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        super().__init__(*args, **kwargs)
        self.store = self.root / "store"
        self.states: list[Path] = []
        self.samples: list[dict[str, Any]] = []
        self.frozen: tuple[int, int] | None = None
        self.cli_root: Path | None = None

    def run_cli(
        self,
        operation: str,
        *arguments: str,
        state: Path | None,
        root: Path | None = None,
    ) -> subprocess.CompletedProcess[bytes]:
        return super().run_cli(
            operation,
            *arguments,
            state=state,
            root=self.cli_root if root is None else root,
        )

    def provision_options(self, upper: str, hook: str) -> list[str]:
        options = [
            "--hypervisor",
            self.backend,
            "--layer",
            f"distro,{self.artifacts.distro},{self.artifacts.layer_uuid}",
            "--hostname",
            HOSTNAME,
            "--memory-mib",
            "256",
            "--workload-snapshots",
            f"--workload-snapshot-hook={hook}",
        ]
        if upper == "ram":
            options.extend(("--upper", "ram"))
        else:
            options.extend(("--scratch", str(self.scratch)))
        return options

    def use_state(self, name: str) -> Path:
        self.state = self.root / name
        if self.state not in self.states:
            self.states.append(self.state)
        return self.state

    def shell(self, script: str) -> bytes:
        return self.exec("/bin/sh", "--arg=-ec", f"--arg={script}").stdout

    def snapshot_path(self, name: str) -> Path:
        return self.store / "snapshots" / name.encode().hex()

    def snapshot_restore(
        self, name: str, *options: str
    ) -> subprocess.CompletedProcess[bytes]:
        command = nvx_cli.command_line(("snapshot", "restore"), root=self.cli_root)
        command.extend(
            (
                "--store-dir",
                str(self.store),
                "--state-dir",
                str(self.state),
                "--timeout",
                str(self.timeout),
                name,
                *options,
            )
        )
        result = subprocess.run(
            command,
            cwd=BuildConstants.REPO_ROOT,
            capture_output=True,
            timeout=2 * self.timeout + 30,
        )
        self.record("snapshot restore", result, state=self.state, expected=None)
        return result

    def require_success(self, result: subprocess.CompletedProcess[bytes]) -> None:
        if result.returncode:
            raise RuntimeError(
                f"workload operation failed: {bounded_text(result.stderr)}; "
                f"stdout={bounded_text(result.stdout)}"
            )

    def checkpoint(
        self, name: str, **kwargs: Any
    ) -> subprocess.CompletedProcess[bytes]:
        return self.invoke(
            "checkpoint",
            "--store-dir",
            str(self.store),
            name,
            state=self.state,
            **kwargs,
        )

    @contextlib.contextmanager
    def capture_producer(self) -> Generator[int | None, None, None]:
        if not sys.platform.startswith("linux"):
            yield None
            return
        runtime = read_runtime(self.state)
        pidfd = os.pidfd_open(recorded_pid(runtime))
        try:
            boot = (
                Path("/proc/sys/kernel/random/boot_id")
                .read_text()
                .strip()
                .replace("-", "")
            )
            if (
                boot != runtime["process"]["boot"]
                or not openvmm_threads_remain(runtime)
                or not openvmm_running(runtime, self.root.name)
            ):
                raise RuntimeError("capture producer changed while binding its pidfd")
            yield pidfd
        finally:
            os.close(pidfd)

    def retire_capture(self, pidfd: int | None) -> int:
        if pidfd is not None and not select.select([pidfd], [], [], self.timeout)[0]:
            raise TimeoutError("captured producer exit remains unproved")
        exited = time.monotonic_ns()
        if (self.state / RUNTIME).exists():
            self.invoke("stop", state=self.state)
        return exited

    def wait_guest(self, path: str) -> bytes:
        return self.shell(
            f"n=0;until test -s {path};do n=$((n+1));test $n -lt 500;"
            f"sleep .01;done;cat {path}"
        )

    def counters(self) -> tuple[int, int]:
        values = self.shell("cat /dev/shm/nvx-v9/parent /dev/shm/nvx-v9/grandchild")
        parent, child = (int(value) for value in values.split())
        return parent, child

    def progressing(self) -> tuple[int, int]:
        before = self.counters()
        time.sleep(0.05)
        after = self.counters()
        if any(end <= start for start, end in zip(before, after, strict=True)):
            raise RuntimeError(
                f"the detached tree stopped progressing: {before} -> {after}"
            )
        return after

    def controlled_failure(
        self,
        name: str,
        *,
        observe_return: Callable[[], None] | None = None,
        verify_usable: Callable[[], None] | None = None,
    ) -> None:
        """Pause only our VMM while host preflight runs, then fault guest publication."""
        if sys.platform == "win32":
            raise RuntimeError("the capture fault requires a POSIX host")
        runtime = read_runtime(self.state)
        pid = recorded_pid(runtime)
        plan = self.state / "capture-plan.json"
        before = plan.stat().st_mtime_ns
        if not openvmm_running(runtime, self.root.name):
            raise RuntimeError("the fault's owned VMM is not running")
        command = nvx_cli.command_line(("sandbox", "checkpoint"), root=self.cli_root)
        command.extend(
            (
                "--state-dir",
                str(self.state),
                "--store-dir",
                str(self.store),
                "--timeout",
                str(self.timeout),
                name,
            )
        )
        child: subprocess.Popen[bytes] | None = None
        os.kill(pid, signal.SIGSTOP)
        try:
            child = subprocess.Popen(
                command,
                cwd=BuildConstants.REPO_ROOT,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            deadline = time.monotonic() + self.timeout
            while True:
                # The durable rename probe is written and cleared before guest contact.
                with plan.open("rb") as stream:
                    modified = os.fstat(stream.fileno()).st_mtime_ns
                    value = json.load(stream)
                if modified != before and value["publication"] is None:
                    break
                if child.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError("checkpoint did not finish its host preflight")
                time.sleep(0.005)
            self.state.chmod(0o500)
            os.kill(pid, signal.SIGCONT)
            stdout, stderr = child.communicate(timeout=2 * self.timeout + 30)
            result = subprocess.CompletedProcess(
                command, child.returncode, stdout, stderr
            )
            if observe_return is not None:
                observe_return()
            self.record("checkpoint rollback", result, state=self.state, expected=1)
            if (
                result.returncode != 1
                or not Refusal("protocol", ("captured no snapshot",)).matches(stderr)
                or self.snapshot_path(name).exists()
            ):
                raise RuntimeError(
                    f"the capture fault did not roll back: {bounded_text(stderr)}"
                )
        finally:
            self.state.chmod(0o700)
            if openvmm_running(runtime, self.root.name):
                os.kill(pid, signal.SIGCONT)
            if child is not None and child.poll() is None:
                child.kill()
                child.communicate(timeout=10)
        if read_runtime(self.state)["process"] != runtime["process"]:
            raise RuntimeError("rollback changed the live source's process")
        if verify_usable is None:
            self.shell("printf usable >/tmp/nvx-rollback-usable")
            self.progressing()
        else:
            verify_usable()
        self.save_evidence(f"{name}-rollback.txt", result.stderr)

    def stop_clone(
        self, *, force: bool, unobserved: bool = False
    ) -> dict[str, object] | None:
        if sys.platform == "win32":
            raise RuntimeError("the forced-stop fixture requires a POSIX host")
        runtime = read_runtime(self.state)
        if unobserved:
            kill_openvmm(runtime, self.timeout, self.root.name)
            self.invoke(
                "stop", state=self.state, expected=1, refusal=Refusal("sandbox-exited")
            )
        elif force:
            os.kill(recorded_pid(runtime), signal.SIGSTOP)
            try:
                result = self.invoke("stop", "--timeout", "0.1", state=self.state)
                if b"forcibly terminated" not in result.stderr:
                    raise RuntimeError("the paused clone was not forcibly stopped")
            finally:
                if openvmm_running(runtime, self.root.name):
                    os.kill(recorded_pid(runtime), signal.SIGCONT)
        else:
            self.invoke("stop", state=self.state)
        if (self.state / RUNTIME).exists() or list(
            self.state.glob(".openvmm-private-scratch-*")
        ):
            raise RuntimeError("an exited clone retained runtime or private scratch")
        self.require_processes((), "after clone stop")
        self.copy_evidence(self.state / LOG, f"{self.state.name}-openvmm.log")
        self.copy_evidence(self.state / OUTCOME, f"{self.state.name}-outcome.json")
        return managed_report(self.state) if (self.state / OUTCOME).exists() else None

    def refuse_requests(self) -> None:
        self.use_state("refused")
        for options in [
            ["--network-ingress", "allow"],
            ["--host-loopback", "allow"],
            ["--host-loopback-forward", "tcp:12345:8080"],
        ]:
            self.invoke(
                "provision",
                *self.provision_options("ram", ""),
                "--net",
                "192.0.2.2/24",
                "--network-profile",
                "portable",
                *options,
                state=self.state,
                expected=1,
                refusal=Refusal("unsupported"),
            )
            if self.state.exists():
                raise RuntimeError("a refused provision created state")
        self.invoke(
            "provision",
            "--hypervisor",
            self.backend,
            "--layer",
            f"distro,{self.artifacts.distro},{self.artifacts.layer_uuid}",
            "--upper",
            "ram",
            state=self.state,
        )
        self.checkpoint(
            "disabled",
            expected=1,
            refusal=Refusal("unsupported", ("--workload-snapshots",)),
        )
        self.invoke("deprovision", state=self.state)

    def run(self) -> None:
        self.refuse_requests()
        for upper, hook in [("ram", ""), ("scratch", HOOK)]:
            self.frozen = None
            source = self.use_state(f"{upper}-source")
            self.scratch = self.root / f"{upper}.ext4"
            if upper == "scratch":
                shutil.copyfile(self.artifacts.scratch_template, self.scratch)
            self.invoke("provision", *self.provision_options(upper, hook), state=source)
            self.invoke("start", state=source)
            tree = (SCRIPTS / "workload-rooted-tree.sh.in").read_text(encoding="utf-8")
            placement = self.shell(tree.replace("@GETRANDOM@", random_program()))
            if placement != b"self=0::/nvx-workload\ninit=0::/\n":
                raise RuntimeError(f"wrong private cgroup placement: {placement!r}")
            self.shell("printf captured >/tmp/nvx-ws-upper")
            source_id = self.shell("cat /etc/machine-id").strip()
            source_pids = self.shell("cat /dev/shm/nvx-v9/*.pid")
            before_capture = self.progressing()
            self.controlled_failure(f"{upper}-failed")
            name = f"{upper}-ready"
            with self.capture_producer() as pidfd:
                self.checkpoint(name)
                self.retire_capture(pidfd)
            self.require_processes((), "successful capture ends its source")
            if (source / RUNTIME).exists():
                raise RuntimeError("successful capture left a live runtime")
            snapshot = self.snapshot_path(name)
            immutable = {
                str(path.relative_to(snapshot)): sha256_file(path)
                for path in snapshot.rglob("*")
                if path.is_file()
            }
            if (snapshot / "openvmm" / "scratch.img").exists() != (upper == "scratch"):
                raise RuntimeError(
                    "the snapshot has the wrong upper artifact inventory"
                )
            external_digest = sha256_file(self.scratch) if upper == "scratch" else None
            identities: set[bytes] = {source_id}
            entropy: set[bytes] = set()
            for index in range(RESTORES_PER_UPPER):
                clone = self.use_state(f"{upper}-c{index % 2}")
                started = time.monotonic_ns()
                if (clone / CONFIG).exists():
                    self.invoke("start", state=clone)
                else:
                    self.require_success(self.snapshot_restore(name))
                elapsed = (time.monotonic_ns() - started) / 1e6
                self.samples.append(
                    {
                        "upper": upper,
                        "clone": index % 2,
                        "restore": index,
                        "ready_ms": elapsed,
                    }
                )
                if not (clone / "capture-plan.json").is_file():
                    raise RuntimeError(
                        "a workload restore did not persist its successor plan"
                    )
                if self.shell("cat /tmp/nvx-ws-upper") != b"captured":
                    raise RuntimeError("the captured upper's state was lost")
                if self.shell("cat /dev/shm/nvx-v9/*.pid") != source_pids:
                    raise RuntimeError(
                        "the restored tree was restarted instead of resumed"
                    )
                identity = self.shell("cat /etc/machine-id").strip()
                random = self.exec("/tmp/nvx-v9-random").stdout
                if identity in identities or len(random) != 16 or random in entropy:
                    raise RuntimeError(
                        "clone identity or getrandom bytes were replayed"
                    )
                identities.add(identity)
                entropy.add(random)
                self.samples[-1].update(
                    machine_id=identity.decode("ascii"),
                    getrandom=random.hex(),
                    tree_pids=source_pids.decode("ascii").splitlines(),
                )
                if (
                    self.shell("cat /proc/sys/kernel/hostname").strip()
                    != HOSTNAME.encode()
                ):
                    raise RuntimeError("the captured hostname was not retained")
                if hook:
                    parent, child = map(
                        int, self.shell("cat /dev/shm/nvx-v9/hook").split()
                    )
                    frozen = (parent, child)
                    if self.frozen is not None and frozen != self.frozen:
                        raise RuntimeError(
                            "clones did not inherit the same frozen counters"
                        )
                    self.frozen = frozen
                    self.samples[-1]["frozen_counters"] = frozen
                    if any(
                        end < start
                        for start, end in zip(before_capture, frozen, strict=True)
                    ):
                        raise RuntimeError(
                            "the capture lost detached workload progress"
                        )
                else:
                    self.shell("test ! -e /dev/shm/nvx-v9/hook")
                self.samples[-1]["resumed_counters"] = self.progressing()
                self.shell(
                    "test ! -e /tmp/nvx-ws-private;"
                    f"printf clone-{index} >/tmp/nvx-ws-private;sync"
                )
                private = list(clone.glob(".openvmm-private-scratch-*"))
                if len(private) != (0 if upper == "ram" else 1):
                    raise RuntimeError(
                        "the clone has the wrong private scratch inventory"
                    )
                self.stop_clone(
                    force=index % 2 == 1, unobserved=upper == "scratch" and index == 2
                )
            for relative, digest in immutable.items():
                if sha256_file(snapshot / relative) != digest:
                    raise RuntimeError(f"restores changed snapshot artifact {relative}")
            if (
                external_digest is not None
                and sha256_file(self.scratch) != external_digest
            ):
                raise RuntimeError(
                    "paired restores modified the source's external scratch"
                )
            for state in [source, *(self.root / f"{upper}-c{i}" for i in range(2))]:
                self.invoke("deprovision", state=state)
        self.save_summary()

    def save_summary(self) -> None:
        medians = {
            upper: statistics.median(
                float(sample["ready_ms"])
                for sample in self.samples
                if sample["upper"] == upper
            )
            for upper in ("ram", "scratch")
            if any(sample["upper"] == upper for sample in self.samples)
        }
        summary = {
            "samples": self.samples,
            "restore_to_resumed_ready_p50_ms": medians,
            "references": {
                "V9_session_ram_empty_hook_ms": 36.8,
                "nvx1_raw_ram_ms": 55.02733902540058,
                "nvx1_raw_scratch_ms": 62.51982401590794,
                "timings_are_not_gates": True,
            },
        }
        (self.output_dir / f"{self.evidence_prefix}summary.json").write_text(
            json.dumps(summary, indent=2) + "\n",
            encoding="utf-8",
        )

    def clean_up(self) -> list[Exception]:
        errors: list[Exception] = []
        for state in self.states:
            self.state = state
            if state.exists():
                state.chmod(0o700)
            errors.extend(super().clean_up())
        self.state = next(
            (state for state in self.states if state.exists()), self.root / "state"
        )
        return errors


class EgressServer:
    """A bounded, test-owned TCP service bound to a genuine host-network address."""

    def __init__(self, address: str) -> None:
        self.socket = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.socket.bind((address, 0))
        self.socket.listen(8)
        self.socket.settimeout(0.2)
        self.address, self.port = self.socket.getsockname()
        self.stopped = threading.Event()
        self.connections: list[socket.socket] = []
        self.threads: list[threading.Thread] = []
        self.events: list[tuple[int, str]] = []
        self.lock = threading.Lock()
        self.thread = threading.Thread(target=self.accept, daemon=True)

    def __enter__(self) -> EgressServer:
        self.thread.start()
        return self

    def accept(self) -> None:
        while not self.stopped.is_set() and len(self.connections) < 8:
            try:
                connection, _ = self.socket.accept()
            except TimeoutError:
                continue
            except OSError:
                return
            self.connections.append(connection)
            thread = threading.Thread(
                target=self.serve,
                args=(connection, len(self.connections)),
                daemon=True,
            )
            self.threads.append(thread)
            thread.start()

    def serve(self, connection: socket.socket, identifier: int) -> None:
        connection.settimeout(0.2)
        data = bytearray()
        requests = 0
        with connection:
            while not self.stopped.is_set() and len(data) < 128 and requests < 8:
                try:
                    chunk = connection.recv(128 - len(data))
                    if not chunk:
                        return
                    data.extend(chunk)
                    while b"\n" in data and requests < 8:
                        end = data.index(b"\n")
                        line = bytes(data[:end])
                        del data[: end + 1]
                        requests += 1
                        text = line.decode("ascii")
                        with self.lock:
                            self.events.append((identifier, text))
                        connection.sendall(b"ack:" + line + b"\n")
                except TimeoutError:
                    continue
                except (OSError, UnicodeDecodeError):
                    return

    def __exit__(self, *_: object) -> None:
        self.stopped.set()
        self.socket.close()
        self.thread.join(timeout=2)
        for connection in self.connections:
            with contextlib.suppress(OSError):
                connection.shutdown(socket.SHUT_RDWR)
            connection.close()
        for thread in self.threads:
            thread.join(timeout=2)


class WorkloadEgressAcceptance(WorkloadSnapshotAcceptance):
    evidence_prefix = "workload-snapshot-egress-"

    def run(self) -> None:
        address = host_address()
        if address is None:
            raise RuntimeError("V11 needs a routed, non-loopback host IPv4 address")
        with EgressServer(address) as server:
            self.use_state("source")
            self.invoke(
                "provision",
                *self.provision_options("ram", ""),
                *NETWORK,
                state=self.state,
            )
            self.invoke("start", state=self.state)
            script = (SCRIPTS / "workload-egress-tree.sh.in").read_text(
                encoding="utf-8"
            )
            script = script.replace("@HOST@", server.address).replace(
                "@PORT@", str(server.port)
            )
            self.shell(script)
            self.wait_guest("/dev/shm/nvx-egress/open")
            with self.capture_producer() as pidfd:
                self.checkpoint("egress")
                self.retire_capture(pidfd)
            source_policy = managed_report(self.state)["network_policy"]
            captured = json.loads((self.state / CONFIG).read_text(encoding="utf-8"))[
                "workload"
            ]["projection"]["network"]
            source = self.state
            refused = self.use_state("refused-policy")
            result = self.snapshot_restore("egress", "--network-egress", "allow")
            if (
                not Refusal("unsupported", ("--network-egress",)).matches(result.stderr)
                or refused.exists()
            ):
                raise RuntimeError(
                    "a workload restore accepted a policy override or created state"
                )
            for index in range(2):
                self.use_state(f"clone-{index}")
                self.require_success(self.snapshot_restore("egress"))
                restored = json.loads(
                    (self.state / CONFIG).read_text(encoding="utf-8")
                )["workload"]["projection"]["network"]
                if restored != captured:
                    raise RuntimeError(
                        "restore changed the resolved original egress policy"
                    )
                self.shell("touch /dev/shm/nvx-egress/probe")
                self.wait_guest("/dev/shm/nvx-egress/new")
                evidence = self.shell(
                    "cat /dev/shm/nvx-egress/old /dev/shm/nvx-egress/reconnected /dev/shm/nvx-egress/new"
                )
                if evidence.splitlines() != [b"failed", b"reconnected", b"new"]:
                    raise RuntimeError(
                        f"captured flow did not fail and reconnect: {evidence!r}"
                    )
                self.save_evidence(f"clone-{index}.txt", evidence)
                report = self.stop_clone(force=False)
                if report is None or report["network_policy"] != source_policy:
                    raise RuntimeError(
                        "the restored endpoint applied a different network policy"
                    )
                self.invoke("deprovision", state=self.state)
            with server.lock:
                events = list(server.events)
            if [request for _, request in events] != [
                "open",
                "reconnect",
                "new",
                "reconnect",
                "new",
            ]:
                raise RuntimeError(f"outbound server observations differ: {events!r}")
            if len({identifier for identifier, _ in events}) != 5:
                raise RuntimeError("clones reused a captured host flow")
            self.save_evidence(
                "server.json",
                json.dumps(
                    {
                        "address": server.address,
                        "port": server.port,
                        "events": events,
                        "resolved_policy": captured,
                        "applied_policy": source_policy,
                    },
                    indent=2,
                ).encode(),
            )
            self.invoke("deprovision", state=source)
        self.require_processes((), "after egress clones")


def run_workload_snapshot(
    backend: str,
    *,
    egress: bool = False,
    timeout: float,
    output_dir: Path,
    cpu_profile: str | None = None,
) -> None:
    if backend != "kvm" or os.name != "posix":
        raise RuntimeError("workload snapshot acceptance currently requires Linux/KVM")
    artifacts = load_workload_artifacts()
    output_dir.mkdir(parents=True, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="nvx-ws-"))
    acceptance = WorkloadEgressAcceptance if egress else WorkloadSnapshotAcceptance
    run_acceptance(
        acceptance(
            backend,
            timeout=timeout,
            output_dir=output_dir,
            artifacts=artifacts,
            root=root,
            cpu_profile=cpu_profile,
        )
    )
