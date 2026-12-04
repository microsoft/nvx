# OpenVMM Upstream Roadmap

`feature/microvm/dev` of `microsoft/openvmm` carries NVX's microVM commits on top of upstream
`main`, and NVX pins a revision of it. This roadmap numbers those commits by position from the fork
base, groups them into the pull requests that it plans for upstream, PR01-PR33, marks the work that
stays fork-only, and records what upstream has landed and each release of the chain.
`python3 scripts/openvmm_pin.py check-roadmap` checks its positions and commit IDs against Git, and
[Pin promotion](../contribute.md#pin-promotion) and [Chain rebases](../contribute.md#chain-rebases)
say when it changes.

## Contents

| Page | What it holds |
| --- | --- |
| [Scope](#scope) | The fork base, the mapped tip, NVX's pin, and upstream main, with their positions |
| [Legend](#legend), [dependency graph](#pr-dependency-and-submission-graph), and [PR summary](#pr-summary) | The classes of PRs, their landing order, and each PR's positions, commits, and dependency |
| [The microVM chain](chain.md) | The actual branch DAG and the commits after the mapped tip |
| [Roadmap PRs](prs/README.md) | A page for each PR, how to read the mapping's entries, how positions 127-424 were assigned, and the remarks that span PRs |
| [Upstream status](upstream.md) | The commits that landed upstream, the open upstream pull requests, and upstream main past the fork base |
| [Releases](releases/README.md) | Each rebase and reorganization of the chain, with its conflicts and where its fixes went |
| [The device restore contract](device-restore-contract.md) | What a device's restore, start, and stop each do, as the chain implements them |

## Scope

- OpenVMM fork base: `adf1669546b223a394c11237b907bacbd154e4a6`, upstream main on 2026-12-03.
  The v9.1 rebase moved the chain from `de11aa1b6efb34256630c8417fb03f81440099e7`, the fork base of v9.0.
- Mapped fork tip: `9168435413a791af32be680b8ce28b1d798e4010`, position 424, the head of
  `feature/microvm/release/v9.1`. The graph, PR summary, and exact mapping cover positions 001-424,
  and PR21's fixup at position 425: positions 001-126 keep their PRs, and
  the v9.1 mapping assigned positions 127-424, which followed the earlier mapped tip,
  `283627522f67dc6c09493f8a313827aac23d43ae`, position 126, to PRs; see [How positions 127-424 were
  assigned](prs/README.md#how-positions-127-424-were-assigned).
- NVX's pinned OpenVMM revision: `3eb55b25b93cbd31f6c8eca63ed087f795204661`, position 427.
  microsoft/openvmm#5407 proposes it on `82db10a24`, the head of `feature/microvm/dev`, which
  microsoft/openvmm#5391 and microsoft/openvmm#5403 fast-forwarded from `916843541`, the head of
  `feature/microvm/release/v9.1`. Positions 001-406 rebase the v9.0 line through its last NVX
  pin, `7ce90ae350c1b0a60e5e941d73e48f170a5821ee`, without the three commits that upstream landed,
  and positions 407-424 are the rebase's fixups. The pin is 3 commits past the mapped tip: position
  425 folds into PR21's position 096, and positions 426 and 427 are unassigned; see [Commits after
  the mapped tip](chain.md#commits-after-the-mapped-tip).
- Upstream main: `66aa5ddd7b3ebf61ec546e46155b505441c0c3ef` (2026-12-03), one commit past the fork
  base; see [Upstream main past the fork base](upstream.md#upstream-main-past-the-fork-base).

## Legend

| Class | Meaning |
| --- | --- |
| U | Independently upstreamable |
| P | Upstreamable as part of an accepted microVM profile |
| N | NVX product policy; fork-only unless generalized |
| F | Fork-only |

Solid arrows in the diagram are the recommended landing/stacking order. Dashed arrows show work
that can start before the product stack reaches that PR. Purple nodes mark upstream changes that
supersede or partially overlap fork work.

## PR Dependency and Submission Graph

```mermaid
flowchart TB
    LB["Landed upstream before the base<br/>43 fork commits, dropped by<br/>the v2.2, v2.3, v2.4, v6.1, v7.2, and v9.1 rebases,<br/>v3.0, v4.0, and v5.0"]
    LPART["Partly superseded upstream<br/>microsoft/openvmm#4703, #4704, #4764,<br/>#5297, #5328, #5329, and #5366<br/>adopted by the commits that they overlap"]
    B["OpenVMM fork base<br/>adf166954"]
    F["Recommended foundation fan-in<br/>before the microVM profile stack"]

    subgraph Independent["Parallel foundation PRs"]
        direction LR
        P01["PR01<br/>Build/test infrastructure<br/>U - 4 commits"]
        P02["PR02<br/>Mesh + sparse_mmap<br/>U - 2 commits"]
        P03["PR03<br/>PAL on Unix<br/>U - 1 commit"]
        P05["PR05<br/>Hypervisor fixes<br/>U - 3 commits"]
        P06["PR06<br/>Device hardening<br/>U - 1 commit"]
        P14["PR14<br/>Direct-boot loader<br/>U - 1 commit"]
        P32["PR32<br/>Chipset + device-model fixes<br/>U - 12 commits"]
        P33["PR33<br/>Host + backend fixes<br/>U - 18 commits"]
    end

    subgraph Generic["Generic snapshot and persistence chain"]
        direction LR
        P09["PR09<br/>Fallible VM lifecycle<br/>U - 7 commits"]
        P10["PR10<br/>CPU/clock state<br/>U - 15 commits"]
        P11["PR11<br/>Snapshot publication<br/>U - 5 commits"]
        P12["PR12<br/>Private-CoW restore<br/>U - 5 commits"]
        P13["PR13<br/>Virtio persistence<br/>U - 23 commits"]
        P31["PR31<br/>FUSE + virtio-fs fixes<br/>U - 31 commits"]
    end

    subgraph Product["Ordered microVM product stack"]
        direction LR
        P15["PR15<br/>Machine profile<br/>P - 13 commits"]
        P16["PR16<br/>Fixed virtio-MMIO ABI<br/>P - 7 commits"]
        P17["PR17<br/>Capture + authoritative restore<br/>P - 16 commits"]
        P18["PR18<br/>Host attachments<br/>P - 18 commits"]
        P19["PR19<br/>Block roles + tiers<br/>N/P - 18 commits"]
        P20["PR20<br/>Restore activation<br/>P - 11 commits"]
        P21["PR21<br/>Network policy + listeners<br/>P/N - 13 commits + 1 fixup"]
        P22["PR22<br/>Filesystem policy + aggregates<br/>P - 34 commits"]
        P23["PR23<br/>Authenticated control console<br/>N - 13 commits"]
        P24["PR24<br/>Managed workload/reporting<br/>N - 7 commits"]
        P25["PR25<br/>Management plane<br/>P - 9 commits"]
        P26["PR26<br/>Profiling benchmark<br/>U - 1 commit"]
        P27["PR27<br/>Safe writable-share symlinks<br/>U/P - 3 commits"]
    end

    subgraph Time["Time ABI and VP state stack"]
        direction LR
        P28["PR28<br/>NVX time ABI + CPU profiles<br/>P - 43 commits"]
        P29["PR29<br/>Pinned CPU profiles<br/>P - 17 commits"]
        P30["PR30<br/>VP state save/restore<br/>U - 68 commits"]
        Z["Fork-only tail<br/>F - 5 commits"]
    end

    LB --> B
    LPART --> B
    B --> P01
    B --> P02
    B --> P03
    B --> P05
    B --> P06
    B --> P09
    B --> P14
    B --> P32
    B --> P33

    P33 --> P09
    P09 --> P10
    P10 --> P11
    P33 --> P11
    P10 --> P12
    P11 --> P13
    P12 --> P13
    P13 --> P31

    P01 --> F
    P02 --> F
    P03 --> F
    P05 --> F
    P06 --> F
    P31 --> F
    P14 --> F
    P32 --> F
    P33 --> F

    F --> P15
    P15 --> P16
    P16 --> P17
    P17 --> P18
    P18 --> P19
    P19 --> P20
    P20 --> P21
    P21 --> P22
    P22 --> P23
    P22 --> P27
    P23 --> P24
    P24 --> P25
    P25 --> P26
    P26 --> P28
    P28 --> P29
    P29 --> P30
    P30 --> Z

    P13 -. "PR21 core can start early" .-> P21
    P13 -. "PR23 protocol/broker can start early" .-> P23
    B -. "247, 258, 262, and 264 can start early" .-> P30

    classDef upstream fill:#dbeafe,stroke:#2563eb,color:#111827;
    classDef profile fill:#dcfce7,stroke:#16a34a,color:#111827;
    classDef product fill:#fef3c7,stroke:#d97706,color:#111827;
    classDef fork fill:#fee2e2,stroke:#dc2626,color:#111827;
    classDef gate fill:#f3f4f6,stroke:#4b5563,color:#111827;
    classDef landed fill:#ede9fe,stroke:#7c3aed,color:#111827;

    class B,F gate;
    class LB,LPART landed;
    class P01,P02,P03,P05,P06,P09,P10,P11,P12,P13,P14,P26,P30,P31,P32,P33 upstream;
    class P15,P16,P17,P18,P20,P22,P25,P27,P28,P29 profile;
    class P19,P21,P23,P24 product;
    class Z fork;
```

## PR summary

Each count is of v9.1 commits, which include the fixups that the v3.0, v4.0, v5.0, v6.0, v7.0,
v8.0, and v9.0 reorganizations folded into them, and the commits after position 126 that the v9.1
mapping assigned to the PR, fixups among them; see
[How positions 127-424 were assigned](prs/README.md#how-positions-127-424-were-assigned),
[The v9.0 reorganization](releases/v9.0.md),
[The v8.0 reorganization](releases/v8.0.md),
[The v7.0 reorganization](releases/v7.0.md),
[The v6.0 reorganization](releases/v6.0.md),
[The v5.0 reorganization](releases/v5.0.md),
[The v4.0 reorganization](releases/v4.0.md), and
[The v3.0 reorganization](releases/v3.0.md).

| PR | Class | Topic | Actual positions | Actual commit range(s) | Count | Recommended direct dependency |
| --- | --- | --- | ---: | --- | ---: | --- |
| [PR01](prs/pr01.md) | U | Build and test infrastructure | 001-003, 423 | `701d97454..bbed09f23`, `141e54fdf` | 4 | Current upstream |
| [PR02](prs/pr02.md) | U | Host primitives: mesh and sparse_mmap | 004-005 | `d81e506fe..064fc44c7` | 2 | Current upstream |
| [PR03](prs/pr03.md) | U | Host primitives: PAL on Unix | 006 | `0cf29182c` | 1 | Current upstream |
| [PR04](prs/pr04.md) | U | Host primitives: PAL and PAL async on Windows | - | all landed upstream | 0 | Current upstream |
| [PR05](prs/pr05.md) | U | Hypervisor backend fixes | 007-009 | `4245e6f68..347662f40` | 3 | Current upstream |
| [PR06](prs/pr06.md) | U | Device fixes and hardening | 010 | `aa8a65595` | 1 | Current upstream |
| [PR07](prs/pr07.md) | U | Consomme resource bounding | - | all landed upstream | 0 | Current upstream |
| [PR08](prs/pr08.md) | U | Preparatory refactors | - | all landed upstream | 0 | Current upstream |
| [PR09](prs/pr09.md) | U | Fallible VM lifecycle | 011-014, 205, 236, 415 | `4ffbfc24e..d99aac1c7`, `06c2e525a`, `9690bdd18`, `e8f39b0b4` | 7 | PR33; adapt 397's lifecycle test to the fallible APIs in 011 and 236 |
| [PR10](prs/pr10.md) | U | Portable CPU and clock state | 015-027, 195, 237 | `23334b931..5a3ca457b`, `c2f9be73f`, `c6d107ff3` | 15 | PR09 |
| [PR11](prs/pr11.md) | U | Snapshot publication protocol | 028-031, 229 | `8d2177451..29fe9c7f8`, `12a24d7d2` | 5 | PR10 + PR33; position 229 uses the Windows path helper of 214 |
| [PR12](prs/pr12.md) | U | Immutable private-CoW restore | 032-036 | `256f17e8d..f950462c4` | 5 | PR10 |
| [PR13](prs/pr13.md) | U | Generic virtio persistence | 037-048, 207-209, 212-213, 233, 238, 306-307, 310, 422 | `6b403acb7..25a40460d`, `20a06606b..472f9da51`, `c7aba993f..ef8a544be`, `b43c9d67f`, `bd96ca323`, `b15daa960..8d1812bf0`, `b070aa372`, `6759958ec` | 23 | PR11 + PR12 |
| [PR14](prs/pr14.md) | U | Firmware-less direct boot, loader half | 049 | `70d2e2699` | 1 | Current upstream |
| [PR15](prs/pr15.md) | P | microVM machine profile and minimal chipset | 050-060, 185, 202 | `4b29cd30e..d81e48c4d`, `1556891a4`, `dc1328b31` | 13 | Foundation fan-in |
| [PR16](prs/pr16.md) | P | Fixed virtio-MMIO ABI and shared interrupt status | 061-064, 178, 308, 311 | `70ae3ac12..9695507eb`, `ce8b410c5`, `a429eccbb`, `293b4cd2b` | 7 | PR15 |
| [PR17](prs/pr17.md) | P | microVM snapshot capture and authoritative restore | 065-075, 224, 234-235, 312, 408 | `65822344b..113638a69`, `6e0162ef8`, `f93428e69..1cba99d89`, `a88605019`, `20bb087bc` | 16 | PR16 |
| [PR18](prs/pr18.md) | P | microVM host attachments and device persistence | 076-085, 158-159, 166-167, 220, 309, 336, 341 | `ebde9ba72..ac10bbd8c`, `f2c1ad158..fec39e1bc`, `ad86c84a0..86b79ee86`, `4aa53b4c0`, `e6bb0eadb`, `fe6127b65`, `79eff2b81` | 18 | PR17 |
| [PR19](prs/pr19.md) | N/P | Sandbox block roles and snapshot tiers | 086-088, 161-162, 171, 182-184, 186-187, 199, 210-211, 227, 230, 232, 239 | `776f10b90..31485283c`, `f399a8833..3f41353bf`, `e8c0eb824`, `37a002b69..2b5db242c`, `85d00de7d..9c99a6474`, `1ccc217cf`, `70728b2d2..29ebea857`, `f9821d031`, `66d344c34`, `3c5e1c71a`, `db18aa9b1` | 18 | PR18; position 230's PR20-dependent test portions move into 092, keeping the tuning checks and ordinary tuning coverage here |
| [PR20](prs/pr20.md) | P | Restore-time processor and memory activation | 089-095, 203, 221, 231, 373 | `2ce1c1a2f..9f83211df`, `aa6286c5c`, `cf0067074`, `4129f28ef`, `ef112b9d1` | 11 | PR19 |
| [PR21](prs/pr21.md) | P/N | Network egress policy and published listeners | 096-101, 163, 169, 173-174, 192-193, 271, 425 | `707a188ab..5bebad2f0`, `cc7b6fb54`, `800f7a019`, `ad8ca53ea..52494f0d6`, `33551a761..e24d4ee34`, `e45814f0d`, `64d6d9c81` | 13 + 1 fixup | PR20; core can start after PR13 |
| [PR22](prs/pr22.md) | P | Filesystem access policy and aggregate shares | 102-103, 160, 164-165, 168, 175, 194, 197, 330, 332-335, 339-340, 343, 345-350, 354-355, 362-364, 370, 381, 385, 390-391, 406 | `f1ef6d4eb..b87c53c5b`, `8b6bd0979`, `4670d9db7..53f9d847e`, `98d77f848`, `8b72df382`, `99a090a52`, `cdc2f2653`, `1244aee79`, `bbb8d6f79..472f99f3c`, `27f2c7631..e6651f51c`, `1b19f0ced`, `b3a177e92..08a738249`, `09ae50277..929b181c1`, `9ad7ef089..4ff262a94`, `84353b179`, `223b62a68`, `e3f04f11a`, `91b835ebb..c2984f7af`, `5a7bbaf49` | 34 | PR21 |
| [PR23](prs/pr23.md) | N | Authenticated control console | 104-113, 191, 411, 417 | `b967286ee..9e2b5ff68`, `ce13f5dc4`, `c15f1df5e`, `0e16ac085` | 13 | PR22; protocol/broker can start after PR13 |
| [PR24](prs/pr24.md) | N | Managed workload and outcome reporting | 114-118, 179, 201 | `bac8cfe66..8219e52d8`, `e2d3969ec`, `dd7a96cbf` | 7 | PR23 |
| [PR25](prs/pr25.md) | P | Management plane | 119-120, 198, 222-223, 254, 412, 414, 424 | `76c07514d..d532e1d74`, `60f6b7dae`, `1cc4b9662..03f960f1c`, `f1097da10`, `f18ece6ff`, `a33a16ce5`, `916843541` | 9 | PR24 |
| [PR26](prs/pr26.md) | U | Profiling benchmark | 121 | `5d07997d5` | 1 | PR25 in the current stack |
| [PR27](prs/pr27.md) | U/P | Safe symlinks for writable microVM shares | 125-126, 353 | `f0dc28e2c..283627522`, `62a49da5a` | 3 | PR22; position 125 can land independently |
| [PR28](prs/pr28.md) | P | NVX time ABI and CPU profiles | 127-143, 151, 153-155, 176, 188-190, 196, 200, 206, 215, 225-226, 228, 240-243, 249, 313-314, 378, 393, 399, 409 | `ed825f867..22cb64b9d`, `4ed2723db`, `4c17e2c06..755744a24`, `e74b7c8d6`, `e91c3435c..ad234945a`, `23e4940f4`, `ed6352bae`, `15c44e135`, `be26d28fa`, `5d1bddcf4..fe60a6c17`, `febf3ec26`, `c6d756d05..4bb524e3b`, `058737c89`, `b357586d6..9c58136fe`, `3f26c0e77`, `787bb1846`, `8330c7147`, `b390d3cb9` | 43 | PR26 in the current stack |
| [PR29](prs/pr29.md) | P | Pinned CPU profiles | 144-149, 156-157, 216-219, 257, 276, 280, 394, 407 | `65ff47415..f0aca53e9`, `fb92f712d..12299b087`, `30a7eecdc..bcc1a461f`, `0468d9d4f`, `ff1093441`, `a3d2f5f81`, `e187dfb82`, `af8adf373` | 17 | PR28 |
| [PR30](prs/pr30.md) | U | VP state save and restore | 150, 244-248, 258-269, 272-275, 277-279, 281-305, 371-372, 375-377, 379, 382-384, 392, 400, 410, 413, 416, 418-421 | `8ac5c873e`, `96df62ced..c7959388b`, `fb8d725f8..fcb047016`, `a20a7b5bc..0445c3a92`, `f69ca724e..d22bf16d2`, `ad3443e0c..ee30b0a74`, `d1f8d61df..1cb756f3a`, `fb5acb225..0e4ad8f11`, `c1971ea68`, `49008395a..ae05eb426`, `4ccbafa01`, `4bf337aa8`, `968a90365`, `eb3b8dfd2`, `e668dbb1c`, `028fe3875..b1e6cbef8` | 68 | PR29; positions 247, 258, 262, and 264 can land independently |
| [PR31](prs/pr31.md) | U | FUSE, virtio-fs, and lxutil fixes | 317-329, 331, 337-338, 342, 344, 351-352, 356, 358, 361, 365-368, 386-389 | `b4f22016c..4a1bd2558`, `ddf561b26`, `3ad20f625..a4e970ab1`, `0ad838934`, `1e706716d`, `8fc89af74..ec9b23350`, `f91821ef4`, `2f64e45b3`, `a30764dc4`, `4a7c9d0ca..44db9880d`, `e2b930b92..1852802f3` | 31 | PR13 in the current stack; positions 317-319, 337, 342, 351, 386, 388, and 389 can land independently. Keep the generic fixes and tests here; move 329/331's persistence tests into PR18's 083, 338/352's policy tests into PR22's 160, and 387's confinement tests into PR27's 125. Adapt 331's inode test to the infallible constructor, moving its fallible call into PR22's 330. Move 361's microVM test cases and alias preflight changes into PR18's 081, and its `validate_confined_object` call into PR27's 126 |
| [PR32](prs/pr32.md) | U | Chipset and device-model fixes | 250-253, 255-256, 315-316, 357, 359-360, 369 | `96841bf0a..bf7f7d3bf`, `4f2ed4340..561dea8a1`, `0ca50a22e..c7102b3ec`, `906f7baea`, `7ef8e57f4..d01566ef9`, `ae3c41d86` | 12 | Current upstream; the first test of 256, which needs PR15's 185, moves into PR15, and the tests of 251 and 252 meet a test of PR28's 134 only in their file |
| [PR33](prs/pr33.md) | U | Host and backend fixes | 152, 170, 172, 177, 204, 214, 270, 374, 380, 395-398, 401-405 | `d65e26dc8`, `ed38e04bd`, `6da3754dc`, `a7cb9c5c7`, `0ff0cdecf`, `81a8bfcff`, `58e14ad5a`, `e3bfba8e2`, `47ffccfce`, `80116d8bd..3d85399d3`, `ad9eac2ff..a5b7298ef` | 18 | Current upstream; 204's snapshot publication fixture and tests, which need PR11's APIs and PR19's paired scratch, move into PR19's 087, retaining the PAL implementation and tests here. The changes of 214 to PR24's 117 and of 396 to a test of PR32's 316 move into those commits. Adapt 397's lifecycle test to upstream's infallible start and stop APIs, moving their result handling into PR09's 011 and 236; 396-398, 401, and 403 otherwise meet chain commits only beside the lines that they change |
| [Fork tail](prs/fork-tail.md) | F | CI guards, NVX wire compatibility, and the KVP test | 122-124, 180-181 | `2365ebbda..b548adee3`, `ce5703c40..47157a30a` | 5 | PR30; do not submit upstream |
