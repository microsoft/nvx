"""OpenVMM, Linux-native, and Docker-backed artifact build workflows."""

from __future__ import annotations

import hashlib
import json
import os
import shlex
import shutil
import ssl
import subprocess
import sys
import tempfile
from dataclasses import replace
from pathlib import Path
from typing import TypedDict

from . import ubuntu
from .build_config import (
    BuildConfig,
    DistroLayerBuildConfig,
    DockerBuildConfig,
    InitramfsBuildConfig,
    KernelBuildConfig,
    OpenVmmBackend,
    OpenVmmBuildConfig,
    OpenVmmPlatform,
    ScratchTemplateBuildConfig,
)
from .build_constants import (
    AlpineBuildConstants,
    AzureLinuxBuildConstants,
    BuildConstants,
    DockerBuildConstants,
    GuestRustBuildConstants,
    InitramfsBuildConstants,
    KernelBuildConstants,
    OpenVMMBuildConstants,
    UbuntuBuildConstants,
)
from .common import (
    ScriptError,
    architecture_kwargs,
    artifact_path,
    download_verified,
    format_size,
    normalized_sha256_file,
    openvmm_git_state,
    require_file,
    require_success,
    require_tool,
    run_capture,
    run_checked,
    sha256_file,
)
from .guest_binaries import (
    build_guest_binaries,
    guest_binary_architecture,
    guest_binary_source_files,
    inspect_guest_binaries,
)
from .guests import GuestDescriptor, guest_descriptor
from .kernel_config import Assignment, check_build_configuration, generate, parse_config
from .kernel_features import features_for_architecture


class ApkPackage(TypedDict):
    name: str
    version: str | None
    architecture: str | None
    license: str | None
    origin: str | None
    url: str | None
    description: str | None
    aports_commit: str | None
    build_time: str | None


def _run_openvmm_command(
    args: list[str | os.PathLike[str]],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
) -> None:
    command = [os.fspath(arg) for arg in args]
    print(f">> {shlex.join(command)}")
    if cwd is None and env is None:
        run_checked(command)
    elif env is None:
        run_checked(command, cwd=cwd)
    else:
        run_checked(command, cwd=cwd, env=env)


def _assert_kernel_config(
    path: Path, required: tuple[str, ...], error_prefix: str
) -> None:
    configured = set(path.read_text(encoding="utf-8").splitlines())
    missing = [setting for setting in required if setting not in configured]
    if missing:
        raise ScriptError(error_prefix + ", ".join(missing))


def _assert_direct_boot_kernel_config(path: Path) -> None:
    _assert_kernel_config(
        path,
        KernelBuildConstants.REQUIRED_DIRECT_BOOT_CONFIG,
        "kernel configuration cannot boot the ACPI-free MP-table microVM: ",
    )


def _assert_virtio_console_kernel_config(path: Path) -> None:
    _assert_kernel_config(
        path,
        KernelBuildConstants.REQUIRED_VIRTIO_CONSOLE_CONFIG,
        "kernel configuration cannot provide /dev/hvc1: ",
    )


def _assert_sandbox_kernel_config(path: Path) -> None:
    _assert_kernel_config(
        path,
        KernelBuildConstants.REQUIRED_SANDBOX_CONFIG,
        "kernel configuration cannot support sandbox workloads: ",
    )


def _assert_network_kernel_config(path: Path) -> None:
    _assert_kernel_config(
        path,
        KernelBuildConstants.REQUIRED_NETWORK_CONFIG,
        "kernel configuration cannot support the portable network profile: ",
    )


def _assert_shared_status_kernel_config(path: Path) -> None:
    _assert_kernel_config(
        path,
        KernelBuildConstants.REQUIRED_SHARED_STATUS_CONFIG,
        "kernel configuration cannot consume shared virtio interrupt status: ",
    )


def _assert_time_abi_kernel_config(path: Path) -> None:
    _assert_kernel_config(
        path,
        KernelBuildConstants.REQUIRED_TIME_ABI_CONFIG,
        "kernel configuration does not meet the NVX time ABI: ",
    )


def _assert_hardening_kernel_config(path: Path) -> None:
    _assert_kernel_config(
        path,
        KernelBuildConstants.REQUIRED_HARDENING_CONFIG,
        "kernel configuration does not keep runtime code read-only: ",
    )
    _assert_no_loadable_modules(path)


def _assert_no_loadable_modules(path: Path) -> None:
    modules = [
        line
        for line in path.read_text(encoding="utf-8").splitlines()
        if line.startswith("CONFIG_") and line.endswith("=m")
    ]
    if modules:
        raise ScriptError(
            "kernel configuration builds loadable modules, which are never "
            "shipped: " + ", ".join(modules)
        )


def _assert_watchdog_kernel_config(path: Path, *, debug: bool) -> None:
    if debug:
        _assert_kernel_config(
            path,
            KernelBuildConstants.REQUIRED_DEBUG_CONFIG,
            "debug kernel configuration lacks the CI watchdogs: ",
        )
        return
    configured = set(path.read_text(encoding="utf-8").splitlines())
    enabled = [
        setting
        for setting in KernelBuildConstants.DEBUG_WATCHDOG_CONFIG
        if setting in configured
    ]
    if enabled:
        raise ScriptError(
            "production kernel configuration enables debug-only watchdogs: "
            + ", ".join(enabled)
        )


def assert_required_kernel_config(
    path: Path, *, debug: bool = False, architecture: str = "x86_64"
) -> None:
    """Validate the generated configuration required by the NVX platform."""
    if architecture == "aarch64":
        values = parse_config(path.read_text(encoding="utf-8"), str(path))
        missing: list[str] = []
        for feature in features_for_architecture(architecture):
            if debug and feature.name == "production-watchdogs":
                continue
            for setting in (*feature.settings, *feature.expects):
                assignment = Assignment.parse(setting)
                if assignment is None:
                    raise ScriptError(f"invalid ARM inventory setting: {setting}")
                if not assignment.holds(values):
                    missing.append(setting)
        if missing:
            raise ScriptError(
                "kernel configuration does not meet the ARM inventory: "
                + ", ".join(missing)
            )
        _assert_no_loadable_modules(path)
        _assert_watchdog_kernel_config(path, debug=debug)
        return
    if architecture != "x86_64":
        raise ScriptError(f"unsupported kernel architecture: {architecture}")
    _assert_direct_boot_kernel_config(path)
    _assert_virtio_console_kernel_config(path)
    _assert_sandbox_kernel_config(path)
    _assert_network_kernel_config(path)
    _assert_shared_status_kernel_config(path)
    _assert_time_abi_kernel_config(path)
    _assert_hardening_kernel_config(path)
    _assert_watchdog_kernel_config(path, debug=debug)


def _require_linux(workflow: str) -> None:
    if sys.platform != "linux":
        raise ScriptError(
            f"{workflow} requires Linux; use build-guest without --native for Docker"
        )


def _alpine_minirootfs(architecture: str) -> tuple[str, str, str]:
    """Return one ISA's pinned archive name, URL, and digest."""
    if architecture == "x86_64":
        return (
            AlpineBuildConstants.MINIROOTFS_NAME,
            AlpineBuildConstants.MINIROOTFS_URL,
            AlpineBuildConstants.MINIROOTFS_SHA256,
        )
    if architecture == "aarch64":
        return (
            AlpineBuildConstants.ARM_MINIROOTFS_NAME,
            AlpineBuildConstants.ARM_MINIROOTFS_URL,
            AlpineBuildConstants.ARM_MINIROOTFS_SHA256,
        )
    raise ScriptError(f"unsupported Alpine architecture: {architecture}")


def _alpine_tarball(config: InitramfsBuildConfig) -> Path:
    name, _, _ = _alpine_minirootfs(config.architecture)
    return config.work / name


def _kernel_patch_files(architecture: str = "x86_64") -> tuple[Path, ...]:
    if architecture not in ("x86_64", "aarch64"):
        raise ScriptError(f"unsupported kernel architecture: {architecture}")
    patches = tuple(
        sorted(
            (BuildConstants.REPO_ROOT / KernelBuildConstants.PATCH_DIRECTORY).glob(
                "*.patch"
            )
        )
    )
    if not patches:
        raise ScriptError("no kernel patches were found")
    if architecture == "aarch64":
        patches += tuple(
            require_file(BuildConstants.REPO_ROOT / path, "ARM kernel patch")
            for path in KernelBuildConstants.ARM_PATCHES
        )
    return patches


