# OpenVMM Upstream Roadmap

`feature/microvm/dev` of `microsoft/openvmm` carries NVX's microVM commits on top of upstream
`main`, and NVX pins a revision of it. This roadmap numbers those commits by position from the fork
base, groups them into the pull requests that it plans for upstream, PR01-PR33, marks the work that
stays fork-only, such as NVX's own snapshot profiling, and records what upstream has landed and each
release of the chain. Its [submission plan](plan.md) repacks the commits by how critical they are to
the microVM, into packs that each go up on upstream main or on as few other packs as they need.
`python3 scripts/openvmm_pin.py check-roadmap` checks its positions and commit IDs against Git, and
[Pin promotion](../contribute.md#pin-promotion) and [Chain rebases](../contribute.md#chain-rebases)
say when it changes.

## Contents

| Page | What it holds |
| --- | --- |
| [Scope](#scope) | The fork base, the mapped tip, NVX's pin, and upstream main, with their positions |
| [Legend](#legend), [submission graph](#pr-dependency-and-submission-graph), and [PR summary](#pr-summary) | The classes of PRs, the order in which the packs go up, and each PR's positions, commits, dependency, and packs |
| [Submission plan](plan.md) | The tiers of criticality, each pack's positions, base, and checks, the packs that upstream landed past the fork base, the commits withdrawn from the upstream plan, the commits that stay in the fork, and the open upstream pull requests that overlap the chain |
| [The microVM chain](chain.md) | The actual branch DAG and the commits after the mapped tip |
| [Roadmap PRs](prs/README.md) | A page for each PR, how to read the mapping's entries, how positions 127-424 were assigned, and the remarks that span PRs |
| [Upstream status](upstream.md) | The commits that landed upstream, the open upstream pull requests, and upstream main past the fork base |
| [Releases](releases/README.md) | Each rebase and reorganization of the chain, with its conflicts and where its fixes went |
| [The device restore contract](device-restore-contract.md) | What a device's restore, start, and stop each do, as the chain implements them |

## Scope

- OpenVMM fork base: `661fac0b00c2cfc8365996592c94a496755b656e`, upstream main on 2026-12-08.
  The v10.0 reorganization moved the chain from `adf1669546b223a394c11237b907bacbd154e4a6`, the fork base of v9.1.
- Mapped fork tip: `8276c7830f4a3b0497b945172d29d3b03de48a6c`, position 266, the head of
  `feature/microvm/release/v10.0`. The graph, PR summary, and exact mapping cover positions
  001-266: the v10.0 mapping kept each commit in the PR of the v9.1 commit that it starts from, and
  assigned positions 264-266, which followed the v9.1 mapped tip as v9.1 positions 426, 427, and
  430, to PR32, PR31, and PR33; see [The v10.0 reorganization](releases/v10.0.md).
- NVX's pinned OpenVMM revision: `8276c7830f4a3b0497b945172d29d3b03de48a6c`, position 266, the mapped tip.
  Positions 001-266 reorganize the v9.1 line through its last NVX pin,
  `3722322d038aed9cedbbbeb8cab7698445458798`, without the three commits that upstream landed and the five
  whose changes upstream's design supersedes, and carry the changes of seven upstream pull requests,
  six of them open and microsoft/openvmm#5404 merged past the fork base; see [Commits after the
  mapped tip](chain.md#commits-after-the-mapped-tip). Eight more open upstream pull requests, opened
  on 2026-12-07 and 2026-12-10, propose positions 003, 005, 042, 139, 176, and 180, or parts of
  them, in forms adapted to upstream main, and another implementation of 045, while the chain keeps
  its own versions; see [Open upstream pull requests](upstream.md#open-upstream-pull-requests).
- Upstream main: `1ee207cad36904325f16e401cad66644b4381480` (2026-12-10), 20 commits past the fork
  base; see [Upstream main past the fork base](upstream.md#upstream-main-past-the-fork-base).

## Legend

| Class | Meaning |
| --- | --- |
| U | Independently upstreamable |
| P | Upstreamable as part of an accepted microVM profile |
| N | NVX product policy; fork-only unless generalized |
| F | Fork-only |

Each pack of the [submission plan](plan.md#criticality) also has a tier: T1 if upstream needs it for
a working, reliable microVM, since without it the microVM cannot capture or restore correctly, or a
guest could exhaust host memory, T2 for another fix, T3 for optional work, and W for a commit
withdrawn from the upstream plan. What serves only NVX's own tooling, such as its snapshot profiling
and benchmarks, is fork-only and in no pack; see [Fork-only commits](plan.md#fork-only-commits).

In the diagram, each node is a pack of the submission plan or a roadmap PR of the microVM profile,
and an arrow leads from what a pack needs to the pack. A pack whose only arrow comes from upstream
main goes up on main alone; one that needs a pack of wave 0 waits for that open pull request, which
stands in for the chain's commits. Blue nodes are critical, green ones fixes, gray ones optional,
purple ones open upstream, amber ones the microVM profile, and red ones withdrawn or fork-only.

## PR Dependency and Submission Graph

```mermaid
flowchart TB
    LB["51 fork commits landed upstream,<br/>and 9 upstream PRs that partly<br/>supersede fork work, in the fork base"]
    LP["S02's 012, S05's 029, and<br/>S09's 016-017, landed upstream<br/>past the fork base"]
    M["Upstream main 1ee207cad"]

    subgraph Open["Wave 0: open upstream pull requests"]
        direction LR
        S01["S01 microsoft/openvmm#4872<br/>011: start rollback,<br/>failable resume"]
    end

    subgraph Main["Wave 1 on upstream main: critical"]
        direction LR
        S03["S03 013<br/>unit inventory"]
        S04["S04 005<br/>mapped-file flush,<br/>005 microsoft/openvmm#5484"]
        S05["S05 028, 030<br/>snapshot publication,<br/>028 microsoft/openvmm#5417"]
        S06["S06 037<br/>virtio device state"]
        S07["S07 042-043<br/>TAP queue quiesce,<br/>042 microsoft/openvmm#5439<br/>and microsoft/openvmm#5440"]
        S08["S08 045<br/>virtio-fs inode aliases,<br/>045 microsoft/openvmm#5442"]
        S09["S09 139<br/>VM time,<br/>139 microsoft/openvmm#5483"]
        S10["S10 168, 176, 180, 182<br/>VP state fixes,<br/>176 microsoft/openvmm#5478,<br/>180 microsoft/openvmm#5479"]
        S11["S11 010, 214<br/>virtio-fs and FUSE bounds"]
    end

    subgraph Stacked["Wave 1 stacked: critical"]
        direction LR
        S12["S12 038<br/>gate through transports"]
        S13["S13 004, 039-041<br/>console persistence"]
        S14["S14 044, 161<br/>virtio-net persistence"]
        S15["S15 033-036, 259<br/>private CoW restore"]
        S16["S16 015<br/>time across downtime"]
        S17["S17 018-019<br/>RTC and PIT state"]
        S18["S18 014<br/>failed stops"]
        S19["S19 162, 209<br/>start confirmation, split first"]
    end

    subgraph Fixes["Wave 2: fixes"]
        direction LR
        S20["S20 008<br/>MSHV RUN_VP"]
        S21["S21 PR31: 8 commits<br/>request checks"]
        S22["S22 216<br/>SETATTR times"]
        S23["S23 PR31: 8 commits<br/>FUSE replies"]
        S24["S24 PR32: 11 commits<br/>chipset fixes"]
        S25["S25 PR33: 8 commits<br/>host fixes"]
        S26["S26 254-255<br/>unit checks"]
        S27["S27 155<br/>device memory"]
        S28["S28 261<br/>VPCI revocation"]
        S30["S30 210, PCI half<br/>INTx held until start"]
    end

    subgraph Optional["Optional"]
        direction LR
        S31["S31 006<br/>descriptor table"]
        S32["S32 009<br/>MSHV BSP after RAM"]
        S33["S33 031<br/>exact RAM handle"]
        S34["S34 160<br/>stalled-unit log"]
        S35["S35 263<br/>fault report"]
    end

    F["Critical packs fan in"]

    subgraph Profile["The microVM profile"]
        direction LR
        P15["PR15"] --> P16["PR16"] --> P17["PR17"] --> P18["PR18"] --> P19["PR19"]
        P19 --> P20["PR20"] --> P21["PR21"] --> P22["PR22"] --> P23["PR23"] --> P24["PR24"]
        P24 --> P25["PR25"] --> P28["PR28"] --> P29["PR29"] --> P30["PR30's<br/>other 43"]
        P22 --> P27["PR27"]
    end

    WD["Withdrawn: 001-003,<br/>007, 046, 256"]
    FO["Fork-only: 027 profiler,<br/>032 fault counters, PR26's 114,<br/>and other commits' profiling"]
    TAIL["Fork-only tail<br/>115-117, 157-158"]

    LB --> M
    LP --> M
    M --> S01
    M --> S03
    M --> S04
    M --> S05
    M --> S06
    M --> S07
    M --> S08
    M --> S09
    M --> S10
    M --> S11
    M --> S20
    M --> S21
    M --> S22
    M --> S24
    M --> S25
    M --> S27
    M --> S30
    M --> S31
    S06 --> S12
    S12 --> S13
    S13 --> S14
    S07 --> S14
    S01 --> S15
    S03 --> S15
    S05 --> S15
    S01 --> S16
    S03 --> S16
    S09 --> S16
    S18 --> S16
    S16 --> S17
    S01 --> S18
    S12 --> S19
    S14 --> S19
    S16 --> S19
    S11 --> S23
    S24 --> S26
    S25 --> S28
    S20 --> S32
    S05 --> S33
    S01 --> S34
    S25 --> S35
    S04 --> F
    S08 --> F
    S10 --> F
    S11 --> F
    S15 --> F
    S17 --> F
    S18 --> F
    S19 --> F
    F --> P15
    P30 --> TAIL

    classDef open fill:#ede9fe,stroke:#7c3aed,color:#111827;
    classDef critical fill:#dbeafe,stroke:#2563eb,color:#111827;
    classDef fix fill:#dcfce7,stroke:#16a34a,color:#111827;
    classDef optional fill:#f3f4f6,stroke:#4b5563,color:#111827;
    classDef profile fill:#fef3c7,stroke:#d97706,color:#111827;
    classDef fork fill:#fee2e2,stroke:#dc2626,color:#111827;

    class LB,LP,M,F optional;
    class S01 open;
    class S03,S04,S05,S06,S07,S08,S09,S10,S11,S12,S13,S14,S15,S16,S17,S18,S19 critical;
    class S20,S21,S22,S23,S24,S25,S26,S27,S28,S30 fix;
    class S31,S32,S33,S34,S35 optional;
    class P15,P16,P17,P18,P19,P20,P21,P22,P23,P24,P25,P27,P28,P29,P30 profile;
    class WD,FO,TAIL fork;
```

## PR summary

Each count is of v10.0 commits, which include the fixups that the v3.0-v9.0 reorganizations folded
into them, and each component's later fixes and features, which the v10.0 reorganization folded
into the commit that introduced the component, with the v9.1 rebase's fixups and the fixups that
followed it; see [The v10.0 reorganization](releases/v10.0.md),
[How positions 127-424 were assigned](prs/README.md#how-positions-127-424-were-assigned),
[The v9.0 reorganization](releases/v9.0.md),
[The v8.0 reorganization](releases/v8.0.md),
[The v7.0 reorganization](releases/v7.0.md),
[The v6.0 reorganization](releases/v6.0.md),
[The v5.0 reorganization](releases/v5.0.md),
[The v4.0 reorganization](releases/v4.0.md), and
[The v3.0 reorganization](releases/v3.0.md). The last column names the packs of the [submission
plan](plan.md) that take each PR's commits, with their tiers; "The microVM profile" marks commits
that stay in the profile's stack, F what stays in the fork, a dash a PR that landed whole, and
"landed past the fork base" the commits that upstream main landed after the fork base, which the
next rebase drops; see [Landed upstream past the fork
base](plan.md#landed-upstream-past-the-fork-base).

| PR | Class | Topic | Actual positions | Actual commit range(s) | Count | Recommended direct dependency | Packs of the submission plan |
| --- | --- | --- | ---: | --- | ---: | --- | --- |
| [PR01](prs/pr01.md) | U | Build and test infrastructure | 001-003 | `412b9cd29..c937a99cb` | 3 | Current upstream | W: 001-003 |
| [PR02](prs/pr02.md) | U | Host primitives: mesh and sparse_mmap | 004-005 | `62e0f7655..f8dc6b46a` | 2 | Current upstream | T1: S04 (005), S13 (004); F: 005's ignored timing test |
| [PR03](prs/pr03.md) | U | Host primitives: PAL on Unix | 006 | `6d24b6de3` | 1 | Current upstream | T3: S31 |
| [PR04](prs/pr04.md) | U | Host primitives: PAL and PAL async on Windows | - | all landed upstream | 0 | Current upstream | - |
| [PR05](prs/pr05.md) | U | Hypervisor backend fixes | 007-009 | `5d4f41157..69bf753a7` | 3 | Current upstream | T2: S20 (008); T3: S32 (009); W: 007 |
| [PR06](prs/pr06.md) | U | Device fixes and hardening | 010 | `2934f93f7` | 1 | Current upstream | T1: S11 |
| [PR07](prs/pr07.md) | U | Consomme resource bounding | - | all landed upstream | 0 | Current upstream | - |
| [PR08](prs/pr08.md) | U | Preparatory refactors | - | all landed upstream | 0 | Current upstream | - |
| [PR09](prs/pr09.md) | U | Fallible VM lifecycle | 011-014, 160 | `2c24e9e1e..d03741d1d`, `a25880b91` | 5 | PR33; adapt 255's lifecycle test to the fallible APIs in 011 and 014 | T1: S01 (011), S03 (013), S18 (014); T3: S34 (160); landed past the fork base: S02 (012) |
| [PR10](prs/pr10.md) | U | Portable CPU and clock state | 015-026 | `f67aaa727..54fa99894` | 12 | PR09 | T1: S16 (015), S17 (018-019); landed past the fork base: S09's 016-017; 020-026 fold into PR28 |
| [PR11](prs/pr11.md) | U | Snapshot publication protocol | 027-031 | `f8885021f..4fd2d3f0b` | 5 | PR10 | T1: S05 (028, 030); T3: S33 (031); F: 027 and the profiling spans of 030 and 031; landed past the fork base: S05's 029 |
| [PR12](prs/pr12.md) | U | Immutable private-CoW restore | 032-036 | `ab4dd6aa2..a28330b91` | 5 | PR10 | T1: S15 (033-036); F: 032, the profiling spans of 034 and 035, and 035's use of 032's counters |
| [PR13](prs/pr13.md) | U | Generic virtio persistence | 037-045, 161-162, 209 | `6a95530c2..5882963c3`, `3c82e96e3..8af813846`, `33b7dbf48` | 12 | PR11 + PR12 | T1: S06 (037), S07 (042-043), S08 (045), S12 (038), S13 (039-041), S14 (044, 161), S19 (162, 209) |
| [PR14](prs/pr14.md) | U | Firmware-less direct boot, loader half | 046 | `9295c25d9` | 1 | Current upstream | W |
| [PR15](prs/pr15.md) | P | microVM machine profile and minimal chipset | 047-055, 159 | `7477bd4a2..95b496de3`, `b742d5abd` | 10 | Foundation fan-in | The microVM profile |
| [PR16](prs/pr16.md) | P | Fixed virtio-MMIO ABI and shared interrupt status | 056-058, 156, 210 | `4f294b333..372b59b2b`, `3de57ad04`, `70bda62e7` | 5 | PR15 | T2: S30 (210's PCI change); the rest with the microVM profile |
| [PR17](prs/pr17.md) | P | microVM snapshot capture and authoritative restore | 059-069, 165 | `755939c2f..d56b82384`, `f46aaecea` | 12 | PR16 | The microVM profile; 064, 066-067, and 069 fold into PR28 |
| [PR18](prs/pr18.md) | P | microVM host attachments and device persistence | 070-079, 140-141, 148 | `6e1a12bae..9c345d388`, `4f9653761..872a6bde8`, `32dcc2d28` | 13 | PR17 | The microVM profile |
| [PR19](prs/pr19.md) | N/P | Sandbox block roles and snapshot tiers | 080-082, 143-144, 151 | `8ba74b76f..be2a3e78d`, `c2e97ce41..8bb271abe`, `47a5ebee5` | 6 | PR18; position 143's PR20-dependent test portions, which v9.1 230 added, move into 086, keeping the tuning checks and ordinary tuning coverage here | The microVM profile |
| [PR20](prs/pr20.md) | P | Restore-time processor and memory activation | 083-089 | `ba89cf168..e18047596` | 7 | PR19 | The microVM profile |
| [PR21](prs/pr21.md) | P/N | Network egress policy and published listeners | 090-095, 145, 149, 153 | `bd1f0b882..f09362799`, `b93ffd888`, `ba3c06c07`, `175503a5d` | 9 | PR20; core can start after PR13 | The microVM profile |
| [PR22](prs/pr22.md) | P | Filesystem access policy and aggregate shares | 096-097, 142, 146-147, 154, 224 | `d4fedfa82..dc3c13519`, `8f1c09649`, `695946f75..b26b31807`, `3b72cfb04`, `0ebdf1827` | 7 | PR21 | The microVM profile |
| [PR23](prs/pr23.md) | N | Authenticated control console | 098-107 | `bc6d7bb1e..7f7f8be4a` | 10 | PR22; protocol/broker can start after PR13 | The microVM profile |
| [PR24](prs/pr24.md) | N | Managed workload and outcome reporting | 108-111 | `3bf375adc..355347384` | 4 | PR23 | The microVM profile |
| [PR25](prs/pr25.md) | P | Management plane | 112-113, 163-164 | `d99b6f80e..1550cf0fa`, `af7b49ebc..257a35e0e` | 4 | PR24 | The microVM profile |
| [PR26](prs/pr26.md) | F | Profiling benchmark | 114 | `c03e1c500` | 1 | PR25 in the current stack; do not submit upstream | F |
| [PR27](prs/pr27.md) | U/P | Safe symlinks for writable microVM shares | 118-119 | `62d5c5a96..2488d59bb` | 2 | PR22; position 118 can land independently | The microVM profile |
| [PR28](prs/pr28.md) | P | NVX time ABI and CPU profiles | 120-136, 257 | `0c6c3d4f6..b0afb53a5`, `1a7dcfd19` | 18 | PR25; fork-only PR26 sits between them in the current stack | The microVM profile |
| [PR29](prs/pr29.md) | P | Pinned CPU profiles | 137 | `dd0736441` | 1 | PR28 | The microVM profile |
| [PR30](prs/pr30.md) | U | VP state save and restore | 138, 166-169, 176-186, 188-208, 238-239, 241-244, 246-247, 252, 258 | `dbeabc4cf`, `66d782f56..4c5fb139e`, `e2dc670cb..031f5b140`, `52a453819..f3a8109cc`, `36e4a0036..3e9271c14`, `1b86f3191..8e83f0eb4`, `d9eed4070..2c5a77ab9`, `1d2be8a74`, `b057cea29` | 47 | PR29; positions 168, 176, 180, and 182 can land independently | T1: S10 (168, 176, 180, 182); the other 43 with the microVM profile |
| [PR31](prs/pr31.md) | U | FUSE, virtio-fs, and lxutil fixes | 213-223, 225-231, 235-236, 248-251, 265 | `388b8d079..f2a9e324a`, `fb012285f..d448bb8dc`, `7b224c1aa..d20f4cddd`, `59ee754ce..08bee18fc`, `18d0e7d50` | 25 | PR13 in the current stack; positions 213-215, 226, 228, 230, 248, 250, and 251 can land independently. Keep the generic fixes and tests here; move 223/225's persistence tests into PR18's 077, 227/231's policy tests into PR22's 142, and 249's confinement tests into PR27's 118. Adapt 225's inode test to the infallible constructor, moving its fallible call into PR22's 224. Move 235's microVM test cases and alias preflight changes into PR18's 075, and its `validate_confined_object` call into PR27's 119 | T1: S11 (214); T2: S21 (213, 215, 226, 228, 230, 248, 250-251), S22 (216), S23 (217-222, 236, 265); the other 7 with the microVM profile |
| [PR32](prs/pr32.md) | U | Chipset and device-model fixes | 170-175, 211-212, 232-234, 237, 264 | `08c1d958e..4ee8033a5`, `f7671db0b..3222dbed4`, `0adac3fdc..40fe7a9b0`, `26461ce2f`, `9819ef3f4` | 13 | Current upstream; the first test of 175, which needs PR15's 159, moves into PR15, and the tests of 171 and 172 meet a test of PR28's 127 only in their file | T2: S24 (all but 175, which goes with PR15, and 264, which backports microsoft/openvmm#4267) |
| [PR33](prs/pr33.md) | U | Host and backend fixes | 139, 150, 152, 155, 187, 240, 245, 253-256, 259-263, 266 | `579616776`, `5e07bac6d`, `766fffd18`, `e9e09f881`, `d117c0ef3`, `fa34cc699`, `acc033bb1`, `4268a4404..078853745`, `89f8a568b..ad2204d09`, `8276c7830` | 17 | Current upstream; 254's change to a test of PR32's 212 moves into that commit. Adapt 255's lifecycle test to upstream's infallible start and stop APIs, moving their result handling into PR09's 011 and 014; 254-256, 259, and 261 otherwise meet chain commits only beside the lines that they change | T1: S09 (139), S15 (259); T2: S25 (150, 152, 187, 240, 245, 253, 260, 262), S26 (254-255), S27 (155), S28 (261); T3: S35 (263); W: 256; not placed yet: 266 |
| [Fork tail](prs/fork-tail.md) | F | CI guards, NVX wire compatibility, and the KVP test | 115-117, 157-158 | `b31249269..0a2a21ca5`, `486ae79df..c79699a9d` | 5 | PR30; do not submit upstream | F |
