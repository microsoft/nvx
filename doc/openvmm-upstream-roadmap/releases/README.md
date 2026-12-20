# Releases

[OpenVMM upstream roadmap](../README.md)

Each release moves the microVM chain onto a newer upstream `main` as a new branch of
`microsoft/openvmm`: a rebase, the next minor version, replays the commits, and a reorganization,
the next major version, also folds fixups into the commits that they fix; [Chain
rebases](../../contribute.md#chain-rebases) describes the procedure. Each section below summarizes a
release, newest first, and links to the page that lists its conflicts or says where each fix went.

## v12.0 reorganization

The `feature/microvm/release/v12.0` reorganization moved the 249-commit chain of
`feature/microvm/dev`, through NVX's previous pin `b9b0416df`, from `2add7be60` onto `1f64ee1b6`, 47
upstream commits later, as 244 commits. Upstream had landed none of its changes, so it dropped none
for that. It dropped, as if the chain never had them, the three commits whose rows of the
submission plan's withdrawals asked for it: v11.0 003, the WHP boot from PCIe NVMe; v11.0 005, the
bounded flush of file-backed mappings, so that a capture flushes only the RAM handle; and v11.0
043, the MADT overrides for level-triggered IRQs, whose test moved into 139, which leaves PR14
without a commit. It kept the other withdrawn commits, 001, 002, 005, and 234, and folded PR28's two
fixups past the v11.0 mapped tip, which drop the time contract's saved TSC and LAPIC rates and
correct the CLI reference's restore packet fields, into 116. Replaying the chain had conflicts at
19 positions, most of them with microsoft/openvmm#5244, which has a restore name its kind, the same
VM or a clone, and with upstream's audits of `unsafe` code, and 38 commits took adaptations to
microsoft/openvmm#5244 and microsoft/openvmm#5526, which broke them without a conflict: the microVM
restores through `--restore path=<DIR>,kind=<same-vm|clone>`, the same way for either kind; [The
v12.0 reorganization](v12.0.md) says where each v11.0 commit that does not start one of its own
went and lists them. It changes behavior, so it claims neither tree nor patch equivalence with
`b9b0416df`. Each of its commits builds and passes the format and lint checks on x86_64 Linux and
Windows, and at its head Clippy, the unit tests of the packages that it changes, and the microVM
VMM tests on WHP pass, as do NVX's microVM scenarios on WHP and on KVM, under WSL 2, and OpenVMM
CI's run of the release passes the six jobs that NVX requires.

## v11.0 reorganization

The `feature/microvm/release/v11.0` reorganization moved the 291-commit chain of
`feature/microvm/dev`, through NVX's previous pin `6e007e59e`, from `00acc9bee` onto `2add7be60`, 45
upstream commits later, as 247 commits. Upstream had landed none of its changes, so it dropped none.
Four cleanups finished the restart of the microVM's formats at their first versions, with no
compatibility with the fork's earlier formats: the time contract lost its raw-TSC fields and numbers
its fields 1-11, the restore packet's header lost its reserved word and has 20 bytes, and the CPU
profile record and `MicrovmSnapshotConfig` number their fields contiguously. It folded 45 commits
into others: 27 of the 29 that followed the v10.1 mapped tip, the commits that moved the time ABI to
the Hyper-V reference TSC page and removed its raw-TSC mode and the advance of guest time across a
downtime, mostly into PR28's time ABI commits, with the cleanups, so that PR28 brings up the time
ABI on reference time, and the v10.1 rebase's fixup for microsoft/openvmm#5455 into the commit that
it fixes; PR28's other 16 commits and v10.1 163, whose LAPIC timer change they rewrite, into PR28's
first commit, which it then split into the `cpu_profile` crate, 118, and the time ABI, 119; and
v10.1 014, whose advance of stopped guest time the folds remove. It kept the other two, the
hypervisor CPUID bit and the VPCI relay's fixup, as commits of their own in PR05 and PR09. Replaying
the chain had conflicts at 31 positions, most of them with microsoft/openvmm#5401,
microsoft/openvmm#5357, microsoft/openvmm#5457, and microsoft/openvmm#4717, and 11 commits took the
fixes of upstream changes that broke them without a conflict; [The v11.0 reorganization](v11.0.md)
says where each v10.1 commit went and lists them. It changes behavior, so it claims neither tree nor
patch equivalence with `6e007e59e`. Each of its commits builds and passes the format and lint checks
on x86_64 Linux and Windows, and at its head Clippy, the unit tests of the packages that it changes,
and the microVM VMM tests on WHP pass, as do NVX's microVM scenarios on WHP and on KVM, under WSL 2,
and OpenVMM CI's run of the release passes the six jobs that NVX requires.

## v10.1 rebase

The `feature/microvm/release/v10.1` rebase moved the 266-commit chain of `feature/microvm/dev`,
through NVX's previous pin `8276c7830`, from `661fac0b0` onto `00acc9bee`, 21 upstream commits
later. It dropped v10.0 positions 012, 016, 017, and 029, whose changes upstream merged past the
v10.0 fork base as microsoft/openvmm#5404, microsoft/openvmm#5477, and microsoft/openvmm#5435 and
microsoft/openvmm#5438; [Landed upstream](../upstream.md#landed-upstream) lists them. It took
upstream's snapshot manifest format whole, so the chain's manifest is upstream's version 1, whose
free fields hold the microVM's, where v10.0 restarted it at version 2 with field numbers of its own,
and OpenVMM refuses v10.0's snapshots. It re-expressed position 176, v10.0 180, on
microsoft/openvmm#5479, the new base, which lands its refusal of a restored XSAVE component outside
the partition's capabilities, and resolved conflicts at 26 positions, most of them with
microsoft/openvmm#5435 and microsoft/openvmm#5438 in the snapshot code and with
microsoft/openvmm#5479 in `virt_kvm`. It regenerated position 112's workflows, adapted positions 110
and 145, which build on v10.0 029's manifest without a conflict, to upstream's format, and added two
fixups at its tip: position 263, for microsoft/openvmm#5455, and position 264, which has OpenHCL's
VPCI relay offer a relayed bus's channel only once the bus's unit has started, since a guest that
opened the channel first aborted OpenHCL in OpenVMM CI's Windows VMM tests of the release; [Conflicts
of the v10.1 rebase](v10.1.md) lists them. The chain has 264 commits, each of them signed. Each
commit that a conflict, an adaptation, or a fixup changed passes the format, build, and lint checks
on x86_64 Linux and Windows, those from position 058 on with position 263's change, since
microsoft/openvmm#5455 breaks the build of `openvmm_core` there until that fixup.

