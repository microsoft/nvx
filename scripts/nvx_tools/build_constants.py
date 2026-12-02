"""Fixed build inputs and defaults shared by NVX tooling."""

from __future__ import annotations

import re
from pathlib import Path
from typing import Final

from .kernel_features import KERNEL_CONFIG_CHECKS, KERNEL_FEATURES


def _kernel_check(name: str) -> tuple[str, ...]:
    """The settings and expectations of the inventory features that a kernel
    configuration check requires, in inventory order and without repeats."""
    members = KERNEL_CONFIG_CHECKS[name]
    assignments: list[str] = []
    for feature in KERNEL_FEATURES:
        if feature.name in members:
            for assignment in (*feature.settings, *feature.expects):
                if assignment not in assignments:
                    assignments.append(assignment)
    return tuple(assignments)


class BuildConstants:
    REPO_ROOT: Final = Path(__file__).resolve().parents[2]
    BUILD_DIRECTORY_NAME: Final = "build"
    SOURCE_RELATIVE_DIRECTORY: Final = Path(BUILD_DIRECTORY_NAME) / "sources"
    BUILD_DIR: Final = REPO_ROOT / BUILD_DIRECTORY_NAME
    SOURCE_DIR: Final = REPO_ROOT / SOURCE_RELATIVE_DIRECTORY
    COMMON_GUEST_DIRECTORY: Final = Path("guest") / "common"
    CACHE_DIRECTORY_NAME: Final = ".cache"
    CACHE_ENVIRONMENT_VARIABLE: Final = "NVX_CACHE_DIR"
    DOWNLOAD_DIRECTORY_NAME: Final = "downloads"
    PACKAGE_MANIFEST_SUFFIX: Final = ".packages.json"
    DISTRO_MANIFEST_SUFFIX: Final = ".manifest.json"
    DISTRO_NAME_TEMPLATE: Final = "{guest}-distro.erofs"


