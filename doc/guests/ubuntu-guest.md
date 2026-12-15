# Ubuntu guest support

NVX runs Ubuntu userland on its own Linux kernel. It builds two artifacts from
one pinned Ubuntu Base root filesystem: an initramfs that `nvx run` boots
for an interactive Ubuntu shell, and an EROFS `distro` layer that
`nvx sandbox` runs as a non-root workload. Neither artifact boots an Ubuntu
kernel, firmware, or systemd, and neither changes the
[machine and device ABI](../design/2-virtual-machine-architecture.md).

[Build](../build.md), [Run](../run.md), and the
[command-line reference](../usage.md) cover the commands. This chapter
describes how the pieces fit together and why.

## Roles

| Artifact | Used by | Boot supervisor |
| --- | --- | --- |
| `initramfs-ubuntu.cpio.gz` | `nvx run --guest ubuntu` | The common NVX `/init` inside the Ubuntu initramfs |
| `ubuntu-distro.erofs` | `nvx sandbox --layer distro,...` | `nvx-init`, which the common `/init` of the Alpine initramfs starts |

Alpine remains the default guest of `run` and the only control environment of
`sandbox`. The sandbox launcher always boots the Alpine initramfs, and the
microVM test harness rejects the sandbox-control scenarios for Ubuntu. Keeping
the trusted agent on Alpine decouples it from Ubuntu releases and leaves the
sandbox snapshot contract unchanged.

NVX starts from Ubuntu Base, a plain root filesystem archive, rather than an
Ubuntu cloud image. A cloud image is a UEFI/GPT disk with its own kernel,
bootloader, and cloud-init policy, none of which the firmwareless Linux direct
boot uses.

## Kernel policy

Both artifacts boot the same `build/vmlinux` as Alpine. That kernel provides
what Ubuntu userland needs on this machine:

- Linux direct boot with Intel MP tables and no ACPI;
- devtmpfs, procfs, sysfs, and tmpfs;
- virtio-mmio block, network, console, and filesystem devices;
- ext4, EROFS, and overlayfs; and
- the memory and process-count cgroups, and the PID, mount, UTS, and network
  namespaces, which programs in the guest may use.

