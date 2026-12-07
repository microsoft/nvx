# Guest-agent guidelines

`nvx` parses the contracts, captures the guest and drives a guest restore, but
builds no space and runs no executions: each init agent does both, and `nvx`
enforces none of the obligations below. The one exception is the time daemon,
which `TimeAbi::start_daemon` forks.

These guidelines give an init agent's contract: how it builds its guest's
space, runs its executions, coordinates a capture with its host and completes
a restore. `nvx-init`, NVX's PID 1 for layered roots, is the worked example
throughout. The design's
[Guest Agents and Workload Model](design/4.2-guest-agents-and-workload-model.md)
and [Isolation and Resource Model](design/4.3-isolation-and-resource-model.md)
give the architecture and its boundaries, and the rustdoc of
[`guest`](../nvx/src/guest/mod.rs),
[`guest::snapshot`](../nvx/src/guest/snapshot.rs),
[`guest::restore`](../nvx/src/guest/restore.rs) and
[`guest_restore`](../nvx/src/guest_restore/mod.rs) the public mechanisms.
The [`guest-workflows`](../nvx/examples/guest-workflows.rs) example compiles
an init's calls of them, through the public API alone: its time daemon, its
control session, a capture, a guest restore and the host's mapping table.

## Ownership

An init reads the public boot contracts at a cold boot, or a restore's
guest-restore record, and builds the VM's one space from them. It owns the
root, with its runtime mounts and view binds; the mapper and the descriptors of
the mappings' source and target roots; its helpers; its control session; and
every execution. It keeps each owner for as long as what it owns is in use: a
reset of the transport is neither a new root nor a new guest restore.

The library's calls leave all of this to the init:

- `guest::snapshot::capture` stops no execution, drives no transport and never
  powers the VM off: it returns how the capture ended, or a failure with its
  disposition.
- `guest::restore::GuestRestore` holds no workspace or admission fence, makes
  no system call and starts no process: the init feeds it what its session
  receives, and does what it returns.
- `TimeAbi::start_daemon` forks the time daemon, which the init supervises as
  a helper. nvx-init's early boot, the shell `/init`, starts it with
  `nvx-time boot`, and the announcer when the network publishes the workload's
  listeners, then replaces itself with nvx-init, which inherits both as its
  children.

One other call starts processes, which an init can avoid: `capture`, whose
repair finishes the restore through the time ABI's private
[`TimeAbi::restore_finish`](../nvx/src/guest/time/api.rs). In report-only
mode, the finish runs the restore's deferred time work itself when
no time daemon runs, in a calling process that must have no other thread: it
forks a child, which waits for a grandchild that forces an RCU grace period,
and collects only the child, so a grandchild that outlives the RCU stall
timeout passes to PID 1, or to the nearest subreaper. No call starts the
announcer, which is a program, `/sbin/nvx-ingress`: an init runs it itself,
or has `nvx-ingress start` run it from a socket that it binds for it.
nvx-init's time daemon runs for the VM's life.

## Compatibility

Each guest mechanism of `nvx` interprets only its own formats, and refuses one
that it cannot interpret:

- `guest_restore::GuestRestoreRecord` decodes version 2 of the guest-restore
  record.
- `TimeAbi` checks version 1 of OpenVMM's time ABI, which OpenVMM's NVX build
  names in its hypervisor identity leaves, and decodes version 1 of OpenVMM's
  restore packet and of its time samples.
- The `protocol` parsers read the kernel command-line tokens and the payloads
  that their rustdoc documents.

