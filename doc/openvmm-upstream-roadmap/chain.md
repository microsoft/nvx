# The microVM chain

[OpenVMM upstream roadmap](README.md)

The microVM chain is the commits of `feature/microvm/dev` on the fork base that the
[Scope](README.md#scope) names. This page draws them by roadmap PR, and lists the commits past the
mapped tip with what each needs.

## Actual branch DAG

The physical branch is one first-parent chain:

```text
adf166954
  -> PR01 [001-003] -> PR02 [004-005] -> PR03 [006]
  -> PR05 [007-009] -> PR06 [010]
  -> PR09 [011-014] -> PR10 [015-027] -> PR11 [028-031]
  -> PR12 [032-036] -> PR13 [037-048] -> PR14 [049]
  -> PR15 [050-060] -> PR16 [061-064] -> PR17 [065-075]
  -> PR18 [076-085] -> PR19 [086-088] -> PR20 [089-095]
  -> PR21 [096-101] -> PR22 [102-103] -> PR23 [104-113]
  -> PR24 [114-118] -> PR25 [119-120] -> PR26 [121]
  -> fork tail [122-124] -> PR27 [125-126]
  -> PR28 [127-143] -> PR29 [144-149] -> PR30 [150] -> PR28 [151] -> PR33 [152] -> PR28 [153-155]
  -> PR29 [156-157] -> PR18 [158-159] -> PR22 [160] -> PR19 [161-162] -> PR21 [163]
  -> PR22 [164-165] -> PR18 [166-167] -> PR22 [168] -> PR21 [169] -> PR33 [170] -> PR19 [171]
  -> PR33 [172] -> PR21 [173-174] -> PR22 [175] -> PR28 [176] -> PR33 [177] -> PR16 [178]
  -> PR24 [179] -> fork tail [180-181] -> PR19 [182-184] -> PR15 [185] -> PR19 [186-187]
  -> PR28 [188-190] -> PR23 [191] -> PR21 [192-193] -> PR22 [194] -> PR10 [195] -> PR28 [196]
  -> PR22 [197] -> PR25 [198] -> PR19 [199] -> PR28 [200] -> PR24 [201] -> PR15 [202] -> PR20 [203]
  -> PR33 [204] -> PR09 [205] -> PR28 [206] -> PR13 [207-209] -> PR19 [210-211] -> PR13 [212-213]
  -> PR33 [214] -> PR28 [215] -> PR29 [216-219] -> PR18 [220] -> PR20 [221] -> PR25 [222-223]
  -> PR17 [224] -> PR28 [225-226] -> PR19 [227] -> PR28 [228] -> PR11 [229] -> PR19 [230]
  -> PR20 [231] -> PR19 [232] -> PR13 [233] -> PR17 [234-235] -> PR09 [236] -> PR10 [237]
  -> PR13 [238] -> PR19 [239] -> PR28 [240-243] -> PR30 [244-248] -> PR28 [249] -> PR32 [250-253]
  -> PR25 [254] -> PR32 [255-256] -> PR29 [257] -> PR30 [258-269] -> PR33 [270] -> PR21 [271]
  -> PR30 [272-274] -> PR30 fixup [275] -> PR29 [276] -> PR30 [277-279] -> PR29 [280]
  -> PR30 [281-297] -> PR30 fixup [298-300] -> PR30 [301] -> PR30 fixup [302] -> PR30 [303-305]
  -> PR13 fixup [306] -> PR13 [307] -> PR16 [308] -> PR18 [309] -> PR13 [310] -> PR16 fixup [311]
  -> PR17 [312] -> PR28 [313-314] -> PR32 [315-316] -> PR31 [317-329] -> PR22 [330] -> PR31 [331]
  -> PR22 [332] -> PR22 fixup [333-334] -> PR22 [335] -> PR18 fixup [336] -> PR31 [337-338]
  -> PR22 fixup [339-340] -> PR18 [341] -> PR31 [342] -> PR22 [343] -> PR31 [344] -> PR22 [345-346]
  -> PR22 fixup [347-349] -> PR22 [350] -> PR31 [351-352] -> PR27 [353] -> PR22 [354-355]
  -> PR31 [356] -> PR32 [357] -> PR31 [358] -> PR32 [359-360] -> PR31 [361] -> PR22 [362-364]
  -> PR31 [365-368] -> PR32 [369] -> PR22 [370] -> PR30 [371-372] -> PR20 [373] -> PR33 [374]
  -> PR30 [375-377] -> PR28 [378] -> PR30 [379] -> PR33 [380] -> PR22 [381] -> PR30 [382-384]
  -> PR22 [385] -> PR31 [386-389] -> PR22 [390] -> PR22 fixup [391] -> PR30 [392] -> PR28 [393]
  -> PR29 [394] -> PR33 [395-398] -> PR28 [399] -> PR30 [400] -> PR33 [401-405] -> PR22 [406]
  -> PR29 fixup [407] -> PR17 fixup [408] -> PR28 fixup [409] -> PR30 fixup [410]
  -> PR23 fixup [411] -> PR25 fixup [412] -> PR30 fixup [413] -> PR25 fixup [414]
  -> PR09 fixup [415] -> PR30 fixup [416] -> PR23 fixup [417] -> PR30 fixup [418-421]
  -> PR13 fixup [422] -> PR01 fixup [423] -> PR25 fixup [424]
  -> 916843541 (mapped tip)
  -> PR21 fixup [425]
  -> packed virtqueue completion notification [426]
  -> FUSE open reply release [427]
  -> governed ARM64 cold boot, CPU/time admission, report sharing and host-rate hook [428-431]
  -> target-reaching TSC measurement test correction [432]
  -> CI retrigger and revert, no net source change [433-434]
  -> 248e44d57 (NVX pin)
```

For upstream review, the [submission plan](plan.md) repacks the commits by how critical they are to
the microVM. By roadmap PR, PR01-PR03, PR05, PR06, PR14, PR32, and PR33 can be rebased
independently onto current upstream main; most of the commits of PR01-PR03, PR05, and PR06 were in
upstream pull requests until 2026-12-02, when those were closed; see [Open upstream pull
requests](upstream.md#open-upstream-pull-requests). PR04, PR07, and PR08 have landed. PR09-PR13 form
the generic dependency chain shown above. PR33 precedes PR09 so that PR09 can adapt position 397's
lifecycle test to its fallible start and stop APIs. PR11 also needs PR33's position 214, whose Windows
`extended_length_path` helper its position 229 calls. PR31's fixes of upstream's FUSE, virtio-fs, and lxutil
code follow PR13, whose FUSE session tests several of them extend. The recommended product queue
then fans those foundations into PR15 and keeps PR15-PR26 ordered. PR21's generic enforcement
commits can be prepared after PR13, and PR23's protocol and broker commits too, since the peer
credentials and user SIDs that they take from PR03 and PR04 have landed upstream. PR27 can be
prepared once PR22 lands; its generic confinement commit can be submitted independently if
preferred. PR28's time ABI and CPU profiles follow the product stack, whose code from PR10 to PR26
they change, PR29's pinned CPU profiles follow PR28, and PR30's VP state fixes follow PR29, though
positions 247, 258, 262, and 264 can go upstream on their own. The fork tail, positions 122-124,
180, and 181, remains outside the upstream queue. The v6.0 reorganization
folded the PR20 and PR12 fixups into the commits that they fix, the v7.0 reorganization folded the
fixups of PR09, PR10, PR13, and PR18-PR20, of two later commits, and of the v6.1 rebase, and moved
the two periodic timer commits that PR10's RTC commit builds on into PR10, as positions 016 and 017,
which can go upstream on their own in that order, the v8.0 reorganization folded the fixups of PR13
and PR18 and of the v7.1 and v7.2 rebases, and the v9.0 reorganization folded the fixups of PR18,
PR20, and PR25, of the v8.1 rebase, and of position 392; see [The v6.0
reorganization](releases/v6.0.md), [The v7.0 reorganization](releases/v7.0.md), [The
v8.0 reorganization](releases/v8.0.md), and [The v9.0
reorganization](releases/v9.0.md). The v9.1 rebase's fixups at positions 407-424 name the
commits that the next reorganization folds them into; see [Conflicts of the v9.1
rebase](releases/v9.1.md). Fold the unicast ARP probe fix at position 425 into PR21's
position 096.

## Commits after the mapped tip

The NVX pin extends the chain past the mapped tip, position 424, without merges, by 10 commits:
position 425 fixes PR21's position 096, position 426 backports microsoft/openvmm#4267, and
position 427 fixes upstream's FUSE open replies. Positions 428-432 propose ARM cold boot,
and positions 433-434 retain a CI retrigger and its exact revert, not runtime features.
A later pin's commits go in the table below,
unassigned to PRs unless they fix a commit that a PR maps, and this paragraph counts them. Positions
127-424 were here until the v9.1 mapping assigned them to PRs: the [exact
mapping](prs/README.md#exact-commit-to-pr-mapping) gives each of them the earlier positions that
this table gave, and [Remarks on positions 127-424](prs/README.md#remarks-on-positions-127-424) say
what each needs.

| Position | Commit | Topic |
| ---: | --- | --- |
| 425 | `64d6d9c81` | net_backend_resources: admit unicast ARP neighbor probes (microsoft/openvmm#5391); fold into 096 |
| 426 | `82db10a24` | virtio: notify when a packed completion passes the armed position (microsoft/openvmm#5403) |
| 427 | `3eb55b25b` | fuse: release handles when open replies cannot be delivered (microsoft/openvmm#5407) |
| 428 | `9da1e5c7d` | microvm: enable governed ARM64 cold boot on WHP (microsoft/openvmm#5045) |
| 429 | `d25eec3b6` | microvm: verify ARM64 CPU and time admission (microsoft/openvmm#5045) |
| 430 | `2ccdf6706` | microvm: preserve time ABI imports across report sharing (microsoft/openvmm#5045) |
| 431 | `c3bddb3b0` | time_abi: allow ARM cold host-rate test hook (microsoft/openvmm#5045) |
| 432 | `c57971c7a` | virt: accept target-reaching TSC measurement in tests (microsoft/openvmm#5045) |
| 433 | `5baf7e90a` | ci: retrigger OpenVMM PR checks (microsoft/openvmm#5045; CI history only) |
| 434 | `248e44d57` | Revert "ci: retrigger OpenVMM PR checks" (microsoft/openvmm#5045; restores position 432's tree) |

Position 425 corrects the ARP request check that PR21's position 096 introduced. PR21's positions
163, 169, and 192 also changed `egress.rs`. The regression uses position 163's port-rule fixture;
when folding the fix into 096, use an endpoint policy there and keep the port-rule case with 163.
Position 425 conflicts in `egress.rs` on upstream main at `66aa5ddd7` and cannot go upstream alone.

Position 426 fixes upstream's packed queue, not a change introduced by the microVM chain. No earlier
chain commit touches `queue/packed.rs`; positions 037, 063, 177, 212, 213, 233, and 307 touch the
same `virtio` test file but not this notification check. The patch applies cleanly to upstream main
at `14276bd15` and has the same stable patch ID as microsoft/openvmm#4267 at `c8b2d5aeb`.

Position 427 fixes upstream's FUSE session, which since OpenVMM's initial commit released the handle
of an OPEN, OPENDIR, or CREATE whose reply it could not send only when the request was interrupted.
PR13's position 047 and PR31's positions 321-328, 356, and 365-368 also change `session.rs`,
`lib.rs`, or the session tests, but not the open replies. Position 427 moves the failing sender that
PR31's position 356 added to `init.rs`, and that the tests of 356 and 367 call, into the session's
test harness of PR31's positions 321 and 325, so it revisits PR31 and belongs with PR31's FUSE
fixes. It conflicts in `session.rs`, `harness.rs`, and `init.rs` on upstream main at `66aa5ddd7` and
at `1d97ebff6`, which lack PR31's session tests, and cannot go upstream alone.

Positions 428-432 replay the five ARM cold-boot patches of microsoft/openvmm#5045
with unchanged stable patch IDs on position 427. They retain the upstream ARP,
packed-completion and FUSE fixes rather than replaying the old fork ancestors.
ARM restore and memory growth remain unsupported. The roadmap helper reports
shared-file overlap with earlier microVM, CPU-profile and time-ABI infrastructure;
shared files alone establish neither a dependency nor a fixup assignment. Its
unapplied merge against upstream main at `1d97ebff6` conflicts in 35 files.
No standalone-upstream type check or acceptance is claimed.

Positions 433-434 are the requested CI retrigger and its revert. The exact tree
at 434 equals 432's, with the temporary marker absent. They preserve CI history
only, add no runtime feature or roadmap PR assignment, and are not an additional
qualification claim.
