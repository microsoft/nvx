# OpenVMM Upstream Roadmap

`feature/microvm/dev` of `microsoft/openvmm` carries NVX's microVM commits on top of upstream
`main`, and NVX pins a revision of it. This roadmap numbers those commits by position from the fork
base, groups them into PR01-PR33, marks the work that stays fork-only, such as NVX's own
snapshot profiling, and records what upstream has landed and each release of the chain. Its
[submission plan](plan.md) groups PR positions for upstream submission by criticality and dependency.
`python3 scripts/openvmm_pin.py check-roadmap` checks its positions and commit IDs against Git, and
[Pin promotion](../contribute.md#pin-promotion) and [Chain rebases](../contribute.md#chain-rebases)
say when it changes.

## Contents

| Page | What it holds |
| --- | --- |
| [Scope](#scope) | The fork base, the mapped tip, NVX's pin, and upstream main, with their positions |
| [Legend](#legend), [submission graph](#pr-dependency-and-submission-graph), and [PR summary](#pr-summary) | The classes of PRs, the order in which groups of PR commits go upstream, and each PR's positions, commits, and dependencies |
| [Submission plan](plan.md) | Criticality tiers, groups of PR commits proposed for upstream, their bases and checks, changes already upstream, withdrawals, fork-only commits, and overlapping upstream pull requests |
| [The microVM chain](chain.md) | The actual branch DAG and the commits after the mapped tip |
| [Roadmap PRs](prs/README.md) | The [microVM critical path](prs/README.md#microvm-critical-path) by PR, a page for each PR, how to read the mapping's entries, how positions 127-424 were assigned, and the remarks that span PRs |
| [Upstream status](upstream.md) | The commits that landed upstream, the open upstream pull requests, and upstream main past the fork base |
| [Releases](releases/README.md) | Each rebase and reorganization of the chain, with its conflicts and where its fixes went |
| [The device restore contract](device-restore-contract.md) | What a device's restore, start, and stop each do, as the chain implements them |

## Scope

- OpenVMM fork base: `1f64ee1b669708b2938e2c66333b7cb9502c881f`, upstream main on 2026-12-18.
  The v12.0 reorganization moved the chain from `2add7be6075e6346536c0462b650c6045359c8c1`, the fork base of v11.0.
- Mapped fork tip: `00f9fdac08c810ffd87ef96b73b3e97e57ea91b0`, position 244, the head of
  `feature/microvm/release/v12.0`. The graph, PR summary, and exact mapping cover positions
  001-244, so no position up to the mapped tip is unassigned: the v12.0 mapping kept each commit in
  the PR of the v11.0 commit that it starts from, dropped v11.0 positions 003, 005, and 043, as the
  submission plan's withdrawals asked, which leaves PR14 without a commit, and folded v11.0
  positions 248 and 249, PR28's fixups past the v11.0 mapped tip, into 116; see [The v12.0
  reorganization](releases/v12.0.md).
- NVX's pinned OpenVMM revision: `9f06ab3be138f088c5457eb4e5a79bdb8a94bfbc`, position 249, five
  commits past the mapped tip. microsoft/openvmm#5655 landed positions 245-247 at
  `0cbac6f7537a10516501fd2743a2a2c6aa46b85f`, the current head of `feature/microvm/dev`.
  microsoft/openvmm#5659 proposes positions 248-249 on that base: Windows soft ideal-processor
  hints for target-VP device workers and a macOS clippy correction. Positions 245-249 are optional
  T3 work; 248-249 depend on 245-247, and the placement change conflicts with upstream main in
  `dispatch.rs` and `vm_task.rs`, so it needs adaptation and merged-tree checks before upstream
  submission. See [Commits after the mapped tip](chain.md#commits-after-the-mapped-tip)
  and [Optional PR groups](plan.md#optional-pr-groups).
  Positions 001-244 reorganize the v11.0 line through its last NVX pin,
  `b9b0416dff02abbba87501629627a61220ed52b4`, and carry the changes of four open upstream pull
  requests. Five more open upstream pull requests, opened on 2026-12-07 and 2026-12-10, propose
  positions 037, 119, and 154, or parts of them, in forms adapted to upstream main, and another
  implementation of 040, while the chain keeps its own versions; two more still propose v11.0
  positions 003 and 043, which the reorganization dropped; and microsoft/openvmm#5479, the v10.1
  fork base, landed part of position 158; see [Open upstream pull
  requests](upstream.md#open-upstream-pull-requests).
- Upstream main: `1f64ee1b669708b2938e2c66333b7cb9502c881f` (2026-12-18), the fork base itself; see
  [Upstream main past the fork base](upstream.md#upstream-main-past-the-fork-base).

## Legend

| Class | Meaning |
| --- | --- |
| U | Independently upstreamable |
| P | Upstreamable as part of an accepted microVM profile |
| N | NVX product policy; fork-only unless generalized |
| F | Fork-only |

Each group of PR commits in the [submission plan](plan.md#criticality) also has a tier: T1 if upstream needs it for
a working, reliable microVM, since without it the microVM cannot capture or restore correctly, or a
guest could exhaust host memory, T2 for another fix, T3 for optional work, and W for a commit
withdrawn from the upstream plan. What serves only NVX's own tooling, such as its snapshot profiling
and benchmarks, is fork-only and in no upstream submission group; see [Fork-only commits](plan.md#fork-only-commits).

In the diagram, `PR13:037-038` means positions 037-038 of roadmap PR13; a label with multiple PRs
means the submission group combines those PRs' listed positions. The position numbers are those of
the current mapped chain unless a historical release is named. Each node is a group of PR commits
or a roadmap PR of the microVM profile, and an arrow points from a prerequisite to the group that
needs it. A group whose only arrow comes from upstream main can go up on main alone. Blue nodes are
critical, green ones fixes, gray ones optional, purple ones open upstream, amber ones the microVM
profile, and red ones withdrawn or fork-only.

## PR Dependency and Submission Graph

```mermaid
flowchart TB
    LB["55 fork commits landed upstream,<br/>and 9 upstream PRs that partly<br/>supersede fork work, in the fork base"]
    M["Upstream main 1f64ee1b6,<br/>the fork base"]

    subgraph Open["Wave 0: open upstream pull requests"]
        direction LR
        PR09_010["PR09:010 · microsoft/openvmm#4872<br/>start rollback, failable resume"]
    end

    subgraph Main["Wave 1 on upstream main: critical"]
        direction LR
        PR11_024_025["PR11:024-025<br/>snapshot publication · microsoft/openvmm#5417"]
        PR13_032["PR13:032<br/>virtio device state"]
        PR13_037_038["PR13:037-038<br/>TAP queue quiesce · microsoft/openvmm#5439, #5440"]
        PR13_040["PR13:040<br/>virtio-fs inode aliases · microsoft/openvmm#5442"]
        PR30_146_154_158_160["PR30:146, 154, 158, 160<br/>VP state fixes · microsoft/openvmm#5478, #5479"]
        PR06_009_PR31_192["PR06:009 + PR31:192<br/>virtio-fs and FUSE bounds"]
    end

    subgraph Stacked["Wave 1 stacked: critical"]
        direction LR
        PR13_033["PR13:033<br/>input gate through virtio transports"]
        PR02_003_PR13_034_036["PR02:003 + PR13:034-036<br/>console persistence"]
        PR13_039_141["PR13:039, 141<br/>virtio-net persistence"]
        PR12_028_031_PR33_237["PR12:028-031 + PR33:237<br/>private CoW restore"]
        PR10_014_015["PR10:014-015<br/>RTC and PIT state"]
        PR09_013["PR09:013<br/>failed stops"]
        PR13_142_187["PR13:142, 187<br/>start confirmation"]
    end

    subgraph Fixes["Wave 2: fixes"]
        direction LR
        PR09_012["PR09:012<br/>state-unit inventory"]
        PR33_119["PR33:119 · microsoft/openvmm#5483<br/>VM time bounds"]
        PR05_006["PR05:006<br/>MSHV RUN_VP"]
        PR31_191_193_204_206_208_226_228_229["PR31:191, 193, 204, 206, 208, 226, 228-229<br/>request checks"]
        PR31_194["PR31:194<br/>SETATTR times"]
        PR31_195_200_214_243["PR31:195-200, 214, 243<br/>FUSE replies"]
        PR32_FIXES["PR32:148-152, 189-190, 210-212, 215<br/>chipset fixes"]
        PR33_HOST_FIXES["PR33:130, 132, 165, 218, 223, 231, 238, 240<br/>host fixes"]
        PR33_232_233["PR33:232-233<br/>unit checks"]
        PR33_135["PR33:135<br/>device memory"]
        PR33_239["PR33:239<br/>VPCI revocation"]
        PR16_188_PCI["PR16:188 · PCI change<br/>INTx held until start"]
    end

    subgraph Optional["Optional"]
        direction LR
        PR03_004["PR03:004<br/>descriptor table"]
        PR05_007["PR05:007<br/>MSHV BSP after RAM"]
        PR11_026["PR11:026<br/>exact RAM handle"]
        PR09_140["PR09:140<br/>stalled-unit log"]
        PR33_241["PR33:241<br/>fault report"]
    end

    F["Critical PR commits fan in"]

    subgraph Profile["The microVM profile"]
        direction LR
        MicroPR15["PR15"] --> MicroPR16["PR16"] --> MicroPR17["PR17"] --> MicroPR18["PR18"] --> MicroPR19["PR19"]
        MicroPR19 --> MicroPR20["PR20"] --> MicroPR21["PR21"] --> MicroPR22["PR22"] --> MicroPR23["PR23"] --> MicroPR24["PR24"]
        MicroPR24 --> MicroPR25["PR25"] --> MicroPR28["PR28"] --> MicroPR29["PR29"] --> MicroPR30["PR30's<br/>other 42"]
        MicroPR22 --> MicroPR27["PR27"]
    end

    WD["Withdrawn: 001-002, 005, 234,<br/>and v10.1 PR10:014 guest-time change"]
    FO["Fork-only: 023 profiler,<br/>027 fault counters, PR26's 108,<br/>and other commits' profiling"]
    TAIL["Fork-only tail<br/>109-111, 137-138"]

    LB --> M
    M --> PR09_010
    M --> PR09_012
    M --> PR11_024_025
    M --> PR13_032
    M --> PR13_037_038
    M --> PR13_040
    M --> PR30_146_154_158_160
    M --> PR06_009_PR31_192
    M --> PR33_119
    M --> PR05_006
    M --> PR31_191_193_204_206_208_226_228_229
    M --> PR31_194
    M --> PR32_FIXES
    M --> PR33_HOST_FIXES
    M --> PR33_135
    M --> PR16_188_PCI
    M --> PR10_014_015
    M --> PR03_004
    PR13_032 --> PR13_033
    PR13_033 --> PR02_003_PR13_034_036
    PR02_003_PR13_034_036 --> PR13_039_141
    PR13_037_038 --> PR13_039_141
    PR09_010 --> PR12_028_031_PR33_237
    PR09_012 --> PR12_028_031_PR33_237
    PR11_024_025 --> PR12_028_031_PR33_237
    PR09_010 --> PR09_013
    PR13_033 --> PR13_142_187
    PR13_039_141 --> PR13_142_187
    PR06_009_PR31_192 --> PR31_195_200_214_243
    PR32_FIXES --> PR33_232_233
    PR33_HOST_FIXES --> PR33_239
    PR05_006 --> PR05_007
    PR11_024_025 --> PR11_026
    PR09_010 --> PR09_140
    PR33_HOST_FIXES --> PR33_241
    PR13_040 --> F
    PR30_146_154_158_160 --> F
    PR06_009_PR31_192 --> F
    PR12_028_031_PR33_237 --> F
    PR10_014_015 --> F
    PR09_013 --> F
    PR13_142_187 --> F
    F --> MicroPR15
    MicroPR30 --> TAIL

    classDef open fill:#ede9fe,stroke:#7c3aed,color:#111827;
    classDef critical fill:#dbeafe,stroke:#2563eb,color:#111827;
    classDef fix fill:#dcfce7,stroke:#16a34a,color:#111827;
    classDef optional fill:#f3f4f6,stroke:#4b5563,color:#111827;
    classDef profile fill:#fef3c7,stroke:#d97706,color:#111827;
    classDef fork fill:#fee2e2,stroke:#dc2626,color:#111827;

    class LB,M,F optional;
    class PR09_010 open;
    class PR11_024_025,PR13_032,PR13_037_038,PR13_040,PR30_146_154_158_160,PR06_009_PR31_192,PR13_033,PR02_003_PR13_034_036,PR13_039_141,PR12_028_031_PR33_237,PR10_014_015,PR09_013,PR13_142_187 critical;
    class PR09_012,PR33_119,PR05_006,PR31_191_193_204_206_208_226_228_229,PR31_194,PR31_195_200_214_243,PR32_FIXES,PR33_HOST_FIXES,PR33_232_233,PR33_135,PR33_239,PR16_188_PCI fix;
    class PR03_004,PR05_007,PR11_026,PR09_140,PR33_241 optional;
    class MicroPR15,MicroPR16,MicroPR17,MicroPR18,MicroPR19,MicroPR20,MicroPR21,MicroPR22,MicroPR23,MicroPR24,MicroPR25,MicroPR27,MicroPR28,MicroPR29,MicroPR30 profile;
    class WD,FO,TAIL fork;
```

## PR summary

For what the microVM needs from each PR and the alternatives to it, see the
[microVM critical path](prs/README.md#microvm-critical-path).

Each count is of v12.0 commits, which the v12.0 reorganization made from v11.0 commits, dropping
the three that the submission plan had withdrawn and folding PR28's two fixups into the commit that
they fix, which the v11.0 reorganization made from v10.1 commits, folding all but two of the commits
that followed the v10.1 mapped tip into the commits that they change, and which the v10.1 rebase
replayed from v10.0 commits, which include the fixups that the v3.0-v9.0 reorganizations folded
into them, and each component's later fixes and features, which the v10.0 reorganization folded
into the commit that introduced the component, with the v9.1 rebase's fixups and the fixups that
followed it; see [The v12.0 reorganization](releases/v12.0.md), [The v11.0
reorganization](releases/v11.0.md), [Conflicts of the v10.1 rebase](releases/v10.1.md), [The v10.0
reorganization](releases/v10.0.md), [How positions 127-424 were
assigned](prs/README.md#how-positions-127-424-were-assigned), [The v9.0
reorganization](releases/v9.0.md), [The v8.0 reorganization](releases/v8.0.md), [The v7.0
reorganization](releases/v7.0.md), [The v6.0 reorganization](releases/v6.0.md), [The v5.0
reorganization](releases/v5.0.md), [The v4.0 reorganization](releases/v4.0.md), and [The v3.0
reorganization](releases/v3.0.md). The last column names the submission groups of the [submission plan](plan.md)
that take each PR's commits, with their tiers; "The microVM profile" marks commits that stay in the
profile's stack, F what stays in the fork, and a dash a PR that has no commit in the chain. The
v10.1 rebase dropped the commits that upstream main landed after the v10.0 fork base, v10.0
PR09:012, PR10:016-017, and PR11:029; see [Landed upstream past the fork
base](plan.md#landed-upstream-past-the-fork-base). Upstream main has landed none of the chain's
changes since the v10.1 fork base, so the v11.0 and v12.0 reorganizations dropped no commit for
that. The v12.0 reorganization dropped PR01's v11.0 position 003, PR02's 005, and PR14's 043, as
the plan's withdrawals asked, which leaves PR14, whose other commits upstream landed, without a
commit, and folded PR28's fixups at v11.0 positions 248 and 249 into 116; see [Where the v11.0
commits went](releases/v12.0.md#where-the-v110-commits-went).

| PR | Class | Topic | Actual positions | Actual commit range(s) | Count | Recommended direct dependency | Submission plan grouping |
| --- | --- | --- | ---: | --- | ---: | --- | --- |
| [PR01](prs/pr01.md) | U | Build and test infrastructure | 001-002 | `6ae508d3a..59e06c578` | 2 | Current upstream | W: 001-002 |
| [PR02](prs/pr02.md) | U | Host primitives: mesh and sparse_mmap | 003 | `7dba4794d` | 1 | Current upstream | T1: PR02:003, with PR13:034-036 |
| [PR03](prs/pr03.md) | U | Host primitives: PAL on Unix | 004 | `ccc2720c4` | 1 | Current upstream | T3: PR03:004 |
| [PR04](prs/pr04.md) | U | Host primitives: PAL and PAL async on Windows | - | all landed upstream | 0 | Current upstream | - |
| [PR05](prs/pr05.md) | U | Hypervisor backend fixes | 005-008 | `b2ca59f75..997dd3a9d` | 4 | Current upstream | T2: PR05:006; T3: PR05:007; W: 005 |
| [PR06](prs/pr06.md) | U | Device fixes and hardening | 009 | `8d4f87e0f` | 1 | Current upstream | T1: PR06:009, with PR31:192 |
| [PR07](prs/pr07.md) | U | Consomme resource bounding | - | all landed upstream | 0 | Current upstream | - |
| [PR08](prs/pr08.md) | U | Preparatory refactors | - | all landed upstream | 0 | Current upstream | - |
| [PR09](prs/pr09.md) | U | Fallible VM lifecycle | 010-013, 140 | `10c570e31..5a3c10dde`, `b9d018439` | 5 | PR33; adapt 233's lifecycle test to the fallible APIs in 010 and 013 | T1: PR09:010, 013; T2: PR09:012; T3: PR09:140 |
| [PR10](prs/pr10.md) | U | Portable CPU and clock state | 014-022 | `439578bad..914dcf896` | 9 | PR09 | T1: PR10:014-015; 016-022 fold into PR28 |
| [PR11](prs/pr11.md) | U | Snapshot publication protocol | 023-026 | `2acbf1fe9..92e29ca7e` | 4 | PR10 | T1: PR11:024-025; T3: PR11:026; F: 023 and the profiling spans of 025 and 026 |
| [PR12](prs/pr12.md) | U | Immutable private-CoW restore | 027-031 | `2eac7792d..475d090c5` | 5 | PR10 | T1: PR12:028-031, with PR33:237; F: 027, the profiling spans of 029 and 030, and 030's use of 027's counters |
| [PR13](prs/pr13.md) | U | Generic virtio persistence | 032-040, 141-142, 187 | `cb5616f88..f4338ef63`, `b9f07327c..2af2c6661`, `a2696c987` | 12 | PR11 + PR12 | T1: PR13:032, 033, 037-040, 141-142, 187; PR13:034-036 with PR02:003 |
| [PR14](prs/pr14.md) | U | Firmware-less direct boot, loader half | - | all landed upstream but v11.0 043, which the v12.0 reorganization dropped | 0 | Current upstream | - |
| [PR15](prs/pr15.md) | P | microVM machine profile and minimal chipset | 041-049, 139 | `43426c960..00647e542`, `6f28291f5` | 10 | Foundation fan-in | The microVM profile |
| [PR16](prs/pr16.md) | P | Fixed virtio-MMIO ABI and shared interrupt status | 050-052, 136, 188 | `257be5d3e..13e8a9f63`, `ef83fd7ee`, `e4c44de5a` | 5 | PR15 | T2: PR16:188 (PCI change); the rest with the microVM profile |
| [PR17](prs/pr17.md) | P | microVM snapshot capture and authoritative restore | 053-063, 145 | `af0c5a3ba..afaf36c34`, `2ef5dcf31` | 12 | PR16 | The microVM profile; 058, 060-061, and 063 fold into PR28 |
| [PR18](prs/pr18.md) | P | microVM host attachments and device persistence | 064-073, 120-121, 128 | `89575ad69..63b6cf53c`, `54c74bbda..501ec8244`, `c020beb55` | 13 | PR17 | The microVM profile |
| [PR19](prs/pr19.md) | N/P | Sandbox block roles and snapshot tiers | 074-076, 123-124, 131 | `f0621a6de..a24acd0b5`, `e9c2b8ab7..d8eb7cec6`, `c95f492ab` | 6 | PR18; position 123's PR20-dependent test portions, which v9.1 230 added, move into 080, keeping the tuning checks and ordinary tuning coverage here | The microVM profile |
| [PR20](prs/pr20.md) | P | Restore-time processor and memory activation | 077-083 | `a5f127dc1..f2a65c3c5` | 7 | PR19 | The microVM profile |
| [PR21](prs/pr21.md) | P/N | Network egress policy and published listeners | 084-089, 125, 129, 133 | `4015cfdda..d5e798cc5`, `b4d0151d6`, `21643fed2`, `33e4607e3` | 9 | PR20; core can start after PR13 | The microVM profile |
| [PR22](prs/pr22.md) | P | Filesystem access policy and aggregate shares | 090-091, 122, 126-127, 134, 202 | `7a6b4030b..49c80bd82`, `6cb94433c`, `eb94fc489..5beaebd14`, `37882eb56`, `d165f6536` | 7 | PR21 | The microVM profile |
| [PR23](prs/pr23.md) | N | Authenticated control console | 092-101 | `3f3f4fbe9..2c4ba108b` | 10 | PR22; protocol/broker can start after PR13 | The microVM profile |
| [PR24](prs/pr24.md) | N | Managed workload and outcome reporting | 102-105 | `7e219efcd..64f98e84f` | 4 | PR23 | The microVM profile |
| [PR25](prs/pr25.md) | P | Management plane | 106-107, 143-144 | `c64bd80b3..82dc7eee6`, `340eb5b54..6843dd657` | 4 | PR24 | The microVM profile |
| [PR26](prs/pr26.md) | F | Profiling benchmark | 108 | `0dcfc1871` | 1 | PR25 in the current stack; do not submit upstream | F |
| [PR27](prs/pr27.md) | U/P | Safe symlinks for writable microVM shares | 112-113 | `f7258b4da..edae84146` | 2 | PR22; position 112 can land independently | The microVM profile |
| [PR28](prs/pr28.md) | P | NVX time ABI and CPU profiles | 115-116, 235 | `332fe64dd..3df5f5550`, `781b86fbb` | 3 | PR25; fork-only PR26 sits between them in the current stack | The microVM profile |
| [PR29](prs/pr29.md) | P | Pinned CPU profiles | 117 | `f8a8ac74f` | 1 | PR28 | The microVM profile |
| [PR30](prs/pr30.md) | U | VP state save and restore | 114, 118, 146-147, 154-164, 166-186, 216-217, 219-222, 224-225, 230, 236 | `377448975`, `061ab2d64`, `d8ea02f2d..2ecb9acf6`, `68c8d3eea..b8c3dd894`, `d8d883f62..5d7d391a8`, `388fe827c..1d38d6f8a`, `93f5dd4cb..d96a7fc8b`, `af83e67a6..73af47103`, `0bf987881`, `c8dcd1543` | 46 | PR29; positions 146, 154, 158, and 160 can land independently | T1: PR30:146, 154, 158, 160; the other 42 with the microVM profile |
| [PR31](prs/pr31.md) | U | FUSE, virtio-fs, and lxutil fixes | 191-201, 203-209, 213-214, 226-229, 243 | `23c81f9fd..e821f9e98`, `769f8c4b5..3f8ef050c`, `2a0523a0c..f5e4fbe60`, `029af8557..5eae43cde`, `413e2c04e` | 25 | PR13 in the current stack; positions 191-193, 204, 206, 208, 226, 228, and 229 can land independently. Keep the generic fixes and tests here; move 201/203's persistence tests into PR18's 071, 205/209's policy tests into PR22's 122, and 227's confinement tests into PR27's 112. Adapt 203's inode test to the infallible constructor, moving its fallible call into PR22's 202. Move 213's microVM test cases and alias preflight changes into PR18's 069, and its `validate_confined_object` call into PR27's 113 | T1: PR31:192, with PR06:009; T2: PR31:191, 193, 204, 206, 208, 226, 228-229; PR31:194; PR31:195-200, 214, 243; the other 7 with the microVM profile |
| [PR32](prs/pr32.md) | U | Chipset and device-model fixes | 148-153, 189-190, 210-212, 215, 242 | `1c6a6773f..5ce7e9ca8`, `887130b6a..921033f34`, `9b39c1ea5..e9b32a8b0`, `15f800d26`, `373842ba7` | 13 | Current upstream; the first test of 153, which needs PR15's 139, moves into PR15, and the tests of 149 and 150 meet a test of PR28's 116 only in their file | T2: PR32:148-152, 189-190, 210-212, 215 (all but 153, which goes with PR15, and 242, which backports microsoft/openvmm#4267) |
| [PR33](prs/pr33.md) | U | Host and backend fixes | 119, 130, 132, 135, 165, 218, 223, 231-234, 237-241, 244 | `ae0b2c61a`, `6869e9ede`, `1c4d7097a`, `643d927c6`, `ed2048f64`, `338c8b16c`, `2199d5f35`, `baf2e8881..5bd87adac`, `4580394da..574a2ccee`, `00f9fdac0` | 17 | Current upstream; 232's change to a test of PR32's 190 moves into that commit. Adapt 233's lifecycle test to upstream's infallible start and stop APIs, moving their result handling into PR09's 010 and 013; 232-234, 237, and 239 otherwise meet chain commits only beside the lines that they change | T1: PR33:237, with PR12:028-031; T2: PR33:119, 130, 132, 165, 218, 223, 231, 238, 240; PR33:232-233; PR33:135; PR33:239; T3: PR33:241; W: 234; not placed yet: 244 |
| [Fork tail](prs/fork-tail.md) | F | CI guards, NVX wire compatibility, and the KVP test | 109-111, 137-138 | `16c17be05..a1adc8a1b`, `18c5ae66d..7661002de` | 5 | PR30; do not submit upstream | F |
