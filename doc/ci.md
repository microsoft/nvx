# Continuous integration

The GitHub Actions workflow has two microVM test layers on Azure-hosted
self-hosted KVM, MSHV, and WHP virtual machines. Each backend has a pool of
runners labeled by operating system, backend, and `virtual-machine`, plus one
of two mutually exclusive roles; see
[Job graph and runner capacity](#job-graph-and-runner-capacity) for their
sizes. Every runner but two per backend carries `general`, which every
non-benchmark backend job requires, so those jobs can use any of them without
binding a workload to a specific host. The remaining two, one per CPU vendor,
carry `benchmark` instead of `general`, and each is dedicated to the platform
job of its vendor's performance series. This keeps unrelated long jobs from
delaying the platform measurements and makes every run measure each
performance series on the same VM
(see [Benchmarks](benchmarks.md#ci-collection)). Before it measures, each
platform job also checks that its runner is still the host that the series'
history comes from (see
[Expected benchmark hosts](benchmarks.md#expected-benchmark-hosts)). CI runs
none of OpenVMM's own tests: OpenVMM's checkin gates test the pinned revision
of `feature/microvm/dev`, on the pull requests into the branch that are ready
for review and on the pushes to it, on OpenVMM's own runners, and the
GitHub-hosted `openvmm-ci` job checks
that they passed the jobs that cover NVX's use of OpenVMM; see
[OpenVMM CI](#openvmm-ci).
Two jobs per backend exercise Linux, SMP, virtio, sandbox, and snapshot
behavior through the public OpenVMM CLI, on the NVX Linux kernel plus the
selected Alpine, Ubuntu, or Azure Linux initramfs. Both run on the backend's
`general` runners, with the same OpenVMM and `nvx` builds. The
`nvx-microvm-tests-{kvm,mshv,whp}` jobs run the default suite on the Alpine
initramfs, each in shards of about equal duration that run in parallel, one
runner each (see [MicroVM test shards](#microvm-test-shards)). Beside them,
the `nvx-microvm-guests-{kvm,mshv,whp}` jobs run the
guest smoke and sandbox steps, which need no result of that suite: the public
managed sandbox acceptance, the Ubuntu guest tests, the one-vCPU Azure Linux
smoke set, and the Ubuntu sandbox steps. Only
those steps read the Ubuntu and Azure
Linux artifacts, so only the guest and sandbox jobs wait for them (see
[Guest artifact handoff](#guest-artifact-handoff)). Every guest runs under the
same time ABI checks. Alpine-control-only scenarios remain explicit and are
rejected for the Ubuntu initramfs. The debug-kernel jobs skip the Ubuntu and
Azure Linux tests. Each job uploads its failure logs under a name of its own:
`nvx-microvm-tests-<backend>-shard-<n>` for shard `<n>` of the default suite,
`nvx-microvm-tests-<backend>-guests` for the guest and sandbox steps, and
`nvx-microvm-tests-<backend>-debug` for the debug kernel.
Every microVM job, the guest and sandbox and debug-kernel ones and each shard
too, also uploads the
[scenario duration report](usage.md#scenario-duration-report) of each
`test-microvm` step, whether the job passes, fails, or is cancelled. The
30-day artifact is named
`nvx-microvm-durations-<os>-<backend>-<kernel>[-guests|-shard-<n>]-<run-id>-<run-attempt>`,
where `<kernel>` is `default` or `debug`, the guest and sandbox jobs add
`-guests`, and the shards `-shard-<n>`, so that each job and attempt keeps its
own.
Every harness launch, in the tests and the benchmarks, scans the OpenVMM
console for the guest's [time ABI](design/3.2-clock-and-time.md) output, and the tests
scan every boot console that they read, on a Unix socket or a named pipe, the
same way, to its end. An
`NVX-TIME-ABI-VIOLATION` event or a failed `NVX-TIME-ABI` conformance line
fails the scenario at once with the guest's code and detail. Guests keep the
console quiet, because every console byte costs a port exit. Only the initial
clock step precedes the guest's boot marker; the other boot checks finish
afterwards and still power off with status 193 on failure, possibly in the
middle of a scenario. A guest prints one `NVX-TIME-ABI` line per recorded
check phase (boot, then capture and restore after a restore) and a runtime
line only when `/sbin/nvx-time status` asks, after waiting up to 30 s for
pending checks. The test runners ask after every cold boot whose shell is on
a console the harness reads, the OpenVMM console or a boot console that it
connects to, before any other input, and wait for the query to exit, so the
console's echo of later input cannot split its lines. Cold boots with no shell
there are only scanned: one-shot workloads, and the managed lifecycle, where
init starts the managed agent instead of a shell. A failing boot check still
powers them off with status 193, which fails the run. The query must
exit 0 with a passing `NVX-TIME-ABI` boot line, which reports ABI version 1,
generation 0, a plausible TSC rate, and the backend's LAPIC rate; a missing
line means the guest image or OpenVMM does not implement the ABI, a check
still pending after the guest's 30 s wait fails, and a report-only guest
(`NVX-TIME-REPORT`) is never accepted. A guest image whose `nvx-time` has no
`status` subcommand fails with that reason. The runtime line only records
the wall-clock discipline's state. Benchmarks never ask, so their measured
intervals stay quiet. An OpenVMM exit
status of 193, 194, or 195 is reported as the guest's time ABI conformance,
runtime-violation, or restore-repair power-off, together with the event that
preceded it, instead of as a generic exit status.
The guest's terminal also echoes console input that arrives while a command
runs into whatever that command prints (#785), so the test runners never
type a guest script line by line. They stage it whole in a file with a
here-document, then run it with the last input line. When a scenario parses
the script's output, that line first prints `NVX-GUEST-SCRIPT-START` and then
sources the script into the shell, and the scenario reads only what follows.
A staged script that waits for a line from the host turns the terminal's
echo off before it announces that it waits.
OpenVMM relays the byte channel to its stderr while the boot console is the
guest's console, with no order against the console on its stdout, so where
the test runners read stderr on the console's stream, a byte channel write can
land inside a console line (#1290). The `lifecycle` scenario, whose script
writes six bytes to the byte channel just before it prints its marker, reads
stderr through a pipe of its own: it matches its markers only on the console,
requires the six bytes on stderr, in order, and checks both streams for
kernel log lines, which the early console prints on the byte channel. Its log
interleaves the two streams by whole lines.
The `smp`, `smp-snapshot`, and `restore-processors` scenarios run the guest
warp probe, `/sbin/nvx-time-probe warp --clock reference --bound-ns 1000`,
over every pair of online CPUs after each boot or restore, in two rounds with
all vCPUs halted for 1 s between them, so that a host without an invariant TSC
corrects the guest TSC as idle host CPUs wake (#265). The probe reads
reference time through the reference TSC page, as the guest's clocks do.
Every pair in every round must stay within the time ABI's 1 µs
[cross-vCPU skew bound](design/3.2-clock-and-time.md#327-cross-processor-consistency) for both the
backward step of reference time and the ping-pong offset; a stalled pair or an
inconclusive measurement also fails. `smp` boots each requested processor
count. `smp-snapshot` captures one snapshot per requested count and restores
it once, and the first snapshot a second time to prove that a restore leaves it
reusable. `restore-processors` captures one boot-online CPU with capacity 8 and
probes the CPUs that each restore target activated. After the 1/2/4/8-CPU
restores, it restores the same snapshot once without `--restore-processors`.
`platform-restore-processors` does the same for a platform snapshot of
capacity 4, with the requested counts up to 4: its capture boots with
`maxcpus=1` and sandbox blocks, each restore must also report the platform
repair, and OpenVMM must refuse the counts 0, 3, and 8 before the guest runs.
After the warp probe, every `smp-snapshot` and `restore-processors` restore
runs `/sbin/nvx-time status`, which waits for the restore's deferred checks;
it must exit 0 with a passing `NVX-TIME-ABI ... phase=restore` line that
reports the backend's LAPIC rate, the restored CPU count, and generation 1:
every scenario captures a cold-booted guest, and OpenVMM cannot capture a
restored one. The query also prints the source's boot and capture lines,
which keep the CPU count their checks covered, so only the restore line must
match the restored CPU count.
Every restore runs with OpenVMM lifecycle profiling and must report exactly one
`startup.vp_thread_bind` record. Its `startup.vp_bind_*` records must show that
an explicit MSHV target binds exactly VPs `0..N-1`, while untargeted MSHV
restores and all KVM and WHP restores bind the full capacity.
Captures do not wait for a clocksource: the guest kernel selects the
reference TSC page, its only clocksource, before userspace starts, so the
transitional `tsc-early` window that once let the clocksource watchdog compare
`tsc-early` with jiffies across a restore (#253) never reaches the guest's
userspace.
A restore fails as soon as its guest prints `NVX-RESTORE-PROCESSORS-FAIL` or
`NVX-WARP-PROBE-FAIL`, rather than waiting for the phase timeout; a failed
probe also powers the guest off with status 97. Restore-processor logs record
OpenVMM's time ABI events: `time ABI reference-time rates`, which reports the
CPU profile, the partition's TSC rate, the TSC rate of the guest's cold boot,
and the LAPIC rate, and `time ABI reference-time restore clock`, which reports
the downtime, its source, and how long the restart of reference time took.
The `restore-downtime` scenario covers the time ABI's long-downtime case. It
captures four snapshots, at 1 and 8 vCPUs, each with and without
`rcupdate.rcu_expedited=1`, then waits 30 s, longer than the guest's 21 s RCU
stall timeout, and restores each one. Every restored guest must run the warp
probe, report a passing restore line through `nvx-time status` before the
harness stages its check, and report `/sys/kernel/rcu_stall_count` as 0 two
seconds later, an uptime of at least 30 s, and a boot time at least 30 s
ahead of its monotonic time: as the time ABI's
[suspend semantics](design/3.2-clock-and-time.md#328-downtime-and-continuity)
require, boot time counted the downtime, while monotonic time paused across
it. The captures share one downtime window, so the scenario adds about a
minute per backend.
Before each capture, the guest starts a CPU-bound workload in a cgroup of its
own and freezes it, as guest preparation freezes the workload for paired
scratch, arms a one-hour timer on the monotonic clock, records its clocks, its
frequency correction, the workload's CPU time and cgroup usage, and the length
of its kernel log, and leaves a slew of its clock in flight: an adjtime of
5 ms, which the kernel slews at 500 ppm for 10 s, and whose rate it caches in
its tick length from the next second on, which a second's wait lets pass.
Each capture's OpenVMM boots with the `host-rate-offset-ppm` test hook at
100 ppm, so that the guest holds a large frequency correction, with which the
host's own composes, and the capture allows this preparation 15 s beyond the
scenario's timeout. The scenario then restores each snapshot again after a
simulated year: OpenVMM's `downtime-add-s` test hook adds what brings the
downtime to 60 s below a year, which bounded the downtime until the time ABI
moved to reference time, from the same boot's monotonic clock without
expedited grace periods, and from UTC with them, through the
`boot-id-mismatch` hook, which simulates a reboot or another host. Last, it
restores the first snapshot after a simulated downtime of a year and a second,
which no bound refuses any more. Each guest must pass the warp probe and its
restore checks, report no RCU stall and no kernel warning since the capture,
and record the downtime from the expected source, at least the simulated
downtime and at most the time since the capture started beyond it. Against
its realtime clock, which follows host UTC across the downtime and must stand
within 10 s of it, its boot-time clock must lead by the simulated downtime,
and its monotonic and raw monotonic clocks must lag by the real downtime, each
within 1 s, whatever frequency correction and slew it held before the
capture, and the repair, which added the downtime to the realtime clock too,
must have stepped it back by the simulated downtime, within 1 s. The timer
must not fire, since monotonic time paused across the downtime, the frozen
workload must gain no CPU time or cgroup usage across the restore and about a
second's in the second that it then runs, and the restore must print its
marker at most 10 s later than the snapshot's restore after the 30 s downtime
did: nothing in a restore scales with the downtime, which the repair adds to
boot time and the wall clock at once.
The harness prints a summary of each restore, and the CPU time of the console
shell's reaped children, among them the capture's requester, which ran at the
capture, must stay below ten minutes: the scheduler clock pauses across the
downtime, and the guest kernel's
[scheduler patch](../kernel/patches/0005-sched-charge-at-most-a-second-at-once.patch),
which charges a running task at most a second of one runtime update, guards
against a host suspend that moves it. The simulated restores add about a
minute per backend.
The `restore-tsc-rate` scenario, which runs only when named, restores a
snapshot of a two-vCPU guest at another TSC rate, as a restore on a host whose
TSC runs at another rate does, through OpenVMM's `dest-rate-offset-ppm` test
hook. On KVM, the hook runs every vCPU's TSC 2000 ppm faster than the host's
through `KVM_SET_TSC_KHZ`, eight times the 250 ppm within which KVM leaves a
requested rate unscaled, and the scenario restores the snapshot so, then
2000 ppm slower. No CI job runs it: a restore never otherwise scales the TSC,
and on some nested KVM hosts, such as CI's Xeon 8573C runners, the scaling
leaves the reference TSC page a constant offset of up to 3 ms from KVM's
clock, though at the new rate, so the guest's repair fails to pair a time
sample. MSHV and WHP cannot run the guest TSC at another rate than their
hypervisor's: OpenVMM must refuse the hook with `E_TEST_HOOK` before the
guest runs, and the snapshot then restores without it. Each restored guest
must pass the warp probe and its restore checks. OpenVMM's record of the
restore's clock must show VP 0's TSC at the host's rate, which its record of
the partition's rates gives, scaled by the hook to the kHz, and the guest's
TSC rate MSR must read that rate. The guest then measures its TSC against its
raw monotonic clock for a second, which must give the same rate within
100 ppm, so that the reference TSC page counts the TSC at its new rate: it
measures up to three times, while a measurement misses, since a vCPU
descheduled between its reads of the clock and of the TSC at either end skews
it by the time that it lost, 100 ppm for each 100 µs. It then takes two time
samples 5 s apart, after one that it discards. Both must pair with its
clocks, which needs its reference time to agree with OpenVMM's, which on KVM
counts KVM's clock whatever the guest TSC does, and the guest must have read
its reference time at most 1 ms apart around each, since a sample's latch, at
which OpenVMM reads host UTC, lies anywhere in between: it takes up to three
windows of two samples, retrying one that fails either condition, as when a
vCPU is descheduled, or between whose samples host UTC's disruption counter
changed or the host's time service updated host UTC, which may step or slew
it. CI's nested runners bracket a sample within 0.1 to 0.4 ms. Between them,
host UTC must run at its published correction against the guest's reference
time, within 1000 ppm, half the hook's offset, which a page that kept the
TSC's old rate would add, beyond the uncertainty of the samples' latches,
half of each bracket: at most 200 ppm for two 1 ms brackets 5 s apart. A last
window whose disruption counter changed, or that the time service updated
and in which host UTC ran off its published correction, fails the scenario
as inconclusive. The harness prints a summary of each restore, with the rate
that the guest's kernel calibrated at its cold boot, which it keeps. The
scenario takes about 15 seconds.
The `time-abi-conformance` scenario boots the largest requested vCPU count and
runs the guest's exhaustive CI check, `/sbin/nvx-time exhaustive`, which the
boot check leaves to CI. On every online CPU it checks every leaf
`0x40000006..=0x400000ff` and every base `0x40000100..=0x4000ff00` for another
hypervisor signature (checks `X1` and `X2`); the Hyper-V MSRs that the boot
check reads, the VP index, both rates, which every CPU must share, and the
enabled reference TSC page, and the faults of reads of the reference counter
and the invariant-TSC control (`X3`); the faults of the invariant-TSC
control's read and of its writes of 0 and 1 (`X4`); the faults of writes to
the VP index, the reference counter, and the frequency MSRs (`X5`); and the
faults of reads of `IA32_TSC_ADJUST` and `IA32_TSC_DEADLINE` (`X6`). `X7`
checks the guest-visible `HWCR` and `DE_CFG` read and write rules
of [Table 3.7](design/3.2-clock-and-time.md#322-msrs) on both AMD and Intel
profiles. On AMD it also checks each vCPU's extended APIC ID, compute unit
and node against [Table 2.2](design/2.2-cpu-and-topology.md).
The harness requires a passing `NVX-TIME-ABI-EXHAUSTIVE` line for every
check on every CPU, a summary with `status=ok`, the requested CPU count, and
no failures, and exit status 0; a failure lists each failing check with the
guest's detail. The guest command fits on one console line, so the console's
echo of it ends before the check prints. The guest then reports the time ABI's
contract as its kernel shows it: the reference TSC page,
`hyperv_clocksource_tsc_page`, must be the current clocksource and the only
available one but for the jiffies, the kernel log must show that the kernel
marked the TSC unstable for running on Hyper-V and read Hyper-V privileges
`0xa60`, and no CPU may list the `tsc_reliable` flag.
Three scenarios cover the time ABI's failures, on one vCPU each. Their guests
boot with `loglevel=1`, with which the kernel prints a panic on the console,
and OpenVMM runs with `--guest-crash-action exit:196`, as `nvx` runs it, so
the triple fault into which the microVM command line's `panic=-1 reboot=t`
turns a panic ends OpenVMM with status 196, a guest crash's, and its log
records the fault. `time-tsc-write` writes
`IA32_TSC` through `/dev/cpu/0/msr`. KVM and WHP reject the write: it must
fail with EIO, the msr driver's return of a #GP, neither the TSC nor boot time
may go back or leap more than 10 s across it, and `nvx-time status` must pass
afterwards. MSHV's hypervisor cannot intercept the write, which invalidates
the reference TSC page there: the guest must stop before it finishes its
script, with the panic of
[patch 0006](../kernel/patches/0006-hyperv-panic-when-no-clock-remains.patch),
`Hyper-V: the reference TSC page is invalid and the reference counter is
unavailable`, and OpenVMM must record the triple fault and exit with status
196. `time-reference-counter` reads the reference counter, which the time ABI
withholds: the read must fail with EIO and return nothing, the kernel must log
no unchecked MSR access, and the guest's time ABI checks must pass.
`time-invalid-page` captures a snapshot and restores it with OpenVMM's
`invalidate-reference-page` test hook, which invalidates the page as reference
time restarts, on every backend: the restored guest must stop with the same
panic before its restore marker, and OpenVMM must exit the same way. The
snapshot must then restore without the hook, and pass the warp probe and its
restore checks.
The `time-host-correction` scenario checks that the guest applies the host's
clock correction that OpenVMM publishes with each
[time sample](design/3.2-clock-and-time.md#329-time-samples), through OpenVMM's
`host-rate-offset-ppm` test hook, which publishes host UTC as running that many
ppm faster than it does, with the correction to match, and sets the time
samples' test-hook flag. A one-vCPU cold boot without the hook first reads the
host's own correction from a time sample, which must lack that flag. A one-vCPU
cold boot and a restore of a snapshot captured without the hook then target
corrections of 200 and 150 ppm against the sign of the host's own. The harness
solves OpenVMM's multiplicative composition of the host and hook rates, keeps
the hook within OpenVMM's +/-10,000 ppm range, and requires the correction to
stay below Linux's 500 ppm limit; otherwise it fails before OpenVMM starts. A
restore with a
900 ppm hook in the direction of the host's own correction publishes one
beyond that limit. These three each print the guest's time state and take up to
three pairs of time samples 5 s apart with `nvx-time sample`, or one sample
when Linux's limit holds the guest's frequency correction, after one that they
discard: the first sample after a restore can read the guest's clock late while
the restored memory that it touches faults in. Before each pair the script reads
the live state, calls `nvx-time test clear-phase` to clear any PLL phase offset
that an earlier discipline poll left with `ADJ_OFFSET | ADJ_NANO`, without
changing `STA_PLL | STA_FREQHOLD` or the held frequency, waits two seconds
for Linux's cached tick length to drop the old phase correction, and reads the
state again; it reads a third state after the pair. A changed accepted-sample
count,
held correction, clock-step state, or sample disruption counter discards and
retries the window, as does a sample that fails to pair or whose uncertainty
exceeds the 100 µs that the guest's discipline accepts, since `nvx-time sample`
reports one beyond it too. The script also retries a window between whose
samples the host's time service updated host UTC, since the update may begin
a slew that neither sample shows. Linux grows host UTC's maximum error by
500 µs a second while a time service synchronizes host UTC, and the service
sets it at each update, so a second sample whose maximum error grew by less
over the whole seconds between the samples' host UTC follows an update;
Windows reports no maximum error. A chronyd that updates host UTC every 8 s,
as on NVX's Linux runners, does so in most windows, so the checker still uses
such a window when host UTC ran at its published correction. Every
sample must carry the test-hook
flag. The correction that the guest's boot
step or restore repair took must come from a sample that the hook altered, as
the guest's time state reports with `host_test_hooks=1`: the capture runs
without the hook, so a restore whose repair kept the snapshot's correction
holds one without it. The check doesn't compare that correction with a later
sample's, since the host's time service may slew host UTC, and so change its
correction, in between. Within Linux's limit, the guest's frequency correction
must equal it to the ppb, since the guest's kernel counts reference time
exactly. Between the stable pair, which pairs host UTC and
the guest's clock with reference time, both must run at their corrections
against reference time. The guest's clock must run at the
one that it holds, within 1 ppm beyond the uncertainty of its pairings; a guest
that didn't apply the hook's correction would run 150 ppm or more off it. That
allowance, at most 41 ppm for two samples 5 s apart within the bound, must stay
below half the held correction, or the check fails as inconclusive. Host
UTC must run at its published one, within 75 ppm beyond half that correction's
change and the pairing bounds, so that the hook skewed both alike: 75 ppm is
half the 150 ppm that a hook that skewed only one of them would leave. A slew
that the host's time service began before the first sample shows in that
sample's correction, which half the change covers if the slew ends before the
second, and one that it begins between the samples follows an update, after
which a window whose host UTC ran off its correction is retried. A hook that
skewed host UTC or its correction alone fails every window. The 900 ppm
restore exceeds Linux's limit
whatever the host's own correction, and the guest must hold the limit and
report `frequency_limited=1`. Both restores must also pass the warp probe and
their restore checks.
The `cpu-profile-fallback` scenario covers `--cpu-profile auto`'s fallback to a
host profile on a CPU that no built-in profile serves, on runners that
built-in profiles serve. It cold boots one vCPU with OpenVMM's
`host-cpu-unknown` test hook, which makes `auto` treat the host CPU as
unknown, and requires exactly one `NVX-CPU-PROFILE-FALLBACK:` warning that
names a host profile with its digest and links the CPU profile request form,
a cold boot that declares that profile, and passing boot checks. It then
captures the guest and restores it with `auto` and no hook: the restore must
take the snapshot's host profile without another warning, and pass the warp
probe and its restore checks.
The `snapshot-rollback` scenario fails a capture after its quiesce. The
guest's RAM has a file of its own, so the snapshot destination's parent holds
nothing, and it disappears after boot: the capture quiesces and saves the VM,
then fails to publish, and OpenVMM rolls it back. The request must return in
the source with status 0, after OpenVMM's capture profile records exactly one
quiesce and one save but no publication, and the source must pass the checks
of a released request. The capture rolled back after its anchor, so the
source's guest sees it as a pause of its clocks, as the
[time ABI](design/3.2-clock-and-time.md#328-downtime-and-continuity)
describes. When the request returns, `nvx-time status` must exit 0 with a
passing boot line at generation 0 and no restore line, and
`/sys/module/rcupdate/parameters/rcu_cpu_stall_suppress` must read 0, since no
capture suppresses a stall detector. Once the
parent is back,
a second request of the same source must publish a snapshot and end the
source with status 0, leaving only the snapshot in the parent, and the
snapshot's restore must continue past that request exactly once.
The `platform-zero-fill` scenario covers a platform restore whose `distro`
image is shorter than the snapshot's and whose fresh scratch is absent. It
captures a platform snapshot with a 1 MiB `distro` placeholder and a 1 MiB
scratch disk, then restores it with a 601-sector `distro` image, which ends
inside a 4 KiB page, and `--restore-absent-scratch`. Reading the devices
rather than its page cache, the restored guest must find a 1 MiB `distro`
device that returns the image and then zeros, including in the page across
the image's end, and a writable 1 MiB scratch device that returns zeros and
fails a write with an I/O error. Before the guest runs, OpenVMM must refuse a
`distro` image longer than the snapshot's, an absent scratch together with a
scratch disk, a platform restore with neither, and `--restore-absent-scratch`
on a cold boot, and no restore may change the image or the snapshot.
`scratch-snapshot` also requires OpenVMM to refuse `--restore-absent-scratch`
for its `workload-start` snapshot, whose scratch is paired, because only a
platform snapshot's fresh scratch may be absent.
The `platform-network-policy` scenario covers a NIC template, a platform
snapshot whose NIC was captured with the complete deny-all policy
`--network-egress deny --host-loopback deny`. It restores the template with
`--restore-network-policy` four times: under the template's own deny-all,
under egress rules that admit one host service, with explicit host loopback, a
forward, and private-network ingress, and with a proxy at the other host
service. Each clone must keep the template's MAC, IPv4, and IPv6 addresses,
reach through its gateway exactly the host-loopback services that its policy
admits, which must receive no other request, and serve the host through the
forward only when its policy has one. Before the guest runs, OpenVMM must
refuse a restore of the template that keeps its policy but passes another or
explicit host loopback, a new address, a proxy that is not the gateway, a
forward whose host port another socket holds, with a fatal error that leads
with the stable code `E_PORT_FORWARD_BIND`, the option on a platform snapshot
captured with plain deny-all egress, which leaves host loopback allowed, and
the option on a cold boot, and no restore may change the template.
The `untiered-network-policy` scenario, one of the public sandbox scenarios
that the guest and sandbox jobs run (see below), covers a NIC template without
a tier: a named snapshot that `nvx snapshot capture --net` captures, of a
blockless VM whose NIC has the complete deny-all policy. It restores the
template four times, with the network options of a sandbox of the Ubuntu
layer over a RAM upper, at the NIC's captured address, as the restore's own
policy, and runs the scenario's checks as the restored workload: through
`nvx snapshot restore`, under the template's own deny-all and with
private-network ingress and allowed egress, and through
`nvx run --restore-snapshot`, under egress rules that admit DNS over IPv4
and one host service, and with explicit host loopback and a forward under
egress rules that admit DNS over IPv6 alone. The template's guest learned no
DNS server and runs no announcer of its listeners, so each restore's
activation applies those of the restore's policy: the guest's resolver must
name exactly the policy's DNS server, and no gateway without one, and the
announcer must run exactly when the policy publishes the guest's listeners.
Each restore must reach through its gateway exactly the host-loopback services
that its policy admits, which must receive no other request, and the host must
reach the guest's server through the forward and through the port that the
policy publishes: on host loopback alone, which no other host address reaches,
or to the host's private networks, through a host address other than loopback.
It must find the server on no host loopback port without a publication, while
the guest holds the server's port, which the host cannot release: it must
check within two seconds of seeing the server listen, and see the six-second
hold end at least two seconds after its check, so that a check that a late
marker could have moved past the hold fails instead of passing. Before it
provisions anything, the CLI must refuse a restore of the template without
`--network-profile`, and one that names the NIC's address with `--net`. No
restore may change the template, or leave its sandbox or an OpenVMM process
behind; a failed run keeps the VM log of each sandbox that it leaves.
The `platform-filesystem` scenario covers a share that a platform restore
attaches to the filesystem slot that the capture left dormant, as a clone's
export does. It captures a platform snapshot without `--mount` and restores it
with a `--mount` of a host directory. A tiered restore starts the clone's
devices behind the post-restore input gate, so the restored guest uses the
share only after its platform repair has acknowledged the restore: it must
mount the share, read the file that the host wrote, and write one that the
host then reads, and the restore may not change the snapshot. Until OpenVMM's
virtio-fs queue workers waited for the gate to release (#904), the clone's
mount succeeded but its first read never returned.
The `platform-aggregate-export` scenario covers an aggregate of host
directories and files that a platform restore attaches to the filesystem slot
that the capture left dormant, as a clone's export does. It captures a
platform snapshot without a filesystem and restores it with the aggregate of
the `filesystem-shares` scenario: a read-write workspace and a read-only tool
cache, each with a denied path, a read-write data directory whose root exposes
only its allowed paths and whose notes alone are writable, and a read-only and
a read-write file. The clone keeps its captured command line, which names no
filesystem, so its guest must mount the aggregate itself, find the five
children in its read-only root, which only root can enter, check each child's
kind, mode, and policy, and bind a directory and a file child, and the host
must then find exactly the writes that the policy admits. Before the guest
runs, OpenVMM must refuse the restores whose aggregates a cold boot refuses,
with overlapping directories, a file inside a directory child, a child of the
wrong kind, a repeated name, a policy path of a file child, one outside every
child, or a relative one, and on a Windows host caller ownership, and no
restore may change the snapshot. `filesystem-snapshot` also requires OpenVMM
to refuse an aggregate for the dormant slot of its untiered snapshot, which
binds only a `--mount`, because only a platform snapshot's dormant slot binds
an aggregate.
The `filesystem-snapshot` scenario's blockless capture of a live share covers
the write-back of shared mappings (#555). A guest process dirties a page of a
file in the share through a shared mapping with `nvx-device-io map` and holds
the mapping through the capture, so the page reaches the host only through the
guest agents' write-back: after the capture, the host file must hold the
guest's write. The host then changes the file in place before each of two
restores, and each restored guest, which unmaps the page and reads the file,
must leave the host's change in place: a capture that kept the page dirty
would make every restore write the guest's capture-time data back.

At the end of a passing run, `test-microvm` prints one `NVX-TIME-ABI-EVIDENCE:`
line and adds it to the GitHub job summary, because CI keeps the guest logs only
for failed jobs: the number of warp probe runs with their worst
`max_abs_offset_ns` and `max_backward_ns`, the count and `elapsed_us` range of
the newest check that each `nvx-time status` query reported (boot after a cold
boot, restore after a restore, and capture after `snapshot-rollback`'s
rolled-back request), the exhaustive check's summary, and the
`restore-downtime` stall counts. Where the guest reports a check's CPU time
(`cpu_us`), the line also gives its range and how many checks exceed the
backend's CPU-time budget for their phase. The budgets come from guest
measurements and exempt the first capture after a rolled-back capture in the
same VM process; CI never makes one, because each VM process sends OpenVMM at
most one snapshot request and a failed capture fails its scenario.
`CHECK_CPU_BUDGET_US` in `scripts/nvx_tools/time_abi.py` holds the budgets, one
per backend and phase. `elapsed_us` is wall time, including waits behind the
workload, and has no budget. CI gates on neither: the performance gate is the
A/B comparison outside CI.

The `nvx-microvm-debug-{kvm,mshv,whp}` jobs run `test-microvm --debug-kernel`
on the CI debug kernel (`build/vmlinux-debug`, built from
`kernel/config-microvm-debug`), whose soft-lockup and hung-task detectors
production kernels leave out. It selects the same-host restore scenarios
`smp`, `smp-snapshot`, `restore-processors`, and `restore-downtime`. The jobs
skip every other test step, because those boot the
production kernel, which the `nvx-microvm-guests-{kvm,mshv,whp}` jobs already
cover: the public managed execution configuration, the Ubuntu and Azure Linux
guest tests, the Ubuntu sandbox layer and live-share smoke tests, and the
caller-owned live-share test. Any
RCU stall, soft lockup, or hung task makes the guest's time ABI watcher power
off with status 194, which fails the run. Every guest those scenarios restore
asks `nvx-time status` before it exits, which waits for the restore's deferred
checks and must report a passing restore line, so no restore leaves its checks
pending. The harness refuses
a kernel whose `vmlinux-debug.config` lacks the detectors, because the guest's
boot check of those detectors passes vacuously. To bound the cost, pull requests
run the debug kernel on MSHV only, rather than on KVM, whose general runners
queue the most (see
[Job graph and runner capacity](#job-graph-and-runner-capacity)), while merge
groups run it on KVM alone and pushes and full runs run it on every
backend. Each job takes about five minutes on its own runner, in parallel with
the other microVM jobs. The jobs gate the required status check, the
development release, and the recording of the performance results. The GitHub-hosted `debug-kernel` job
builds the debug kernel beside the other guest artifact jobs
(`build-guest-artifacts` with `components: debug-kernel`) and caches it under its
own key, so a kernel rebuild delays only the debug jobs, and a failed debug
kernel build fails the required status check and blocks the release. The
debug jobs also wait for `artifacts`, but not for the Ubuntu and Azure Linux
images (see [Guest artifact handoff](#guest-artifact-handoff)).

Every job that uses the `validate-runner` action first ends, on Linux, any
OpenVMM process that its runner's account still runs, with a warning that
names it, and fails if one survives SIGKILL or the processes can't be listed.
A runner runs one job at a time, so such a process is left from an
earlier job. Before a cancellation reached the test harness (see
[Cancellation](#cancellation)), the harness of a cancelled job kept running
and could start a VM after the runner's orphan cleanup had listed the job's
processes; the cleanup then killed the harness, and the VM ran on for 8 days
(#768). It still ends a VM that escapes both the harness's cleanup and its
parent-death signal. The action next removes the account's `nvx-*` and
`openvmm-*` directories in Python's temporary directory, where the test
harness runs its scenarios, with a notice that names each one, and fails if it
can't list them: a harness that something killed outright left them behind,
and on October 28, 2026, the ten Linux runners held 64 of them (#946). It then
reports the Linux runner's kernel, CPU, clocksource, and TSC flags, and
qualifies the runner
for the time ABI with `nvx.py doctor --checks H1 H2 H4 --ci-schedule` (see
[Host qualification](#host-qualification)): the backend, the CPU fingerprint
and generation, and, on its short schedule, the TSC rate's stability and how
fast host UTC runs against reference time. The microVM
and platform jobs run it after downloading OpenVMM and add OpenVMM's CPU
profile check (H2) and preflight (H3), and keep the fingerprint as an artifact
when the profile check fails; the other jobs pass `--no-openvmm`. This takes a
few seconds, and up to a minute more when H4 re-reads chronyd's frequency
estimate. It reports the CPU generation, the built-in CPU profile that
`auto` selects, and the measured TSC rate in the log and the job summary, and
fails the job with a stable code when the runner is not qualified, for example
`E_PROFILE_HOST_UNKNOWN` on an unknown CPU generation, where `auto` would fall
back to a host profile, which CI never uses. The platform jobs also
run the guest warp probe (H6) on CI's schedule, which adds about 25 s, because
their benchmarks boot guests without the microVM scenarios' probes. The doctor
gates only on measured properties, alike on every backend: it records the host
OS's invariant-TSC flags and clocksource as evidence, and the guest warp probe
measures the skew that a host without an invariant TSC causes. Before the time
ABI, never-restored guests on such an MSHV runner VM, an Ice Lake 8370C, hit
cross-vCPU TSC warps when an idle host CPU woke (#211, #265), which is why the
probe schedules include idle gaps. Under the time ABI, its guests' warp probes
measure at most 36 ns, so `validate-runner` only notes a missing
`nonstop_tsc`, and the Linux runner setup script only warns. Runner labels do
not encode the generation; per-PR CI captures and restores on one runner, so
generations never mix.

The warp probe replaced the `restore-tsc-sync` scenario, its test-only
`clearcpuid=tsc_adjust` kernel option, the guest's scan of the kernel log for
TSC warp and instability messages, and the fresh-boot TSC control that
classified those failures (#211, #265). Under the time ABI the guest marks its
TSC unstable, so Linux skips its CPU-online warp check and never logs the
messages that guard looked for; the probe measures the 1 µs bound on every CPU
pair instead, on the reference time that the guest's clocks read.

The `console-exit` scenario delays host console reads for two seconds after
snapshot restore to exercise output backpressure. For each requested processor
count it requires byte-exact delivery of a 64 KiB payload and the final marker,
which the guest writes to the boot console before it exits with status 0 and
to the byte channel before it exits with status 37, and preserves both
statuses. This checks the draining of both consoles' devices and host relays
without adding sleeps to the measured benchmark workloads.
The harness waits for the output reader's EOF notification even after the
process exits, so delayed final output chunks cannot create a false failure.

The `command-line-limit` scenario covers the x86 guest kernel's 2,048-byte
command-line buffer. OpenVMM appends its own tokens after the caller's, ending
with the network bootstrap, so they are the first that the kernel would cut
from a command line that doesn't fit, and OpenVMM refuses an effective command
line longer than 2,047 bytes instead. With a NIC attached, the scenario boots
once with a one-byte padding token to learn the effective command line from
the guest, then pads the caller's tokens until it holds 2,047 bytes. The
guest's `/proc/cmdline` must equal the first one with the longer padding, and
the guest must have installed the IPv6 default route that the last token,
`virtnet_gw6=`, names. OpenVMM must refuse a command line one byte longer
before boot, with an error that names its length and the limit.

The `virtio-features` scenario covers the guest-visible virtio features of
[Table 2.8](design/2.5-device-topology-transport-and-discovery.md). It boots a
guest with every fixed virtio device: the NIC, the dormant host filesystem
slot, both consoles, and both sandbox blocks. Once a driver has bound each of
the six, the guest reports, for each, the base of its MMIO window, its virtio
device ID, and the features that its driver negotiated, which
`/sys/bus/virtio/devices/*/features` lists. Each device must have negotiated
exactly the features of its row, so a feature that a device offers besides its
documented ones fails the scenario whenever Linux's driver takes it, as
`VIRTIO_F_ACCESS_PLATFORM` and the console size of an earlier microVM would,
and so does a documented feature that the guest lacks. A unit test checks that
the scenario's devices are those of Tables 2.7 and 2.8, and OpenVMM's unit
tests check the exact feature mask that each device offers.

The `interrupt-map` scenario covers the interrupt map of
[2.4.2](design/2.4-interrupt-and-io-architecture.md#242-interrupt-routing) and
[Table 2.7](design/2.5-device-topology-transport-and-discovery.md). It boots a
guest with every fixed virtio device: the NIC, the host filesystem with a
share, both consoles, and both sandbox blocks. Once a driver has bound each of
the six, the guest reports, for each, the base of its MMIO window and the
interrupt that its driver requested, as `/sys/kernel/irq` describes it: its
controller and input, its trigger, its handlers, and how many times it fired.
It then drives each device, pinging the gateway, reading the share, writing to
the boot console, attaching to the control console's session broker, reading
the `distro` block and writing the `scratch` block past the page cache, and
reports again. A console's driver waits for each write's completion by polling
the used ring of the console's output, and takes the buffer back as soon as the
device returns it, so a write interrupts only when the device reads the
driver's used event before the driver moves it, a race that the driver can win
at every write (#1400). The guest therefore writes to the boot console until a
write interrupts, and has the control console interrupt with input instead,
which nothing waits for: it sends the broker the bootstrap `GuestAttach`
record, and the device writes the broker's answer, a `Reset` record, into a
buffer of the console's input. Each write to a terminal of the hvc layer also
wakes the thread that polls every open one, which can take the answer from the
used ring between the device's update of the used index and its read of the
used event, so the device rightly skips that interrupt too (#1825). The broker
answers once per device reset, so when an attach does not interrupt, the guest
reports the console's word of the shared interrupt-status page and the answer
that waits on its terminal, rebinds the console's driver, which resets the
console, and attaches again, up to eight times. Each device must interrupt on
the IOAPIC input of its window, 16 through 23, edge-triggered and with no other
handler, its interrupt must have fired, and `/proc/interrupts` must count no
APIC error or spurious PIC interrupt (`ERR`), no level-triggered interrupt that
the IOAPIC misrouted (`MIS`), and no spurious APIC interrupt (`SPU`). The guest
also reports how many of each device's interrupts lately found no work for any
handler (`unhandled` in `/proc/irq/<n>/spurious`), which the scenario does not
check: a console's driver polls for its output's completion, so nearly every
interrupt of a console finds no work, and the NIC's polling can leave one such
interrupt too. A guest with the NIC, the share, and the boot console then
captures a snapshot, whose restore must report the same interrupts and fire
them again. A unit test
checks that the scenario's interrupts are those of Table 2.7, and OpenVMM's
unit tests check the MP table's routing and each slot's input.

Shared guest artifacts are built with Docker on a GitHub-hosted Ubuntu runner.
The kernel, Alpine initramfs, Ubuntu initramfs, and Ubuntu EROFS layer use
separate cache keys. The EROFS layer's entry also holds the sandbox scratch
template, which the layer's Docker target formats in the pinned Debian image
with [`build-scratch-template`](usage.md#build-scratch-template). Every guest
image key includes the shared binary-build
modules, the Dockerfile, and `.dockerignore`; the Rust builder image itself is
pinned by digest. Every guest image key also ends with the path-aware digest
of the Rust guest binaries' inputs that the guest package manifests record,
which `nvx.py guest-binary-source-identity` prints, because the images carry
only those binaries of `nvx` and `hashFiles` hashes contents only. The
inputs are the files that the guest binaries' build reads:
`rust-toolchain.toml`; the crate's manifest, lockfile, and Cargo
configuration; every file under `nvx/src/` but the host side, which is the
`host` and `testing` modules and the `nvx` and `nvx-fake-openvmm` binaries,
and the test modules, which are the `tests.rs` files and the `tests`
directories; and the two Python modules that
define the build. `GuestRustBuildConstants` in
[`build_constants.py`](../scripts/nvx_tools/build_constants.py) selects them,
and every guest build fails when Cargo's dep-info for the ten executables
lists another file, such as a host module that guest code starts to compile.
A change to the host side or a test of `nvx` therefore rebuilds no guest
image, and a change to any file that a guest binary compiles rebuilds them
all. Ubuntu keys also include the Canonical archive pin, supplemental
package lock, common guest sources, shared download and guest descriptor
modules, and converter implementation. Each component is handed to the jobs
that read it as a workflow artifact of its own, under its build filenames (see
[Guest artifact handoff](#guest-artifact-handoff)). Each
backend also boots the Ubuntu initramfs and runs
`/sbin/nvx-sandbox-smoke` from the Ubuntu EROFS layer as UID/GID 65534 over a
fresh ext4 scratch copy, as the one workload of an `nvx sandbox run`, which
nvx-init executes. The probe verifies the
[sandbox security profile](run.md#experimental-single-workload-sandbox) of
such an execution: the fixed identity, empty capability sets and
`no_new_privs`, the host name, the device view and read-only sysfs, and the
overlay root over read-only image layers with its upper directory on scratch.
The live-share runs below repeat the profile checks. Each
backend also runs the public `managed-exec-config`, `sandbox-lifecycle`,
`sandbox-proxy-only`, `sandbox-ram-upper`, and `sandbox-gpt-layer` scenarios
of `test-microvm`, which drive `nvx sandbox run`, `provision`, `start`,
`exec`, `stop`, and `deprovision` as subprocesses (see
[Run](run.md#managed-lifecycle)): request-scoped working directories and
environments, timeouts, nonzero exits, stdout and stderr, output that `exec`
streams whole past the 1 MiB that version 1 of NVXC forwarded, outcome
reports, warm-guest state across requests and restarts, identity
refusal, fail-closed lifecycle transitions, a crashed OpenVMM's stale runtime
state, teardown that leaves no OpenVMM process, control endpoint,
capability, or runtime record while the layer and scratch artifacts survive,
a proxy-only network, whose guest reaches a test proxy on host loopback at
its gateway and no other destination, sandboxes whose overlay upper is a
tmpfs in guest memory, with no scratch image, and sandboxes whose root is a
GPT disk, over either upper, so that the three backends run the CLI's twelve
cold cells (see the [case matrix](acceptance-case-matrix.md#cold-boots)). The
public `vm-lifecycle` scenario then creates, spawns, connects to, attaches to
again, and stops a VM through the public API of `nvx`, and the public
`agent-workload` scenario runs a workload in one through its `agent` client and
stops it. The public
`snapshot-core` and `snapshot-tiers` scenarios capture a named snapshot with
`nvx snapshot capture`, with nvx-init as the guest, and restore it with
`snapshot restore` and `run --restore-snapshot` (see
[Run](run.md#named-snapshots)): restores of each image format over each upper,
repeated restores with fresh entropy and machine IDs, clocks that follow the
host's across the downtime, concurrent restores that take turns at the
snapshot's lock, failed restores, and snapshots that no restore changes. The
public `untiered-network-policy` scenario restores a named snapshot with a NIC,
which `snapshot capture --net` captures, under four network policies, as
described above.
Their bounded evidence is part of the backend's failure logs. The same
entrypoint then verifies a live virtio-fs
share inside the container: a read-write `/workspace` share with a denied
subdirectory must round-trip guest writes to the host, and a read-only
`/opt/hostedtoolcache` share must reject writes and symbolic links. In the
read-write share, the guest also exercises the symbolic-link primitives that
package managers use: it creates an npm-style relative `.bin` link to an
executable and runs it through the link, renames, replaces, and removes links,
and creates absolute, dangling, outside-the-share, and denied-path links. The
host then checks that every target is preserved exactly (on Windows, by
decoding each WSL-style reparse point, which Windows does not follow) and that
no link read or modified host data outside the share or in the denied path. A
managed sandbox then repeats
the read-write check through `provision`, `start`, `exec`, and `stop`, and must
report a successful outcome with a cleanly unmounted scratch filesystem, which
shows that `stop` unmounted the share and overlay first. Each backend then
attaches a read-write `/workspace` share, a read-only `/opt/hostedtoolcache`
share, a read-only `/config/settings.json` file, and a read-write
`/results/output.txt` file to one sandbox at the same time, as the children
of one aggregate virtio-fs device; each directory has its own denied
subdirectory, and each file lies beside a file that no share exposes. The
smoke script runs the read-write and read-only
checks on the two shares and verifies that a link in the read-write share
cannot write into the read-only share. It requires each file to be a
`virtiofs` bind mount with its mode, alone in its guest directory, the
read-only file to refuse writes with `EROFS`, and the workload to rewrite the
read-write file but neither remove nor rename either one. The host requires
the guest's writes in the workspace and the read-write file, an unchanged tool
cache, read-only file, and denied files, and unchanged files beside the shared
files, both for a
run and for a managed sandbox whose format-6 configuration must
persist every share and its kind and whose `stop` must leave a cleanly
unmounted scratch
filesystem. Each backend then attaches a read-write `/workspace` share whose
[access policy](run.md#access-policy) denies `nvx-denied`, allows
`nvx-denied/nvx-allowed`, and makes only `nvx-writable` writable, with every
host directory and file writable by every identity so that only OpenVMM can
refuse a write. The smoke script's `policy` mode requires the workload's
writes to succeed only in `nvx-writable` and to fail with `EROFS` everywhere
else, a hard link of a read-only file into `nvx-writable` to fail, and
`nvx-denied` to list only `nvx-allowed`, whose file stays readable while
`nvx-denied/secret` stays hidden. The host requires the guest's writes in
`nvx-writable` and no other change to the share, both for a run and for a
managed sandbox whose format-5 configuration must persist the denied,
allowed, and writable paths and whose `stop` must leave a cleanly unmounted
scratch filesystem. The default `filesystem-policy` scenario of `test-microvm`
covers the same policy as guest root, whose permission checks mode bits never
stop: every mutation outside the writable paths, through a second mount of
the tag as well, fails with `EROFS`, a hard link fails with `EXDEV`, a denied
path nested inside an allowed path stays hidden, invalid policies are rejected
before boot, and a snapshot restore requires the same policy and keeps a
writable handle open across the capture. On Linux, a
world-writable share then runs with `--mount-owner caller`. The runners grant
OpenVMM neither `CAP_SETUID` nor `CAP_SETGID`, so it can neither assume the
65534 workload identity nor drop the backend group through which it opens
`/dev/kvm` or `/dev/mshv`. The guest agent of a run, and of a managed
sandbox whose configuration must persist the mode, therefore fails to map the
share with `EPERM` before any workload runs, which fails the run and the
start, and the host requires the share to be unchanged. The `filesystem-owner`
scenario of `test-microvm` likewise requires guest root and a foreign guest
identity to fail with `EPERM` on the runners, and a root-owned export to be
rejected before boot; on Windows, `--mount-owner caller` must be rejected
before boot.
OpenVMM's unit tests, which its own CI runs (see [OpenVMM CI](#openvmm-ci)),
check the host identity that each request runs as,
including guest root squashed to an export owner other than OpenVMM. Where
OpenVMM can drop its supplementary groups, the scenario instead requires
files that guest root creates to belong to the share owner rather than to
root, and squashed root to fail to chown a file, give it another of OpenVMM's
groups, or create a device node. When the test process also passes
`CAP_SETUID` and `CAP_SETGID` to OpenVMM, as on a privileged developer host,
the scenario requires the foreign identity to own the files it creates.
Linux/KVM runs the
broader Ubuntu SMP, managed lifecycle, network snapshot, and workload-identity
set.

OpenVMM release executables and provenance are built once by the independently
addressable `build-openvmm-linux-gnu`, `build-openvmm-linux-musl`, and
`build-openvmm-windows-msvc` producer jobs. KVM workloads and MSHV microVM tests
consume the GNU artifact, MSHV platform workloads consume the musl artifact,
and WHP workloads consume the Windows MSVC artifact. Each workload can start
after its compatible OpenVMM producer and the shared guest-artifact job finish,
without waiting for unrelated OpenVMM targets.

All three producers call the same Python build workflow, passing the validated
runner backend explicitly through `build-openvmm --backend`. The backend is
carried in `OpenVmmBuildConfig`; the build workflow maps KVM, MSHV, or WHP to
GNU, musl, or MSVC without probing runtime devices. CI therefore retains its
musl build for MSHV without maintaining a separate shell build path.

The kernel, debug kernel, and initramfs cache keys include
[`docker/Dockerfile`](../docker/Dockerfile), which pins the build image and its
toolchain and in which every guest artifact builds,
[`.dockerignore`](../.dockerignore), which Docker applies to the build context
before `COPY`, and
[`build_config.py`](../scripts/nvx_tools/build_config.py) and
[`build_constants.py`](../scripts/nvx_tools/build_constants.py), so a toolchain,
shared build configuration, or constant change invalidates cached guest
artifacts and their provenance. The Ubuntu distro layer shares the Ubuntu input
hash.

The producer handoff uses one-day workflow artifacts rather than caches. Each
consumer downloads both the normalized executable and its build provenance,
then restores executable permissions on Linux.

The microVM test jobs run their sandboxes and microVMs with
[`nvx`](../nvx/README.md#the-nvx-cli), and compile their egress
policies with it, so they take `nvx` the same way, and every release
package ships it. One GitHub-hosted job per operating system builds it with
`--release --locked --features cli` and puts it at `nvx/target/release/`,
where the microVM tests look for it: `build-nvx-linux-musl` builds a static
`x86_64-unknown-linux-musl` executable, which runs on every self-hosted Linux
runner, and `build-nvx-windows-msvc` an `x86_64-pc-windows-msvc` executable
with a static C runtime, which needs no Visual C++ redistributable. Each job
records the build's provenance with
[`record-nvx-provenance`](usage.md#record-nvx-provenance) and uploads
the executable and the provenance as the one-day
`nvx-linux-musl-executable` and `nvx-linux-musl-provenance` artifacts, or
the `nvx-windows-msvc-*` pair. The workflows that take them name the pair by
its base name, `nvx-linux-musl` or `nvx-windows-msvc`, as they name the
OpenVMM artifacts. The NVX CLI job of each operating system downloads both, the
executable where the build put it and the provenance into `build/`, and runs
the CLI tests with that executable, with `NVX` naming it for the tests that
run it directly. Each microVM test job of that operating system downloads
the executable into `nvx/target/release/` and restores its executable
permission on Linux, where the scenarios and the sandbox steps run it. The
platform jobs don't take it, but the package job of each platform downloads
both through the
[`package-release`](../.github/actions/package-release/action.yml) action,
the provenance into `build/`, so that each package ships the `nvx` of its
operating system. The `managed-lifecycle` and `vm-lifecycle` scenarios also
build and run the ignored `nvx` tests
`src/host/session/tests/managed_lifecycle.rs`, a unit test of the library with
the `cli` feature, and `tests/vm_lifecycle.rs`, a test that needs the `agent`
feature, with Cargo on the runner, and the `agent-workload` scenario builds and
runs the example `examples/agent-workload.rs`, which needs that feature too.

Once the required artifacts are
ready, benchmarks run in parallel with the NVX test layer, each on the
benchmark runner of its backend and CPU vendor. All six use virtual-machine
performance series and the constrained eight-CPU affinity policy. Development
releases and the recording of performance results still require every
applicable test and benchmark lane to pass.
The microVM correctness jobs gate every use of benchmark results, so the
benchmark action runs no correctness scenario of its own (#286). `Required
status check` requires each `nvx-microvm-tests-*` and `nvx-microvm-guests-*`
job that the change schedules to succeed, and an `nvx-microvm-tests-*` job
succeeds only when each of its shards does. `Publish development release` and
`Record performance results` run only on `dev` pushes in which every microVM
test job succeeded or was skipped. The pull-request and merge-group
`Performance regression gate` reads only the platform jobs' results and
publishes nothing. The
counting LAPIC that the benchmarks depend on is covered by the `smp` scenario
of those jobs.
`smp-lapic` repeats `smp` with the counting-LAPIC facts asserted, for explicit
local use only; no CI job runs it. [Benchmarks](benchmarks.md#ci-collection)
lists the jobs that consume, gate, publish, or persist the results. The workflow uses the read-only OpenVMM deploy key stored in the
`OPENVMM_DEPLOY_KEY` Actions secret to fetch the OpenVMM submodule at its pinned
commit. Shared guest binaries and development release packages move through
short-lived workflow artifacts alongside the OpenVMM handoff and benchmark
results. Caches only accelerate reproducible build inputs and outputs; consumers
do not depend on them as a handoff.
Pull requests and merge groups gate regressions against recent matching-platform
history, and successful pushes to `dev` record their p50 values, which a full
run of `dev` then appends under `data/` (see
[Development releases and performance history](#development-releases-and-performance-history)).
A pull request or merge group that changes no input of the platform or package
jobs skips those jobs and the gate (see
[Change classification](#change-classification)). Metadata-only
performance jobs use GitHub-hosted Ubuntu runners. Provisioning instructions
are in the [runner bootstrap guide](../scripts/setup/README.md).

Persistent runners accept pushes, merge groups, scheduled and manually
dispatched full runs, and same-repository pull requests only. Fork pull
requests run the GitHub-hosted validation jobs but do not execute code on the
Azure runner fleet. A maintainer must stage an external contribution on a
trusted repository branch before running the backend matrices. A merge group,
though, runs in the repository whatever repository its pull requests come
from, so queueing a fork's pull request runs its code on the fleet, as the
`dev` push that merged it would (see [Merge queue](#merge-queue)).

## Job graph and runner capacity

A push, a pull request that is ready for review, a merge group, or a
scheduled or manually dispatched full run starts these jobs at once: `quality`,
`nvx`, `build-nvx-linux-musl`, and `build-nvx-windows-msvc` on
GitHub-hosted runners, and `openvmm-changes`, which classifies a push, pull
request, or merge group and selects every suite for a full run (see
[Change classification](#change-classification)). A merge group also starts
`cancel-superseded-merge-groups` on a GitHub-hosted runner, which nothing waits
for (see [Superseded merge groups](#superseded-merge-groups)). Each NVX CLI
job, `nvx-cli-linux` or each of the two shards of `nvx-cli-windows` (see
[Windows CLI test shards](#windows-cli-test-shards)), starts on a GitHub-hosted
runner when the `nvx` build of its operating system ends. When
`openvmm-changes` finishes, the jobs that it selects start: `artifacts`,
`distro-artifacts`, and `debug-kernel` restore or build the guest artifacts on
GitHub-hosted runners (see
[Guest artifact handoff](#guest-artifact-handoff)), the three OpenVMM binary
producers restore or build OpenVMM on a KVM, an MSHV, and a WHP runner, and
`openvmm-ci` checks OpenVMM's own CI of the pinned revision on a GitHub-hosted
runner (see [OpenVMM CI](#openvmm-ci)). Each microVM test job waits for
`artifacts`, its OpenVMM producer, and the `nvx` build of its operating
system, and each platform job for `artifacts` and its OpenVMM producer alone.
Beside each platform job, a package job on a GitHub-hosted runner of the
platform's operating system, `package-kvm`, `package-mshv`, or `package-whp`,
packages the platform's release once `artifacts`, `distro-artifacts`, the
platform's OpenVMM producer, and the `nvx` build of its operating system
end (see [Release packages](#release-packages)). The microVM guest and sandbox
jobs also wait for `distro-artifacts`, and the debug-kernel jobs for
`debug-kernel`. `Performance regression gate`,
`Publish development release`, `Record performance results`, and `Required
status check` wait for the jobs whose results they check, and in a full run of
`dev`, `Package nvx crate` waits for `Required status check` and
`Publish nvx crate` for `Package nvx crate` (see
[crates.io releases](#cratesio-releases)), while `Persist performance
baselines` waits for no job (see
[Development releases and performance history](#development-releases-and-performance-history)).
Required handoffs
between these jobs use same-run workflow artifacts; caches only skip
rebuilding their inputs.

For a same-repository pull request, `guest-artifact-reuse` also waits for
`artifacts` and `distro-artifacts`, and rehearses the
[guest artifact reuse](#guest-artifact-reuse) of the push that merges it;
only `Required status check` waits for it.

The NVX CLI tests do not depend on the backend, so they run once per operating
system in `nvx-cli-linux` and `nvx-cli-windows` rather than in every
hypervisor job. Each checks out OpenVMM, whose pinned CPU profiles a test
reads, uses Python 3.12, the release that the self-hosted runners provide, and
installs the pinned Rust release with the minimal profile, with which the
comparisons below, and on Windows the curl shim test, build. The tests that
run Windows PowerShell, or PowerShell 7 where it is installed, give a launch
120 s by default, `POWERSHELL_TIMEOUT` in `scripts/powershell_testing.py`: a
launch takes a few seconds at most, but a GitHub-hosted runner has held one up
for more than 30 s (#1030). Only the storage events test, whose save step
queries the host's event logs for up to 120 s each, gives its launches 300 s.
A launch that outlasts its limit fails its test with what PowerShell printed
until the test killed it, which the test also writes to stderr at once:
unittest reports failures only once the run ends, which a job that reaches its
own time limit never does. Each job tests the `nvx` executable that the
microVM tests of its operating system run, which the `nvx` build job of that
operating system hands it, as described above.
Each also runs the ignored `nvx` test `tests/openvmm_vectors.rs`, which
compares the submodule's control-session protocol vectors, and the lines of its
platform allowlist of kernel command-line tokens, with the copies that the
tests of the crate's NVXS session and of `nvx::host::config` read in the `nvx`
job, which cannot check out
OpenVMM, the versions of OpenVMM's snapshot format, time ABI, and restore
packet with those that the sources of `nvx` define, and the bound of
the restore packet's guest-restore record with that of `nvx::guest_restore`;
see [OpenVMM's vectors](../nvx/tests/vectors/README.md#openvmms-vectors).
The ignored test `tests/openvmm_cpu_profiles.rs` likewise compares the
submodule's built-in CPU profiles with the copy of their identities from which
`nvx run` guides a failed cold boot on a CPU that none serves.
Fork pull requests lack the OpenVMM deploy key, so the CLI jobs run, like the
hypervisor jobs, only for pushes, merge groups, full runs, and same-repository
pull requests, and so do the `nvx` builds, which only those jobs use.
`Required status check`, the development release, and the recording of the
performance results require both `nvx` builds and both CLI jobs.

No hypervisor job waits for the CLI tests (#982): the microVM jobs of each
operating system wait for its `nvx` build, and the platform jobs, as the
next paragraph describes, for neither. In the successful first-attempt runs
from October 23 to 28, 2026, when they still waited for the whole CLI job,
`nvx-cli-windows` took a median 5.8 minutes, of which the CLI tests took 4.0,
while its `nvx` was built 1.4 minutes in, and `nvx-cli-linux` took 2.9
minutes, its CLI tests 2.0. In the 67 runs that skipped both OpenVMM suites
and ran the benchmarks, `Platform / Windows / WHP / Virtual machine` waited for
the Windows CLI job in all but one and finished last in all but one, and
starting it once `nvx` was built would have ended those runs about 4 minutes
earlier. A broken CLI no longer keeps the hypervisor jobs of a run off their
runners, but only 4 of the 304 runs of that window failed a CLI job.

Before the package jobs, the platform jobs read the Ubuntu and Azure Linux
images and `nvx` only to package the release after they measured. The package
jobs now package it beside them on GitHub-hosted runners, and the platform jobs
wait only for the kernel and the Alpine initramfs, which they boot, and their
OpenVMM producer (#982). In the 89 successful first-attempt runs of the same
window that restored the OpenVMM VMM tests from their cache,
`Platform / Windows / WHP / Virtual machine`
waited in 34 for `distro-artifacts`, whose cold builds of the Ubuntu and Azure
Linux images ended 5.5 to 7.4 minutes into the run, and it finished last in
61. Packaging and the images' downloads also took 1.7 of the median 5.4
minutes of the KVM platform job, 2.0 of the MSHV one's 5.8, and 0.5 of the WHP
one's 8.9, on the benchmark runners, for which the platform jobs of
overlapping runs queue.

The KVM, MSHV, and WHP pools have eight runners each. The pools mix Intel and
AMD virtual machines: four runners of each pool are AMD VMs, three with an
EPYC 9V74 (Genoa) and one with an EPYC 7763 (Milan). Every runner also carries
the label of its CPU's vendor, `amd` or `intel`, which the
[runner setup scripts](../scripts/setup/README.md#github-actions-runners) add.
In each pool, two runners, an Intel VM and a Genoa VM, carry `benchmark`, and
each runs only the platform job of its vendor's series; the other six carry
`general` and run all non-benchmark backend jobs. A microVM job therefore boots
the Genoa or Milan [CPU profile](usage.md#cpu-profiles) when it lands on an AMD
runner and an Intel one otherwise, while each performance series is measured
by one VM of its vendor (see [Benchmarks](benchmarks.md)). Each platform job
also requires its series' vendor, `intel` or `amd`, since `runs-on` cannot
exclude a label, so that neither vendor's benchmark runner measures the other's
series (see [CI collection](benchmarks.md#ci-collection)). No other job
requires a vendor, so a run tests a vendor's CPUs only where its jobs land: of
40 CI runs started on November 27, 2026, between 04:06 and 15:34 UTC, when each
pool had four AMD and three Intel general runners, the microVM jobs of KVM,
MSHV, and WHP ran on an AMD runner in 40, 39, and 39 of them, and on an Intel
runner in 35, 39, and 37. Platform jobs from overlapping workflow runs still
measure one after another on their series' single benchmark runner, but they
never wait behind an unrelated build or test.

The role split follows an October 15-20, 2026 scheduling audit, when each pool
had five runners. Before the split, the benchmark runners spent about one third
of their assignments on non-platform work; `azure-intel-whp-5`, for example, ran
102 platform jobs and 62 build or test jobs. Platform jobs queued for p50 6.3,
p90 22.2, and at most 34.1 minutes on WHP, for p90 15.7 and at most 21.1
minutes on KVM, and for p90 11.2 and at most 18.7 minutes on MSHV. The WHP
platform job finished last in about a third of `dev` pushes and nearly half of
full pull-request runs. Replaying the observed arrivals and durations with
dedicated benchmark runners reduced WHP platform wait to about p90 3.6 and at
most 8.4 minutes.

The WHP jobs were the longest: until CI stopped running OpenVMM's tests (see
[OpenVMM CI](#openvmm-ci)), the Windows build of OpenVMM's VMM tests and its
unit tests compiled OpenVMM on Windows for about 15 and 13 minutes, so
overlapping runs queued on WHP first. Dedicating the benchmark runner takes it
out of its pool's general capacity. In the replay, which left four general WHP
runners,
the WHP non-benchmark p90 wait rose from about three to five minutes, while the
KVM and MSHV non-benchmark waits stayed near zero. The WHP pool has since grown
to six general runners, beside its two benchmark runners, more than the five
that served these jobs before the split. A change that adds a job or a shard
needs general runners to run it in parallel; otherwise it only queues.

The WHP microVM tests bounded every run that skipped both OpenVMM suites, so
each backend runs them in two jobs, and the first of them in shards (see
[MicroVM test shards](#microvm-test-shards)). In reference run
[39585909588](https://github.com/microsoft/nvx/actions/runs/39585909588), the
single WHP job took 15.1 minutes: 0.8 minutes of setup, 10.1 minutes of
default suite, and 4.2 minutes of guest smoke and sandbox steps, which KVM ran
in 3.2 of its 11.4 minutes. Each `nvx-microvm-guests-*` job runs those steps
beside the default suite after a setup of its own, so it holds one more
general runner per backend for about three to five minutes. The default suite
waits only for `artifacts`, so a cold build of the Ubuntu or Azure Linux
images, about 4 minutes, delays only the guest and sandbox job, which takes
about as long as a shard of the default suite. A push, full run, or
merge group then fills four of KVM's six general runners with the two
shards, the guest and sandbox job, and the debug-kernel job, and a pull
request, which runs the debug kernel on MSHV, needs three of them. Four of
MSHV's six hold the two shards, the guest and sandbox job, and, for a pull
request, push, or full run, the debug-kernel job. On WHP, a run needs at most
four of the six general runners at once, for the microVM jobs. When a pool
has fewer free general runners than a backend's microVM jobs, the jobs that
start last wait for the first to end, so the backend's microVM tests take up
to about twice as long as one of its jobs, still less than the unsharded
suite.

KVM's general runners queue the most (#982). Of the 286 runs that used them
from October 23 to 28, 2026, leaving out an outage on October 28, 195 waited
2 minutes or more for one, and each run's longest wait for one had a median
of 3.4 and a p90 of 11.1 minutes, against 110 runs and 0.4 and 4.6 minutes on
MSHV's four general runners and 34 runs and 0.1 and 2.8 on the nine that WHP
then had. The waits fell mostly on the jobs that start once OpenVMM and
`nvx` are ready: the two shards, the guest and sandbox job, and the
debug-kernel job each waited 2 minutes or more in 86 to 125 of about 275 runs,
with a p90 of 6.0 to 8.8 minutes, while the OpenVMM and VMM-test builds and the
VMM-test leg, which start first, did in 41 to 59 runs, with a p90 of 3.3 to
4.5. Replaying the observed jobs of those runs through first-in, first-out
pools of those sizes reproduces the KVM waits, 196 runs, a median of 3.1, and
a p90 of 8.4 minutes; with six general WHP runners, it makes 101
runs wait 2 minutes or more on WHP, at a p90 of 9.1 minutes. The earlier
`nvx` handoff and the package jobs alone leave KVM's waits at 192 runs,
2.9, and 7.6 minutes, and MSHV's and WHP's at 97 and 108 runs, and moving the
pull requests' debug-kernel jobs, 181 in the window, from KVM to MSHV lowers
KVM's waits to 135 runs, a median of 1.5, and a p90 of 6.6 minutes, while
MSHV's go to 149 runs, at a p90 of 5.3 minutes instead of 4.0. On WHP, where
the jobs take a median 4.2 minutes, against 3.3 on MSHV and 3.0 on KVM, they
would have raised that pool's waits to 131 runs, at a p90 of 10.5 minutes
instead of 8.8, and the median of the runs that build the VMM tests and run
the unit tests to 24.4 minutes, against 23.7 with the jobs on MSHV. A fifth
general KVM runner would then lower KVM's waits to 79 runs and a p90 of 3.9
minutes, so it is the next step if KVM queueing still bounds the runs; the
KVM pool has since grown to six general runners. Since
CI stopped running OpenVMM's tests (see [OpenVMM CI](#openvmm-ci)), the Linux
VMM-test build and the KVM and MSHV VMM-test legs no longer take those pools'
general runners either.

With the `nvx` handoff, the package jobs, and the pull requests' debug
kernel on MSHV, the replay, with six general WHP runners,
estimates that the runs of that window that skipped both OpenVMM suites and
ran the benchmarks would have taken a median of 12.3 minutes, or 11.0 without
queueing, against the 17.4 and 15.5 that they took, and those that ran no
benchmark 9.1, against 12.9. The WHP platform job, which takes about 8.4
minutes on its benchmark runner once OpenVMM is built, still ends last
in nearly all of the former. The runs that restored the VMM tests from the
cache would have taken a median of 14.2 minutes without queueing, against
16.5, and 13.8 when they ran no OpenVMM unit tests, ending with the KVM
VMM-test leg, the WHP platform job, or, after a cold build of the Ubuntu and
Azure Linux images, a guest and sandbox job. Those that ran the unit tests
would have ended with their Linux leg, which took a median 17.0 minutes on
`ubuntu-latest`, at a median of 18.1 minutes. Since CI stopped running
OpenVMM's tests, every run is of the first two kinds.

## MicroVM test shards

`nvx.py test-microvm --shard INDEX/COUNT` runs one of COUNT shards of the
default Alpine suite on the default kernel, which holds the scenarios that
`test-microvm` runs without `--scenario` but the public sandbox scenarios,
which the guest and sandbox jobs run beside the Ubuntu artifacts that they
read. The partition is
[`microvm_shards.json`](../scripts/nvx_tools/microvm_shards.json): for each
backend, the median duration of every default scenario, the scenarios of each
shard, and how long each shard takes. The backends differ too much for one
partition to balance them all: `console-snapshot` takes 49.1 seconds on KVM
but 1.0 on MSHV and 3.9 on WHP, and `console-exit` 25.2 seconds on KVM but 87.5
on WHP, so each backend has a partition of its own.
[`plan-microvm-shards`](usage.md#plan-microvm-shards) plans them from the
[scenario duration reports](usage.md#scenario-duration-report) of CI runs, so
that the shards of a backend take about as long as each other, whatever number
of scenarios each runs.

CI runs each shard in a job of its own. The default-suite job of each backend,
`nvx-microvm-tests-<backend>`, is a matrix of its shards, which passes each leg
its `matrix.shard` and the matrix's `strategy.job-total` as `--shard
INDEX/COUNT`, on the backend's `general` runners. A leg fails when the
partition gives its backend another number of shards than the matrix runs,
and a test checks that each backend's matrix runs exactly the shards of its
partition, so that the legs run every default scenario exactly once on each
backend, with every processor count. A shard that fails does not cancel the
others (`fail-fast: false`), so each keeps its failure logs and its duration
report, under names of its own, and *Re-run failed jobs* reruns only the
shards that failed. For a `dev` run, use that partial rerun only under the
[procedure below](#run-concurrency). GitHub expands the matrix only once the
job's condition holds, so a backend's shards run together or not at all. The
job's result, which `Required status check`, `Publish development release`, and
`Record performance results` read, succeeds only when every shard succeeds.
The guest and sandbox jobs and the debug-kernel jobs are not sharded: the
debug-kernel jobs take three to five minutes, about as long as a shard, and
still run on MSHV only for pull requests, on KVM only for merge groups, and on
every backend for pushes and full runs.

The first plan took the medians of the reports of 13 runs from October 21 and
22, 2026. It started each backend from the two shards that
[#696](https://github.com/microsoft/nvx/issues/696) proposed, the restore,
snapshot, and time ABI scenarios and the network, filesystem, and lifecycle
scenarios, which took 248 and 210 seconds on KVM, 203 and 213 on MSHV, and 287
and 309 on WHP, and on each backend the planner swapped one scenario of the
first shard for one of the second. Planned again from the reports of the 18
runs that the file lists, which add two later `dev` pushes, another pull
request's run, and two runs of [#763](https://github.com/microsoft/nvx/pull/763),
which added the shards, every scenario stayed in its shard:

| Backend | Default suite | Shard 1 | Shard 2 | Swapped from the proposed shards |
| --- | ---: | ---: | ---: | --- |
| KVM | 457.7 s | 228.8 s | 228.9 s | `smp` for `filesystem-comma-paths` |
| MSHV | 416.0 s | 208.0 s | 208.0 s | `time-abi-conformance` for `directional-network-policy` |
| WHP | 601.5 s | 300.4 s | 301.1 s | `snapshot-core` for `host-loopback-policy` |

Each backend runs two shards. A default-suite job spends about 0.7 minutes
outside the suite, setting up and uploading, so in the runs of
[#763](https://github.com/microsoft/nvx/pull/763) a shard job took 4.4 to 4.5
minutes on KVM, 4.2 to 4.9 on MSHV, and 5.7 to 6.4 on WHP, where the single
default-suite job had taken 8.1 to 8.6, 7.6 to 7.7, and 10.4 to 11.1. That is
about as long as the guest and sandbox jobs beside them, which took 3.7 to
4.1, 2.9 to 4.1, and 5.2 to 6.4 minutes in the runs since
[#695](https://github.com/microsoft/nvx/issues/695) split them off. A third
shard would take about 3.2, 3.0, and 4.0 minutes. On WHP it would end before
the guest and sandbox job, so it would not shorten the backend's tests. KVM and
MSHV each have six general runners, so three shards, the guest and sandbox
job, and the debug-kernel job, five jobs, fit in one run at once. With the four
general runners that those pools had before, the two shards and those two jobs
filled them, and a third shard would mostly have waited for a runner. Now
it waits only when other runs hold the pool's general runners, so it is worth
adding where the shards, rather than the guest and sandbox job, end last.

A sharded run fails before it runs a scenario unless the file puts every
default scenario in exactly one shard of every backend, with its duration,
and splits the backend's suite into the run's COUNT shards. Tests in
`scripts/test_microvm_shards.py` check the same, and that the file is what the
planner makes of its own durations, so a change that adds, removes, or
renames a default scenario fails them until it plans the shards again:

1. Download the scenario duration reports of recent CI runs that ran the
   default suite, such as the last ten `dev` pushes, for each run:

   ```bash
   gh run download RUN_ID --repo microsoft/nvx \
       --pattern 'nvx-microvm-durations-*' --dir build/durations/RUN_ID
   ```

2. Plan the shards from them:

   ```bash
   python3 scripts/nvx.py plan-microvm-shards --report build/durations
   ```

   A scenario that no report measures keeps its duration in the file. A new
   scenario has none, so give it an estimate, such as
   `--seconds command-line-limit=2`, which the report of a local
   `test-microvm --scenario command-line-limit` run gives. A regeneration from
   CI's reports replaces the estimate once CI has run the scenario.

3. Commit the file with the change. The planner prints each backend's shards
   and the scenarios that changed shard. A scenario stays in its shard unless
   moving it, or swapping it for a scenario of another shard, shortens the
   longest shard by a second or more, so new medians that only move within
   the run-to-run noise leave the shards as they are. To change a backend's
   number of shards, pass `--shards BACKEND=COUNT` and change the matrix of its
   default-suite job in `ci.yml` to list the shards from 1 to COUNT.

## Windows CLI test shards

`nvx-cli-windows` is a matrix of two shards, `NVX CLI / Windows / Shard 1 of
2` and `Shard 2 of 2`, which pass their `matrix.shard` to
[validate-nvx](../.github/actions/validate-nvx/action.yml) as `windows-shard`.
Its Windows step runs the unit tests of the Linux step, in the same order, in
two halves: shard 1 runs the modules up to `test_test_layout.py`, and shard 2
the others, then the adversarial tests and the help checks, and the job's
comparisons of OpenVMM's data. Both shards install the requirements and
compile `scripts/`, and without `windows-shard`, as in `local_gates.py`, the
step runs both halves. A shard that fails does not cancel the other
(`fail-fast: false`), and the job's result, which `Required status check`,
`Publish development release`, and `Record performance results` read,
succeeds only when both shards do. Tests check that the halves hold the
modules of the Linux step, each once and in its order, and that each shard
runs only its own.

The single job had outgrown its 15-minute limit
([#2582](https://github.com/microsoft/nvx/issues/2582)). The unit tests start
thousands of processes, mostly `git`, which a Windows runner starts several
times more slowly than a Linux one: in the 52 runs from December 2, 14:16, to
December 3, 19:46 UTC, 2026, they took a median 683 seconds on Windows, while
the whole step took 3.4 minutes on Linux. Runners also differ by region: those
of `eastus` and `westus` took a median 802 and 806 seconds, and those of
`centralus` 599. The job's setup and other steps left the unit tests about 820
seconds, so from December 1, 18:19 UTC, when
[#2487](https://github.com/microsoft/nvx/pull/2487) added
`test_reproduction_check.py`, to December 3, the latest attempt of 7 of 139
runs reached the limit and failed `Required status check`, 5 of them among the
52 merge groups, whose pull requests left the queue, against 1 of 818 runs
from November 23. No test had slowed: the tests added since December 1 took
about 75 seconds, 64 of them those of #2487, and 55 those of
`test_reproduction_check.py`, which start 1,044 `git` and 27 Python processes.
In the same 52 runs, the first half took a median 357 seconds and at most 444,
and the second 341 and at most 406, so a shard ends well within the limit even
on the slowest runners.

Add a new test module at the end of the Linux list and of the second half on
Windows. Move the cut between the halves when their durations drift apart,
which the logs of recent runs show: GitHub stamps each line that `unittest -v`
prints with the time at which its test ended.

## Guest artifact handoff

Three GitHub-hosted jobs restore or build the guest artifacts side by side,
each with the
[`build-guest-artifacts`](../.github/actions/build-guest-artifacts/action.yml)
action, whose `components` input selects what it builds: `artifacts` the
kernel and the Alpine initramfs, `distro-artifacts` the Ubuntu initramfs, its
EROFS distro layer, and the sandbox scratch template, together with the Azure
Linux initramfs, and `debug-kernel` the CI debug kernel. Each job uploads each
of its components as a one-day workflow artifact of its own. Each job that
boots or reads guest artifacts downloads, by name and into `build/`, only the
components that its steps read, and waits only for the jobs that upload them:

| Artifact | Files in `build/` | Producer | Jobs that download it |
| --- | --- | --- | --- |
| `guest-kernel` | `vmlinux`, `vmlinux.config`, `vmlinux.provenance.json` | `artifacts` | microVM tests, debug-kernel jobs, platform jobs, package jobs |
| `guest-alpine` | `initramfs.cpio.gz`, its `.packages.json`, `initramfs.provenance.json` | `artifacts` | microVM tests, debug-kernel jobs, platform jobs, package jobs |
| `guest-ubuntu` | `initramfs-ubuntu.cpio.gz` and its `.packages.json` | `distro-artifacts` | microVM guest and sandbox jobs, package jobs |
| `guest-ubuntu-distro` | `ubuntu-distro.erofs` and its `.manifest.json`, and `ubuntu-smoke-scratch.ext4`, the sandbox scratch template | `distro-artifacts` | microVM guest and sandbox jobs, package jobs |
| `guest-azurelinux` | `initramfs-azurelinux.cpio.gz` and its `.packages.json` | `distro-artifacts` | microVM guest and sandbox jobs, package jobs |
| `guest-debug-kernel` | `vmlinux-debug`, `vmlinux-debug.config`, `vmlinux-debug.provenance.json` | `debug-kernel` | debug-kernel jobs |

The debug-kernel jobs run the Alpine scenarios on the debug kernel and qualify
their runner, through the doctor's preflight (H3), with the kernel and the
Alpine initramfs. The microVM default suites boot only those two, and the
microVM guest and sandbox jobs boot every guest and run sandboxes from the
Ubuntu distro layer over copies of the scratch template, which comes with the
layer: the layer's Docker target formats it, its cache entry holds it, and the
Ubuntu record gives its digest, so a merge group or push reuses it with the
layer. The microVM test workflow's own default, an unsharded default run, which
no CI job selects, runs the public sandbox scenarios too, so it also downloads
the layer. The platform jobs boot the kernel and the Alpine initramfs to
qualify their runner and to benchmark, and the package jobs package every guest
image and the scratch template into the release. A missing artifact fails its
download step, so no job runs without a component that it reads. The microVM
test jobs also set `NVX_AUTO_DOWNLOAD=0`, so that `nvx` never replaces a
missing artifact with a release's, as it does in a checkout without artifacts;
see [`download`](usage.md#download). A test in
[test_nvx_ci_artifacts.py](../scripts/test_nvx_ci_artifacts.py) maps
each step of these jobs, and of that unsharded default run, to the guest files
that it reads, through the `nvx.py` command or local action that it runs and
the `build/` paths that it names, and fails when a job lacks a component that a
step reads, downloads one that none reads, or waits for a guest artifact job
that uploads none of its components. It also checks that each guest artifact
job builds exactly the components that it uploads, and that no component
builds in two jobs.

Each job restores its components from their caches, and builds, verifies, and
saves those that miss, as one job did before. The Ubuntu determinism check,
the provenance that each build records, and the cache keys are unchanged. A
cold `artifacts` job, with a warm kernel, takes about 1.3 minutes, so a miss
of the Ubuntu or Azure Linux images, whose build and determinism check take
about 4 minutes, delays neither the default microVM suites nor the debug-kernel
jobs. `distro-artifacts` builds the base and guest-binary
stages of the guest Docker build again, about 45 seconds of GitHub-hosted time,
and its consumers wait for it about as long as they waited for the single guest
artifact job before. From October 19 to 21, 2026, before the guest image keys
covered only the guest binaries' inputs, 159 of 200 guest artifact jobs missed
the cache, nearly all for the Alpine, Ubuntu, and Azure Linux images;
[#703](https://github.com/microsoft/nvx/issues/703) records the measurements
and how many of those misses the narrower keys remove. A `dev` push installs
the components that its pull request's run built instead of building them,
when they check out; see [Guest artifact reuse](#guest-artifact-reuse).

## Guest artifact reuse

GitHub scopes the caches that a pull request's runs save to the pull request,
so the `dev` push that merges it cannot restore them, and used to rebuild
every guest image whose inputs the pull request had changed. From October 10
to 21, 2026, when one job built every guest image, 50 of the 87 `dev` pushes
that ran it built at least one image, and the job took a median of 5.4
minutes, and at most 11.3, instead of 0.3, which delayed every job that waits
for it. A push therefore reuses the components that its pull request's run
already built, when they check out, and so does the pull request's
[merge group](#merge-queue), which can't restore them either.

`artifacts` and `distro-artifacts` each record their components. The last
steps of
[`build-guest-artifacts`](../.github/actions/build-guest-artifacts/action.yml)
run [`record-guest-artifacts`](usage.md#record-guest-artifacts), which writes
the guest artifact record, `build/guest-artifacts.json`, with the exact keys of
the components' cache entries and the SHA-256 of each of their files, and
upload it for one day under the name that the action's `record-artifact` input
gives: `kernel-alpine-record` for the kernel and the Alpine initramfs, and
`ubuntu-azurelinux-record` for the Ubuntu and Azure Linux images. No job of the
run downloads a record. On a push or a merge group, after the cache restores
and before any build, [`reuse-guest-artifacts`](usage.md#reuse-guest-artifacts)
runs in each of the two jobs when a file of its components is missing. It
takes the merged pull request's head from the second parent of the run's merge
commit, which the queue builds as a push's, and the latest `pull_request` run
of `ci.yml` for that head whose head repository is `microsoft/nvx`, so never a
fork's run. It downloads the job's record from
that run, unless the record has expired, which it does after one day, or lacks
the SHA-256 digest that GitHub records at upload, and compares its keys with
the run's own keys for the job's components, so the keys of the other job's
components never matter. Only when they are equal does it download the
components' artifacts, `guest-kernel` and `guest-alpine`, or `guest-ubuntu`,
`guest-ubuntu-distro`, and `guest-azurelinux`, under the same conditions. It
installs their files only when each artifact matches its digest, every file
matches the record, and the kernel and initramfs provenance, or the Ubuntu and
Azure Linux manifests, match the files and the run's checkout, as
[`package`](usage.md#package) requires. Then it replaces every file of the
job's components, not only the missing ones, because a cache restore that fails
partway can leave a truncated file behind and still report a miss; the files
that the cache restored have the same keys. The job then skips the builds of
its components and, in `distro-artifacts`, the Ubuntu determinism check, which
the run that built the images passed, as for a cache hit. A push still saves
the components in its caches for later runs, and either one records them and
uploads them as its own artifacts, which its consumers download as before, so
no job depends on another run's artifact or on a cache. The debug kernel is
never reused.

Every other outcome builds the components that missed the cache, as before: a
merge commit without a same-repository pull request run, an expired record or
artifact or one without a digest, a run from before the records, other keys,
as after another merge changed the job's guest inputs, a failed request or
download, a file that does not check out, or a failed installation, which puts
back the files that it replaced. After two minutes, a timer stops a stalled
download or check in the same way, but never an installation, which it could
cut short with its files half put back. The step continues on error and never
fails the run. It reports why in the job summary and as a notice, or as a
warning for a fault. `artifacts`, `distro-artifacts`, and the rehearsal below
add `actions: read`, which reading runs and downloading their artifacts needs,
to the workflow's `contents: read`.

Pull requests can't exercise the reuse itself, so the `guest-artifact-reuse`
job (`Rehearse guest artifact reuse`) rehearses it for each same-repository
pull request once both guest artifact jobs succeed, beside the jobs that wait
for them. It runs `reuse-guest-artifacts --dry-run` for the pull request's
head and each job's components, record, and keys, which selects the run in
progress, downloads the records and the artifacts that the two jobs just
uploaded, checks them as a merge group or a push would, and reports in the job
summary whether those would reuse them, without installing anything. A reason
not to reuse fails nothing, but it warns, because a run's own artifacts should
always check out. The change detector selects the rehearsal with the guest
artifacts, and `Required status check` requires it to succeed for a
same-repository pull request that builds them, so a pull request that breaks
the reuse command can't merge. Its merge group doesn't rehearse the reuse
again, but reuses the artifacts for real (see [Merge queue](#merge-queue)).

## Run concurrency

Each pull request runs in a concurrency group of its own, and a push to it
cancels the run of the previous head, whether that run waits or runs. Each
merge group's run also has a concurrency group of its own (see
[Merge queue](#merge-queue)). Pushes to `dev` share one group and run one at a
time in the order in which they arrive. The group keeps up to 100 waiting runs
(`queue: max`), so a merge does not cancel the waiting run of an earlier
merge. Until October 2026 the group
kept a single waiting run, which each newer push replaced: 12 of the 199 `dev`
pushes from October 4 to 21 lost their run that way, five of them merged
within four minutes on October 20. Those commits got no development release
and no performance results, and because the detector compares a push with its
previous commit, the run that followed classified only its own changes.
GitHub rejects `queue: max` together with `cancel-in-progress: true`, so the
workflow derives both settings from the event. Each scheduled or manually
dispatched full run has a group of its own (see
[Change classification](#change-classification)). Pushes to
`feature/nvx-refactor` share a group of their own and queue as `dev`'s do
(see [Feature branch pushes](#feature-branch-pushes)).

A queued run waits for the runs ahead of it. Replaying the `dev` pushes of
October 4 to 21 one at a time, at their measured durations and the median one
for those that were cancelled, half would have started at once, one in ten
would have waited at least 50 minutes, and the longest wait, on October 20,
would have been about three hours.

A rerun attempt of an earlier `dev` run joins this same group. Before running
`gh run rerun RUN_ID --failed`, query both blocking states explicitly, so the
result limit is applied after the status filter:

```bash
gh run list --workflow ci.yml --branch dev --status queued --limit 1
gh run list --workflow ci.yml --branch dev --status in_progress --limit 1
```

Continue only when both commands print no run, and never cancel a waiting
rerun. At 15:05:07Z on
October 22, 2026, failed-job rerun attempt 2 of
[run 39788615461](https://github.com/microsoft/nvx/actions/runs/39788615461),
for commit `911d5d86e`, joined while `dev` run 39801222132 was in progress. It
ended cancelled at 15:09:32Z without starting a job, and GitHub recorded no
cause. In contrast, failed-job rerun attempt 3 of
[run 39777444440](https://github.com/microsoft/nvx/actions/runs/39777444440),
for commit `0e73e460f`, started its failed job normally at 15:47Z, when no other
`dev` run waited or ran.

Partial reruns act on the latest attempt. After the empty attempt of run
39788615461, another `--failed` request failed with `This workflow run cannot
be retried`, and `--job 119871110545` failed with `cannot be rerun`, because
that latest attempt held no failed job. The only remaining retry is the
all-jobs `gh run rerun RUN_ID`. It repeats the jobs that the original push and
its change classification select, not the full matrix of a scheduled or manual
run. For a non-documentation `dev` push such as run 39788615461, those jobs
include the platform benchmarks, package jobs, development release, and the
recording of the performance results. For an older commit, the release job uses
that run's `GITHUB_SHA` to create or verify its SHA-specific development
release, and the recording uploads the results of that same SHA again, which
the next full run of `dev` persists only while the history holds no newer
commit (see
[Development releases and performance history](#development-releases-and-performance-history)).

## Stacked pull requests

A pull request runs `ci.yml` whatever its base, so one stacked on another
pull request's branch gets the checks that GitHub evaluates for it, when it is
opened, reopened, pushed to, or marked ready for review, and reports
`Required status check` like one to `dev`. A manually dispatched run of the
branch can't stand in for them: GitHub never evaluates the checks of a
`workflow_dispatch` run for a pull request, and such a run is a full run of the
branch rather than a run of the pull request (see
[Change classification](#change-classification)). The change detector
compares the head with the base that the pull request names, so a stacked pull
request classifies only its own layer, the commits after its base branch's
tip, and the performance gate still compares with the history of `dev`. The
draft and fork rules are those of any pull request.

When the pull request of a stacked one's base branch merges, GitHub retargets
the stacked one to `dev`, and reports the change of the base as an `edited`
event, as it does each edit of a title or a body. `ci.yml` doesn't listen for
`edited`: a workflow can't tell the one from the other, and a run for each
edit would cancel the pull request's run in progress, or replace its result
with that of a run that tested nothing. A retarget that leaves the head as it
was therefore starts no run, and the pull request keeps the checks of the run
that tested the head, which GitHub attaches to the commit, so it reports
`Required status check` once it targets `dev` too. Its merge group, which
tests the pull request merged into the latest `dev`, checks the result before
the queue merges it (see [Merge queue](#merge-queue)). To start a run for a pull
request whose head has none, push to it, close and reopen it, or mark it ready
for review.

## Feature branch pushes

`ci.yml` also runs on each push to `feature/nvx-refactor`, so that the branch
gets CI without a pull request. Such a push runs as a `dev` push does: the
detector compares it with the commit that the branch held before it, it runs
the platform and package jobs for every change but documentation and the
debug kernel on every backend, and `Required status check` expects of it what
it expects of a `dev` push (see [Change classification](#change-classification)).
Its runs share a concurrency group of their own and run one at a time in the
order in which the pushes arrive (see [Run concurrency](#run-concurrency)). Its
[OpenVMM CI](#openvmm-ci) check doesn't wait for OpenVMM's CI either, so a push
that moves the pin before OpenVMM's CI passes the new revision fails the check;
rerun its failed jobs once OpenVMM's CI has passed.

Such a push publishes and records nothing: `Publish development release`,
`Record performance results`, the package uploads, and the OpenVMM binary cache
saves all require `dev`. The performance regression gate runs only for pull
requests and merge groups, so the branch's pull request into `dev` is the first
run that compares its benchmarks with the history. GitHub scopes the guest
artifact and pip caches that the push saves to the branch, as it scopes a pull
request's to the pull request. Its guest artifact jobs reuse the artifacts of a
pull request that the push merges, as a `dev` push does, and otherwise build
the components that miss the cache and say why in a notice (see
[Guest artifact reuse](#guest-artifact-reuse)). Remove the branch from the
trigger, and this section, in its pull request into `dev`.

## Merge queue

`dev` requires `Required status check`, but not pull requests that are up to
date with `dev`, so a pull request's run tests its head merged into `dev` as
`dev` was when the run started, and two pull requests that each pass their runs
can break `dev` together. That happened on October 25, 2026:
[#825](https://github.com/microsoft/nvx/pull/825) added CLI tests that
expected the old egress error messages, and
[#828](https://github.com/microsoft/nvx/pull/828), merged 22 minutes later,
changed them; each passed CI without the other, and the `nvx` jobs failed
in every `dev` run for about nine hours, until
[#830](https://github.com/microsoft/nvx/pull/830) updated the tests
([#895](https://github.com/microsoft/nvx/issues/895)). Since October 30, 2026,
`dev` therefore requires GitHub's merge queue, which closes that gap. It tests
each queued pull request in a merge group: the merge of the pull request into
the latest `dev` and the pull requests ahead of it in the queue, on a branch
`gh-readonly-queue/dev/pr-NUMBER-BASE`. It merges a group only once the
group's required check passes, by moving `dev` to the group's head, so it
merges only commits that a run tested. When a group fails, it removes the pull
request from the queue and rebuilds the groups behind it without it.

`ci.yml` therefore runs for the `merge_group` events of `dev`, whose
`checks_requested` activity asks for a group's checks; without them, the queue
would wait for a `Required status check` that never reports, until its timeout
removed the pull request. A group's run checks out the group's head, which
`GITHUB_SHA` names, and the change detector compares it with
`merge_group.base_sha`, the commit on which the queue built the group: the
latest `dev` for the first group, and the head of the group ahead of it for
every other. Each group's run therefore classifies the change of its own pull
request, as the queue merges it, while the groups ahead check theirs. A suite
whose inputs the pull request leaves alone gives the same result on the group
as on the group ahead, so the queue must require every entry of a group to pass
its checks (see [Queue settings](#queue-settings)): it then merges no group
while a group ahead of it fails.

A group's run then checks what the run of a same-repository pull request
checks, but the rehearsal of the [guest artifact reuse](#guest-artifact-reuse),
which the pull request's run made, and with the debug kernel on KVM instead of
MSHV, so that each change runs it on both before it merges: each suite runs
only when one of its inputs changed, the platform and package jobs and the
performance regression gate after them included. The two `nvx` build jobs
run too: each hands its executable to the microVM and package jobs of its
operating system and to the CLI job that tests it. No hypervisor job waits for
the CLI tests, and the platform jobs wait for neither `nvx` nor the distro
artifacts that only the packages ship. A group publishes no development
release and persists no performance results,
which the `dev` push of the merged commit does, and saves no cache: GitHub
scopes a cache entry to the ref that saved it, and no other run can restore an
entry of a group's branch, which GitHub deletes as soon as it merges or drops
the group. A group's run can restore the entries of `dev` alone, not those of
its pull request's runs, so, like the `dev` push that merges the pull request,
it installs the guest artifacts that the pull request's run built instead of
building them again, when they check out (see
[Guest artifact reuse](#guest-artifact-reuse)). Each
group's run has a concurrency group of its own, keyed by the run rather than
the group's ref, so it neither waits for nor cancels another: a pull request
that leaves the queue and returns to it on the same base gets its earlier
group's ref again, and a group keyed by the ref would hold the new run until
the replaced one ended. `Required status check` passes `merge_group` to
[`check-required-ci`](usage.md#check-required-ci), which expects those jobs.

A merge group runs in the repository, with the repository's secrets, whatever
repository its pull requests come from: GitHub builds the group's branch
there, and
[GitHub's own documentation repository](https://github.com/github/docs/blob/main/.github/workflows/restrict-merge-queue.yml)
relies on its merge groups' secrets for forks' pull requests. Its run
therefore runs the repository's jobs, on the self-hosted runners and with the
OpenVMM deploy key, for a fork's pull request too, whose own runs ran only the
GitHub-hosted ones, and `check-required-ci` expects them whatever
`--same-repository` says. Queueing a fork's pull request thus runs its code on
the fleet before it merges, as the `dev` push that merged it did after, and
that code includes the workflow: a group's run takes `ci.yml`, with its jobs'
steps and the permissions of their tokens, from the group's head. `dev`
therefore requires the approval of a pull request's most recent push
(`require_last_push_approval`), so that someone other than its pusher approves
the code that a group runs with the repository's secrets, at the cost of
another approval whenever a pull request's author pushes after its approval.
The maintainers whom the review rule exempts can queue a pull request without
any approval, though (see [Reviews and bypasses](#reviews-and-bypasses)), so
the code that they queue is reviewed only when they wait for its review.

### Superseded merge groups

The queue builds a pull request a new group, on another base, whenever the
queue ahead of it changes: when a group ahead fails, when a pull request ahead
leaves the queue or another jumps it, and whenever `dev` changes outside the
queue, as with each push to `dev` that a bypass actor makes. It deletes the
branch of the group that it replaces, but GitHub doesn't cancel that group's
run, which holds its runners until it ends although the queue never reads its
checks again
([community discussion](https://github.com/orgs/community/discussions/137976)).
A test repository's queue showed both on October 30, 2026: a push to its base
branch while three groups ran replaced all three within 20 seconds and deleted
their branches, and the runs of the three replaced groups ran on to their end,
six minutes later. A concurrency group per pull request can't cancel them: the
only field of a group's event that names its pull request, the group's ref,
also names the group's base, which no expression can strip, and keyed on a
field that a rebuilt group shares, such as its commit message, a late event
for a replaced group could cancel the live group's run instead.

The first job of each group's run, `cancel-superseded-merge-groups`
(`Cancel superseded merge group runs`), therefore runs
[`cancel-superseded-merge-groups`](usage.md#cancel-superseded-merge-groups). It
lists the workflow's unfinished `merge_group` runs and then the branches of the
pull request's groups, and cancels the runs of the pull request's groups whose
branches are gone or hold another head than the run's. The queue builds a pull
request's groups one after another, so the group whose branch holds a run's
head is the live one, whichever run started first; a pull request that leaves
the queue and returns to it on the same base gets its earlier group's branch
again, with another head, so a branch that exists may still name a replaced
run's group. The job holds its own run to the same test, but cancels it last:
GitHub can deliver a replaced group's event late, after the run of the group
that replaced it looked, and only the late run itself then finds that it is
superseded. A pull request that leaves the queue gets no new group, so the run
of its last group runs on, unless the pull request returns to the queue, whose
new group then cancels it, or the run's own job looks only after it left.

The job runs on a GitHub-hosted runner with `actions: write`, which cancelling
a run needs, beside the workflow's `contents: read`. That token can cancel any
of the repository's runs, so the job checks out the group's base branch, `dev`,
and runs the command that has merged there rather than the group's copy: a
change to the command takes effect once it merges, and one that changes its
options can fail the job in its own groups. The job's steps still come from the
group's `ci.yml`, though, like every job's (see [Merge queue](#merge-queue)),
so the checkout only keeps the command's unmerged code from the token and is no
isolation boundary: a queued pull request that changes the job's steps, or
gives another job the same permission, gets such a token, and only the review
of its latest push guards against that. Nothing waits for the job, and a failed
request only warns, and never stops the other cancellations, so it never holds
the queue.

### Queue settings

`dev`'s `Default Branch` ruleset requires the queue with a `merge_queue` rule,
which an administrator added on October 30, 2026, once `ci.yml` on `dev` ran
for merge groups: a group's run takes `ci.yml` from the group's head, and a
`ci.yml` without the trigger reports no check, so the queue would have held
every pull request until its timeout. The rule's settings:

- **Merge method:** merge commits (`MERGE`), the only method that `dev`
  allows. The queue builds each group's head as the merge commit of its pull
  request's head into the group's base, `Merge pull request #NUMBER from
  OWNER/BRANCH`, and moves `dev` to the head of the last group that it merges,
  so each pull request keeps a merge commit of its own, whose second parent is
  its head. The [guest artifact reuse](#guest-artifact-reuse) of the group's
  run and of the `dev` push finds the pull request's run through that parent;
  a squash or a rebase would leave none, and both would rebuild every guest
  artifact that the pull request changed.
- **Require all queue entries to pass required checks:** on
  (`grouping_strategy: ALLGREEN`). Each group's run checks only its own pull
  request's change, so the queue must not merge a group while a group ahead of
  it fails, as it may when only the head of a group must pass (`HEADGREEN`).
- **Status check timeout:** well beyond the slowest run of a group, which a
  pull request's run measures. From October 16 to 29, 2026, the first
  attempts of the 400 successful pull request runs that ran the platform jobs
  took a median of 26.3 minutes from the creation of their first job to the
  end of their last, 51.2 at the 90th percentile, and 100.5 at the 99th, waits
  for runners included; the 26 that ran other self-hosted jobs but not the
  platform jobs took 13.2, 24.8, and 35.6. A timeout of 180 minutes removes
  only the groups whose runs a lost runner or an outage holds.
- **Build concurrency:** 2. A group's run that selects every suite can occupy
  every `general` KVM runner at once (see
  [Job graph and runner capacity](#job-graph-and-runner-capacity)), so a
  second group can only prepare behind it, and more would only queue for the
  same runners while every push to `dev` outside the queue rebuilds them all
  (see [Pushes outside the queue](#pushes-outside-the-queue)).
- **Merge limits:** at least one pull request, without a wait, so that the
  queue merges each group once it and the groups ahead of it pass, and at most
  one, rather than GitHub's default of five, since October 30, 2026. The
  limits bound the queue's merges, not its groups' builds
  ([GitHub's documentation](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue)),
  so groups that pass together still merge one after another, each in a push
  of its own that moves `dev` to the group's head, on which the queue built
  the group behind it. Each pull request thus reaches `dev` in a push of its
  own. A successful run for a non-documentation change publishes its
  development release and measures its performance. A failure identifies the
  newly merged pull request, but may stem from an earlier change or the
  environment.
  A push that merged several groups would leave the merge commits before its
  head without a run, a release, or performance results of their own. The
  cost is a push run for each pull request that would have shared a push, as
  every merge had before the queue; when the pull request changes more than
  documentation, the run's platform jobs hold each series' single `benchmark`
  runner for a median of 5.3 to 8.6 minutes (see
  [Development releases and performance history](#development-releases-and-performance-history)).

### Reviews and bypasses

`dev`'s review rule has a ruleset of its own, `Default Branch reviews`: an
approval from `@microsoft/nvx-maintainers` of the pull request's most recent
push, every review thread resolved, and merge commits alone. `Default Branch`
holds the queue, `Required status check`, and the rules against deleting `dev`
or rewriting its history. The deploy key and two maintainers bypass
`Default Branch` (`bypass_mode: always`): their pushes to `dev`, and their
merges with `gh pr merge --merge --admin`, skip the queue, and GitHub records
each bypass. `Default Branch reviews` exempts the two maintainers instead
(`bypass_mode: exempt`): GitHub doesn't evaluate the review rule for them and
records no bypass, so they can queue a pull request without waiting for its
review, and it reaches `dev` through a merge group like any other. The deploy
key, which pushes the performance history and the module diagrams to `dev`
without a pull request, bypasses the review rule as before.

The queue admits a pull request only when the review rule allows whoever queues
it, and a bypass doesn't count. A test repository showed this on October 30,
2026. Queueing an unapproved pull request failed with
`Waiting on required approvals` whenever the review rule let the maintainer
bypass it, with `always`, in the queue's ruleset or in one of its own, or with
`pull_request`; where the queue's ruleset held the bypass,
`gh pr merge --merge --admin` merged the pull request past the queue. Queueing
succeeded, and the queue merged the pull request through a merge group, only
when the review rule's ruleset exempted the maintainer. An exemption from a
ruleset that also held the queue would exempt them from the queue too, so the
review rule has a ruleset of its own. The exemption applies to whoever queues a
pull request, not to its author.

Queue a pull request with `gh pr merge NUMBER` or with **Merge when ready** on
its page. Each adds the pull request to the queue once it can merge, and
enables auto-merge before, which queues it then. With a queue, `gh pr merge`
always queues through auto-merge, which the repository therefore allows.
`gh pr merge NUMBER --merge --admin` merges a pull request past the queue, as a
push outside it (see [Pushes outside the queue](#pushes-outside-the-queue)),
for when the queue itself is broken. It bypasses `Required status check` too,
so use it only for a pull request whose `Required status check` passed on its
current head, and leave any other to a maintainer. Like `gh pr merge` without
`--admin`, it does nothing for a pull request in the queue, so remove such a
pull request from the queue first, with **Remove from queue** on its page.

### Pushes outside the queue

The queue isn't the only way into `dev`: the deploy key with which
`Persist performance baselines` and the module diagrams workflow push, and two
user accounts, bypass `Default Branch`, whose `merge_queue` rule binds them no
more than its other rules (see [Reviews and bypasses](#reviews-and-bypasses)).
From October 16 to 29, 2026, when each `dev` push committed its performance
results and its diagrams itself, `dev` took 234 baseline commits and 23 diagram
commits beside its 272 merges. Each such push changes the base of every group
in the queue, which the queue then rebuilds on the new tip (see
[Superseded merge groups](#superseded-merge-groups)), so it costs every group
the run that it had made so far. A baseline commit landed a median of 29.2
minutes after the merge whose run it records, 16.1 at the 10th percentile and
99.9 at the 90th, about as long as a group's run, and the merges came a median
of 27.6 minutes apart, 148 of 271 within 30 minutes of the one before. On a
busy day, the baseline commit of nearly every merge would thus have rebuilt the
group that the queue built next, which would then have taken about two runs to
merge. The performance history and the module diagrams therefore reach `dev`
once a night, with the nightly full run, in at most a commit each
([#1053](https://github.com/microsoft/nvx/issues/1053); see
[Development releases and performance history](#development-releases-and-performance-history)
and [Module diagrams](#module-diagrams)), so that `dev` takes pushes outside
the queue only rarely.

### Cost

With the queue, each change runs CI three times: in its pull request, in its
merge group, and in the `dev` push that merges it. A group's run selects what
its pull request's run selected, on the latest `dev`, and so takes about as
long (see [Queue settings](#queue-settings)). The tail of those runs is the
wait of their platform jobs for their series' single `benchmark` runners, which
the pull requests' and the pushes' platform jobs share: the longest of a run's
platform jobs waited from its creation to its start a median of 6.3 minutes,
28.8 at the 90th percentile, and 78.3 at the 99th. The queue holds a group
that runs them, and every group behind it, that much longer. The push could
in principle reuse the group's results, since the queue moves `dev` to the head
of the group that it merges, which that group's run tested, and merges one
pull request per push (see [Queue settings](#queue-settings)), so the push
carries exactly the change that the group's run checked. It doesn't: a push
still publishes the development release and records the performance history,
and so runs the platform and package jobs for every change but documentation,
and it saves the caches that later runs restore, which no group can. Skipping
a push's test suites when the run of the group that it merged passed is left
for later.

## Cancellation

When a run is cancelled, as a push to a pull request cancels the run of its
previous head, the runner
[cancels each running step](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-cancellation):
it sends SIGINT to the step's shell, SIGTERM if the shell still runs 7.5 s
later, and kills the shell's process tree another 2.5 s later. After the
job's last step, the runner's orphan cleanup kills every process that the job
started and that still runs. `nvx.py` handles SIGTERM as it handles SIGINT:
either one interrupts its command, which then stops the OpenVMM processes and
removes the scratch directories that it started and created, and exits with
status 130 (see [Commands](usage.md#commands)).

The runner signals only the step's shell, though, and Bash runs a trap only once
the command in its foreground ends, so a harness that a Linux step ran in the
foreground never learned of the cancellation: it ran on until the orphan cleanup
killed it, which left the scratch directories of its scenario behind. The Linux
steps that run `test-microvm` therefore `exec` it, so that it is the step's
process. The measure step of [nvx scenario
coverage](#nvx-scenario-coverage) `exec`s its script, which passes the SIGINT
and the SIGTERM on to `nvx.py test-microvm`, and ends once it ends. It ends its
other commands at once, with every process that they started, since a signal
that reached Cargo alone would leave Cargo's tests running. It then ends each
process whose environment gives `NVX_SCENARIO_COVERAGE_RUN` the value that it
gives its runs, as the orphan cleanup ends a job's processes, such as the VMs
that `nvx` starts in sessions of their own. The Linux steps of
`run-benchmark`, which run the harness among other commands, `exec` it as their
last command or source `.github/actions/run-benchmark/forward-signals.sh`, whose
`run_harness` runs the harness in the background, with the SIGINT that Bash
ignores there restored, and passes SIGINT and SIGTERM on to it as SIGTERM,
which, unlike SIGINT, the harness never ignores, not even before it has restored
SIGINT. A signal that arrives as `run_harness` starts the harness, before it
knows the harness's PID, reaches the harness once it does. The step then ends
once the harness exits, even if the signal came too late to stop it, and a
signal that arrives between two harness runs ends the step at once.

On Linux, OpenVMM also ends with `nvx.py` when something kills `nvx.py`
before its cleanup runs, as the orphan cleanup does. Where the host has
util-linux's `setpriv`, as the runners do, `nvx.py` starts OpenVMM through
`setpriv --pdeathsig KILL`, so that the kernel kills OpenVMM when `nvx.py`
exits, and through a shell that starts OpenVMM only if `nvx.py` is still its
parent, since an `nvx.py` that died before `setpriv` armed the signal sent
none. A contained process tree, such as `nvx run` and the
OpenVMM that it starts, runs under a supervisor that the kernel sends SIGTERM
when `nvx.py` exits, and which then kills the whole tree. The supervisor runs
without the job's `RUNNER_TRACKING_ID`, which it gives back to the command,
because the orphan cleanup kills the processes whose environment holds it and
could kill the supervisor before it ended a tree that the cleanup didn't list,
such as an OpenVMM that started after the listing. The kernel sends
these signals when the thread that started the process exits, so only a
process that the main thread starts gets them, and `nvx.py` starts its VMs
from its main thread. The `validate-runner` action of the runner's next job
ends the OpenVMM processes and removes the scratch directories that still
escape all of this.

## OpenVMM CI

NVX pins a revision of `feature/microvm/dev` in `microsoft/openvmm` (see the
[OpenVMM upstream roadmap](openvmm-upstream-roadmap/README.md)), whose own
checkin gates test it: since OpenVMM's `c2722fbcd` of October 21, 2026, the
OpenVMM PR workflow runs them on each pull request into the branch that is
ready for review, and the OpenVMM CI workflow on each push to it but those that
change only its `Guide/` and `petri/logview/`. On OpenVMM's own
runners, they run OpenVMM's unit and documentation tests on x86-64 and AArch64
Linux, Linux musl, and Windows, and its VMM tests on Windows Intel and AMD
hosts, where the WHP tests run, on Linux KVM and MSHV hosts, and on TDX,
SEV-SNP, and AArch64 hosts. CI therefore runs none of OpenVMM's tests. Until
then, five jobs built and ran OpenVMM's unit tests and a selection of its VMM
tests on the NVX runners: from October 21 to 31, 2026, they ran in 673 runs,
took about 620 runner-hours, 517 of them on the KVM, MSHV, and WHP runners, and
failed 9 times, never for a defect in OpenVMM. They also ended last in many of
the runs that ran them (see
[Job graph and runner capacity](#job-graph-and-runner-capacity)). OpenVMM's
gates run every test
that those jobs ran, but for two differences. OpenVMM's KVM job, on AMD hosts,
skips the 4 emulated Intel VT-d tests that NVX's KVM job ran, which OpenVMM's
MSHV and Windows Intel jobs run. And the gates' TTRPC microVM test boots
OpenVMM's own kernel at one processor, where NVX's jobs booted NVX's kernel at
one, two, four, and eight; NVX uses no TTRPC, and the NVX microVM tests boot
and restore NVX's kernel at those processor counts on every backend.
[`test-openvmm`](usage.md#test-openvmm) and
[`test-openvmm-unit`](usage.md#test-openvmm-unit) still run OpenVMM's tests on
a developer's host.

Nothing on OpenVMM's side requires its gates to pass: `feature/microvm/dev`
has no required status check, and an OpenVMM pull request lands by a push of
its head (see the
[promotion skill](../.github/skills/nvx-promote-openvmm-pin/SKILL.md)). Nor is
the outcome of a run a gate: from October 25 to 30, 2026, every OpenVMM CI run
of the branch failed, in the VMM tests of OpenHCL and confidential VMs on its
TDX and SEV-SNP hosts, which NVX does not use. The `openvmm-ci` job
therefore runs [`check-openvmm-ci`](usage.md#check-openvmm-ci), which
requires the jobs of the gates that cover NVX's use of OpenVMM,
`unit tests [x64-linux]`, `unit tests [x64-windows]`, and the
`run vmm-tests` jobs of `x64-linux-amd-kvm`, `x64-linux-intel-mshv`,
`x64-windows-intel`, and `x64-windows-amd`, to have passed for the pinned
revision, in a run of either workflow whose head is the revision in
`microsoft/openvmm`. A pull request's run tests GitHub's merge of the pull
request into the branch, which holds the tree of the head while the head
descends from the branch, as landing it requires. The job reads the pin from
the checkout's index and the public repository's runs with the run's token,
so it needs neither an OpenVMM checkout nor a deploy key, runs on a
GitHub-hosted runner, and runs for pull requests from forks too.

A pull request that changes the pin usually starts before OpenVMM's gates
finish with the pinned revision, which takes them one and a half to two hours.
Its `openvmm-ci` job, and that of a manual run, therefore looks again every
five minutes while a required job may still pass, for up to 300 minutes, so
that the pin promotion passes once OpenVMM's CI does; a look takes about three
requests of the rate limit that the jobs of the repository's runs share. It
also looks again after a look that failed, at most twice in a row. It fails at
once when a required job failed, after which a rerun of the OpenVMM job and
then of the `openvmm-ci` job passes it, or when no run will run one, as for a
revision that no pull request into the branch that is ready for review holds.
A merge group, a `dev` push, and a scheduled run check a pin whose pull
request passed the check, so they fail at once rather than hold up the merge
groups and `dev` pushes that queue behind them.

The [change classification](#change-classification) runs the job when the pin
or the check changes, and every full run runs it. `Required status check`
expects it to succeed then and to be skipped otherwise, and
`Publish development release` and `Record performance results` require it to
succeed, or to be skipped because the change selected no check.

## Change classification

`openvmm-changes` lists the files that changed between the pull request's base
and head, between a push's previous and new commits, or between a merge group's
base and head (see [Merge queue](#merge-queue)), and
`nvx.py classify-ci-changes` selects the suites from their paths. The detector
uses `git diff --name-only --no-renames -z` and the classifier's `--null` option
so both sides of a rename and unquoted filenames, including embedded newlines,
participate in the decision. Documentation, every path under `doc/` or ending
in `.md`, selects no suite, even in a suite's input directory, such as
`scripts/setup/README.md`, because no suite builds, boots, or runs it. Every
other path selects each suite that takes it as an input:

- `run-microvm-tests` enables the NVX microVM tests and their debug-kernel
  jobs. Their inputs are the OpenVMM pin, the guests and every input of their
  cache keys, the `nvx` crate, whose executable their scenarios run and whose
  guest binaries every guest ships, the workflows,
  actions, and CLI modules that their jobs and the jobs that build their
  artifacts run, the runner setup scripts, the Rust pin, and
  `.gitattributes`, which checks out their scripts on Windows.
- `run-benchmarks` enables the platform jobs, which benchmark each backend, the
  package jobs, which package its release, and so the performance regression
  gate of a pull request or merge group. Their inputs are the OpenVMM pin, the
  guests and every input of their cache keys, the `nvx` crate, which every
  package ships, the performance history and expected hosts under `data/`,
  `VERSION`, `LICENSE`, the workflows, actions, and CLI modules that the
  platform and package jobs, the gate, and the jobs that build their artifacts
  run, the runner setup scripts, the Rust pin, and `.gitattributes`. A pull
  request or merge group sets it only when one of these inputs changed, but a
  push sets it for every change but documentation; see
  [Development releases and performance history](#development-releases-and-performance-history).
- `run-openvmm-ci-check` enables the [OpenVMM CI](#openvmm-ci) check. A push,
  pull request, or merge group sets it only when the OpenVMM pin, `ci.yml`,
  `nvx.py`, or one of the CLI modules that the check runs changed: it builds
  nothing and runs no test, so neither the Rust pin nor the runners' setup is
  one of its inputs.
- `run-guest-artifacts` enables `artifacts`, `distro-artifacts`, and
  `debug-kernel`, which build the guest artifacts and the CI debug kernel, and
  `run-openvmm-binaries` the three OpenVMM binary producers. Neither has a
  use of its own, so the classifier sets each exactly when a job that uses its
  artifacts runs: the guest artifacts for the NVX microVM tests or the
  platform and package jobs, and the OpenVMM binaries for the same jobs. Every
  input of an artifact is an input of each job that uses it. Each of those
  suites also runs a job that reads the Ubuntu and Azure Linux images of
  `distro-artifacts`, the microVM guest and sandbox jobs or the package jobs,
  so the three guest artifact jobs share the output. The
  debug kernel is built with the guest artifacts, as before, because the
  development release and the recording of the performance results require
  its build too.

Every CLI module is an input of the microVM tests and of the platform and
package jobs, unless none of that suite's jobs runs it, so a new module selects
both until
the classifier excludes it. The always-run quality and CLI jobs catch import
and static-analysis failures, so `nvx.py` importing a module at startup does
not alone make it a suite input. `microvm_tests.py` and the modules that only
it uses, including
`microvm_durations.py`, with the `microvm_test_scripts/` that it runs in guests
and the partition of its [shards](#microvm-test-shards),
`microvm_shards.json`, are inputs of the microVM tests alone, as is
`shard_plans.py`, the planner that the partition's command uses.
`performance.py` selects the platform and package jobs alone.
`crate_release.py`, which only the crate release jobs run, `merge_queue.py`,
which only the job that cancels superseded merge-group runs uses, and
`performance_history.py`, which only the job that persists the performance
results that the `dev` pushes recorded runs, are inputs of neither, and
`openvmm_ci.py` and `nightly_ci.py`, which the nightly report workflow runs
and whose GitHub client `openvmm_ci.py` and `performance_history.py` use, are
inputs of the OpenVMM CI check alone. Modules that both kinds
of job run, such as `benchmark.py`, which `microvm_tests.py` imports,
`doctor.py`, which every runner validation runs, and `release.py`, whose
`verify` command the OpenVMM builds run, select both.

A push, pull request, or merge group that changes neither the OpenVMM pin nor
the check, such as one that changes only the microVM tests, the benchmarks,
the guests, or `nvx`, therefore skips the OpenVMM CI check. A pull
request or merge group that changes only the microVM tests, such as their
scenarios, also skips the platform and package jobs.
The platform jobs wait for their series' single benchmark runner. A change only
to the performance tooling, such as `performance.py`, the `run-benchmark`
action, or `data/`, skips the microVM tests. One that changes the input of no
suite, such as the CLI tests, crate publication, the adversarial campaigns,
or the GitHub-hosted checks, runs only the GitHub-hosted jobs.

The nightly schedule runs at 05:17 UTC, and a manual workflow
dispatch starts the same full run. Both select the full matrix before the
detector examines a comparison base. Each full run has a separate concurrency
key, so it neither cancels nor queues behind a `dev` push. Full runs build,
test, benchmark, and package, but publish no development release, record no
performance results, and save no caches. A full run of `dev`
persists the performance results that the `dev` pushes recorded instead (see
[Development releases and performance history](#development-releases-and-performance-history)),
and publishes the `nvx` crate to crates.io when the crate changed (see
[crates.io releases](#cratesio-releases)). Only `dev` pushes save the
OpenVMM binary caches, and only pushes and pull
requests save the guest artifact and pip caches, through the `save-cache`
input of the
[`build-guest-artifacts`](../.github/actions/build-guest-artifacts/action.yml)
and [`check-quality`](../.github/actions/check-quality/action.yml) actions;
merge groups save none (see [Merge queue](#merge-queue)). A
full run still builds the guest artifacts that miss the cache, but installs
the Python tools without the pip cache, which `setup-python` saves whenever it
misses. A failed nightly run opens or updates the
[nightly failure report](#nightly-failure-reports).

For a push, pull request, or merge group, the detector runs the full matrix
instead when the comparison base or a commit is unavailable, when the diff or
the classifier fails, or when the classifier reports an output twice or not at
all, because a missing output would skip its jobs.
`Required status check` passes the same outputs to `check-required-ci`, which
expects every scheduled job to succeed and every other job to be skipped. As
in `ci.yml`, it schedules a job only when the jobs that build the artifacts
that it uses are scheduled too.
Tests in [test_nvx_ci_changes.py](../scripts/test_nvx_ci_changes.py)
derive each suite's inputs and fail when
a pattern misses one. The OpenVMM CI check's come from the modules of the
`nvx.py` command that its job runs, with every module that those import, and
the pin. The inputs of the microVM tests and the
platform and package jobs come from those jobs and the jobs that build their
artifacts: the reusable workflows and actions that these reach,
the files that the cache keys there hash and the source identity's, the CLI
modules of the `nvx.py` commands that they run, which the tests map from
`nvx.py`'s parser, with every module that those import and every file that
those read beside them, and the `nvx` crate, from which the `nvx` build
jobs build the executable. The tests also check that no file of `nvx` but
the inputs of the guest binaries changes a guest image key, while every one
selects the NVX microVM tests and the platform and package jobs.

### Development releases and performance history

A `dev` push publishes its commit's development release and records the
platform jobs' results, which a full run of `dev` then adds to the performance
history. `Publish development release` and `Record performance results` require
all six platform jobs and the three package jobs to succeed, so a push that
skipped them would publish nothing partial or stale: it would publish no
release and record no results. Its commit would have no release of its own,
though, and [`nvx download`](usage.md#download) would install an ancestor's,
which is older still when that ancestor's release failed. A push therefore runs
the platform and package jobs, and the jobs that build their artifacts, for
every change but documentation, as every push did before the classifier
selected the platform jobs apart from the tests. Of the 108 merges to `dev`
from October 10 to 21, 2026 that changed more than documentation, 10 changed no
input of the platform or package jobs, and each of their pushes spent about 19
benchmark-runner minutes on them: the KVM, MSHV, and WHP platform jobs take a
median of 5.3, 5.5, and 8.6 minutes. Pull requests and merge groups publish and
record nothing, so they run the platform and package jobs only when one of
their inputs changed.
[Development release publication](#development-release-publication) describes
how the release job publishes.

`Record performance results` collects the p50 values of the platform jobs and
the hosts that measured them, checks them against a copy of the history in
`data/` as persisting them would, so that a host or a metric that the history
refuses fails the push that measured it, and uploads them as
`performance-results-<run-id>`, which GitHub keeps for seven days. It commits
nothing to `dev`: every push to `dev` outside the merge queue rebuilds every
queued group, and `dev` took a baseline commit after nearly every merge while
each push committed its own (see
[Pushes outside the queue](#pushes-outside-the-queue)).

`Persist performance baselines` runs in each full run of `dev`, the nightly one
included, from its start and whatever its other jobs do, and runs
[`persist-recorded-performance`](usage.md#persist-recorded-performance). The
command appends to `data/*.csv` the recorded results of each completed `dev`
push run whose commit is newer than the newest one that the history holds,
oldest first in `dev`'s first-parent order, so that the history keeps the order
of the merges. The job commits them as one
`data: update performance baselines (<sha>) [skip ci]` commit, which lists the
runs, and pushes it with `PERFORMANCE_PERSIST_DEPLOY_KEY`; when a push fails
because `dev` moved, it tries again on the newest `dev`, up to three attempts
in all, without downloading the results again. It checks each run's results
against their artifact's digest, their run's commit, and the hosts that the
history expected at that commit, so that a host that `dev` accepted since then
refuses none of them, while the results of a commit before a reset of their
series stay out of it. So do a platform's results when `dev` accepted another
host for the platform after their commit, which resets the series too, even
when it held no rows to remove yet. A reset of a metric whose series an earlier
reset emptied removes no rows, though, and leaves no trace for the job to find,
so [CI collection](benchmarks.md#ci-collection) asks for a full run of `dev`
before it. The job takes a run's results whole or not at all. A run whose
results fail a check is skipped, and fails the job once the other runs' results
are committed; one whose results it can't fetch, as when GitHub fails or a
download breaks off, stops it there, so that the next full run persists that
run and every run after it, in order. The command reads the runs a day of their
creation at a time, since GitHub lists at most 1,000 runs for a search, back as
far as a rerun can still hold results: GitHub reruns a run up to 30 days after
it first ran, and a rerun keeps its run's start. It skips a run whose results
expired, seven days after the run uploaded them, as lost. Until a full run
persists them, the performance regression gate compares a pull request or a
merge group with a history that lacks up to a day of merges.

## Release packages

Each package job, `package-kvm`, `package-mshv`, or `package-whp`, calls the
reusable [`package-platform.yml`](../.github/workflows/package-platform.yml)
workflow, which packages one platform's release on the runner that the job
names, `ubuntu-latest` or `windows-latest`. The job passes it the platform's
suffix, `linux-kvm`, `linux-mshv`, or `windows-whp`, the base name of the
platform's OpenVMM artifacts, and that of the `nvx` artifacts of its
operating system, and, like the other jobs that need the OpenVMM deploy key,
runs only for pushes, merge groups, full runs, and same-repository pull
requests. The workflow checks out NVX and OpenVMM, whose license the package
ships, checks the source pins with [`verify`](usage.md#verify), and downloads
the guest kernel, every guest image, the sandbox scratch template, and the
OpenVMM executable and its provenance (see
[Guest artifact handoff](#guest-artifact-handoff)). Its
[`package-release`](../.github/actions/package-release/action.yml) action then
downloads `nvx` and its provenance, stages the binary package with
[`package --binary-only`](usage.md#package), on Windows after it recreates the
kernel's provenance inputs with
[`materialize-kernel-provenance-inputs`](usage.md#materialize-kernel-provenance-inputs),
and archives it with [`archive-release`](usage.md#archive-release) as
`nvx-<VERSION>-<platform>.tar.gz`, or `.zip` on Windows.

Every run that runs the package jobs packages and archives the releases, which
proves that they build, but only a `dev` push uploads them, as the one-day
`release-<platform>` artifacts that `Publish development release` publishes
(see [Development release publication](#development-release-publication)).
Pull requests, merge groups, full runs, and pushes to `feature/nvx-refactor`
upload no package.

## Development release publication

`Publish development release` runs
[`publish_development_release.py`](../scripts/publish_development_release.py),
which publishes through the REST API with `gh api`. It lists the repository's
releases once to find the release, draft or published, that carries the
commit's tag, `v<VERSION>-dev.<first 12 characters of the commit>`, and
creates a draft when none does. From then on, it reads and changes that
release by its ID alone: it uploads each package that the draft lacks, checks
the size and SHA-256 digest of every asset, and publishes the draft as a
prerelease that is never marked latest, at which GitHub creates the tag. A
rerun resumes a draft that an earlier attempt left, without uploading its
valid assets again, refuses to replace an invalid asset that it did not
upload, and only verifies a release that is published already. Addressing the
release by its tag instead, as `gh release` does, would look the tag up again
on every call, through a lookup that reports any failure to find a draft as
`release not found` (#688).

GitHub keeps tags unique only among published releases, so drafts can share
one. When more than one release carries the tag, publication fails before it
changes anything and names their IDs: delete all but one, and rerun the job.
A request that times out, loses its connection, or fails with HTTP 408, 425,
429, or 5xx is attempted up to three times, with a backoff in between, and so
is an upload that GitHub rejects because it failed to save the asset or
because an asset holds the name. The request that creates the draft is never
repeated; after it fails, publication lists the releases again and resumes a
draft that GitHub created anyway. A 404 for the release means that it is
gone, and any other status fails publication with its message. Every attempt
has a timeout, and the job's timeout outlasts a publication in which every
request takes all of its attempts, as a test checks.

Pull requests and merge groups never publish, so try a change to publication
against a scratch repository, never `microsoft/nvx`: run the script with
`GH_REPO` set to that repository, `GITHUB_SHA` to one of its commits, and
packages in `dist/` that pass the script's checks.

## Nightly failure reports

GitHub notifies only one person when a scheduled run fails: whoever last
changed the workflow's schedule or enabled the workflow again.
[`report-nightly-ci`](usage.md#report-nightly-ci) reports a completed nightly
run in one tracking issue instead, the nightly failure report, which a hidden
marker in its body identifies. Only an issue that GitHub Actions or someone
with a role in the repository opened counts, and the marker must open the
body the way the reporter writes it, so an issue that only copies or
mentions the marker cannot take the report over. A failing run opens the
report, or updates it when one is open, and a passing run closes every open
report. The report shows the latest failing run, and a table of every
failing run attempt since it opened, newest first, which its body also
records in a hidden state comment.
Every later failure also adds a comment with its details, which notifies the
issue's participants, such as its assignees. Reporting an attempt again only
refreshes the body, while a rerun's attempt counts as another failure. The
command reports the latest nightly result, which a later run or attempt than
the one that triggered it may hold: the newest scheduled run's latest
completed attempt, which is the previous attempt while a rerun is in
progress. It skips a result older than the newest run that the report
records. A late result therefore cannot reopen, rewrite, or close the
report. When it finds several open reports, it updates the oldest and
closes the others as duplicates.

The [`nightly-ci-report.yml`](../.github/workflows/nightly-ci-report.yml)
workflow runs the command whenever a CI run on `dev` completes, so a failing
nightly run is reported within minutes of its last job. Its `workflow_run`
trigger reacts to the run rather than to its jobs, so it also reports a run
that was cancelled or whose jobs never started, and it adds nothing to
`ci.yml`. Its job runs only for scheduled runs: a `dev` push's run skips it,
pull request and merge group runs, whose branches the trigger excludes, never
start the workflow, and a manually dispatched run notifies the person who
started it.
The job checks out the default branch, never the run's code. Its token can
read the repository, the run's jobs and logs, and their check annotations,
and write issues, and no other workflow can write issues; the
[Test changes](#test-changes) and [Issue link](#issue-link) workflows label
and comment on pull requests with tokens that write pull requests instead. The
job runs one
report at a time; a newer reporter can replace one that waits for its turn,
but it reports the latest nightly result anyway. Its job summary repeats
the report.

The report links every job that failed, timed out, or was cancelled, names
its failing step, and quotes its evidence: the step's own error annotation,
or else the last error line of its log, or, without the log, the job's most
specific annotation. Up to 15 lines of that log, without the echoed
commands, follow in a collapsed block. The command reads annotations and
logs for at most four minutes, and classifies the remaining jobs from their
steps alone. Each job counts in one group:

- Infrastructure failures: GitHub reports a lost or stopped runner, or a job
  that no runner picked up; a setup step failed or timed out, such as
  `Set up job`, a checkout, `Validate runner`, a download, an upload, a tool
  installation, or a cache step; the benchmark step reports that its runner
  is no longer the host of its series' history (see
  [Expected benchmark hosts](benchmarks.md#expected-benchmark-hosts)); or
  the failing step's log shows a network or download error, such as an
  unresolved name, a reset connection, a rate limit, or a server error, or a
  full disk, other than in a warning or a notice of a retry, which the retry
  may have overcome. Only GitHub's runner errors count for the whole job, so
  that a later step, such as an upload of diagnostics that fails on the
  network, cannot hide a test failure.
- Test and build failures: every other job that failed or timed out. Without
  positive evidence of the infrastructure, a failure counts here, so that the
  report never dismisses a regression; the curl and wget errors of the
  microVM tests' guest network checks count here too.
- Cancelled jobs: jobs that stopped because their run was cancelled.

`Required status check` fails whenever another job fails, so the report
lists it apart, unless it fails alone, for example because a job that
should have run was skipped. A run that fails without a failing job, as when
GitHub cannot start it, is reported with no jobs.

The workflow assigns each new report to its triage owner, the CI maintainer
`ppenna` by default, and labels it `bug`, which the repository defines. The
owner triages a new report within a working day:

1. Open the failed jobs of the latest failing run. For an infrastructure
   failure, remove its cause, then rerun the run's failed jobs; a rerun that
   passes closes the report. A runner that fails `Validate runner` needs the
   [runner setup](../scripts/setup/README.md) again, and one that stays
   offline needs its virtual machine restarted or replaced.
2. For a test or build failure, find the change that caused it, typically
   one that merged since the last passing nightly run without running the
   failing suite, and open an issue or a pull request that links the report.
3. Leave the report open until a nightly run passes, which closes it. Close
   it by hand only when nothing needs a fix, as after a deliberate
   cancellation.

To hand triage over or to rotate it, change the workflow's `--assignee`
options, and reassign the open report.

## New issue labels

The [`label-issues.yml`](../.github/workflows/label-issues.yml) workflow runs
only when an issue opens.
[`label_issues.py`](../scripts/label_issues.py) matches its title against the
area and platform keywords, creates labels that the repository lacks, and
adds them without removing existing labels or changing their descriptions
or colors. Editing or reopening an issue does not run it again; a manual
rerun can re-add a label that a maintainer removed. Issues that
`GITHUB_TOKEN` creates, such as the
[nightly failure reports](#nightly-failure-reports), do not trigger it.

Existing label names are compared without case sensitivity, matching GitHub's
behavior, without renaming them.

The job runs the default branch's code with a token that can read repository
contents and write issues, without keeping the checkout's credentials.
It reads the title from the event JSON, not from a shell command.
Runs share one concurrency group and queue rather than cancel one another,
so only one issue is labeled at a time. The queue uses GitHub's maximum
pending-run capacity; it is not unbounded.

Matching ignores case and uses whole keywords, with whitespace allowed
between words in a phrase. The rules are stored in
[`issue-labels.json`](../scripts/issue-labels.json), under `rules`. A title can
match several labels; an unmatched title gets the configured `fallback_label`
if the issue has no existing labels. The labels are initial sorting hints,
not verified impact, and Windows or Linux alone does not imply a backend.

The required **Area** dropdowns of the
[Bug report](../.github/ISSUE_TEMPLATE/bug-report.yml) and
[Feature request](../.github/ISSUE_TEMPLATE/feature-request.yml) issue forms
offer the `area:` labels of these rules, in their order, and
[`test_label_issues.py`](../scripts/test_label_issues.py) fails when they
differ, so a change to the area labels updates the forms too. The answer only
records the area in the issue's body: the workflow labels from the title
alone. The forms set GitHub's Bug and Feature issue types instead of a label,
so a feature request gets `feature-accepted` only from a maintainer.

For the one-time backfill, authenticate `gh` with access to the repository
or set `GH_TOKEN` or `GITHUB_TOKEN`, and preview the labels for all open
issues. An environment token takes precedence over the local `gh` login.
The script uses the [nightly reporter's](#nightly-failure-reports) GitHub
client for requests, pagination and API errors.

Explicit rate-limit rejections retry with one-minute waits within a
three-minute budget per operation, without an attempt-count limit. No retry
starts at or after the deadline; in-progress requests may finish after it.
Other write failures are not retried because the write may have succeeded.

```console
python scripts/label_issues.py --repository microsoft/nvx backfill
```

The preview makes no writes, including label creation. To apply it:

```console
python scripts/label_issues.py --repository microsoft/nvx backfill --apply
```

Both modes exclude pull requests; apply rechecks each issue and skips ones
that closed. GitHub failures stop the command with an error; earlier writes
are not rolled back. Do not repeat apply after manual corrections, since
it can re-add removed matching labels. On Windows, use
`scripts\label_issues.py` in these commands.

## Test changes

The [`test-changes.yml`](../.github/workflows/test-changes.yml) workflow flags
a pull request that modifies or removes an existing test asset, as
[Changes to existing tests](contribute.md#changes-to-existing-tests)
describes: it labels the pull request `tests-modified`, which the workflow
creates when the repository lacks it, and keeps one comment that lists the
changes, which a hidden marker at its start identifies. It runs when a pull
request to any branch, a stacked one included, is opened, reopened, pushed
to, marked ready for review, or retargeted, drafts included, and replaces a
run of the same pull request in progress. A run that finds no change to an
existing test removes the label and rewrites the comment, if there is one,
to say so; the label then blocks nothing, and `Required status check` does
not wait for the workflow. Its job summary lists every change, where the
comment, which GitHub limits to 65,536 characters, may cut a section short.

`pull_request_target` gives the job a token that can label and comment, for
pull requests from forks too, so the job never runs a pull request's code. It
runs the workflow and script of the default branch: `pull_request_target`
always runs that branch's workflow, and its checkout names that branch, with
every other fetched and without the token's credentials kept. It fetches the
pull request's commits as data, and
[`check_test_changes.py`](../scripts/check_test_changes.py) reads their files
from Git's objects: it parses Rust and Python without running them and
compares the merge base of the pull request's base branch and head with the
head. A head that moved on since the event exits, since the push starts
another run. The token can read the repository's contents and write pull
requests, with which GitHub labels and comments on them, but not issues.
The [nightly failure report](#nightly-failure-reports) and
[new issue labeling](#new-issue-labels) instead have `issues: write`
permission, which permits changing issues and their labels.
The manual agentic issue-fix workflow's native safe-output job also has
`issues: write`, as required by its PR handler; its AI job remains read-only
for repository resources.
A change to the workflow or to the script takes effect once it merges into
`dev`, and
the script itself counts as test policy, so a pull request that changes it is
flagged once it does.

Code scanning's `actions/untrusted-checkout/critical` query reports the fetch
of the pull request's commits as a checkout of untrusted code in a privileged
workflow, since it cannot tell that nothing runs them. That alert is
dismissed as a false positive, with the evidence in
[#1658](https://github.com/microsoft/nvx/issues/1658). Code scanning matches
a later result to the dismissed alert by a hash of the first lines of the
step that it reports, so a change that leaves those lines alone raises no new
alert, even one that makes the job run the pull request's code. The job's
tests guard it instead: the `WorkflowStepTests` of
[`test_test_changes.py`](../scripts/test_test_changes.py) run its steps as an
Ubuntu runner does, on local repositories and a pull request whose copies of
the job's scripts leave a mark when they run. They fail when the job runs
them, changes the work tree that its checkout left, runs an action other than
the checkout, no longer labels the pull request `tests-modified`, or uses a
setting that they do not model, such as another shell or working directory.
A change to those lines, or a move of the workflow, raises a new alert, which
needs the same review: dismiss only that alert, never the query or the
workflow.

The `quality` job checks the [test layout](contribute.md#test-layout) with
[`check_test_layout.py`](../scripts/check_test_layout.py), whose rules say
where tests live, which test hooks a production file may hold, and which the
flagging script shares to read Rust.

## Issue link

The [`issue-link.yml`](../.github/workflows/issue-link.yml) workflow checks
that a pull request references an issue of this repository, as
[Commits and pull requests](contribute.md#commits-and-pull-requests) asks. A
pull request is linked when GitHub links it to an issue of the repository, as
a closing keyword in the description of a pull request to the default branch,
or the Development sidebar, does, or when its description holds a keyword and
an issue: `close`, `closes`, `closed`, `fix`, `fixes`, `fixed`, `resolve`,
`resolves`, `resolved`, `Part of`, or `Refs`, in any case and with an
optional colon, then `#N`, `microsoft/nvx#N`, or the issue's URL, where `N` is
an issue, open or closed. The description counts whatever the base, so a
stacked pull request, to which a closing keyword links no issue, counts too,
and so do `Part of` and `Refs`, which never link one. A pull request's number,
a missing number, a bare `#N`, and another repository's issue do not count.
The script reads the description as GitHub renders it on the pull request's
page, through GitHub's
[Markdown API](https://docs.github.com/en/rest/markdown/markdown#render-a-markdown-document),
and only the text that GitHub shows counts: not a reference in an HTML
comment, such as the template's, in an attribute, such as a link's title, or
in code, inline, fenced, indented, or in `<pre>`, nor a keyword that code or
the end of a block, such as a paragraph, a list item, a heading, or a table
cell, separates from its number. A link counts by where it goes, and of its
text only a keyword that starts it: a link to an issue or a pull request on
GitHub, such as the link that GitHub makes of `#N`, as that keyword and
`OWNER/REPO#N`, so `[Part of #N]` linked to the issue counts and `[#N]`
linked to another repository's issue does not, and any other link as code
does. Such a link is `https://github.com/OWNER/REPO/issues/N` or
`.../pull/N`, whose scheme and host may take any case or be left out; a link
relative to the page counts as code does. In such a link, as in an issue's URL
that GitHub shows as text, nothing may follow `N` but a slash, a query, or a
fragment, and in text the punctuation that ends a sentence, so that no `..`
takes it elsewhere, and the text after a link does not extend `N`. It looks up
only the first 10 numbers that the description references, so a description
cannot make it call the API without bound, which is one more reason to
reference the issue on the first line.

It runs when a pull request to any branch, drafts included, is opened,
reopened, pushed to, edited, labelled, or unlabelled. The runs of one pull
request go one at a time, so that each reads what the run before it wrote,
since canceling a run would not cancel a write that GitHub had already
received; a newer waiting run replaces an older one, so the newest event's run
comes last. Its job has no condition, since a run whose job
a condition skipped would replace the result of the run before it. An
unlinked pull request gets the `needs-issue` label and one comment, which a
hidden marker at its start identifies, that says how to reference an issue,
and the check fails. Editing the description runs it again: a linked pull
request loses the label, and the comment, if there is one, says that it
passes. Pull requests by `dependabot[bot]` or `github-actions[bot]`, and those
labelled `no-issue`, which a maintainer applies to a pull request that needs
no issue, such as a release pin of the OpenVMM chain, are exempt; closed and
merged ones are left alone. The workflow creates either label when the
repository lacks it. `Required status check` does not wait for the workflow. A
GitHub API error fails the check. The script reads everything before its first
change, so an error while reading changes nothing, and the next run completes
the changes of a run that fails while writing. The job summary gives the
verdict and the numbers that the description references, never the
description.

As with [Test changes](#test-changes), `pull_request_target` gives the job a
token that can label and comment, for pull requests from forks too, so the
job runs the workflow and [`check_issue_link.py`](../scripts/check_issue_link.py)
of the default branch, whose checkout keeps no credentials, and never a pull
request's code. Only the pull request's number reaches the job; the script
reads the pull request, has GitHub render its description, and reads the
issues that GitHub links to it, the issues that its description names, and
its comments through the API. The token can read the
repository's contents and write pull requests, but not issues: reading an
issue of a public repository needs no permission. A change to the workflow or
to the script takes effect once it merges into `dev`.

## Code scanning

The [`codeql-analysis.yml`](../.github/workflows/codeql-analysis.yml) workflow
runs GitHub's CodeQL code scanning, which analyzes the GitHub Actions
workflows, the Python, and the Rust of the repository with CodeQL's default
query suite, without building them, on pull requests to `dev` once they are
ready for review, on pushes to it, on merge groups, daily at 10:00 UTC, and
on request. Its checkout leaves out the `openvmm` submodule. GitHub refuses
the results of a workflow while CodeQL's default setup is enabled, so the
repository's code security settings keep default setup disabled. Each
analysis uploads its results under the category of its language,
`/language:actions`, `/language:python`, or `/language:rust`, the categories
of the default setup that the workflow replaced, so the alerts that default
setup raised and their dismissals still match. Each analysis runs as an
`Analyze (actions)`, `Analyze (python)`, or `Analyze (rust)` check, and on a
pull request, the `CodeQL` check reports the new alerts in the code that the
pull request changes and links to every open alert of its branch. `Required
status check` does not wait for them. The repository's Security tab lists the
alerts, open and closed.

Review each alert, or each group of alerts with one cause, in an issue
labelled `area: security` that records the evidence, or report a
vulnerability privately instead, as [`SECURITY.md`](../SECURITY.md) requires.
Then fix the code, or dismiss the alert with the reason that fits,
`false positive`, `used in tests`, or `won't fix`, and a comment that sums up
the evidence and cites the issue, so that the alert itself records why. The
analysis runs no alert-suppression query, so a `codeql[RULE]` or `lgtm[RULE]`
comment in the code suppresses nothing, and renaming code only to escape a
query hides a result instead of recording its review.

A dismissal holds for one alert, on every branch. GitHub matches each result
of an analysis to an alert by its rule, the path of its file, and a hash of
the first 100 characters, other than spaces and tabs, from the start of the
flagged line, which usually reach into the next line; the line's number does
not count. Code that moves within its file keeps its alert, but renaming,
moving, or splitting the file, or editing the hashed characters, gives the
result a new, open alert, while the dismissed one stays dismissed and matches
nothing. A pull request that does so raises the new alerts on its branch,
among the open alerts that its `CodeQL` check links to, and they keep their
numbers when it merges. Dismiss each one there whose original review still
holds for the code as changed, with the original reason and a comment that
cites the original issue and alert. Triage one whose review no longer holds as
a new alert, and dismiss one that reaches `dev` open the same way.

## crates.io releases

A scheduled or manually dispatched full run of `dev` publishes the
[`nvx` crate](../nvx/README.md) to crates.io once every job of the run but
`Persist performance baselines`, which runs apart, has passed, which
`Required status check` confirms. Two jobs on GitHub-hosted
Ubuntu runners, whose checkouts have the LF line endings of the commit, run
[`publish_nvx_crate.py`](../scripts/publish_nvx_crate.py): `crate-package`,
`Package nvx crate`, waits for that check, and `crate-release`,
`Publish nvx crate`, waits for `crate-package`. Pushes, pull requests, and
merge groups never publish the crate; a `dev` push publishes its development
release instead (see
[Development release publication](#development-release-publication)). `nvx` is
the only crate that NVX publishes: NVX's own programs, such as the `nvx`
CLI, nvx-init, and the other guest binaries, are binaries of that package, not
crates of their own. A run publishes a new version only when `nvx/`
differs from the directory from which the newest version on crates.io was
packed, in the commit from which it was packed, both of which that version's
`.cargo_vcs_info.json` records. That directory follows the crate when it
moves: `0.1.0-alpha.20` was packed from `nvx-rs/`, before the crate moved to
`nvx/`, so the first run after the move compares `nvx/` with the `nvx-rs/` of
that version's commit. `Package nvx crate` fails when the commit holds no such
directory. A night without changes to the crate publishes nothing, and
neither does a run of a commit that the newest version's commit already
contains, such as a rerun of an older nightly run. Such a run skips
`Publish nvx crate`.

The versions are pre-releases of the `0.2.0-alpha` series, such as
`0.2.0-alpha.2`, since the breaking release `0.2.0-alpha.1` that the
[changelog](../CHANGELOG.md) records, and of the `0.1.0-alpha` series before
it. A run takes the number after the highest that crates.io has in the series
that `nvx/Cargo.toml` declares, yanked versions included, since crates.io
never reuses a version, and at least the declared number, so the declared
version is the floor: a pull request changes it only to start another series,
as [The nvx crate](distribution.md#the-nvx-crate) describes. `Package nvx crate`
fails rather than publish a version that would sort below the newest one on
crates.io. When the number differs from the declared one, each job gives only
its own checkout the new version, in `nvx/Cargo.toml` and in `nvx`'s entry
in `nvx/Cargo.lock`. The package's `.cargo_vcs_info.json` then records the
run's commit as dirty, and its `Cargo.toml.orig` and `Cargo.lock` differ from
the commit's files in the version alone.

`Package nvx crate` checks the package that `cargo package --locked` packs:

- Its `.cargo_vcs_info.json` records the run's commit, `nvx` as the path,
  and a dirty checkout exactly when the job rewrote the version.
- The job compares each packaged file directly with the bytes of its committed
  Git blob, accounting for the rewritten version. This catches changes such as
  CRLF conversion. The two files Cargo generates, `Cargo.toml` and
  `.cargo_vcs_info.json`, are checked separately and must hold no CR either.
- It holds the license, the readme, and the snapshots of the public API, with
  which its users check the API that it promises. The `nvx` job, which
  `Required status check` requires, checked them against the API of the run's
  commit, and that its hidden items are one `main` per binary (see
  [Rust crates](#rust-crates)).
- Its files build with every feature, as a dependent's build does.
- From the job's work directory, `$RUNNER_TEMP/nvx-crate`, outside the
  checkout, `cargo install --locked --path` installs `nvx-ingress` from its
  files with `--no-default-features --features guest --profile guest`, as a
  user installs the guest tools from the published crate. The installed
  program's test mode then reads a snapshot of the socket tables that holds no
  socket, and must print one scan that announces no listener.

The job outputs the version and the package's SHA-256. Its builds run the
build scripts and procedural macros of the crate's dependencies, so it holds
no right to publish. `Publish nvx crate` builds nothing: it decides again
whether crates.io needs the version, packs the crate again, and checks that
the package holds the commit's files and the very bytes that
`Package nvx crate` built. Only then does it authenticate with crates.io,
publish the package, wait until the crates.io index lists the version, and
download it, which must hold the same bytes. A rerun of either job after the
upload checks the published package instead of publishing again. The job
summaries name the version, or the reason why the run published nothing, and
the run's `crates-io` deployment links the version. One `Publish nvx crate`
job runs at a time. One that finds its version taken by another commit fails
rather than publish the next number, which its package job did not build, and
the next nightly run publishes that number.

crates.io trusted publishing issues the token of the publish step for the
OpenID Connect token of a `ci.yml` job in the `crates-io` environment, which
only `dev` may deploy to, so the repository stores no registry token.
`Publish nvx crate` alone deploys to that environment, and only its publish
step sees the registry token, which the
[authentication action](https://github.com/rust-lang/crates-io-auth-action)
revokes when the job ends. The agentic smoke and manual issue-fix workflows'
generated activation and conclusion jobs may also request identity tokens,
but do not use that environment or receive registry credentials.
To set publication up, once:

1. A crate owner adds a trusted publisher in the settings of the `nvx` crate
   on crates.io: GitHub, owner `microsoft`, repository `nvx`, workflow
   `ci.yml`, and environment `crates-io`.
2. A repository administrator creates the `crates-io` environment and limits
   its deployment branches to `dev`, with no required reviewers, since
   nightly runs are unattended. GitHub creates a missing environment without
   protection rules when a job first deploys to it, so create it first.

A failure of either job in a nightly run opens the
[nightly failure report](#nightly-failure-reports) like any job's failure. A
declared version behind crates.io needs a pull request that declares a newer
series. A newest version that records no commit, or one that the checkout
lacks, stops publication until a crate owner publishes the next version by
hand, as [The nvx crate](distribution.md#the-nvx-crate) describes. To publish
a change without waiting for the nightly run, dispatch the CI workflow on
`dev`.

## Host qualification

`python3 scripts/nvx.py doctor --backend <kvm|mshv|whp>` qualifies a host for
the [time ABI](design/3.2-clock-and-time.md). It runs checks H1 to H7
in order, prints one `NVX-DOCTOR: check=<id> status=<pass|fail> detail="..."`
line per check, and exits with status 1 if any check fails. `--checks` selects
a subset, and `--summary` appends a Markdown table with the CPU generation,
profile, rates, and skew metrics to a file such as `$GITHUB_STEP_SUMMARY`. H4
and H6 run on long qualification schedules, which take about three
minutes; `--ci-schedule` selects CI's short ones. A failure that matches a time
ABI failure code starts its detail with the code in brackets, for example
`[E_PROFILE_HOST_UNKNOWN]`. A check that passes with a warning starts its
detail with `warning:`, and the summary and, in GitHub Actions, a
`::warning::` annotation repeat the warning. A check fails, and never passes,
when it can't read a fact it gates on: missing or unrecognized tool output
fails it, and an error in one check fails only that check. Only evidence
fields, such as the microcode and the invariant-TSC flags, may read `unknown`.

| Check | Implementation |
| --- | --- |
| H1 | `/dev/kvm` or `/dev/mshv` is readable and writable, and a KVM host has no `/dev/mshv`; on Windows, `WHvGetCapability` reports a hypervisor |
| H2 | Vendor, family, model, stepping, microcode, and OS build from `/proc/cpuinfo` or the Windows registry. Then `openvmm --hypervisor <backend> --cpu-fingerprint <path>` writes the host's CPU fingerprint (by default `nvx-cpu-fingerprint-<backend>.json` in the probe directory; `--cpu-fingerprint` overrides it), checks it against the pinned profile that `auto` selects from OpenVMM's catalog, the latest revision of the generation's profile, which every backend shares, and prints one `NVX-CPU-PROFILE:` line. The check never falls back to a host profile, so a CPU on which `auto` falls back fails H2. H2 reports the generation and the profile from that line, so a profile that an OpenVMM pin adds qualifies its hosts without an NVX change. H2 requires exit status 0, `status=pass`, the same backend, and a catalog profile of the reported generation, reports the profile and surface digests, and otherwise fails with OpenVMM's code, for example `[E_PROFILE_HOST_UNKNOWN]` on a CPU that no profile serves or `[E_PROFILE_UNSUPPORTED]` naming every unsupported CPUID bit. On MSHV and WHP, OpenVMM checks the entries outside the profile on a probe partition configured from the profile, as a cold boot does. With `--no-openvmm`, H2 maps the host with NVX's copy of the catalog instead: `skylake-sp` (6/85, steppings 0 to 4, `intel.skylake-sp.v1`), `icelake-sp` (6/106, `intel.icelake-sp.v1`), `emeraldrapids` (6/207, `intel.emeraldrapids.v1`), `graniterapids` (6/173, `intel.graniterapids.v1`), `alderlake` (6/151 and 6/154, `intel.alderlake.v2`), `milan` (AMD 25/1, `amd.milan.v1`), `genoa` (AMD 25/17, `amd.genoa.v2`), or `turin` (AMD 26/2, `amd.turin.v2`). Any other CPU, including Cascade Lake and Cooper Lake, fails with `E_PROFILE_HOST_UNKNOWN`. A unit test keeps the copy, which records the latest revision of each generation's profile, equal to the profiles of the OpenVMM submodule's pinned revision, which it reads from the gitlink's commit, so the NVX CLI jobs validate the CLI after they check out OpenVMM. The host OS's invariant-TSC flags (`constant_tsc nonstop_tsc`, or the CPUID bit on Windows) are recorded as evidence and never fail the check, because they don't decide what a guest observes: Azure WHP hosts show the CPUID bit but cannot offer invariant TSC to partitions, and their guests measure tens of nanoseconds of skew |
| H3 | `openvmm --x-time-abi-verify` builds the partition of the time ABI and runs its preflight without running the guest. Its `NVX-TIME-ABI-VERIFY:` line must report `status=ok` for the backend, `mode=reference-time`, a plausible `tsc_hz`, the partition's TSC rate, which on MSHV and WHP is the hypervisor's, the backend's `lapic_hz`, and a `cpu_profile` that is a catalog profile, `<vendor>.<generation>.v<revision>` of any generation but a host profile's `host`, which rejects the host profile that `auto` falls back to on a CPU that no built-in profile serves, and, when H2 runs too, a revision of the profile H2 names. A failed preflight reports OpenVMM's code, for example `[E_REFTIME_CLOCK_UNSTABLE]` on a KVM host whose clock is not TSC-stable |
| H4 | Host UTC against reference time, which the guest's clock counts. H4 takes samples of the TSC against the host's monotonic clocks, with sleeps between them so the host's CPUs idle: 13 samples 10 s apart, or 3 samples 1 s apart with `--ci-schedule`. Each sample reads the TSC between two reads of a clock, keeping the tightest of 64 brackets; its uncertainty is half the bracket plus half the clock's resolution. A clock that returns the same value to consecutive reads is coarser than one read, so the probe takes its smallest step as its resolution: Hyper-V's reference TSC page advances the Linux clocks in 100 ns steps although `clock_getres` reports 1 ns. The interval stability is judged against a clock that time synchronization never steers, `CLOCK_MONOTONIC_RAW` on Linux and `QueryPerformanceCounter` on Windows: every interval between consecutive samples must be conclusive within 0.25 ppm, and the interval rates must agree within 1 ppm. chrony's frequency updates move `CLOCK_MONOTONIC`'s rate by up to several ppm between seconds on the Azure runners, which says nothing about the TSC. The rate of the TSC against host UTC over the whole window then gives how fast host UTC runs against reference time, the correction that the guest's clock holds to follow host UTC: the TSC's rate against reference time over its rate against host UTC, less one, which depends on what reference time counts. On KVM, reference time counts KVM's clock, which follows `CLOCK_MONOTONIC_RAW`, so H4 bounds the host's clock correction, with the TSC's rate against `CLOCK_MONOTONIC_RAW`, which needs no H3. On MSHV and WHP, reference time counts the TSC at the hypervisor's rate, so H4 bounds it with the `tsc_hz` that H3 reports, when H3 runs in the same invocation. H4 reports the deviation to 0.001 ppm, and it must lie within 500 ppm, the limit of the frequency correction with which the guest's [wall-clock discipline](design/3.2-clock-and-time.md#3210-guest-obligations) follows host UTC, all of which the host's correction may use, since reference time needs no restore tolerance. Beyond the limit the guest doesn't fail: its offset grows to 128 ms, and the discipline steps its clock and counts a discontinuity. The limit doesn't bound the error of the host's clock alone, as the time ABI v1's 100 ppm bounded the TSC's, because no run can tell that error from the wander of the host's reference clock: on `azure-intel-mshv-1`, chronyd's estimate ranged from +2.5 to +189.3 ppm within a day while the TSC held its rate (#1008). Above that old bound, H4 passes with a warning that says how much of the limit the host's correction uses, and that one run can't tell the host clock's error from its reference's wander. H4 also requires the host to publish a synchronized clock correction, read as OpenVMM reads it for every [time sample](design/3.2-clock-and-time.md#329-time-samples): on Linux, `adjtimex` reports neither `STA_UNSYNC` nor `STA_CLOCKERR`; on Windows, `GetSystemTimeAdjustmentPrecise` reports that a time service adjusts the clock. H4 records the status, correction, and host UTC's maximum error; on Linux, the correction's direct reading is evidence, while the independent rate limit above qualifies the combined rate that the guest must follow. On Linux with a synchronized chronyd, that rate is the rate against `CLOCK_MONOTONIC_RAW` corrected by the frequency that chronyd estimates from its whole sample history, as `chronyc -c tracking` reports it, and every rate within chronyd's skew of that estimate must lie within the limit. The reference's wander can move the estimate and its skew within seconds, so when that range straddles the limit, H4 re-reads the estimate every 2 s for up to 60 s and uses the first whose range lies wholly within or wholly beyond the limit, with the same samples, since only the estimate changes; a range that straddles the limit throughout fails as inconclusive. The rate against `CLOCK_MONOTONIC` is evidence only, because it also carries the slew with which chronyd removes its current offset, which reaches hundreds of ppm for seconds after the host's clock jumps (#768). Without chronyd's estimate, on a Linux host whose kernel PLL another time service drives, such as systemd-timesyncd or ntpd, and which `adjtimex` reports synchronized, the rate is the rate against `CLOCK_MONOTONIC_RAW` corrected by the PLL's frequency, `adjtimex`'s frequency with its tick's, which the PLL keeps apart from the offsets that it slews; H4 never reads it with chronyd, which keeps the PLL off and slews through that frequency. Otherwise the rate is measured against `CLOCK_MONOTONIC` on Linux, and the detail says why neither estimate is available. On Windows, it is measured against `QueryPerformanceCounter`, which no time service steers, corrected by the adjustment that `GetSystemTimeAdjustmentPrecise` reports and OpenVMM publishes as the host's correction: Windows reports no frequency estimate apart from that adjustment, which also carries the time service's slew of its offset. On Linux, H4 also reports as evidence the average correction since boot, the rate of `CLOCK_MONOTONIC_RAW` against `CLOCK_MONOTONIC` over the uptime, and the deviation that it gives: both clocks exclude suspend, and after a small offset at boot only the time service's gradual adjustments separate them, so the average smooths the reference's wander out without saved state, but slews just after boot or a live migration bias it, so H4 doesn't gate on it. A Linux host's clocksource is recorded as evidence |
| H5 | Pinned-thread ping-pong rounds over every pair of host CPUs; `max_abs_offset_ns` is at most 1,000, the measurement is conclusive, and no pair stalls |
| H6 | A microVM with the largest supported vCPU count up to 8 reports a valid `NVX-TIME-ABI` boot line through `nvx-time status` and runs `nvx-time-probe warp --clock reference` over every CPU pair five times, on the reference TSC page that its clocks read, with all vCPUs halted for 0.1, 1, 5, and 1 s between the runs, so that a host without an invariant TSC corrects the guest TSC as idle host CPUs wake (#265); then a 1-vCPU microVM runs it once. Every run stays within 1,000 ns. `--ci-schedule` runs CI's schedule instead: two runs 1 s apart |
| H7 | `adjtimex` reports no `STA_UNSYNC` and no `TIME_ERROR` on Linux; `w32tm /query /status` names a synchronized source on Windows. When H7 can't read either, its detail starts with `cannot verify host UTC synchronization`: `adjtimex` fails or reports a clock state Linux doesn't define, or `w32tm` fails or prints no English `Source` and `Leap Indicator` lines, as in a Windows display language other than English |

H2, H4, and H5 use a dependency-free host probe,
[`host_time_probe.rs`](../scripts/nvx_tools/host_time_probe.rs), which the
doctor builds with `rustc` once per source version into
`$RUNNER_TOOL_CACHE/nvx-host-time-probe` (or `build/host-time-probe` outside
CI). H2's profile check, H3, and H6 need the OpenVMM binary, and H3 and H6
also need the guest artifacts; `--openvmm`, `--kernel`, and `--initrd`
override their default build paths. `--no-openvmm` qualifies a host without
OpenVMM: H2 then checks the CPU identity and generation only, and H3 and H6
cannot run.

The doctor gates on measured properties, alike on every backend: the guest
warp probe at 1 µs with its idle gaps (H6), the TSC rate's stability and host
UTC's rate against reference time (H4), and the CPU profile and the time ABI's
preflight (H2 and H3). The host OS's invariant-TSC flags and clocksource
are evidence only, in the doctor and in CI. In CI, `validate-runner` runs the
cheap host-level checks H1, H2, and H4 in every job that uses it, on the short
`--ci-schedule`. The microVM and platform jobs run it after downloading
OpenVMM and the guest artifacts and add H2's CPU profile check and H3, so that
on MSHV and WHP H4 also compares the measured rate with the hypervisor's TSC
rate; the other jobs pass `--no-openvmm`. The guest warp probe needs a time ABI boot: the
platform jobs add H6 on CI's schedule before their benchmarks, and the microVM
boot and restore scenarios run CI's warp schedule after every boot and restore
and assert its verdict. H5 and H7 remain available for interactive
qualification.

## Rust toolchain

[`rust-toolchain.toml`](../rust-toolchain.toml) pins the exact Rust release
that builds OpenVMM, its test guests, the `nvx` crate, and the
host tools that NVX compiles, such as the doctor's time probe and the Windows
curl shim. Rustup applies the file to every `cargo` and `rustc` run in the
checkout, including in the `openvmm` submodule, and `test-openvmm` also exports
the release as `RUSTUP_TOOLCHAIN` because flowey can run Cargo outside the
checkout. The pin is an exact release rather than `stable`, so runners
provisioned at different times build with the same compiler (#402). Rust 1.99.0
cannot link OpenVMM's `guest_test_uefi`, failing with `undefined symbol: wcslen`
([rust-lang/rust#163614](https://github.com/rust-lang/rust/issues/163614)).

Self-hosted runners keep the release in a trusted `RUSTUP_HOME` that jobs
cannot modify, so the [runner setup scripts](../scripts/setup/README.md#rust-toolchain)
install it with its OpenVMM targets and its `llvm-tools` component.
`validate-runner` disables rustup's
automatic installation and fails a job before it builds anything when its runner
lacks the release, naming the setup script to rerun. The OpenVMM binary cache
key includes a hash of the file, so a new release rebuilds OpenVMM, and a change
to the file runs the NVX microVM tests and the platform jobs.

To move the pin, first confirm that `guest_test_uefi` links with the new
release:

```bash
rustup toolchain install RELEASE --profile minimal --target x86_64-unknown-uefi
cd openvmm
cargo +RELEASE build -p guest_test_uefi --target x86_64-unknown-uefi --profile release
```

Then change the release in `rust-toolchain.toml`,
`OpenVMMBuildConstants.RUST_TOOLCHAIN`, and `rust.toolchain` in the
[setup tool manifest](../scripts/setup/README.md#tool-versions), which the
setup scripts and the Specula runner setup read, together; a test in
[test_nvx_ci_setup.py](../scripts/test_nvx_ci_setup.py) fails while they differ.
Update every self-hosted runner as the setup guide describes before the change
merges.

## Action references

The workflows and composite actions under `.github/` name each remote action,
any whose reference does not start with `./`, by the full-length commit SHA of
one of its releases, followed by a comment that names that release exactly:

```yaml
uses: actions/checkout@fbc6f3992d24b796d5a048ff273f7fcc4a7b6c09 # v5.1.0
```

A tag, such as `v5`, or a branch is a pointer that whoever controls the
action's repository can move, and every job that names it then runs the new
commit, with the job's credentials and on its runner, the self-hosted ones
included. A commit SHA is the only reference that nobody can move (#1664).
The comment names the release, `vX.Y.Z`, never a major tag such as `v5`, which
names no fixed commit. Local actions, `./.github/actions/NAME` and
`./.github/workflows/NAME.yml`, come from the checkout itself and keep their
paths. A test in [test_nvx_ci_setup.py](../scripts/test_nvx_ci_setup.py)
fails on a remote reference in any
other form, and another reads the release from the comment to keep
`actions/upload-artifact` and `actions/download-artifact` at releases that run
on Node 24.

To pin a release, or to move a pin to another one, resolve the commit of the
release's tag in the action's own repository, `OWNER/REPO`, the first two
components of the reference's path, such as `actions/cache` for
`actions/cache/restore`:

```bash
gh api repos/OWNER/REPO/commits/vX.Y.Z --jq .sha
git ls-remote --tags https://github.com/OWNER/REPO vX.Y.Z 'vX.Y.Z^{}'
```

Both must name the same commit: `ls-remote` prints the tag, and for an
annotated tag also its commit, on the line that ends in `^{}`. Take the SHA from
the tag in that repository, never from a fork or a commit page alone, because
GitHub also runs an action at a commit that exists only in a fork of its
repository. Before you move a pin, read the release notes and the changes
between the two commits, `https://github.com/OWNER/REPO/compare/OLD...NEW`, and
change the SHA and the comment of each reference that moves together.

Dependabot proposes action updates using these pins. The contributor guide
describes its [schedule, limits, and review process](contribute.md#dependency-updates).

## Agentic workflows

The [tool manifest](../scripts/setup/tool-versions.conf) pins `gh_aw.version`,
the [GitHub Agentic Workflows](https://github.github.com/gh-aw/) compiler.
The [quality action](../.github/actions/check-quality/action.yml) installs that
release and runs [check_agentic_workflows.py](../scripts/check_agentic_workflows.py).
This is compilation only: it neither calls an AI engine nor dispatches a
workflow, and needs no engine credential or additional workflow permissions.

Install the pinned extension locally with GitHub CLI authenticated:

```bash
version=$(sed -n 's/^gh_aw\.version=//p' scripts/setup/tool-versions.conf)
gh extension install github/gh-aw --pin "v${version}"
```

If another release is installed, remove it with `gh extension remove aw`,
then install the pinned release. The check fails on a compiler version that
does not match the manifest; local gates do not install or replace extensions.

Keep executable workflow sources in `.github/workflows/*.md`, with their
generated `.lock.yml` files next to them. Shared imports belong below
`.github/workflows/shared/`, not among executable sources. Regenerate with:

```bash
gh aw compile --strict --no-check-update --no-logo --action-mode action \
  --schedule-seed microsoft/nvx --dir .github/workflows --purge
python3 scripts/check_agentic_workflows.py
```

The check invokes the same native compiler in a temporary snapshot of the
working files, including untracked files that Git does not ignore. It compares
the workflow locks and `.github/aw/actions-lock.json` with the checkout and
fails for changed, missing, or orphaned generated files, without rewriting the
working tree. With no executable sources, it verifies the tool version and
reports that there is nothing to compile; leftover generated files still fail.
The `agentic-workflows` local gate selects this check when its script, the tool
manifest, or files under `.github/` change.

Update the compiler through the manifest, reinstall it, and regenerate all
locks in the same change. For Dependabot action updates in generated files,
use `gh aw upgrade` to refresh the compiler's action lock, review its changes,
and recompile with the command above; do not retain hand edits to generated
YAML. That command can also upgrade the extension and workflow sources, so
keep the manifest aligned with the reviewed compiler release. For actions
declared in a source workflow, update that source before recompiling. Review
the resulting SHA pins and release comments under
[Action references](#action-references).
The existing permission and action-pin tests apply to generated workflows
without exemptions.

### Shared configuration

The imports in [workflows/shared](../.github/workflows/shared/) have no
triggers and produce no executable workflows of their own:

| Import | Purpose |
| --- | --- |
| [environment.md](../.github/workflows/shared/environment.md) | Shared runner setup, repository and OpenVMM preflight, KVM access checks, and a sixty-minute agent job timeout |
| [maintenance.md](../.github/workflows/shared/maintenance.md) | Common instructions for duplicate investigation, validation, private vulnerability reporting, and bounded work |
| [issues.md](../.github/workflows/shared/issues.md) | One issue with explicit labels, title deduplication, and native failure reporting |
| [assignment.md](../.github/workflows/shared/assignment.md) | One assignment to an explicitly allowed user, restricted by the workflow's issue labels |
| [pull-requests.md](../.github/workflows/shared/pull-requests.md) | One signed Ready pull request to `dev`, restricted to explicitly allowed files, with protected files blocked |
| [issue-fix.md](../.github/workflows/shared/issue-fix.md) | Explicit unattended skill mode, selected-issue preparation, validation, and maintainer handoff |

Import only the capabilities the workflow needs. The smoke workflow imports
only the environment; it does not inherit the maintenance instructions,
assignment, pull-request creation, or automatic issue reporting.

For example, a future maintenance workflow can select the output imports
below. This fragment is not an executable workflow or authorization to
enable one:

```yaml
imports:
  - shared/environment.md
  - shared/maintenance.md
  - uses: shared/issues.md
    with:
      labels: [code-quality, "area: nvx"]
  - uses: shared/pull-requests.md
    with:
      allowed-files: ["nvx/src/**"]
```

Pass nonempty, reviewed lists: labels must identify the workflow's work,
assignment requires explicit `users` and `labels`, and the PR file allowlist
must exclude `openvmm/`, `data/`, and unrelated paths. The quality gate
checks the compiler-expanded restrictions, including nested imports, and
rejects empty effective file, user, and label scopes. PR allowlist patterns
must start with a literal root file or directory other than `openvmm` or
`data`; broad root globs and parent-directory traversal are rejected. The
assignment handler requires those labels on its target, but labels are
not proof that an issue belongs to the current run. The shared instructions
restrict which matching issues the agent may select. Duplicate investigation
also relies on the agent: the native exact-title check is supplementary and
does not replace searching closed work, related PRs, and workflow branches.
Issue types are left to maintainers for now. Automatic type changes are not
enabled because title deduplication can map a new issue's temporary reference
to an existing issue, which must not be retyped as a side effect.

The quality gate also compiles a temporary representative workflow that uses
all shared imports and checks its generated output restrictions and job
permissions. This fixture exists only in the gate's temporary checkout; it
is never committed as an executable workflow or dispatched.

The pinned compiler does not import top-level `timeout-minutes`, `max-turns`,
`max-ai-credits`, or `concurrency`. Declare these in each executable source
when needed. Policy tests cap agent execution at thirty minutes. The issue-fix
workflow omits `max-turns` and sets agent and threat-detection `max-ai-credits`
to `-1`, the compiler's unlimited-credit setting. Omitting the credit settings
would select the compiler's default caps instead. A repository-level
`GH_AW_DEFAULT_MAX_TURNS` can still impose a turn cap; leave it unset for
timeout-only resource limits. Service quotas and normal failure checks still
apply. The smoke workflow keeps its smaller turn and credit limits.
Use a unique
concurrency group equal to the workflow source's stem, with
`cancel-in-progress: false`, so a new run does not interrupt earlier work.
Keep the compiler's `job-discriminator: ${{ github.run_id }}` when needed
for manual dispatch; do not put the run ID in the workflow concurrency group.
Threat detection remains enabled with its own job timeout.

The PR import caps a patch at 128 KB and twenty files, leaving headroom below
the historical 512-KB signed-push limit for encoding and metadata. These are
conservative input limits, not a guarantee about the final API payload.
Oversized changes must be reduced or left for a human, not retried with
unsigned commits. Ready status does not authorize merging or bypass review.
The output rejects changes outside its reviewed file allowlist, including
the `openvmm` gitlink, anything under `openvmm/`, and `data/`. It does not strip
files from a validated patch: filtering in the pinned transport replaces
commit messages and loses the identifying trailers used for resuming work.
The quality gate rejects file-exclusion overrides and allowlists that could
admit OpenVMM or baseline data. PR outputs require a successful agent job,
including its final validation steps, before publication.

Permissions, triggers, the `microsoft/nvx` and `dev` execution guards, network
access, and tools remain explicit in each executable workflow. Imported
permissions are validated rather than automatically granted; network
allowlists from multiple imports are combined. Do not collect every future
agent's domains or permissions into a broad shared default. The existing
shared setup runs outside the agent firewall, while commands executed by
the AI remain subject to its network policy.

### Operations and remaining integration

Future issue-producing workflows use gh-aw's native failure reporting.
The pinned runtime can reuse matching open failure reports, but does not
promise one issue per workflow across all different failure causes.
Native reporting can grant `issues: write` to activation. With PR outputs,
the compiler also grants repository-write permissions to conclusion and
safe-output jobs; the AI job remains read-only for repository resources.
Do not add an independent reporting service just to normalize that count.
The shared instructions stop repeated requests after a rate limit and
preserve the reason; they cannot guarantee that an engine-side HTTP 429
becomes a green or skipped Actions run. Read the actual failure diagnostics
rather than treating authentication or policy errors as expected rate limits.
The staged smoke workflow deliberately leaves issue reporting disabled.

Use the Actions page or `gh run list --workflow WORKFLOW.lock.yml` to find
runs, and `gh run view RUN_ID --log-failed` for failure logs. Read the run's
summaries and available usage diagnostics for outcomes and consumed AI
credits; configured limits are ceilings, not measured cost. Include threat
detection when assessing inference usage. Pause one workflow with
`gh workflow disable WORKFLOW.lock.yml`.

### Manual staged smoke test

[`agentic-smoke.md`](../.github/workflows/agentic-smoke.md) and its
[compiled workflow](../.github/workflows/agentic-smoke.lock.yml) exercise the
shared agent setup, repository preflight, organization-billed Copilot inference,
the gh-aw firewall, and an issue preview without creating an actual issue.
There is no schedule or
pull-request trigger. Execution is restricted to `microsoft/nvx` on `dev`, one
run at a time.

The permission test permits `id-token: write` only for `ci.yml:crate-release`
and the smoke workflow's generated `activation` and `conclusion` jobs.
It still reserves all deployment environments for the crate-release job.
Neither the AI agent nor the safe-output job receives identity-token permission.
The agent and threat detector use `copilot-requests: write` for confirmed
organization-billed inference; no `COPILOT_GITHUB_TOKEN` secret needs
provisioning. No job in this workflow receives repository-write permission.

Run manually from the Actions page.

Preflight requires shared setup to report completion; otherwise it fails
with the setup status and failed step IDs. It checks the origin, fetches
`dev`, runs `nvx.py verify`, verifies the
checked-out OpenVMM pin, and opens `/dev/kvm` read/write and checks that
`KVM_GET_API_VERSION` returns the supported version, 12; it does not boot a VM.
Shared setup runs on the host outside gh-aw's firewall. The agent's
direct network allowlist is empty; inference uses gh-aw's managed proxy.
The only authored shell tool reads the preflight result. The agent has five
turns and ten minutes of execution; its job has sixty minutes to include
environment preparation. Agent and threat-detection credit budgets are
declared in the workflow source. Threat detection has a ten-minute job timeout.

Acceptance requires both the `NVX-SMOKE-PREFLIGHT-OK` summary and a staged
issue preview titled `NVX agentic smoke preview` containing that preflight
result and `NVX-SMOKE-AUTH-OK`. Check the generated safe-output job's summary
and firewall logs, not just the workflow's green status: a noop or incomplete
response does not satisfy the smoke test. Threat detection remains enabled;
automatic issue reporting is disabled. The preview creates no issue, pull
request, branch, code change, or package release. Actions logs, summaries,
diagnostic artifacts, and billed inference usage remain.

The workflow is not dispatched by compilation or unit tests.
This does not test correctness of future
agent changes or how agent-created pull requests start CI. Pause the smoke
workflow with `gh workflow disable agentic-smoke.lock.yml`.

### Manual issue-to-PR trial

[`agentic-fix-issue.md`](../.github/workflows/agentic-fix-issue.md) and its
[compiled workflow](../.github/workflows/agentic-fix-issue.lock.yml) handle
one existing `Task` or `Bug`. It is available for manual dispatch on `dev`
without a custom enable variable, opt-in label, or CI-trigger secret. It does
not run automatically on merge, discover issues on a schedule, or repair
CI/review feedback.

GitHub settings must permit the Actions token to create pull requests.
An issue number is optional: supply one to select that issue, or leave it
empty for automatic selection. Preparation lists open Tasks and Bugs,
oldest first, prioritizing issues with this workflow's preserved branches.
The agent considers them in that order and skips issues with an existing
open or closed PR, duplicates, work outside the allowed paths, and work
requiring human decisions or more validation than the run can provide.
It chooses the first suitable issue, or reports no work when none qualifies.
Both explicit preparation and automatic selection check PR references and
manual Development-sidebar links, including links to closed or merged PRs.
API failures are reported as incomplete work, never as an empty search.
Suspected vulnerabilities receive only a neutral private-review handoff:
issue context and execution diagnostics may be public.

CI uses GitHub's native approval mechanism, with the default Actions token
and no extra CI-trigger credential. GitHub documents that `opened`,
`synchronize`, and `reopened` PR events caused by that token create workflow
runs awaiting approval. A maintainer with write access selects
**Approve workflows to run** on the PR, then verifies normal CI on the
actual PR head. See [Triggering a workflow](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/trigger-a-workflow).
If those runs are absent, hand off to a maintainer to inspect repository
policy; do not treat a missing check as passing or dispatch a substitute full
CI run. Never merge an unvalidated PR.
Native handlers retain their generated permissions: repository writes are
confined to safe-output and conclusion jobs; identity tokens remain confined
to activation and conclusion, with no publishing environment or registry
credential.

On the Actions page select **Agentic issue fix**, choose `dev`, and optionally
enter an issue number. Leave the reserved caller-context input empty.
Alternatively, let the agent select an issue:

```bash
gh workflow run agentic-fix-issue.lock.yml --ref dev
```

Or select one explicitly:

```bash
gh workflow run agentic-fix-issue.lock.yml --ref dev -f issue=NUMBER
```

For a pre-merge trial, the same workflow also accepts dispatches from branches
under `agentic-test/`, with an explicit issue number:

```bash
gh workflow run agentic-fix-issue.lock.yml --ref agentic-test/dec17 -f issue=NUMBER
```

Push the branch first. The workflow and imported procedure come from that
dispatched revision. Preparation saves its Python tooling outside the checkout,
then prepares the issue patch from the fetched `dev`, so the resulting PR
does not include the trial branch's implementation commits. The trial refuses
a different OpenVMM pin, a dirty checkout, or a checkout that does not match
the dispatched revision. Agent helper commands use `NVX_AGENTIC_HELPER`;
validation of the issue change uses the saved candidate's tools. Publication
still targets `dev` with the same permissions, validation, and path restrictions.
This is a live run, not a dry run.

Agentic workflows ask setup to create its Python virtual environment in
`/tmp/gh-aw/agent/nvx-python`, alongside the agent's other shared files.
Other setup callers retain the default `~/.venv/nvx` location.
The issue-fix workflow selects the executable that setup returns and checks
its packages again inside the agent runtime before issue work;
the agent uses `NVX_AGENTIC_PYTHON` and puts its directory first on `PATH`
when running validation. Explicit issues are already prepared before the
agent starts; only automatic selection calls preparation again.
Validation logs use a separately prepared directory,
`NVX_AGENTIC_VALIDATION_DIR` (`/tmp/gh-aw/nvx-validation`), outside the runtime's
`/tmp/gh-aw/agent` directory. At startup, the agent writes a small log there
to check access before issue work. Validation output is retained in the
`nvx-validation` artifact even for incomplete runs.
The final patch-scope check uses the runner's `/usr/bin/python3 -S`, without
third-party packages: artifact sanitization removes virtual-environment
symlinks before that check runs.
For subprocess errors that hide their captured output,
the agent reruns only the affected unittest methods through
`scripts/unittest_diagnostics.py`. This
prints captured stdout/stderr without changing the original gate result,
test selection, or publication requirements.
The agent runs focused development checks and lists the required local gates.
After a candidate PR request and successful threat detection, a separate
**Validate issue candidate** job restores the framework's native saved
candidate on a fresh GitHub-hosted Ubuntu runner. It checks the candidate's
scope and OpenVMM pin, then builds the CLI and runs every selected local gate
against the candidate's actual base. It does not inherit the agent's Git
policy or container filesystem, relax Git safeguards, or change the tests.
The validation job has only read permission for repository contents, no
publishing credentials, and no persisted checkout credential.
Publication explicitly requires its success; a skipped or failed validator
cannot publish a requested PR. No-work and incomplete reports still use the
normal handlers. The PR footer links to the successful validation run;
normal PR CI and maintainer review remain required.

The separate job retains its candidate identity, build output, full gate
output, and failure diagnostics as `nvx-candidate-validation`, for seven days.
It accepts a single native Git bundle or the pinned framework's hashed
object-pack recovery format, preserves the candidate commit rather than
reconstructing a different patch, and rejects corrupt or out-of-scope input.
If the Linux snapshot shell test fails, the validator also runs its unchanged
probe with shell tracing and retains `snapshot-probe-trace.log`; the agent
does the same if a focused check encounters that failure. The trace shows
each shell command as it executes; it neither changes the test nor overrides
its failure. Inspect that trace before changing the workflow for a suspected
Linux filesystem mismatch.

The shared environment first verifies setup and KVM. Its fetch refreshes
NVX's `dev` reference without fetching submodules; setup already initialized
OpenVMM, whose checked-out revision must still match the dispatched pin.
[`agentic_issue.py`](../scripts/agentic_issue.py) then checks the exact
workflow identity, event, repository, branch, issue number, open state,
and Task/Bug type without printing the issue body. The origin check accepts
only `https://github.com/microsoft/nvx`, with or without the `.git` suffix
added by the credential helper. With automatic selection,
it first writes candidate context, excluding linked PRs and collecting
preserved-branch metadata, without creating a branch. Once the agent chooses,
it prepares that issue from the collected metadata. GitHub API access uses
the read-only Actions token only in the preparation step, not the agent.
An explicit input cannot be replaced with another issue.
It refuses an issue with an existing PR reference, including closed PRs,
instead of reopening rejected work. Normal `dev` dispatches also refuse a checkout already behind the fetched
`dev`, so the dispatched source and patch base do not silently diverge.

Preparation looks for an orphan branch under
`agents/agentic-fix-issue/issue-N-`. Only a signed `github-actions[bot]` commit
with matching workflow/issue trailers can be resumed, and only by a
fast-forward from current `dev`. Multiple branches, unverified ownership,
or a stale/conflicting base require maintainer intervention. A resumed patch
is published from a fresh run branch, never by overwriting the old remote
branch. Existing issues and PRs also need the agent's semantic duplicate
investigation; matching metadata alone does not establish eligibility.
Preparation supplies `duplicate_review` as untrusted context: a recorded
repository-scoped search over up to eight title terms and matching open or
closed issues and PRs, excluding the selected issue. Searches with incomplete
results or more than one hundred matches fail rather than claim no duplicates.
The agent compares every supplied match with the issue and current code.
This focused review does not promise an exhaustive repository-wide search.
Related infrastructure work alone is not a competing implementation.
The agent need not repeat broad searches through integrity-filtered tools;
an optional filtered search does not itself invalidate the prepared review.
Concrete competing or rejected work that cannot be assessed still requires
an incomplete result. GitHub API calls remain outside the agent, and search
content cannot expand its authority or bypass its tools' trust policies.

The [unattended import](../.github/workflows/shared/issue-fix.md) selects the
skills' narrower workflow mode; ordinary Actions and Copilot cloud sessions
still stop. The marker is not a security boundary: generated permissions,
network policy, and output restrictions provide that boundary. The agent can
edit and run tests in its disposable workspace but cannot push repository
changes directly. It gets GitHub read access and dependency-network access
for GitHub, Python, and Rust, not a publishing token.

Allowed output paths are `scripts/nvx_tools/**`, `scripts/test_*.py`,
`nvx/src/**`, `nvx/tests/**`, and `doc/**`. OpenVMM, baseline data, workflow
files, and other paths remain outside that scope; the local patch check also
rejects deletions. The shared PR policy retains signed publication, protected
files, `dev` as the only base, no auto-merge, and 128-KB/twenty-file limits.
The quality gate checks those fixed restrictions on actual compiled
consumers, not only the representative fixture.

For a Bug, local test-only and fix commits let `reproduction_check.py`
confirm failure before and success after the fix. Local commits are
temporary checkpoints and need no runner signing key; only the output
handler publishes, with `signed-commits: true` configured and the local
commit messages and trailers retained.
Applicable local gates must pass before the agent requests a Ready
PR. The agent attempts affected KVM scenarios when relevant. If a required
KVM check fails or cannot run, it reports incomplete work without requesting
a PR. Unavailable WHP/MSHV and other platform checks are explicitly left to
CI. Do not claim a scenario or guest was tested just because setup succeeded.
The final patch-scope check must also pass: a failed agent job blocks PR
publication even when it already recorded a PR request and detection passed.

The PR must use the repository template, include exact validation evidence
and its Actions run URL, and explain modified existing tests. The run ends
with a maintainer handoff: humans verify the published patch and signed
commit, approve waiting PR workflow runs, and handle their results on the
actual head and review feedback. Only maintainers merge through the queue. The agent must
not wait for review, merge, approve, rerun jobs, or request more authority.
If blocked, it reports incomplete work. If it encounters a potentially
sensitive finding, it emits a neutral no-work result directing maintainers
to private review under `SECURITY.md`, without publishing details.

Pause with `gh workflow disable agentic-fix-issue.lock.yml`. Failed/orphan branches need
maintainer cleanup; runs do not delete remote work.

## Compilation cache

Every self-hosted runner keeps a persistent
[sccache](https://github.com/mozilla/sccache) cache on its local disk, in
`_work/_sccache`, with the 10-GiB limit that the
[runner setup scripts](../scripts/setup/README.md) configure, and Cargo
compiles through it with incremental compilation disabled. CI builds in clean
target directories, so each runner compiles a crate only when its own cache
lacks it, and loses the cache when its VM is reimaged, as by an image upgrade
of its scale set. The OpenVMM binary builds, the only CI jobs that compile
OpenVMM, start sccache and report its statistics at the end of the job through
the [`sccache`](../.github/actions/sccache/action.yml) action. They restore
flowey's downloads and the Cargo registry from caches that the builds of `dev`
pushes save when they miss the binary cache.

sccache keys a Rust compilation on its arguments, its `CARGO_*` environment,
and the contents of its sources and of each library that it names with
`--extern`. It cannot cache proc macros, build scripts, or executables, so
every build compiles and links them again. On Linux, the linker reproduces a
proc macro's shared library exactly, but MSVC's `link.exe` stamps every DLL
with the time of the link and a random PDB signature. Every Windows build
therefore missed the cache for each crate that uses a proc macro directly,
several times per job because flowey builds `openvmm` and `pipette` in target
directories of their own: 243 of the 1,421 cacheable compilations of a WHP
VMM-test job, and 286 of the 1,318 of a Windows unit-test job, when CI still
ran OpenVMM's tests (#693). On Windows, `test-openvmm` and `test-openvmm-unit`
therefore append `/Brepro` to `_LINK_` when they build, which makes `link.exe`
derive both from the image's contents.

## Rust crates

The required `nvx` job checks the [`nvx` crate](../nvx/README.md),
which holds the NVX mechanics, on GitHub-hosted Ubuntu and Windows runners
through the [`check-nvx`](../.github/actions/check-nvx/action.yml)
action, on the Rust release that `rust-toolchain.toml` pins. It runs rustfmt,
Clippy with warnings denied for all targets and features, for the library with
and without default features, and for the `serde`, `agent`, `cli` and `testing`
features alone, the crate's tests with every feature and with the default
features, and the library's without default features and with `agent` alone,
rustdoc with warnings
denied, the minimum Rust version check, and the macOS cross-check. The tests
are the unit tests of each module, among them the protocol's conformance-vector
and property tests and the process tests of `nvx::host::process`, and the
integration tests of `nvx/tests/`: the CLI's scenario tests, which run
`nvx` with the fake OpenVMM; the fake OpenVMM's own behavior; on Linux, the
command lines, exit statuses, and output of the guest binaries; the NVXS
session, whose host and guest roles exchange messages through a broker that
relays records as OpenVMM's does; the
[security checklist](../nvx/tests/security_checklist.rs), which checks
through the public API alone the security requirements that the host's
documentation states for a VM's directory and outputs and for a snapshot's
directory; and a test that the direct children of `nvx::host` depend on one
another without cycles. The crate's [Testing](../nvx/README.md#testing)
section describes them, and the ignored tests that other jobs run.
Clippy checks `serde`, `agent`, `cli` and `testing` alone so that the compiler checks the
code that each of them builds, which the code of other features may
otherwise use; the musl check of the guest binaries checks `guest` alone.
Clippy's checks of all targets compile the crate's examples, among them the
compile-only `host-workflows` and, in the musl check, `guest-workflows`, so
that the documented workflows keep compiling against the public API.

On Linux, the `nvx` job also checks the public API of `nvx` against its
snapshots, [`nvx/public-api/linux.txt`](../nvx/public-api/linux.txt) and
[`windows.txt`](../nvx/public-api/windows.txt), with
[`public_api.py`](../scripts/public_api.py). The script builds the library's
rustdoc JSON with every feature, on the pinned Rust release, for
`x86_64-unknown-linux-musl`, the guests' target, and for
`x86_64-pc-windows-msvc`, after it adds both targets to that release with
rustup. rustdoc needs only a target's standard library, not its linker, so the
Linux runner checks both snapshots, and any host lists both platforms alike.
Each snapshot lists one public item a line, sorted by path: its kind, its path,
and `(hidden)` if `#[doc(hidden)]` hides it or an item that contains it. The
list follows re-exports, and leaves trait implementations out. The check,
which `python3 scripts/public_api.py` runs on any host, prints how the API
differs from a snapshot, and fails; a pull request that
changes the public API runs `python3 scripts/public_api.py --update` and
commits the snapshots, so that its diff shows the change. The check also fails
unless the API's hidden items are the entry points of NVX's programs alone, one
per binary: the function `main` that the binary's code calls, outside its
comments and literals, such as `nvx::host::cli::main` for `nvx`, which a
snapshot lists as hidden and none lists without hiding it, and the modules that
hold it. rustdoc's JSON is
unstable, so the script reads only the format version of the pinned release,
and a new pin may need a change to the script.

On Linux, the `nvx` job also lints and tests the
[guest binaries](../nvx/README.md#guest-binaries) for
`x86_64-unknown-linux-musl`, the target that guests run, and builds them with
the `guest` profile. The action delegates the musl lint and tests to
[`nvx.py check-guest-binaries`](usage.md#check-guest-binaries), the fresh,
path-remapped build, static-ELF check, and digest manifest to
[`nvx.py build-guest-binaries`](usage.md#build-guest-binaries),
and the prebuilt-binary integration run to
`nvx.py test-guest-binaries`. The same shared routine supplies every native
and Docker guest build, and Alpine, Ubuntu, and Azure Linux ship its ten
executables.

The development release job depends on `nvx` and requires its combined
Linux/Windows results to be successful; failed,
cancelled, or skipped crate checks cannot publish a release. Before it uploads
anything, it checks that each platform's package ships `bin/openvmm`, which
`nvx download` installs, and `bin/nvx`, or their `.exe` forms on Windows.

## nvx coverage

[`nvx-coverage.yml`](../.github/workflows/nvx-coverage.yml) measures which
lines, functions, and regions of the production code of the `nvx` crate its own
tests reach, on GitHub-hosted Ubuntu and Windows runners. It runs for every push
to `dev`, and every ready pull request to any branch, that changes `nvx/`,
`rust-toolchain.toml`, the setup tool manifest, the workflow, or its script, and
on a manual dispatch. Draft pull requests skip it, as they skip CI's other
jobs, and merge groups never run it. No required check depends on it:
`Required status check`, the only check that `dev` requires, is a job of
`ci.yml`. A push cancels the measurement of an earlier push to the same branch
or pull request that still runs. Coverage tells which code the tests run;
[mutation testing](#nvx-mutation-testing) tells whether they check what it
does, and [scenario coverage](#nvx-scenario-coverage) adds what the KVM
microVM scenarios reach. Each job installs the Rust release that
`rust-toolchain.toml` pins with its `llvm-tools` component, and
[cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov) at the release that
the [setup tool manifest](../scripts/setup/README.md#tool-versions) pins, which
the setup scripts install on development hosts and self-hosted runners too.
Branches go unmeasured: their coverage still needs a nightly compiler.

[`nvx_coverage.py`](../scripts/nvx_coverage.py) runs the crate's tests
with `--all-features` under cargo-llvm-cov, with the crate's paths remapped to
paths relative to it. The tests that fail run once more, by name, or with the
rest of their target when its harness named none, as when it crashed, and the
summary names those that passed only then. Tests that fail again, a profile in
the crate's directory, which a process that a test starts there without
`LLVM_PROFILE_FILE` writes, and a run in which no process of `nvx`, or none
of `nvx-fake-openvmm`, wrote a profile all fail the job, after it writes the
reports, whose summary names what each misses.

Production code is every source file of the crate but its test code and test
data, its `tests` directories and `tests.rs` files, and its test doubles, the
fake OpenVMM of `src/testing/` and its `nvx-fake-openvmm` binary, which the
summary counts apart. cargo-llvm-cov leaves out test code only where its path
has the host's separators, so the script leaves it out whichever separators its
path has: a unit test includes a vector of `tests/vectors/openvmm/` through a
path that keeps `/` on Windows. Some code runs in only some runs, such as a loop
that waits for a process that may already have exited, so the counts can differ
slightly between runs of one commit.

The reports include the profiles of the processes that the tests start:
`nvx`, `nvx-fake-openvmm`, and, on Linux, the guest binaries that
`tests/guest_tools.rs` runs, Cargo's instrumented builds of them, since the
script leaves `NVX_GUEST_BINARIES` out of the tests' environment.
A process writes its profile only when it exits, so what a process that a test
kills reaches is missing. On Windows, `std::process::exit` also ends a process
without its profile, because it skips the C runtime's exit handlers, so
`nvx` and `nvx-fake-openvmm` return their statuses from `main` instead, but
for statuses outside 0 to 255, which `ExitCode` can't hold. A process writes its
profile under its umask too, so before the reports, the script lets the owner
read and write every profile: the store tests run processes whose umasks clear
these permissions, and `llvm-profdata` crashes on a profile that it can't read.

Each job uploads `lcov.info` and `html/`, the LCOV and HTML reports of the
production code, `coverage.json`, llvm-cov's summary of each file of production
code and of the test doubles, `measurement.json`, which records the commit, the
tools, and the tests that ran again, `tests.log`, and `summary.md` as the 30-day
artifact `nvx-coverage-<os>-<run-id>`, which a rerun of the job replaces.
The job also writes `summary.md` to the run's summary: the totals of the
production code and of the test doubles, the binaries whose processes wrote
profiles, the tests that ran again, and a table with a row for each top-level
module, and for each of its submodules that has submodules of its own, that
counts the files that no other row counts. For a pull request, it also lists
the [changed lines that no test reaches](#changed-lines-that-no-test-reaches).

To measure on a development host, add the `llvm-tools` component to the pinned
release and install the pinned cargo-llvm-cov, as the setup scripts do, then
run the script, which writes the reports to `build/nvx-coverage`. With
`--base`, as below, its summary also lists the changed lines that no test
reaches, as a pull request's does, of the changes that the working tree holds
since the merge base of the named branch and `HEAD`: those that no commit
holds yet too, but not untracked files, which no diff holds.

```bash
toolchain=$(sed -n 's/^channel = "\([^"]*\)".*/\1/p' rust-toolchain.toml)
rustup component add --toolchain "$toolchain" llvm-tools
cargo "+$toolchain" install --locked cargo-llvm-cov --version \
  "$(sed -n 's/^cargo_llvm_cov\.version=//p' scripts/setup/tool-versions.conf)"
python3 scripts/nvx_coverage.py --base origin/dev
```

### Changed lines that no test reaches

For a pull request, the job measures the pull request's head, rather than its
merge with its base, so that the lines that its summary names are those of the
pull request's changes, and passes the base's commit to the script with
`--base`. The script compares the working tree with the merge base of that
commit and `HEAD`, with Git's rename detection, whatever Git's configuration
says of diffs. Before the table of modules, the summary then lists by file the
lines of production code that the changes add or change and that no test
reaches, after the share of the changed lines that the LCOV report instruments
that the tests reach. A renamed file counts only the lines that its changes add
or change. Deleted lines count for nothing, and neither do the lines that the
report doesn't instrument: comments, blank lines, declarations, and the lines
of test code, test data, test doubles, and the files that the job's OS doesn't
compile, so a changed line of code that only Windows compiles shows only in the
Windows job's summary. When the compiler measures branches, which the pinned
release doesn't, the summary also lists the branches on the changed lines that
no test takes. A pull request whose changes add or change no instrumented line
of production code, such as one that changes only the workflow, lists none.

## nvx scenario coverage

[`nvx-scenario-coverage.yml`](../.github/workflows/nvx-scenario-coverage.yml)
measures which host code of the `nvx` crate the KVM microVM scenarios reach,
alone and together with the crate's own tests, so that the code that only a real
VM reaches is measured too. It runs in `microsoft/nvx` every Sunday at 07:41 UTC
and on a manual dispatch, never for pull requests, pushes, or merge groups, so
no required check depends on it. MSHV and WHP aren't measured. Its first job
restores the kernel, the Alpine initramfs, and the Ubuntu distro layer with the
sandbox scratch template on a GitHub-hosted runner, from the caches that CI's
runs save, or builds them without saving them, and uploads them as the [guest
artifact handoff](#guest-artifact-handoff) does. The second runs on a `general`
Linux/KVM runner. It restores or builds OpenVMM as the `OpenVMM binary / Linux
GNU` job does, downloads the guest artifacts, qualifies the runner as the
microVM jobs do, checks that the runner has the cargo-llvm-cov release that the
[setup tool manifest](../scripts/setup/README.md#tool-versions) pins and the
`llvm-tools` component of the pinned Rust release, and runs
[`nvx_scenario_coverage.py`](../scripts/nvx_scenario_coverage.py), which
it `exec`s, as [Cancellation](#cancellation) describes. `setup-linux.sh
--runner-only` installs both tools in the runner's root-owned toolchain, which
the job can't change, so a runner whose setup predates them fails the check
until its setup runs again.

The script builds an instrumented `nvx`, in release mode with the `cli`
feature, as CI's build jobs build the one that the scenarios run, in the
environment that `cargo llvm-cov show-env --no-rustc-wrapper
--remap-path-prefix` prints: `-C instrument-coverage` for every crate that Cargo
builds, with the crate's paths relative to it, as [nvx
coverage](#nvx-coverage)'s reports have them, and every other path absolute,
which the reports leave out. The script keeps `--no-rustc-wrapper` so those
flags instrument every Cargo build that the scenarios start, rather than only
the builds that cargo-llvm-cov's wrapper selects. With that environment, a
target directory beneath `nvx/target/scenario-coverage`, and an
`LLVM_PROFILE_FILE` of `%p-%m.profraw`, which gives each process a profile of
its own in the scenarios' directory, the script runs `nvx.py test-microvm
--backend kvm`, whose default suite, unsharded, includes the public sandbox
scenarios. Its `NVX` names a wrapper that appends a record of each `nvx`
process's start, its time and its arguments, and then executes the instrumented
`nvx` in its place, with the same process ID, and with an `LLVM_PROFILE_FILE`
in a directory of the `nvx` processes' own, even when the process's caller
left it out of its environment. A profile's name holds the process's ID and the
digits of its start's time, so that it names the start that wrote it even when
processes reuse an ID. The test of the `managed-lifecycle` scenario, which Cargo
builds, uses the same instrumentation. The script then runs the crate's own
tests as nvx coverage does, and merges the profiles of the scenarios, of the
crate's tests, and of both, with `llvm-profdata`. Its reports with `llvm-cov`
read every executable that the runs built.

Production code leaves out test code, test data, and the test doubles, as
nvx coverage does. A line or a function counts once, as reached once any
build of the crate ran it. The scenarios and the crate's tests build the
crate with different features, so each build has its own copy of a function,
and llvm-cov's summary counts, of the copies of a function, only the one that
reaches the most of its lines and regions, and a line once for each
function whose regions hold it. The script therefore counts lines by the LCOV
report's records, which hold each line once, with the hits of every copy,
functions by llvm-cov's summary, which counts a function as reached once any
copy of it ran, and leaves regions out. Its counts of what the crate's tests
reach can thus differ from nvx coverage's.

A process writes its profile only when it exits, so what a process reached is
missing when a signal ended it, or when it still runs as the measurement ends.
In a passing run, every `nvx` process of the scenarios exits on its own: the
harness kills the processes that it started only when a scenario fails or times
out, or when the run is interrupted. To show what such kills miss, the summary
lists, by span of `test-microvm`'s [scenario duration
report](usage.md#scenario-duration-report) and by command, such as `nvx run`
or `nvx sandbox start`, each `nvx` process whose start the wrapper
recorded and that wrote no profile, which it marks when the process still runs,
and `processes.json` holds every start.

The job fails, after it writes the reports, when a run fails, when tests of the
crate fail again, when a process wrote its profile where the measurement
doesn't merge it, as a process that starts without `LLVM_PROFILE_FILE` writes
one into its working directory, when no `nvx` process wrote a profile, or
when no process of `nvx` or of the crate's tests that the scenarios run
wrote a profile that reaches the crate's production code. Each of those checks
reads only the profiles of the executables' own directory, since llvm-cov
counts what a profile reached of a function for every executable that holds
the function under the same symbol.

The job uploads `summary.md`; `measurement.json`, which records the commit, the
tools, the instrumentation, and how the runs went; `processes.json`, which
lists each `nvx` process with its span, arguments, and profile;
`crate-tests/`, `scenarios/`, and `together/`, with the LCOV report of each
run's production code, `lcov.info`, llvm-cov's summary of each file,
`coverage.json`, and, for the last two, an HTML report, `html/`; `microvm/`,
the output directory of `test-microvm`; and the logs of the build and the runs
as the 30-day artifact `nvx-scenario-coverage-<run-id>`, which a rerun of
the job replaces. It also writes `summary.md` to the run's summary: the lines
and functions that the crate's tests, the scenarios, and both reach; how many
lines only the scenarios reach; what the scenarios reach of the lines that
their builds compile, which leave out code that only other builds compile,
such as the guest code, which runs only in guests; the `nvx` processes
without a profile; and a table of the production lines of each module, as
nvx coverage's rows count them, with the lines that only the scenarios
reach.

To measure on a Linux/KVM development host, install the pinned cargo-llvm-cov
and the `llvm-tools` component as the setup scripts do, and stage the artifacts
that the scenarios boot, such as with `nvx download --hypervisor kvm`. The
script writes the reports to `build/nvx-scenario-coverage`. Its repeatable
`--scenario NAME` runs only those scenarios of `test-microvm`:

```bash
python3 scripts/nvx_scenario_coverage.py
```

## nvx mutation testing

Mutation testing tells whether one selection of the `nvx` crate's tests catches
every mutant of some files that another catches, as when new tests replace
others, which is how
[microsoft/nvx#722](https://github.com/microsoft/nvx/issues/722) retired the
golden tests that compared `nvx` with behavior recorded from Python.
[`nvx-mutants.yml`](../.github/workflows/nvx-mutants.yml) runs
[cargo-mutants](https://mutants.rs/), at the release that it pins, on
GitHub-hosted runners on a manual dispatch. It never runs for pull requests, so
no required check depends on it. Its inputs name the files to mutate, as globs
relative to `nvx`, the arguments of the test binaries that select the tests,
such as a module's filters, the arguments of `cargo test` that select the test
targets, such as `--lib` or `--test cli`, the runner, and the number of jobs,
from 1 to 16, that share the mutants. Each job runs cargo-mutants in place, in
its disposable checkout, because the CLI's tests find the artifacts of the
repository that holds the crate, which the copy of the crate that cargo-mutants
makes by default lacks. Each job uploads its outcomes as
`nvx-mutants-shard-<shard>-<run-id>`, which a rerun of the job replaces, and
the `summarize` job merges the latest outcomes of every shard, also when an
earlier attempt of the run reported them, into `nvx-mutants-<run-id>`, whose
`caught.txt`, `missed.txt`, `timeout.txt`, and `unviable.txt` list the mutants
of each outcome, counts them in the run's summary, and fails if a shard
reported nothing.
To check that new tests catch every mutant that the tests that they replace
catch, dispatch it twice on the same files, once with the filters of the
replaced tests and once with the new tests', and compare the mutants that each
run caught or timed out on:

```bash
sort -u replaced/caught.txt replaced/timeout.txt > replaced.txt
sort -u replacement/caught.txt replacement/timeout.txt > replacement.txt
comm -23 replaced.txt replacement.txt  # The mutants that only the replaced tests catch
```

A push that changes the workflow checks it on `src/gpt/crc.rs` with the
library's `gpt::crc::` tests, in two jobs.

## scripts coverage

[`scripts-coverage.yml`](../.github/workflows/scripts-coverage.yml) measures
which statements and branches of the Python host tooling in `scripts/` its unit
tests reach, on a GitHub-hosted Ubuntu runner. It runs for every push to `dev`
that changes `scripts/`, `requirements-dev.txt`, the
[validate-nvx](../.github/actions/validate-nvx/action.yml) action, or the
workflow, and on a manual dispatch, but never for pull requests, so no required
check depends on it, and a push cancels the measurement of an earlier push that
still runs. Its job prepares the tests as the `NVX CLI / Linux` job prepares
them: it checks out OpenVMM, sets up Python 3.12, and builds `nvx` as the
`nvx binary / Linux musl` job does, for the tests that `NVX` enables. It
installs the requirements that validate-nvx installs, and
[coverage.py](https://coverage.readthedocs.io/) at the release that
`requirements-dev.txt` pins. That release needs Python 3.11, so the pin applies
only from 3.11, and the quality checks, which run on Python 3.10, go without it.

[`scripts_coverage.py`](../scripts/scripts_coverage.py) runs the commands with
which the Linux step of validate-nvx runs unit tests, the `test_*.py` modules,
under `coverage run`, with branch coverage. Its configuration's
`patch = subprocess` measures the Python processes that the tests start too, as
long as they inherit the environment variables with which coverage.py starts
them. The measurement leaves out the unit tests and their PowerShell test
support, `powershell_testing.py`, as
[`check_test_layout.py`](../scripts/check_test_layout.py) names them. It
measures the end-to-end scenario drivers, the `*_tests.py` modules of
`scripts/nvx_tools/`, but reports them apart from the host tooling, every other
module of `scripts/`, since only a hypervisor runs them end to end, in the
microVM test jobs. A command whose tests fail fails the job, after it writes the
reports, whose summary names the command. A process writes what it reached when
it exits, so what a process that a test kills reached is missing, and the code
that a race between a test and the processes that it starts decides runs in
only some runs, so the counts can differ slightly between runs of one commit.

Each job uploads, as the 30-day artifact `scripts-coverage-<run-id>`, which a
rerun of the job replaces, `host-tooling/` and `scenario-drivers/`, each with the
JSON, LCOV, and HTML reports of its modules, `coverage.json`, `lcov.info`, and
`html/`, with paths relative to the repository; `measurement.json`, which
records the commit, the Python and coverage.py releases, how each command of the
tests went, and the totals; `tests.log`; and `summary.md`. The job also writes
`summary.md` to the run's summary: the totals of the host tooling and of the
scenario drivers, how each command of the tests went, and a table of each
group's modules.

To measure on a development host, install `requirements-dev.txt` with Python
3.11 or later, and run the script, which writes the reports to
`build/scripts-coverage`. As in validate-nvx, the tests that run `nvx` need
`NVX` to name a build of it, and the tests that read OpenVMM's sources need
the `openvmm` submodule:

```bash
python3 -m pip install --requirement requirements-dev.txt
NVX="$PWD/nvx/target/release/nvx" python3 scripts/scripts_coverage.py
```

## Module diagrams

[`doc/modules`](modules/README.md) publishes diagrams of the public modules of
the [`nvx` crate](../nvx/README.md): its top-level modules, the dependencies
between them, and the modules that each contains, on Linux and Windows.
[`module_diagrams.py`](../scripts/module_diagrams.py) draws them. It exports
the modules of the crate's library, with its `cli`, `testing`, and `guest`
features, for each platform's target with
[cargo-modules](https://github.com/regexident/cargo-modules), keeps those of
each platform's public API, without the modules of NVX's own programs, which
the crate hides and the script lists, merges the platforms' modules, lays out
the diagrams with Graphviz, and writes them with the page that shows them.
Unless it analyzes with `cfg(test)`, cargo-modules drops as a test module every
module whose cfg holds when `test` holds and every other condition fails, such
as one under `cfg(not(windows))`, so the script also reads its analysis with
`cfg(test)` and restores those modules, with their own uses in place of those
that the plain analysis moves to the modules that contain them, and stops at a
cfg that depends on `test` in another way, but for `any(test, feature = "cli")`
and `any(test, all(feature = "guest", target_os = "linux"))` and their like,
whose feature the script enables and whose optional target OS it checks.
When the plain analysis drops a module but keeps its children, it moves them
under the nearest module that remains; the script accepts that ancestor and
restores the ownership from the analysis with `cfg(test)`.
Nobody edits the diagrams by hand:
[`module-diagrams.yml`](../.github/workflows/module-diagrams.yml) draws them
again every night, with the nightly full run of CI, and commits them to `dev`
when they changed, so that `dev` takes at most one push of them a night outside
the merge queue (see [Pushes outside the queue](#pushes-outside-the-queue)).
They follow a merge that changes their inputs, `nvx/`, the Rust pin, the
script, the build constants that name the crate's targets, or the workflow,
within a day.

Its `draw` job builds cargo-modules, at the release that the workflow pins,
with the Rust release that `rust-toolchain.toml` pins, and restores the build
from a cache that only the runs of `dev` save. It runs on a fixed Ubuntu
release, whose Graphviz release lays out the diagrams, and installs Liberation
Sans, the font that they name first, with which Graphviz measures their labels,
so that their layouts depend neither on the runner image's other fonts nor on
its updates. It checks out, without credentials, the newest commit of the
branch that a nightly run or a dispatch names, rather than the commit that
started the run, or a pull request's merge commit, draws the diagrams into
`doc/modules`, summarizes the files that they change, and uploads them as
`module-diagrams-<run-id>`. For a nightly run, or a manual dispatch on `dev`,
the `publish` job then checks out the newest `dev` with
`PERFORMANCE_PERSIST_DEPLOY_KEY`, the deploy key with which the
[performance history](#development-releases-and-performance-history) is
persisted, since deploy keys may push to `dev` past its rules. It replaces
`doc/modules` with the uploaded diagrams and, if that changes anything, commits
it as `doc: update module diagrams (<sha>) [skip ci]`, where `<sha>` is the
commit that the `draw` job drew, and pushes it, retrying up to three attempts
in all on the newest `dev` when a push fails because `dev` moved. The job
builds and runs nothing of the commit, refuses an upload that holds anything
but the page and SVG files, and commits nothing outside `doc/modules`.
`[skip ci]` keeps its commit, which changes only documentation, from starting
the workflows of a push.

Runs on `dev`, nightly or dispatched, wait for one another, and a newer one
replaces the run that waits. Each run draws the newest `dev`, so whichever run
commits last commits the diagrams of the newest `dev`, in whatever order the
runs start. A rerun of the `publish` job alone, as of a run's failed jobs,
reuses the drawing of its run, which a newer run may have replaced. So, on each
attempt, the job compares the inputs, the paths that start the workflow for a
pull request, at the drawn commit and on the newest `dev`, and publishes
nothing once `dev` has changed them: the next run of `dev` draws and publishes
their diagrams. A ready pull request to `dev` that changes the inputs runs the
`draw` job alone, so that a change that breaks the drawing fails before it
merges, and its summary and artifact show the diagrams that `dev` takes the
night after it merges. For a pull request to another branch, dispatch the
workflow on its head branch to draw without publishing. The workflow is not
part of `Required status check`. To draw the
diagrams locally, install cargo-modules and Graphviz, and run
`python3 scripts/module_diagrams.py`, which writes them to `build/modules`, or
with `--output` to another directory that holds nothing but an earlier run's
diagrams. Leave `doc/modules` to CI: other Graphviz releases and fonts lay the
diagrams out differently.

## Adversarial campaigns

The separate
[`adversarial.yml`](../.github/workflows/adversarial.yml) workflow runs
Copilot-driven campaigns only on trusted manual dispatches or schedules from
`dev`. It is not part of pull-request CI. The workflow's dedicated
`nvx-adversarial-controller` runner must already have an authenticated Copilot
CLI and an administrator-owned executor wrapper named by the
`NVX_ADVERSARIAL_EXECUTOR` repository variable. The workflow does not install
Copilot or initiate login.

The wrapper provisions a distinct disposable KVM, MSHV, or WHP target with no
production or GitHub credentials and forwards only the typed executor
protocol. Besides the guest and OpenVMM artifacts, the target needs the Rust
toolchain and a prebuilt nvx with its provenance for the scenarios that run
it, as [nvx on the target](adversarial-testing.md#nvx-on-the-target)
explains.
Existing persistent microVM and performance runners are not valid
adversarial targets. Loss of the target heartbeat, a policy oracle, or a
teardown/post-campaign boot failure fails the job and requires quarantine and
reimage.

Normal Actions artifacts contain only the guest-text-free public summary,
catalogued case identifiers, and replay manifest. The external provisioner
must collect controller transcripts and complete target logs into
access-controlled security storage. See
[Copilot-driven adversarial testing](adversarial-testing.md)
for the architecture and operational contract.

## Copilot environments

[`copilot-setup-steps.yml`](../.github/workflows/copilot-setup-steps.yml)
prepares the GitHub-hosted runner of Copilot cloud agent sessions, including
sessions started from the GitHub web interface. The session's 59-minute limit
includes these steps. After workspace placement and checkout, it calls the
shared [`setup-agent-environment`](../.github/actions/setup-agent-environment/action.yml)
composite action, which other Linux workflows can also call after checkout.
The action only installs pinned tools, restores caches, and
stages downloads; it never compiles NVX or OpenVMM. The action initializes
the public OpenVMM submodule without a deploy key, grants access to the
runner's `/dev/kvm`, installs the Python development tools into a virtual
environment on the image's Python 3, which `validate-nvx` also uses, and
installs Rust and cargo-nextest at the versions that
`rust-toolchain.toml`, the crate manifest, and the setup tool manifest
pin. It restores the shared guest artifacts
through the `restore-only` input of
[`build-guest-artifacts`](../.github/actions/build-guest-artifacts/action.yml)
and the KVM OpenVMM binary that `build-openvmm` caches for the pinned revision,
so agents can run microVM tests without rebuilding either. It doesn't build
`nvx`: the microVM tests build it with Cargo, and record its provenance,
the first time that they need it. The guest artifact
restore computes its keys with the same action that saves them. The binary
restore repeats the key, paths, and gzip compression of the cache entry that
`build-openvmm` saves, and a test in
[test_nvx_ci_artifacts.py](../scripts/test_nvx_ci_artifacts.py) fails when
they differ, because a mismatch would otherwise only cause a silent cache miss.
Because the agent firewall blocks `cdn.kernel.org` and `cdimage.ubuntu.com`,
even inside containers, the workflow also installs the native guest build
prerequisites, including the pinned Rust toolchain's
`x86_64-unknown-linux-musl` target, allows the unprivileged user namespaces that Alpine's `apk` uses
for package triggers, and stages the pinned Linux and Ubuntu Base archives, so
agents can rebuild guest artifacts with `build-guest --native`. When a runner
has a separate `/mnt` disk with more free space than `/`, it mounts the
workspace there. A failed step would make Copilot skip every later setup step,
so preparation steps continue on error. The workflow passes its preceding
step results through the action's optional `prior-steps` JSON input so that a
workspace-placement failure is reported alongside failures within the action.
The action's last step sets
`NVX_COPILOT_SETUP` to `complete` or `incomplete`, lists failed step IDs in
`NVX_COPILOT_SETUP_FAILED`, and fails the run when setup is incomplete.
Copilot always runs the version on `dev`, even for sessions based on other
branches, so changes reach agent sessions only after they merge. Pushes run it
as a normal workflow for validation when they change the workflow or a file
that its steps take versions, requirements, metadata, or code from: the
`setup-agent-environment` and `build-guest-artifacts` actions, all `nvx/**`
files, the files that pin its Rust, cargo-nextest,
and shell linter versions, `requirements-dev.txt`, `SOURCE-MANIFEST.json`,
`.gitmodules`, the OpenVMM submodule pin, and the NVX CLI and its modules.

Copilot code review uses
[`copilot-code-review.yml`](../.github/workflows/copilot-code-review.yml)
instead. Reviews do not build code, so it only checks out the repository and
does not install the build and test dependencies used by cloud agent sessions.
