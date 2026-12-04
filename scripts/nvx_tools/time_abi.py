"""Harness checks of the NVX time ABI v2 guest obligations.

A conforming guest reports each conformance check with an ``NVX-TIME-ABI``
marker and each runtime violation with an ``NVX-TIME-ABI-VIOLATION`` event, and
fails with the power-off statuses 193 (conformance), 194 (runtime violation),
and 195 (restore repair). doc/design/3.2-clock-and-time.md describes these
guest obligations and the 1 us cross-CPU skew bound that the warp probe checks,
and doc/design/2.2-cpu-and-topology.md the CPU generations named in reports.
"""

from __future__ import annotations

import json
import re
import urllib.parse
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import cast

MARKER_PREFIX = "NVX-TIME-ABI: "
VIOLATION_PREFIX = "NVX-TIME-ABI-VIOLATION: "
REPORT_ONLY_PREFIX = "NVX-TIME-REPORT"
# OpenVMM's exit message leads with the time ABI code that its error chain
# carries: "fatal error: [E_CODE] <outermost context>".
OPENVMM_FATAL_PREFIX = "fatal error: "
OPENVMM_FATAL_CODE_PREFIX = f"{OPENVMM_FATAL_PREFIX}[E_"
ABI_VERSION = "1"
STATUS_CLASSES: Mapping[int, str] = {
    193: "conformance",
    194: "runtime violation",
    195: "restore repair",
}
LAPIC_HZ: Mapping[str, int] = {
    "kvm": 1_000_000_000,
    "mshv": 200_000_000,
    "whp": 200_000_000,
}
MIN_TSC_HZ = 500_000_000
MAX_TSC_HZ = 10_000_000_000
# Each backend has a CPU-time (cpu_us) budget per phase (boot, capture, and
# restore): a base plus an increment per additional online CPU, in
# microseconds, held per sample. Each budget is at least 1.2 times the largest
# sample from all fleet validation (bare metal and Azure, production and debug
# kernels). Triaged outliers don't count, and neither does the first capture
# after a rolled-back capture, which is exempt and which CI never makes. This
# table is the one place the harness reads them. The checks' wall time
# (elapsed_us) has no budget. CI reports both and gates on neither: the
# performance gate is the A/B comparison outside CI.
CHECK_CPU_BUDGET_US: Mapping[str, Mapping[str, tuple[int, int]]] = {
    "kvm": {"boot": (6_000, 2_000), "capture": (1_500, 400), "restore": (7_000, 2_000)},
    "mshv": {"boot": (3_000, 1_000), "capture": (1_000, 400), "restore": (2_500, 500)},
    "whp": {
        "boot": (25_000, 1_500),
        "capture": (1_200, 400),
        "restore": (35_000, 6_000),
    },
}
WARP_BOUND_NS = 1000
WARP_PROBE_PATH = "/sbin/nvx-time-probe"
WARP_SUMMARY_PREFIX = "NVX-TIME-PROBE warp "
WARP_DETAIL_PREFIX = "NVX-TIME-PROBE warp-detail "
WARP_PROBE_COMPLETION_MARKER = b"NVX-WARP-PROBE-OK"
WARP_PROBE_FAILURE_MARKER = b"NVX-WARP-PROBE-FAIL"
WARP_PROBE_FAILURE_STATUS = 97
# The idle-inducing warp schedule: probe rounds separated by halted vCPUs.
WARP_PROBE_ROUNDS = 2
WARP_PROBE_IDLE_SECONDS = 1
# Idle gaps between probe rounds, in seconds: CI's schedule after boot and
# every restore, and H6's (doc/ci.md).
CI_WARP_GAPS: tuple[str, ...] = (str(WARP_PROBE_IDLE_SECONDS),) * (
    WARP_PROBE_ROUNDS - 1
)
QUALIFICATION_WARP_GAPS: tuple[str, ...] = ("0.1", "1", "5", "1")
PROFILE_VENDORS: Mapping[str, str] = {"GenuineIntel": "intel", "AuthenticAMD": "amd"}
# The generation of every host profile, which `openvmm --cpu-profile host`
# derives from the host it runs on (doc/design/2.2-cpu-and-topology.md, "CPU
# Profile Selection"). No pinned profile uses it, and host qualification never
# accepts one.
HOST_PROFILE_GENERATION = "host"
_PROFILE_ID = re.compile(r"([a-z0-9-]+)\.([a-z0-9-]+)\.v[1-9][0-9]*")


@dataclass(frozen=True)
class CpuModel:
    """A CPU model of a generation: a display family and model, and the
    steppings that the generation covers."""

    family: int
    model: int
    steppings: range = range(16)

    def describe(self) -> str:
        """The model as messages name it, such as ``6/85 steppings 0-4``."""
        name = f"{self.family}/{self.model}"
        if self.steppings == range(16):
            return name
        return f"{name} steppings {self.steppings.start}-{self.steppings.stop - 1}"


@dataclass(frozen=True)
class CpuGeneration:
    """One CPU generation of the CPU profile catalog.

    doc/design/2.2-cpu-and-topology.md defines the CPU profiles.
    """

    name: str
    vendor: str
    cpus: tuple[CpuModel, ...]
    # The latest revision of the generation's profile, which `--cpu-profile
    # auto` selects; OpenVMM keeps every earlier revision pinned, so that
    # their snapshots still restore. Only NVX's copy of the catalog records
    # it: benchmark reads the generations of an OpenVMM checkout only for the
    # CPUs that they cover. A generation is those CPUs, so the revision takes
    # no part in comparisons.
    revision: int = field(default=1, compare=False)

    @property
    def profile_id(self) -> str:
        """The generation's latest profile, which ``--cpu-profile auto``
        selects and every backend shares."""
        return f"{PROFILE_VENDORS[self.vendor]}.{self.name}.v{self.revision}"

    def contains(self, vendor: str, family: int, model: int, stepping: int) -> bool:
        """Whether a CPU belongs to the generation."""
        return self.vendor == vendor and any(
            (cpu.family, cpu.model) == (family, model) and stepping in cpu.steppings
            for cpu in self.cpus
        )

    def describe(self) -> str:
        """The generation and its CPUs, such as ``alderlake 6/151 and 6/154``."""
        return f"{self.name} {' and '.join(cpu.describe() for cpu in self.cpus)}"


