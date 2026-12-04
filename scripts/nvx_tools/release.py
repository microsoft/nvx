"""Source collection, verification, and release packaging workflows."""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import uuid
import zipfile
from collections.abc import Callable, Collection, Mapping, Sequence
from pathlib import Path, PurePosixPath
from typing import cast

from . import nvx_cli
from .archive import create_reproducible_release_archive, create_reproducible_tar_gz
from .azurelinux import input_sha256 as azurelinux_input_sha256
from .azurelinux import package_lock_sha256 as azurelinux_package_lock_sha256
from .build import (
    assert_required_kernel_config,
    build_docker_linux_source,
    initramfs_provenance_inputs,
    kernel_provenance_inputs,
)
from .build_config import DockerBuildConfig, KernelBuildConfig
from .build_constants import (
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
from .collect_alpine_sources import collect_alpine_sources
from .collect_ubuntu_sources import collect_ubuntu_sources
from .common import (
    ScriptError,
    VerifiedChecksumInventory,
    architecture_kwargs,
    artifact_path,
    openvmm_binary_path,
    openvmm_git_state,
    require_file,
    sha256_file,
    verify_sha256_sums,
    write_sha256_sums,
)
from .guest_binaries import (
    guest_binary_source_files,
    pinned_guest_rust_toolchain,
)
from .kernel_config import configuration_problems
from .ubuntu import converter_input_sha256, customization_files, package_lock_sha256

GITHUB_API_VERSION = "2022-11-28"
# The guest artifact components that a package ships, as the `components`
# input of the build-guest-artifacts action names them, and the files of each
# in build/. No package ships the CI debug kernel, so it is none.
GUEST_ARTIFACT_COMPONENTS: Mapping[str, tuple[str, ...]] = {
    "kernel": (
        KernelBuildConstants.BINARY_NAME,
        KernelBuildConstants.CONFIG_NAME,
        KernelBuildConstants.PROVENANCE_NAME,
    ),
    "alpine": (
        AlpineBuildConstants.INITRAMFS_NAME,
        AlpineBuildConstants.PACKAGE_MANIFEST_NAME,
        InitramfsBuildConstants.PROVENANCE_NAME,
    ),
    "ubuntu": (
        UbuntuBuildConstants.INITRAMFS_NAME,
        UbuntuBuildConstants.PACKAGE_MANIFEST_NAME,
        UbuntuBuildConstants.DISTRO_NAME,
        UbuntuBuildConstants.DISTRO_MANIFEST_NAME,
        UbuntuBuildConstants.SCRATCH_TEMPLATE_NAME,
    ),
    "azurelinux": (
        AzureLinuxBuildConstants.INITRAMFS_NAME,
        AzureLinuxBuildConstants.PACKAGE_MANIFEST_NAME,
    ),
}


def _kernel_artifact_names(architecture: str) -> tuple[str, str, str]:
    if architecture == "x86_64":
        return (
            KernelBuildConstants.BINARY_NAME,
            KernelBuildConstants.CONFIG_NAME,
            KernelBuildConstants.PROVENANCE_NAME,
        )
    kernel = KernelBuildConfig.for_architecture(architecture).output.name
    return kernel, f"{kernel}.config", f"{kernel}.provenance.json"


def _guest_artifact_components(architecture: str) -> dict[str, tuple[str, ...]]:
    components = dict(GUEST_ARTIFACT_COMPONENTS)
    components["kernel"] = _kernel_artifact_names(architecture)
    if architecture == "aarch64":
        del components["azurelinux"]
    return components


class _ReleaseRestoreError(ScriptError):
    """Raised when release publication and restoration both fail."""


def create_release_archive(source: Path, destination: Path) -> None:
    if source.is_symlink():
        raise ScriptError(f"release package directory must not be a symlink: {source}")
    source = source.resolve()
    destination = destination.resolve()
    if destination == source or source in destination.parents:
        raise ScriptError("release archive destination must be outside its source")
    accepted_inventory = verify_sha256_sums(source)
    destination.parent.mkdir(parents=True, exist_ok=True)
    staging = destination.with_name(f".staging-{uuid.uuid4().hex}-{destination.name}")
    snapshot_parent = Path(
        tempfile.mkdtemp(
            prefix=f".snapshot-{uuid.uuid4().hex}-",
            dir=destination.parent,
        )
    )
    snapshot_parent.chmod(0o700)
    snapshot = snapshot_parent / source.name
    try:
        _capture_release_snapshot(source, snapshot, accepted_inventory)
        create_reproducible_release_archive(snapshot, staging)
        _verify_release_archive(staging, source.name, accepted_inventory)
        staging.replace(destination)
    finally:
        staging.unlink(missing_ok=True)
        shutil.rmtree(snapshot_parent, ignore_errors=True)
    print(f">> archived {source} as {destination}")


def _same_file_identity(first: os.stat_result, second: os.stat_result) -> bool:
    return first.st_dev == second.st_dev and first.st_ino == second.st_ino


def _require_safe_source_parents(root: Path, relative: PurePosixPath) -> None:
    root_metadata = root.lstat()
    if stat.S_ISLNK(root_metadata.st_mode) or not stat.S_ISDIR(root_metadata.st_mode):
        raise ScriptError(f"release snapshot source is not a directory: {root}")
    current = root
    for part in relative.parts[:-1]:
        current /= part
        metadata = current.lstat()
        if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISDIR(metadata.st_mode):
            raise ScriptError(
                f"release snapshot source has an unsafe directory: {relative}"
            )


def _copy_pinned_regular_file(
    source_root: Path,
    snapshot_root: Path,
    relative_name: str,
    expected_sha256: str,
) -> None:
    relative = PurePosixPath(relative_name)
    _require_safe_source_parents(source_root, relative)
    source = source_root.joinpath(*relative.parts)
    before = source.lstat()
    if stat.S_ISLNK(before.st_mode) or not stat.S_ISREG(before.st_mode):
        raise ScriptError(
            f"release snapshot source is not a regular file: {relative_name}"
        )

    flags = os.O_RDONLY | getattr(os, "O_BINARY", 0)
    flags |= getattr(os, "O_NOFOLLOW", 0)
    descriptor = os.open(source, flags)
    try:
        opened = os.fstat(descriptor)
        after_open = source.lstat()
        if (
            not stat.S_ISREG(opened.st_mode)
            or not stat.S_ISREG(after_open.st_mode)
            or not _same_file_identity(before, opened)
            or not _same_file_identity(opened, after_open)
        ):
            raise ScriptError(
                f"release snapshot source changed while opening: {relative_name}"
            )

        destination = snapshot_root.joinpath(*relative.parts)
        destination.parent.mkdir(parents=True, exist_ok=True)
        digest = hashlib.sha256()
        with os.fdopen(descriptor, "rb", closefd=False) as source_file:
            with destination.open("xb") as destination_file:
                while chunk := source_file.read(1024 * 1024):
                    destination_file.write(chunk)
                    digest.update(chunk)
            after_read = os.fstat(descriptor)
        if not _same_file_identity(opened, after_read):
            raise ScriptError(
                f"release snapshot source changed while reading: {relative_name}"
            )
        actual_sha256 = digest.hexdigest()
        if actual_sha256 != expected_sha256:
            raise ScriptError(
                f"release snapshot source changed for {relative_name}: "
                f"{actual_sha256}, expected {expected_sha256}"
            )
        destination.chmod(
            0o755 if relative.parts[0] == "bin" or before.st_mode & 0o111 else 0o644
        )
    finally:
        os.close(descriptor)


def _capture_release_snapshot(
    source: Path,
    snapshot: Path,
    accepted: VerifiedChecksumInventory,
) -> None:
    snapshot.mkdir(mode=0o700)
    expected_files = dict(accepted.files)
    expected_files["SHA256SUMS"] = accepted.checksum_sha256
    for relative_name, expected_sha256 in sorted(expected_files.items()):
        _copy_pinned_regular_file(
            source,
            snapshot,
            relative_name,
            expected_sha256,
        )
    captured = verify_sha256_sums(snapshot)
    if captured != accepted:
        raise ScriptError(
            "captured release snapshot does not match the accepted source inventory"
        )


def _canonical_archive_member(name: str, *, is_directory: bool) -> str:
    normalized_name = name[:-1] if is_directory and name.endswith("/") else name
    path = PurePosixPath(normalized_name)
    if (
        not normalized_name
        or "\\" in normalized_name
        or path.is_absolute()
        or "." in path.parts
        or ".." in path.parts
        or any(":" in part for part in path.parts)
        or path.as_posix() != normalized_name
        or (not is_directory and name.endswith("/"))
    ):
        raise ScriptError(f"unsafe path in release archive: {name}")
    return normalized_name


def _validate_archive_layout(
    entries: Sequence[tuple[str, bool]],
    *,
    expected_root: str | None = None,
) -> tuple[str, dict[str, bool]]:
    layout: dict[str, bool] = {}
    for name, is_directory in entries:
        canonical = _canonical_archive_member(name, is_directory=is_directory)
        if canonical in layout:
            raise ScriptError(f"duplicate path in release archive: {canonical}")
        layout[canonical] = is_directory
    roots = {PurePosixPath(name).parts[0] for name in layout}
    if len(roots) != 1:
        raise ScriptError("release archive must contain exactly one package root")
    root = roots.pop()
    if expected_root is not None and root != expected_root:
        raise ScriptError(f"release archive root is {root}, expected {expected_root}")
    if root in layout and layout[root] is not True:
        raise ScriptError("release archive package root must be a directory")
    if expected_root is not None:
        if layout.get(root) is not True:
            raise ScriptError("release archive omits its package root directory")
        for name in layout:
            parent = PurePosixPath(name).parent
            while parent != PurePosixPath("."):
                parent_name = parent.as_posix()
                if layout.get(parent_name) is not True:
                    raise ScriptError(
                        f"release archive omits directory entry {parent_name}"
                    )
                parent = parent.parent
    return root, layout


def _release_archive_layout(
    archive_path: Path,
    *,
    expected_root: str | None = None,
) -> tuple[str, dict[str, bool]]:
    try:
        if archive_path.name.endswith(".tar.gz"):
            with tarfile.open(archive_path, "r:gz") as archive:
                entries: list[tuple[str, bool]] = []
                for member in archive.getmembers():
                    if not (member.isfile() or member.isdir()):
                        raise ScriptError(
                            f"unsupported entry in release archive: {member.name}"
                        )
                    entries.append((member.name, member.isdir()))
            return _validate_archive_layout(entries, expected_root=expected_root)
        if archive_path.suffix == ".zip":
            with zipfile.ZipFile(archive_path) as archive:
                entries = []
                for member in archive.infolist():
                    is_directory = member.is_dir()
                    file_type = (member.external_attr >> 16) & 0o170000
                    allowed_types = (
                        (0, stat.S_IFDIR) if is_directory else (0, stat.S_IFREG)
                    )
                    if file_type not in allowed_types:
                        raise ScriptError(
                            f"unsupported entry in release archive: {member.filename}"
                        )
                    entries.append((member.filename, is_directory))
            return _validate_archive_layout(entries, expected_root=expected_root)
    except (tarfile.TarError, zipfile.BadZipFile) as error:
        raise ScriptError(
            f"invalid release archive {archive_path.name}: {error}"
        ) from error
    raise ScriptError(f"unsupported release archive: {archive_path.name}")


def release_package_executables(platform: str) -> tuple[str, ...]:
    """Return the paths of the executables that every package of the release
    platform `platform`, such as linux-kvm, ships: OpenVMM and nvx."""
    suffix = ".exe" if platform.startswith("windows-") else ""
    return tuple(
        f"bin/{name}{suffix}"
        for name in (OpenVMMBuildConstants.BINARY_NAME, nvx_cli.BINARY_NAME)
    )


def require_release_package_executables(archive_path: Path, platform: str) -> None:
    """Fail unless the release archive at `archive_path` ships the executables
    of `platform`, which its member list shows without extracting it."""
    root, layout = _release_archive_layout(archive_path)
    missing = [
        path
        for path in release_package_executables(platform)
        if layout.get(f"{root}/{path}") is not False
    ]
    if missing:
        raise ScriptError(f"{archive_path.name} does not ship {', '.join(missing)}")


def _extract_release_archive(archive_path: Path, destination: Path) -> None:
    _release_archive_layout(archive_path)
    try:
        if archive_path.name.endswith(".tar.gz"):
            with tarfile.open(archive_path, "r:gz") as archive:
                for member in archive.getmembers():
                    canonical = _canonical_archive_member(
                        member.name,
                        is_directory=member.isdir(),
                    )
                    target = destination.joinpath(*PurePosixPath(canonical).parts)
                    if member.isdir():
                        target.mkdir(parents=True, exist_ok=True)
                        target.chmod(member.mode & 0o777)
                        continue
                    target.parent.mkdir(parents=True, exist_ok=True)
                    source = archive.extractfile(member)
                    if source is None:
                        raise ScriptError(
                            f"could not read release archive entry: {member.name}"
                        )
                    with source, target.open("xb") as output:
                        shutil.copyfileobj(source, output, length=1024 * 1024)
                    target.chmod(member.mode & 0o777)
            return
        if archive_path.suffix == ".zip":
            with zipfile.ZipFile(archive_path) as archive:
                for member in archive.infolist():
                    is_directory = member.is_dir()
                    canonical = _canonical_archive_member(
                        member.filename,
                        is_directory=is_directory,
                    )
                    target = destination.joinpath(*PurePosixPath(canonical).parts)
                    mode = (member.external_attr >> 16) & 0o777
                    if is_directory:
                        target.mkdir(parents=True, exist_ok=True)
                        if mode:
                            target.chmod(mode)
                        continue
                    target.parent.mkdir(parents=True, exist_ok=True)
                    with archive.open(member) as source, target.open("xb") as output:
                        shutil.copyfileobj(source, output, length=1024 * 1024)
                    if mode:
                        target.chmod(mode)
            return
    except (tarfile.TarError, zipfile.BadZipFile) as error:
        raise ScriptError(
            f"invalid release archive {archive_path.name}: {error}"
        ) from error
    raise ScriptError(f"unsupported release archive: {archive_path.name}")


def _filesystem_archive_layout(destination: Path) -> dict[str, bool]:
    layout: dict[str, bool] = {}
    for path in destination.rglob("*"):
        metadata = path.lstat()
        relative = path.relative_to(destination).as_posix()
        if stat.S_ISLNK(metadata.st_mode):
            raise ScriptError(f"release archive extracted a symlink: {relative}")
        if stat.S_ISDIR(metadata.st_mode):
            layout[relative] = True
        elif stat.S_ISREG(metadata.st_mode):
            layout[relative] = False
        else:
            raise ScriptError(f"release archive extracted a special file: {relative}")
    return layout


def _verify_release_archive(
    archive_path: Path,
    expected_root: str,
    accepted: VerifiedChecksumInventory,
) -> None:
    root, archived_layout = _release_archive_layout(
        archive_path,
        expected_root=expected_root,
    )
    extraction = Path(
        tempfile.mkdtemp(
            prefix=f".{archive_path.name}.verify-",
            dir=archive_path.parent,
        )
    )
    try:
        _extract_release_archive(archive_path, extraction)
        extracted_layout = _filesystem_archive_layout(extraction)
        if extracted_layout != archived_layout:
            raise ScriptError(
                "release archive extraction did not preserve its exact member layout"
            )
        archived = verify_sha256_sums(extraction / root)
        if archived != accepted:
            raise ScriptError(
                "release archive does not match the accepted source inventory"
            )
    finally:
        shutil.rmtree(extraction, ignore_errors=True)


def _copy_release_file(source: Path, destination: Path) -> None:
    require_file(source, source.name)
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, destination)


