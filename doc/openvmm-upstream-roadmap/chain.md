# The microVM chain

[OpenVMM upstream roadmap](README.md)

The microVM chain is the commits of `feature/microvm/dev` on the fork base that the
[Scope](README.md#scope) names. This page draws them by roadmap PR, and lists the commits past the
mapped tip with what each needs.

## Actual branch DAG

The physical branch is one first-parent chain:

```text
661fac0b0
  -> PR01 [001-003] -> PR02 [004-005] -> PR03 [006] -> PR05 [007-009] -> PR06 [010]
  -> PR09 [011-014] -> PR10 [015-026] -> PR11 [027-031] -> PR12 [032-036] -> PR13 [037-045]
  -> PR14 [046] -> PR15 [047-055] -> PR16 [056-058] -> PR17 [059-069] -> PR18 [070-079]
  -> PR19 [080-082] -> PR20 [083-089] -> PR21 [090-095] -> PR22 [096-097] -> PR23 [098-107]
  -> PR24 [108-111] -> PR25 [112-113] -> PR26 [114] -> fork tail [115-117] -> PR27 [118-119]
  -> PR28 [120-136] -> PR29 [137] -> PR30 [138] -> PR33 [139] -> PR18 [140-141] -> PR22 [142]
  -> PR19 [143-144] -> PR21 [145] -> PR22 [146-147] -> PR18 [148] -> PR21 [149] -> PR33 [150]
  -> PR19 [151] -> PR33 [152] -> PR21 [153] -> PR22 [154] -> PR33 [155] -> PR16 [156]
  -> fork tail [157-158] -> PR15 [159] -> PR09 [160] -> PR13 [161-162] -> PR25 [163-164]
  -> PR17 [165] -> PR30 [166-169] -> PR32 [170-175] -> PR30 [176-186] -> PR33 [187]
  -> PR30 [188-208] -> PR13 [209] -> PR16 [210] -> PR32 [211-212] -> PR31 [213-223] -> PR22 [224]
  -> PR31 [225-231] -> PR32 [232-234] -> PR31 [235-236] -> PR32 [237] -> PR30 [238-239]
  -> PR33 [240] -> PR30 [241-244] -> PR33 [245] -> PR30 [246-247] -> PR31 [248-251] -> PR30 [252]
  -> PR33 [253-256] -> PR28 [257] -> PR30 [258] -> PR33 [259-263] -> PR32 [264] -> PR31 [265]
  -> PR33 [266]
  -> 8276c7830 (mapped tip)
     the same commit: 8276c7830 (NVX pin)
```

For upstream review, the [submission plan](plan.md) repacks the commits by how critical they are to
the microVM. By roadmap PR, PR01-PR03, PR05, PR06, PR14, PR32, and PR33 can be rebased
independently onto current upstream main; most of the commits of PR01-PR03, PR05, and PR06 were in
upstream pull requests until 2026-12-02, when those were closed. Since 2026-12-07, PR01's 003,
PR05's 007, PR13's 042 and 045, PR14's 046, and PR33's 256 are in open upstream pull requests, and
since 2026-12-10, PR02's 005, PR30's 176 and 180, and PR33's 139; see [Open upstream pull
requests](upstream.md#open-upstream-pull-requests). PR04, PR07, and PR08 have landed,
and so have PR13's network queue quiesce contract and FUSE session state, as microsoft/openvmm#5436
and microsoft/openvmm#5441, and, past the fork base, PR09's 012, PR10's 016 and 017, and PR11's 029,
as microsoft/openvmm#5404, microsoft/openvmm#5477, and microsoft/openvmm#5435 and
microsoft/openvmm#5438, so the next rebase drops them; see [Upstream main past the fork
base](upstream.md#upstream-main-past-the-fork-base). PR09-PR13 form the generic dependency chain
shown above, whose 011 and 028 carry the changes of the open microsoft/openvmm#4872 and
microsoft/openvmm#5417. PR33 precedes PR09 so that PR09 can adapt position 255's lifecycle test
to its fallible start and stop APIs. PR31's fixes of upstream's FUSE, virtio-fs, and lxutil code
follow PR13, whose FUSE session tests several of them extend. The recommended product queue then
fans those foundations into PR15 and keeps PR15-PR26 ordered. PR21's generic enforcement commits
can be prepared after PR13, and PR23's protocol and broker commits too, since the peer credentials
and user SIDs that they take from PR03 and PR04 have landed upstream. PR27 can be prepared once PR22
lands; its generic confinement commit can be submitted independently if preferred. PR28's time ABI
and CPU profiles follow the product stack, whose code from PR10 to PR26 they change, PR29's pinned
CPU profile follows PR28, and PR30's VP state fixes follow PR29, though positions 168, 176,
180, and 182 can go upstream on their own. The fork tail, positions 115-117, 157, and 158,
remains outside the upstream queue. The v6.0 reorganization folded the PR20 and PR12 fixups into
the commits that they fix, the v7.0 reorganization folded the fixups of PR09, PR10, PR13, and
PR18-PR20, of two later commits, and of the v6.1 rebase, and moved the two periodic timer commits
that PR10's RTC commit builds on into PR10, as positions 016 and 017, which upstream has since
landed together as microsoft/openvmm#5477, the v8.0 reorganization folded the fixups of PR13 and
PR18 and of the v7.1 and v7.2 rebases, the v9.0 reorganization folded the fixups of PR18, PR20, and
PR25, of the v8.1 rebase, and of position 392, and the v10.0 reorganization folded the v9.1 rebase's
fixups, the fixups that followed it, and each component's later fixes and features into the commits
that introduced the component, carries the changes of the open upstream pull requests that replace
chain commits, and re-expressed the commits that build on what upstream landed on upstream's
designs; see [The v6.0 reorganization](releases/v6.0.md), [The v7.0
reorganization](releases/v7.0.md), [The v8.0 reorganization](releases/v8.0.md), [The v9.0
reorganization](releases/v9.0.md), and [The v10.0 reorganization](releases/v10.0.md).

## Commits after the mapped tip

The NVX pin is the mapped tip, position 266: the v10.0 mapping assigned every position to a PR,
among them positions 264-266, which followed the v9.1 mapped tip as v9.1 positions 426, 427,
and 430, to PR32, PR31, and PR33. Their remarks moved to the Remarks of those PRs' pages, and those
of v9.1 positions 425, 428, and 429, which the v10.0 reorganization folded into the PR21 and PR13
commits that they fix, to the Remarks of PR21's and PR13's pages. A later pin's commits go in the
table below, unassigned to PRs unless they fix a commit that a PR maps, and this paragraph counts
them. [The v10.0 reorganization](releases/v10.0.md) says where each v9.1 position went, among them
positions 127-424, which were here until the v9.1 mapping assigned them to PRs.

| Position | Commit | Topic |
| ---: | --- | --- |