# A copy of the generations of OpenVMM's pinned CPU profiles
# (openvmm/vmm_core/cpu_profile/profiles), which test_time_abi compares with
# the submodule. Doctor uses it only without OpenVMM (--no-openvmm); benchmark
# reads the profiles of the OpenVMM checkout that it builds instead
# (openvmm_cpu_generations), and otherwise OpenVMM reports the generation and
# the profile itself. nvx run, which guides a failed cold boot on a CPU that
# no built-in profile serves, reads a copy of its own,
# nvx/src/host/cli/cpu_generations.json.
# Model 85 also covers Cascade Lake (steppings 5-7) and Cooper Lake (10-11),
# which have no profile. Model 173 is Granite Rapids-AP and -SP; Granite
# Rapids-D, model 174, has no profile. AMD's family 25 model 1 is Milan's in
# every stepping, Milan-X's 2 included, family 25 model 17 Genoa's, Genoa-X's
# included, and family 26 model 2 Turin's. The latest profile of Alder Lake,
# intel.alderlake.v2, gives the guest 39 physical address bits instead of 46,
# which not every Alder Lake host's hypervisor offers, and leaves out the
# TAA_NO and FB_CLEAR bits of IA32_ARCH_CAPABILITIES, which KVM does not
# present there. The latest profiles of Genoa and Turin, amd.genoa.v2 and
# amd.turin.v2, leave out what their first revisions present in CPUID
# 0x80000021 and the basic leaves above 0xD, which not every Azure Genoa or
# Turin VM's hypervisor presents, and amd.turin.v2 also the StibpAlwaysOn and
# IBPB_RET enumerations of 0x80000008, which the WHP of Windows Server 2022
# does not present, nor KVM IBPB_RET before Linux 6.13.
CPU_GENERATIONS: tuple[CpuGeneration, ...] = (
    CpuGeneration("skylake-sp", "GenuineIntel", (CpuModel(6, 85, range(5)),)),
    CpuGeneration("icelake-sp", "GenuineIntel", (CpuModel(6, 106),)),
    CpuGeneration("emeraldrapids", "GenuineIntel", (CpuModel(6, 207),)),
    CpuGeneration("graniterapids", "GenuineIntel", (CpuModel(6, 173),)),
    CpuGeneration(
        "alderlake",
        "GenuineIntel",
        (CpuModel(6, 151), CpuModel(6, 154)),
        revision=2,
    ),
    CpuGeneration("milan", "AuthenticAMD", (CpuModel(25, 1),)),
    CpuGeneration("genoa", "AuthenticAMD", (CpuModel(25, 17),), revision=2),
    CpuGeneration("turin", "AuthenticAMD", (CpuModel(26, 2),), revision=2),
)


def describe_cpu_generations(
    generations: Sequence[CpuGeneration] = CPU_GENERATIONS,
) -> str:
    """The generations of a catalog, by default NVX's copy, as messages list
    them."""
    return ", ".join(generation.describe() for generation in generations)


# The directory of an OpenVMM checkout that holds its pinned CPU profiles, one
# `<id>.json` document each, from which OpenVMM generates the catalog that
# `--cpu-profile auto` selects from.
OPENVMM_CPU_PROFILES = Path("vmm_core", "cpu_profile", "profiles")


@dataclass(frozen=True)
class ArmCpuProfile:
    """The ISA-specific identity of a pinned ARM profile, not a CPUID generation."""

    profile_id: str
    vendor: str
    sha256: str
    physical_address_bits: int
    registers: tuple[str, ...]


def arm_cpu_profile(document: object) -> ArmCpuProfile | None:
    """Read an ARM identity; leave CPUID documents to their existing reader."""
    if not isinstance(document, dict) or "profile" not in document:
        return None
    document = cast(dict[str, object], document)
    profile_value = document["profile"]
    if not isinstance(profile_value, dict):
        raise ValueError("its ARM profile is not a JSON object")
    profile = cast(dict[str, object], profile_value)
    if profile.get("schema") != "nvx.arm64.cpu.v1":
        raise ValueError("its ARM profile schema is unsupported")
    profile_id = profile.get("id")
    vendor = document.get("vendor")
    sha256 = document.get("sha256")
    bits = _profile_int(profile.get("physical_address_bits"), "physical address bits")
    fields = profile.get("fields")
    if not isinstance(fields, list) or not fields:
        raise ValueError("its ARM profile names no ID registers")
    registers: list[str] = []
    for entry in cast(list[object], fields):
        if not isinstance(entry, dict):
            raise ValueError("its ARM ID register is not a JSON object")
        register = cast(dict[str, object], entry).get("register")
        if (
            not isinstance(register, str)
            or re.fullmatch(r"ID_AA64[A-Z0-9]+_EL1", register) is None
            or register in registers
        ):
            raise ValueError("its ARM ID register is malformed or repeated")
        registers.append(register)
    if (
        not isinstance(profile_id, str)
        or _PROFILE_ID.fullmatch(profile_id) is None
        or not isinstance(vendor, str)
        or not vendor
        or not isinstance(sha256, str)
        or re.fullmatch(r"sha256:[0-9a-f]{64}", sha256) is None
        or bits not in (32, 36, 40, 42, 44, 48, 52)
    ):
        raise ValueError("its ARM profile identity is malformed")
    return ArmCpuProfile(profile_id, vendor, sha256[7:], bits, tuple(registers))


