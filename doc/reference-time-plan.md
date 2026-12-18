# Moving the Time ABI to Hyper-V Reference Time

**Design plan.** Status: proposed. The design decisions were settled on
2026-12-11 ([1.11](#111-design-decisions)). The feasibility spike ran its
first checks, on WHP and KVM on one workstation, and settled D1 on MSHV,
and later phases ran the rest but one
([phase 0](#phase-0-feasibility-spike)). Phase 1, which changes no
behavior, is done
([phase 1](#phase-1-cpu-profiles-out-of-the-time-abi)), and so are phase 2,
which adds the reference-time mode behind an opt-in
([phase 2](#phase-2-partition-profile)), phase 3, with which the mode
captures and restores snapshots
([phase 3](#phase-3-capture-restore-and-samples)), and phase 4, which
rejects guest TSC writes on KVM and WHP and found that MSHV cannot
([phase 4](#phase-4-guest-tsc-write-policy)). Phases 5 through 8, the NVX
kernel, guest agents and public API, host, scripts, CI, and documentation,
landed together as the switch, so NVX's time ABI runs on reference time
([phase 5](#phase-5-nvx-kernel)); phase 9 validated it across hosts, at
another TSC rate, against the raw-TSC mode's performance, and in 24-hour
soaks ([phase 9](#phase-9-validation-and-the-switch)); and phase 10 removed
the raw-TSC mode from OpenVMM and its flag from NVX, in #2747, and then the
machinery that advanced the VM's clocks across a downtime
([phase 10](#phase-10-deletion)), and later the snapshot's saved TSC and
LAPIC rates. Last updated: 2026-12-18.

This plan moves the [time ABI](design/3.2-clock-and-time.md) from a raw
invariant TSC, behind a hypervisor identity that OpenVMM serves itself, to
the Hyper-V reference TSC page that KVM, MSHV, and WHP already implement.
Where Linux would fall back to the reference-counter MSR, the guest fails
explicitly instead. The time ABI keeps its name, and no ABI or format
version changes: the contract changes in place, without backward
compatibility (D9 and D13).
[Part 1](#part-1-architecture) defines the architecture: the guest-visible
contract, the lifecycle, the failure model, and what each backend provides.
[Part 2](#part-2-implementation) defines how to build, validate, and land
it.

The evidence comes from an uncommitted prototype: a backend probe and an
OpenVMM switch that boots NVX's kernel without today's time ABI. It ran on a
local workstation and 24 Azure CI runners, and the feasibility spike
extended it on that workstation;
[Appendix A](#appendix-a-prototype-evidence) summarizes the results.

## Summary

- **Clock.** The guest's only clock becomes Linux's
  `hyperv_clocksource_tsc_page`, which also drives the scheduler clock and
  the vDSO. The hypervisor keeps the page's scale and offset current, so
  reference time stays continuous when the TSC's rate or offset changes,
  including after a restore on a host with another TSC rate.
- **Partition profile.** Every backend exposes its own Hyper-V
  implementation under one privilege mask, `0xa60`: hypercall MSRs, VP index,
  the reference TSC page, and the frequency MSRs. OpenVMM:
  - presents the same identity leaves on every backend;
  - withholds the reference counter, so that a fallback read raises #GP;
  - rejects guest writes of the TSC on KVM and WHP; on MSHV, whose
    hypervisor offers no intercept of them, a write invalidates the page.
- **Explicit failure.** A guest kernel patch panics on an invalid page
  instead of reading the reference counter. A broken clock therefore stops
  the VM with a fixed message.
- **Downtime.** Guest time follows Linux's suspend semantics. Monotonic time
  and the scheduler clock hide a snapshot's downtime, as if the VM had been
  paused, while boot time and the wall clock count it, through a guest
  kernel patch.
- **What stays.** CPU profiles, downtime selection, which now feeds boot
  time, time samples, wall-clock discipline, and the restore packet stay.
- **What goes.** The TSC-only parts go: the declared rate, the ±250 ppm
  restore window, the measured guest TSC offset, and the synchronized TSC
  set with its downtime-advanced target and host-time pairing. Only KVM
  keeps a single common TSC-offset write. Because guest time no longer
  jumps at restore, the LAPIC-timer advance, the VM-time and RTC advance,
  stall suppression, and the downtime bounds go too.
- **Code.**
  - OpenVMM deletes about 8,000 lines of clock contract, rewrites its
    3,400-line time orchestrator, and reworks 5,900 lines of restore
    services. Its 30,600 lines of CPU profiles stay.
  - NVX rewrites its guest time module and time scripts, enables
    `CONFIG_HYPERV`, and changes the snapshot, packet, and sample formats in
    place. Existing snapshots fail to restore and must be recaptured.
- **Delivery.** The change lands in stages: an opt-in OpenVMM mode, one NVX
  pull request that switches, then the deletion, as soon as the switch is on
  `dev`. It takes an estimated 10–18 engineer-weeks, starting with a
  one-week feasibility spike.

## Part 1: Architecture

### 1.1 Background

Today, the time ABI gives the guest one stable clock that behaves the same
on KVM, MSHV, and WHP. It does so by making the raw invariant TSC the only
clocksource:

- OpenVMM serves a minimal Hyper-V identity itself on every backend, with
  privileges `0x8860`: hypercall MSRs, VP index, frequency MSRs, and
  invariant-TSC control.
- It declares the TSC rate `F` through the frequency MSR.
- The guest marks the TSC reliable, which disables the kernel's clocksource
  watchdog and TSC-warp checks, whose false positives the design set out to
  end.

To keep the TSC a valid clock across a snapshot, restore:

- accepts only a host whose native rate lies within 250 ppm of `F`;
- sets every processor's TSC to one target at one host instant;
- pairs host UTC with the guest TSC through a measured offset.

That contract has three costs:

- an identity and MSR surface that OpenVMM serves itself on three backends;
- a TSC orchestration that each backend implements differently;
- a restore window that refuses a host of the snapshot's CPU generation
  whose TSC rate differs from the cold-boot host's by more than 250 ppm, as
  between SKUs with different base clocks. The guest kernel converts TSC
  cycles to time at the rate that it read at cold boot and never
  recalibrates. Afterwards, it can correct its clocks' rate by at most
  ±500 ppm, and the host's own clock correction needs half of that.

None of it uses OpenVMM's own Hyper-V support.

The hypervisors already implement a clock built for this problem.

- **The page.** The Hyper-V reference TSC page holds a scale and an offset
  that turn the TSC into reference time, in 100 ns units. The hypervisor
  rewrites them whenever the TSC's rate or offset changes.
- **Linux.** The `hyperv_timer` driver uses the page as the clocksource,
  the scheduler clock, and the vDSO clock, and it needs no ACPI, PCI, or
  VMBus.
- **OpenVMM.** It already:
  - saves and restores reference time and the page MSR
    (`virt::x86::vm::ReferenceTime` and `ReferenceTscPage`);
  - reads reference time on every backend
    (`vmcore::reference_time::GetReferenceTime`);
  - freezes partition time on MSHV and WHP (`virt::PartitionTimeControl`).
    Its partition unit already does so when it stops for a save.

The [non-goals](design/1.2-non-goals.md) exclude paravirtual clocks and name
the reference TSC page among them. This plan lifts that exclusion for the
page alone.

### 1.2 Goals and Non-Goals

Goals:

1. One guest clock, the reference TSC page, with the same guest-visible
   behavior on KVM, MSHV, and WHP.
2. Explicit failure: nothing falls back to the reference-counter MSR or to
   another clocksource, and a broken clock stops the VM with a stable
   reason.
3. Linux's suspend semantics across capture and restore, including on a
   host with another TSC rate: monotonic time hides a snapshot's downtime,
   and boot time and the wall clock count it.
4. Everything that does not depend on the TSC being the clock stays.
5. Less custom code: each hypervisor's Hyper-V implementation and OpenVMM's
   existing reference-time support do the work.

Non-goals:

- The reference-counter MSR, even as a fallback.
- Synthetic timers, SynIC, VMBus, the enlightened APIC, enlightened TLB-flush
  and IPI hypercalls, and paravirtual spinlocks.
- Restore across backends or CPU generations, which CPU profiles still
  refuse.
- Backward compatibility: no ABI or format version changes, and nothing
  keeps the snapshots, guests, or APIs of the raw-TSC time ABI working
  (D13).
- Unpatched guest kernels. Today's time ABI needs no kernel patch, but the
  explicit failure and the boot-time accounting rely on NVX's patches
  ([1.4](#14-guest-visible-contract)). Every NVX guest boots that kernel.
- The raw TSC as a clock for software. It stays readable and continuous, but
  a restore can change its rate, and it does not count downtime.
- Live migration and capture-and-continue, as today.

### 1.3 Overview

```mermaid
flowchart LR
  subgraph Guest["Guest: NVX Linux with CONFIG_HYPERV"]
    CS["Page clocksource,<br/>sched_clock, vDSO"]
    LT["One-shot LAPIC timer"]
    AG["Guest agents: checks,<br/>watcher, wall clock"]
  end
  subgraph HV["Hypervisor: KVM, MSHV, or WHP"]
    PG["Reference TSC page"]
    MSR["Granted synthetic MSRs"]
  end
  subgraph VMM["OpenVMM"]
    PROF["Partition profile and CPU profile"]
    LIFE["Capture and restore of reference time<br/>and LAPIC timers, downtime selection"]
    PORT["Time samples and restore packet"]
  end
  NVX["nvx host"]
  CS -->|reads| PG
  PROF -->|configures| HV
  LIFE -->|freezes, reads, and sets time| HV
  PORT -->|host UTC with reference time| AG
  NVX -->|launches, captures, restores| VMM
```

| Layer | Responsibility |
| --- | --- |
| Guest kernel | Reads all time through the page, uses the one-shot LAPIC timer as its only tick device, panics if the page is invalid, and adds a restore's downtime to boot time |
| Guest agents | Check the profile at boot, capture, and restore, watch for violations, inject the downtime at repair, and discipline the wall clock from time samples |
| Hypervisor | Maintains the page, serves the synthetic MSRs that the profile grants and faults the rest, and freezes partition time (MSHV, WHP) |
| OpenVMM | Applies the profile and the CPU profile, rejects guest TSC writes on KVM and WHP, captures and restores reference time and the LAPIC timers, selects the downtime, serves time samples and the restore packet, and records the time contract in the manifest |
| `nvx` | Launches, captures, and restores VMs, keys snapshots, and qualifies hosts with `doctor` |

### 1.4 Guest-Visible Contract

The time ABI's contract becomes a fixed subset of the standard Hyper-V guest
interface, plus the CPU time bits and NVX's restore rules. It keeps its name,
its version, and its row in the
[contracts table](design/1.5-compatibility-and-versioning-model.md), whose
text changes in place (D9 and D13).

#### Identity

**Table 1.** Identity leaves on every backend.

| Leaf | EAX | EBX | ECX | EDX |
| --- | --- | --- | --- | --- |
| `0x40000000` | `0x40000005`, the highest leaf | `"Micr"` | `"osof"` | `"t Hv"` |
| `0x40000001` | `"Hv#1"` | 0 | 0 | 0 |
| `0x40000002` | `0x0058564e` (`"NVX"`) | `0x00010000`: time ABI 1.0, unchanged | 0 | 0 |
| `0x40000003` | `0x00000a60`: the privileges | 0 | 0 | `0x00000100`: frequency MSRs available |
| `0x40000004` | 0: no recommendations | `0xffffffff`: never notify a long spin wait | 0 | 0 |
| `0x40000005` | VP count | VP count | 0 | 0 |

The privileges are hypercall MSRs, VP index, the reference TSC page, and the
frequency MSRs; see [Appendix B](#appendix-b-hyper-v-privileges). Linux
recognizes Hyper-V only with the first two privileges and a highest leaf of
at least `0x40000005`. Every other leaf from `0x40000006` to `0x4fffffff`
reads zero, as today, and CPUID leaf 1 sets the hypervisor
bit.

The leaves also state the partition's actual grant. OpenVMM sets the
synthetic processor features of MSHV and WHP to the same privileges. Their
feature bank encodes them differently: it puts hypervisor-present and Hv#1
in bits 0 and 1, hypercall access in bit 7, and VP-index access in bit 8,
so the bank for Table 1 is `0xb83`, not `0xa60`. On KVM, OpenVMM enables
`KVM_CAP_HYPERV_ENFORCE_CPUID`, so KVM enforces the CPUID that OpenVMM
programs. The hypervisor therefore raises #GP on every other synthetic MSR,
the reference counter included.

OpenVMM presents these exact values on every backend, whatever the
hypervisor would present:

- **KVM** takes them from the CPUID table that OpenVMM programs.
- **WHP** answers the range with Hyper-V leaves of its own once the
  partition has synthetic processor features, so every leaf of the range
  that the effective CPUID lists exits, the explicit zero leaves included,
  and OpenVMM answers from its table.
- **MSHV** takes per-leaf CPUID intercept results, which it applies to this
  range while its Hyper-V interface is on, as phase 0 showed; see
  [D1](#111-design-decisions).

Fixed values keep host-specific bits out of the guest. The prototype saw
hints of `0x220`, `0x228`, `0x40220`, and `0x40228` on different MSHV and
WHP hosts. Its features were `0x40130` on MSHV and WHP but `0x100` on KVM.

#### MSRs

**Table 2.** Synthetic and time MSRs.

| MSR | Name | Guest access |
| --- | --- | --- |
| `0x40000000` | Guest OS ID | Read and write |
| `0x40000001` | Hypercall | Read and write. The guest enables the hypercall page, but the profile recommends no hypercall, and Linux makes none |
| `0x40000002` | VP index | Read |
| `0x40000021` | Reference TSC | Read and write: the page's guest physical address and enable bit |
| `0x40000022` | TSC frequency | Read: the backend's TSC rate in Hz |
| `0x40000023` | APIC frequency | Read: the backend's LAPIC timer rate in Hz. It is 1 GHz on KVM and 200 MHz on MSHV and WHP, as today |
| `0x40000020` | Reference counter | #GP |
| Any other MSR from `0x40000000` to `0x400001ff` | | #GP |
| `0x10` | `IA32_TSC` | Read. A write raises #GP on KVM and WHP; on MSHV, it invalidates the page for good |
| `0x3b` | `IA32_TSC_ADJUST` | #GP, as today |
| `0x6e0` | `IA32_TSC_DEADLINE` | #GP, as today |

Rejecting TSC writes protects the clock. Under today's time ABI, a guest TSC
write moved only that processor's clock. Under reference time, it
invalidates the page permanently on MSHV and WHP and makes reference time
jump on KVM; see [Appendix A](#appendix-a-prototype-evidence). KVM and WHP
reject it. MSHV's hypervisor offers no intercept of it
([phase 4](#phase-4-guest-tsc-write-policy)), so there the write invalidates
the page, and the guest stops at its next clock read with P1's panic, as
for any invalid page, instead of keeping wrong time. The MSR pinning of CPU
profiles stays as it is: AMD's configuration MSRs, `HWCR`, `DE_CFG`, and
the PMU.

#### CPU Time Bits

The CPU time bits are
[today's](design/3.2-clock-and-time.md#323-cpu-time-bits), unchanged.
OpenVMM applies them over the CPU profile.

**Table 3.** CPU time bits.

| Leaf and bit | Value | Reason |
| --- | --- | --- |
| `0x1` ECX[31]: hypervisor | 1 | Linux reads the identity leaves only when it is set. Without a CPU profile, OpenVMM's KVM backend copies it from KVM, which clears it on the Azure KVM hosts |
| `0x1` ECX[24]: TSC-deadline timer | 0 | The LAPIC timer runs in one-shot mode only |
| `0x6` EAX[2]: ARAT | 1 | Without it, Linux keeps the PIT and registers it as the broadcast device. MSHV and WHP clear this bit natively |
| `0x7.0` EBX[1]: `IA32_TSC_ADJUST` | 0 | |
| `0xa`, `0x15`, and `0x16` | 0 | No PMU; the frequency MSRs give the rates |
| `0x80000001` EDX[27]: RDTSCP | 1 | |
| `0x80000007` EDX[8]: invariant TSC | 1 | Each secondary processor then reuses the delay calibration of a processor already online in its socket. Bringing up a processor took 1–3 ms with this bit and 147–160 ms without it |

Under the profile, the invariant-TSC bit no longer makes the TSC a clock.
Linux marks the TSC unstable on Hyper-V unless it may use the invariant-TSC
control, which the profile withholds. The bit therefore only describes the
host's TSC.

#### Clocks and Timers

After boot, the guest must be in this state, which the guest agents check:

- The kernel detected Hyper-V with exactly the privileges of Table 1.
- `hyperv_clocksource_tsc_page` is the current clocksource and the only
  available one, and the TSC is marked unstable. The scheduler clock and the
  vDSO read the page.
- Every online CPU's tick device is the LAPIC timer in one-shot mode. No PIT,
  HPET, synthetic timer, or broadcast device exists.
- The LAPIC timer is never periodic and never in TSC-deadline mode after
  boot, and PIT channel 0 never counts after boot.
- The kernel took its TSC rate and LAPIC timer period from the frequency
  MSRs.

Capture and restore still reject an armed periodic or TSC-deadline LAPIC
timer and a counting PIT channel 0, as
[today](design/3.2-clock-and-time.md#325-clocksource-tick-and-timers).

#### Guest Kernel

The NVX kernel enables `CONFIG_HYPERV`, which brings in
`CONFIG_HYPERV_TIMER`, and P4's `CONFIG_NVX_SLEEP_INJECTION`, and leaves
`CONFIG_HYPERV_VMBUS` off. It carries the patches of Table 4.

**Table 4.** Kernel patches.

| Patch | Change | Status |
| --- | --- | --- |
| P1 | `read_hv_clock_msr()` panics instead of reading the MSR when the reference counter is not granted, with "Hyper-V: the reference TSC page is invalid and the reference counter is unavailable". Every clock read that finds the page invalid falls back through this helper: `read_hv_clock_tsc()`, which the clocksource and the scheduler clock use, and `read_hv_clock_tsc_cs_snapshot()`. The clock reads that the panic itself makes, such as its log's timestamps, read 0 instead of panicking again | Patch [`0006`](../kernel/patches/0006-hyperv-panic-when-no-clock-remains.patch), run on all backends |
| P2 | `hv_cpu_init()` enables the VP assist page only when the APIC-access privilege allows it. Linux 7.3 writes it unconditionally, and under `0xa60`, the write raises #GP and the kernel logs an unchecked MSR access | Patch [`0007`](../kernel/patches/0007-hyperv-vp-assist-page-only-with-its-privilege.patch); no target logs the warning |
| P3 | `hyperv_init()` installs the synthetic-timer clock-event setup only when synthetic timers are granted, so the kernel stops logging "stimer setup failed with error -22" | Patch [`0008`](../kernel/patches/0008-hyperv-synthetic-timers-only-when-granted.patch); no target logs the failure |
| P4 | A root-only file, `/sys/kernel/nvx/sleep_injection`, injects a sleep interval into timekeeping, as a resume from suspend does: boot time and the wall clock advance by the interval, while monotonic time and the scheduler clock don't. The guest's repair writes `<generation ID> <downtime>` to it once: the VM process's [generation ID](design/5.5-restore-protocol.md#556-generations) in 32 hexadecimal digits, and the restore's downtime in decimal nanoseconds. A read returns the generation ID of the last injection, or `none`. Linux does this in `__timekeeping_inject_sleeptime()`, but builds its public entry point, `timekeeping_inject_sleeptime64()`, only with `CONFIG_PM_SLEEP` and `CONFIG_RTC_HCTOSYS_DEVICE`, both off in the NVX kernel. P4 refuses, without changing either clock, the generation ID of the last injection (`EALREADY`), any other format (`EINVAL`), and an interval that would take boot time or the wall clock past what the kernel represents (`ERANGE`): its signed 64-bit nanoseconds, less the 30 years of uptime that `settimeofday()` reserves (`TIME_SETTOD_SEC_MAX`). Linux's helper checks only the interval, and skips an invalid one with a warning | Patch [`0009`](../kernel/patches/0009-timekeeping-nvx-downtime-injection.patch), run on all backends |
| `0005` | The [scheduler charge cap](../kernel/patches/0005-sched-charge-at-most-a-second-at-once.patch), unchanged. Restore no longer moves the scheduler clock, but a host suspend still can | Kept as a guard |

P2 must not null the VP assist page array: `hyperv_init()` treats a null
array as an allocation failure and stops initializing Hyper-V. P1 and P4
stay NVX-only, and P2 and P3 go upstream as fixes. The command line still
carries no clock parameter, and the forbidden list keeps today's entries.

### 1.5 Lifecycle

This section uses this notation:

- `R_c`: reference time at the capture anchor.
- `T_c`: the first processor's TSC at the capture anchor.
- `D`: the downtime.

#### Cold Boot

1. OpenVMM builds the partition with the profile and the CPU profile.
   Reference time is zero at reset.
2. The guest enables the page in `ms_hyperv_init_platform()`, before it would
   otherwise register a TSC clocksource.
3. Before readiness, the guest takes one time sample, steps its realtime
   clock to host UTC, and holds the host's frequency correction, as today.

#### Capture

1. Guest preparation no longer holds a frequency correction or suppresses
   stall detection: guest time doesn't jump at restore, and P4 adds the
   downtime to boot time and the wall clock exactly.
2. Quiesce stops the state units in their dependency order. On MSHV and
   WHP, the partition unit's stop freezes partition time.
3. The capture anchor is the instant at which guest time stops:
   - **MSHV and WHP.** The anchor is the partition unit's freeze. OpenVMM
     dates it with host clock reads around the freeze call and pairs it with
     `R_c`. It records them every time the partition unit freezes time.
   - **KVM.** KVM cannot freeze time, so the anchor follows the save of
     step 4. As soon as every processor's LAPIC state and TSC are saved,
     before the memory, OpenVMM reads the KVM clock together with host UTC
     and the host TSC (`KVM_GET_CLOCK` with `KVM_CLOCK_REALTIME` and
     `KVM_CLOCK_HOST_TSC`), from which it derives `T_c`. That read is the
     anchor, so every saved count precedes it.
4. OpenVMM saves:
   - each processor's state, the TSC included;
   - the LAPIC timers;
   - the Hyper-V state: the guest OS ID, the hypercall page, the page MSR,
     and, on MSHV and WHP, the page's sequence number
     (`ReferenceTscSequence`).

   On MSHV and WHP, frozen time gives all of it one instant. On KVM, the
   save dates each LAPIC count with the TSC read after it, as today, and
   capture counts each count down to the anchor at this host's TSC rate, by
   [today's tick rule](design/3.2-clock-and-time.md#325-clocksource-tick-and-timers):
   a timer that the ticks expire gets a count of zero and its interrupt
   queued, unless its entry is masked. Saving before the anchor makes this
   exact; a save after it would find a timer that expired in between at
   zero, without the count that it had at the anchor. The snapshot thus
   holds each timer as of the anchor on every backend, so no restore needs
   the capturing host's TSC rate, which differs from the guest's boot rate
   after a cross-host restore.
5. The manifest records the time contract; see
   [1.9](#19-snapshot-format-and-compatibility).

A capture that rolls back after its anchor resumes guest time from `R_c`
on every backend, so the guest sees the quiesce as a pause, as it sees a
restore's downtime. MSHV and WHP thaw partition time, which resumes where
the freeze stopped it. KVM rolls back as an in-place restore without
downtime: it writes the common TSC offset that targets `T_c`, sets its
clock to `R_c`, and re-applies the LAPIC state as of the anchor, counted
down as restore's step 4 counts it. The discipline then corrects the wall
clock, but boot time loses the pause, which lasts at most as long as the
capture.

Only KVM can roll back before its anchor, from a failure before the
processors' save ends
([capture transaction](design/5.3-snapshot-protocol.md#533-capture-transaction),
steps 5 through 7): the INIT and SIPI check, the time contract's LAPIC and
PIT checks, or a processor state that the save can't represent. On MSHV and
WHP, the freeze that anchors the capture comes with the quiesce, before
every failure that rolls back. Such a KVM capture has no `R_c`, `T_c`, or
complete set of saved timers, and needs none: KVM's clock, the TSCs, and the
LAPIC timers ran on through the quiesce. The rollback therefore starts the
state units again without touching time, and the guest sees the quiesce as
elapsed time, as after a long preemption, with every clock continuous.

#### Restore

1. Preflight runs today's backend, CPU-profile, and CPUID checks. It also
   checks the backend's reference-time capabilities; see
   [1.8](#18-backend-obligations).
2. OpenVMM builds the partition, with time frozen on MSHV and WHP, and
   restores the saved state. Each processor's TSC resumes from its value at
   the capture anchor:
   - On MSHV and WHP, the restore writes the saved TSCs while time is
     frozen.
   - On KVM, it writes one common `KVM_VCPU_TSC_OFFSET` that targets `T_c`
     to every vCPU, as the time ABI does today. It never writes `IA32_TSC`,
     because KVM's TSC synchronization heuristic can discard a host write of
     that MSR.
3. OpenVMM sets reference time to `R_c`. On MSHV and WHP, its existing
   restore of the saved `ReferenceTime` element does so while time is
   frozen, since frozen time gave the element the anchor's value. On KVM,
   whose saved element precedes the anchor, it sets the KVM clock to `R_c`
   with `KVM_SET_CLOCK`, which also recomputes KVM's page.
4. Each LAPIC timer resumes with its count at the anchor, which the
   snapshot holds, and doesn't advance by `D`. Restore still applies the
   tick rule to the restored time that has run when it sets the timer, so
   that the timer keeps step with reference time and one whose deadline has
   passed expires with its interrupt queued. On MSHV and WHP, that time is
   zero, since time stays frozen until step 6; on KVM, it is the reference
   time past `R_c`.
5. VM time and the RTC resume from their saved values without advancing.
   They then trail reference time by the restore latency, and the RTC trails
   host UTC by `D`, which no NVX guest observes: its PIT is off, and its
   kernel reads the RTC only at cold boot.
6. On MSHV and WHP, OpenVMM thaws partition time.
7. The restore anchor is the instant at which reference time restarts:
   `KVM_SET_CLOCK` in step 3 on KVM, and the thaw on MSHV and WHP. OpenVMM
   dates it with host clock reads around that call, as it dates the
   capture's freeze. `D`, the host time from the capture anchor to the
   restore anchor, is selected exactly as
   [today](design/3.2-clock-and-time.md#328-downtime-and-continuity):
   within one host boot, from host monotonic time, and otherwise from host
   UTC. Reference time counts what follows the restore anchor and `D` what
   precedes it, so the restore's own work is counted once. `D` no longer
   moves a clock that OpenVMM keeps, so no policy bounds it. It only reaches
   the guest.
8. While every processor is still stopped, OpenVMM seals the time fields of
   the restore packet, the downtime and its source, as today. The packet's
   `downtime_ns` stays unsigned, so OpenVMM encodes `max(D, 0)`: a negative
   `D`, from a host UTC step back between hosts, reaches the guest as zero.
9. OpenVMM starts the state units, which release the processors.
10. The guest's repair writes the packet's downtime to P4, which adds it to
    boot time and the wall clock, and then steps the wall clock to host UTC
    from a time sample, as today. P4 refuses an interval that either clock
    can't represent; see [1.7](#17-failure-model).

At the restored guest's first instruction, reference time is `R_c` plus at
most the restore latency. Monotonic time and the scheduler clock therefore
resume where they stopped, as after a pause, and after repair, boot time and
the wall clock have advanced by `D`, as after a suspend. The destination
hypervisor computes the page's scale for its own TSC rate and the page's
offset for the restored TSC, so reference time stays continuous whatever the
destination's TSC rate. The raw TSC resumes from its capture value.

The capture can stop a processor in the middle of a page read, between the
reader's two reads of the page's sequence number. That reader retries only
if the restored page's sequence number differs from the saved one; if they
match, it combines a pre-capture scale or offset with a post-restore TSC and
returns a wrong time without failing. Two mechanisms rule this out:

- **KVM.** The page lies in guest RAM, and KVM increments the sequence
  number that it finds there when it rewrites the page.
- **MSHV and WHP.** OpenVMM writes the saved `ReferenceTscSequence` back
  before it sets reference time, so that the next page update moves the
  sequence number past it. On WHP, phase 0 saw the thaw do so. Without
  that write, a WHP partition built for a restore starts its page at
  sequence 1, as a freshly booted partition does, which matches the saved
  sequence of a page that was never updated. Phase 3 saw the same on MSHV,
  whose register is `0x0009001A`: without the write, the restored page
  kept the saved sequence, 2.

Phase 0 checks this by stopping a processor between the loads of a page
read. In a restore into a new partition on the same host, the reader
retried on KVM, and on WHP only with the sequence written back; phase 3's
virt backend test makes the same check on every backend, and found that
the reader retries on MSHV too, only with the sequence written back; see
[Appendix A](#appendix-a-prototype-evidence).

### 1.6 Time Samples and Wall Clock

Selector `0xa7` keeps the 48-byte layout and the version of today's
samples. Two fields change meaning in place:

```text
offset size field
     0    1 version = 1, unchanged
    16    8 reference_time  u64, little-endian, guest reference time in
                            100 ns units at the instant of utc_ns
    32    8 correction      i64, little-endian, ppm scaled by 2^16: how fast
                            host UTC runs against reference time
```

**Pairing.** KVM reads reference time and host UTC atomically
(`KVM_GET_CLOCK` with `KVM_CLOCK_REALTIME`). MSHV and WHP bracket a
reference-time read with host UTC reads and keep the tightest of up to 16
brackets, as today's TSC pairing does. `pairing_ns` bounds the distance.
Nothing measures a guest TSC offset any more, so `E_TSC_ANCHOR` goes.

**Guest checks.** The guest checks each sample against its own reference
time, which it reads around the latch, as it reads its TSC today.

**Discipline.** The discipline is unchanged except that `correction` no
longer carries a restore's rate deviation. Reference time runs at the
hypervisor's rate wherever the guest runs, so only the host's own correction
of host UTC remains.

**Host qualification.** Qualification bounds how fast host UTC runs against
reference time, rather than how fast the TSC runs against the declared rate.
With no rate tolerance to reserve, the whole ±500 ppm that the kernel
allows, less a margin, is available.

### 1.7 Failure Model

**Table 5.** Failures and their outcomes.

| Failure | Detected by | Outcome |
| --- | --- | --- |
| The backend lacks a capability that the profile needs | OpenVMM preflight | Start or restore fails before any processor runs, with a stable code |
| MSHV or WHP presents identity leaves other than Table 1 | OpenVMM preflight, which reads VP 0's leaves | As above |
| KVM's clock is not TSC-stable, so KVM would publish an invalid page | OpenVMM preflight, which checks `KVM_CLOCK_TSC_STABLE` | As above |
| Setting reference time fails | OpenVMM restore | Restore fails before any processor runs |
| The downtime is negative, because host UTC moved back between hosts | OpenVMM restore | OpenVMM sends a downtime of zero, so the guest adds nothing to boot time and steps the wall clock back to host UTC |
| Boot time or the wall clock can't represent the downtime, which only a host UTC centuries off gives | P4, during guest repair | P4 changes neither clock, and the repair fails as its time steps fail today: a violation event and power-off with status 195 |
| A snapshot of the raw-TSC time ABI, or an older guest or OpenVMM | OpenVMM restore; the guest's conformance checks | Restore refuses an old snapshot with `E_MANIFEST_TIME`, and a mismatched guest powers off with status 193; see [1.9](#19-snapshot-format-and-compatibility) |
| The page becomes invalid while the guest runs | Guest kernel (P1) | P1's panic, then a triple fault (`panic=-1 reboot=t`), on which OpenVMM ends the VM with status 196, a guest crash's, as `nvx` asks it to with `--guest-crash-action`; the console holds P1's message |
| On a nested KVM host, Hyper-V reenlightenment changes the L1 TSC, and KVM leaves the page valid but stale | Nothing in the guest or OpenVMM | Host qualification excludes such hosts until KVM requests a page update on reenlightenment; see [2.8](#28-risks) |
| The guest reads the reference counter | Hypervisor | #GP. The violation watcher reports the unchecked MSR access and powers the guest off |
| The guest writes `IA32_TSC_ADJUST`, or `IA32_TSC` on KVM or WHP | OpenVMM's MSR policy | #GP; the clock is unaffected |
| The guest writes `IA32_TSC` on MSHV, whose hypervisor offers no intercept of it | Guest kernel (P1) | The write takes effect, and the hypervisor invalidates the page for good: P1's panic at the next clock read, then a triple fault |
| A profile check fails in the guest | Guest agents | Power-off with status 193, as for a time ABI check today |

Explicit failure has two layers, and it needs both:

- **Partition.** Withholding the privilege turns the fallback read into #GP
  on every backend. On its own, that is not a stop: Linux's exception fixup
  logs an unchecked MSR access and reads zero, and the violation watcher,
  which runs later, cannot keep the kernel from using that value first.
- **Kernel.** P1 panics before the read, at the first clock read that finds
  the page invalid, so no kernel or vDSO clock read uses a broken value. An
  invalid page makes the vDSO fall back to the system call, which reaches
  P1. The prototype showed this on MSHV and WHP.

A report that OpenVMM sees directly would need the Hyper-V crash MSRs, which
the profile doesn't grant (D6). OpenVMM sees the triple fault that the panic
causes: `nvx` has it end the VM with status 196, which `nvx::protocol::status`
reserves for a guest crash, rather than halt the VM and run on, its default,
and the console holds P1's message.

### 1.8 Backend Obligations

**Table 6.** What each backend provides.

| Obligation | KVM | MSHV | WHP |
| --- | --- | --- | --- |
| Grant exactly the profile's privileges | Program the identity leaves, set the hypervisor bit, and enable `KVM_CAP_HYPERV_ENFORCE_CPUID` | Synthetic processor features at partition creation | Synthetic processor feature banks |
| Present Table 1 | CPUID table | CPUID intercept results, which phase 0 confirmed | CPUID exits for every hypervisor leaf of the effective CPUID |
| Maintain the page | KVM, from its master clock | Hypervisor | Hypervisor |
| Freeze time | Not available; the KVM clock's pairing with host UTC dates the anchor | `TimeFreeze` partition property | Partition time suspension |
| Read reference time | KVM clock divided by 100 | `ReferenceTime` partition property | Partition reference time |
| Set reference time | `KVM_SET_CLOCK`, which recomputes the page | `ReferenceTime`, which MSHV accepts only while time is frozen | `ReferenceTime` partition property; restore sets it while time is frozen |
| Restore the TSCs | One common `KVM_VCPU_TSC_OFFSET` for every vCPU, targeting the capture TSC | Each processor's saved TSC, while frozen | Each processor's saved TSC, while frozen |
| Move the page's sequence past the saved one at restore | KVM increments the sequence that the page holds in guest RAM | Restore `ReferenceTscSequence`, register `0x0009001A`, before setting reference time; confirmed in phase 3 | Same as MSHV, through register `0x501A`; confirmed in phase 0 |
| Reject guest TSC writes | MSR filter, which the time ABI already installs, with a write-only range for `IA32_TSC` | Not possible: the hypervisor refuses an MSR-index intercept of `IA32_TSC`, and its generic MSR intercept does not deliver the write, which invalidates the page; found in phase 4 | MSR exit (`TscMsrWrite`); confirmed in phases 0 and 4 |
| Save the Hyper-V state | Needs `hv1`, which phase 2 derives from the effective CPUID | Existing | Existing |
| Pair a time sample | `KVM_GET_CLOCK` with `KVM_CLOCK_REALTIME` | Bracketed reads | Bracketed reads |

Two of the KVM changes reach beyond the mode, and only the first goes
upstream as a fix:

- **Hypervisor bit.** Without a CPU profile, OpenVMM's KVM backend copies
  the hypervisor bit from `KVM_GET_SUPPORTED_CPUID`, which clears it on the
  Azure KVM hosts (Linux 6.6), and leaves it to its caller. The worker sets
  it for its Hyper-V VMs with `vmm_core`'s Hyper-V leaves, but a partition
  whose caller passes no such leaf, such as the prototype's microVM or a
  backend test, neither detects Hyper-V nor has its reference time saved,
  since `hv1` is false. NVX's microVM gets the bit from the CPU time bits
  anyway.
- **Enforced CPUID.** OpenVMM never enables `KVM_CAP_HYPERV_ENFORCE_CPUID`,
  so KVM serves synthetic MSRs that the CPUID withholds, the reference
  counter included. NVX needs it for the reference counter to raise #GP,
  so the mode's partitions enable it. KVM's other Hyper-V partitions keep
  it off: a nested Microsoft hypervisor relies on enlightenments that their
  CPUID does not advertise, and its VM reset at boot in OpenVMM CI when
  KVM enforced the CPUID of every Hyper-V partition.

### 1.9 Snapshot Format and Compatibility

No ABI or format version changes (D13). Each format changes in place:

- **Manifest.** The time contract keeps its manifest version:
  - It adds `R_c`, which every capture records and the decoder requires.
  - It keeps `T_c`, the capture TSC, which the KVM restore targets.
  - It drops the TSC rate tolerance and the VM-time cut `Q`.
  - It keeps the capture UTC and monotonic times, the host and boot
    identities, the host clock kind, and the lineage, from which restore
    selects `D`.
  - It retires the lineage's TSC rate and the LAPIC rate (D12). The
    hypervisor computes the page for the restoring host's rate, so the
    guest's boot rate decided nothing, and the LAPIC rate is the backend's
    constant, which every boot, cold or restored, checks
    (`E_LAPIC_RATE_MISMATCH`), on the capture's backend.
- **Snapshot key.** `nvx` keeps the time ABI's version in the key and
  removes the TSC and LAPIC rates from it.
- **Restore packet.** Selector `0xa5` keeps its version. Its rate-deviation
  field becomes reserved and zero. Its `downtime_ns` stays an unsigned
  64-bit field and carries `max(D, 0)`, without the 365-day limit that the
  guest's decoder checks today.
- **Time sample.** Selector `0xa7` keeps its version; see
  [1.6](#16-time-samples-and-wall-clock).
- **Restore compatibility.** The 250 ppm rule and the downtime bound of
  [1.5.1](design/1.5-compatibility-and-versioning-model.md#151-restore-compatibility)
  go. The rules on the backend, the CPU generation, the CPU-profile
  revision, the effective CPUID, the processor state elements, and the
  attachments stay.
- **Existing snapshots.** Nothing keeps them restorable. Their time contract
  lacks `R_c`, so OpenVMM refuses them with `E_MANIFEST_TIME`, and they must
  be recaptured. A guest and an OpenVMM from opposite sides of the switch
  refuse each other too: the guest's conformance checks find the other
  identity and power the guest off with status 193.

The raw-TSC mode's 32 stable codes change as Table 7 shows. `nvx` matches
15 of them today, including five that go: `E_TSC_SYNC_UNSUPPORTED`,
`E_TSC_ANCHOR`, `E_TSC_RATE_IMPLAUSIBLE`, `E_DOWNTIME_EXCESSIVE`, and
`E_DOWNTIME_NEGATIVE`.

**Table 7.** Stable codes.

| Codes | Fate |
| --- | --- |
| `E_TSC_RATE_TOLERANCE`, `E_TSC_RATE_UNAVAILABLE`, `E_TSC_RATE_IMPLAUSIBLE`, `E_TSC_SCALING_ACTIVE`, `E_TSC_SYNC_UNSUPPORTED`, `E_TSC_SYNC_READBACK`, `E_TSC_TARGET_OVERFLOW`, `E_TSC_ANCHOR`, `E_VP_LATE_CREATION`, `E_DOWNTIME_NEGATIVE`, and `E_DOWNTIME_EXCESSIVE` | Removed (11) |
| The CPU-profile codes (`E_PROFILE_*` and `E_CPU_*`), `E_SNAPSHOT_VERSION`, `E_MANIFEST_TIME`, `E_BACKEND_MISMATCH`, `E_IDENTITY_ROUTING`, `E_HOST_IDENTITY`, `E_LAPIC_*`, `E_PIT_ACTIVE`, `E_GENERATION_EXHAUSTED`, `E_CMDLINE_CLOCK_TOKEN`, and `E_TEST_HOOK` | Kept (21) |
| `E_REFTIME_UNSUPPORTED`, `E_REFTIME_IDENTITY`, `E_REFTIME_CLOCK_UNSTABLE`, and `E_REFTIME_SET` | Added: phase 2 added the first three, and phase 3 the last |

### 1.10 CPU Profiles

CPU profiles still own the guest's CPU surface. Their selection
(`--cpu-profile`), fingerprints, revisions, digests, and codes stay. Three
things change:

- **Configuration.** CPU profiles move out of the time ABI's configuration,
  which carries them today, into a configuration of their own that every
  microVM has.
- **Effective CPUID.** The builder completes a profile with the topology
  leaves, the APIC mode, Table 1, and the CPU time bits; today, it uses the
  time ABI's identity leaves. It governs the same entries as before:
  `0x40000000` through `0x4fffffff`, `0x15`, `0x16`, and the CPU time bits,
  as [CPU and Topology](design/2.2-cpu-and-topology.md) lists them.
- **MSR pinning.** The pinning in the backends' time ABI files moves with
  the profiles.

The prototype ran without CPU profiles, and it showed why they must stay:

- The guest's timer setup followed the host CPU: the TSC-deadline timer
  appeared on one host only, and the PIT on MSHV and WHP.
- Intel KVM guests probed MSRs `0x4e` and `0x64e`, which OpenVMM rejects.
- A WHP restore from an EPYC 9V74 host to an EPYC 7763 host failed on XSAVE
  state.

### 1.11 Design Decisions

**Table 8.** Design decisions, settled on 2026-12-11.

| ID | Decision | Choice | Alternatives not taken | Evidence |
| --- | --- | --- | --- | --- |
| D1 | Who presents the identity leaves | OpenVMM, on every backend, over the hypervisor's own MSRs and page | The hypervisor's leaves, checked against an allowlist; or a page and MSRs that OpenVMM serves itself, with no hypervisor enlightenments | The KVM and WHP paths exist, and phase 0 showed that MSHV applies CPUID intercept results to the range |
| D2 | Privilege mask | `0xa60`, with P2 | `0xa70`, which grants the APIC MSRs and the VP assist page but leaves them unused | `0xa60` booted on 6 hosts with P2's warning |
| D3 | The TSC at restore | Each TSC resumes from its capture value, and nothing advances it by `D` | Advance the TSC by `D` at the guest's boot rate, which needs the time ABI's synchronized set and its pairing with host time | TSC writes while time was frozen kept the page valid on all backends |
| D4 | The invariant-TSC bit | Set, as today | Clear it, which costs 147–160 ms per secondary processor at boot | Measured on 11 hosts |
| D5 | Monotonic time across downtime | Hidden, with the scheduler clock, as after a pause | Counted, as today, which keeps the LAPIC advance, stall suppression, and the downtime bound | None |
| D6 | Explicit failure | Withhold the reference counter, reject TSC writes on KVM and WHP, and panic in the guest (P1), without the crash MSRs | Also grant the crash MSRs, so that OpenVMM sees the panic | P1 worked on MSHV and WHP |
| D7 | Capture on MSHV and WHP | Freeze partition time, so all saved state shares one instant; a rollback resumes it as a pause | Keep time running and date each piece of saved state | Upstream OpenVMM freezes time when it stops for a save |
| D8 | Transition | Staged: an opt-in OpenVMM mode, the NVX switch, then the deletion as soon as the switch is on `dev` | Keep both paths until the next chain release rebase; or one change that switches and deletes | None |
| D9 | Name | Keep the name "time ABI" | Rename it, for example to the reference-time profile | None |
| D10 | Boot time and the wall clock across downtime | Counted, as after a Linux suspend, through P4 | Hidden too, as after a pause | None |
| D11 | Downtime checks | No policy bound: restore accepts any `D` and sends `max(D, 0)`; the guest adds it, and its repair fails only if boot time or the wall clock can't represent the sum | Keep refusing a negative `D` and one over 365 days | `D` no longer moves a clock that OpenVMM keeps |
| D12 | The TSC rate after a restore at another rate | The destination's rate, which OpenVMM logs at every boot and restore; the snapshot records no rate | Refuse a restore beyond a bound; or scale the TSC to the boot rate where the hardware allows | The page keeps kernel clocks exact at any rate; only `udelay` and raw RDTSC see the ratio |
| D13 | Versions and compatibility | No ABI or format version changes, and no backward compatibility: formats change in place, and old snapshots fail with `E_MANIFEST_TIME` | Bump the time ABI, manifest, packet, sample, and microVM ABI versions; or keep restoring old snapshots for a window | None |
| D14 | `nvx` public API | Breaks within the 0.2.0 alpha series | Deprecated shims for one release | None |

### 1.12 Alternatives Considered

- **Keep the raw-TSC time ABI.** It works, but it keeps:
  - the custom identity, MSR surface, and TSC orchestration on three
    backends;
  - the 250 ppm window;
  - a contract that upstream OpenVMM is unlikely to take.
- **Keep the raw TSC, but widen the restore window.** In the prototype,
  hosts of one SKU agreed within 28 ppm, so the window matters only across
  SKUs, whose rates differ by whole percents. Each way to widen it has a
  cost:
  - *Scale the TSC.* The hypervisor would run the guest TSC at the declared
    rate on every host, which keeps every clock exact, `udelay` and
    user-space TSC reads included. All four Azure KVM hosts expose hardware
    TSC scaling, and WHP has a settable `ProcessorClockFrequency` partition
    property. However, today's time ABI rules scaling out, its time samples
    assume an unscaled TSC, and MSHV's support is unchecked. It also keeps
    all of the raw-TSC machinery.
  - *Adjust the tick length.* `adjtimex`'s `ADJ_TICK` would let the guest
    correct up to ±10% rather than ±500 ppm. That covers only some SKU
    pairs, and `CLOCK_MONOTONIC_RAW`, the scheduler clock, and `udelay` stay
    off by the full ratio.
  - *Accept the mismatch.* The guest's clocks would run fast or slow by the
    ratio for the rest of the VM's life: the silent degradation that this
    plan rules out.
- **Serve the page from OpenVMM.** OpenVMM would serve the page and the
  synthetic MSRs itself, with no hypervisor enlightenments. That is uniform
  by construction, and OpenVMM sees every fallback read, but it keeps the
  identity routing of today's time ABI and needs offset support in
  `hv1_emulator`, which publishes a valid page only for zero-offset,
  TSC-backed time. It is untested, and phase 0 showed that D1 needs no
  contingency.
- **Each backend's native leaves.** This needs the least code. However, the
  guest-visible bits vary by host build, so an allowlist would refuse new
  hosts.
- **kvmclock on KVM and the page on MSHV and WHP.** The guest would have a
  different clock on each backend, which breaks goal 1.
- **The reference counter as a fallback.** That is the silent degradation
  this plan rules out. With the reference counter granted, a guest TSC write
  on WHP left the clock running on the MSR, unlogged, with clock reads 30 %
  slower.
- **Removing CPU profiles too.** The prototype's CPU leaks and the XSAVE
  failure in [1.10](#110-cpu-profiles) rule it out.

## Part 2: Implementation

### 2.1 Starting Point

An uncommitted prototype exists on a local OpenVMM branch. It contains:

- environment switches that build a microVM without today's time ABI and
  that set the minimal and strict privilege masks;
- the KVM hypervisor-bit fix;
- `KVM_CAP_HYPERV_ENFORCE_CPUID`;
- a backend probe.

A script applies P1 to Linux 7.3.7. Phase 0 starts from the prototype, but
none of it lands as is.

Phase 0 ported the prototype to `ebcca3a63`, the pin when it ran, on which it
applies unchanged, and extended its probe. The OpenVMM files that this plan
sizes and names are the same there as at `8276c7830`, the pin before the
microVM v10.1 rebase, from which the sizes came, except for the snapshot
module of `openvmm_helpers`, whose time contract code did not change. The
sizes therefore hold. Phase 1 then moved the CPU profile code out of the
time ABI's files.

### 2.2 Delivery Strategy

The work lands in four stages. Each stage leaves `dev` releasable.

1. **Stage 1, additive.** OpenVMM gains the time ABI's reference-time mode
   behind an opt-in flag, alongside today's raw-TSC mode. NVX's pin bumps
   change no behavior, and CI can run both modes on one pin to compare them.
2. **Stage 2, switch.** One NVX pull request switches the kernel, the guest
   agents, the host, the scripts, CI, and the documentation at once. A
   kernel with `CONFIG_HYPERV` and today's identity do not mix: the
   kernel's writes of the guest OS ID and hypercall MSRs fault there. So the
   kernel, the agents, and the host flag must change together.
3. **Stage 3, deletion.** As soon as the switch is on `dev`, OpenVMM makes
   reference time the only microVM time path and deletes the raw-TSC mode
   (D8). NVX's pin bump drops the flag.
4. **Stage 4, chain.** The next release rebase folds PR28's raw-TSC commits
   together with their removal, so that PR28 carries the CPU profiles and
   the time ABI on reference time. The KVM hypervisor-bit fix goes upstream
   separately.

   **Status.** Done in the microVM v11.0 reorganization, which folded
   commits 1 through 26 of [2.4](#24-openvmm-commit-plan) into the commits
   that they change, chiefly PR28's, all but commit 3, the KVM
   hypervisor-bit fix, which stays a commit of its own in PR05. It also dropped what the raw TSC had left in
   the formats, without a version change: the restore packet's reserved
   field, so its header has 20 bytes, and the time contract's TSC rate
   tolerance and VM-time cut, so its fields and those of the CPU profile
   record are numbered contiguously. A snapshot of an earlier pin must be
   captured again; see
   [The v11.0 reorganization](openvmm-upstream-roadmap/releases/v11.0.md).

```mermaid
flowchart LR
  P0["0 Feasibility spike"] --> P1["1 CPU profiles out of the time ABI"]
  P1 --> P2["2 Partition profile"]
  P2 --> P3["3 Capture, restore, samples"]
  P2 --> P4["4 TSC-write policy"]
  P0 --> P5["5 NVX kernel"]
  P2 --> P6["6 Guest agents and API"]
  P3 --> P7["7 Host, scripts, CI"]
  P3 --> P9["9 Validation and switch"]
  P4 --> P9
  P5 --> P9
  P6 --> P9
  P7 --> P9
  P8["8 Documentation"] --> P9
  P9 --> P10["10 Deletion"]
```

### 2.3 Work Breakdown

Phases 0 through 4 make up stage 1, phases 5 through 9 make up stage 2, and
phase 10 is stage 3.

#### Phase 0: Feasibility Spike

Using the prototype:

1. Capture and restore a full microVM in the prototype's reference-time
   mode on each backend, both on the same host and across two hosts of one
   generation. Check that monotonic time and the LAPIC timers resume where
   they stopped, and, with a P4 prototype, that boot time and the wall clock
   count the downtime. Roll a capture back on each backend and check that
   the guest sees a pause.
2. Check whether MSHV applies CPUID intercept results to `0x40000000`
   through `0x40000005` while its Hyper-V interface is on (D1).
3. Check whether MSHV and WHP can intercept a guest `IA32_TSC` write and
   fail it while their Hyper-V interface is on.
4. Soak each backend for 24 hours with a warp probe across 8 processors.
   Measure the cost of a `clock_gettime(CLOCK_MONOTONIC)` call through the
   vDSO for the page and for the raw TSC.
5. Confirm that a CPU profile removes the PIT broadcast device on MSHV and
   WHP by setting ARAT.
6. Stop a processor between the loads of a page read, restore it on
   another host, and confirm that the reader retries. On MSHV and WHP, also
   confirm that `ReferenceTscSequence` can be read and restored.
7. Check whether the Azure KVM hosts run on Hyper-V with reenlightenment
   rather than TSC scaling, which the KVM gap in [2.8](#28-risks) needs.

**Exit:** a go or no-go decision, recorded in this plan with D1's path on
MSHV. The decision requires a torn-read test that passes on every backend.

**Status.** On 2026-12-11, the spike ran its WHP and KVM checks on one
workstation, a Core i9-12900H, natively on WHP and on KVM under WSL 2, at
pin `ebcca3a63` with the mask `0xa60`;
[Appendix A](#appendix-a-prototype-evidence) has the details. On
2026-12-12, it settled D1 on two Azure MSHV hosts (item 2). Nothing has
refuted the design, but the decision waits for the checks that remain: the
other MSHV items, a second host of each backend, the Azure KVM hosts, a full
microVM capture, and 24 hours.

1. Not run. The prototype cannot capture a microVM yet: a microVM
   snapshot's manifest requires the time contract and the CPU profile
   record, which the prototype's reference-time mode does not record. To
   run this item, phase 0 first needs a scratch capture and restore path, a
   minimal version of phase 3's. In the probe, a restore into a new
   partition in another process resumed reference time from its capture
   value: the first read found that value plus the time since reference
   time restarted, within 0.08 ms, on WHP and KVM.
2. MSHV applies OpenVMM's CPUID intercept results to the hypervisor range
   while its Hyper-V interface is on, so D1 holds on every backend. On
   2026-12-12, the probe set the synthetic processor features to `0xb83`
   and registered Table 1 as intercept results on two Azure MSHV hosts, an
   Intel Ice Lake and an AMD EPYC of family `0x19`, on MSHV kernel
   6.18.34: the guest read Table 1 exactly, up to leaf `0x40000006`.
   Without the results, it read MSHV's own leaves: highest leaf
   `0x40000006`, features `0x40130`, and hints `0x220`, with the
   privileges `0xa60` that `0xb83` grants. On both hosts, reading the
   reference counter raised #GP, and the page stayed valid in steady
   state, across a reference time rebase, a 2-second freeze, a restore
   while frozen, and a TSC write while frozen, while a TSC write while
   running invalidated it for good, as on WHP.
3. WHP can. With `TscMsrWrite` in its MSR exit bitmap, a guest write exits
   with the Hyper-V interface on, OpenVMM fails it with #GP, and the page
   stays valid. Without the exit, the write succeeds and invalidates the
   page for good. MSHV cannot, as [phase 4](#phase-4-guest-tsc-write-policy)
   found.
4. A `clock_gettime(CLOCK_MONOTONIC)` call through the vDSO took 19 to
   27 ns through the page and 18 to 22 ns through the raw TSC of today's
   time ABI, as medians per processor, on both backends: up to about 5 ns
   more. The i9-12900H's two kinds of cores spread these figures, so a
   server host should measure them again. A 20-minute soak on each
   backend, with 8 processors, passed every warp round. The 24-hour soaks
   remain.
5. On WHP, ARAT, set here by a leaf 6 override in place of a CPU profile,
   removes the PIT broadcast device: every processor then ticks on its own
   LAPIC timer. Without a CPU profile to clear CPUID.1:ECX[24], the timer
   ran in TSC-deadline mode, so one-shot mode remains to be shown. MSHV is
   open.
6. On one host, the reader retried on KVM, whose rewrite moved the sequence
   from 1 to 2, and on WHP only when OpenVMM wrote the saved sequence back
   before it set reference time. WHP's sequence register, `0x501A`, can be
   read and written. The restore on another host and MSHV are open.
7. The Azure KVM runners use reenlightenment; see
   [phase 9](#phase-9-validation-and-the-switch). On the workstation, the
   WSL 2 kernel that hosts KVM holds the reenlightenment privilege and uses
   the invariant-TSC control.

The spike also checked that P1 cannot turn a KVM page update into a panic.
KVM writes sequence 0 while it rewrites the page, but only in a clock
update that every vCPU must finish before it re-enters the guest, and each
vCPU's update waits for the lock that the rewrite holds. A reader on a
second processor saw no sequence 0 across 8,000 rewrites. WHP freezes time
only while every processor is stopped.

The design went ahead, and later phases ran the checks that remained but
one. Phase 2 ran item 5: on MSHV and WHP, every processor ticked on its
own LAPIC timer, in one-shot mode, with no broadcast or PIT device. Phase 3
ran item 1 on every backend, on one host and across two, and item 6's tear
on every backend, on one host. Phase 9 checked across hosts that boot time
and the wall clock count the downtime, as item 1 asks, ran item 4's soaks,
with 4 processors rather than 8, and its cost measurement on Azure runners,
and answered item 7. No run has restored a torn read on another host, as
[2.11](#211-definition-of-done) asks; the mechanisms that make the reader
retry act on the restored partition alone, as in phase 3's test.

#### Phase 1: CPU Profiles out of the Time ABI

This phase is a refactor that changes no behavior:

- The selected CPU profile moves out of `TimeAbiConfig` into a configuration
  of its own.
- The effective-CPUID builder (`virt::time_abi::cpuid` and `surface`) and
  the CPU time bits (`identity::time_bits_cpuid_leaves`) move to the CPU
  profile side.
- Each backend's CPU-profile programming and MSR pinning move out of its
  `time_abi.rs`.

**Verification:** existing tests and microVM scenarios pass unchanged, and
the effective-CPUID digests do not change, so existing snapshots still
restore.

**Exit:** the time ABI's configuration holds only clock settings.

**Status.** Done at pin `1b7095a40`, which microsoft/openvmm#5501 proposes
on `ebcca3a63`, in two commits. The first gives the CPU profile a
configuration, `virt::cpu_profile::CpuProfileConfig`, and a backend
interface, `CpuProfileBackend`, of its own. The effective-CPUID builder,
the supported surface, the CPU time bits, and AMD's pinned configuration
MSRs move to `virt::cpu_profile`, and each backend's CPUID programming,
processor features, and pinned MSRs move to a `cpu_profile.rs` of its own.
The time ABI's configuration keeps only its identity MSRs. The second
commit moves the worker's CPU profile code to `dispatch/cpu_profile.rs`, so
that code's log events, among them auto's fallback warning, have that
module's target, which NVX's log filters now name.

The builder takes the time ABI's hypervisor leaves as an input, in the
order in which it added them before, so the digests did not change: on WHP
and on KVM under WSL 2, OpenVMM at the new pin restored snapshots that
`ebcca3a63` captured with 1 and 4 processors, and the reverse. The unit
tests of `virt`, `cpu_profile`, `openvmm_core`, and the three backends
pass, with the WHP and KVM hardware tests, and so do the guest-boot,
cpu-profile-fallback, smp, snapshot-core, and time-abi-conformance
scenarios on WHP and KVM. MSHV was not available: its hardware tests were
only compiled, and NVX CI runs the scenarios on it.

#### Phase 2: Partition Profile

- **`virt`.** Defines the profile: the privileges, Table 1, and the MSR
  policy. The partition capabilities come from the effective CPUID, so that
  `hv1` and `hv1_reference_tsc_page` are true and the saved state holds
  reference time and the page MSR. Today's time ABI hides the hypervisor
  range from them, so that `hv1` stays false.
- **`virt_kvm`.**
  - Sets the hypervisor bit whenever the Hyper-V interface is on.
  - Enables `KVM_CAP_HYPERV_ENFORCE_CPUID` for the mode's partitions.
  - Programs Table 1.
  - Checks `KVM_CLOCK_TSC_STABLE` at preflight.
- **`virt_mshv`.** Builds the synthetic processor features symbolically
  from the profile's privileges (bank `0xb83`) and registers Table 1 as
  CPUID intercept results, which MSHV applies (D1).
- **`virt_whp`.** Builds the synthetic feature banks the same way and
  presents Table 1 through CPUID exits, now on every hypervisor leaf of the
  effective CPUID, since WHP answers the range itself once the partition
  has synthetic processor features. It keeps
  programming the effective CPUID through `CpuidResultList2`, as the time
  ABI does today, rather than the native routing of OpenVMM's other Hyper-V
  partitions. That routing leaves every leaf outside a short exit list to
  WHP, which then answers leaf 6 itself, without ARAT; see
  [phase 0](#phase-0-feasibility-spike).
- **`openvmm_defs`, `openvmm_entry`, and `openvmm_core`.**
  - Build a microVM with the Hyper-V interface and the profile behind an
    opt-in flag, for example `--x-time-abi-reftime`.
  - Reject any other Hyper-V configuration for a microVM.
  - Provide a time-sample source for the new mode, which phase 3
    completes.

**Verification:**

- Unit tests per backend cover the leaves, the masks, and preflight.
- The backend probe becomes an OpenVMM test.
- NVX's prototype kernel boots on each backend.

**Exit:** a kernel with `CONFIG_HYPERV` boots on all three backends in the
new mode and passes a script that runs the checks of
[1.4](#14-guest-visible-contract).

**Status.** Done at pin `a3e4afb6d`, which microsoft/openvmm#5505 proposes
on `1b7095a40`, in the seven commits of rows 2 through 8 of
[2.4](#24-openvmm-commit-plan). `virt::time_abi::reftime` defines the
profile and a preflight interface, `ReferenceTimeBackend`, and the time
ABI gains the codes `E_REFTIME_UNSUPPORTED`, `E_REFTIME_IDENTITY`, and
`E_REFTIME_CLOCK_UNSTABLE`. Each backend builds and checks a partition in
the mode:

- **KVM** enforces the Hyper-V CPUID of a partition in the mode, so the
  partition gets exactly Table 1's privileges, and hides KVM's own
  paravirtual MSRs. KVM's other Hyper-V partitions keep an unenforced
  CPUID, as [1.8](#18-backend-obligations) explains. KVM decides whether
  its clock is TSC-stable only at the first `KVM_RUN` or `KVM_SET_CLOCK`,
  so preflight sets the clock to its own value before it checks
  `KVM_CLOCK_TSC_STABLE`.
- **MSHV and WHP** get the bank `0xb83`, and their preflight reads VP 0's
  identity leaves, the explicit zero leaves, and zero past them. On WHP,
  the mode requires the hypervisor's own enlightenments and APIC, and
  unhandled-MSR exits raise #GP for the synthetic MSRs that the profile
  withholds.
- **The worker** gives a microVM the mode with a hidden flag,
  `--x-time-abi-reftime`. Capture and restore fail with
  `E_REFTIME_UNSUPPORTED` until phase 3, and the portb device publishes no
  time samples yet, so it logs a rate-limited error when the guest asks for
  one.

A virt backend test, the first part of the backend probe to become an
OpenVMM test, runs a real-mode guest in the mode. The guest reads the
identity leaves, zero past them, the VP index, the guest OS ID, and the
frequency MSRs at the backend's rates; finds the page valid and in
agreement with the partition's reference time; and takes #GP from the
reference counter and `IA32_TSC_ADJUST`. The test passed on WHP and on KVM
under WSL 2, on the Core i9-12900H, and on two Azure MSHV hosts, a Xeon
Platinum 8370C and an EPYC 9V74. On the same targets, NVX's prototype
kernel booted in the mode with 2 and 4 processors, with
`nvx_time_abi=report-only`, since the guest agents check the raw-TSC mode
until phase 6. A script on the guest's console checked
[1.4](#14-guest-visible-contract): Hyper-V with the privileges `0xa60` and
no others, the page as the current and only clocksource, the TSC marked
unstable, and on every processor the LAPIC timer as the tick device, in
one-shot mode, with no broadcast, PIT, HPET, or synthetic timer device.
The kernel logged the unchecked MSR access that P2 removes and the stimer
error that P3 removes. Without the flag, the guest-boot,
cpu-profile-fallback, smp, snapshot-core, and time-abi-conformance
scenarios pass on WHP and on KVM under WSL 2.

#### Phase 3: Capture, Restore, and Samples

- **`openvmm_core` dispatch.** The time ABI's dispatch module,
  `dispatch/time_abi.rs`, gains the reference-time mode, which implements:
  - preflight;
  - the capture anchor;
  - the restore steps of [1.5](#15-lifecycle);
  - the rollback, which on KVM is an in-place restore after the anchor and
    leaves time alone before it;
  - the time samples of [1.6](#16-time-samples-and-wall-clock).

  It reuses `virt::time_abi::downtime` and `host`.
- **Anchors.** The partition unit dates its freeze and its thaw with host
  clock reads whenever it freezes or thaws time, and the KVM restore dates
  `KVM_SET_CLOCK` the same way. On KVM, the capture anchor moves after the
  processors' save. The VM-time cut and the state units' time advance go:
  restore advances neither VM time nor the RTC.
- **Page sequence.** On MSHV and WHP, the saved Hyper-V state gains the
  page's `ReferenceTscSequence`, and the restore writes it back before it
  sets reference time. On WHP, the sequence is register `0x501A`, which the
  `whp` crate names only for ARM64 today.
- **LAPIC timers.** Only the downtime advance goes (`vp_set/time_abi.rs`
  and `LapicRestoreClock`): restore still counts each timer down by the
  restored time that has run when it sets the timer, and expires one whose
  deadline has passed. On KVM, capture counts each saved count down to the
  anchor at the capturing host's TSC rate, in place of the restore's
  conversion at the declared rate, and `lapic_timer.rs` keeps its expiry
  handling.
- **KVM TSC.** The time ABI's write of one common `KVM_VCPU_TSC_OFFSET`
  stays, with its read-back. It targets the capture TSC instead of a target
  that the downtime advanced, and it needs no pairing with host time.
- **`chipset_resources`.** `microvm_time.rs` changes the packet's
  rate-deviation field and the sample's fields in place.
- **Time contract.** `openvmm_defs` defines it in `time_abi.rs`,
  `dispatch/time_abi.rs` records it at capture, and the snapshot module of
  `openvmm_helpers` validates it in `time.rs`. They change it in place: they
  add `R_c` and drop the tolerance, `Q`, and the downtime bound.
- **Snapshot gate.** `dispatch/microvm.rs` accepts the reference-time mode
  for a microVM snapshot.

**Verification:**

- Unit tests cover the restore arithmetic, the packet and sample encodings,
  and the manifest. The arithmetic's cases include a KVM timer that expires
  between its save and the anchor, a timer whose deadline passes during the
  restore, and a negative `D`.
- A KVM test hook restores with another guest TSC rate
  (`KVM_SET_TSC_KHZ`), which exercises a rate change on one host.
- Capture, rollback, and restore run on each backend. Rollbacks start from
  a failure after the anchor on every backend and, on KVM, from failures in
  the INIT and SIPI check and partway through the processors' save, before
  the anchor.

**Exit:** on all three backends, same-host and cross-host restores resume
reference time within the restore latency of `R_c`.

**Status.** Done at pin `dbba39d5a`, which microsoft/openvmm#5506 proposes
on `a3e4afb6d`, in the nine commits of rows 9 through 17 of
[2.4](#24-openvmm-commit-plan). A microVM in the reference-time mode
captures, restores, and rolls back a snapshot, and its time samples pair
host UTC with reference time, as [1.5](#15-lifecycle) and
[1.6](#16-time-samples-and-wall-clock) describe. The phase differs from the
list above in four ways:

- **Time contract.** Both modes keep one contract until phase 10 deletes
  the raw-TSC mode, so the contract adds `R_c` as an optional field, 13,
  whose presence marks a capture in the reference-time mode, and keeps the
  raw-TSC mode's fields, in which such a capture records 0: the tolerance
  and `Q`. A restore needs a snapshot of its own mode (`E_MANIFEST_TIME`),
  and an earlier OpenVMM refuses a snapshot of the new mode for its
  tolerance of 0. The downtime of the new mode has no bound.
- **Anchors.** The backends of MSHV and WHP date each freeze that the
  partition unit makes, and the thaw that restarts reference time, rather
  than the partition unit dating every freeze and thaw. On KVM, the
  capture anchor brackets `KVM_GET_CLOCK` with host clock reads, and reads
  `T_c` from VP 0's TSC right after it, rather than from
  `KVM_CLOCK_HOST_TSC`, which gives the guest TSC only while KVM does not
  scale it.
- **Page sequence.** MSHV keeps it in register `0x0009001A`, and the `whp`
  crate now names WHP's `0x501A` for x64 too.
- **Guest.** NVX's guest agents still check the raw-TSC mode, whose
  restore repair rejects a sample of reference time, and the prototype
  kernel lacks P4, so the guest requested each capture by writing the
  snapshot port itself, and no repair ran.

A virt backend test stops a guest between the loads of a page read, takes
a capture as the worker does, and restores it into a new partition: the
reader retried on KVM, MSHV, and WHP, and reference time resumed from
`R_c` within the time since the restore anchor. Without the saved sequence,
the reader read the same sequence on both sides of the restore, 1 on WHP
and 2 on MSHV, and would not have retried. Run with the KVM rate hook at
10,000 ppm and a 250 ms wait before the read, the test found the page in
agreement with KVM's clock, which a page scaled for the old rate would lead
by 2.5 ms.

NVX's prototype kernel ran in the mode, with 2 processors, and 4 on every
host but the workstation's WHP, on WHP on the i9-12900H, on KVM under WSL 2
there, and on `azure-intel-whp-1`, `azure-intel-kvm-1`, and
`azure-intel-mshv-1`. After downtimes of 10 to 13 s, every restore resumed
the guest's monotonic time 14 to 129 ms after it stopped, the guest's own
work around the request included; restores across hosts, from
`azure-intel-whp-1` on `azure-intel-whp-5`, from `azure-intel-kvm-1` on
`azure-intel-kvm-3`, whose TSC runs 27 ppm slower, and from
`azure-intel-mshv-1` on `azure-intel-mshv-4`, did so 21 to 111 ms after,
across downtimes of 9 to 15 s. A capture that failed to publish rolled
back from after its anchor on every backend, and one that a periodic LAPIC
timer failed rolled back from before it on KVM; in both, the guest ran on.
A unit test covers a KVM capture whose count-down fails after the backend
read the anchor, which rolls back as from before it; the INIT and SIPI
check and the processors' save fail before the anchor too, and roll back
the same way, but no run injected their failures. Without the flag, the
guest-boot, cpu-profile-fallback, smp, snapshot-core, snapshot-rollback,
and time-abi-conformance scenarios pass on WHP and on KVM under WSL 2, and
on MSHV on `azure-intel-mshv-1`.

#### Phase 4: Guest TSC-Write Policy

A guest `IA32_TSC` write raises #GP where the hypervisor lets OpenVMM
intercept it:

- KVM extends the time ABI's MSR filter to it.
- WHP uses the `TscMsrWrite` exit.
- MSHV's hypervisor offers no intercept of it, so there the write
  invalidates the page, and P1 stops the guest at its next clock read.

**Verification:** on KVM and WHP, a guest write raises #GP and leaves
reference time and the page unchanged; on MSHV, it leaves the page
invalid.

**Status.** Done at pin `31bfae740`, which microsoft/openvmm#5508 proposes
on `dbba39d5a`, in the two commits of rows 18 and 19 of
[2.4](#24-openvmm-commit-plan). On KVM and WHP, a guest write of `IA32_TSC`
raises #GP and leaves the TSC, the page, and reference time as they were.
The plan first had MSHV add an MSR intercept too, but MSHV cannot reject
the write, which answers [question 2](#29-open-questions):

- **MSHV.** On `azure-intel-mshv-1` (Xeon Platinum 8573C) and
  `azure-amd-mshv-1` (EPYC 9V74), with Linux 6.18.34.mshv3, the hypervisor
  refused MSR-index intercepts of `IA32_TSC` with
  `HV_STATUS_ACCESS_DENIED`, for reads, writes, and both, with and without
  the profile's synthetic processor features. It refused those of
  `IA32_TSC_ADJUST` and `IA32_TSC_AUX` too, but accepted those of `HWCR`
  and `0x40000118`. Its generic MSR intercept, which takes no write-only
  mask, delivered only the MSRs that it does not implement, the reference
  counter and `IA32_TSC_ADJUST`, and not the write. The write took effect,
  and the page read invalid, with sequence 0, from then on. So, as decided
  on 2026-12-14, MSHV lets the write invalidate the page, and P1 stops the
  guest at its next clock read: a loud failure, where KVM's valid page with
  its time jumped would be a silent one.
- **KVM.** The filter's range for `IA32_TSC` denies writes only, so the
  guest's reads stay in KVM.
- **WHP.** Preflight requires the `TscMsrWrite` exit, which the Azure WHP
  hosts, with Windows Server 2025, offer.

The virt backend contract test's guest moves its TSC 2^40 cycles ahead with
`WRMSR` and reads the page again. On WHP on the i9-12900H,
`azure-intel-whp-1`, and `azure-amd-whp-1`, and on KVM under WSL 2,
`azure-intel-kvm-1`, and `azure-amd-kvm-1`, the write raised #GP and
changed nothing; on `azure-intel-mshv-1` and `azure-amd-mshv-1`, it took
effect and left the page invalid, as the test requires there. Without the
KVM filter's range, the write raised no #GP, and the page, still valid with
the same scale and offset, gave 376.75 s more than the partition's
reference time, 2^40 cycles at 2.92 GHz. Without WHP's exit, the write
moved the TSC 2^40 cycles ahead and invalidated the page. NVX's prototype
kernel ran in the mode on WHP and on KVM under WSL 2, where a capture and a
restore across 10 s of downtime resumed the guest's monotonic time 14 and
22 ms after it stopped; the guest wrote no `IA32_TSC`. Without the flag,
the guest-boot, snapshot-core, and time-abi-conformance scenarios pass on
WHP and on KVM under WSL 2.

#### Phase 5: NVX Kernel

- [config-microvm](../kernel/config-microvm), its debug configuration, and
  [config-microvm.derived](../kernel/config-microvm.derived) set
  `CONFIG_HYPERV=y` and leave `CONFIG_HYPERV_VMBUS` off.
- P1 through P4 become patches `0006` through `0009`, and `0005` stays as a
  guard.

**Verification:**

- `python3 scripts/nvx.py check-kernel-config` passes.
- CI's guest determinism check passes.
- Boot time is compared with the current kernel's.

**Status.** Done on `agents/issue-2686-reftime-switch`, the branch of the
[switch pull request](#25-nvx-switch-pull-request), which lands it with
phases 6 through 8. Patches
[`0006`](../kernel/patches/0006-hyperv-panic-when-no-clock-remains.patch)
through
[`0009`](../kernel/patches/0009-timekeeping-nvx-downtime-injection.patch)
carry P1 through P4. The kernel feature inventory's `time-abi` feature sets
`CONFIG_HYPERV` and `CONFIG_NVX_SLEEP_INJECTION`, leaves
`CONFIG_HYPERV_VMBUS` off, and expects `CONFIG_HYPERV_TIMER`. The
configuration that it generates sets 787 symbols, 175 inventory settings
and 612 derived ones, and passes `check-kernel-config`. The debug
configuration, a fragment applied on top of it, needs no change. In Docker,
the production and debug kernels passed `verify-kernel-determinism`; CI's
guest determinism check runs once the pull request is ready for review. In
today's raw-TSC mode, the kernel still boots, on WHP, but logs the faults
of [2.2](#22-delivery-strategy): `hyperv_init()`'s write of the guest OS ID
and read of the hypercall MSR each raise an unchecked MSR access.

The guest agents check the raw-TSC mode until phase 6, so these runs booted
with `nvx_time_abi=report-only`. At pin `31bfae740`, the kernel ran in
OpenVMM's mode on 8 targets: WHP and KVM under WSL 2 on the i9-12900H;
`azure-intel-kvm-1` and `azure-intel-whp-1`, with Xeon Platinum 8370C;
`azure-intel-mshv-1`, with Xeon Platinum 8573C; and `azure-amd-kvm-1`,
`azure-amd-mshv-1`, and `azure-amd-whp-1`, with EPYC 9V74.

- **Contract.** Linux read privileges `0xa60` and miscellaneous features
  `0x100`, used the page as its only clocksource, and ticked each processor
  on its LAPIC timer in one-shot mode, with no broadcast device. It logged
  neither an unchecked MSR access nor a synthetic-timer failure, where
  phase 0's prototype kernel, with P1 only, logged one of each on every
  target.
- **P1.** A guest `IA32_TSC` write through `/dev/cpu/0/msr` raised #GP on
  KVM and WHP, and the clock ran on. On MSHV, the write invalidated the
  page, and the next clock read panicked with P1's message, which
  `reboot=t` turned into a triple fault.
- **P4.** The file was root's alone, with mode `0600`, and read `none`. An
  injection of 100 s advanced boot time and the wall clock by 100 s, and
  monotonic time only by the 5 to 12 ms between the readings. A second
  write of the same generation ID failed with `EALREADY`; 10 malformed
  writes, among them a second trailing newline and a NUL, which
  `kstrtou64()` alone would take, failed with `EINVAL`; and 3
  unrepresentable downtimes failed with `ERANGE`, none of them changing a
  clock. Downtimes of 0 and 6 × 10^9 s succeeded, and each read returned
  the generation ID of the last injection. On the i9-12900H's WHP, the
  debug kernel passed the same checks, and its lockup, hung-task, and RCU
  stall detectors stayed quiet.
- **Boot time.** On the 6 Azure hosts, over 40 cold boots per kernel,
  alternating, half of them with a build that differed only in 0009's
  write parser, which no boot runs, the time from the spawn to the
  kernel's `Run /init` with this kernel in OpenVMM's mode differed from
  the current kernel's in the raw-TSC mode by −0.8 % to +0.6 % on four
  hosts, where every 95 % confidence interval included no difference. It
  was 5.3 ms (0.8 %) longer on `azure-intel-mshv-1`, by 1.1 to 10.9 ms,
  and 37.3 ms (3.6 %) shorter on `azure-amd-whp-1`, by 14.5 to 47.2 ms.
  Earlier blocks of 10 boots per kernel, one kernel after the other, had
  shown 7 to 11 ms more on KVM and MSHV, within the drift between blocks.
  From `Run /init` to the guest's boot marker took 4 to 27 ms longer,
  because the raw-TSC agents report three conformance violations in the
  mode before they print it. So the kernel's Hyper-V support costs at most
  about 1 % of a cold boot, and the faster cold start that
  [2.6](#26-validation) expects shows only on `azure-amd-whp-1`.

#### Phase 6: NVX Guest Agents and Public API

- **`nvx/src/guest/time`.** This module changes:
  - the checks: the identity leaves, the privileges, the clocksource and
    tick devices, and the absence of the reference counter and the
    TSC-deadline timer;
  - the decoders, for the packet and sample fields that change in place,
    and the packet decoder's 365-day downtime limit, which goes;
  - the violation watcher, which must recognize P1's panic message and
    unchecked MSR accesses;
  - the wall-clock discipline, which loses the rate deviation;
  - capture preparation, which no longer holds a frequency correction or
    suppresses stall detection;
  - the repair, which adds the downtime through P4 before it steps the wall
    clock, and fails with status 195 if P4 refuses it;
  - the test mode and the state file.
- **Other guest modules.** `nvx/src/guest/time_probe`,
  `nvx/src/guest/sys/x86.rs`, `nvx/src/guest/snapshot/repair.rs`, and
  `nvx/src/guest/restore.rs` change too.
- **Public API.** `TimeContract` drops `tsc_tolerance_ppm` and gains the
  capture's reference time. It keeps `capture_tsc` and `tsc_frequency_hz`,
  which now holds the guest's boot-time rate. The `guest::time` types
  follow, without deprecated shims (D14).
  `python3 scripts/public_api.py --update` updates `nvx/public-api/`.

**Verification:** the commands of the
[check-nvx action](../.github/actions/check-nvx/action.yml) pass.

**Status.** Done on `agents/issue-2686-reftime-switch`. The guest checks
privileges `0xa60`, the page as the current and only clocksource, the
faults of the reference counter and the invariant-TSC control, the absence
of `tsc_reliable`, and the boot log of the page's kernel, which marks the
TSC unstable on Hyper-V. It reads reference time from the page through the
vDSO's mapping, as its kernel does, to pair time samples with host UTC.
The packet's rate deviation is now a reserved field, and its downtime has
no bound. Capture preparation no longer holds a frequency correction,
suppresses stall detectors, or forces RCU grace periods, so
`nvx-time cancel-capture` goes. The repair injects the packet's downtime
through P4 before it steps the wall clock, and fails with `G_REPAIR_CLOCK`,
status 195, when P4 refuses it. The watcher reports an invalid page as
`G_REFERENCE_PAGE_INVALID`. `nvx-time-probe warp --clock reference`
measures reference time across processors.

The public API went further than this phase planned. Reference time does
not depend on the downtime, so restore no longer bounds it, and the
restore-window API went with the bound: `TimeContract::eligibility`,
`Eligibility`, `Downtime`, `DowntimeSource`, `HostTime`, and
`MAX_DOWNTIME_NS`, and the current time that `Snapshot::accepts` took.
`TimeContract` keeps `capture_tsc` and `tsc_frequency_hz`, the guest's
boot rate, and gains `capture_reference_time`. In WSL 2, the 942 guest
unit tests passed, also in a user namespace, where the privileged capture
and cold-boot tests run; every command of check-nvx passed, at Rust 1.97.1
and at the minimum supported 1.89; and on Windows, the 1,292 library tests
passed with every feature.

#### Phase 7: NVX Host, Scripts, and CI

- **Host.** `nvx`:
  - passes the opt-in flag until phase 10;
  - decodes the manifest's changed time contract;
  - records the snapshot key's time contract.

  `nvx/src/host/restore.rs` and the clock parameters of
  `nvx/src/host/config/mod.rs` change too.
- **Time tooling and tests.** `scripts/nvx_tools/time_abi.py` and its tests,
  and the `scripts/test_microvm_time_*.py` modules, change.
- **MicroVM scenarios.** In `scripts/nvx_tools/microvm_tests.py`:
  - `time-abi-conformance` checks the new contract.
  - `restore-downtime` checks that monotonic time pauses and that boot time
    and the wall clock count the downtime.
  - `time-host-correction`, `snapshot-rollback`, `smp-lapic`, and
    `cpu-profile-fallback` adapt.
  - New negative scenarios cover a TSC write, which raises #GP on KVM and
    WHP and stops the guest with P1's panic on MSHV, a reference-counter
    read, and an invalidated page.
- **`doctor` checks.**
  - H3, the OpenVMM time ABI preflight, checks the reference-time
    capabilities instead of the TSC's.
  - H4, the host TSC rate and clock correction, becomes host UTC against
    reference time.
  - H6, the guest warp probe, stays, on the page.
- **OpenVMM flags.** `--x-time-abi-test-hook` and `--x-time-abi-verify` keep
  their names (D9).
  - `dest-rate-offset-ppm`, which shifts the destination's rate against the
    declared one, goes. A KVM hook that restores at another guest TSC rate
    (`KVM_SET_TSC_KHZ`) takes its place.
  - `host-rate-offset-ppm`, which makes host UTC drift for
    `time-host-correction`, stays, and so do the other hooks.
- **CI.** The validate-runner action's host qualification changes.

**Verification:** the gates that
`python3 scripts/local_gates.py --base origin/dev` selects pass.

**Status.** Done on `agents/issue-2686-reftime-switch`, at pin `bddeced59`,
which microsoft/openvmm#5521 proposes with commits 20 through 22 of
[2.4](#24-openvmm-commit-plan). `nvx` passes `--x-time-abi-reftime` at every
cold boot and restore. It refuses a manifest whose time contract records no
reference time as a format that it does not read, so that snapshot must be
captured again, and a reference-time contract with a TSC tolerance or a
VM-time cut as invalid. Version 1 of the snapshot key changed in place: its
compatibility prefix keeps only the LAPIC rate of the rates, and its suffix
records the guest's boot TSC rate and the capture's TSC, reference time,
UTC, and monotonic time, without the cut. `nvx` also passes
`--guest-crash-action exit:196` at every cold boot and restore, so that a
guest kernel panic, P1's among them, ends the VM with status 196, which
`nvx::protocol::status::GUEST_CRASH` reserves: OpenVMM's default would halt
the VM and run on, and leave `nvx` waiting on it.

- **Scenarios.** `time-abi-conformance` also checks the contract as the
  guest's kernel shows it: the page as its only clocksource but for the
  jiffies, the TSC marked unstable on Hyper-V, privileges `0xa60`, and no
  `tsc_reliable`. `restore-downtime` checks that monotonic time pauses and
  boot time counts the downtime, and restores a snapshot a year and a second
  after its capture, which the old bound refused. `time-host-correction`
  requires the guest's frequency correction to equal the published one to
  the ppb, since the kernel counts reference time exactly. Three new
  scenarios cover the failures: `time-tsc-write`, `time-reference-counter`,
  and `time-invalid-page`, which restores with commit 20's
  `invalidate-reference-page` hook, so that every backend, not MSHV alone,
  tests P1's stop. They run OpenVMM with `--guest-crash-action exit:196`, as
  `nvx` does, so the triple fault that P1's panic causes ends OpenVMM with
  status 196.
- **`doctor`.** H3 runs `--x-time-abi-verify` in the mode, which commit 22
  adds, and requires `mode=reference-time`. H4 compares host UTC with
  reference time: on KVM, whose reference time counts `CLOCK_MONOTONIC_RAW`,
  through the host's clock correction, without H3; on MSHV and WHP, through
  the TSC's rate against host UTC and H3's `tsc_hz`, where on WHP host UTC
  runs at the performance counter's rate corrected by the Windows time
  service's adjustment, which OpenVMM publishes. Its limit is the
  guest's 500 ppm frequency limit, all of which the host's correction may
  now use, since no restore tolerance takes a part, and it warns above
  100 ppm. H6 runs the warp probe on reference time.
- **OpenVMM flags.** `dest-rate-offset-ppm` kept its name (D9): in the mode,
  it restores at another guest TSC rate on KVM through `KVM_SET_TSC_KHZ`, as
  phase 3 made it. No scenario uses it yet; phase 9's rate change on one KVM
  host does.

On the i9-12900H, on WHP and on KVM under WSL 2, guest-boot,
cpu-profile-fallback, smp, smp-lapic, smp-snapshot, restore-processors,
restore-downtime, snapshot-core, snapshot-rollback, time-abi-conformance,
and time-host-correction passed, those that take processor counts at 1, 2,
4, and 8, and so did the three new scenarios. The warp probe's 46 runs on
WHP and 47 on KVM measured no offset and no backward step. MSHV is left to
CI.

#### Phase 8: Documentation

- **Design.** `doc/design/3.2-clock-and-time.md` gets a full rewrite. These
  other parts change:
  - 1.2, the non-goals;
  - 1.3;
  - 1.5: the contracts row, restore compatibility, and the snapshot key;
  - 2.1: the machine profile's invariants;
  - 2.2 and 2.4;
  - 3.1: the time samples;
  - 5.1, 5.3, 5.4, and 5.5;
  - 5.6: statuses 193 and 195.
- **Other guides.** [Host qualification](ci.md#host-qualification) and the
  usage guide change too.
- **Roadmap.** The new OpenVMM commits get mapped, and PR28's page changes.

**Status.** Done on `agents/issue-2686-reftime-switch`.
[3.2](design/3.2-clock-and-time.md) is rewritten for the reference TSC page,
with its sections, tables, and anchors kept, and the other parts of the list
change. [5.3](design/5.3-snapshot-protocol.md)'s guest preparation loses
the step that suppressed the stall detectors, so its later steps, which the
guest's comments cite, move up by one.
[Host qualification](ci.md#host-qualification) describes H3, H4, and H6,
and [CI](ci.md) the scenarios of phase 7. The
usage guide, the run guide's direct OpenVMM commands, which pass the flag,
the benchmark, build, and guest-agent guides, the Ubuntu guest's page, and
the acceptance case matrix, whose test of a restore's time eligibility
retires with it, change too. The roadmap maps commits 20 through 22 as
positions 285 through 287, past the mapped tip, and leaves PR28's page as
it is: the roadmap assigns a new commit to a PR only when it fixes one, and
stage 4's rebase, which folds the mode into PR28, rewrites the page.

#### Phase 9: Validation and the Switch

This phase runs the validation of [2.6](#26-validation) and lands the switch
pull request of [2.5](#25-nvx-switch-pull-request).

**Status.** The switch landed on `dev` as #2719, merged as `f24f6572` at pin
`bddeced59`, which microsoft/openvmm#5521 had brought to
`feature/microvm/dev` by fast-forward, and CI published its release,
`v0.1.0-dev.f24f6572a839`. The validation ran on that release's OpenVMM and
guest, on CI's runners, virtual machines with Intel Xeon 8370C and 8573C
and AMD EPYC 9V74 CPUs, and on the i9-12900H:

- **Across hosts.** On each backend and CPU vendor, a microVM of 2
  processors captured on one runner restored on another of its pool:
  `azure-intel-kvm-1` on `azure-intel-kvm-3`, whose TSC runs 26.8 ppm
  slower, `azure-intel-mshv-1` on `azure-intel-mshv-4`, `azure-intel-whp-1`
  on `azure-intel-whp-5`, and `azure-amd-kvm-1`, `azure-amd-mshv-1`, and
  `azure-amd-whp-1` on the next runner of their pools, whose TSCs run within
  5.2 ppm of theirs. Each restored guest passed the warp probe and its
  restore checks; its TSC rate MSR read the destination's rate, at which it
  measured its TSC against its raw monotonic clock within 0.2 ppm; and its
  time samples paired with its clocks within 8.3 µs. OpenVMM took each
  downtime, 5.3 to 10.5 s, from UTC, and boot time led monotonic time by it
  to the millisecond, while the guest's kernel kept the TSC rate that it
  calibrated at its cold boot. `nvx snapshot capture` and
  `nvx run --restore-snapshot` restored across the Intel pair of each
  backend too: the snapshot key, whose compatibility prefix keeps only the
  LAPIC rate of the rates, admits a destination whose TSC runs at another
  rate, and each restored workload read a wall clock within the host's UTC
  around the run and an uptime that counted the downtime.
- **Another TSC rate.** A new scenario, `restore-tsc-rate`, which runs when
  named (see [CI](ci.md)), restores a snapshot through the
  `dest-rate-offset-ppm` hook. On `azure-intel-kvm-3` and `azure-amd-kvm-2`,
  and on KVM under WSL 2, OpenVMM ran the guest TSC 2000 ppm faster and then
  slower than the host's, to the kHz; the guest measured its TSC within
  0.4 ppm of its TSC rate MSR, which read the new rate, and its time samples
  paired within 6 µs. On MSHV and WHP, OpenVMM refused the hook with
  `E_TEST_HOOK`. A hook of 200 ppm, within the 250 ppm in which KVM leaves a
  requested rate unscaled, fails the scenario, since KVM's MSR then reads
  the requested rate while the TSC runs on at the host's. On
  `azure-intel-kvm-7`, whose CPU is a Xeon 8573C, `KVM_SET_TSC_KHZ` left the
  reference TSC page a constant 0.8 to 2.8 ms behind KVM's clock, under
  hooks of 300 to 2000 ppm and of −2000 ppm, though at the new rate, so the
  guest's repair failed to pair its time sample (`G_REPAIR_SAMPLE`);
  unscaled restores kept the page within 0.05 ms of KVM's clock there, as on
  every other runner. A restore never otherwise scales the TSC, so CI, whose
  KVM jobs may run there, doesn't run the scenario.
- **Reenlightenment.** The eight Azure KVM runners, on Azure Linux 3.0's
  Linux 6.6.161, hold the Hyper-V privileges `0xae7f`, which include the
  frequency MSRs and reenlightenment, so KVM enables reenlightenment on
  each of them. Host qualification does not exclude them, since `doctor`
  does not check reenlightenment, though [1.7](#17-failure-model) and
  [2.8](#28-risks) have it exclude such hosts. In the 13 to 20 days since
  their boots, `azure-intel-kvm-7` and `azure-amd-kvm-3` each took one
  notification, but on every runner, the TSC rate that KVM gives a new
  vCPU, the host's own, still equals the rate that its kernel logged at
  boot, to the kHz, so no notification changed a rate. A changed rate thus
  does not explain the offset of `azure-intel-kvm-7`'s page.
- **Soak.** Six runners, `azure-intel-kvm-4`, `azure-intel-mshv-8`,
  `azure-intel-whp-4`, `azure-amd-kvm-3`, `azure-amd-mshv-3`, and
  `azure-amd-whp-3`, each ran a microVM of 4 processors for 24 hours from
  2026-12-15 07:00 UTC, while they ran CI's jobs too: every minute, the
  warp probe on reference time across its 6 pairs of processors, and a time
  sample, which pairs host UTC with the guest's clocks. All 8,471 warp
  rounds passed, within the probe's 1 µs bound: at most 150 ns of offset
  and 250 ns of uncertainty, and no backward step. All 8,471 time samples
  paired with the guest's clocks, with an uncertainty of at most 0.15 ms,
  and each guest's time state ended synchronized, with no discontinuity,
  rejected sample, or violation. Host UTC ran −48.5 to +29.7 ppm against
  reference time over the day, and the guest's wall clock followed it
  within 0.8 ms in 99% of the samples on the AMD runners and
  `azure-intel-whp-4`, 2.5 ms on `azure-intel-kvm-4`, and 4.9 ms on
  `azure-intel-mshv-8`. There, host UTC jumped by up to 14 ms between
  samples a minute apart, once leaving the guest's wall clock 22 ms behind,
  and OpenVMM's published correction briefly reached −2,353 ppm, which the
  guest limited to −500 ppm.
- **Performance.** On one pin, `bddeced59`, each of `azure-intel-kvm-1`,
  `azure-intel-mshv-1`, `azure-intel-whp-1`, `azure-amd-kvm-1`,
  `azure-amd-mshv-1`, and `azure-amd-whp-1` alternated the raw-TSC guest of
  the release before the switch, `v0.1.0-dev.eabb81060ee1`, and the
  reference-time guest in four rounds: 20 cold starts and 20 restores of a
  microVM of 1 processor and 256 MiB in each mode, and
  `nvx-time-probe latency` on its CPU 0. A vDSO `clock_gettime` cost 1.3 ns
  more on the 8370C's, 23.9 ns rather than 22.6, and 1.9 to 2.4 ns more on
  the others, 6 to 8%, within phase 0's 5 ns, and the system call 9 to
  25 ns more. Cold start ran 0.3 to 1.1% faster on MSHV, 0.8 to 1.6% slower
  on KVM, and 3.4 to 3.5% slower on WHP, 11 to 16 ms; restore ran 4.6 to 5%
  faster on MSHV, 3.4 to 6.5% slower on KVM, and 6.9 to 8.2% slower on WHP,
  about 9 ms. On the i9-12900H's WHP, which runs on bare metal, neither
  changed beyond its noise, about 2 ms, while `clock_gettime` cost 1.8 to
  3.2 ns more. CI's benchmark suites agree: against the last 10 raw-TSC
  points of each series, the switch's two runs, the merge group's and the
  `dev` push's, put 75 of 222 metrics outside that range, 58 worse and 17
  better, with cold start 3.1 to 3.6% slower on WHP, and the regression
  gate passed. Cold start and restore thus got faster only on MSHV, not on
  every backend, as [2.6](#26-validation) expected; on CI's runners, which
  run nested, WHP lost about 10 ms in each.

#### Phase 10: Deletion

- **OpenVMM.**
  - Reference time becomes the only microVM time path, and the opt-in flag
    goes.
  - The raw-TSC mode goes: `virt::time_abi::{backend, identity, msr,
    publish, rate, tsc}` and whatever remains of the backends'
    `time_abi.rs` files.
  - `downtime` and `host` stay in `virt::time_abi`.
- **NVX.** A pin bump drops the flag.

**Status.** Done. #2747, merged as `2253e2d2`, pins commits 23 and 24,
`8d4bdd6d6` and `231703cea`, from microsoft/openvmm#5528, and
`agents/issue-2686-reftime-downtime` pins commits 25 and 26, `b7030127d`
and `6e007e59e`, from microsoft/openvmm#5553, which remove what #2747 left
for later:

- **OpenVMM.** Commit 23 makes reference time the only microVM time path:
  `--x-time-abi-reftime` goes, and OpenVMM refuses it as an unknown
  argument. The VM worker keeps only reference time's state, capture,
  restore, and rollback. A snapshot whose time contract records no `R_c`, a
  raw-TSC capture's, fails with `E_MANIFEST_TIME`, and the restore preflight
  bounds no downtime. `--x-time-abi-verify` keeps its line,
  `mode=reference-time` included. Commit 24 removes the raw-TSC mode:
  `TimeAbiConfig::RawTsc`, `Partition::time_abi`,
  `virt::time_abi::{backend, msr, tsc}`, and the backends' `time_abi.rs`
  files, whose code that reference time and the CPU profiles share moves to
  the backends' `reftime.rs` and `cpu_profile.rs`. Three modules that the
  plan listed stay, slimmed to what reference time uses: `identity` keeps
  the identity range and its explicit zero leaves, `publish` the publisher
  of the time samples, and `rate` the plausible TSC rates and the LAPIC rate
  rule. Table 7 now records the codes' fates as built:
  `E_IDENTITY_ROUTING`, which the plan removed, stays, since the CPU
  profile's routing of CPUID results and MSRs still raises it, and
  `E_VP_LATE_CREATION`, which the plan kept, goes, since only the raw-TSC
  mode raised it, so 25 codes remain.
- **NVX.** `nvx`, its fake OpenVMM, which now refuses the flag as OpenVMM
  does, `doctor`'s H3, the benchmarks, and the run guide's direct OpenVMM
  commands no longer pass the flag, and the clock and restore designs no
  longer select a time ABI mode. No ABI or format version changes, and
  neither does the guest.
- **The downtime machinery.** Since commit 23, nothing advances the VM's
  clocks by a downtime, and commits 25 and 26 remove the machinery that
  did. Commit 25 removes `state_unit`'s advance of stopped guest time, the
  devices' and the RTC's advances, `VmTimeKeeper::advance` and
  `with_stop_clock`, and the stop clock's reading in VM time's saved state,
  which the decoder skips in a snapshot that an earlier pin captured. The
  time keeper's cancel-safe stop and the RTC's held time stay. Commit 26
  removes the downtime and the dated timers of the LAPIC restore clock: a
  restored LAPIC timer resumes from its count at the capture anchor,
  counted down only by the TSC's time since the restore anchor, as before,
  and KVM's LAPIC restore tests follow the reference-time sequence. A
  microVM behaves as before.
- **Validation of commits 23 and 24.** OpenVMM's changed packages passed
  cargo check, clippy, doc, and nextest, 1151 tests on Windows and 1334 on
  Linux under WSL 2, where vmm_tests, openvmm, and virt_mshv_vtl built too.
  The backends' hardware tests passed: virt_whp's 15, virt_kvm's 58 under
  WSL 2, and virt_mshv's 102 on `azure-intel-mshv-1` and 99 of 102 on
  `azure-amd-mshv-1`, whose other three fail at `bddeced59` too. So did the
  virt backend tests: 34 on WHP, 39 on KVM, and 18 on each MSHV host. With
  the pin, `nvx`'s tests and its comparisons of OpenVMM's vectors and CPU
  profiles passed, and, with OpenVMM at `64bec32b3`, whose code the review
  left unchanged, so did 16 microVM scenarios on WHP on the i9-12900H and on
  KVM under WSL 2: `guest-boot`, `cpu-profile-fallback`, `vm-lifecycle`,
  `managed-lifecycle`, `smp`, `smp-lapic`, `smp-snapshot`,
  `restore-processors`, `restore-downtime`, `snapshot-core`,
  `snapshot-rollback`, and the five time scenarios. On WHP, `doctor`'s H2
  and H3 passed, and OpenVMM refused `--x-time-abi-reftime`. MSHV's
  scenarios are left to CI.
- **Validation of commits 25 and 26.** OpenVMM's changed packages passed
  cargo check, clippy, doc, and nextest, 872 tests on Windows and 1122 on
  Linux under WSL 2, where vmm_tests, openvmm, and virt_mshv_vtl built too,
  and the hardware tests of virt_whp, 15, and of virt_kvm, 58 under WSL 2,
  among them the rewritten LAPIC restore tests. With the pin, `nvx`'s
  comparisons of OpenVMM's vectors and CPU profiles passed, and so did the
  16 microVM scenarios that commits 23 and 24 ran, with a guest built from
  `dev`'s sources, on WHP on the i9-12900H and on KVM under WSL 2, where
  `restore-tsc-rate` passed too. The warp probe measured no offset and no
  backward step on either, and on WHP, `doctor`'s H2 and H3 passed. MSHV's
  scenarios are left to CI.

**Follow-up: the saved rates.** Since the hypervisor computes the page for
the rate at which it runs the restored guest, the time contract's two rates
decide nothing. A restore read the guest's boot TSC rate only to check that
it lay in a plausible range, 500 MHz to 10 GHz, which no boot checks, to log
it, and to carry it into the next capture; the LAPIC rate is the backend's
constant, which every boot, cold or restored, checks, and a restore requires
the capture's backend. Commit 27,
`b1664dd57`, retires fields 2 and 3 of `SnapshotTimeContract`, `rate`'s
plausible TSC rates, and the worker's `lineage_tsc_hz`, and
`rate::check_lapic_hz` checks only the backend's constant. `nvx`'s manifest
decoder refuses the retired fields as unknown, so a snapshot that an earlier
pin captured must be captured again (D13). `TimeContract` drops
`tsc_frequency_hz` and `apic_frequency_hz`, and version 1 of the snapshot key
changes in place again: it holds no rate. Commit 27 changes only what chain
commit 119, `c395d357b`, introduced, so the next release's reorganization of
the microVM chain folds it into that commit, as the
[roadmap](openvmm-upstream-roadmap/README.md) records for its fixup. On
Windows with WHP, on an Intel Core i9-12900H, the clippy, documentation, and
tests of `virt`, `openvmm_defs`, `openvmm_helpers`, `openvmm_core`, and
`openvmm_entry` passed, 886 tests with 1 skipped, as did `nvx`'s gates and the
`time-abi-conformance`, `snapshot-core`, `platform-restore-processors`, and
`restore-downtime` scenarios, whose warp probe measured no offset. KVM's and
MSHV's scenarios are left to CI.

### 2.4 OpenVMM Commit Plan

The commits go on `feature/microvm/dev`, in this order. U marks commits that
can also go upstream.

| # | Stage | Commit | U |
| --- | --- | --- | --- |
| 1 | 1 | `openvmm`: carry the CPU profile outside the time ABI configuration, and `openvmm_core`: move the worker's CPU profile code to its own module (phase 1, `906da6085` and `1b7095a40`) | |
| 2 | 1 | `virt`: define the time ABI's Hyper-V partition profile (phase 2, `858618abb`) | |
| 3 | 1 | `virt_kvm`: set the hypervisor CPUID bit when the Hyper-V interface is on (phase 2, `73901ff7f`) | U |
| 4 | 1 | `virt_kvm`: build time ABI partitions in the reference-time mode, with the Hyper-V CPUID that KVM enforces (phase 2, `aeba8213b`) | |
| 5 | 1 | `virt_mshv`: build time ABI partitions in the reference-time mode (phase 2, `75d308014`) | |
| 6 | 1 | `virt_whp`: build time ABI partitions in the reference-time mode (phase 2, `703fb6551`) | |
| 7 | 1 | `openvmm`: run microVMs in the reference-time mode behind an opt-in (phase 2, `76e65894e`) | |
| 8 | 1 | `vmm_tests`: test the reference-time mode's contract on each backend (phase 2, `a3e4afb6d`) | |
| 9 | 1 | `chipset_resources`: name the guest clock of a time sample (phase 3, `8d7d547ba`) | |
| 10 | 1 | `virt`: save the reference TSC page's sequence number (phase 3, `8e985531f`) | |
| 11 | 1 | `virt`: define the reference-time mode's capture and restore primitives (phase 3, `ba23c417d`) | |
| 12 | 1 | `virt_kvm`: capture and restore reference time (phase 3, `7360ad617`) | |
| 13 | 1 | `virt_mshv`: capture and restore reference time (phase 3, `bb7fccc24`) | |
| 14 | 1 | `virt_whp`: capture and restore reference time (phase 3, `1f8166ed6`) | |
| 15 | 1 | `openvmm`: record reference time in the snapshot's time contract (phase 3, `fbf588c94`) | |
| 16 | 1 | `openvmm`: capture and restore microVMs in the reference-time mode (phase 3, `976e8c122`) | |
| 17 | 1 | `vmm_tests`: test reference time across a capture and a restore (phase 3, `dbba39d5a`) | |
| 18 | 1 | `virt_kvm`, `virt_whp`: reject guest TSC writes in the reference-time mode (phase 4, `90d373af9`) | |
| 19 | 1 | `vmm_tests`: test guest TSC writes in the reference-time mode (phase 4, `31bfae740`) | |
| 20 | 2 | `virt`, `openvmm`: add a test hook that invalidates the reference TSC page (phase 7, `50f8e80c2`) | |
| 21 | 2 | `vmm_tests`: test a restore that invalidates the reference TSC page (phase 7, `4a3b0a055`) | |
| 22 | 2 | `openvmm`: verify the time ABI's reference-time mode (phase 7, `bddeced59`) | |
| 23 | 3 | `openvmm`: make reference time the only microVM time path (phase 10, `8d4bdd6d6`) | |
| 24 | 3 | `virt`: remove the time ABI's raw-TSC mode (phase 10, `231703cea`) | |
| 25 | 3 | `vmcore`, `state_unit`: remove the advance of stopped guest time (phase 10, `b7030127d`) | |
| 26 | 3 | `virt`: remove the LAPIC restore clock's downtime and dated timers (phase 10, `6e007e59e`) | |
| 27 | 3 | `virt`, `openvmm`: drop the time contract's saved TSC and LAPIC rates (phase 10, `b1664dd57`); the next reorganization of the chain folds it into commit 119, `c395d357b`, which introduced them | |

Each pin promotion maps its commits in the
[OpenVMM upstream roadmap](openvmm-upstream-roadmap/README.md), in a
separate commit, as for any pin.

### 2.5 NVX Switch Pull Request

The stage 2 pull request carries phases 5 through 8, together with a pin
that has commits 1 through 22.

- It starts as a Draft, because it changes the workload, and becomes Ready
  once the local gates pass.
- It changes existing tests, so it gets the `tests-modified` label. Its
  description explains each change under **Changes to existing tests**;
  `python3 scripts/check_test_changes.py --base origin/dev` lists them.
- Its release notes say three things:
  - existing snapshots fail to restore and must be recaptured;
  - the `nvx` API changed;
  - no ABI or format version changed, so the benchmark series continue.

### 2.6 Validation

**Table 9.** Validation levels.

| Level | What | Where |
| --- | --- | --- |
| Unit | Backend leaves, masks, MSR policy, and preflight; restore arithmetic; packet, sample, and manifest encodings; NVX decoders and checks; P4's injection | OpenVMM's package tests and NVX's `check-nvx` commands |
| Backend | Page validity through freezing, setting reference time, save and restore, and TSC writes while frozen; #GP on the reference counter | The backend probe, on KVM, MSHV, and WHP hosts |
| MicroVM | Every scenario on each backend, plus the new negative scenarios. Across a restore, monotonic time pauses, and boot time and the wall clock count the downtime. Across a rollback after the anchor, monotonic time and boot time pause, and the discipline corrects the wall clock. Across a KVM rollback before the anchor, every clock runs on | `python3 scripts/nvx.py test-microvm --backend BACKEND` |
| Cross-host | A restore between two hosts of one generation on each backend; a rate change on one KVM host through `KVM_SET_TSC_KHZ` | CI runners |
| Soak | 24 hours per backend, with a warp probe across processors and drift against host UTC | Remote hosts |
| Performance | Cold start, restore latency, `clock_gettime` cost, and the benchmark suite | A same-host comparison of both modes on one pin |

Cold start and restore no longer measure the guest TSC offset or pair a
synchronized TSC set with host time, and restore no longer advances the
LAPIC timers, VM time, or the RTC, so both should get faster. A vDSO clock
read gains the page's sequence, scale, and offset reads around RDTSC, so
phase 0 measures its cost before any baseline changes. On one workstation,
a read cost up to about 5 ns more; see
[phase 0](#phase-0-feasibility-spike).

### 2.7 Rollout and Compatibility

- **Stage 1.** The pin bumps change no behavior.
- **Stage 2.** No ABI or format version changes (D13): the time ABI, the
  snapshot manifest and key, the restore packet, the time sample, and the
  microVM ABI keep their versions while their content changes. Existing
  snapshots fail to restore with `E_MANIFEST_TIME` and must be recaptured,
  and nothing keeps older guests or APIs working. The public API of the
  `nvx` crate breaks within its 0.2.0 alpha series (D14). The benchmark
  series continue, so their history shows the switch's effect. The
  [regression gate](benchmarks.md#ci-collection) fails a metric only when it
  is more than 50% worse than the median of its last 10 points, and
  lower-is-better millisecond metrics must also be more than 10 ms slower.
- **Stage 3.** The deletion removes the flag, as soon as the switch is on
  `dev`. Nothing that NVX releases changes.
- **Hosts.** No host prerequisite is added. CI's KVM hosts emulate Hyper-V,
  and MSHV and WHP provide their enlightenments natively. `doctor` H3 checks
  both.

### 2.8 Risks

**Table 10.** Risks and their mitigations.

| Risk | Effect | Mitigation |
| --- | --- | --- |
| MSHV ignores CPUID intercept results in the hypervisor range | The identity is not uniform on MSHV | Retired: phase 0 showed that MSHV applies them on two hosts, and preflight reads VP 0's leaves at every start |
| A restored page reuses a sequence number that an interrupted reader holds | One clock read silently combines old and new page values; in the tick handler, the error persists in kernel time | Restore `ReferenceTscSequence` on MSHV and WHP; KVM increments it from guest RAM; phase 0's torn-read test gates the design. On one host, it passed on KVM, and on WHP only with the sequence restored; phase 3's backend test passes on every backend, and on MSHV, too, only with the sequence restored |
| KVM loses its master clock, such as after a host clocksource change | KVM marks the page invalid, and the guest panics | The preflight check of `KVM_CLOCK_TSC_STABLE` and host qualification; the panic is the designed outcome |
| A nested KVM host's TSC changes through Hyper-V reenlightenment | `kvm_hyperv_tsc_notifier()` updates KVM's master clock but not an already-set page, through Linux 7.3, so the page stays valid but stale. Today's raw-TSC time ABI has the same exposure | Qualify only hosts without reenlightenment (phase 0); send KVM a fix that requests a page update in the notifier, with a regression test |
| Skew between processors' TSCs | Reference time differs across processors | `doctor` H5's skew bound, the exact common TSC at restore, and the soak's warp probe |
| `udelay` after a restore at another TSC rate | Linux calibrates delays from the boot-time rate, so a delay scales with the rate ratio | OpenVMM logs the partition's TSC rate at the cold boot and at every restore, so the logs give the ratio (D12) |
| Monotonic time hides downtime (D5) | Workload state that expires on `CLOCK_MONOTONIC`, such as a cache entry or a token lifetime, outlives a long downtime | Workloads that need elapsed time across a restore read `CLOCK_BOOTTIME` or the wall clock, which count it; the state file reports `D` |
| P4 injects a wrong, a repeated, or an unrepresentable interval | Boot time and the wall clock jump or overflow | The repair injects the packet's downtime, which OpenVMM clamps at zero, once per restore generation; P4 refuses a second injection for one generation and an interval that either clock can't represent; the wall-clock step to host UTC then corrects the wall clock |
| No version tells formats or peers apart (D13) | A mismatched snapshot, guest, or OpenVMM can't be refused by version | The manifest decoder requires `R_c`, so an old snapshot fails with `E_MANIFEST_TIME`; a mismatched guest fails its conformance checks and powers off with status 193 |
| Out-of-tree kernel patches | Each kernel update must rebase them | Upstream P2 and P3; P1 and P4 stay NVX-only |
| The cost of a vDSO clock read | Slower `clock_gettime` | Measure in phase 0; the page is the standard Hyper-V guest clock |
| A guest writes `IA32_TSC` on MSHV, whose hypervisor offers no intercept of it | The hypervisor invalidates the page for good, and P1 stops the guest at its next clock read | Only kernel code can write the MSR, and NVX's kernel never does; the stop is loud rather than wrong time; the contract test requires the page to read invalid after the write, so it fails if MSHV ever keeps the page valid with its time jumped. An intercept of the write, as WHP's `TscMsrWrite` exit offers, would let OpenVMM raise #GP on MSHV too |
| On MSHV and WHP, the page is an overlay that OpenVMM cannot read | OpenVMM cannot verify the page | The guest's checks and P1; KVM's page lies in guest RAM, where tests can read it |
| A guest panic surfaces as a triple fault | Diagnosis relies on the console | `nvx` has OpenVMM end the VM with status 196 on the triple fault, and the console holds the panic's message (D6) |

### 2.9 Open Questions

Phase 0 answers the first four; phase 5 answers the last. Phase 0 has
answered question 1, and questions 2 and 3 for WHP; phase 3 has answered
question 3 for MSHV, phase 4 question 2, phase 5 question 5, and phase 9
the first half of question 4.

1. Does MSHV apply CPUID intercept results to `0x40000000` through
   `0x40000005` while its Hyper-V interface is on? (D1) Yes, on two Azure
   MSHV hosts; see [phase 0](#phase-0-feasibility-spike).
2. Can MSHV fail a guest `IA32_TSC` write while its Hyper-V interface is
   on? WHP can, through its `TscMsrWrite` exit. MSHV cannot, with or without
   the interface: its hypervisor refuses an MSR-index intercept of
   `IA32_TSC`, and its generic MSR intercept does not deliver the write, so
   the write invalidates the page; see
   [phase 4](#phase-4-guest-tsc-write-policy).
3. Does MSHV let OpenVMM read and restore `ReferenceTscSequence`, and does
   its next page update move the sequence past the restored value? WHP does
   both: the thaw after the restore moves it. So does MSHV, through register
   `0x0009001A`; see [phase 3](#phase-3-capture-restore-and-samples).
4. Do the Azure KVM hosts use Hyper-V reenlightenment, and will KVM take a
   fix that updates the page in `kvm_hyperv_tsc_notifier()`? They do: each
   Azure KVM runner that phase 9 probed enables it, though no notification
   there changed a runner's TSC rate; see
   [phase 9](#phase-9-validation-and-the-switch). The fix has not been
   sent.
5. Which interface should P4 expose, such as a root-only file under
   `/sys/kernel`, and how does it tie an injection to a restore
   generation? A root-only file, `/sys/kernel/nvx/sleep_injection`, which
   takes the VM process's generation ID with the downtime, and refuses the
   generation ID of the last injection; see
   [phase 5](#phase-5-nvx-kernel).

### 2.10 Effort and Schedule

**Table 11.** Effort by phase.

| Phase | Work | Engineer-weeks |
| --- | --- | --- |
| 0 | Feasibility spike | 1 |
| 1 | CPU profiles out of the time ABI | 0.5–1 |
| 2 | Partition profile | 1–1.5 |
| 3 | Capture, restore, and samples | 1.5–3 |
| 4 | Guest TSC-write policy | 0.5–1 |
| 5 | NVX kernel | 0.5–1.5 |
| 6 | NVX guest agents and public API | 1.5–2.5 |
| 7 | NVX host, scripts, and CI | 1.5–2.5 |
| 8 | Documentation | 0.5–1 |
| 9 | Validation and the switch | 1–2 |
| 10 | Deletion | 0.5–1 |
| | **Total** | **10–18** |

The critical path runs through phases 0, 1, 2, 3, 9, and 10. With one
engineer on OpenVMM (phases 1–4 and 10) and one on NVX (phases 5–8), the
work takes about 7–10 calendar weeks. These sizes are top-down estimates;
phase 0 should replace them with a bottom-up estimate.

### 2.11 Definition of Done

- NVX microVMs on KVM, MSHV, and WHP boot only on Hyper-V reference time,
  and their guests pass the checks of [1.4](#14-guest-visible-contract).
- OpenVMM no longer contains the time ABI's raw-TSC mode, and CPU profiles
  work as before.
- Every time scenario passes on all three backends, and so do the new
  negative scenarios and a cross-host restore per backend.
- Across a restore and a capture rolled back after its anchor, monotonic
  time pauses on every backend, and across a restore, boot time and the
  wall clock count the downtime. A KVM rollback before the anchor leaves
  every clock running.
- A guest cannot reach the reference counter on any backend, nor write the
  TSC on KVM and WHP; on MSHV, a TSC write invalidates the page, and an
  invalid page stops the guest with P1's message on every backend.
- A processor that a capture stops in the middle of a page read retries
  after the restore on every backend, including after a cross-host restore.
- The documentation, the roadmap, and the public API snapshots are updated,
  and no ABI or format version changed.

## Appendix A: Prototype Evidence

The experiments ran on 2026-12-10 at OpenVMM pin `8276c7830`. The targets
were:

- local WHP and KVM under WSL 2, on an i9-12900H;
- Azure CI runners with Xeon 8370C and 8573C and EPYC 7763 and 9V74
  processors.

The microVM runs used NVX's Linux 7.3.7 with `CONFIG_HYPERV` and P1. The
rows that start with *Phase 0* ran on 2026-12-11 at pin `ebcca3a63`, on the
i9-12900H's WHP and on its KVM under WSL 2, which runs Linux 6.18, with the
mask `0xa60`. Their raw-TSC baselines ran today's time ABI on NVX's release
kernel. The rows that start with *Phase 3* ran on 2026-12-13 at pin
`dbba39d5a`, on the i9-12900H and on Azure CI runners with Xeon 8370C (KVM
and WHP) and 8573C (MSHV) processors. The rows that start with *Phase 4*
ran on 2026-12-14 at pin `31bfae740`, on the i9-12900H and on Azure CI
runners with Xeon 8370C (KVM and WHP), Xeon 8573C (MSHV), and EPYC 9V74
(every backend) processors. The rows that start with *Phase 5* ran on the
same day, pin, and targets, with NVX's kernel at phase 5.

**Table 12.** Prototype results.

| Experiment | Targets | Result |
| --- | --- | --- |
| Page validity for 10 seconds per target and mode | 26: 9 KVM, 8 MSHV, 9 WHP | No invalid page in about 81,000 samples and 1.6 × 10^10 page reads. The scale matched the frequency MSR to 0.000 ppm |
| Restore into a fresh partition on another host | 10 pairs across the 3 backends | Reference time stayed exact across TSC rate changes of −17.7 %, +21.5 %, and +6.2 %. The page read the reference time that the restore had set, plus the time since thaw, within 0.15 ms. One WHP pair, 9V74 to 7763, was refused on XSAVE state: a CPU difference, not a time one |
| Reference counter withheld | 26 | Reads raised #GP on every backend, and the page was unaffected |
| OpenVMM writes a processor's TSC while time runs | 26 | KVM recomputed the page. MSHV and WHP invalidated it permanently |
| OpenVMM writes a TSC or sets reference time while time is frozen | 26 | The page stayed valid and continuous. MSHV refused to set reference time while time ran |
| MicroVM boot without today's time ABI, masks `0xa70` and `0xa60` | 11 | All 17 boots used the page as the only clocksource, marked the TSC unstable, brought up 2 processors, and never touched the reference counter |
| Guest `IA32_TSC` write under `0xa70` | 11 | On MSHV and WHP (6 runs), P1's panic, then a triple fault. On KVM (5 runs), reference time jumped by `(2^44 - TSC) / F`, 6,028 to 7,649 s, with RCU stalls in 2 runs |
| Mask `0xa60` | 6 | No host used the enlightened APIC, and the VP assist page write raised #GP (P2) |
| Hypervisor CPUID bit on KVM | 8 Azure KVM hosts | The bit was clear on all 8. On the 4 that ran microVMs, the guests did not detect Hyper-V until OpenVMM set it |
| PIT broadcast device | 11 | Present only on MSHV and WHP, whose CPUID leaf 6 lacks ARAT. Linux's AMD ARAT quirk runs after the PIT decision |
| Secondary processor bring-up | 11 | 147–160 ms without `constant_tsc`; 1–3 ms with it |
| *Phase 0:* guest `IA32_TSC` write | WHP and KVM | On WHP, the write succeeded and invalidated the page for good. With `TscMsrWrite` in the MSR exit bitmap, it exited, OpenVMM raised #GP, and the page stayed valid and continuous. On KVM, without the MSR filter, the write succeeded and page time jumped by 2^40 / F, 377 s, while the page stayed valid |
| *Phase 0:* page sequence register | WHP | Register `0x501A` held the guest's page sequence. Written as 1002 while time was frozen, it read 1003 after the thaw, and the page stayed valid and continuous |
| *Phase 0:* read torn by a restore | WHP and KVM | A processor stopped between the loads of a page read, after the sequence, the TSC, and the scale, and was restored into a new partition in another process. On KVM, the sequence went from 1 to 2, and the reader retried. On WHP, the new page restarted at sequence 1, the saved sequence, so the reader did not retry; with the saved sequence written back before reference time was set, the thaw made it 2, and the reader retried |
| *Phase 0:* reference time after a restore | WHP and KVM | The first page read after the restore found `R_c` plus the time since reference time restarted, within 0.08 ms |
| *Phase 0:* page update with a running reader | WHP and KVM | On KVM, a second processor that read the page in a loop saw no sequence 0 across 8,000 rewrites by `KVM_SET_CLOCK`. Linux 6.6 and 6.18 both rewrite the page from `kvm_guest_time_update()`, which every vCPU runs after a clock change, taking the page's lock, before it re-enters the guest. WHP refused to suspend partition time while the second processor ran |
| *Phase 0:* PIT broadcast device | WHP, 2 processors | Present without ARAT. With ARAT set in leaf 6, which had to be added to the CPUID exit list, absent: every processor ticked on its own LAPIC timer, in TSC-deadline mode, since no CPU profile cleared CPUID.1:ECX[24] |
| *Phase 0:* vDSO `clock_gettime(CLOCK_MONOTONIC)` | WHP and KVM, 2 and 8 processors | Per-processor medians of 19.3–27.2 ns through the page against 17.7–20.8 ns through the raw TSC on WHP, and of 21.4–26.8 ns against 17.7–22.2 ns on KVM. `rdtsc` took 6–8 ns |
| *Phase 0:* 20-minute soak with 8 processors | WHP and KVM | 112 warp rounds on WHP and 113 on KVM, over 28 processor pairs after 5-second idle gaps, all within the 1 µs bound: at most 32 ns of offset and 81 ns of uncertainty, and no backward step. The page stayed the only clocksource |
| *Phase 0:* the KVM host's own clock | WSL 2 | The WSL 2 kernel has Hyper-V privileges `0xae7f`, which include the reenlightenment privilege and the invariant-TSC control; it uses the control and marks its TSC reliable |
| *Phase 3:* read torn by a restore | KVM, MSHV, and WHP | OpenVMM's virt backend test of the same tear, with the capture and restore primitives of phase 3. The reader retried on every backend, and reference time resumed from `R_c` within the time since the restore anchor. Without the saved sequence, the restored page kept the saved sequence, 1 on WHP and 2 on MSHV, so the reader did not retry |
| *Phase 3:* microVM capture, restore, and rollback | 5 targets: WHP and KVM on the i9-12900H, and one Azure host per backend; 3 cross-host pairs | With the guest requesting each capture through the snapshot port, monotonic time resumed 14 to 129 ms after it stopped, across downtimes of 10 to 15 s, on one host and across hosts, the guest's work around the request included. Captures that failed after their anchor rolled back on every backend, and one that a periodic LAPIC timer failed rolled back from before its anchor on KVM |
| *Phase 4:* intercepts of `IA32_TSC` on MSHV | 2 MSHV hosts, Xeon 8573C and EPYC 9V74 | MSR-index intercepts of `IA32_TSC`, `IA32_TSC_ADJUST`, and `IA32_TSC_AUX`: `HV_STATUS_ACCESS_DENIED` for reads, writes, and both, with and without synthetic processor features `0xb83`; of `HWCR` and `0x40000118`: accepted. The generic MSR intercept: invalid with a write-only mask; with reads and writes, it delivered the reference counter and `IA32_TSC_ADJUST`, but not the TSC write, after which the page read sequence 0 |
| *Phase 4:* guest `IA32_TSC` write in OpenVMM's mode | 8 targets: WHP and KVM on the i9-12900H, and Intel and AMD Azure hosts per backend | On KVM and WHP, #GP, with the TSC, the page's scale and offset, and the page's time unchanged; on MSHV, the write took effect and left the page invalid. Without KVM's filter range, no #GP, and the still valid page gave 376.75 s, 2^40 cycles, more than the partition's reference time; without WHP's `TscMsrWrite` exit, the TSC moved 2^40 cycles ahead, and the page read sequence 0 |
| *Phase 5:* NVX's kernel in OpenVMM's mode | 8 targets: WHP and KVM on the i9-12900H, and Intel and AMD Azure hosts per backend | Privileges `0xa60`, the page as the only clocksource, and each processor's LAPIC timer, in one-shot mode, as its tick device, with no broadcast device. No unchecked MSR access or synthetic-timer failure, where phase 0's prototype kernel logged one of each. A guest `IA32_TSC` write raised #GP on KVM and WHP; on MSHV, P1's panic, then a triple fault. P4 added 100 s to boot time and the wall clock but not to monotonic time, and refused a repeated generation ID, malformed writes, and unrepresentable downtimes without changing a clock |
| *Phase 5:* cold boot against the current kernel in the raw-TSC mode | 6 Azure hosts, 40 alternating boots per kernel | To the kernel's `Run /init`, −0.8 % to +0.6 % on four hosts, each 95 % confidence interval including no difference; +5.3 ms (+0.8 %) on the Xeon 8573C's MSHV, and −37.3 ms (−3.6 %) on the EPYC 9V74's WHP. From `Run /init` to the boot marker, 4 to 27 ms more, from the raw-TSC agents' report-only violations |

## Appendix B: Hyper-V Privileges

**Table 13.** Privileges in CPUID `0x40000003` EAX.

| Bit | Privilege | Time ABI (`0x8860`) | Profile (`0xa60`) |
| --- | --- | --- | --- |
| 0 | Access to the VP runtime MSR | No | No |
| 1 | Access to the partition reference counter | No | No: a fallback read raises #GP |
| 2 | Access to the SynIC MSRs | No | No |
| 3 | Access to the synthetic timer MSRs | No | No |
| 4 | Access to the APIC MSRs and the VP assist page | No | No (see D2) |
| 5 | Access to the hypercall MSRs | Yes | Yes; Linux requires it |
| 6 | Access to the VP index MSR | Yes | Yes; Linux requires it |
| 9 | Access to the reference TSC page | No | Yes |
| 11 | Access to the frequency MSRs | Yes | Yes |
| 15 | Access to the invariant-TSC control | Yes | No |

## Appendix C: Linux Code Paths

**Table 14.** Linux 7.3 code that the profile relies on.

| Function | File | Behavior that matters |
| --- | --- | --- |
| `ms_hyperv_platform()` | `arch/x86/kernel/cpu/mshyperv.c` | Detects Hyper-V only with the hypervisor bit, the signature, a highest leaf of at least `0x40000005`, and the hypercall and VP-index privileges |
| `ms_hyperv_init_platform()` | `arch/x86/kernel/cpu/mshyperv.c` | Takes the TSC rate and LAPIC timer period from the frequency MSRs, registers the page clocksource, and marks the TSC unstable without the invariant-TSC control |
| `hv_init_tsc_clocksource()` | `drivers/clocksource/hyperv_timer.c` | Registers the page at 10 MHz and makes it the scheduler clock without the invariant-TSC control |
| `read_hv_clock_tsc()` and `read_hv_clock_tsc_cs_snapshot()` | `drivers/clocksource/hyperv_timer.c` | Fall back to `read_hv_clock_msr()`, the reference counter, when the page is invalid; P1 changes that helper |
| `hv_cpu_init()` | `arch/x86/hyperv/hv_init.c` | Writes the VP assist page MSR unconditionally; P2 changes this |
| `hv_stimer_setup_percpu_clockev()` | `arch/x86/hyperv/hv_init.c` | Logs "stimer setup failed" without direct-mode synthetic timers; P3 changes this |
| `apic_needs_pit()` | `arch/x86/kernel/apic/apic.c` | Keeps the PIT without ARAT. The AMD quirk in `init_amd()` sets ARAT only in `arch_cpu_finalize_init()`, after `late_time_init()` |
| `calibrate_delay_is_known()` | `arch/x86/kernel/tsc.c` | Reuses an online processor's delay calibration only with `constant_tsc`. Otherwise, each secondary processor calibrates its own |
| `tsc_enable_sched_clock()` | `arch/x86/kernel/tsc.c` | Makes `udelay` use the TSC at the boot-time rate |
| `vread_hvclock()` | `arch/x86/include/asm/vdso/gettimeofday.h` | Returns `U64_MAX` for an invalid page, which `arch_vdso_cycles_ok()` rejects, so the vDSO falls back to the system call |
| `kvm_hv_setup_tsc_page()` | `arch/x86/kvm/hyperv.c` (host) | Increments the sequence that the page in guest RAM holds, and skips a page that is already set |
| `kvm_hyperv_tsc_notifier()` | `arch/x86/kvm/x86.c` (host) | Updates KVM's master clock after Hyper-V reenlightenment without requesting a page update |
