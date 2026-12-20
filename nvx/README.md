# nvx

`nvx` is NVX's Rust library of mechanisms and value types for the microVMs that
OpenVMM runs: a VM's configuration and its launch, in a directory that its
caller owns, for a cold boot, a capture, or a restore; one snapshot type, with
a strict directory format; a restore that its caller drives with its own I/O;
verified connections to a running VM, and attachment to one from the values
that its caller saved; the contracts
that a guest's space reads; and the guest's side of a capture and of a
guest restore. It keeps no durable state, runs no workload, and builds
no guest space: each of its users keeps its own state and policy. The
[library guide](../doc/library.md) gives the cold-boot, restore, and reattach
workflows, and what their caller owns, and the
[guest-agent guidelines](../doc/guest-agent-guidelines.md) what an init agent
owns in the guest.

NVX's own programs build on the library and live in its package, private to
it: the `nvx` command-line interface, which runs NVX's microVMs and
sandboxes; the [guest binaries](#guest-binaries), among them `nvx-init`, NVX's
PID 1 for layered roots, and the managed agent; and the fake OpenVMM of the
tests. So is the code that only they use, such as NVX's own control protocol,
`NVXC`, the CLI's stores, locks, path rules, and image staging, and nvx-init's
space. Each binary calls a `main` that `#[doc(hidden)]` hides, and CI checks
the public API against its snapshots, as [Testing](#testing) describes.

The package and the library are both called `nvx`; the package was called
`nvx`, like the directory that holds it. The crate is published on crates.io
as a preview, whose API can change in any release: the nightly CI run publishes
`dev` as the next pre-release, such as `0.2.0-alpha.2`, whenever the crate
changed; see [crates.io releases](../doc/ci.md#cratesio-releases). Cargo
resolves a requirement such as `nvx = "0.2.0-alpha.1"` to the newest
pre-release of `0.2.0`, so require an exact version, such as
`nvx = "=0.2.0-alpha.1"`, to keep one. It has a `Cargo.lock` of its own; a
workspace at the repository root would interact with the nested `openvmm/`
workspace.

## Features

| Feature | Contents |
| --- | --- |
| `host` (default) | The `host` module. It enables `serde` |
| `guest` | The `guest` module, for Linux guests, and the [guest binaries](#guest-binaries), which the `guest` profile builds as static `x86_64-unknown-linux-musl` executables |
| `serde` | The validating text forms of `net::Ipv4Cidr` and `net::MacAddress` |
| `cli` | NVX's own `nvx` binary; it adds no API, and enables `host`. See [The nvx CLI](#the-nvx-cli) |
| `testing` | NVX's own `nvx-fake-openvmm` binary, a fake OpenVMM for tests; see [Test hooks](#test-hooks). It adds no API |

Without default features, the crate has only `protocol`, `guest_restore`, `net`,
`uuid`, and `Error`, and depends on nothing but `serde` when `serde` is enabled
and `nix` and `getrandom` when `guest` is.

## Layout

```text
nvx/
├── src/
│   ├── protocol/    the host's mapping table on the wire, the kernel command line and the boot
│   │                tokens of a guest's root, view, and export, and the guest targets that live
│   │                shares may not take; no dependencies, shared by the host and the guest; and,
│   │                private to the crate, the NVXS session and its records, and NVXC, NVX's own
│   │                protocol
│   ├── guest_restore/
│   │                the guest-restore record of a layered root, its canonical encoding, and what
│   │                Ready reports about it; no dependencies, shared by the host and the guest
│   ├── net/         CIDR networks and their subtraction, hostnames, guest addresses, and gateways
│   ├── gpt/         strict reading of GPT disks for NVX's guest programs, private to the crate
│   ├── hex.rs       the crate's one definition of bytes as lowercase hexadecimal text and back,
│   │                private to the crate
│   ├── uuid.rs      UUIDs in their canonical text and in GPT's layout
│   ├── error.rs     nvx::Error, its ErrorKind, and the stable codes that the CLI prints
│   ├── host/        feature `host` (default): runtimes, VM configurations, VM directories and
│   │                their launches, snapshots, restores, network and export lowering, verified
│   │                connections, processes, and outcome reports; and code private to the crate,
│   │                such as the platform layer and, with feature `cli`, the control session, the
│   │                restore driver, and the `nvx` CLI
│   ├── testing/     feature `testing`: NVX's fake OpenVMM
│   ├── guest/       feature `guest`: the guest's control connection and terminal, the host's
│   │                mapping table, the time ABI's steps, a capture, a guest restore, and the
│   │                reseed; and, private to the crate, NVX's guest programs and nvx-init's space
│   └── bin/         nvx, nvx-fake-openvmm, and the guest binaries, each of which calls the
│                    hidden `main` of its program
├── examples/        the documented host and guest workflows, which only compile, and a cold boot
│                    through a launcher of the caller's own
├── tests/           the crate's integration tests, with their fixtures, and the conformance
│                    vectors of the wire formats and of a snapshot's key, in vectors/
└── public-api/      the crate's public API on Linux and on Windows, which CI checks
```

The [module diagrams](../doc/modules/README.md) show the crate's modules, the
modules that each contains, and the dependencies between its top-level modules,
on Linux and Windows.

The table below says in one line what each module is for, and links to the
module's section after the table, which holds the module's details. A change to
a module's details goes in its section; its row, at most 200 characters long,
changes only when the module's purpose does.

| Module | Purpose |
| --- | --- |
| [`nvx::protocol`](#nvxprotocol) | The payloads and boot tokens that the host and the guest share, such as the mapping table's `MAPS` payloads; the console's NVXS records and NVXC stay private |
| [`nvx::protocol::cmdline`](#nvxprotocolcmdline) | The kernel command line as Linux and the guest's init read it, with the virtio-mmio devices and the guest's DNS server that it names |
| [`nvx::protocol::export`](#nvxprotocolexport) | The boot tokens of the host export, the virtio-fs device from which a guest maps host paths, and the guest's parser of them |
| [`nvx::protocol::maps`](#nvxprotocolmaps) | The host's mapping table on the wire: its `HostMap` entries, and the `MAPS` payloads that carry them |
| [`nvx::protocol::restore_ready`](#nvxprotocolrestore_ready) | The exact parser of OpenVMM's restore-ready event, including its terminating newline |
| [`nvx::protocol::root`](#nvxprotocolroot) | The boot tokens that tell the guest which image its layered root assembles, where the root keeps its upper, and how the guest assembles them |
| [`nvx::protocol::share`](#nvxprotocolshare) | The guest targets that a sandbox's live shares may not take, which the host and the guest both refuse |
| [`nvx::protocol::status`](#nvxprotocolstatus) | The exit statuses of failed clone repair, guest restore and workload-freezer boot checks, and what each means |
| [`nvx::protocol::view`](#nvxprotocolview) | The `View`, hostname and machine-ID mode that cold boots and restores share, with a cold boot's renderer and strict parser of their tokens |
| [`nvx::protocol::workload_snapshot`](#nvxprotocolworkload_snapshot) | The workload-snapshot opt-in and bounded hex-encoded repair hook, with one host and guest codec |
| [`nvx::guest_restore`](#nvxguest_restore) | The guest-restore record of a layered root, which a clone reads in place of its captured configuration, and what Ready reports |
| [`nvx::net`](#nvxnet) | Network primitives that do not depend on the host: CIDR networks, hostnames, guest addresses, and gateways |
| [`nvx::uuid`](#nvxuuid) | UUIDs, such as those of GPT disks and filesystems, in their canonical text and in GPT's layout |
| [`nvx::Error`](#nvxerror) | `Error`, `ErrorKind`, and `Result`: the crate's error, which only `nvx` makes, and whose kinds callers act on |
| [`nvx::host::runtime`](#nvxhostruntime) | `Runtime`: what every launch shares, the runtime's files and their identity, the hypervisor and its probe, and the launch options |
| [`nvx::host::vm`](#nvxhostvm) | A private VM directory, cold, capture and restore preparation, owned launch commands, verified detached launch, confirmed stop, and control and console connections |
| [`nvx::host::snapshot`](#nvxhostsnapshot) | Strict private snapshots, post-exit capture finishing, verified metadata, VM compatibility, captured NIC addresses, and time eligibility |
| [`nvx::host::config`](#nvxhostconfig) | `VmConfig` and `CaptureConfig`: pure configuration, cold-boot kernel/OpenVMM arguments, portable length checks, and capture identity |
| [`nvx::host::restore`](#nvxhostrestore) | A caller-driven restore to Ready without I/O or a clock, and its peer-verified restore-ready listener |
| [`nvx::host::network`](#nvxhostnetwork) | The one lowering of a network posture into OpenVMM options, for the CLI and external orchestrators |
| [`nvx::host::filesystem`](#nvxhostfilesystem) | The plan of the host paths that a VM exports to the guest through OpenVMM's virtio-fs device, its check and lowering, and the guest-path convention |
| [`nvx::host::process`](#nvxhostprocess) | Verified references to OpenVMM processes, through which callers wait for them and end them |
| [`nvx::host::report`](#nvxhostreport) | OpenVMM's outcome report |
| [`nvx::guest`](#nvxguest) | The guest's side of the library, for any guest init or agent, and NVX's guest programs; see [Guest binaries](#guest-binaries) |
| [`nvx::guest::mappings`](#nvxguestmappings) | `Mapping` and `MappingTable`: host mappings, and the account of a host's mapping table, for any guest init or agent |
| [`nvx::guest::control`](#nvxguestcontrol) | `Connection`: the guest's end of its VM's control connection, ordered bytes to and from the host's program, over a stream such as the control console |
| [`nvx::guest::terminal`](#nvxguestterminal) | `Terminal`: the terminal on which a guest agent serves its session, such as the VM's control console |
| [`nvx::guest::time`](#nvxguesttime) | x86_64: the boot steps of NVX time ABI v1 as typed calls in the caller's process, for any guest init or agent |
| [`nvx::guest::snapshot`](#nvxguestsnapshot) | x86_64: bounded Fresh capture with inline restore repair and staged failure dispositions, without execution control |
| [`nvx::guest::restore`](#nvxguestrestore) | x86_64: fence-free guest restore of each clone that its capture repaired |
| [`nvx::guest::reseed`](#nvxguestreseed) | A restore's fresh entropy, and the reseed of the kernel's random number generator with it |

### `nvx::protocol`

The payloads and boot tokens that the host and the guest share: the `MAPS`
payloads of the host's mapping table, which
[`nvx::protocol::maps`](#nvxprotocolmaps) holds and this module re-exports, the
`nvx_maps=` token, and the submodules below.

The control console's NVXS session, which OpenVMM brokers between one host
client and the guest's agent, is private to the crate: its records, their
`OUTER_*` sizes and limits, the payloads of their flow control, and the state
machines of the host's and the guest's roles, which validate every record's
type, identity, and sequence number, and the guest's receive window and
credits, without I/O. Programs exchange an application protocol's bytes over the
session's DATA records through the VM's control connection,
[`nvx::host::vm::Connection`](#nvxhostvm) and
[`nvx::guest::control::Connection`](#nvxguestcontrol), as an ordered stream:
an application message may span DATA records, and the application's own framing
reassembles it.

NVX's own control protocol, `NVXC`, is private to the crate too: only NVX's
programs speak it, the CLI, nvx-init, the managed agent, and the fake OpenVMM.
Its version 2, the only one that they speak, carries every control path, one
frame per DATA record, and streams an execution's standard input, of which at
most 64 KiB may wait for the guest's acknowledgement, and its output and error.

The [conformance vectors](tests/vectors/README.md), and OpenVMM's vectors and
cases of the `NVXS` session, pin the records and the `EXEC` and `MAPS` payloads
independently of the codec, which the host, the guest, and the fake OpenVMM
share; version 2's own tests pin its frames.

### `nvx::protocol::cmdline`

The kernel command line as Linux 6.18 reads it, for the readers that need the
kernel's view of it: `parameters` splits it into `Parameter`s as `parse_args`
and `next_arg` do, at the bytes that `is_space` accepts, with double quotes, up
to a NUL or `--`, and `Parameter::is_named` compares names as `parameq` does,
with dashes and underscores alike.

`VirtioMmioDevice::parse` reads a `virtio_mmio.device` value,
`SIZE@BASE:IRQ[:ID]`, as the virtio-mmio driver reads it, for a device of any
type, and `virtio_mmio_devices` reads every such parameter of a command line.

`init_tokens` splits a command line into `Token`s as NVX's guest init splits
it, for the readers of the boot tokens that the init consumes: at spaces, tabs,
and newlines alone, without quoting, and past a NUL or `--`, with each token's
name up to its first `=`, which the init compares byte for byte.
`HostExport::parse`, `RootLayout::parse`, `view::parse`,
`parse_host_mapping_count`, and the time ABI's check of report-only mode read
the command line with it, and so does `VmConfig::check` of a boot's own tokens,
which also reads the kernel's view of them and compares names as the kernel
does in both.

`dns_server` reads the guest's DNS server from OpenVMM's `virtnet_dns=` token,
`DNS_TOKEN`, strictly, as OpenVMM renders and reads it: in a command line split
at ASCII whitespace, at most one token, with one IPv4 or IPv6 address in the
form that OpenVMM writes, and `write_resolver` writes the resolver file that
names it, `nameserver ADDRESS`, as NVX's init writes the initramfs's
`/etc/resolv.conf`. `gateway` reads the IPv4 gateway of the guest's NIC from
OpenVMM's `virtnet_gw=` token, `GATEWAY_TOKEN`, as strictly: the address to
which the announcer of a clone's listeners sends its announcements.

### `nvx::protocol::export`

The boot tokens of the host export, the aggregate virtio-fs device from which a
guest maps host paths, which OpenVMM appends to the kernel command line:
`virtfs_dir=` the export's guest directory, `EXPORT_DIRECTORY`,
`/run/nvx/hostfs/root`, where the host's `nvx::host::filesystem` plan exports
it, `virtfs_tag=` the device's tag, `virtfs_mode=` `ro` or `rw`, an
`ExportMode`, and `virtfs_aggregate=1`.

`HostExport::parse` reads them as the guest's init splits the command line: all
four tokens or none, each once and in its form, with the checks of NVX's shell
init, and no `nvx_share=` token, which binds a live share. It returns the
`HostExport`, the device's tag and mode, which nvx-init's space mounts, or
`None`.
`tests/fixtures/export-tokens.json` holds its cases.

### `nvx::protocol::maps`

The host's mapping table on the wire, which `nvx::protocol` re-exports: the
`HostMap` entries that `encode_maps_payloads` encodes into `MAPS` payloads of
at most the caller's length, 1 to `MAX_HOST_MAPPINGS` entries in all, each path
at most `MAX_MAP_PATH_BYTES` bytes, and the decoders of a payload, which both
refuse a payload that announces more than `MAX_HOST_MAPPINGS` entries:
`decode_maps_payload`, which reads its paths as UTF-8, and
`decode_guest_maps_payload`, which reads them as a Linux guest's bytes. The
`nvx_maps=` boot token, `nvx::protocol::MAPS_TOKEN`, announces how many
mappings the host sends after a cold boot, which
`nvx::protocol::parse_host_mapping_count` reads, as a guest-restore record
does after a restore, and the guest's `MappingTable` keeps the account
of them, as [`nvx::guest::mappings`](#nvxguestmappings) describes.

### `nvx::protocol::restore_ready`

`parse_ready_event` accepts only `OPENVMM_RESTORE_READY_V1\n`, byte for byte,
including the newline. Truncated events, another version, CRLF endings, and
trailing bytes fail with `ProtocolError`.

### `nvx::protocol::root`

The boot tokens of a layered root, which the host renders and guests parse by
the same rules: a `RootLayout` is a `RootImage` on the `distro` block device, an
EROFS filesystem or a GPT disk with the `nvx::uuid::Uuid` that the guest expects
of it, if any, over a `RootUpper`, the ext4 scratch disk or RAM, with the
settings of the root's assembly that it names: the overlay's `OverlayMode` and
a scratch's `Journal` policy, which this module defines for cold boots and
restores alike, a GPT disk's first-partition bound, and a RAM upper's cap, from
1 to 90 percent of the VM's memory. The guest takes its own default for a
setting that the layout leaves out.

`RootLayout::tokens` renders `nvx_layer=distro,0xd0003000,FORMAT[:IDENTITY]` and
`nvx_scratch=0xd0006000,ext4` or `nvx_overlay_upper=ramfs`, then
`nvx_overlay_mode=trusted-lowers` or `untrusted-lowers`,
`nvx_scratch_journal=allowed` or `forbidden`, `nvx_first_partition_bound=BYTES`,
and `nvx_ram_upper_percent=PERCENT` for the settings that it names, and
`RootLayout::parse` reads them from a kernel command line, and refuses
malformed, repeated, and conflicting tokens, a setting of an upper or a format
that the layout lacks, and the earlier form without a format, with no fallback
that probes the devices. It reads the virtio-mmio devices of the command line
with `nvx::protocol::cmdline`, to refuse a RAM upper beside one at the scratch
base. `tests/fixtures/root-tokens.json` holds its cases.

### `nvx::protocol::share`

The guest targets that a sandbox's live shares may not take, which NVX's CLI
and nvx-init's space both refuse: `RESERVED_MOUNT_TARGETS`, the trees where the
container runtime mounts or binds, `RESERVED_EXACT_MOUNT_TARGETS`, the
directories that it creates, `RESERVED_TARGET_CHARACTERS`, and `reservation`,
which tells why a target is reserved.

### `nvx::protocol::status`

The exit statuses with which a clone's guest ends its VM once it fails fast,
from which the host classifies a clone's end, with the diagnostic that precedes
each: the time ABI's own, `TIME_CONFORMANCE`, 193, `TIME_VIOLATION`, 194, and
`TIME_REPAIR`, 195, which keep their meanings; one for each other class of a
clone's repair's failures, `REPAIR_RESTORE` to `REPAIR_RUNTIME_HOOK`, 40 to 47, which
`nvx::guest::restore::RepairError::status` selects; and one reserved for each
class of a clone's guest restore's failures, `GUEST_RESTORE_DEADLINE` to
`GUEST_RESTORE_ORDER`, 50 to 58. An opted-in cold boot whose private cgroup v2
freezer is unavailable ends with `WORKLOAD_FREEZER_UNAVAILABLE`, 60,
before any workload starts. The guest names the private freezer in its
diagnostic; a host maps this distinct status to
`workload snapshots require an available guest cgroup v2 freezer`.

`describe` tells what a status means.

### `nvx::protocol::view`

`View` is the view that a VM's configuration, a [`VmConfig`](#nvxhostconfig),
gives its workload, at a cold boot and at a restore alike: its hostname, 1 to
`MAX_HOSTNAME_BYTES`, 64, bytes without a NUL, and its `MachineIdMode`, the
image's machine ID or a generated one, without an identity, which each
execution names.

`tokens` renders a cold boot's `View`: `nvx_hostname=HEX`, always
lowercase hexadecimal with two digits per hostname byte, then
`nvx_machine_id=image` or `nvx_machine_id=generated`. The hostname keeps the
view's 1 to 64 non-NUL bytes, including whitespace and non-UTF-8 bytes, without
quoting. For example, `box` becomes `nvx_hostname=626f78`, not the legacy
sandbox's raw `nvx_hostname=box`; consumers use the decoded bytes.

`parse` reads the exact names through `cmdline::init_tokens`, in either order,
and returns a `View`, or `None` when neither token is present. A partial pair,
duplicate, missing value, malformed hexadecimal, overlong hostname, decoded
NUL, or unknown machine-ID mode fails with `ProtocolError`. Restores receive
their view through the guest-restore record instead.

### `nvx::protocol::workload_snapshot`

`WorkloadSnapshotConfig` renders and parses the workload-snapshot opt-in.
Disabled boots carry neither token. Enabled boots carry exactly
`nvx_workload_snapshots=1` and `nvx_workload_snapshot_hook=HEX`.
The hook is UTF-8 encoded as lowercase hexadecimal, at most
`MAX_WORKLOAD_HOOK_LEN`, 512, bytes before encoding, without a NUL. This is
only the codec's upper bound, not a reachable CLI hook limit: the hex-encoded
hook must fit together with all other NVX-rendered tokens and the terminating
NUL in the rendered command line's 1,024-byte budget,
`COMMAND_LINE_BUDGET`. Workload-snapshot provisioning will check this by
rendering the full command line. The available hook length depends on the
other tokens, including the hostname, upper and exports, and is necessarily
below 512 decoded bytes. An empty value explicitly starts no hook process;
a missing hook is refused. Bare names, duplicate tokens, partial pairs,
quoting, other flag values and noncanonical hex are refused.

nvx-init checks these tokens and requires `nvx_machine_id=generated` before
switching roots. Both `workload-start` and `instance-checkpoint` reach rooted
cold boot only with the opt-in and root tokens, and retain their fixed family.
A rootless platform capture refuses both opt-in tokens. Instance resume
validates time and the restore packet, retains machine-id, hostname and CRNG,
skips the hook and returns resumed Ready after normal reset and thaw.

### `nvx::guest_restore`

The guest-restore record of a layered root: one bounded, versioned, non-secret
record of the settings that its guest restore applies, which a clone restored
from a template reads in place of its captured configuration.

A `GuestRestoreRecord` holds the schema's `VERSION`, 2, a clone's
`RestoreSection`, only the restore's `TransactionId`, and the `Configuration`:
the `Image`, EROFS or GPT, with the UUID or disk GUID that the guest expects;
the `Upper`, a tmpfs with its cap in percent of the VM's memory or the scratch
with its `Journal` policy; the `OverlayMode`; an `Export`, a directory or an
aggregate, and its 1 to 4,096 mappings; the `Network`, a DNS address, the
listeners' `Publication`, and a proxy endpoint without credentials; the `View`,
its hostname and `MachineIdMode`; and the `ExpectedResources`. The `View`,
`MachineIdMode`, and `MAX_HOSTNAME_BYTES` are those of
[`nvx::protocol::view`](#nvxprotocolview), and the `OverlayMode` and `Journal`
those of [`nvx::protocol::root`](#nvxprotocolroot), which cold boots share.
Store, binding, plan, policy and execution identities never enter a record. The
other inputs of the root's assembly are invariants of the template.

`GuestRestoreRecord::new` refuses a configuration that `Configuration::check`
finds past a public limit, `MAX_MAPPINGS`, `MAX_HOSTNAME_BYTES`, or
`MAX_PROXY_ENDPOINT_BYTES`, which keep every record within `MAX_RECORD_BYTES`,
or with an export without mappings, mappings without an export, a tmpfs cap
outside 1 to 90 percent, a proxy endpoint with credentials, or a zero size.

`GuestRestoreRecord::encode` writes a record's canonical encoding, its version,
then a tagged, length-prefixed field for each part in the order of their tags,
424 bytes at most, and `GuestRestoreRecord::decode` reads exactly those bytes
back and refuses any others, naming the `Field` at fault. Version 1 is refused.

`GuestRestoreReady` reports a cold boot, a platform activation's transaction
ID, which `GuestRestoreReady::of` takes from a record, or a repaired and thawed
rooted resume. Its canonical encodings are `0` for cold (`COLD_LEN`, 1 byte),
`1` and the transaction ID for activation (`CLONE_LEN`, 17 bytes), and the
single byte `2`, without a payload, for resume (`RESUMED_LEN`, 1 byte).
`GuestRestoreReady::encode` writes them and `GuestRestoreReady::decode` reads
them.

The records and both encodings need no features.

### `nvx::net`

`Cidr`: IPv4 and IPv6 networks and their subtraction, which `Cidr::parse` reads
without host bits and `Cidr::parse_masked` as OpenVMM reads the destination of
an egress rule; `is_valid_hostname` and `is_valid_guest_network`, the forms of a
VM's hostname and guest address, and `guest_gateway`, the gateway of a guest
address.

`Ipv4Cidr`: a guest address, checked when it is built, which `Ipv4Cidr::new` and
`Ipv4Cidr::parse` refuse unless OpenVMM accepts it, as `is_valid_guest_network`
does; it displays and parses as `ADDRESS/PREFIX`, such as `10.0.0.2/24`, and
with the `serde` feature it serializes as that text.

`MacAddress`: a checked nonzero unicast guest MAC, parsed from six two-digit
hexadecimal octets with colons and displayed in lowercase. Its optional
serde form is that same text and validates on deserialization.

### `nvx::uuid`

`Uuid`: a UUID, such as the GUID of a GPT disk or partition or the UUID of a
filesystem, in the order of its canonical text, the one text that it displays
and parses: 32 lowercase hexadecimal digits in groups of 8, 4, 4, 4, and 12,
joined by hyphens. `from_bytes_le` and `to_bytes_le` convert the layout in which
GPT and other EFI GUIDs store their first three groups little-endian. It has no
dependencies, so the host and the guest share it.

### `nvx::Error`

`Error`, `ErrorKind`, and `Result`. The crate's fallible calls return an
`nvx::Error`, which only `nvx` makes: a message that callers can show as is, an
`ErrorKind`, by which callers tell errors apart, and an optional cause, such as
the `ConnectionError` of a VM's control connection. Its codes and constructors
are private to the crate. The calls whose failures carry facts of their own
return errors of their own instead: a control connection's `ConnectionError`,
the restore's `RestoreError`, the guest's, such as its `CaptureFailure` and
`RepairError`, the codecs', such as `ProtocolError` and `GuestRestoreError`, and
the I/O errors of most calls of `nvx::host::process`.
See [Errors](#errors) for what each kind means.

### `nvx::host::runtime`

`Runtime`: what every launch shares, the paths of the OpenVMM executable, guest
kernel, and guest initramfs, their `RuntimeIdentity`, the hypervisor, an
optional CPU profile, whether OpenVMM breaks away from the caller's Windows job
object, and the `LaunchOptions`. Those are what OpenVMM does on a plain guest
power-off or hibernate event, a `GuestPowerAction`, by default `Exit`, or
`Halt` or `Reset`, and how long OpenVMM waits for the host to authenticate on
the control console, in whole milliseconds from 1 to 60000. A power-off that
reports an exit status always exits OpenVMM with that status, regardless of
the selected action. The boot console is not among the options: each VM
attaches its own.

`RuntimeIdentity` labels the three files with the `ArtifactIdentity` tokens that
their install or staging metadata gives, such as `sha256:` and a digest, which
NVX compares and never computes, and adds the `CompatibilityIdentity` that the
caller names for its contracts with its guests, such as the versions of the
boot tokens and the protocol that they read, which NVX compares and never
interprets: a caller changes it whenever it can no longer drive the guests that
it started under the earlier one. `differences` names the `IdentityPart`s in
which two identities differ. A caller saves it with each VM, in a `SavedVm`,
which `vm::verify` checks against the current one.

`Hypervisor` names the hypervisor that OpenVMM runs a VM on: KVM or MSHV on
Linux, or WHP on Windows. It displays, parses, and serializes as its OpenVMM
spelling, `kvm`, `mshv`, or `whp`. `Hypervisor::from_env_or_default` reads one
from `NVX_HYPERVISOR`, `Hypervisor::ENV`, and otherwise takes the host's
`platform_default`, KVM on Linux and WHP on Windows; `supported_on_host` tells
whether the host's operating system can have one. The crate root does not
export it.

`probe_hypervisor` checks that the host has the hypervisor: its device on Linux,
and the Windows Hypervisor Platform on Windows.

### `nvx::host::vm`

The directory of a VM, which its caller creates and owns, one for each VM.
`create_private_dir` creates it private to the current user, and `VmDir::open`
opens an existing one only if it is private: on Linux, it belongs to the user
with mode 0700, which OpenVMM requires of the directory of its control socket;
on Windows, it belongs to the user, and its protected access control list
allows only the user. Neither changes an existing directory: one that others
may access fails with `ErrorKind::Io` rather than being restricted, since they
could still hold its files open. Symbolic links and other reparse points are
refused.

The library reserves these names in the directory, and every name that starts
with `.openvmm`, which OpenVMM gives its temporary files, such as
`.openvmm.staging-*`. The caller may keep files of its own under other names.

| Name | What it holds |
| --- | --- |
| `openvmm.log` | OpenVMM's log of a launch |
| `outcome.json` | OpenVMM's outcome report of a launch |
| `control.sock` | The control endpoint at which OpenVMM listens, on Linux |
| `console.sock` | The guest's boot console, on Linux, for a launch that listens on it |
| `restore-ready.sock` | The endpoint at which a restore awaits OpenVMM's restore-ready event, on Linux |
| `activation-record.bin` | The activation record that a restore hands its guest in its restore packet, which `Prepared::supply_activation_record` writes |
| `openvmm/` | A platform capture's destination, or a restore's immutable input view |
| `openvmm-capture/` | A live workload capture's OpenVMM output, directly beneath the VM directory |
| `capture/` | A finished workload artifact: `key.bin`, `snapshot.json`, and `openvmm/` |
| `key.bin`, `snapshot.json` | A finished capture's key and description, which form its snapshot with `openvmm/` |
| `capture-image.raw`, `capture-scratch.raw` | The sparse placeholder image and the dormant scratch that a capture VM attaches |

On Windows, where OpenVMM listens on named pipes, the control and console
endpoints are fresh pipes, `//./pipe/openvmm-microvm-` and 32 random
hexadecimal digits, the prefix that OpenVMM requires of the pipe of a console,
and a restore awaits its event at a fresh `//./pipe/nvx-restore-ready-` pipe.

`create(&runtime, &config, from, &dir)` checks a whole launch and returns a
`Prepared` one without starting a process: its OpenVMM arguments, its new
private log, its `Capability`, the credential that the host presents at the
VM's control endpoint, which the library never writes to a file and whose
`Debug` form hides it, and its `VmOutputs`, the paths of the log, the outcome
report, the control endpoint, and the optional boot console. A cold boot needs
the configuration's `Boot`. A restore, `from` a `Snapshot`, refuses it, checks
`Snapshot::accepts` at the host's current time, hard-links the snapshot's
OpenVMM files into a new `openvmm/` in the directory, on the same filesystem,
and binds the restore-ready listener before any spawn. A capture's `Boot`
holds a `CaptureConfig`. `DiskCapture::Fresh` requires a blockless root and no
export, and creates the sparse placeholder image and dormant scratch.
`DiskCapture::Live` checks and attaches the real bound lower and optional real
scratch, keeps the layered-root and managed tokens and original egress
policy, and creates no placeholder disks. Its capture destination is
`openvmm-capture/`: OpenVMM requires the console and control listeners in the
destination's parent, while `openvmm/` remains the restore view.
Existing output entries are refused rather than replaced, and a
failed creation removes only the files that it created.

`Prepared` gives what a caller inspects or records before a spawn: its
arguments, capability, and outputs; its effective NIC; a capture's checked
`snapshot::CaptureContext`; and, for a layered root, the `GuestRestoreRecord`
of a restore, which `Prepared::guest_restore_record` builds from the launch's
own resolved settings. `Prepared::supply_activation_record` hands a restore's
guest its activation record, such as that record's encoding, at most
`guest_restore::MAX_RECORD_BYTES` bytes, in a private
`activation-record.bin`, which OpenVMM seals in the restore packet before the
first restored processor runs. `spawn` starts OpenVMM detached and returns a
`Launched` VM: its verified `Process`, its outputs, its capability, which
reaches OpenVMM only on its standard input, and a restore's `ReadyListener`.
Dropping `Launched` closes the handle of the process, not the VM. A caller
with a launcher of its own takes `Prepared::into_command`, a `VmmCommand` that
owns the whole launch, and follows the contract that it documents; the
[external-launch example](examples/external-launch.rs) consumes one with a
minimal launcher, whose documentation lists what it leaves out.

`stop` asks the guest to end the VM through the caller's callback, terminates
OpenVMM's verified process once the grace deadline passes, and returns a
`Stopped` only once the process exited, with the read of its outcome report
kept apart, so that a report that can't be read never hides the exit. An exit
that it cannot confirm fails with `ErrorKind::StillRunning`, and the caller
keeps the process. The error says that a process that the termination reached,
which runs no code of its own any longer, is stuck exiting, as Windows keeps a
terminated process until its pending I/O completes or is canceled.

`SavedVm` bundles what a caller saves to find its VM again: the `VmDir`, the
control endpoint, the capability's bytes, the process's `ProcessRef`, and the
`RuntimeIdentity`. The library neither serializes nor locates them. `verify`
compares the runtime identity, and fails with `ErrorKind::RuntimeMismatch`,
which names the parts that differ, before it opens the process, then returns
the held `Process`. `attach` also connects to the VM, as `Launched::connect`
does, with the saved capability, and returns an `Attached` with the process
and the connection. Their failures neither signal the VM nor change the saved
values, and a failure of `attach` to connect keeps its `ConnectionError` as its
source.

`Launched::connect` and `attach` open a `Connection`: the authenticated control
connection to the VM's guest, an ordered stream of bytes in each direction, over
which the caller speaks a protocol of its own. Connecting holds the VM's
process, retries while its control endpoint is unavailable until the caller's
deadline, and checks the endpoint's server before it presents the capability:
Unix peer credentials and the original socket peer's live pidfd on Linux, and
the named-pipe server process ID on Windows. Linux requires `SO_PEERPIDFD`
(Linux 6.5 or a backport) and refuses unverifiable peers rather than falling
back to a numeric PID. An indeterminate process check remains an error, never
exit proof. The connection then opens once the VM accepted the capability and
the guest acknowledged the session, which tells nothing of whether the guest's
application is ready.

`Connection::send` and `Connection::receive` take deadlines, or none. Where a
receive splits the stream is unspecified, so the caller's protocol frames its
own messages. A receive that times out keeps what arrived, and a send whose
deadline passed before it began sends nothing: the connection stays usable
after either. A receive whose deadline has passed returns only what has
arrived, without waiting. A send also stays usable if its deadline expires
just after an earlier tail drains, before its own data is encoded; a timeout
during that tail or its own writes ends it. A connection is `Send`, so a thread of
the caller's may block on it, and on Linux it is `AsFd`, for a caller with an
event loop of its own: its descriptor polls readable once bytes arrive that the
connection has not read. The connection reads ahead, so from the moment it
opens it may hold bytes that the descriptor no longer shows: before each wait
for the descriptor, the first included, the caller receives with a passed
deadline until that times out. NVX depends on no asynchronous runtime.

On Linux, `try_send` accepts at most one 64-KiB payload without waiting;
`Ok(0)` means empty input or a previous tail still blocked. `flush_send` also
never waits: `Ok(())` may leave `has_pending_send()` true. Arm writable readiness
while output or caller data remains, keep draining reads, and flush a pending
tail before a blocking receive awaiting its reply. Empty `send` flushes a tail.

A `ConnectionError` has a `ConnectionErrorKind`: `TimedOut`, `Exited` before
the connection opened, a `PeerMismatch` of the endpoint's server, a capability
that the VM `Rejected`, a session that the VM `Closed` or `Reset`, a `Protocol`
that the VM broke, another `Io` failure, or a connection that an earlier
failure `Ended`. `ConnectionError::is_lost` tells a closed or reset session,
after which the caller may connect again. It keeps its description and the
original cause of a failure that has one, which an `Exited` failure does not,
and converts into the crate's `Error`, whose source it then is: `TimedOut`,
`Exited`, and `Io` keep their kinds, and any other failure is `Protocol`.

`Console::connect`, or `Launched::console`, connects to the boot console of a
VM launched with a `ConsoleAttachment::Listener`, with the same check of the
endpoint's server, and reads the console's output and writes its input with
deadlines. A VM without a console listener is `Unsupported`. A restore may
attach a listener to a boot console that its capture left disconnected, as
`nvx snapshot capture` leaves it so that a capture waits for no reader: the
caller then reads what the restored guest writes to the console, such as a
panic, an oops, or an out-of-memory kill, also after it restarted, from the
`VmOutputs` that it saved. That console keeps the captured device's policy and
discards the guest's output while no client is connected, so a client reads
what the guest writes once it connected, and the guest never waits for a
client that went away.

On Linux, the spawned child gets the caller's umask with the owner's bits
cleared, and the caller's own umask is unchanged. On Windows, it starts without
a console in its log-named job, and leaves the caller's job when the runtime
requests breakaway. A process that the caller starts while a spawn runs may
inherit the VM's handles, so a Windows caller coordinates its other process
starts with the spawn, for example with a lock of its own around both: the
spawn's inheritance lock is internal to it. Creation refuses Linux socket
names that OpenVMM cannot take before it creates any output, and checks the
whole Windows command line on every host; the spawn refuses a Windows VM
directory whose path is too long, before it creates a process.

### `nvx::host::snapshot`

On Linux, `BlocklessCaptureContext::at_launch` checks an explicit offline
candidate with fixed processors and memory, image machine identity, published
runtime digests and a read-only carrier inventory. It changes no cold-launch
default and grants no execution authority. `BlocklessSnapshotManifest::parse`
inspects the existing tierless, disk-free wire format without fabricating
platform disks, a clone policy or activation capacity; its artifact inventory
contains only the manifest, RAM and saved state. Runtime, CPU digest, shape and
effective command line must match the recorded launch. The reviewed device pin
admits a fixed single-queue TAP MAC and a retired dormant filesystem slot; active
shares and source-dependent network identities remain refused.

`vm::create_blockless_capture` is the explicit Linux launch opt-in. It adds the
distinct `openvmm-capture` destination and derives
`--microvm-mount-retire-on-capture` only when the approved context attaches its
read-only aggregate. Plain and ineligible cold launches pass neither new option.
After the caller freezes its workload and uses the existing guest Workload/Ram
ResumeMachine capture, `finish_blockless_capture` requires verified producer
exit and outcome `capture/success/0`. It moves only the exact flat output to
`capture` and returns its leaf, manifest-derived inventory with capture-time
sizes, and a path-free `BlocklessRestoreIdentity`. Partial, expired or uncertain
finishes preserve inputs and never authorize recapture or source resume.

The output is the same flat directory for publish and restore: only
`manifest.bin`, `memory.bin` and `state.bin`, never layout mapping or nested
`fs`, `rootfs` or `nvx`. `CaptureInventory` permits at most 63 distinct plain
root-level files, no leading dots, reserved completion name or
`nvx-handoff.json`; the transport owns that additional record within 64 entries.
The strict metadata bound is 1 MiB of manifest plus 256 MiB of saved state,
matching the reviewed device decoder; RAM has its exact captured size.
The canonical restore identity is bounded separately at 560 bytes by the SDK's
four 128-byte runtime identities and SHA-256 manifest digest.

`BlocklessSnapshot::open` checks that identity and exact flat inventory.
`vm::create_blockless_restore` admits only the same runtime, fixed shape/CPU and
fresh TAP MAC, no Boot or host filesystem; it passes neither `--mount` nor
`--mount-aggregate`, and creates a fresh capability, console and control
connection. It does not thaw or start a workload. Trusted guest time/entropy
repair and control reconnect run while the caller's guest freezer keeps the
workload held; the SDK alone cannot freeze arbitrary guest tasks. The
compile-only public probe in `examples/host-workflows.rs` shows preparation,
exit-proven finish and reconnect without release. Live device and paired-SDK
qualification remain separate from these offline mechanisms.

`Snapshot::open` checks the one strict snapshot format: a private directory of
exactly `key.bin`, `snapshot.json`, and `openvmm/`, which holds exactly
`manifest.bin`, `memory.bin`, and `state.bin`, plus `scratch.img` only for a
paired workload upper, every file regular, not a link,
and private to its owner, the artifacts' lengths those of OpenVMM's strict
manifest, and the canonical key consistent with that manifest. `KEY_FILE`,
`DESCRIPTION_FILE`, and `OPENVMM_DIR` name the root's entries. The description
must exist, but its contents are never read. Opening retains no file handle or
lock: the caller keeps the directory and its entries private and immutable
while it uses the snapshot.

`Snapshot::accepts(&config, &runtime, &now)` checks a restore against the
snapshot's verified metadata. A platform restore requires a layered root;
processors and memory between
what the capture booted with and its capacity; an image that fits the
placeholder, with its block sizes, and a scratch upper with the dormant
scratch's geometry, which it reads from the requested disks' metadata; the
NIC's presence, and its address, which an unnamed address inherits; the boot
console's attachment, a listener for a console captured as one, and a listener
or none for one captured disconnected; and the same backend, CPU profile, and
runtime identity. Its refusals are `Unsupported`, and a time contract that is
not eligible at `now` is `Unavailable`. `Snapshot::accepts_configuration`,
internal to `nvx::host`, makes those of these checks that the configuration
and the snapshot decide alone, all but the backend, CPU profile, runtime
identity, and time, and `Snapshot::accepts_hypervisor`, also internal, the
backend's check alone, so that `snapshot restore` can refuse them before it
provisions anything. `Snapshot::nic` returns the captured
NIC's presence and address, never a network policy: a platform restore supplies
its own, while a workload restore repeats the captured original policy.

A workload restore requires exact captured processors and memory, the same
metadata-sealed lower and geometry, root, upper, hostname, machine-ID mode and
resolved egress policy, with no shares or activation overrides.
`UpperConfig::PairedSnapshot { journal }` names no external writable file:
OpenVMM reads the immutable `scratch.img` input and materializes its private
copy, or requires copy-on-write when the contract declares it. A RAM upper
has neither scratch geometry nor scratch artifact. Neither workload shape
renders activation records, resource targets, absent-scratch options or
replacement network policy.

`SnapshotManifest::read` reads the `manifest.bin` that OpenVMM wrote for a
capture, strictly, retaining its tier, policy, typed `SnapshotDisks` and
OpenVMM snapshot ID, which may be zero. `SnapshotManifest::artifacts` derives
the only authorized artifact names and exact lengths. `SnapshotKey` is the
compatibility key that NVX derives from a capture's context and manifest: the
runtime identity, and the versions of OpenVMM's snapshot format, of the schema
of its saved device state, which only OpenVMM interprets, of its time ABI, and
of the guest-restore record, through which it is restored, the backend, CPU
profile and effective CPUID, topology, rates, resources, kernel command line,
disks, and devices of its machine, with the NIC's addresses and the identity of
the captured policy (complete deny-all for a platform template). A key has one
canonical encoding, version 1, which ends with the capture's time anchors and
identities. Its domain-separated compatibility digest is a `KeyIdentity`; the
[conformance vectors](tests/vectors/README.md) of version 1,
`tests/vectors/snapshot-key-v1.txt`, pin its encoding and identity.

The saved `nvx_snapshot_tier` token selects that version's layout in place;
platform bytes stay unchanged. A workload key adds optional scratch geometry
and a required `WorkloadSnapshot`: `SnapshotTier`, `RestorePolicy`,
`StorageGenerationId`, independent random `WorkloadArtifactId`, and a bounded
`WorkloadProjection`. The projection records the lower binding, root,
hostname, UID/GID, opt-in, hook and resolved original `CapturedNetworkPolicy`,
never a source sandbox's writable scratch path. Only the workload section's
tier and policy contribute to key identity; its generation, artifact ID and
projection do not. Workload publication names use the random artifact ID,
not the compatibility digest. No version bump or legacy decoder is added.

The captured network record retains `CapturedHostLoopback::Deny` or
`Outbound`. The latter is the CLI's default with `--net`: it permits
guest-to-host-loopback egress without publishing guest listeners, and renders
no `--host-loopback` option at capture or restore. Bidirectional `Allow`,
ingress and forwards remain forbidden. The hook is bounded to 512 UTF-8 bytes
before hex encoding, reserving about 1 KiB of the 2 KiB kernel command line
for other tokens; OpenVMM's final rendered check may lower that limit.

`DistroBindingRecord` and the plain `BindingSeal` fields make that lower
authority usable without the `cli` feature. `DistroBindingRecord::check`
checks only metadata of the image and its manifest, never reads or hashes
their contents, and never falls back to verification or replaces a stale
binding. Seals detect accidental changes, not malicious writers; workload
artifacts and their RAM must stay private to their owner.
`StorageGenerationId::random` and `WorkloadArtifactId::random` draw separate
nonzero 16-byte values. A RAM-upper chain keeps its storage generation; each
capture-capable scratch launch reserves a fresh generation.
`StoredSnapshot::open` inspects either family without clone or launch authority.
`Snapshot::open`, VM creation and restore-view linking still refuse
`instance-checkpoint`: public managed consumption instead uses store-level
ownership transfer and a non-cloneable permit, not independent linked views.
Instance capture keys and successor
plans require direct-claimed paired scratch; reusable clones retain private
copy or copy-on-write scratch. Format versions remain key 1, configuration 10
and capture plan 1, and platform key bytes are unchanged.
`TimeContract::eligibility` decides whether a VM may restore a capture at a
host's time, a `HostTime`, which `HostTime::now` samples as OpenVMM does: the
downtime must not be negative, and the interval by which a restore advances
the VM's time at most `MAX_DOWNTIME_NS`, the
[time ABI's 365 days](../doc/design/3.2-clock-and-time.md#328-downtime-and-continuity).
The bound, which the time ABI raised from 30 days, holds only where the
snapshot's guest and the restoring OpenVMM both have it, as those of each NVX
release either both have it or both lack it, and a snapshot restores only
under its runtime identity. An earlier OpenVMM refuses a restore beyond 30 days
before the guest runs, and an earlier guest refuses one too, but beyond about
104 days its kernel can hang the restore first, so a caller whose runtime pairs
a later OpenVMM with an earlier guest restores its snapshots within 30 days
itself.

`finish_capture(&VmDir, &CaptureContext, &Exited)` finishes a platform capture once its
VM provably exited: it requires a successful outcome, checks OpenVMM's snapshot
against the context, and writes `key.bin` and the informational
`snapshot.json` beside `openvmm/`. The caller moves only those three entries
into its own private snapshot directory. A failure can be corrected and retried
while the VM directory and the capture context stay intact. `CaptureContext`,
which `vm::Prepared::capture_context` returns, records a prepared capture's
checked configuration and effective devices, which the caller keeps to finish
the capture after a restart: NVX keeps no store of them.

`finish_workload_capture` instead requires a live context, the VM's exit
proof and its original successful `capture` outcome (category `success`,
status 0). It checks `VM/openvmm-capture`, moves it to
`VM/capture/openvmm`, then writes the key and description in `VM/capture`.
It leaves the restore view, sockets, logs and original outcome alone.
`WORKLOAD_CAPTURE_DIR` and `WORKLOAD_OUTPUT_DIR` name these two owned
locations. Neither finalizer publishes to a store or infers success from a
disconnect or exit status alone. Managed guest capture and CLI orchestration
are separate from this host-library mechanism.

### `nvx::host::config`

`VmConfig`: the configuration of a VM as one value, for its cold boot, its
capture, or its restore: its processors, its memory in MiB, its `RootConfig`,
the `View` that its workload has of it, its `NetworkConfig` if it has a NIC,
the `FilesystemConfig` of its host-path export, if any, the
`ConsoleAttachment` of its boot console, a `Listener` for a client or
`Disconnected`, whose device exists either way, and a `Boot`, what only a cold
boot takes: the caller's own kernel command-line tokens and, for a capture, a
`CaptureConfig`.

`Boot::memory_capacity_mib` must be `None`: OpenVMM reserves a memory capacity
only for a capture, whose capacity `CaptureConfig::memory.capacity` alone
supplies, and a cold boot without a capture reserves none. `VmConfig::check`
and command-line rendering reject any `Boot::memory_capacity_mib` with
`Unsupported`, with or without a capture, even if it matches the capture's,
rather than emitting a `--memory-capacity` option that OpenVMM refuses.

A root is `Blockless`, the guest's own system from its initramfs, or `Layered`,
a `LayeredRoot`: the path of an image and its `RootImage`, EROFS or a GPT disk,
with the identity that the guest expects, an optional bound of a GPT disk's
first partition, the `OverlayMode`, and the `UpperConfig` of the overlay's
upper, a scratch image with its `Journal` policy, a restore-only paired
snapshot upper with no caller scratch path, or RAM up to a cap of 1 to 90
percent of the VM's memory, 50 when the caller has no other
(`UpperConfig::DEFAULT_MAX_MEMORY_PERCENT`). A `NetworkConfig` holds the
`NetworkPolicy` that OpenVMM enforces and the NIC's address, an
`nvx::net::Ipv4Cidr`, if the caller names one: without one, a cold boot takes
`DEFAULT_GUEST_NETWORK`, `10.0.0.2/24`, and a restore the snapshot's.

`VmConfig::check` checks the whole value without reading the host, and fails
with an `nvx::Error` of kind `Unsupported` that names the first refusal, such
as a processor count other than 1, 2, 4, or 8, which OpenVMM's microVM would
refuse at every launch, or a caller's boot token whose name NVX reserves: the
root's and the view's tokens, `nvx_maps`, and every name beginning `virtfs_`,
as both Linux and the guest's init read them. Outside a fresh platform capture,
including on live captures, it also
refuses a caller's token that OpenVMM's machine profile owns and supplies
itself, as OpenVMM reads it, split at ASCII whitespace, such as `console=`,
`earlycon=`, `nr_cpus=`, a `virtnet_*` bootstrap token, or the control
console's `nvx_control_tty=`, which OpenVMM would refuse at every launch;
`Boot::command_line` lists them.
Outside a fresh platform capture too, it refuses a caller's clock parameter that OpenVMM's
time ABI refuses at every cold boot, `tsc_early_khz` or `lapic_timer_hz`, with
or without a value, read as Linux and the time ABI read the command line, a
dash matching an underscore.
`VmConfig::kernel_command_line` renders a cold boot's
command line: the root's and the view's tokens, `nvx_maps` when an export
exists, then the caller's text unchanged; a fresh capture's holds only the caller's
text, whose tokens must be among OpenVMM's platform tokens, and `maxcpus` when
the capture boots with fewer processors than its capacity. A live capture
retains the root, view, managed opt-in and hex-encoded hook tokens; OpenVMM
adds its workload tier token from the snapshot-tier option.
`VmConfig::mapping_table` returns the
export's mapping table, which the caller sends the guest in `MAPS` payloads, or
an empty one without an export, which it sends not at all.
`VmConfig::check_command_line` checks the configuration's part of OpenVMM's
command line against the Windows limit, on every host, with a reserve for the
runtime's files and the VM's outputs, and `process_command_line_units` and
`fit_process_command_line` count and check the Windows command line of any
program against `PROCESS_COMMAND_LINE_LIMIT`; the module's private
`command_line` submodule holds them, with the Windows quoting rules that they
count. Its private `disk_path` submodule holds the refusals of a block
device's path that OpenVMM could not attach as the requested raw image: one
with a comma, a semicolon, or unbalanced brackets, or with the extension of a
container format. `COMMAND_LINE_BUDGET` is the
1,024-byte x86 kernel command-line budget, including the terminating NUL.

A capture's `CaptureConfig` gives the processors and the memory that its VM
boots with and that a restore may grow it to, each a `Capacity`; the
`BlockGeometry` of the placeholder image and of the dormant scratch that a
fresh capture of a blockless VM attaches, which each restore replaces with its
own; or, for `DiskCapture::Live`, the real bound geometries, generation,
random artifact ID and workload projection; and the caller's `Invariants`, at
most 64 settings that NVX keeps without
interpreting them. `CaptureConfig::check` checks it without reading the host,
and `CaptureConfig::identity` returns the `CaptureIdentity` that names the
snapshots of a capture of a `VmConfig` on a `Runtime`: a SHA-256 digest of what
tells fresh captures apart, from the values alone. Live captures use their
random artifact ID followed by 16 zero bytes instead, without hashing.
Live boot resources equal their capacities and the configured VM's resources.
The module's private `identity`
submodule holds that identity and the digest that makes it, and its private
`invariants` submodule holds `Invariants`, with the check of a setting's name
and value that the snapshot key applies too.

### `nvx::host::restore`

`RestoreMachine::new(&GuestRestoreRecord)` orders a restore to its guest's
Ready without I/O, a clock, or a retry budget. The guest takes the record
from its restore packet, which the caller supplied with
`Prepared::supply_activation_record`. Once the caller reports
`RestoreInput::Spawned`, its `RestoreAction`s ask for the restore-ready event,
a verified control session, and, first in every session, the request for the
guest's Ready, and it checks that the guest's Ready echoes the record's
transaction. The caller performs each action with its own I/O and
protocol and reports what it observed, such as a lost session, after which
`Connect` comes again, the VM's verified exit, with its outcome report, or its
own expired deadline or cancellation. A matching Ready ends at `Done`, before
any mappings or workload. A failure is a `RestoreError`, with the
`RestorePhase` that failed, its `RestoreEvidence`, the `Attribution` that the
evidence supports, whether the guest may have run, and the original cause: it
stops no process and writes no record, and the VM stays the caller's.
`RestoreMachine::workload()` instead requires `GuestRestoreReady::Resumed`
after the same verified event and connection sequence, with no activation
record. A replacement session requests Ready again; cold and platform Ready
are refused. This mode ends after repair and thaw, without mappings or Start.
`RestoreEvidence::IncompatibleGuest` attributes to the snapshot a guest that
refuses the request for Ready because it awaits its record on its session, as
one captured before the restore packet carried the record does.

`ReadyListener` owns a restore's restore-ready endpoint, which `vm::create`
binds before the spawn: a mode-0600 Unix socket in the private VM directory on
Linux, or a fresh first-instance named pipe with an owner-only protected
access control list on Windows. `ReadyListener::receive` accepts only the held
VM process as its client: on Linux, through the socket's original peer, with
`SO_PEERPIDFD`, which needs Linux 6.5 or a backport, and without which it fails
with `ErrorKind::Unavailable` rather than trust a numeric PID. An exited held
VM is refused too. `ReadyListener::into_std` hands the same native listener to
a caller that drives its own I/O, which then checks its client as the module
documents, and `protocol::restore_ready::parse_ready_event` parses the event.

NVX's own binaries drive the machine with a blocking driver, private to the
crate.

### `nvx::host::network`

`NetworkPolicy` and `openvmm_arguments`, the one lowering of a network posture
into OpenVMM options, for the CLI and external orchestrators: the egress default
and rules, ingress, `HostLoopback` access, denied, `Outbound` from the guest
alone, or both ways, and its forwards. The lowering takes the names by which
messages refer to its inputs, such as `EgressRules::name`, so that callers'
messages name their own fields.

A proxy-only policy, `NetworkPolicy::proxy_only`, has one way out, a
`NetworkProxy` that listens on a port of host loopback, which the guest reaches
at the same port of its gateway, and whose URL as the guest sees it
`NetworkProxy::url` gives; the lowering refuses a proxy beside any other way
out.

Egress rules are lowered exactly into OpenVMM's IPv4 and IPv6 rules, as the
CLI's [egress policy files](#egress-policy-files) are, with at most 256 rules
for each action. `NetworkPolicy::native_egress_rules` returns a policy's
lowered rules, a `NativeEgressRules` of its allow and deny lists, without
reading anything on the host, and fails with an `Unsupported` error for a
malformed rule or for an action that needs more than 256 rules.
`openvmm_arguments` refuses them too, even in a policy for which it attaches no
network device: a deny default without allow rules, ingress, host-loopback
access, or a proxy.

On Linux, `TapConfig` names the guest MAC of a preconfigured caller-owned
TAP. `Prepared::attach_tap` owns its close-on-exec descriptor for a cold,
NIC-free launch, adding no portable network policy; `Prepared::tap` returns
the runtime configuration. Capture, restore and guest restore records
refuse it. See [the ownership and launcher contract](../doc/library.md#a-caller-owned-tap).

### `nvx::host::filesystem`

`FilesystemConfig::Aggregate` keeps the existing `ExportPlan` and its bind
mappings. `GuestAggregate` instead takes an `AggregateExport` with a custom
mount target and strictly sorted `NamedChild` entries. The custom init mounts
and manages it without `nvx_maps` or an NVX mapping table. `Owner::Passthrough`
keeps guest identities on Linux; `Limits::Workload` selects provisional bounds.
Guest-managed aggregates are cold-only: capture, restore and guest-restore
records refuse them. CLI format-10 export records still accept only the
existing `vmm` and `caller` owners.

The `ExportPlan` of host paths through OpenVMM's aggregate virtio-fs device, for
a root's `ReservedTargets`, the blockless root's or the container root's: its
children and its ordered binds, which give the host-mapping table, paths only;
`ExportPlan::check`, which checks a recorded plan without reading the host, and
the plan's mapping table, `ExportPlan::guest_table`; and `guest_path` (also at
`nvx::`), the guest path at which the host-path convention places a resolved
host path. A `VmConfig` lowers the plan into OpenVMM's options and its
`nvx_maps` boot token internally.

OpenVMM resolves the plan's paths only when it starts, so the caller keeps them
naming the objects that it means, as the module documents: across the launch
race, from its own checks of the host until OpenVMM opens the paths; through a
writable-part recheck before each later launch, since a workload that may write
a part of a child can move a mapped or denied object there and put a decoy at
its path; and for each durable denial, which holds only while its path names
the object that it hides.

The planner, which turns the mapped host paths at their guest targets, their
denied, allowed, and write paths, and the owner into a plan, with the pins of
the objects that a workload could move, and the checks of those pins and of the
plan's host objects before each start are the CLI's path rules, private to the
crate (feature `cli`). The CLI records the pins beside the plan.

### `nvx::host::process`

Verified process references. A `ProcessRef` names one process by its ID, its
start time, and the `BootId` of the host boot during which it started.

`Process::open` returns `Opened::Running(Process)` only after checking the
recorded boot, ID, and start time. It holds the process through a pidfd on
Linux or a process handle on Windows, whether or not the caller started it,
so that waits and termination never reach a process that reuses its ID.
`Opened::Exited(Exited)` proves that the recorded boot ended or no running
process matches both its ID and start time. A process whose identity this
user cannot check makes `Process::open` fail rather than report an exit.
Linux hosts without pidfds poll the reference instead, and cannot terminate
the process.

`Process::wait(deadline)` returns `Some(Exited)` only after verified exit, or
`None` when the deadline passes without confirmation. `Exited` proves exit,
not an exit status, and cannot be made by a caller. `Process::exit_handle`
returns an independently owned duplicate of the pidfd or process handle, which
a caller registers with its own runtime, or none on a host that only polls.

`Process::bytes_read` reports how many bytes the process has read through the
operating system's read calls, and `own_bytes_read` how many the calling
process has, on Linux with what the children that a process reaped read.
Neither counts what a process maps from a file, as OpenVMM maps the memory of
a snapshot that it restores.

`Process::exit_handle` fails with an `nvx::Error` of kind `Io`, and the other
calls with the I/O errors of the operating system.

### `nvx::host::report`

`read` returns OpenVMM's outcome report of a VM: a `Report` of its outcome's
category and status code and of whether its teardown completed, without the
report's free-form fields. A missing report is `Ok(None)`, and an unreadable or
malformed one an `Io` error, which retains the underlying error.

### `nvx::guest`

The guest's side of the library, for any guest init or agent on Linux: the
modules below, and `GenerationId`, a VM's generation ID. `nvx` builds no guest
space and runs no execution: each init does both, as the
[guest-agent guidelines](../doc/guest-agent-guidelines.md) describe, and
nvx-init does both for NVX. The module also holds NVX's guest programs, in
modules that `#[doc(hidden)]` hides, whose `main` each guest binary calls; see
[Guest binaries](#guest-binaries).

### `nvx::guest::mappings`

The mapping values, `Mapping`, `Access`, `Kind`, `InvalidMapping`, and
`MAX_PATH_BYTES`, and `MappingTable`. A `Mapping` names a relative source, or
an empty one for the source root itself, such as a directory export's root, an
absolute target, its `Access`, and optionally the `Kind` that its source must
have.

`MappingTable` keeps a guest agent's account of a host mapping table: the
mappings that the host hands the agent in `MAPS` parts once it is ready, after
it announced how many, with the `nvx_maps=` token of the kernel command line,
which `MappingTable::announced` reads, or as an adapter's own protocol has it,
which `MappingTable::new` takes. `MappingTable::apply` checks each part against
the announcement and the entries applied in order, and refuses one that does not
decode, holds no entry, does not continue the table, ends past the
announcement, or maps the export's root, which an empty source names, as a
`TableError::Refused` at the entry that it expects next, which changes nothing.
It hands the part's mappings to the caller, which applies them beneath the root
of its choice, through its own mapper; the first that fails latches the table,
which reports it as a `TableError::Failed` with its entry, and refuses every
later part. The table is complete once every announced mapping is applied, and
none failed, and an init starts no workload before then, as the
[guidelines](../doc/guest-agent-guidelines.md#the-hosts-mapping-table) require.

The mapper through which nvx-init and NVX's managed agent apply the table is
part of [nvx-init's space](#nvx-inits-space), private to the crate. The managed
agent applies its table beneath `/` in direct mode, and the table refuses an
empty source, since the export is an aggregate, whose root lists its children,
and NVX's hosts, whose exports are all aggregates, send none.

### `nvx::guest::control`

`Connection`: the guest's end of its VM's control connection over a byte
stream, such as the control console: an ordered stream of bytes in each
direction between the guest and the host's program, which speak a protocol of
their own over it. `Connection::receive` returns the session's resets,
`Event::Reset`, which the guest acknowledges with `Connection::acknowledge` once
it abandoned the earlier session's work, and the program's bytes,
`Event::Data`; `Connection::send` sends the guest's. The connection keeps the
session's framing, checks, and flow control to itself, and fails with a
`ConnectionError` of a `ConnectionErrorKind`. It never reads past what it
returns next, so a guest that polls the stream, through `Connection::get_ref`,
before it receives sees everything that the connection has not returned. NVX's
managed agent runs its sessions on the same crate-private driver.

The host speaks first in each session: `Connection::is_host_ready` is false
after attach, a reset, and its acknowledgement, and becomes true after
`Event::Data`. A premature nonempty send on a live connection fails with
`OutOfOrder`, writes nothing, and leaves the connection usable.

### `nvx::guest::terminal`

`Terminal`: the terminal on which a guest agent serves its session, such as the
VM's control console, as a byte stream. It opens the terminal, waiting while the
kernel sets it up during boot, puts it in raw mode, so that it passes the
session's bytes as they are, and drains it, so that it sends what the agent
wrote before the agent ends the VM. NVX's managed agent and other guest agents
serve their sessions on it.

### `nvx::guest::time`

x86_64: `TimeAbi`, the boot steps of NVX time ABI v1 as typed calls in the
caller's process, for any guest init or agent: the cold-boot time step and,
separately, the start of the time daemon in a child process that the caller
supervises, and the VM generation ID.

The ABI's capture request, which repairs the time of a restore, and the
restore's finish are private: `nvx::guest::snapshot::capture` runs them, and
hands the restore's fresh entropy to its repair in memory, as an owned `Seed`,
while `nvx-time capture` writes it to a file.

Just before it writes the snapshot port, a `CaptureRequest` holds the wall
clock at the declared TSC rate, without the host's clock correction and without
a phase slew in flight, so that a restore's advance of the TSC by the downtime
counts in the monotonic and boot-time clocks as the downtime itself; the repair
of a restore holds the host's correction again, and so does a request that
returns in a VM that continues. A hold that fails is a violation of
conformance check C10, which fails the request before it writes the port.

A violation of the ABI stops the VM in enforcing mode, with the time ABI's
status, as `nvx-time` does; in strict mode, `TimeAbi::strict`, which a caller
that owns the VM's exit status and shutdown selects, the call fails with the
`Violation`, whose `status` is the one with which enforcing mode stops the VM,
and the time daemon enforces the ABI all the same, while the single-call
snapshot capture below prepares strictly.

A call takes the permission for OpenVMM's ports on the calling thread for each
port transaction alone, and fails with `TimeError::PortRelease` if the thread
may still hold some of it, which a process that it started would inherit, and
from which NVX's guest programs start none. No call waits for a child that it
did not start.

`nvx-time` runs its steps through them.

### `nvx::guest::snapshot`

x86_64: `capture(&Devices, Disks::Fresh, RestoreMode::ActivatePlatform, deadline)` composes the platform
template's mount checks, strict time checks, stall-detector suppression,
generation ID and capture request, without inspecting or freezing the
caller's executions. `Devices` names the distro and scratch devices by their
MMIO base values and the host filesystem by its virtio-fs tag. `Mounted`,
`Origin` and `MOUNT_TABLE_LIMIT` describe a mount refusal.

Every step and wait before the request, including runtime-lock acquisition
and rollback, shares the caller's absolute deadline. The request itself has
no deadline while the host saves stopped processors. If no snapshot was
taken, `Captured::Continued` reports that the detectors were restored.

`CaptureFailure` reports its `stage`, `cause` and `disposition`: `Resumed`
only when no suppression owned by this call remains, or `MustEnd { status }`.
A strict time violation preserves its actual status. A `PortRelease` remains
the cause even if detector rollback also fails. Request and release failures
are final.

After the time core's existing clock correction, `capture` runs the clone's
existing repair inline. `Captured::Restored(Repaired)` returns only once its
processor and memory targets, reseed and finish completed. `Repaired` reports
the generation ID, CPU count, memory size and acknowledgement instant; every
repair failure is `MustEnd` with the existing `RepairError`'s status and detail.
Fresh platform restore packets must carry no network settings; even an
otherwise empty network policy is explicitly refused.

`Disks::Workload { upper }` with `RestoreMode::RestoreMachine` keeps an
already assembled and frozen root, requests the paired policy for either
upper, and refuses activation, resource targets and replacement network.
Its `MachineRepair` callbacks refresh identity and run the runtime hook once,
after reseed and before acknowledgement. nvx-init retains the initramfs,
workload, machine-ID and scratch descriptors across its switch, coordinates
cgroup then scratch freeze, and returns to the workload root before scratch
then cgroup thaw. Hook output goes to drained pipes, not scratch; a failure
ends the clone without acknowledgement or thaw. After RESET, PING gets
`GuestRestoreReady::Resumed`, encoded as the single byte `2`, and EXEC needs
no activation. Both the cold and platform-activated Ready forms stay distinct.

The caller owns its transport. After answering the capture request, send
nothing until `capture` returns. After `Continued` or a `Resumed` failure,
report on the same session. After `Restored`, take the session's reset,
`Event::Reset`, then call `Connection::acknowledge` on that connection before
receiving the guest-restore record.

### `nvx::guest::restore`

x86_64: the guest restore of each clone that a restore of a snapshot starts,
once `nvx::guest::snapshot::capture` repaired it, for a guest init or agent,
whether or not it is PID 1. The guest restore itself holds no admission fence
and starts no process.

In a clone, the capture repairs the restore before it returns: it checks that
the online CPUs are a prefix that the restore's processor target does not
undercut, brings the target's other CPUs online through sysfs, and verifies
them; with a memory target, it checks, before it adds any memory block, that
the kernel's block size is 128 MiB and that the restore's ranges continue the
captured RAM in logical order, with no gap, overlap, or range in the MMIO
aperture, while the host bounds the target by the snapshot's capacity, then
adds and onlines the blocks through sysfs, as `nvx-snapshot` does, and verifies
them; it reseeds the kernel's random number generator with the `Seed`, having
drawn no randomness before, and drops it; and it finishes the restore through
the time ABI, with the CPUs that the restore brought online and the
acknowledgement when the host gates its input until then, which hands the
deferred time work to the time daemon that the caller supervises.

It returns the `Repaired` clone, with its generation ID, its online CPUs and
memory, and when it acknowledged the restore. It adds no memory block twice,
and reseeds and finishes at most once.

Each failure is a `RepairError`, with its `RepairStage`, its `RepairCause`, and
the repair's `RepairProgress`, and `RepairError::status` selects the status, of
`nvx::protocol::status`, with which the caller ends the VM.

The capture and the repair take the time ABI in strict mode, so that a violation
of it fails them, with its status, rather than stopping the VM, and only the
time daemon enforces it.

A `GuestRestore` of the `Repaired` clone, or, with
`GuestRestore::with_resources`, of the resources and the instant of the
acknowledgement that a repair reports, as in an adapter's tests, then takes the
clone's own configuration from the host, in the activation record of its
restore packet, which `Repaired::activation_record` returns, and reports Ready
on the clone's control session: a state machine without I/O, independent of any
framing, to which the adapter passes the record, and what its session
receives, as a `GuestRestoreInput`, and which returns the `GuestRestoreAction`
that the adapter takes.

`GuestRestore::accept` decodes the record with `GuestRestoreRecord::decode`, and
accepts only a clone's, with a restore section, that expects the CPU count and
the memory size that the repair reports, before any side effect, and a packet
without a record fails; the adapter applies the record in its own space at
once, without waiting for the host, by the guest restore's deadline, as
nvx-init applies it with [its space](#nvx-inits-space). `MACHINE_ID_FILE` and
`RESOLVER_FILE` name the generated machine ID's file and the resolver file in a
root's runtime directory.

`GuestRestore::complete` then returns the `GuestRestoreReady` that Ready
reports beside the adapter's own identities, that the guest restore applied,
with the record's transaction ID, after which the host's mapping table and
start follow in the adapter's order, as after a cold boot, and
`GuestRestore::start` records the start.

The clone's session runs beside the guest restore: the adapter acknowledges each
reset, the one that the restore queued for the NVXS session and any later one,
and answers the host's request for Ready, the first request of each of its
sessions, with Ready, since OpenVMM's broker refuses the guest's records while
no host is attached, which the guest cannot tell. A request for Ready while the
record applies joins the guest restore, and gets what its completion returns
unless a reset abandoned it, one once the record applied makes the guest restore
ready, and one once the clone is ready gets the same result, also in a later
session; any other request before Ready, or a failed guest restore, is final.

Its deadline, which the caller chooses, and which nothing extends, starts at the
restore's acknowledgement, and the adapter ticks it however its input trickles
and its output blocks. Each failure is a
`GuestRestoreFailure`, with its `GuestRestoreState` and `GuestRestoreCause`, and
never powers the VM off: the adapter ends it.

### `nvx::guest::reseed`

`Seed`, `Seed::read`, and `reseed`: a restore's fresh entropy, which starts with
its `GenerationId`, and the reseed of the kernel's random number generator with
it, in the caller's process. A `Seed` keeps its bytes in one allocation, which
no move copies, zeroes them with volatile writes when it is dropped, can't be
cloned, and formats none of them. `nvx-reseed` runs them.

## Egress policy files

The crate's private `host::network::policy`, which only the CLI builds (feature
`cli`), compiles the egress policy files that `nvx run` and `nvx sandbox`
take with `--network-egress-policy-file`
([format](../doc/run.md#run-openvmm-directly)), and whose rules
[`egress compile`](#egress-compile-path) prints. It replaced the former
`scripts/nvx_tools/egress_policy.py` when `nvx.py` delegated to `nvx`, and
compiles the policies that it compiled to the same rules, but reads policy
files as strict JSON
([microsoft/nvx#729](https://github.com/microsoft/nvx/issues/729)).

- A policy is at most 1 MiB of UTF-8 JSON, as RFC 8259 defines it, whose root
  has only `allow` and `deny` arrays: `NaN`, `Infinity`, numbers beyond the
  range of a double, a repeated field, and arrays and objects nested more than
  32 deep are errors. A port is an integer, written without a fraction or an
  exponent.
- Rules take the MXC form, with optional `to` destinations (`cidr` and
  `except`) and `ports` selectors (`protocol`, `port`, and `endPort`), or the
  legacy flat form (`cidr`, `except`, `protocol`, `port`, and `endPort`).
  Protocols are `tcp`, `udp`, `icmp`, and `any`, and TCP and UDP take one port
  or a range. A CIDR is read as Python's `ipaddress.ip_interface` reads it:
  host bits are cleared, IPv4 netmasks such as `/255.255.0.0` are accepted, and
  IPv6 scopes are refused.
- Each action, `allow` or `deny`, lowers to at most 256 native rules:
  exceptions are subtracted, destinations merge into the fewest networks, rules
  for every port of a protocol subsume the narrower rules that they cover, and
  a sweep over the port boundaries merges overlapping and adjacent ranges. The
  rules sort by family, address, prefix length, protocol, and ports, and read
  `CIDR`, `CIDR:PROTOCOL`, `CIDR:PROTOCOL:PORT`, or `CIDR:PROTOCOL:FIRST-LAST`.

`openvmm_arguments` lowers `NetworkPolicy` rules the same way: an
`EgressRule` is a policy file's MXC rule, its messages name
`EgressRules::name` where a file's name `allow` or `deny`, such
as `network.egress.allow[0].to[1].cidr is not a valid IPv4 or IPv6 CIDR: "x"`,
and the checks that only `NetworkPolicy` has, such as the host-loopback ones,
stay in `openvmm_arguments`. `nvx sandbox` reads the rules that a policy
file compiles to, like those of `--network-egress-allow` and
`--network-egress-deny`, back into `EgressRule`s as OpenVMM reads native rules,
and lowers them again with the rest of its policy, which renders compiled rules
unchanged.

A message names the field that breaks the format by its path, or the file, and
says why, quoting values as Rust does, as in
`allow[0].ports[0] has duplicate field "port"` or
`egress policy file policy.json is not valid JSON: expected value at line 1
column 1`. Messages name files as they were given.

The tests take their expectations from the format, rather than from what the
Python compiler did, which a fixture recorded until
[microsoft/nvx#729](https://github.com/microsoft/nvx/issues/729) retired it. A
reference model of policies, written from the format that
[`doc/run.md`](../doc/run.md#run-openvmm-directly) documents, decides which
packets the rules of an action match, and which packets the native rules that
it lowers to match. Properties then hold for the policies that a `proptest` port
of the generator of the fixture's random corpus draws, and for networks at the
ends of each family's addresses: each action lowers to canonical native rules,
none redundant, that match exactly what the model matches, at one point of every
cell that the boundaries of the networks and port ranges delimit; an action is
refused exactly when it needs more than 256 native rules; the order of the
rules, repeated rules, and networks split into their halves change no lowering;
`allow` and `deny` lower independently; and policy files, their values, and
`NetworkPolicy` rules compile alike and deterministically, or fail with an
error. A test of each rule of the format's grammar checks the field path, or the
file, that each refusal names, a fragment of its reason, and its error code.

## Distro bindings

Three separate checks guard the distro layer of a sandbox, and only explicit
verification reads it. The bindings and the seals that they record are private
to the crate, for the CLI:

- `options::validate_sandbox_entrypoint` refuses the entrypoints of systemd,
  which the sandbox security profile does not run. Every launch applies it,
  whether or not the layer has a manifest, and it reads nothing.
- `DistroBinding::verify` verifies the layer explicitly. With a manifest,
  `LAYER.manifest.json`, beside the layer, it reads the manifest, hashes the
  whole layer, compares the digest with the manifest's `artifact_sha256`, and
  then refuses a `systemd` package, in the order and with the messages of
  `nvx.py`. The manifest's `artifact` must name the layer as the host compares
  file names: on Windows, whose file names ignore case, in any case, of letters
  beyond ASCII too, and exactly elsewhere. A layer without a manifest passes
  unread. It reads each file through the file that it opened, and fails if the
  file's metadata changed meanwhile.
- `DistroBinding::check` compares the layer and its manifest with a binding
  from their metadata alone, and returns the layer, open, as a
  `CheckedDistro`. It never reads, maps, or hashes either file.

A `DistroBinding` ties the `FileSeal` of the layer to the seal of its
manifest, or to the manifest's absence, to the revision and result of the
distro policy, `DISTRO_POLICY_REVISION`, and to the layer's format and the
identity that the guest expects of it: the UUID of an EROFS layer, or the disk
GUID of a GPT disk, which `SandboxLayer::gpt` names. It comes from explicit
verification. `check` fails for a binding of another version, layer, format,
or policy revision, a verdict that rejects the layer, a layer whose identity,
kind, length, or times changed, and a manifest that appeared, disappeared, or
changed. A binding of a layer without a manifest holds only while nothing is at
the manifest's path: unlike verification, which finds a manifest as
`Path.exists` does, `check` refuses a path whose lookup fails for another
reason than a missing file, unless the lookup shows that the manifest's name is
longer than the path's file system takes, which no file can have, as on ext4,
tmpfs, or NTFS for a layer whose name holds more than 241 bytes or UTF-16 code
units. A missing or stale binding fails: no runtime operation registers,
verifies, or hashes a layer on its own. Hashing belongs where layers are built,
installed, or staged, and to diagnostics.

On Linux, a seal holds `st_dev`, `st_ino`, the file type, `st_size`, and
`st_mtime` and `st_ctime` with their nanoseconds; on Windows, the volume serial
number, the 128-bit file ID, the kind, the length, and the last write time. A
seal detects accidental change, not deliberate tampering by an account that can
write the sealed files. Callers therefore stage layers and their manifests
read-only, in a directory that only their own account can write, never rewrite
them in place, and bind a replacement anew. The checked layer is a plain owned
`File`, which no child process inherits: an owned descriptor on Linux, and on
Windows an owned handle that denies other opens for writing or deleting the
layer, so that nothing modifies, renames, or replaces it while it is held.
Read-only opens, such as OpenVMM's open of a sandbox's layer, share it.

`nvx sandbox run` and `provision` verify the distro layer in their
preflight, at the path given. `provision` records the layer at its resolved
path, as it records every path, with the binding of the layer there, under
`distro_binding` in `config.json`. When the path given is a link to a layer of
another name, `start` checks the manifest beside the link's target, so
`provision` verifies the layer there as well, and it records only a binding
that the check accepts there. `start` checks the binding just before it
launches OpenVMM, which opens the layer at its path; see
[Images by path](#images-by-path). `run` and `start`
launch the image of the format and the identity that the binding records, an
EROFS layer or a GPT disk, over a scratch or a RAM upper, the layered root that
nvx-init assembles. A configuration of the current format without a binding
fails with `sandbox configuration has no distro binding`, one of an earlier
format, as `nvx.py` wrote, as an unsupported format, and a stale binding with
what changed, such as `LAYER changed after its distro binding was made: its
length differs`; each adds `deprovision the sandbox and provision it again`,
since a new provision verifies the layer again.

## Images by path

A launch names its images by path: OpenVMM opens the distro layer and the
scratch image at the paths that the VM's configuration holds. Their checks,
`DistroBinding::check` and `ScratchBinding::check`, find a staged image
unchanged from its metadata alone and return it open, but what takes an image's
path after its check is what OpenVMM opens. Callers therefore stage their
images in a directory that only their own account can write, as
[Distro bindings](#distro-bindings) and the docs of the crate's private
`host::sandbox::distro`, `host::sandbox::scratch`, and `host::seal` require, so
that no other account can replace a checked image. On Windows, a checked distro layer also
denies other opens for writing or deleting the layer while it is held, and the
scratch image's guard denies deleting and renaming the image. `nvx sandbox
start` and `run` check the images just before they create the VM, and hold the
checked files until the guest is ready, or, for `run`, until its VM has exited.

`nvx sandbox` rejects disk image paths containing commas, semicolons, or
improperly nested square brackets with `ErrorKind::Unsupported`, including the
resolved paths that `provision` records. Balanced brackets, as in
`layer[1].erofs` or `layer[[1][2]].erofs`, are supported; an unclosed `[`, an
unmatched `]`, or reversed `][` is not. `run` and `provision` apply these checks
before launching OpenVMM or recording a sandbox, and `start` checks recorded
paths again. They also reject an image path whose lowercase extension would
make OpenVMM attach the image in a container format, such as `.vhd` or `.vmdk`,
rather than raw: `run` and `provision` before launching OpenVMM or recording a
sandbox, and `start` before it launches OpenVMM.

A sandbox's scratch image is a file of its own: `nvx sandbox` rejects a scratch
image that is the distro layer, by path or through a hard or symbolic link,
which OpenVMM would attach as both the read-only layer and the writable
scratch, with `ErrorKind::Unsupported` and `ext4 scratch image SCRATCH is the
same file as the distro EROFS layer LAYER; a sandbox needs a scratch image of
its own`. It compares the images' device or volume and file IDs, at the same
points as the checks of their paths.

The scratch image, which the VMM writes, has a binding of its own, a
`ScratchBinding`: its platform scheme, its device or volume and file ID, its
kind, a regular file, and its length, which fixes the guest's block device, in
a versioned serde form without times. `ScratchBinding::bind` makes it without
reading the image, and `ScratchBinding::check` opens the image, compares it with
the binding from its metadata alone, and claims it for one sandbox at a time,
until the sandbox's VMM exits, then compares it again, since the launch whose
claim it waited for may have changed it. On Linux, the file ID is the inode
number, which a file that is created once the image is removed can take again,
so a replacement made that way, with the image's length, passes the check. A
check that finds the image claimed waits until its deadline, such as
`CLAIM_RELEASE_WAIT` from now, and then fails with `ErrorKind::TimedOut` and the
code `scratch-claimed`. On Linux, the claim is an exclusive `flock` lock of the
checked descriptor's open file description, which the VMM inherits and holds; a
process that another thread spawns holds a copy of the descriptor from its fork
until it executes its program, which the wait covers. On Windows, the check's
handle is a guard that holds no access to the image's content, shares reading
and writing, and denies deleting and renaming the image, and the check makes
sure that no other process has the image open for writing, as another sandbox's
VMM does, then opens the image for writing, sharing every access, as the claim's
handle. The VMM inherits the claim's handle, or for a restore, whose scratch
image OpenVMM opens only while no other handle may write it, the guard, which
then holds the claim: so it holds the claim from its start, even if the
launcher ends before the VMM has opened the image. Claims exclude the launches
of NVX, not a process that writes the image on its own.

Images are raw: OpenVMM attaches a file's bytes as they are, and would choose a
container format by a file's extension, which the checks of a launch refuse, so
a caller whose images use a container format, such as a fixed VHD, stages a raw
file. A restore also refuses a read-only image whose extension is a lowercase
`iso`, which OpenVMM attaches raw to a cold boot but refuses for a restore's
blocks, all of which are snapshot-capable. Staging and the checks read no
content of the images.

`nvx sandbox provision` records the scratch image's binding under
`scratch_binding` in `config.json`, at the image's resolved path, and `start`
checks it after the distro binding, and launches OpenVMM, which inherits the
image's claim. A scratch image that changed fails as a distro layer does, such
as with `IMAGE changed after its scratch binding was made: its length differs;
deprovision the sandbox and provision it again`, and one that another sandbox
claims with `another sandbox claims the ext4 scratch image IMAGE`. `run` binds
the scratch image itself, checks the binding and claims the image as `start`
does, and holds the claim until its VM exits. A sandbox whose upper is in RAM,
`--upper ram`, has no scratch image: `provision` records its `upper` as RAM,
with its cap, and `null` for `scratch_binding`, and neither `start` nor `run`
binds or claims one.
## Sandbox input contract

The crate's private `host::sandbox` is the launch profile of `nvx sandbox`,
which only the CLI uses (feature `cli`), but for the block geometry that
`nvx::host::vm` and `nvx::host::snapshot` read and the tag of the shares'
virtio-fs device, which a snapshot's key names: the workload identity that
`--workload-user` names; the live shares of `--mount`, their guest targets and
the reserved ones, their access policies and owner, and the checks of their host
paths, which it plans through the private planner of `nvx::host::filesystem` for
the container root; and the checks that `nvx sandbox` and `nvx run` apply
to their options: the attribution of `--mount-deny`, `--mount-allow`, and
`--mount-write` to shares, the systemd entrypoint check and the explicit
verification of the distro layer, the targets of `nvx run` shares, and the
managed exec environment. Its image staging, the `layer`, the `distro` and
`scratch` bindings, and the seals of the private `host::seal` that they record,
is described in [Distro bindings](#distro-bindings) and
[Images by path](#images-by-path).

The sandbox launch profile specifies its own inputs rather than emulating Python.
A UID or GID contains only ASCII decimal digits, without signs, whitespace,
underscores, or Unicode digits, and is in `1..4294967294`. A layer UUID is
canonical lowercase hyphenated text; braces, a prefix, uppercase, and
unhyphenated forms are refused.

The CLI's sandbox configuration records hold no resource limits: the VM is the
limit of a sandbox's workload. See [Specification tests](#specification-tests).

Managed exec environment files and distro manifests are strict UTF-8 JSON,
read with `serde_json`; non-finite numbers, numbers beyond the range of a
double, and unpaired surrogate escapes are refused, including in otherwise
unused manifest fields. Distro manifests are read as egress policy files are,
so that what they accept does not depend on the features of `serde_json`, such
as `arbitrary_precision`, which another crate of a build may enable: no object
repeats a field, and arrays and objects nest at most 32 deep. The manifest
`format` is the integer `1`, not `true`, `1.0`, or an object such as
`{"$serde_json::private::Number": "1"}`. Environment files contain an array of
strings, at most 1 MiB before parsing; each `KEY=VALUE` entry still obeys the
256-entry and 4096-byte limits. Diagnostics quote values with Rust debug
formatting and retain native JSON/I/O error details rather than Python's
`repr`, codec errors, or `json.loads` messages.

Entrypoints, workload arguments, and guest mount targets must each remain one
unquoted kernel token: no whitespace, control characters, double quotes, or
UTF-8 byte that Linux treats as whitespace (including `0xa0`). `nvx sandbox
start` and `run` check the kernel command line that they launch, and
`provision`, before it records a sandbox, the one that every start of the
sandbox would launch: the caller's `--cmdline` uses Linux's parameter
splitting, including quoted values and hyphen/underscore name equivalence, and
is checked as the launched line holds it, untrimmed, and through the guest
bootstrap's whitespace-only token view too. Reserved `nvx_*` and `virtfs_*`
names cannot be hidden inside quoted values or behind leading Unicode
whitespace; a `--` or unclosed quote that hides the tokens that OpenVMM appends
is refused, and so are a token that OpenVMM's machine profile owns, such as
`console=` or `nr_cpus=`, and a clock parameter that OpenVMM's time ABI
refuses at every cold boot, `tsc_early_khz` or `lapic_timer_hz`, which
`VmConfig::check` refuses.

Host paths are the host's own, which `std::path` holds: spelled with their
components alone, as `Path::components` reads them, with backslashes on
Windows, and resolved by `std::fs::canonicalize`, with the components that do
not exist yet resolved in order. A `..` after a missing directory cancels that
directory, so `missing/../state` names `state` without creating `missing`.
Existing symbolic links are resolved before applying a following `..`, even
after a missing component was cancelled. A dangling link followed by `..` still
fails rather than cancelling the link; permission, non-directory, and other
errors besides a missing path still fail resolution. Paths that are not valid
Unicode are refused. The
filesystem queries are those of `std::fs`, and the identities of files those
of the crate's private platform layer: the device and inode on Unix, and the
volume serial number and the 64-bit file index on Windows.

Every host path becomes absolute through one function, which joins a relative
path to the current directory without consulting the filesystem, so it
resolves neither symbolic links nor `..` components. On Windows, share roots
and policy paths such as `D:relative` use native per-drive resolution when the
drive differs from the current directory's, and UNC paths keep their share
root. A policy path must still lie in its share when the export planner applies
containment checks.

## The nvx CLI

The `cli` feature builds the `nvx` executable, which runs NVX's microVMs
and sandboxes, a faithful port of the former runtime steps of `nvx.py`
([microsoft/nvx#359](https://github.com/microsoft/nvx/issues/359),
[microsoft/nvx#638](https://github.com/microsoft/nvx/issues/638), and
[microsoft/nvx#725](https://github.com/microsoft/nvx/issues/725)):

```text
nvx [-h] [--root PATH] artifacts
nvx [-h] [--root PATH] download [--repository OWNER/REPOSITORY] [--hypervisor HYPERVISOR]
nvx [-h] [--root PATH] egress compile PATH
nvx [-h] [--root PATH] run [OPTIONS]
nvx [-h] [--root PATH] sandbox [run|provision|start|exec|stop|deprovision] [OPTIONS]
nvx [-h] [--root PATH] snapshot capture NAME [OPTIONS]
nvx [-h] [--root PATH] snapshot restore NAME [OPTIONS]
nvx [-h] [--root PATH] snapshot release NAME --store-dir PATH [--timeout SECONDS]
```

```bash
cd nvx
cargo build --release --locked --features cli   # target/release/nvx
target/release/nvx run                          # the checkout's artifacts
```

Every NVX release package ships the release build as `bin/nvx`, a static
`x86_64-unknown-linux-musl` executable, in the Linux packages, and as
`bin/nvx.exe`, with a static C runtime, in the Windows package, with its
provenance in `provenance/nvx.provenance.json`
([Package and source delivery](../doc/distribution.md)). The `nvx` of an
extracted release runs as is: without `--root`, it uses the release that holds
it; see [Artifact root](#artifact-root). A checkout builds its own with Cargo,
and [`download`](#download) installs the other artifacts of a release into it,
as its first `run` does; see [Usage](../doc/usage.md#nvx).

The scenarios of `nvx.py test-microvm` run the executable that `NVX` names,
else `nvx/target/release/nvx[.exe]` of their checkout, and else build
that one with Cargo first, with its output on standard error; see
[Usage](../doc/usage.md#nvx). `nvx.py` records the provenance of the builds
that it makes and installs, and `nvx.py record-nvx-provenance` that of a
build made otherwise. The scenarios run their microVMs and sandboxes with
`nvx --root ROOT run OPTIONS` and `nvx --root ROOT sandbox OPERATION
OPTIONS`, and compile their egress policies with `nvx egress compile PATH`.

Errors print `error[CODE]: MESSAGE` to standard error and exit with status 1,
as `nvx.py` reports a `ScriptError`, where `CODE` is the stable
[error code](#error-codes) of the failure. Usage errors print the parser's
usage and `PROG: error[CODE]: MESSAGE`, with one of the `argument-*` codes, and
exit with status 2, as `argparse` does, and help exits with status 0. Callers
tell errors apart by their codes and by stable fragments of their messages,
such as the names of options, fields, and files, since the wording may change.
Ctrl-C prints `Interrupted` and exits with status 130, without a code, since it
reports no error; a `sandbox run` reports first the error of a workload that
failed before Ctrl-C, and the `still-running` error of an OpenVMM whose exit it
cannot confirm. On Linux, Ctrl-C also ends the wait of an egress policy file or
an environment file that is a FIFO or a terminal, such as `/dev/stdin`, for its
writer or its input, as it ended `nvx.py`'s reads of them. `run`,
`sandbox run`, and `sandbox exec` exit with the status of OpenVMM or of the
workload, which is no error of `nvx` either. Text ends its lines as Python's
`print` ends them, with `\r\n` on Windows and `\n` elsewhere, while workload
output passes through unchanged, except to a Windows
console, which shows text: there each sequence of it that is not UTF-8 shows as
U+FFFD, as on Python's console streams. An error that `sandbox exec` reports
after the workload's output still starts a line of its own, even when the
workload left its standard error without a line end. Each error is one line: a
line break in a value that its message names, such as a path, prints as `\n` or
`\r`. A warning names a failure that does not end the command, such as that of
a guest shutdown that a stop requests, by its message, in which a line break
prints as `\n` or `\r` too, as in
`warning: managed guest shutdown failed: managed control endpoint closed`.

Usage errors and help start with the usage of the parser, on one line, such as
`usage: nvx egress compile [-h] PATH`. The usages of `run` and `sandbox`,
which take many options, name them `[OPTIONS]`, as in
`usage: nvx run [OPTIONS]`, and their help lists every option. A usage error
names the parser after the usage, as in `nvx run: error[CODE]: MESSAGE`.

`snapshot capture NAME --store-dir PATH` captures a blockless VM before any
layered root or workload exists. It resolves `PATH` by the rules of the
[sandbox input contract](#sandbox-input-contract) for host paths, as
`provision` resolves a new state directory and `snapshot restore` its own
`--store-dir`, so `missing/../store` names `store` and a link names its
target. It journals the launch before spawning,
requests capture through authenticated NVXC, and requires that VM's timely
exit before finishing and publishing exactly the strict snapshot's three
entries. With `--net IPV4/PREFIX`, the VM has a NIC at that address under the
complete deny-all policy, which the snapshot keeps, without the policy, so that
each restore installs a policy of its own on it. The next capture using that
store ends an interrupted attempt through ordinary launch recovery, never
resuming it. See [`snapshot capture`](../doc/usage.md#snapshot-capture) for its
resource options and recovery behavior.

For a platform snapshot,
`snapshot restore NAME --store-dir PATH --state-dir PATH` provisions a managed
sandbox, with the options of `sandbox provision` that a restore takes, whose
configuration also records the snapshot, its store, and the sandbox's workload,
then starts it: that start, and each later one, creates the VM with
`host::vm::create` from the snapshot, through the store's launch journal,
hands its guest the start's own settings, with its own network policy, in the
activation record of its restore packet, and drives its restore with the
blocking restore driver, which awaits the guest's Ready, maps the sandbox's
shares, and runs the workload, whose output the start forwards until it exits.
The restore's NIC comes from the snapshot, which `snapshot capture --net` gives
one, so the restore takes no `--net`: the network options of a snapshot with a
NIC, which need `--network-profile`, are the restore's own policy at the NIC's
address, as for `run --restore-snapshot`, and a snapshot without a NIC refuses
them before anything is provisioned. Before it records the sandbox,
`provision` also refuses a configuration that the snapshot cannot restore, as
`Snapshot::accepts_configuration` checks it with the processors that each
start restores, such as memory outside the snapshot's range, an image longer
than its placeholder, or a scratch image of another geometry than its dormant
scratch's, and a hypervisor other than the snapshot's backend, as
`Snapshot::accepts_hypervisor` checks the one that each start takes from the
sandbox's configuration: every start would refuse them; each start checks
again, with the rest of the runtime and the time, since the store may hold
another snapshot of the name by then. A restore's guest accepts only a fresh
upper, so a later start refuses a scratch image once an earlier start has
created its view, as each start does before its guest can use the image. Each
start holds the snapshot's exclusive lock from before it links the snapshot's
files into the sandbox's `openvmm/` view until the start ends or the VM has
exited, and `deprovision` holds it while it removes the view; a start whose
command dies leaves a journal whose recovery ends the VM. No index of a
snapshot's sandboxes or record of a restore in progress exists. See
[`snapshot restore`](../doc/usage.md#snapshot-restore).

### Artifact root

Every command uses the artifacts of one root: a repository checkout, with the
guest artifacts in `build/` and OpenVMM in `openvmm/target/release/`, or an
extracted release, with them in `guest/` and `bin/`.

- `--root PATH` names the root, as `nvx.py`, which knows its repository root,
  passes it. A directory that holds `bin/openvmm[.exe]`, `guest/vmlinux`, or
  `guest/initramfs.cpio.gz` is a release, and any other is a checkout.
- Without `--root`, the root is the release whose `bin/` holds the executable,
  as for a release's `bin/nvx[.exe]`, or the checkout whose `nvx/target/`
  holds it at any depth, as after `cargo build`. On Windows, whose paths ignore
  case, `bin`, `nvx`, and `target` match in any case, as in a `PATH` entry
  that ends in `Bin`. When the path through which `nvx` started lies in
  neither, as that of a link on `PATH` may, the root is that of the executable
  to which the path's links lead, as on Linux, which resolves them before
  `nvx` reads the path. Either must have its `SOURCE-MANIFEST.json`; otherwise
  the command fails and asks for `--root`.
- The `NVX_OPENVMM` environment variable names an OpenVMM executable to run
  instead of the root's, such as `nvx-fake-openvmm` in tests. A relative path is
  relative to the working directory. A managed `start` refuses it, since the
  root's install metadata identifies the root's own OpenVMM alone; see
  [Runtime identity](#runtime-identity). On Windows, it cannot name a batch
  file, which Windows would run through `cmd.exe`, reading OpenVMM's arguments
  as shell syntax: `run` refuses it.
- `run`, `sandbox run`, and `sandbox start` install the release of a root that
  is a Git checkout and holds none of its artifacts before they run them,
  unless the `NVX_AUTO_DOWNLOAD` environment variable is `0`; see
  [`download`](#download).

### `artifacts`

Prints the paths of the artifacts as JSON, as `serde_json`'s pretty printer
writes it, with the members of every object sorted by name. Paths are absolute
and not checked:

```json
{
  "guests": [
    {
      "distribution": "Alpine Linux",
      "distro_layer": null,
      "distro_manifest": null,
      "initramfs": "/nvx/build/initramfs.cpio.gz",
      "name": "alpine",
      "package_manifest": "/nvx/build/initramfs.cpio.gz.packages.json"
    },
    {
      "distribution": "Ubuntu Base",
      "distro_layer": "/nvx/build/ubuntu-distro.erofs",
      "distro_manifest": "/nvx/build/ubuntu-distro.erofs.manifest.json",
      "initramfs": "/nvx/build/initramfs-ubuntu.cpio.gz",
      "name": "ubuntu",
      "package_manifest": "/nvx/build/initramfs-ubuntu.cpio.gz.packages.json"
    },
    {
      "distribution": "Azure Linux",
      "distro_layer": null,
      "distro_manifest": null,
      "initramfs": "/nvx/build/initramfs-azurelinux.cpio.gz",
      "name": "azurelinux",
      "package_manifest": "/nvx/build/initramfs-azurelinux.cpio.gz.packages.json"
    }
  ],
  "kernel": "/nvx/build/vmlinux",
  "layout": "repository",
  "openvmm": "/nvx/openvmm/target/release/openvmm",
  "root": "/nvx"
}
```

`layout` is `repository` or `release`, the guests are listed in the order of
`nvx.py`, a guest without a distro layer has `null` for it and its manifest,
and `openvmm` is `NVX_OPENVMM` when that is set.

### `download`

`nvx download` ([Usage](../doc/usage.md#download)) is the port of the
former `nvx.py download`, with its options, search, checks, and messages. It
installs the package of the host's platform from the release that CI built
from the checkout's `HEAD`, or else from the nearest of up to 20 first-parent
ancestors that has one, into the repository checkout of the root: OpenVMM, the
guest artifacts, and their build provenance, replacing those of the checkout,
and removing the guest artifacts that the package does not declare. A package
declares the sandbox scratch template, `ubuntu-smoke-scratch.ext4`, that the
sandbox scenarios of `nvx.py` copy, with the `scratch_template_sha256` of the
`ubuntu` section of its `SOURCE-MANIFEST.json`, which packages built before it
shipped lack, so their installation removes a checkout's template. It
installs all of them or, if a step fails, none, and never installs `nvx`,
which the checkout builds. A directory where the release has a file fails the
installation, which deletes no directory. An extracted release root is refused.

It runs host tools: `git` reads the history, from the root alone; `curl`
queries the GitHub REST API and downloads the package, speaking HTTPS alone
and following no redirect itself, so that the token of `GH_TOKEN` or
`GITHUB_TOKEN`, which it reads on its standard input, reaches only the API; and
`tar` lists the package's members, whose names must be relative and canonical
below one root, and extracts it into a private directory below `build/`. Every
extracted file must be a regular file that `SHA256SUMS` lists with its digest.
On Windows, `curl` and `tar` are those of `%SystemRoot%\System32`, whose `tar`
reads the ZIP package of `windows-whp`. `download` reads the status and the
redirect of each response from the headers that `curl` dumps, rather than from
its `--write-out`, with which the `curl` 8.8.0 of some Windows releases fails
every HTTPS request.

`run`, `sandbox run`, and `sandbox start` download the release themselves,
before they launch, when an artifact that they run is missing from a root that
is a Git checkout, with its `.git` and `SOURCE-MANIFEST.json`, that holds none
of the files that a release installs, unless `NVX_AUTO_DOWNLOAD` is `0`. They
report on standard error. A root that holds some of those files, which may be
local builds, gets a warning instead, and the missing artifact fails the
command as before; so does one in which such a file appears during the
download, which then installs none of the release: it links each file into
place, which fails where a file exists, rather than renaming it over one, and
when it moves back what it installed, it keeps a file that changed since, which
the digest that `SHA256SUMS` lists no longer matches, such as a local build's.
`run` and `sandbox run` download nothing for options that they refuse, though
they report a missing artifact before them, as they always have. One download
at a time installs into a checkout, holding the lock of
`build/.nvx-download.lock` exclusively; the operating system releases it when
its holder exits. A command shares that lock, creating its file if needed and
if it may, while it decides, reads the artifacts, and launches OpenVMM on them,
`sandbox run` from before it reads its distro layer, which may be a release's,
and `sandbox start`, until their VM is ready. It thus never sees part of an
installation, no download replaces the files that it reads, and a download
that it waited for has it decide again. `sandbox provision` shares the lock
where it can take it while it reads its distro layer and records the sandbox,
and needs no artifact root otherwise. `sandbox exec`, `stop`, and
`deprovision` share the lock while they read the runtime identity of the
artifacts of a sandbox that started, and download nothing. With
`NVX_AUTO_DOWNLOAD` at `0`, a command takes no lock. The roots of the
[scenario tests](#scenario-tests) are no Git checkouts, or hold a `.git` that
is no repository, so their commands reach no network.

### `egress compile PATH`

Compiles an egress policy file, as `--network-egress-policy-file` does, and
prints its native OpenVMM rules in the same JSON form:
`{"allow": [RULE, ...], "deny": [RULE, ...]}`, each list in the order in which
OpenVMM receives the rules, which are `--network-egress-allow` and
`--network-egress-deny` values. A file that `nvx.py` refuses fails with its
message.

### `run`

`nvx run` ([Usage](../doc/usage.md#run)) has the options, with their names,
defaults, and value checks, and the checks, messages, outputs, and exit
statuses of the `nvx.py run` that it replaced, except as
[Other differences from nvx.py](#other-differences-from-nvxpy) lists. A cold
boot prints `>> COMMAND`, OpenVMM's command line, quoted as `sandbox run`
quotes it, and unless `--dry-run` is given, it runs OpenVMM with the standard
streams, so that the guest's console and the terminal settings that OpenVMM
restores behave as they do for OpenVMM itself, and exits with OpenVMM's
status; a restore does none of these, as the second item says. On Windows, a
cold boot's OpenVMM runs in a job object that only `nvx` holds, as that of a
`sandbox run` does, which ends OpenVMM with `nvx`, whatever ends it, and the
next cold boot removes the VM directory that one that was terminated left.

- A cold boot runs the kernel and the initramfs of `--guest`, `alpine` by
  default, with `--memory-mib` or else the guest's default, 128 MiB for Alpine
  and 512 MiB for Ubuntu and Azure Linux, which `Guest::default_memory_mib`
  gives.
- `--restore-snapshot NAME` restores the named snapshot of `--store-dir` in
  place of a cold boot, once, through the path of `snapshot restore`: it
  provisions a managed sandbox in `--state-dir`, a new directory outside the
  store, on its filesystem, with the image, upper, workload, and timeout of the
  options of `snapshot restore` that `sandbox` defines and parses,
  `--state-dir`, `--layer`, `--layer-format`, `--scratch`, `--upper`,
  `--ram-upper-percent`, `--entrypoint`, `--arg`, `--hostname`,
  `--workload-user`, and `--timeout`, starts it from the snapshot, which
  forwards the workload's output, stops the VM once the workload has exited
  with status 0, removes the sandbox and its directory in any case, and exits
  with the workload's status. It refuses a raw OpenVMM snapshot before it
  reads anything, a `--state-dir` that exists or lies in the store, a workload
  that `snapshot restore` refuses, and the options of a cold boot that the
  snapshot or its sandbox fixes; a cold boot refuses `--store-dir`,
  `--state-dir`, and the restore options. A `run` that dies before it removes
  the sandbox leaves it with its VM running, which `sandbox deprovision` ends,
  after `sandbox stop` once the workload has exited with status 0; see
  [`run`](../doc/usage.md#run).
- A cold boot attaches the guest's console, the boot console `hvc1`, to the
  terminal with `--virtio-console console`, so that the terminal's input
  reaches the guest through it, not through the byte channel, `hvc0`, whose
  output, such as the kernel's early messages, goes to standard error.
- A cold boot takes `--net` and `--network-profile` together. A restore takes
  its NIC, with its addressing, from the snapshot, which
  `snapshot capture --net` gives one, so it refuses `--net`. Its other network
  options are the restore's own policy, at the NIC's address, which `sandbox`
  lowers, with its DNS server, egress, forwards, and published listeners; a
  snapshot with a NIC needs `--network-profile` with them, and one without
  refuses them.
- A cold boot refuses, before it launches anything and with `--dry-run` too, a
  kernel command line beyond `COMMAND_LINE_BUDGET`, the 1024 bytes that
  OpenVMM leaves to it, whether or not it has `--mount` shares, as `sandbox`
  does: the tokens that `run` renders and the text of `--cmdline`, the
  bootstrap tokens that OpenVMM appends for the shares, if any, and a NUL.
- A cold boot binds each `--mount` from the export's aggregate at
  `/run/nvx/hostfs/root`. The shares' guest targets must be absolute, must not
  overlap each other or the guest's reserved paths, such as `/run`, and must
  survive the kernel command line, and their `nvx_share=` tokens join
  `--cmdline` within the 1024 bytes that OpenVMM leaves to them. Only those
  tokens bind shares: a cold boot refuses an `nvx_share` token of `--cmdline`,
  with or without a value and in any dash spelling, before it launches anything
  and with `--dry-run` too, since the guest would bind its share at a target
  that none of these checks saw.
  `--mount-deny`, `--mount-allow`, and `--mount-write` name host paths, which
  OpenVMM attributes to the share that holds them, and which must be absolute
  with several shares, or a shared file, unlike those of `sandbox`, which apply
  to the `--mount` before them.
- After OpenVMM exits with a status other than 0 from a cold boot, on a host
  whose CPU no built-in CPU profile serves, it prints guidance to standard
  error: what `--cpu-profile auto` does on that CPU, and, on an Intel or AMD
  CPU, how to request a built-in profile for it with the fingerprint that the
  OpenVMM of the run writes. It identifies the CPU with CPUID, as OpenVMM does,
  and reads the CPUs that the built-in profiles serve from
  `src/host/cli/cpu_generations.json`, a copy of the identities of the profiles
  that OpenVMM pins. It prints none for `--cpu-profile` with a profile ID, nor
  for `host` on an Intel or AMD CPU, whose failures OpenVMM explains, and never
  after a dry run, a restore, an error or usage error of `nvx`, or Ctrl-C,
  so that it follows only OpenVMM's own refusals, whose statuses those of
  `nvx` share.

### `sandbox`

`nvx sandbox` ([Usage](../doc/usage.md#sandbox)) has the options, with
their names, defaults, and value checks, and the operations, checks,
messages, outputs, exit statuses, and outcome reports of the `nvx.py sandbox`
that it replaced, except as
[Other differences from nvx.py](#other-differences-from-nvxpy) lists.
The operation defaults to `run`. Options take their values
as `--option VALUE` or `--option=VALUE`, repeated options accumulate, and
`--mount-deny`, `--mount-allow`, and `--mount-write` apply to the `--mount`
before them.

- `run` runs one workload in a sandbox of its own, which keeps no state
  directory: it launches the VM that a `provision` and a `start` of its
  options would launch, in a fresh temporary VM directory, and prints
  `>> COMMAND`, OpenVMM's command line, quoted as the Microsoft C runtime
  splits a command line on Windows and as a POSIX shell splits one elsewhere,
  as `nvx.py` quoted it with `subprocess.list2cmdline` and `shlex.join`.
  Unless `--dry-run` is given, it then executes the workload once through the
  control session, as `exec` does, with its working directory and environment
  options, streaming its standard input, output and error, asks the guest to
  shut the VM down, waits up to `--timeout` seconds for OpenVMM to exit before
  it terminates it, removes the VM directory, and exits with the workload's
  status. `--outcome-report` forwards OpenVMM's outcome report of the VM's
  stop. A workload that outlives `--timeout` fails with `timed-out`, after
  which the run terminates OpenVMM as `stop` does, waiting up to `--timeout`
  seconds, and at least 10, for it to exit, and fails with `still-running`,
  which says that OpenVMM is stuck exiting, if it has not. On Windows, OpenVMM
  runs in a job object that only the run holds, which ends OpenVMM once it
  closes, so that the VM never outlives the run, whatever ends the run, and in
  the jobs of `nvx` that keep their processes' children; the next run removes
  the VM directory that a run that was terminated left, once no process holds
  its log, which a run holds until it returns and its OpenVMM until it exits.
- `provision` records the sandbox in its state directory. On Linux, it first
  refuses a state directory in which OpenVMM could not take the sockets of the
  sandbox's starts, which each `start` would refuse: one whose resolved path
  gives `control.sock`, or the `restore-ready.sock` of a sandbox of
  `snapshot restore`, 108 bytes or more, or holds `,` or `=`. On Windows, which
  creates a directory without the trailing periods and spaces of its name, it
  names the new directories of the state directory's path as Windows creates
  them, so that `--state-dir "C:\sandboxes\box "` provisions the sandbox in
  `C:\sandboxes\box`, where each later command finds it. `start` launches
  OpenVMM detached with the managed lifecycle, passes it a fresh capability
  through its standard input, and waits until the guest answers. `exec` runs a
  workload, streams its own standard input to it, until that ends, and the
  workload's standard output and error back as they arrive, and exits with the
  workload's status; Ctrl-C cancels the workload. `--outcome-report` writes
  `{"operation_id": HEX, "outcome": {"category": CATEGORY, "operation":
  "exec", "status_code": STATUS}, "schema_version": 1}`. `stop` shuts the VM
  down and prints nothing, but for a warning when it terminates a VM of another
  [runtime identity](#runtime-identity). `deprovision` removes the state
  directory, also one in which it runs: on Windows, which keeps open the
  current directory of each process, it first moves its own to the state
  directory's parent.

`sandbox provision --workload-snapshots --workload-snapshot-hook=COMMAND`
opts a cold start into workload capture; an explicit empty command is valid.
Its default family is workload-start. `--tier instance-checkpoint` fixes the
instance family at provision and is required again at checkpoint; a mismatch
refuses before guest contact. Explicit provision `--tier` requires the opt-in.
The first start checks the private cgroup v2 freezer. `sandbox checkpoint
--state-dir STATE --store-dir STORE NAME` freezes detached workloads and a
scratch upper, publishes the fixed family's artifact and ends the
source. It refuses host-streaming executions, shares and inbound connectivity.
The state and store staging must share a rename domain; after acknowledgement
checkpoint waits for a guest report or exit rather than cancel a possible
commit. Recovery cleans owned unpublished outputs, never rolls them forward.

For reusable workload-start artifacts, `snapshot restore` takes settings only from the
key, including identity, root shape, captured hostname and hook, and resolved
egress policy. It imports the recorded lower binding with metadata-only
checks and no verification fallback. Only the name, state, store, timeout,
hypervisor and optional same bound `--layer` are accepted; explicit root,
scratch, network, identity and resource overrides are refused before state
creation. The guest resumes its captured tree after repair and thaw: there is
no activation, mapping request or new exec. New `sandbox exec` requests work
after resumed Ready. `run --restore-snapshot` refuses workload artifacts.
Every managed workload restore plans a successor before spawn. Its source
view, `STATE/openvmm`, and output, `STATE/openvmm-capture`, are distinct
siblings; checkpoint publishes only the latter. It may run immediately
after resumed Ready, without waiting for deferred time repair. Platform
restores still have no capture destination and cannot be workload-checkpointed.
Library callers opt in with `vm::CapturePlan::workload_restore` and consume
the plan through `vm::create_with_capture`; `vm::create` keeps its ordinary
cold-launch and restore behavior.

For `instance-checkpoint`, public `snapshot restore` consumes the named
artifact into one persistent Linux/KVM sandbox with its captured family.
Installed artifact provenance supplies runtime identity; no identity is
copied from the key. It uses direct-claimed RAM/scratch, not a clone view.
Only complete never-armed proof returns the source; a retained STATE must
be stopped if running and deprovisioned, never deleted. Later start reports
already running or spent according to verified process state. Checkpoint
requires explicit `--tier instance-checkpoint`, preserves continuation and
upper inodes, and retires A before B staging. Receipt release waits for
deprovision, so A's name stays reserved through successor publication.

Instance loss from VMM commit to durable named publication is cleanup-only:
indeterminate observation cannot later promote B or launch A again.
`snapshot release` only reconciles a consumed-name receipt with strict
STATE-gone proof; it never deletes a named checkpoint or overrides a live
reservation. `OPENVMM_STARTUP_PROFILE=1` also enables the public restore's
`NVX-INSTANCE-DURABILITY:` metadata-only syscall receipt on stderr.

A RAM-upper restore copies nothing. Every paired restore and restart gets a
fresh private scratch copy, whose allocated-data cost is on the restore
path. It never uses the source's external scratch. The CLI removes validated
`.openvmm-private-scratch-*` directories and their fixed `scratch.img` only
after confirmed exit and release of the VM's inherited log claim, including
forced stop, natural exit and failed-start recovery; links and unknown
children fail closed. Store artifacts remain immutable.
RAM keeps its storage generation through A→B→C; each scratch capture-capable
launch or restart reserves a fresh nonzero successor generation different
from its source's. Each artifact gets an independent random ID. Full CoW RAM
export happens at capture, never by copying RAM at restore, and successors
share no artifact inodes with ancestors. Capture terminates the current VM;
it never changes the sandbox's source to its successor. See the executable
[A→B→C example](../doc/run.md#managed-workload-chains).

Before the non-replacing named-store rename and directory sync, a crash loses
the unpublished successor and work since its source. Recovery removes only
owned output, metadata, export temporaries and recorded staging basenames,
retaining markers on partial cleanup; it never republishes or restarts the
dead source. A committed named artifact remains immutable.
Workload networking is egress-only, with captured flows dropped and new
outbound connections using the original policy. Inbound HTTP stays on
platform templates. The public KVM scenarios `workload-snapshot-lifecycle`
and `workload-snapshot-egress` exercise these paths. `workload-snapshot-chain`
adds both managed upper chains, isolated B branches, immediate recapture and
adopted rollback, and ancestor-independent restores. Restore p50/spread and
capture cost are recorded separately, with no timing gate.

The state directory is the CLI's own [store](src/host/cli/store/mod.rs) of the
sandbox, which keeps the runtime records of its VM, and `config.json` is the
CLI's record of the sandbox beside them. It also
records the [distro binding](#distro-bindings) and the
[scratch binding](#images-by-path) of the sandbox, and its network as the
network options from which each `start` builds the policy again, as `provision`
built it. The typed configuration names one EROFS or GPT image by path and
identity, and a scratch upper by path or a RAM upper with its cap from 1 through
90 percent, 50 by default. `nvx` refuses earlier configuration formats, such
as format 9, rather than migrating them, and says to deprovision the sandbox and
provision it again:

| File | Contents |
| --- | --- |
| `config.json` | Format 10 only: the typed image, upper, distro/scratch bindings, hostname, identity, resources, export and pins, and resolved network rules. `upper` is scratch with a path, RAM with its cap, or restore-only `pairedsnapshot` with its journal policy; paired and RAM have no external scratch binding. Optional `workload` holds the tier, generation and authoritative projection. Restores record `source_snapshot`, absolute `source_store`, and typed `source_mode`: a platform workload argv or a workload artifact ID, never an empty-argv sentinel. An atomic pretty-JSON write uses mode 0600; start reads the same strict fields without a legacy reader. |
| `sandbox.lock` | The store's lock, which serializes the lifecycle transitions |
| `exec.lock` | The exec lock, which an `exec` holds from before it finds the running VM until its workload ends, so that one `exec` at a time runs in the sandbox; it stays from the first `exec` until `deprovision` |
| `launch.json` | The store's journal of a start in progress, or of one that was interrupted |
| `runtime.json` | The store's runtime record of the running VM, which it reads strictly: the OpenVMM process, by its ID, its start time, and the host's boot, its control endpoint, `STATE/control.sock` or `//./pipe/openvmm-microvm-HEX` on Windows, and the [runtime identity](#runtime-identity) of its start; `transaction` is null except for a consuming instance launch, whose storage transaction it names |
| `control.capability` | The 32-byte capability of the running OpenVMM, with mode 0600 |
| `control.sock` | The control endpoint on POSIX hosts |
| `openvmm.log` | OpenVMM's output, which each start replaces |
| `outcome.json` | OpenVMM's outcome report of the last start |
| `openvmm/` | A restored sandbox's view of its snapshot, hard links to the files of the snapshot's `openvmm/`, which a start creates and `deprovision` removes, each under the snapshot's lock |
| `restore-ready.sock` | On Linux, the endpoint of a restore's restore-ready event, which the next start of a restored sandbox, or its `deprovision`, removes under the snapshot's lock |
| `activation-record.bin` | The activation record that the last start of a restored sandbox handed its guest in its restore packet, with mode 0600: the workload's identity and the guest-restore record of the start's own settings, which the next start replaces and `deprovision` removes |
| `capture-plan.json` | Format 1: durable output, checked context, log/process identity and staging ownership for a capture-capable cold launch or workload restore; never a recovery publication request |
| `openvmm-capture/`, `capture/` | The owned successor output and post-exit finished artifact, distinct from the immutable `openvmm/` restore view |
| `.openvmm-private-scratch-*` | OpenVMM's per-launch paired scratch, validated and removed only after proved exit and claim release |

`provision`, `start`, `stop`, and `deprovision` hold the store's lock for their
whole transition, and `exec` only while it finds the running VM, so that a long
workload cannot delay a `stop`. An `exec` that finds another holding
`exec.lock` releases the store's lock and tries again until `--wait` seconds,
60 by default, have passed, and then fails with `sandbox-busy`; `stop` takes no
exec lock. The CLI takes the lifecycle locks of its own
[store](src/host/cli/store/mod.rs) with `config.json` as its
configuration record: a transition that leaves the state directory without it,
such as one of a sandbox that was never provisioned, removes the lock file as
it releases the lock, and `deprovision` removes the sandbox through the store,
which removes the store's files and `config.json`, refuses files that are not
NVX's, and removes the lock file, while it still holds the lock, before the
directory. Taking the lock ends a start that was interrupted. Every transition
but `provision` then finds the sandbox's VM in the store's runtime record, as an
orchestrator does after it restarts within the same boot of the host: it holds
an OpenVMM that still runs through its verified process identity, and clears
the runtime record of one that exited without a `stop`.
The first `exec` or `stop` to find such a record fails because the runtime
state is stale, while `start` launches OpenVMM again and `deprovision` removes
the sandbox. `start` launches OpenVMM with `nvx::host::vm::create` and
`nvx::host::vm::spawn`, through the store's launch journal, and
`stop` asks the guest to shut down through the control session, waits up to
`--timeout` seconds for OpenVMM to exit, and reports one that does not, which
keeps running: it never ends OpenVMM otherwise, except one of another
[runtime identity](#runtime-identity).

#### Runtime identity

`start` records the runtime identity of its artifacts in the runtime record:
the SHA-256 digests of OpenVMM, the kernel, and the Alpine initramfs, and the
compatibility identity of the CLI's bundled guests,
`nvx-boot-v5+nvxs-v1+nvx-microvm-v2-control-v2`, which joins this build's boot
contract, control session, and control contract versions. The CLI defines them,
privately, with the changes that make each one change. The boot contract covers
the microVM ABI, the kernel command-line tokens that configure the guest, such
as those of `nvx::protocol::root`, and the root that the guest assembles from
them. The digests come from the root's install metadata, and no artifact is
hashed:

- A release lists them in its `SHA256SUMS`, under `bin/openvmm[.exe]`,
  `guest/vmlinux`, and `guest/initramfs.cpio.gz`.
- A checkout has them in the build provenance that `nvx.py` writes to `build/`
  with each artifact that it builds, and that `nvx download` installs with a
  release's artifacts: the `executable_sha256` of `openvmm.provenance.json`, the
  `kernel_sha256` of `vmlinux.provenance.json`, and the `initramfs_sha256` of
  `initramfs.provenance.json`, each of format 1.

`start` needs that metadata, and so does every other transition but
`provision` while the store records a start of the sandbox: each fails when
the metadata is missing or names no valid digest, and signals nothing. `start`
runs the root's own OpenVMM, which the metadata identifies, and refuses another
one that `NVX_OPENVMM` names. The transitions drive only a VM that the same
identity started. One that other artifacts started, as before they were rebuilt
or replaced, may speak other contracts, so no transition opens a control
session to it: `start` and `exec` refuse it, naming the parts that differ,
`deprovision` refuses it as running, and `stop` terminates its OpenVMM through
its verified process identity, waits up to `--timeout` seconds for it to exit,
and warns on standard error that it did. The guest does not shut down, so
OpenVMM publishes no outcome report. An OpenVMM that does not exit in time, or
whose identity the stop cannot determine, keeps the runtime record, as does a
stop whose wait Ctrl-C ends, and the next `stop` retries.

The store reads only runtime records of its own strict form. A sandbox that an
earlier build started, such as one whose `runtime.json` has the `format` 1 of
the CLI before its store, fails every transition with `cannot parse PATH`, an
`io` error, and keeps its record: stop every running sandbox with the build
that started it before you switch builds. An
OpenVMM that a start of such a build left behind when it was interrupted has no
record, and that build asked for it to be ended by hand: end it before the
switch too, since this build finds no VM in that sandbox.

#### Guest protocol

After the guest answers, `start`, and `sandbox run`, speak version 2 of `NVXC`
to it, whose `READY` names the version that the guest agent speaks, and require
that version: a guest image whose agent answers in another version, as one
that predates version 2 does, is stopped as a failed start is, and the start
fails. They ask for no control features, which only version 1's `FEATURES`
request reported, and which `start` required before: per-execution environments
and host path mapping tables, which every guest agent of version 2 provides.
`exec` and `sandbox run` send a working directory and an environment, and the
start then sends the mapping table of the sandbox's shares, which the guest
agent mounts before it runs any workload; a mapping that it refuses fails the
start, after the guest shuts down as `stop` has it do. `nvx.py` does not check
the version; this, the streams of `exec` and `sandbox run`, the checks of the
[distro binding](#distro-bindings) and of the
[scratch binding](#images-by-path), and the claim of the scratch image are the
intended changes of behavior.

#### Other differences from nvx.py

- The cold boots of `run` attach the guest's console to the terminal through
  the boot console, with `--virtio-console console`, where
  `nvx.py` left it on the byte channel, `hvc0`, which took the terminal's
  input. The byte channel's output goes to standard error.
- Long options cannot be abbreviated, where `argparse` accepted any prefix that
  named one option.
- A value that starts with `-` follows its option as a separate argument only
  if it starts like a negative number in ASCII digits, such as `-1` or `-.5`;
  any other, such as `-١`, takes the `--option=VALUE` form, where
  `argparse` also took the digits of other scripts. The first `--` ends the
  options without being an argument itself, so `nvx run -- extra` reports
  `unrecognized arguments: extra`, where `argparse` reported `-- extra`.
- The usage is one line, which names `[OPTIONS]` for the options of `run` and
  `sandbox`, and the program is always `nvx`, where `argparse` listed every
  option and wrapped the usage for 80 columns.
- Messages quote values with Rust's debug formatting, as in
  `invalid choice: "3" (choose from "1", "2", "4", "8")`, where `nvx.py` quoted
  them as Python's `repr` does, as in `'3'`.
- I/O errors print as Rust writes them, after the path that they concern, as in
  `"/state/config.json": Permission denied (os error 13)`, where `nvx.py`
  printed Python's `[Errno 13] Permission denied: '/state/config.json'`.
- Integer options take ASCII decimal digits, in a range of their own: the MiB
  of `--memory-mib` and `--memory-capacity-mib` from 1 to 17592186044415, the
  most whose bytes OpenVMM counts in 64 bits, and `--exec-timeout-ms` from 0 to
  4294967295. `--processors` takes one of its choices as written, and
  `--timeout` a number as Rust reads an `f64`. `nvx.py` read them with Python's `int` and
  `float`, which also accept signs, underscores, surrounding whitespace, and the
  digits of other scripts, and left OpenVMM to refuse a negative size, and
  `exec` to refuse a timeout beyond 32 bits, where `nvx` refuses them as
  usage errors. `provision` in `nvx.py` and in earlier releases of `nvx`
  recorded any integer that `--memory-mib` gave, and OpenVMM then refused that
  RAM at every `start`. `start` now refuses a configuration that records guest
  RAM outside the range of `--memory-mib`, before it launches OpenVMM, with
  `sandbox configuration records N MiB of guest RAM`, the range, and
  `deprovision the sandbox and provision it again`.
- `start` reads `config.json`, and `start` and `stop` read OpenVMM's outcome
  report, as strict JSON, as egress policy files are read: without `NaN`,
  `Infinity`, or a field that an object repeats, and with each field of the
  type that the format gives it, where `nvx.py` read them with `json.loads` and
  converted their values with `str` and `int`. The files that `nvx` writes,
  `config.json`, the outcome report of `exec`, and the output of `artifacts`
  and `egress compile`, hold characters beyond ASCII as they are, in UTF-8,
  where `json.dumps` escaped them as `\uXXXX`.
- Where `nvx.py` would end with a Python traceback, as for a configuration
  without a field that `start` reads, `nvx` prints `error[CODE]: MESSAGE`,
  such as `sandbox configuration is malformed`, and exits with status 1.
- Paths print with their components alone, as `std::path::Path::components`
  reads them, so a leading `.` stays, as in `./snapshot`, where `nvx.py`
  printed `snapshot`, as `pathlib` normalizes it. Resolution cancels a missing
  directory followed by `..` on Linux as well as Windows, as `Path.resolve`
  did.
- On Windows, a junction counts as a link, as `std::path::Path::is_symlink`
  tells it, so a share's host path, or the directory of an outcome report, that
  is a junction is refused as a link is, where Python's `os.path.islink` counted
  only symbolic links. A state directory is resolved first, as before, so a
  junction there names its target.
- Errors and usage errors carry their [error codes](#error-codes), as
  `error[CODE]: MESSAGE` and `PROG: error[CODE]: MESSAGE`, where `nvx.py`
  printed `error: MESSAGE` and `PROG: error: MESSAGE`.
- `exec` and `stop` report a state directory without the configuration of a
  sandbox, which holds no provisioned one, as `start` does, with
  `sandbox-not-provisioned`, where `nvx.py` reported a sandbox that is not
  running.
- Text goes to pipes and files in UTF-8, where Python on Windows uses the ANSI
  code page unless `PYTHONIOENCODING` or UTF-8 mode says otherwise.
- `start` refuses a control endpoint that another process serves, which it
  treats as one that has not appeared yet, and, on Windows, starts OpenVMM
  without a console window, as `nvx::host::vm::spawn` starts it.
- `start` stops waiting for the control endpoint once the OpenVMM that it
  launched exits, as `nvx::host::vm::Launched::connect` does, and fails
  at once with `exited`, where `nvx.py` waited until `--timeout` passed before
  it reported the exit.
- `exec` and `sandbox run` stream the workload's standard input, output and
  error while it runs, where `nvx.py` gave it no input and printed its output
  once it ended. So a guest's diagnostic of a request that it refuses, such as
  a working directory that the workload cannot enter, precedes the error.
  Ctrl-C cancels the workload, where `nvx.py` closed the session.
- `provision`, and `start` again, refuse a share whose resolved host path
  equals, contains, or lies inside the sandbox's state directory, image, or
  scratch image, or the OpenVMM, kernel, or initramfs of the artifact root, as
  [Live host shares](../doc/run.md#live-host-shares) describes, where `nvx.py`
  shared them.
- The state directory holds the store's files: `sandbox.lock` replaces the
  `lifecycle.lock` of `nvx.py`, `runtime.json` holds the store's runtime
  record, and each
  start replaces `openvmm.log`, which `nvx.py` appended to. `exec` holds the
  lock while it finds the running VM, which `nvx.py` did not, and holds
  `exec.lock` until its workload ends, so that one `exec` at a time runs in a
  sandbox, where `nvx.py` ran them at once and had no `--wait`. A runtime record
  of an OpenVMM that exited is cleared by the first transition that finds it,
  so that `start` launches the sandbox again, where `nvx.py` refused to.
- `provision` refuses an existing state directory that is not private to the
  current user, as the store refuses it, rather than make it private.
- A managed `start` refuses an OpenVMM that `NVX_OPENVMM` names instead of the
  root's; see [Runtime identity](#runtime-identity).
- The `nvx_layer` token of the kernel command line names the image format of
  the distro layer, as in `nvx_layer=distro,0xd0003000,erofs:UUID`, and the
  guest refuses the form without a format that `nvx.py` wrote; see
  `nvx::protocol::root`.
- `run` and `provision` read the network options into one typed
  `NetworkPolicy`, which `nvx::host::network` lowers, where `nvx.py` passed
  them to OpenVMM; `provision` records the options, from which each `start`
  builds the policy again. Invalid values and combinations fail before
  OpenVMM runs and before `provision` records anything, with status 1, where
  OpenVMM refused them, or never checked them, as for a proxy beside any other
  way out. The command spells out OpenVMM's defaults and the rules in their
  canonical form; see
  [Sandbox networking](../doc/run.md#sandbox-networking).
- A sandbox's scratch image is claimed while its VM runs, so a second
  sandbox, or a `run`, on the same image fails; see
  [Images by path](#images-by-path).
- On Linux, OpenVMM starts with the caller's umask without the owner's bits,
  where `nvx.py` passed the umask unchanged, so that a umask that clears the
  owner's own permissions, such as 0400, no longer keeps the caller, or `start`
  and `stop`, from reading OpenVMM's outcome report; see
  [`nvx::host::vm`](#nvxhostvm).
- `start` and `exec` refuse, and `stop` terminates, a VM that another runtime
  identity started; see [Runtime identity](#runtime-identity).
- `run --restore-snapshot` names a snapshot of `--store-dir` that
  `snapshot capture` published, and restores it once through the path of
  `snapshot restore`, where `nvx.py run` handed OpenVMM the directory of a raw
  snapshot, which `nvx run` refuses before it reads anything. It refuses
  `--net`: a restored NIC, with its addressing, comes from the snapshot, which
  `snapshot capture --net` gives one. It takes none of the options of a raw
  restore, `--restore-processors`, `--restore-memory-mib`, and
  `--restore-ready-path`, whose values the snapshot and the restore fix.
- `run` takes no `--memory-capacity-mib`, which `nvx.py run` passed to OpenVMM
  as `--memory-capacity`: OpenVMM reserves a memory capacity only for a
  capture, and refuses `--memory-capacity` without `--snapshot-destination`,
  so every cold boot with it failed. `snapshot capture --memory-capacity-mib`
  reserves a snapshot's capacity.
- `sandbox run` and `provision` take `--cpu-profile`, which `nvx.py sandbox`
  lacked, with a value that every cold boot of OpenVMM's `--cpu-profile` takes:
  `auto`, `host`, or the ID of a built-in profile, which
  `src/host/cli/cpu_generations.json` lists; any other, such as an ID that
  OpenVMM does not pin, which it would refuse at every start with
  `E_PROFILE_UNKNOWN`, is a usage error, and a start refuses a record that holds
  one as malformed. `provision` records it, and each `start` requests it of
  OpenVMM, so that a host whose hypervisor does not support its CPU's built-in
  profile can run a managed sandbox on a host profile, where `nvx.py` always
  took OpenVMM's default, `auto`. The other operations, and `snapshot restore`,
  whose snapshot fixes the profile, refuse it.
- `sandbox run` and `provision` take `--processors`, which `nvx.py sandbox`
  lacked, with the choices of `run --processors`, 1, 2, 4, or 8, as written;
  any other is a usage error, and a start refuses a record that holds one as
  malformed. `provision` records it, and each `start` boots the sandbox with
  it, where every cold boot of a sandbox had 1 processor. The other
  operations, and `snapshot restore`, whose snapshot fixes the processors that
  each restore has online, refuse it.

### Test hooks

`--root` and `NVX_OPENVMM` let tests run the CLI without a VM. `nvx-fake-openvmm`
serves the sandbox profile: its managed lifecycle, with the capability on its
standard input, the control console, and an outcome report at stop, and its
one-shot runs, which run `/bin/echo`, `/bin/sleep`, `/bin/true`, or
`/bin/false`, write an outcome report if asked, and exit with the workload's
status. It also runs microVMs without a guest, a cold boot of `nvx run` or
the restore of a snapshot directory: it prints that it booted or restored
the microVM, writes an outcome report if asked, and exits with status 0, and a
restore whose snapshot directory is missing fails with status 1. Like OpenVMM,
a restore checks its `--virtio-console` against the attachment of the boot
console that its snapshot's manifest records, which the fake decodes on its
own, and fails with status 1 where OpenVMM would: without
`--virtio-console console` for a boot console that was on the terminal, and
with it for any other. Like OpenVMM, it refuses with status 2 a restore with
`--net`, whose NIC keeps the addressing that its snapshot saved, a cold boot
with `--network-profile` alone or with `--restore-network-policy`, a cold boot
with `--memory-capacity` but no `--snapshot-destination`, and a
restore with `--network-ingress allow` or explicit `--host-loopback allow`
without `--restore-network-policy`. Kernel
command-line tokens make it fail: `fake_exit_on_start=STATUS` and
`fake_exit_status=STATUS`, among others; see `src/testing/fake_openvmm.rs`. Like
OpenVMM, it opens the sandbox's block devices at the paths that its options
name and holds them until it exits, after `fake_block_delay_ms=MS` if asked,
and records what each held in `fake-openvmm-TOKEN-blocks.json` next to the
kernel; it takes a scratch disk, or, for `nvx_overlay_upper=ramfs`, the
`distro` layer alone. It also runs the VMs of templates' captures, whose block
devices it opens as OpenVMM does, without following a link and, on Windows,
sharing only reads and deletion, recording in that file whether a handle could
write them; it then publishes the snapshot of the manifest that
`fake-openvmm-capture.json` next to the kernel names, or fails, never ends, or
crashes, as that scenario asks. A managed `start` also reads the root's
[runtime identity](#runtime-identity), so a test root holds build provenance,
as the roots of the CLI tests do.

`fake_foreground_gate=boot`, with `NVX_TEST_FOREGROUND_GATE_DIR` naming a private
directory, publishes `phase.json` after any boot diagnostics and holds the
control endpoint until a regular `release` file appears there. Other foreground
gate phases hold the fake until the CLI's verified stop. The boot-diagnostics
test reads its console bytes and binary log before releasing that gate, then
uses `fake_exit_during_attach=3` to end only after an authenticated control
attachment. Neither observation depends on a boot delay or a crash timer.

```bash
cd nvx
cargo build --features cli,testing --bins
NVX_OPENVMM=target/debug/nvx-fake-openvmm \
  target/debug/nvx --root .. sandbox run --layer distro,LAYER,UUID \
  --scratch SCRATCH --entrypoint /bin/echo --arg hello
```

### Scenario tests

The scenario tests of `tests/cli/` run `nvx` with `nvx-fake-openvmm` as
OpenVMM, in a fresh artifact root for each case, and check from tables of cases
what callers rely on: exit statuses; errors, by their [codes](#error-codes) and
by stable fragments of their messages, such as option names, values, and paths;
the entries of state directories, their records, parsed, and their POSIX modes;
and the arguments that OpenVMM receives, which the fake OpenVMM records, and
into which the `>> ` line of a run splits back, with `CommandLineToArgvW` on
Windows and a shell-word splitter on POSIX, as a property test checks for
arbitrary kernel command lines too. The tables cover usage errors and help, the
checks that refuse a command line before anything changes, dry runs, the runs
of `nvx run` and of `nvx sandbox run`, the lifecycles of sandboxes of
every configuration, their executions, the
refusals of lifecycle operations, configurations of every format, from the
hand-written `config.json` files of `tests/fixtures/state/`, `egress compile`,
`artifacts`, and `download`, with the downloads of `run` and `sandbox`, which
fail before they reach a network.

They replaced the scenarios that `scripts/nvx_rs_fixtures.py` and
`scripts/nvx_rs_run_fixtures.py` recorded from the Python implementations of
`nvx.py sandbox` and `nvx.py run`, which the CLI test replayed byte for byte
until [microsoft/nvx#728](https://github.com/microsoft/nvx/issues/728) retired
them, once every recorded scenario, and every regression that
[microsoft/nvx#722](https://github.com/microsoft/nvx/issues/722) traces, mapped
to the scenario tests, which reached every line and branch of production code
that the replay reached, and caught every mutant of the CLI that the replay
caught.

The scenario tests check the same outcomes whoever runs them, unprivileged or
as root. `--mount-owner caller` squashes guest root to the owner of a share, so
`nvx sandbox` refuses a share that UID 0 or GID 0 owns, and OpenVMM refuses
one at launch. The shares of each root therefore belong to a user other than
root: the user that runs the tests, or UID and GID 65533 when they run as root.
Whoever runs the tests, the checks that refuse a command line also check that
`sandbox run` and `provision` refuse to share `/`, which root owns, with the
caller owner.

## Errors

Most fallible operations return `nvx::Error`, which only `nvx` makes: a
message that callers can show as is, an `ErrorKind`, and an optional cause;
[`nvx::Error`](#nvxerror) names those that return errors of their own.
Callers of the library tell errors apart by their kinds alone, since the
wording of a message may change; callers of the CLI also have its codes.

| `ErrorKind` | Meaning |
| --- | --- |
| `Unavailable` | A missing or unusable artifact, hypervisor, or release, or an unsupported host |
| `Unsupported` | A request that NVX refuses: a value that it does not accept, such as a malformed or out-of-range one, options that it cannot combine, or a request that it cannot represent or enforce, such as a policy beyond a limit of OpenVMM or the guest agent |
| `Exited` | The VM's OpenVMM process exited |
| `StillRunning` | The exit of a VM's process could not be confirmed, so the VM may still run: a stop's, whose caller keeps its verified process, or that of the process that a failed spawn started and tried to end; a process that a stop's termination reached is stuck exiting |
| `Io` | A host I/O failure, or state that NVX recorded on the host and cannot read |
| `NotFound` | State that an operation names and that does not exist on the host, such as the store of a sandbox that was never created or that a removal deleted |
| `Protocol` | A control session that failed, or a request that the guest agent refused |
| `TimedOut` | A deadline that passed |
| `RuntimeMismatch` | A VM that runs under another runtime identity than the artifacts', which NVX does not drive: only a stop, which terminates it, applies |
| `Other` | Any other failure |

### Error codes

The [CLI](#the-nvx-cli) prints a stable code with each error that it
reports, finer than the error's `ErrorKind`, by which callers of the CLI tell
errors apart. The codes are private to `nvx`: callers of the library see the
kind of each code, which the table gives.

A code is spelled in lowercase ASCII words joined by hyphens. A failure that a
caller can act on has a code of its own, which names the subject of the failure
and then its condition, such as `sandbox-not-running`. Any other failure has
the code of its kind, which is spelled as the kind, such as `io`. A code keeps
its spelling, its kind, and its meaning, and is never reused for another
failure: a failure that callers come to act on gets a new code, so a caller
treats a code that it does not know as a failure of the operation. The
`argument-*` codes are those of the CLI's usage errors, which no library error
has.

| Code | `ErrorKind` | Meaning |
| --- | --- | --- |
| `unavailable` | `Unavailable` | A dependency is missing or unusable, other than as a finer code says: install metadata, the hypervisor, a release, a distro layer or scratch image that the request names, or a host that NVX does not support |
| `unsupported` | `Unsupported` | NVX refuses the request: options that it cannot combine, a value that it does not accept, or a policy that it cannot represent or enforce. The message names the option or field |
| `exited` | `Exited` | OpenVMM exited, as when a start or a capture fails, whose message names the category and status of OpenVMM's outcome report when it has one, and, for an OpenVMM that failed on its own, ends with the end of OpenVMM's log |
| `still-running` | `StillRunning` | The exit of a VM's process could not be confirmed, as by a stop or after a start whose launch failed, so the VM may still run; the message says that a process that the stop's termination reached is stuck exiting |
| `io` | `Io` | A host I/O operation failed, or state that NVX recorded on the host is unreadable or malformed |
| `not-found` | `NotFound` | Other state that the operation names does not exist on the host |
| `protocol` | `Protocol` | The control session failed otherwise: the peer violated the protocol, reset the session, or failed authentication |
| `timed-out` | `TimedOut` | Another deadline passed, such as that of a stop or of a control request |
| `other` | `Other` | Any other failure |
| `argument-unrecognized` | `Unsupported` | A usage error: the command line holds an argument that the command does not take, such as an unknown option |
| `argument-missing` | `Unsupported` | A usage error: a required argument, or the value of an option, is missing |
| `argument-invalid` | `Unsupported` | A usage error: an argument has an invalid value, such as one that is not among its choices, not a number, not of its form, or not valid Unicode |
| `artifact-missing` | `Unavailable` | An artifact that the operation runs, such as OpenVMM, the guest kernel, or an initramfs, does not exist, or no artifact root holds them |
| `sandbox-not-provisioned` | `NotFound` | No sandbox is provisioned at its state directory, which does not exist, is not a plain directory, or holds no configuration |
| `sandbox-provisioned` | `Other` | The sandbox is provisioned already, or was provisioned again while a removal deleted it |
| `sandbox-not-running` | `Other` | The operation needs the sandbox's VM, which is not running |
| `sandbox-running` | `Other` | The operation needs a stopped sandbox, but its VM, or a launch of it, may still run |
| `sandbox-exited` | `Exited` | The sandbox's VM exited without a stop: the transition that finds it clears its runtime record, and a start launches it again |
| `sandbox-busy` | `TimedOut` | Another lifecycle transition, or `exec`, of the sandbox held its lock until the deadline passed |
| `runtime-mismatch` | `RuntimeMismatch` | The sandbox's VM runs under another runtime identity than the artifacts', whose differing parts the message names, so only a stop, which terminates it, applies |
| `vmm-indeterminate` | `Other` | Whether the OpenVMM process of the sandbox runs cannot be determined, so its records remain for a later attempt |
| `format-unsupported` | `Io` | A record or report has a format or schema version that this build does not read, such as the configuration of a sandbox that another build provisioned, or a snapshot's key or manifest |
| `foreign-files` | `Other` | A directory of NVX's state, such as a sandbox's state directory or a restored sandbox's view of its snapshot, holds files that NVX does not own, which the message names and NVX keeps |
| `outcome-report-exists` | `Other` | A file exists at the path of the outcome report to write |
| `scratch-claimed` | `TimedOut` | Another sandbox claims the scratch image |
| `exec-refused` | `Protocol` | The guest agent refused the workload, as for a working directory that it cannot use |
| `endpoint-closed` | `Protocol` | OpenVMM closed the control endpoint, as it does when the VM shuts down |
| `instance-cpu-profile-rejected` | `Exited` | Armed consuming restore rejected CPU-profile metadata; the source is forfeited |

#### Instance pre-arm diagnostics

The public error message also carries these stable OpenVMM-equivalent
identifiers. They reject before arming, under the listed public code:

| Diagnostic | Public code |
|---|---|
| `E_IC_PAGEMAP_UNAVAILABLE` | `unavailable` |
| `E_IC_HOST_PAGE_SIZE` | `unsupported` |
| `E_IC_HUGETLB` | `unsupported` |
| `E_IC_MEMORY_FILESYSTEM` | `io` |

## Guest binaries

The `guest` feature adds the programs that run in NVX's Linux guests, one
binary per program, each of which calls the hidden `main` of its program's
module of `nvx::guest`. The Alpine, Ubuntu, and Azure Linux images ship all ten
at their established `/sbin/nvx-*` paths. The rest of `nvx::guest` is the
library on which they and any other guest init or agent build, as the
[module table](#layout) lists, and NVX's own guest space is nvx-init's internal
reference code, private to the crate, as [nvx-init's space](#nvx-inits-space)
tells.
`nvx-managed-agent` opens its control terminal and runs direct workloads through
nvx-init's plain-process core: each child resets its priority, drops its
credentials and capabilities, and enters its working directory before exec.
Each execution ends its process group, including on normal completion, without
cgroups, namespaces, limits, or a privilege-dropping helper. It applies its
host mapping table through the table of `mappings` and nvx-init's mapper, from
its mount of the host's export, beneath `/` in direct mode.
Any guest init or agent can also run the boot steps of `nvx-time` and the steps
of `nvx-reseed` in its own process, through the
`nvx::guest::time` and `nvx::guest::reseed` calls, on which both programs run,
and a template's guest captures before its root's assembly through
`nvx::guest::snapshot::capture`, which runs the steps of `nvx-time pre-capture`
and, in each clone, repairs its restore: it activates the restore's memory
target, reseeds the kernel's random number generator, and finishes the restore,
as `nvx-snapshot` does.

| Binary | Program |
| --- | --- |
| `nvx-console-pending DEVICE` | Prints the number of bytes waiting to be read from a device, such as a console |
| `nvx-mmio-write ADDRESS VALUE` | Stores a 32-bit value at a physical address through `/dev/mem` (x86_64) |
| `nvx-reseed [--generation-only] SEED_FILE [PREVIOUS]`, `nvx-reseed --sample` | Reseeds the kernel's random number generator from a seed file and checks its VM generation ID, or prints a random sample |
| `nvx-exit [CODE]` | Stops the VM with an 8-bit exit code through OpenVMM's control port 0x604 (x86_64) |
| `nvx-device-io file ...`, `nvx-device-io network ...`, `nvx-device-io map PATH TEXT` | The benchmark helper that measures file and UDP round-trip I/O and prints one JSON line, and reports a file benchmark's progress on stderr; `map` writes TEXT at the start of a file through a shared mapping and holds the dirty mapping until its standard input ends, for the microVM scenarios (x86_64) |
| `nvx-managed-agent CONTROL_TTY ROOTFS HOSTNAME UID GID USER HOME` | Serves the managed control session and supervises sequential workloads (x86_64) |
| `nvx-ingress [inherit\|start] GATEWAY_IPV4` | Announces reachable TCP listeners and settled UDP sockets to the portable-network gateway, from a privileged source port that it binds, or, with `inherit`, from its standard input, a socket that the caller bound to one after the clone's process-free application; `start` binds such a socket and starts `inherit` on it in a session of its own, then exits once its program runs, or with status 1 if it does not start, for a guest agent that cannot hold the announcer; `test DIRECTORY` runs synthetic procfs snapshots |
| `nvx-time [--report-only] COMMAND` | Enforces NVX time ABI v1: runs its conformance checks, repairs the wall clock after a restore, publishes the time state, and runs the discipline and violation-watcher daemon; `test NAME ...` runs its decoder and process test hooks (x86_64) |
| `nvx-time-probe latency\|warp\|clock ...` | Diagnoses clock-read latency, cross-CPU TSC warp and offset, the clocks, CPUID, clock events, kernel messages, and optionally MSRs (x86_64) |
| `nvx-init TIME_DAEMON [ANNOUNCER]` | Takes PID 1 over from a layered root's early boot, with its time daemon and optional announcer: gives itself and them an out-of-memory score adjustment of -1000 and a nice value of -10, collects every child's status, and, after `sync`, ends the VM with status 125 when a helper ends, 0 on `SIGTERM`, 60 (`WORKLOAD_FREEZER_UNAVAILABLE`) after an `NVX-INIT-ERROR:` line when an opted-in boot cannot establish its private cgroup v2 freezer, or the status of a failed guest restore's class; elsewhere it exits with 2 (x86_64) |

Each binary's command line, exit statuses, and byte output are compatibility
contracts; the [`nvx::guest`](src/guest/mod.rs) documentation describes each
program. After a restored platform capture, `nvx-init` keeps one guest restore
across control-session replacements, with its deadline anchored to the repair
acknowledgement. It takes the restore's record from the activation record of
its restore packet, before its control session, then applies the restore's
root and network, mounts the runtime, starts and retains an announcer only for
published listeners, switches once, and completes, before the host asks for
its Ready, which it reports in answer to the host's request, as after a cold
boot. The host supplies the complete mapping table before the first valid EXEC
starts the restored workload; later executions, and the requests for Ready of
later sessions, reuse the retained state. A failed guest restore, which a
deadline that passes before Ready and a restore packet without a valid record
also are, ends the VM with the status of the failure's class, which
[`nvx::protocol::status`](#nvxprotocolstatus) defines, such as 54,
`GUEST_RESTORE_ROOT`, for a root that does not assemble over its upper, or 52,
`GUEST_RESTORE_RECORD`, for a restore packet that carried no record.
The accepted proxy replaces the four HTTP(S) proxy defaults, or clears them when
the restore has no proxy. Per-EXEC layered entries still win, and exact
environments still replace every default.

Guests run them as static `x86_64-unknown-linux-musl` executables. On
Linux, with the musl target and a C compiler driver, `cc`, `nvx.py` builds them:

```bash
rustup target add x86_64-unknown-linux-musl
python3 scripts/nvx.py build-guest-binaries \
  --output build/nvx-guest-binaries
```

Native guest builds, the digest-pinned Docker Rust stage, and CI all call this
routine. Docker builds the set once and installs identical bytes in all three
guest images; Ubuntu determinism checks rebuild from fresh targets.

Of this crate, the guest images depend only on the files that this build reads:
`Cargo.toml`, `Cargo.lock`, any Cargo configuration in `.cargo/`,
and every file under `src/` but the host side and the test modules. The host
side is `src/host/`, `src/testing/`, and the `nvx` and `nvx-fake-openvmm`
binaries; the test modules are the `tests.rs` files and the `tests`
directories. CI keys the guest images on those
files, so only a change to one of them rebuilds the images, while every change
to the crate runs the NVX microVM tests; see
[Continuous integration](../doc/ci.md#change-classification). Keep
host-only code under `src/host/` and test-only modules in `tests.rs` files or
`tests` directories. The build fails when Cargo's dep-info lists another file,
which `GuestRustBuildConstants` in
[`build_constants.py`](../scripts/nvx_tools/build_constants.py) then has to
select.

### nvx-init's space

nvx-init's space, the root that it assembles and what it mounts in it, is NVX's
internal reference code, private to the crate, which nvx-init and NVX's managed
agent use: `guest::root` assembles a layered root over its upper, mounts the
runtime's file systems and live shares in it and the host's export beside it,
switches into it once, and tears it down; `guest::view` sets the VM-wide
hostname, machine ID, and resolver file, whose binds the root owns;
`guest::gpt` reads the partition table of a GPT disk through its block device,
with the internal `gpt` parser; the mapper of `guest::mappings` mounts host
mappings beneath the descriptors of the roots that its caller names; and the
application of `guest::restore` assembles a restored VM's root and applies its
view from its guest-restore record, without starting a process. The
[guest-agent guidelines](../doc/guest-agent-guidelines.md#build-the-space)
give its interface and the rules that it keeps, which another init's space may
adapt.

#### GPT validation

The internal `gpt` parser reads a GPT disk's protective MBR, primary header,
and primary partition entry array, checking them strictly as UEFI specifies
them and as Linux requires them, without ever reading the backup: 128-byte
entries, at most 1 MiB of them, used entries first and without holes, a first
partition and 1 to 254 layers, extents in the usable blocks without overlap,
and unique GUIDs, with checked arithmetic in the disk's logical blocks. It
checks the disk GUID and partition identities and sizes that the guest
expects, and returns the first partition's opaque bytes, up to a bound and
without trailing NUL bytes and whitespace.

The parser, its types, and its constants are not public API. The control plane
owns producing, selecting, checking, and staging its images, and the chosen
guest init owns interpreting and mounting them. NVX's bundled init and managed
agent continue to share this parser internally. `nvx::uuid`,
`protocol::root::ImageFormat::Gpt`, and `guest_restore::Image::Gpt` remain
public: UUID utilities and image-format selectors do not expose the parser.

GPT lower layers use `noload,errors=remount-ro`: the kernel neither loads nor
replays their journals, because even a journal whose file system does not
request recovery can cause an unbounded scan. The assembly still refuses any
layer whose superblock requests recovery, before mounting anything. This
policy does not change EROFS layers or writable ext4 scratches.

## Testing

```bash
cd nvx
cargo test --all-features   # unit, conformance-vector, property, and fake-OpenVMM tests
```

A module's unit tests belong in its `tests` module, out of line, in the
module's `tests.rs` file or in the files of its `tests` directory, which only
tests compile, with its fixtures and test helpers. Production code holds no
tests, only the test hooks that
[`test-layout-allowlist.json`](../scripts/test-layout-allowlist.json) allows, as
[Test layout](../doc/contribute.md#test-layout) describes.

On Linux, the relative-path VM launch test links its stand-in to an installed
executable. The parallel test process never opens the executable for writing,
so a fork from another test cannot inherit a writer and cause `ETXTBSY` at
launch. The test still starts the stand-in through the caller-relative path.

The tests need no hypervisor. The fake-OpenVMM test runs `nvx-fake-openvmm`
directly, as `nvx run` runs OpenVMM on the terminal. The CLI test runs the
[scenario tests](#scenario-tests) of `nvx`, and checks that `exec` and
`sandbox run` stream, and, on Linux, Ctrl-C, which also cancels an `exec`. The
[conformance vectors](tests/vectors/README.md) of the wire formats cover both
sides of every record and payload: the codecs decode each record and each
`EXEC` and `MAPS` payload of `tests/vectors/nvxc-v1.txt` to its values and
encode them to its bytes, version 2's codec refuses its frames, the codecs
accept or refuse OpenVMM's vectors and cases of the `NVXS` session as they
say, and, on Linux, the guest's listener announcements match
`tests/vectors/nvxl-v1.txt`. The guest-restore codecs decode each record and
each `GuestRestoreReady` of `tests/vectors/activation-v2.txt` to its values,
encode them to its bytes, and refuse its invalid bytes. Property tests check
that records and guest-restore records round-trip, that the decoders of
guest-restore records and of `GuestRestoreReady` accept only canonical
encodings, and that the
`NVXS` record parser, those decoders, and the host's and the guest's `EXEC`
and `MAPS` decoders return, never panic, on arbitrary bytes; those of the
egress policy compiler compare it with a reference model of the format
([Egress policy files](#egress-policy-files)). The NVXS test drives the
host's and the guest's roles of the session and their connections through a
broker that relays records as OpenVMM's does, with messages of an application
framing of its own that span records. The host-module test reads the crate's
sources and fails if the direct children
of `nvx::host` depend on one another in a cycle through the paths of their
production code, outside comments and test-only code. It lists the shortest
cycle through each dependency on one, with a reference for each of its
dependencies: break a cycle by moving the item that a lower child takes from a
higher one down, and re-exporting it at its old path. So the children stack in
layers, each above those that it depends on, which the test prints with
`--nocapture`.
The process tests, unit tests of `nvx::host::process`, start processes of
their own as an orchestrator does, name them by the start time that the
crate's private platform layer reads, wait for them through their verified
references, and find one again after the process that started it exited; the
spawn's unit tests check that a VMM inherits only its standard streams and the
descriptors or handles that it is allowed while another thread spawns
processes.
On Linux, with the `cli` feature, a loopback test drives
the host's private `ControlSession` through a broker shim into the real managed
agent's session, dispatch, and execution engine, and `nvx.py` also lints and
tests the guest binaries, and runs their integration tests against a build of
them:

```bash
python3 ../scripts/nvx.py check-guest-binaries
python3 ../scripts/nvx.py test-guest-binaries \
  --binaries ../build/nvx-guest-binaries
```

The [security checklist](tests/security_checklist.rs) checks, through the
public API alone and without a VM, the security requirements that the host's
documentation states of a VM's directory and outputs and of a snapshot's
directory: a VM's directory is private, and creating or opening a shared one
fails and leaves it as it was; a launch takes a new private log, and keeps every
entry that it did not create; and a snapshot opens only from a snapshot's
directory, and changes nothing. The checks of an export's guest targets, its read-only paths inside
writable ones, and its owner, and of the exported objects that each start
checks again, which only NVX's CLI plans and checks, are unit tests of
`nvx::host::filesystem`. The exit proof of a saved VM, the owner of its
endpoint, and its recovery from the saved values need a process that the test
names by its start time, which only the crate's private platform layer reads,
so the unit tests of `nvx::host::vm` check them, with an idle copy of their
test binary as the VM's process. The checks that NVX makes of a restore need a
captured snapshot, so the unit tests of `nvx::host::vm`, `nvx::host::snapshot`,
and `nvx::host::restore` check them. The checks of a staged image and the claim
of a scratch image, which the CLI keeps in directories that only its own
account can write, are private to the crate, so the unit tests of its distro
and scratch bindings check them.

Two examples compile the documented workflows through the public API alone,
and nothing runs them: [`host-workflows`](examples/host-workflows.rs), a cold
boot, a capture into a snapshot, a restore from it, finding a VM again after its
caller restarts, and a stop; and [`guest-workflows`](examples/guest-workflows.rs),
for Linux guests, an init's time daemon, control session, capture, guest
restore, and mapping table. The guest example leaves the guest's space to its
caller: the steps of NVX's reference space, as nvx-init takes them, compile
in `guest::init::boot::tests::the_reference_space_steps_compile`. Clippy
compiles the examples with the rest of the crate's targets, and
[`external-launch`](examples/external-launch.rs) runs a cold boot end to end,
or a restore up to its restore-ready event.

The [case matrix](../doc/acceptance-case-matrix.md) gives each test of the
runtime adapter, of CI, and of the docs, and each microVM scenario, a fate:
kept, rewritten, or retired.

The
[`check-nvx`](../.github/actions/check-nvx/action.yml) action runs
rustfmt, Clippy with warnings denied for all features, for the library
with and without default features, and for the `serde`, `cli` and `testing`
features alone, the tests, a build and the tests of the library
without default features, rustdoc with
warnings denied, the minimum supported Rust version (1.89), and a macOS check.
On Linux, it also lints, builds, and tests the guest binaries through `nvx.py`,
and checks the crate's public API against its snapshots,
[`public-api/linux.txt`](public-api/linux.txt) and
[`public-api/windows.txt`](public-api/windows.txt), which list each public item
of the crate by kind and path, hidden items marked. A change to the public API
updates them, as [Rust crates](../doc/ci.md#rust-crates) describes:

```bash
python3 ../scripts/public_api.py --update
```

Three other workflows measure the tests: one reports, on Linux and Windows,
which code of the crate they reach as `dev` changes, and the lines that a ready
pull request adds or changes in the crate and that they don't reach; another
reports every week which host code of the crate the KVM microVM scenarios
reach, alone and together with the tests; and the
last runs cargo-mutants on the files and with the tests that a dispatch names;
see [nvx coverage](../doc/ci.md#nvx-coverage),
[nvx scenario coverage](../doc/ci.md#nvx-scenario-coverage), and
[nvx mutation testing](../doc/ci.md#nvx-mutation-testing).

The guest's mount-ID tests also run from a thread with its own descriptor
table. An ignored test of `nvx::guest::root` checks mount points and mount
options from a thread with both its own descriptor table and a private mount
namespace. It mounts a temporary tmpfs and needs root, but no hypervisor;
run it as root with:

```bash
cargo test --locked --all-features --lib -- \
  --ignored --exact guest::root::tests::a_thread_with_private_tables_finds_its_mount_points_and_options
```

Ignored tests of `Root::mount_runtime` and `Root::switch` mount the runtime's
file systems on a temporary tmpfs root, in a thread's private mount namespace,
and check their options, device nodes, and time status, a call's undo, the
teardown, and the order of the runtime and the mappings beneath `/run`. They
also switch into the root from a thread with root and working directories of
its own, and check the mounts that stay and a mapping through descriptors opened
before the switch. They need root and Linux 6.8 or later; run them as root with:

```bash
cargo test --locked --all-features --lib -- \
  --ignored guest::root::tests::privileged
```

`tests/openvmm_vectors.rs` is an ignored test that compares the copies of
OpenVMM's vectors in `tests/vectors/openvmm/` with the files of the OpenVMM
submodule, which the `nvx` job cannot check out, the versions of
OpenVMM's snapshot format, time ABI, and restore packet that the crate's
sources define with the submodule's, and the bound of a guest-restore record,
`nvx::guest_restore::MAX_RECORD_BYTES`, with that of the restore packet's. The
NVX CLI jobs run it once they check the submodule out, and so does an OpenVMM
pin promotion; see
[OpenVMM's vectors](tests/vectors/README.md#openvmms-vectors).
`tests/openvmm_cpu_profiles.rs` is an ignored test that compares
`src/host/cli/cpu_generations.json`, the identities of the built-in CPU
profiles from which [`run`](#run) guides a failed cold boot, and which
[`sandbox`](#sandbox) checks its `--cpu-profile` against, with the profiles
that the submodule pins, and runs where that one does.

`src/host/session/tests/managed_lifecycle.rs` is an ignored unit test of the
host's private control session, which the `cli` feature builds: the managed
lifecycle of a guest whose init hands the boot to the managed agent, on a real
hypervisor: authenticated sessions and reconnects, request-scoped working
directories and environments, the workload identity, timeouts, refused working
directories, and stop, which the session drives. `nvx.py test-microvm
--scenario managed-lifecycle` builds OpenVMM's command line for its guest and
backend, runs the test with Cargo, and checks the outcome report and the guest
console that it leaves:

```bash
python3 ../scripts/nvx.py test-microvm --backend kvm --scenario managed-lifecycle
```

`tests/vm_lifecycle.rs` is an ignored test of a cold VM's lifecycle through
the public API alone, on a real hypervisor: `host::vm::create`, `spawn`,
`attach` from the values that the caller saved, once the launch is gone,
and `stop`, through a request to the guest, nvx-init, over the Ubuntu layer
and a scratch upper. `nvx.py test-microvm --scenario vm-lifecycle` gives it
its inputs, runs it with Cargo, and checks the outcome report that it leaves:

```bash
python3 ../scripts/nvx.py test-microvm --backend kvm --scenario vm-lifecycle
```

### Specification tests

The tests take their expectations from what this README and the documents
that it links specify, never from output that an implementation recorded; see
[Test expectations](../doc/contribute.md#test-expectations). They replaced the
golden tests that compared the crate with records of what Python did.
[microsoft/nvx#722](https://github.com/microsoft/nvx/issues/722) retired those
one family at a time, with their fixtures:

| Golden tests | Fixtures | Replaced by |
| --- | --- | --- |
| Python semantics | `python.json` | The tests of the inputs, below ([microsoft/nvx#731](https://github.com/microsoft/nvx/issues/731)) |
| Launch profile and options | `sandbox.json` and `sandbox_options.json` | The sandbox specification tests, below ([microsoft/nvx#730](https://github.com/microsoft/nvx/issues/730)) |
| Egress policies | `egress-policy.json` | A reference model of the format, and properties; see [Egress policy files](#egress-policy-files) ([microsoft/nvx#729](https://github.com/microsoft/nvx/issues/729)) |
| CLI scenarios | `cli.json` | The [scenario tests](#scenario-tests) ([microsoft/nvx#728](https://github.com/microsoft/nvx/issues/728)) |

The golden bytes of the wire formats stay, as the
[conformance vectors](tests/vectors/README.md), the only check against peers
that share no code with the crate.

The tests of the inputs check what the
[sandbox input contract](#sandbox-input-contract) and
[the nvx CLI](#the-nvx-cli) specify, where the golden tests checked
`nvx::host::python`, the emulation of CPython that the ports used until Rust's
own facilities replaced it:

- Those of `nvx::uuid` check that only the canonical text of a UUID parses.
- Those of `host::cli::args` check that the CLI's integers are ASCII decimal
  digits in each option's range, and that messages quote values with Rust's
  debug formatting.
- Those of `host::cli::json` check that the CLI reads its JSON files strictly,
  with their versions, and writes them with sorted members, and those of the
  sandbox's options that environment files and distro manifests are strict
  JSON.
- Those of `host::paths` check that host paths are spelled with their
  components, made absolute without consulting the filesystem, and resolved
  through their links, on Linux and Windows, and those of the scratch image
  and of the export planner that paths that are not valid Unicode are refused.

The sandbox specification tests, those of the private `host::sandbox`, specify
the documented option grammar. Properties cover canonical layer UUIDs, reserved
targets, policy option sequences, and paths on the host's own filesystem. They check
that a launch refuses both systemd entrypoints whatever the distro layer's
manifest lists, and that verification refuses a manifest that lists `systemd`
whatever the entrypoint, as [Distro bindings](#distro-bindings) describes. The
CLI tests check that `sandbox` records the preceding mount while `run`
forwards absolute policy paths independently of option order, for OpenVMM to
attribute by containment.

The tests of the kernel command line take their expectations from the C code
with which Linux 6.18 reads it
([microsoft/nvx#723](https://github.com/microsoft/nvx/issues/723)), which
`protocol::cmdline::model` transcribes for the tests: `isspace`, `next_arg`,
and the loop of `parse_args`, which split the command line into parameters,
and `parameq`, `parameqn`, and `repair_env_string`, with which the kernel
matches parameters with their handlers. `nvx::protocol::cmdline::parameters`
must read as the model does every command line of up to six bytes among a
letter and those that `next_arg` treats apart, and random ones. With the model,
properties check that the time ABI's check of the guest's command line fails
exactly when the kernel applies a clock parameter that the ABI forbids, and
that the share targets that a sandbox accepts hold nothing at which the kernel
would end a parameter.