def _validate_alpine_sources(package_manifests: list[Path]) -> frozenset[str]:
    source_root = BuildConstants.SOURCE_DIR / AlpineBuildConstants.GUEST_NAME
    source_manifest_path = require_file(
        source_root / "manifest.json",
        "collected Alpine source manifest",
    )
    source_manifest = _read_json_object(
        source_manifest_path,
        "collected Alpine source manifest",
    )
    if source_manifest.get("format") != AlpineBuildConstants.SOURCE_MANIFEST_FORMAT:
        raise ScriptError(
            "collected Alpine sources use an unsupported manifest format; "
            "run collect-sources again"
        )
    recorded_executables = source_manifest.get("executables")
    if not isinstance(recorded_executables, list) or not all(
        isinstance(path, str) for path in cast(list[object], recorded_executables)
    ):
        raise ScriptError(
            "collected Alpine source manifest has an invalid executables list"
        )
    executables = frozenset(cast(list[str], recorded_executables))
    source_packages = cast(list[dict[str, str]], source_manifest["packages"])
    collected = {
        (package["package"], package["version"], package["commit"]): package
        for package in source_packages
    }
    missing: list[str] = []
    for manifest_path in package_manifests:
        package_manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        for package in package_manifest["packages"]:
            key = (
                package["name"],
                package["version"],
                package["aports_commit"],
            )
            if key not in collected:
                missing.append(f"{key[0]}-{key[1]} ({key[2]})")
    if missing:
        raise ScriptError(
            "collected Alpine sources do not cover packaged APKs: "
            + ", ".join(sorted(missing))
        )
    for package in collected.values():
        for field in ("recipe", "source_directory"):
            path = source_root / package[field]
            if not path.exists():
                raise ScriptError(
                    f"collected Alpine {field} is missing for "
                    f"{package['package']}: {path}"
                )
    checksummed = dict(verify_sha256_sums(source_root).files)
    for path in sorted(executables):
        if path not in checksummed or not path.startswith("recipes/"):
            raise ScriptError(
                f"collected Alpine executable is not a checksummed recipe file: {path}"
            )
    return executables


def _validate_ubuntu_sources(package_manifests: list[Path]) -> None:
    source_root = BuildConstants.SOURCE_DIR / UbuntuBuildConstants.GUEST_NAME
    source_manifest_path = require_file(
        source_root / "manifest.json",
        "collected Ubuntu source manifest",
    )
    source_manifest = json.loads(source_manifest_path.read_text(encoding="utf-8"))
    collected = {
        (package["source_name"], package["source_version"]): package
        for package in source_manifest["packages"]
    }
    missing: list[str] = []
    for manifest_path in package_manifests:
        package_manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        for package in package_manifest["packages"]:
            key = (package["source_name"], package["source_version"])
            if key not in collected:
                missing.append(f"{key[0]}={key[1]}")
    if missing:
        raise ScriptError(
            "collected Ubuntu sources do not cover packaged binaries: "
            + ", ".join(sorted(set(missing)))
        )
    for package in collected.values():
        dsc = source_root / package["dsc"]
        require_file(dsc, f"Ubuntu source metadata for {package['source_name']}")
        for source_file in package["files"]:
            require_file(
                source_root / source_file["path"],
                f"Ubuntu source member {source_file['name']}",
            )
    verify_sha256_sums(source_root)


