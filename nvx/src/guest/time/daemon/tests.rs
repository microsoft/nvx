use super::*;
use crate::guest::sys::{ClockAdjustment, FrequencyHold};
use crate::guest::time::system::tests::FakeOps;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

#[test]
fn daemon_timing_constants_match_the_abi() {
    assert_eq!((SAMPLE_BOUND_NS, SAMPLE_ATTEMPTS), (100_000, 3));
    assert_eq!(SYNCHRONIZED_AGE_NS, 128_000_000_000);
    assert_eq!(
        (FAST_PERIOD.as_secs(), SLOW_PERIOD.as_secs(), FAST_POLLS),
        (16, 64, 4)
    );
}

/// A sample of the host clock whose disruption counter is `disruption`, 1.5 µs ahead of the
/// wall clock, and whose host correction asks for 100 ppm.
fn polled(disruption: u32) -> BestSample {
    BestSample {
        theta: 1_500,
        epsilon: 900,
        host: decoders::HostClock {
            disruption,
            correction: 6_553_600,
            ..decoders::HostClock::default()
        },
        frequency: 6_553_600,
        limited: false,
        test_hooks: false,
    }
}

#[test]
fn a_poll_records_its_sample_and_reports_a_disruption() {
    let mut state = TimeState::default();
    let accepted = |disruption, step_realtime_ns| PollOutcome::Accepted {
        sample: polled(disruption),
        step_realtime_ns,
    };
    // The first accepted sample sets the disruption counter, and is no disruption.
    assert!(!apply_poll(&mut state, &accepted(5, None), true));
    assert_eq!((state.samples, state.host_disruption), (1, 5));
    assert_eq!((state.offset_ns, state.frequency_ppb), (1_500, 100_000));
    assert!(!apply_poll(&mut state, &accepted(5, None), true));
    assert_eq!(state.discontinuities, 0);
    // A changed counter is a disruption, and a step a discontinuity.
    assert!(apply_poll(&mut state, &accepted(6, Some(42)), true));
    assert_eq!((state.host_disruption, state.discontinuities), (6, 1));
    assert_eq!(state.last_discontinuity, Discontinuity::Step);
    assert_eq!(
        (state.last_step_ns, state.last_step_realtime_ns),
        (1_500, 42)
    );
    // A rejection keeps the counter, and records its reason.
    for reason in [
        SampleRejection::Uncertain,
        SampleRejection::Tsc,
        SampleRejection::Invalid,
    ] {
        assert!(!apply_poll(
            &mut state,
            &PollOutcome::Rejected(reason),
            false
        ));
        assert_eq!(state.last_sample_error, reason);
    }
    assert_eq!(
        (state.samples, state.rejected_samples, state.synchronized),
        (3, 3, false)
    );
    assert!(!apply_poll(&mut state, &accepted(6, None), true));
    assert_eq!(state.last_sample_error, SampleRejection::None);
}

#[test]
fn a_correction_slews_or_steps_while_holding_the_host_frequency() {
    let ops = FakeOps::new([]);
    let runtime = Runtime::new(&ops, false);
    let PollOutcome::Accepted {
        step_realtime_ns: None,
        ..
    } = correct_clock(&runtime, polled(0), true)
    else {
        panic!("the slew was not accepted");
    };
    let far = BestSample {
        theta: -1_128_000_000,
        ..polled(0)
    };
    let PollOutcome::Accepted {
        step_realtime_ns: Some(_),
        ..
    } = correct_clock(&runtime, far, false)
    else {
        panic!("the step was not accepted");
    };
    let hold = FrequencyHold {
        scaled_ppm: 6_553_600,
        maximum_error_us: 1,
        estimated_error_us: 1,
    };
    assert_eq!(
        ops.adjustments.lock().unwrap().as_slice(),
        [
            ClockAdjustment::Slew {
                offset_ns: 1_500,
                time_constant: 4,
                hold: FrequencyHold {
                    maximum_error_us: 3,
                    ..hold
                },
            },
            ClockAdjustment::Step {
                seconds: -2,
                nanoseconds: 872_000_000,
            },
            ClockAdjustment::Frequency(hold),
        ]
    );
}