## v10.0 reorganization

The `feature/microvm/release/v10.0` reorganization moved the 430-commit chain of
`feature/microvm/dev`, through NVX's previous pin `3722322d0`, from `adf166954` onto `661fac0b0`, 44
upstream commits later, as 266 commits. It folded 157 commits into others: each component's later
fixes and features into the commit that introduced the component, and the v9.1 rebase's fixups and
those that followed it into the commits that they fix, which on the v9.1 base made 274 commits whose
last tree is that of `3722322d0`. It put the changes of open upstream pull requests in place of the
chain commits that they propose: microsoft/openvmm#4872, microsoft/openvmm#5404,
microsoft/openvmm#5417, microsoft/openvmm#5444, microsoft/openvmm#5445, and microsoft/openvmm#5446.
It dropped v9.1 positions 042, 044, and 047, which microsoft/openvmm#5436 and microsoft/openvmm#5441
land in revised forms, and v9.1 positions 328, 356, and 366-368, whose `FUSE_INIT` changes
microsoft/openvmm#5441's design supersedes; [Landed upstream](../upstream.md#landed-upstream) lists
them. It re-expressed positions 042 and 044 on microsoft/openvmm#5436 and position 077 on
microsoft/openvmm#5441, and resolved, at 68 positions, conflicts and upstream changes that broke a
commit without one, most of them with microsoft/openvmm#5382, microsoft/openvmm#5417,
microsoft/openvmm#4872, microsoft/openvmm#5436, and microsoft/openvmm#5427; [The v10.0
reorganization](v10.0.md) says where each v9.1 commit went and lists them. It changes behavior, so
it claims neither tree nor patch equivalence with `3722322d0`. Each of its commits builds and passes
the format and lint checks on x86_64 Linux and Windows. OpenVMM CI's first run found an upstream
`vhost_user_frontend` test whose queue progress 037's restore validation refuses, so 037 adapts that
test. Its second found that microsoft/openvmm#5446's kick of an MSHV VP signals `SIGRTMIN`, which
the chain's race-free `RUN_VP` cancellation no longer handles, so that change moved ahead of the
cancellation, which converts the kick, and the release was published again at `8276c7830`.

## v9.1 rebase