def materialize_kernel_provenance_inputs(*, architecture: str = "x86_64") -> None:
    """Write kernel provenance inputs from immutable run-head blobs."""
    config = KernelBuildConfig.for_architecture(architecture)
    config_paths = (
        (config.input_config.as_posix(), config.derived_config.as_posix())
        if architecture == "aarch64"
        else (KernelBuildConstants.INPUT_CONFIG.as_posix(),)
    )
    tracked = run_capture(
        [
            "git",
            "ls-tree",
            "-r",
            "-z",
            "--name-only",
            "HEAD",
            "--",
            *config_paths,
            KernelBuildConstants.PATCH_DIRECTORY.as_posix(),
        ],
        cwd=BuildConstants.REPO_ROOT,
    )
    require_success(tracked, "run-head kernel provenance input query")
    tree_paths = tuple(
        path for path in tracked.stdout.decode("utf-8").split("\0") if path
    )
    patch_paths = tuple(
        path
        for path in tree_paths
        if path.startswith(f"{KernelBuildConstants.PATCH_DIRECTORY.as_posix()}/")
        and path.endswith(".patch")
    )
    if architecture == "aarch64":
        arm_patches = {path.as_posix() for path in KernelBuildConstants.ARM_PATCHES}
        missing_arm = arm_patches - set(tree_paths)
        if missing_arm:
            raise ScriptError(
                "ARM kernel patches are missing from the run head: "
                + ", ".join(sorted(missing_arm))
            )
        patch_paths = tuple(
            path
            for path in patch_paths
            if Path(path).parent.as_posix()
            == KernelBuildConstants.PATCH_DIRECTORY.as_posix()
            or path in arm_patches
        )
    if not all(path in tree_paths for path in config_paths):
        raise ScriptError("kernel config is missing from the run head")
    if not patch_paths:
        raise ScriptError("kernel patches are missing from the run head")

    head_patch_paths = set(patch_paths)
    worktree_patch_paths = {
        path.relative_to(BuildConstants.REPO_ROOT).as_posix(): path
        for path in (
            BuildConstants.REPO_ROOT / KernelBuildConstants.PATCH_DIRECTORY
        ).glob("*.patch")
    }
    if architecture == "aarch64":
        worktree_patch_paths.update(
            {
                path.relative_to(BuildConstants.REPO_ROOT).as_posix(): path
                for path in (
                    BuildConstants.REPO_ROOT
                    / KernelBuildConstants.PATCH_DIRECTORY
                    / "arm64"
                ).glob("*.patch")
            }
        )
    for relative in sorted(worktree_patch_paths.keys() - head_patch_paths):
        worktree_patch_paths[relative].unlink()
        print(f">> removed stale {relative} absent from the run head")

    for relative in (*config_paths, *patch_paths):
        blob = run_capture(
            ["git", "cat-file", "blob", f"HEAD:{relative}"],
            cwd=BuildConstants.REPO_ROOT,
        )
        require_success(blob, f"run-head kernel provenance input read for {relative}")
        (BuildConstants.REPO_ROOT / relative).write_bytes(blob.stdout)
        print(f">> materialized {relative} from the run head")


def _kernel_source_fingerprint(architecture: str = "x86_64") -> str:
    patches = (
        _kernel_patch_files(architecture)
        if architecture != "x86_64"
        else _kernel_patch_files()
    )
    inputs: dict[str, object] = {
        "version": KernelBuildConstants.VERSION,
        "upstream_url": KernelBuildConstants.URL,
        "upstream_archive_sha256": KernelBuildConstants.SHA256,
        "patches": [
            {
                "path": patch.relative_to(BuildConstants.REPO_ROOT).as_posix(),
                "sha256": sha256_file(patch),
            }
            for patch in patches
        ],
    }
    if architecture != "x86_64":
        inputs["architecture"] = architecture
    return json.dumps(inputs, sort_keys=True)


def _kernel_provenance_inputs(
    source_fingerprint: str,
    input_config_sha256: str,
    debug_config_fragment_sha256: str | None = None,
    *,
    architecture: str = "x86_64",
) -> dict[str, object]:
    inputs: dict[str, object] = {
        "source": json.loads(source_fingerprint),
        "input_config": {
            "path": (
                KernelBuildConstants.ARM_INPUT_CONFIG
                if architecture == "aarch64"
                else KernelBuildConstants.INPUT_CONFIG
            ).as_posix(),
            "sha256": input_config_sha256,
        },
    }
    if debug_config_fragment_sha256 is not None:
        inputs["debug_config_fragment"] = {
            "path": KernelBuildConstants.DEBUG_CONFIG_FRAGMENT.as_posix(),
            "sha256": debug_config_fragment_sha256,
        }
    return inputs


def kernel_provenance_inputs(architecture: str = "x86_64") -> dict[str, object]:
    """Return the current source and input-config identity for a kernel build."""
    if architecture != "x86_64":
        config = KernelBuildConfig.for_architecture(architecture)
        return _kernel_provenance_inputs(
            _kernel_source_fingerprint(architecture),
            sha256_file(BuildConstants.REPO_ROOT / config.input_config),
            architecture=architecture,
        )
    return _kernel_provenance_inputs(
        _kernel_source_fingerprint(),
        sha256_file(BuildConstants.REPO_ROOT / KernelBuildConstants.INPUT_CONFIG),
    )


def _kernel_config_symbol(line: str) -> str | None:
    if line.startswith("CONFIG_") and "=" in line:
        return line.split("=", 1)[0]
    if line.startswith("# CONFIG_") and line.endswith(" is not set"):
        return line[2 : -len(" is not set")]
    return None


def merge_kernel_config_fragment(base: str, fragment: str) -> str:
    """Apply a Kconfig fragment the way ``merge_config.sh`` does.

    Every symbol the fragment assigns replaces the base assignment, so
    ``olddefconfig`` sees one value per symbol.
    """
    assignments: list[str] = []
    for number, line in enumerate(fragment.splitlines(), start=1):
        symbol = _kernel_config_symbol(line)
        if symbol is not None:
            assignments.append(line)
        elif line and not line.startswith("#"):
            raise ScriptError(
                f"kernel config fragment line {number} is invalid: {line}"
            )
    if not assignments:
        raise ScriptError("kernel config fragment assigns no symbols")
    symbols = [_kernel_config_symbol(line) for line in assignments]
    if len(set(symbols)) != len(symbols):
        raise ScriptError("kernel config fragment assigns a symbol more than once")
    replaced = set(symbols)
    kept = [
        line
        for line in base.splitlines()
        if _kernel_config_symbol(line) not in replaced
    ]
    return "\n".join((*kept, *assignments)) + "\n"


def _initramfs_source_files() -> tuple[Path, ...]:
    sources = {
        BuildConstants.REPO_ROOT / DockerBuildConstants.DOCKERFILE,
        BuildConstants.REPO_ROOT / "scripts" / "nvx_tools" / "build.py",
        BuildConstants.REPO_ROOT / "scripts" / "nvx_tools" / "build_config.py",
        BuildConstants.REPO_ROOT / "scripts" / "nvx_tools" / "build_constants.py",
        BuildConstants.REPO_ROOT / "scripts" / "nvx_tools" / "common.py",
        BuildConstants.REPO_ROOT / "scripts" / "nvx_tools" / "elf.py",
        BuildConstants.REPO_ROOT / "scripts" / "nvx_tools" / "guest_binaries.py",
        BuildConstants.REPO_ROOT / "scripts" / "nvx_tools" / "guests.py",
        *guest_binary_source_files(),
        *(
            path
            for directory in AlpineBuildConstants.GUEST_SOURCE_DIRECTORIES
            for path in (BuildConstants.REPO_ROOT / directory).rglob("*")
            if path.is_file()
        ),
    }
    return tuple(
        sorted(
            (require_file(path, "initramfs provenance input") for path in sources),
            key=lambda path: path.relative_to(BuildConstants.REPO_ROOT).as_posix(),
        )
    )