def _create_source_archive(
    output: Path,
    inputs: list[tuple[Path, str]],
    *,
    mode: Callable[[tarfile.TarInfo], int] | None = None,
) -> None:
    print(f">> creating source archive {output}")
    create_reproducible_tar_gz(output, inputs, mode=mode)


def _project_source_archive(
    output: Path,
    version: str,
    package_manifests: list[Path],
    *,
    architecture: str = "x86_64",
) -> None:
    _, config_name, _ = _kernel_artifact_names(architecture)
    build_directory = Path(BuildConstants.BUILD_DIRECTORY_NAME)
    if architecture == "aarch64":
        build_directory /= architecture
    root = f"nvx-project-source-{version}"
    inputs = [
        (BuildConstants.REPO_ROOT / relative, f"{root}/{relative}")
        for relative in ReleaseBuildConstants.PROJECT_SOURCE_PATHS
    ]
    inputs.extend(
        (
            manifest,
            f"{root}/{build_directory.as_posix()}/{manifest.name}",
        )
        for manifest in package_manifests
    )
    inputs.append(
        (
            artifact_path(config_name, **architecture_kwargs(architecture)),
            f"{root}/{build_directory.as_posix()}/{config_name}",
        )
    )
    _create_source_archive(output, inputs)


def _alpine_source_archive(
    output: Path,
    version: str,
    package_manifests: list[Path],
    executables: frozenset[str],
) -> None:
    root = f"nvx-alpine-source-{version}"
    inputs = [
        (BuildConstants.SOURCE_DIR / AlpineBuildConstants.GUEST_NAME, f"{root}/sources")
    ]
    inputs.extend(
        (
            manifest,
            f"{root}/manifests/{manifest.name}",
        )
        for manifest in package_manifests
    )
    executable_members = {f"{root}/sources/{path}" for path in executables}

    def mode(member: tarfile.TarInfo) -> int:
        # Apply the recorded modes, which hosts such as Windows cannot store.
        if member.isdir() or member.name in executable_members:
            return 0o755
        return 0o644

    _create_source_archive(output, inputs, mode=mode)


def _ubuntu_source_archive(
    output: Path,
    version: str,
    package_manifests: list[Path],
) -> None:
    root = f"nvx-ubuntu-source-{version}"
    inputs = [
        (BuildConstants.SOURCE_DIR / UbuntuBuildConstants.GUEST_NAME, f"{root}/sources")
    ]
    inputs.extend(
        (
            manifest,
            f"{root}/manifests/{manifest.name}",
        )
        for manifest in package_manifests
    )
    _create_source_archive(output, inputs)


def _validate_linux_source_archive(path: Path, *, architecture: str = "x86_64") -> None:
    config = KernelBuildConfig.for_architecture(architecture)
    config_name = f"{config.output.name}.config"
    final_config = (
        BuildConstants.REPO_ROOT
        / BuildConstants.BUILD_DIRECTORY_NAME
        / "aarch64"
        / config_name
        if architecture == "aarch64"
        else artifact_path(KernelBuildConstants.CONFIG_NAME)
    )
    expected_members = {
        config_name: final_config.read_bytes(),
        "SOURCE-MANIFEST.json": (
            BuildConstants.REPO_ROOT / "SOURCE-MANIFEST.json"
        ).read_bytes(),
    }
    manifest = json.loads(expected_members["SOURCE-MANIFEST.json"])
    metadata = (
        manifest["linux"]["architectures"]["aarch64"]
        if architecture == "aarch64"
        else manifest["linux"]
    )
    expected_members.update(
        {
            patch: (BuildConstants.REPO_ROOT / patch).read_bytes()
            for patch in metadata["patches"]
        }
    )
    if architecture == "aarch64":
        for member in (config.input_config, config.derived_config):
            expected_members[member.as_posix()] = (
                BuildConstants.REPO_ROOT / member
            ).read_bytes()
    with tarfile.open(path, "r:gz") as archive:
        members = archive.getmembers()
        names = [member.name for member in members]
        driver = "hvc_nvx_mmio.c" if architecture == "aarch64" else "hvc_xe9.c"
        if not any(
            name.endswith(
                f"{KernelBuildConstants.SOURCE_NAME}/drivers/tty/hvc/{driver}"
            )
            for name in names
        ):
            description = "ARM platform MMIO" if architecture == "aarch64" else "xe9"
            raise ScriptError(
                f"{path} does not contain the patched {description} HVC driver"
            )
        for suffix, expected in expected_members.items():
            matches = [member for member in members if member.name.endswith(suffix)]
            if len(matches) != 1:
                raise ScriptError(
                    f"{path} contains {len(matches)} members ending in {suffix}"
                )
            extracted = archive.extractfile(matches[0])
            if extracted is None or extracted.read() != expected:
                raise ScriptError(f"{path} has stale contents for {suffix}")


def _validate_azurelinux_manifest(manifest_path: Path, initramfs: Path) -> None:
    manifest = _read_json_object(manifest_path, "Azure Linux initramfs manifest")
    if (
        manifest.get("format") != AzureLinuxBuildConstants.PACKAGE_MANIFEST_VERSION
        or manifest.get("guest") != AzureLinuxBuildConstants.GUEST_NAME
        or manifest.get("artifact") != initramfs.name
        or manifest.get("artifact_sha256") != sha256_file(initramfs)
        or manifest.get("package_manifest_format")
        != AzureLinuxBuildConstants.PACKAGE_MANIFEST_FORMAT
        or manifest.get("image") != AzureLinuxBuildConstants.IMAGE
    ):
        raise ScriptError("Azure Linux initramfs manifest is invalid")
    if manifest.get("input_sha256") != azurelinux_input_sha256():
        raise ScriptError(
            "Azure Linux initramfs manifest does not match the current build inputs"
        )


def _guest_release_inputs(
    *,
    include_azurelinux: bool,
    architecture: str = "x86_64",
) -> tuple[list[str], list[Path], list[Path], list[Path]]:
    kernel_name, config_name, _ = _kernel_artifact_names(architecture)
    if architecture == "aarch64" and include_azurelinux:
        raise ScriptError("ARM packages have no Azure Linux guest artifact contract")
    renamed = {
        KernelBuildConstants.BINARY_NAME: kernel_name,
        KernelBuildConstants.CONFIG_NAME: config_name,
    }
    guest_names = [
        renamed.get(name, name)
        for name in ReleaseBuildConstants.GUEST_ARTIFACT_NAMES
        if include_azurelinux
        or name not in ReleaseBuildConstants.AZURELINUX_ARTIFACT_NAMES
    ]
    for name in guest_names:
        require_file(
            artifact_path(name, **architecture_kwargs(architecture)),
            f"required guest artifact {name}",
        )
    alpine_manifests = [
        artifact_path(
            AlpineBuildConstants.PACKAGE_MANIFEST_NAME,
            **architecture_kwargs(architecture),
        )
    ]
    ubuntu_manifests = [
        artifact_path(
            UbuntuBuildConstants.PACKAGE_MANIFEST_NAME,
            **architecture_kwargs(architecture),
        ),
        artifact_path(
            UbuntuBuildConstants.DISTRO_MANIFEST_NAME,
            **architecture_kwargs(architecture),
        ),
    ]
    azurelinux_manifests: list[Path] = []
    if include_azurelinux:
        azurelinux_manifests.append(
            artifact_path(AzureLinuxBuildConstants.PACKAGE_MANIFEST_NAME)
        )
        _validate_azurelinux_manifest(
            azurelinux_manifests[0],
            artifact_path(AzureLinuxBuildConstants.INITRAMFS_NAME),
        )
    expected_input_sha256 = (
        converter_input_sha256(
            customization_files(architecture=architecture), architecture=architecture
        )
        if architecture != "x86_64"
        else converter_input_sha256(customization_files())
    )
    for artifact_name, manifest in zip(
        (UbuntuBuildConstants.INITRAMFS_NAME, UbuntuBuildConstants.DISTRO_NAME),
        ubuntu_manifests,
        strict=True,
    ):
        _validate_ubuntu_manifest(
            artifact_path(artifact_name, **architecture_kwargs(architecture)),
            manifest,
            expected_input_sha256,
        )
    return guest_names, alpine_manifests, ubuntu_manifests, azurelinux_manifests


def _validate_ubuntu_manifest(
    artifact: Path,
    manifest: Path,
    input_sha256: str,
) -> None:
    """Check that the Ubuntu manifest `manifest` describes `artifact` as built
    from the inputs whose digest is `input_sha256`."""
    document = _read_json_object(manifest, f"{artifact.name} manifest")
    mismatches = _manifest_mismatches(
        document,
        {
            "format": UbuntuBuildConstants.PACKAGE_MANIFEST_VERSION,
            "guest": UbuntuBuildConstants.GUEST_NAME,
            "artifact": artifact.name,
            "artifact_sha256": sha256_file(artifact),
            "input_sha256": input_sha256,
        },
    )
    if mismatches:
        raise ScriptError(
            f"Ubuntu artifact manifest does not match {artifact.name}: "
            f"{manifest.name} differs in {', '.join(mismatches)}"
        )


