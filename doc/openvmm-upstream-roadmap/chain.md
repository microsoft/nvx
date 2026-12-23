# The microVM chain

[OpenVMM upstream roadmap](README.md)

The microVM chain is the commits of `feature/microvm/dev` on the fork base that the
[Scope](README.md#scope) names. This page draws them by roadmap PR, and lists the commits past the
mapped tip with what each needs.

## Actual branch DAG

The physical branch is one first-parent chain:

```text
1f64ee1b6
  -> PR01 [001-002] -> PR02 [003] -> PR03 [004] -> PR05 [005-008] -> PR06 [009]
  -> PR09 [010-013] -> PR10 [014-022] -> PR11 [023-026] -> PR12 [027-031] -> PR13 [032-040]
  -> PR15 [041-049] -> PR16 [050-052] -> PR17 [053-063] -> PR18 [064-073] -> PR19 [074-076]
  -> PR20 [077-083] -> PR21 [084-089] -> PR22 [090-091] -> PR23 [092-101] -> PR24 [102-105]
  -> PR25 [106-107] -> PR26 [108] -> fork tail [109-111] -> PR27 [112-113] -> PR30 [114]
  -> PR28 [115-116] -> PR29 [117] -> PR30 [118] -> PR33 [119] -> PR18 [120-121] -> PR22 [122]
  -> PR19 [123-124] -> PR21 [125] -> PR22 [126-127] -> PR18 [128] -> PR21 [129] -> PR33 [130]
  -> PR19 [131] -> PR33 [132] -> PR21 [133] -> PR22 [134] -> PR33 [135] -> PR16 [136]
  -> fork tail [137-138] -> PR15 [139] -> PR09 [140] -> PR13 [141-142] -> PR25 [143-144]
  -> PR17 [145] -> PR30 [146-147] -> PR32 [148-153] -> PR30 [154-164] -> PR33 [165]
  -> PR30 [166-186] -> PR13 [187] -> PR16 [188] -> PR32 [189-190] -> PR31 [191-201] -> PR22 [202]
  -> PR31 [203-209] -> PR32 [210-212] -> PR31 [213-214] -> PR32 [215] -> PR30 [216-217]
  -> PR33 [218] -> PR30 [219-222] -> PR33 [223] -> PR30 [224-225] -> PR31 [226-229] -> PR30 [230]
  -> PR33 [231-234] -> PR28 [235] -> PR30 [236] -> PR33 [237-241] -> PR32 [242] -> PR31 [243]
  -> PR33 [244]
  -> 00f9fdac0 (mapped tip)
  -> FileDisk I/O on a virtio-blk queue's thread [245-247]
  -> VP worker ideal-processor hints [248-249]
  -> 9f06ab3be (NVX pin)
```

For upstream review, the [submission plan](plan.md) repacks the commits by how critical they are to
the microVM. By roadmap PR, PR01-PR03, PR05, PR06, PR32, and PR33 can be rebased independently onto
current upstream main; most of the commits of PR01-PR03, PR05, and PR06 were in upstream pull
requests until 2026-12-02, when those were closed. Since 2026-12-07, PR05's 005, PR13's 037 and
040, and PR33's 234 are in open upstream pull requests, and since 2026-12-10, PR30's 154 and PR33's
119; see [Open upstream pull requests](upstream.md#open-upstream-pull-requests). PR04, PR07, and
PR08 have landed, and so have PR13's network queue quiesce contract and FUSE session state, as
microsoft/openvmm#5436 and microsoft/openvmm#5441, and, after the v10.0 fork base, PR09's v10.0
012, PR10's v10.0 016 and 017, and PR11's v10.0 029, as microsoft/openvmm#5404,
microsoft/openvmm#5477, and microsoft/openvmm#5435 and microsoft/openvmm#5438, which the v10.1
rebase dropped, and part of PR30's 158, as microsoft/openvmm#5479, the v10.1 fork base; see [Landed
upstream](upstream.md#landed-upstream). PR09-PR13 form the generic dependency chain shown above,
whose 010 and 024 carry the changes of the open microsoft/openvmm#4872 and microsoft/openvmm#5417.
PR33 precedes PR09 so that PR09 can adapt position 233's lifecycle test to its fallible start and
stop APIs. PR31's fixes of upstream's FUSE, virtio-fs, and lxutil code follow PR13, whose FUSE
session tests several of them extend. The recommended product queue then fans those foundations
into PR15 and keeps PR15-PR26 ordered. PR21's generic enforcement commits can be prepared after
PR13, and PR23's protocol and broker commits too, since the peer credentials and user SIDs that
they take from PR03 and PR04 have landed upstream. PR27 can be prepared once PR22 lands; its
generic confinement commit can be submitted independently if preferred. PR28's time ABI and CPU
profiles follow the product stack, whose code from PR10 to PR26 they change, PR29's pinned CPU
profile follows PR28, and PR30's VP state fixes follow PR29, though positions 146, 154, 158, and
160 can go upstream on their own. The fork tail, positions 109-111, 137, and 138, remains outside
the upstream queue. The v6.0 reorganization folded the PR20 and PR12 fixups into the commits that
they fix, the v7.0 reorganization folded the fixups of PR09, PR10, PR13, and PR18-PR20, of two later
commits, and of the v6.1 rebase, and moved the two periodic timer commits that PR10's RTC commit
builds on into PR10, as v10.0 positions 016 and 017, which upstream has since landed together as
microsoft/openvmm#5477, the v8.0 reorganization folded the fixups of PR13 and PR18 and of the v7.1
and v7.2 rebases, the v9.0 reorganization folded the fixups of PR18, PR20, and PR25, of the v8.1
rebase, and of position 392, and the v10.0 reorganization folded the v9.1 rebase's fixups, the
fixups that followed it, and each component's later fixes and features into the commits that
introduced the component, carries the changes of the open upstream pull requests that replace chain
commits, and re-expressed the commits that build on what upstream landed on upstream's designs; see
[The v6.0 reorganization](releases/v6.0.md), [The v7.0 reorganization](releases/v7.0.md), [The v8.0
reorganization](releases/v8.0.md), [The v9.0 reorganization](releases/v9.0.md), and [The v10.0
reorganization](releases/v10.0.md). The v10.1 rebase replayed the chain onto upstream main, dropped
what upstream had landed, and added two fixups at its tip; see [Conflicts of the v10.1
rebase](releases/v10.1.md). The v11.0 reorganization folded the fixup for microsoft/openvmm#5455 and
the commits that followed the v10.1 mapped tip for the NVX time ABI's reference-time mode and CPU
profile work, but the KVM hypervisor CPUID bit, into the commits that they change, chiefly PR28's,
which it split into the `cpu_profile` crate, 115, and the rest, 116, and replayed the chain onto
upstream main, folding its fixes for upstream's changes into the commits that they fix; see [The
v11.0 reorganization](releases/v11.0.md). The v12.0 reorganization dropped v11.0 positions 003, 005,
and 043, which the submission plan had withdrawn, with what later commits added for them, folded
PR28's fixups at v11.0 positions 248 and 249, which followed the v11.0 mapped tip, into 116, and
replayed the chain onto upstream main, resolving each conflict in the commit where it occurs and
adapting each commit that upstream's changes break without one; see [The v12.0
reorganization](releases/v12.0.md).

