# Linux setup

Linux supports KVM and MSHV. Start with the [shared prerequisites](setup.md#prerequisites),
then follow the instructions for the backend your host provides.

## Initialize

Clone with the OpenVMM submodule and verify the checkout:

```bash
git clone --recurse-submodules https://github.com/microsoft/nvx.git nvx
cd nvx
python3 scripts/nvx.py verify
```

If you already cloned without submodules, run these from the checkout instead:

```bash
python3 scripts/nvx.py init
python3 scripts/nvx.py verify
```

## Automated setup

The [Linux bootstrap](../scripts/setup/README.md#linux-development-hosts)
installs build tools and configures group access to the backend device. From
the checkout, run the following for KVM, or replace `kvm` with `mshv`:

```bash
sh scripts/setup/setup-linux.sh --backend kvm
```

If group membership changes, reconnect and rerun the script. The bootstrap
guide also covers checking an existing host without changing it and producing
a checksummed guest artifact bundle for a Windows checkout at the same revision.
For a GitHub Actions host, use [runner mode](../scripts/setup/README.md#github-actions-runners)
(`--runner-only`); it reads the registration token from standard input.

## Native build prerequisites

For a manual native build on Debian or Ubuntu, install:

```bash
sudo apt-get update
sudo apt-get install -y \
  bc binutils bison build-essential ca-certificates cpio curl e2fsprogs \
  erofs-utils flex gzip libelf-dev libssl-dev python3 rsync tar xz-utils zstd
```

Native guest builds use the pinned Rust release and its musl standard-library
target:

```bash
toolchain=$(sed -n 's/^channel = "\([^"]*\)".*/\1/p' rust-toolchain.toml)
rustup toolchain install "$toolchain" --profile minimal
rustup target add --toolchain "$toolchain" x86_64-unknown-linux-musl
```

Both modes of the Linux bootstrap and Copilot setup install the target
automatically. `build-essential` supplies the kernel build tools and Rust's
linker driver; no separate guest libc compiler is required.

## KVM

Enable Intel VT-x or AMD-V in the host firmware. Linux normally loads the
matching KVM module at boot and exposes `/dev/kvm`. For manual setup, add your
user to the `kvm` group:

```bash
sudo usermod -aG kvm "$USER"
```

Log out and back in after changing groups, then verify access:

```bash
test -r /dev/kvm && test -w /dev/kvm
```

## MSHV

The host must be a Microsoft Hypervisor root partition running an MSHV-enabled
Linux kernel that exposes `/dev/mshv`. If the root driver is a module, load it:

```bash
sudo modprobe mshv_root
```

The [Linux bootstrap](#automated-setup) configures persistent group access.
For a manual check, if your user lacks access and `setfacl` is available,
grant access to just your user on the current device node:

```bash
sudo setfacl -m "u:$(id -un):rw" /dev/mshv
```

Verify read/write access as your normal user:

```bash
test -r /dev/mshv && test -w /dev/mshv
```

RPM-based MSHV hosts also need the native tools to build the cargo-nextest
release that the [tool manifest](../scripts/setup/tool-versions.conf) pins:

```bash
sudo tdnf install -y \
  gcc glibc-devel kernel-headers binutils make \
  pkgconf pkgconf-pkg-config openssl-devel libarchive
cargo install --locked cargo-nextest --version \
  "$(sed -n 's/^cargo_nextest\.version=//p' scripts/setup/tool-versions.conf)"
```

Before comparing performance with CI, check the kernel and hypervisor against
the [expected benchmark host](benchmarks.md#expected-benchmark-hosts).

## Next steps

[Run a microVM](run.md), [set up a remote agent host](setup-remote.md), or
[install the contributor tools](contribute.md#local-quality-checks).
