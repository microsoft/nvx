"""Shared helpers for the microVM scenario harness unit tests."""

import json
import os
import shutil
import socket
import tempfile
from pathlib import Path
from typing import Any

from nvx_tools import microvm_tests, nvx_cli, time_abi

FAKE_NVX = Path("nvx")
CliResult = tuple[int, bytes, bytes]


def posix_shell() -> str | None:
    shell = shutil.which("sh")
    if shell is None:
        git = shutil.which("git")
        git_shell = Path(git).parent.parent / "bin" / "sh.exe" if git else None
        if git_shell is not None and git_shell.is_file():
            shell = str(git_shell)
    return shell


def warp_probe_output(cpus: int, *, offset_ns: int = 40) -> bytes:
    """Return the console output of the idle-inducing warp schedule, which
    reads reference time."""
    pairs = cpus * (cpus - 1) // 2
    probe_round = (
        f"NVX-TIME-PROBE warp max_backward_cycles=0 max_backward_ns=0 "
        f"max_abs_offset_ns={offset_ns} pairs={pairs} verdict=PASS bound_ns=1000\r\n"
        "NVX-TIME-PROBE warp-detail max_abs_offset_cycles=0.4 "
        "max_uncertainty_ns=30 max_skew_bound_ns=50 total_warps=0 "
        f"inconsistent_pairs=0 stalled_pairs=0 cpus=0-{cpus - 1} duration_ms=100 "
        "clock=reference tsc_hz=10000000 tsc_hz_source=reference-time "
        "conclusive=1\r\n"
    )
    return (probe_round * time_abi.warp_rounds(cpus) + "NVX-WARP-PROBE-OK\r\n").encode()


def restore_status_output(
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


def compile_egress_policy(policy: dict[str, object]) -> nvx_cli.EgressRules:
    """Compiles an egress policy with nvx, as nvx run compiles its
    --network-egress-policy-file."""
    with tempfile.TemporaryDirectory(prefix="nvx-egress-policy-") as temporary:
        path = Path(temporary) / "policy.json"
        path.write_text(json.dumps(policy), encoding="utf-8")
        return nvx_cli.compile_egress_policy(path)


def probe_environment(probe_dir: Path) -> dict[str, str]:
    """Return the environment of a run of an egress script in the host's
    shell, which then keeps its probes' results in `probe_dir`.

    The scripts keep the results in TMPDIR, or else in /tmp, which is private
    to a guest but shared on the host: runs there at once would delete and
    overwrite each other's results (#1007)."""
    return {**os.environ, "TMPDIR": str(probe_dir)}


def guest_script_result(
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


class RecordedSockets:
    """Create real sockets, through ``socket_type``, that record each bind."""

    def __init__(self) -> None:
        self.bound: list[tuple[socket.socket, Any]] = []
        bound = self.bound

        class Recorded(socket.socket):
            def bind(self, address: Any, /) -> None:
                super().bind(address)
                bound.append((self, address))

        self.socket_type = Recorded


# The nvx that a scenario runs, in place of the one that nvx_cli finds or
# builds, where the test compiles no egress policy, and the start of the
# command line of the scenario's public runs.
FAKE_PUBLIC_RUN = [os.fspath(FAKE_NVX), "--root", os.fspath(nvx_cli.ROOT), "run"]


# OpenVMM's warning of a cold boot whose --cpu-profile auto falls back to a
# host profile (openvmm_core's cpu_profile host_profile_warning), on stderr.
FALLBACK_WARNING = (
    "   0.012345s  WARN openvmm_core::worker::dispatch::cpu_profile: "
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


class ExitingProcess:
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


def scenario_runners() -> list[str]:
    """Return the names of the microVM test module's run_* functions, among
    them every scenario function that its runner calls."""
    return [
        name
        for name, value in vars(microvm_tests).items()
        if name.startswith("run_") and callable(value)
    ]


def read_report(path: Path) -> list[dict[str, Any]]:
    """Return the records of a scenario duration report, in order."""
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]
