# pyright: reportPrivateUsage=false

"""Shared helpers for the host tooling's unit tests."""

import contextlib
import itertools
import json
import os
import shutil
import struct
from collections.abc import Generator, Mapping
from pathlib import Path, PurePosixPath
from typing import Any
from unittest.mock import patch

import yaml
from nvx_tools import azurelinux, build, common, nvx_cli, ubuntu
from nvx_tools.build_constants import (
    AlpineBuildConstants,
    AzureLinuxBuildConstants,
    BuildConstants,
    GuestRustBuildConstants,
    InitramfsBuildConstants,
    KernelBuildConstants,
    OpenVMMBuildConstants,
    ReleaseBuildConstants,
    UbuntuBuildConstants,
)

# The directory, under a platform's runs, of the benchmarks of the microVM ABI
# series that this checkout's benchmarks record, which the benchmark actions
# name.
MICROVM_RUN_DIRECTORY = (
    f"microvm-v{OpenVMMBuildConstants.MICROVM_PERFORMANCE_ABI_VERSION}"
)


@contextlib.contextmanager
def without_nvx_variable() -> Generator[None]:
    with patch.dict(os.environ):
        os.environ.pop(nvx_cli.VARIABLE, None)
        yield


def elf_file(
    segments: tuple[tuple[int, bytes], ...] = ((1, b"code"),),
    *,
    elf_type: int = 2,
    elf_class: int = 2,
    stack_flags: int | None = None,
) -> bytes:
    """Returns a minimal ELF file with one program header for each segment, and
    a ``PT_GNU_STACK`` header with ``stack_flags`` unless it is ``None``."""
    headers = [(segment_type, 4, payload) for segment_type, payload in segments]
    if stack_flags is not None:
        headers.append((0x6474E551, stack_flags, b""))
    header_size, entry_size = 64, 56
    payload_offset = header_size + entry_size * len(headers)
    program_headers = b""
    payloads = b""
    for segment_type, flags, payload in headers:
        program_headers += struct.pack(
            "<IIQQQQQQ",
            segment_type,
            flags,
            payload_offset + len(payloads),
            0,
            0,
            len(payload),
            len(payload),
            8,
        )
        payloads += payload
    identity = b"\x7fELF" + bytes([elf_class, 1, 1]) + bytes(9)
    header = struct.pack(
        "<16sHHIQQQIHHHHHH",
        identity,
        elf_type,
        62,
        1,
        0,
        header_size,
        0,
        0,
        header_size,
        entry_size,
        len(headers),
        64,
        0,
        0,
    )
    return header + program_headers + payloads