The `feature/microvm/release/v9.1` rebase moved the 409-commit chain of `feature/microvm/dev`,
through NVX's previous pin `7ce90ae35`, from `de11aa1b6` onto `adf166954`, 66 upstream commits
later. It dropped v9.0 positions 393 and 397, whose patches upstream merged unchanged as
microsoft/openvmm#5291 and microsoft/openvmm#5324, and position 369, whose fix of the panic on a
reserved DFR model microsoft/openvmm#5247 supersedes with another behavior; [Landed
upstream](../upstream.md#landed-upstream) lists them. Replaying the remaining 406 commits had
conflicts at 35 positions, most of them with microsoft/openvmm#5328, microsoft/openvmm#5329, and
microsoft/openvmm#5366, which land PR12's positions 032-034 in revised forms, and the generated
workflows of two more needed regenerating; [Conflicts of the v9.1
rebase](v9.1.md) lists them. Eighteen fixups at its tip, positions 407-424,
adapt the chain to upstream changes that no textual conflict exposed. Against `7ce90ae35`, a range
diff finds the patches of 353 commits unchanged and those of 52 changed: the 34 resolved commits
that it pairs, positions 071 and 139, part of whose changes the new base already has, and 16 changed
only in their context. Position 032, which now adds only its fault accounting to upstream's mapping,
pairs with no v9.0 commit. The old and new trees differ.

## v9.0 reorganization

The `feature/microvm/release/v9.0` reorganization moved the 403-commit chain of
`feature/microvm/dev`, through NVX's previous pin `8a41259cf`, from `2df58398b` onto `de11aa1b6`,
one upstream commit later, which updates the firmware dependency and merges with the chain without a
conflict. Upstream had landed none of the chain's commits, so it dropped none. It folded the nine
fixups of the v8.1 line into the commits that they fix: the PR20 fixups at v8.1 positions 375 and
376, the PR25 fixup at 377, and the PR18 fixups at 389, 393, and 396, which pull requests added
after v8.0, the v8.1 rebase's fixups at 400 and 401, and position 403, a fixup of position 402. The
chain has 394 commits, and each of them builds. The tree of its head, `78536a30a`, is the tree of
`8a41259cf` with the changes of `de11aa1b6` and rustfmt's layout of one statement of a test that
position 380 adds; see [The v9.0 reorganization](v9.0.md).

## v8.1 rebase

The `feature/microvm/release/v8.1` rebase replayed all 399 commits of `feature/microvm/dev` at
`ee66d2311` onto `2df58398b`, 13 upstream commits after `bf353460f`. No commits were dropped or
became empty. Seven commits conflicted. v8.1 positions 400 and 401 were test-only fixups for
microsoft/openvmm#5274 and microsoft/openvmm#5243;
see [Conflicts of the v8.1 rebase](v8.1.md). The range diff pairs 387
unchanged patches and 12 changed patches, with two fixups added. The old and new trees differ.

## v8.0 reorganization

The `feature/microvm/release/v8.0` reorganization kept the 370-commit chain of
`feature/microvm/dev`, through NVX's previous pin `09524b79c`, on `bf353460f`, which upstream main
had not passed, so it dropped no commit and nothing conflicted with upstream. It folded the 15
fixups of the v7.2 line into the commits that they fix, re-expressed for the code that those
commits have: the PR13 and PR18 fixups at v7.2 positions 302, 333, 340, 342, 345, 347, 349, 351,
and 365, which pull requests added after v7.0, the v7.1 rebase's fixup at v7.2 position 316, and
the v7.2 rebase's fixups at v7.2 positions 335-339. The tree of its head, `899dcd63f`, differs
from the tree of `09524b79c` only in rustfmt's layout of two `virt_kvm` tests; see
[The v8.0 reorganization](v8.0.md).

## v7.2 rebase

The `feature/microvm/release/v7.2` rebase moved the 335-commit chain of `feature/microvm/dev`,
through NVX's previous pin `30fe00786`, from `9a875b563` onto `bf353460f`, 27 upstream commits
later. It dropped v7.1 position 317, `2a5e77698`, which backported upstream's `0474df224`
(microsoft/openvmm#5160) before upstream landed it; [Landed
upstream](../upstream.md#landed-upstream) lists it. Replaying the remaining 334 commits had
conflicts at 47 positions: 38 with microsoft/openvmm#5082 and one with microsoft/openvmm#5164, which
merge guest-architecture and platform cfgs into `cfg_select!` blocks; seven with
microsoft/openvmm#4876, which impersonates Windows users in virtio-fs, or microsoft/openvmm#5002,
which extends the management RPC's virtio-fs options, one of them, position 223, with
microsoft/openvmm#5082 too; one with microsoft/openvmm#5040, which adds configurable virtio-blk
request queues; and one with microsoft/openvmm#5159, which moves the mirror refresh to Azure
Pipelines; [Conflicts of the v7.2 rebase](v7.2.md) lists them. The patches of 274 replayed commits
are unchanged, and those of 13 more differ only in context. Four fixups at its tip, v7.2 positions
335-338, adapt the chain to microsoft/openvmm#4876, microsoft/openvmm#5080, microsoft/openvmm#5002,
and microsoft/openvmm#5040, which broke it without a textual conflict, and a fifth, v7.2 position
339, completes the resolution of position 254 with microsoft/openvmm#5082.

## v7.1 rebase

The `feature/microvm/release/v7.1` rebase moved the 315-commit chain of `feature/microvm/dev`,
through NVX's previous pin `6e5303f94`, from `e6b458cc0` onto `9a875b563`, 14 upstream commits
later. Upstream had landed none of its commits, so it dropped none, and every commit kept its
position. Replaying the chain conflicted at position 060 with microsoft/openvmm#4941, which boots an
x64 Linux child through a native MSHV root in Petri, and at position 277 with
microsoft/openvmm#4942, which handles MSHV's invalid VP register exits; [Conflicts of the v7.1
rebase](v7.1.md) lists them. Position 007 replayed with new context beside
microsoft/openvmm#4942's error variants, and the other 312 commits replayed with unchanged patches.
A fixup at its tip, v7.1 position 316, adapts the lock file entries that positions 069 and 133 add
to microsoft/openvmm#4941, which no textual conflict exposed.

## v7.0 reorganization

The `feature/microvm/release/v7.0` reorganization moved the 315-commit chain of
`feature/microvm/dev`, through NVX's previous pin `fe61f9cbf`, from `7d90c4104` onto `e6b458cc0`,
eight upstream commits later. Upstream had landed none of its commits, so it dropped none.
Replaying the chain had conflicts at three positions, two with microsoft/openvmm#4862, upstream's
USB command line, and one with microsoft/openvmm#5070, which gates the Patina nightly jobs on a
label, and the generated workflows of one more needed regenerating;
[Conflicts of the v7.0 rebase](v7.0.md#conflicts-of-the-v70-rebase) lists them. No upstream change
broke the chain without a textual conflict. The reorganization then folded the 19 fixups of the v6.1
line into the commits that they fix, moved two `vmcore` timer commits that PR10's RTC fixups need
into PR10, and formatted the `virt_kvm` x86-64 files of six commits, which `cargo fmt` does not
reach; see [The v7.0 reorganization](v7.0.md).

## v6.1 rebase

The `feature/microvm/release/v6.1` rebase moved the 268-commit chain of `feature/microvm/dev`,
through NVX's previous pin `5ca20ee08`, from `ba105dd7f` onto `7d90c4104`, 44 upstream commits
later. It dropped v6.0 positions 002, 008, 009, 014, and 051-053, whose changes upstream had
landed, all but 002 after review changes; [Landed upstream](../upstream.md#landed-upstream) lists
them. Replaying the remaining 261 commits had conflicts at 16 positions, 11 of them with
microsoft/openvmm#4553, upstream's SaveVM and RestoreVM, which changes the snapshot manifest and
publication of PR11, and the generated workflows of one more needed regenerating;
[Conflicts of the v6.1 rebase](v6.1.md) lists them. Eight fixups at its tip,
v6.1 positions 262-269, adapted the chain to upstream changes that no textual conflict exposed. The
patches of 220 replayed commits are unchanged, and those of 25 more differ only in context.

## v6.0 reorganization

The `feature/microvm/release/v6.0` reorganization kept the 223-commit chain of
`feature/microvm/dev`, through NVX's previous pin `3f2ab4c2f`, on `ba105dd7f`, which upstream main
had not passed, so it dropped no commit and nothing conflicted with upstream. It folded the PR20
fixup at v5.1 position 148 into v6.0 position 097 and the PR12 fixup at v5.1 position 221 into
v6.0 positions 035 and 036, combined v5.1 positions 222 and 223 into v6.0 position 220, and
checked that every commit builds; the pin's tree is the tree of `3f2ab4c2f`. See
[The v6.0 reorganization](v6.0.md).

## v5.1 rebase

The `feature/microvm/release/v5.1` rebase moved the 219-commit chain of `feature/microvm/dev`,
through NVX's previous pin `db42fde04`, from `61994293a` onto `ba105dd7f`, nine upstream commits
later. Upstream had landed none of its commits, so it dropped none, and every commit kept its
position. Replaying the chain conflicted only at v5.1 position 183, now position 177, which
[Conflicts of the v5.1 rebase](v5.1.md) lists; the other 218 commits replayed
with unchanged patches, and no upstream change broke the chain without a textual conflict, so the
rebase added no fixups.

## v5.0 reorganization

The `feature/microvm/release/v5.0` reorganization moved the 220-commit chain of
`feature/microvm/dev`, through NVX's previous pin `e1ca353eb`, from `c6d3da0ff` onto `61994293a`,
61 upstream commits later. It dropped v4.0 positions 004, 017, and 217, whose changes upstream had
landed, and v4.0 position 023, whose stop before teardown microsoft/openvmm#4863 supersedes;
[Landed upstream](../upstream.md#landed-upstream) lists them. Replaying the remaining commits had
conflicts at 31 positions, which [Conflicts of the v5.0 rebase](v5.0.md#conflicts-of-the-v50-rebase)
lists, and 15 fixups adapted commits to upstream changes that no textual conflict exposed. The
reorganization then folded those fixups into the commits that they fix, retired PR09's bounded
quiesce transactions of v4.0 position 021, folded the snapshot quiesce without a deadline of v4.0
position 216 and PR13's fixups at v4.0 positions 218 and 219 into the commits that they change, and
fixed what checking each commit found; see [The v5.0 reorganization](v5.0.md).

## v4.0 reorganization

The `feature/microvm/release/v4.0` reorganization moved the 205-commit chain of
`feature/microvm/release/v3.0`, through NVX's previous pin `35e76265f`, from `b2676222b` onto
`c6d3da0ff`, 30 upstream commits later. It dropped v3.0 positions 010, 012, 017, and 022-025,
whose changes upstream had landed, and position 016, whose stop cancellation
microsoft/openvmm#4835 supersedes; [Landed upstream](../upstream.md#landed-upstream) lists them.
Replaying the remaining commits had conflicts at 16 positions, which
[Conflicts of the v4.0 rebase](v4.0.md#conflicts-of-the-v40-rebase) lists, and two fixups adapted
v4.0 positions 017 and 128 to upstream changes that no textual conflict exposed. The
reorganization then retired the fallible device start of v3.0 position 027, folded
microsoft/nvx#1232's awaited device restoration into the chain, and added the ABI restart at v4.0
positions 197-210; see [The v4.0 reorganization](v4.0.md).

## v3.0 reorganization

The `feature/microvm/release/v3.0` reorganization moved the chain of
`feature/microvm/release/v2.4` from `27fe0c64f` onto `b2676222b`, two upstream commits later.
Upstream had landed v2.4 position 016 in a revised form as microsoft/openvmm#4583, so the
reorganization dropped it. microsoft/openvmm#4829 makes cancelled `pal_async` event waits
reusable and changes no file of the chain except `Cargo.lock`, where it adds a line that the chain
does not touch. Replaying the remaining 385 commits had no conflicts. The reorganization then
regrouped them into 200 commits without changing the tree: the pin's tree, `652f88f95`, is
the tree of that replay, the rebase of `feature/microvm/release/v2.4` onto `b2676222b` without
position 016; see [The v3.0 reorganization](v3.0.md).

## v2.4 rebase

The `feature/microvm/release/v2.4` rebase moved the 380-commit chain of
`feature/microvm/release/v2.3` from `22c0485be` onto `27fe0c64f`, 76 upstream commits later. It
dropped the ten commits whose changes upstream had landed, v2.3 positions 003, 005, 009, 012,
015, 017, 023, 030, 031, and 036, and resolved conflicts at 45 positions, which
[Conflicts of the v2.4 rebase](v3.0.md#conflicts-of-the-v24-rebase) lists at their v3.0 positions.
It added sixteen fixups at its tip, v2.4 positions 371-386, which adapted the chain to upstream
changes that no textual conflict exposed; the v3.0 reorganization folded them into the commits
that they fix.

## v2.3 rebase

The `feature/microvm/release/v2.3` rebase moved the 334-commit chain of
`feature/microvm/release/v2.2` from `790132851` onto `22c0485be`, 23 upstream commits later. It
dropped position 074, whose change microsoft/openvmm#4661 had landed upstream, resolved seven
commits that conflicted, and added four fixups at its tip, v2.4 positions 324-327, which the
v3.0 reorganization folded too.

## v2.2 rebase

The `microvm/v2.2` rebase moved the 320-commit chain of `microvm/v2.1` from `e1cdbd916` onto
`790132851`, 75 upstream commits later. It dropped the eight fork commits that had landed
upstream in between and adapted the remaining 312 to upstream API changes where they needed it,
which changed the diffs of 50 of them.
