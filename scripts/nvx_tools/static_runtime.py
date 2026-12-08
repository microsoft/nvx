"""Record and verify external, source-bound static runtime qualifications."""

from __future__ import annotations

import json
import re
from collections.abc import Mapping
from pathlib import Path

from .build_constants import (
    AlpineBuildConstants,
    BuildConstants,
    KernelBuildConstants,
    OpenVMMBuildConstants,
)
from .ci import OPTIONAL_CI_STATIC_QUALIFICATION_JOBS
from .common import (
    ScriptError,
    git_output,
    openvmm_git_state,
    require_object,
    require_repository,
    sha256_file,
    strict_json_object,
)
from .elf import check_static_executables

_KVM_JOBS = OPTIONAL_CI_STATIC_QUALIFICATION_JOBS[:2]


def _read(path: Path) -> dict[str, object]:
    return require_object(
        json.loads(
            path.read_text(encoding="utf-8"), object_pairs_hook=strict_json_object
        ),
        str(path),
    )


def _qualification(results: Mapping[str, object]) -> str:
    if set(results) != set(_KVM_JOBS) or any(
        result not in ("success", "skipped", "failure", "cancelled")
        for result in results.values()
    ):
        raise ScriptError("invalid KVM qualification results")
    if any(result in ("failure", "cancelled") for result in results.values()):
        return "fail"
    return (
        "pass" if all(result == "success" for result in results.values()) else "pending"
    )


def _bindings(binary: Path, build_directory: Path) -> dict[str, object]:
    executable = check_static_executables([binary], expected_arch="x86_64")[0]
    revision, clean = openvmm_git_state(OpenVMMBuildConstants.DIRECTORY)
    provenance = _read(build_directory / OpenVMMBuildConstants.PROVENANCE_NAME)
    if (
        not clean
        or type(provenance.get("format")) is not int
        or provenance
        != {
            "format": 1,
            "source_revision": revision,
            "source_clean": True,
            "executable_sha256": sha256_file(binary),
        }
    ):
        raise ScriptError("OpenVMM provenance does not match the clean pinned ELF")
    packages = build_directory / AlpineBuildConstants.PACKAGE_MANIFEST_NAME
    helpers = require_object(_read(packages).get("helpers"), "initramfs helpers")
    if not helpers:
        raise ScriptError("missing initramfs helper digests")
    for name, value in helpers.items():
        digests = require_object(value, f"initramfs helper {name}")
        if set(digests) != {"source_sha256", "binary_sha256"} or any(
            not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest)
            for digest in digests.values()
        ):
            raise ScriptError(f"invalid initramfs helper digests: {name}")
    notice = BuildConstants.REPO_ROOT / "kernel" / "COPYING-LINUX"
    return {
        "openvmm": {
            **provenance,
            "elf": {
                "machine": executable.machine,
                "type": executable.elf_type,
                "size": executable.size,
                "interpreter": executable.interpreter,
                "needed": executable.needed,
                "dynamic": executable.dynamic,
                "executable_stack": executable.executable_stack,
            },
        },
        "kernel": {
            "path": KernelBuildConstants.BINARY_NAME,
            "sha256": sha256_file(build_directory / KernelBuildConstants.BINARY_NAME),
            "config_sha256": sha256_file(
                build_directory / KernelBuildConstants.CONFIG_NAME
            ),
            "license": "GPL-2.0-only",
            "notice_sha256": sha256_file(notice),
        },
        "initramfs": {
            "sha256": sha256_file(
                build_directory / AlpineBuildConstants.INITRAMFS_NAME
            ),
            "packages_sha256": sha256_file(packages),
            "helpers": helpers,
        },
    }


def _trusted(
    producer: Mapping[str, object], commit: str, repository: str, branch: str
) -> None:
    require_repository(repository)
    if (
        not re.fullmatch(r"[0-9a-f]{40}", commit)
        or not branch
        or producer.get("event") not in ("push", "workflow_dispatch")
        or producer.get("repository") != repository
        or producer.get("default_branch") != branch
        or producer.get("ref") != f"refs/heads/{branch}"
    ):
        raise ScriptError(
            "qualification is not from the expected default-branch producer"
        )


def _source_package(event: object) -> str | None:
    version = (BuildConstants.REPO_ROOT / "VERSION").read_text(encoding="ascii").strip()
    return None if event == "workflow_dispatch" else f"nvx-{version}-linux-mshv.tar.gz"


def build_static_qualification_sidecar(
    binary: Path,
    build_directory: Path,
    output: Path,
    *,
    environment: Mapping[str, str],
    results: Mapping[str, str],
) -> Path:
    """Record byte-derived bindings only for a clean default-branch CI producer."""
    commit = git_output("rev-parse", "HEAD")
    repository = environment.get("GITHUB_REPOSITORY", "")
    branch = environment.get("NVX_DEFAULT_BRANCH", "")
    producer = {
        "repository": repository,
        "default_branch": branch,
        "event": environment.get("GITHUB_EVENT_NAME", ""),
        "ref": environment.get("GITHUB_REF", ""),
        "run_id": environment.get("GITHUB_RUN_ID", ""),
        "run_attempt": environment.get("GITHUB_RUN_ATTEMPT", ""),
    }
    _trusted(producer, commit, repository, branch)
    if (
        environment.get("GITHUB_ACTIONS") != "true"
        or environment.get("GITHUB_SHA") != commit
        or git_output("status", "--porcelain")
    ):
        raise ScriptError(
            "qualification requires the clean GitHub Actions source commit"
        )
    document = {
        "format": 1,
        "nvx_commit": commit,
        "architecture": "x86_64",
        "backend": "kvm",
        "producer": producer,
        "source_package": _source_package(producer["event"]),
        "qualification": {"kvm": _qualification(results), "jobs": dict(results)},
        **_bindings(binary, build_directory),
    }
    output.mkdir(parents=True, exist_ok=True)
    path = output / f"nvx-static-runtime-{commit[:12]}-x86_64.qualification.json"
    with path.open("x", encoding="utf-8") as stream:
        stream.write(json.dumps(document, indent=2) + "\n")
    return path


def verify_static_qualification_sidecar(
    sidecar: Path,
    binary: Path,
    build_directory: Path,
    *,
    commit: str,
    repository: str,
    default_branch: str,
) -> None:
    """Refuse unqualified or altered artifacts and unexpected producer identities."""
    document = _read(sidecar)
    producer = require_object(document.get("producer"), "qualification producer")
    _trusted(producer, commit, repository, default_branch)
    if (
        type(document.get("format")) is not int
        or document.get("format") != 1
        or document.get("nvx_commit") != commit
        or document.get("architecture") != "x86_64"
        or document.get("backend") != "kvm"
        or document.get("source_package") != _source_package(producer.get("event"))
    ):
        raise ScriptError("static qualification identity does not match")
    qualification = require_object(document.get("qualification"), "qualification")
    results = require_object(qualification.get("jobs"), "qualification job results")
    if qualification.get("kvm") != "pass" or _qualification(results) != "pass":
        raise ScriptError("static runtime is not KVM-qualified (pending or failed)")
    if any(
        document.get(name) != value
        for name, value in _bindings(binary, build_directory).items()
    ):
        raise ScriptError("static qualification artifact bindings do not match")
