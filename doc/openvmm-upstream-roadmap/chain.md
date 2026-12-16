# The microVM chain

[OpenVMM upstream roadmap](README.md)

The microVM chain is the commits of `feature/microvm/dev` on the fork base that the
[Scope](README.md#scope) names. This page draws them by roadmap PR, and lists the commits past the
mapped tip with what each needs.

## Actual branch DAG

The physical branch is one first-parent chain:

```text
00acc9bee
  -> PR01 [001-003] -> PR02 [004-005] -> PR03 [006] -> PR05 [007-009] -> PR06 [010]
  -> PR09 [011-013] -> PR10 [014-023] -> PR11 [024-027] -> PR12 [028-032] -> PR13 [033-041]
  -> PR14 [042] -> PR15 [043-051] -> PR16 [052-054] -> PR17 [055-065] -> PR18 [066-075]
  -> PR19 [076-078] -> PR20 [079-085] -> PR21 [086-091] -> PR22 [092-093] -> PR23 [094-103]
  -> PR24 [104-107] -> PR25 [108-109] -> PR26 [110] -> fork tail [111-113] -> PR27 [114-115]
  -> PR28 [116-132] -> PR29 [133] -> PR30 [134] -> PR33 [135] -> PR18 [136-137] -> PR22 [138]
  -> PR19 [139-140] -> PR21 [141] -> PR22 [142-143] -> PR18 [144] -> PR21 [145] -> PR33 [146]
  -> PR19 [147] -> PR33 [148] -> PR21 [149] -> PR22 [150] -> PR33 [151] -> PR16 [152]
  -> fork tail [153-154] -> PR15 [155] -> PR09 [156] -> PR13 [157-158] -> PR25 [159-160]
  -> PR17 [161] -> PR30 [162-165] -> PR32 [166-171] -> PR30 [172-182] -> PR33 [183]
  -> PR30 [184-204] -> PR13 [205] -> PR16 [206] -> PR32 [207-208] -> PR31 [209-219] -> PR22 [220]
  -> PR31 [221-227] -> PR32 [228-230] -> PR31 [231-232] -> PR32 [233] -> PR30 [234-235]
  -> PR33 [236] -> PR30 [237-240] -> PR33 [241] -> PR30 [242-243] -> PR31 [244-247] -> PR30 [248]
  -> PR33 [249-252] -> PR28 [253] -> PR30 [254] -> PR33 [255-259] -> PR32 [260] -> PR31 [261]
  -> PR33 [262]
  -> 624300d9e (mapped tip)
  -> v10.1 rebase fixups [263-264]
  -> CPU profile outside the time ABI configuration [265-266]
  -> time ABI reference-time mode [267-273]
  -> reference-time capture and restore [274-282]
  -> reference-time guest TSC writes [283-284]
  -> reference-time verification and page invalidation [285-287]
  -> reference time as the only time path [288-289]
  -> removal of the downtime machinery [290-291]
  -> 6e007e59e (NVX pin)
```

For upstream review, the [submission plan](plan.md) repacks the commits by how critical they are to
the microVM. By roadmap PR, PR01-PR03, PR05, PR06, PR14, PR32, and PR33 can be rebased independently
onto current upstream main; most of the commits of PR01-PR03, PR05, and PR06 were in upstream pull
requests until 2026-12-02, when those were closed. Since 2026-12-07, PR01's 003, PR05's 007, PR13's
038 and 041, PR14's 042, and PR33's 252 are in open upstream pull requests, and since 2026-12-10,
PR02's 005, PR30's 172, and PR33's 135; see [Open upstream pull
requests](upstream.md#open-upstream-pull-requests). PR04, PR07, and PR08 have landed, and so have
PR13's network queue quiesce contract and FUSE session state, as microsoft/openvmm#5436 and
microsoft/openvmm#5441, and, after the v10.0 fork base, PR09's v10.0 012, PR10's v10.0 016 and 017,
and PR11's v10.0 029, as microsoft/openvmm#5404, microsoft/openvmm#5477, and microsoft/openvmm#5435
and microsoft/openvmm#5438, which the v10.1 rebase dropped, and part of PR30's 176, as
microsoft/openvmm#5479, the fork base; see [Landed upstream](upstream.md#landed-upstream). PR09-PR13
form the generic dependency chain shown above, whose 011 and 025 carry the changes of the open
microsoft/openvmm#4872 and microsoft/openvmm#5417. PR33 precedes PR09 so that PR09 can adapt
position 251's lifecycle test to its fallible start and stop APIs. PR31's fixes of upstream's FUSE,
virtio-fs, and lxutil code follow PR13, whose FUSE session tests several of them extend. The
recommended product queue then fans those foundations into PR15 and keeps PR15-PR26 ordered. PR21's
generic enforcement commits can be prepared after PR13, and PR23's protocol and broker commits too,
since the peer credentials and user SIDs that they take from PR03 and PR04 have landed upstream.
PR27 can be prepared once PR22 lands; its generic confinement commit can be submitted independently
if preferred. PR28's time ABI and CPU profiles follow the product stack, whose code from PR10 to
PR26 they change, PR29's pinned CPU profile follows PR28, and PR30's VP state fixes follow PR29,
though positions 164, 172, 176, and 178 can go upstream on their own. The fork tail, positions
111-113, 153, and 154, remains outside the upstream queue. The v6.0 reorganization folded the PR20
and PR12 fixups into the commits that they fix, the v7.0 reorganization folded the fixups of PR09,
PR10, PR13, and PR18-PR20, of two later commits, and of the v6.1 rebase, and moved the two periodic
timer commits that PR10's RTC commit builds on into PR10, as v10.0 positions 016 and 017, which
upstream has since landed together as microsoft/openvmm#5477, the v8.0 reorganization folded the
fixups of PR13 and PR18 and of the v7.1 and v7.2 rebases, the v9.0 reorganization folded the fixups
of PR18, PR20, and PR25, of the v8.1 rebase, and of position 392, and the v10.0 reorganization
folded the v9.1 rebase's fixups, the fixups that followed it, and each component's later fixes and
features into the commits that introduced the component, carries the changes of the open upstream
pull requests that replace chain commits, and re-expressed the commits that build on what upstream
landed on upstream's designs; see [The v6.0 reorganization](releases/v6.0.md), [The v7.0
reorganization](releases/v7.0.md), [The v8.0 reorganization](releases/v8.0.md), [The v9.0
reorganization](releases/v9.0.md), and [The v10.0 reorganization](releases/v10.0.md). The v10.1
rebase replayed the chain onto upstream main, dropped what upstream had landed, and added two fixups
at its tip; see [Conflicts of the v10.1 rebase](releases/v10.1.md).

