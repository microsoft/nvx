"""Managed, recapturable workload chains through the public sandbox CLI."""

from __future__ import annotations

import gzip
import hashlib
import json
import math
import random
import shutil
import statistics
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

from .build_constants import AlpineBuildConstants, BuildConstants, KernelBuildConstants
from .common import ScriptError, openvmm_binary_path, sha256_file
from .managed_exec_tests import load_workload_artifacts
from .sandbox_lifecycle_tests import (
    CONFIG,
    LOG,
    OUTCOME,
    RUNTIME,
    read_build_provenance,
    read_runtime,
    recorded_pid,
    run_acceptance,
)
from .workload_snapshot_tests import (
    HOSTNAME,
    SCRIPTS,
    WorkloadSnapshotAcceptance,
    random_program,
)

SCENARIO = "workload-snapshot-chain"
DIRECTORY = "/dev/shm/nvx-managed-chain"
UPPER = "/tmp/nvx-managed-chain"
MEMORY_MIB = 256
WARMUPS = 2
TIMED_RESTORES = 10
PAYLOAD_BYTES = 1024 * 1024
RESTORE_HOOK = (
    f"d={DIRECTORY};n=$(cat $d/restores);printf '%s\\n' \"$((n+1))\" >$d/restores"
)


def support_error(backend: str) -> str | None:
    if backend != "kvm" or not sys.platform.startswith("linux"):
        return (
            f"{SCENARIO} requires a Linux host with the kvm backend "
            f"(host={sys.platform}, backend={backend})"
        )
    return None


def validate_requirements(backend: str, *, timeout: float) -> None:
    reason = support_error(backend)
    if reason is not None:
        raise ScriptError(reason)
    if not math.isfinite(timeout) or timeout <= 0:
        raise ScriptError(f"{SCENARIO} requires a finite positive --timeout")
    if shutil.which("debugfs") is None:
        raise ScriptError(
            f"{SCENARIO} requires debugfs for read-only scratch inspection; "
            "provide it or select other scenarios with --scenario"
        )


def distribution(samples: list[float]) -> dict[str, Any]:
    return {
        "p50_ms": statistics.median(samples),
        "min_ms": min(samples),
        "max_ms": max(samples),
        "samples_ms": samples,
    }


def validate_restore_arguments(
    arguments: list[str], state: Path, upper: str, source: str, successor: str
) -> None:
    def option(name: str) -> str:
        values = [
            right
            for left, right in zip(arguments, arguments[1:], strict=False)
            if left == name
        ]
        if len(values) != 1:
            raise RuntimeError(f"managed restore needs exactly one {name}")
        return values[0]

    for forbidden in (
        "--snapshot-tier",
        "--memory",
        "--memory-capacity",
        "--restore-memory",
        "--restore-processors",
        "--restore-network-policy",
        "--restore-absent-scratch",
        "--restore-activation-record",
        "--kernel",
        "--initrd",
        "--cmdline",
        "--mount",
        "--mount-aggregate",
        "--mount-child",
        "--mount-owner",
        "--mount-deny",
        "--mount-allow",
        "--mount-write",
    ):
        if forbidden in arguments:
            raise RuntimeError(
                f"managed recapture rendered forbidden option {forbidden}"
            )
    if (
        option("--restore-snapshot") != str(state / "openvmm")
        or option("--snapshot-destination") != str(state / "openvmm-capture")
        or option("--restore-generation-id") != source
    ):
        raise RuntimeError(
            "managed recapture has the wrong input, output or source generation"
        )
    if upper == "ram":
        if "--snapshot-generation-id" in arguments:
            raise RuntimeError("RAM recapture must inherit its generation")
    elif option("--snapshot-generation-id") != successor:
        raise RuntimeError("scratch recapture did not render its reserved generation")


