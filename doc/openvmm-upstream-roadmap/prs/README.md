# Roadmap PRs

[OpenVMM upstream roadmap](../README.md)

Each PR links to its commits, including those that landed upstream or were retired, and the
remarks on them. The [PR summary](../README.md#pr-summary) gives their positions and dependencies.

## MicroVM critical path

The critical path here is what NVX needs to boot, capture, and restore a microVM reliably, not
the order in which PRs go upstream. A cold boot needs less than a restore. The
[full NVX profile](../plan.md#the-microvm-profile) also needs features such as managed workloads
that a smaller machine could omit. The last column describes design alternatives and their costs,
not necessarily options available today. Deferring an upstream submission alone changes nothing
while the fork carries the code.

The [submission plan](../plan.md#criticality) assigns tiers to groups of PR commits, not whole PRs.
Where a PR mixes critical work with other fixes or optimizations, the table separates them.

| Roadmap PR | What it does | Why it matters to the microVM | Alternative or cost of deferral |
| --- | --- | --- | --- |
| [PR01](pr01.md) | Loads Winsock eagerly on Windows and preserves local test directories. | Build and test support, not part of capture or restore. | Keep the workarounds in the fork. Some Windows builds can fault on first use of Winsock without the first one. |
| [PR02](pr02.md) | Exposes the encoded size of saved device state. | Console restore can reject oversized state before decoding it. | Have the snapshot reader enforce the same size limit before passing the state to the device. |
| [PR03](pr03.md) | Preallocates Linux file descriptor slots within a limit. | Avoids growing the descriptor table during restore. | Let Linux grow it on demand. Restore still works but can take longer. |
| [PR04](pr04.md) | Adds protected Windows pipes, handle-relative file access, and sparse file operations. | Windows needs to identify peers and open the intended snapshot files. | Already upstream. Reuse those primitives rather than maintaining Windows-specific replacements in NVX. |
| [PR05](pr05.md) | Fixes MSHV processor cancellation, delays boot CPU creation, and sets KVM's hypervisor bit. | A missed cancellation can leave a processor blocked. PR28 registers CPUID on the MSHV boot CPU. | Ship the cancellation fix separately. To defer the startup optimization, adapt PR28 to register CPUID on the earlier-created CPU. |
| [PR06](pr06.md) | Limits virtio-fs payload allocations and repeated diagnostics. | Guest requests must not exhaust host memory. | Disable host shares until equivalent limits apply before allocation. Rate-limiting logs alone is insufficient. |
| [PR07](pr07.md) | Bounds active network flows in Consomme. | A guest using this network backend cannot grow the host's flow tables indefinitely. | Already upstream. A replacement backend would need its own limits; a machine without networking needs none. |
| [PR08](pr08.md) | Splits snapshot and I/O code into modules and adjusts CLI and test behavior. | Makes later changes easier to isolate; the module split is not a runtime requirement. | Already upstream. On an older base, adapt the later patches to the original modules. |
| [PR09](pr09.md) | Reports failed starts and stops and rolls back partial starts. | A failed stop must abort capture. A partial start must not look like a successful resume. | Tear down the VM on failure rather than retry. Stall logging can wait; PR12 still uses the saved unit inventory. |
| [PR10](pr10.md) | Saves the real-time clock and interval timer and adds CPU and clock state support. | Resetting timers at restore can change the guest clock or the next interrupt. | Keep timer persistence. Fold the CPU and clock work into PR28 rather than maintaining two time models. |
| [PR11](pr11.md) | Stages and publishes snapshot files as one durable generation. | A restore must not see a partial capture or pair RAM with the wrong device state. | Keep staged publication but copy RAM instead of publishing the original file. Capture takes longer; profiling can stay in the fork. |
| [PR12](pr12.md) | Restores RAM through private copy-on-write mappings and signals readiness. | Each VM can write its own memory without changing the snapshot or another clone. | Copy all RAM into private memory before reporting readiness. This costs startup time and memory per clone. |
| [PR13](pr13.md) | Saves virtio queues and device state, gates input, and confirms device starts. | A resumed guest must not repeat completed I/O, lose buffered data, or run before its devices start. | Reject snapshots with unsupported devices or require the guest to detach them first. Saving RAM alone cannot recover queue progress. |
| [PR14](pr14.md) | Loads Linux directly and builds multiprocessor tables without firmware. | The guest needs to discover CPUs and interrupt routing without ACPI. | Use the upstream loader. A firmware boot would change the machine and boot path; the retired IRQ change is not required. |
| [PR15](pr15.md) | Defines the microVM machine, minimal chipset, topology, and direct boot path. | This is the cold-boot foundation. The guest expects a particular hardware layout and power-off interface. | Boot a standard OpenVMM machine instead, with a different guest hardware contract and incompatible microVM snapshots. |
| [PR16](pr16.md) | Fixes virtio MMIO slots, limits device memory access, and controls interrupt delivery. | Drivers must find the same devices after restore, with valid RAM ranges and no premature interrupts. | A different layout needs matching guest discovery and snapshot changes. The PCI interrupt fix can ship separately. |
| [PR17](pr17.md) | Stops CPUs at the guest's snapshot request and restores the machine described by the snapshot. | CPUs, RAM, and devices must agree on which I/O completed and which configuration to resume. | Cold-boot each instance. A different capture protocol must still freeze configuration and establish one consistent stop point. |
| [PR18](pr18.md) | Reconnects the console, network, and host shares and restores open file state. | The guest retains device and file handles, but the new VM needs fresh, validated host resources. | Limit snapshots to machines without those attachments, or require guest-assisted detach and reconnect. |
| [PR19](pr19.md) | Assigns sandbox disk roles and distinguishes reusable clones from single-use resumes. | Resuming a live checkpoint twice would duplicate an instance's identity and writable scratch state. | Support only blockless snapshots, or enforce disk pairing and a single resume claim in an external controller. |
| [PR20](pr20.md) | Activates CPUs and RAM at restore and gates input during guest repair. | Clones need fresh entropy and identity before accepting input. Resource expansion lets one snapshot serve several sizes. | Use fixed-size snapshots to defer expansion. Tiered restores still need the repair gate and fresh entropy. |
| [PR21](pr21.md) | Enforces network egress rules and publishes selected guest listeners. | A restored sandbox must use the intended network policy before it sends traffic. | Disable networking or enforce equivalent rules outside the VM. Listener publication can wait if inbound access is unnecessary. |
| [PR22](pr22.md) | Combines host files and directories into shares and enforces subtree access rules. | A sandbox must not gain access to denied objects through another name or a restore. | Export only isolated trees with uniform permissions. Reject configurations that require finer restrictions. |
| [PR23](pr23.md) | Authenticates control-console peers and restores the control session. | Managed operations need a trusted host-to-guest channel distinct from boot output. | Run without managed control or supply another authenticated channel. A plain console does not establish peer identity. |
| [PR24](pr24.md) | Runs managed workloads as a non-root user and reports their outcome. | The caller needs the workload result, not just confirmation that the VM stopped. | Use an unmanaged guest and collect results through a separate guest agent, or forgo structured outcomes. |
| [PR25](pr25.md) | Exposes creation, capture, restore, and exit status through management RPCs. | Service clients need the same machine settings and outcomes as command-line launches. | Drive OpenVMM through the CLI. Clients lose the management RPC interface, not the underlying snapshot operation. |
| [PR26](pr26.md) | Benchmarks snapshot publication and private restore. | Measures regressions; no guest operation depends on it. | Keep it in the fork. Dropping it loses a focused performance comparison, not snapshot support. |
| [PR27](pr27.md) | Allows symlink creation on writable shares while confining path access. | Workloads that create links need them without allowing host operations to follow links outside the share. | Refuse symlink creation or use read-only shares. Workloads that create links may fail. |
| [PR28](pr28.md) | Defines the guest reference clock and CPU profiles across backends. | Guest time resumes at capture, and compatible hosts can expose the same CPU despite different clock rates. | A host-specific design would restrict restores to matching CPUs and clock rates and still need to preserve guest time. |
| [PR29](pr29.md) | Lets WHP answer common CPUID queries directly when no CPU profile is active. | Avoids host scheduling delays on eligible VMs. Profiled microVMs still need PR28's CPU answers. | Keep routing CPUID through OpenVMM. This adds exits on eligible WHP guests without changing the pinned CPU contract. |
| [PR30](pr30.md) | Preserves virtual processor registers, halt state, pending events, and extended CPU state. | Dropped interrupts or replayed exceptions can change execution immediately after resume. | Reject unsupported processor states or cold-boot. Keep the independent interrupt and state validation fixes even if broader backend support waits. |
| [PR31](pr31.md) | Validates FUSE requests and replies and fixes file handle and filesystem behavior. | Request lengths must match the available data before allocation. Other fixes protect file operations and restored shares. | Keep allocation checks with PR06 or disable shares. Protocol fixes can land separately from profile-specific tests. |
| [PR32](pr32.md) | Fixes chipset timers, interrupt controller state, I/O ranges, and device wiring. | Most fixes cover edge cases. The profile must reject saved interrupt controller IDs the hardware model cannot represent. | Keep that validation with PR15. Defer unrelated fixes at the cost of incorrect reads, timer drift, or failed device setup in affected cases. |
| [PR33](pr33.md) | Checks memory reads before allocation and fixes host, backend, and device behavior. | An invalid memory read can exhaust the VM worker. The submission plan groups that check with PR12, not the other host fixes. | Keep the bounds check or disable the read operation. Ship other fixes independently; extra fault diagnostics can wait. |
| [Fork tail](fork-tail.md) | Maintains branch CI, management wire compatibility, and a Windows guest test. | CI is not on the guest path, but existing NVX clients depend on the wire tags. | Keep these changes in the fork. Coordinate a client migration before changing the tags. |

## Exact commit-to-PR mapping

Each entry names its position, its commit, and its subject, and then its v11.0 position, where the
v12.0 reorganization moved it, and the notes of the v11.0 mapping's entry for it; "(part)" marks a
commit that split across commits. A v11.0 position counts in `feature/microvm/dev` at `b9b0416df`,
whose first 247 commits are those of `feature/microvm/release/v11.0`. The v12.0 reorganization
dropped v11.0 positions 003, 005, and 043, which the [submission plan](../plan.md) had withdrawn,
and folded v11.0 248 and 249, PR28's fixups, into 116, so v11.0 positions 001 and 002 keep their
numbers, and 004 is 003, 006-042 are 004-040, and 044-247 are 041-244; [Where the v11.0 commits
went](../releases/v12.0.md#where-the-v110-commits-went) says where the others went, and the pages of
PR01, PR02, and PR14 list the dropped commits as retired. The notes that the v12.0 reorganization
wrote count in v12.0 and name a v11.0 position as such. The copied v11.0 notes count as the rest of
this section says.

Each copied v11.0 note names the v10.1 position of the commit that it starts from, the notes of
the v10.1 mapping's entry for that commit, and the v10.1 positions of the other commits that it
folds. They name the v11.0 reorganization's own changes, which it folded too, as v11.0 cleanups
A-D; [The v11.0 reorganization](../releases/v11.0.md#the-v110-reorganization) describes them. A
v10.1 position counts in `feature/microvm/dev` at `6e007e59e`, whose first 264 commits are those of
`feature/microvm/release/v10.1`. The notes that the v11.0 reorganization wrote count in v11.0 and
name a v10.1 position as such. [Where the v10.1 commits
went](../releases/v11.0.md#where-the-v101-commits-went) and the entries translate the copied v10.1
notes, which count as the rest of this section says.

Each copied v10.1 note names its v10.0 position, where the v10.1 rebase moved it, the v9.1 positions
of the commits that it starts from, the notes of the v9.1 mapping's entry for the first of them,
and the v9.1 positions of the other commits that it folds. A v10.0 position counts in
`feature/microvm/release/v10.0`, at `8276c7830`. The v10.1 rebase dropped v10.0 positions 012, 016,
017, and 029, so v10.0 positions 001-011 keep their numbers, and 013-015 are 012-014, 018-028 are
015-025, and 030-266 are 026-262. The notes that the v10.0 reorganization wrote, for the commits
that carry an open upstream pull request's change, that it re-expressed on upstream's designs, or
that it inserted, count in v10.0 and name a v9.1 position as such, and those that the v10.1 rebase
wrote count in v10.1. The notes copied from the v9.1 mapping, and the Remarks of
the PR pages, count in v9.1, as written before the v10.0 reorganization; [Where the v9.1 commits
went](../releases/v10.0.md#where-the-v91-commits-went) and the entries translate them. A v9.1
position counts in `feature/microvm/dev` at `3722322d0`, whose first 424 commits are those of
`feature/microvm/release/v9.1`. The rest of this section says how to read the copied notes, in v9.1
positions.

The notes of each v9.1 entry name its v9.0, v8.1, v8.0, and v7.2 positions only where they differ
from its v9.1 position. Each mapped foundation entry names the v6.1 position of the commit, its v6.0
position, which it had in v5.0 and v5.1 too, the v4.0 position, the v3.0 and v2.4 positions that
v4.0 recorded, and the v2.4, v5.1, v6.1, v7.2, and v8.1 fixups that it folds; "(part)" marks a fixup
that split across commits. Positions 016 and 017, which followed the v6.0 reorganization and the
v6.1 rebase, name their OpenVMM pull request instead of earlier positions.

The notes of positions 127-424, which the v9.1 mapping assigned, also name the v6.1, v6.0, v5.1,
v4.0, v3.0, and v2.4 positions that their commits had. Each of positions 127-181 combines the v2.4
commits that it names, as v3.0 positions 145-160 and 162-200 did, which developed one concept, and
position 215 combines v5.1 positions 222 and 223. Positions 182-186 followed the v3.0
reorganization, positions 187-200 are the ABI restart of the v4.0 reorganization, positions 201-206
followed it, positions 207-213 followed the v5.0 reorganization, positions 214 and 215 the v5.1
rebase, positions 216-253 the v6.0 reorganization, positions 254-296 the v6.1 rebase, positions
297-314 the v7.0 reorganization, positions 315-331 the v7.1 rebase, positions 332-355 the v7.2
rebase, positions 356-391 the v8.0 reorganization, position 392 the v8.1 rebase, and positions
393-406 the v9.0 reorganization, and positions 407-424 are the v9.1 rebase's fixups. Position 425,
past the mapped tip, is a PR21 fixup for 096, and positions 428 and 429 are PR13 fixups for 037 and
046. Through position 368, a commit's v9.0 and v8.1 positions are its own, and each of positions
369-406 is its v9.0 position less the number of v9.0 positions 369, 393, and 397 before it, which
the v9.1 rebase dropped. Through position 301, a commit's v7.2 position is its own, since the v8.0
reorganization folded v7.2 positions 302, 316, 333, 335-340, 342, 345, 347, 349, 351, and 365, and
positions 356-424 have none. Each commit through v7.2 position 316 has the position that it had in
v7.0 and v7.1, and each of v7.2 positions 317-334 is its v7.1 position less one, since the v7.2
rebase dropped v7.1 position 317. Each commit's v6.1 position is its v6.0 position less seven, the
number of commits that the v6.1 rebase dropped before it, its v6.0 position is its v5.1 position
through 147 and one less from v5.1 position 149 on, and positions 297-424 have no position before
v7.0.

From position 182 on, the notes name the pull request through which its commit reached
`feature/microvm/dev`, and those of the v9.1 rebase's fixups the upstream pull request that it
adapts the chain to. An entry that says `fold into` is a fixup of the commits that it names. Another
entry that joins PR01-PR27 or the fork tail names the earlier commits whose lines its commit
changes, and an entry whose commit changes lines of commits of later PRs names those commits, into
which those changes move; see [How positions 127-424 were
assigned](#how-positions-127-424-were-assigned).

A v9.0 position counts in `feature/microvm/dev` at `7ce90ae35`, whose first 394 commits are those of
`feature/microvm/release/v9.0`. A v8.1 position counts in `feature/microvm/dev` at `8a41259cf`,
whose first 401 commits are those of `feature/microvm/release/v8.1`, and a v8.0 position in
`feature/microvm/release/v8.0`, at `ee66d2311`. A v7.2 position counts in `feature/microvm/dev` at
`09524b79c`, whose first 339 commits are those of `feature/microvm/release/v7.2`. A v6.1 position
counts in `feature/microvm/dev` at `fe61f9cbf`, whose first 269 commits are those of
`feature/microvm/release/v6.1`, a v6.0 position in `feature/microvm/dev` at `5ca20ee08`, whose first
220 commits are those of `feature/microvm/release/v6.0`, and a v4.0 position in
`feature/microvm/dev` at `e1ca353eb`, whose first 210 commits are those of
`feature/microvm/release/v4.0`. Landed entries name the commits and positions of the branch that the
rebase started from, `microvm/v2.1`, `feature/microvm/release/v2.2`, `feature/microvm/release/v2.3`,
`feature/microvm/release/v2.4`, `feature/microvm/release/v3.0`, `feature/microvm/dev` at
`e1ca353eb`, `feature/microvm/dev` at `5ca20ee08`, for the v10.0 reorganization,
`feature/microvm/dev` at `3722322d0`, or, for the v10.1 rebase, `feature/microvm/release/v10.0`,
and the counts exclude them. Partial upstream overlap is
called out without striking the remaining fork work, **not upstream** names an upstream pull request
that carried a commit and was closed without merging, **open upstream** an open one that carries its
change, and **landed upstream past the fork base** an upstream commit newer than the fork base that
lands it, so that the next rebase drops the commit; **superseded upstream** names an upstream commit
that covers what a dropped commit did in another way, and **partly landed upstream** one that lands
part of a commit that stays.

## How positions 127-424 were assigned

This section describes the v9.1 mapping, and its positions are v9.1 positions. The v9.1 mapping
assigned the 298 positions after the old mapped tip, position 126, to PRs. It blamed the lines that
each commit removes or changes, on its parent and within the chain, or, for a commit that only adds
lines, the lines beside each addition, to find the chain commits whose code it changes, and it took
from the [remarks on positions 127-424](#remarks-on-positions-127-424) what each commit needs and
whether it can go upstream on its own:

- A commit of a series that adds a subsystem joins the series' new PR. PR28 holds the NVX time ABI
  and the CPU profile mechanism, positions 127-143, and the later commits that change mainly their
  code, such as the restarts of the time ABI and the snapshot manifest; PR29 the pinned CPU
  profiles; PR30 the VP state fixes of `virt`, `vmm_core`, and the hypervisor backends, with the
  debugger's; PR31 the fixes of upstream's `fuse`, `virtiofs`, and `lxutil` code; PR32 those of its
  chipset and device model; and PR33 those of its other host crates.
- Any other commit that changes code that a PR adds folds into that PR: into the PR, latest in
  landing order, that holds at least two and 15% of the chain lines that it changes, or that holds
  any of them when none holds that many, but never into one that lands before code that its remark
  says that it needs, which moved positions 334, 354, 355, 362-364, 370, 381, 385, and 391, whose
  tests or fixes need PR22's positions 160, 164, and 335, from PR18 to PR22. So PR01 and PR09-PR27
  gain 107 commits, and the topics of PR21 and PR22 now name the published listeners and aggregate
  shares that they gain.
- Topic decides where the blame names no PR or follows a file that a commit shares with another
  PR: positions 163, 169, 173, and 174 join PR21, though they change the microVM options that
  PR24's position 115 restructures; position 158 joins PR18 with the second share of position 159,
  which changes it; 185 joins PR15, and 202 PR15 too, ahead of position 203, which removes the
  portb input that it stops using; 205 joins PR09, 209 and 213 PR13, 307 PR13 too, since its
  virtio test needs the start confirmation of 213, and 167 PR18; and position 198, which gives the
  management RPC's microVM fields upstream's numbers, and so changes 107 of the 125 lines of the
  fork tail's position 124, joins PR25, which adds those fields.
- A commit that a remark names as the fix of another commit folds into it, as each of the v9.1
  rebase's fixups folds into the commits that it names. These fixups are positions 275, 298-300,
  302, 306, 311, 333, 334, 336, 339, 340, 347-349, 391, and 407-424, whose DAG steps say `fixup`.
- Positions 180 and 181, which keep upstream's flaky KVP test running in the fork's CI since
  microsoft/openvmm#4803 was closed without merging, join the fork-only tail.

A commit that changes lines of commits of later PRs names them in its [mapping
entry](#exact-commit-to-pr-mapping): when the next reorganization moves it into its PR, its changes
to those lines move into those commits. Position 223, for example, restructures the management
RPC's microVM module after positions 142 and 156 change it, so moving it into PR25 moves its
changes of their lines into PR28 and PR29. Likewise, tests of PR31's positions 329, 331, 338,
352, 361, and 387, of PR32's position 256, and of PR33's position 204 need code of later PRs,
so those dependent portions move into those PRs, as the [PR summary](../README.md#pr-summary) says.
PR31 keeps the generic fixes and tests: position 331's inode test uses the infallible volume
constructor until PR22's position 330 makes it fallible, and position 361's confinement call joins
PR27's position 126. PR19's position 230 similarly keeps its kernel tuning checks and ordinary
tuning tests, adapted to PR19's command-line helper, while its PR20-dependent test portions join
position 092. These are splits for the next reorganization, not extra assignments or changes to
the current positions and counts.

Position 142, which makes the time ABI the only microVM time path, changes or removes 1,812 of the
2,280 lines that PR10's positions 021-027 add, all those of position 021 among them, and 400 of the
402 lines of PR17's position 070. Submitted as they are, PR10 and PR17 would propose the legacy
microVM clock and CPU contracts that PR28 deletes; a reorganization that moves PR28's time ABI ahead
of PR17 can drop them from those positions instead.

## Remarks on positions 127-424

These remarks were written as each of positions 127-424 reached the chain, while the mapped tip was
position 126, and the v9.1 mapping assigned those positions to PRs from them; see [How positions
127-424 were assigned](#how-positions-127-424-were-assigned). Where they say that no PR has or maps
a position yet, or that a position is not yet assigned to a PR, the [exact
mapping](#exact-commit-to-pr-mapping) now gives its PR, and a fix that they fold into a commit once
that commit goes into a PR is now a fixup of the commit's PR. Their positions are v9.1 positions.
The remarks on v9.1 positions 425-430, which followed the v9.1 mapped tip, moved from [the microVM
chain](../chain.md) to the Remarks of PR13, PR21, PR31, PR32, and PR33 when the v10.0 mapping
assigned those positions to PRs or folded them into the commits that they fix, and the v10.0
reorganization folded each fix that the remarks fold into a commit into it; [Where the v9.1 commits
went](../releases/v10.0.md#where-the-v91-commits-went) says where each position went.

The remarks below retain the historical SHAs and review evidence of their original mappings.
The remarks that say whether commits apply to upstream main record what was found on upstream main
when each commit was mapped: the v3.0 reorganization's base, `b2676222b`, for the commits that it
regrouped, and later fork bases, up to `7d90c4104` for v6.1 positions 270-315, for later commits,
and `c0694c4da`, upstream main on 2026-11-16, for positions 297-305, `c4419be15`, upstream main on
2026-11-17, for positions 306-311, `2640ad182`, upstream main later that day, for positions 312-314,
`715927303`, upstream main on 2026-11-18, for positions 315-318, `5cf28492b`, upstream main on
2026-11-19, for positions 319-322, `78af54a51`, upstream main on 2026-11-20, for position 323,
`d83f87209`, upstream main later that day, for position 324, `265f0a73f`, upstream main later still,
for positions 325 and 326, `bf353460f`, upstream main on 2026-11-21 and the fork base of v7.2 and
v8.0, for positions 327-355, `b50d0c979`, upstream main later on 2026-11-23, for position 356,
`5d6ab1cfa`, upstream main later that day, for positions 357-368, `efe0b08df`, upstream main later
still, for positions 369-373, `8d4e03132`, upstream main on 2026-11-24, for positions
374-391, `de11aa1b6`, upstream main on 2026-11-26 and the fork base of v9.0, for positions
392-394, and `c47844ce8`, upstream main on 2026-11-30, for positions 395-406. They name the
positions that the commits have now, but neither the v9.1 rebase on `adf166954`, the v9.0
reorganization on `de11aa1b6`, the v8.1 rebase on `2df58398b`,
the v8.0 reorganization and the v7.2 rebase, both on `bf353460f`, the v7.1 rebase on `9a875b563`,
nor the v7.0 reorganization on `e6b458cc0` checked them again, nor did the v6.1 rebase check the
earlier ones on `7d90c4104`.

The remarks on the positions of one PR are on that PR's page, under Remarks, in position order.
Those below discuss the positions of several PRs.

Some of these commits change mapped work rather than add to it. Position 142 removes the legacy
microVM clock paths, changing files that PR10 and PR17 also change, and makes manifest version 6 the
only snapshot format, changing files that PR11 and PR17 also change. Position 171 changes the
sandbox block attachment of PR19's position 087 and the restore of position 161. Position 173
changes the snapshot network policy and the forward refusal of PR21's position 101 and the snapshot
refusals of position 169. Position 175 changes the dormant-slot restore of PR18's position 085, as
the aggregates of position 164 restricted it. Position 182 removes the `runtime` and `custom`
sandbox block roles that PR19's position 086 adds, with the slots and IRQs that PR16's position 062
places for them and the shared-status words that PR16's position 064 gives them, which stay
unassigned, and the role names and layer counts of PR19's position 087's snapshot capture and
restore. Positions 183 and 184 change the feature masks of the devices that PR16's position 062
places, the console's fall-through among them, and that PR18's positions 077, 078, and 082, PR19's
position 086, and PR23's position 111 give the NIC, the filesystem, the sandbox blocks, and the
consoles and record in the snapshot contract. Position 184 also moves the microVM ABI version of
PR17's position 069 to 3, which PR20's position 090 and PR25's position 119 check. Position 185
extends the MP table builder that microsoft/openvmm#4554 merged in place of v6.0 position 052, its
tests, those of upstream's firmware-less direct boot, and those of PR14's position 049, to route
every IOAPIC input, and passes the microVM's 24 inputs from the loader of PR15's position 057.
Position 186 moves every virtio slot from the ISA IRQ that PR16's position 062 gives it, and the NIC
from the backend-specific IRQ that PR18's position 078 selects, to the IOAPIC input of its window,
which changes the interrupts and discovery tokens that PR17's position 069 records in the snapshot
contract and that the slots of PR18, PR19, and PR23 use. Position 201 extends the portb exit drain
of PR24's position 114 to the relay that copies the boot console of PR16's position 062 to the
terminal, and gives the management RPC's drain of PR25's position 119 no such relay. Position 202
makes the guests of the microVM cold-boot test and portb harness of PR15's position 060, of the
check of PR17's position 075 that an unconfigured snapshot request continues, and of the management
RPC's microVM test of PR25's position 119 run without portb's host input, and removes the harness's
input. Position 203 then removes that input: the receive path of the portb console of PR15's
position 055, which PR20's position 089 shares with the restore records and PR20's position 090
gates, and the console input that PR15's position 059 gives the device on the CLI. Since those reads
also noticed a departed peer of a listening endpoint, position 203 has the device poll the backend
for it instead. Position 205 documents and tests that the input quiesce of PR09's position 014 logs
each unit that has not answered, as the CLI guide now says of a capture. Position 208 adds tests to
the virtio saved-state tests of PR13's position 037, and position 209 extends the restore
descriptions that PR18's position 084 and PR25's position 119 add to the CLI and management RPC
guides, and the restore section of the snapshot guide after the readiness event of PR12's position
035, which PR20's position 090 gates. Position 210 removes the SHA-256 identity of sandbox blocks,
with the whole-file hashing and the verified copy that PR19's position 087 adds, and the
`--snapshot-block-identity` option and default that position 161 adds, whose storage generation
becomes a bound block's only identity. It also has the block contract of position 161 record a
platform capture's layers unbound, which PR19's position 088 did in the capture, and changes
position 171's test of an absent scratch. Position 211 adds a restore-time check of that generation
to position 161's restore. Position 212 changes the failed start that PR13's position 037 gives the
virtio device task, which now keeps the progress of the queues that it stops. Position 213 changes
PR09's position 011, whose start now confirms each unit's start before it starts the unit's
dependents, and PR13's position 037, whose transports now leave a start's answer to that
confirmation instead of taking it in `poll_device`, and replaces one of position 037's tests; it
adds its confirmation next to the input quiesce of PR09's position 014 in the files that position
014 changes, and rewrites position 209's documentation. Position 214 changes the outcome report
publication of PR24's position 117, which on Windows now publishes the report through the
extended-length form of its path, and moves the extended-length encoding that position 204 gives
`pal`'s secure creation into `pal`'s file system module, which both now use. Position 220 removes
the TCP endpoints of microVM consoles, which the CLI guide described: the TCP listener that PR16's
position 062 gives the microVM's virtio console; the TCP client, the checks of loopback addresses
and stable ports, and the `tcp` identities of the boot console's attachment, its restore, and the
snapshot contract of PR17's position 069, which PR18's position 077 adds; the `Tcp` backend kind of
the console attachments of PR13's position 040; and the TCP backends that the management RPC's
restore of PR25's position 119 rebuilds. Position 221 changes the output of the portb console of
PR15's position 055, which dropped the output that it held when a write to its endpoint failed with
an error other than a broken pipe, and whose stop wrote that output to an endpoint without a peer,
which discards it; the sentence of the CLI guide on that output, which PR25's position 120 adds; and
the test endpoint and tests of position 203. Position 222 lets a restore attach a listener to a
disconnected boot console, which the restore of PR18's position 077 kept disconnected: it extends
the restore of the boot console's attachment that position 077 adds and PR23's position 112
generalizes, beside the listener rebinding of PR23's position 113, whose alignment of the machine
contract in the restore check of PR17's position 074 it extends; the disconnect policy that the
virtio console's handle of PR16's position 062 takes from the attachment; the validation of the
console attachments of PR13's position 040, which now accepts a listener that discards output while
disconnected; and the management RPC's restore of PR25's position 119, which now takes the
disconnect policy from the attachment, as the CLI's does. Position 223 replaces the management RPC's
microVM module of position 119, which the fork tail's position 124 and positions 156, 198, 220, and
222 change, with a conversion of a request into the options of the microVM CLI of PR15's position
059, whose launch, capture, and restore it then runs: it adds to the protocol that position 119
extends and position 198 renumbers the fields of the sandbox blocks and tiers of PR19's positions
086-088, of the NIC and policy of PR18's position 078 and PR21's position 101, of a RAM backing
file, which microsoft/openvmm#4553 has since added to the same field for SaveVM, of the share policy
of PR22's position 103 and positions 158, 160, 164, and 165, and of a boot console with no endpoint;
it changes the CLI's configuration builder, which takes portb's endpoint from the RPC, and its
storage builder and network endpoint, which take the microVM's resources; and it removes the exports
and accessors that only position 119's module used, the console restore that positions 220 and 222
changed among them. Position 224 changes the rollback of a failed publication that PR11's position
030 adds and its position 031 extends with the live RAM alias: the cleanup of the staging directory
now removes its manifest first, and a cleanup that cannot prove the manifest gone returns position
031's uncertain outcome, on which the controller of PR17's position 071 terminates the source, where
position 030 let it resume beside a snapshot that restore could open. It also rewords that outcome's
message, the controller's log, and the sentences on a failed publication that position 071 adds to
the snapshot and snapshot format guides. Position 225 changes the manifest's decoding, which PR11's
position 029 bounds and checks and PR12's position 033 moves to the snapshot directory that it
opens: positions 190 and 200 restarted the manifest at version 2 and numbered its fields without
gaps, which gives some fields of earlier formats other types, so restore now decodes the version and
then the magic, each alone, and refuses any other with `E_SNAPSHOT_VERSION` before it decodes the
rest, and the version and magic checks of position 029's header check become helpers that both
share. It also says why in the manifest section of the snapshot format guide, which position 190
rewrote. Position 226 adds a comment to the manifest's fields, which position 200 numbers, and a
sentence to the snapshot format guide's rule for extending the manifest, that keep fields 18-20 for
upstream's SaveVM and RestoreVM, microsoft/openvmm#4553; since the v6.1 rebase, field 18 holds
upstream's `snapshot_id`, and upstream reserves 19 and 20. Position 227 changes the restore-mode
match that position 161 adds to the capture-tier check of PR19's position 088: restore runs that
check before the machine contract's shape check, so the match now refuses a mode that it does not
know with the shape check's error, where it panicked on the assumption that the shape check had
refused the mode. Position 228 lets a platform restore end the restore packet with its clone's
activation record: it defines bit 5 of the packet's flags, which position 188 reserved when it
restarted the packet at version 1, beside the network settings of position 176; adds
`--restore-activation-record`, which the restore preparation of PR17's position 074 reads before any
vCPU runs, only for the platform tier of PR19's position 088, and with the post-restore gate of
PR20's position 090; adds the field that the management RPC's conversion of position 223 turns into
that option, in the protocol that PR25's position 119 extends; and adds a test of the restore packet
that the portb device of PR15's position 055 serves since position 132. Position 229 changes the
no-replace rename of the snapshot publication that PR11's position 030 adds, which renamed without
replacing only in Linux glibc builds and replaced an empty destination directory elsewhere: every
target now renames through `pal`, which the commit gives a no-replace rename on Unix and on Windows,
the latter on the extended-length encoding that position 214 moves into `pal`'s file system module.
It also adds a test beside position 030's test of a destination created after staging, and extends
the snapshot guide's sentence that PR17's position 071 adds. Position 230 changes the platform
tier's check of a snapshot's command line, which PR19's position 088 adds and PR20's position 092,
PR23's position 111, and positions 142 and 163 change: the allowlist of the command line's tokens
also admits a closed set of kernel tuning parameters, and the check refuses a command line that
repeats one of them, after position 092's check of the boot-online processor count. It also extends
the `--snapshot-tier` entry that position 088 adds to the CLI reference. Position 231 changes how
the canonical memory-expansion ranges that PR20's position 094 adds to the machine contract of
PR17's position 069 compute their start, which overflowed for a base RAM of at least 2^64 - 4 GiB,
and adds a test beside position 094's tests of the memory capacity. Position 232 changes the
artifact openers of the snapshot file system module that PR11's position 030 adds, with the
path-based opener and the type check, and its position 031 extends with the directory-relative
opener, through which PR12's position 033 restores: on Unix both now open with `O_NONBLOCK`, so that
position 030's type check refuses a FIFO without waiting for a writer, and then make a regular
file's descriptor blocking again. It also adds tests beside position 030's tests of the module and
position 033's tests of a restore's artifacts, and extends the restore paragraph that PR12's
position 034 adds to the snapshot format guide. Position 233 changes the input gate that PR09's
position 014 adds: the chipset device unit, which changed a device's gate with the device's mutex
closed, as it changes the device's other states, now makes the gate's synchronous part under the
device's ordinary lock and awaits the rest without the device, since the vCPUs run through a gate
change. It changes the gate's methods of `ChangeDeviceState`, the erased chipset devices, and the
remote device proxy, which position 014 adds, and the virtio transports' forwarding of the gate,
which PR13's position 038 adds, and adds tests of the unit, both virtio transports, and the proxy.
Positions 234 and 235 change the snapshot boundary of PR17. Position 234 lets a VMM test be the
snapshot controller: it gives the snapshot-request port's handle in petri, which PR17's position 071
adds without a channel, and petri's launch of the VM worker, which position 067 gives the boundary's
parameters, a boundary's channels, which the petri microVM support of PR15's position 060 keeps for
the test, and adds such a test beside position 060's cold-boot test. Position 235 has the snapshot
quiesce and the boundary's release, which position 067 adds to the VM worker, refuse a VM outside a
boundary and the boundary of a quiesced VM, so that only position 067's rollback runs a quiesced VM
again. It extends the snapshot guide's paragraph on the RPCs that a boundary refuses, which position
071 adds, and adds tests beside position 234's. Position 236 has `StateUnits::stop` fail, rather
than panic, when a unit does not answer, leaving that unit in a new terminal state, and moves the
ordered stop of PR09's position 011's rollback into a module that the stop and the rollback share.
It changes the callers that the chain adds or changes: the restart and the teardown of the VM
worker, which position 011 changes; the snapshot quiesce and boundary of PR17's position 067, whose
quiesce error it extends, the boundary's request filter of position 068, and the VM controller's
capture of position 071; the restore readiness failure of PR12's position 035 and the gate timeout
of PR20's position 090; and, in OpenHCL, the stops of a pause, a save, a restart, and servicing,
beside the start that position 011 makes fallible. It makes `VmRpc::Pause` failable, as position 012
makes `VmRpc::Resume`, and has position 011's tests of a terminal unit check the stop's result.
Position 237 has a reset, a save, a restore, and the time advance of PR10's position 015 fail,
rather than panic, when a unit does not answer, leaving that unit in a terminal state of the
operation, which position 011's check of terminal units then refuses, and adds tests in a new file.
Position 238 adds the PCI counterparts of two MMIO tests to the virtio saved-state tests of PR13's
position 037, which positions 208 and 213 also extend, and corrects the module documentation of the
virtio-net saved-state tests that PR13's position 046 adds, which still described the deferred
restore of device-private state that position 037's rewrite for microsoft/nvx#1232 retired. Position
239 changes the direct-claimed scratch restore that position 161 adds to the paired scratch restore
of PR19's position 087, which hard-linked a checkpoint's scratch into a private directory before the
claim of position 088: the restore now opens the opened generation's scratch for writing through the
snapshot directory that position 033 opens, with a writable variant of that position's
directory-relative openers, which position 232 makes refuse a FIFO without waiting, and carries the
handle in the restore inputs of PR17's position 074 to the sandbox blocks of PR19's position 086,
whose storage builder attaches it through the part of position 087's block attachment that takes an
opened file. It removes position 161's link helper and the path-based opener of a given length that
position 087 adds and only that helper used, replaces position 161's test of the link, extends
position 232's test of the openers, adds tests beside those that position 142 adds to the microVM
restore module, and changes the CLI reference's sentence on direct-claimed scratch, which position
161 adds. Position 242 has the synchronized TSC set of the time ABI backends of positions 128, 129,
and 135 report the host instant from which the TSCs run, which the time ABI restore of position 134
passes, with position 243, to the time advance that PR10's position 015 adds:
`StateUnits::advance_time`, `StateUnit::advance_time`, and `VmTimeKeeper::advance` take that
instant, from which the keeper's next start runs VM time, and the chipset's state unit, whose time
advance position 015 adds, takes it too. Position 243 also has the tests of positions 011, 236, and
237 pass an instant, and extends the snapshot guide's paragraph on the VM-time cut that positions
151 and 196 write. Assigning the later commits therefore means revisiting those PRs, not only
appending new ones.

Position 172, by contrast, changes only `disk_blob`, which upstream main and the fork base have
alike and no other commit of the chain changes, so it can go upstream on its own. Position 177
likewise changes only `guestmem` and the virtio queue's check, and can go upstream on its own;
position 178 builds on the fork's virtio-mmio shared interrupt-status transport, MP-table loader,
and microVM worker. Position 149 changes only `cpu_profile`, the fork's CPU profile crate that the
time ABI series adds, one of its test helpers in `virt_mshv`, and the snapshot guide, so it builds
on that fork-only code. Position 154 changes only the CPU checks of the VM worker's time ABI and the
snapshot guide's description of them. Position 152 changes only the VM time keeper of `vmcore`,
whose `vmtime.rs` upstream main and the fork base have alike, and applies to upstream main as it is,
so it can go upstream on its own. Position 174 changes only how the microVM options bind their
network policy to the NIC's identity and the CLI and Consomme references, so it builds on the
fork-only commits of positions 169 and 173. Position 180 makes the change of microsoft/openvmm#4803
unchanged, and position 181 stages the Server 2025 image for the x64 Linux KVM job, which runs the
test, and excludes the test and its image from the x64 Linux MSHV job, where Server 2025's required
initial reset fails. microsoft/openvmm#4803 was closed without merging, so the chain keeps both
until upstream fixes the test's flakiness. Position 155 moves the time ABI to version 2: it changes
the time ABI backends of KVM, MSHV, and WHP, the portb device's time sample, the restore packet, and
the microVM worker's time-abi unit, all of which the time ABI series added, so it follows that
series upstream. Position 176 changes the tier check of position 173's restore that installs a new
policy and extends restore packet 5 of position 155, so it builds on those fork-only commits.
Position 182 changes only the microVM profile, CLI, and snapshot contract that PR16 and PR19 add,
and their Guide pages, so it does not apply to upstream main and follows those PRs upstream.
Positions 183 and 184 likewise change only the microVM profile, its worker's device configuration,
its snapshot contract, and its management RPC profile, which PR16-PR20, PR23, and PR25 add, and
their Guide pages: replaying them on `b2676222b` conflicts in all nine of their files, so they
follow those PRs upstream. Positions 185 and 186 change the MP-table loader of PR14 and the microVM
profile, worker, CLI, and snapshot contract of PR15-PR19 and PR23, and their Guide pages: replaying
them on `b2676222b` conflicts in 16 of their 17 files, so they follow those PRs upstream. The 17th,
the IOAPIC's `chipset` tests, which position 185 extends with a save and restore of the inputs past
the ISA IRQs, applies to upstream main without conflicts.

Positions 187-200 change only ABIs that the chain introduces: the microVM ABI and boot layout, the
time ABI, its time samples and restore packet, the snapshot manifest and machine contract, the saved
states of virtio-console, virtio-fs, and the RTC, the egress policy digest, the NIC's identity, the
virtio-fs slot, and the management RPC's microVM fields, so they follow the PRs that introduce those
ABIs upstream.

Position 201 changes only the microVM CLI's output drain and host consoles, the anonymous serial
pair that they use, and the CLI guide: replaying it on upstream main, `ba105dd7f`, conflicts in five
of its seven files, four of which upstream main lacks, so it follows those PRs upstream. Positions
202 and 203 change only the microVM portb device, its CLI and test harness, the VMM tests of PR15,
PR17, and PR25, and their Guide pages: replaying them on upstream main conflicts in all nine of
their files, six of which upstream main lacks, so they follow those PRs upstream.

The v7.0 reorganization folded v6.1 positions 234-236, which changed the start rollback and the
terminal state of PR09's position 011 and the time advance of PR10's position 015, into those
positions, and v6.1 positions 240-243 into the PR13, PR18, PR19, and PR20 positions that they
changed, as [The v7.0 reorganization](../releases/v7.0.md) records.

Positions 236 and 237 build on the chain too. Replaying position 236 on upstream main conflicts in
12 of its 20 files, since upstream main lacks, among others, the rollback and terminal states of
position 011, the fallible resume of position 012, and the microVM worker, snapshot boundary, and
controller of PR15 and PR17; its new module and tests and its changes to OpenHCL, the VMRS dump, the
ttrpc server, the VM controller's disk snapshot, and petri apply cleanly. microsoft/openvmm#4937
proposes its change of `StateUnits::stop` for upstream's code, on microsoft/openvmm#4872, so it
follows PR09 upstream. Replaying position 237 conflicts in two of its three files, all but its new
test file: upstream main lacks the terminal state of position 011, which `state_unit`'s `lib.rs`
extends, and the time advance of PR10's position 015, so it follows PR09 and PR10 upstream.
