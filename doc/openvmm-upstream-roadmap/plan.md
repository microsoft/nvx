# Submission plan

[OpenVMM upstream roadmap](README.md)

The [roadmap PRs](prs/README.md) group the chain's commits by topic, in the order in which the chain
grew. This plan repacks them for upstream: by how critical each commit is to NVX's microVM, and on
upstream main wherever a commit needs no other, so that the most critical work goes up first and
waits on as little as possible. What serves only NVX's own tooling stays in the fork; see
[Fork-only commits](#fork-only-commits). The roadmap PRs keep mapping the commits; a pack only says
which of them go up together, and on what. The plan was checked on 2026-12-04 against the fork base
`adf166954` and upstream main `1d97ebff6`: positions 001-425 at the chain's `64d6d9c81`, and
position 427 at `3eb55b25b`, NVX's pin before positions 428 and 429. Of the later positions, 426
backports the open upstream microsoft/openvmm#4267, which no pack carries; see [Open upstream pull
requests that overlap the chain](#open-upstream-pull-requests-that-overlap-the-chain). 427, which
releases the handle of a FUSE open whose reply cannot be sent, builds on PR31's session tests, so
S23 carries it. 428 and 429, `30b851193` and `3eb8727c7`, fix PR13's 037 and 046, which S06
and S14 carry, and fold into them, apart from what 428 takes from 208 and 213; no pack has been
checked with them yet. 430, which NVX's pin, `3722322d0`, adds, fixes upstream's log output to a
stderr that cannot be written and applies to upstream main alone; no pack carries it yet. See
[Commits after the mapped tip](chain.md#commits-after-the-mapped-tip).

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

| Pack | Tier | Positions | Upstream pull request | Status on 2026-12-04 |
| --- | --- | --- | --- | --- |
| S01 | T1 | 011-012 (PR09) | microsoft/openvmm#4872, 8 commits on `ef6b89ef5` | Reopened that day. Carries 011's rollback of a partial start with review changes that the chain lacks, and makes `VmRpc::Resume` failable, as 012 does. Merges with upstream main. Its checks pass on every target but AMD SNP, whose VMM-test job fails on upstream main too. On 2026-11-05, before it was closed, a maintainer commented that it looked good apart from a needed rebase. |
| S02 | T1 | 014 (PR09) | microsoft/openvmm#5404, 1 commit on `ef6b89ef5` | Opened that day in place of microsoft/openvmm#4626, without needing microsoft/openvmm#4872. Merges with upstream main. Builds, Clippy, and unit tests pass on every target; its Linux VMM-test artifacts failed to install their build packages, an infrastructure failure that upstream main's builds met that day too. |

microsoft/openvmm#4872 and microsoft/openvmm#5404 conflict only where each declares its module of
`state_unit`, `start` and `quiesce`, so whichever merges second keeps both declarations.

### Wave 1: critical packs

| Pack | Tier | Positions | Topic | Base | Replay: fork base, main | Type-check | Before it goes up |
| --- | --- | --- | --- | --- | --- | --- | --- |
| S03 | T1 | 013 (PR09) | Exact state-unit inventory in saved state | main | applies, applies | Windows and Linux pass | Nothing |
| S04 | T1 | 005 (PR02) | Bounded flush of file-backed mappings, which a capture needs before it publishes guest RAM | main | applies, applies | Windows and Linux pass | Leave its ignored timing test, `profile_fragmented_file_flush`, in the fork |
| S05 | T1 | 029-030 (PR11) | A versioned manifest and durable staged publication | main | applies, applies | Windows and Linux pass, and so do the unit tests of `openvmm_helpers` | Leave 030's profiling spans in the fork; since 030 refuses to publish RAM of the wrong length, upstream's `memory_length_must_match_the_manifest` test shortens `memory.bin` after publication instead; 229 joins S29 |
| S06 | T1 | 037, 212 (PR13) | Device-private virtio state, restored while the device is stopped, and the queue progress that a failed start keeps | main | applies, applies | Windows and Linux pass | Nothing |
| S07 | T1 | 042-045, 422 (PR13) | Endpoint queue quiesce, the static IPv4 identity, and virtio-net's save support | main | applies, applies | Fails in `vmm_tests` | Move 407's `virtio_bounce` lines for 045 into it |
| S08 | T1 | 047-048 (PR13) | FUSE session state and virtio-fs inode aliases | main | applies, applies | Windows and Linux pass | Nothing |
| S09 | T1 | 016-017 (PR10), 152 (PR33) | Periodic timers that skip missed periods and start at a deadline, and VM times past the host clock | main | applies, applies | Windows and Linux pass | Nothing; 398 is withdrawn |
| S10 | T1 | 247, 258, 262, 264 (PR30) | KVM interrupts held outside `KVM_RUN`, XSAVE bounds, and a backend's refusal to save what it cannot hold | main | applies, applies | Linux fails at 262 | Fold into 262 the `XsaveFeatures` masks that PR30's 413 gives it |
| S11 | T1 | 010 (PR06), 318 (PR31) | Bounded virtio-fs guest payloads and rate-limited diagnostics, and FUSE request data checked against what the request carries before it is allocated | main | applies, applies | Windows and Linux pass | Nothing |
| S12 | T1 | 038 (PR13) | Input gate through the virtio transports | S02, S06 | applies, applies | Fork base passes on Windows; fails on S02 | Follow S02's `InputGateWait` |
| S13 | T1 | 004 (PR02), 039-041, 208 (PR13) | Console attachments, write failures, and buffered console I/O across a restore | S12 | applies, applies | Fork base passes on Windows | Follow S02's `InputGateWait` |
| S14 | T1 | 046, 207, 238 (PR13) | Drained virtio-net queues across a restore | S07, S13 | applies, applies | Fails in `vmm_tests` | Move 407's `virtio_bounce` lines for 046 into it; follow S02's `InputGateWait`; agree it with microsoft/openvmm#4713 |
| S15 | T1 | 033-036 (PR12), 401 (PR33) | Private copy-on-write restore, restore readiness, and WHP's lazy RAM registration | S01, S03, S05 | fails at 033, which needs 031's `OpenedSnapshotDirectory` | Not rechecked as a pack; 033, changed as the next column says, type-checks for `openvmm_helpers` at position 030 on Windows and Linux, where its unit tests pass; with 032, the fork base failed in `virt_whp`'s test | Unless S33 goes up first, take into 033 031's `OpenedSnapshotDirectory`, without its two publication methods, and its `nix_error`, and leave 033's test `source_ram_removal_after_open_keeps_the_memory_generation`, which publishes through 031, to S33; keep 033's other restore tests, which replace the one that S05 changes; leave the profiling spans of 034 and 035, and 035's use of 032's counters, in the fork; add 036's dev-dependency; adapt 035 to S01's VM worker, which tears the VM down after a failed load, and to its REPL's handling of a resume; build on microsoft/openvmm#5357 |
| S16 | T1 | 015 (PR10) | Guest time across stopped downtime | S01, S02, S03, S09 | applies, fails at 015 | Fork base passes on Windows | Adapt to S01's documentation of `start`, and move its check of a time advance in the terminal state into S01's tests, which lack 011's `tests/terminal.rs` |
| S17 | T1 | 018-020, 195 (PR10) | RTC and PIT state across a restore | S09, S16 | applies, waits for S16 | Fork base passes on Windows | Agree it with microsoft/openvmm#5112 and microsoft/openvmm#5113 |
| S18 | T1 | 236, 415 (PR09), 237 (PR10) | Failed stops, and the other state changes that meet a lost unit | S01, S02; S16 for 237 | fails at 236 | Not checked | The splits that [PR09](prs/pr09.md) records: 236's changes to the lines of 015, 035, 067-068, and 090 move into those commits, and its change to the test that S34's 205 adds moves into 205; adapt to S01 and S02 |
| S19 | T1 | 209, 213, 233, 306-307, 310 (PR13) | Device start confirmation and its restore cases | S12, S14, S16 | fails at 209, waits for S16 | Not checked | The splits that [PR13](prs/pr13.md) records: 209's changes to the lines of 084 and 119, and 213's to those of 178, move into those commits; reconcile 307 with microsoft/openvmm#4725 |

### Wave 2: fixes

| Pack | Tier | Positions | Topic | Base | Replay: fork base, main | Type-check | Before it goes up |
| --- | --- | --- | --- | --- | --- | --- | --- |
| S20 | T2 | 007 (PR05) | Race-free MSHV `RUN_VP` cancellation | main | applies, applies | Linux passes | Nothing |
| S21 | T2 | 317, 319, 337, 342, 351, 386, 388-389 (PR31) | Request checks in FUSE and virtio-fs, `FUSE_FSYNCDIR` on an aggregate's synthetic root, and Windows `lxutil` fixes | main | fails at 342, in a line of PR22's 335 | Windows and Linux pass, with 342 adapted | 342's check goes into upstream's `fsync_dir`, whose `get_file` takes no node until PR22's 335 passes it the request's, as [PR31](prs/pr31.md) says |
| S22 | T2 | 320 (PR31) | SETATTR times with out-of-range nanoseconds | main | fails at 320 | Not checked | Rebase it without the confinement check that PR27's 126 adds beside its line |
| S23 | T2 | 321-328, 356, 365-366, 368 (PR31), 427 (unassigned) | FUSE reply lengths, error codes, `FUSE_INIT`, and the handles of opens whose reply cannot be sent | S08, S11 | fails at 427, in lines of 367 | Windows and Linux pass, with 427 split | 427's changes to the lines of PR31's 367, an import and a call in its test, move into 367, which stays with the microVM profile |
| S24 | T2 | 250-253, 255, 315-316, 357, 359-360, 369 (PR32) | PIT, RTC, and IOAPIC fixes, and device wiring and range checks | main | applies, applies | Windows and Linux pass | Nothing |
| S25 | T2 | 170, 172, 270, 374, 380, 395, 402, 404 (PR33) | Disk, network, topology, io-uring, VPCI, and fault-handler fixes | main | applies, applies | Windows and Linux pass | Nothing |
| S26 | T2 | 396-397 (PR33) | A unit's references and dependency cycles, checked when it is added | S24 | applies, applies | Fails in 397's test on Windows | 397's test drops `.unwrap()` from `start`, `start_stopped_units`, and `stop`, as [PR33](prs/pr33.md) says, and its `unwrap_err`, which needs the `Debug` of `SpawnedUnit` that microsoft/openvmm#5365 removed |
| S27 | T2 | 177 (PR33) | The ranges of guest memory that a device may access | main | applies, fails at 177 | Not checked | Rebase onto microsoft/openvmm#5365's `guestmem` |
| S28 | T2 | 403 (PR33) | A removed VPCI bus kept open while its channel is revoked | S25 | applies, applies | Windows passes | Nothing |
| S29 | T2 | 204 (PR33), 229 (PR11) | Long paths in secure file creation, and no publication over an empty directory | S05 | 204 applies; 229's guide text fails | Not checked | 204's snapshot publication fixture and tests, which need PR19's paired scratch, move into PR19's 087, keeping its PAL implementation and tests, as [PR33](prs/pr33.md) says; 229 needs 214's Windows path helper and follows later guide text |
| S30 | T2 | 308 (PR16), its PCI change | The PCI transport's INTx line held from a restore until the device starts | main | its PCI change applies, applies | Windows and Linux pass | Split the PCI change from 308's virtio-mmio change, which follows PR16's 063 with the microVM profile, and test it outside 307's module, as [PR16](prs/pr16.md) says |

### Optional packs

| Pack | Tier | Positions | Topic | Base | Replay: fork base, main | Type-check |
| --- | --- | --- | --- | --- | --- | --- |
| S31 | T3 | 006 (PR03) | Linux descriptor-table pre-expansion, which shortens a restore | main | applies, applies | Linux passes |
| S32 | T3 | 008 (PR05) | MSHV BSP created after guest RAM, about 10 ms less per launch and restore | S20 | applies, applies | Linux passes |
| S33 | T3 | 031 (PR11) | OpenVMM-owned guest RAM published as the exact file, which spares a capture the copy of guest RAM | S05 | applies, applies, without its spans | Windows and Linux pass, and so do the unit tests of `openvmm_helpers` |
| S34 | T3 | 205 (PR09) | A log of the units that a state change still waits for | S01, S02 | fails at 205 | Not checked |
| S35 | T3 | 405 (PR33) | Where a fault outside `trycopy`'s recovery regions happened, written to stderr before the process ends | S25 | applies, applies | Windows and Linux pass |

Upstream declined 008 in microsoft/openvmm#4607, but PR28's MSHV time ABI registers its CPUID on the
BSP that 008 creates, so the fork keeps it until PR28 needs it no more. S33 leaves 031's profiling
spans in the fork. If S15 goes up first, its 033 takes 031's `OpenedSnapshotDirectory` and
`nix_error`, and S33 adds 033's test `source_ram_removal_after_open_keeps_the_memory_generation`,
which needs both. S34's changes to the lines of PR17's 071 and PR25's 120 move into those commits,
as [PR09](prs/pr09.md) says, and it adapts to S01 and S02. S35 needs S25 only for 404, which passes
the faults that it reports to the previous handler.

### Withdrawn from the upstream plan

| Positions | Roadmap PR | Why | At the next reorganization |
| --- | --- | --- | --- |
| 001 | PR01 | Upstream declined it in microsoft/openvmm#4451; it avoids a delay-load fault on some Windows builds | Keep it in the fork while NVX's Windows builds need it |
| 002 | PR01 | Local VMM-test temporary directories; microsoft/openvmm#4618 was closed without a maintainer's review | Keep it in the fork |
| 003, 423 | PR01 | UEFI boot from PCIe NVMe on WHP, which a Windows servicing release fixes (microsoft/openvmm#4615); a microVM boots without UEFI and without Hyper-V enlightenments, whose leaf 003 masks | Drop both; PR17's 072, the next commit to change `virt_whp`'s `cpu_contract.rs`, creates it, and the later CPUID tests stop masking the GPA pinning enlightenment |
| 009 | PR05 | PIC ExtINT on MSHV; the microVM's MP table routes every interrupt through the IOAPIC | Keep it in the fork or drop it |
| 049 | PR14 | MADT overrides for level-triggered IRQs; a microVM builds no ACPI tables and has no level-triggered IRQ | Drop it, moving the tests that PR15's 185 extends; 403 does not need it |
| 398 | PR33 | microsoft/openvmm#5385 fixes the same panic on upstream main | Drop it at the next rebase |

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
| 028 | PR11 | The profiler | 030, 031, 034, and 035 go up without their spans, and so do the commits of the microVM profile |
| 032 | PR12 | Counters of guest-memory faults and of the bytes that resolving them populates, which only the restore profile reads; microsoft/openvmm#5328 landed the copy-on-write mapping that the commit carried | 035 goes up without them; upstream counts the guest faults of each mapping for `inspect` |
| 121 | PR26 | `phase2_snapshot_bench`, a benchmark of publication and private restore | At the next reorganization, PR28's 142 leaves its removal of two of the benchmark's lines to 121 |
| Part of 005 | PR02 | `profile_fragmented_file_flush`, an ignored manual timing test of the Windows flush | 005 goes up in S04 without it |

### The microVM profile

The other commits stay in the stack of roadmap PRs: PR15-PR18, PR20, PR22, PR25, PR27, PR28, and
PR29 (P), PR19, PR21, PR23, and PR24 (N), PR30's other 64 commits, which need PR28's time ABI,
PR31's 329, 331, 338, 344, 352, 358, 361, 367, and 387, PR32's 256, and PR33's 214. They are the
microVM itself, so they are T1 for NVX, but they cannot go up on upstream main alone: each of these
PRs conflicts there at its first commit or soon after, and blame within the chain ties the other
commits to the PRs whose code they change, as the [PR summary](README.md#pr-summary) says. Only
PR16's 308 sends a part ahead: S30 carries its PCI change, and its virtio-mmio change stays with
PR16. The profiling spans that 067, 071, 073, 087, 089, 090, 092, 114, 134, and 142 add or change
stay in the fork. PR17's 071 and PR19's 087 publish OpenVMM-owned guest RAM through S33's 031, so
they go up after S33, or publish through S05's copy instead.

PR10's 021, 022, and 024-027 and PR17's 070, 072, 073, and 075 keep at most 34% of their lines at
the pin, and 021 and 070 none, since position 142 and later PR28 commits rewrite them. A
reorganization that moves PR28's time ABI ahead of PR17 should fold them, with PR10's 023, into PR28
instead of proposing them, as [How positions 127-424 were
assigned](prs/README.md#how-positions-127-424-were-assigned) says.

## Open upstream pull requests that overlap the chain

Of the 176 pull requests open to upstream main on 2026-12-04, 137 change files that the chain
changes, and 48 conflict with the chain itself: their changes conflict on the chain at `64d6d9c81`
and not on the fork base. These change what the packs and the profile change:

| Upstream pull request | Change | Packs and roadmap PRs | Effect on the plan |
| --- | --- | --- | --- |
| microsoft/openvmm#4531 (draft) | KVM guest clocks and LAPIC timers frozen across VM pauses | PR10's 024 and 027, PR28 | KVM time continuity that PR28 rewrites; PR28's KVM half should build on it |
| microsoft/openvmm#4290 | The KVM guest TSC aligned with the partition reference clock | PR28 | Conflicts in `virt_kvm` |
| microsoft/openvmm#5112, microsoft/openvmm#5113 | The RTC's update-in-progress timing and deferred RTC reads; changes requested | S17 | Conflicts in `cmos_rtc` |
| microsoft/openvmm#5357 | Copy-on-write snapshot memory for ttrpc `RestoreVM` | S15's 034, PR25's 414 | The mapping that 034 uses for a restore; S15 can build on it |
| microsoft/openvmm#5244, microsoft/openvmm#4676 | An explicit restore kind, same VM or clone, and eager-copy restore | S15, PR17, PR20 | Every microVM restore is a clone; conflicts in the restore paths and their guide |
| microsoft/openvmm#4664 | A new VM generation ID on restore, through VMGenID | PR17, PR20 | A microVM has no ACPI; its restore hands the guest entropy and a generation ID in the time ABI's restore packet |
| microsoft/openvmm#4713, microsoft/openvmm#4729 (drafts) | virtio-net queues across pause and restore, and vhost-user ring enable | S14, S19 | [The device restore contract](device-restore-contract.md) reuses their designs; conflicts in `virtio`'s device |
| microsoft/openvmm#5382, microsoft/openvmm#5150 | virtio configuration-change notifications | S06, S12-S14, S19 | Conflicts in the virtio transports and devices |
| microsoft/openvmm#4717 | virtio PCI MSI-X mapping and live queue routing | S19's 307 | Conflicts in the virtio transports |
| microsoft/openvmm#4982 | Userspace virtio-vsock save and restore | S06, S19 | Conflicts in `virtio`'s device and tests, and in `pci_core`'s MSI-X |
| microsoft/openvmm#4855 | Interrupt lines synchronized with the VM lifecycle | S19, PR32 | Overlaps the device restore contract, without a textual conflict |
| microsoft/openvmm#5332 | CPU hotplug on KVM and MSHV | PR20, PR30 | Conflicts in `partition_unit`'s VP set and the management RPC |
| microsoft/openvmm#4659 | A gate for the ttrpc `VmService`'s mutating calls | PR17, PR25 | Conflicts in the ttrpc service and its guide |
| microsoft/openvmm#5401, microsoft/openvmm#4961, microsoft/openvmm#4504 | virtio-fs workers per queue, and inode handles | S08, S21-S23, PR22, PR27, PR31 | Conflicts in `virtiofs` and `lxutil` |
| microsoft/openvmm#3744 | KVM nested virtualization state saved and restored | PR30 | Conflicts in `virt_kvm` |
| microsoft/openvmm#5268 | MSHV's policy for unimplemented MSRs | PR28, PR30 | Conflicts in `virt_mshv` |
| microsoft/openvmm#5402 (draft) | Independently backed boot RAM | S15, PR20 | Conflicts in the management RPC |
| microsoft/openvmm#4024, microsoft/openvmm#4378 | consomme's state ownership and control path | S07, PR21 | Conflicts in `consomme` |
| microsoft/openvmm#4934, microsoft/openvmm#4936 | `net_tap` frame parsing and VLAN tags | S07's 043 | Conflicts in `net_tap`'s transmit path |

microsoft/openvmm#4267, which another author has open upstream, notifies a guest when a packed
virtqueue completion passes its armed position. microsoft/openvmm#5403 cherry-picked it unchanged
into `feature/microvm/dev` on 2026-12-04, as position 426, to fix microsoft/nvx#2504, so the rebase
after microsoft/openvmm#4267 merges drops that position.
