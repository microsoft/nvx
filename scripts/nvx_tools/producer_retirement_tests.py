"""Single-process consuming producer gates with distinct capture and retirement clocks."""

from __future__ import annotations

import json
import os
import select
import shutil
import statistics
import sys
import time
from pathlib import Path
from types import TracebackType
from typing import Any, cast

from . import snapshot_chain_tests as chains
from .openvmm_process import OpenvmmProcess, OpenvmmProcessResult


def monotonic_ns() -> int:
    if sys.platform != "linux":
        raise RuntimeError("raw producer retirement requires Linux")
    return time.clock_gettime_ns(time.CLOCK_MONOTONIC)


def upper_facts(directory: Path) -> dict[str, dict[str, int]]:
    result: dict[str, dict[str, int]] = {}
    for name in ("memory.bin", "scratch.img"):
        path = directory / name
        if name == "scratch.img" and not path.exists():
            continue
        metadata = path.lstat()
        result[name] = {
            "device": metadata.st_dev,
            "inode": metadata.st_ino,
            "length": metadata.st_size,
        }
    return result


def temporary_names(root: Path) -> list[str]:
    return sorted(
        str(path.relative_to(root))
        for path in root.rglob("*")
        if path.name.startswith(".openvmm-") or ".staging-" in path.name
    )


def check_record(
    data: bytes, directory: Path, pid: int, start_ticks: int, sent: int
) -> dict[str, Any]:
    if len(data) > 4096 or not data.endswith(b"\n") or data.count(b"\n") != 1:
        raise RuntimeError("sealed completion is not one bounded LF-framed record")
    value: object = json.loads(data)
    if not isinstance(value, dict):
        raise RuntimeError("sealed completion is not an object")
    report = cast(dict[str, Any], value)
    if (
        set(report) != {"event", "a_raw_mono_ns", "producer", "raw_directory", "uppers"}
        or report["event"] != "capture-sealed"
    ):
        raise RuntimeError("sealed completion has the wrong root shape")
    boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip().replace("-", "")
    if report["producer"] != {"pid": pid, "startTime": start_ticks, "boot": boot}:
        raise RuntimeError("sealed completion belongs to another producer")
    if any(
        type(report["producer"].get(key)) is not int for key in ("pid", "startTime")
    ):
        raise RuntimeError("sealed completion has invalid producer integers")
    timestamp = report["a_raw_mono_ns"]
    if (
        isinstance(timestamp, bool)
        or not isinstance(timestamp, int)
        or timestamp < sent
    ):
        raise RuntimeError("sealed completion predates this capture request")
    raw = directory.lstat()
    if report["raw_directory"] != {"device": raw.st_dev, "inode": raw.st_ino}:
        raise RuntimeError("sealed raw directory identity changed")
    if report["uppers"] != upper_facts(directory):
        raise RuntimeError("sealed upper identities or lengths changed")
    for identity in [report["raw_directory"], *report["uppers"].values()]:
        if any(type(value) is not int for value in identity.values()):
            raise RuntimeError("sealed completion has invalid identity integers")
    return report