/// One selected sample or its failure.
type PollSample = Result<(SampleResult, BestSample), SampleError>;

/// One poll's inputs and state, without guest paths, timers, or signal handlers.
struct FakePollOps {
    /// The sample result, consumed once.
    sample: RefCell<Option<PollSample>>,
    /// In-memory counterpart of the persisted state.
    state: RefCell<TimeState>,
    /// Lock, sample, state-update, and unlock order.
    events: Rc<RefCell<Vec<&'static str>>>,
    /// Whether the sample transaction is still locked.
    locked: Rc<Cell<bool>>,
    /// Failure to acquire the sample transaction lock.
    lock_error: Option<Errno>,
    /// Failure before the state update runs.
    state_lock_error: Option<Errno>,
    /// Failure to persist the updated state.
    state_store_error: Option<Errno>,
    /// Scripted monotonic time.
    now: i64,
    /// Number of monotonic-clock reads.
    clock_reads: Cell<usize>,
    /// Generation required by the sample request.
    generation: u32,
}

impl FakePollOps {
    /// Supplies one sample result and an initially empty time state.
    fn new(sample: PollSample) -> Self {
        Self {
            sample: RefCell::new(Some(sample)),
            state: RefCell::new(TimeState::default()),
            events: Rc::default(),
            locked: Rc::default(),
            lock_error: None,
            state_lock_error: None,
            state_store_error: None,
            now: 200_000_000_000,
            clock_reads: Cell::new(0),
            generation: 0,
        }
    }
}

/// Records when a poll releases its sample lock.
struct PollGuard {
    /// The poll's operation order.
    events: Rc<RefCell<Vec<&'static str>>>,
    /// Whether the sample transaction is still locked.
    locked: Rc<Cell<bool>>,
}

impl Drop for PollGuard {
    fn drop(&mut self) {
        assert!(self.locked.replace(false));
        self.events.borrow_mut().push("unlock");
    }
}

impl PollOps for FakePollOps {
    type Guard = PollGuard;

    fn lock_portb(&self) -> Result<Self::Guard, Errno> {
        self.events.borrow_mut().push("lock");
        if let Some(error) = self.lock_error {
            return Err(error);
        }
        assert!(!self.locked.replace(true));
        Ok(PollGuard {
            events: Rc::clone(&self.events),
            locked: Rc::clone(&self.locked),
        })
    }

    fn best_sample(
        &self,
        _: &Runtime<'_>,
        attempts: usize,
        bound_ns: i64,
        generation: u32,
    ) -> Result<(SampleResult, BestSample), SampleError> {
        assert!(self.locked.get());
        assert_eq!(
            (attempts, bound_ns, generation),
            (3, 100_000, self.generation)
        );
        self.events.borrow_mut().push("sample");
        self.sample.borrow_mut().take().expect("one sample request")
    }

    fn monotonic_ns(&self) -> i64 {
        self.clock_reads.set(self.clock_reads.get() + 1);
        self.now
    }

    fn state_apply(&self, update: impl FnOnce(&mut TimeState)) -> Result<(), Errno> {
        assert_eq!(self.locked.get(), self.lock_error.is_none());
        self.events.borrow_mut().push("state");
        if let Some(error) = self.state_lock_error {
            return Err(error);
        }
        let mut state = self.state.borrow().clone();
        update(&mut state);
        if let Some(error) = self.state_store_error {
            return Err(error);
        }
        *self.state.borrow_mut() = state;
        Ok(())
    }
}

/// Runtime operations with no kernel stall reported.
fn poll_runtime_ops() -> FakeOps {
    let mut ops = FakeOps::new([]);
    ops.numbers
        .insert(kernel::RCU_STALL_COUNT.to_owned(), Ok(0));
    ops
}