def _manifest_mismatches(
    document: dict[str, object],
    expected: dict[str, object],
) -> list[str]:
    """Describe each field of ``document`` that differs from ``expected``."""
    mismatches: list[str] = []
    for field, value in expected.items():
        if field not in document:
            recorded = "missing"
        elif document[field] == value:
            continue
        else:
            recorded = json.dumps(document[field])
        mismatches.append(
            f"{field} (manifest {recorded}, expected {json.dumps(value)})"
        )
    return mismatches


def _read_json_object(path: Path, description: str) -> dict[str, object]:
    try:
        value: object = json.loads(path.read_text(encoding="utf-8"))
    except (json.JSONDecodeError, OSError) as error:
        raise ScriptError(f"invalid {description}: {error}") from error
    if not isinstance(value, dict):
        raise ScriptError(f"invalid {description}: expected a JSON object")
    return cast(dict[str, object], value)


def _validate_openvmm_provenance(
    binary: Path,
    provenance_path: Path,
    *,
    architecture: str = "x86_64",
) -> dict[str, object]:
    provenance = _read_json_object(provenance_path, "OpenVMM build provenance")
    revision, source_clean = openvmm_git_state(OpenVMMBuildConstants.DIRECTORY)
    if (
        provenance.get("format") != OpenVMMBuildConstants.PROVENANCE_FORMAT
        or provenance.get("source_revision") != revision
        or provenance.get("source_clean") is not True
        or not source_clean
        or provenance.get("executable_sha256") != sha256_file(binary)
    ):
        raise ScriptError(
            "OpenVMM build provenance does not match the current clean pinned "
            "source and executable"
        )
    if architecture == "aarch64":
        nvx_cli.check_target(binary, nvx_cli.ARM_WINDOWS_RELEASE_TARGET)
    return provenance


def _validate_kernel_provenance(
    kernel: Path,
    kernel_config: Path,
    provenance_path: Path,
    *,
    architecture: str = "x86_64",
) -> dict[str, object]:
    provenance = _read_json_object(provenance_path, "kernel build provenance")
    expected_inputs = (
        kernel_provenance_inputs(architecture)
        if architecture != "x86_64"
        else kernel_provenance_inputs()
    )
    if (
        provenance.get("format") != KernelBuildConstants.PROVENANCE_FORMAT
        or provenance.get("source") != expected_inputs["source"]
        or provenance.get("input_config") != expected_inputs["input_config"]
        or provenance.get("kernel_sha256") != sha256_file(kernel)
        or provenance.get("config_sha256") != sha256_file(kernel_config)
    ):
        raise ScriptError(
            "kernel build provenance does not match the current source, config, "
            "and vmlinux"
        )
    assert_required_kernel_config(
        kernel_config,
        **(architecture_kwargs(architecture)),
    )
    return provenance


def _validate_initramfs_provenance(
    initramfs: Path,
    package_manifest: Path,
    provenance_path: Path,
    *,
    architecture: str = "x86_64",
) -> dict[str, object]:
    provenance = _read_json_object(
        provenance_path,
        "initramfs build provenance",
    )
    if (
        provenance.get("format") != InitramfsBuildConstants.PROVENANCE_FORMAT
        or provenance.get("inputs")
        != (
            initramfs_provenance_inputs(architecture)
            if architecture != "x86_64"
            else initramfs_provenance_inputs()
        )
        or provenance.get("initramfs_sha256") != sha256_file(initramfs)
        or provenance.get("package_manifest_sha256") != sha256_file(package_manifest)
    ):
        raise ScriptError(
            "initramfs build provenance does not match the current source, "
            "package manifest, and initramfs"
        )
    return provenance


def _require_runtime_provenance_paths(
    *, architecture: str = "x86_64"
) -> tuple[Path, Path, Path]:
    kernel_provenance_name = _kernel_artifact_names(architecture)[2]
    return (
        require_file(
            artifact_path(OpenVMMBuildConstants.PROVENANCE_NAME),
            "OpenVMM build provenance",
        ),
        require_file(
            artifact_path(kernel_provenance_name, **architecture_kwargs(architecture)),
            "kernel build provenance",
        ),
        require_file(
            artifact_path(
                InitramfsBuildConstants.PROVENANCE_NAME,
                **architecture_kwargs(architecture),
            ),
            "initramfs build provenance",
        ),
    )


def _describes_checkout_nvx(
    provenance: dict[str, object], *, target: str | None
) -> bool:
    """Return whether the nvx provenance `provenance` describes a build of
    this checkout's nvx sources with its features and Rust release, for
    `target` if given, whatever executable it names."""
    recorded_target = provenance.get("target")
    return (
        provenance.get("format") == nvx_cli.PROVENANCE_FORMAT
        and provenance.get("source_sha256")
        == nvx_cli.source_sha256(BuildConstants.REPO_ROOT)
        and provenance.get("toolchain") == pinned_guest_rust_toolchain()
        and provenance.get("features") == list(nvx_cli.FEATURES)
        and isinstance(recorded_target, str)
        and (target is None or recorded_target == target)
    )


def _validate_nvx_provenance(
    executable: Path,
    provenance_path: Path,
    *,
    target: str | None,
) -> dict[str, object]:
    """Check that the nvx provenance at `provenance_path` describes the
    executable at `executable`, built with nvx's features and this
    checkout's Rust release from its nvx sources, for `target` if given,
    and return it."""
    provenance = _read_json_object(provenance_path, "nvx build provenance")
    if not _describes_checkout_nvx(provenance, target=target) or provenance.get(
        "executable_sha256"
    ) != sha256_file(executable):
        build = "a build" if target is None else f"a {target} build"
        raise ScriptError(
            f"nvx build provenance does not describe {executable} as {build} "
            "from the current nvx sources; build nvx from them, and record "
            "its provenance with `nvx.py record-nvx-provenance`"
        )
    if target == nvx_cli.ARM_WINDOWS_RELEASE_TARGET:
        nvx_cli.check_target(executable, target)
    return provenance


def _require_runtime_nvx() -> tuple[Path, Path]:
    """Return the nvx that nvx.py runs without building it and its
    provenance."""
    executable = nvx_cli.find_binary() or require_file(
        nvx_cli.binary_path(), "nvx executable"
    )
    provenance = require_file(
        artifact_path(nvx_cli.PROVENANCE_NAME), "nvx build provenance"
    )
    return executable, provenance


def validate_runtime_artifact_provenance(*, architecture: str = "x86_64") -> None:
    """Check that OpenVMM, the kernel, the Alpine initramfs, and the nvx
    that nvx.py runs match their build provenance and this checkout's
    sources, so that nothing stale runs, such as an nvx left from before a
    change of its sources, which nvx.py never rebuilds."""
    kernel_name, config_name, _ = _kernel_artifact_names(architecture)
    binary = require_file(openvmm_binary_path(), "OpenVMM release binary")
    kernel = require_file(
        artifact_path(kernel_name, **architecture_kwargs(architecture)),
        "required guest artifact vmlinux",
    )
    initramfs = require_file(
        artifact_path(
            AlpineBuildConstants.INITRAMFS_NAME, **architecture_kwargs(architecture)
        ),
        "required guest artifact initramfs.cpio.gz",
    )
    package_manifest = require_file(
        artifact_path(
            AlpineBuildConstants.PACKAGE_MANIFEST_NAME,
            **architecture_kwargs(architecture),
        ),
        "initramfs package manifest",
    )
    kernel_config = require_file(
        artifact_path(config_name, **architecture_kwargs(architecture)),
        "required guest artifact vmlinux.config",
    )
    (
        openvmm_provenance_path,
        kernel_provenance_path,
        initramfs_provenance_path,
    ) = _require_runtime_provenance_paths(**(architecture_kwargs(architecture)))
    nvx_executable, nvx_provenance_path = _require_runtime_nvx()
    _validate_openvmm_provenance(
        binary,
        openvmm_provenance_path,
        **(architecture_kwargs(architecture)),
    )
    _validate_kernel_provenance(
        kernel,
        kernel_config,
        kernel_provenance_path,
        **(architecture_kwargs(architecture)),
    )
    _validate_initramfs_provenance(
        initramfs,
        package_manifest,
        initramfs_provenance_path,
        **(architecture_kwargs(architecture)),
    )
    _validate_nvx_provenance(
        nvx_executable,
        nvx_provenance_path,
        target=nvx_cli.release_target(architecture=architecture)
        if architecture == "aarch64"
        else None,
    )