class RetiringVm(chains.ChainVm):
    def __init__(
        self,
        vm: OpenvmmProcess,
        started: float,
        resources: Path,
        reader: int | None,
        pidfd: int,
    ) -> None:
        super().__init__(vm, started, resources)
        self.worker_process_required = False
        self.reader = reader
        self.pidfd = pidfd
        self.exit_verified = False
        self.identity = chains.pid_identity(vm.process.pid)
        if self.identity is None:
            raise RuntimeError("producer identity disappeared before guest input")

    def __enter__(self) -> RetiringVm:
        super().__enter__()
        return self

    def __exit__(
        self,
        kind: type[BaseException] | None,
        error: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        try:
            super().__exit__(kind, error, traceback)
        finally:
            self.exit_verified = bool(select.select([self.pidfd], [], [], 0)[0])
            if self.reader is not None:
                os.close(self.reader)
            os.close(self.pidfd)


class RawRetirementRun(chains.SnapshotChainRun):
    def __init__(self, *args: Any, completion: bool = True, **kwargs: Any) -> None:
        super().__init__(*args, **kwargs)
        self.completion = completion
        self.cells: list[dict[str, Any]] = []
        self.producers: list[RetiringVm] = []
        self.summary["cells"] = self.cells
        self.summary["completion"] = "sealed-pipe" if completion else "exit"

    def save(self) -> None:
        (self.output / "async-producer-retirement-summary.json").write_text(
            json.dumps(self.summary, indent=2) + "\n", encoding="utf-8"
        )

    def finish_fixture(self, error: BaseException | None = None) -> None:
        if (
            error is not None
            and "indeterminate_capture" in self.summary
            and self.producers
            and all(
                process.exit_verified and not process.children
                for process in self.producers
            )
        ):
            super().finish_fixture()
        else:
            super().finish_fixture(error)

    def restore_command(
        self,
        source: chains.ChainArtifact,
        case: chains.ChainCase,
        destination: chains.ChainArtifact | None = None,
        *,
        pause: Path | None = None,
    ) -> list[str]:
        command = super().restore_command(source, case, destination, pause=pause)
        if case.tier == "instance-checkpoint":
            command += ["--snapshot-memory-restore-mode", "direct-claimed"]
        elif destination is not None:
            command += ["--x-snapshot-memory-export", "verify"]
        return command

    def launch(
        self, command: list[str], label: str, *, trace_copy: bool = False
    ) -> RetiringVm:
        if sys.platform != "linux":
            raise RuntimeError("raw producer retirement requires Linux")
        if trace_copy:
            raise RuntimeError(
                "the sealed gate never adds a replacement tracing producer"
            )
        command = [word for word in command if word != "--single-process"] + [
            "--single-process"
        ]
        reader: int | None = None
        writer: int | None = None
        if self.completion and "--snapshot-destination" in command:
            reader, writer = os.pipe()
            command += ["--snapshot-completion-fd", str(writer)]
        (self.output / f"{label}.command.json").write_text(
            json.dumps(command, indent=2) + "\n", encoding="utf-8"
        )
        started = time.perf_counter()
        try:
            vm = OpenvmmProcess(
                command,
                self.output / f"{label}.log",
                environment={"OPENVMM_LOG": "off"},
                inherited_fds=() if writer is None else (writer,),
            )
        except BaseException:
            if reader is not None:
                os.close(reader)
            raise
        finally:
            if writer is not None:
                os.close(writer)
        pidfd: int | None = None
        try:
            pidfd = os.pidfd_open(vm.process.pid)
            process = RetiringVm(
                vm, started, self.output / f"{label}.resources.json", reader, pidfd
            )
            self.producers.append(process)
            return process
        except BaseException as error:
            vm.__exit__(type(error), error, error.__traceback__)
            if reader is not None:
                os.close(reader)
            if pidfd is not None:
                os.close(pidfd)
            raise

    def capture(
        self,
        process: RetiringVm,
        artifact: chains.ChainArtifact,
        case: chains.ChainCase,
        mode: str,
        *,
        retire: bool = True,
    ) -> dict[str, Any]:
        vm = process.vm
        sent = monotonic_ns()
        vm.send_line("capture")
        report: dict[str, Any] | None = None
        result: OpenvmmProcessResult | None = None
        exited: int | None = None
        if process.reader is not None:
            until = time.monotonic() + self.timeout
            while True:
                remaining = until - time.monotonic()
                if remaining <= 0:
                    self.summary["indeterminate_capture"] = {"mode": mode, "sent": sent}
                    self.save()
                    raise TimeoutError(
                        "capture is indeterminate before its sealed acknowledgement"
                    )
                ready, _, _ = select.select(
                    [process.reader, process.pidfd], [], [], remaining
                )
                if process.reader in ready:
                    data = os.read(process.reader, 4097)
                    if not data:
                        raise RuntimeError(
                            "qualified producer exited without a sealed acknowledgement"
                        )
                    assert process.identity is not None
                    report = check_record(
                        data,
                        artifact.path,
                        vm.process.pid,
                        process.identity.start_ticks,
                        sent,
                    )
                    break
                if process.pidfd in ready:
                    raise RuntimeError(
                        "qualified producer exited before its sealed acknowledgement"
                    )
            completed = monotonic_ns()
            before = upper_facts(artifact.path)
            names = temporary_names(self.root)
            if names:
                raise RuntimeError(
                    f"producer left pre-acknowledgement temporary names: {names}"
                )
        else:
            result = vm.wait(self.timeout)
            completed = exited = monotonic_ns()
            before = upper_facts(artifact.path)
        if (case.upper == "scratch") != ("scratch.img" in before):
            raise RuntimeError("paired-upper capture lost its scratch")
        row: dict[str, Any] = {
            "mode": mode,
            "completion": "sealed-pipe" if report is not None else "exit",
            "capture_start_mono_ns": sent,
            "capture_complete_mono_ns": completed,
            "a_raw_mono_ns": None if report is None else report["a_raw_mono_ns"],
            "producer_exit_observed_mono_ns": None,
            "capture_ms": (completed - sent) / 1e6,
            "retirement_ms": None,
            "retirement_from_a_raw_ms": None,
            "raw_exit_status": None,
            "sealed_record": report,
            "uppers_before_exit": before,
            "uppers_after_exit": None,
            "temporary_names_after_exit": None,
            "artifact": str(artifact.path),
            "next_restore_ms": None,
            "next_restore_admission_wait_ms": None,
            "capture_plus_next_restore_ms": None,
        }
        self.cells.append(row)
        self.save()
        if retire or result is not None:
            self.retire_producer(process, artifact, row, result=result, exited=exited)
        return row

    def retire_producer(
        self,
        process: RetiringVm,
        artifact: chains.ChainArtifact,
        row: dict[str, Any],
        *,
        result: OpenvmmProcessResult | None = None,
        exited: int | None = None,
    ) -> None:
        if row["producer_exit_observed_mono_ns"] is not None:
            return
        ready, _, _ = select.select([process.pidfd], [], [], self.timeout)
        if not ready:
            raise TimeoutError(
                "sealed producer exit remains unproved; fixture retained"
            )
        exited = monotonic_ns() if exited is None else exited
        if result is None:
            result = process.vm.wait(self.timeout)
        chains.require_success(result)
        after = upper_facts(artifact.path)
        if row["uppers_before_exit"] != after:
            raise RuntimeError(
                "producer teardown changed a published upper's length or inode"
            )
        if temporary_names(self.root):
            raise RuntimeError("producer exit left .openvmm temporary names")
        row.update(
            producer_exit_observed_mono_ns=exited,
            retirement_ms=(exited - row["capture_complete_mono_ns"]) / 1e6,
            retirement_from_a_raw_ms=None
            if row["a_raw_mono_ns"] is None
            else (exited - row["a_raw_mono_ns"]) / 1e6,
            raw_exit_status=result.returncode,
            uppers_after_exit=after,
            temporary_names_after_exit=[],
        )
        self.save()

    def cold(
        self,
        case: chains.ChainCase,
        directory: Path,
        label: str,
        *,
        memory_mib: int = 128,
        dense_mib: int = 0,
        restore_immediately: bool = False,
    ) -> tuple[chains.ChainArtifact, dict[str, Any]]:
        directory.mkdir()
        artifact = chains.ChainArtifact(directory / "A", chains.new_generation(), 0, 1)
        with self.launch(
            self.cold_command(case, artifact, memory_mib=memory_mib), label
        ) as process:
            vm = process.vm
            vm.wait_for(chains.BOOT_MARKER, self.timeout)
            script = self.script_factory(case.upper, case.tier, "none", dense_mib)
            vm.send_bytes(
                (
                    "cat >/run/nvx/snapshot-chain.sh <<'NVX_CHAIN_SCRIPT'\n"
                    + script
                    + "NVX_CHAIN_SCRIPT\nsh /run/nvx/snapshot-chain.sh\n"
                ).encode()
            )
            vm.wait_for_line(chains.COLD_READY, self.timeout)
            process.observe_children()
            if process.children:
                raise RuntimeError(
                    "sealed capture unexpectedly has another producer process"
                )
            vm.send_line("write")
            vm.wait_for_line(b"NVX-CHAIN-WRITTEN hop=0 payloads=1", self.timeout)
            resident = next(
                int(line.split()[1]) * 1024
                for line in Path(f"/proc/{vm.process.pid}/smaps_rollup")
                .read_text(encoding="ascii")
                .splitlines()
                if line.startswith("Rss:")
            )
            if dense_mib and resident < dense_mib * (1 << 20):
                raise RuntimeError(
                    "pilot RAM working set is not resident; sparse-address evidence refused"
                )
            row = self.capture(
                process, artifact, case, "ColdMemfd", retire=not restore_immediately
            )
            row["memory_mib"] = memory_mib
            row["guest_dense_mib"] = dense_mib
            row["source_rss_at_capture_bytes"] = resident
            if restore_immediately:
                self.next_restore(
                    artifact, case, f"{label}-next", row, retiring=process
                )
            self.save()
        return artifact, row

    def successor_capture(
        self,
        source: chains.ChainArtifact,
        case: chains.ChainCase,
        label: str,
        previous: dict[str, Any],
    ) -> tuple[chains.ChainArtifact, dict[str, Any]]:
        if sys.platform != "linux":
            raise RuntimeError("raw producer retirement requires Linux")
        destination = self.successor(source, source.path.parent / "B", case)
        with self.launch(
            self.restore_command(source, case, destination), label
        ) as process:
            self.ready(process, source, case)
            self.pair(previous, process)
            resumed = chains.ChainArtifact(
                source.path, source.generation, source.hop + 1, source.payloads
            )
            self.check(process.vm, resumed, case)
            process.vm.send_line("write")
            process.vm.wait_for_line(
                f"NVX-CHAIN-WRITTEN hop={destination.hop} payloads={destination.payloads}".encode(),
                self.timeout,
            )
            row = self.capture(
                process,
                destination,
                case,
                "D10" if case.tier == "instance-checkpoint" else "M2",
            )
        # Raw callers own A; its names are exit-only, never the managed Q1 exception.
        shutil.rmtree(source.path)
        descriptor = os.open(source.path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(descriptor)
        finally:
            os.close(descriptor)
        for name in upper_facts(destination.path):
            if (destination.path / name).stat().st_nlink != 1:
                raise RuntimeError(
                    "successor remains linked to its retired predecessor"
                )
        return destination, row

    def pair(
        self,
        previous: dict[str, Any],
        process: RetiringVm,
        *,
        admission_start_ns: int | None = None,
    ) -> None:
        ready = monotonic_ns()
        restore_ms = process.timing["restore_to_usable_ms"]
        previous["next_restore_launch_to_ready_ms"] = restore_ms
        previous["next_ready_mono_ns"] = ready
        previous["next_restore_ms"] = (
            restore_ms
            if admission_start_ns is None
            else (ready - admission_start_ns) / 1e6
        )
        previous["capture_plus_next_restore_ms"] = (
            previous["capture_ms"] + previous["next_restore_ms"]
        )
        previous["capture_start_to_next_ready_ms"] = (
            ready - previous["capture_start_mono_ns"]
        ) / 1e6
        self.save()

    def next_restore(
        self,
        source: chains.ChainArtifact,
        case: chains.ChainCase,
        label: str,
        previous: dict[str, Any],
        *,
        retiring: RetiringVm | None = None,
    ) -> None:
        requested = monotonic_ns()
        previous["next_restore_requested_mono_ns"] = requested
        if retiring is not None:
            self.retire_producer(retiring, source, previous)
            previous["next_restore_admission_wait_ms"] = (
                monotonic_ns() - requested
            ) / 1e6
        previous["next_restore_launch_mono_ns"] = monotonic_ns()
        with self.launch(self.restore_command(source, case), label) as process:
            self.ready(process, source, case)
            self.pair(
                previous,
                process,
                admission_start_ns=requested if retiring is not None else None,
            )
            resumed = chains.ChainArtifact(
                source.path, source.generation, source.hop + 1, source.payloads
            )
            self.check(process.vm, resumed, case)
            process.vm.send_line("stop")
            chains.require_success(process.vm.wait(self.timeout))
        if temporary_names(self.root):
            raise RuntimeError("restore/exit left .openvmm temporary names")


def run(
    executable: Path,
    kernel: Path,
    initrd: Path,
    backend: str,
    *,
    memory_mib: int,
    timeout: float,
    output_dir: Path,
    cpu_profile: str | None,
    script_factory: chains.ScriptFactory,
) -> None:
    gate = RawRetirementRun(
        executable,
        kernel,
        initrd,
        backend,
        memory_mib=memory_mib,
        timeout=timeout,
        output_dir=output_dir,
        cpu_profile=cpu_profile,
        script_factory=script_factory,
    )
    try:
        for case in (
            chains.ChainCase("scratch", "instance-checkpoint", "direct-claimed"),
            chains.ChainCase("scratch", "workload-start", "private-copy"),
        ):
            source, cold = gate.cold(case, gate.root / case.tier, f"{case.tier}-cold")
            successor, captured = gate.successor_capture(
                source, case, f"{case.tier}-capture", cold
            )
            gate.next_restore(successor, case, f"{case.tier}-restore", captured)
        gate.summary["status"] = "passed"
    except BaseException as error:
        gate.summary["status"] = "failed"
        gate.summary["error"] = str(error)
        gate.finish_fixture(error)
        raise
    else:
        gate.finish_fixture()


def pilot(
    old: Path,
    new: Path,
    kernel: Path,
    initrd: Path,
    *,
    memory_mib: int,
    dense_mib: int,
    timeout: float,
    output_dir: Path,
    script_factory: chains.ScriptFactory,
    old_revision: str,
    new_revision: str,
) -> None:
    if memory_mib <= 128 or not 0 < dense_mib < memory_mib:
        raise ValueError("pilot needs a real larger resident working set")
    output_dir.mkdir(parents=True, exist_ok=True)
    order = ("old", "new", "new", "old")
    rows: list[dict[str, Any]] = []

    def resident_script(
        upper: chains.Upper, tier: chains.Tier, barrier: str, dense: int
    ) -> str:
        script = script_factory(upper, tier, barrier, dense)
        dense_write = r'''    dd if=/dev/zero bs=1M count="$dense_mib" 2>/dev/null |
        tr '\000' Z >"$root/nvx-work/dense-RAM"'''
        if "size=50%,mode=0755" not in script or dense_write not in script:
            raise RuntimeError("pilot cannot raise the fixture's touched RAM limit")
        # Append bounded existing bytes, touching every page without a second large file.
        filled_write = r"""    dd if=/dev/zero bs=1M count=1 2>/dev/null |
        tr '\000' Z >"$root/nvx-work/dense-RAM"
    filled=1
    while [ "$filled" -lt "$dense_mib" ]; do
        amount=$filled
        remaining=$((dense_mib - filled))
        if [ "$amount" -gt "$remaining" ]; then amount=$remaining; fi
        dd if="$root/nvx-work/dense-RAM" bs=1M count="$amount" 2>/dev/null >>"$root/nvx-work/dense-RAM"
        filled=$((filled + amount))
    done"""
        return script.replace("size=50%,mode=0755", "size=100%,mode=0755").replace(
            dense_write, filled_write
        )

    for cohort in ("outside-wait", "back-to-back"):
        for index, build in enumerate(order):
            available = next(
                int(line.split()[1]) * 1024
                for line in Path("/proc/meminfo")
                .read_text(encoding="ascii")
                .splitlines()
                if line.startswith("MemAvailable:")
            )
            free = shutil.disk_usage(output_dir).free
            if available < memory_mib * (1 << 21) or free < (dense_mib + 2048) * (
                1 << 20
            ):
                raise RuntimeError(
                    "pilot cannot safely fit its resident RAM and output"
                )
            gate = RawRetirementRun(
                old if build == "old" else new,
                kernel,
                initrd,
                "kvm",
                memory_mib=128,
                timeout=timeout,
                output_dir=output_dir / cohort / f"{index}-{build}",
                cpu_profile="host",
                script_factory=resident_script,
                completion=build == "new",
            )
            gate.summary["memory_mib"] = memory_mib
            gate.summary["retirement_observation"] = cohort
            try:
                case = chains.ChainCase("ram", "workload-start")
                source, captured = gate.cold(
                    case,
                    gate.root / "resident",
                    f"pilot-{build}",
                    memory_mib=memory_mib,
                    dense_mib=dense_mib,
                    restore_immediately=cohort == "back-to-back",
                )
                if cohort == "outside-wait":
                    gate.next_restore(source, case, f"pilot-{build}-next", captured)
                captured.update(
                    build=build,
                    revision=old_revision if build == "old" else new_revision,
                    cohort=cohort,
                    order_index=index,
                    host_available_memory_bytes=available,
                    output_free_bytes_before_capture=free,
                )
                rows.append(captured)
                gate.summary["status"] = "passed"
            except BaseException as error:
                gate.summary["status"] = "failed"
                gate.summary["error"] = str(error)
                gate.finish_fixture(error)
                raise
            else:
                gate.finish_fixture()
            analysis: dict[str, Any] = {}
            for observed_cohort in ("outside-wait", "back-to-back"):
                cohort_rows = [row for row in rows if row["cohort"] == observed_cohort]
                cohort_analysis: dict[str, Any] = {}
                for metric in (
                    "capture_ms",
                    "retirement_ms",
                    "capture_plus_next_restore_ms",
                    "capture_start_to_next_ready_ms",
                ):
                    values = {
                        label: [
                            row[metric] for row in cohort_rows if row["build"] == label
                        ]
                        for label in ("old", "new")
                    }
                    if all(len(series) == 2 for series in values.values()):
                        medians = {
                            label: statistics.median(series)
                            for label, series in values.items()
                        }
                        cohort_analysis[metric] = {
                            "median_ms": medians,
                            "new_minus_old_ms": medians["new"] - medians["old"],
                            "signed_first_to_last_ms": {
                                label: series[-1] - series[0]
                                for label, series in values.items()
                            },
                        }
                analysis[observed_cohort] = cohort_analysis
            (output_dir / "retirement-pilot.json").write_text(
                json.dumps(
                    {
                        "diagnostic_only": True,
                        "order_per_cohort": order,
                        "rows": rows,
                        "analysis": analysis,
                        "backend": "kvm",
                        "cpu_profile": "host",
                        "kernel": str(kernel),
                        "initrd": str(initrd),
                        "configured_memory_mib": memory_mib,
                        "guest_resident_working_set_mib": dense_mib,
                        "largest_supported_memory_limit": None,
                        "limit_note": "NVX exposes no finite operational maximum; this is the largest exercised host-bounded size, not a theoretical u64 limit",
                    },
                    indent=2,
                )
                + "\n",
                encoding="utf-8",
            )