def rollback_proof(prepared: bytes, released: bytes) -> dict[str, Any]:
    preparation = dict(field.split("=", 1) for field in prepared.decode().split())
    release = dict(field.split("=", 1) for field in released.decode().split())
    if (
        preparation.get("adopted") != "1"
        or ":rollback" not in release.get("owner", "")
        or release.get("record_present") != "0"
        or release.get("frozen") != "1"
        or int(release["monotonic_ns"]) <= int(preparation["finished_ns"])
    ):
        raise RuntimeError(
            "managed rollback did not release time state before workload thaw"
        )
    return {"preparation": preparation, "release_while_workload_frozen": release}


def append_test_initramfs(original: bytes, init: str, observer: bytes) -> bytes:
    entry = '    exec /sbin/nvx-init "$@"'
    if init.count(entry) != 1:
        raise RuntimeError("cannot locate the managed initramfs entry point")
    init = init.replace(
        entry,
        "    /sbin/nvx-time test suppression-barrier arm queued 10000\n"
        "    /sbin/nvx-time test suppression-barrier arm release-lock-held 200\n"
        "    /bin/sh /sbin/nvx-chain-observer </dev/null >/dev/null 2>&1 &\n" + entry,
    )
    archive = bytearray()
    for name, data, mode in [
        ("init", init.encode(), 0o100755),
        ("sbin/nvx-chain-observer", observer, 0o100755),
        ("TRAILER!!!", b"", 0),
    ]:
        fields = [1, mode, 0, 0, 1, 0, len(data), 0, 0, 0, 0, len(name) + 1, 0]
        archive.extend(
            ("070701" + "".join(f"{field:08x}" for field in fields)).encode()
        )
        archive.extend(name.encode() + b"\0")
        archive.extend(b"\0" * (-len(archive) % 4))
        archive.extend(data)
        archive.extend(b"\0" * (-len(archive) % 4))
    return original + gzip.compress(bytes(archive), mtime=0)