def counter_hz_is_valid(hz: int | float, *, architecture: str = "x86_64") -> bool:
    """Apply the existing TSC or architected CNTFRQ contract."""
    if architecture == "aarch64":
        return 0 < hz <= 0xFFFFFFFF
    return architecture == "x86_64" and MIN_TSC_HZ <= hz <= MAX_TSC_HZ


def _profile_int(value: object, name: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"its {name} is not an integer")
    return value


def _profile_generation(document: object) -> CpuGeneration:
    """Return the generation of the pinned CPU profile whose decoded JSON is
    ``document``: its vendor, and its generation's name and CPU models, each a
    family, a model, and the first and last of its steppings."""
    if not isinstance(document, dict):
        raise ValueError("it is not a JSON object")
    profile = cast(dict[str, object], document)
    vendor = profile.get("vendor")
    generation_value = profile.get("generation")
    if not isinstance(vendor, str) or not isinstance(generation_value, dict):
        raise ValueError("it names no vendor or generation")
    generation = cast(dict[str, object], generation_value)
    name = generation.get("name")
    cpus_value = generation.get("cpus")
    if not isinstance(name, str) or not isinstance(cpus_value, list):
        raise ValueError("its generation names no CPU models")
    cpus: list[CpuModel] = []
    for cpu_value in cast(list[object], cpus_value):
        if not isinstance(cpu_value, dict):
            raise ValueError("a CPU model of its generation is not a JSON object")
        cpu = cast(dict[str, object], cpu_value)
        steppings_value = cpu.get("steppings")
        if not isinstance(steppings_value, list):
            raise ValueError("a CPU model of its generation names no steppings")
        steppings = cast(list[object], steppings_value)
        if len(steppings) != 2:
            raise ValueError("a CPU model's steppings are not a first and a last")
        first = _profile_int(steppings[0], "first stepping")
        last = _profile_int(steppings[1], "last stepping")
        if not 0 <= first <= last:
            raise ValueError(f"its steppings {first} to {last} are not a range")
        cpus.append(
            CpuModel(
                _profile_int(cpu.get("family"), "family"),
                _profile_int(cpu.get("model"), "model"),
                range(first, last + 1),
            )
        )
    if not cpus:
        raise ValueError("its generation names no CPU models")
    return CpuGeneration(name, vendor, tuple(cpus))


def is_arm_cpu_profile(document: object) -> bool:
    """Recognize the declared ARM schema when partitioning the x86 catalog.

    This is not ARM profile or time-binding admission; OpenVMM performs that.
    An unrecognized document still goes through the strict x86 parser.
    """
    if not isinstance(document, dict):
        return False
    profile = cast(dict[str, object], document).get("profile")
    return (
        isinstance(profile, dict)
        and cast(dict[str, object], profile).get("schema") == "nvx.arm64.cpu.v1"
    )


def openvmm_cpu_generations(openvmm_dir: Path) -> tuple[CpuGeneration, ...]:
    """Return the generations of the pinned CPU profiles in the OpenVMM
    checkout ``openvmm_dir``, from which the OpenVMM that it builds selects
    with ``--cpu-profile auto``, each once.

    Recognized ARM-schema documents belong to a different catalog and are
    excluded. Raises ValueError if the checkout holds no x86 pinned profile,
    or an unrecognized document cannot be read or names no generation.
    """
    directory = openvmm_dir / OPENVMM_CPU_PROFILES
    generations: list[CpuGeneration] = []
    for path in sorted(directory.glob("*.json")):
        try:
            document = json.loads(path.read_bytes())
            if is_arm_cpu_profile(document):
                continue
            generation = _profile_generation(document)
        except (OSError, ValueError) as error:
            raise ValueError(f"cannot read the CPU profile {path}: {error}") from error
        if generation not in generations:
            generations.append(generation)
    if not generations:
        raise ValueError(f"the OpenVMM checkout {openvmm_dir} pins no CPU profile")
    return tuple(generations)


# OpenVMM fails a cold boot with this code where no CPU profile serves the
# host's CPU: no pinned profile, and, on a CPU of another vendor than Intel and
# AMD, no host profile either.
PROFILE_HOST_UNKNOWN = "E_PROFILE_HOST_UNKNOWN"
# The CPU vendors whose CPUs host profiles serve, as OpenVMM's
# `cpu_profile::supports_host_profiles` decides. On such a CPU that no pinned
# profile serves, `--cpu-profile auto` falls back to a host profile.
HOST_PROFILE_VENDORS = frozenset({"GenuineIntel", "AuthenticAMD"})
# OpenVMM leads the warning of every cold boot whose `--cpu-profile auto` falls
# back to a host profile with this marker, followed by the host CPU and the
# profile with its digest (doc/design/2.2-cpu-and-topology.md, "CPU Profile
# Selection").
CPU_PROFILE_FALLBACK_MARKER = "NVX-CPU-PROFILE-FALLBACK:"
_CPU_PROFILE_FALLBACK = re.compile(
    rf"{re.escape(CPU_PROFILE_FALLBACK_MARKER)} .*?, so --cpu-profile auto fell back"
    r" to ([a-z0-9-]+\.host\.v[1-9][0-9]*) \(sha256:[0-9a-f]{64}\), "
)
# The issue form that requests a built-in CPU profile for a CPU
# (.github/ISSUE_TEMPLATE/cpu-profile.yml), which OpenVMM's fallback warning,
# nvx run, and benchmark link to, prefilling the CPU fields that the form
# defines.
CPU_PROFILE_REQUEST_URL = (
    "https://github.com/microsoft/nvx/issues/new?template=cpu-profile.yml"
)