def write_release_fixture(
    root: Path,
) -> tuple[dict[str, Path], dict[str, object], str]:
    build_dir = root / "build"
    source_dir = build_dir / "sources"
    openvmm_dir = root / "openvmm"
    binary_name = "openvmm.exe" if os.name == "nt" else "openvmm"
    binary = openvmm_dir / "target" / "release" / binary_name
    revision = "0bc357bbcf3a654b63dfb51f1103c5751bf3d31f"
    guest_names = ReleaseBuildConstants.GUEST_ARTIFACT_NAMES
    # The guest artifacts' inputs, and the sources of the nvx executable that
    # the release ships, whose host side no guest artifact reads.
    source_files = (
        set(build._initramfs_source_files())
        | set(ubuntu.customization_files())
        | set(azurelinux.input_files())
        | set(nvx_cli.source_files())
    )
    for source in source_files:
        destination = root / source.relative_to(BuildConstants.REPO_ROOT)
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, destination)
    for path in (
        binary,
        *(build_dir / name for name in guest_names),
        root / "LICENSE",
        root / "README.md",
        root / "THIRD_PARTY_NOTICES.md",
        openvmm_dir / "LICENSE",
        root / "kernel" / "COPYING-LINUX",
    ):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(path.name.encode("ascii"))
    # The release build of nvx, static as the Linux packages require, and
    # its provenance.
    nvx_binary = root / "nvx" / "target" / "release" / nvx_cli.binary_path().name
    nvx_binary.parent.mkdir(parents=True, exist_ok=True)
    nvx_binary.write_bytes(elf_file())
    (build_dir / nvx_cli.PROVENANCE_NAME).write_text(
        json.dumps(nvx_cli.provenance_record(nvx_binary, nvx_cli.release_target())),
        encoding="utf-8",
    )
    for artifact_name, manifest_name in (
        (
            "initramfs-ubuntu.cpio.gz",
            "initramfs-ubuntu.cpio.gz.packages.json",
        ),
        ("ubuntu-distro.erofs", "ubuntu-distro.erofs.manifest.json"),
    ):
        artifact = build_dir / artifact_name
        input_sha256 = ubuntu.converter_input_sha256(ubuntu.customization_files())
        (build_dir / manifest_name).write_text(
            json.dumps(
                {
                    "format": 1,
                    "guest": "ubuntu",
                    "artifact": artifact.name,
                    "artifact_sha256": common.sha256_file(artifact),
                    "input_sha256": input_sha256,
                    "packages": [],
                }
            ),
            encoding="utf-8",
        )
    (build_dir / AzureLinuxBuildConstants.PACKAGE_MANIFEST_NAME).write_text(
        json.dumps(
            {
                "format": AzureLinuxBuildConstants.PACKAGE_MANIFEST_VERSION,
                "guest": AzureLinuxBuildConstants.GUEST_NAME,
                "artifact": AzureLinuxBuildConstants.INITRAMFS_NAME,
                "artifact_sha256": common.sha256_file(
                    build_dir / AzureLinuxBuildConstants.INITRAMFS_NAME
                ),
                "package_manifest_format": (
                    AzureLinuxBuildConstants.PACKAGE_MANIFEST_FORMAT
                ),
                "image": AzureLinuxBuildConstants.IMAGE,
                "input_sha256": azurelinux.input_sha256(),
            }
        ),
        encoding="utf-8",
    )
    generated_config = build_dir / "vmlinux.config"
    generated_config.write_text(
        "\n".join(
            (
                *KernelBuildConstants.REQUIRED_DIRECT_BOOT_CONFIG,
                *KernelBuildConstants.REQUIRED_VIRTIO_CONSOLE_CONFIG,
                *KernelBuildConstants.REQUIRED_SHARED_STATUS_CONFIG,
                *KernelBuildConstants.REQUIRED_SANDBOX_CONFIG,
                *KernelBuildConstants.REQUIRED_NETWORK_CONFIG,
                *KernelBuildConstants.REQUIRED_TIME_ABI_CONFIG,
                *KernelBuildConstants.REQUIRED_HARDENING_CONFIG,
            )
        )
        + "\n",
        encoding="utf-8",
    )
    manifest = {
        "format": 1,
        "distribution": {"name": "nvx", "version": "0.1.0"},
        "openvmm": {
            "microvm_abi_version": OpenVMMBuildConstants.MICROVM_ABI_VERSION,
            "time_abi_version": 1,
            "restore_packet_version": 1,
            "control_session_protocol_version": 1,
            "control_contract_revision": "nvx-microvm-v2-control-v2",
        },
        "guest_rust": {
            "toolchain": GuestRustBuildConstants.TOOLCHAIN,
            "target": GuestRustBuildConstants.TARGET,
            "architectures": {
                "aarch64": {"target": GuestRustBuildConstants.ARM_TARGET}
            },
        },
        "linux": {
            "version": KernelBuildConstants.VERSION,
            "upstream_url": KernelBuildConstants.URL,
            "upstream_archive_sha256": KernelBuildConstants.SHA256,
            "source_cache": (
                Path(BuildConstants.CACHE_DIRECTORY_NAME)
                / KernelBuildConstants.SOURCE_DIRECTORY_NAME
                / KernelBuildConstants.SOURCE_NAME
            ).as_posix(),
            "source_archive": (
                BuildConstants.SOURCE_RELATIVE_DIRECTORY
                / KernelBuildConstants.SOURCE_DIRECTORY_NAME
                / KernelBuildConstants.SOURCE_ARCHIVE_NAME
            ).as_posix(),
            "generated_final_config": "build/vmlinux.config",
            "input_config": "kernel/config-microvm",
            "patches": ["kernel/patches/example.patch"],
        },
        "alpine": {
            "version": "3.24.1",
            "branch": "v3.24",
            "architecture": "x86_64",
            "minirootfs_url": (
                "https://dl-cdn.alpinelinux.org/alpine/v3.24/releases/"
                "x86_64/alpine-minirootfs-3.24.1-x86_64.tar.gz"
            ),
            "minirootfs_sha256": AlpineBuildConstants.MINIROOTFS_SHA256,
            "guest_sources": [
                "guest/common",
                *GuestRustBuildConstants.SOURCE_PATHS,
            ],
            "package_manifests": ["build/initramfs.cpio.gz.packages.json"],
            "source_output": "build/sources/alpine",
        },
        "ubuntu": {
            "distribution": "Ubuntu Base",
            "version": UbuntuBuildConstants.VERSION,
            "codename": UbuntuBuildConstants.CODENAME,
            "architecture": UbuntuBuildConstants.ARCHITECTURE,
            "base_url": UbuntuBuildConstants.BASE_URL,
            "base_sha256": UbuntuBuildConstants.BASE_SHA256,
            "archive_keyring_url": (UbuntuBuildConstants.ARCHIVE_KEYRING_URL),
            "archive_keyring_sha256": (UbuntuBuildConstants.ARCHIVE_KEYRING_SHA256),
            "package_lock": "ubuntu/packages.lock.json",
            "package_lock_sha256": ubuntu.package_lock_sha256(),
            "guest_sources": [
                "guest/common",
                "guest/ubuntu",
                "ubuntu/packages.lock.json",
                *GuestRustBuildConstants.SOURCE_PATHS,
            ],
            "package_manifests": [
                "build/initramfs-ubuntu.cpio.gz.packages.json",
                "build/ubuntu-distro.erofs.manifest.json",
            ],
            "source_output": "build/sources/ubuntu",
            "erofs_converter_format": UbuntuBuildConstants.EROFS_FORMAT,
        },
        "azurelinux": {
            "distribution": "Azure Linux",
            "version": AzureLinuxBuildConstants.VERSION,
            "architecture": AzureLinuxBuildConstants.ARCHITECTURE,
            "image": AzureLinuxBuildConstants.IMAGE,
            "package_lock": "azurelinux/packages.lock.json",
            "package_lock_sha256": azurelinux.package_lock_sha256(),
            "guest_sources": [
                *(
                    path.as_posix()
                    for path in AzureLinuxBuildConstants.GUEST_SOURCE_DIRECTORIES
                ),
                "azurelinux/packages.lock.json",
                *GuestRustBuildConstants.SOURCE_PATHS,
            ],
            "package_manifests": [
                (
                    Path(BuildConstants.BUILD_DIRECTORY_NAME)
                    / AzureLinuxBuildConstants.PACKAGE_MANIFEST_NAME
                ).as_posix()
            ],
        },
    }
    (root / "SOURCE-MANIFEST.json").write_text(
        json.dumps(manifest),
        encoding="utf-8",
    )
    kernel_inputs: dict[str, object] = {
        "source": {
            "version": KernelBuildConstants.VERSION,
            "patches": [
                {
                    "path": "kernel/patches/example.patch",
                    "sha256": "2" * 64,
                }
            ],
        },
        "input_config": {
            "path": "kernel/config-microvm",
            "sha256": "1" * 64,
        },
    }
    (build_dir / OpenVMMBuildConstants.PROVENANCE_NAME).write_text(
        json.dumps(
            {
                "format": 1,
                "source_revision": revision,
                "source_clean": True,
                "executable_sha256": common.sha256_file(binary),
            }
        ),
        encoding="utf-8",
    )
    (build_dir / KernelBuildConstants.PROVENANCE_NAME).write_text(
        json.dumps(
            {
                "format": 1,
                **kernel_inputs,
                "kernel_sha256": common.sha256_file(build_dir / "vmlinux"),
                "config_sha256": common.sha256_file(generated_config),
            }
        ),
        encoding="utf-8",
    )
    (build_dir / InitramfsBuildConstants.PROVENANCE_NAME).write_text(
        json.dumps(
            {
                "format": 1,
                "inputs": build.initramfs_provenance_inputs(),
                "initramfs_sha256": common.sha256_file(build_dir / "initramfs.cpio.gz"),
                "package_manifest_sha256": common.sha256_file(
                    build_dir / "initramfs.cpio.gz.packages.json"
                ),
            }
        ),
        encoding="utf-8",
    )
    paths = {
        "build": build_dir,
        "source": source_dir,
        "openvmm": openvmm_dir,
        "binary": binary,
        "nvx": nvx_binary,
    }
    return paths, kernel_inputs, revision