## Commits after the mapped tip

The NVX pin, position 291, is twenty-nine commits past the mapped tip, position 262: the v10.1
rebase's fixups, positions 263 and 264; positions 265 and 266, which carry the CPU profile outside
the time ABI's configuration as the first step of microsoft/nvx#2686; positions 267-273, which add
the time ABI's reference-time mode behind an opt-in as its second; positions 274-282, which capture
and restore microVMs in the mode as its third; positions 283 and 284, which reject guest TSC
writes in the mode on KVM and WHP as its fourth; positions 285-287, which add a test hook that
invalidates the mode's reference TSC page and verify the mode, as its fifth; positions 288 and
289, which make reference time the only microVM time path and remove the raw-TSC mode, as its
sixth; and positions 290 and 291, which remove the machinery that advanced guest time across a
downtime, as its seventh. Position 263 adapts the
chain to
microsoft/openvmm#5455, which adds
`VmRpc::ForceRemovePcieDevice`, so that PR17's 058, whose filter of management RPCs during a microVM
snapshot boundary matches every `VmRpc`, builds again; fold it into 058 at the next reorganization.
Position 264 has OpenHCL's VPCI relay offer a relayed bus's channel only once the bus's unit has
started, since a guest that opened the channel first aborted OpenHCL in OpenVMM CI's Windows VMM
tests of the release; it builds on PR09's 011, whose handling of a failed start it extends, and
stays a commit of its own after 011. The v10.0 mapping assigned every position to a
PR, among them v10.0 positions 264-266, now 260-262, which followed the v9.1 mapped tip as v9.1
positions 426, 427, and 430, to PR32, PR31, and PR33. Their remarks moved to the Remarks of those
PRs' pages, and those of v9.1 positions 425, 428, and 429, which the v10.0 reorganization folded
into the PR21 and PR13 commits that they fix, to the Remarks of PR21's and PR13's pages. A later
pin's commits go in the table below, unassigned to PRs unless they fix a commit that a PR maps, and
this paragraph counts them. [The v10.0 reorganization](releases/v10.0.md) says where each v9.1
position went, among them positions 127-424, which were here until the v9.1 mapping assigned them
to PRs.