@dataclass(frozen=True)
class HostCpu:
    """A host CPU as the host OS identifies it: its CPUID vendor, its display
    family, model, and stepping, and its brand string, if known."""

    vendor: str
    family: int
    model: int
    stepping: int
    brand: str = ""

    def signature(self) -> str:
        """The CPU's vendor and display family, model, and stepping, such as
        ``GenuineIntel 6/140/1``."""
        return f"{self.vendor} {self.family}/{self.model}/{self.stepping}"

    def describe(self) -> str:
        """The CPU as messages name it: its signature and its brand string, if
        known, such as ``GenuineIntel 6/173/1 (Intel(R) Xeon(R) 6973P-C)``."""
        if not self.brand:
            return self.signature()
        return f"{self.signature()} ({self.brand})"


def cpu_profile_request_url(host: HostCpu) -> str:
    """Return the link to the CPU profile request form for ``host``, which
    prefills the form's title and CPU fields as OpenVMM's fallback warning
    does."""
    fields = {
        "title": f"CPU profile: {host.describe()}",
        "signature": host.signature(),
    }
    if host.brand:
        fields["cpu"] = host.brand
    query = urllib.parse.urlencode(fields, quote_via=urllib.parse.quote)
    return f"{CPU_PROFILE_REQUEST_URL}&{query}"


def cpu_profile_request_lines(host: HostCpu, openvmm: str, hypervisor: str) -> str:
    """Return the lines that ask the user to request a built-in CPU profile for
    ``host`` with the fingerprint that ``openvmm`` writes for ``hypervisor``."""
    return (
        "Help NVX add a built-in profile for this CPU: run\n"
        f"  {openvmm} --hypervisor {hypervisor} --cpu-fingerprint fingerprint.json\n"
        "and attach fingerprint.json to a CPU profile request:\n"
        f"  {cpu_profile_request_url(host)}"
    )


def parse_cpu_profile_fallback(output: str) -> str | None:
    """Return the host profile that OpenVMM's fallback warning in ``output``
    names, or None without one.

    Raises ValueError for more than one warning, or for one whose first line
    names no host profile and digest: one cold boot falls back at most once."""
    lines = [
        line for line in output.splitlines() if CPU_PROFILE_FALLBACK_MARKER in line
    ]
    if not lines:
        return None
    if len(lines) > 1:
        raise ValueError(
            f"OpenVMM logged {len(lines)} {CPU_PROFILE_FALLBACK_MARKER} warnings"
        )
    match = _CPU_PROFILE_FALLBACK.search(lines[0])
    if match is None:
        raise ValueError(
            f"malformed {CPU_PROFILE_FALLBACK_MARKER} warning: {lines[0].strip()!r}"
        )
    return match.group(1)


def benchmark_cpu_profile_refusal(
    host: HostCpu | None,
    openvmm: str,
    hypervisor: str,
    generations: Sequence[CpuGeneration] = CPU_GENERATIONS,
) -> str | None:
    """Return why benchmark refuses this host, whose CPU is ``host``, or None
    if it does not, where the OpenVMM that it benchmarks pins the profiles of
    ``generations``.

    Benchmark refuses a CPU that no built-in profile serves. On such an Intel
    or AMD CPU, ``--cpu-profile auto`` falls back to a host profile, whose cold
    boots fingerprint the hypervisor first and which no baseline shares, so its
    results compare with no other host's; on another vendor's CPU, every cold
    boot fails. It refuses a CPU that it cannot identify too: OpenVMM, which
    identifies the CPU itself, could fall back on it. And it refuses a CPU that
    profiles of more than one generation cover, which ``auto`` rejects as a
    catalog defect without falling back, as OpenVMM's ``select_auto`` does;
    revisions of one generation's profile select its latest."""
    host_profile = (
        "a CPU profile derived from this host, whose every cold boot fingerprints "
        "the hypervisor first, and whose results no baseline shares"
    )
    covered = f"The built-in profiles cover {describe_cpu_generations(generations)}."
    if host is None:
        return (
            "benchmark refuses this host: it cannot identify the host's CPU from "
            "/proc/cpuinfo or the Windows processor identifier, so it cannot "
            "confirm that a built-in CPU profile serves it. On an Intel or AMD "
            f"CPU that none serves, --cpu-profile auto falls back to {host_profile}, "
            "and on another vendor's CPU, every cold boot fails with "
            f"{PROFILE_HOST_UNKNOWN}. {covered}"
        )
    serving = sorted(
        {
            generation.name
            for generation in generations
            if generation.contains(host.vendor, host.family, host.model, host.stepping)
        }
    )
    if len(serving) == 1:
        return None
    if serving:
        return (
            f"benchmark refuses this host: its CPU, {host.describe()}, is in more "
            f"than one generation of the built-in CPU profiles ({', '.join(serving)}), "
            "so every cold boot with --cpu-profile auto fails with "
            f"{PROFILE_HOST_UNKNOWN}. {covered}"
        )
    unserved = (
        "benchmark refuses this host: no built-in CPU profile serves its CPU, "
        f"{host.describe()}"
    )
    if host.vendor not in HOST_PROFILE_VENDORS:
        return (
            f"{unserved}, and host CPU profiles serve only Intel and AMD CPUs, so "
            f"every cold boot fails with {PROFILE_HOST_UNKNOWN}. {covered}"
        )
    return (
        f"{unserved}, so --cpu-profile auto would fall back to {host_profile}. "
        f"{covered}\n{cpu_profile_request_lines(host, openvmm, hypervisor)}"
    )


def is_catalog_profile_id(profile_id: str) -> bool:
    """Whether ``profile_id`` names a catalog profile: a revision of a pinned
    generation's profile, ``<vendor>.<generation>.v<revision>``, and not a host
    profile, whatever OpenVMM's catalog holds."""
    match = _PROFILE_ID.fullmatch(profile_id)
    return match is not None and match.group(2) != HOST_PROFILE_GENERATION


def is_host_profile_id(profile_id: str) -> bool:
    """Whether ``profile_id`` names a host profile, ``<vendor>.host.v<revision>``,
    which qualification never accepts."""
    match = _PROFILE_ID.fullmatch(profile_id)
    return match is not None and match.group(2) == HOST_PROFILE_GENERATION