class KernelBuildConstants:
    VERSION: Final = "7.3.7"
    URL: Final = "https://cdn.kernel.org/pub/linux/kernel/v7.x/linux-7.3.7.tar.xz"
    SHA256: Final = "c4cbb90c12f90d59e49320b9ab0b5e7b7de0c15dd56ede5bc0c81ba16b30e59d"
    BUILD_METADATA: Final[dict[str, str]] = {
        "KBUILD_BUILD_TIMESTAMP": "Thu Jan  1 00:00:00 UTC 1970",
        "KBUILD_BUILD_USER": "root",
        "KBUILD_BUILD_HOST": "buildkitsandbox",
        "KBUILD_BUILD_VERSION": "1",
    }
    WORK_DIRECTORY_NAME: Final = "linux"
    SOURCE_DIRECTORY_NAME: Final = "linux"
    SOURCE_NAME: Final = f"linux-{VERSION}"
    UPSTREAM_ARCHIVE_NAME: Final = f"{SOURCE_NAME}.tar.xz"
    SOURCE_ARCHIVE_ROOT: Final = f"nvx-linux-source-{VERSION}"
    SOURCE_ARCHIVE_NAME: Final = f"{SOURCE_ARCHIVE_ROOT}.tar.gz"
    SOURCE_STAMP_NAME: Final = f"{SOURCE_NAME}.nvx-source.json"
    BUILD_STAMP_NAME: Final = ".nvx-build.json"
    BUILD_CONFIG_NAME: Final = ".config"
    INPUT_CONFIG: Final = Path("kernel") / "config-microvm"
    # The record of every symbol that INPUT_CONFIG sets beyond the feature
    # inventory, with the Kconfig rule that sets it.
    DERIVED_CONFIG: Final = Path("kernel") / "config-microvm.derived"
    ARM_INPUT_CONFIG: Final = Path("kernel") / "config-microvm-arm64"
    ARM_DERIVED_CONFIG: Final = Path("kernel") / "config-microvm-arm64.derived"
    DEBUG_CONFIG_FRAGMENT: Final = Path("kernel") / "config-microvm-debug"
    PATCH_DIRECTORY: Final = Path("kernel") / "patches"
    ARM_PATCHES: Final = (
        PATCH_DIRECTORY / "arm64" / "0001-nvx-platform-mmio.patch",
        PATCH_DIRECTORY / "arm64" / "0002-nvx-shared-status-of.patch",
    )
    # The build directory in which the kernel build and `kernel-config`
    # generate the configuration from the inventory, beside WORK_DIRECTORY_NAME.
    INVENTORY_WORK_DIRECTORY_NAME: Final = "linux-inventory"
    CONFIG_ARTIFACTS_DIRECTORY_NAME: Final = "kernel-config"
    BINARY_NAME: Final = "vmlinux"
    CONFIG_NAME: Final = f"{BINARY_NAME}.config"
    PROVENANCE_NAME: Final = "vmlinux.provenance.json"
    PROVENANCE_FORMAT: Final = 1
    DEBUG_WORK_DIRECTORY_NAME: Final = "linux-debug"
    DEBUG_BINARY_NAME: Final = "vmlinux-debug"
    DEBUG_CONFIG_NAME: Final = f"{DEBUG_BINARY_NAME}.config"
    DEBUG_PROVENANCE_NAME: Final = f"{DEBUG_BINARY_NAME}.provenance.json"
    # The groups of settings that build-kernel, packaging, and `nvx.py verify`
    # require, each the settings and expectations of the features of the
    # inventory (kernel_features.py) that KERNEL_CONFIG_CHECKS names, where
    # each feature's rationale says why NVX needs it.
    REQUIRED_VIRTIO_CONSOLE_CONFIG: Final = _kernel_check("virtio-console")
    REQUIRED_SHARED_STATUS_CONFIG: Final = _kernel_check("shared-status")
    REQUIRED_DIRECT_BOOT_CONFIG: Final = _kernel_check("direct-boot")
    REQUIRED_SANDBOX_CONFIG: Final = _kernel_check("sandbox")
    REQUIRED_NETWORK_CONFIG: Final = _kernel_check("network")
    REQUIRED_TIME_ABI_CONFIG: Final = _kernel_check("time-abi")
    REQUIRED_HARDENING_CONFIG: Final = _kernel_check("hardening")
    DEBUG_WATCHDOG_CONFIG: Final = (
        "CONFIG_SOFTLOCKUP_DETECTOR=y",
        "CONFIG_DETECT_HUNG_TASK=y",
    )
    REQUIRED_DEBUG_CONFIG: Final = (
        "CONFIG_DEBUG_KERNEL=y",
        *DEBUG_WATCHDOG_CONFIG,
        "CONFIG_RCU_CPU_STALL_CPUTIME=y",
    )


class OpenVMMBuildConstants:
    DIRECTORY: Final = BuildConstants.REPO_ROOT / "openvmm"
    PACKAGE_NAME: Final = "openvmm"
    BINARY_NAME: Final = "openvmm"
    WINDOWS_BINARY_NAME: Final = f"{BINARY_NAME}.exe"
    TARGET_DIRECTORY_NAME: Final = "target"
    BUILD_PROFILE: Final = "release"
    MUSL_SYSROOT: Final = Path(".packages") / "extracted" / "x86_64-sysroot"
    RUST_TOOLCHAIN: Final = "1.97.1"
    GNU_RUST_TARGET: Final = "x86_64-unknown-linux-gnu"
    MUSL_RUST_TARGET: Final = "x86_64-unknown-linux-musl"
    WINDOWS_RUST_TARGET: Final = "x86_64-pc-windows-msvc"
    GUEST_RUST_TARGET: Final = "x86_64-unknown-none"
    UEFI_RUST_TARGET: Final = "x86_64-unknown-uefi"
    BUILD_TARGETS: Final[dict[str, str]] = {
        "linux-gnu": GNU_RUST_TARGET,
        "linux-musl": MUSL_RUST_TARGET,
        "windows-msvc": WINDOWS_RUST_TARGET,
    }
    TEST_RUST_TARGETS: Final[dict[str, tuple[str, ...]]] = {
        "kvm": (GUEST_RUST_TARGET, UEFI_RUST_TARGET, MUSL_RUST_TARGET),
        "mshv": (GUEST_RUST_TARGET, UEFI_RUST_TARGET, MUSL_RUST_TARGET),
        "whp": (GUEST_RUST_TARGET, UEFI_RUST_TARGET),
    }
    RUSTUP_DIRECTORY_NAME: Final = "openvmm-rustup"
    CACHE_DIRECTORY_NAME: Final = "openvmm-cache"
    PROVENANCE_NAME: Final = "openvmm.provenance.json"
    PROVENANCE_FORMAT: Final = 1
    MICROVM_ABI_VERSION: Final = 1
    # The microVM ABI version under which benchmarks record their history.
    # OpenVMM's v4 microVM restarted its ABI version at 1 without changing the
    # machine that the benchmarks measure, so its results continue the series
    # of ABI 3, and version 1 keeps naming the legacy unsuffixed history.
    MICROVM_PERFORMANCE_ABI_VERSION: Final = 3
    CONTROL_SESSION_PROTOCOL_VERSION: Final = 1
    CONTROL_CONTRACT_REVISION: Final = "nvx-microvm-v2-control-v2"