def initramfs_provenance_inputs(architecture: str = "x86_64") -> dict[str, object]:
    """Return the current source identity for an initramfs build."""
    _, _, minirootfs_sha256 = _alpine_minirootfs(architecture)
    inputs: dict[str, object] = {
        "alpine": {
            "version": AlpineBuildConstants.VERSION,
            "branch": AlpineBuildConstants.BRANCH,
            "minirootfs_sha256": minirootfs_sha256,
        },
        "source_files": [
            {
                "path": path.relative_to(BuildConstants.REPO_ROOT).as_posix(),
                "sha256": normalized_sha256_file(path),
            }
            for path in _initramfs_source_files()
        ],
    }
    if architecture != "x86_64":
        inputs["architecture"] = architecture
    return inputs


def record_openvmm_provenance(config: OpenVmmBuildConfig) -> None:
    """Bind an OpenVMM executable to the checked-out submodule revision."""
    source_revision, source_clean = openvmm_git_state(config.directory)
    executable = require_file(config.output, "OpenVMM release binary")
    provenance = {
        "format": OpenVMMBuildConstants.PROVENANCE_FORMAT,
        "source_revision": source_revision,
        "source_clean": source_clean,
        "executable_sha256": sha256_file(executable),
    }
    path = config.build_directory / OpenVMMBuildConstants.PROVENANCE_NAME
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(provenance, indent=2) + "\n", encoding="utf-8")


def detect_openvmm_platform(backend: OpenVmmBackend | None = None) -> OpenVmmPlatform:
    """Select a build target without requiring runtime hypervisor access."""
    if sys.platform == "win32":
        if backend in (None, "whp"):
            return "windows-msvc"
    elif sys.platform == "linux":
        if backend in (None, "kvm"):
            return "linux-gnu"
        if backend == "mshv":
            return "linux-musl"
    else:
        raise ScriptError(f"OpenVMM builds are unsupported on {sys.platform}")
    raise ScriptError(f"OpenVMM backend {backend!r} is unsupported on {sys.platform}")


def _restore_openvmm_packages(config: OpenVmmBuildConfig) -> None:
    if config.skip_restore:
        return
    _run_openvmm_command(
        ["cargo", "xflowey", "restore-packages"],
        cwd=config.directory,
    )


def _build_openvmm_musl(
    config: OpenVmmBuildConfig,
    platform: OpenVmmPlatform,
) -> None:
    target = config.openvmm_target(platform)
    _run_openvmm_command(["rustup", "target", "add", target])
    sysroot = config.directory.resolve() / OpenVMMBuildConstants.MUSL_SYSROOT
    require_file(
        sysroot / "lib" / "libsymcrypt.a",
        "restored OpenVMM musl SymCrypt library",
    )
    environment = os.environ.copy()
    environment.update(
        {
            "X86_64_UNKNOWN_LINUX_MUSL_OPENSSL_DIR": os.fspath(sysroot),
            "X86_64_UNKNOWN_LINUX_MUSL_OPENSSL_NO_VENDOR": "1",
            "X86_64_UNKNOWN_LINUX_MUSL_OPENSSL_STATIC": "1",
            "X86_64_UNKNOWN_LINUX_MUSL_SYMCRYPT_LIB_PATH": os.fspath(sysroot / "lib"),
            "X86_64_UNKNOWN_LINUX_MUSL_SYMCRYPT_STATIC": "1",
        }
    )
    _run_openvmm_command(
        [
            "cargo",
            "build",
            "--release",
            "--target",
            target,
            "-p",
            OpenVMMBuildConstants.PACKAGE_NAME,
            "--bin",
            OpenVMMBuildConstants.BINARY_NAME,
        ],
        cwd=config.directory,
        env=environment,
    )


def build_openvmm(
    config: OpenVmmBuildConfig,
    *,
    platform: OpenVmmPlatform | None = None,
) -> None:
    require_file(
        config.directory / "Cargo.toml",
        "initialized OpenVMM submodule",
    )
    selected = platform or detect_openvmm_platform(config.backend)
    mode = config.openvmm_build_mode(selected)
    _restore_openvmm_packages(config)
    if mode == "musl":
        _build_openvmm_musl(config, selected)
    else:
        _run_openvmm_command(
            [
                "cargo",
                "build",
                "--release",
                "-p",
                OpenVMMBuildConstants.PACKAGE_NAME,
                "--bin",
                OpenVMMBuildConstants.BINARY_NAME,
            ],
            cwd=config.directory,
        )
    source = require_file(
        config.openvmm_target_output(selected),
        f"OpenVMM {config.openvmm_target(selected)} release binary",
    )
    if not config.output.exists() or not source.samefile(config.output):
        config.output.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source, config.output)
    if mode == "musl":
        config.output.chmod(config.output.stat().st_mode | 0o111)
    record_openvmm_provenance(config)


def build_guest(config: BuildConfig) -> None:
    if config.native_guest:
        unsupported = [
            guest
            for guest in config.selected_guests()
            if not guest_descriptor(guest).native_build_supported
        ]
        if unsupported:
            raise ScriptError(
                f"{guest_descriptor(unsupported[0]).distribution} initramfs builds "
                "require Docker"
            )
        build_kernel(config.kernel)
        if config.debug_kernel:
            build_kernel(KernelBuildConfig.debug_variant(jobs=config.kernel.jobs))
        for guest in config.selected_guests():
            build_initramfs(config.initramfs_config(guest))
        if config.guest == "all":
            build_distro_layer(config.distro_layer_config())
        return
    build_docker_artifacts(config.docker, config.guest)
    if config.debug_kernel:
        build_docker_debug_kernel(config.docker)


def build_all(config: BuildConfig) -> None:
    platform = detect_openvmm_platform(config.openvmm.backend)
    build_guest(config)
    build_openvmm(config.openvmm, platform=platform)


def prepare_kernel_source(config: KernelBuildConfig) -> tuple[Path, str]:
    """Download, verify, extract, and patch the pinned Linux source."""
    version = KernelBuildConstants.VERSION
    for tool in ("patch", "tar"):
        require_tool(tool)
    cache = config.cache_directory
    downloads = cache / BuildConstants.DOWNLOAD_DIRECTORY_NAME
    source_parent = cache / KernelBuildConstants.SOURCE_DIRECTORY_NAME
    if config.architecture == "aarch64":
        source_parent /= config.architecture
    tarball = downloads / KernelBuildConstants.UPSTREAM_ARCHIVE_NAME
    source = source_parent / KernelBuildConstants.SOURCE_NAME
    stamp = source_parent / KernelBuildConstants.SOURCE_STAMP_NAME
    fingerprint = (
        _kernel_source_fingerprint(config.architecture)
        if config.architecture != "x86_64"
        else _kernel_source_fingerprint()
    )

    downloads.mkdir(parents=True, exist_ok=True)
    source_parent.mkdir(parents=True, exist_ok=True)
    download_verified(KernelBuildConstants.URL, tarball, KernelBuildConstants.SHA256)

    cached_fingerprint = stamp.read_text(encoding="utf-8") if stamp.is_file() else None
    if source.is_dir() and cached_fingerprint != fingerprint:
        shutil.rmtree(source)
    if not source.is_dir():
        stamp.unlink(missing_ok=True)
        print(f">> extracting and patching Linux {version}")
        run_checked(["tar", "-xf", tarball, "-C", source_parent])
        if not (source / "Makefile").is_file():
            raise ScriptError(f"Linux archive did not produce {source}")
        patches = (
            _kernel_patch_files(config.architecture)
            if config.architecture != "x86_64"
            else _kernel_patch_files()
        )
        for patch in patches:
            print(f">> applying {patch.name}")
            run_checked(
                ["patch", "--batch", "--forward", "-p1", "-i", patch],
                cwd=source,
            )
        stamp.write_text(fingerprint, encoding="utf-8")
    return source, fingerprint