# Guest boot markers that init prints once the guest is shell-ready. Only the
# time ABI's initial clock step (C12) precedes them; the other boot checks
# finish asynchronously.
GUEST_BOOT_MARKERS = ("ALPINE-MICROVM-BOOT-OK", "NVX-GUEST-BOOT-OK:")
# Guests keep the console quiet, because every console byte is a port exit:
# they print one line per recorded check phase (boot, capture, restore, oldest
# first) and a runtime line only when nvx-time status asks. Test runners ask
# once after a cold boot, before any other input, and after each restore;
# benchmarks never ask, so measured intervals stay quiet.
STATUS_COMMAND = "/sbin/nvx-time status"
# nvx-time status waits this long for pending checks, then reports
# status=pending and exits 1.
STATUS_WAIT_SECONDS = 30
STATUS_EXIT_PREFIX = "NVX-TIME-STATUS-EXIT status="
# The token ends its line even when the query's last output lacked a newline;
# the shell's echo of the query line ends in "$?" instead of a status.
_STATUS_EXIT = re.compile(rf"{re.escape(STATUS_EXIT_PREFIX)}(\d+)$")
# The exit status of an nvx-time that has no status subcommand.
STATUS_USAGE_EXIT = 2
# Leaves the guest time to report a check that is still pending.
STATUS_TIMEOUT_SECONDS = STATUS_WAIT_SECONDS + 30.0
_MAX_PENDING_LINE = 64 * 1024


class TimeAbiFailure(RuntimeError):
    """Raised when a guest or its console output violates the time ABI."""


def cpu_generation(
    vendor: str, family: int, model: int, stepping: int
) -> CpuGeneration | None:
    """Return the time ABI generation of a CPU, or None if it has none."""
    for generation in CPU_GENERATIONS:
        if generation.contains(vendor, family, model, stepping):
            return generation
    return None


def parse_fields(text: str) -> dict[str, str]:
    """Parse space-separated ``key=value`` fields; values may be quoted.

    Quoted values use the guest's escapes: ``\\"``, ``\\\\``, and ``\\xNN``.
    """
    fields: dict[str, str] = {}
    index = 0
    length = len(text)
    while index < length:
        if text[index] == " ":
            index += 1
            continue
        separator = text.find("=", index)
        if separator < 0:
            raise ValueError(f"field without a value: {text[index:]!r}")
        key = text[index:separator]
        if not key or " " in key or '"' in key:
            raise ValueError(f"invalid field name {key!r}")
        index = separator + 1
        if index < length and text[index] == '"':
            index += 1
            value: list[str] = []
            while True:
                if index >= length:
                    raise ValueError(f"unterminated quoted value for {key!r}")
                character = text[index]
                if character == '"':
                    index += 1
                    break
                if character != "\\":
                    value.append(character)
                    index += 1
                    continue
                escape = text[index + 1 : index + 2]
                if escape in ('"', "\\"):
                    value.append(escape)
                    index += 2
                elif escape == "x":
                    digits = text[index + 2 : index + 4]
                    if len(digits) != 2:
                        raise ValueError(f"truncated escape in {key!r}")
                    value.append(chr(int(digits, 16)))
                    index += 4
                else:
                    raise ValueError(f"invalid escape in {key!r}")
            parsed = "".join(value)
        else:
            end = text.find(" ", index)
            if end < 0:
                end = length
            parsed = text[index:end]
            index = end
        if key in fields:
            raise ValueError(f"duplicate field {key!r}")
        fields[key] = parsed
    return fields


def _clean_line(line: str) -> str:
    return line.removesuffix("\r").removesuffix("\n").removesuffix("\r")


def parse_marker(line: str) -> dict[str, str] | None:
    """Parse an ``NVX-TIME-ABI:`` marker line, or return None for other lines."""
    line = _clean_line(line)
    if not line.startswith(MARKER_PREFIX):
        return None
    fields = parse_fields(line.removeprefix(MARKER_PREFIX))
    for name in ("v", "phase", "status"):
        if name not in fields:
            raise ValueError(f"time ABI marker lacks {name!r}: {line!r}")
    return fields


def parse_violation(line: str) -> dict[str, str] | None:
    """Parse an ``NVX-TIME-ABI-VIOLATION:`` event anywhere in a console line."""
    line = _clean_line(line)
    start = line.find(VIOLATION_PREFIX)
    if start < 0:
        return None
    fields = parse_fields(line[start + len(VIOLATION_PREFIX) :])
    if "code" not in fields:
        raise ValueError(f"time ABI violation lacks a code: {line!r}")
    return fields


def check_cpu_budget_us(backend: str, phase: str, cpus: int) -> int | None:
    """Return the CPU-time budget of one time ABI ``phase`` check at ``cpus`` CPUs."""
    budget = CHECK_CPU_BUDGET_US.get(backend, {}).get(phase)
    if budget is None or cpus < 1:
        return None
    base, per_cpu = budget
    return base + per_cpu * (cpus - 1)


def describe_exit_status(returncode: int | None) -> str | None:
    """Describe an OpenVMM exit status that a time ABI guest failure produced."""
    if returncode is None or returncode not in STATUS_CLASSES:
        return None
    return f"guest powered off with time ABI status {returncode} ({STATUS_CLASSES[returncode]})"


def _command_option(
    command: Sequence[str], option: str, *, architecture: str = "x86_64"
) -> str | None:
    if architecture == "x86_64":
        for index, argument in enumerate(command[:-1]):
            if argument == option:
                return command[index + 1]
        return None
    for index, argument in enumerate(command):
        if argument.startswith(option + "="):
            return argument[len(option) + 1 :]
        if argument == option:
            return command[index + 1] if index + 1 < len(command) else None
    return None


