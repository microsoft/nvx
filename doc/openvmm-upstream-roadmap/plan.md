# Submission plan

[OpenVMM upstream roadmap](README.md)

The [roadmap PRs](prs/README.md) group the chain's commits by topic and map each commit to a PR.
This plan groups those commits for upstream submission by criticality and dependency. A label such
as `PR13:037-038` means those positions of PR13; a group can combine positions from more than one
roadmap PR. Positions below are from the current v12.0 mapping unless a release is named.
Historical positions are identified with their release because reorganizations can reuse a PR
number and position for a different change. What serves only NVX's tooling stays in the fork; see
[Fork-only commits](#fork-only-commits).

The plan was checked on 2026-12-04 on the v9.1 chain, against its fork base `adf166954` and
upstream main `1d97ebff6`. Each later reorganization translated its proposed commit groups; their
replays and type-checks remain those of v9.1 until a later check is stated. The v10.0
reorganization folded the old snapshot-publication work into PR11:024-025 and removed changes
upstream had landed or superseded from PR13:037-038, PR13:040, and PR31:195-200, 214, and 243.
Upstream then landed the **v10.0 PR09:012 input gate**, **v10.0 PR11:029**
(manifest bounds), **v10.0 PR10:016-017** (periodic timers), and part of current
PR30:158 (XSAVE capability validation); the v10.1 rebase dropped or re-expressed those changes.
See [Landed upstream past the fork base](#landed-upstream-past-the-fork-base).

The v11.0 reorganization folded its time-ABI fixups, including the removal of guest-time advance
across downtime, into PR28:115-116. It also withdrew the **v10.1 PR10:014** guest-time change;
only its `anyhow` dependency remained, moved into PR13:142. The v12.0 reorganization translated
the current positions: v11.0 positions 001 and 002 retained their numbers, 004 became 003,
006-042 became 004-040, and 044-247 became 041-244. Thus the main submission tables use current
v12.0 positions, while the landed-upstream table names v10.0 positions and the check history
names v9.1 positions. The v12.0 reorganization dropped v11.0 positions 003, 005, and 043, as if
they had never been in the chain, with later changes adapted accordingly. Position 005 was the
bounded flush of file-backed mappings, withdrawn on 2026-12-18 because capture and restore work
without it; see [Withdrawn from the upstream plan](#withdrawn-from-the-upstream-plan). It also
folded PR28's v11.0 positions 248-249 into current position 116.

Current position 242 backports upstream microsoft/openvmm#4267 and is not in a submission group.
Position 243 builds on PR31's session tests and is grouped with PR31:195-200, 214, and 243.
Position 244 applies to upstream main alone and is not placed yet. Positions 245-249, past the
mapped tip, form an optional T3 group. Positions 245-247 apply together to upstream main and
type-check there; position 248 depends on them but conflicts with upstream main and needs
adaptation and merged-tree checks before submission. Position 249 fixes the macOS clippy
qualification introduced by 248 and belongs with that placement change.
Position 011, the v10.1 fixup of OpenHCL's VPCI relay, extends PR09:010's failed-start handling
and can follow it upstream.
Position 008 changes only upstream KVM code but conflicts beside PR30, so it needs rebasing on
upstream main before submission.

## Criticality

| Tier | Meaning |
| --- | --- |
| T1 | Upstream needs it for a working, reliable microVM: without it, the microVM cannot capture or restore correctly, or a guest can exhaust host memory |
| T2 | It fixes a failure that a guest, the host, or a backend can trigger, or keeps a supported host working, but the microVM captures and restores without it |
| T3 | Diagnostics, performance, or test infrastructure that upstream may take, but that no contract of NVX needs |
| W | Withdrawn: the microVM does not need it, so it goes upstream only if upstream asks for it |

A commit, or the part of one, that serves only NVX's own tooling, such as its snapshot profiling,
its benchmarks, and their counters, is fork-only and in no tier: no submission group carries it, and
commits that go up drop what they add for it, as [Fork-only commits](#fork-only-commits) says.

The classes of the [legend](README.md#legend) still apply: a P commit needs an accepted microVM
profile upstream, and N and F commits stay in the fork.

## How the PR groups were checked

These checks ran on the v9.1 chain, and the positions of this section count in it; [Where the v9.1
commits went](releases/v10.0.md#where-the-v91-commits-went) and the entries of the [PR
pages](prs/README.md) translate them.

Each PR group was replayed with `git merge-tree`, a commit at a time, after the groups that it needs:
onto the fork base, which shows whether it needs any other commit of the chain, and onto upstream
main, where an open upstream pull request stands in for the chain commits that it carries, which
shows whether it applies today. A conflict in which the group only adds lines beside lines that the
target lacks, such as a `mod` declaration beside another commit's, was resolved by keeping the
group's lines; any other conflict fails the replay. Each group that replayed was then type-checked on
its replayed tree with `cargo check --all-targets` of the packages that it changes and of the
workspace packages that depend on them directly, with Rust 1.97.1, for x86_64-pc-windows-msvc on
Windows and for x86_64-unknown-linux-gnu under WSL 2. Crates such as `virt_kvm` compile to nothing
on Windows, so only the Linux check covers them. A group that waits on an open upstream pull request
was type-checked on Windows, on the fork base, with the chain's commits in place of the pull request.

On 2026-12-04, after the plan left NVX's snapshot profiling in the fork, the PR groups that it changed
were checked again on upstream main `c2cb3051a`, with microsoft/openvmm#4872 and
microsoft/openvmm#5404 standing in for PR09:010 and the v10.0 PR09:012 input gate.
PR11:024-025, alone and with PR11:026, replay without the spans
that 030 and 031 add, type-check on Windows and Linux, and pass the unit tests of
`openvmm_helpers`. PR33:130, 132, 165, 218, 223, 231, 238, and 240 replays without 405, and `trycopy`, the only crate that 405 changes, then
type-checks on both. Replays of PR12:028-031 with PR33:237 (without 032), PR09:013 (without 205),
and PR09:140 found the conflicts described in their rows.

Replays find false dependencies, which the plan ignores. Positions 013 and 014 meet the `mod` lines
of 011 and 013 in `state_unit`, 008 meets those of 007 in `virt_mshv`, 007 a line of 002's guide
section, 207 lines of PR21's 100, 251 a test of PR28's 134, 403 the lines of 049, and 034 a
profiling span beside the partition finalization of 008, but none needs the commit beside it. They
also find two real dependencies, which the plan keeps: 033 opens snapshot artifacts through the
`OpenedSnapshotDirectory` that 031 adds, so the PR12:028-031 and PR33:237 group takes that type into 033 unless PR11:026 goes up first,
and the slow-unit test that 205 adds stops its units through `StateUnits::stop`, which 236 makes
fallible, so 205 unwraps that result when it follows PR09:013, as 236 does. Type-checking finds
dependencies that replays miss, which the plan keeps too:

- 038 makes the virtio transports implement the input gate of 014, and 041 and 046 implement it for
  their devices, so PR13:033, PR02:003 with PR13:034-036, and PR13:039, PR13:141 depend on the synchronous input-gate API that microsoft/openvmm#5404 landed (v10.0 PR09:012).
- The RTC and PIT persistence of 018-020 implements the time advance of 015 and uses the periodic
  timer deadline of 017, so the v9.1 replay of PR10:014-015 needed the v10.1 PR10:014 time-advance
  change and the v10.0 PR10:017 periodic-timer change. The former was withdrawn in v11.0 and the
  latter landed upstream.
- The FUSE tests of 321-328, 356, 365, 366, and 368 use `test_with_tracing`, which 318 makes a
  dev-dependency of `fuse` on every host, so PR31:195-200, 214, and 243 depends on PR06:009 with PR31:192, which carries 318.
- 036's test uses `test_with_tracing`, which only PR10's 026 makes a dev-dependency of `virt_whp`;
  PR12:028-031 with PR33:237 adds that dependency itself.
- On Linux, 033 calls 031's `nix_error`, as the `OpenedSnapshotDirectory` that it takes from 031
  does, and its test `source_ram_removal_after_open_keeps_the_memory_generation` publishes through
  031's `initialize_snapshot_memory_backing_file` and `write_snapshot_from_owned_memory_file`: it
  checks that a `memory.bin` that 031 links to the source RAM keeps its generation once the source's
  name is removed, so it needs both 031 and 033. When PR12:028-031 with PR33:237 goes up before PR11:026, 033 takes `nix_error`
  with `OpenedSnapshotDirectory`, less the two methods that only 031's publication calls, and the
  test goes up with PR11:026. So changed, at position 030 without 031's publication, 033 type-checks for
  `openvmm_helpers`, whose unit tests pass, on Linux and on Windows, the latter with the
  `X64_CR4_TSD` adaptation that [the v9.1 rebase](releases/v9.1.md) describes made in place.
- 045 and 046 add fields to `ConsommeHandle` and `VirtioNetHandle` that upstream's `virtio_bounce`
  test does not set, which the chain sets only in PR29's 407, a fixup of the v9.1 rebase. Those
  lines of 407 move into 045 and 046.
- 403 keeps a removed VPCI bus open across the revocation of its channel, which only 402's
  revocation without a borrow of the bus allows, so PR33:239 waits for PR33:130, 132, 165, 218, 223, 231, 238, and 240; with them, 403 compiles
  without PR09:010 and 049.
- 262 builds its XSAVE masks from `x86defs` constants that upstream replaced with `XsaveFeatures`
  in microsoft/openvmm#5342; PR30's 413, a fixup of the v9.1 rebase, adapts it, and folds into it
  at the next reorganization, as it says.
- microsoft/openvmm#5404 makes `ChangeDeviceState::quiesce_input` and `resume_input` synchronous
  calls that return an `InputGateWait` for the caller to await, where 014 made them async, so every
  chain implementation of them, from 038 on, follows that form.

## Upstream submission groups

### Wave 0: open upstream pull requests

| Roadmap PR positions | Tier | Positions | Upstream pull request | Status on 2026-12-11 |
| --- | --- | --- | --- | --- |
| PR09:010 | T1 | 010 (PR09) | microsoft/openvmm#4872, 9 commits on `12dda04b2` | Open since its author reopened it on 2026-12-04, without an approving review. Carries 010's rollback of a partial start with review changes, and makes `VmRpc::Resume` failable, as v9.1 012 did; 010 carries its change at `705be3d3f`. On 2026-12-04 its checks passed on every target but AMD SNP, whose VMM-test job failed on upstream main too. On 2026-11-05, before it was closed, a maintainer commented that it looked good apart from a needed rebase. Since microsoft/openvmm#5404 merged on 2026-12-09, it conflicts with upstream main. |

microsoft/openvmm#4872 conflicts with microsoft/openvmm#5404, which landed the v10.0 PR09:012 input gate, only where each
declares its module of `state_unit`, `start` and `quiesce`, so its rebase onto upstream main keeps
both declarations and unwraps the four unit starts of microsoft/openvmm#5404's tests, which it makes
must-use, as 010 does since the v10.1 rebase moved those changes into it from v10.0 PR09:012.

### Landed upstream past the fork base

Upstream main has landed nothing past the fork base, `1f64ee1b6`, and past the v10.1 fork base,
`00acc9bee`, it landed no commit of the chain. Past the v10.0 fork base, it landed v10.0 PR09
position 012 (the input gate), PR11 position 029 (manifest bounds), and PR10 positions 016-017
(periodic timers), so those historical commits no longer go up; the v10.1 rebase dropped them.
See [Landed upstream](upstream.md#landed-upstream).

| Historical PR positions | Tier | v10.0 positions | Upstream pull request | Upstream commit | What it lands |
| --- | --- | --- | --- | --- | --- |
| v10.0 PR09:012 (input gate) | T1 | 012 (PR09) | microsoft/openvmm#5404, merged on 2026-12-09 | `36212c86b` | 012's input gate, with the patch ID of `3c778473f`, whose change 012 carried with both of `state_unit`'s module declarations and the four unit starts that its tests unwrapped for microsoft/openvmm#4872, which moved into 011 |
| v10.0 PR11:029 (part) | T1 | 029 (PR11) | microsoft/openvmm#5435 and microsoft/openvmm#5438, merged on 2026-12-09 and 2026-12-10 | `c1a6edc0f`, `db4271267` | 029's bounds of `manifest.bin` and `state.bin`, its format identifiers, and its recorded length of `state.bin`, in its field numbers, but at manifest version 1, where 029 raised the version to 3 and kept reading version 2 manifests |
| v10.0 PR10:016-017 (part) | T1 | 016-017 (PR10) | microsoft/openvmm#5477, merged on 2026-12-10 | `edb97d58b` | 016's and 017's periodic timers, with the patch ID of the two together |

The current PR13:033, PR09:013, and PR09:140 changes no longer need the historical v10.0 PR09
input-gate commit as a separate base: microsoft/openvmm#5404 supplies that API upstream. The
v10.0 PR10:016-017 periodic timers landed upstream, so PR10:014-015 no longer needs that
historical prerequisite; the v9.1 replay had also depended on the now-withdrawn v10.1 PR10:014
guest-time change. PR11:024-025 and PR33:119 retain their other commits, and the replays and
type-checks of their rows included the landed v10.0 positions. microsoft/openvmm#5479, merged on
2026-12-10 as the v10.1 fork base, lands PR30:158's refusal of a restored XSAVE area whose
components lie outside the partition's capabilities. PR30:158 still contributes checks of the
area's lengths and layout.

### Wave 1: critical PR groups

| Roadmap PR positions | Tier | Positions | Topic | Base | Replay on v9.1: fork base, main | Type-check on v9.1 | Before it goes up |
| --- | --- | --- | --- | --- | --- | --- | --- |
| PR11:024-025 | T1 | 024, 025 (PR11) | Durable staged publication, with long paths and refusal to publish over an empty directory | main | applies, applies | Windows and Linux passed, and so did the unit tests of `openvmm_helpers` | 024 is microsoft/openvmm#5417, whose change at `ca0dc03d5` carries v9.1 030's publication, v9.1 204's long paths, and a `memory_length_must_match_the_manifest` test that shortens `memory.bin` after publication; on 2026-12-09 the pull request was rebased onto microsoft/openvmm#5435, and gained a commit that moves the snapshot's file-system operations into `pal`, as review asked, and it now conflicts with microsoft/openvmm#5438; leave 025's profiling spans in the fork |
| PR13:032 | T1 | 032 (PR13) | Device-private virtio state, restored while the device is stopped, and the queue progress that a failed start keeps | main | applies, applies | Windows and Linux passed | Nothing |
| PR13:037-038 | T1 | 037-038 (PR13) | TAP queue quiesce on microsoft/openvmm#5436's contract, and the static IPv4 identity | main | applies, applies | Failed in `vmm_tests` | Nothing: the v10.0 reorganization moved v9.1 407's `virtio_bounce` lines into 038, and microsoft/openvmm#5436 landed the contract and Consomme's quiesce; microsoft/openvmm#5439, opened on 2026-12-07, proposes 037's retention of the transmits that TAP cannot take yet, and microsoft/openvmm#5440, stacked on it, 037's queue quiesce, with its own copy of microsoft/openvmm#5436, so that it conflicts with upstream main |
| PR13:040 | T1 | 040 (PR13) | Virtio-fs inode aliases | main | applies, applies | Windows and Linux passed | Nothing: microsoft/openvmm#5441 landed the FUSE session state; microsoft/openvmm#5442, opened on 2026-12-07, proposes another implementation of 040, with tests |
| PR30:146, 154, 158, and 160 | T1 | 146, 154, 158, 160 (PR30) | KVM interrupts held outside `KVM_RUN`, XSAVE bounds, and a backend's refusal to save what it cannot hold | main | applies, applies | Linux failed at v9.1 262, now 158 | Nothing: the v10.0 reorganization folded into 158 the `XsaveFeatures` masks of the fixup at v9.1 413. The draft microsoft/openvmm#5478, opened on 2026-12-10, proposes 154, and microsoft/openvmm#5479, merged that day as the v10.1 fork base, landed 158's refusal of a restored XSAVE area whose components lie outside the partition's capabilities, without 158's checks of the area's lengths and layout, which go up on it |
| PR06:009 and PR31:192 | T1 | 009 (PR06), 192 (PR31) | Bounded virtio-fs guest payloads and rate-limited diagnostics, and FUSE request data checked against what the request carries before it is allocated | main | applies, applies | Windows and Linux passed | Nothing |
| PR13:033 | T1 | 033 (PR13) | Input gate through the virtio transports | PR13:032 | applies, applies | Fork base passed on Windows; the historical v9.1 replay failed with the earlier input-gate implementation | The v10.0 reorganization adapted 033 to the `InputGateWait` API, which microsoft/openvmm#5404 later landed |
| PR02:003 and PR13:034-036 | T1 | 003 (PR02), 034-036 (PR13) | Console attachments, write failures, and buffered console I/O across a restore | PR13:033 | applies, applies | Fork base passed on Windows | The v10.0 reorganization adapted 036 to the `InputGateWait` API, which microsoft/openvmm#5404 later landed |
| PR13:039, 141 | T1 | 039, 141 (PR13) | Drained virtio-net queues across a restore | PR13:037-038, PR13:034-036 with PR02:003 | applies, applies | Failed in `vmm_tests` | Agree it with microsoft/openvmm#4713; the v10.0 reorganization moved v9.1 407's `virtio_bounce` lines into 039, adapted it to the input-gate API, and re-expressed it on microsoft/openvmm#5436's `QuiescedQueue` |
| PR12:028-031 with PR33:237 | T1 | 028-031 (PR12), 237 (PR33) | Private copy-on-write restore, restore readiness, and WHP's lazy RAM registration | PR09:010, PR09:012, PR11:024-025 | failed at 028, which needs 026's `OpenedSnapshotDirectory` | Not rechecked as a combined group; 028, changed as the next column says, type-checked for `openvmm_helpers` at v9.1 030 on Windows and Linux, where its unit tests passed; with 027, the fork base failed in `virt_whp`'s test | Unless PR11:026 goes up first, take into 028 026's `OpenedSnapshotDirectory`, without its two publication methods, and its `nix_error`, and leave 028's test `source_ram_removal_after_open_keeps_the_memory_generation`, which publishes through 026, to PR11:026; keep 028's other restore tests, which replace the tests changed by PR11:024-025; leave the profiling spans of 029 and 030, and 030's use of 027's counters, in the fork; add 031's dev-dependency; build on microsoft/openvmm#5357, which upstream main has since the v11.0 fork base, as 029 does since the v11.0 reorganization, and on microsoft/openvmm#5244's explicit restore kind, which upstream main has since the v12.0 fork base, as 028 and 029 do since the v12.0 reorganization. The v10.0 reorganization adapted 030 to PR09:010's VM worker, which tears the VM down after a failed load, and to its REPL's handling of a resume |
| PR10:014-015 | T1 | 014-015 (PR10) | RTC and PIT state across a restore | main | applies, recheck after v11.0 withdrawal of the time-advance prerequisite | Fork base passed on Windows | The v9.1 replay waited for v10.1 PR10:014, which the v11.0 reorganization withdrew; it also retained the RTC state from v10.1 PR10:015. Agree it with microsoft/openvmm#5112 and microsoft/openvmm#5113 |
| PR09:013 | T1 | 013 (PR09) | Failed stops, and the other state changes that meet a lost unit | PR09:010 | failed at v9.1 236 | Not checked | The v10.0 reorganization re-expressed 013 on PR09:010 and the then-required v10.0 PR09:012 input gate. It folded 013's changes into related commits, so it no longer needs the withdrawn v10.1 PR10:014 time-advance change |
| PR13:142, 187 | T1 | 142, 187 (PR13) | Device start confirmation and its restore cases | PR13:033, PR13:039, PR13:141 | failed at v9.1 209, with a dependency later withdrawn | Not checked | Replay without v10.1 PR10:014, which the v11.0 reorganization withdrew. As [PR13](prs/pr13.md) records, 142's changes to PR16:136 move into that commit. The v10.0 reorganization moved v9.1 209's changes into 072 and 106, and reconciled 187 with microsoft/openvmm#4725 |

### Wave 2: fixes

| Roadmap PR positions | Tier | Positions | Topic | Base | Replay on v9.1: fork base, main | Type-check on v9.1 | Before it goes up |
| --- | --- | --- | --- | --- | --- | --- | --- |
| PR09:012 | T2 | 012 (PR09) | Reject a saved-state unit inventory that differs from the current machine; upstream restore otherwise silently leaves added units uninitialized | main | applies, applies | Windows and Linux passed | Nothing; upstream has the same mismatch behavior, described in [Upstream state-unit inventory mismatch](upstream.md#upstream-state-unit-inventory-mismatch) |
| PR33:119 | T2 | 119 (PR33) | VM times past the host clock | main | applies, applies | Windows and Linux passed | Restate microsoft/openvmm#5483's motivation without NVX's advance of guest time across a downtime, which its description still names, but which the v11.0 reorganization removed; 234 is withdrawn. microsoft/openvmm#5483, opened on 2026-12-10, proposes 119's mapping of VM times beyond the host clock, with its tests in a module of their own and, since 2026-12-16, a maintainer's commit that makes the conversion's limits explicit, and, since 2026-12-18, a commit, which 119 lacks, that wakes a waiter at once when its new timeout has already expired; it omits the reset of the resumed instant and the part in the time advance across downtime that the v11.0 reorganization removed from 119 |
| PR05:006 | T2 | 006 (PR05) | Race-free MSHV `RUN_VP` cancellation | main | applies, applies | Linux passed | Leave out its conversion of the LINT0 kick in `extint.rs` while microsoft/openvmm#5446 is not upstream |
| PR31:191, 193, 204, 206, 208, 226, and 228-229 | T2 | 191, 193, 204, 206, 208, 226, 228-229 (PR31) | Request checks in FUSE and virtio-fs, `FUSE_FSYNCDIR` on an aggregate's synthetic root, and Windows `lxutil` fixes | main | failed at v9.1 342, now 206, in a line of PR22 | Windows and Linux passed, with 206 adapted | 206's check goes into upstream's `fsync_dir`, whose `get_file` takes no node until PR22's 202 passes it the request's, as [PR31](prs/pr31.md) says |
| PR31:194 | T2 | 194 (PR31) | SETATTR times with out-of-range nanoseconds | main | failed at 194 | Not checked | Rebase it without the confinement check that PR27's 113 adds beside its line |
| PR31:195-200, 214, and 243 | T2 | 195-200, 214, 243 (PR31) | FUSE reply lengths and error codes, and the handles of opens whose reply cannot be sent | PR06:009 and PR31:192 | failed at v9.1 427, now 243, in lines of v9.1 367 | Windows and Linux passed, with v9.1 427 split | Nothing: microsoft/openvmm#5441 superseded the `FUSE_INIT` changes of v9.1 328, 356, and 366-368, and with v9.1 367 gone, 243 changes no line of another chain commit |
| PR32:148-152, 189-190, 210-212, and 215 | T2 | 148-152, 189-190, 210-212, 215 (PR32) | PIT, RTC, and IOAPIC fixes, and device wiring and range checks | main | applies, applies | Windows and Linux passed | Nothing |
| PR33:130, 132, 165, 218, 223, 231, 238, and 240 | T2 | 130, 132, 165, 218, 223, 231, 238, 240 (PR33) | Disk, network, topology, io-uring, VPCI, and fault-handler fixes | main | applies, applies | Windows and Linux passed | Nothing |
| PR33:232-233 | T2 | 232-233 (PR33) | A unit's references and dependency cycles, checked when it is added | PR32:148-152, 189-190, 210-212, and 215 | applies, applies | Failed in 233's test on Windows | 233's test drops `.unwrap()` from `start`, `start_stopped_units`, and `stop`, as [PR33](prs/pr33.md) says; the v10.0 reorganization made it take its spawn error without the `Debug` of `SpawnedUnit`, which microsoft/openvmm#5365 removed |
| PR33:135 | T2 | 135 (PR33) | The ranges of guest memory that a device may access | main | applies, failed at 135 | Not checked | Nothing: the v10.0 reorganization rebased 135 onto microsoft/openvmm#5365's and microsoft/openvmm#5381's `guestmem` |
| PR33:239 | T2 | 239 (PR33) | A removed VPCI bus kept open while its channel is revoked | PR33:130, 132, 165, 218, 223, 231, 238, and 240 | applies, applies | Windows passed | Nothing |
| PR16:188 (PCI change) | T2 | 188 (PR16), its PCI change | The PCI transport's INTx line held from a restore until the device starts | main | its PCI change applies, applies | Windows and Linux passed | Split the PCI change from 188's virtio-mmio change, which follows PR16's 052 with the microVM profile, and test it outside 187's module, as [PR16](prs/pr16.md) says |

PR33:119 was in wave 1, as T1, until 2026-12-18, when the plan moved it here, as T2. 119 fixes a panic
and a spin of the VM time keeper, which microsoft/nvx#1038 and microsoft/nvx#1069 reported, on a
timeout past the latest time that the host clock can represent, or nearly half of VM time's range
ahead. A restored deadline can set such a timeout, and so can a guest, through the synthetic timers
that OpenVMM emulates in other configurations, but no timeout of the microVM lies that far, so it
captures and restores without 119: since the v11.0 reorganization removed the advance of guest time
across a downtime, a restore resumes VM time where its capture stopped it; the RTC and the PIT, the
microVM's only devices that arm timeouts in VM time, arm them at most a day ahead, and their
restores refuse a saved state that would arm one later; and the time ABI's Hyper-V profile
raises #GP on the synthetic timers' MSRs. The periodic timers in v10.0 PR10:016-017 that upstream
landed remain a T1 prerequisite in [Landed upstream past the fork
base](#landed-upstream-past-the-fork-base).

PR09:012 was in wave 1, as T1, until 2026-12-18, when the plan moved it here, as T2. 012 closes a gap of
upstream's restore, which [Upstream state-unit inventory
mismatch](upstream.md#upstream-state-unit-inventory-mismatch) describes: `state_unit::restore`
rejects a saved unit that the machine lacks, but leaves a unit that the snapshot lacks in its initial
state, without an error. A microVM captures and restores without 012, since NVX checks the device
list of the snapshot's contract and the runtime's identity, the SHA-256 of the OpenVMM executable,
before it restores, so a microVM restores only into the machine that it was captured from.
PR12:028-031 with PR33:237 still builds on this inventory, so PR09:012 precedes it.

The earlier snapshot-publication work no longer has separate commits: the v10.0 reorganization
folded v9.1 204's long paths in `pal` and most of v9.1 229's refusal to publish over an empty
directory into PR11:024-025, which microsoft/openvmm#5417 proposes, and folded the rest into
positions 059, 075, and 123, which stay with the microVM profile.

### Optional PR groups

| Roadmap PR positions | Tier | Positions | Topic | Base | Replay on v9.1: fork base, main | Type-check |
| --- | --- | --- | --- | --- | --- | --- |
| PR03:004 | T3 | 004 (PR03) | Linux descriptor-table pre-expansion, which shortens a restore | main | applies, applies | Linux passed |
| PR05:007 | T3 | 007 (PR05) | MSHV BSP created after guest RAM, about 10 ms less per launch and restore | PR05:006 | applies, applies | Linux passed |
| PR11:026 | T3 | 026 (PR11) | OpenVMM-owned guest RAM published as the exact file, which spares a capture the copy of guest RAM | PR11:024-025 | applies, applies, without its spans | Windows and Linux passed, and so did the unit tests of `openvmm_helpers` |
| PR09:140 | T3 | 140 (PR09) | A log of the units that a state change still waits for | PR09:010 | failed at 140 | Not checked |
| PR33:241 | T3 | 241 (PR33) | Where a fault outside `trycopy`'s recovery regions happened, written to stderr before the process ends | PR33:130, 132, 165, 218, 223, 231, 238, and 240 | applies, applies | Windows and Linux passed |
| Post-tip (microsoft/openvmm#5655) | T3 | 245-247 | Windows `FileDisk` I/O inline on a virtio-blk queue's thread | main | not replayed on v9.1; applies to upstream main at `1f64ee1b6` | Windows and Linux passed on merged main tree `a104600ee` |
| Post-tip (microsoft/openvmm#5659) | T3 | 248-249 | Windows soft ideal-processor hints for target-VP device workers and the macOS clippy correction | 245-247 | not replayed on v9.1; the placement change conflicts on upstream main in `dispatch.rs` and `vm_task.rs` | Windows and Linux checks passed on the fork; macOS clippy is left to CI; merged-main checks need adaptation |

Upstream declined 007 in microsoft/openvmm#4607, but PR28's MSHV time ABI registers its CPUID on the
BSP that 007 creates, so the fork keeps it until PR28 needs it no more. PR11:026 leaves 026's profiling
spans in the fork. If PR12:028-031 with PR33:237 goes up first, its 028 takes 026's `OpenedSnapshotDirectory` and
`nix_error`, and PR11:026 adds 028's test `source_ram_removal_after_open_keeps_the_memory_generation`,
which needs both. PR09:140's changes to the lines of PR17's 059 and PR25's 107 move into those commits,
as [PR09](prs/pr09.md) says; the v10.0 reorganization rebased it onto PR09:010 and the v10.0 PR09
position 012 input gate. PR33:241 needs the PR33 host-fix group
only for 240, which passes the faults that it reports to the previous handler.
Positions 245-249 are optional performance work, not a microVM prerequisite. Position 248 builds on
245-247 and proposes a Windows scheduling hint without hard affinity. Position 249 fixes a macOS
clippy qualification in that change without altering its behavior. Unlike 245-247, the placement
change conflicts with upstream `main` and is not ready to go upstream without adaptation and
merged-tree checks.

### Withdrawn from the upstream plan

| Positions | Roadmap PR | Why | At the next reorganization |
| --- | --- | --- | --- |
| 001 | PR01 | Upstream declined it in microsoft/openvmm#4451; it avoids a delay-load fault on some Windows builds | Keep it in the fork while NVX's Windows builds need it |
| 002 | PR01 | Local VMM-test temporary directories; microsoft/openvmm#4618 was closed without a maintainer's review | Keep it in the fork |
| 005 | PR05 | PIC ExtINT on MSHV; the microVM's MP table routes every interrupt through the IOAPIC. 005 carries the change of microsoft/openvmm#5446, which proposes it for upstream main | Keep it in the fork or drop it, with 006's conversion of its LINT0 kick |
| 234 | PR33 | microsoft/openvmm#5385 fixed the panic that v9.1 398 fixed, in the same way, so 234 carries only the tests of microsoft/openvmm#5445 | Keep it in the fork while microsoft/openvmm#5445 is open, and drop it once that merges |
| v10.1 PR10:014 | Historical | Guest-time advance across stopped downtime. PR28's time ABI keeps reference time, so downtime no longer advances guest time. v10.1 PR10:290 removed the behavior; only its `anyhow` dependency of `chipset_device_resources` remained. | None: the v11.0 reorganization folded v10.1 PR10:290-291 into the commits they change, moved that dependency into PR13:142, and withdrew the time-advance change |

The v12.0 reorganization did what the rows of v11.0 positions 003, 005, and 043 asked, so the table
no longer lists them: it dropped the three, as if the chain never had them,
with what later commits added for them; see [Where the v11.0 commits
went](releases/v12.0.md#where-the-v110-commits-went). It kept 001, 002, and 005 in the fork, as
their rows ask, and 234, since microsoft/openvmm#5445 is still open.

### Fork-only commits

These commits, and parts of commits, only measure OpenVMM for NVX: the opt-in profiler that writes
`OPENVMM_SNAPSHOT_PROFILE_V1` records to stderr when `OPENVMM_STARTUP_PROFILE` is set, which NVX's
[benchmarks](../benchmarks.md#snapshot-lifecycle-profile) and its `snapshot-rollback` microVM
scenario read, the fault counters that feed it, and the benchmark that the `phase2` suite of NVX's
[`benchmark`](../usage.md#benchmark) command runs. A working, reliable microVM needs none of them,
so no upstream submission group carries them, and the commits that go up drop what they add for them.

| Positions | Roadmap PR | What stays in the fork | For the commits that go up |
| --- | --- | --- | --- |
| 023 | PR11 | The profiler | 025, 026, 029, and 030 go up without their spans, and so do the commits of the microVM profile |
| 027 | PR12 | Counters of guest-memory faults and of the bytes that resolving them populates, which only the restore profile reads; microsoft/openvmm#5328 landed the copy-on-write mapping that the commit carried | 030 goes up without them; upstream counts the guest faults of each mapping for `inspect` |
| 108 | PR26 | `phase2_snapshot_bench`, a benchmark of publication and private restore | Nothing: since the v10.1 rebase, which took upstream's manifest format, left out of it the manifest's `state_sha256` and `memory_sha256`, whose lines PR28 removed, no other commit changes it |

### The microVM profile

The other commits stay in the stack of roadmap PRs: PR15-PR18, PR20, PR22, PR25, PR27, PR28, and
PR29 (P), PR19, PR21, PR23, and PR24 (N), PR30's other 42 commits, which need PR28's time ABI,
PR31's 201, 203, 205, 207, 209, 213, and 227, and PR32's 153. They are the microVM itself, so they
are T1 for NVX, but they cannot go up on upstream main alone: each of these PRs conflicts there at
its first commit or soon after, and blame within the chain ties the other commits to the PRs whose
code they change, as the [PR summary](README.md#pr-summary) says. Only PR16's 188 sends a part
ahead: the upstream group PR16:188 carries its PCI change, and its virtio-mmio change stays with
the microVM profile. The profiling spans
that 055, 059, 061, 075, 077, 078, 080, 102, and 116 add or change stay in the fork. PR17's 059
and PR19's 075 publish OpenVMM-owned guest RAM through PR11:026, so they go up after PR11:026, or
publish through the copy in PR11:024-025 instead.

PR10's 016, 017, and 019-022 and PR17's 058, 060, 061, and 063 kept at most 34% of their lines at
the v9.1 pin, and 016 and 058 none, since PR28's 116 rewrites them. A
reorganization that moves PR28's time ABI ahead of PR17 should fold them, with PR10's 018, into PR28
instead of proposing them, as [How positions 127-424 were
assigned](prs/README.md#how-positions-127-424-were-assigned) says.

## Open upstream pull requests that overlap the chain

Of the 161 pull requests open to upstream main on 2026-12-04, 124 change files that the chain
changes, and 48 conflict with the chain itself: their changes conflicted on the v9.1 chain at
`64d6d9c81` and not on its fork base. Since then, microsoft/openvmm#5382 merged on 2026-12-07, and
the v10.0 reorganization resolved its conflicts, and microsoft/openvmm#4024, microsoft/openvmm#4378,
and microsoft/openvmm#5402 were closed. microsoft/openvmm#4717, microsoft/openvmm#5150,
microsoft/openvmm#5357, and microsoft/openvmm#5401 merged before the v11.0 fork base, `2add7be60`,
and the v11.0 reorganization resolved their conflicts; see [Conflicts of the v11.0
rebase](releases/v11.0.md#conflicts-of-the-v110-rebase). microsoft/openvmm#5244 merged before the
v12.0 fork base, `1f64ee1b6`, and the v12.0 reorganization resolved its conflicts and adapted the
commits that it breaks without one; see [Conflicts of the v12.0
rebase](releases/v12.0.md#conflicts-of-the-v120-rebase). These change what the PR groups and the profile
change:

| Upstream pull request | Change | Roadmap PR positions | Effect on the plan |
| --- | --- | --- | --- |
| microsoft/openvmm#4531 (draft) | KVM guest clocks and LAPIC timers frozen across VM pauses | PR10's 019 and 022, PR28 | KVM time continuity that PR28 rewrites; PR28's KVM half should build on it |
| microsoft/openvmm#4290 | The KVM guest TSC aligned with the partition reference clock | PR28 | Conflicts in `virt_kvm` |
| microsoft/openvmm#5112, microsoft/openvmm#5113 | The RTC's update-in-progress timing and deferred RTC reads; changes requested | PR10:014-015 | Conflicts in `cmos_rtc` |
| microsoft/openvmm#4676 | Eager-copy snapshot restore for the ttrpc `RestoreVM` | PR12:028-031 and PR33:237, PR17, PR20 | Conflicts in the restore paths and their guide |
| microsoft/openvmm#4664 | A new VM generation ID on restore, through VMGenID | PR17, PR20 | A microVM has no ACPI; its restore hands the guest entropy and a generation ID in the time ABI's restore packet |
| microsoft/openvmm#4713, microsoft/openvmm#4729 (drafts) | virtio-net queues across pause and restore, and vhost-user ring enable | PR13:039 and 141, PR13:142 and 187 | [The device restore contract](device-restore-contract.md) reuses their designs; conflicts in `virtio`'s device |
| microsoft/openvmm#4982 | Userspace virtio-vsock save and restore | PR13:032, PR13:142 and 187 | Conflicts in `virtio`'s device and tests, and in `pci_core`'s MSI-X |
| microsoft/openvmm#4855 | Interrupt lines synchronized with the VM lifecycle | PR13:142 and 187, PR32 | Overlaps the device restore contract, without a textual conflict |
| microsoft/openvmm#5332 | CPU hotplug on KVM and MSHV | PR20, PR30 | Conflicts in `partition_unit`'s VP set and the management RPC |
| microsoft/openvmm#4659 | A gate for the ttrpc `VmService`'s mutating calls | PR17, PR25 | Conflicts in the ttrpc service and its guide |
| microsoft/openvmm#4961, microsoft/openvmm#4504 | virtio-fs inode handles | PR13:040; PR31:191, 193, 204, 206, 208, 226, 228-229, 195-200, 214, 243; PR22; PR27 | Conflicts in `virtiofs` and `lxutil` |
| microsoft/openvmm#3744 | KVM nested virtualization state saved and restored | PR30 | Conflicts in `virt_kvm` |
| microsoft/openvmm#5268 | MSHV's policy for unimplemented MSRs | PR28, PR30 | Conflicts in `virt_mshv` |
| microsoft/openvmm#4934, microsoft/openvmm#4936 | `net_tap` frame parsing and VLAN tags | PR13:037 | Conflicts in `net_tap`'s transmit path |

microsoft/openvmm#4267, which another author has open upstream, notifies a guest when a packed
virtqueue completion passes its armed position. microsoft/openvmm#5403 cherry-picked it unchanged
into `feature/microvm/dev` on 2026-12-04, as v9.1 position 426, now position 242, to fix
microsoft/nvx#2504, so the rebase after microsoft/openvmm#4267 merges drops that position.