def validate_guest_artifacts(
    directory: Path, components: Collection[str], *, architecture: str = "x86_64"
) -> None:
    """Check that the files of the guest artifact `components` in `directory`
    match their provenance and manifests and were built from this checkout's
    sources, as `package` checks those in build/. The sandbox scratch template
    has neither, so it need only be there."""
    inventory = _guest_artifact_components(architecture)
    unknown = sorted(set(components) - inventory.keys())
    if unknown:
        raise ScriptError(f"unknown guest artifact component: {', '.join(unknown)}")
    if not components:
        raise ScriptError("no guest artifact component to validate")
    for component in components:
        for name in inventory[component]:
            require_file(directory / name, f"guest artifact {name}")
    if "kernel" in components:
        _validate_kernel_provenance(
            *(directory / name for name in inventory["kernel"]),
            **(architecture_kwargs(architecture)),
        )
    if "alpine" in components:
        _validate_initramfs_provenance(
            directory / AlpineBuildConstants.INITRAMFS_NAME,
            directory / AlpineBuildConstants.PACKAGE_MANIFEST_NAME,
            directory / InitramfsBuildConstants.PROVENANCE_NAME,
            **(architecture_kwargs(architecture)),
        )
    if "ubuntu" in components:
        input_sha256 = (
            converter_input_sha256(
                customization_files(architecture=architecture),
                architecture=architecture,
            )
            if architecture != "x86_64"
            else converter_input_sha256(customization_files())
        )
        for artifact_name, manifest_name in (
            (
                UbuntuBuildConstants.INITRAMFS_NAME,
                UbuntuBuildConstants.PACKAGE_MANIFEST_NAME,
            ),
            (
                UbuntuBuildConstants.DISTRO_NAME,
                UbuntuBuildConstants.DISTRO_MANIFEST_NAME,
            ),
        ):
            _validate_ubuntu_manifest(
                directory / artifact_name, directory / manifest_name, input_sha256
            )
    if "azurelinux" in components:
        _validate_azurelinux_manifest(
            directory / AzureLinuxBuildConstants.PACKAGE_MANIFEST_NAME,
            directory / AzureLinuxBuildConstants.INITRAMFS_NAME,
        )


def _require_release_nvx(
    *, architecture: str = "x86_64"
) -> tuple[Path, Path, dict[str, object]]:
    """Return the nvx that a package ships, its provenance path, and its
    provenance, which must show a build for the release target of this
    operating system: on Linux, the static musl executable that runs on every
    host, which a build for the host's own target is not."""
    executable = require_file(nvx_cli.binary_path(), "nvx release executable")
    provenance_path = require_file(
        artifact_path(nvx_cli.PROVENANCE_NAME), "nvx build provenance"
    )
    target = nvx_cli.release_target(**(architecture_kwargs(architecture)))
    provenance = _validate_nvx_provenance(executable, provenance_path, target=target)
    nvx_cli.check_target(executable, target)
    return executable, provenance_path, provenance


def _packaged_source_manifest(
    root_manifest: dict[str, object],
    release_version: str,
    release_root: Path,
    openvmm_provenance: dict[str, object],
    binary_name: str,
    nvx_provenance: dict[str, object],
    nvx_name: str,
    *,
    include_azurelinux: bool,
    architecture: str = "x86_64",
) -> bytes:
    distribution = root_manifest.get("distribution")
    openvmm = root_manifest.get("openvmm")
    linux = root_manifest.get("linux")
    alpine = root_manifest.get("alpine")
    ubuntu = root_manifest.get("ubuntu")
    azurelinux = root_manifest.get("azurelinux")
    if not all(
        isinstance(section, dict)
        for section in (distribution, openvmm, linux, alpine, ubuntu, azurelinux)
    ):
        raise ScriptError("SOURCE-MANIFEST.json is missing a required object")
    distribution_section = cast(dict[str, object], distribution)
    openvmm_section = cast(dict[str, object], openvmm)
    linux_section = cast(dict[str, object], linux)
    alpine_section = cast(dict[str, object], alpine)
    ubuntu_section = cast(dict[str, object], ubuntu)
    kernel_name, config_name, _ = _kernel_artifact_names(architecture)
    if architecture == "aarch64":
        distribution_section["architecture"] = architecture
        architectures = cast(dict[str, object], linux_section["architectures"])
        linux_section.update(cast(dict[str, object], architectures[architecture]))
        alpine_section.update(
            architecture=architecture,
            minirootfs_url=AlpineBuildConstants.ARM_MINIROOTFS_URL,
            minirootfs_sha256=AlpineBuildConstants.ARM_MINIROOTFS_SHA256,
            package_manifests=[
                (
                    Path("build")
                    / architecture
                    / AlpineBuildConstants.PACKAGE_MANIFEST_NAME
                ).as_posix()
            ],
        )
        ubuntu_section.update(
            architecture="arm64",
            base_url=UbuntuBuildConstants.BASE_URL.rsplit("/", 1)[0]
            + f"/ubuntu-base-{UbuntuBuildConstants.VERSION}-base-arm64.tar.gz",
            base_sha256=UbuntuBuildConstants.ARM_BASE_SHA256,
            package_lock=UbuntuBuildConstants.ARM_PACKAGE_LOCK.relative_to(
                BuildConstants.REPO_ROOT
            ).as_posix(),
            package_lock_sha256=package_lock_sha256(
                UbuntuBuildConstants.ARM_PACKAGE_LOCK
            ),
            guest_sources=[
                UbuntuBuildConstants.ARM_PACKAGE_LOCK.relative_to(
                    BuildConstants.REPO_ROOT
                ).as_posix()
                if path == UbuntuBuildConstants.PACKAGE_LOCK_RELATIVE_PATH.as_posix()
                else path
                for path in cast(list[str], ubuntu_section["guest_sources"])
            ],
            package_manifests=[
                (Path("build") / architecture / name).as_posix()
                for name in (
                    UbuntuBuildConstants.PACKAGE_MANIFEST_NAME,
                    UbuntuBuildConstants.DISTRO_MANIFEST_NAME,
                )
            ],
        )
        guest_rust = cast(dict[str, object], root_manifest["guest_rust"])
        guest_rust["target"] = GuestRustBuildConstants.ARM_TARGET
    distribution_section["version"] = release_version
    openvmm_section["source_revision"] = openvmm_provenance["source_revision"]
    openvmm_section["executable_sha256"] = sha256_file(
        release_root / "bin" / binary_name
    )
    linux_section["kernel_sha256"] = sha256_file(release_root / "guest" / kernel_name)
    linux_section["config_sha256"] = sha256_file(release_root / "guest" / config_name)
    alpine_section["initramfs_sha256"] = sha256_file(
        release_root / "guest" / AlpineBuildConstants.INITRAMFS_NAME
    )
    alpine_section["initramfs_package_manifest_sha256"] = sha256_file(
        release_root / "guest" / AlpineBuildConstants.PACKAGE_MANIFEST_NAME
    )
    ubuntu_section["initramfs_sha256"] = sha256_file(
        release_root / "guest" / UbuntuBuildConstants.INITRAMFS_NAME
    )
    ubuntu_section["initramfs_package_manifest_sha256"] = sha256_file(
        release_root / "guest" / UbuntuBuildConstants.PACKAGE_MANIFEST_NAME
    )
    ubuntu_section["distro_layer_sha256"] = sha256_file(
        release_root / "guest" / UbuntuBuildConstants.DISTRO_NAME
    )
    ubuntu_section["distro_layer_manifest_sha256"] = sha256_file(
        release_root / "guest" / UbuntuBuildConstants.DISTRO_MANIFEST_NAME
    )
    ubuntu_section["scratch_template_sha256"] = sha256_file(
        release_root / "guest" / UbuntuBuildConstants.SCRATCH_TEMPLATE_NAME
    )
    root_manifest["nvx"] = {
        "executable_sha256": sha256_file(release_root / "bin" / nvx_name),
        **{
            field: nvx_provenance[field]
            for field in ("source_sha256", "toolchain", "target", "features")
        },
    }
    if include_azurelinux:
        azurelinux_section = cast(dict[str, object], azurelinux)
        azurelinux_section["initramfs_sha256"] = sha256_file(
            release_root / "guest" / AzureLinuxBuildConstants.INITRAMFS_NAME
        )
        azurelinux_section["initramfs_package_manifest_sha256"] = sha256_file(
            release_root / "guest" / AzureLinuxBuildConstants.PACKAGE_MANIFEST_NAME
        )
    else:
        del root_manifest["azurelinux"]
    return (json.dumps(root_manifest, indent=2, sort_keys=True) + "\n").encode("utf-8")


def _validate_root_manifest_contract(manifest: dict[str, object]) -> None:
    distribution = manifest.get("distribution")
    openvmm = manifest.get("openvmm")
    if not isinstance(distribution, dict):
        raise ScriptError("SOURCE-MANIFEST.json distribution must identify nvx")
    distribution_section = cast(dict[str, object], distribution)
    if distribution_section.get("name") != "nvx":
        raise ScriptError("SOURCE-MANIFEST.json distribution must identify nvx")
    expected_openvmm = {
        "microvm_abi_version": OpenVMMBuildConstants.MICROVM_ABI_VERSION,
        "control_session_protocol_version": OpenVMMBuildConstants.CONTROL_SESSION_PROTOCOL_VERSION,
        "control_contract_revision": OpenVMMBuildConstants.CONTROL_CONTRACT_REVISION,
    }
    if not isinstance(openvmm, dict):
        raise ScriptError(
            "SOURCE-MANIFEST.json OpenVMM contract does not match the build contract"
        )
    openvmm_section = cast(dict[str, object], openvmm)
    for field, expected in expected_openvmm.items():
        if openvmm_section.get(field) != expected:
            raise ScriptError(
                "SOURCE-MANIFEST.json OpenVMM contract does not match the "
                "build contract"
            )
    if "source_revision" in openvmm_section:
        raise ScriptError(
            "root SOURCE-MANIFEST.json must not duplicate the OpenVMM gitlink revision"
        )
    if "guest_agent" in manifest:
        raise ScriptError(
            "root SOURCE-MANIFEST.json must not contain product guest-agent metadata"
        )