class GuestRustBuildConstants:
    """Pinned inputs and outputs of the Rust guest-binary build."""

    DIRECTORY: Final = BuildConstants.REPO_ROOT / "nvx"
    # The inputs of every guest executable, relative to a checkout's root: these
    # files, and every file under SOURCE_DIRECTORIES that SOURCE_PATTERN matches.
    SOURCE_FILES: Final = (
        Path("nvx") / "Cargo.toml",
        Path("nvx") / "Cargo.lock",
        Path("rust-toolchain.toml"),
        Path("scripts") / "nvx_tools" / "build_constants.py",
        Path("scripts") / "nvx_tools" / "guest_binaries.py",
    )
    SOURCE_DIRECTORY: Final = Path("nvx") / "src"
    # The Cargo configuration that a build in the crate reads, and the sources.
    SOURCE_DIRECTORIES: Final = (Path("nvx") / ".cargo", SOURCE_DIRECTORY)
    TOOLCHAIN_FILE: Final = BuildConstants.REPO_ROOT / "rust-toolchain.toml"
    TOOLCHAIN: Final = OpenVMMBuildConstants.RUST_TOOLCHAIN
    TARGET: Final = OpenVMMBuildConstants.MUSL_RUST_TARGET
    ARM_TARGET: Final = "aarch64-unknown-linux-musl"
    PROFILE: Final = "guest"
    FEATURE: Final = "guest"
    BINARIES_VARIABLE: Final = "NVX_GUEST_BINARIES"
    SOURCE_DIGEST_FORMAT: Final = 2
    SOURCE_DIGEST_DOMAIN: Final = "nvx-rust-guest-binaries"
    BUILD_MANIFEST_NAME: Final = "manifest.json"
    BUILD_MANIFEST_FORMAT: Final = 1
    BUILD_MANIFEST_DOMAIN: Final = "nvx-rust-guest-binary-build"
    OUTPUT_DIRECTORY_NAME: Final = "guest-binaries"
    SOURCE_PATHS: Final = ("nvx", "rust-toolchain.toml")
    BINARIES: Final = (
        "nvx-console-pending",
        "nvx-mmio-write",
        "nvx-reseed",
        "nvx-exit",
        "nvx-device-io",
        "nvx-managed-agent",
        "nvx-ingress",
        "nvx-time",
        "nvx-time-probe",
        "nvx-init",
    )
    ARM_BINARIES: Final = (
        "nvx-console-pending",
        "nvx-reseed",
        "nvx-exit",
        "nvx-device-io",
        "nvx-managed-agent",
        "nvx-ingress",
        "nvx-time",
        "nvx-time-probe",
        "nvx-init",
    )
    # Executables that earlier builds produced. A build removes them from the output
    # of an earlier build whose manifest records them.
    RETIRED_BINARIES: Final = ("nvx-port-io",)
    # Executables that earlier builds lacked. A build adds them to the output of an
    # earlier build whose manifest does not record them.
    ADDED_BINARIES: Final = (
        "nvx-managed-agent",
        "nvx-ingress",
        "nvx-time",
        "nvx-time-probe",
        "nvx-init",
    )
    ARM_ADDED_BINARIES: Final = ("nvx-time-probe",)
    # Matches the path, relative to a checkout's root, of every input of the guest
    # executables: SOURCE_FILES, the Cargo configuration, and every source file
    # but the host side, that is, the `host` and `testing` modules and the
    # binaries other than BINARIES, and the test modules, the `tests.rs` files and
    # the files of the `tests` directories. A guest build fails when Cargo's
    # dep-info lists a file outside the set that it selects.
    SOURCE_PATTERN: Final = re.compile(
        "|".join(re.escape(path.as_posix()) for path in SOURCE_FILES)
        + r"|nvx/\.cargo/.+"
        + r"|nvx/src/bin/(?:"
        + "|".join(re.escape(binary) for binary in BINARIES)
        + r")\.rs"
        + r"|nvx/src/(?!bin/|(?:host|testing)(?:/|\.rs$))"
        + r"(?!(?:[^/]+/)*tests(?:/|\.rs$)).+"
    )


