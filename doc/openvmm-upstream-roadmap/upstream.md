# Upstream status

[OpenVMM upstream roadmap](README.md)

How the microVM chain stands upstream: the commits that upstream landed, which rebases then dropped
from the chain, the chain's upstream pull requests, and upstream's commits past the fork base.
[Releases](releases/README.md) summarizes what each rebase and reorganization dropped, resolved, and
added. Positions are v12.0 positions, except where a paragraph names another release, in the
paragraph on the v10.1 rebase's drops and the list of the parts of commits that upstream landed,
which count in v10.1, and in the paragraphs on earlier releases' drops and on the history of the
chain's upstream pull requests, which were written before the v10.0 reorganization and count in
v9.1 unless they name another release; [Where the v9.1 commits
went](releases/v10.0.md#where-the-v91-commits-went) and the entries of the [PR pages](prs/README.md)
translate them.

## Landed upstream

| Dropped by | Former position | Fork commit | Roadmap PR | Upstream PR | Upstream commit |
| --- | ---: | --- | --- | --- | --- |
| v10.1 | 012 | `169ebe345` - vmcore: add device input quiesce and resume | PR09 | microsoft/openvmm#5404 | `36212c86b` |
| v10.1 | 016 | `840cc23c6` - vmcore: skip a periodic timer's missed periods at once | PR10 | microsoft/openvmm#5477 | `edb97d58b` |
| v10.1 | 017 | `be5bae85d` - vmcore: start a periodic timer at a given deadline | PR10 | microsoft/openvmm#5477 | `edb97d58b` |
| v10.1 | 029 | `cf9e49f31` - openvmm_helpers: version the snapshot manifest format and bound its decoding | PR11 | microsoft/openvmm#5435 and microsoft/openvmm#5438 | `c1a6edc0f`, `db4271267` |
| v10.0 | 042 | `886c1ae5d` - net_backend: add an endpoint queue quiesce contract | PR13 | microsoft/openvmm#5436 | `bb69b2b9f` |
| v10.0 | 044 | `81ad82744` - net_consomme: quiesce endpoint queues | PR13 | microsoft/openvmm#5436 | `bb69b2b9f` |
| v10.0 | 047 | `19d405213` - fuse: save and restore negotiated session state | PR13 | microsoft/openvmm#5441 | `8d442fc5f` |
| v10.0 | 328 | `fcc6aaea8` - fuse: fail FUSE_INIT when init wants flags the client did not offer | PR31 | microsoft/openvmm#5441, which supersedes it | `8d442fc5f` |
| v10.0 | 356 | `f91821ef4` - fuse: adopt a FUSE_INIT negotiation only once its reply is sent | PR31 | microsoft/openvmm#5441, which supersedes it | `8d442fc5f` |
| v10.0 | 366 | `d75ba91d2` - fuse: let FUSE_INIT negotiate only once a session has ended | PR31 | microsoft/openvmm#5441, which supersedes it | `8d442fc5f` |
| v10.0 | 367 | `ff9f2f8ea` - fuse: call destroy after an init that the session does not adopt | PR31 | microsoft/openvmm#5441, which supersedes it | `8d442fc5f` |
| v10.0 | 368 | `44db9880d` - fuse: say which FUSE_INIT waits for the end of a session | PR31 | microsoft/openvmm#5441, which supersedes it | `8d442fc5f` |
| v9.1 | 369 | `af43cb1cd` - virt_support_apic: select a reserved DFR model by bit 31 | - | microsoft/openvmm#5247, which supersedes it | `bc63a6d0a` |
| v9.1 | 393 | `f37798e56` - lxutil: close the descriptor when fdopendir fails in DirectoryEnumerator::new | - | microsoft/openvmm#5291 | `06c5d08bf` |
| v9.1 | 397 | `7546c09ca` - flowey: refresh latest OpenHCL release baseline (#5324) | - | microsoft/openvmm#5324 | `1fac079a2` |
| v7.2 | 317 | `2a5e77698` - pal_async: treat disconnected pipe event query as EOF | - | microsoft/openvmm#5160 | `0474df224` |
| v6.1 | 002 | `707747c16` - flowey: distinguish native Windows and WSL nextest paths | PR01 | microsoft/openvmm#4595 | `5d3ab02f0` |
| v6.1 | 008 | `299a04d4f` - pal: query Unix socket peer credentials | PR03 | microsoft/openvmm#4591 | `42d4fe619` |
| v6.1 | 009 | `a0e70d99e` - pal: resolve the process token user SID | PR04 | microsoft/openvmm#4604 | `6937acefb` |
| v6.1 | 014 | `5ed5f7a22` - serial_socket: keep Windows named-pipe listeners reconnectable | PR06 | microsoft/openvmm#4609 | `f5ef11b8a` |
| v6.1 | 051 | `6cea1ae18` - loader: let static ELF loading reuse a caller buffer | PR14 | microsoft/openvmm#4554, which supersedes it | `e4728b7f4` |
| v6.1 | 052 | `4ccef3c27` - loader: add an Intel MP 1.4 table builder | PR14 | microsoft/openvmm#4554 | `e4728b7f4` |
| v6.1 | 053 | `b585c7300` - loader: add firmware-less Linux direct boot with MP tables | PR14 | microsoft/openvmm#4554 | `e4728b7f4` |
| v5.0 | 004 | `6476a457f` - consomme: make TCP window-reopen validation deterministic | PR01 | microsoft/openvmm#4598 | `19485f88e` |
| v5.0 | 017 | `ea1153ef4` - consomme: bound active TCP, UDP, and ICMP flows | PR07 | microsoft/openvmm#4600 | `e89a7e22d` |
| v5.0 | 023 | `0692a461c` - openvmm_core: stop the devices before tearing down the VM | PR09 | microsoft/openvmm#4863, which supersedes it | `0c9697277` |
| v5.0 | 217 | `62b427a38` - serial_socket: report read errors as EOF and drop the connection | PR06 | microsoft/openvmm#4605 | `48e0681e9` |
| v4.0 | 010 | `1a8bc4363` - pal: add handle-relative file access that does not follow reparse points | PR04 | microsoft/openvmm#4593 | `789d51653` |
| v4.0 | 012 | `d25e0e13f` - pal_async: fix named-pipe reconnect and already-connected listen | PR04 | microsoft/openvmm#4585 | `03e8ae741` |
| v4.0 | 016 | `47102941e` - virtio_blk: let stop cancellation win over a ready queue and drain accepted I/O | PR06 | microsoft/openvmm#4835, which supersedes it | `79e67ae36` |
| v4.0 | 017 | `41460f3f7` - virtiofs: make handle and inode ID allocation fallible | PR06 | microsoft/openvmm#4594 | `389e4e57a` |
| v4.0 | 022 | `38998a580` - openvmm_helpers: split the snapshot module without behavior changes | PR08 | microsoft/openvmm#4616 | `0812555fe` |
| v4.0 | 023 | `313b5fe0b` - net_tap: move the transmit path into its own module | PR08 | microsoft/openvmm#4617 | `c696625c6` |
| v4.0 | 024 | `238c6cc96` - net_consomme: move queue transmit processing into a module | PR08 | microsoft/openvmm#4620 | `3bb37a191` |
| v4.0 | 025 | `c1bd1e0a5` - virtio_console: move the direct receive loop into its own module | PR08 | microsoft/openvmm#4621 | `2a17dfdd5` |
| v3.0 | 016 | `f5231b2d2` - chipset: preserve IOAPIC line levels across restore | PR06 | microsoft/openvmm#4583 | `db4331e53` |
| v2.4 | 003 | `0213cf65d` - flowey: skip reinstalling an identical, possibly running cargo-nextest binary | PR01 | microsoft/openvmm#4608 | `03a2fc597` |
| v2.4 | 005 | `a91dc86fb` - lxutil: tolerate inherited extended attributes in tests | PR01 | microsoft/openvmm#4587 | `a1d71b899` |
| v2.4 | 009 | `15a895dd8` - sparse_mmap: add private copy-on-write file views | PR02 | microsoft/openvmm#4557 | `d8acf2a7c` |
| v2.4 | 012 | `4a7ab405c` - pal: add Unix extent cloning and sparse-extent seeking | PR03 | microsoft/openvmm#4590 | `c62489737` |
| v2.4 | 015 | `074de3406` - pal: add sparse-file range queries, zeroing, and block cloning | PR04 | microsoft/openvmm#4596 | `8f1c36ba5` |
| v2.4 | 017 | `50460c27a` - pal: query named-pipe peers and create protected pipes | PR04 | microsoft/openvmm#4582 | `65db52693` |
| v2.4 | 023 | `938b14343` - chipset: fast-forward periodic PIT counting over long intervals | PR06 | microsoft/openvmm#4586 | `023329997` |
| v2.4 | 030 | `135c503ba` - consomme: cover the pending DNS request limit with a test | PR07 | microsoft/openvmm#4601 | `cd93f761f` |
| v2.4 | 031 | `90734a2ff` - consomme: cover IPv4 fragment rejection with a test | PR07 | microsoft/openvmm#4602 | `3d9cb006a` |
| v2.4 | 036 | `6794f12d0` - openvmm_entry: skip raw console mode when stdin is not a terminal | PR08 | microsoft/openvmm#4606 | `769f2f61f` |
| v2.3 | 074 | `f6e6ff738` - loader_defs: name the boot_params ACPI RSDP field | PR14 | microsoft/openvmm#4661 | `8beae2961` |
| v2.2 | 002 | `607e6c6a2` - nextest: scope a longer budget to the exhaustive ring-buffer loom test | PR01 | microsoft/openvmm#4584 | `9501bb481` |
| v2.2 | 017 | `c61d77644` - pal: create files and directories with explicit security descriptors | PR04 | microsoft/openvmm#4599 | `9fbf965c5` |
| v2.2 | 021 | `88865bf90` - virt_mshv: describe SNP guest workarounds without ACI-specific names | PR05 | microsoft/openvmm#4580 | `40cff1268` |
| v2.2 | 022 | `9b3ce6760` - kvm: preserve pending external interrupts across VP-state capture | PR05 | microsoft/openvmm#4522 | `392890680` |
| v2.2 | 029 | `947ae858b` - virtio: make interrupt tests wait for queue completion | PR06 | microsoft/openvmm#4592 | `5b4656a86` |
| v2.2 | 030 | `21c2206c9` - fuse: rate-limit guest-triggerable diagnostics | PR06 | microsoft/openvmm#4581 | `926827446` |
| v2.2 | 035 | `54c5c34cd` - virtio_console: rate-limit worker errors | PR06 | microsoft/openvmm#4614 | `77ce2aeac` |
| v2.2 | 039 | `dd349021e` - openvmm_entry: accept `delay:<ms>:<disk>` disk wrappers | PR08 | microsoft/openvmm#4610 | `6e0e4fdab` |

A former position counts in the branch that the rebase started from: `microvm/v2.1` for the v2.2
rebase, `feature/microvm/release/v2.2` for the v2.3 rebase, `feature/microvm/release/v2.3` for the
v2.4 rebase, `feature/microvm/release/v2.4` for the v3.0 reorganization,
`feature/microvm/release/v3.0` for the v4.0 reorganization, `feature/microvm/dev` at `e1ca353eb`,
whose first 210 commits are those of `feature/microvm/release/v4.0`, for the v5.0 reorganization,
`feature/microvm/dev` at `5ca20ee08`, whose first 220 commits are those of
`feature/microvm/release/v6.0`, for the v6.1 rebase, `feature/microvm/dev` at `30fe00786`, whose
first 316 commits are those of `feature/microvm/release/v7.1`, for the v7.2 rebase,
`feature/microvm/dev` at `7ce90ae35`, whose first 394 commits are those of
`feature/microvm/release/v9.0`, for the v9.1 rebase, `feature/microvm/dev` at `3722322d0`, whose
first 424 commits are those of `feature/microvm/release/v9.1`, for the v10.0 reorganization,
`feature/microvm/release/v10.0` for the v10.1 rebase, `feature/microvm/dev` at `6e007e59e`, whose
first 264 commits are those of `feature/microvm/release/v10.1`, for the v11.0 reorganization, and
`feature/microvm/dev` at `b9b0416df`, whose first 247 commits are those of
`feature/microvm/release/v11.0`, for the v12.0 reorganization; neither of the last two dropped a
commit that upstream landed, and the v12.0 reorganization's drops of commits that the submission
plan withdrew are in [Where the v11.0 commits went](releases/v12.0.md#where-the-v110-commits-went).
microsoft/openvmm#4661 names the `acpi_rsdp_addr` field of `boot_params` exactly as position 074
did, so the v2.3 rebase dropped 074 as empty. microsoft/openvmm#4554 carried it ahead of v6.0
positions 051-053 until it merged.

The v10.1 rebase dropped v10.0 positions 012, 016, 017, and 029, which upstream merged past the
v10.0 fork base. `36212c86b` (microsoft/openvmm#5404) has the patch ID of `3c778473f`, whose change
position 012 carried with both of `state_unit`'s module declarations, `start` and `quiesce`, and the
four unit starts that its tests unwrapped for microsoft/openvmm#4872, which position 011 now
carries. `edb97d58b` (microsoft/openvmm#5477) has the patch ID of positions 016 and 017 together.
`c1a6edc0f` (microsoft/openvmm#5435) bounds `manifest.bin` to 1 MiB and `state.bin` to 256 MiB, and
`db4271267` (microsoft/openvmm#5438) records and checks the format magic, the saved-state schema
version and root type, and the length of `state.bin`, as position 029 did, in its fields 12, 13, 14,
and 8, but at manifest version 1, with the magic `OPENVMM_SNAPSHOT_V1\0`, where 029 raised the
version to 3 and kept reading version 2 manifests. The rebase took upstream's format whole: the
chain's manifest is version 1, with upstream's magic, `validate_header`, and the bounds and names of
its `file` module, and the commits that change the manifest give the chain's fields the numbers that
upstream leaves free, the machine contract 9, the snapshot tier 10, the restore policy 11, and the
consumed configuration sections 15, where v10.0 restarted the manifest at version 2, with the format
magic, the saved-state schema version, and the root type in fields 10-12, and the tier and the
policy in fields 13 and 14. Position 029, v10.0 033, reads `manifest.bin` and `state.bin` through
upstream's bounded `SnapshotFile`, and position 131, v10.0 135, refuses any other version or magic
with `E_SNAPSHOT_VERSION` before it decodes the rest of the manifest. NVX's pin of the rebase has
`nvx`'s reader of a template's manifest read the new numbers; see [Conflicts of the v10.1
rebase](releases/v10.1.md).

The v10.0 reorganization dropped v9.1 positions 042, 044, 047, 328, 356, and 366-368.
microsoft/openvmm#5436 lands the endpoint queue quiesce of 042 and Consomme's quiesce of 044 in a
revised form, in which quiesce is optional: a queue that supports it implements `QueueQuiesce`,
which `Queue::supports_quiesce` returns, an endpoint says whether its queues do through
`Endpoint::supports_queue_quiesce`, and a quiesced queue becomes a `QuiescedQueue`, which takes no
receive buffers until it resumes. v10.0 positions 042 and 044, v9.1 043 and 046, follow it: the TAP
queues implement `QueueQuiesce`, and virtio-net keeps the receive buffers of a quiesced queue and
refuses to build a NIC for save and restore over an endpoint whose queues cannot quiesce.
microsoft/openvmm#5441 lands the FUSE session state of 047 as a `SessionState` enum, with stricter
validation of a restored negotiation, and with its own design of `FUSE_INIT`: the session negotiates
in a `SessionInfo` of the request's own and adopts it only once the reply is sent, calls the file
system's `destroy` when the reply cannot be sent, takes its lock first in `Session::destroy`, keeps
the version and the client's capabilities out of reach of the file system's `init`, and asserts that
`init` wants only offered flags. That covers 356, 366 with the comments of 368, and 367's handling
of a reply that cannot be sent, and asserts where 328 failed `FUSE_INIT` with `EIO`, which OpenVMM's
`VirtioFs::init`, wanting only offered flags, never meets, so the reorganization adopted that design
and dropped the five with their `fuse` tests. v10.0 position 077, v9.1 083, saves its negotiation
from `SessionState` in an unchanged saved state, and takes 367's virtio-fs test for
microsoft/nvx#1900, `init_whose_reply_fails_leaves_no_negotiation_to_save`, which
microsoft/openvmm#5441 passes.

v9.0 positions 369, 393, and 397 were in no roadmap PR. Position 393 cherry-picked
microsoft/openvmm#5291's `7417a033b`, which closes the descriptor that `fdopendir` refuses in
`lxutil`'s Unix `DirectoryEnumerator::new`, and upstream merged it unchanged as `06c5d08bf`.
Position 397 was upstream's `1fac079a2`, cherry-picked before microsoft/openvmm#5324 reached the
fork base so that OpenVMM's VMM test jobs, which NVX requires, could download the latest OpenHCL
release again. The v9.1 base has both, so the v9.1 rebase dropped them, and the regenerated
workflows of positions 122 and 123 take microsoft/openvmm#5324's steps; see [Conflicts of the v9.1
rebase](releases/v9.1.md). microsoft/openvmm#5247 fixes the panic that position 369
fixed, on a guest's write, or a restore, of a reserved model in the xAPIC DFR of
`virt_support_apic`'s local APIC emulator, but ignores such a write, so that the APIC keeps its
model, and restores such a DFR as the flat model, where position 369 selected the model by bit 31
in both, as Hyper-V's APIC does. Their `cluster_mode` and tests conflict, so a rebase keeps one of
the two behaviors: the v9.1 rebase took upstream's and dropped position 369. NVX's microVMs use the
APICs of KVM, MSHV, and WHP itself, which never run that emulator.

v7.1 position 317, which no roadmap PR held, was upstream's `0474df224`, cherry-picked unchanged
so that `pal_async`'s `client_read_completes_when_server_disconnects` passed OpenVMM's
`unit tests [x64-windows]` job, which NVX requires, before microsoft/openvmm#5160 reached the fork
base. The v7.2 base has it, and microsoft/openvmm#5165 adds tests of the same handling there, so
the v7.2 rebase dropped it. No other commit of the chain changes `pal_async`'s pipe code.

The v6.1 rebase took upstream's versions of its drops and adapted the later commits to them.
microsoft/openvmm#4595 is identical to v6.0 position 002, and microsoft/openvmm#4591 adds tests to
v6.0 position 008's `credentials` module of `pal`, whose API the chain uses unchanged.
microsoft/openvmm#4604 resolves the token user SID in `pal::windows::security` itself rather than in
the `user_sid` module of v6.0 position 009, so the fixup at v6.1 position 262, which the v7.0
reorganization folded into positions 105 and 112, calls it there. microsoft/openvmm#4609 returns a
failed write, flush, or close of a Windows named pipe and returns its backend to listening, as v6.0
position 014 did, with reconnection tests of its own in place of 014's, so position 105's call of
`disconnect_current` in 014's test moved into upstream's. microsoft/openvmm#4554 merged the MP table
builder and the firmware-less Linux direct boot of v6.0 positions 052 and 053 after review moved the
boot into `loader::linux::mptable_boot`, rebuilt the table with `zerocopy` from the MP
specification's structures, numbered the I/O APIC after the processors, and loaded the kernel and
initrd through upstream's `load_kernel_and_initrd_x64`, without the buffer reuse that v6.0 position
051 added for it. Position 185's routing of every IOAPIC input moved onto that builder, and the
fixup at v6.1 position 263, which the v7.0 reorganization folded into positions 057 and 178, loads
the microVM through `mptable_boot`; see [Conflicts of the v6.1
rebase](releases/v6.1.md).

microsoft/openvmm#4863 gives devices a consuming teardown. The VM worker's run drains pending
device removals, and its pause stops the state units before the worker tears down the chipset
devices and the partition, which is what v4.0 position 023, which had no upstream pull request,
made it do, so that commit was empty on the new base and the v5.0 reorganization dropped it.

microsoft/openvmm#4835 makes devices answer task-control requests promptly. Its virtio-blk
tests `stop_drains_one_accepted_write_exactly_once` and `stop_preempts_continuously_ready_queue`
cover what v3.0 position 016 made virtio-blk do, so the v4.0 rebase dropped 016, and its pull
request, microsoft/openvmm#4588, was closed. No later commit of the chain changes `virtio_blk`.

microsoft/openvmm#4583 saves each IOAPIC input's last observed level as edge-detector history, as
v2.4 position 016 did, but restores the redirection entries, routes, and input history without
evaluating the inputs, which 016 did. A restored asserted level-triggered input therefore raises
its interrupt when its producer republishes it, when the guest's EOI clears the remote IRR, or
when the guest writes its redirection entry, not during the restore itself.

Upstream merged most of the v2.4 drops after review changes, so the v2.4 rebase took upstream's
versions and adapted the later commits to them. microsoft/openvmm#4557 creates a copy-on-write
mappable without the chain's `executable` flag, and on Windows it refuses to unmap or map over part
of a written copy-on-write view. microsoft/openvmm#4582 answers a pipe's peer process through
`PipeExt::get_pipe_peer_process_id` instead of the chain's `pal::windows::pipe::peer` module, which
also had `is_pipe`. microsoft/openvmm#4586 fast-forwards more counting modes, and
microsoft/openvmm#4606 forwards console input in `repl.rs` instead of the `headless` module, which
position 112 creates for the chain's own use, and ends the run when a stdin that is not a terminal
ends, which position 112 confines to machines other than the microVM. microsoft/openvmm#4587 is
identical to v2.3 position 005.

microsoft/openvmm#4522 fixes the lost-PIC-interrupt bug of v2.1 position 022 in a different way.
Instead of tracking the queued vector in `kvm::VpRunner`, it injects PIC interrupts through the
vCPU's injected-interrupt slot (`KVM_SET_VCPU_EVENTS`), which the existing activity save/restore
already covers. Its saved state has no slot for v2.1 position 022's queued vector: KVM snapshots
from builds with position 022 persist a queued PIC vector as a pending `ExtInt` event. Current
builds reject restoring one with `KvmError::InvalidState`, so recapture KVM snapshots that those
builds captured.

Upstream also landed parts of commits that remain in the chain:

- microsoft/openvmm#4556 (`96647c331`) derives `Clone` for `ProtobufMessage` and `ProtobufAny`.
  Position 004 keeps its subject but now only adds `ProtobufAny::value_len` and checks a clone in
  the round-trip test.
- microsoft/openvmm#4524 (`9cf109547`) adds the generic `PartitionTimeControl` contract, MSHV and
  WHP implementations, and full-VM freeze/thaw lifecycle calls. Position 021 reuses the MSHV
  implementation, through fallible freeze and thaw helpers, instead of private plumbing. Positions
  019-023 keep the exact TSC-frequency exposure, snapshot downtime handling, and restored-vCPU
  synchronization that upstream lacks, and position 082 synchronizes only the VPs that a restore
  creates.
- microsoft/openvmm#4704 (`1c093df84`) adds the architectural `TscDeadline` VP state element, the
  `tsc_deadline` partition capability, and the KVM, MSHV, WHP, and OpenHCL register accessors that
  v2.4 position 038 also added. Position 018 now uses upstream's, so it keeps the `tsc_deadline`
  field of the CPU compatibility contract, the finalized MSHV partition's report of no TSC-deadline
  support, and the LAPIC timer helpers that position 131 deletes in favor of those that position 123
  adds for the time ABI. Upstream compares a restored deadline on partitions that can freeze time,
  as WHP can, whereas the chain never compared it, so the WHP state access of position 022, which
  reads the deadline before the APIC state, discards that read when it restores the deadline.
- microsoft/openvmm#4764 (`29f0adceb`) makes every lxutil volume resolve paths beneath its root
  without following a host symbolic link, as position 114 did for a confined volume, and
  microsoft/openvmm#4783 (`7c92b147e`) rejects unsafe opens. Position 114 now only adds
  `LxVolumeOptions::confine_paths`, which makes a Windows volume create LX symlinks, and runs its
  confinement tests against upstream's implementation. A share therefore needs `openat2`, Linux 5.6
  or later, where the chain fell back to opening each component with `O_NOFOLLOW`.
- microsoft/openvmm#5328 (`8fe608925`) maps guest RAM privately copy-on-write, as position 028 did.
  Position 028 keeps its subject but now only adds its fault accounting to upstream's
  `FileMappingMode` and `MappingBacking::CopyOnWriteFile`; its `SharedMemoryBacking` mode and
  `MappingBacking::is_file_backed` are gone. Only NVX's restore profile reads that accounting, so
  the [submission plan](plan.md#fork-only-commits) keeps 028 in the fork.
- microsoft/openvmm#5329 (`b64eb8903`) opens a snapshot once for both restore paths with an
  `OpenedSnapshot`, which is a narrower form of position 029's, so position 029 keeps its own, which
  reads the manifest and state through microsoft/openvmm#5435's bounded `SnapshotFile`.
- microsoft/openvmm#5366 (`3891e99b0`) adds `GuestRamSource`, which chooses how the VM worker maps
  guest RAM, in place of position 030's `shared_memory_copy_on_write`. Position 030 now passes
  `MapPrivate` for a snapshot restore and keeps its generation handles, and positions 049, 083, and
  160, which took the fixup at v9.1 position 414, adapt the microVM's lazy memory registration and
  the management RPC's microVM launch to it.
- microsoft/openvmm#5297 (`867db505c`) indexes `cache_parameters_cpuid`'s leaf 4 results by their
  subleaf, as position 128 did, reads the L3 level from the cache's own descriptor, as position 132
  did, and saturates the L3 sharing count at 4096, as v9.0 position 379 did. Positions 128 and 132
  take upstream's lines, and position 132 also takes the test of v9.1 position 378, v9.0 379, that
  the count saturates on Intel and AMD.
- microsoft/openvmm#4725 (`66aa5ddd7`) enables each restored MSI-X vector that is enabled, part of
  what position 205 does. Position 205 keeps its restore, which also disables the vectors that are
  masked or not enabled, and its save, which counts the interrupt that a masked vector holds as
  pending, so that the vector's unmask delivers it.
- microsoft/openvmm#5385 (`d7544f9c7`) starts a VM time source that is built while VM time runs at
  the time from which its keeper runs, which fixes the panic that v9.1 position 398 fixed, in the
  same way. Position 252, which takes the place of v9.1 398, carries only the tests of late time
  sources across the keeper's state changes that microsoft/openvmm#5445 proposes.
- microsoft/openvmm#5427 (`549cd1dfb`) reads a KVM vCPU's TSC frequency through
  `kvm::Processor::tsc_frequency()`, which reports an unstable host TSC as unknown, and gives it to
  the partition's `clock_frequencies`. Position 020 now takes it in place of its own ioctl, adds
  CPUID leaf 0x15 only when the frequency is known, and no longer fails partition creation on an
  unstable host TSC.
- microsoft/openvmm#5479 (`00acc9bee`), the fork base, refuses a restored XSAVE area whose
  XSTATE_BV selects a component outside the partition's capabilities, before `virt_kvm`'s VP
  state setter writes it, as position 176 did. Position 176 now runs upstream's `check_xstate_bv`
  before it writes, in place of its own copy, and keeps its checks of the area's lengths and
  layout, its tests of the check, and its KVM test, and positions 186 and 188, which change its
  restore, keep upstream's check.

## Open upstream pull requests

As of 2026-12-19, 11 open pull requests to upstream main propose the changes of chain commits, all
of them opened by the chain's author: nine propose commits of the v12.0 chain, and two,
microsoft/openvmm#5443 and microsoft/openvmm#5444, propose v11.0 positions 003 and 043, which the
v12.0 reorganization dropped. None has an approving review that day, and microsoft/openvmm#5442 has
a review that requests changes.
microsoft/openvmm#4872, which its author reopened on 2026-12-04, carries position 010's rollback of
a partial start, with review changes, and makes `VmRpc::Resume` failable, as v9.1 position 012 did;
position 010 carries its change at `705be3d3f`. On 2026-12-04, its builds, Clippy, and unit tests
passed on every target, and its VMM tests on every target but AMD SNP, a job that failed on upstream
main too; on 2026-11-05, before it was closed, a maintainer commented that it looked good apart from
a needed rebase. Since microsoft/openvmm#5404 merged, it conflicts with upstream main where each
declares its module of `state_unit`, so its rebase keeps both declarations, as position 010 does.
Eight more, which their author marked ready for review on 2026-12-09, propose more of the chain, or
of what it had, for upstream main: microsoft/openvmm#5417, opened on 2026-12-04, the durable staged
publication of snapshots and the long paths of `pal`, whose change position 024 carries as its
first ten commits have it at `24780e874`, and, opened on 2026-12-07, microsoft/openvmm#5446 and
microsoft/openvmm#5445, whose changes at `9344b8480` and `3b8ffb58b` positions 005 and 234 carry,
microsoft/openvmm#5444, whose change at `67a4482b6` v11.0 position 043 carried,
microsoft/openvmm#5443, which proposes v11.0 position 003 for upstream main, where the chain kept
the fork's version, microsoft/openvmm#5439 and microsoft/openvmm#5440, stacked on it, which adapt
position 037's retention of the transmits that TAP cannot take yet, with GDMA's handling of the
sends that TAP refuses, and 037's queue quiesce, and microsoft/openvmm#5442, another implementation
of position 040's tracking of inode aliases, with tests. On 2026-12-09, microsoft/openvmm#5417 was
rebased onto microsoft/openvmm#5435 as `923ff065e`, with an eleventh commit, which moves the
snapshot's file-system operations into `pal`, as a maintainer asked, and which the chain does not
carry, and it now conflicts with microsoft/openvmm#5438. microsoft/openvmm#5440 still carries its
own copy of microsoft/openvmm#5436's contract and Consomme's quiesce, so it conflicts with upstream
main, where microsoft/openvmm#5436 merged.

Four more, opened on 2026-12-10, extract chain commits for upstream main and adapt them to it: the
draft microsoft/openvmm#5478, position 154's saturation of the XSAVE lengths that overflow, with its
tests adapted to upstream's helpers and more tests of its bounds; microsoft/openvmm#5479, position
158's refusal of a restored XSAVE area whose components lie outside the partition's capabilities,
without 158's checks of the area's lengths and layout, which upstream merged that day as
`00acc9bee`, the v10.1 fork base, and on which the v10.1 rebase re-expressed 158;
microsoft/openvmm#5483, position 119's mapping of VM times beyond the host clock, with its tests in
a module of their own, but without the reset of the resumed instant and the part in the time
advance across downtime that the v11.0 reorganization removed from 119, to which its author added
on 2026-12-16 a maintainer's commit that makes the conversion's limits explicit, and on 2026-12-18
a commit, which 119 lacks, that wakes a waiter at once when its new timeout has already expired,
where a deadline nearly half of VM time's range ahead could leave it asleep; and
microsoft/openvmm#5484, v11.0 position 005's bounded flush of file-backed ranges, adapted to the
review of the closed microsoft/openvmm#4558, with a recovery of `trycopy` from in-page I/O errors,
and without 005's ignored timing test. microsoft/openvmm#5484 was closed without merging on
2026-12-18. Neither of the two of them that are still open, microsoft/openvmm#5478 and
microsoft/openvmm#5483, has the patch ID of a chain commit, and nor do microsoft/openvmm#5439,
microsoft/openvmm#5440, and microsoft/openvmm#5442, so the chain keeps its own versions. The
[submission plan](plan.md#wave-0-open-upstream-pull-requests) stacks the chain's other lifecycle
commits on microsoft/openvmm#4872, and lists the open upstream pull requests of other authors that
overlap the chain. On 2026-12-18, it withdrew v11.0 position 005, and the v12.0 reorganization
dropped it, with 003 and 043, which the plan had withdrawn before; see [Where the v11.0 commits
went](releases/v12.0.md#where-the-v110-commits-went).

On 2026-12-08, upstream merged microsoft/openvmm#5436 and microsoft/openvmm#5441, which the chain's
author opened on 2026-12-07, and which land v9.1 positions 042, 044, and 047 in revised forms; see
[Landed upstream](#landed-upstream). After the v10.0 fork base, it merged five more of the chain
author's pull requests: on 2026-12-09, microsoft/openvmm#5404, which its author opened on 2026-12-04
in place of microsoft/openvmm#4626, with v10.0 position 012's input gate, and
microsoft/openvmm#5435, opened on 2026-12-07, and on 2026-12-10, microsoft/openvmm#5477, opened that
day, with the periodic timers of v10.0 positions 016 and 017, microsoft/openvmm#5438, opened on
2026-12-07, which with microsoft/openvmm#5435 lands v10.0 position 029's bounds and format
identification at manifest version 1, and microsoft/openvmm#5479, the v10.1 fork base. The v10.1
rebase dropped the four commits that the first four land; see [Landed upstream](#landed-upstream).

Three pull requests to `feature/microvm/dev` are open too, and the v12.0 reorganization left them
open. microsoft/openvmm#5045, ARM64 microVM cold boot on WHP, and the draft microsoft/openvmm#5096,
an NVIDIA N1X CPU profile, carry five and seven commits on a v9.0 revision of the chain, so each
needs a rebase onto the v12.0 chain before it can merge. The draft microsoft/openvmm#5476, which a
maintainer opened on 2026-12-10 as one commit on the v10.0 pin, `8276c7830`, moves the fallible
setup of virtio queues from a device's start to the guest's DRIVER_OK and to a restore, so that a
device that cannot set up its queues fails those rather than the VM's start, and removes position
142's start confirmation, so it needs a rebase onto the v12.0 chain too; microsoft/nvx#2653 tracks
moving the pin to it. On 2026-12-18, microsoft/openvmm#5603 and microsoft/openvmm#5612 merged as
v11.0 positions 248 and 249, PR28's fixups, which drop the time contract's saved TSC and LAPIC
rates and correct the CLI reference's restore packet fields, and which the v12.0 reorganization
folded into 116. Five others merged on 2026-12-04 and 2026-12-07 as v9.1 positions 425-430, which
the v10.0 reorganization folded or assigned to PRs: microsoft/openvmm#5391 and
microsoft/openvmm#5414 fixed PR21's and PR13's commits, which took their changes, and
microsoft/openvmm#5403, position 242, cherry-picks the open upstream microsoft/openvmm#4267, which
notifies a guest when a packed virtqueue completion passes its armed position, unchanged, so the
rebase after microsoft/openvmm#4267 merges drops it; a maintainer approved microsoft/openvmm#4267 on
2026-12-14, and position 242 still has its patch ID. microsoft/openvmm#5407, position 243, releases
the handle of a FUSE open whose reply cannot be sent, which the [submission
plan](plan.md#wave-2-fixes) puts with PR31's FUSE fixes in PR31:195-200, 214, and 243, and microsoft/openvmm#5424, position
244, keeps OpenVMM's log layer from aborting the process once stderr cannot be written.

Until 2026-12-02, every commit of PR01-PR03, PR05, PR06, and PR09 except positions 001, 003, 004,
and 012 was in an upstream pull request, one commit to each of 10 pull requests, which the table
lists; that day, their author closed all of them without merging, none with an approving review, and
microsoft/openvmm#4937 too. The commits that upstream has merged are under [Landed
upstream](#landed-upstream), and PR04, PR07, and PR08 have landed whole. microsoft/openvmm#4451,
which proposed position 001, was closed without merging, and the remainder of position 004 has not
been proposed. microsoft/openvmm#4615, which proposed position 003, was closed on 2026-11-10, since
a Windows servicing release fixes the WHP behavior that it works around; the chain keeps it. PR14's
remaining commit, position 049, is in no pull request either: microsoft/openvmm#4611, which proposed
it, was closed on 2026-11-10, after review suggested combining it with the commit that needs it.
microsoft/openvmm#4619, microsoft/openvmm#4622, and microsoft/openvmm#4623, which proposed the
fallible unit start, device start, and VM resume of v3.0 positions 026-028, were closed in favor of
microsoft/nvx#1232: position 011 now only rolls back a partial start, v3.0 position 027 is retired,
and position 012's resume stays fallible; see [The v4.0 reorganization](releases/v4.0.md) and [The
device restore contract](device-restore-contract.md). Of PR10-PR13 and PR15-PR33, only PR10, PR11,
PR13, PR30, and PR33 have had upstream pull requests since, those above.

On 2026-11-04, microsoft/nvx#1260 withdrew v4.0 position 021 from PR09, since the deadline of the
snapshot quiesce added no safety: microsoft/openvmm#4625, which proposed its bounded quiesce
transactions, was closed, and the v5.0 reorganization retired the commit and folded the quiesce
without a deadline into the commits that it changes; see [The v5.0
reorganization](releases/v5.0.md). microsoft/openvmm#4872, open from 2026-11-03 until it was
closed, proposed position 011's rollback of a partial start, with review changes that the chain
lacks, apart from its handling of a unit in a terminal state, its teardown after a failed restart,
and its rollback's stop in reverse dependency order, which position 011 carries, since the v7.0
reorganization folded the PR09 fixups at v6.1 positions 234-236 into it.
microsoft/openvmm#4626, which proposed position 014's input gate without a deadline, as the chain
now has it, built on it. So did microsoft/openvmm#4937, a draft from 2026-11-10 until it was closed,
which made `StateUnits::stop` fail instead of panicking when a unit's task has ended, as position
236 does in the chain. Position 236 also adapts the chain's own callers of `StateUnits::stop`, such
as the microVM worker's snapshot quiesce, and makes `VmRpc::Pause` fail where #4937's VM worker
panicked on a failed stop.

On 2026-11-05, microsoft/openvmm#4605 merged as `48e0681e9`, narrowed in review to the read path: a
read error is traced, drops the socket, and is reported as EOF, while writes keep upstream's
handling, which reports a broken pipe as a successful write and keeps the socket. Review settled
disconnect detection in virtio-console instead, with microsoft/openvmm#4778, which every fork base
since v2.4 includes. Position 039, which carried the pull request's first revision and drops the
socket and returns the error on any failed write, therefore has no upstream pull request. The chain
keeps it for output rather than disconnects: a virtio-console with the `Retain` policy of PR13's
position 040 and the portb console of PR15's position 055 keep the guest output written after their
peer leaves only when that write fails, and on Linux a write to an AF_UNIX peer that has closed
fails with `EPIPE`, which upstream's backend reports as successful. Dropping it as
microsoft/openvmm#4605's commit would make `Retain` consoles and portb lose that output on Linux.
The v5.0 reorganization therefore dropped v4.0 position 217, which cherry-picked `48e0681e9` for
PR06, and moved v4.0 position 015 into PR13 as position 039, ahead of the policy that needs it, with
v4.0 position 218, which explains and tests that write handling, folded into it. PR13's position 041
took the test of v4.0 position 219 that a `Retain` console keeps that output for the next peer.

microsoft/openvmm#4609, which v6.0 position 014 carried, had the same split, but its review kept
the write handling: since it merged as `f5ef11b8a` on 2026-11-11, a Windows named pipe returns a
failed write, flush, or close and drops its client, so a `Retain` console on a named pipe keeps
that output too. The v6.1 rebase therefore dropped 014 as landed.

On 2026-11-10, microsoft/openvmm#4553, upstream's SaveVM and RestoreVM for the management RPC, which
proposes no chain commit, merged as `64828d2b5`. It records a snapshot ID in the manifest's field
18, to which it moved the ID from field 8, the chain's `state_size_bytes`, after microsoft/nvx#1210
raised the clash, and it reserves fields 19 and 20 for `compatibility_bundle_digest` and
`memory_artifacts`, all three of which position 226 had kept free. It also changes `write_snapshot`
in the snapshot publication of `openvmm_helpers`, which PR11's positions 029-031 and later chain
commits change. The v6.1 rebase therefore gives the chain's `SnapshotManifest` upstream's
`snapshot_id`, which a microVM capture leaves zero, publishes upstream's snapshots through the
chain's staged publication, and keeps microVMs out of RestoreVM; see [Conflicts of the v6.1
rebase](releases/v6.1.md). NVX's pin of the rebase has `nvx`'s reader of a template's
manifest, which refuses fields that it does not know, accept field 18. Positions 313 and 314 record
the field map that the two manifests share, and refuse a field 18 that is not a GUID of 16 bytes by
its field; see [Remarks on positions 127-424](prs/README.md#remarks-on-positions-127-424).

| Roadmap PR | Positions | Upstream pull requests in position order, all closed on 2026-12-02 |
| --- | ---: | --- |
| PR01 | 002 | microsoft/openvmm#4618 |
| PR02 | v11.0 005 | microsoft/openvmm#4558 |
| PR03 | 004 | microsoft/openvmm#4589 |
| PR05 | 005-007 | microsoft/openvmm#4536, microsoft/openvmm#4607, microsoft/openvmm#4613 |
| PR06 | 009 | microsoft/openvmm#4597 |
| PR09 | 010, 012, 013 | microsoft/openvmm#4872, reopened on 2026-12-04, microsoft/openvmm#4626, replaced by microsoft/openvmm#5404 on 2026-12-04, which merged on 2026-12-09, microsoft/openvmm#4624 |

Stacked pull requests carried their prerequisites' commits: microsoft/openvmm#4613 built on
microsoft/openvmm#4536, and microsoft/openvmm#4626 on microsoft/openvmm#4872. Most of these pull
requests had gained review commits that the fork chain does not carry. When a commit's change
merges upstream, the next rebase should drop the commit, as the `microvm/v2.2`,
`feature/microvm/release/v2.3`, `feature/microvm/release/v2.4`, `feature/microvm/release/v6.1`,
`feature/microvm/release/v7.2`, and `feature/microvm/release/v9.1` rebases and the v3.0, v4.0, and
v5.0 reorganizations dropped the 43 above, and adapt later commits to the merged form.

The v3.0 reorganization folded fixups into positions 005, 008, 009, and 049, and the v4.0
reorganization changed positions 011 and 014, whose pull requests lacked those changes; see [The
v4.0 reorganization](releases/v4.0.md) and [The v3.0
reorganization](releases/v3.0.md). The v5.0 reorganization adapted positions 002, 005, 010,
011, and 014 to upstream main, and folded into position 014 the removal of its input gate's
deadline, which microsoft/openvmm#4626 already lacked; see [The v5.0
reorganization](releases/v5.0.md). The v6.1 rebase adapted position 006 to
microsoft/openvmm#4591; see [Conflicts of the v6.1 rebase](releases/v6.1.md).

## Upstream main past the fork base

As of 2026-12-19, upstream main is `1f64ee1b6` (microsoft/openvmm#5604), the v12.0 fork base, so no
upstream commit is past it.

### Upstream state-unit inventory mismatch

Upstream `state_unit::restore` checks saved unit names against the current machine, but does not
check for current units absent from the snapshot. On upstream main `6c2bea7ca` (2026-12-18), a restore
that added a virtio-rng device to a snapshot saved without one succeeded, but the guest did not
enumerate the device and its state remained at its initial values.
The reverse mismatch, restoring a snapshot with the rng after removing it, failed with
`{virtio-rng-4160745472: unknown unit name}`. Upstream's
[snapshot guide](https://github.com/microsoft/openvmm/blob/6c2bea7cad94556569e65303ed4c8ea07df4f223/Guide/src/user_guide/openvmm/snapshots.md#L109-L148)
documents the added-device case as allowed, although it warns that the device may not be functional.
This is the upstream bug addressed by PR09:012: record and validate the complete state-unit inventory
so that a configuration mismatch is rejected rather than silently restored as a different machine.

Of the 47 commits that upstream main had past the v11.0 base, `2add7be60`, none lands a change of
the chain, so the v12.0 reorganization dropped no commit for that; it dropped v11.0 positions 003,
005, and 043, which the [submission plan](plan.md) had withdrawn, instead. It resolved nine of the
47 in the commits that they conflict with or break without a conflict: `f888eea8f`
(microsoft/openvmm#5244), which has a restore name its kind, the same VM or a clone, through
`--restore path=<DIR>,kind=<same-vm|clone>` in place of `--restore-snapshot <DIR>`, and
`VmWorkerParameters::restore` in place of `saved_state`, which the chain's snapshot restore, the
microVM's command line and management RPC, petri, and their Guide pages meet in 028, 029, 059, 062,
106, 116, 144, and 145 and break without a conflict in 31 more; `79a7c94da`
(microsoft/openvmm#5526), whose `PcieRemovalMode`, which the lines of 041 and 055 meet, takes the
place of the `VmRpc::EjectPcieDevice` and `ForceRemovePcieDevice` that 056's snapshot boundary
refused, and whose `pcie_removals` 144's microVM `Vm` takes; and seven audits of `unsafe` code,
`79aaf2c14` (microsoft/openvmm#5570) of `net_tap`, in `linux_net_bindings`, which 068's persistent
TAP attachments change, `bd96868ec` (microsoft/openvmm#5577) of `consomme`, in 129 and 165,
`d0441cec8` (microsoft/openvmm#5565) of `trycopy`, in 240 and 241, `426a056ea`
(microsoft/openvmm#5593) of `vmcore` and `1f64ee1b6` (microsoft/openvmm#5604) of `pal_async`, in
223, `2067d8deb` (microsoft/openvmm#5583) of `lxutil`, in 112, 227, and 229, and `a6b911825`
(microsoft/openvmm#5611) of `virt_mshv`, in 116. See [Conflicts of the v12.0
rebase](releases/v12.0.md#conflicts-of-the-v120-rebase). The other 38 merged with the chain without
a conflict.

Of the 45 commits that upstream main had past the v10.1 base, `00acc9bee`, none lands a change of
the chain, so the v11.0 reorganization dropped no commit. It resolved ten of the 45 in the commits
that they conflict with or break without a conflict: `962422c20` (microsoft/openvmm#5364), whose
`DiskCliKind::try_from` replaces the `disk_backend_from_proto` through which v11.0 147, now 144,
takes the microVM's sandbox block disks; `0ab7d711f` (microsoft/openvmm#5401), whose virtio-fs
worker per queue, attribute lock, and queue count meet the chain's virtio-fs commits and its
management RPC, where the microVM's fixed file systems refuse any queue count but one; `75c777c23`
(microsoft/openvmm#5490), whose PCIe VMM test builds a `ConsommeHandle` without the chain's fields;
`84c3f9e94` (microsoft/openvmm#4717), whose virtio MSI-X routing meets the chain's virtio restore,
and whose MSI-X restore programs each vector's delivery, which v11.0 190, now 187, did, so it now
only tests it; `4a4e2ee35` (microsoft/openvmm#5495), whose hugetlb test builds `MappingProps`
without the fault statistics that v11.0 029, now 027, makes optional; `3cd803757`
(microsoft/openvmm#4957) in petri's QEMU command tests; `bbdb3c9fb` (microsoft/openvmm#5357), whose
copy-on-write snapshot memory `RestoreVM` keeps beside the chain's snapshot restore; `04288cfe6`
(microsoft/openvmm#5150), whose device control virtio-net keeps beside the chain's saved state and
egress policy; `52ca0a6df` (microsoft/openvmm#5457), whose virtio-mem RAM resizing and RAM plan the
microVM's restore RAM builds on, and whose dynamic RAM a microVM refuses; and `2add7be60`
(microsoft/openvmm#5556) in the imports of v11.0 145, now 142. See [Conflicts of the v11.0
rebase](releases/v11.0.md#conflicts-of-the-v110-rebase). The other 35 merged with the chain without
a conflict.

Of the 21 commits that upstream main had past the v10.0 base, `661fac0b0`, four land changes of the
chain, so the v10.1 rebase dropped the commits that made them: `36212c86b` (microsoft/openvmm#5404),
`edb97d58b` (microsoft/openvmm#5477), and `c1a6edc0f` (microsoft/openvmm#5435) with `db4271267`
(microsoft/openvmm#5438); see [Landed upstream](#landed-upstream). `00acc9bee`
(microsoft/openvmm#5479) lands part of v10.1 position 176, now 158, which the rebase re-expressed on
it. The rebase resolved five of the 21 where they conflict with the chain: `36212c86b`
(microsoft/openvmm#5404) in `state_unit`'s module declarations and its tests, `c1a6edc0f`
(microsoft/openvmm#5435) and `db4271267` (microsoft/openvmm#5438) in the snapshot code of
`openvmm_helpers`, its guide, and `Cargo.lock`, `84bfd8994` (microsoft/openvmm#5405), which deletes
the `upload-petri-results.yml` that v10.1 position 111 restricts, and `00acc9bee`
(microsoft/openvmm#5479) in `virt_kvm`'s VP state and XSAVE restore. It regenerated the workflows of
v10.1 position 112, which took `84bfd8994`'s passing of flowey's values through environment
variables and `8db94f9a8` (microsoft/openvmm#5343)'s monthly OpenVMM CI run. A fixup at its tip
adapts the chain to `1ee207cad` (microsoft/openvmm#5455), whose `VmRpc::ForceRemovePcieDevice`
breaks v10.1 position 058 without a conflict; see [Conflicts of the v10.1
rebase](releases/v10.1.md). The other 13 merged with the chain without a conflict. A second fixup
has OpenHCL's VPCI relay offer a relayed bus's channel only once the bus's unit has started: the
relay of upstream main offers it first, and in OpenVMM CI's Windows VMM tests of the release, a
guest that opened the channel before the unit started aborted OpenHCL, which upstream main's and
v10.0's runs did not show.

Of the 44 commits that upstream main had past the v9.1 base, `adf166954`, two land changes of the
chain, so the v10.0 reorganization dropped the commits that made them, and the five whose
`FUSE_INIT` changes the second's design supersedes: `bb69b2b9f` (microsoft/openvmm#5436) and
`8d442fc5f` (microsoft/openvmm#5441); see [Landed upstream](#landed-upstream). `66aa5ddd7`
(microsoft/openvmm#4725), `d7544f9c7` (microsoft/openvmm#5385), and `549cd1dfb`
(microsoft/openvmm#5427) land parts of commits that stay. The reorganization resolved 16 of the 44
in the commits that they conflict with or break without a conflict: `66aa5ddd7`
(microsoft/openvmm#4725), `46845ff41` (microsoft/openvmm#5381), `3de1a1b56`
(microsoft/openvmm#5313), `b8d8e368f` (microsoft/openvmm#5322), `c486e1634`
(microsoft/openvmm#5365), `d7544f9c7` (microsoft/openvmm#5385), `ef6b89ef5`
(microsoft/openvmm#5399), `ca21835a1` (microsoft/openvmm#5370), `549cd1dfb`
(microsoft/openvmm#5427), `6b8519264` (microsoft/openvmm#5382), `581757bde`
(microsoft/openvmm#5415), `12dda04b2` (microsoft/openvmm#5437), `99246270c`
(microsoft/openvmm#5419), `8d442fc5f` (microsoft/openvmm#5441), `bb69b2b9f`
(microsoft/openvmm#5436), and `661fac0b0` (microsoft/openvmm#5410); see [Conflicts of the v10.0
rebase](releases/v10.0.md#conflicts-of-the-v100-rebase). The other 28 merged with the chain without
a conflict.

Of the 66 commits that upstream main had past the v9.0 base, `de11aa1b6`, three land changes of the
chain, so the v9.1 rebase dropped the commits that made them: `06c5d08bf` (microsoft/openvmm#5291)
and `1fac079a2` (microsoft/openvmm#5324), which v9.0 positions 393 and 397 had cherry-picked, and
`bc63a6d0a` (microsoft/openvmm#5247), which supersedes v9.0 position 369; see [Landed
upstream](#landed-upstream). The rebase resolved 14 where they conflict with the chain: `8fe608925`
(microsoft/openvmm#5328), `b64eb8903` (microsoft/openvmm#5329), `3891e99b0`
(microsoft/openvmm#5366), `0f1f0f08d` (microsoft/openvmm#4768), `f504185f0`
(microsoft/openvmm#5321), `d490bf5e6` (microsoft/openvmm#5335), `5486ff022`
(microsoft/openvmm#5369), `1837cbb1e` (microsoft/openvmm#4935), `867db505c`
(microsoft/openvmm#5297), `4c3d69df1` (microsoft/openvmm#5192), `83d89976d`
(microsoft/openvmm#5341), `c70d3e1ea` (microsoft/openvmm#5167), `13996938d`
(microsoft/openvmm#5356), and `adf166954` (microsoft/openvmm#5376). Fixups at its tip adapt the
chain to five of those, microsoft/openvmm#4768, microsoft/openvmm#5321, microsoft/openvmm#5335,
microsoft/openvmm#5366, and microsoft/openvmm#5369, and to six that merge with it without a textual
conflict, `258d54ccb` (microsoft/openvmm#5147), `aaeae0ba9` (microsoft/openvmm#5239), `b7a7381e4`
(microsoft/openvmm#5020), `f851f4883` (microsoft/openvmm#5336), `5b878d6ef`
(microsoft/openvmm#5342), and `7752a2fa9` (microsoft/openvmm#5368); see [Conflicts of the v9.1
rebase](releases/v9.1.md). The other 43 merged with the chain without a textual
conflict.

The only commit that upstream main had past the v8.1 base, `2df58398b`, was `de11aa1b6`
(microsoft/openvmm#5292), which updates the firmware dependency in four files that no commit of the
chain changes, so the v9.0 reorganization took it without a conflict. The v8.0 reorganization met
no upstream change at its base, `bf353460f`.

Of the 27 commits that upstream main had past the v7.1 base, `9a875b563`, the v7.2 rebase resolved
`715927303` (microsoft/openvmm#5082), `8538ead65` (microsoft/openvmm#4876), `e5c06b0aa`
(microsoft/openvmm#5002), `e1bf98ef7` (microsoft/openvmm#5159), `78af54a51`
(microsoft/openvmm#5040), and `e692d56c8` (microsoft/openvmm#5164) where they conflict with the
chain, and dropped the chain's backport of `0474df224` (microsoft/openvmm#5160); fixups at its tip
adapted the chain to microsoft/openvmm#4876, `8ee0e98d8` (microsoft/openvmm#5080),
microsoft/openvmm#5002, and microsoft/openvmm#5040, and completed its resolution of
microsoft/openvmm#5082 at position 254, and the v8.0 reorganization folded them into the commits
that they fix; see [Conflicts of the v7.2 rebase](releases/v7.2.md) and [The v8.0
reorganization](releases/v8.0.md). The other 19 merged with the chain without conflicts.
