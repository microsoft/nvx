# Remote agent hosts

The NVX agent skills can run and diagnose NVX on preconfigured SSH hosts.
Remote development is optional. From the repository root, copy the tracked
[inventory template](../scripts/nvx-hosts.example.json) to the ignored
`.nvx-hosts.json` file.

On Linux:

```bash
cp scripts/nvx-hosts.example.json .nvx-hosts.json
```

On Windows PowerShell:

```powershell
Copy-Item scripts\nvx-hosts.example.json .nvx-hosts.json
```

## Configure the inventory

The inventory schema is intentionally unversioned. Its top-level object
contains only `hosts`; do not add a `version` field.

Edit each profile in `.nvx-hosts.json`:

- The profile name is the name supplied to the `nvx-prepare-host` skill.
- `ssh_target` is one destination or alias in your SSH configuration.
- `backend` is exactly one of `kvm`, `mshv`, or `whp`.
- `host_type` is required, identifies the server itself, and is exactly one
  of `baremetal` or `virtual-machine`.
- `remote_repo` is the absolute path to the NVX checkout on that host. Omit
  it to have the agent ask for the path when connecting.
- `notes` is optional developer-local context.

Keep authentication in your SSH agent and SSH configuration. Do not put
passwords, tokens, private keys, passphrases, or SSH options in the inventory.
A linked worktree with no inventory of its own reads the main worktree's.

## Select a host

List and validate the profiles:

```bash
python3 scripts/nvx_hosts.py
```

In Windows PowerShell, use:

```powershell
python scripts\nvx_hosts.py
```

`nvx_hosts.py show PROFILE` resolves one profile. `nvx_hosts.py select BACKEND`
checks matching profiles concurrently and chooses the first in inventory
order that accepts a non-interactive SSH session. It makes one 20-second
connection attempt regardless of SSH retry settings and allows 60 seconds
for the session to complete.

If the inventory is absent or empty, remote access is disabled. If no
configured host is available, the resolver checks the workstation:

- On Linux, KVM or MSHV needs a readable and writable backend device.
- On Windows, WHP needs the Windows Hypervisor Platform API to report a
  hypervisor. For KVM, the default WSL 2 distribution must expose a readable
  and writable `/dev/kvm` and `python3` within two minutes. Linux Git cannot
  open a linked worktree created by Git for Windows, so the
  [host preparation skill](../.github/skills/nvx-prepare-host/SKILL.md#wsl)
  tests that commit in a clone in the WSL file system.

`--host-type` keeps only profiles of that type and rules out local and WSL
fallbacks, whose host type is unknown. The JSON result's `execution` is
`ssh`, `local`, `wsl`, or `null`. Exit status 1 means nothing can run the
backend.

## Run commands on a remote host

`exec` and `run` execute a command or script in the remote checkout over SSH.
`probe`, `worktree`, and `benchmark` run the local checkout's `host_probe.py`,
`host_worktree.py`, and `benchmark_series.py` against the remote checkout,
which can predate them. None prompts for secrets.

`run` converts CRLF to LF for a Linux target and preserves line endings for a
Windows target, regardless of the workstation's OS. Put `--file` and `--cwd`
after `SCRIPT`, and script arguments after `--` to separate them from host-tool
options. This works with Python 3.10 or later.