class AlpineBuildConstants:
    GUEST_NAME: Final = "alpine"
    GUEST_SOURCE_DIRECTORIES: Final = (BuildConstants.COMMON_GUEST_DIRECTORY,)
    DISTRIBUTION: Final = "Alpine Linux"
    VERSION: Final = "3.24.1"
    BRANCH: Final = "v3.24"
    ARCHITECTURE: Final = "x86_64"
    MINIROOTFS_NAME: Final = f"alpine-minirootfs-{VERSION}-{ARCHITECTURE}.tar.gz"
    MINIROOTFS_URL: Final = (
        f"https://dl-cdn.alpinelinux.org/alpine/{BRANCH}/releases/"
        f"{ARCHITECTURE}/{MINIROOTFS_NAME}"
    )
    MINIROOTFS_SHA256: Final = (
        "41f73e3cf5fa919b8aa5ca6b30dc48f0da2720776d7423e2a7748211456fe081"
    )
    ARM_MINIROOTFS_NAME: Final = f"alpine-minirootfs-{VERSION}-aarch64.tar.gz"
    ARM_MINIROOTFS_URL: Final = (
        f"https://dl-cdn.alpinelinux.org/alpine/{BRANCH}/releases/"
        f"aarch64/{ARM_MINIROOTFS_NAME}"
    )
    ARM_MINIROOTFS_SHA256: Final = (
        "f55a90f69052c5bd6f92cb09a8f47065970830b194c917a006fb94028e721259"
    )
    INITRAMFS_NAME: Final = "initramfs.cpio.gz"
    PACKAGE_MANIFEST_NAME: Final = (
        f"{INITRAMFS_NAME}{BuildConstants.PACKAGE_MANIFEST_SUFFIX}"
    )
    PACKAGE_MANIFEST_FORMAT: Final = "apk-v1"
    PACKAGE_MANIFEST_VERSION: Final = 1
    SOURCE_MANIFEST_FORMAT: Final = 2
    PACKAGES: Final = (
        "blkid",
        "busybox-extras",
        "e2fsprogs",
        "util-linux",
        "util-linux-misc",
    )
    APORTS_URL: Final = "https://gitlab.alpinelinux.org/alpine/aports.git"
    APORTS_CACHE_DIRECTORY_NAME: Final = "aports"
    PACKAGE_INDEX_URL: Final = "https://pkgs.alpinelinux.org/packages"
    REPOSITORIES: Final = ("main", "community", "testing")
    SOURCE_OUTPUT_ENTRIES: Final = frozenset(
        ("manifest.json", "recipes", "upstream", "SHA256SUMS")
    )