#[test]
fn discipline_polls_accept_samples_with_the_initial_and_steady_correction_modes() {
    for (prior_polls, time_constant) in [(0, 4), (3, 4), (4, 6)] {
        let ops = poll_runtime_ops();
        let runtime = Runtime::new(&ops, true);
        runtime.set_generation(7);
        let mut poll = FakePollOps::new(Ok((SampleResult::Accepted, polled(5))));
        poll.generation = 7;
        let mut polls = prior_polls;
        let mut last = None;
        discipline_poll_with(&runtime, &mut polls, &mut last, &poll);
        assert_eq!((polls, last), (prior_polls + 1, Some(poll.now)));
        let state = poll.state.borrow();
        assert_eq!(
            (state.samples, state.rejected_samples, state.synchronized),
            (1, 0, true)
        );
        assert_eq!(state.host_disruption, 5);
        assert_eq!(state.offset_ns, 1_500);
        assert!(matches!(
            ops.adjustments.lock().unwrap().as_slice(),
            [ClockAdjustment::Slew { time_constant: actual, .. }] if *actual == time_constant
        ));
        assert_eq!(*poll.events.borrow(), ["lock", "sample", "state", "unlock"]);
        assert!(!poll.locked.get());
    }
}

#[test]
fn discipline_polls_record_rejections_without_refreshing_the_last_accepted_time() {
    for (sample, reason) in [
        (
            Ok((SampleResult::Wide, polled(0))),
            SampleRejection::Uncertain,
        ),
        (Err(SampleError::NoTimeWindow(0)), SampleRejection::Invalid),
        (
            Err(SampleError::TscRate(Err(Errno::EIO))),
            SampleRejection::Invalid,
        ),
        (
            Err(SampleError::Invalid(Some(decoders::TimeSampleError::Tsc {
                tsc: 3,
                before: 1,
                after: 2,
            }))),
            SampleRejection::Tsc,
        ),
        (
            Err(SampleError::Ports(PortError::Grant(Errno::EACCES))),
            SampleRejection::Invalid,
        ),
    ] {
        let ops = poll_runtime_ops();
        let poll = FakePollOps::new(sample);
        let mut polls = 0;
        let prior = Some(poll.now - 1);
        let mut last = prior;
        discipline_poll_with(&Runtime::new(&ops, true), &mut polls, &mut last, &poll);
        let state = poll.state.borrow();
        assert_eq!(
            (
                state.samples,
                state.rejected_samples,
                state.last_sample_error
            ),
            (0, 1, reason)
        );
        assert!(state.synchronized);
        assert_eq!((polls, last), (1, prior));
        assert!(ops.adjustments.lock().unwrap().is_empty());
        assert_eq!(*poll.events.borrow(), ["lock", "sample", "state", "unlock"]);
    }
}

#[test]
fn discipline_polls_expire_synchronization_only_after_the_allowed_sample_age() {
    for (age, synchronized) in [
        (None, false),
        (Some(127_999_999_999), true),
        (Some(128_000_000_000), true),
        (Some(128_000_000_001), false),
    ] {
        let ops = poll_runtime_ops();
        let poll = FakePollOps::new(Err(SampleError::Invalid(None)));
        let mut polls = 4;
        let prior = age.map(|age| poll.now - age);
        let mut last = prior;
        discipline_poll_with(&Runtime::new(&ops, true), &mut polls, &mut last, &poll);
        assert_eq!(poll.state.borrow().synchronized, synchronized);
        assert_eq!((polls, last), (5, prior));
    }
}

#[test]
fn discipline_polls_restart_fast_sampling_only_after_an_established_disruption() {
    for (samples, disruption, expected_polls) in [(0, 4, 5), (1, 5, 5), (1, 4, 0)] {
        let ops = poll_runtime_ops();
        let poll = FakePollOps::new(Ok((SampleResult::Accepted, polled(5))));
        {
            let mut state = poll.state.borrow_mut();
            state.samples = samples;
            state.host_disruption = disruption;
        }
        let mut polls = 4;
        let mut last = None;
        discipline_poll_with(&Runtime::new(&ops, true), &mut polls, &mut last, &poll);
        assert_eq!(polls, expected_polls);
        assert_eq!(poll.state.borrow().samples, samples + 1);
        assert_eq!(poll.state.borrow().host_disruption, 5);
    }
}

