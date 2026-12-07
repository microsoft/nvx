# Setup

Choose the guide for the machine that will run NVX:

| Host | Setup guide |
| --- | --- |
| Linux | [Linux setup](setup-linux.md) for [KVM](setup-linux.md#kvm) or [MSHV](setup-linux.md#mshv) |
| Windows | [Windows setup](setup-windows.md) for [WHP](setup-windows.md#whp) |

## Prerequisites

Both platforms require Git. To build, test, benchmark, or package NVX, use
Python 3.10 or later. To build `nvx`, OpenVMM, or another Rust crate, install
[rustup](https://rustup.rs/); it installs the Rust release pinned in
[`rust-toolchain.toml`](../rust-toolchain.toml) on first use.

NVX runs microVMs and sandboxes with [`nvx`](usage.md#nvx).
[`nvx download`](usage.md#download) and a checkout's first run use the host's
`curl` and `tar` to download release artifacts. See [CPU profiles](usage.md#cpu-profiles)
for supported CPUs, hypervisor requirements, and the development fallback.

## Initialize

Building from source and `nvx.py verify` need the OpenVMM submodule. The
[Quick Start](../README.md#quick-start) clone omits it because the prebuilt
package does not need it. To clone with the submodule or initialize an existing
checkout, follow the [Linux](setup-linux.md#initialize) or
[Windows](setup-windows.md#initialize) instructions.

## Optional setup

- To run NVX over SSH, configure a [remote agent host](setup-remote.md).
- Before submitting a change, install the tools for the
  [local quality checks](contribute.md#local-quality-checks).
- For the optional adversarial test suite, see the
  [controller prerequisites](adversarial-testing.md#trust-boundary).