class UbuntuBuildConstants:
    GUEST_NAME: Final = "ubuntu"
    GUEST_DIRECTORY: Final = Path("guest") / GUEST_NAME
    GUEST_SOURCE_DIRECTORIES: Final = (
        BuildConstants.COMMON_GUEST_DIRECTORY,
        GUEST_DIRECTORY,
    )
    DISTRIBUTION: Final = "Ubuntu Base"
    VERSION: Final = "26.04.1"
    CODENAME: Final = "resolute"
    ARCHITECTURE: Final = "amd64"
    BASE_URL: Final = (
        "https://cdimage.ubuntu.com/ubuntu-base/releases/26.04/release/"
        "ubuntu-base-26.04.1-base-amd64.tar.gz"
    )
    BASE_SHA256: Final = (
        "a496a960472ce474a59590b8987d3a1135d3cbef1991f3b1abe8cacfea8bf85a"
    )
    ARM_BASE_SHA256: Final = (
        "5a1906794ced63a71a8119c3f211ef5f0bbe0a243001b4bbd41fdf80c5b219fd"
    )
    ARM_PACKAGE_LOCK: Final = (
        BuildConstants.REPO_ROOT / "ubuntu" / "packages-arm64.lock.json"
    )
    BASE_ARCHIVE_NAME: Final = f"ubuntu-base-{VERSION}-base-{ARCHITECTURE}.tar.gz"
    PACKAGE_LOCK_RELATIVE_PATH: Final = Path("ubuntu") / "packages.lock.json"
    PACKAGE_LOCK: Final = BuildConstants.REPO_ROOT / PACKAGE_LOCK_RELATIVE_PATH
    PACKAGE_LOCK_FORMAT: Final = 1
    INITRAMFS_NAME: Final = "initramfs-ubuntu.cpio.gz"
    PACKAGE_MANIFEST_NAME: Final = (
        f"{INITRAMFS_NAME}{BuildConstants.PACKAGE_MANIFEST_SUFFIX}"
    )
    PACKAGE_MANIFEST_FORMAT: Final = "ubuntu-v1"
    PACKAGE_MANIFEST_VERSION: Final = 1
    DISTRO_NAME: Final = BuildConstants.DISTRO_NAME_TEMPLATE.format(guest=GUEST_NAME)
    DISTRO_MANIFEST_NAME: Final = (
        f"{DISTRO_NAME}{BuildConstants.DISTRO_MANIFEST_SUFFIX}"
    )
    EROFS_FORMAT: Final = 1
    EROFS_COMPRESSION: Final = "lz4hc"
    EROFS_TIMESTAMP: Final = 0
    # The sandbox scratch template: an empty ext4 file system, of which the
    # sandbox scenarios boot a copy as their scratch. Every parameter that
    # shapes its bytes is given to mkfs.ext4, rather than taken from
    # mke2fs.conf and the defaults that distributions patch, and
    # E2FSPROGS_FAKE_TIME and the hash seed replace its clock and its random
    # seed, so e2fsprogs 1.46.5 and 1.47.0 of Debian 12, Ubuntu 22.04 and
    # 24.04, and Azure Linux 3 format the bytes of SCRATCH_TEMPLATE_SHA256.
    SCRATCH_TEMPLATE_NAME: Final = "ubuntu-smoke-scratch.ext4"
    SCRATCH_TEMPLATE_SIZE: Final = 64 * 1024 * 1024
    SCRATCH_TEMPLATE_UUID: Final = "4f3c8bf7-1959-47b4-8811-62b17bbddaf4"
    SCRATCH_TEMPLATE_BLOCK_SIZE: Final = 4096
    SCRATCH_TEMPLATE_INODE_SIZE: Final = 256
    SCRATCH_TEMPLATE_INODES: Final = 16384
    SCRATCH_TEMPLATE_RESERVED_PERCENT: Final = 0
    SCRATCH_TEMPLATE_FEATURES: Final = (
        "has_journal",
        "ext_attr",
        "resize_inode",
        "dir_index",
        "filetype",
        "extent",
        "64bit",
        "flex_bg",
        "sparse_super",
        "large_file",
        "huge_file",
        "dir_nlink",
        "extra_isize",
        "metadata_csum",
    )
    # mke2fs writes this time, in seconds since the epoch, for its clock; it
    # ignores 0.
    SCRATCH_TEMPLATE_TIMESTAMP: Final = 1
    SCRATCH_TEMPLATE_SHA256: Final = (
        "1d0d8c8994eb023d34e03d1cc6f591b223dfd576c8b8c0e07ccb8b2293f05f5f"
    )
    SOURCE_MANIFEST_FORMAT: Final = 1
    SOURCE_CACHE_DIRECTORY_NAME: Final = "ubuntu-source-indexes"
    PACKAGE_CACHE_DIRECTORY_NAME: Final = "ubuntu-packages"
    EROFS_DIGEST_DOMAIN: Final = "nvx-ubuntu-erofs"
    ARCHIVE_KEYRING_URL: Final = (
        "https://archive.ubuntu.com/ubuntu/project/ubuntu-archive-keyring.gpg"
    )
    ARCHIVE_KEYRING_SHA256: Final = (
        "80a36b0a6de2f69f49d2df75ef473ccde121e9e190b9ea01d20a4f63778d5c31"
    )
    SNAPSHOT_ARCHIVE_URL: Final = "https://snapshot.ubuntu.com/ubuntu"
    SOURCE_INDEXES: Final = (
        ("https://archive.ubuntu.com/ubuntu", f"{CODENAME}-updates", "main"),
        ("https://archive.ubuntu.com/ubuntu", f"{CODENAME}-updates", "universe"),
        ("https://security.ubuntu.com/ubuntu", f"{CODENAME}-security", "main"),
        ("https://security.ubuntu.com/ubuntu", f"{CODENAME}-security", "universe"),
        ("https://archive.ubuntu.com/ubuntu", CODENAME, "main"),
        ("https://archive.ubuntu.com/ubuntu", CODENAME, "universe"),
    )
    POCKET_SUITES: Final[dict[str, str]] = {
        "Release": CODENAME,
        "Updates": f"{CODENAME}-updates",
        "Security": f"{CODENAME}-security",
        "Backports": f"{CODENAME}-backports",
        "Proposed": f"{CODENAME}-proposed",
    }
    COMPONENTS: Final = frozenset(("main", "restricted", "universe", "multiverse"))
    LAUNCHPAD_ARCHIVE_API: Final = (
        "https://api.launchpad.net/1.0/ubuntu/+archive/primary"
    )
    LAUNCHPAD_SERIES_API: Final = f"https://api.launchpad.net/1.0/ubuntu/{CODENAME}"
    SOURCE_OUTPUT_ENTRIES: Final = frozenset(
        ("manifest.json", "metadata", "packages", "SHA256SUMS")
    )
    # The maintainer actions that the build has reviewed, by package. It runs
    # none of them, and it refuses a package whose actions differ. Besides the
    # lock's packages, the list covers Ubuntu's python3 and the packages that
    # it adds to Ubuntu Base. On a new installation, their scripts
    # byte-compile Python modules, which precompile_python does for the
    # standard library; record dpkg diversions, an installation marker,
    # py3compile's /etc/python3/debian_config, and empty /usr/local
    # directories for locally installed modules; create /etc/inputrc and
    # /etc/localtime, without which readline and the C library keep their
    # defaults, UTC for the time zone; and create /etc/hosts and /etc/networks
    # if they are missing, which they are not in Ubuntu Base. The rest do
    # nothing on a new installation, and the triggers run ldconfig.
    KNOWN_PACKAGE_CONTROL_ACTIONS: Final[dict[str, frozenset[str]]] = {
        "iputils-ping": frozenset({"postinst"}),
        "libcap2": frozenset({"triggers"}),
        "libexpat1": frozenset({"triggers"}),
        "libffi8": frozenset({"triggers"}),
        "libidn2-0": frozenset({"triggers"}),
        "libpython3.14-minimal": frozenset({"postinst", "postrm", "prerm"}),
        "libpython3.14-stdlib": frozenset({"prerm"}),
        "libreadline8t64": frozenset({"postrm", "preinst", "triggers"}),
        "libsqlite3-0": frozenset({"triggers"}),
        "libunistring5": frozenset({"triggers"}),
        "netbase": frozenset({"postinst", "postrm"}),
        "netcat-openbsd": frozenset({"postinst", "prerm"}),
        "python3": frozenset({"postinst", "postrm", "preinst", "prerm"}),
        "python3-minimal": frozenset({"postinst", "prerm"}),
        "python3.14": frozenset({"postinst", "prerm"}),
        "python3.14-minimal": frozenset({"postinst", "postrm", "preinst", "prerm"}),
        "readline-common": frozenset({"postinst", "postrm"}),
        "tzdata": frozenset({"postinst", "postrm"}),
    }