#[test]
fn discipline_polls_leave_state_unchanged_for_another_vm_generation() {
    let ops = poll_runtime_ops();
    let poll = FakePollOps::new(Err(SampleError::Generation {
        sample: 8,
        expected: 7,
    }));
    let before = poll.state.borrow().to_string();
    let mut polls = 3;
    let mut last = Some(42);
    discipline_poll_with(&Runtime::new(&ops, true), &mut polls, &mut last, &poll);
    assert_eq!((polls, last), (4, Some(42)));
    assert_eq!(poll.state.borrow().to_string(), before);
    assert_eq!(poll.clock_reads.get(), 0);
    assert!(ops.adjustments.lock().unwrap().is_empty());
    assert_eq!(*poll.events.borrow(), ["lock", "sample", "unlock"]);
    assert!(!poll.locked.get());
}

#[test]
fn discipline_polls_skip_sampling_when_the_transaction_lock_fails() {
    let ops = poll_runtime_ops();
    let mut poll = FakePollOps::new(Ok((SampleResult::Accepted, polled(0))));
    poll.lock_error = Some(Errno::EACCES);
    let mut polls = 0;
    let mut last = None;
    discipline_poll_with(&Runtime::new(&ops, true), &mut polls, &mut last, &poll);
    assert!(poll.sample.borrow().is_some());
    assert!(ops.adjustments.lock().unwrap().is_empty());
    let state = poll.state.borrow();
    assert_eq!(
        (state.rejected_samples, state.last_sample_error),
        (1, SampleRejection::Invalid)
    );
    assert!(!state.synchronized);
    assert_eq!((polls, last), (1, None));
    assert_eq!(*poll.events.borrow(), ["lock", "state"]);
}

#[test]
fn discipline_polls_reject_failed_clock_adjustments_without_marking_acceptance() {
    let mut ops = poll_runtime_ops();
    ops.adjust_error = Some(Errno::EACCES);
    let poll = FakePollOps::new(Ok((SampleResult::Accepted, polled(0))));
    let mut polls = 0;
    let mut last = None;
    discipline_poll_with(&Runtime::new(&ops, true), &mut polls, &mut last, &poll);
    let state = poll.state.borrow();
    assert_eq!(
        (
            state.samples,
            state.rejected_samples,
            state.last_sample_error
        ),
        (0, 1, SampleRejection::Invalid)
    );
    assert!(!state.synchronized);
    assert_eq!(last, None);
    assert_eq!(ops.adjustments.lock().unwrap().len(), 1);
    assert_eq!(*poll.events.borrow(), ["lock", "sample", "state", "unlock"]);
}

#[test]
fn discipline_polls_keep_existing_behavior_when_state_locking_or_storage_fails() {
    for before_update in [true, false] {
        let ops = poll_runtime_ops();
        let mut poll = FakePollOps::new(Ok((SampleResult::Accepted, polled(5))));
        poll.state.borrow_mut().samples = 1;
        if before_update {
            poll.state_lock_error = Some(Errno::EACCES);
        } else {
            poll.state_store_error = Some(Errno::ENOSPC);
        }
        let before = poll.state.borrow().to_string();
        let mut polls = 4;
        let mut last = None;
        discipline_poll_with(&Runtime::new(&ops, true), &mut polls, &mut last, &poll);
        assert_eq!(polls, if before_update { 5 } else { 0 });
        assert_eq!(last, Some(poll.now));
        assert_eq!(poll.state.borrow().to_string(), before);
        assert_eq!(*poll.events.borrow(), ["lock", "sample", "state", "unlock"]);
        assert!(!poll.locked.get());
    }
}

#[test]
fn discipline_polls_report_stalls_but_treat_an_unreadable_counter_as_zero() {
    for stalls in [Ok(2), Ok(0), Err(Errno::EACCES)] {
        let mut ops = poll_runtime_ops();
        ops.numbers
            .insert(kernel::RCU_STALL_COUNT.to_owned(), stalls);
        let poll = FakePollOps::new(Err(SampleError::Invalid(None)));
        let mut polls = 0;
        let mut last = None;
        discipline_poll_with(&Runtime::new(&ops, true), &mut polls, &mut last, &poll);
        let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
        if stalls == Ok(2) {
            assert!(console.contains("G_RCU_STALL"), "{console}");
            assert!(console.contains("source=watcher"), "{console}");
            assert!(console.contains("phase=runtime"), "{console}");
            assert!(console.contains("rcu_stall_count is 2"), "{console}");
        } else {
            assert!(console.is_empty(), "{console}");
        }
        assert_eq!(poll.state.borrow().rejected_samples, 1);
    }
}