## Commits after the mapped tip

The NVX pin extends the chain past the mapped tip, position 244, without merges, by 5 commits:
positions 245-247, which microsoft/openvmm#5655 landed, and positions 248-249, which
microsoft/openvmm#5659 proposes, form an optional T3 group in the
[submission plan](plan.md#optional-pr-groups), though they remain unassigned to a numbered roadmap
PR. Positions 248-249 depend on 245-247; the placement change at 248 needs adaptation before it
can apply to upstream main. Position 249 fixes its macOS clippy qualification. The
v12.0 mapping assigned every position up to the mapped tip to a PR. The v12.0 reorganization folded v11.0
positions 248 and 249, PR28's fixups, which followed the v11.0 mapped tip, into 116, and the
remarks of their rows moved into [Where the v11.0 commits
went](releases/v12.0.md#where-the-v110-commits-went). A later pin's commits go in the table below,
unassigned to PRs unless they fix a commit that a PR maps, and this paragraph counts them. [The
v11.0 reorganization](releases/v11.0.md) says where each v10.1 position past the v10.1 mapped tip
went, and [The v10.0 reorganization](releases/v10.0.md) says where each v9.1 position went, among
them positions 127-424, which were here until the v9.1 mapping assigned them to PRs.

| Position | Commit | Topic |
| ---: | --- | --- |
| 245 | `606f32f57` | vmcore: report whether the current thread is a target VP's own (microsoft/openvmm#5655) |
| 246 | `66c87544b` | disk_file: run serialized Windows I/O on a target VP's thread (microsoft/openvmm#5655) |
| 247 | `0cbac6f75` | virtio_blk: grant inline file I/O only to a queue's own disk (microsoft/openvmm#5655) |
| 248 | `3c22c5059` | vmcore: align target-VP worker ideal processors (microsoft/openvmm#5659) |
| 249 | `9f06ab3be` | vmcore: fix macOS clippy qualification (microsoft/openvmm#5659) |

Position 245 adds `vm_task::thread::is_dedicated_thread()`, which reports whether the current thread
is one that `ThreadDriverBackend` dedicates to a driver with a target VP. Position 223 also changes
`vm_task.rs`, but only so that its drivers report why they cannot probe or submit to io-uring, not
the thread-local driver that 245 reads.

Position 246 has `FileDisk` run its I/O inline on such a thread when the kernel serializes the I/O
of its file, as Windows does for a handle opened without `FILE_FLAG_OVERLAPPED`, instead of handing
it to the blocking pool (microsoft/nvx#2756). No earlier chain commit changes `disk_file`. Positions
130 and 132 also change the Guide's storage backend page, but only the decorator row of
`disk_zerofill` and the catalog row of `disk_blob`; 246 changes `FileDisk`'s row and adds a
paragraph after the catalog. Its `Cargo.lock` change adds only `disk_file`'s new dependencies.

Position 247 limits 246 to I/O that a virtio-blk queue polls on its own thread. A thread that a
driver dedicates to a target VP belongs to a device queue, which can serve several disks, as a
storvsp channel or an NVMe queue does, or a striped disk's several files, whose I/O would then run
one at a time. It adds `disk_backend::inline_io`, a grant under which each virtio-blk queue polls
its I/O and which `FileDisk` claims for one file, rewrites the documentation of
`is_dedicated_thread()` and the Guide paragraph that 246 added, and moves `disk_file`'s `vmcore`
dependency, which 246 added, to its tests. Position 130 also changes `disk_backend`'s crate
documentation, but only its table of decorators; 247 adds a sentence before its error model. No
earlier chain commit changes `virtio_blk`'s device or tests. Its `Cargo.lock` change adds only
`disk_backend`'s new dependencies.

Positions 245-247 apply to upstream main at `1f64ee1b6` as they are, and `disk_backend`,
`disk_file`, `virtio_blk`, and `vmcore` type-check on the merged tree for Windows and Linux, so they
can go upstream on their own.

Position 248 records the ideal processor of each VP thread before binding and gives that soft hint
to existing and future target-VP device workers on Windows. It also calls the new driver-source hook
from `openvmm_core` before the VP binds. Positions 223, 245, and 247 also change `vm_task.rs`, but
248 adds a separate hook and Windows-only worker tracking; it does not change their behavior.
Positions 007, 010, 012-013, 029-031, 041-043, 047, 051, 055-056, 060-061, 074, 078-081, 116, 136,
142, and 237 also change `openvmm_core/src/worker/dispatch.rs`; 248 adds the hook before VP binding
without revising those changes. Earlier positions 006, 009, 012, 014, 021, 024, 032, 036, 046,
055-057, 071, 075, 080, 084, 089, 093, 096, 100, 105, 115-116, 129-130, 132, 139-140, 142, 183,
211-212, 215, 218, 223, 239, and 246-247 also change `Cargo.lock`; 248 only adds the Windows
dependency for `vmcore`. Position 248 conflicts with upstream main at `1f64ee1b6` in
`openvmm_core/src/worker/dispatch.rs` and `vm/vmcore/src/vm_task.rs`; it must be adapted and
type-checked on the merged tree before it can go upstream on its own.

Position 249 uses the existing `io` import for the macOS process-wait result type, fixing the
unnecessary-qualification clippy error introduced by position 248 without changing behavior. It
belongs with position 248 and does not resolve that placement change's upstream conflicts.