class AzureLinuxBuildConstants:
    GUEST_NAME: Final = "azurelinux"
    GUEST_SOURCE_DIRECTORIES: Final = (BuildConstants.COMMON_GUEST_DIRECTORY,)
    DISTRIBUTION: Final = "Azure Linux"
    VERSION: Final = "3.0"
    ARCHITECTURE: Final = "x86_64"
    IMAGE: Final = (
        "mcr.microsoft.com/azurelinux/base/core@"
        "sha256:c877612270d1ee2d6ab2bc1f64bfe38ab697ac50be325154ee5129fce89c17e4"
    )
    REPOSITORY_URL: Final = (
        f"https://packages.microsoft.com/azurelinux/{VERSION}/prod/base/{ARCHITECTURE}"
    )
    PACKAGE_LOCK_RELATIVE_PATH: Final = Path(GUEST_NAME) / "packages.lock.json"
    PACKAGE_LOCK_FORMAT: Final = 1
    INITRAMFS_NAME: Final = "initramfs-azurelinux.cpio.gz"
    PACKAGE_MANIFEST_NAME: Final = (
        f"{INITRAMFS_NAME}{BuildConstants.PACKAGE_MANIFEST_SUFFIX}"
    )
    PACKAGE_MANIFEST_FORMAT: Final = "azurelinux-v1"
    PACKAGE_MANIFEST_VERSION: Final = 1
    INPUT_DIGEST_DOMAIN: Final = "nvx-azurelinux-initramfs-inputs"
    INPUT_DIGEST_FORMAT: Final = 1


