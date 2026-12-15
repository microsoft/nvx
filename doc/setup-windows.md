# Windows setup

Windows supports the Windows Hypervisor Platform (WHP) backend. Start with
the [shared prerequisites](setup.md#prerequisites). Windows 10 and later
include `curl` and `tar` for downloading releases. To build locally, install
rustup, Visual Studio 2022 C++ build tools, and the Windows SDK. Only the
guest build needs a Linux container engine. Use
[Docker Engine in WSL 2](#build-guests-with-docker-engine-in-wsl-2), a
Windows Docker CLI configured for Linux containers, or a guest bundle
from the [Linux bootstrap](#automated-setup).

## Initialize

In PowerShell, clone with the OpenVMM submodule and verify the checkout.
The examples use `python` for the installed Python 3 launcher.

```powershell
git clone --recurse-submodules https://github.com/microsoft/nvx.git nvx
Set-Location nvx
python scripts\nvx.py verify
```

If you already cloned without submodules, run these from the checkout instead:

```powershell
python scripts\nvx.py init
python scripts\nvx.py verify
```

## Build guests with Docker Engine in WSL 2

Use this path to build all guests, including Azure Linux, without Docker
Desktop. Choose an x86-64 [WSL 2 distribution](https://learn.microsoft.com/windows/wsl/install)
with its own Docker Engine and Buildx, not a Docker Desktop integration.
Use `wsl.exe --list --verbose` in PowerShell to find its name and version.

For example, in a fresh Ubuntu 24.04 WSL 2 distribution with systemd:

```bash
sudo apt-get update
sudo apt-get install -y docker.io docker-buildx
sudo systemctl enable --now docker
```

The distribution's default user must be able to run Docker without `sudo`.
Follow [Docker's Linux post-installation steps](https://docs.docker.com/engine/install/linux-postinstall/)
if needed. Membership in the `docker` group grants root-level privileges
in the distribution.

Back in PowerShell, replace `Ubuntu-24.04` with that distribution's name.
From the Windows checkout, check the engine and build the guests:

```powershell
wsl.exe -d Ubuntu-24.04 --exec /usr/bin/docker --host unix:///var/run/docker.sock info
wsl.exe -d Ubuntu-24.04 --exec /usr/bin/docker buildx version
python scripts\nvx.py build-guest --wsl Ubuntu-24.04 --guest all
```

WSL must be able to access the Windows checkout. The Linux CLI uses that
working tree as the build context, including local edits, and exports the
[guest artifacts](build.md) directly to `build\`. No second clone, manual
copy, Windows Docker CLI, or TCP listener is needed. The command does not
install tools, start the daemon, or retry with a different engine on failure.

To build the guests and then build OpenVMM natively on Windows in one command:

```powershell
python scripts\nvx.py build --backend whp --wsl Ubuntu-24.04 --guest all
```

## WHP

Enable hardware virtualization in the host firmware. Then enable Windows
Hypervisor Platform in an elevated PowerShell session and reboot:

```powershell
Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform -All
```

## Automated setup

The [Windows bootstrap](../scripts/setup/README.md#windows--whp) installs
missing tools, enables WHP, and builds OpenVMM natively. For a full build,
pass a guest bundle from the Linux bootstrap: the script verifies its
checksums and checkout revision before copying it. To check the tools without
changing the host or requiring guest artifacts, run:

```powershell
.\scripts\setup\setup-windows-whp.ps1 -CheckOnly -SkipBuild
```

For a GitHub Actions host, use [runner mode](../scripts/setup/README.md#github-actions-runners)
(`-RunnerOnly`); it reads the registration token from standard input.

## Next steps

[Run a microVM](run.md), [set up a remote agent host](setup-remote.md), or
[install the contributor tools with WinGet](contribute.md#local-quality-checks).