Its [patches](../../kernel/patches) add the xe9 early and interactive consoles
and the shared virtio-mmio interrupt status, keep the HVC console from losing
input that its interrupt and its polling thread read concurrently, and keep
the scheduler from charging a running task more than a second of runtime at
once, a guard against a host suspend. They also
fit Linux's Hyper-V guest support to the
[time ABI](../design/3.2-clock-and-time.md)'s reference time: the kernel stops
when its reference TSC page fails, rather than read a counter that the microVM
withholds, leaves the VP assist page and the synthetic timers, which the
microVM withholds too, unused, and lets a restore count its downtime in boot
time and the wall clock. The
[kernel configuration](../../kernel/config-microvm) enables only what the
[kernel feature inventory](../build.md#kernel-configuration) sets and what
Kconfig derives from it: it omits PCI, user, IPC, and time namespaces,
fanotify, SquashFS, swap, and the crypto API. It enables module support only so
that strict module memory protection keeps runtime code read-only; NVX ships no
modules, and `/init` disables module loading before it starts any other
process. Ubuntu support therefore means Ubuntu userland under the NVX kernel
policy, not compatibility with every Ubuntu workload.

## Root filesystem builder

The Ubuntu root filesystem builder prepares one tree for both artifacts. It
runs natively on Linux or inside the Docker build, which also serves Windows
hosts, and both paths run the same builder. Its inputs are pinned:

- **Ubuntu Base** 26.04.1 for amd64, by URL and SHA-256.
  `SOURCE-MANIFEST.json` repeats the pin, and `scripts/nvx.py verify` fails
  when the two disagree.
- **Supplemental packages** from the lock in
  [`ubuntu/packages.lock.json`](../../ubuntu/packages.lock.json), which adds
  `busybox-static`, `iputils-ping`, `net-tools`, and `netcat-openbsd` with
  their library dependencies so the common `/init` works unchanged. Each entry
  records the package's exact URL, SHA-256, version, architecture, `amd64` or
  the architecture-independent `all`, source package, and dependencies. The
  builder never resolves packages from a live repository.

The builder then:

1. refuses a work directory whose file system does not keep POSIX
   permissions, such as a Windows drive under WSL, on which the root would
   silently lose its modes;
2. verifies the base archive digest and extracts it with its own extractor,
   which rejects absolute or parent-relative member paths, links that escape
   the root, writes through a linked directory, device nodes, FIFOs, sockets,
   and duplicate paths of different types;
3. checks that `/etc/os-release` names the pinned release;
4. verifies each supplemental `.deb` against the lock, extracts it with the
   same extractor, and records it in the package database. It never runs
   maintainer scripts, and it fails when a package carries maintainer actions
   outside a reviewed per-package list, which also covers Ubuntu's `python3`
   and the packages that it adds to Ubuntu Base;
5. byte-compiles the Python standard library, if the packages installed one,
   as their maintainer scripts would have, into unchecked-hash bytecode that
   records each module's path in the guest, so that a workload that cannot
   write to the root does not recompile the modules at every start;
6. creates `/root`, `/tmp`, `/run`, and `/nonexistent` with fixed modes,
   leaves an empty `/etc/resolv.conf` for the network bootstrap, and adds the
   `nc`, `netcat`, and `mdev` links, a BusyBox `wget` link when the root has
   no `wget`, and a `python` link to `python3` when the root has `python3`;
7. removes package caches, logs, temporary files, machine IDs, random seeds,
   and SSH host keys;
8. requires one `root` account, a `nobody` account with UID 65534 and home
   `/nonexistent`, a `nogroup` group, and usr-merged `/bin`, `/sbin`, `/lib`,
   and `/lib64` links; and
9. installs the NVX scripts from `guest/common` and `guest/ubuntu`, and the
   ten Rust guest binaries of the `nvx` package.

The builder never executes a binary from the Ubuntu tree on the host. Both
artifacts are packed with root ownership, fixed timestamps, and a stable file
order, so a rebuild from the same inputs is byte-identical.

The builder compiles Python with the interpreter that runs it, and bytecode
fits only the Python minor version that wrote it. A root with Python therefore
needs a final release of the root's minor version, Python 3.14 for Ubuntu
26.04, and the builder refuses any other. It also refuses `-X no_debug_ranges`
and `PYTHONNODEBUGRANGES`, which change the bytecode. The Docker build runs
Debian 12's Python 3.11, so a root with Python builds natively, with
[`build-guest --native`](../usage.md#build-guest),
[`build-initramfs`](../usage.md#build-initramfs), or
[`build-distro-layer`](../usage.md#build-distro-layer). The pinned lock has no
Python, so its builds compile nothing.

## Ubuntu initramfs

The Ubuntu initramfs boots like the Alpine one at the machine level: OpenVMM
loads the kernel and initramfs through the
[Linux direct MP-table loader](../design/5.1-boot-protocol.md#511-linux-direct-loader),
and the common [`/init`](../../guest/common/init) runs as PID 1. It disables
module loading, runs the [time ABI](../design/3.2-clock-and-time.md) boot step, and then
either runs an `nvx_exec` workload or mounts the HostFs share, configures
static networking, and starts the managed agent, a one-shot workload, or an
interactive shell. For Ubuntu that shell is Bash, whose startup file prints
`NVX-GUEST-BOOT-OK: ubuntu` once it is ready for input.

The guest defaults to 512 MiB because the kernel unpacks the initramfs into a
tmpfs capped at half of RAM; [Run](../run.md#run-openvmm-directly) gives the
measured minimum. A restore takes the guest from the captured RAM and machine
contract, so it needs no guest selection.

The initramfs supports the console, `nvx_exec`, one-shot and managed
lifecycles, static IPv4 and IPv6 networking, HostFs, SMP, and blockless
snapshots, including the guest obligations of the time ABI. The test harness
rejects the `console-snapshot` scenario for Ubuntu instead of substituting
Alpine.

It installs the same ten Rust guest binaries as Alpine and Azure Linux under
their `/sbin/nvx-*` names. Docker copies all ten from one digest-pinned Rust
builder, while native and determinism builds use the shared fresh-target
routine. The package manifest records the digest of the `nvx` package's
[guest inputs](../build.md#the-nvx-package) and each installed binary's digest.

## Ubuntu sandbox layer

[`build-distro-layer`](../usage.md#build-distro-layer) turns the prepared tree
into `ubuntu-distro.erofs` on Linux. It currently accepts only `--guest ubuntu`
and refuses to overwrite an existing layer without `--replace`. Before
packing, it applies the layer's metadata policy:

- only regular files, directories, and symbolic links;
- setuid and setgid bits cleared;
- no extended attributes, so no file capabilities, ACLs, security labels, or
  overlay attributes; and
- no `/sbin/init` and no `systemd` package.

The EROFS filesystem UUID is the first 128 bits of the layer's input digest, a
domain-separated SHA-256 over the Ubuntu release and architecture, the base
archive digest, the supplemental package digests, and the guest customization
files. The layer manifest records the full input digest beside the UUID and
the artifact's own SHA-256, so the UUID is never treated as an integrity
proof.

The layer runs under the Alpine control initramfs as the sandbox's read-only
`distro` layer over a writable scratch disk, which is formatted separately
with `mkfs.ext4`, such as a copy of the sandbox scratch template,
`ubuntu-smoke-scratch.ext4`, which the sandbox scenarios boot and
[`build-scratch-template`](../usage.md#build-scratch-template) formats; see the
[experimental sandbox](../run.md#experimental-single-workload-sandbox). The
sandbox's init, nvx-init, a static binary, runs each execution itself, as a
plain process in the VM's root. Its executions share nvx-init's mount, PID,
and UTS namespaces, and the guest's network namespace. A workload runs as a
fixed non-root identity, by default `65534:65534`, the Ubuntu `nobody`
account whose home the builder creates, with no supplementary groups, no
capabilities, and `no_new_privs`.

The sandbox rejects systemd entrypoints, and it rejects a distro layer whose
manifest lists the `systemd` package. Systemd needs a separate compatibility
profile.

## Provenance and corresponding source

Each Ubuntu artifact has a package manifest beside it:
`initramfs-ubuntu.cpio.gz.packages.json` and
`ubuntu-distro.erofs.manifest.json`. Both record the release, architecture,
root filesystem digest, input digest, artifact digest, and NVX helpers. Each
package entry names the binary and source package versions, the license file,
the `.deb` digest for supplemental packages, and whether it came from Ubuntu
Base or the lock.

Release staging rejects an Ubuntu manifest that does not match its artifact
and the current inputs. Platform releases carry all four Ubuntu files under
`guest/`, with the sandbox scratch template, `ubuntu-smoke-scratch.ext4`,
which has no manifest, as [Release packages](../build.md#release-packages)
lists; `nvx download` installs them all, and
`run --guest ubuntu` fails when the initramfs is missing instead of falling
back to Alpine.
[Package and source delivery](../distribution.md) describes how
`collect-sources` materializes the corresponding Ubuntu source.

## Validation

CI builds the Ubuntu artifacts, with the sandbox scratch template, when their
inputs change and rebuilds them twice to compare their digests; locally,
[`verify-guest-determinism`](../usage.md#verify-guest-determinism) does the
same. The [microVM test workflow](../../.github/workflows/run-nvx-microvm-tests.yml)
runs Ubuntu boot, identity, console, lifecycle, network, and filesystem
snapshot scenarios on every backend, broader lifecycle, network snapshot, SMP,
snapshot, and workload-identity scenarios on Linux/KVM, and sandbox layer and
live-share smoke tests on every backend. Ubuntu is not part of the
performance gates.

## Full Ubuntu systemd guest (Proposed)

A full-OS profile could boot the NVX kernel against a writable ext4 root disk
with systemd as PID 1. It needs its own design for a neutral root-disk role
rather than the sandbox `scratch` role, systemd and udev packaging, network
configuration from the `virtnet_*` tokens, console login, readiness and clean
shutdown, mutable-root snapshots, and the security expectations of a
privileged outer guest.