class InitramfsBuildConstants:
    DEFAULT_GUEST: Final = AlpineBuildConstants.GUEST_NAME
    WORK_DIRECTORY_TEMPLATE: Final = "initramfs-{guest}-work"
    DISTRO_WORK_DIRECTORY_TEMPLATE: Final = "{guest}-distro-work"
    DETERMINISM_DIRECTORY_NAME: Final = "guest-determinism"
    DETERMINISM_INITRAMFS_WORK_DIRECTORY_NAME: Final = "initramfs-work"
    DETERMINISM_DISTRO_WORK_DIRECTORY_NAME: Final = "distro-work"
    ROOT_DIRECTORY_NAME: Final = "root"
    PROVENANCE_NAME: Final = "initramfs.provenance.json"
    PROVENANCE_FORMAT: Final = 1
    TIMESTAMP: Final = 0
    CPIO_FORMAT: Final = "newc"
    GZIP_COMPRESSION_LEVEL: Final = 9


class DockerBuildConstants:
    DOCKERFILE: Final = Path("docker") / "Dockerfile"
    RUST_BUILDER_IMAGE: Final = (
        f"rust:{GuestRustBuildConstants.TOOLCHAIN}-slim-bookworm@"
        "sha256:2775a09d208ff0d7c1f50490c45b62db929e87ba1dcbc3f2132ac71a704bcdd3"
    )
    ALPINE_TARGET: Final = "artifacts"
    UBUNTU_TARGET: Final = "ubuntu-guest-artifacts"
    AZURELINUX_TARGET: Final = "azurelinux-guest-artifacts"
    AZURELINUX_INITRAMFS_TARGET: Final = "azurelinux-initramfs-artifacts"
    ALL_GUESTS_TARGET: Final = "all-guest-artifacts"
    DEBUG_KERNEL_TARGET: Final = "kernel-debug-artifacts"
    KERNEL_CONFIG_TARGET: Final = "kernel-config-artifacts"
    LINUX_SOURCE_TARGET: Final = "linux-source-artifacts"
    OUTPUT_TYPE: Final = "local"
    DEBUG_KERNEL_ARTIFACT_NAMES: Final = (
        KernelBuildConstants.DEBUG_BINARY_NAME,
        KernelBuildConstants.DEBUG_CONFIG_NAME,
        KernelBuildConstants.DEBUG_PROVENANCE_NAME,
    )
    ALL_GUEST_ARTIFACT_NAMES: Final = (
        KernelBuildConstants.BINARY_NAME,
        KernelBuildConstants.CONFIG_NAME,
        KernelBuildConstants.PROVENANCE_NAME,
        AlpineBuildConstants.INITRAMFS_NAME,
        AlpineBuildConstants.PACKAGE_MANIFEST_NAME,
        InitramfsBuildConstants.PROVENANCE_NAME,
        UbuntuBuildConstants.INITRAMFS_NAME,
        UbuntuBuildConstants.PACKAGE_MANIFEST_NAME,
        UbuntuBuildConstants.DISTRO_NAME,
        UbuntuBuildConstants.DISTRO_MANIFEST_NAME,
        UbuntuBuildConstants.SCRATCH_TEMPLATE_NAME,
        AzureLinuxBuildConstants.INITRAMFS_NAME,
        AzureLinuxBuildConstants.PACKAGE_MANIFEST_NAME,
    )