def posix_shell() -> str | None:
    shell = shutil.which("sh")
    if shell is None:
        git = shutil.which("git")
        git_shell = Path(git).parent.parent / "bin" / "sh.exe" if git else None
        if git_shell is not None and git_shell.is_file():
            shell = str(git_shell)
    return shell


def shell_function(source: str, name: str) -> str:
    start = source.index(f"\n{name}() {{\n") + 1
    return source[start : source.index("\n}\n", start) + 3]


def composite_action_step(action: str, step_name: str) -> str:
    lines = action.splitlines()
    start = lines.index(f"    - name: {step_name}")
    end = next(
        (
            index
            for index, line in enumerate(lines[start + 1 :], start + 1)
            if line.startswith("    - ")
        ),
        len(lines),
    )
    return "\n".join(lines[start:end])


def composite_action_script(action: str, step_name: str) -> str:
    lines = composite_action_step(action, step_name).splitlines()
    start = lines.index("      run: |") + 1
    end = next(
        (
            index
            for index, line in enumerate(lines[start:], start)
            if line and not line.startswith("        ")
        ),
        len(lines),
    )
    return "\n".join(line[8:] for line in lines[start:end])


def yaml_scalar(configuration: str, field: str) -> str:
    lines = configuration.splitlines()
    for index, line in enumerate(lines):
        stripped = line.lstrip()
        if stripped.startswith("- "):
            stripped = stripped[2:]
        if not stripped.startswith(f"{field}: "):
            continue
        value = stripped[len(field) + 2 :].rstrip()
        indent = len(line) - len(line.lstrip())
        if line.lstrip().startswith("- "):
            indent += 2
        values: list[str] = [] if value in {">", ">-", "|", "|-"} else [value]
        for block_line in lines[index + 1 :]:
            block_value = block_line.strip()
            if block_value and len(block_line) - len(block_line.lstrip()) <= indent:
                break
            if block_value:
                values.append(block_value)
        return " ".join(values)
    raise AssertionError(f"configuration has no {field} field")