def is_cold_boot_command(
    command: Sequence[str], *, architecture: str = "x86_64"
) -> bool:
    """Whether an OpenVMM command boots a kernel rather than restoring."""
    if architecture == "x86_64":
        return "--kernel" in command and "--restore-snapshot" not in command
    cli_run = bool(command) and Path(command[0]).stem == "nvx" and "run" in command[1:]
    return (
        _command_option(command, "--kernel", architecture=architecture) is not None
        or cli_run
    ) and _command_option(
        command, "--restore-snapshot", architecture=architecture
    ) is None


def _validate_marker(
    fields: Mapping[str, str],
    *,
    phase: str,
    backend: str | None,
    online_cpus: int | None,
    generation: int | None = None,
    architecture: str = "x86_64",
) -> None:
    """Check a boot or restore line's fields against the backend's rates."""
    problems: list[str] = []
    if fields.get("v") != ABI_VERSION:
        problems.append(f"version {fields.get('v')!r} is not {ABI_VERSION}")
    if fields.get("phase") != phase or fields.get("status") != "ok":
        problems.append(f"it is not a passing {phase} check")
    try:
        tsc_hz = int(fields.get("tsc_hz", ""))
        if architecture == "aarch64":
            if not 0 < tsc_hz <= 0xFFFFFFFF:
                problems.append(
                    f"counter frequency={tsc_hz} is not a nonzero CNTFRQ value"
                )
        elif architecture != "x86_64":
            problems.append(f"unsupported counter architecture {architecture!r}")
        elif not MIN_TSC_HZ <= tsc_hz <= MAX_TSC_HZ:
            problems.append(f"tsc_hz={tsc_hz} is outside 500 MHz to 10 GHz")
    except ValueError:
        problems.append(f"tsc_hz={fields.get('tsc_hz')!r} is not an integer")
    lapic = fields.get("lapic_hz")
    expected_lapic = LAPIC_HZ.get(backend) if backend is not None else None
    if architecture == "aarch64":
        expected_lapic = 0
    if expected_lapic is not None and lapic != str(expected_lapic):
        problems.append(f"lapic_hz={lapic} is not the {backend} rate {expected_lapic}")
    actual = fields.get("generation", "")
    if phase == "boot" and actual != "0":
        problems.append(f"generation={actual} is not 0 at cold boot")
    if phase == "restore" and not (actual.isdecimal() and int(actual) >= 1):
        problems.append(f"generation={actual} is not 1 or later after a restore")
    elif generation is not None and actual != str(generation):
        problems.append(f"generation={actual} is not {generation}")
    if online_cpus is not None and fields.get("cpus") != str(online_cpus):
        problems.append(f"cpus={fields.get('cpus')} is not {online_cpus}")
    if problems:
        raise TimeAbiFailure(
            f"guest time ABI {phase} marker is invalid: " + "; ".join(problems)
        )


def validate_boot_marker(
    fields: Mapping[str, str],
    *,
    backend: str | None,
    online_cpus: int | None = None,
    architecture: str = "x86_64",
) -> None:
    """Check the boot marker's fields against the backend's declared rates."""
    _validate_marker(
        fields,
        phase="boot",
        backend=backend,
        online_cpus=online_cpus,
        architecture=architecture,
    )


def validate_restore_marker(
    fields: Mapping[str, str],
    *,
    backend: str | None,
    online_cpus: int | None = None,
    generation: int | None = None,
) -> None:
    """Check a restore marker's fields against the backend's declared rates.

    ``generation`` is the lineage generation the restore must carry: one more
    than the generation of the process that was captured.
    """
    _validate_marker(
        fields,
        phase="restore",
        backend=backend,
        online_cpus=online_cpus,
        generation=generation,
    )


