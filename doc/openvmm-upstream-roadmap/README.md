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

- OpenVMM fork base: `2add7be6075e6346536c0462b650c6045359c8c1`, upstream main on 2026-12-17.
  The v11.0 reorganization moved the chain from `00acc9bee98c42b8fe1a8ade26c0dcdd15f548e0`, the fork base of v10.1.
- Mapped fork tip: `f478c4113acf88e45df916c3b8c9f5336fc9145c`, position 247, the head of
  `feature/microvm/release/v11.0`. The graph, PR summary, and exact mapping cover positions
  001-247 and PR28's fixups at positions 248 and 249. The v11.0 mapping kept
  each commit in the PR of the v10.1 commit that it starts from, placed v10.1 positions 268 and
  264, which followed the v10.1 mapped tip, in PR05 and PR09 as positions 010 and 013, and folded
  the other commits past that tip into the commits that they change; see [The v11.0
  reorganization](releases/v11.0.md).
- NVX's pinned OpenVMM revision: `b9b0416dff02abbba87501629627a61220ed52b4`, position 249, two
  commits past the mapped tip. Position 248 (`b1664dd57`, microsoft/openvmm#5603), the head of
  `feature/microvm/dev`, drops the TSC and LAPIC rates that the snapshot's time contract saved.
  Position 249 (microsoft/openvmm#5612) corrects the CLI reference's description of the restore
  packet. Both fold into PR28's position 119; see [Commits after the mapped
  tip](chain.md#commits-after-the-mapped-tip). Positions 001-247 reorganize the v10.1 line through
  its last NVX pin,
  `6e007e59ee93d8e43beb0cfc4baca3b641b83a27`, whose commits past the v10.1 mapped tip, which moved
  the time ABI to the Hyper-V reference TSC page, they fold into the commits that those change,
  and carry the changes of five open upstream pull requests. Seven more open upstream pull
  requests, opened on 2026-12-07 and 2026-12-10, propose positions 003, 005, 039, 122, and 157, or
  parts of them, in forms adapted to upstream main, and another implementation of 042, while the
  chain keeps its own versions, and microsoft/openvmm#5479, the v10.1 fork base, landed part of
  position 161; see [Open upstream pull requests](upstream.md#open-upstream-pull-requests).
- Upstream main: `79aaf2c142d1b933bbdb91af0512593919ce897e` (2026-12-17), twelve commits past the
  fork base; see [Upstream main past the fork base](upstream.md#upstream-main-past-the-fork-base).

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
        S01["S01 microsoft/openvmm#4872<br/>012: start rollback,<br/>failable resume"]
    end

    subgraph Main["Wave 1 on upstream main: critical"]
        direction LR
        S05["S05 026, 027<br/>snapshot publication,<br/>026 microsoft/openvmm#5417"]
        S06["S06 034<br/>virtio device state"]
        S07["S07 039-040<br/>TAP queue quiesce,<br/>039 microsoft/openvmm#5439<br/>and microsoft/openvmm#5440"]
        S08["S08 042<br/>virtio-fs inode aliases,<br/>042 microsoft/openvmm#5442"]
        S10["S10 149, 157, 161, 163<br/>VP state fixes,<br/>157 microsoft/openvmm#5478,<br/>161 partly landed as<br/>microsoft/openvmm#5479"]
        S11["S11 011, 195<br/>virtio-fs and FUSE bounds"]
    end

    subgraph Stacked["Wave 1 stacked: critical"]
        direction LR
        S12["S12 035<br/>gate through transports"]
        S13["S13 004, 036-038<br/>console persistence"]
        S14["S14 041, 144<br/>virtio-net persistence"]
        S15["S15 030-033, 240<br/>private CoW restore"]
        S17["S17 016-017<br/>RTC and PIT state"]
        S18["S18 015<br/>failed stops"]
        S19["S19 145, 190<br/>start confirmation, split first"]
    end

    subgraph Fixes["Wave 2: fixes"]
        direction LR
        S03["S03 014<br/>state-unit inventory"]
        S09["S09 122<br/>VM time,<br/>122 microsoft/openvmm#5483"]
        S20["S20 008<br/>MSHV RUN_VP"]
        S21["S21 PR31: 8 commits<br/>request checks"]
        S22["S22 197<br/>SETATTR times"]
        S23["S23 PR31: 8 commits<br/>FUSE replies"]
        S24["S24 PR32: 11 commits<br/>chipset fixes"]
        S25["S25 PR33: 8 commits<br/>host fixes"]
        S26["S26 235-236<br/>unit checks"]
        S27["S27 138<br/>device memory"]
        S28["S28 242<br/>VPCI revocation"]
        S30["S30 191, PCI half<br/>INTx held until start"]
    end

    subgraph Optional["Optional"]
        direction LR
        S31["S31 006<br/>descriptor table"]
        S32["S32 009<br/>MSHV BSP after RAM"]
        S33["S33 028<br/>exact RAM handle"]
        S34["S34 143<br/>stalled-unit log"]
        S35["S35 244<br/>fault report"]
    end

    F["Critical packs fan in"]

    subgraph Profile["The microVM profile"]
        direction LR
        P15["PR15"] --> P16["PR16"] --> P17["PR17"] --> P18["PR18"] --> P19["PR19"]
        P19 --> P20["PR20"] --> P21["PR21"] --> P22["PR22"] --> P23["PR23"] --> P24["PR24"]
        P24 --> P25["PR25"] --> P28["PR28<br/>3 + 2 fixups"] --> P29["PR29"] --> P30["PR30's<br/>other 42"]
        P22 --> P27["PR27"]
    end

    WD["Withdrawn: 001-003,<br/>005 (S04), 007, 043,<br/>237, and S16"]
    FO["Fork-only: 025 profiler,<br/>029 fault counters, PR26's 111,<br/>and other commits' profiling"]
    TAIL["Fork-only tail<br/>112-114, 140-141"]

    LB --> M
    M --> S01
    M --> S03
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
    M --> S17
    M --> S31
    S06 --> S12
    S12 --> S13
    S13 --> S14
    S07 --> S14
    S01 --> S15
    S03 --> S15
    S05 --> S15
    S01 --> S18
    S12 --> S19
    S14 --> S19
    S11 --> S23
    S24 --> S26
    S25 --> S28
    S20 --> S32
    S05 --> S33
    S01 --> S34
    S25 --> S35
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
    class S05,S06,S07,S08,S10,S11,S12,S13,S14,S15,S17,S18,S19 critical;
    class S03,S09,S20,S21,S22,S23,S24,S25,S26,S27,S28,S30 fix;
    class S31,S32,S33,S34,S35 optional;
    class P15,P16,P17,P18,P19,P20,P21,P22,P23,P24,P25,P27,P28,P29,P30 profile;
    class WD,FO,TAIL fork;
```

## PR summary

Each count is of v11.0 commits, which the v11.0 reorganization made from v10.1 commits, folding all
but two of the commits that followed the v10.1 mapped tip into the commits that they change, and
which the v10.1 rebase replayed from v10.0 commits, which include the fixups that the v3.0-v9.0
reorganizations folded into them, and each component's later fixes and features, which the v10.0
reorganization folded into the commit that introduced the component, with the v9.1 rebase's fixups
and the fixups that followed it; see [The v11.0 reorganization](releases/v11.0.md), [Conflicts of
the v10.1 rebase](releases/v10.1.md), [The v10.0 reorganization](releases/v10.0.md), [How positions
127-424 were assigned](prs/README.md#how-positions-127-424-were-assigned), [The v9.0
reorganization](releases/v9.0.md), [The v8.0 reorganization](releases/v8.0.md), [The v7.0
reorganization](releases/v7.0.md), [The v6.0 reorganization](releases/v6.0.md), [The v5.0
reorganization](releases/v5.0.md), [The v4.0 reorganization](releases/v4.0.md), and [The v3.0
reorganization](releases/v3.0.md). The last column names the packs of the [submission plan](plan.md)
that take each PR's commits, with their tiers; "The microVM profile" marks commits that stay in the
profile's stack, F what stays in the fork, and a dash a PR that landed whole. The v10.1 rebase
dropped the commits that upstream main landed after the v10.0 fork base, PR09's v10.0 position 012,
PR10's 016 and 017, and PR11's 029; see [Landed upstream past the fork
base](plan.md#landed-upstream-past-the-fork-base). The v11.0 reorganization dropped no commit, since
upstream main landed none of the chain's changes after the v10.1 fork base.

| PR | Class | Topic | Actual positions | Actual commit range(s) | Count | Recommended direct dependency | Packs of the submission plan |
| --- | --- | --- | ---: | --- | ---: | --- | --- |
| [PR01](prs/pr01.md) | U | Build and test infrastructure | 001-003 | `68604732e..7d8f8e946` | 3 | Current upstream | W: 001-003 |
| [PR02](prs/pr02.md) | U | Host primitives: mesh and sparse_mmap | 004-005 | `89e69aea2..d2e63d925` | 2 | Current upstream | T1: S13 (004); W: 005, which the next reorganization drops |
| [PR03](prs/pr03.md) | U | Host primitives: PAL on Unix | 006 | `db4a16fe5` | 1 | Current upstream | T3: S31 |
| [PR04](prs/pr04.md) | U | Host primitives: PAL and PAL async on Windows | - | all landed upstream | 0 | Current upstream | - |
| [PR05](prs/pr05.md) | U | Hypervisor backend fixes | 007-010 | `564c0b22b..b03b8df46` | 4 | Current upstream | T2: S20 (008); T3: S32 (009); W: 007 |
| [PR06](prs/pr06.md) | U | Device fixes and hardening | 011 | `b972c339e` | 1 | Current upstream | T1: S11 |
| [PR07](prs/pr07.md) | U | Consomme resource bounding | - | all landed upstream | 0 | Current upstream | - |
| [PR08](prs/pr08.md) | U | Preparatory refactors | - | all landed upstream | 0 | Current upstream | - |
| [PR09](prs/pr09.md) | U | Fallible VM lifecycle | 012-015, 143 | `dfc16c48c..a45df5104`, `2bad7c0fe` | 5 | PR33; adapt 236's lifecycle test to the fallible APIs in 012 and 015 | T1: S01 (012), S18 (015); T2: S03 (014); T3: S34 (143) |
| [PR10](prs/pr10.md) | U | Portable CPU and clock state | 016-024 | `fbadbe9c6..93e3beb86` | 9 | PR09 | T1: S17 (016-017); 018-024 fold into PR28 |
| [PR11](prs/pr11.md) | U | Snapshot publication protocol | 025-028 | `e1091a7f3..6d963c776` | 4 | PR10 | T1: S05 (026, 027); T3: S33 (028); F: 025 and the profiling spans of 027 and 028 |
| [PR12](prs/pr12.md) | U | Immutable private-CoW restore | 029-033 | `63f08f380..555bd5499` | 5 | PR10 | T1: S15 (030-033); F: 029, the profiling spans of 031 and 032, and 032's use of 029's counters |
| [PR13](prs/pr13.md) | U | Generic virtio persistence | 034-042, 144-145, 190 | `247fb03f0..37c2cc984`, `22f1ab994..3ff487032`, `6ef336852` | 12 | PR11 + PR12 | T1: S06 (034), S07 (039-040), S08 (042), S12 (035), S13 (036-038), S14 (041, 144), S19 (145, 190) |
| [PR14](prs/pr14.md) | U | Firmware-less direct boot, loader half | 043 | `2603bdc72` | 1 | Current upstream | W |
| [PR15](prs/pr15.md) | P | microVM machine profile and minimal chipset | 044-052, 142 | `395116fa9..103525f4c`, `f8297e69b` | 10 | Foundation fan-in | The microVM profile |
| [PR16](prs/pr16.md) | P | Fixed virtio-MMIO ABI and shared interrupt status | 053-055, 139, 191 | `f45d182ca..ca1e9f443`, `55cb6c853`, `faca7463f` | 5 | PR15 | T2: S30 (191's PCI change); the rest with the microVM profile |
| [PR17](prs/pr17.md) | P | microVM snapshot capture and authoritative restore | 056-066, 148 | `07b53bc2f..fa148b9f6`, `14171293b` | 12 | PR16 | The microVM profile; 061, 063-064, and 066 fold into PR28 |
| [PR18](prs/pr18.md) | P | microVM host attachments and device persistence | 067-076, 123-124, 131 | `eea9911e9..997c627ce`, `2d4dc6b2d..f08731e16`, `dd5a090d3` | 13 | PR17 | The microVM profile |
| [PR19](prs/pr19.md) | N/P | Sandbox block roles and snapshot tiers | 077-079, 126-127, 134 | `a4472b13a..3bd0241fc`, `da61b1fb0..c01148c16`, `1359fb47f` | 6 | PR18; position 126's PR20-dependent test portions, which v9.1 230 added, move into 083, keeping the tuning checks and ordinary tuning coverage here | The microVM profile |
| [PR20](prs/pr20.md) | P | Restore-time processor and memory activation | 080-086 | `684a92d3e..93db887a3` | 7 | PR19 | The microVM profile |
| [PR21](prs/pr21.md) | P/N | Network egress policy and published listeners | 087-092, 128, 132, 136 | `590f67a52..0c9e5c66b`, `374de4c24`, `61283810e`, `0724a3cda` | 9 | PR20; core can start after PR13 | The microVM profile |
| [PR22](prs/pr22.md) | P | Filesystem access policy and aggregate shares | 093-094, 125, 129-130, 137, 205 | `f136f63bd..2cfe68df4`, `9de3455e4`, `cfa596724..0003a2b61`, `9db0dd08c`, `3cf0bef0c` | 7 | PR21 | The microVM profile |
| [PR23](prs/pr23.md) | N | Authenticated control console | 095-104 | `83289038a..192d8700b` | 10 | PR22; protocol/broker can start after PR13 | The microVM profile |
| [PR24](prs/pr24.md) | N | Managed workload and outcome reporting | 105-108 | `f9d7882b2..b2b169ce5` | 4 | PR23 | The microVM profile |
| [PR25](prs/pr25.md) | P | Management plane | 109-110, 146-147 | `8dd1704aa..b426b09ab`, `a6964ec14..4db5cacc3` | 4 | PR24 | The microVM profile |
| [PR26](prs/pr26.md) | F | Profiling benchmark | 111 | `41e702417` | 1 | PR25 in the current stack; do not submit upstream | F |
| [PR27](prs/pr27.md) | U/P | Safe symlinks for writable microVM shares | 115-116 | `7e633318e..112721265` | 2 | PR22; position 115 can land independently | The microVM profile |
| [PR28](prs/pr28.md) | P | NVX time ABI and CPU profiles | 118-119, 238, 248-249 | `20856f3d3..c395d357b`, `a73323dbb`, `b1664dd57..b9b0416df` | 3 + 2 fixups | PR25; fork-only PR26 sits between them in the current stack | The microVM profile; 248 and 249 fold into 119 |
| [PR29](prs/pr29.md) | P | Pinned CPU profiles | 120 | `2ea17d6a9` | 1 | PR28 | The microVM profile |
| [PR30](prs/pr30.md) | U | VP state save and restore | 117, 121, 149-150, 157-167, 169-189, 219-220, 222-225, 227-228, 233, 239 | `01dce6977`, `3831e4252`, `9f5467aee..43238b8f1`, `0d3e29976..31d6bf872`, `cfde65a12..a20fdd50f`, `dfc6f10e5..16764ff28`, `5c3696dad..032737be1`, `f245603f7..83314e977`, `4b1b464ce`, `738b80ca1` | 46 | PR29; positions 149, 157, 161, and 163 can land independently | T1: S10 (149, 157, 161, 163); the other 42 with the microVM profile |
| [PR31](prs/pr31.md) | U | FUSE, virtio-fs, and lxutil fixes | 194-204, 206-212, 216-217, 229-232, 246 | `05a50c0ee..8b8074ad5`, `0c996589e..de3c7ee74`, `c04b36662..4b0649bc8`, `9a3bd6d4c..c476fd2f2`, `3cac490ae` | 25 | PR13 in the current stack; positions 194-196, 207, 209, 211, 229, 231, and 232 can land independently. Keep the generic fixes and tests here; move 204/206's persistence tests into PR18's 074, 208/212's policy tests into PR22's 125, and 230's confinement tests into PR27's 115. Adapt 206's inode test to the infallible constructor, moving its fallible call into PR22's 205. Move 216's microVM test cases and alias preflight changes into PR18's 072, and its `validate_confined_object` call into PR27's 116 | T1: S11 (195); T2: S21 (194, 196, 207, 209, 211, 229, 231-232), S22 (197), S23 (198-203, 217, 246); the other 7 with the microVM profile |
| [PR32](prs/pr32.md) | U | Chipset and device-model fixes | 151-156, 192-193, 213-215, 218, 245 | `bd572b9d4..f07f0df18`, `9a4325ef2..66546e89e`, `1c665ce7c..0e0b5f221`, `60c2ebe7c`, `4897fe957` | 13 | Current upstream; the first test of 156, which needs PR15's 142, moves into PR15, and the tests of 152 and 153 meet a test of PR28's 119 only in their file | T2: S24 (all but 156, which goes with PR15, and 245, which backports microsoft/openvmm#4267) |
| [PR33](prs/pr33.md) | U | Host and backend fixes | 122, 133, 135, 138, 168, 221, 226, 234-237, 240-244, 247 | `46f3d17b6`, `57d0d7c4f`, `31c7b2f41`, `3f474b7ea`, `39e263d03`, `4ba3d0961`, `06d88e061`, `28331c65b..59e7c81d7`, `2ec07f817..65f71ec26`, `f478c4113` | 17 | Current upstream; 235's change to a test of PR32's 193 moves into that commit. Adapt 236's lifecycle test to upstream's infallible start and stop APIs, moving their result handling into PR09's 012 and 015; 235-237, 240, and 242 otherwise meet chain commits only beside the lines that they change | T1: S15 (240); T2: S09 (122), S25 (133, 135, 168, 221, 226, 234, 241, 243), S26 (235-236), S27 (138), S28 (242); T3: S35 (244); W: 237; not placed yet: 247 |
| [Fork tail](prs/fork-tail.md) | F | CI guards, NVX wire compatibility, and the KVP test | 111-113, 153-154 | `24f27e87e..7cd051a99`, `2b3dc2fbc..ea2afbf1c` | 5 | PR30; do not submit upstream | F |