#[test]
fn discipline_polls_log_port_release_failures_without_logging_other_sample_errors() {
    for revoke in [true, false] {
        let ops = poll_runtime_ops();
        let error = if revoke {
            PortError::Revoke(Errno::ENOMEM)
        } else {
            PortError::Grant(Errno::ENOMEM)
        };
        let poll = FakePollOps::new(Err(SampleError::Ports(error)));
        let mut polls = 0;
        let mut last = None;
        discipline_poll_with(&Runtime::new(&ops, true), &mut polls, &mut last, &poll);
        let log = String::from_utf8(ops.kernel_log.lock().unwrap().clone()).unwrap();
        if revoke {
            assert!(
                log.contains(&format!(
                    "nvx-time: ioperm revoke: {}\n",
                    Errno::ENOMEM.desc()
                )),
                "{log}"
            );
        } else {
            assert!(log.is_empty(), "{log}");
        }
        assert_eq!(
            poll.state.borrow().last_sample_error,
            SampleRejection::Invalid
        );
        assert_eq!(*poll.events.borrow(), ["lock", "sample", "state", "unlock"]);
    }
}

/// Scripted restore work without guest files, processes, or detector changes.
struct FakeRestoreOps {
    /// Processor information or its load failure.
    checks: Result<Checks, Errno>,
    /// Coordinator operation order.
    events: RefCell<Vec<&'static str>>,
    /// Monotonic time, advanced by simulated cleanup.
    now: Cell<i64>,
    /// Whether grace-period cleanup succeeds.
    released: bool,
    /// Deadline requested by the coordinator, if any.
    timeout: Cell<Option<i64>>,
    /// Check information and timing supplied for persistence.
    recorded: RefCell<Option<(Checks, i64, i64)>>,
    /// Failure to persist the check result.
    record_error: Option<Errno>,
}

impl FakeRestoreOps {
    /// Supplies a successful restore for processor zero.
    fn new() -> Self {
        let mut checks = Checks::empty(Phase::Restore);
        checks.possible = 2;
        checks.online = CpuMask::EMPTY.with(0);
        Self {
            checks: Ok(checks),
            events: RefCell::new(Vec::new()),
            now: Cell::new(4_567_890),
            released: true,
            timeout: Cell::new(None),
            recorded: RefCell::new(None),
            record_error: None,
        }
    }
}

impl RestoreOps for FakeRestoreOps {
    fn load_checks(&self, phase: Phase) -> Result<Checks, Errno> {
        assert_eq!(phase, Phase::Restore);
        self.events.borrow_mut().push("load");
        self.checks.clone()
    }

    fn run_checks(&self, _: &Runtime<'_>, checks: &mut Checks, new_cpus: CpuMask) {
        assert_eq!(checks.phase, Phase::Restore);
        assert_eq!(checks.online, CpuMask::EMPTY.with(0));
        assert_eq!(new_cpus, CpuMask::EMPTY.with(1));
        self.events.borrow_mut().push("checks");
    }

    fn monotonic_ns(&self) -> i64 {
        self.events.borrow_mut().push("clock");
        self.now.get()
    }

    fn cpu_ns(&self, timing: &RestoreTiming) -> i64 {
        assert_eq!(timing.start_ns, 1_000_123);
        self.events.borrow_mut().push("cpu");
        2_345_678
    }

    fn release_with_deadline(&self, timeout_s: i64) -> bool {
        self.events.borrow_mut().push("deadline");
        self.timeout.set(Some(timeout_s));
        self.now.set(self.now.get() + NSEC_PER_SEC);
        self.released
    }

    fn grace_period_release(&self) -> bool {
        self.events.borrow_mut().push("grace");
        self.now.set(self.now.get() + NSEC_PER_SEC);
        self.released
    }