class TimeAbiMonitor:
    """Scan OpenVMM console output for time ABI markers and violations.

    ``feed`` raises TimeAbiFailure as soon as a completed line carries a
    violation event or a failed conformance check, so a scenario fails fast
    with the guest's own explanation instead of a marker timeout. Guests print
    their boot and restore lines only for ``nvx-time status``: when a query
    ends, a cold boot must have reported a valid boot line, and a restored
    guest a restore line. The query's runtime line is kept as ``runtime``.
    """

    def __init__(
        self, command: Sequence[str] = (), *, architecture: str = "x86_64"
    ) -> None:
        if architecture not in ("x86_64", "aarch64"):
            raise ValueError(f"unsupported counter architecture: {architecture}")
        self.architecture = architecture
        self.backend = _command_option(
            command, "--hypervisor", architecture=architecture
        )
        self.cold_boot = is_cold_boot_command(command, architecture=architecture)
        self.restored = (
            "--restore-snapshot" in command
            if architecture == "x86_64"
            else _command_option(
                command, "--restore-snapshot", architecture=architecture
            )
            is not None
        )
        self.boot: dict[str, str] | None = None
        self.restores: list[dict[str, str]] = []
        self.runtime: dict[str, str] | None = None
        self.violation: str | None = None
        self.fatal: str | None = None
        self.report_only = False
        self.guest_booted = False
        self.status_queries = 0
        self._pending = bytearray()

    def feed(self, chunk: bytes | bytearray) -> None:
        self._pending.extend(chunk)
        while True:
            newline = self._pending.find(b"\n")
            if newline < 0:
                break
            line = bytes(self._pending[:newline])
            del self._pending[: newline + 1]
            self._line(line.decode("utf-8", "replace"))
        if len(self._pending) > _MAX_PENDING_LINE:
            del self._pending[: len(self._pending) - 4096]

    def finish(self) -> None:
        """Scan an unterminated final line once the output reached EOF."""
        if self._pending:
            line = bytes(self._pending)
            self._pending.clear()
            self._line(line.decode("utf-8", "replace"))

    def _line(self, line: str) -> None:
        line = _clean_line(line)
        # A guest shell prompt without a newline can precede OpenVMM's line.
        fatal = line.find(OPENVMM_FATAL_CODE_PREFIX)
        if fatal >= 0:
            if self.fatal is None:
                self.fatal = line[fatal + len(OPENVMM_FATAL_PREFIX) :]
            return
        if VIOLATION_PREFIX in line:
            try:
                event = parse_violation(line)
            except ValueError:
                event = None
            self.violation = line[line.find(VIOLATION_PREFIX) :]
            code = event["code"] if event is not None else "unparsed"
            raise TimeAbiFailure(
                f"guest reported time ABI violation {code}: {self.violation}"
            )
        if line.startswith(REPORT_ONLY_PREFIX):
            self.report_only = True
            return
        if any(line.startswith(marker) for marker in GUEST_BOOT_MARKERS) or any(
            f" {marker}" in line for marker in GUEST_BOOT_MARKERS
        ):
            self.guest_booted = True
        status_exit = _STATUS_EXIT.search(line)
        if status_exit is not None:
            self._finish_status(int(status_exit.group(1)))
            return
        if not line.startswith(MARKER_PREFIX):
            return
        try:
            fields = parse_marker(line)
        except ValueError as error:
            raise TimeAbiFailure(f"malformed time ABI marker: {error}") from error
        assert fields is not None
        status = fields["status"]
        phase = fields["phase"]
        if phase == "runtime":
            # The wall-clock discipline's state; it never gates.
            self.runtime = fields
            return
        if status == "fail":
            raise TimeAbiFailure(
                f"guest time ABI {phase} check {fields.get('check', '?')} "
                f"failed: {fields.get('detail', line)}"
            )
        if status == "pending":
            raise TimeAbiFailure(
                f"guest time ABI {phase} check was still pending when nvx-time "
                f"status stopped waiting after {STATUS_WAIT_SECONDS} s"
            )
        if status != "ok":
            raise TimeAbiFailure(f"unknown time ABI marker status: {line}")
        if phase == "boot":
            if self.boot is None:
                self.boot = fields
        elif phase == "restore":
            self.restores.append(fields)

    def check_exit(self, returncode: int | None) -> None:
        """Fail on an OpenVMM exit status produced by a time ABI power-off."""
        description = describe_exit_status(returncode)
        if description is None:
            return
        event = self.violation or "no NVX-TIME-ABI-VIOLATION event was observed"
        raise TimeAbiFailure(f"{description}: {event}")

    def exit_error(
        self, returncode: int | None, subject: str = "OpenVMM", when: str = ""
    ) -> RuntimeError:
        """Return the error for a failed exit, led by its time ABI code if any."""
        message = f"{subject} exited with status {returncode}"
        if when:
            message += f" {when}"
        if self.fatal is not None:
            message += f": {self.fatal}"
        return RuntimeError(message)

    def _finish_status(self, code: int) -> None:
        """Check what one ``nvx-time status`` query printed before it exited."""
        self.status_queries += 1
        if code == STATUS_USAGE_EXIT:
            raise TimeAbiFailure(
                f"nvx-time status exited {code}: the guest image has no status "
                "subcommand and predates the quiet console"
            )
        # A report-only guest exits 1 when a check failed; the requirement
        # below names report-only mode instead.
        if code != 0 and not self.report_only:
            raise TimeAbiFailure(f"nvx-time status exited {code}")
        if self.cold_boot:
            self.require_boot("nvx-time status exited")
        elif self.restored:
            self.require_restore("nvx-time status exited")

    def require_status(self, context: str) -> None:
        """Fail unless an ``nvx-time status`` query finished before ``context``."""
        if self.status_queries == 0:
            raise TimeAbiFailure(
                f"nvx-time status did not finish before {context}; the guest never "
                "reported its time ABI state"
            )

    def _missing_reason(self) -> str:
        if self.report_only:
            return "the guest ran nvx-time in report-only mode"
        return "the guest image or OpenVMM does not implement time ABI v2"

    def require_boot(
        self,
        context: str,
        *,
        online_cpus: int | None = None,
    ) -> dict[str, str]:
        """Return the validated boot marker of a cold boot, or fail clearly."""
        if self.boot is None:
            raise TimeAbiFailure(
                f"guest did not report the NVX-TIME-ABI boot marker before {context}; "
                f"{self._missing_reason()}"
            )
        validate_boot_marker(
            self.boot,
            backend=self.backend,
            online_cpus=online_cpus,
            architecture=self.architecture,
        )
        return self.boot

    def require_restore(
        self,
        context: str,
        *,
        online_cpus: int | None = None,
        generation: int | None = None,
    ) -> dict[str, str]:
        """Return the validated latest restore marker, or fail clearly.

        After a restore, nvx-time status prints every recorded phase, oldest
        first, and each line keeps the values from when its check ran: only
        the restore line describes the CPUs that are online now.
        """
        if self.architecture == "aarch64":
            raise TimeAbiFailure("ARM snapshot restore is not qualified")
        if not self.restores:
            raise TimeAbiFailure(
                f"guest did not report an NVX-TIME-ABI restore marker before "
                f"{context}; {self._missing_reason()}"
            )
        validate_restore_marker(
            self.restores[-1],
            backend=self.backend,
            online_cpus=online_cpus,
            generation=generation,
        )
        return self.restores[-1]


def status_script() -> str:
    """Return a guest command line that prints the time ABI status lines.

    nvx-time status first waits for pending checks: the asynchronous boot
    checks, or a restore's deferred work. The line then echoes
    STATUS_EXIT_PREFIX with the exit status, where the monitor checks what
    the query printed.
    """
    return f'{STATUS_COMMAND}; echo "{STATUS_EXIT_PREFIX}$?"\n'


