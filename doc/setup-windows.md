# Windows setup

Windows supports the Windows Hypervisor Platform (WHP) backend. Start with
the [shared prerequisites](setup.md#prerequisites). Windows 10 and later
include `curl` and `tar` for downloading releases. To build locally, install
rustup, Visual Studio 2022 C++ build tools, the Windows SDK, and Docker
Desktop configured for Linux containers.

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