An init that calls one depends on that mechanism's documented ABI alone, not
on nvx-init's conventions. Its boot tokens, its root, and its protocol with its
host are its own, and its host names them in the compatibility identity of
each VM's runtime identity, which `nvx` compares and never interprets, as
[Runtime Identity](design/1.5-compatibility-and-versioning-model.md#155-runtime-identity)
describes. NVX's CLI names there the boot contract, control session, and
control contract of nvx-init and its guest agent.

## Build the space

NVX's space is internal reference code that nvx-init implements, not public
API: the modules that hold it, `guest::root`, `guest::view`, `guest::gpt`, the
mapper of `guest::mappings`, and `guest::restore::apply` with its types,
are private to the crate. Another init builds its own space, or adapts this
code; it builds on no space module of `nvx`.

The space's inputs are public contracts:

- At a cold boot, nvx-init reads them from the kernel command line: the root's
  tokens, which `protocol::root::RootLayout` parses; the view's, which
  `protocol::view` parses; the host export's, which
  `protocol::export::HostExport` parses, or the live shares of NVX's CLI,
  whose targets `protocol::share` restricts; the DNS server, which
  `protocol::cmdline::dns_server` reads; and the number of host mappings,
  which `MappingTable::announced` reads. The shared
  `protocol::workload_snapshot::WorkloadSnapshotConfig` codec reads the
  optional `nvx_workload_snapshots=1` with its required
  `nvx_workload_snapshot_hook=HEX`: lowercase hex of at most 512 UTF-8
  bytes, without a NUL. An empty hook is explicit and starts no process;
  a missing hook is refused. Disabled boots carry neither token.
- After a restore, the accepted `guest_restore::GuestRestoreRecord` holds the
  launch's settings, and the configuration that the snapshot captured, the
  same for each restore, holds the assembly's fixed inputs: the runtime
  directory, the block devices, the host filesystem device's tag, the NIC's
  gateway, and how long the assembly waits for the devices. Never take a
  captured launch's view or network in place of the restore's own record.
- The host's mapping table, when it holds any mapping, arrives once the init
  is ready, in `MAPS` parts, which `protocol::maps` decodes.

nvx-init's space keeps these rules:

- **The root.** The image on the `distro` device, an EROFS file system or a
  GPT disk, whose identity the root checks when the contract names one, lies
  under an overlay with its upper, mounted `nosuid,nodev` below the runtime
  directory, `/run/nvx`. The upper is the ext4 scratch, or a tmpfs whose cap
  the contract may set from 1 to 90 percent of the VM's memory, and which
  otherwise takes the kernel's default, half of it. A restore's upper is
  fresh: the assembly refuses one whose `upper` or `work` directory holds
  anything.
- **The runtime file systems.** The root makes every mount of its tree
  `nosuid` and `nodev`, then mounts `/proc`, a read-only `/sys`, a `/dev` that
  holds only the null, zero, full, random, urandom and tty devices, with
  `/dev/pts` and `/dev/shm`, and `/run`, and binds the time status read-only
  at `/run/nvx/time`. They come before any live share or mapping, since the
  `/run` tmpfs would hide one beneath `/run`: a cold boot's live shares follow
  them.
- **The view.** It is VM-wide: the hostname; the image's own machine ID
  (`MachineIdMode::Image`), or one that the init generates and binds read-only
  over it (`Generated`); and, when the boot contract or this restore's record
  names a DNS server, a resolver file that names it, bound over the image's.
  The root owns these binds, those made before a later failure included.
- **The mappings.** The host export, from which mappings come, is mounted
  outside the root, below the runtime directory, where only the guest's root
  user reaches it. The init opens the root's descriptor as the mappings'
  target root, adds the runtime's `/run` mount to it, and makes the mapper of
  it, which refuses the targets that the runtime reserves; it keeps the
  export's source root. A mapping binds beneath these descriptors, never by
  path, so both outlive the switch.
- **The workload-snapshot opt-in.** nvx-init checks it before root assembly,
  requires a generated machine-ID backing rather than the image's ID, and
  retains the decoded hostname and hook. A `workload-start` tier routes to
  cold boot only with root tokens and the opt-in. A Fresh platform capture
  refuses either token; `instance-checkpoint` is unsupported. Enabled boots
  create a root-owned, mode-0700 subtree on a detached cgroup v2 mount:
  no mount point or control is attached beneath the workload's root.
  PID 1 retains its directory, freeze and events descriptors across the
  switch. It verifies an empty subtree's freeze/thaw before admitting work;
  failure prints `workload snapshots require a private cgroup v2 freezer`
  and ends boot with `protocol::status::WORKLOAD_FREEZER_UNAVAILABLE`, 60.
  Disabled boots mount and create no cgroup.
- **The helpers.** Every helper runs, and every descriptor that later work
  needs is open, before the switch: the root holds neither the initramfs's
  programs nor the control device. nvx-init's early boot starts its helpers,
  and nvx-init opens its control terminal before it switches; a restore starts
  its announcer there too. PID 1 and its helpers outrank every execution, as
  [Run the executions](#run-the-executions) describes.
- **The one switch.** The init moves the root onto `/`, then enters it with
  `chroot` and `chdir`, once: executions need no root of their own. From then
  on nothing unmounts the root, and the VM ends by syncing and powering off.
  An opted-in boot retains descriptors to the initramfs root, workload root,
  machine-ID backing inode and any scratch mount. For capture and repair,
  PID 1 temporarily re-enters the initramfs through its descriptor: the time
  daemon's private `/run/nvx` records, writable sysfs and MSR devices live
  there, not in the workload root. It returns before thawing anything.
  Before the switch, a step that fails admits no workload: the root tries to
  unmount what it mounted, in reverse, and nvx-init ends the VM, whatever the
  cleanup leaves mounted.

### The space's steps, checked

These excerpts are nvx-init's unit test
[`the_reference_space_steps_compile`](../nvx/src/guest/init/boot/tests.rs),
which compiles them without mounting anything or switching the developer
host's root. They use the space's own names, of `root`, `view`, the mapper and
`restore::{apply, Applied, RootTemplate}`, which are NVX's internal
reference code, not public API. A cold boot's space takes these steps in the
order of [`boot::cold_boot`](../nvx/src/guest/init/boot.rs), which also
mounts the live shares of NVX's CLI after the runtime file systems:

```rust
use std::error::Error;
use std::net::IpAddr;
use std::path::Path;
use std::time::Instant;

use crate::guest::mappings::{Mapper, Reserved, SourceRoot, TargetRoot};
use crate::guest::restore::{self, Applied, RootTemplate};
use crate::guest::root::{self, Assembly, Root};
use crate::guest::view;
use crate::guest_restore::GuestRestoreRecord;
use crate::protocol::export::HostExport;
use crate::protocol::view::View;

// A cold boot, as `boot::cold_boot` builds it.
let _cold = |assembly: &Assembly,
             export: &HostExport,
             vm_view: &View,
             dns: Option<IpAddr>|
 -> Result<(Root, Mapper, SourceRoot), Box<dyn Error>> {
    let mut root = root::assemble(assembly)?;
    let source = root.mount_export(&export.tag, export.mode.into())?;
    root.mount_runtime(Some(Path::new("/run/nvx/time")))?;
    let mut target = TargetRoot::open(root.path())?;
    target.add_mount(&root.path().join("run"))?;
    let mapper = Mapper::new(target, Reserved::container_root());
    view::apply(&mut root, vm_view, dns)?;
    // Start the helpers and open the descriptors that later work needs before the switch.
    root.switch()?;
    Ok((root, mapper, source))
};
```

A restore's application assembles the record's root, mounts its export and
applies its view, with its DNS server, and starts no process; the init then
mounts the runtime file systems, opens the mappings' handles, starts the
announcer when the record publishes the workload's listeners, and switches:

```rust
// A restore, as `boot::Restored::apply` builds it from the accepted record.
let _restored = |record: &GuestRestoreRecord,
                 template: &RootTemplate,
                 deadline: Option<Instant>|
 -> Result<(Applied, Mapper, Option<SourceRoot>), Box<dyn Error>> {
    let mut applied = restore::apply(record, template, deadline)?;
    applied
        .root_mut()
        .mount_runtime(Some(Path::new("/run/nvx/time")))?;
    let mut target = TargetRoot::open(applied.root().path())?;
    target.add_mount(&applied.root().path().join("run"))?;
    let mapper = Mapper::new(target, Reserved::container_root());
    let source = applied.take_export();
    // Start the announcer here when `applied.publication()` publishes the listeners.
    applied.root_mut().switch()?;
    Ok((applied, mapper, source))
};
```

### The host's mapping table

The public [`MappingTable`](../nvx/src/guest/mappings/table.rs) keeps the
account of the host's mapping table, and the init's mapper binds the mappings
that it hands out: one does not replace the other. The host announces how many
mappings its table holds, at a cold boot with `nvx_maps=COUNT`, which it leaves
out for none, and after a restore in the record. Once the init is ready, it
sends a table that holds any mapping in parts of consecutive entries, and an
empty one not at all:

- **Parts in order.** `MappingTable::apply` refuses a part as a whole, and
  changes nothing, when it does not decode, holds no entry, does not start at
  the entry that the table expects next, ends past the announced count, or
  holds an entry whose source is empty, which names the export's root, or
  whose path a `Mapping` refuses. Otherwise it hands the part's mappings, in
  order, to the init's mapper.
- **A latch after a failure.** A mapping that fails keeps the mappings before
  it and latches the table, which refuses every later part and is never
  complete; the init reports the failure and its entry. An init whose protocol
  ends the table at a refused part latches it then, with `MappingTable::latch`.
- **A complete table before any workload.** The init starts no workload until
  `MappingTable::is_complete`: until it applied every announced mapping and
  none failed. A table of no mappings is complete at once.

nvx-init answers a refused part with `invalid-request`, a failed mapping with
`mapping-failed`, after a diagnostic that names its entry, and refuses every
execution with `mappings-incomplete` until its table is complete. The
guidelines quote this excerpt of the [`guest`](../nvx/src/guest/mod.rs)
rustdoc, where it compiles as a public-API doc test:

```rust
use nvx::guest::mappings::{Mapping, MappingTable, TableError};

fn apply_part<E>(
    table: &mut MappingTable,
    part: &[u8],
    mount: impl FnOnce(&[Mapping]) -> Result<(), (usize, E)>,
) -> Result<bool, TableError<E>> {
    table.apply(part, mount)?;
    Ok(table.is_complete())
}
```

## Run the executions

An init runs its executions itself. nvx-init runs them one at a time, at the
host's request, as plain processes in the VM's one space, with its own
plain-process core:

- **Before the fork**, it builds the program's arguments and environment. The
  default environment is nvx-init's own, with the workload account's `HOME`,
  `USER` and `LOGNAME` and the working directory's `PWD`; the request's
  entries replace it, or layer over it when the request asks. The account is
  the VM's workload identity, the `nvx_identity=UID:GID` of a cold boot or the
  identity that a restore's activation record carries, which nvx-init resolves
  in the root's user and group databases once, before its switch, and creates
  when the boot, with `nvx_workload_account=create`, or the activation record
  asks for it.
- **In the child**, which leads a process group of its own, with a pipe of
  the input that the host streams as its standard input, which nvx-init
  closes after the input's end, and pipes as its standard output and error,
  the execution first joins the opted-in workload subtree by writing `0`
  to its pre-opened `cgroup.procs`, in the just-forked child, before closing
  unrelated descriptors or executing anything. Placement failure reports
  launch stage 22 and exits 125 without running the workload. The
  placement descriptor closes before credentials change and before exec;
  PID 1 and its helpers never join the subtree. The execution then resets
  its priority, sets its credentials, changes to its
  working directory and execs. It resets its out-of-memory score adjustment
  and its nice value to 0, then drops its capability bounding set and takes
  the account's user and group IDs, with no supplementary groups, empty
  capability sets and `no_new_privs`. It then enters the requested working
  directory, `/` by default, with those credentials, resets its signals, and
  execs. A step that fails reports its stage and `errno` to the init and exits
  with status 125: the execution fails, rather than run as another identity or
  in another directory.
- **End, cancellation, timeout and reset** each kill the execution's process
  group: nvx-init kills it when the execution's leader ends, normally or not,
  when the host cancels the execution or shuts the VM down while it runs,
  when its timeout passes, and when a session reset abandons it. None of an
  abandoned execution's output reaches the new session: nvx-init reads no
  more of it, and what it had already queued goes out before the reset's
  acknowledgement, in the earlier epoch, whose records the broker drops.
  PID 1 collects the status of every child, orphans included. A process
  group is a cleanup scope, not containment: a process that leaves its group
  escapes it, as the capture's sweep allows for.

This is priority, not limits. PID 1 and its helpers run with an out-of-memory
score adjustment of -1000 and a nice value of -10, ahead of the executions'
0, which each child restores before it drops its privileges, so that no
workload keeps them. The optional private cgroup is a freezer scope, not a
resource limit; descendants inherit it even if they leave the process group.
There are no per-execution namespaces, roots or resource limits: the VM is
the limit, and the one limit within it is the RAM upper's cap.

## Coordinate a capture

An init that runs concurrent executions keeps them in workspaces, under a
contract that is the init's own: `nvx` provides no workspace trait and
enforces none of it.

- `freeze(deadline)` refuses new executions, then stops those that run. A
  frozen workspace refuses a start rather than hold it until the thaw.
- A failed freeze says whether it undid its work (`undone`). When it did not,
  the VM ends: no work resumes in a partly frozen state.
- Several workspaces freeze in order, all or nothing, and thaw in reverse.
  After a failure with `undone`, those already frozen thaw, in reverse;
  without it, the VM ends and nothing thaws.
- `thaw()` reverses a freeze, and `after_restore()` renews what the
  executions need after a restore, before Ready.

nvx-init's platform capture keeps its idle or kill-and-sweep policy. Without
permission to kill, any process but PID 1 and its registered helpers makes
it `busy`; with permission, it ends an execution's group and repeatedly
sweeps every non-helper, including descendants that left their group.
This Fresh entry assembles no root and admits no execution.

The capture payload stays one byte: `0` requests an idle platform capture,
`1` permits the platform kill-and-sweep, and `2` requests a workload capture.
Other bytes and lengths are invalid. A rooted workload capture requires the
boot opt-in and `nvx_snapshot_tier=workload-start`; otherwise it is refused
with `ENOTSUP` before quiescing. An EXEC still streaming to the host makes
it `EBUSY / busy`: the MVP captures only detached work, whose entire tree
has closed host stdio and left the completed execution's process group.

The workload coordinator closes admission before preparation: EXEC and MAPS
are refused as `busy`, rather than failing during launch. It freezes the
private cgroup and waits for `frozen 1`, re-enters the initramfs root, then
syncs and FIFREEZEs a scratch upper through its retained descriptor. A RAM
upper needs no filesystem freeze. Both shapes request `ScratchPolicy::Paired`;
the rooted mount rule admits the captured distro, root overlay and, only
for a scratch upper, scratch, but not host shares or another overlay.

The private freezer primitive waits for a complete `cgroup.events` record
with `frozen 1`, under a deadline. A failed freeze attempts a checked thaw
with a separate bounded rollback budget. Thaw attempts its write even after
the caller's deadline, but reopens admission only after `frozen 0` is
confirmed before expiry. The coordinator uses the 30-second preparation
deadline only before the request, and gives cleanup a fresh bounded thaw
budget after capture or repair. A capture that took over pending time repair
completes that superseded work synchronously at normal priority, still in the
initramfs, before rollback returns from `snapshot::capture`. Only then does the
coordinator return to the workload root, FITHAW scratch and thaw the cgroup;
only confirmed usability reopens admission. A failed cleanup ends the running source or just-repaired
clone with status 125 and never reports a usable sandbox. Its
`NVX-INIT-CAPTURE:` console line distinguishes this cleanup failure from other
125s. A successful capture still publishes and terminates the source.

The `workload-rooted-snapshot` KVM scenario runs an ignored Rust host-session
test through `DiskCapture::Live` and `finish_workload_capture`, not the shell
snapshot helper. It exercises both uppers, detached counters and a setsid
descendant, two clones, entropy and identity repair, empty and checked hooks,
publication rollback and disabled admission. Its checked hook reads stable
counters while frozen and writes its marker only on `/dev/shm` tmpfs.

`snapshot::capture` retains a private preparation token on success and on any
failure after acquiring suppression ownership. A capture immediately after a restore
acknowledgement adopts that restore's saved detector settings without waiting for
deferred work or an RCU grace period. Only the restore's MSR check runs inline in
addition to the ordinary capture checks. The successor restore releases the original
settings. Stale workers and cancellation tokens cannot release a newer preparation.
An already-releasing worker finishes under the lock first; capture then saves fresh
settings. A failed adopted rollback is terminal, never a reason to thaw or reopen
admission.

Adopted rollback runs the full time repair inline with a bounded grace-period
helper. Like report-only repair without a daemon, it requires a single-threaded
calling process and collects only its own child. nvx-init's coordinator is
single-threaded; inability to complete this repair is terminal, not a reason to thaw.
Strict violations raised inside rollback retain the deferred worker's terminal
status, including 193 for a conformance failure. In-process cleanup returns that
status in `MustEnd`; explicit `cancel-capture` exits with it and the shell trap
passes it to `nvx-exit` before any thaw. Non-violation operational failures retain
their existing fail-closed behavior.

The shell helper preserves the same token across its separate time-tool processes:

```sh
owner=$(/sbin/nvx-time pre-capture --owner-output)
/sbin/nvx-time capture 1 "$generation_id" "$entropy" --owner "$owner"
# Only on rollback, before thawing or reporting usability:
/sbin/nvx-time cancel-capture --owner "$owner"
```

Untiered capture may add `--finish`; rooted repair uses the in-process finish.
Plain `pre-capture` stays silent, and duplicate active captures still report
`a capture is already pending`. Treat the token as opaque; never cancel whichever
record happens to be current or retry after sleeping out the deferred-work delay.
The silent form is only for callers that always proceed to capture: it provides
no token for cancellation, and bare `cancel-capture` is refused. Low-level bare
`capture` is only a continuation probe; a restore requires a saved preparation
record, or `begin_restore` fails with `RepairSuppression`.

The raw `snapshot-chain` scenario exercises this handoff without changing the
managed host's destination planner; see [Raw snapshot chains](run.md#raw-snapshot-chains).
Its explicit `nvx-time test suppression-barrier` arms are captured in A,
and its evidence reads `/run/nvx/time-test-*` plus actual detector observations.
The raw controller samples `rollback-usable` before its rollback marker.
It samples `before-B` after A's usable marker and the barrier wait, and
`after-B` after B's usable marker and full checks. It stores observations
and the complete evidence block in tmpfs, then emits a size-checked encoded
frame with one `cat`; live interleaved console diagnostics are not evidence.
A release-lock-held test must observe the kernel's blocked FLOCK waiter on the
suppression-lock inode before releasing the hold. Test barriers are bounded,
never ordinary boot tokens or a sleep/retry strategy for recapture.

For `Disks::Fresh`, an init captures before it mounts anything from devices that a restore
replaces: the `distro` image, the scratch and the host filesystem device, and
any overlay. `capture` refuses while one is mounted, but the decision to
capture, and the cleanup before it, are the init's.

## Diagnose raw capture phases

`NVX_CAPTURE_TRACE=1` opts a raw `/sbin/nvx-snapshot` invocation and its
`nvx-time` children into capture phase diagnostics. Other values, including
an unset variable, leave tracing off. A controller can export the setting
before it waits on its trigger; an interactive caller can use
`NVX_CAPTURE_TRACE=1 /sbin/nvx-snapshot`.

Markers are debug-priority `<7>NVX-CAPTURE-PHASE:` writes to `/dev/kmsg`.
The kernel supplies kernel-log `local_clock` timestamps, so the shell selects
one trace command (`:` when disabled) and, when enabled, uses builtin `printf`
and redirections: no timing command or extra process starts. Rust samples the
production opt-in once per executable and
uses its existing kernel-log operation only behind an enabled branch.
Logging failure never changes capture, cancellation or repair outcomes.
These records never go to control stdout or stderr; a console log level
above 7 can nevertheless print debug messages and perturb a measurement.

Shell boundaries cover entry, argument/runtime setup, function parsing,
tier and generation discovery, scratch checks, preparation, freezer writes
and polls/sleeps, scratch barriers, share enumeration/writeback, capture and
rollback. The freezer records poll and sleep ordinals plus final counts;
timestamp differences give their durations. `nvx-time` separates command
startup, generation-ID port/lock work, each pre-capture check and owner
transaction, and capture preflight through `capture.port-write`, immediately
before the snapshot port write. Early Rust runtime generation fields can
precede loading persisted state; correlate by invocation/PID and the final
port marker instead of treating a startup zero as a restore generation.
Native markers also include `utc_ns` from one enabled-only clock read.
Require the time state to be `synchronized` in each capturing session.
Pair the host's realtime and performance clocks outside its capture timer.
Map the guest port marker to the host performance clock by adding its UTC
difference from that pair, then derive wake from the same producer's
kernel-log interval. Independently calibrate the native VMM profile origin
from same-PID records observed before capture. Require, per sample,
`0 <= input_gate_start - mapped_port_marker <= 1 ms`; fail alignment outside
that bound. The phase sum is exact by construction, not an alignment check.
Include the time ABI's clock-pairing and kernel-log clock uncertainty.

A diagnostic controller should emit its own `component=controller
phase=wake` marker through the same builtin redirection immediately after
its trigger read, before launching the helper. Retrieve the ring after a
successor restore, untimed, with `dmesg -s 1048576`. For a chain, retrieve it
only in the final verification successor so collection does not change
whether deferred repair is still pending at the next capture. Do not anchor
the port marker to the gate by assumption; use the UTC mapping and bound
above and compare interleaved tracing-off controls.

The kernel ring budget is 256 KiB. A traced capture produces about 90
records (roughly 11 KiB), with four more records per unsuccessful freezer
poll/sleep iteration. Long waits or deeper chains can exhaust the ring;
require all expected invocation/port markers rather than accepting truncation.

This is not zero-perturbation tracing. Every kmsg marker makes the time
daemon's kernel-log watcher readable on the same single vCPU. The daemon
wakes, consumes and filters these records even though they are not violations.
Markers also run after restore; C1a's paired ON-minus-OFF restored-latency
medians were +0.24 ms for raw instance, +1.44 ms for raw live and +0.84 ms
for Alpine. The measured `capture_elapsed_us` and `capture_cpu_us` include
enabled marker work inside preparation. Tracing can move a capture across
the first-freezer-poll threshold; its effect on tail frequency was not
distinguishable at n=25. Use OFF counts and their uncertainty interval for
frequency estimates, not ON counts.

The follow-up single-vCPU diagnostic measured the daemon's process CPU
clock over helper entry through capture-child launch. At G1–G5, its OFF
runtime delta was zero; ON median deltas were 0.119 ms for raw instance,
0.011 ms for raw live and 0.014 ms for Alpine (25 captures each).
The guest omits `/proc/PID/schedstat`, so this used the POSIX process CPU
clock with two identical diagnostic-only sampler launches in both arms.
This bracket excludes the capture child's port preflight and restore, and
is not a whole-capture attribution. The normal helper starts no sampler.

This is a diagnostic opt-in, not a protocol or capability negotiation.

## Targeted raw capture prelude

The shell entry point and its post-restore repair remain `/sbin/nvx-snapshot`.
It requests `nvx-time pre-capture --owner-output --generation-output`, which
reads the generation ID before acquiring preparation ownership and running
the existing checks. The combined output is `generation=HEX` and
`owner=TOKEN`; plain `--owner-output` still prints only the unchanged token.
Generation failures remain fail closed, and preparation failure still
completes its own cancellation before returning. The owner token, takeover
MSR check and explicit `cancel-capture` path are unchanged.
Contract checks now precede the generation read: a contract refusal exits
1 while keeping the VM running, even if a later generation read would
fail. A valid generation followed by nonfatal failed preparation also
exits 1 without a second cancellation or a freeze write; `nvx-time` has
already completed any required owner cleanup.

The shell opens cgroup.events on FD 9 before writing cgroup.freeze=1 and
retains its frozen flag while `nvx-time wait-frozen --events-fd 9` runs.
The native waiter re-reads that same opened file after every notification,
polling only POLLPRI/POLLERR, with a fresh absolute monotonic five-second
deadline (the former 500 × 10-ms sleep budget). Only `frozen 1` is success;
interrupted calls, coalesced notifications, malformed contents and a
vanished cgroup cannot bypass the state check. The shell closes FD 9 before
scratch sync/FIFREEZE and host-share writeback. Only its trap thaws:
cancel owned preparation, thaw scratch, then thaw the workload, preserving
the existing statuses and fail-closed behavior.

This folds one of the original three time-tool launches; the one native
wait launch replaces all freezer grep/sleep launches. Without a freezer,
three time launches become two. A fast frozen workload path reduces four
external launches to three; the missed-first-poll path removes additional
grep/sleep processes. Mountpoint checks, command-line discovery and share
writeback semantics are deliberately unchanged.

For native-only diagnostics, `NVX_CAPTURE_TIMING=1` records phase stamps
in a bounded in-memory buffer and prints `NVX-CAPTURE-TIMING:` records to
stderr only after the command outcome and port release are settled.
It overrides kernel capture tracing, including shell markers: the measured
path writes no capture markers to kmsg and wakes no kmsg watcher for them.
A successful capture terminates before printing; its captured native
buffer prints when a successor resumes the command. Redirect diagnostic
stderr to initramfs RAM, not a frozen scratch or workload upper.
These stamps use monotonic nanoseconds plus UTC; apply the same synchronized
state requirement and per-port 0–1-ms host-gate alignment bound.

## Keep the transport silent

The init answers the host's capture request, then sends nothing on its
transport until `capture` returns: no progress, output or other response.
When the call returns:

- After `Captured::Continued`, it thaws its workspaces in reverse, where they
  exist, and reports on the same session. nvx-init reports
  `capture-continued`.
- After a failure whose disposition is `Disposition::Resumed`, it thaws and
  reports the failure on the same session. nvx-init writes the failure to the
  console, after `NVX-INIT-CAPTURE:`, and reports `capture-failed`.
- After `Captured::Restored`, it takes the session's reset and attaches again:
  the restored broker has a fresh instance, restarts at its first epoch with a
  reset queued, and ignores the guest's records until the guest acknowledges
  it. nvx-init first hands its guest restore the activation record of the
  restore packet, which `Repaired::activation_record` returns, then waits for
  the reset, within the guest restore's deadline, fails on anything else, and
  acknowledges it, as `Connection::acknowledge` does, before it applies the
  record. A rooted workload restore instead retains its root and mappings:
  repair and thaw have already finished, and RESET abandons no captured
  descendant. Its next PING receives resumed Ready, the single byte `2`.

The guidelines quote this excerpt of the
[`guest::snapshot`](../nvx/src/guest/snapshot.rs) rustdoc, where it
compiles as a public-API doc test:

```rust
use std::time::{Duration, Instant};

use nvx::guest::restore::GuestRestore;
use nvx::guest::snapshot::{self, Captured, Devices, Disks, Disposition, RestoreMode};

/// What the caller does next; it sent nothing on its transport while `capture` ran.
enum Next {
    /// Thaw the workspaces in reverse, where they exist, and report on the same session.
    Report,
    /// Drive this guest restore to Ready with the restore packet's record, and take the
    /// session's reset and acknowledge it before answering the host.
    Activate(GuestRestore),
    /// Start nothing, and power the VM off with this status.
    PowerOff(u8),
}

fn capture(devices: &Devices, deadline: Instant, timeout: Duration) -> Next {
    match snapshot::capture(devices, Disks::Fresh, RestoreMode::ActivatePlatform, deadline) {
        Ok(Captured::Continued) => Next::Report,
        Ok(Captured::Restored(repaired)) => {
            Next::Activate(GuestRestore::new(&repaired, timeout, Instant::now()))
        }
        Err(failure) => match failure.disposition {
            Disposition::Resumed => Next::Report,
            Disposition::MustEnd { status } => Next::PowerOff(status),
            // A disposition that a later version adds cannot be known to be safe.
            _ => Next::PowerOff(125),
        },
        // Nor can an outcome that a later version adds.
        Ok(_) => Next::PowerOff(125),
    }
}
```

## Complete a restore before Ready

`capture` repairs a restored guest before it returns
`Captured::Restored(repaired)`: it activates the restore's processor and
memory targets, reseeds the kernel's random number generator, and finishes
the restore with its acknowledgement. With `RestoreMode::RestoreMachine`,
activation, resource-target and replacement-network settings are refused.
After reseed, its once-only identity stage draws a new machine ID with
`getrandom`, overwrites the retained 33-byte backing inode in place so every
bind sees it, and resets the captured hostname. Its once-only hook stage
runs `/bin/sh -c COMMAND` through the workload launch path, with the captured
identity, empty capabilities and `no_new_privs`, outside the frozen cgroup,
in its own process group and entering the workload root in the child.
PID 1's single collector reaps it; a 10-second deadline bounds it, and output
is discarded through pipes, never written to frozen scratch. An empty
command starts no process. Hooks must not write frozen scratch, detach
work, or wait for a frozen process. Identity, hook or reseed failure is
terminal: no restore acknowledgement or workload thaw follows.

After successful rooted repair and acknowledgement, the coordinator returns
to the workload root, thaws scratch and the cgroup, then acknowledges the
new session's RESET. PING gets `GuestRestoreReady::Resumed`, encoded as `2`
with no transaction or payload. This path is rooted from the start, starts
no activation and arms no activation deadline; EXEC works after Ready.
Later sessions replay resumed Ready, and that completed history does not
block a later capture request. Immediate recapture still needs the time
daemon's suppression handoff.

For a platform restore, the init makes one `GuestRestore` of the
`Repaired`, whose deadline counts from the repair's acknowledgement, or from
when the init makes it for a restore that the host did not gate on one, and
never from a session or a retry. A restore then takes these steps, in this
order:

1. `GuestRestore::new`. nvx-init makes it when `capture` returns, with a
   30-second timeout, and hands it, with `GuestRestore::accept`, the
   guest-restore record that the restore packet's activation record carries
   after the workload's account: the guest restore decodes the record, and
   checks its restore section and the CPUs and memory that the repair
   reports, before anything has a side effect. A packet without a record fails
   the restore. nvx-init then takes the session's reset.
2. The space: the application of the record, with this restore's own network
   policy, then the runtime file systems, the announcer and the switch, as
   [the excerpt](#the-spaces-steps-checked) shows. The init applies the
   record's DNS server, and, when the record publishes the workload's
   listeners, starts the announcer before Ready and owns it as a helper.
   nvx-init forks it from PID 1 before its switch, and runs
   `/sbin/nvx-ingress` with the captured NIC's gateway, as the early boot runs
   it at a cold boot. nvx-init also tells the record's proxy to the executions
   that keep their default environment.
3. `after_restore()` on each workspace, where workspaces exist.
4. `GuestRestore::complete`, with the result.
5. The thaw of the workspaces, in reverse, where they exist.
6. Ready. nvx-init answers the host's request for Ready, the request with
   which the host asks a cold boot's, with Ready, which carries the record's
   transaction ID. nvx-init applies the record before it reads the session;
   an init that reads it meanwhile lets the request join the guest restore,
   whose completion answers it.

nvx-init has no workspace, so it skips the third and fifth steps, not the
order around them. It keeps the applied root, the mapper and its
`MappingTable`, the export's source root, its helpers and the `GuestRestore`
for the VM's life. The host then sends the mapping table, unless it is empty,
and nvx-init records its first execution, once the table is complete, with
`GuestRestore::start`.

The request for Ready of a later session gets the same Ready, and never
applies or switches again: nvx-init keeps the guest restore and its original
deadline across sessions, and a reset on a later session only checks that
deadline. Another request before Ready, and an application that failed,
wholly or partly, are final.

The packet with which a platform restore resumes the Fresh boot carries no
network settings, and `capture` refuses one that does: the guest-restore
record gives the restore its network.

## Failures

- After `Disposition::Resumed`, the init thaws and reports the failure on the
  same session.
- After `Disposition::MustEnd { status }`, it starts nothing, thaws nothing,
  and powers the VM off with that status: the library returns the disposition
  rather than power the VM off itself. nvx-init writes the failure to the
  console, then syncs and powers off with the status.
- A failed guest restore, wholly or partly applied, never reports Ready: the
  init reports the failure and ends the VM. nvx-init writes it to the console,
  after `NVX-INIT-ACTIVATION:`, and powers off with the status of the
  failure's class, which `nvx::protocol::status` defines, such as 54,
  `GUEST_RESTORE_ROOT`, for a root that does not assemble over its upper, from
  which the host attributes the failure.

## Replay

Each restore resumes the captured memory, so:

- An init never captures live external connections, or any other state that
  a restored guest cannot reuse safely: it closes them before the capture, or
  rebuilds them after the restore.
- It never repeats an irreversible effect because execution resumed from
  captured memory.
- The repair reseeds the kernel's random number generator, but not a runtime's
  own random state: a runtime repairs its randomness before it accepts work
  after a restore, in its workspace's `after_restore()` where it has one.

Platform captures precede every workload, and their activation generates a
machine ID only after reseed when the record asks for one. Workload-start
captures instead retain frozen process state; kernel reseed, in-place
identity refresh and the configured runtime hook all precede acknowledgement
and thaw.