def outer_parentheses_enclose(expression: str) -> bool:
    expression = expression.strip()
    if not expression.startswith("("):
        return False
    depth = 0
    quote: str | None = None
    for index, character in enumerate(expression):
        if quote is not None:
            if character == quote and (index == 0 or expression[index - 1] != "\\"):
                quote = None
            continue
        if character in {"'", '"'}:
            quote = character
        elif character == "(":
            depth += 1
        elif character == ")":
            depth -= 1
            if depth == 0 and index != len(expression) - 1:
                return False
            if depth < 0:
                return False
    return depth == 0 and quote is None


def expression_conjuncts(expression: str) -> list[str]:
    """Split a GitHub Actions expression at its top-level && operators."""
    expression = " ".join(expression.split())
    if expression.startswith("${{") and expression.endswith("}}"):
        expression = expression[3:-2].strip()
    conjuncts: list[str] = []
    depth = 0
    quoted = False
    start = 0
    for index, character in enumerate(expression):
        if character == "'":
            quoted = not quoted
        elif quoted:
            continue
        elif character == "(":
            depth += 1
        elif character == ")":
            depth -= 1
        elif depth == 0 and expression.startswith("&&", index):
            conjuncts.append(expression[start:index].strip())
            start = index + 2
    conjuncts.append(expression[start:].strip())
    return conjuncts


