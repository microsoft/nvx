//! The time daemon: deferred work, violation watching, the wall clock's discipline, and repair
//! step 7.
//!
//! Queued and running work carry the suppression owner fixed before acknowledgement. Takeover
//! discards stale queued work and retires a running child without waiting for it; exact-PID
//! collection never consumes another subsystem's child. Entry, grace initiation, all releases,
//! diagnostics and check commits are fenced. A separate RCU-policy lease fences descendants'
//! temporary-setting cleanup. Rollback runs the superseded work synchronously at normal priority,
//! while a successor restore otherwise owns the eventual full deferred release.

use std::ffi::CStr;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use super::api::ColdBoot;
use super::checks::{self, BootLog, Checks};
use super::decoders;
use super::events::{CheckId, EventSource, ViolationCode};
use super::state::{Discontinuity, SampleRejection, TimeState};
use super::system::{
    self, BestSample, DAEMON_NAME, DAEMON_PID_PATH, DAEMON_PID_TEMP_PATH, DEFAULT_STALL_TIMEOUT_S,
    OwnerResult, PowerOffStatus, RCU_SYNC_PATH, RestoreObligation, Runtime, SAMPLE_ATTEMPTS,
    SAMPLE_BOUND_NS, SNAPSHOT_ACKNOWLEDGE, SUPPRESSION, SampleError, SampleResult, SpawnError,
    SuppressionOwner, clock_ns, cpu_time_ns, fork_process, state_apply,
};
use super::{DEFERRED_START_NS, IDLE_BOUND_NS, NSEC_PER_MSEC, NSEC_PER_SEC, NSEC_PER_USEC, Phase};
use crate::guest::kernel_text::KmsgRecord;
use crate::guest::sys::{
    self, ChildStatus, Errno, FileDescriptor, ForkResult, Mode, OpenFlags, Pollable, Port,
    PortAccess, PortError, ProcessId, Signal, SignalDescriptor, Timer, kernel,
};

mod lifecycle;
use lifecycle::{LiveRestoreOps, PendingRestore, RestoreJobs};
mod rcu_setting;
use rcu_setting::RCU_SETTING;

/// Maximum age of the latest accepted sample while synchronized.
const SYNCHRONIZED_AGE_NS: i64 = 128 * NSEC_PER_SEC;
/// Poll interval during initial convergence.
const FAST_PERIOD: Duration = Duration::from_secs(16);
/// Poll interval after initial convergence.
const SLOW_PERIOD: Duration = Duration::from_secs(64);
/// Number of initial fast polls.
const FAST_POLLS: i32 = 4;
/// Pause before the daemon polls again after `poll` failed for a reason other than a signal.
const POLL_RETRY: Duration = Duration::from_secs(1);
/// The largest structured kernel log record, the kernel's `CONSOLE_EXT_LOG_MAX`.
const KERNEL_LOG_RECORD_LIMIT: usize = 8192;
/// Longest prefix of a kernel message that a violation event quotes.
const WATCHED_MESSAGE_LIMIT: usize = 400;
/// The daemon's out-of-memory score adjustment, Linux's `OOM_SCORE_ADJ_MIN`, which exempts it
/// from the out-of-memory killer.
const OOM_SCORE_ADJUSTMENT: &[u8] = b"-1000";
/// The signals that the daemon reads from its signal descriptor: a queued restore, a stop, and
/// the end of a restore worker.
const DAEMON_SIGNALS: [Signal; 3] = [Signal::SIGUSR1, Signal::SIGTERM, Signal::SIGCHLD];
/// The signals that the daemon ignores: the hangup of its session, and writes to a closed pipe.
const IGNORED_SIGNALS: [Signal; 2] = [Signal::SIGHUP, Signal::SIGPIPE];
/// The source name of the tmpfs that forces an RCU grace period.
const RCU_SYNC_SOURCE: &CStr = c"nvx-rcu-sync";
/// The mount options of that tmpfs: the smallest size, one page.
const RCU_SYNC_OPTIONS: &CStr = c"size=4k";
/// The value of `rcu_normal` that forces normal, rather than expedited, grace periods.
const RCU_NORMAL_FORCED: i64 = 1;

/// Join-on-drop owner of the thread that moves the process's threads from idle to normal
/// scheduling once deferred work has run for `IDLE_BOUND_NS`.
///
/// Dropping it before then cancels the promotion, and the caller keeps its policy.
pub(crate) struct Promoter {
    /// The channel whose disconnection cancels the promotion; it carries nothing.
    cancel: Option<mpsc::Sender<()>>,
    /// Running promoter thread, until it is joined.
    thread: Option<thread::JoinHandle<()>>,
}

impl Promoter {
    /// Starts a promoter whose deadline is `IDLE_BOUND_NS` after the monotonic `start_ns`,
    /// unless the calling thread may hold port permission, which the promoter would inherit.
    pub(crate) fn start(start_ns: i64) -> Option<Self> {
        sys::check_released().ok()?;
        let (cancel, cancelled) = mpsc::channel();
        let deadline = start_ns.wrapping_add(IDLE_BOUND_NS);
        let thread = thread::Builder::new()
            .name("nvx-time-promote".to_owned())
            .spawn(move || {
                let remaining = deadline.wrapping_sub(clock_ns(sys::Clock::Monotonic));
                let timeout = Duration::from_nanos(remaining.max(0) as u64);
                if cancelled.recv_timeout(timeout) == Err(RecvTimeoutError::Timeout) {
                    sys::promote_all_threads();
                }
            })
            .ok()?;
        Some(Self {
            cancel: Some(cancel),
            thread: Some(thread),
        })
    }

