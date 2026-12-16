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

- OpenVMM fork base: `00acc9bee98c42b8fe1a8ade26c0dcdd15f548e0`, upstream main on 2026-12-10.
  The v10.1 rebase moved the chain from `661fac0b00c2cfc8365996592c94a496755b656e`, the fork base of v10.0.
- Mapped fork tip: `624300d9e5e97be9845bfb034cb900e9402ca993`, position 262, v10.0's mapped tip
  rebased onto the fork base. The graph, PR summary, and exact mapping cover positions 001-262: the
  v10.1 rebase kept each commit in the PR of its v10.0 commit; see [Conflicts of the v10.1
  rebase](releases/v10.1.md).
- NVX's pinned OpenVMM revision: `6e007e59ee93d8e43beb0cfc4baca3b641b83a27`, position 291,
  twenty-nine commits past the mapped tip. microsoft/openvmm#5553 proposes positions 290 and 291,
  which remove the machinery that advanced guest time across a downtime, and are unassigned, on
  `231703cea`, position 289, the head of `feature/microvm/dev`, to which microsoft/openvmm#5528
  landed positions 288 and 289, which make reference time the only microVM time path and remove the
  time ABI's raw-TSC mode, and are unassigned too, on `bddeced59`, position 287, to which
  microsoft/openvmm#5521 landed positions 285-287, which add a test hook that invalidates the
  reference TSC page of the time ABI's reference-time mode and verify the mode, and are unassigned
  too, on `31bfae740`, position 284, to which microsoft/openvmm#5508 landed positions 283 and
  284, which reject guest TSC writes in the mode on KVM and WHP and are unassigned too, on
  `dbba39d5a`, position 282,
  to which microsoft/openvmm#5506 landed positions 274-282, which capture and restore microVMs in the mode
  and are unassigned too, on `a3e4afb6d`, position 273, to which microsoft/openvmm#5505 landed
  positions 267-273, which add the mode behind an opt-in and are unassigned too, on `1b7095a40`,
  position 266, to which microsoft/openvmm#5501 landed positions 265 and 266, which carry the CPU
  profile outside the time ABI's configuration and are unassigned too, on `ebcca3a63`, position
  264, the head of `feature/microvm/release/v10.1`, whose positions 263 and 264 are the v10.1
  rebase's fixups for microsoft/openvmm#5455 and for OpenHCL's VPCI relay; see
  [Commits after the mapped tip](chain.md#commits-after-the-mapped-tip).
  Positions 001-262 rebase the v10.0 line through its last NVX pin,
  `8276c7830f4a3b0497b945172d29d3b03de48a6c`, without the four commits that upstream landed past
  the v10.0 fork base, and carry the changes of five open upstream pull requests. Seven more open
  upstream pull requests, opened on 2026-12-07 and 2026-12-10, propose positions 003, 005, 038, 135,
  and 172, or parts of them, in forms adapted to upstream main, and another implementation of 041,
  while the chain keeps its own versions, and microsoft/openvmm#5479, the fork base, landed part of
  position 176; see [Open upstream pull requests](upstream.md#open-upstream-pull-requests).
- Upstream main: `00acc9bee98c42b8fe1a8ade26c0dcdd15f548e0` (2026-12-10), the fork base itself; see
  [Upstream main past the fork base](upstream.md#upstream-main-past-the-fork-base).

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
    LB["55 fork commits landed upstream,<br/>and 9 upstream PRs that partly<br/>supersede fork work, in the fork base"]
    M["Upstream main 00acc9bee,<br/>the fork base"]

    subgraph Open["Wave 0: open upstream pull requests"]
        direction LR
        S01["S01 microsoft/openvmm#4872<br/>011: start rollback,<br/>failable resume"]
    end

    subgraph Main["Wave 1 on upstream main: critical"]
        direction LR
        S03["S03 012<br/>unit inventory"]
        S04["S04 005<br/>mapped-file flush,<br/>005 microsoft/openvmm#5484"]
        S05["S05 025, 026<br/>snapshot publication,<br/>025 microsoft/openvmm#5417"]
        S06["S06 033<br/>virtio device state"]
        S07["S07 038-039<br/>TAP queue quiesce,<br/>038 microsoft/openvmm#5439<br/>and microsoft/openvmm#5440"]
        S08["S08 041<br/>virtio-fs inode aliases,<br/>041 microsoft/openvmm#5442"]
        S09["S09 135<br/>VM time,<br/>135 microsoft/openvmm#5483"]
        S10["S10 164, 172, 176, 178<br/>VP state fixes,<br/>172 microsoft/openvmm#5478,<br/>176 partly landed as<br/>microsoft/openvmm#5479"]
        S11["S11 010, 210<br/>virtio-fs and FUSE bounds"]
    end

    subgraph Stacked["Wave 1 stacked: critical"]
        direction LR
        S12["S12 034<br/>gate through transports"]
        S13["S13 004, 035-037<br/>console persistence"]
        S14["S14 040, 157<br/>virtio-net persistence"]
        S15["S15 029-032, 255<br/>private CoW restore"]
        S16["S16 014<br/>time across downtime"]
        S17["S17 015-016<br/>RTC and PIT state"]
        S18["S18 013<br/>failed stops"]
        S19["S19 158, 205<br/>start confirmation, split first"]
    end

    subgraph Fixes["Wave 2: fixes"]
        direction LR
        S20["S20 008<br/>MSHV RUN_VP"]
        S21["S21 PR31: 8 commits<br/>request checks"]
        S22["S22 212<br/>SETATTR times"]
        S23["S23 PR31: 8 commits<br/>FUSE replies"]
        S24["S24 PR32: 11 commits<br/>chipset fixes"]
        S25["S25 PR33: 8 commits<br/>host fixes"]
        S26["S26 250-251<br/>unit checks"]
        S27["S27 151<br/>device memory"]
        S28["S28 257<br/>VPCI revocation"]
        S30["S30 206, PCI half<br/>INTx held until start"]
    end

    subgraph Optional["Optional"]
        direction LR
        S31["S31 006<br/>descriptor table"]
        S32["S32 009<br/>MSHV BSP after RAM"]
        S33["S33 027<br/>exact RAM handle"]
        S34["S34 156<br/>stalled-unit log"]
        S35["S35 259<br/>fault report"]
    end

    F["Critical packs fan in"]

    subgraph Profile["The microVM profile"]
        direction LR
        P15["PR15"] --> P16["PR16"] --> P17["PR17"] --> P18["PR18"] --> P19["PR19"]
        P19 --> P20["PR20"] --> P21["PR21"] --> P22["PR22"] --> P23["PR23"] --> P24["PR24"]
        P24 --> P25["PR25"] --> P28["PR28"] --> P29["PR29"] --> P30["PR30's<br/>other 43"]
        P22 --> P27["PR27"]
    end

    WD["Withdrawn: 001-003,<br/>007, 042, 252"]
    FO["Fork-only: 024 profiler,<br/>028 fault counters, PR26's 110,<br/>and other commits' profiling"]
    TAIL["Fork-only tail<br/>111-113, 153-154"]

    LB --> M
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

    class LB,M,F optional;
    class S01 open;
    class S03,S04,S05,S06,S07,S08,S09,S10,S11,S12,S13,S14,S15,S16,S17,S18,S19 critical;
    class S20,S21,S22,S23,S24,S25,S26,S27,S28,S30 fix;
    class S31,S32,S33,S34,S35 optional;
    class P15,P16,P17,P18,P19,P20,P21,P22,P23,P24,P25,P27,P28,P29,P30 profile;
    class WD,FO,TAIL fork;
```

## PR summary

Each count is of v10.1 commits, which the v10.1 rebase replayed from v10.0 commits, which include
the fixups that the v3.0-v9.0 reorganizations folded into them, and each component's later fixes
and features, which the v10.0 reorganization folded into the commit that introduced the component,
with the v9.1 rebase's fixups and the fixups that followed it; see [Conflicts of the v10.1
rebase](releases/v10.1.md), [The v10.0 reorganization](releases/v10.0.md),
[How positions 127-424 were assigned](prs/README.md#how-positions-127-424-were-assigned),
[The v9.0 reorganization](releases/v9.0.md),
[The v8.0 reorganization](releases/v8.0.md),
[The v7.0 reorganization](releases/v7.0.md),
[The v6.0 reorganization](releases/v6.0.md),
[The v5.0 reorganization](releases/v5.0.md),
[The v4.0 reorganization](releases/v4.0.md), and
[The v3.0 reorganization](releases/v3.0.md). The last column names the packs of the [submission
plan](plan.md) that take each PR's commits, with their tiers; "The microVM profile" marks commits
that stay in the profile's stack, F what stays in the fork, and a dash a PR that landed whole. The
v10.1 rebase dropped the commits that upstream main landed after the v10.0 fork base, PR09's v10.0
position 012, PR10's 016 and 017, and PR11's 029; see [Landed upstream past the fork
base](plan.md#landed-upstream-past-the-fork-base).

| PR | Class | Topic | Actual positions | Actual commit range(s) | Count | Recommended direct dependency | Packs of the submission plan |
| --- | --- | --- | ---: | --- | ---: | --- | --- |
| [PR01](prs/pr01.md) | U | Build and test infrastructure | 001-003 | `783f0f3cf..fc575c99e` | 3 | Current upstream | W: 001-003 |
| [PR02](prs/pr02.md) | U | Host primitives: mesh and sparse_mmap | 004-005 | `d9954e845..addfa1330` | 2 | Current upstream | T1: S04 (005), S13 (004); F: 005's ignored timing test |
| [PR03](prs/pr03.md) | U | Host primitives: PAL on Unix | 006 | `5abc82dfe` | 1 | Current upstream | T3: S31 |
| [PR04](prs/pr04.md) | U | Host primitives: PAL and PAL async on Windows | - | all landed upstream | 0 | Current upstream | - |
| [PR05](prs/pr05.md) | U | Hypervisor backend fixes | 007-009 | `2c4eb9fb4..233a7ce0c` | 3 | Current upstream | T2: S20 (008); T3: S32 (009); W: 007 |
| [PR06](prs/pr06.md) | U | Device fixes and hardening | 010 | `f2b422856` | 1 | Current upstream | T1: S11 |
| [PR07](prs/pr07.md) | U | Consomme resource bounding | - | all landed upstream | 0 | Current upstream | - |
| [PR08](prs/pr08.md) | U | Preparatory refactors | - | all landed upstream | 0 | Current upstream | - |
| [PR09](prs/pr09.md) | U | Fallible VM lifecycle | 011-013, 156 | `db30748da..bf707ce8c`, `44b4a2311` | 4 | PR33; adapt 251's lifecycle test to the fallible APIs in 011 and 013 | T1: S01 (011), S03 (012), S18 (013); T3: S34 (156) |
| [PR10](prs/pr10.md) | U | Portable CPU and clock state | 014-023 | `fd3f13388..d6ff26111` | 10 | PR09 | T1: S16 (014), S17 (015-016); 017-023 fold into PR28 |
| [PR11](prs/pr11.md) | U | Snapshot publication protocol | 024-027 | `aa486378e..8658c0a2d` | 4 | PR10 | T1: S05 (025, 026); T3: S33 (027); F: 024 and the profiling spans of 026 and 027 |
| [PR12](prs/pr12.md) | U | Immutable private-CoW restore | 028-032 | `16455667d..823bc1a0a` | 5 | PR10 | T1: S15 (029-032); F: 028, the profiling spans of 030 and 031, and 031's use of 028's counters |
| [PR13](prs/pr13.md) | U | Generic virtio persistence | 033-041, 157-158, 205 | `0d6ac051f..eb08bff07`, `39335c1e8..3557ccabb`, `79d1b81a5` | 12 | PR11 + PR12 | T1: S06 (033), S07 (038-039), S08 (041), S12 (034), S13 (035-037), S14 (040, 157), S19 (158, 205) |
| [PR14](prs/pr14.md) | U | Firmware-less direct boot, loader half | 042 | `464757960` | 1 | Current upstream | W |
| [PR15](prs/pr15.md) | P | microVM machine profile and minimal chipset | 043-051, 155 | `5ec013285..160901a1b`, `8fe2d332f` | 10 | Foundation fan-in | The microVM profile |
| [PR16](prs/pr16.md) | P | Fixed virtio-MMIO ABI and shared interrupt status | 052-054, 152, 206 | `ec70fd13c..927cfcf30`, `9bf943910`, `433abe5d3` | 5 | PR15 | T2: S30 (206's PCI change); the rest with the microVM profile |
| [PR17](prs/pr17.md) | P | microVM snapshot capture and authoritative restore | 055-065, 161 | `24917333f..11795a27f`, `c5fc83ef0` | 12 | PR16 | The microVM profile; 060, 062-063, and 065 fold into PR28 |
| [PR18](prs/pr18.md) | P | microVM host attachments and device persistence | 066-075, 136-137, 144 | `b46430a10..3410a6ab5`, `d9321a6db..2f1168f52`, `77b374bcf` | 13 | PR17 | The microVM profile |
| [PR19](prs/pr19.md) | N/P | Sandbox block roles and snapshot tiers | 076-078, 139-140, 147 | `c2e41ec45..f69b47aa0`, `74b344866..0c41af7a5`, `a2fb0a683` | 6 | PR18; position 139's PR20-dependent test portions, which v9.1 230 added, move into 082, keeping the tuning checks and ordinary tuning coverage here | The microVM profile |
| [PR20](prs/pr20.md) | P | Restore-time processor and memory activation | 079-085 | `7fc9de1e6..d948ba29f` | 7 | PR19 | The microVM profile |
| [PR21](prs/pr21.md) | P/N | Network egress policy and published listeners | 086-091, 141, 145, 149 | `014026b93..dc5e6f0da`, `814f411d8`, `acef2a6eb`, `f0d3a34e0` | 9 | PR20; core can start after PR13 | The microVM profile |
| [PR22](prs/pr22.md) | P | Filesystem access policy and aggregate shares | 092-093, 138, 142-143, 150, 220 | `78113ef72..d82b9d106`, `55c4d43d1`, `416c43b61..b300b2a9c`, `8036a92f1`, `a10744187` | 7 | PR21 | The microVM profile |
| [PR23](prs/pr23.md) | N | Authenticated control console | 094-103 | `aa5657d98..c9d8c0395` | 10 | PR22; protocol/broker can start after PR13 | The microVM profile |
| [PR24](prs/pr24.md) | N | Managed workload and outcome reporting | 104-107 | `e90084c95..2fcb76794` | 4 | PR23 | The microVM profile |
| [PR25](prs/pr25.md) | P | Management plane | 108-109, 159-160 | `d3c67f2aa..4e6d91488`, `d33484ca5..a18e95472` | 4 | PR24 | The microVM profile |
| [PR26](prs/pr26.md) | F | Profiling benchmark | 110 | `26b053ac5` | 1 | PR25 in the current stack; do not submit upstream | F |
| [PR27](prs/pr27.md) | U/P | Safe symlinks for writable microVM shares | 114-115 | `81af445fc..df3712ffb` | 2 | PR22; position 114 can land independently | The microVM profile |
| [PR28](prs/pr28.md) | P | NVX time ABI and CPU profiles | 116-132, 253 | `1809e2d60..a1b7d96d8`, `1ce770ec5` | 18 | PR25; fork-only PR26 sits between them in the current stack | The microVM profile |
| [PR29](prs/pr29.md) | P | Pinned CPU profiles | 133 | `3a4ceed18` | 1 | PR28 | The microVM profile |
| [PR30](prs/pr30.md) | U | VP state save and restore | 134, 162-165, 172-182, 184-204, 234-235, 237-240, 242-243, 248, 254 | `1561aace6`, `fdc7a08b2..f3cd51701`, `1c48772d4..b690f63ab`, `a82ac0c86..7f925d389`, `14b7d7a2e..51e173ccc`, `81f24dad1..826387369`, `279c30f42..d144f5eea`, `950d08bd7`, `0761af002` | 47 | PR29; positions 164, 172, 176, and 178 can land independently | T1: S10 (164, 172, 176, 178); the other 43 with the microVM profile |
| [PR31](prs/pr31.md) | U | FUSE, virtio-fs, and lxutil fixes | 209-219, 221-227, 231-232, 244-247, 261 | `8340043af..bf7d7ae5c`, `ecc91d47c..9c2b6a5d9`, `84e56c6f5..278befbe7`, `aac02401d..663c391bf`, `798842ea7` | 25 | PR13 in the current stack; positions 209-211, 222, 224, 226, 244, 246, and 247 can land independently. Keep the generic fixes and tests here; move 219/221's persistence tests into PR18's 073, 223/227's policy tests into PR22's 138, and 245's confinement tests into PR27's 114. Adapt 221's inode test to the infallible constructor, moving its fallible call into PR22's 220. Move 231's microVM test cases and alias preflight changes into PR18's 071, and its `validate_confined_object` call into PR27's 115 | T1: S11 (210); T2: S21 (209, 211, 222, 224, 226, 244, 246-247), S22 (212), S23 (213-218, 232, 261); the other 7 with the microVM profile |
| [PR32](prs/pr32.md) | U | Chipset and device-model fixes | 166-171, 207-208, 228-230, 233, 260 | `2f4cd7f13..4ccad7dad`, `1c69297aa..568bb539b`, `c07f62646..a181153ca`, `9333f9c61`, `b70881735` | 13 | Current upstream; the first test of 171, which needs PR15's 155, moves into PR15, and the tests of 167 and 168 meet a test of PR28's 123 only in their file | T2: S24 (all but 171, which goes with PR15, and 260, which backports microsoft/openvmm#4267) |
| [PR33](prs/pr33.md) | U | Host and backend fixes | 135, 146, 148, 151, 183, 236, 241, 249-252, 255-259, 262 | `07abd602a`, `82e751e92`, `1b9beeeb2`, `f15404618`, `8b3ef44ab`, `c5e1162bd`, `750b05e3f`, `e368e350d..8f871cf5b`, `3bc293cf7..4103673f1`, `624300d9e` | 17 | Current upstream; 250's change to a test of PR32's 208 moves into that commit. Adapt 251's lifecycle test to upstream's infallible start and stop APIs, moving their result handling into PR09's 011 and 013; 250-252, 255, and 257 otherwise meet chain commits only beside the lines that they change | T1: S09 (135), S15 (255); T2: S25 (146, 148, 183, 236, 241, 249, 256, 258), S26 (250-251), S27 (151), S28 (257); T3: S35 (259); W: 252; not placed yet: 262 |
| [Fork tail](prs/fork-tail.md) | F | CI guards, NVX wire compatibility, and the KVP test | 111-113, 153-154 | `24f27e87e..7cd051a99`, `2b3dc2fbc..ea2afbf1c` | 5 | PR30; do not submit upstream | F |