class WorkloadChainAcceptance(WorkloadSnapshotAcceptance):
    evidence_prefix = f"{SCENARIO}-"

    def __init__(self, *args: Any, kernel: Path | None = None, **kwargs: Any) -> None:
        super().__init__(*args, **kwargs)
        self.kernel = kernel
        self.time_observer = False
        self.restores: list[dict[str, Any]] = []
        self.captures: list[dict[str, Any]] = []
        self.snapshots: dict[str, dict[str, Any]] = {}
        self.rollbacks: list[dict[str, Any]] = []
        self.identities: set[bytes] = set()
        self.entropy: set[bytes] = set()
        self.scratch_generations: set[str] = set()
        self.summaries: dict[str, Any] = {}
        self.clone_identities: list[dict[str, str]] = []
        self.actor_states: list[dict[str, Any]] = []

    def initial(self, upper: str, prefix: str) -> tuple[Path, dict[str, int]]:
        source = self.use_state(f"{prefix}-src")
        self.scratch = self.root / f"{prefix}.ext4"
        if upper == "scratch":
            shutil.copyfile(self.artifacts.scratch_template, self.scratch)
        options = self.provision_options(upper, RESTORE_HOOK)
        options[options.index("--memory-mib") + 1] = str(MEMORY_MIB)
        options.extend(("--processors", "1"))
        self.invoke("provision", *options, state=source)
        self.invoke("start", state=source)
        script = (SCRIPTS / "workload-chain-tree.sh.in").read_text(encoding="utf-8")
        self.shell(script.replace("@GETRANDOM@", random_program()))
        if self.time_observer:
            self.wait_guest("/run/nvx/time/chain-observer-ready")
        pids = {
            name: int(self.shell(f"cat {DIRECTORY}/{name}.pid"))
            for name in ("parent", "descendant")
        }
        self.identity()
        self.advance(1, "hop1", pids)
        return source, pids

    def identity(self) -> None:
        identity = self.shell("cat /etc/machine-id").strip()
        entropy = self.exec(f"{DIRECTORY}/random").stdout
        hostname = self.shell("cat /proc/sys/kernel/hostname").strip()
        if identity in self.identities or len(identity) != 32:
            raise RuntimeError("a managed clone replayed its machine identity")
        if entropy in self.entropy or len(entropy) != 16:
            raise RuntimeError("a managed clone replayed getrandom output")
        if hostname != HOSTNAME.encode():
            raise RuntimeError("a managed clone changed the captured hostname")
        self.identities.add(identity)
        self.entropy.add(entropy)
        self.clone_identities.append(
            {
                "state": self.state.name,
                "machine_id": identity.decode(),
                "getrandom": entropy.hex(),
                "hostname": hostname.decode(),
            }
        )

    def advance(self, hop: int, tag: str, pids: dict[str, int]) -> None:
        result = self.shell(
            f"d={DIRECTORY};"
            f"for a in parent descendant;do printf '%s %s\\n' {hop} {tag} >$d/$a.commands;done;"
            f"n=0;until grep -q '^{hop} {tag} ' $d/parent.done 2>/dev/null && "
            f"grep -q '^{hop} {tag} ' $d/descendant.done 2>/dev/null;do "
            "n=$((n+1));test $n -lt 500;sleep .01;done;"
            "cat $d/parent.done $d/descendant.done"
        )
        expected = [f"{hop} {tag} {pids[name]}".encode() for name in pids]
        if result.splitlines() != expected:
            raise RuntimeError(
                f"captured process state did not advance once: {result!r}"
            )
        self.actor_states.append(
            {
                "state": self.state.name,
                "operation": "advance",
                "actors": result.decode().splitlines(),
            }
        )

    def verify_state(self, hop: int, tag: str, pids: dict[str, int]) -> None:
        expected = [f"{hop} {tag} {pids[name]}".encode() for name in pids]
        observed = self.shell(
            f"cat {DIRECTORY}/parent.done {DIRECTORY}/descendant.done"
        )
        if observed.splitlines() != expected:
            raise RuntimeError(
                f"a restore lost its in-memory actor state: {observed!r}"
            )
        self.actor_states.append(
            {
                "state": self.state.name,
                "operation": "restored",
                "actors": observed.decode().splitlines(),
            }
        )
        upper = self.shell(f"cat {UPPER}/parent-counter {UPPER}/descendant-counter")
        if upper.splitlines() != [f"{hop} {tag}".encode()] * 2:
            raise RuntimeError("a restore lost its upper counters")
        for actor in pids:
            self.shell(
                f"for n in $(seq 1 {hop});do "
                f"test $(wc -c <{UPPER}/{actor}-$n) -eq {PAYLOAD_BYTES};done"
            )

    def restore(
        self, name: str, state: str, *, phase: str, upper: str, stage: str
    ) -> int:
        self.use_state(state)
        started = time.monotonic_ns()
        if (self.state / CONFIG).is_file():
            self.invoke("start", state=self.state)
        else:
            self.require_success(self.snapshot_restore(name))
        ready = time.monotonic_ns()
        self.restores.append(
            {
                "upper": upper,
                "stage": stage,
                "phase": phase,
                "ready_ms": (ready - started) / 1e6,
            }
        )
        return ready

    def check_plan(self, upper: str, source: str) -> str:
        plan = json.loads(
            (self.state / "capture-plan.json").read_text(encoding="utf-8")
        )
        live = plan["context"]["capture"]["disks"]["Live"]
        generation = bytes(live["generation_id"]).hex()
        previous = self.snapshots[source]["generation"]
        if (generation == previous) != (upper == "ram") or int(generation, 16) == 0:
            raise RuntimeError("a successor plan violated its upper's generation rule")
        if upper == "scratch":
            if generation in self.scratch_generations:
                raise RuntimeError("a scratch restart reused a successor reservation")
            self.scratch_generations.add(generation)
        private = list(self.state.glob(".openvmm-private-scratch-*"))
        if len(private) != (0 if upper == "ram" else 1):
            raise RuntimeError(
                "the restored upper has the wrong private scratch inventory"
            )
        if (self.state / "openvmm-capture").exists():
            raise RuntimeError("restore itself published its successor")
        pid = recorded_pid(read_runtime(self.state))
        arguments = [
            item.decode()
            for item in (Path("/proc") / str(pid) / "cmdline").read_bytes().split(b"\0")
            if item
        ]
        validate_restore_arguments(arguments, self.state, upper, previous, generation)
        self.restores[-1]["openvmm_argv"] = arguments
        view = self.state / "openvmm" / "memory.bin"
        source_memory = self.snapshot_path(source) / "openvmm" / "memory.bin"
        if (view.stat().st_dev, view.stat().st_ino) != (
            source_memory.stat().st_dev,
            source_memory.stat().st_ino,
        ):
            raise RuntimeError(
                "ordinary restore did not use its source's hard-linked view"
            )
        return generation

    def capture(self, name: str, *, upper: str, ready: int | None = None) -> None:
        with self.capture_producer() as pidfd:
            started = time.monotonic_ns()
            self.checkpoint(name)
            ended = time.monotonic_ns()
            self.captures.append(
                {
                    "upper": upper,
                    "name": name,
                    "capture_ms": (ended - started) / 1e6,
                    "ready_return_to_checkpoint_ms": None
                    if ready is None
                    else (started - ready) / 1e6,
                }
            )
            exited = self.retire_capture(pidfd)
            self.captures[-1]["retirement_ms"] = (exited - ended) / 1e6
        self.require_processes((), "managed capture terminates its source")
        if (self.state / RUNTIME).exists() or (
            self.state / "capture-plan.json"
        ).exists():
            raise RuntimeError("capture retained runtime or successor ownership")
        self.copy_evidence(self.state / LOG, f"{name}-openvmm.log")
        self.copy_evidence(self.state / OUTCOME, f"{name}-outcome.json")
        snapshot = self.snapshot_path(name)
        description = json.loads(
            (snapshot / "snapshot.json").read_text(encoding="utf-8")
        )
        files = {
            str(path.relative_to(snapshot)): {
                "device": path.stat().st_dev,
                "inode": path.stat().st_ino,
                "length": path.stat().st_size,
                "allocated": getattr(path.stat(), "st_blocks", 0) * 512,
            }
            for path in snapshot.rglob("*")
            if path.is_file()
        }
        if ("openvmm/scratch.img" in files) != (upper == "scratch"):
            raise RuntimeError("the successor has the wrong scratch artifact inventory")
        self.snapshots[name] = {
            "runtime": description["runtime"],
            "generation": bytes(
                description["capture"]["disks"]["Live"]["generation_id"]
            ).hex(),
            "files": files,
        }

    def fingerprint(self, name: str) -> dict[str, str]:
        root = self.snapshot_path(name)
        return {
            str(path.relative_to(root)): sha256_file(path)
            for path in root.rglob("*")
            if path.is_file()
        }

    def inspect_scratch(self, name: str, hop: int) -> None:
        import subprocess

        image = self.snapshot_path(name) / "openvmm" / "scratch.img"
        for actor in ("parent", "descendant"):
            for index in range(1, hop + 1):
                result = subprocess.run(
                    ["debugfs", "-R", f"cat /upper{UPPER}/{actor}-{index}", str(image)],
                    capture_output=True,
                    timeout=self.timeout,
                    check=True,
                )
                if result.stdout != b"X" * PAYLOAD_BYTES:
                    raise RuntimeError(
                        "private scratch writes are absent from the successor"
                    )

    def stop_and_deprovision(self) -> None:
        self.stop_clone(force=False)
        self.invoke("deprovision", state=self.state)

    def deprovision_sources(self) -> None:
        for state in self.states:
            if state.exists():
                self.invoke("deprovision", state=state)

    def immediate_chain(self, upper: str, prefix: str) -> None:
        _, pids = self.initial(upper, f"{prefix}i")
        names = [f"{prefix}-immediate-{stage}" for stage in "ABC"]
        self.capture(names[0], upper=upper)
        for index in (1, 2):
            ready = self.restore(
                names[index - 1],
                f"{prefix}i{index}",
                phase="immediate",
                upper=upper,
                stage="ABC"[index - 1],
            )
            self.capture(names[index], upper=upper, ready=ready)
        self.restore(names[2], f"{prefix}i3", phase="proof", upper=upper, stage="C")
        self.verify_state(1, "hop1", pids)
        if self.shell(f"cat {DIRECTORY}/restores").strip() != b"3":
            raise RuntimeError(
                "immediate A/B/C did not advance repair state exactly once per hop"
            )
        self.identity()
        self.stop_and_deprovision()

    def chain(self, upper: str, prefix: str) -> None:
        _, pids = self.initial(upper, prefix)
        names = {stage: f"{prefix}-{stage}" for stage in "ABC"}
        self.capture(names["A"], upper=upper)
        for hop, predecessor, stage in [(2, "A", "B"), (3, "B", "C")]:
            self.restore(
                names[predecessor],
                f"{prefix}{stage}",
                phase="work",
                upper=upper,
                stage=predecessor,
            )
            self.check_plan(upper, names[predecessor])
            self.verify_state(hop - 1, f"hop{hop - 1}", pids)
            self.identity()
            self.advance(hop, f"hop{hop}", pids)
            self.capture(names[stage], upper=upper)
            config = json.loads((self.state / CONFIG).read_text(encoding="utf-8"))
            if config["source_snapshot"] != names[predecessor]:
                raise RuntimeError("checkpoint rewrote the ended sandbox's source")
        for stage, name in names.items():
            if upper == "scratch":
                self.inspect_scratch(name, "ABC".index(stage) + 1)
        for relative in self.snapshots[names["A"]]["files"]:
            identities = {
                (
                    self.snapshots[name]["files"][relative]["device"],
                    self.snapshots[name]["files"][relative]["inode"],
                )
                for name in names.values()
            }
            if len(identities) != 3:
                raise RuntimeError(f"successor artifacts share an inode: {relative}")
        generations = [self.snapshots[name]["generation"] for name in names.values()]
        if len(set(generations)) != (1 if upper == "ram" else 3):
            raise RuntimeError(
                "A/B/C generations do not follow the upper's binding rule"
            )
        immutable = {name: self.fingerprint(name) for name in names.values()}
        branches: list[str] = []
        for index in range(2):
            self.restore(
                names["B"],
                f"{prefix}c{index}",
                phase="isolation",
                upper=upper,
                stage="B",
            )
            self.check_plan(upper, names["B"])
            self.verify_state(2, "hop2", pids)
            self.identity()
            self.shell(
                f"test ! -e {UPPER}/private;printf clone-{index} >{UPPER}/private"
            )
            self.advance(3, f"clone{index}", pids)
            branch = f"{prefix}-clone{index}"
            branches.append(branch)
            self.capture(branch, upper=upper)
        for index, name in enumerate(branches):
            self.restore(
                name,
                f"{prefix}v{index}",
                phase="isolation-proof",
                upper=upper,
                stage="branch",
            )
            self.verify_state(3, f"clone{index}", pids)
            if self.shell(f"cat {UPPER}/private") != f"clone-{index}".encode():
                raise RuntimeError("the two B clones were not isolated")
            self.identity()
            self.stop_and_deprovision()
        order = list("ABC") * (WARMUPS + TIMED_RESTORES)
        random.Random(0).shuffle(order)
        counts = dict.fromkeys("ABC", 0)
        for stage in order:
            self.restore(
                names[stage],
                f"{prefix}t{stage}",
                phase="warmup" if counts[stage] < WARMUPS else "timed",
                upper=upper,
                stage=stage,
            )
            counts[stage] += 1
            self.check_plan(upper, names[stage])
            self.verify_state(
                "ABC".index(stage) + 1, f"hop{'ABC'.index(stage) + 1}", pids
            )
            self.identity()
            self.stop_clone(force=False)
        for name, before in immutable.items():
            if self.fingerprint(name) != before:
                raise RuntimeError("a managed restore mutated its immutable source")
        self.deprovision_sources()
        shutil.rmtree(self.snapshot_path(names["A"]))
        self.restore(
            names["B"], f"{prefix}noA", phase="without-parent", upper=upper, stage="B"
        )
        self.verify_state(2, "hop2", pids)
        self.stop_and_deprovision()
        shutil.rmtree(self.snapshot_path(names["B"]))
        for branch in branches:
            shutil.rmtree(self.snapshot_path(branch))
        self.restore(
            names["C"], f"{prefix}noB", phase="without-parent", upper=upper, stage="C"
        )
        self.verify_state(3, "hop3", pids)
        self.stop_and_deprovision()
        self.summaries[upper] = {
            stage: distribution(
                [
                    float(sample["ready_ms"])
                    for sample in self.restores
                    if sample["upper"] == upper
                    and sample["stage"] == stage
                    and sample["phase"] == "timed"
                ]
            )
            for stage in "ABC"
        }

    def test_runtime(self, *, instrument: bool = True) -> Path:
        root = self.root / ("rollback-runtime" if instrument else "kernel-runtime")
        build = root / BuildConstants.BUILD_DIRECTORY_NAME
        build.mkdir(parents=True)
        original_binary = openvmm_binary_path()
        binary = root / original_binary.relative_to(BuildConstants.REPO_ROOT)
        binary.parent.mkdir(parents=True)
        binary.symlink_to(original_binary)
        kernel = KernelBuildConstants.BINARY_NAME
        (build / kernel).symlink_to(self.kernel or BuildConstants.BUILD_DIR / kernel)
        initramfs_name = AlpineBuildConstants.INITRAMFS_NAME
        if instrument:
            initramfs = append_test_initramfs(
                (BuildConstants.BUILD_DIR / initramfs_name).read_bytes(),
                (BuildConstants.REPO_ROOT / "guest/common/init").read_text(
                    encoding="utf-8"
                ),
                (SCRIPTS / "workload-chain-observer.sh.in").read_bytes(),
            )
            (build / initramfs_name).write_bytes(initramfs)
        else:
            initramfs = None
            (build / initramfs_name).symlink_to(
                BuildConstants.BUILD_DIR / initramfs_name
            )
        provenance = read_build_provenance()
        if self.kernel is not None:
            provenance[KernelBuildConstants.PROVENANCE_NAME] = json.loads(
                (
                    self.kernel.parent / KernelBuildConstants.DEBUG_PROVENANCE_NAME
                ).read_text(encoding="utf-8")
            )
        for name, record in provenance.items():
            if initramfs is not None and "initramfs_sha256" in record:
                record = {
                    **record,
                    "initramfs_sha256": hashlib.sha256(initramfs).hexdigest(),
                }
            (build / name).write_text(json.dumps(record), encoding="utf-8")
        return root

    def rollback(self, upper: str, prefix: str) -> None:
        _, pids = self.initial(upper, f"{prefix}rb")
        detectors = (
            "for p in /sys/module/rcupdate/parameters/rcu_cpu_stall_suppress "
            "/proc/sys/kernel/watchdog /proc/sys/kernel/hung_task_timeout_secs;do "
            'printf "%s=" "$p";if test -r "$p";then cat "$p";else echo absent;fi;done'
        )
        original_detectors = self.shell(detectors)
        if self.kernel is not None:
            for path in (
                "/proc/sys/kernel/watchdog",
                "/proc/sys/kernel/hung_task_timeout_secs",
            ):
                value = next(
                    line.split(b"=", 1)[1]
                    for line in original_detectors.splitlines()
                    if line.startswith(path.encode() + b"=")
                )
                if value == b"absent" or int(value) <= 0:
                    raise RuntimeError(
                        "the debug kernel did not enable its optional detector"
                    )
        source = f"{prefix}-rollback-A"
        self.capture(source, upper=upper)
        ready = self.restore(
            source, f"{prefix}rb1", phase="rollback", upper=upper, stage="A"
        )
        at_return: list[int] = []
        observed: dict[str, Any] = {}

        def verify_usable() -> None:
            state = self.shell("cat /run/nvx/time/state")
            after = self.shell(detectors)
            if b"restore_status=ok\n" not in state or after != original_detectors:
                raise RuntimeError(
                    "the adopted rollback returned before checks and detector release"
                )
            prepared = self.shell("cat /run/nvx/time/chain-preparation")
            released = self.shell("cat /run/nvx/time/chain-release")
            observed.update(rollback_proof(prepared, released))
            observed.update(
                state_after_rollback=state.decode(),
                original_detectors=original_detectors.decode(),
                released_detectors=after.decode(),
            )
            self.advance(2, "rollback", pids)

        started = time.monotonic_ns()
        self.controlled_failure(
            f"{prefix}-rollback-failed",
            observe_return=lambda: at_return.append(time.monotonic_ns()),
            verify_usable=verify_usable,
        )
        observed.update(
            upper=upper,
            ready_return_to_fault_ms=(started - ready) / 1e6,
            checkpoint_failure_ms=(at_return[0] - started) / 1e6,
            runtime_usable=True,
        )
        planned = json.loads((self.state / "capture-plan.json").read_text())["context"][
            "capture"
        ]["disks"]["Live"]["generation_id"]
        successor = f"{prefix}-rollback-B"
        self.capture(successor, upper=upper)
        if self.snapshots[successor]["generation"] != bytes(planned).hex():
            raise RuntimeError(
                "rollback changed its launch's reserved successor generation"
            )
        observed["later_checkpoint_succeeded"] = True
        self.rollbacks.append(observed)
        self.deprovision_sources()

    def run(self) -> None:
        if self.kernel is not None:
            self.cli_root = self.test_runtime(instrument=False)
        for upper, prefix in [("ram", "r"), ("scratch", "s")]:
            self.chain(upper, prefix)
            self.immediate_chain(upper, prefix)
            self.deprovision_sources()
        self.cli_root = self.test_runtime()
        self.time_observer = True
        for upper, prefix in [("ram", "r"), ("scratch", "s")]:
            self.rollback(upper, prefix)
        self.cli_root = None
        self.require_processes((), "after managed chains")
        summary = {
            "kernel": str(
                self.kernel
                or BuildConstants.BUILD_DIR / KernelBuildConstants.BINARY_NAME
            ),
            "resources": {"processors": 1, "memory_mib": MEMORY_MIB},
            "restore_to_resumed_ready": self.summaries,
            "restores": self.restores,
            "captures": self.captures,
            "artifacts": self.snapshots,
            "rollback": self.rollbacks,
            "distinct_machine_ids": len(self.identities),
            "distinct_entropy_samples": len(self.entropy),
            "clone_identities": self.clone_identities,
            "actor_states": self.actor_states,
            "timings_are_not_gates": True,
        }
        (self.output_dir / f"{self.evidence_prefix}summary.json").write_text(
            json.dumps(summary, indent=2) + "\n", encoding="utf-8"
        )


def run_workload_snapshot_chain(
    backend: str,
    *,
    timeout: float,
    output_dir: Path,
    cpu_profile: str | None = None,
    kernel: Path | None = None,
) -> None:
    validate_requirements(backend, timeout=timeout)
    artifacts = load_workload_artifacts()
    output_dir.mkdir(parents=True, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="nvx-wsc-"))
    run_acceptance(
        WorkloadChainAcceptance(
            backend,
            timeout=timeout,
            output_dir=output_dir,
            artifacts=artifacts,
            root=root,
            cpu_profile=cpu_profile,
            kernel=kernel,
        )
    )