    /// Waits for the promoter to promote the threads at its deadline.
    pub(crate) fn finish(mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    /// Cancels a pending promotion and joins the thread, as dropping the promoter does.
    pub(crate) fn stop(self) {}
}

impl Drop for Promoter {
    /// Cancels a promotion that is still pending and joins the thread.
    fn drop(&mut self) {
        drop(self.cancel.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Drains structured kernel log records and supplies each one's message.
///
/// It returns when no record is left, or with the error of a failed read, such as `EPIPE` for
/// records that the kernel overwrote before the daemon read them.
fn kmsg_drain(log: &FileDescriptor, mut consume: impl FnMut(&[u8])) -> Result<(), Errno> {
    let mut buffer = [0_u8; KERNEL_LOG_RECORD_LIMIT];
    loop {
        let count = match log.read(&mut buffer) {
            Ok(0) | Err(Errno::EAGAIN) => return Ok(()),
            Ok(count) => count,
            Err(Errno::EINTR) => continue,
            Err(error) => return Err(error),
        };
        if let Some(record) = KmsgRecord::parse(&buffer[..count]) {
            consume(record.message);
        }
    }
}

/// What one discipline poll did with its time sample.
enum PollOutcome {
    /// It rejected the sample, or could not take or apply one, for this reason.
    Rejected(SampleRejection),
    /// It accepted the sample and corrected the wall clock.
    Accepted {
        /// The accepted sample, with the frequency correction that the discipline holds.
        sample: BestSample,
        /// The wall clock right after a step, or `None` for a slew.
        step_realtime_ns: Option<i64>,
    },
}

/// Applies one poll's outcome, and whether the discipline is synchronized, to the time state,
/// and returns whether the accepted sample's disruption counter differs from the last accepted
/// sample's: host UTC stepped, the host resumed from a suspension, or the guest TSC's offset
/// from the host's changed.
fn apply_poll(state: &mut TimeState, outcome: &PollOutcome, synchronized: bool) -> bool {
    let mut disrupted = false;
    match *outcome {
        PollOutcome::Accepted {
            sample,
            step_realtime_ns,
        } => {
            disrupted =
                state.samples != 0 && state.host_disruption != u64::from(sample.host.disruption);
            state.record_sample(&sample);
            if let Some(realtime_ns) = step_realtime_ns {
                state.discontinuities += 1;
                state.last_discontinuity = Discontinuity::Step;
                state.last_step_ns = sample.theta;
                state.last_step_realtime_ns = realtime_ns;
            }
        }
        PollOutcome::Rejected(reason) => {
            state.rejected_samples += 1;
            state.last_sample_error = reason;
        }
    }
    state.synchronized = synchronized;
    disrupted
}

/// Owned resources and mutable counters of the long-running time daemon.
struct Daemon {
    /// Nonblocking kernel-log stream.
    kmsg: FileDescriptor,
    /// Blocked-signal delivery descriptor.
    signals: SignalDescriptor,
    /// Discipline-poll timer descriptor.
    timer: Timer,
    /// Completed discipline polls.
    polls: i32,
    /// Monotonic time of the latest accepted sample, if any.
    last_accepted_ns: Option<i64>,
    /// Owner-fenced pending, running and retired repair work.
    restores: RestoreJobs,
}

/// Arms the daemon timer with the current fast or slow interval.
fn arm_timer(daemon: &Daemon) -> Result<(), Errno> {
    daemon.timer.arm_after(if daemon.polls < FAST_POLLS {
        FAST_PERIOD
    } else {
        SLOW_PERIOD
    })
}

/// Drains new kernel messages and raises matching runtime violations.
fn watch_kernel_log(runtime: &Runtime<'_>, daemon: &Daemon) {
    let result = kmsg_drain(&daemon.kmsg, |message| {
        if let Some(code) = decoders::match_watch_rule(message) {
            runtime.fail_fatal(
                PowerOffStatus::Violation,
                code,
                EventSource::Watcher,
                Phase::Runtime,
                &message[..message.len().min(WATCHED_MESSAGE_LIMIT)],
            );
        }
    });
    if result == Err(Errno::EPIPE) {
        runtime.fail_fatal(
            PowerOffStatus::Violation,
            ViolationCode::KmsgOverrun,
            EventSource::Watcher,
            Phase::Runtime,
            b"kernel log records were lost (EPIPE)",
        );
    }
}

/// Takes one host sample and updates Linux clock discipline and state.
fn discipline_poll(runtime: &Runtime<'_>, daemon: &mut Daemon) {
    let stalls = sys::read_number::<i64>(kernel::RCU_STALL_COUNT).unwrap_or(0);
    if stalls != 0 {
        runtime.fail_fatal(
            PowerOffStatus::Violation,
            ViolationCode::RcuStall,
            EventSource::Watcher,
            Phase::Runtime,
            format!("rcu_stall_count is {stalls}").as_bytes(),
        );
    }
    let fast = daemon.polls < FAST_POLLS;
    daemon.polls += 1;
    // The port-B lock serializes the sample with the other port transactions, and the state
    // update with the sample.
    let lock = system::lock_portb().ok();
    let mut outcome = PollOutcome::Rejected(SampleRejection::Invalid);
    if lock.is_some() {
        let sample = system::best_sample(
            runtime,
            SAMPLE_ATTEMPTS,
            SAMPLE_BOUND_NS,
            runtime.generation(),
        );
        outcome = match sample {
            Ok((SampleResult::Accepted, sample)) => correct_clock(runtime, sample, fast),
            Ok((SampleResult::Wide, _)) => PollOutcome::Rejected(SampleRejection::Uncertain),
            Err(SampleError::Generation { .. }) => return,
            Err(error) => {
                // Nothing else would report it, and the daemon goes on without the sample.
                if let SampleError::Ports(error @ PortError::Revoke(_)) = error {
                    runtime.log_release_failure(error);
                }
                PollOutcome::Rejected(error.rejection())
            }
        };
    }
    if matches!(outcome, PollOutcome::Accepted { .. }) {
        daemon.last_accepted_ns = Some(clock_ns(sys::Clock::Monotonic));
    }
    let synchronized = daemon.last_accepted_ns.is_some_and(|accepted_ns| {
        clock_ns(sys::Clock::Monotonic).wrapping_sub(accepted_ns) <= SYNCHRONIZED_AGE_NS
    });
    let mut disrupted = false;
    let _ = state_apply(|state| disrupted = apply_poll(state, &outcome, synchronized));
    // A disruption restarts the discipline at the fast cadence, as a restore does.
    if disrupted {
        daemon.polls = 0;
    }
    drop(lock);
}

/// Corrects the wall clock to the accepted `sample`, which the discipline took at the fast or
/// slow cadence: steps it to host UTC and then holds the frequency correction that the host's
/// clock correction asks for, or slews it while holding that frequency.
fn correct_clock(runtime: &Runtime<'_>, sample: BestSample, fast: bool) -> PollOutcome {
    let host_error_us = sample.host.error_us();
    let correction = decoders::plan_correction(
        sample.theta,
        sample.epsilon,
        fast,
        sample.frequency,
        host_error_us,
    );
    let stepped = matches!(correction, sys::ClockAdjustment::Step { .. });
    let hold = decoders::frequency_hold(0, sample.epsilon, sample.frequency, host_error_us);
    let applied = runtime.ops.adjust_clock(correction).is_ok()
        && (!stepped || system::hold_frequency(runtime, hold).is_ok());
    if !applied {
        return PollOutcome::Rejected(SampleRejection::Invalid);
    }
    PollOutcome::Accepted {
        sample,
        step_realtime_ns: stepped.then(|| clock_ns(sys::Clock::Realtime)),
    }
}

/// A temporary RCU policy lease. A new restore inherits the original value and replaces the
/// lease's owner, so a captured old grace worker's cleanup cannot undo its successor's force.
struct ForcedSetting {
    /// Lease to restore, absent after explicit restoration.
    owner: Option<SuppressionOwner>,
}

impl ForcedSetting {
    /// Forces normal grace periods with separately fenced cleanup.
    fn force(owner: SuppressionOwner) -> Option<Self> {
        if RCU_SETTING.force(owner).is_err() {
            let _ = RCU_SETTING.restore(owner);
            return None;
        }
        Some(Self { owner: Some(owner) })
    }

    /// Restores the saved value, and reports a failure.
    fn restore(mut self) -> Result<(), Errno> {
        self.owner.take().map_or(Ok(()), restore_rcu_setting)
    }
}

impl Drop for ForcedSetting {
    /// Restores the saved value, best effort, unless `restore` did.
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            let _ = restore_rcu_setting(owner);
        }
    }
}

/// Cleans only this epoch's temporary RCU policy, independently of detector release.
fn restore_rcu_setting(owner: SuppressionOwner) -> Result<(), Errno> {
    RCU_SETTING.restore(owner)
}

/// Forces an RCU grace period with a tmpfs mount and unmount in a private mount namespace,
/// under normal grace periods, and returns whether every step succeeded.
fn grace_period_release() -> bool {
    sys::enter_private_mount_namespace().is_ok() && {
        let path = std::ffi::CString::new(format!(
            "{}-{}",
            RCU_SYNC_PATH.to_string_lossy(),
            sys::current_process().raw(),
        ))
        .expect("a static path and a process ID contain no NUL");
        let directory = sys::ScratchDirectory::create(&path, Mode::S_IRWXU);
        sys::TmpfsMount::mount(RCU_SYNC_SOURCE, directory.path(), RCU_SYNC_OPTIONS)
            .and_then(sys::TmpfsMount::unmount)
            .is_ok()
    }
}

/// Runs the grace-period release with a deadline of `timeout_s` seconds, after which the
/// release counts as done, so that a stalled release cannot hold the suppression back.
fn release_with_deadline(timeout_s: i64, owner: SuppressionOwner) -> bool {
    run_with_deadline(timeout_s, grace_period_release, |process| {
        super::test_mode::record_grace(owner, process);
    })
}

/// Runs `work` with a deadline of `timeout_s` seconds, after which it counts as done, and
/// returns whether it succeeded.
///
/// A child of the caller, the waiter, runs `work` in a child of its own, waits for it until the
/// deadline at the latest, and writes its verdict to a pipe, which the caller reads whatever its
/// disposition of `SIGCHLD`, even one that reaps its children on its own. The caller waits for
/// the waiter alone, so work that outlives the deadline leaves the caller no child to reap: it
/// passes to init, or to the nearest subreaper, as when the caller is `nvx-time restore-finish`
/// and exits. The work holds none of the caller's descriptors, which it would keep open after
/// the call, and has the null device as its standard streams.
fn run_with_deadline(
    timeout_s: i64,
    work: fn() -> bool,
    observe_waiter: impl FnOnce(ProcessId),
) -> bool {
    let Ok((reader, writer)) = sys::create_pipe() else {
        return false;
    };
    let waiter = match fork_process() {
        Ok(ForkResult::Child) => {
            drop(reader);
            run_waiter(timeout_s, work, writer)
        }
        Ok(ForkResult::Parent(waiter)) => waiter,
        Err(_) => return false,
    };
    observe_waiter(waiter);
    drop(writer);
    let mut verdict = [0_u8];
    let succeeded = reader.read_exact(&mut verdict).is_ok() && verdict == [1];
    // The waiter ends once it has written, or it ended without a verdict.
    let _ = sys::wait(waiter);
    succeeded
}

/// The waiter of [`run_with_deadline`]: restores the default disposition of `SIGCHLD`, so that
/// it reaps the work itself, runs `work` in a child, waits for it for at most `timeout_s`
/// seconds, after which it counts as done, and writes whether it succeeded to `verdict`.
fn run_waiter(timeout_s: i64, work: fn() -> bool, verdict: FileDescriptor) -> ! {
    sys::reset_child_signal();
    let deadline = clock_ns(sys::Clock::Monotonic).wrapping_add(timeout_s * NSEC_PER_SEC);
    let succeeded = match sys::ChildSignalWait::new() {
        Ok(wait) => match fork_process() {
            Ok(ForkResult::Child) => {
                // The caller's read must not wait for work that outlives the deadline, nor any
                // other descriptor of the caller's stay open with it.
                drop(verdict);
                let _ = wait.restore();
                sys::close_inherited_descriptors();
                sys::exit_immediately(u8::from(!work()));
            }
            Ok(ForkResult::Parent(process)) => await_work(process, deadline, &wait),
            Err(_) => false,
        },
        Err(_) => false,
    };
    let _ = verdict.write_all(&[u8::from(succeeded)]);
    sys::exit_immediately(0)
}

/// Waits for the work `process` until the monotonic `deadline`, after which it counts as done,
/// and returns whether it succeeded.
fn await_work(process: ProcessId, deadline: i64, wait: &sys::ChildSignalWait) -> bool {
    loop {
        let remaining = deadline.wrapping_sub(clock_ns(sys::Clock::Monotonic));
        match sys::try_wait(process) {
            Ok(Some(ChildStatus::Exited(status))) => return status == 0,
            Ok(Some(_)) => return false,
            Ok(None) | Err(Errno::EINTR) => {}
            Err(_) => return false,
        }
        if remaining <= 0 {
            return true;
        }
        wait.wait(Duration::from_nanos(remaining as u64));
    }
}

/// The times that repair step 7 records. The wall time is `readiness_us`, the readiness
/// path's, plus the checks' since `start_ns`, when they were due. The CPU time is step 7's
/// alone: this process's since `cpu_base_ns`, plus the daemon's preparation, `prior_cpu_ns` up
/// to the fork, and the fork's own share, which the daemon writes to `fork_reader` once the
/// fork returns.
pub(crate) struct RestoreTiming {
    /// Monotonic start used for elapsed accounting.
    pub(crate) start_ns: i64,
    /// Readiness latency measured before deferred work.
    pub(crate) readiness_us: i64,
    /// CPU time accumulated before the fork.
    pub(crate) prior_cpu_ns: i64,
    /// Child process CPU-time baseline.
    cpu_base_ns: i64,
    /// Child-owned reader for the parent's at-fork CPU share.
    fork_reader: Option<FileDescriptor>,
}

/// Repair step 7's CPU time so far, in a process that `timing` describes. The read waits for
/// the daemon's fork share if the daemon has not yet written it.
pub(crate) fn deferred_restore_cpu_ns(timing: &RestoreTiming) -> i64 {
    let mut cpu = timing
        .prior_cpu_ns
        .wrapping_add(cpu_time_ns())
        .wrapping_sub(timing.cpu_base_ns);
    if let Some(reader) = &timing.fork_reader {
        let mut bytes = [0_u8; size_of::<i64>()];
        if reader.read_exact(&mut bytes).is_ok() {
            let fork_share = i64::from_ne_bytes(bytes);
            if fork_share > 0 {
                cpu = cpu.wrapping_add(fork_share);
            }
        }
    }
    cpu
}

/// Forks the repair step 7 worker at `SCHED_IDLE` for a daemon whose preparation started at
/// `cpu_start_ns`, its CPU clock, and completes `timing`'s CPU fields for the child. The parent
/// returns to normal priority as soon as the fork does, after `at_fork`, which stands for a
/// `pthread_atfork` parent handler. The fork costs the parent CPU time after the child's copy
/// of `timing` was taken, so the parent writes that share to a pipe that the child reads.
pub(crate) fn fork_deferred_restore(
    cpu_start_ns: i64,
    timing: &mut RestoreTiming,
    at_fork: impl FnOnce(),
) -> Result<ForkResult, SpawnError> {
    let pipe = sys::create_pipe().ok();
    timing.fork_reader = None;
    timing.cpu_base_ns = 0;
    let forked = {
        let _idle = sys::IdlePriority::enter();
        timing.prior_cpu_ns = cpu_time_ns().wrapping_sub(cpu_start_ns);
        let forked = fork_process();
        if matches!(forked, Ok(ForkResult::Parent(_))) {
            at_fork();
        }
        forked
    };
    match forked {
        Ok(ForkResult::Child) => {
            timing.fork_reader = pipe.map(|(reader, _writer)| reader);
        }
        Ok(ForkResult::Parent(_)) => {
            if let Some((_reader, writer)) = pipe {
                let share = cpu_time_ns()
                    .wrapping_sub(cpu_start_ns)
                    .wrapping_sub(timing.prior_cpu_ns);
                let _ = writer.write_all(&share.to_ne_bytes());
            }
        }
        Err(_) => {}
    }
    forked
}

/// Whether full deferred repair completed, was superseded, or failed closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestoreWork {
    /// Full checks, grace work, release and result commit completed.
    Completed,
    /// A later capture or restore owns every remaining side effect.
    Superseded,
    /// Current-owner repair failed.
    Failed,
}

/// Creates the worker's diagnostic and result fence without altering the daemon's runtime.
fn restore_runtime<'a>(runtime: &'a Runtime<'_>, owner: SuppressionOwner) -> Runtime<'a> {
    let fenced = Runtime::new(runtime.ops, runtime.report_only())
        .with_restore_owner(runtime.suppression(), owner);
    let fenced = if runtime.is_strict() {
        fenced.strict()
    } else {
        fenced
    };
    fenced.set_generation(owner.time_generation);
    fenced.inherit_async_output(runtime);
    fenced
}

/// Revalidates before slow work and after release without holding a lock across the work.
fn still_owned(
    runtime: &Runtime<'_>,
    owner: SuppressionOwner,
    released: bool,
) -> Result<bool, Errno> {
    let current = SUPPRESSION
        .lock_if_owner(owner, released, None)
        .map(|result| matches!(result, OwnerResult::Current(_)));
    if let Err(error) = current {
        runtime.repair_failure(
            ViolationCode::RepairSuppression,
            &system::describe(b"read restore owner: ", error),
        );
    }
    current
}

/// Repair step 7 runs after the 150-ms deferral at idle priority, with promotion after 100 ms.
/// The suppression owner fences entry, grace initiation, release, diagnostics and check commit.
/// Takeover never waits for a stale worker: it retires independently and is reaped by exact PID.
/// Its RCU temporary-setting cleanup is separately fenced and cannot restore a successor's
/// setting. Rollback uses this same work synchronously at normal priority with no deferral.
pub(crate) fn restore_work(
    runtime: &Runtime<'_>,
    work: RestoreObligation,
    with_deadline: bool,
    timing: &RestoreTiming,
) -> RestoreWork {
    restore_work_with(runtime, work.owner, |runtime| {
        restore_work_owned(runtime, work, with_deadline, timing)
    })
}

/// Keeps a fenced worker's strict violation for synchronous rollback instead of losing it
/// with the worker runtime. The daemon retains its normal enforcing/report-only behavior.
pub(super) fn restore_work_with(
    runtime: &Runtime<'_>,
    owner: SuppressionOwner,
    run: impl FnOnce(&Runtime<'_>) -> RestoreWork,
) -> RestoreWork {
    let worker = restore_runtime(runtime, owner);
    let result = run(&worker);
    runtime.inherit_violation(&worker);
    result
}

/// Runs full owner-fenced step 7 using the worker runtime constructed by `restore_work`.
fn restore_work_owned(
    runtime: &Runtime<'_>,
    work: RestoreObligation,
    with_deadline: bool,
    timing: &RestoreTiming,
) -> RestoreWork {
    let owner = work.owner;
    match still_owned(runtime, owner, true) {
        Ok(true) => {}
        Ok(false) => return RestoreWork::Superseded,
        Err(_) => return RestoreWork::Failed,
    }
    super::test_mode::snapshot_barrier(super::test_mode::BarrierPoint::WorkerEntered, owner);
    match still_owned(runtime, owner, true) {
        Ok(true) => {}
        Ok(false) => return RestoreWork::Superseded,
        Err(_) => return RestoreWork::Failed,
    }
    let mut checks = match Checks::load(Phase::Restore) {
        Ok(checks) => checks,
        Err(_) => {
            let mut checks = Checks::empty(Phase::Restore);
            checks.fail(runtime, CheckId::C6, "cannot read the CPU sets");
            checks
        }
    };
    if !checks.online.is_empty() {
        checks::run_restore_checks(runtime, &mut checks, work.new_cpus);
    }
    if checks.failures != 0 && !runtime.report_only() {
        return RestoreWork::Failed;
    }
    let elapsed = clock_ns(sys::Clock::Monotonic).wrapping_sub(timing.start_ns);
    let cpu = deferred_restore_cpu_ns(timing);
    let timeout =
        sys::read_number::<i64>(kernel::RCU_STALL_TIMEOUT).unwrap_or(DEFAULT_STALL_TIMEOUT_S);
    let normal = match SUPPRESSION.lock_if_owner(owner, true, None) {
        Ok(OwnerResult::Current(_lock)) => ForcedSetting::force(owner),
        Ok(OwnerResult::Superseded) => return RestoreWork::Superseded,
        Err(error) => {
            runtime.repair_failure(
                ViolationCode::RepairSuppression,
                &system::describe(b"begin restore grace work: ", error),
            );
            return RestoreWork::Failed;
        }
    };
    let released = normal.is_some_and(|normal| {
        let released = if with_deadline {
            release_with_deadline(timeout, owner)
        } else {
            grace_period_release()
        };
        normal.restore().is_ok() && released
    });
    match still_owned(runtime, owner, true) {
        Ok(true) => {}
        Ok(false) => return RestoreWork::Superseded,
        Err(_) => return RestoreWork::Failed,
    }
    if !released {
        runtime.repair_failure(
            ViolationCode::RepairSuppression,
            b"the RCU grace-period release failed",
        );
    }
    match release_suppression(owner) {
        Ok(OwnerResult::Current(())) => {}
        Ok(OwnerResult::Superseded) => return RestoreWork::Superseded,
        Err(error) => {
            runtime.repair_failure(
                ViolationCode::RepairSuppression,
                &system::describe(b"restore detectors: ", error),
            );
            return RestoreWork::Failed;
        }
    }
    let verdict = checks::check_timer_list(checks.online, checks::TIMER_LIST_WAIT);
    checks.record(runtime, verdict);
    if let Err(error) = checks::record_check(
        runtime,
        &checks,
        timing.readiness_us.wrapping_add(elapsed / NSEC_PER_USEC),
        cpu / NSEC_PER_USEC,
        0,
        0,
    ) {
        checks.fail(
            runtime,
            CheckId::C10,
            format!("cannot record the restore check: {}", error.desc()),
        );
    }
    match still_owned(runtime, owner, true) {
        Ok(false) => RestoreWork::Superseded,
        Ok(true) => restore_result(
            runtime.report_only(),
            released,
            checks.failures,
            runtime.has_violation(),
        ),
        Err(_) => RestoreWork::Failed,
    }
}

/// Classifies work only after detector release succeeded; report-only checks remain reports.
fn restore_result(
    report_only: bool,
    grace_succeeded: bool,
    failures: usize,
    violation: bool,
) -> RestoreWork {
    if report_only || (grace_succeeded && failures == 0 && !violation) {
        RestoreWork::Completed
    } else {
        RestoreWork::Failed
    }
}

/// Completes the superseded obligation before rollback may thaw or report usability.
pub(crate) fn rollback_restore(runtime: &Runtime<'_>, work: RestoreObligation) -> bool {
    let mut timing = inline_restore_timing(clock_ns(sys::Clock::Monotonic));
    timing.readiness_us = work.readiness_us;
    rollback_restore_with(
        work,
        || sys::set_scheduling_policy(None, sys::SchedulingPolicy::Normal),
        |work| restore_work(runtime, work, true, &timing),
        |owner| notify_rollback_completion(runtime, owner),
    )
}

/// Publishes completion before a wakeup, so even coalesced signals restart the current cadence.
fn notify_rollback_completion(runtime: &Runtime<'_>, owner: SuppressionOwner) -> bool {
    let Some(daemon) = running_daemon(checks::daemon_pid()) else {
        return runtime.report_only();
    };
    match SUPPRESSION.complete_restore(owner) {
        Ok(OwnerResult::Superseded) => true,
        Ok(OwnerResult::Current(())) if sys::queue_user_signal(daemon, owner.sequence).is_ok() => {
            true
        }
        _ => {
            runtime.repair_failure(
                ViolationCode::RepairSuppression,
                b"cannot notify the time daemon of completed rollback",
            );
            runtime.report_only()
        }
    }
}

/// Consumes an owner-fenced synchronous completion and applies normal step-7 cadence bookkeeping.
fn consume_completion(
    runtime: &Runtime<'_>,
    suppression: &system::Suppression<'_>,
    polls: &mut i32,
    last_accepted_ns: &mut Option<i64>,
    now: i64,
) -> Result<Option<SuppressionOwner>, Errno> {
    let Some(owner) = suppression.take_completion()? else {
        return Ok(None);
    };
    runtime.set_generation(owner.time_generation);
    *polls = 0;
    *last_accepted_ns = Some(now);
    Ok(Some(owner))
}

/// Ensures rollback's full work runs immediately at normal priority, including in seam tests.
fn rollback_restore_with(
    work: RestoreObligation,
    normal_priority: impl FnOnce(),
    run: impl FnOnce(RestoreObligation) -> RestoreWork,
    notify: impl FnOnce(SuppressionOwner) -> bool,
) -> bool {
    normal_priority();
    run(work) == RestoreWork::Completed && notify(work.owner)
}

/// The owner comparison and all detector writes share one lock, including timeout/reap callers.
fn release_suppression(owner: SuppressionOwner) -> Result<OwnerResult, Errno> {
    let mut first = true;
    let result = SUPPRESSION.release_if_owner(owner, None, |path, value| {
        if first {
            first = false;
            super::test_mode::snapshot_barrier(
                super::test_mode::BarrierPoint::ReleaseLockHeld,
                owner,
            );
        }
        sys::write_number(path, value)
    });
    if matches!(result, Ok(OwnerResult::Current(()))) && !first {
        super::test_mode::record_release(owner);
    }
    result
}

/// Consumes queued daemon signals and schedules restore work.
fn handle_signals(runtime: &Runtime<'_>, daemon: &mut Daemon) {
    while let Some(event) = daemon.signals.read() {
        match event.signal {
            Some(Signal::SIGTERM) => sys::exit_immediately(0),
            // A standard signal may coalesce with a captured old signal. Only the exact
            // owner's post-ack publication, not that wakeup alone, authorizes work.
            Some(Signal::SIGUSR1) => {
                let now = clock_ns(sys::Clock::Monotonic);
                match consume_completion(
                    runtime,
                    &SUPPRESSION,
                    &mut daemon.polls,
                    &mut daemon.last_accepted_ns,
                    now,
                ) {
                    Ok(Some(_)) => {
                        let _ = arm_timer(daemon);
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        runtime.repair_failure(
                            ViolationCode::RepairSuppression,
                            &system::describe(b"read restore completion: ", error),
                        );
                        continue;
                    }
                }
                match SUPPRESSION.pending_restore(if event.queued { event.value } else { 0 }) {
                    Ok(Some(work)) => {
                        daemon.last_accepted_ns = Some(now);
                        runtime.set_generation(work.owner.time_generation);
                        super::test_mode::snapshot_barrier(
                            super::test_mode::BarrierPoint::Queued,
                            work.owner,
                        );
                        daemon.restores.pending = Some(PendingRestore {
                            due_ns: now.wrapping_add(DEFERRED_START_NS),
                            work,
                        });
                    }
                    Ok(None) => {}
                    Err(error) => runtime.repair_failure(
                        ViolationCode::RepairSuppression,
                        &system::describe(b"read pending restore: ", error),
                    ),
                }
            }
            _ => {}
        }
    }
    if daemon.restores.advance(&mut LiveRestoreOps { runtime }) {
        daemon.polls = 0;
        let _ = arm_timer(daemon);
    }
}

/// Creates all daemon-owned signal and timer resources.
fn setup_daemon(kmsg: FileDescriptor, last_accepted_ns: Option<i64>) -> Result<Daemon, Errno> {
    sys::ignore_signals(&IGNORED_SIGNALS);
    let signals = SignalDescriptor::new(&DAEMON_SIGNALS)?;
    let timer = Timer::new()?;
    let daemon = Daemon {
        kmsg,
        signals,
        timer,
        polls: 0,
        last_accepted_ns,
        restores: RestoreJobs::default(),
    };
    sys::write_file(kernel::OOM_SCORE_ADJUSTMENT, OOM_SCORE_ADJUSTMENT)?;
    arm_timer(&daemon)?;
    Ok(daemon)
}

/// Opens the kernel log at its end, so that the violation watcher reads only later records.
fn open_kernel_log(runtime: &Runtime<'_>, checks: &mut Checks) -> Option<FileDescriptor> {
    let flags = OpenFlags::O_RDONLY | OpenFlags::O_NONBLOCK | OpenFlags::O_CLOEXEC;
    let log = sys::open(kernel::KERNEL_LOG_DEVICE, flags, Mode::empty()).and_then(|log| {
        log.seek_end()?;
        Ok(log)
    });
    match log {
        Ok(log) => Some(log),
        Err(error) => {
            checks.fail(
                runtime,
                CheckId::C4,
                format!(
                    "open {}: {}",
                    kernel::KERNEL_LOG_DEVICE.to_string_lossy(),
                    error.desc()
                ),
            );
            None
        }
    }
}

/// Runs the deferred boot checks from the monotonic `start_ns`, at idle priority until they end
/// or `IDLE_BOUND_NS` passes, and returns them with the kernel log that the daemon watches.
fn deferred_boot_checks(
    runtime: &Runtime<'_>,
    start_ns: i64,
    c12_failures: usize,
) -> (Checks, Option<FileDescriptor>) {
    let _promoter = Promoter::start(start_ns);
    let _idle = sys::IdlePriority::enter();
    sys::sleep_until_monotonic(start_ns);
    let mut checks = match Checks::load(Phase::Boot) {
        Ok(checks) => checks,
        Err(_) => {
            let mut checks = Checks::empty(Phase::Boot);
            checks.fail(runtime, CheckId::C1, "cannot read the CPU sets");
            sys::exit_immediately(1);
        }
    };
    checks.failures = c12_failures;
    // The buffer is allocated before the checks start their threads, as the C program did.
    let log_size = sys::kernel::kernel_log_size();
    let mut log_buffer = Vec::new();
    let buffer = match log_size {
        Ok(size) if size > 0 && log_buffer.try_reserve_exact(size).is_ok() => {
            log_buffer.resize(size, 0);
            Some(log_buffer.as_mut_slice())
        }
        _ => None,
    };
    let kmsg = open_kernel_log(runtime, &mut checks);
    let log = kmsg.is_some().then_some(BootLog {
        // A size that `klogctl` could not report is its failure result, -1.
        size: log_size.map_or(-1, |size| size as i64),
        buffer,
    });
    checks::run_boot_checks(runtime, &mut checks, log);
    (checks, kmsg)
}

/// Runs the deferred boot checks of the cold boot `boot`, in the child that
/// [`TimeAbi::start_daemon`](super::TimeAbi::start_daemon) forked, and then becomes the time
/// daemon, whose discipline starts from the cold boot's initial sample, if any.
pub(crate) fn boot_checker(runtime: &Runtime<'_>, boot: &ColdBoot) -> ! {
    let c12_ns = clock_ns(sys::Clock::Monotonic).wrapping_sub(boot.start_ns);
    let start = clock_ns(sys::Clock::Monotonic).wrapping_add(DEFERRED_START_NS);
    let cpu_start = cpu_time_ns();
    runtime.set_async_output(true);
    let detached = {
        let flags = OpenFlags::O_RDWR | OpenFlags::O_CLOEXEC;
        let null = sys::open(kernel::NULL_DEVICE, flags, Mode::empty()).ok();
        sys::detach(null.as_ref())
    };
    if detached.is_err() {
        sys::exit_immediately(1);
    }
    let (mut checks, kmsg) = deferred_boot_checks(runtime, start, boot.failures);
    let daemon = kmsg.and_then(|kmsg| match become_daemon(kmsg, boot.accepted_ns) {
        Ok(daemon) => Some(daemon),
        Err(error) => {
            checks.fail(
                runtime,
                CheckId::C10,
                format!("cannot start the time daemon: {}", error.desc()),
            );
            None
        }
    });
    if let Err(error) = checks::record_check(
        runtime,
        &checks,
        c12_ns.wrapping_add(clock_ns(sys::Clock::Monotonic).wrapping_sub(start)) / NSEC_PER_USEC,
        boot.cpu_ns
            .wrapping_add(cpu_time_ns().wrapping_sub(cpu_start))
            / NSEC_PER_USEC,
        checks.tsc_hz,
        checks.lapic_hz,
    ) {
        checks.fail(
            runtime,
            CheckId::C10,
            format!("cannot publish the time state: {}", error.desc()),
        );
    }
    if let Some(daemon) = daemon {
        daemon_loop(runtime, daemon);
    }
    sys::exit_immediately(1)
}

/// Completes daemon setup, takes the daemon's command name, by which the published process
/// identifier is recognized whichever program started the daemon, and atomically publishes the
/// identifier. The discipline starts from the sample accepted at the monotonic
/// `last_accepted_ns`, if any.
fn become_daemon(kmsg: FileDescriptor, last_accepted_ns: Option<i64>) -> Result<Daemon, Errno> {
    let daemon = setup_daemon(kmsg, last_accepted_ns)?;
    sys::set_command_name(DAEMON_NAME)?;
    system::replace_file(
        DAEMON_PID_PATH,
        DAEMON_PID_TEMP_PATH,
        &sys::current_process().line(),
    )?;
    Ok(daemon)
}

/// Converts an absolute monotonic nanosecond deadline to a poll timeout, rounded up to whole
/// milliseconds, the unit of `poll`, so that the daemon does not wake before it.
fn timeout_until(deadline_ns: i64) -> Duration {
    /// The longest timeout that `poll` takes, in milliseconds.
    const POLL_TIMEOUT_MAX_MS: u64 = i32::MAX as u64;
    let remaining = deadline_ns.wrapping_sub(clock_ns(sys::Clock::Monotonic));
    let remaining = u64::try_from(remaining).unwrap_or(0);
    Duration::from_millis(
        remaining
            .div_ceil(NSEC_PER_MSEC as u64)
            .min(POLL_TIMEOUT_MAX_MS),
    )
}

/// Runs the kernel watcher, discipline poller, and restore-worker coordinator.
fn daemon_loop(runtime: &Runtime<'_>, mut daemon: Daemon) -> ! {
    loop {
        let timeout = daemon.restores.deadline().map(timeout_until);
        let events = match sys::poll(
            [
                Pollable::File(&daemon.kmsg),
                Pollable::Signals(&daemon.signals),
                Pollable::Timer(&daemon.timer),
            ],
            timeout,
        ) {
            Ok(events) => events,
            Err(Errno::EINTR) => Default::default(),
            Err(_) => {
                thread::sleep(POLL_RETRY);
                continue;
            }
        };
        let [log, signals, timer] = events;
        if log.readable || log.error {
            watch_kernel_log(runtime, &daemon);
        }
        if signals.readable {
            handle_signals(runtime, &mut daemon);
        }
        if timer.readable {
            daemon.timer.consume();
            discipline_poll(runtime, &mut daemon);
            let _ = arm_timer(&daemon);
        }
        if daemon.restores.advance(&mut LiveRestoreOps { runtime }) {
            daemon.polls = 0;
            let _ = arm_timer(&daemon);
        }
    }
}

/// Returns the recorded `daemon` while it runs.
pub(crate) fn running_daemon(daemon: Option<ProcessId>) -> Option<ProcessId> {
    daemon.filter(|&process| sys::process_exists(process))
}

/// Repair step 6: acknowledges the restore through the snapshot port, when the host gated its
/// input, and ends the port transaction.
pub(crate) fn acknowledge_restore(ports: PortAccess<'_>) {
    ports.write_u8(Port::Snapshot, SNAPSHOT_ACKNOWLEDGE);
}

/// Publishes this exact owner after acknowledgement, then wakes the daemon. Publishing first
/// makes standard-signal coalescing safe even when the delivered payload belongs to old work.
pub(crate) fn queue_restore(
    suppression: &system::Suppression<'_>,
    daemon: ProcessId,
    owner: SuppressionOwner,
) -> Result<(), Errno> {
    match suppression.queue_restore(owner)? {
        OwnerResult::Current(()) => sys::queue_user_signal(daemon, owner.sequence),
        OwnerResult::Superseded => Ok(()),
    }
}

/// Repair steps 6 and 7 of a restore that a capture finishes, on the readiness path: the
/// acknowledgement through the snapshot port when `acknowledge`, in a port transaction of its
/// own, and then the handoff of step 7 to `daemon`. Returns whether it finished the restore.
///
/// When the acknowledgement cannot take the port permission, it neither acknowledges nor
/// signals, and the restore stays unfinished, as without a daemon: the caller's own finish then
/// takes the permission again, and reports a failure. A handoff that fails after the
/// acknowledgement fails check C10, which stops the VM unless report-only, and the restore
/// still counts as finished, so that the caller does not acknowledge it again.
pub(crate) fn finish_restore(
    runtime: &Runtime<'_>,
    daemon: ProcessId,
    acknowledge: bool,
    start_ns: i64,
) -> bool {
    finish_restore_with(runtime, &SUPPRESSION, daemon, acknowledge, || {
        let readiness = clock_ns(sys::Clock::Monotonic).wrapping_sub(start_ns) / NSEC_PER_USEC;
        SUPPRESSION.begin_restore(
            u64::from(runtime.generation()),
            super::cpu_mask::CpuMask::EMPTY,
            readiness,
        )
    })
}

/// Runs the --finish owner transition after port acquisition and before acknowledgement.
fn finish_restore_with(
    runtime: &Runtime<'_>,
    suppression: &system::Suppression<'_>,
    daemon: ProcessId,
    acknowledge: bool,
    begin: impl FnOnce() -> Result<RestoreObligation, Errno>,
) -> bool {
    let ports = if acknowledge {
        let Ok(ports) = runtime.open_ports() else {
            return false;
        };
        Some(ports)
    } else {
        None
    };
    // V-13: the --finish route has no restore-record file, but must transfer the same
    // suppression owner before acknowledgement and the deferred-work signal.
    let restore = match begin() {
        Ok(restore) => restore,
        Err(error) => {
            drop(ports);
            runtime.repair_failure(
                ViolationCode::RepairSuppression,
                &system::describe(b"begin restore suppression: ", error),
            );
            return false;
        }
    };
    if let Some(ports) = ports {
        acknowledge_restore(ports);
    }
    super::test_mode::record_ready(restore.owner, acknowledge);
    if queue_restore(suppression, daemon, restore.owner).is_err() {
        let mut checks = Checks::empty(Phase::Restore);
        checks.fail(runtime, CheckId::C10, "the time daemon is not running");
    }
    true
}

/// Constructs accounting for an inline report-only restore.
pub(crate) fn inline_restore_timing(start_ns: i64) -> RestoreTiming {
    let now = clock_ns(sys::Clock::Monotonic);
    RestoreTiming {
        start_ns: now,
        readiness_us: now.wrapping_sub(start_ns) / NSEC_PER_USEC,
        prior_cpu_ns: 0,
        cpu_base_ns: cpu_time_ns(),
        fork_reader: None,
    }
}

/// Returns the accounting that a test of `fork_deferred_restore` starts from, which the fork
/// completes.
pub(crate) fn empty_restore_timing() -> RestoreTiming {
    RestoreTiming {
        start_ns: 0,
        readiness_us: 0,
        prior_cpu_ns: 0,
        cpu_base_ns: 0,
        fork_reader: None,
    }
}

#[cfg(test)]
pub(crate) mod tests;