class ZstdBuildConstants:
    VERSION: Final = "1.5.7"
    DIRECTORY_NAME: Final = f"zstd-v{VERSION}-win64"
    ARCHIVE_NAME: Final = f"{DIRECTORY_NAME}.zip"
    URL: Final = (
        f"https://github.com/facebook/zstd/releases/download/v{VERSION}/{ARCHIVE_NAME}"
    )
    SHA256: Final = "acb4e8111511749dc7a3ebedca9b04190e37a17afeb73f55d4425dbf0b90fad9"


class ReleaseBuildConstants:
    DIRECTORY_NAME: Final = "dist"
    SOURCE_MANIFEST_FORMAT: Final = 1
    PROJECT_SOURCE_PATHS: Final = (
        ".github/agents/nvx-adversary.md",
        "guest",
        "nvx",
        "ubuntu",
        "azurelinux",
        "data/linux-kvm-virtual-machine.csv",
        "data/linux-mshv-virtual-machine.csv",
        "data/windows-whp-virtual-machine.csv",
        "docker",
        "kernel",
        "scripts",
        ".dockerignore",
        ".gitattributes",
        ".gitmodules",
        ".gitignore",
        "LICENSE",
        "README.md",
        "SOURCE-MANIFEST.json",
        "THIRD_PARTY_NOTICES.md",
        "VERSION",
        "pyproject.toml",
        "requirements-dev.txt",
        "rust-toolchain.toml",
    )
    PROJECT_SOURCE_EXCLUDES: Final = (Path("nvx") / "target",)
    GUEST_ARTIFACT_NAMES: Final = (
        KernelBuildConstants.BINARY_NAME,
        KernelBuildConstants.CONFIG_NAME,
        AlpineBuildConstants.INITRAMFS_NAME,
        AlpineBuildConstants.PACKAGE_MANIFEST_NAME,
        UbuntuBuildConstants.INITRAMFS_NAME,
        UbuntuBuildConstants.PACKAGE_MANIFEST_NAME,
        UbuntuBuildConstants.DISTRO_NAME,
        UbuntuBuildConstants.DISTRO_MANIFEST_NAME,
        UbuntuBuildConstants.SCRATCH_TEMPLATE_NAME,
        AzureLinuxBuildConstants.INITRAMFS_NAME,
        AzureLinuxBuildConstants.PACKAGE_MANIFEST_NAME,
    )
    AZURELINUX_ARTIFACT_NAMES: Final = (
        AzureLinuxBuildConstants.INITRAMFS_NAME,
        AzureLinuxBuildConstants.PACKAGE_MANIFEST_NAME,
    )
    TAR_TIMESTAMP: Final = 0
    ZIP_TIMESTAMP: Final = (1980, 1, 1, 0, 0, 0)
    ZIP_COMPRESSION_LEVEL: Final = 9