| Position | Commit | Topic |
| ---: | --- | --- |
| 263 | `ecbe4a157` | openvmm_core: refuse a forced PCIe removal during a snapshot boundary (new in v10.1: the v10.1 rebase's fixup for microsoft/openvmm#5455); fold into PR17's 058 |
| 264 | `ebcca3a63` | vpci_relay: offer a relayed bus's channel once its unit has started (new in v10.1: the v10.1 rebase's fixup for OpenHCL's VPCI relay, which OpenVMM CI's Windows VMM tests found); keep apart after PR09's 011 |
| 265 | `906da6085` | openvmm: carry the CPU profile outside the time ABI configuration (microsoft/openvmm#5501) |
| 266 | `1b7095a40` | openvmm_core: move the worker's CPU profile code to its own module (microsoft/openvmm#5501) |
| 267 | `858618abb` | virt: define the time ABI's Hyper-V partition profile (microsoft/openvmm#5505) |
| 268 | `73901ff7f` | virt_kvm: set the hypervisor CPUID bit when the Hyper-V interface is on (microsoft/openvmm#5505) |
| 269 | `aeba8213b` | virt_kvm: build time ABI partitions in the reference-time mode (microsoft/openvmm#5505) |
| 270 | `75d308014` | virt_mshv: build time ABI partitions in the reference-time mode (microsoft/openvmm#5505) |
| 271 | `703fb6551` | virt_whp: build time ABI partitions in the reference-time mode (microsoft/openvmm#5505) |
| 272 | `76e65894e` | openvmm: run microVMs in the reference-time mode behind an opt-in (microsoft/openvmm#5505) |
| 273 | `a3e4afb6d` | vmm_tests: test the reference-time mode's contract on each backend (microsoft/openvmm#5505) |
| 274 | `8d7d547ba` | chipset_resources: name the guest clock of a time sample (microsoft/openvmm#5506) |
| 275 | `8e985531f` | virt: save the reference TSC page's sequence number (microsoft/openvmm#5506) |
| 276 | `ba23c417d` | virt: define the reference-time mode's capture and restore primitives (microsoft/openvmm#5506) |
| 277 | `7360ad617` | virt_kvm: capture and restore reference time (microsoft/openvmm#5506) |
| 278 | `bb7fccc24` | virt_mshv: capture and restore reference time (microsoft/openvmm#5506) |
| 279 | `1f8166ed6` | virt_whp: capture and restore reference time (microsoft/openvmm#5506) |
| 280 | `fbf588c94` | openvmm: record reference time in the snapshot's time contract (microsoft/openvmm#5506) |
| 281 | `976e8c122` | openvmm: capture and restore microVMs in the reference-time mode (microsoft/openvmm#5506) |
| 282 | `dbba39d5a` | vmm_tests: test reference time across a capture and a restore (microsoft/openvmm#5506) |
| 283 | `90d373af9` | virt_kvm, virt_whp: reject guest TSC writes in the reference-time mode (microsoft/openvmm#5508) |
| 284 | `31bfae740` | vmm_tests: test guest TSC writes in the reference-time mode (microsoft/openvmm#5508) |
| 285 | `50f8e80c2` | virt, openvmm: add a test hook that invalidates the reference TSC page (microsoft/openvmm#5521) |
| 286 | `4a3b0a055` | vmm_tests: test a restore that invalidates the reference TSC page (microsoft/openvmm#5521) |
| 287 | `bddeced59` | openvmm: verify the time ABI's reference-time mode (microsoft/openvmm#5521) |
| 288 | `8d4bdd6d6` | openvmm: make reference time the only microVM time path (microsoft/openvmm#5528) |
| 289 | `231703cea` | virt: remove the time ABI's raw-TSC mode (microsoft/openvmm#5528) |
| 290 | `b7030127d` | vmcore, state_unit: remove the advance of stopped guest time (microsoft/openvmm#5553) |
| 291 | `6e007e59e` | virt: remove the LAPIC restore clock's downtime and dated timers (microsoft/openvmm#5553) |

Position 265 gives the CPU profile a configuration, `CpuProfileConfig`, and a backend interface,
`CpuProfileBackend`, of its own in `virt::cpu_profile`, beside the time ABI's, which keeps only the
identity MSRs. The effective-CPUID builder, the supported surface, the CPU time bits, and AMD's
pinned configuration MSRs move there from `virt::time_abi`, and each backend's CPUID programming,
processor features, and pinned MSRs from its `time_abi.rs` to a new `cpu_profile.rs`. It changes
what PR28 adds from position 116 to 132, above all 126, which carried the selected CPU profile in
the time ABI configuration, and 128-130 and 132, which build and program the effective CPUID, and
the condition of PR29's 133 that lets WHP answer CPUID leaves 0 and 1 without exits, which now asks
for a CPU profile rather than the time ABI. It also moves the #GP that KVM raises for AMD's HWCR
under an Intel profile, which PR30's 163 adds, and adapts PR30's tests that build an effective
CPUID or read the profile, those of 173, 184, and 185, and the partition configurations of its
tests of 201, 238, 239, 248, and 254. The effective CPUID comes from the same inputs in the same
order, so its digests and saved state stay the same: on WHP and on KVM, OpenVMM at position 266
restores the snapshots that position 264 captures, and position 264 those that position 266
captures. It conflicts on upstream main at `00acc9bee`, which has neither the time ABI nor the CPU
profiles, so it follows PR28, PR29, and PR30 upstream.

Position 266 moves the worker's CPU profile code, which PR28's 119, 123, 126, and 128-132 put in
`dispatch/time_abi.rs` and position 265 adapts, with its tests and unchanged, to
`dispatch/cpu_profile.rs`: the selection of a CPU profile, auto's fallback to a host profile, the
CPU profile configuration, and the checks of the CPU at every cold boot and restore. The moved
code's log events, among them auto's fallback warning, now have the new module's target, which
NVX's log filters name. It conflicts on upstream main at `00acc9bee`, which lacks
`dispatch/time_abi.rs`, so it follows position 265.

Positions 267-273 add the time ABI's reference-time mode, whose guest clock is the Hyper-V reference
TSC page that KVM, MSHV, and WHP maintain, behind an opt-in, with the raw-TSC mode unchanged.
Position 267 defines the mode's Hyper-V partition profile in a new `virt::time_abi::reftime`: the
privileges, the identity leaves, the synthetic processor features that MSHV and WHP take for them,
the identity check, and the backend interface of the mode's preflight, `ReferenceTimeBackend`,
which `Partition::reference_time` returns. `TimeAbiConfig` becomes an enum of the two modes, and
the stable codes gain `E_REFTIME_UNSUPPORTED`, `E_REFTIME_IDENTITY`, and
`E_REFTIME_CLOCK_UNSTABLE`. It changes what PR28 adds: the configuration, the codes, and the
`Partition` accessor of 116, which position 265 last changed, the worker's use of the configuration
from 119, and the time ABI setup of the backends from 117, 118, and 124, which refuse the new mode
until positions 269-271.

Position 268 changes only upstream's code, outside the time ABI, for a KVM partition with the
Hyper-V guest interface. It moves the partition's Hyper-V CPUID leaves into one function, which
also sets the hypervisor bit of leaf 1. Without a CPU profile, the backend took that bit from
`KVM_GET_SUPPORTED_CPUID`, which clears it on the Azure KVM hosts, and left it to its caller: the
worker sets it for its Hyper-V VMs with `vmm_core`'s Hyper-V leaves, but a caller of `virt` that
passes no such leaf, such as a backend test, got a partition whose guest detects no Hyper-V. It
conflicts on upstream main at `00acc9bee` beside the VP count check that PR30's 238 adds to the same
block of `virt_kvm`'s `x86_64/mod.rs` and the tests that PR30's 173 adds there, so it can go
upstream only rebased onto upstream main.

Positions 269-271 build partitions in the mode on each backend, each in a new `reftime.rs`, and
change what PR28 adds to each backend. Position 269's KVM partitions take the profile from their
CPUID, which KVM enforces for them with `KVM_CAP_HYPERV_ENFORCE_CPUID`, so that KVM raises #GP for
the Hyper-V MSRs that the profile withholds. KVM's other Hyper-V partitions keep its whole Hyper-V
interface: a nested Microsoft hypervisor relies on enlightenments that their CPUID does not
advertise, and its VM reset at boot in OpenVMM CI when KVM enforced the CPUID of every Hyper-V
partition. An MSR filter routes the MSRs that the time ABI hides and the CPU profile pins and leaves
the Hyper-V range to KVM, KVM's paravirtual MSRs raise #GP, and preflight requires a TSC-stable KVM
clock. It changes the setup and the MSR filter of 117, which position 265 adapted, and the
partition capabilities of PR30's 173, which now ignore the hypervisor range only in the raw-TSC
mode, so that the partition models Hyper-V with its reference TSC page. It adds
`enable_hyperv_enforce_cpuid` to `kvm` beside the `enable_enforce_pv_feature_cpuid` that PR28's 132
adds, and its test of the enforcement runs its guest in the `GuestRam` of PR30's 162. Position 270's
MSHV partitions get exactly the profile's synthetic processor features and register its identity
leaves as CPUID intercept results, which MSHV applies over its own leaves, and their preflight reads
VP 0's view of the hypervisor range; it changes the MSR intercepts and identity routing of 118,
which 132 and position 265 reworked and the mode skips. Position 271's WHP partitions get the
profile's synthetic feature bank, with the hypervisor's own enlightenments and APIC, exit on every
hypervisor leaf of the effective CPUID, since WHP then answers the range with Hyper-V leaves of its
own, and raise #GP for the synthetic MSRs that the profile withholds; it changes the MSR exits of
124, which both modes now share, the CPUID exits that position 265 moved to `cpu_profile.rs`, and
the time ABI setup of 131.

Position 272 gives a microVM the mode with a hidden flag, `--x-time-abi-reftime`: the worker gives
the partition the Hyper-V guest interface and the mode, checks its CPU profile, and runs the mode's
preflight, while capture and restore fail with `E_REFTIME_UNSUPPORTED` and portb publishes no time
samples. It changes the worker's time ABI code from PR28's 116, 123, 126, and 128, which position
265 adapted, and the microVM checks and guide of 131. Position 273 adds a virt backend test that
runs a real-mode guest in the mode on each backend, and moves the guest runner of PR30's 235's
paravirtual kick test into a module that both tests share.

Positions 267 and 269-273 conflict on upstream main at `00acc9bee`, which has no time ABI, so they
follow PR28 and PR30 upstream, as positions 265 and 266 do.

Positions 274-282 capture and restore microVMs in the reference-time mode, with the raw-TSC mode
unchanged. Position 274 renames the guest clock of a time sample in `chipset_resources`'
`HostTimeFields` and `virt`'s `PublishedSample`, which PR28's 116 and 132 add, for either mode,
without changing an encoding. Position 275 adds the reference TSC page's sequence number to the
saved VM state of `vm.rs`, which PR10's 020 and PR28's 131 shaped, as an element that the element
check of PR30's 199 covers, with a partition capability beside those of PR30's 173 and register
names beside those of PR28's 124; each backend's VM state access, which PR05's 009 adds on MSHV,
serves it. Position 276 adds the mode's capture and restore primitives to position 267's backend
interface, the mode's unbounded downtime to the `downtime.rs` of PR28's 116, its time samples to the
`publish.rs` of 132, and the count-down of a saved LAPIC timer to the timer snapshot of PR28's 123
and PR30's 163; each backend's `reftime.rs`, from positions 269-271, says whether it freezes time.
Positions 277-279 implement the primitives in those files: 277 adds `KVM_SET_TSC_KHZ` to `kvm`
beside what PR28's 117 and position 269 add, and 278 and 279 date the freezes of the time control
that PR28's 118 and 124 use. Position 280 records `R_c` in the time contract that PR28's 116 and
123 define and 120's manifest carries, and validates it in the `openvmm_helpers` code of 123-132.
Position 281 implements the worker's capture, restore, rollback, and time samples in the dispatch
code of PR28's 119, 123, and 131, which positions 265, 266, and 272 changed, the partition unit's
restore of PR28's 123 and PR30's 163, and the command line's restore of PR28's 128-131, and ends
position 272's refusals. Position 282 extends position 273's virt backend test of the mode.

Positions 274-282 conflict on upstream main at `00acc9bee`, which has no time ABI, so they follow
PR28 and PR30 upstream, as positions 265-273 do.

Positions 283 and 284 make a guest write of `IA32_TSC` raise #GP in the reference-time mode on KVM
and WHP, with the raw-TSC mode unchanged. Position 283 adds a write-only range to position 269's
reference-time MSR filter and the #GP to its exit handler; on WHP, it adds the `TscMsrWrite` exit to
the exits, the preflight, and the MSR handler of position 271, whose `configure_msr_exits` now takes
the exits to enable. It extends position 267's MSR table of the profile, the module docs of positions
269-271, the command-line entry of position 272, and the snapshot guide's section of position 281.
Position 270's MSHV module now says that its hypervisor refuses to intercept the write, which
invalidates the page there. Position 284 extends position 273's virt backend contract test, with
the page reads that position 282 added.

Positions 283 and 284 conflict on upstream main at `00acc9bee`, which has no time ABI, so they
follow PR28 and PR30 upstream, as positions 265-282 do.

Positions 285-287 add the `invalidate-reference-page` test hook, which invalidates the guest's
reference TSC page at a restore in the reference-time mode, and verify the mode, with the raw-TSC
mode unchanged. Position 285 adds the hook to the test hooks that PR28's 116 parses in
`virt::time_abi`, which the raw-TSC mode's rate declaration of 116 refuses, and to the restore input
of position 276; each backend's `reftime.rs`, from positions 269-271, which positions 277-279 and 283
extended, invalidates the page, and the worker's time ABI code of PR28's 119 and 123, which
positions 265, 266, 272, and 281 changed, passes the hook to a restore and refuses it at a cold
boot. Position 286 extends the restore test that position 282 added to position 273's virt backend
test of the mode. Position 287 adds a `time-abi` state unit in the mode to the worker's dispatch
code of PR28's 119 and 123, which positions 265, 266, 272, and 281 changed, has the verification of
PR28's 123, 128, and 129 report the mode, and ends the conflict of the verification with the mode's
opt-in that position 272 added to the command line of PR28's 119 and 131. It extends the
command-line entry of positions 272, 281, and 283, and the snapshot guide's section of positions 281
and 283.

Positions 285-287 conflict on upstream main at `00acc9bee`, which has no time ABI, so they follow
PR28 and PR30 upstream, as positions 265-284 do.

Positions 288 and 289 make reference time the only microVM time path and remove the raw-TSC mode,
which PR28 added. Position 288 removes the opt-in that position 272 added to the command line of
PR28's 119 and 131, and the raw-TSC paths of the worker's time ABI code of PR28's 119 and 123,
which positions 265-267, 272, 274, 276, 280, 281, 285, and 287 changed, among them the raw-TSC
restore's LAPIC advance of PR30's 163; of the snapshot's time contract that PR28's 116 and 123
define and 120's manifest carries, which position 280 extended; and of the verification of PR28's
123, 128, and 129, which position 287 changed. It rewrites the snapshot guide's time sections of
PR28's 131 for reference time alone, folding in the section that position 281 added and positions
283 and 287 extended. Position 289 removes what PR28 added to `virt` and to the KVM, MSHV, and WHP
backends for the raw-TSC mode, chiefly in 116-118, 124, and 132, whose `tsc` module goes whole,
with the stable codes that only the mode raised, and moves what the mode shared with the
reference-time code of positions 269-271 and 277-279 and with PR28's CPU profiles into the
backends' `reftime` and `cpu_profile` modules. It also removes the saved state's dated LAPIC timer
that PR30's 163 added and the raw-TSC branch of the KVM partition capabilities of PR30's 173, with
their tests, and adapts a helper of PR30's 185. Apart from comments of PR17's 057 and PR20's 082,
both change only what PR28, PR30's 163, 173, and 185, and positions 265-287 added, so the rebase
that folds the reference-time mode into PR28 folds them too, with their changes of PR30's commits
going into those commits.

Positions 288 and 289 conflict on upstream main at `00acc9bee`, which has no time ABI, so they
follow PR28 and PR30 upstream, as positions 265-287 do.

Positions 290 and 291 remove the machinery that advanced guest time across a downtime, which no
caller has used since position 288. Position 290 removes all that PR10's 014 added but its `anyhow`
dependency of `chipset_device_resources`, which PR13's 158 uses: the advance of stopped guest time
through the state units, the devices' state changes, and the VM time keeper, which PR28's 116 and
132 made run from the instant at which the downtime ended, and which PR33's 135 tested. It also
removes the advance of the RTC's time of PR10's 015, whose persisted state and held time stay; the
stop clock that PR28's 131 added to VM time's saved state; the cancel tests of a dropped advance and
of the stop clock of PR28's 253, whose cancel-safe stop stays; and the constant of PR19's 139 that
nothing read. It rewords the docs of PR09's 013 and PR13's 158 that named a time advance, and two
comments of upstream's catch-up of periodic timers, microsoft/openvmm#5477, which named VM time
skipping across a downtime. Position 291 removes the downtime and the dated timers that PR30's 163
gave the LAPIC restore clock, the advance of a timer by a downtime of PR28's 123, and the tick rule
over a downtime of PR28's 116, adapts the take of an anchored timer of position 276, the restore
clocks of position 281, and the tests that position 289 adapted, and rewrites the KVM LAPIC restore
tests of PR30's 163 for the reference-time sequence. It rewords comments of PR28's 127 and PR30's
200 that named a timer that expired during a downtime, and of PR28's 123 and positions 281 and 289
that named dated or undated timers. Apart from comments, both change only what PR10's 014 and 015,
PR19's 139, PR28, PR30's 163, PR33's 135, and positions 276, 281, and 289 added: folded into the
commits that they change, they leave 014 only its `anyhow` dependency, which belongs with 158, and
015 only its persistence of the RTC's state.

Positions 290 and 291 conflict on upstream main at `00acc9bee`, which has no time ABI and no advance
of guest time, so they follow PR10, PR28, PR30, and PR33 upstream, as positions 265-289 follow PR28
and PR30.
