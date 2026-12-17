# Submission plan

[OpenVMM upstream roadmap](README.md)

The [roadmap PRs](prs/README.md) group the chain's commits by topic, in the order in which the chain
grew. This plan repacks them for upstream: by how critical each commit is to NVX's microVM, and on
upstream main wherever a commit needs no other, so that the most critical work goes up first and
waits on as little as possible. What serves only NVX's own tooling stays in the fork; see [Fork-only
commits](#fork-only-commits). The roadmap PRs keep mapping the commits; a pack only says which of
them go up together, and on what. The plan was checked on 2026-12-04 on the v9.1 chain, against its
fork base `adf166954` and upstream main `1d97ebff6`, and the v10.0 reorganization translated it:
each pack holds the v10.0 commits that its v9.1 commits went into, as [Where the v9.1 commits
went](releases/v10.0.md#where-the-v91-commits-went) says, and its replays and type-checks are those
of the v9.1 chain until the packs are checked on a later chain. The reorganization did some of what
the packs needed before they go up, which their rows say, emptied S29, whose two commits went mostly
into S05's 025 and 026, and shrank S07, S08, and S23, whose other commits upstream landed or
superseded; see [Landed upstream](upstream.md#landed-upstream). Upstream main then landed S02, S05's
v10.0 position 029, and S09's v10.0 positions 016 and 017, which the v10.1 rebase dropped, and part
of S10's 176, which the rebase re-expressed on it; see [Landed upstream past the fork
base](#landed-upstream-past-the-fork-base). The packs keep their other commits, whose v10.1
positions their rows give. Position 260 backports the open upstream microsoft/openvmm#4267, which no
pack carries; see [Open upstream pull requests that overlap the
chain](#open-upstream-pull-requests-that-overlap-the-chain). Position 261, which releases the handle
of a FUSE open whose reply cannot be sent, builds on PR31's session tests, so S23 carries it, and
position 262, which keeps OpenVMM's log layer from aborting the process once stderr cannot be
written, applies to upstream main alone; no pack carries it yet. Position 263, the v10.1 rebase's
fixup for microsoft/openvmm#5455, folds into PR17's 058, which stays with the microVM profile.
Position 264, the rebase's fixup of OpenHCL's VPCI relay, which offers a relayed bus's channel only
once the bus's unit has started, extends 011's handling of a failed start, so it can follow S01
upstream; no pack carries it yet. Positions 265 and 266, which carry the CPU profile outside the
time ABI's configuration, change what PR28 and PR29 add, so they stay with the microVM profile, and
so do positions 267 and 269-273, which add the time ABI's reference-time mode and change what PR28
and PR30 add, positions 274-282, which capture and restore microVMs in the mode and change what
PR28 and PR30 add, too, positions 283 and 284, which reject guest TSC writes in the mode and
change what positions 267, 269-273, 281, and 282 add, positions 285-287, which invalidate the
mode's reference TSC page for tests and verify the mode, and change what PR28 and positions 266,
267, 269-273, and 276-284 add, and positions 288 and 289, which make reference time the only
microVM time path and remove the raw-TSC mode, and change what PR28, PR30, and positions 265-267,
269-272, 274-281, 283, 285, and 287 add. Positions 290 and 291, which remove the machinery that
advanced guest time across a downtime, change what PR10, PR19, PR28, PR30, PR33, and positions 276,
281, and 289 add. Folded into the commits that they change, they would leave of S16's 014 only its
`anyhow` dependency of `chipset_device_resources`, which S19's 158 uses, and of S17's 015 only its
persistence of the RTC's state, so S16 is on hold: the next reorganization should fold them, move
that dependency into 158, withdraw S16, and derive again the bases of S17 and S19, which wait for
S16.
Position 268, which has the KVM backend set
the hypervisor bit of a partition with the Hyper-V guest interface itself, changes only upstream's
code, but conflicts on upstream main beside PR30's code, so it goes upstream only rebased onto
upstream main; no pack carries it yet.

## Criticality

| Tier | Meaning |
| --- | --- |
| T1 | Upstream needs it for a working, reliable microVM: without it, the microVM cannot capture or restore correctly, or a guest can exhaust host memory |
| T2 | It fixes a failure that a guest, the host, or a backend can trigger, or keeps a supported host working, but the microVM captures and restores without it |
| T3 | Diagnostics, performance, or test infrastructure that upstream may take, but that no contract of NVX needs |
| W | Withdrawn: the microVM does not need it, so it goes upstream only if upstream asks for it |

A commit, or the part of one, that serves only NVX's own tooling, such as its snapshot profiling,
its benchmarks, and their counters, is fork-only and in no tier: no pack carries it, and the
commits that go up drop what they add for it, as [Fork-only commits](#fork-only-commits) says.

The classes of the [legend](README.md#legend) still apply: a P commit needs an accepted microVM
profile upstream, and N and F commits stay in the fork.

## How the packs were checked

These checks ran on the v9.1 chain, and the positions of this section count in it; [Where the v9.1
commits went](releases/v10.0.md#where-the-v91-commits-went) and the entries of the [PR
pages](prs/README.md) translate them.

Each pack was replayed with `git merge-tree`, a commit at a time, after the packs that it needs:
onto the fork base, which shows whether it needs any other commit of the chain, and onto upstream
main, where an open upstream pull request stands in for the chain commits that it carries, which
shows whether it applies today. A conflict in which the pack only adds lines beside lines that the
target lacks, such as a `mod` declaration beside another commit's, was resolved by keeping the
pack's lines; any other conflict fails the replay. Each pack that replayed was then type-checked on
its replayed tree with `cargo check --all-targets` of the packages that it changes and of the
workspace packages that depend on them directly, with Rust 1.97.1, for x86_64-pc-windows-msvc on
Windows and for x86_64-unknown-linux-gnu under WSL 2. Crates such as `virt_kvm` compile to nothing
on Windows, so only the Linux check covers them. A pack that waits on an open upstream pull request
was type-checked on Windows, on the fork base, with the chain's commits in place of the pull request.

On 2026-12-04, after the plan left NVX's snapshot profiling in the fork, the packs that it changed
were checked again on upstream main `c2cb3051a`, with microsoft/openvmm#4872 and
microsoft/openvmm#5404 standing in for S01 and S02. S05, and S05 with S33, replay without the spans
that 030 and 031 add, type-check on Windows and Linux, and pass the unit tests of
`openvmm_helpers`. S25 replays without 405, and `trycopy`, the only crate that 405 changes, then
type-checks on both. Replays of S15 without 032, of S18 without 205, and of S34 found what their
rows say.

Replays find false dependencies, which the plan ignores. Positions 013 and 014 meet the `mod` lines
of 011 and 013 in `state_unit`, 008 meets those of 007 in `virt_mshv`, 007 a line of 002's guide
section, 207 lines of PR21's 100, 251 a test of PR28's 134, 403 the lines of 049, and 034 a
profiling span beside the partition finalization of 008, but none needs the commit beside it. They
also find two real dependencies, which the plan keeps: 033 opens snapshot artifacts through the
`OpenedSnapshotDirectory` that 031 adds, so S15 takes that type into 033 unless S33 goes up first,
and the slow-unit test that 205 adds stops its units through `StateUnits::stop`, which 236 makes
fallible, so 205 unwraps that result when it follows S18, as 236 does. Type-checking finds
dependencies that replays miss, which the plan keeps too:

- 038 makes the virtio transports implement the input gate of 014, and 041 and 046 implement it for
  their devices, so S12, S13, and S14 wait for S02.
- The RTC and PIT persistence of 018-020 implements the time advance of 015 and uses the periodic
  timer deadline of 017, so S17 waits for S16 and S09.
- The FUSE tests of 321-328, 356, 365, 366, and 368 use `test_with_tracing`, which 318 makes a
  dev-dependency of `fuse` on every host, so S23 waits for S11, which carries 318.
- 036's test uses `test_with_tracing`, which only PR10's 026 makes a dev-dependency of `virt_whp`;
  S15 adds that dependency itself.
- On Linux, 033 calls 031's `nix_error`, as the `OpenedSnapshotDirectory` that it takes from 031
  does, and its test `source_ram_removal_after_open_keeps_the_memory_generation` publishes through
  031's `initialize_snapshot_memory_backing_file` and `write_snapshot_from_owned_memory_file`: it
  checks that a `memory.bin` that 031 links to the source RAM keeps its generation once the source's
  name is removed, so it needs both 031 and 033. When S15 goes up before S33, 033 takes `nix_error`
  with `OpenedSnapshotDirectory`, less the two methods that only 031's publication calls, and the
  test goes up with S33. So changed, at position 030 without 031's publication, 033 type-checks for
  `openvmm_helpers`, whose unit tests pass, on Linux and on Windows, the latter with the
  `X64_CR4_TSD` adaptation that [the v9.1 rebase](releases/v9.1.md) describes made in place.
- 045 and 046 add fields to `ConsommeHandle` and `VirtioNetHandle` that upstream's `virtio_bounce`
  test does not set, which the chain sets only in PR29's 407, a fixup of the v9.1 rebase. Those
  lines of 407 move into 045 and 046.
- 403 keeps a removed VPCI bus open across the revocation of its channel, which only 402's
  revocation without a borrow of the bus allows, so S28 waits for S25; with it, 403 compiles
  without S01 and 049.
- 262 builds its XSAVE masks from `x86defs` constants that upstream replaced with `XsaveFeatures`
  in microsoft/openvmm#5342; PR30's 413, a fixup of the v9.1 rebase, adapts it, and folds into it
  at the next reorganization, as it says.
- microsoft/openvmm#5404 makes `ChangeDeviceState::quiesce_input` and `resume_input` synchronous
  calls that return an `InputGateWait` for the caller to await, where 014 made them async, so every
  chain implementation of them, from 038 on, follows that form.

## Packs

### Wave 0: open upstream pull requests

| Pack | Tier | Positions | Upstream pull request | Status on 2026-12-11 |
| --- | --- | --- | --- | --- |
| S01 | T1 | 011 (PR09) | microsoft/openvmm#4872, 9 commits on `12dda04b2` | Open since its author reopened it on 2026-12-04, without an approving review. Carries 011's rollback of a partial start with review changes, and makes `VmRpc::Resume` failable, as v9.1 012 did; 011 carries its change at `705be3d3f`. On 2026-12-04 its checks passed on every target but AMD SNP, whose VMM-test job failed on upstream main too. On 2026-11-05, before it was closed, a maintainer commented that it looked good apart from a needed rebase. Since microsoft/openvmm#5404 merged on 2026-12-09, it conflicts with upstream main. |

microsoft/openvmm#4872 conflicts with microsoft/openvmm#5404, which landed S02, only where each
declares its module of `state_unit`, `start` and `quiesce`, so its rebase onto upstream main keeps
both declarations and unwraps the four unit starts of microsoft/openvmm#5404's tests, which it makes
must-use, as 011 does since the v10.1 rebase moved those changes into it from v10.0 position 012.

### Landed upstream past the fork base

Upstream main has landed nothing past the fork base, `00acc9bee`. Past the v10.0 fork base, it
landed S02, S05's v10.0 position 029, and S09's v10.0 positions 016 and 017, so they no longer go up,
and the v10.1 rebase dropped their commits; see [Landed upstream](upstream.md#landed-upstream).

| Pack | Tier | v10.0 positions | Upstream pull request | Upstream commit | What it lands |
| --- | --- | --- | --- | --- | --- |
| S02 | T1 | 012 (PR09) | microsoft/openvmm#5404, merged on 2026-12-09 | `36212c86b` | 012's input gate, with the patch ID of `3c778473f`, whose change 012 carried with both of `state_unit`'s module declarations and the four unit starts that its tests unwrapped for microsoft/openvmm#4872, which moved into 011 |
| S05, part | T1 | 029 (PR11) | microsoft/openvmm#5435 and microsoft/openvmm#5438, merged on 2026-12-09 and 2026-12-10 | `c1a6edc0f`, `db4271267` | 029's bounds of `manifest.bin` and `state.bin`, its format identifiers, and its recorded length of `state.bin`, in its field numbers, but at manifest version 1, where 029 raised the version to 3 and kept reading version 2 manifests |
| S09, part | T1 | 016-017 (PR10) | microsoft/openvmm#5477, merged on 2026-12-10 | `edb97d58b` | 016's and 017's periodic timers, with the patch ID of the two together |

S12, S16, S18, and S34, which went up on S02, now go up on upstream main and their other bases, and
S17, which waited for S09 only for v10.0 017's periodic timer deadline, waits only for S16. S05 and
S09 keep their other commits; the replays and type-checks of their rows included v10.0 029, 016,
and 017. microsoft/openvmm#5479, merged on 2026-12-10 as the fork base, lands S10's refusal of a
restored XSAVE area whose components lie outside the partition's capabilities, which 176 now takes
from upstream; S10 keeps 176's checks of the area's lengths and layout.

### Wave 1: critical packs

| Pack | Tier | Positions | Topic | Base | Replay on v9.1: fork base, main | Type-check on v9.1 | Before it goes up |
| --- | --- | --- | --- | --- | --- | --- | --- |
| S03 | T1 | 012 (PR09) | Exact state-unit inventory in saved state | main | applies, applies | Windows and Linux passed | Nothing |
| S04 | T1 | 005 (PR02) | Bounded flush of file-backed mappings, which a capture needs before it publishes guest RAM | main | applies, applies | Windows and Linux passed | Leave its ignored timing test, `profile_fragmented_file_flush`, in the fork; microsoft/openvmm#5484, opened on 2026-12-10, proposes 005 without it, adapted to the review of the closed microsoft/openvmm#4558, with a recovery of `trycopy` from in-page I/O errors |
| S05 | T1 | 025, 026 (PR11) | Durable staged publication, with the long paths and the refusal to publish over an empty directory that S29 carried | main | applies, applies | Windows and Linux passed, and so did the unit tests of `openvmm_helpers` | 025 is microsoft/openvmm#5417, whose change at `ca0dc03d5` carries v9.1 030's publication, v9.1 204's long paths, and a `memory_length_must_match_the_manifest` test that shortens `memory.bin` after publication; on 2026-12-09 the pull request was rebased onto microsoft/openvmm#5435, and gained a commit that moves the snapshot's file-system operations into `pal`, as review asked, and it now conflicts with microsoft/openvmm#5438; leave 026's profiling spans in the fork |
| S06 | T1 | 033 (PR13) | Device-private virtio state, restored while the device is stopped, and the queue progress that a failed start keeps | main | applies, applies | Windows and Linux passed | Nothing |
| S07 | T1 | 038-039 (PR13) | TAP queue quiesce on microsoft/openvmm#5436's contract, and the static IPv4 identity | main | applies, applies | Failed in `vmm_tests` | Nothing: the v10.0 reorganization moved v9.1 407's `virtio_bounce` lines into 039, and microsoft/openvmm#5436 landed the contract and Consomme's quiesce; microsoft/openvmm#5439, opened on 2026-12-07, proposes 038's retention of the transmits that TAP cannot take yet, and microsoft/openvmm#5440, stacked on it, 038's queue quiesce, with its own copy of microsoft/openvmm#5436, so that it conflicts with upstream main |
| S08 | T1 | 041 (PR13) | Virtio-fs inode aliases | main | applies, applies | Windows and Linux passed | Nothing: microsoft/openvmm#5441 landed the FUSE session state; microsoft/openvmm#5442, opened on 2026-12-07, proposes another implementation of 041, with tests |
| S09 | T1 | 135 (PR33) | VM times past the host clock | main | applies, applies | Windows and Linux passed | Nothing; 252 is withdrawn. microsoft/openvmm#5483, opened on 2026-12-10, proposes 135's mapping of VM times beyond the host clock, without its reset of the resumed instant and its part in the time advance across downtime |
| S10 | T1 | 164, 172, 176, 178 (PR30) | KVM interrupts held outside `KVM_RUN`, XSAVE bounds, and a backend's refusal to save what it cannot hold | main | applies, applies | Linux failed at v9.1 262, now 176 | Nothing: the v10.0 reorganization folded into 176 the `XsaveFeatures` masks of the fixup at v9.1 413. The draft microsoft/openvmm#5478, opened on 2026-12-10, proposes 172, and microsoft/openvmm#5479, merged that day as the v10.1 fork base, landed 176's refusal of a restored XSAVE area whose components lie outside the partition's capabilities, without 176's checks of the area's lengths and layout, which go up on it |
| S11 | T1 | 010 (PR06), 210 (PR31) | Bounded virtio-fs guest payloads and rate-limited diagnostics, and FUSE request data checked against what the request carries before it is allocated | main | applies, applies | Windows and Linux passed | Nothing |
| S12 | T1 | 034 (PR13) | Input gate through the virtio transports | S06 | applies, applies | Fork base passed on Windows; failed on S02 | Nothing: the v10.0 reorganization made 034 follow S02's `InputGateWait` |
| S13 | T1 | 004 (PR02), 035-037 (PR13) | Console attachments, write failures, and buffered console I/O across a restore | S12 | applies, applies | Fork base passed on Windows | Nothing: the v10.0 reorganization made 037 follow S02's `InputGateWait` |
| S14 | T1 | 040, 157 (PR13) | Drained virtio-net queues across a restore | S07, S13 | applies, applies | Failed in `vmm_tests` | Agree it with microsoft/openvmm#4713; the v10.0 reorganization moved v9.1 407's `virtio_bounce` lines into 040, made it follow S02's `InputGateWait`, and re-expressed it on microsoft/openvmm#5436's `QuiescedQueue` |
| S15 | T1 | 029-032 (PR12), 255 (PR33) | Private copy-on-write restore, restore readiness, and WHP's lazy RAM registration | S01, S03, S05 | failed at 029, which needs 027's `OpenedSnapshotDirectory` | Not rechecked as a pack; 029, changed as the next column says, type-checked for `openvmm_helpers` at v9.1 030 on Windows and Linux, where its unit tests passed; with 028, the fork base failed in `virt_whp`'s test | Unless S33 goes up first, take into 029 027's `OpenedSnapshotDirectory`, without its two publication methods, and its `nix_error`, and leave 029's test `source_ram_removal_after_open_keeps_the_memory_generation`, which publishes through 027, to S33; keep 029's other restore tests, which replace the one that S05 changes; leave the profiling spans of 030 and 031, and 031's use of 028's counters, in the fork; add 032's dev-dependency; build on microsoft/openvmm#5357. The v10.0 reorganization adapted 031 to S01's VM worker, which tears the VM down after a failed load, and to its REPL's handling of a resume |
| S16 | T1 | 014 (PR10) | Guest time across stopped downtime | S01, S03, S09, S18 | applies, failed at 014 | Fork base passed on Windows | Hold: position 290 removes all that 014 adds but its `anyhow` dependency of `chipset_device_resources`, which S19's 158 uses, since nothing has advanced guest time across a downtime since position 288; the next reorganization should fold 290 into 014, move the dependency into 158, and withdraw S16. Before that, the v10.0 reorganization put S18's 013 first and moved its changes to the lines of 014 into 014, whose time advance calls the `run_op` with an uncertain state and the `check_no_terminal_units` that 013 adds, and whose tests extend 013's `tests/lost.rs`, `tests/stop.rs`, and `tests/terminal.rs`, so S16 waits for S18 and moves no test; it also adapted 014 to S01's documentation of `start` |
| S17 | T1 | 015-016 (PR10) | RTC and PIT state across a restore | S16 | applies, waits for S16 | Fork base passed on Windows | Agree it with microsoft/openvmm#5112 and microsoft/openvmm#5113 |
| S18 | T1 | 013 (PR09) | Failed stops, and the other state changes that meet a lost unit | S01 | failed at v9.1 236 | Not checked | Nothing: the v10.0 reorganization re-expressed 013 on S01 and S02, and moved its changes to the lines of 014, 057, 058, 061, 080, and 156 into those commits, with v9.1 237 and 415, so it no longer waits for S16, as v9.1 237 did, and S16 waits for it |
| S19 | T1 | 158, 205 (PR13) | Device start confirmation and its restore cases | S12, S14, S16 | failed at v9.1 209, waits for S16 | Not checked | The split that [PR13](prs/pr13.md) records: 158's changes to the lines of PR16's 152 move into that commit. The v10.0 reorganization moved v9.1 209's changes into 074 and 108, and reconciled 205 with microsoft/openvmm#4725 |

### Wave 2: fixes

| Pack | Tier | Positions | Topic | Base | Replay on v9.1: fork base, main | Type-check on v9.1 | Before it goes up |
| --- | --- | --- | --- | --- | --- | --- | --- |
| S20 | T2 | 008 (PR05) | Race-free MSHV `RUN_VP` cancellation | main | applies, applies | Linux passed | Leave out its conversion of the LINT0 kick in `extint.rs` while microsoft/openvmm#5446 is not upstream |
| S21 | T2 | 209, 211, 222, 224, 226, 244, 246-247 (PR31) | Request checks in FUSE and virtio-fs, `FUSE_FSYNCDIR` on an aggregate's synthetic root, and Windows `lxutil` fixes | main | failed at v9.1 342, now 224, in a line of PR22 | Windows and Linux passed, with 224 adapted | 224's check goes into upstream's `fsync_dir`, whose `get_file` takes no node until PR22's 220 passes it the request's, as [PR31](prs/pr31.md) says |
| S22 | T2 | 212 (PR31) | SETATTR times with out-of-range nanoseconds | main | failed at 212 | Not checked | Rebase it without the confinement check that PR27's 115 adds beside its line |
| S23 | T2 | 213-218, 232, 261 (PR31) | FUSE reply lengths and error codes, and the handles of opens whose reply cannot be sent | S11 | failed at v9.1 427, now 261, in lines of v9.1 367 | Windows and Linux passed, with v9.1 427 split | Nothing: microsoft/openvmm#5441 superseded the `FUSE_INIT` changes of v9.1 328, 356, and 366-368, and with v9.1 367 gone, 261 changes no line of another chain commit |
| S24 | T2 | 166-170, 207-208, 228-230, 233 (PR32) | PIT, RTC, and IOAPIC fixes, and device wiring and range checks | main | applies, applies | Windows and Linux passed | Nothing |
| S25 | T2 | 146, 148, 183, 236, 241, 249, 256, 258 (PR33) | Disk, network, topology, io-uring, VPCI, and fault-handler fixes | main | applies, applies | Windows and Linux passed | Nothing |
| S26 | T2 | 250-251 (PR33) | A unit's references and dependency cycles, checked when it is added | S24 | applies, applies | Failed in 251's test on Windows | 251's test drops `.unwrap()` from `start`, `start_stopped_units`, and `stop`, as [PR33](prs/pr33.md) says; the v10.0 reorganization made it take its spawn error without the `Debug` of `SpawnedUnit`, which microsoft/openvmm#5365 removed |
| S27 | T2 | 151 (PR33) | The ranges of guest memory that a device may access | main | applies, failed at 151 | Not checked | Nothing: the v10.0 reorganization rebased 151 onto microsoft/openvmm#5365's and microsoft/openvmm#5381's `guestmem` |
| S28 | T2 | 257 (PR33) | A removed VPCI bus kept open while its channel is revoked | S25 | applies, applies | Windows passed | Nothing |
| S30 | T2 | 206 (PR16), its PCI change | The PCI transport's INTx line held from a restore until the device starts | main | its PCI change applies, applies | Windows and Linux passed | Split the PCI change from 206's virtio-mmio change, which follows PR16's 054 with the microVM profile, and test it outside 205's module, as [PR16](prs/pr16.md) says |

S29 has no commits of its own any more: the v10.0 reorganization folded v9.1 204's long paths in
`pal` and most of v9.1 229's refusal to publish a snapshot over an empty directory into S05's 025,
which microsoft/openvmm#5417 proposes, and 026, and the rest into 061, 077, and 139, which stay with
the microVM profile.

### Optional packs

| Pack | Tier | Positions | Topic | Base | Replay on v9.1: fork base, main | Type-check on v9.1 |
| --- | --- | --- | --- | --- | --- | --- |
| S31 | T3 | 006 (PR03) | Linux descriptor-table pre-expansion, which shortens a restore | main | applies, applies | Linux passed |
| S32 | T3 | 009 (PR05) | MSHV BSP created after guest RAM, about 10 ms less per launch and restore | S20 | applies, applies | Linux passed |
| S33 | T3 | 027 (PR11) | OpenVMM-owned guest RAM published as the exact file, which spares a capture the copy of guest RAM | S05 | applies, applies, without its spans | Windows and Linux passed, and so did the unit tests of `openvmm_helpers` |
| S34 | T3 | 156 (PR09) | A log of the units that a state change still waits for | S01 | failed at 156 | Not checked |
| S35 | T3 | 259 (PR33) | Where a fault outside `trycopy`'s recovery regions happened, written to stderr before the process ends | S25 | applies, applies | Windows and Linux passed |

Upstream declined 009 in microsoft/openvmm#4607, but PR28's MSHV time ABI registers its CPUID on the
BSP that 009 creates, so the fork keeps it until PR28 needs it no more. S33 leaves 027's profiling
spans in the fork. If S15 goes up first, its 029 takes 027's `OpenedSnapshotDirectory` and
`nix_error`, and S33 adds 029's test `source_ram_removal_after_open_keeps_the_memory_generation`,
which needs both. S34's changes to the lines of PR17's 061 and PR25's 109 move into those commits,
as [PR09](prs/pr09.md) says; the v10.0 reorganization rebased it onto S01 and S02. S35 needs S25
only for 258, which passes the faults that it reports to the previous handler.

### Withdrawn from the upstream plan

| Positions | Roadmap PR | Why | At the next reorganization |
| --- | --- | --- | --- |
| 001 | PR01 | Upstream declined it in microsoft/openvmm#4451; it avoids a delay-load fault on some Windows builds | Keep it in the fork while NVX's Windows builds need it |
| 002 | PR01 | Local VMM-test temporary directories; microsoft/openvmm#4618 was closed without a maintainer's review | Keep it in the fork |
| 003 | PR01 | UEFI boot from PCIe NVMe on WHP, which a Windows servicing release fixes (microsoft/openvmm#4615); a microVM boots without UEFI and without Hyper-V enlightenments, whose leaf 003 masks. The v10.0 reorganization folded v9.1 423 into it, and microsoft/openvmm#5443 proposes both for upstream main | Drop it; PR17's 062, the next commit to change `virt_whp`'s `cpu_contract.rs`, creates it, and the later CPUID tests stop masking the GPA pinning enlightenment |
| 007 | PR05 | PIC ExtINT on MSHV; the microVM's MP table routes every interrupt through the IOAPIC. 007 carries the change of microsoft/openvmm#5446, which proposes it for upstream main | Keep it in the fork or drop it, with 008's conversion of its LINT0 kick |
| 042 | PR14 | MADT overrides for level-triggered IRQs; a microVM builds no ACPI tables and has no level-triggered IRQ. 042 carries the change of microsoft/openvmm#5444, which proposes it for upstream main | Drop it, moving the tests that PR15's 155 extends; 257 does not need it |
| 252 | PR33 | microsoft/openvmm#5385 fixed the panic that v9.1 398 fixed, in the same way, so 252 carries only the tests of microsoft/openvmm#5445 | Keep it in the fork while microsoft/openvmm#5445 is open, and drop it once that merges |

### Fork-only commits

These commits, and parts of commits, only measure OpenVMM for NVX: the opt-in profiler that writes
`OPENVMM_SNAPSHOT_PROFILE_V1` records to stderr when `OPENVMM_STARTUP_PROFILE` is set, which NVX's
[benchmarks](../benchmarks.md#snapshot-lifecycle-profile) and its `snapshot-rollback` microVM
scenario read, the fault counters that feed it, the benchmark that the `phase2` suite of NVX's
[`benchmark`](../usage.md#benchmark) command runs, and a manual timing test. A working, reliable
microVM needs none of them, so no pack carries them, and the commits that go up drop what they add
for them.

| Positions | Roadmap PR | What stays in the fork | For the commits that go up |
| --- | --- | --- | --- |
| 024 | PR11 | The profiler | 026, 027, 030, and 031 go up without their spans, and so do the commits of the microVM profile |
| 028 | PR12 | Counters of guest-memory faults and of the bytes that resolving them populates, which only the restore profile reads; microsoft/openvmm#5328 landed the copy-on-write mapping that the commit carried | 031 goes up without them; upstream counts the guest faults of each mapping for `inspect` |
| 110 | PR26 | `phase2_snapshot_bench`, a benchmark of publication and private restore | At the next reorganization, PR28's 131 leaves its removal of two of the benchmark's lines to 110 |
| Part of 005 | PR02 | `profile_fragmented_file_flush`, an ignored manual timing test of the Windows flush | 005 goes up in S04 without it |

### The microVM profile

The other commits stay in the stack of roadmap PRs: PR15-PR18, PR20, PR22, PR25, PR27, PR28, and
PR29 (P), PR19, PR21, PR23, and PR24 (N), PR30's other 43 commits, which need PR28's time ABI,
PR31's 219, 221, 223, 225, 227, 231, and 245, and PR32's 171. They are the microVM itself, so they
are T1 for NVX, but they cannot go up on upstream main alone: each of these PRs conflicts there at
its first commit or soon after, and blame within the chain ties the other commits to the PRs whose
code they change, as the [PR summary](README.md#pr-summary) says. Only PR16's 206 sends a part
ahead: S30 carries its PCI change, and its virtio-mmio change stays with PR16. The profiling spans
that 057, 061, 063, 077, 079, 080, 082, 104, 123, and 131 add or change stay in the fork. PR17's 061
and PR19's 077 publish OpenVMM-owned guest RAM through S33's 027, so they go up after S33, or
publish through S05's copy instead.

PR10's 017, 018, and 020-023 and PR17's 060, 062, 063, and 065 kept at most 34% of their lines at
the v9.1 pin, and 017 and 060 none, since position 131 and later PR28 commits rewrite them. A
reorganization that moves PR28's time ABI ahead of PR17 should fold them, with PR10's 019, into PR28
instead of proposing them, as [How positions 127-424 were
assigned](prs/README.md#how-positions-127-424-were-assigned) says.

## Open upstream pull requests that overlap the chain

Of the 176 pull requests open to upstream main on 2026-12-04, 137 change files that the chain
changes, and 48 conflict with the chain itself: their changes conflicted on the v9.1 chain at
`64d6d9c81` and not on its fork base. Since then, microsoft/openvmm#5382 merged on 2026-12-07, and
the v10.0 reorganization resolved its conflicts, and microsoft/openvmm#4024, microsoft/openvmm#4378,
and microsoft/openvmm#5402 were closed. These change what the packs and the profile change:

| Upstream pull request | Change | Packs and roadmap PRs | Effect on the plan |
| --- | --- | --- | --- |
| microsoft/openvmm#4531 (draft) | KVM guest clocks and LAPIC timers frozen across VM pauses | PR10's 020 and 023, PR28 | KVM time continuity that PR28 rewrites; PR28's KVM half should build on it |
| microsoft/openvmm#4290 | The KVM guest TSC aligned with the partition reference clock | PR28 | Conflicts in `virt_kvm` |
| microsoft/openvmm#5112, microsoft/openvmm#5113 | The RTC's update-in-progress timing and deferred RTC reads; changes requested | S17 | Conflicts in `cmos_rtc` |
| microsoft/openvmm#5357 | Copy-on-write snapshot memory for ttrpc `RestoreVM` | S15's 030, and 049, 083, and 160, which took v9.1 414 | The mapping that 030 uses for a restore; S15 can build on it |
| microsoft/openvmm#5244, microsoft/openvmm#4676 | An explicit restore kind, same VM or clone, and eager-copy restore | S15, PR17, PR20 | Every microVM restore is a clone; conflicts in the restore paths and their guide |
| microsoft/openvmm#4664 | A new VM generation ID on restore, through VMGenID | PR17, PR20 | A microVM has no ACPI; its restore hands the guest entropy and a generation ID in the time ABI's restore packet |
| microsoft/openvmm#4713, microsoft/openvmm#4729 (drafts) | virtio-net queues across pause and restore, and vhost-user ring enable | S14, S19 | [The device restore contract](device-restore-contract.md) reuses their designs; conflicts in `virtio`'s device |
| microsoft/openvmm#5150 | virtio configuration-change notifications | S06, S12-S14, S19 | Conflicts in the virtio transports and devices |
| microsoft/openvmm#4717 | virtio PCI MSI-X mapping and live queue routing | S19's 205 | Conflicts in the virtio transports |
| microsoft/openvmm#4982 | Userspace virtio-vsock save and restore | S06, S19 | Conflicts in `virtio`'s device and tests, and in `pci_core`'s MSI-X |
| microsoft/openvmm#4855 | Interrupt lines synchronized with the VM lifecycle | S19, PR32 | Overlaps the device restore contract, without a textual conflict |
| microsoft/openvmm#5332 | CPU hotplug on KVM and MSHV | PR20, PR30 | Conflicts in `partition_unit`'s VP set and the management RPC |
| microsoft/openvmm#4659 | A gate for the ttrpc `VmService`'s mutating calls | PR17, PR25 | Conflicts in the ttrpc service and its guide |
| microsoft/openvmm#5401, microsoft/openvmm#4961, microsoft/openvmm#4504 | virtio-fs workers per queue, and inode handles | S08, S21-S23, PR22, PR27, PR31 | Conflicts in `virtiofs` and `lxutil` |
| microsoft/openvmm#3744 | KVM nested virtualization state saved and restored | PR30 | Conflicts in `virt_kvm` |
| microsoft/openvmm#5268 | MSHV's policy for unimplemented MSRs | PR28, PR30 | Conflicts in `virt_mshv` |
| microsoft/openvmm#4934, microsoft/openvmm#4936 | `net_tap` frame parsing and VLAN tags | S07's 038 | Conflicts in `net_tap`'s transmit path |

microsoft/openvmm#4267, which another author has open upstream, notifies a guest when a packed
virtqueue completion passes its armed position. microsoft/openvmm#5403 cherry-picked it unchanged
into `feature/microvm/dev` on 2026-12-04, as v9.1 position 426, now position 260, to fix
microsoft/nvx#2504, so the rebase after microsoft/openvmm#4267 merges drops that position.