    fn release_suppression(&self, _: &Runtime<'_>) {
        self.events.borrow_mut().push("suppression");
    }

    fn record_check(
        &self,
        _: &Runtime<'_>,
        checks: &Checks,
        elapsed_us: i64,
        cpu_us: i64,
    ) -> Result<(), Errno> {
        self.events.borrow_mut().push("record");
        *self.recorded.borrow_mut() = Some((checks.clone(), elapsed_us, cpu_us));
        self.record_error.map_or(Ok(()), Err)
    }
}

/// Supplies a valid timer record and a seven-second stall timeout.
fn restore_runtime_ops() -> FakeOps {
    let mut ops = FakeOps::new([]);
    ops.numbers
        .insert(kernel::RCU_STALL_TIMEOUT.to_owned(), Ok(7));
    ops.files.insert(
        kernel::TIMER_LIST.to_owned(),
        Ok(
            b"Tick Device: mode: 1\nPer CPU device: 0\nClock Event Device: lapic\n\
             mode: 3\nevent_handler: hrtimer_interrupt\n"
                .to_vec(),
        ),
    );
    ops
}

/// Distinct start and readiness times for checking elapsed accounting.
fn restore_timing() -> RestoreTiming {
    RestoreTiming {
        start_ns: 1_000_123,
        readiness_us: 37,
        ..empty_restore_timing()
    }
}

#[test]
fn restore_work_runs_checks_and_records_timing_before_cleanup() {
    for (with_deadline, timeout) in [(false, Ok(7)), (true, Ok(7)), (true, Err(Errno::EACCES))] {
        let mut ops = restore_runtime_ops();
        ops.numbers
            .insert(kernel::RCU_STALL_TIMEOUT.to_owned(), timeout);
        let work = FakeRestoreOps::new();
        assert!(restore_work(
            &Runtime::new(&ops, true),
            CpuMask::EMPTY.with(1),
            with_deadline,
            &restore_timing(),
            &work,
        ));
        let recorded = work.recorded.borrow();
        let (checks, elapsed_us, cpu_us) = recorded.as_ref().unwrap();
        assert_eq!(checks.phase, Phase::Restore);
        assert_eq!(checks.online, CpuMask::EMPTY.with(0));
        assert_eq!(checks.failures, 0);
        assert_eq!((*elapsed_us, *cpu_us), (3_604, 2_345));
        assert_eq!(
            work.timeout.get(),
            with_deadline.then_some(timeout.unwrap_or(DEFAULT_STALL_TIMEOUT_S))
        );
        assert_eq!(
            *work.events.borrow(),
            [
                "load",
                "checks",
                "clock",
                "cpu",
                if with_deadline { "deadline" } else { "grace" },
                "suppression",
                "record",
            ]
        );
        assert!(ops.console.lock().unwrap().is_empty());
    }
}

#[test]
fn restore_work_reports_unreadable_cpu_sets_and_skips_processor_checks() {
    let ops = restore_runtime_ops();
    let mut work = FakeRestoreOps::new();
    work.checks = Err(Errno::EACCES);
    assert!(restore_work(
        &Runtime::new(&ops, true),
        CpuMask::EMPTY.with(1),
        false,
        &restore_timing(),
        &work,
    ));
    assert!(!work.events.borrow().contains(&"checks"));
    let recorded = work.recorded.borrow();
    let (checks, _, _) = recorded.as_ref().unwrap();
    assert!(checks.online.is_empty());
    assert_eq!(checks.failures, 1);
    let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
    assert!(console.contains("G_CONFORMANCE_C6"), "{console}");
    assert!(console.contains("phase=restore"), "{console}");
    assert!(console.contains("cannot read the CPU sets"), "{console}");
}

#[test]
fn restore_work_reports_failed_cleanup_but_still_releases_suppression_and_records() {
    let ops = restore_runtime_ops();
    let mut work = FakeRestoreOps::new();
    work.released = false;
    assert!(!restore_work(
        &Runtime::new(&ops, true),
        CpuMask::EMPTY.with(1),
        false,
        &restore_timing(),
        &work,
    ));
    assert!(work.events.borrow().ends_with(&["suppression", "record"]));
    let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
    assert!(console.contains("G_REPAIR_SUPPRESSION"), "{console}");
    assert!(console.contains("phase=restore"), "{console}");
    assert!(
        console.contains("the RCU grace-period release failed"),
        "{console}"
    );
}