def _validate_source_manifest_metadata(
    manifest: dict[str, object],
    kernel_inputs: dict[str, object],
    *,
    architecture: str = "x86_64",
) -> list[str]:
    if architecture == "aarch64":
        expected = kernel_provenance_inputs(architecture)
        if any(kernel_inputs.get(field) != value for field, value in expected.items()):
            raise ScriptError(
                "ARM kernel provenance differs from the selected build inputs"
            )
        # The repository manifest retains its legacy x86 fields beside explicit
        # ARM metadata; validate both, not the ARM kernel against x86 fields.
        _validate_source_manifest_metadata(manifest, kernel_provenance_inputs())
        linux = cast(dict[str, object], manifest["linux"])
        if not isinstance(linux.get("architectures"), dict):
            raise ScriptError(
                "ARM packaging requires architecture-qualified Linux source metadata"
            )
        source = cast(dict[str, object], expected["source"])
        return [
            cast(str, patch["path"])
            for patch in cast(list[dict[str, object]], source["patches"])
        ]
    if architecture != "x86_64":
        raise ScriptError(f"unsupported source-manifest architecture: {architecture}")
    _validate_root_manifest_contract(manifest)
    if manifest.get("format") != ReleaseBuildConstants.SOURCE_MANIFEST_FORMAT:
        raise ScriptError("SOURCE-MANIFEST.json format must be 1")
    linux_value = manifest.get("linux")
    alpine_value = manifest.get("alpine")
    ubuntu_value = manifest.get("ubuntu")
    azurelinux_value = manifest.get("azurelinux")
    guest_rust_value = manifest.get("guest_rust")
    source_value = kernel_inputs.get("source")
    config_value = kernel_inputs.get("input_config")
    if not all(
        isinstance(section, dict)
        for section in (
            linux_value,
            alpine_value,
            ubuntu_value,
            azurelinux_value,
            guest_rust_value,
            source_value,
            config_value,
        )
    ):
        raise ScriptError("SOURCE-MANIFEST.json is missing source metadata")
    linux = cast(dict[str, object], linux_value)
    alpine = cast(dict[str, object], alpine_value)
    ubuntu = cast(dict[str, object], ubuntu_value)
    azurelinux = cast(dict[str, object], azurelinux_value)
    guest_rust = cast(dict[str, object], guest_rust_value)
    source = cast(dict[str, object], source_value)
    input_config = cast(dict[str, object], config_value)
    expected_guest_rust: dict[str, object] = {
        "toolchain": pinned_guest_rust_toolchain(),
        "target": GuestRustBuildConstants.TARGET,
    }
    if "architectures" in guest_rust:
        expected_guest_rust["architectures"] = {
            "aarch64": {"target": GuestRustBuildConstants.ARM_TARGET}
        }
    if guest_rust != expected_guest_rust:
        raise ScriptError(
            "SOURCE-MANIFEST.json Rust guest toolchain does not match the build pin"
        )
    source_patches = source.get("patches")
    if not isinstance(source_patches, list):
        raise ScriptError("kernel provenance source patches must be a list")
    patch_paths: list[str] = []
    for patch_value in cast(list[object], source_patches):
        if not isinstance(patch_value, dict):
            raise ScriptError("kernel provenance source patch must be an object")
        patch = cast(dict[str, object], patch_value)
        path = patch.get("path")
        if not isinstance(path, str):
            raise ScriptError("kernel provenance source patch path must be a string")
        patch_paths.append(path)
    expected_linux: dict[str, object] = {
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
        "generated_final_config": (
            Path(BuildConstants.BUILD_DIRECTORY_NAME) / KernelBuildConstants.CONFIG_NAME
        ).as_posix(),
        "input_config": input_config.get("path"),
        "patches": patch_paths,
    }
    for field, expected in expected_linux.items():
        if linux.get(field) != expected:
            raise ScriptError(
                f"SOURCE-MANIFEST.json Linux {field} does not match the build pin"
            )
    architecture_metadata = linux.get("architectures")
    if architecture_metadata is not None:
        expected_arm = {
            "source_cache": (
                Path(BuildConstants.CACHE_DIRECTORY_NAME)
                / KernelBuildConstants.SOURCE_DIRECTORY_NAME
                / "aarch64"
                / KernelBuildConstants.SOURCE_NAME
            ).as_posix(),
            "source_archive": (
                BuildConstants.SOURCE_RELATIVE_DIRECTORY
                / KernelBuildConstants.SOURCE_DIRECTORY_NAME
                / "aarch64"
                / f"{KernelBuildConstants.SOURCE_ARCHIVE_ROOT}-aarch64.tar.gz"
            ).as_posix(),
            "generated_final_config": (
                Path(BuildConstants.BUILD_DIRECTORY_NAME) / "aarch64" / "Image.config"
            ).as_posix(),
            "input_config": KernelBuildConstants.ARM_INPUT_CONFIG.as_posix(),
            "derived_config": KernelBuildConstants.ARM_DERIVED_CONFIG.as_posix(),
            "patches": [
                *patch_paths,
                *(path.as_posix() for path in KernelBuildConstants.ARM_PATCHES),
            ],
        }
        if architecture_metadata != {"aarch64": expected_arm}:
            raise ScriptError(
                "SOURCE-MANIFEST.json ARM Linux inputs do not match the build pin"
            )
    expected_alpine: dict[str, object] = {
        "version": AlpineBuildConstants.VERSION,
        "branch": AlpineBuildConstants.BRANCH,
        "architecture": AlpineBuildConstants.ARCHITECTURE,
        "minirootfs_url": AlpineBuildConstants.MINIROOTFS_URL,
        "minirootfs_sha256": AlpineBuildConstants.MINIROOTFS_SHA256,
        "guest_sources": [
            *(
                path.as_posix()
                for path in AlpineBuildConstants.GUEST_SOURCE_DIRECTORIES
            ),
            *GuestRustBuildConstants.SOURCE_PATHS,
        ],
        "package_manifests": [
            (
                Path(BuildConstants.BUILD_DIRECTORY_NAME)
                / AlpineBuildConstants.PACKAGE_MANIFEST_NAME
            ).as_posix()
        ],
        "source_output": (
            BuildConstants.SOURCE_RELATIVE_DIRECTORY / AlpineBuildConstants.GUEST_NAME
        ).as_posix(),
    }
    if "architectures" in alpine:
        expected_alpine["architectures"] = {
            "aarch64": {
                "minirootfs_url": AlpineBuildConstants.ARM_MINIROOTFS_URL,
                "minirootfs_sha256": AlpineBuildConstants.ARM_MINIROOTFS_SHA256,
            }
        }
    for field, expected in expected_alpine.items():
        if alpine.get(field) != expected:
            raise ScriptError(
                f"SOURCE-MANIFEST.json Alpine {field} does not match the build pin"
            )
    expected_ubuntu: dict[str, object] = {
        "distribution": UbuntuBuildConstants.DISTRIBUTION,
        "version": UbuntuBuildConstants.VERSION,
        "codename": UbuntuBuildConstants.CODENAME,
        "architecture": UbuntuBuildConstants.ARCHITECTURE,
        "base_url": UbuntuBuildConstants.BASE_URL,
        "base_sha256": UbuntuBuildConstants.BASE_SHA256,
        "archive_keyring_url": UbuntuBuildConstants.ARCHIVE_KEYRING_URL,
        "archive_keyring_sha256": UbuntuBuildConstants.ARCHIVE_KEYRING_SHA256,
        "package_lock": UbuntuBuildConstants.PACKAGE_LOCK_RELATIVE_PATH.as_posix(),
        "package_lock_sha256": package_lock_sha256(),
        "guest_sources": [
            *(
                path.as_posix()
                for path in UbuntuBuildConstants.GUEST_SOURCE_DIRECTORIES
            ),
            UbuntuBuildConstants.PACKAGE_LOCK_RELATIVE_PATH.as_posix(),
            *GuestRustBuildConstants.SOURCE_PATHS,
        ],
        "package_manifests": [
            (
                Path(BuildConstants.BUILD_DIRECTORY_NAME)
                / UbuntuBuildConstants.PACKAGE_MANIFEST_NAME
            ).as_posix(),
            (
                Path(BuildConstants.BUILD_DIRECTORY_NAME)
                / UbuntuBuildConstants.DISTRO_MANIFEST_NAME
            ).as_posix(),
        ],
        "source_output": (
            BuildConstants.SOURCE_RELATIVE_DIRECTORY / UbuntuBuildConstants.GUEST_NAME
        ).as_posix(),
        "erofs_converter_format": UbuntuBuildConstants.EROFS_FORMAT,
    }
    for field, expected in expected_ubuntu.items():
        if ubuntu.get(field) != expected:
            raise ScriptError(
                f"SOURCE-MANIFEST.json Ubuntu {field} does not match the build pin"
            )
    expected_azurelinux: dict[str, object] = {
        "distribution": AzureLinuxBuildConstants.DISTRIBUTION,
        "version": AzureLinuxBuildConstants.VERSION,
        "architecture": AzureLinuxBuildConstants.ARCHITECTURE,
        "image": AzureLinuxBuildConstants.IMAGE,
        "package_lock": AzureLinuxBuildConstants.PACKAGE_LOCK_RELATIVE_PATH.as_posix(),
        "package_lock_sha256": azurelinux_package_lock_sha256(),
        "guest_sources": [
            *(
                path.as_posix()
                for path in AzureLinuxBuildConstants.GUEST_SOURCE_DIRECTORIES
            ),
            AzureLinuxBuildConstants.PACKAGE_LOCK_RELATIVE_PATH.as_posix(),
            *GuestRustBuildConstants.SOURCE_PATHS,
        ],
        "package_manifests": [
            (
                Path(BuildConstants.BUILD_DIRECTORY_NAME)
                / AzureLinuxBuildConstants.PACKAGE_MANIFEST_NAME
            ).as_posix()
        ],
    }
    for field, expected in expected_azurelinux.items():
        if azurelinux.get(field) != expected:
            raise ScriptError(
                f"SOURCE-MANIFEST.json Azure Linux {field} does not match the build pin"
            )
    return patch_paths