def warp_probe_command(*, cpus: str | None = None) -> str:
    """Return the guest command line that runs the warp probe."""
    command = f"{WARP_PROBE_PATH} warp --bound-ns {WARP_BOUND_NS}"
    return command if cpus is None else f"{command} --cpus {cpus}"


def warp_rounds(cpus: int, gaps: Sequence[str] = CI_WARP_GAPS) -> int:
    """Return how many probe rounds a warp schedule runs on ``cpus`` CPUs."""
    return 1 if cpus < 2 else len(gaps) + 1


def warp_probe_script(gaps: Sequence[str] = CI_WARP_GAPS) -> str:
    """Return a guest shell fragment that runs an idle-inducing warp schedule.

    The probe runs over every online CPU, and again after each idle gap in
    ``gaps`` (seconds), during which every vCPU halts: a host without an
    invariant TSC corrects guest TSC timing when an idle host CPU wakes,
    which busy probe rounds alone never trigger (#265). A single-CPU guest
    runs it once, because it has no CPU pair to compare across a gap. The
    CPU list is read when the fragment runs, so one post-restore script
    serves every restore target. A failed round prints
    WARP_PROBE_FAILURE_MARKER and powers the guest off with
    WARP_PROBE_FAILURE_STATUS; otherwise the fragment prints
    WARP_PROBE_COMPLETION_MARKER.
    """
    if any(not re.fullmatch(r"[0-9]+(\.[0-9]+)?", gap) for gap in gaps):
        raise ValueError(f"invalid warp probe idle gaps: {gaps!r}")
    probe = warp_probe_command(cpus='"$warp_cpus"')
    return (
        'warp_cpus="$(cat /sys/devices/system/cpu/online)"\n'
        f'warp_gaps="{" ".join(gaps)}"\n'
        'case "$warp_cpus" in\n'
        "    *[-,]*) ;;\n"
        "    *) warp_gaps= ;;\n"
        "esac\n"
        "warp_round=0\n"
        "for warp_gap in 0 $warp_gaps; do\n"
        '    [ "$warp_round" -eq 0 ] || sleep "$warp_gap"\n'
        "    warp_round=$((warp_round + 1))\n"
        "    warp_status=0\n"
        f"    {probe} || warp_status=$?\n"
        '    if [ "$warp_status" -ne 0 ]; then\n'
        f'        echo "{WARP_PROBE_FAILURE_MARKER.decode()} '
        'status=$warp_status round=$warp_round"\n'
        f"        nvx-exit {WARP_PROBE_FAILURE_STATUS}\n"
        f"        exit {WARP_PROBE_FAILURE_STATUS}\n"
        "    fi\n"
        "done\n"
        f"echo {WARP_PROBE_COMPLETION_MARKER.decode()}\n"
    )


def check_warp_probe(
    text: str,
    *,
    cpus: int,
    context: str,
    rounds: int | None = None,
) -> list[dict[str, str]]:
    """Validate every warp probe summary in console output.

    Both the backward step and the ping-pong offset must stay within the time
    ABI's 1 us cross-CPU skew bound (doc/design/3.2-clock-and-time.md), and no
    pair may stall; an inconclusive measurement proves nothing.
    ``rounds``, when given, is the exact number of probe rounds expected.
    """
    summaries: list[dict[str, str]] = []
    details: list[dict[str, str]] = []
    for raw in text.splitlines():
        line = _clean_line(raw)
        try:
            if line.startswith(WARP_DETAIL_PREFIX):
                details.append(parse_fields(line.removeprefix(WARP_DETAIL_PREFIX)))
            elif line.startswith(WARP_SUMMARY_PREFIX):
                summaries.append(parse_fields(line.removeprefix(WARP_SUMMARY_PREFIX)))
        except ValueError as error:
            raise TimeAbiFailure(
                f"{context}: malformed warp probe output: {error}"
            ) from error
    if not summaries:
        raise TimeAbiFailure(f"{context}: the guest warp probe printed no summary")
    if len(details) != len(summaries):
        raise TimeAbiFailure(
            f"{context}: the guest warp probe printed {len(summaries)} summaries "
            f"and {len(details)} detail lines"
        )
    if rounds is not None and len(summaries) != rounds:
        raise TimeAbiFailure(
            f"{context}: the guest warp probe ran {len(summaries)} rounds instead "
            f"of {rounds}"
        )
    expected_pairs = cpus * (cpus - 1) // 2
    results: list[dict[str, str]] = []
    for index, (summary, detail) in enumerate(
        zip(summaries, details, strict=True), start=1
    ):
        merged = {**summary, **detail}
        problems: list[str] = []
        try:
            backward = int(merged["max_backward_ns"])
            offset = int(merged["max_abs_offset_ns"])
            pairs = int(merged["pairs"])
            stalled = int(merged["stalled_pairs"])
        except (KeyError, ValueError) as error:
            raise TimeAbiFailure(
                f"{context}: incomplete warp probe output: {error}"
            ) from error
        if pairs != expected_pairs:
            problems.append(f"measured {pairs} CPU pairs instead of {expected_pairs}")
        if backward > WARP_BOUND_NS:
            problems.append(f"max_backward_ns={backward} exceeds {WARP_BOUND_NS}")
        if offset > WARP_BOUND_NS:
            problems.append(f"max_abs_offset_ns={offset} exceeds {WARP_BOUND_NS}")
        if stalled:
            problems.append(f"{stalled} CPU pair(s) stalled")
        if merged.get("conclusive") != "1":
            problems.append(
                "the measurement is inconclusive "
                f"(max_uncertainty_ns={merged.get('max_uncertainty_ns')})"
            )
        if merged.get("verdict") != "PASS":
            problems.append(f"verdict={merged.get('verdict')}")
        if problems:
            where = f" in round {index}" if len(summaries) > 1 else ""
            raise TimeAbiFailure(
                f"{context}: cross-vCPU TSC skew check failed{where}: "
                + "; ".join(problems)
            )
        results.append(merged)
    return results
