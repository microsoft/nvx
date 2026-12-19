# The microVM chain

[OpenVMM upstream roadmap](README.md)

The microVM chain is the commits of `feature/microvm/dev` on the fork base that the
[Scope](README.md#scope) names. This page draws them by roadmap PR, and lists the commits past the
mapped tip with what each needs.

## Actual branch DAG

The physical branch is one first-parent chain:

```text
2add7be60
  -> PR01 [001-003] -> PR02 [004-005] -> PR03 [006] -> PR05 [007-010] -> PR06 [011]
  -> PR09 [012-015] -> PR10 [016-024] -> PR11 [025-028] -> PR12 [029-033] -> PR13 [034-042]
  -> PR14 [043] -> PR15 [044-052] -> PR16 [053-055] -> PR17 [056-066] -> PR18 [067-076]
  -> PR19 [077-079] -> PR20 [080-086] -> PR21 [087-092] -> PR22 [093-094] -> PR23 [095-104]
  -> PR24 [105-108] -> PR25 [109-110] -> PR26 [111] -> fork tail [112-114] -> PR27 [115-116]
  -> PR30 [117] -> PR28 [118-119] -> PR29 [120] -> PR30 [121] -> PR33 [122] -> PR18 [123-124]
  -> PR22 [125] -> PR19 [126-127] -> PR21 [128] -> PR22 [129-130] -> PR18 [131] -> PR21 [132]
  -> PR33 [133] -> PR19 [134] -> PR33 [135] -> PR21 [136] -> PR22 [137] -> PR33 [138] -> PR16 [139]
  -> fork tail [140-141] -> PR15 [142] -> PR09 [143] -> PR13 [144-145] -> PR25 [146-147]
  -> PR17 [148] -> PR30 [149-150] -> PR32 [151-156] -> PR30 [157-167] -> PR33 [168]
  -> PR30 [169-189] -> PR13 [190] -> PR16 [191] -> PR32 [192-193] -> PR31 [194-204] -> PR22 [205]
  -> PR31 [206-212] -> PR32 [213-215] -> PR31 [216-217] -> PR32 [218] -> PR30 [219-220]
  -> PR33 [221] -> PR30 [222-225] -> PR33 [226] -> PR30 [227-228] -> PR31 [229-232] -> PR30 [233]
  -> PR33 [234-237] -> PR28 [238] -> PR30 [239] -> PR33 [240-244] -> PR32 [245] -> PR31 [246]
  -> PR33 [247]
  -> f478c4113 (mapped tip)
  -> PR28 fixup [248]
  -> PR28 fixup [249]
  -> b9b0416df (NVX pin)
```

For upstream review, the [submission plan](plan.md) repacks the commits by how critical they are to
the microVM. By roadmap PR, PR01-PR03, PR05, PR06, PR14, PR32, and PR33 can be rebased independently
onto current upstream main; most of the commits of PR01-PR03, PR05, and PR06 were in upstream pull
requests until 2026-12-02, when those were closed. Since 2026-12-07, PR01's 003, PR05's 007, PR13's
039 and 042, PR14's 043, and PR33's 237 are in open upstream pull requests, and since 2026-12-10,
PR02's 005, PR30's 157, and PR33's 122; see [Open upstream pull
requests](upstream.md#open-upstream-pull-requests). PR04, PR07, and PR08 have landed, and so have
PR13's network queue quiesce contract and FUSE session state, as microsoft/openvmm#5436 and
microsoft/openvmm#5441, and, after the v10.0 fork base, PR09's v10.0 012, PR10's v10.0 016 and 017,
and PR11's v10.0 029, as microsoft/openvmm#5404, microsoft/openvmm#5477, and microsoft/openvmm#5435
and microsoft/openvmm#5438, which the v10.1 rebase dropped, and part of PR30's 161, as
microsoft/openvmm#5479, the fork base; see [Landed upstream](upstream.md#landed-upstream). PR09-PR13
form the generic dependency chain shown above, whose 012 and 026 carry the changes of the open
microsoft/openvmm#4872 and microsoft/openvmm#5417. PR33 precedes PR09 so that PR09 can adapt
position 236's lifecycle test to its fallible start and stop APIs. PR31's fixes of upstream's FUSE,
virtio-fs, and lxutil code follow PR13, whose FUSE session tests several of them extend. The
recommended product queue then fans those foundations into PR15 and keeps PR15-PR26 ordered. PR21's
generic enforcement commits can be prepared after PR13, and PR23's protocol and broker commits too,
since the peer credentials and user SIDs that they take from PR03 and PR04 have landed upstream.
PR27 can be prepared once PR22 lands; its generic confinement commit can be submitted independently
if preferred. PR28's time ABI and CPU profiles follow the product stack, whose code from PR10 to
PR26 they change, PR29's pinned CPU profile follows PR28, and PR30's VP state fixes follow PR29,
though positions 149, 157, 161, and 163 can go upstream on their own. The fork tail, positions
112-114, 140, and 141, remains outside the upstream queue. The v6.0 reorganization folded the PR20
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
at its tip; see [Conflicts of the v10.1 rebase](releases/v10.1.md). The v11.0 reorganization folded
the fixup for microsoft/openvmm#5455 and the commits that followed the v10.1 mapped tip for the NVX
time ABI's reference-time mode and CPU profile work, but the KVM hypervisor CPUID bit, into the
commits that they change, chiefly PR28's, which it split into the `cpu_profile` crate, 118, and the
rest, 119, and replayed the chain onto upstream main, folding its fixes for upstream's changes into
the commits that they fix; see [The v11.0 reorganization](releases/v11.0.md). Fold the drop of the
time contract's saved rates at position 248 and the CLI reference correction at position 249 into
PR28's position 119.

## Commits after the mapped tip

The NVX pin extends the chain past the mapped tip, position 247, by two commits without merges.
Both 248 and 249 fix PR28's position 119. The v11.0 mapping assigned every position up to the mapped
tip to a PR. The v11.0 reorganization folded v10.1 positions 263, 265-267, and 269-291, which
followed the v10.1 mapped tip, into the commits that they change, and placed v10.1 264 in PR09 as
position 013 and v10.1 268 in PR05 as position 010, whose entries keep their remarks. The remarks of
this table's other v10.1 rows moved into [Where the v10.1 commits
went](releases/v11.0.md#where-the-v101-commits-went). A later pin's commits go in the table below,
unassigned to PRs unless they fix a commit that a PR maps, and this paragraph counts them. [The
v10.0 reorganization](releases/v10.0.md) says where each v9.1 position went, among them positions
127-424, which were here until the v9.1 mapping assigned them to PRs.

| Position | Commit | Topic |
| ---: | --- | --- |
| 248 | `b1664dd57` | virt, openvmm: drop the time contract's saved TSC and LAPIC rates (microsoft/openvmm#5603); fold into 119 |
| 249 | `b9b0416df` | Guide: correct the microVM restore packet fields in the CLI reference (microsoft/openvmm#5612); fold into 119 |

Position 248 drops the TSC and LAPIC rates that PR28's position 119 added to the snapshot's time
contract, and the checks of them. Since the hypervisor computes the reference TSC page for the rate
at which it runs the restored guest, a restore read the guest's boot TSC rate only to check its
plausible range, log it, and carry it into the next capture, and the LAPIC rate is each backend's
constant, which every boot and restore checks, while a restore requires the capture's backend. It
retires fields 2 and 3 of `SnapshotTimeContract` in `openvmm_defs`, removes the plausible TSC rates
of `virt`'s `rate` module and the saved rate from its LAPIC rate check, removes the rate checks from
the time contract's validation in `openvmm_helpers`, removes `lineage_tsc_hz` from the VM worker's
time ABI state, inspect report, and logs, adapts the microVM restore and verification tests of
`openvmm_entry`, and rewrites the Guide's snapshot page's sentences on the rates. Of the earlier
chain commits, only 119 changes six of its eight files, and many change the other two, the snapshot
page and `restore.rs`, but every line that 248 rewrites or removes is one that 119 added. It changes
nothing that another mapped commit adds, so the next reorganization folds it into 119.

Position 248 conflicts on upstream main at `79aaf2c14`, which has no time ABI, in all eight of its
files, so it follows PR28 upstream.

Position 249 names the generation counter instead of a TSC rate deviation in the Guide's CLI
reference. The restore packet's 20-byte header carries the counter and the downtime, as the
Snapshots page says. Positions 051, 054, 062, 065, 067-070, 073, 075-081, 083, 085, 092, 094, 101,
103-108, 110, 114, 116, 119, 123-130, 132, 134, 136-137, 142-143, and 145-146 also change the CLI
reference, but PR28's 119 added every line that 249 changes.

Position 249 conflicts on upstream main at `79aaf2c14`, whose CLI reference lacks the microVM
restore packet description, so it follows PR28 upstream.