def _validate_release_replacement(destination: Path, force: bool) -> None:
    if not destination.exists():
        return
    if not force:
        raise ScriptError(
            f"release directory already exists: {destination}; "
            "pass --force to replace it"
        )
    release_root = (
        BuildConstants.REPO_ROOT / ReleaseBuildConstants.DIRECTORY_NAME
    ).resolve()
    if destination == release_root or release_root not in destination.parents:
        raise ScriptError("--force may only replace a version directory below dist/")


def _publish_release_directory(
    staging: Path,
    destination: Path,
    *,
    force: bool,
) -> None:
    backup = destination.with_name(f".{destination.name}.backup-{uuid.uuid4().hex}")
    moved_prior = False
    try:
        _validate_release_replacement(destination, force)
        if destination.exists():
            destination.replace(backup)
            moved_prior = True
        staging.replace(destination)
    except ScriptError:
        shutil.rmtree(staging)
        raise
    except OSError as publish_error:
        if moved_prior:
            try:
                backup.replace(destination)
            except OSError as restore_error:
                raise _ReleaseRestoreError(
                    "failed to publish the staged release and restore the prior "
                    f"release; prior release remains at {backup} and staged "
                    f"release remains at {staging}: {restore_error}"
                ) from publish_error
        shutil.rmtree(staging, ignore_errors=True)
        raise ScriptError(f"failed to publish staged release: {publish_error}") from (
            publish_error
        )
    if moved_prior:
        shutil.rmtree(backup)


def collect_release_sources(config: DockerBuildConfig) -> None:
    _guest_names, alpine_manifests, ubuntu_manifests, _azurelinux_manifests = (
        _guest_release_inputs(include_azurelinux=False)
    )
    collect_alpine_sources(
        alpine_manifests,
        BuildConstants.SOURCE_DIR / AlpineBuildConstants.GUEST_NAME,
        BuildConstants.REPO_ROOT
        / BuildConstants.CACHE_DIRECTORY_NAME
        / AlpineBuildConstants.APORTS_CACHE_DIRECTORY_NAME,
    )
    collect_ubuntu_sources(
        ubuntu_manifests,
        BuildConstants.SOURCE_DIR / UbuntuBuildConstants.GUEST_NAME,
        BuildConstants.REPO_ROOT
        / BuildConstants.CACHE_DIRECTORY_NAME
        / UbuntuBuildConstants.SOURCE_CACHE_DIRECTORY_NAME,
    )
    build_docker_linux_source(config)
    print(
        "!! Azure Linux corresponding source is not collected: source-inclusive "
        "packages omit the Azure Linux guest",
        file=sys.stderr,
    )
    print(f">> collected release sources under {BuildConstants.SOURCE_DIR}")


def package_release(
    *,
    version: str | None,
    destination: Path | None,
    include_source: bool,
    force: bool,
    architecture: str = "x86_64",
) -> None:
    kernel_name, config_name, kernel_provenance_name = _kernel_artifact_names(
        architecture
    )
    include_azurelinux = not include_source and architecture == "x86_64"
    guest_names, alpine_manifests, ubuntu_manifests, azurelinux_manifests = (
        _guest_release_inputs(
            include_azurelinux=include_azurelinux,
            **(architecture_kwargs(architecture)),
        )
    )
    if architecture == "aarch64":
        linux_source_archive = (
            BuildConstants.SOURCE_DIR
            / KernelBuildConstants.SOURCE_DIRECTORY_NAME
            / architecture
            / f"nvx-linux-source-{KernelBuildConstants.VERSION}-{architecture}.tar.gz"
        )
    else:
        linux_source_archive = (
            BuildConstants.SOURCE_DIR
            / KernelBuildConstants.SOURCE_DIRECTORY_NAME
            / KernelBuildConstants.SOURCE_ARCHIVE_NAME
        )
    alpine_executables: frozenset[str] = frozenset()
    if include_source:
        alpine_executables = _validate_alpine_sources(alpine_manifests)
        _validate_ubuntu_sources(ubuntu_manifests)
        require_file(linux_source_archive, "Linux corresponding-source archive")
        _validate_linux_source_archive(
            linux_source_archive,
            **(architecture_kwargs(architecture)),
        )
        print(
            "!! source-inclusive package omits the Azure Linux guest: "
            "collect-sources does not collect its corresponding source",
            file=sys.stderr,
        )
    else:
        print(
            "!! binary-only package: publish matching Linux, Alpine, Ubuntu, and "
            "Azure Linux corresponding source separately",
            file=sys.stderr,
        )
    package_manifests = [
        *alpine_manifests,
        *ubuntu_manifests,
        *azurelinux_manifests,
    ]

    release_version = (
        version
        or (BuildConstants.REPO_ROOT / "VERSION").read_text(encoding="ascii").strip()
    )
    release_destination = (
        destination
        or BuildConstants.REPO_ROOT
        / ReleaseBuildConstants.DIRECTORY_NAME
        / release_version
    ).resolve()
    _validate_release_replacement(release_destination, force)
    binary = require_file(openvmm_binary_path(), "OpenVMM release binary")
    nvx_binary, nvx_provenance_path, nvx_provenance = _require_release_nvx(
        **(architecture_kwargs(architecture))
    )
    kernel = require_file(
        artifact_path(kernel_name, **architecture_kwargs(architecture)),
        "required guest artifact vmlinux",
    )
    kernel_config = require_file(
        artifact_path(config_name, **architecture_kwargs(architecture)),
        "required guest artifact vmlinux.config",
    )
    initramfs = require_file(
        artifact_path(
            AlpineBuildConstants.INITRAMFS_NAME, **architecture_kwargs(architecture)
        ),
        "required guest artifact initramfs.cpio.gz",
    )
    package_manifest = require_file(
        artifact_path(
            AlpineBuildConstants.PACKAGE_MANIFEST_NAME,
            **architecture_kwargs(architecture),
        ),
        "initramfs package manifest",
    )
    (
        openvmm_provenance_path,
        kernel_provenance_path,
        initramfs_provenance_path,
    ) = _require_runtime_provenance_paths(**(architecture_kwargs(architecture)))
    openvmm_provenance = _validate_openvmm_provenance(
        binary,
        openvmm_provenance_path,
        **(architecture_kwargs(architecture)),
    )
    kernel_provenance = _validate_kernel_provenance(
        kernel,
        kernel_config,
        kernel_provenance_path,
        **(architecture_kwargs(architecture)),
    )
    initramfs_provenance = _validate_initramfs_provenance(
        initramfs,
        package_manifest,
        initramfs_provenance_path,
        **(architecture_kwargs(architecture)),
    )
    root_manifest_path = require_file(
        BuildConstants.REPO_ROOT / "SOURCE-MANIFEST.json",
        "source manifest",
    )
    root_manifest = _read_json_object(root_manifest_path, "source manifest")
    _validate_source_manifest_metadata(
        root_manifest,
        kernel_provenance,
        **(architecture_kwargs(architecture)),
    )
    for name in ("LICENSE", "README.md", "THIRD_PARTY_NOTICES.md"):
        require_file(BuildConstants.REPO_ROOT / name, name)
    require_file(OpenVMMBuildConstants.DIRECTORY / "LICENSE", "OpenVMM license")
    require_file(
        BuildConstants.REPO_ROOT / "kernel" / "COPYING-LINUX", "Linux copyright notice"
    )

    release_destination.parent.mkdir(parents=True, exist_ok=True)
    staging = Path(
        tempfile.mkdtemp(
            prefix=f".{release_destination.name}.staging-",
            dir=release_destination.parent,
        )
    )
    preserve_staging = False
    try:
        _copy_release_file(binary, staging / "bin" / binary.name)
        _copy_release_file(nvx_binary, staging / "bin" / nvx_binary.name)
        for name in guest_names:
            _copy_release_file(
                artifact_path(name, **architecture_kwargs(architecture)),
                staging / "guest" / name,
            )
        _copy_release_file(
            openvmm_provenance_path,
            staging / "provenance" / OpenVMMBuildConstants.PROVENANCE_NAME,
        )
        _copy_release_file(
            kernel_provenance_path,
            staging / "provenance" / kernel_provenance_name,
        )
        _copy_release_file(
            initramfs_provenance_path,
            staging / "provenance" / InitramfsBuildConstants.PROVENANCE_NAME,
        )
        _copy_release_file(
            nvx_provenance_path,
            staging / "provenance" / nvx_cli.PROVENANCE_NAME,
        )
        for name in ("LICENSE", "README.md", "THIRD_PARTY_NOTICES.md"):
            _copy_release_file(BuildConstants.REPO_ROOT / name, staging / name)
        _copy_release_file(
            OpenVMMBuildConstants.DIRECTORY / "LICENSE",
            staging / "licenses" / "LICENSE-OPENVMM",
        )
        _copy_release_file(
            BuildConstants.REPO_ROOT / "kernel" / "COPYING-LINUX",
            staging / "licenses" / "COPYING-LINUX",
        )
        if include_source:
            source_destination = staging / "source"
            _copy_release_file(
                linux_source_archive,
                source_destination / linux_source_archive.name,
            )
            _project_source_archive(
                source_destination / f"nvx-project-source-{release_version}.tar.gz",
                release_version,
                package_manifests,
                **architecture_kwargs(architecture),
            )
            _alpine_source_archive(
                source_destination / f"nvx-alpine-source-{release_version}.tar.gz",
                release_version,
                alpine_manifests,
                alpine_executables,
            )
            _ubuntu_source_archive(
                source_destination / f"nvx-ubuntu-source-{release_version}.tar.gz",
                release_version,
                ubuntu_manifests,
            )
        packaged_binary = staging / "bin" / binary.name
        packaged_kernel = staging / "guest" / kernel_name
        packaged_config = staging / "guest" / config_name
        packaged_initramfs = staging / "guest" / AlpineBuildConstants.INITRAMFS_NAME
        packaged_package_manifest = (
            staging / "guest" / AlpineBuildConstants.PACKAGE_MANIFEST_NAME
        )
        packaged_openvmm_provenance = (
            staging / "provenance" / OpenVMMBuildConstants.PROVENANCE_NAME
        )
        packaged_kernel_provenance = staging / "provenance" / kernel_provenance_name
        packaged_initramfs_provenance = (
            staging / "provenance" / InitramfsBuildConstants.PROVENANCE_NAME
        )
        if sha256_file(packaged_binary) != openvmm_provenance["executable_sha256"]:
            raise ScriptError(
                "packaged OpenVMM executable does not match its build provenance"
            )
        if (
            sha256_file(staging / "bin" / nvx_binary.name)
            != nvx_provenance["executable_sha256"]
        ):
            raise ScriptError(
                "packaged nvx executable does not match its build provenance"
            )
        if sha256_file(packaged_kernel) != kernel_provenance["kernel_sha256"]:
            raise ScriptError("packaged kernel does not match its build provenance")
        if sha256_file(packaged_config) != kernel_provenance["config_sha256"]:
            raise ScriptError(
                "packaged kernel config does not match its build provenance"
            )
        if (
            sha256_file(packaged_initramfs) != initramfs_provenance["initramfs_sha256"]
            or sha256_file(packaged_package_manifest)
            != initramfs_provenance["package_manifest_sha256"]
        ):
            raise ScriptError(
                "packaged initramfs artifacts do not match their build provenance"
            )
        if (
            _read_json_object(
                packaged_openvmm_provenance,
                "packaged OpenVMM build provenance",
            )
            != openvmm_provenance
        ):
            raise ScriptError("packaged OpenVMM provenance changed while staging")
        if (
            _read_json_object(
                packaged_kernel_provenance,
                "packaged kernel build provenance",
            )
            != kernel_provenance
        ):
            raise ScriptError("packaged kernel provenance changed while staging")
        if (
            _read_json_object(
                packaged_initramfs_provenance,
                "packaged initramfs build provenance",
            )
            != initramfs_provenance
        ):
            raise ScriptError("packaged initramfs provenance changed while staging")
        if (
            _read_json_object(
                staging / "provenance" / nvx_cli.PROVENANCE_NAME,
                "packaged nvx build provenance",
            )
            != nvx_provenance
        ):
            raise ScriptError("packaged nvx provenance changed while staging")
        (staging / "SOURCE-MANIFEST.json").write_bytes(
            _packaged_source_manifest(
                root_manifest,
                release_version,
                staging,
                openvmm_provenance,
                binary.name,
                nvx_provenance,
                nvx_binary.name,
                include_azurelinux=include_azurelinux,
                **(architecture_kwargs(architecture)),
            )
        )
        write_sha256_sums(staging)
        verify_sha256_sums(staging)
        _publish_release_directory(staging, release_destination, force=force)
    except _ReleaseRestoreError:
        preserve_staging = True
        raise
    finally:
        if staging.exists() and not preserve_staging:
            shutil.rmtree(staging)
    print(f">> packaged {release_destination}")