def _prepare_alpine_root(config: InitramfsBuildConfig) -> Path:
    config.work.mkdir(parents=True, exist_ok=True)
    tarball = _alpine_tarball(config)
    _, url, digest = _alpine_minirootfs(config.architecture)
    download_verified(url, tarball, digest)
    root = config.work / InitramfsBuildConstants.ROOT_DIRECTORY_NAME
    shutil.rmtree(root, ignore_errors=True)
    root.mkdir(parents=True)
    require_tool("tar")
    run_checked(["tar", "-xzf", tarball, "-C", root])
    print(">> installing sandbox utilities into the Alpine rootfs")
    _apk_add(root, *AlpineBuildConstants.PACKAGES, architecture=config.architecture)
    resolver = root / "etc" / "resolv.conf"
    resolver.unlink(missing_ok=True)
    resolver.touch()
    return root


def _install(source: Path, destination: Path) -> dict[str, str]:
    destination.write_bytes(source.read_bytes().replace(b"\r\n", b"\n"))
    destination.chmod(0o755)
    return {
        "source_sha256": sha256_file(source),
        "binary_sha256": sha256_file(destination),
    }


def _apk_add(root: Path, *packages: str, architecture: str = "x86_64") -> None:
    _alpine_minirootfs(architecture)
    loader = root / "lib" / f"ld-musl-{architecture}.so.1"
    environment = os.environ.copy()
    environment["LD_LIBRARY_PATH"] = f"{root / 'lib'}:{root / 'usr' / 'lib'}"
    host_ca_file = ssl.get_default_verify_paths().cafile
    if host_ca_file:
        environment.setdefault("SSL_CERT_FILE", host_ca_file)
    run_checked(
        [
            loader,
            root / "sbin" / "apk",
            "--root",
            root,
            "--no-cache",
            "--no-interactive",
            "add",
            *packages,
        ],
        env=environment,
    )


def _normalize_initramfs_metadata(root: Path) -> None:
    (root / "var" / "log" / "apk.log").unlink(missing_ok=True)
    for path in (*root.rglob("*"), root):
        try:
            os.utime(
                path,
                (InitramfsBuildConstants.TIMESTAMP, InitramfsBuildConstants.TIMESTAMP),
                follow_symlinks=False,
            )
        except (NotImplementedError, OSError) as error:
            if not path.is_symlink():
                raise ScriptError(
                    f"failed to normalize initramfs timestamp for {path}: {error}"
                ) from error


def _pack_initramfs(root: Path, output: Path) -> None:
    require_tool("find")
    require_tool("sort")
    require_tool("cpio")
    require_tool("gzip")
    _normalize_initramfs_metadata(root)
    output.parent.mkdir(parents=True, exist_ok=True)
    with output.open("wb") as archive:
        finder = subprocess.Popen(
            ["find", ".", "-print0"], cwd=root, stdout=subprocess.PIPE
        )
        assert finder.stdout is not None
        sort_environment = os.environ.copy()
        sort_environment["LC_ALL"] = "C"
        sorter = subprocess.Popen(
            ["sort", "-z"],
            cwd=root,
            stdin=finder.stdout,
            stdout=subprocess.PIPE,
            env=sort_environment,
        )
        finder.stdout.close()
        assert sorter.stdout is not None
        cpio = subprocess.Popen(
            [
                "cpio",
                "--null",
                "--quiet",
                "--reproducible",
                "--owner=0:0",
                "-o",
                "-H",
                InitramfsBuildConstants.CPIO_FORMAT,
            ],
            cwd=root,
            stdin=sorter.stdout,
            stdout=subprocess.PIPE,
        )
        sorter.stdout.close()
        assert cpio.stdout is not None
        gzip = subprocess.Popen(
            ["gzip", "-n", f"-{InitramfsBuildConstants.GZIP_COMPRESSION_LEVEL}"],
            stdin=cpio.stdout,
            stdout=archive,
        )
        cpio.stdout.close()
        gzip_code = gzip.wait()
        cpio_code = cpio.wait()
        sorter_code = sorter.wait()
        finder_code = finder.wait()
    if finder_code or sorter_code or cpio_code or gzip_code:
        output.unlink(missing_ok=True)
        raise ScriptError(
            "failed to pack initramfs "
            f"(find={finder_code}, sort={sorter_code}, cpio={cpio_code}, "
            f"gzip={gzip_code})"
        )