#[test]
fn restore_work_records_timer_check_failures() {
    let mut ops = restore_runtime_ops();
    ops.files
        .insert(kernel::TIMER_LIST.to_owned(), Err(Errno::EACCES));
    let work = FakeRestoreOps::new();
    assert!(restore_work(
        &Runtime::new(&ops, true),
        CpuMask::EMPTY.with(1),
        false,
        &restore_timing(),
        &work,
    ));
    assert_eq!(work.recorded.borrow().as_ref().unwrap().0.failures, 1);
    let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
    assert!(console.contains("G_CONFORMANCE_C7"), "{console}");
    assert!(console.contains("phase=restore"), "{console}");
    assert!(console.contains("/proc/timer_list"), "{console}");
}

#[test]
fn restore_work_reports_failed_recording_without_changing_the_cleanup_result() {
    let ops = restore_runtime_ops();
    let mut work = FakeRestoreOps::new();
    work.record_error = Some(Errno::ENOSPC);
    assert!(restore_work(
        &Runtime::new(&ops, true),
        CpuMask::EMPTY.with(1),
        false,
        &restore_timing(),
        &work,
    ));
    let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
    assert!(console.contains("G_CONFORMANCE_C10"), "{console}");
    assert!(
        console.contains(&format!(
            "cannot record the restore check: {}",
            Errno::ENOSPC.desc()
        )),
        "{console}"
    );
}

#[test]
fn poll_deadlines_round_up_to_milliseconds() {
    let now = clock_ns(sys::Clock::Monotonic);
    assert_eq!(timeout_until(now - 1), Duration::ZERO);
    let soon = timeout_until(now + NSEC_PER_MSEC / 2);
    assert!(soon <= Duration::from_millis(1), "{soon:?}");
    assert_eq!(
        timeout_until(i64::MAX),
        Duration::from_millis(i32::MAX as u64)
    );
}