def _verified_source_revision(directory: Path, revision: str) -> str:
    """Read one revision with ownership scoped to this exact verified checkout."""
    return subprocess.run(
        [
            "git",
            "-c",
            f"safe.directory={directory.as_posix()}",
            "-C",
            directory,
            "rev-parse",
            revision,
        ],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()


def verify_source_tree() -> None:
    manifest = _read_json_object(
        BuildConstants.REPO_ROOT / "SOURCE-MANIFEST.json",
        "source manifest",
    )
    patch_paths = _validate_source_manifest_metadata(
        manifest,
        kernel_provenance_inputs(),
    )
    guest_binary_source_files()
    pinned_guest_rust_toolchain()
    required = {
        BuildConstants.REPO_ROOT
        / "kernel"
        / "config-microvm": "kernel build configuration",
        BuildConstants.REPO_ROOT
        / "kernel"
        / "patches"
        / "0001-microvm-xe9-earlycon.patch": "xe9 early console patch",
        BuildConstants.REPO_ROOT
        / "kernel"
        / "patches"
        / "0002-microvm-hvc-xe9.patch": "xe9 HVC patch",
        BuildConstants.REPO_ROOT / "kernel" / "COPYING-LINUX": "Linux copyright notice",
        BuildConstants.REPO_ROOT / "guest" / "common" / "init": "common guest init",
        UbuntuBuildConstants.PACKAGE_LOCK: "Ubuntu supplemental package lock",
        OpenVMMBuildConstants.DIRECTORY / "Cargo.toml": "initialized OpenVMM submodule",
    }
    required.update(
        {
            BuildConstants.REPO_ROOT / patch: f"kernel patch {patch}"
            for patch in patch_paths
        }
    )
    for path, description in required.items():
        require_file(path, description)
    forbidden = (
        BuildConstants.REPO_ROOT / "third_party" / "linux",
        BuildConstants.REPO_ROOT / "third_party" / "alpine-sources",
        BuildConstants.REPO_ROOT / "third_party" / "ubuntu-sources",
    )
    present = [str(path) for path in forbidden if path.exists()]
    if present:
        raise ScriptError(
            "generated third-party sources must not be checked out here: "
            + ", ".join(present)
        )
    config_path = BuildConstants.REPO_ROOT / "kernel" / "config-microvm"
    config = config_path.read_text(encoding="utf-8")
    derived_path = require_file(
        BuildConstants.REPO_ROOT / KernelBuildConstants.DERIVED_CONFIG,
        "derived kernel configuration record",
    )
    inventory_problems = configuration_problems(
        config, derived_path.read_text(encoding="utf-8")
    )
    if inventory_problems:
        raise ScriptError(
            "the kernel configuration does not match its feature inventory: "
            + "; ".join(inventory_problems)
        )
    for setting in (
        *KernelBuildConstants.REQUIRED_DIRECT_BOOT_CONFIG,
        "CONFIG_HVC_XE9=y",
        "CONFIG_VIRTIO_FS=y",
        "CONFIG_FUSE_FS=y",
        *KernelBuildConstants.REQUIRED_SANDBOX_CONFIG,
        *KernelBuildConstants.REQUIRED_NETWORK_CONFIG,
        *KernelBuildConstants.REQUIRED_TIME_ABI_CONFIG,
        *KernelBuildConstants.REQUIRED_HARDENING_CONFIG,
    ):
        if setting not in config.splitlines():
            raise ScriptError(f"{config_path} is missing {setting}")
    hvc_patch_text = (
        BuildConstants.REPO_ROOT / "kernel" / "patches" / "0002-microvm-hvc-xe9.patch"
    ).read_text(encoding="utf-8")
    for marker in ("config HVC_XE9", "hvc_xe9.o", "hvc_xe9.c"):
        if marker not in hvc_patch_text:
            raise ScriptError(f"xe9 HVC patch is missing {marker}")
    generated_config = artifact_path(KernelBuildConstants.CONFIG_NAME)
    if generated_config.is_file():
        generated = generated_config.read_text(encoding="utf-8").splitlines()
        for setting in (
            *KernelBuildConstants.REQUIRED_DIRECT_BOOT_CONFIG,
            "CONFIG_HVC_XE9=y",
            *KernelBuildConstants.REQUIRED_SANDBOX_CONFIG,
            *KernelBuildConstants.REQUIRED_NETWORK_CONFIG,
        ):
            if setting not in generated:
                raise ScriptError(f"{generated_config} is missing {setting}")
    head = _verified_source_revision(OpenVMMBuildConstants.DIRECTORY, "HEAD")
    expected = _verified_source_revision(BuildConstants.REPO_ROOT, ":openvmm")
    if head != expected:
        raise ScriptError(f"OpenVMM submodule is at {head}, expected {expected}")
    print(">> source tree and submodule metadata are consistent")
