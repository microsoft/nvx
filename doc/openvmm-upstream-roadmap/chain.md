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
  -> 1b7095a40 (NVX pin)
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

The NVX pin, position 266, is four commits past the mapped tip, position 262: the v10.1 rebase's
fixups, positions 263 and 264, and positions 265 and 266, which carry the CPU profile outside the
time ABI's configuration as the first step of microsoft/nvx#2686. Position 263 adapts the chain to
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