def _write_apk_manifest(
    root: Path,
    output: Path,
    helpers: dict[str, dict[str, str]],
    architecture: str = "x86_64",
) -> None:
    installed = root / "lib" / "apk" / "db" / "installed"
    packages: list[ApkPackage] = []
    for record in installed.read_text(encoding="utf-8").split("\n\n"):
        fields: dict[str, str] = {}
        for line in record.splitlines():
            if len(line) >= 2 and line[1] == ":":
                fields[line[0]] = line[2:]
        if "P" not in fields:
            continue
        if architecture == "aarch64" and fields.get("A") not in ("aarch64", "noarch"):
            raise ScriptError(
                f"Alpine package {fields['P']} does not match the ARM guest architecture"
            )
        packages.append(
            {
                "name": fields["P"],
                "version": fields.get("V"),
                "architecture": fields.get("A"),
                "license": fields.get("L"),
                "origin": fields.get("o"),
                "url": fields.get("U"),
                "description": fields.get("T"),
                "aports_commit": fields.get("c"),
                "build_time": fields.get("t"),
            }
        )
    packages.sort(key=lambda package: package["name"])
    manifest = output.with_name(
        f"{output.name}{BuildConstants.PACKAGE_MANIFEST_SUFFIX}"
    )
    manifest.write_text(
        json.dumps(
            {
                "format": AlpineBuildConstants.PACKAGE_MANIFEST_VERSION,
                "alpine_version": AlpineBuildConstants.VERSION,
                "alpine_branch": AlpineBuildConstants.BRANCH,
                "architecture": architecture,
                "packages": packages,
                "helpers": helpers,
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )


def _install_guest_files(
    config: InitramfsBuildConfig,
    root: Path,
    descriptor: GuestDescriptor,
) -> dict[str, dict[str, str]]:
    common = BuildConstants.REPO_ROOT / BuildConstants.COMMON_GUEST_DIRECTORY
    helpers: dict[str, dict[str, str]] = {}
    scripts = [
        ("init", common / "init", root / "init"),
        (
            "nvx-hostmount",
            common / "nvx-hostmount",
            root / "sbin" / "nvx-hostmount",
        ),
        (
            "nvx-identity-probe",
            common / "nvx-identity-probe",
            root / "sbin" / "nvx-identity-probe",
        ),
        (
            "nvx-snapshot",
            common / "nvx-snapshot",
            root / "sbin" / "nvx-snapshot",
        ),
        (
            "nvx-sandbox-smoke",
            common / "nvx-sandbox-smoke",
            root / "sbin" / "nvx-sandbox-smoke",
        ),
        (
            "nvx-virtio-restore-probe",
            common / "nvx-virtio-restore-probe",
            root / "sbin" / "nvx-virtio-restore-probe",
        ),
    ]
    if not descriptor.sandbox_control:
        scripts.append(
            (
                "nvx-bashrc",
                BuildConstants.REPO_ROOT
                / UbuntuBuildConstants.GUEST_DIRECTORY
                / "nvx-bashrc",
                root / "etc" / "nvx-bashrc",
            )
        )
    for name, source, destination in scripts:
        helpers[name] = _install(source, destination)
        if name == "nvx-bashrc":
            destination.chmod(0o644)

    prebuilt = os.environ.get(GuestRustBuildConstants.BINARIES_VARIABLE)
    if prebuilt:
        binary_directory = Path(prebuilt)
        result = inspect_guest_binaries(
            binary_directory, architecture=config.architecture
        )
    else:
        binary_directory = config.work / GuestRustBuildConstants.OUTPUT_DIRECTORY_NAME
        result = build_guest_binaries(
            binary_directory, architecture=config.architecture
        )
    for name in guest_binary_architecture(config.architecture).binaries:
        source = binary_directory / name
        destination = root / "sbin" / name
        shutil.copyfile(source, destination)
        destination.chmod(0o755)
        binary_sha256 = sha256_file(destination)
        if binary_sha256 != result.binaries[name]:
            raise ScriptError(f"installed Rust guest binary changed: {name}")
        helpers[name] = {
            "source_sha256": result.source_sha256,
            "binary_sha256": binary_sha256,
        }
    return helpers


def _prepare_guest_root(
    config: InitramfsBuildConfig,
    descriptor: GuestDescriptor,
) -> Path:
    if descriptor.name == "alpine":
        return _prepare_alpine_root(config)
    if descriptor.name == "ubuntu":
        return (
            ubuntu.prepare_root(config.work)
            if config.architecture == "x86_64"
            else ubuntu.prepare_root(config.work, architecture=config.architecture)
        )
    raise AssertionError(f"missing rootfs preparer for {descriptor.name}")


def _write_ubuntu_manifest(
    root: Path,
    output: Path,
    helpers: dict[str, dict[str, str]],
    input_sha256: str,
    *,
    architecture: str = "x86_64",
) -> None:
    manifest = output.with_name(
        f"{output.name}{BuildConstants.PACKAGE_MANIFEST_SUFFIX}"
    )
    document = (
        ubuntu.package_manifest(root, helpers)
        if architecture == "x86_64"
        else ubuntu.package_manifest(root, helpers, architecture=architecture)
    )
    document.update(
        {
            "artifact": output.name,
            "artifact_sha256": sha256_file(output),
            "input_sha256": input_sha256,
        }
    )
    manifest.write_text(
        json.dumps(document, indent=2) + "\n",
        encoding="utf-8",
    )


def _guest_customization_files(descriptor: GuestDescriptor) -> tuple[Path, ...]:
    if descriptor.name == "ubuntu":
        return ubuntu.customization_files()
    common = tuple(
        path
        for path in sorted(
            (BuildConstants.REPO_ROOT / BuildConstants.COMMON_GUEST_DIRECTORY).iterdir()
        )
        if path.is_file()
    )
    return (*common, *guest_binary_source_files())


def build_initramfs(config: InitramfsBuildConfig) -> None:
    _require_linux("build-initramfs")
    descriptor = guest_descriptor(config.guest)
    output = config.output or artifact_path(descriptor.initramfs_name)
    package_manifest = output.with_name(
        f"{output.name}{BuildConstants.PACKAGE_MANIFEST_SUFFIX}"
    )
    provenance_inputs = (
        initramfs_provenance_inputs(config.architecture)
        if descriptor.name == "alpine"
        else None
    )
    provenance_path = output.with_name(InitramfsBuildConstants.PROVENANCE_NAME)
    if provenance_inputs is not None:
        provenance_path.unlink(missing_ok=True)
    # Snapshot before the root is prepared so the manifest describes the sources
    # this build consumed; the post-pack comparison catches any edit in between.
    ubuntu_input_sha256 = (
        (
            ubuntu.converter_input_sha256(ubuntu.customization_files())
            if config.architecture == "x86_64"
            else ubuntu.converter_input_sha256(
                ubuntu.customization_files(architecture=config.architecture),
                architecture=config.architecture,
            )
        )
        if descriptor.name == "ubuntu"
        else None
    )
    root = _prepare_guest_root(config, descriptor)
    helpers = _install_guest_files(config, root, descriptor)
    if descriptor.name == "ubuntu":
        ubuntu.apply_metadata_policy(root)
    else:
        _write_apk_manifest(root, output, helpers, config.architecture)
    _pack_initramfs(root, output)
    if ubuntu_input_sha256 is not None:
        if config.architecture == "x86_64":
            _write_ubuntu_manifest(root, output, helpers, ubuntu_input_sha256)
        else:
            _write_ubuntu_manifest(
                root,
                output,
                helpers,
                ubuntu_input_sha256,
                architecture=config.architecture,
            )
        current_ubuntu_input = (
            ubuntu.converter_input_sha256(ubuntu.customization_files())
            if config.architecture == "x86_64"
            else ubuntu.converter_input_sha256(
                ubuntu.customization_files(architecture=config.architecture),
                architecture=config.architecture,
            )
        )
        if current_ubuntu_input != ubuntu_input_sha256:
            output.unlink(missing_ok=True)
            package_manifest.unlink(missing_ok=True)
            raise ScriptError("initramfs source inputs changed during the build")
    if (
        provenance_inputs is not None
        and initramfs_provenance_inputs(config.architecture) != provenance_inputs
    ):
        output.unlink(missing_ok=True)
        package_manifest.unlink(missing_ok=True)
        raise ScriptError("initramfs source inputs changed during the build")
    if provenance_inputs is not None:
        provenance_path.write_text(
            json.dumps(
                {
                    "format": InitramfsBuildConstants.PROVENANCE_FORMAT,
                    "inputs": provenance_inputs,
                    "initramfs_sha256": sha256_file(output),
                    "package_manifest_sha256": sha256_file(package_manifest),
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
    print(f">> built {output} ({format_size(output.stat().st_size)})")


def build_distro_layer(config: DistroLayerBuildConfig) -> None:
    _require_linux("build-distro-layer")
    descriptor = guest_descriptor(config.guest)
    if descriptor.name != "ubuntu":
        raise ScriptError("build-distro-layer currently supports only --guest ubuntu")
    output = config.output.resolve()
    manifest = output.with_name(f"{output.name}{BuildConstants.DISTRO_MANIFEST_SUFFIX}")
    existing = [str(path) for path in (output, manifest) if path.exists()]
    if existing and not config.replace:
        raise ScriptError(
            "refusing to replace existing Ubuntu distro artifact: "
            + ", ".join(existing)
            + "; pass --replace"
        )

    initramfs_config = InitramfsBuildConfig(
        guest=descriptor.name,
        work=config.work,
        architecture=config.architecture,
    )
    root = _prepare_guest_root(initramfs_config, descriptor)
    helpers = _install_guest_files(initramfs_config, root, descriptor)
    ubuntu.apply_metadata_policy(root)
    packages = (
        ubuntu.package_records(root)
        if config.architecture == "x86_64"
        else ubuntu.package_records(root, architecture=config.architecture)
    )
    if (root / "sbin" / "init").exists() or any(
        package["name"] == "systemd" for package in packages
    ):
        raise ScriptError("systemd is unsupported in the Ubuntu sandbox layer profile")
    _normalize_initramfs_metadata(root)

    input_sha256 = (
        ubuntu.converter_input_sha256(_guest_customization_files(descriptor))
        if config.architecture == "x86_64"
        else ubuntu.converter_input_sha256(
            ubuntu.customization_files(architecture=config.architecture),
            architecture=config.architecture,
        )
    )
    filesystem_uuid = ubuntu.erofs_uuid(input_sha256)
    document = (
        ubuntu.package_manifest(root, helpers)
        if config.architecture == "x86_64"
        else ubuntu.package_manifest(root, helpers, architecture=config.architecture)
    )
    document.update(
        {
            "artifact": output.name,
            "converter_format": UbuntuBuildConstants.EROFS_FORMAT,
            "input_sha256": input_sha256,
            "uuid": filesystem_uuid,
            "compression": UbuntuBuildConstants.EROFS_COMPRESSION,
        }
    )

    mkfs = require_tool(
        "mkfs.erofs",
        "mkfs.erofs was not found on PATH; install erofs-utils",
    )
    output.parent.mkdir(parents=True, exist_ok=True)
    temporary_output = output.with_name(f"{output.name}.part")
    temporary_manifest = manifest.with_name(f"{manifest.name}.part")
    temporary_output.unlink(missing_ok=True)
    temporary_manifest.unlink(missing_ok=True)
    try:
        run_checked(
            [
                mkfs,
                "--quiet",
                "--all-root",
                "-T",
                str(UbuntuBuildConstants.EROFS_TIMESTAMP),
                "-U",
                filesystem_uuid,
                "-z",
                UbuntuBuildConstants.EROFS_COMPRESSION,
                temporary_output,
                root,
            ]
        )
        document["artifact_sha256"] = sha256_file(temporary_output)
        temporary_manifest.write_text(
            json.dumps(document, indent=2) + "\n",
            encoding="utf-8",
        )
        temporary_output.replace(output)
        temporary_manifest.replace(manifest)
    finally:
        temporary_output.unlink(missing_ok=True)
        temporary_manifest.unlink(missing_ok=True)
    print(f">> built {output} ({format_size(output.stat().st_size)})")


def scratch_template_arguments(output: Path) -> list[str]:
    """Return the arguments, after its name, of the mkfs.ext4 command that
    formats the sandbox scratch template in `output`, a file of
    `UbuntuBuildConstants.SCRATCH_TEMPLATE_SIZE` bytes."""
    uuid = UbuntuBuildConstants.SCRATCH_TEMPLATE_UUID
    return [
        "-q",
        "-F",
        "-b",
        str(UbuntuBuildConstants.SCRATCH_TEMPLATE_BLOCK_SIZE),
        "-I",
        str(UbuntuBuildConstants.SCRATCH_TEMPLATE_INODE_SIZE),
        "-N",
        str(UbuntuBuildConstants.SCRATCH_TEMPLATE_INODES),
        "-m",
        str(UbuntuBuildConstants.SCRATCH_TEMPLATE_RESERVED_PERCENT),
        "-O",
        ",".join(("none", *UbuntuBuildConstants.SCRATCH_TEMPLATE_FEATURES)),
        "-U",
        uuid,
        "-E",
        f"lazy_itable_init=0,lazy_journal_init=0,hash_seed={uuid}",
        os.fspath(output),
    ]


def scratch_template_environment() -> dict[str, str]:
    """Return the environment of mkfs.ext4 as it formats the scratch template:
    this process's, without the variables that change what e2fsprogs writes,
    and with its clock at `UbuntuBuildConstants.SCRATCH_TEMPLATE_TIMESTAMP`."""
    environment = {
        name: value
        for name, value in os.environ.items()
        if not name.startswith(("E2FSPROGS_", "MKE2FS_"))
    }
    environment["E2FSPROGS_FAKE_TIME"] = str(
        UbuntuBuildConstants.SCRATCH_TEMPLATE_TIMESTAMP
    )
    return environment


def _e2fsprogs_tool(name: str) -> str:
    """Find an e2fsprogs tool, including Debian's system directories."""
    search = os.pathsep.join(
        directory
        for directory in (os.environ.get("PATH", ""), "/usr/sbin", "/sbin")
        if directory
    )
    executable = shutil.which(name, path=search)
    if executable is None:
        raise ScriptError(
            f"{name} was not found on PATH, in /usr/sbin, or in /sbin; "
            "install e2fsprogs"
        )
    return executable


def _mkfs_ext4() -> str:
    return _e2fsprogs_tool("mkfs.ext4")


def _scratch_hash_flags(image: Path) -> int:
    with image.open("rb") as volume:
        volume.seek(1024)
        header = volume.read(0x164)
    if len(header) != 0x164 or header[0x38:0x3A] != b"\x53\xef":
        raise ScriptError(f"scratch template has no valid ext4 superblock: {image}")
    flags = int.from_bytes(header[0x160:0x164], "little")
    if flags not in (1, 2):
        raise ScriptError(
            f"scratch template has unexpected directory-hash flags {flags}: {image}"
        )
    return flags


def _canonicalize_scratch_hash(image: Path) -> None:
    # libext2fs follows its compiler's char signedness; preserve the pinned signed-hash format.
    if _scratch_hash_flags(image) == 1:
        return
    run_checked(
        [_e2fsprogs_tool("debugfs"), "-w", os.fspath(image)],
        env=scratch_template_environment(),
        input_bytes=b"set_super_value flags 1\nclose -a\n",
    )
    if _scratch_hash_flags(image) != 1:
        raise ScriptError(
            f"debugfs did not set the scratch directory-hash format: {image}"
        )


def build_scratch_template(config: ScratchTemplateBuildConfig) -> None:
    """Format the sandbox scratch template at `config.output` with mkfs.ext4,
    and warn when its bytes are not those that
    `UbuntuBuildConstants.SCRATCH_TEMPLATE_SHA256` pins."""
    if sys.platform != "linux":
        # build-guest without --native formats the template only with every
        # guest, so name that build rather than _require_linux's.
        raise ScriptError(
            "build-scratch-template requires Linux; install the template with "
            "`nvx download`, or build it, with the Ubuntu distro layer, in "
            "Docker with `build-guest --guest all`"
        )
    output = config.output.resolve()
    if output.exists() and not config.replace:
        raise ScriptError(
            f"refusing to replace existing scratch template: {output}; pass --replace"
        )
    mkfs = _mkfs_ext4()
    output.parent.mkdir(parents=True, exist_ok=True)
    temporary = output.with_name(f"{output.name}.part")
    temporary.unlink(missing_ok=True)
    try:
        with temporary.open("xb") as template:
            template.truncate(UbuntuBuildConstants.SCRATCH_TEMPLATE_SIZE)
        run_checked(
            [mkfs, *scratch_template_arguments(temporary)],
            env=scratch_template_environment(),
        )
        _canonicalize_scratch_hash(temporary)
        digest = sha256_file(temporary)
        temporary.replace(output)
    finally:
        temporary.unlink(missing_ok=True)
    if digest != UbuntuBuildConstants.SCRATCH_TEMPLATE_SHA256:
        print(
            f"!! {mkfs} formatted {output} with SHA-256 {digest}, not the "
            f"{UbuntuBuildConstants.SCRATCH_TEMPLATE_SHA256} that "
            "UbuntuBuildConstants.SCRATCH_TEMPLATE_SHA256 pins",
            file=sys.stderr,
        )
    print(f">> built {output} ({format_size(output.stat().st_size)})")


def verify_guest_determinism(
    work: Path, guest: str, *, architecture: str = "x86_64"
) -> None:
    _require_linux("verify-guest-determinism")
    descriptor = guest_descriptor(guest)
    if descriptor.name != "ubuntu":
        raise ScriptError(
            "verify-guest-determinism currently supports only --guest ubuntu"
        )
    artifact_names = (
        descriptor.initramfs_name,
        descriptor.package_manifest_name,
        UbuntuBuildConstants.DISTRO_NAME,
        UbuntuBuildConstants.DISTRO_MANIFEST_NAME,
        UbuntuBuildConstants.SCRATCH_TEMPLATE_NAME,
    )
    attempts: list[Path] = []
    digests: list[dict[str, str]] = []
    for attempt in (1, 2):
        attempt_root = work / f"attempt-{attempt}"
        if attempt_root.exists():
            shutil.rmtree(attempt_root)
        attempt_root.mkdir(parents=True)
        build_initramfs(
            InitramfsBuildConfig(
                guest=descriptor.name,
                work=(
                    attempt_root
                    / InitramfsBuildConstants.DETERMINISM_INITRAMFS_WORK_DIRECTORY_NAME
                ),
                output=attempt_root / descriptor.initramfs_name,
                **(architecture_kwargs(architecture)),
            )
        )
        build_distro_layer(
            DistroLayerBuildConfig(
                guest=descriptor.name,
                work=(
                    attempt_root
                    / InitramfsBuildConstants.DETERMINISM_DISTRO_WORK_DIRECTORY_NAME
                ),
                output=attempt_root / UbuntuBuildConstants.DISTRO_NAME,
                **(architecture_kwargs(architecture)),
            )
        )
        build_scratch_template(
            ScratchTemplateBuildConfig(
                output=attempt_root / UbuntuBuildConstants.SCRATCH_TEMPLATE_NAME
            )
        )
        attempts.append(attempt_root)
        digests.append(
            {name: sha256_file(attempt_root / name) for name in artifact_names}
        )
    if digests[0] != digests[1]:
        first_inventory = ubuntu.rootfs_inventory(
            attempts[0]
            / InitramfsBuildConstants.DETERMINISM_INITRAMFS_WORK_DIRECTORY_NAME
            / InitramfsBuildConstants.ROOT_DIRECTORY_NAME
        )
        second_inventory = ubuntu.rootfs_inventory(
            attempts[1]
            / InitramfsBuildConstants.DETERMINISM_INITRAMFS_WORK_DIRECTORY_NAME
            / InitramfsBuildConstants.ROOT_DIRECTORY_NAME
        )
        differing_paths = sorted(
            path
            for path in first_inventory.keys() | second_inventory.keys()
            if first_inventory.get(path) != second_inventory.get(path)
        )
        if differing_paths:
            path = differing_paths[0]
            diagnostic = (
                f"; first rootfs difference at {path}: "
                f"{first_inventory.get(path)!r} != "
                f"{second_inventory.get(path)!r}"
            )
        else:
            diagnostic = "; normalized rootfs inventories are identical"
        raise ScriptError(
            f"Ubuntu guest artifacts are not deterministic: "
            f"{digests[0]!r} != {digests[1]!r}{diagnostic}"
        )
    template_sha256 = digests[0][UbuntuBuildConstants.SCRATCH_TEMPLATE_NAME]
    if template_sha256 != UbuntuBuildConstants.SCRATCH_TEMPLATE_SHA256:
        raise ScriptError(
            f"the scratch template is not reproducible: its SHA-256 is "
            f"{template_sha256}, not the {UbuntuBuildConstants.SCRATCH_TEMPLATE_SHA256} "
            "that UbuntuBuildConstants.SCRATCH_TEMPLATE_SHA256 pins"
        )
    print(
        ">> Ubuntu initramfs, EROFS, and scratch template artifacts are deterministic"
    )


def build_kernel(config: KernelBuildConfig) -> None:
    _require_linux("build-kernel")
    for tool in ("make",):
        require_tool(tool)
    source, source_fingerprint = prepare_kernel_source(config)
    input_config = BuildConstants.REPO_ROOT / config.input_config
    input_config_bytes = input_config.read_bytes()
    input_config_sha256 = hashlib.sha256(input_config_bytes).hexdigest()
    fragment = (
        BuildConstants.REPO_ROOT / KernelBuildConstants.DEBUG_CONFIG_FRAGMENT
        if config.debug
        else None
    )
    fragment_bytes = fragment.read_bytes() if fragment is not None else None
    fragment_sha256 = (
        hashlib.sha256(fragment_bytes).hexdigest()
        if fragment_bytes is not None
        else None
    )
    provenance_inputs = _kernel_provenance_inputs(
        source_fingerprint,
        input_config_sha256,
        fragment_sha256,
        **(architecture_kwargs(config.architecture)),
    )
    build_inputs: dict[str, str] = {
        "source": source_fingerprint,
        "input_config_sha256": input_config_sha256,
        **KernelBuildConstants.BUILD_METADATA,
    }
    if fragment_sha256 is not None:
        build_inputs["debug_config_fragment_sha256"] = fragment_sha256
    build_fingerprint = json.dumps(build_inputs, sort_keys=True)
    build_stamp = config.work / KernelBuildConstants.BUILD_STAMP_NAME
    cached_build_fingerprint = (
        build_stamp.read_text(encoding="utf-8") if build_stamp.is_file() else None
    )
    if config.work.is_dir() and cached_build_fingerprint != build_fingerprint:
        shutil.rmtree(config.work)
    config.work.mkdir(parents=True, exist_ok=True)
    build_stamp.write_text(build_fingerprint, encoding="utf-8")
    kernel_config = config.work / KernelBuildConstants.BUILD_CONFIG_NAME
    provenance_path = config.output.with_name(config.provenance_name)
    provenance_path.unlink(missing_ok=True)
    if fragment_bytes is None:
        kernel_config.write_bytes(input_config_bytes)
    else:
        print(f">> applying {KernelBuildConstants.DEBUG_CONFIG_FRAGMENT.as_posix()}")
        kernel_config.write_text(
            merge_kernel_config_fragment(
                input_config_bytes.decode("utf-8"),
                fragment_bytes.decode("utf-8"),
            ),
            encoding="utf-8",
        )
    make = [
        "make",
        "-C",
        source,
        *config.make_architecture,
        f"O={config.work}",
        *(
            f"{key}={value}"
            for key, value in KernelBuildConstants.BUILD_METADATA.items()
        ),
    ]
    run_checked([*make, "olddefconfig"])
    if config.architecture == "x86_64":
        assert_required_kernel_config(kernel_config, debug=config.debug)
    else:
        assert_required_kernel_config(
            kernel_config, debug=config.debug, architecture=config.architecture
        )
    if not config.debug:
        # The debug variant adds its fragment, which the inventory never sets,
        # so only the production configuration must be the inventory's.
        check_inputs = (
            source,
            config.work.with_name(KernelBuildConstants.INVENTORY_WORK_DIRECTORY_NAME),
            kernel_config,
            BuildConstants.REPO_ROOT / config.derived_config,
        )
        if config.architecture == "x86_64":
            check_build_configuration(*check_inputs)
        else:
            check_build_configuration(*check_inputs, architecture=config.architecture)
    jobs = config.jobs if config.jobs is not None else os.cpu_count() or 1
    print(f">> building {config.output.name} with {jobs} jobs")
    run_checked([*make, f"-j{jobs}", config.make_target])
    config.output.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(config.work / config.built_kernel, config.output)
    generated_config = config.output.with_name(f"{config.output.name}.config")
    shutil.copy2(kernel_config, generated_config)
    print(f">> built {config.output}")

    if (
        (
            _kernel_source_fingerprint(config.architecture)
            if config.architecture != "x86_64"
            else _kernel_source_fingerprint()
        )
        != source_fingerprint
        or sha256_file(input_config) != input_config_sha256
        or (fragment is not None and sha256_file(fragment) != fragment_sha256)
    ):
        config.output.unlink(missing_ok=True)
        generated_config.unlink(missing_ok=True)
        raise ScriptError("kernel source inputs changed during the build")
    provenance = {
        "format": KernelBuildConstants.PROVENANCE_FORMAT,
        **provenance_inputs,
        "kernel_sha256": sha256_file(config.output),
        "config_sha256": sha256_file(generated_config),
    }
    provenance_path.write_text(
        json.dumps(provenance, indent=2) + "\n",
        encoding="utf-8",
    )


def verify_kernel_determinism(config: KernelBuildConfig) -> None:
    """Compare the built kernel with a clean build and an incremental rebuild."""
    _require_linux("verify-kernel-determinism")
    expected = sha256_file(require_file(config.output, "reference kernel"))
    with tempfile.TemporaryDirectory(dir=config.output.parent) as temporary:
        root = Path(temporary)
        attempt = replace(config, work=root / "linux", output=root / config.output.name)
        for kind in ("clean build", "incremental rebuild"):
            if kind == "incremental rebuild":
                # Kbuild links this file, then objcopies it to vmlinux. Force
                # the link (and its build counter) without discarding objects.
                (attempt.work / "vmlinux.unstripped").unlink()
            build_kernel(attempt)
            actual = sha256_file(attempt.output)
            if actual != expected:
                raise ScriptError(
                    f"{config.output.name} {kind} SHA-256 {actual} "
                    f"does not match the reference kernel {expected}"
                )
    print(f">> {config.output.name} is reproducible: SHA-256 {expected}")


def _kernel_config_paths(architecture: str = "x86_64") -> tuple[Path, Path]:
    if architecture == "aarch64":
        return (
            BuildConstants.REPO_ROOT / KernelBuildConstants.ARM_INPUT_CONFIG,
            BuildConstants.REPO_ROOT / KernelBuildConstants.ARM_DERIVED_CONFIG,
        )
    if architecture != "x86_64":
        raise ScriptError(f"unsupported kernel architecture: {architecture}")
    return (
        BuildConstants.REPO_ROOT / KernelBuildConstants.INPUT_CONFIG,
        BuildConstants.REPO_ROOT / KernelBuildConstants.DERIVED_CONFIG,
    )


def _install_kernel_config(
    config_text: str, derived_text: str, *, check: bool, architecture: str = "x86_64"
) -> None:
    """Write the generated configuration and derived record into kernel/, or,
    with `check`, require the checked-in files to equal them."""
    paths = (
        _kernel_config_paths(architecture)
        if architecture != "x86_64"
        else _kernel_config_paths()
    )
    texts = (config_text, derived_text)
    if check:
        stale = [
            path.relative_to(BuildConstants.REPO_ROOT).as_posix()
            for path, text in zip(paths, texts, strict=True)
            if not path.is_file() or path.read_text(encoding="utf-8") != text
        ]
        if stale:
            raise ScriptError(
                "the feature inventory generates another "
                + " and ".join(stale)
                + "; regenerate with `nvx.py kernel-config`"
            )
        print(
            f">> {paths[0].relative_to(BuildConstants.REPO_ROOT).as_posix()} "
            "and its derived record match the inventory"
        )
        return
    for path, text in zip(paths, texts, strict=True):
        path.write_text(text, encoding="utf-8", newline="\n")
        print(f">> wrote {path.relative_to(BuildConstants.REPO_ROOT).as_posix()}")


def generate_kernel_config(config: KernelBuildConfig, *, check: bool = False) -> None:
    """Generate kernel/config-microvm and kernel/config-microvm.derived from
    the feature inventory with the pinned, patched source and this host's
    toolchain."""
    _require_linux("kernel-config --native")
    require_tool("make")
    source, _ = prepare_kernel_source(config)
    inputs = (
        source,
        config.work.with_name(KernelBuildConstants.INVENTORY_WORK_DIRECTORY_NAME),
    )
    generated = (
        generate(*inputs)
        if config.architecture == "x86_64"
        else generate(*inputs, architecture=config.architecture)
    )
    _install_kernel_config(
        generated.text,
        (
            generated.record.render()
            if config.architecture == "x86_64"
            else generated.record.render(architecture=config.architecture)
        ),
        check=check,
        **(architecture_kwargs(config.architecture)),
    )


def generate_docker_kernel_config(
    config: DockerBuildConfig, *, check: bool = False
) -> None:
    """Generate the configuration and its derived record in the Docker build's
    image, whose toolchain builds CI's kernels."""
    require_tool(
        "docker",
        "docker was not found on PATH; install Docker with the Linux engine first",
    )
    destination = (
        _docker_destination(config.artifact_destination)
        / KernelBuildConstants.CONFIG_ARTIFACTS_DIRECTORY_NAME
    )
    shutil.rmtree(destination, ignore_errors=True)
    print(f">> generating the kernel configuration into '{destination}'")
    run_checked(
        docker_build_command(
            DockerBuildConfig(artifact_destination=destination),
            DockerBuildConstants.KERNEL_CONFIG_TARGET,
        ),
        cwd=BuildConstants.REPO_ROOT,
    )
    texts = [
        require_file(
            destination / path.name, "generated kernel configuration"
        ).read_text(encoding="utf-8")
        for path in _kernel_config_paths()
    ]
    _install_kernel_config(texts[0], texts[1], check=check)


def docker_build_command(config: DockerBuildConfig, target: str) -> list[str | Path]:
    configured_destination = (
        config.linux_source_destination
        if target == DockerBuildConstants.LINUX_SOURCE_TARGET
        else config.artifact_destination
    )
    destination = _docker_destination(configured_destination)
    command: list[str | Path] = [
        "docker",
        "build",
        "-f",
        BuildConstants.REPO_ROOT / DockerBuildConstants.DOCKERFILE,
        "--target",
        target,
    ]
    if config.kernel_jobs is not None:
        command.extend(["--build-arg", f"NVX_KERNEL_JOBS={config.kernel_jobs}"])
    command.extend(
        [
            "--build-arg",
            f"AZURELINUX_IMAGE={AzureLinuxBuildConstants.IMAGE}",
            "--build-arg",
            f"AZURELINUX_VERSION={AzureLinuxBuildConstants.VERSION}",
            "--output",
            f"type={DockerBuildConstants.OUTPUT_TYPE},dest={destination}",
            BuildConstants.REPO_ROOT,
        ]
    )
    return command


def _docker_destination(destination: Path) -> Path:
    if not destination.is_absolute():
        destination = BuildConstants.REPO_ROOT / destination
    return destination.resolve()


def _require_docker_artifacts(destination: Path, expected: tuple[str, ...]) -> None:
    missing = [name for name in expected if not (destination / name).is_file()]
    if missing:
        raise ScriptError(f"Docker build did not produce: {', '.join(missing)}")


def build_docker_linux_source(config: DockerBuildConfig) -> Path:
    """Build and export the pinned Linux corresponding-source archive."""
    require_tool(
        "docker",
        "docker was not found on PATH; install Docker with the Linux engine first",
    )
    destination = _docker_destination(config.linux_source_destination)
    print(f">> building Linux corresponding source into '{destination}'")
    run_checked(
        docker_build_command(config, DockerBuildConstants.LINUX_SOURCE_TARGET),
        cwd=BuildConstants.REPO_ROOT,
    )
    archive = destination / KernelBuildConstants.SOURCE_ARCHIVE_NAME
    if not archive.is_file():
        raise ScriptError(f"Docker build did not produce {archive.name}")
    print(f">> built {archive} ({format_size(archive.stat().st_size)})")
    return archive


def build_docker_artifacts(
    config: DockerBuildConfig,
    guest: str = InitramfsBuildConstants.DEFAULT_GUEST,
) -> None:
    require_tool(
        "docker",
        "docker was not found on PATH; install Docker with the Linux engine first",
    )
    destination = _docker_destination(config.artifact_destination)
    if guest == "all":
        target = DockerBuildConstants.ALL_GUESTS_TARGET
        expected = DockerBuildConstants.ALL_GUEST_ARTIFACT_NAMES
        guest_label = "Alpine, Ubuntu, and Azure Linux"
    else:
        descriptor = guest_descriptor(guest)
        target = descriptor.docker_artifacts_target
        expected = (
            KernelBuildConstants.BINARY_NAME,
            KernelBuildConstants.CONFIG_NAME,
            KernelBuildConstants.PROVENANCE_NAME,
            descriptor.initramfs_name,
            descriptor.package_manifest_name,
        )
        if descriptor.name == "alpine":
            expected = (*expected, InitramfsBuildConstants.PROVENANCE_NAME)
        guest_label = descriptor.distribution
    print(
        f">> building Linux artifacts into '{destination}' "
        f"(kernel {KernelBuildConstants.VERSION}, {guest_label})"
    )
    run_checked(docker_build_command(config, target), cwd=BuildConstants.REPO_ROOT)
    _require_docker_outputs(destination, expected)


def build_docker_debug_kernel(config: DockerBuildConfig) -> None:
    """Build the CI debug kernel variant through the Docker pipeline."""
    require_tool(
        "docker",
        "docker was not found on PATH; install Docker with the Linux engine first",
    )
    destination = _docker_destination(config.artifact_destination)
    print(
        f">> building the debug Linux kernel into '{destination}' "
        f"(kernel {KernelBuildConstants.VERSION}, "
        f"{KernelBuildConstants.DEBUG_CONFIG_FRAGMENT.as_posix()})"
    )
    run_checked(
        docker_build_command(config, DockerBuildConstants.DEBUG_KERNEL_TARGET),
        cwd=BuildConstants.REPO_ROOT,
    )
    _require_docker_outputs(
        destination, DockerBuildConstants.DEBUG_KERNEL_ARTIFACT_NAMES
    )


def _require_docker_outputs(destination: Path, expected: tuple[str, ...]) -> None:
    _require_docker_artifacts(destination, expected)
    print(">> done:")
    for name in expected:
        path = destination / name
        print(f"  {path} ({format_size(path.stat().st_size)})")


def build_docker_initramfs(config: DockerBuildConfig, guest: str) -> None:
    descriptor = guest_descriptor(guest)
    if descriptor.native_build_supported:
        raise ScriptError(
            f"{descriptor.distribution} initramfs builds do not require Docker"
        )
    target = descriptor.docker_initramfs_artifacts_target
    if target is None:
        raise ScriptError(f"missing Docker initramfs target for {descriptor.name}")
    expected = (descriptor.initramfs_name, descriptor.package_manifest_name)
    require_tool(
        "docker",
        "docker was not found on PATH; install Docker with the Linux engine first",
    )
    destination = _docker_destination(config.artifact_destination)
    print(f">> building {descriptor.distribution} initramfs into '{destination}'")
    run_checked(docker_build_command(config, target), cwd=BuildConstants.REPO_ROOT)
    _require_docker_artifacts(destination, expected)