#[test]
fn a_dropped_promoter_cancels_its_promotion() {
    let far = clock_ns(sys::Clock::Monotonic) + 10 * NSEC_PER_SEC;
    let started = std::time::Instant::now();
    drop(Promoter::start(far).unwrap());
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_failed_revocation_stops_the_daemon_before_it_starts_anything() {
    let mut ops = FakeOps::new([]);
    ops.revoke_error = Some(Errno::ENOMEM);
    Runtime::new(&ops, true).repair_failure(ViolationCode::RepairSuppression, b"revoke");
    let refused = Err(SpawnError::Ports(PortError::Revoke(Errno::ENOMEM)));
    // Without the check, `fork` itself would refuse with `EBUSY`, in a process with more
    // than one thread, such as the test harness.
    let mut timing = empty_restore_timing();
    let mut forked = false;
    assert_eq!(
        fork_deferred_restore(0, &mut timing, || forked = true),
        refused
    );
    assert!(!forked);
    assert!(Promoter::start(clock_ns(sys::Clock::Monotonic)).is_none());
}

/// Returns a process ID above Linux's largest, which no process has, so that a signal to it
/// fails.
fn absent_process() -> ProcessId {
    ProcessId::from_positive(i64::from(i32::MAX)).unwrap()
}

#[test]
fn a_restore_whose_acknowledgement_cannot_take_the_ports_stays_unfinished() {
    let mut ops = FakeOps::new([]);
    ops.grant_error = Some(Errno::ENOMEM);
    let runtime = Runtime::new(&ops, false);
    assert!(!finish_restore(&runtime, absent_process(), true, 0));
    // Neither an acknowledgement nor the event of a failed handoff.
    assert!(ops.output.lock().unwrap().is_empty());
    assert!(ops.console.lock().unwrap().is_empty());
    assert_eq!(ops.power.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(sys::check_released(), Ok(()));
}

#[test]
fn a_finished_restore_is_acknowledged_before_its_handoff() {
    let ops = FakeOps::new([]);
    let runtime = Runtime::new(&ops, true);
    // The handoff to a process that does not exist fails check C10 after the
    // acknowledgement, and the restore still counts as finished.
    assert!(finish_restore(&runtime, absent_process(), true, 0));
    assert_eq!(
        ops.output.lock().unwrap().first(),
        Some(&(Port::Snapshot, SNAPSHOT_ACKNOWLEDGE))
    );
    let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
    assert!(console.contains("G_CONFORMANCE_C10"), "{console}");
    assert_eq!(sys::check_released(), Ok(()));

    // Without an acknowledgement, the call takes no port transaction of its own.
    let ops = FakeOps::new([]);
    assert!(finish_restore(
        &Runtime::new(&ops, true),
        absent_process(),
        false,
        0
    ));
    assert!(
        !ops.output
            .lock()
            .unwrap()
            .contains(&(Port::Snapshot, SNAPSHOT_ACKNOWLEDGE))
    );
}

/// Work for [`run_with_deadline`] that succeeds.
fn succeeding_work() -> bool {
    true
}

/// Work for [`run_with_deadline`] that fails.
fn failing_work() -> bool {
    false
}

/// Work for [`run_with_deadline`] that would fail, after a deadline of one second.
fn stalled_work() -> bool {
    thread::sleep(Duration::from_secs(3));
    false
}

/// Runs [`run_with_deadline`] with work that succeeds, work that fails, and work that
/// outlives its deadline, in a process that has only the calling thread, and returns whether
/// a call went wrong: returned the wrong verdict, waited for the stalled work, left the
/// process a child, or left the stalled work a descriptor of the process's.
fn deadline_calls_fail() -> bool {
    // The reader must see its end of file once the process closes the writer, a
    // close-on-exec descriptor, while the stalled work still runs.
    let Ok((reader, writer)) = sys::create_pipe() else {
        return true;
    };
    let start = std::time::Instant::now();
    let wrong = !run_with_deadline(1, succeeding_work)
        || run_with_deadline(1, failing_work)
        // Work that outlives the deadline counts as done.
        || !run_with_deadline(1, stalled_work);
    drop(writer);
    let held = reader.set_nonblocking().is_err() || reader.read(&mut [0]) != Ok(0);
    wrong || held || start.elapsed() >= Duration::from_secs(3) || sys::tests::has_child()
}

#[test]
fn work_with_a_deadline_leaves_no_child_whatever_the_child_signal_disposition() {
    if crate::guest::managed_agent::tests::isolate_process_test(
        "NVX_TIME_DEADLINE_TEST_CHILD",
        "guest::time::daemon::tests::work_with_a_deadline_leaves_no_child_whatever_the_child_signal_disposition",
    ) {
        return;
    }
    // `fork_process` refuses the harness's process, which has more than one thread, so a
    // child that has only this thread makes the calls. Its standard streams are on the null
    // device, which the stalled work, left to init, keeps open after the test.
    match sys::tests::fork_isolated_test().expect("fork the caller") {
        ForkResult::Child => {
            let flags = OpenFlags::O_RDWR | OpenFlags::O_CLOEXEC;
            let null = sys::open(kernel::NULL_DEVICE, flags, Mode::empty()).ok();
            let detached = null.is_some() && sys::detach(null.as_ref()).is_ok();
            let failures = [
                !detached,
                deadline_calls_fail(),
                sys::tests::reap_children_automatically(true).is_err() || deadline_calls_fail(),
                sys::tests::reap_children_automatically(false).is_err() || deadline_calls_fail(),
            ];
            let status = failures
                .iter()
                .enumerate()
                .fold(0, |status, (bit, &failed)| status | u8::from(failed) << bit);
            sys::exit_immediately(status);
        }
        ForkResult::Parent(caller) => {
            assert_eq!(
                sys::wait(caller),
                Some(ChildStatus::Exited(0)),
                "failure bits, from the lowest: detach, then the calls under SIGCHLD's \
                     default disposition, SIG_IGN, and SA_NOCLDWAIT"
            );
        }
    }
}