# The components of each guest artifact job in ci.yml.
REUSE_JOBS = (("kernel", "alpine"), ("ubuntu", "azurelinux"))


def guest_uploads() -> dict[str, tuple[str, set[str]]]:
    """Return the job that uploads each guest-* artifact of ci.yml, and the
    names of the files in it, by artifact name."""
    workflow = yaml.safe_load(
        (BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(
            encoding="utf-8"
        )
    )
    uploads: dict[str, tuple[str, set[str]]] = {}
    for job_name, job in workflow["jobs"].items():
        for step in job.get("steps", []):
            arguments = step.get("with", {})
            if str(step.get("uses", "")).startswith("actions/upload-artifact@") and str(
                arguments.get("name", "")
            ).startswith("guest-"):
                uploads[arguments["name"]] = (
                    job_name,
                    {PurePosixPath(path).name for path in arguments["path"].split()},
                )
    return uploads


def workflow_job(workflow: str, job_name: str) -> str:
    lines = workflow.splitlines()
    start = lines.index(f"  {job_name}:")
    end = next(
        (
            index
            for index, line in enumerate(lines[start + 1 :], start + 1)
            if len(line) > 2 and line[:2] == "  " and not line[2].isspace()
        ),
        len(lines),
    )
    return "\n".join(lines[start:end])


def composite_action_steps(action: str) -> list[str]:
    lines = action.splitlines()
    starts = [index for index, line in enumerate(lines) if line.startswith("    - ")]
    return [
        "\n".join(lines[start:end])
        for start, end in zip(starts, starts[1:] + [len(lines)], strict=True)
    ]


def workflow_step(workflow: str, job_name: str, step_name: str) -> str:
    lines = workflow_job(workflow, job_name).splitlines()
    start = lines.index(f"      - name: {step_name}")
    end = next(
        (
            index
            for index, line in enumerate(lines[start + 1 :], start + 1)
            if line.startswith("      - ")
        ),
        len(lines),
    )
    return "\n".join(lines[start:end])


def yaml_field(configuration: str, field: str) -> list[str]:
    """Return the first value of a field, with one entry per literal block line."""
    lines = configuration.splitlines()
    for index, line in enumerate(lines):
        stripped = line.lstrip()
        if not stripped.startswith(f"{field}: "):
            continue
        value = stripped[len(field) + 2 :].rstrip()
        if value != "|":
            return [value]
        indent = len(line) - len(stripped)
        values: list[str] = []
        for block_line in lines[index + 1 :]:
            block_value = block_line.strip()
            if block_value and len(block_line) - len(block_line.lstrip()) <= indent:
                break
            if block_value:
                values.append(block_value)
        return values
    raise AssertionError(f"configuration has no {field} field")


def matrix_legs(job: Mapping[str, Any]) -> list[dict[str, Any]]:
    """Return the inputs that each leg of a job that calls a reusable workflow
    passes, with the expressions of its matrix and strategy resolved; a job
    without a matrix has one leg."""
    strategy: Mapping[str, Any] = job.get("strategy", {})
    matrix: dict[str, list[Any]] = dict(strategy.get("matrix", {}))
    if {"include", "exclude"} & set(matrix):
        raise AssertionError(f"unsupported matrix: {matrix}")
    combinations = [
        dict(zip(matrix, values, strict=True))
        for values in itertools.product(*matrix.values())
    ]
    legs: list[dict[str, Any]] = []
    for combination in combinations:
        expressions: dict[str, Any] = {
            f"${{{{ matrix.{name} }}}}": value for name, value in combination.items()
        }
        expressions["${{ strategy.job-total }}"] = len(combinations)

        def resolve(value: Any, expressions: dict[str, Any] = expressions) -> Any:
            if not isinstance(value, str):
                return value
            if value in expressions:
                return expressions[value]
            for expression, replacement in expressions.items():
                value = value.replace(expression, str(replacement))
            return value

        legs.append(
            {name: resolve(value) for name, value in job.get("with", {}).items()}
        )
    return legs
