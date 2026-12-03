use super::*;
use crate::guest::sys::{ClockAdjustment, FrequencyHold};
use crate::guest::time::system::tests::FakeOps;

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
    use crate::guest::time::system::tests::TestDetectors;
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    suppression.prepare(0);
    let ops = FakeOps::new([]);
    let runtime = Runtime::new(&ops, true);
    // The handoff to a process that does not exist fails check C10 after the
    // acknowledgement, and the restore still counts as finished.
    assert!(finish_restore_with(
        &runtime,
        &suppression,
        absent_process(),
        true,
        || {
            assert!(ops.output.lock().unwrap().is_empty());
            suppression.begin_restore(1, super::super::cpu_mask::CpuMask::EMPTY, 0)
        }
    ));
    assert_eq!(
        ops.output.lock().unwrap().first(),
        Some(&(Port::Snapshot, SNAPSHOT_ACKNOWLEDGE))
    );
    let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
    assert!(console.contains("G_CONFORMANCE_C10"), "{console}");
    assert_eq!(sys::check_released(), Ok(()));

    // Without an acknowledgement, the call takes no port transaction of its own.
    let token = suppression.prepare(1);
    assert!(token.superseded.is_some());
    let ops = FakeOps::new([]);
    assert!(finish_restore_with(
        &Runtime::new(&ops, true),
        &suppression,
        absent_process(),
        false,
        || suppression.begin_restore(2, super::super::cpu_mask::CpuMask::EMPTY, 0),
    ));
    assert!(
        !ops.output
            .lock()
            .unwrap()
            .contains(&(Port::Snapshot, SNAPSHOT_ACKNOWLEDGE))
    );
}

#[test]
fn capture_finish_transfers_owner_before_ack_without_a_restore_record() {
    use crate::guest::time::cpu_mask::CpuMask;
    use crate::guest::time::system::{SuppressionPhase, tests::TestDetectors};
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    let capture = suppression.prepare(0);
    let ops = FakeOps::new([]);
    assert!(finish_restore_with(
        &Runtime::new(&ops, true),
        &suppression,
        absent_process(),
        true,
        || {
            assert!(
                ops.output.lock().unwrap().is_empty(),
                "ack preceded owner transfer"
            );
            let restore = suppression.begin_restore(1, CpuMask::EMPTY, 13)?;
            assert_ne!(restore.owner, capture.owner);
            assert_eq!(restore.owner.phase, SuppressionPhase::Restore);
            Ok(restore)
        }
    ));
    let next = suppression.prepare(1);
    assert_eq!(next.superseded.unwrap().readiness_us, 13);
    assert_eq!(
        ops.output.lock().unwrap().first(),
        Some(&(Port::Snapshot, SNAPSHOT_ACKNOWLEDGE))
    );
}

use crate::guest::time::cpu_mask::CpuMask;
use crate::guest::time::system::{Suppression, SuppressionPhase, tests::TestDetectors};
use lifecycle::RestoreOps;
use std::collections::HashMap;

struct FakeRestoreOps<'a> {
    suppression: &'a Suppression<'a>,
    now: i64,
    starts: Vec<RestoreObligation>,
    promotions: Vec<ProcessId>,
    waits: Vec<ProcessId>,
    ended: HashMap<i32, ChildStatus>,
    releases: Vec<SuppressionOwner>,
    failures: Vec<Vec<u8>>,
    cleanup: Vec<SuppressionOwner>,
    corrupt_on_reap: bool,
    adopt_before_release: bool,
}

impl<'a> FakeRestoreOps<'a> {
    fn new(suppression: &'a Suppression<'a>) -> Self {
        Self {
            suppression,
            now: 0,
            starts: Vec::new(),
            promotions: Vec::new(),
            waits: Vec::new(),
            ended: HashMap::new(),
            releases: Vec::new(),
            failures: Vec::new(),
            cleanup: Vec::new(),
            corrupt_on_reap: false,
            adopt_before_release: false,
        }
    }
}

impl RestoreOps for FakeRestoreOps<'_> {
    fn suppression(&self) -> &Suppression<'_> {
        self.suppression
    }
    fn now_ns(&self) -> i64 {
        self.now
    }
    fn timeout_ns(&self) -> i64 {
        NSEC_PER_SEC
    }
    fn start(&mut self, work: RestoreObligation, _: i64) -> Result<ProcessId, Vec<u8>> {
        self.starts.push(work);
        Ok(ProcessId::from_positive(1000 + self.starts.len() as i64).unwrap())
    }
    fn promote(&mut self, process: ProcessId) {
        self.promotions.push(process);
    }
    fn reap(&mut self, process: ProcessId) -> Result<Option<ChildStatus>, Errno> {
        self.waits.push(process);
        let status = self.ended.remove(&process.raw());
        if status.is_some() && self.corrupt_on_reap {
            sys::write_file(self.suppression.record, b"broken-owner\n").unwrap();
        }
        Ok(status)
    }
    fn release(&mut self, owner: SuppressionOwner) -> Result<OwnerResult, Errno> {
        self.releases.push(owner);
        if self.adopt_before_release {
            self.adopt_before_release = false;
            self.suppression.prepare(u64::from(owner.time_generation));
        }
        self.suppression
            .release_if_owner(owner, None, sys::write_number)
    }
    fn cleanup_temporary(&mut self, owner: SuppressionOwner) {
        self.cleanup.push(owner);
    }
    fn failure(&mut self, _: SuppressionOwner, detail: &[u8]) {
        self.failures.push(detail.to_vec());
    }
}

fn queued(work: RestoreObligation) -> RestoreJobs {
    RestoreJobs {
        pending: Some(PendingRestore { work, due_ns: 0 }),
        ..RestoreJobs::default()
    }
}

fn running<'a>(suppression: &'a Suppression<'a>, ops: &mut FakeRestoreOps<'a>) -> RestoreJobs {
    let mut jobs = queued(suppression.restored());
    assert!(!jobs.advance(ops));
    assert_eq!(ops.starts.len(), 1);
    assert_eq!(
        jobs.worker.unwrap().work.owner.phase,
        SuppressionPhase::Running
    );
    jobs
}

#[test]
fn superseded_pending_restore_never_forks() {
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    let mut jobs = queued(suppression.restored());
    let token = suppression.prepare(1);
    let mut ops = FakeRestoreOps::new(&suppression);
    jobs.advance(&mut ops);
    assert!(jobs.pending.is_none() && jobs.worker.is_none());
    assert!(ops.starts.is_empty() && ops.releases.is_empty() && ops.failures.is_empty());
    assert!(token.superseded.is_some());
}

#[test]
fn a_stale_signal_cannot_start_a_successors_pre_acknowledgement_work() {
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    let old = suppression.restored();
    suppression.prepare(1);
    let next = suppression.begin_restore(2, CpuMask::EMPTY, 0).unwrap();
    assert_eq!(
        suppression.pending_restore(old.owner.sequence).unwrap(),
        None
    );
    assert_eq!(
        suppression.queue_restore(old.owner),
        Ok(OwnerResult::Superseded)
    );
    suppression.queue_restore(next.owner).unwrap();
    assert_eq!(
        suppression.pending_restore(old.owner.sequence).unwrap(),
        Some(next),
        "a coalesced old signal must wake the successor once its acknowledgement is published"
    );
    assert_eq!(
        suppression.pending_restore(next.owner.sequence).unwrap(),
        Some(next)
    );
    let OwnerResult::Current(next) = suppression.claim_restore(next).unwrap() else {
        panic!("no claim");
    };
    assert_eq!(
        suppression.pending_restore(next.owner.sequence).unwrap(),
        None
    );
}

#[test]
fn running_worker_loses_release_right_after_takeover() {
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    let mut ops = FakeRestoreOps::new(&suppression);
    let mut jobs = running(&suppression, &mut ops);
    let old = jobs.worker.unwrap();
    let token = suppression.prepare(1);
    assert_eq!(ops.release(old.work.owner), Ok(OwnerResult::Superseded));
    jobs.advance(&mut ops);
    assert!(jobs.worker.is_none());
    assert_eq!(jobs.retired, [old.process]);
    assert_eq!(
        test.settings(),
        [Some("1".into()), Some("0".into()), Some("0".into())]
    );
    assert_eq!(token.superseded, Some(old.work));
    assert!(ops.failures.is_empty());
}

#[test]
fn stall_timeout_cannot_release_new_capture() {
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    let mut ops = FakeRestoreOps::new(&suppression);
    let mut jobs = running(&suppression, &mut ops);
    let old = jobs.worker.unwrap().work.owner;
    ops.now = 2 * NSEC_PER_SEC;
    ops.adopt_before_release = true;
    jobs.advance(&mut ops);
    assert_eq!(
        ops.releases,
        [old],
        "the actual selected timeout must attempt its fenced release"
    );
    assert!(!ops.adopt_before_release);
    assert!(jobs.worker.unwrap().release_ns.is_none());
    assert!(ops.failures.is_empty());
    assert_eq!(ops.release(old), Ok(OwnerResult::Superseded));
    assert_eq!(
        test.settings(),
        [Some("1".into()), Some("0".into()), Some("0".into())]
    );
}

#[test]
fn current_stall_timeout_releases_without_waiting_for_its_worker() {
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    let mut ops = FakeRestoreOps::new(&suppression);
    let mut jobs = running(&suppression, &mut ops);
    ops.now = 2 * NSEC_PER_SEC;
    jobs.advance(&mut ops);
    assert_eq!(ops.releases.len(), 1);
    assert!(
        jobs.worker.is_some(),
        "timeout release must not wait for child completion"
    );
    assert!(!sys::path_exists(&test.record));
    assert_eq!(
        test.settings(),
        [Some("0".into()), Some("1".into()), Some("120".into())]
    );
}

#[test]
fn abnormal_old_child_cannot_release_new_capture() {
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    let mut ops = FakeRestoreOps::new(&suppression);
    let mut jobs = running(&suppression, &mut ops);
    let worker = jobs.worker.unwrap();
    ops.ended
        .insert(worker.process.raw(), ChildStatus::Signaled(9));
    ops.ended.insert(9876, ChildStatus::Exited(0));
    suppression.prepare(1);
    jobs.advance(&mut ops);
    assert!(ops.releases.is_empty() && ops.failures.is_empty());
    assert!(jobs.worker.is_none() && jobs.retired.is_empty());
    assert!(
        ops.ended.contains_key(&9876),
        "only known worker PIDs may be reaped"
    );
}

#[test]
fn superseded_worker_cannot_overwrite_new_restore_checks() {
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    let mut lifecycle = FakeRestoreOps::new(&suppression);
    let mut jobs = running(&suppression, &mut lifecycle);
    let old = jobs.worker.unwrap();
    suppression.prepare(1);
    let next = suppression.begin_restore(2, CpuMask::EMPTY, 0).unwrap();
    jobs.pending = Some(PendingRestore {
        work: next,
        due_ns: 0,
    });
    jobs.advance(&mut lifecycle);
    assert_eq!(
        lifecycle.starts.len(),
        2,
        "the unreaped old worker blocked a new one"
    );
    assert_eq!(jobs.worker.unwrap().work.owner.time_generation, 2);
    assert_eq!(jobs.retired, [old.process]);
    let before = sys::read_file(&test.record).unwrap();
    let ops = FakeOps::new([]);
    let runtime = Runtime::new(&ops, false).with_restore_owner(&suppression, old.work.owner);
    runtime.conformance_failure(
        ViolationCode::Conformance(CheckId::C3),
        Phase::Restore,
        b"stale",
    );
    checks::record_check(&runtime, &Checks::empty(Phase::Restore), 99, 99, 0, 0).unwrap();
    assert!(ops.console.lock().unwrap().is_empty());
    assert_eq!(ops.power.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(sys::read_file(&test.record).unwrap(), before);
}

#[test]
fn an_unreadable_owner_during_child_collection_is_failure_not_supersession() {
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    let mut ops = FakeRestoreOps::new(&suppression);
    let mut jobs = running(&suppression, &mut ops);
    let worker = jobs.worker.unwrap();
    ops.ended
        .insert(worker.process.raw(), ChildStatus::Signaled(9));
    ops.corrupt_on_reap = true;
    jobs.advance(&mut ops);
    assert_eq!(ops.failures.len(), 1);
    assert!(ops.failures[0].starts_with(b"read completed restore owner: "));
    assert!(ops.releases.is_empty());
    assert!(sys::path_exists(&test.record));
}

#[test]
fn released_restore_tail_commits_during_fresh_capture_without_status_wait() {
    use crate::guest::time::state::CheckStatus;
    for failed_c7 in [false, true] {
        let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
        let detectors = test.detectors();
        let suppression = test.suppression(&detectors);
        let mut lifecycle = FakeRestoreOps::new(&suppression);
        let mut jobs = running(&suppression, &mut lifecycle);
        let old = jobs.worker.unwrap();
        lifecycle.release(old.work.owner).unwrap();
        let fresh = suppression.prepare(1);
        assert!(fresh.superseded.is_none());
        let ops = FakeOps::new([]);
        let runtime = Runtime::new(&ops, true).with_restore_owner(&suppression, old.work.owner);
        runtime.set_generation(1);
        let mut state = TimeState::default();
        state.generation = 1;
        state.check_mut(Phase::Boot).unwrap().status = Some(CheckStatus::Ok);
        state.check_mut(Phase::Restore).unwrap().status = Some(CheckStatus::Pending);
        let mut checks = Checks::empty(Phase::Restore);
        if failed_c7 {
            checks.fail(&runtime, CheckId::C7, "post-release C7 failure");
        }
        checks::record_check_with(&runtime, &checks, 71, 13, 0, 0, |update| {
            update(&mut state);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            state.check(Phase::Restore).unwrap().status,
            Some(if failed_c7 {
                CheckStatus::Fail
            } else {
                CheckStatus::Ok
            })
        );
        assert_eq!(
            String::from_utf8_lossy(&ops.console.lock().unwrap()).contains("G_CONFORMANCE_C7"),
            failed_c7
        );
        lifecycle
            .ended
            .insert(old.process.raw(), ChildStatus::Exited(0));
        assert!(
            jobs.advance(&mut lifecycle),
            "completion must restart the fast cadence"
        );
        assert!(matches!(
            suppression.rollback(fresh, None).unwrap(),
            OwnerResult::Current(None)
        ));
        suppression
            .release_if_owner(fresh.owner, None, sys::write_number)
            .unwrap();
        let start = std::time::Instant::now();
        let (recorded, completed) =
            checks::wait_for_checks_with(false, Some(start + Duration::from_secs(1)), || {
                state.clone()
            });
        assert!(
            completed && !recorded.pending(false),
            "status must not retain Pending"
        );
        assert!(start.elapsed() < Duration::from_millis(100));
        assert_eq!(
            test.settings(),
            [Some("0".into()), Some("1".into()), Some("120".into())]
        );
    }
}

#[test]
fn released_restore_tail_commits_after_fresh_rollback_release() {
    use crate::guest::time::state::CheckStatus;
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    let OwnerResult::Current(old) = suppression.claim_restore(suppression.restored()).unwrap()
    else {
        panic!("no running restore");
    };
    suppression
        .release_if_owner(old.owner, None, sys::write_number)
        .unwrap();
    let fresh = suppression.prepare(1);
    assert!(fresh.superseded.is_none());
    assert_eq!(
        suppression.rollback(fresh, None).unwrap(),
        OwnerResult::Current(None)
    );
    suppression
        .release_if_owner(fresh.owner, None, sys::write_number)
        .unwrap();
    let ops = FakeOps::new([]);
    let runtime = Runtime::new(&ops, true).with_restore_owner(&suppression, old.owner);
    runtime.set_generation(1);
    let mut state = TimeState::default();
    state.generation = 1;
    state.check_mut(Phase::Restore).unwrap().status = Some(CheckStatus::Pending);
    let mut committed = false;
    checks::record_check_with(
        &runtime,
        &Checks::empty(Phase::Restore),
        71,
        13,
        0,
        0,
        |update| {
            committed = true;
            update(&mut state);
            Ok(())
        },
    )
    .unwrap();
    assert!(
        committed,
        "fresh rollback replaced the released restore epoch"
    );
    assert_eq!(
        state.check(Phase::Restore).unwrap().status,
        Some(CheckStatus::Ok)
    );
    assert_eq!(
        test.settings(),
        [Some("0".into()), Some("1".into()), Some("120".into())]
    );
}

#[test]
fn captured_released_worker_cannot_report_after_persisted_generation_advances() {
    use std::sync::atomic::Ordering;
    for report_only in [false, true] {
        let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
        let detectors = test.detectors();
        let suppression = test.suppression(&detectors);
        let old = suppression.restored();
        suppression
            .release_if_owner(old.owner, None, sys::write_number)
            .unwrap();
        suppression.prepare(1);
        assert!(matches!(
            suppression.lock_if_owner(old.owner, true, None).unwrap(),
            OwnerResult::Current(_)
        ));
        let ops = FakeOps::new([]);
        let runtime = Runtime::new(&ops, report_only).with_restore_owner(&suppression, old.owner);
        runtime.set_generation(1);
        ops.persisted_generation.store(2, Ordering::Relaxed);
        runtime.conformance_failure(
            ViolationCode::Conformance(CheckId::C7),
            Phase::Restore,
            b"captured C7 deadline expired",
        );
        runtime.repair_failure(ViolationCode::RepairSuppression, b"captured worker failure");
        assert!(ops.console.lock().unwrap().is_empty());
        assert!(ops.kernel_log.lock().unwrap().is_empty());
        assert!(ops.output.lock().unwrap().is_empty());
        assert_eq!(ops.power.load(Ordering::Relaxed), 0);
        assert_eq!(runtime.take_violation(), None);
    }
}

#[test]
fn normal_worker_exit_does_not_report_an_extra_repair_violation() {
    for status in [
        ChildStatus::Exited(0),
        ChildStatus::Exited(1),
        ChildStatus::Signaled(9),
    ] {
        let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
        let detectors = test.detectors();
        let suppression = test.suppression(&detectors);
        let mut ops = FakeRestoreOps::new(&suppression);
        let mut jobs = running(&suppression, &mut ops);
        ops.ended.insert(jobs.worker.unwrap().process.raw(), status);
        assert!(jobs.advance(&mut ops));
        let abnormal = !matches!(status, ChildStatus::Exited(_));
        assert_eq!(ops.failures.len(), usize::from(abnormal));
        assert_eq!(ops.releases.len(), usize::from(abnormal));
    }
}

#[test]
fn report_only_rollback_completes_after_release_despite_reported_check_failures() {
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    suppression.restored();
    let token = suppression.prepare(1);
    let OwnerResult::Current(Some(work)) = suppression.rollback(token, None).unwrap() else {
        panic!("no rollback");
    };
    let ops = FakeOps::new([]);
    let runtime = Runtime::new(&ops, true).with_restore_owner(&suppression, work.owner);
    let mut checks = Checks::empty(Phase::Restore);
    assert!(rollback_restore_with(
        work,
        || {},
        |work| {
            checks.fail(&runtime, CheckId::C3, "reported MSR failure");
            suppression
                .release_if_owner(work.owner, None, sys::write_number)
                .unwrap();
            checks.fail(&runtime, CheckId::C7, "reported C7 failure");
            restore_result(true, false, checks.failures, false)
        },
        |owner| {
            suppression.complete_restore(owner).unwrap();
            true
        }
    ));
    assert_eq!(checks.failures, 2);
    assert_eq!(ops.power.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(
        test.settings(),
        [Some("0".into()), Some("1".into()), Some("120".into())]
    );
}

#[test]
fn synchronous_rollback_cannot_be_adopted_by_a_concurrent_capture() {
    use std::sync::mpsc;
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    suppression.restored();
    let token = suppression.prepare(1);
    let OwnerResult::Current(Some(work)) = suppression.rollback(token, None).unwrap() else {
        panic!("no rollback");
    };
    let (entered, entry) = mpsc::channel();
    let (finish, release) = mpsc::channel();
    thread::scope(|scope| {
        let suppression = &suppression;
        let worker = scope.spawn(move || {
            rollback_restore_with(
                work,
                || {},
                |work| {
                    entered.send(()).unwrap();
                    release.recv().unwrap();
                    suppression
                        .release_if_owner(work.owner, None, sys::write_number)
                        .unwrap();
                    RestoreWork::Completed
                },
                |_| true,
            )
        });
        entry.recv().unwrap();
        let attempt = suppression.save_or_adopt_until(1, None, |_, _| {
            panic!("concurrent capture wrote a detector")
        });
        finish.send(()).unwrap();
        assert_eq!(attempt, Ok(system::Preparation::Pending));
        assert!(worker.join().unwrap());
    });
    assert_eq!(
        test.settings(),
        [Some("0".into()), Some("1".into()), Some("120".into())]
    );
}

#[test]
fn fenced_runtime_inherits_background_violation_newlines() {
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    let old = suppression.restored();
    let ops = FakeOps::new([]);
    let parent = Runtime::new(&ops, true).with_restore_owner(&suppression, old.owner);
    parent.set_async_output(true);
    let child = restore_runtime(&parent, old.owner);
    child.repair_failure(ViolationCode::RepairSuppression, b"background failure");
    assert!(ops.console.lock().unwrap().starts_with(b"\nNVX-TIME"));
    ops.console.lock().unwrap().clear();
    let mut live = LiveRestoreOps { runtime: &parent };
    live.failure(old.owner, b"background daemon failure");
    assert!(ops.console.lock().unwrap().starts_with(b"\nNVX-TIME"));
}

#[test]
fn rollback_restarts_superseded_work_immediately_at_normal_priority() {
    use std::cell::RefCell;
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    suppression.prepare(0);
    let old = suppression.begin_restore(1, CpuMask::EMPTY, 37).unwrap();
    assert_eq!(
        suppression.pending_restore(old.owner.sequence).unwrap(),
        None,
        "takeover must also work before the original queue publication or signal"
    );
    let token = suppression.prepare(1);
    let OwnerResult::Current(Some(work)) = suppression.rollback(token, None).unwrap() else {
        panic!("no rollback");
    };
    assert_ne!(work.owner, old.owner);
    assert_eq!(work.owner.phase, SuppressionPhase::Rollback);
    let calls = RefCell::new(Vec::new());
    let success = rollback_restore_with(
        work,
        || calls.borrow_mut().push("normal"),
        |restore| {
            assert_eq!(calls.borrow().as_slice(), ["normal"]);
            assert_eq!(restore.new_cpus, old.new_cpus);
            assert_eq!(
                suppression.pending_restore(work.owner.sequence).unwrap(),
                None,
                "rollback must not be queued a second time"
            );
            suppression
                .release_if_owner(restore.owner, None, sys::write_number)
                .unwrap();
            calls.borrow_mut().push("completed");
            RestoreWork::Completed
        },
        |owner| {
            suppression.complete_restore(owner).unwrap();
            calls.borrow_mut().push("notified");
            true
        },
    );
    calls.borrow_mut().push("reported");
    assert!(success);
    assert_eq!(
        calls.into_inner(),
        ["normal", "completed", "notified", "reported"]
    );
    let (mut polls, mut accepted) = (17, None);
    let ops = FakeOps::new([]);
    let runtime = Runtime::new(&ops, false);
    assert_eq!(
        consume_completion(&runtime, &suppression, &mut polls, &mut accepted, 123).unwrap(),
        Some(work.owner)
    );
    assert_eq!(runtime.generation(), 1);
    assert_eq!((polls, accepted), (0, Some(123)));
    assert_eq!(
        test.settings(),
        [Some("0".into()), Some("1".into()), Some("120".into())]
    );
    assert!(!rollback_restore_with(
        work,
        || {},
        |_| RestoreWork::Failed,
        |_| panic!("failed work notified")
    ));
}

#[test]
fn stale_rollback_completion_cannot_restart_a_successors_cadence() {
    let test = TestDetectors::new([Some("0"), Some("1"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    suppression.restored();
    let token = suppression.prepare(1);
    let OwnerResult::Current(Some(old)) = suppression.rollback(token, None).unwrap() else {
        panic!("no rollback");
    };
    suppression
        .release_if_owner(old.owner, None, sys::write_number)
        .unwrap();
    suppression.complete_restore(old.owner).unwrap();
    suppression.prepare(1);
    let next = suppression.begin_restore(2, CpuMask::EMPTY, 0).unwrap();
    suppression.queue_restore(next.owner).unwrap();
    assert_eq!(
        suppression.complete_restore(old.owner),
        Ok(OwnerResult::Superseded)
    );
    let ops = FakeOps::new([]);
    let runtime = Runtime::new(&ops, false);
    runtime.set_generation(2);
    let (mut polls, mut accepted) = (9, Some(77));
    assert_eq!(
        consume_completion(&runtime, &suppression, &mut polls, &mut accepted, 123).unwrap(),
        None
    );
    assert_eq!((polls, accepted, runtime.generation()), (9, Some(77), 2));
    assert_eq!(
        suppression.pending_restore(old.owner.sequence).unwrap(),
        Some(next)
    );
}

#[test]
fn next_restore_releases_original_settings_once() {
    let test = TestDetectors::new([Some("0"), Some("60"), Some("120")]);
    let detectors = test.detectors();
    let suppression = test.suppression(&detectors);
    let old = suppression.restored();
    suppression.prepare(1);
    let next = suppression.begin_restore(2, CpuMask::EMPTY, 0).unwrap();
    let OwnerResult::Current(next) = suppression.claim_restore(next).unwrap() else {
        panic!("superseded");
    };
    let mut writes = 0;
    for owner in [old.owner, next.owner, old.owner, next.owner] {
        suppression
            .release_if_owner(owner, None, |path, value| {
                writes += 1;
                sys::write_number(path, value)
            })
            .unwrap();
    }
    assert_eq!(writes, 3);
    assert_eq!(
        test.settings(),
        [Some("0".into()), Some("60".into()), Some("120".into())]
    );
}

#[test]
fn old_grace_cleanup_cannot_undo_a_successors_temporary_rcu_policy() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let directory = tempfile::tempdir().unwrap();
    let path = |name| CString::new(directory.path().join(name).as_os_str().as_bytes()).unwrap();
    let (setting, record, lock) = (path("normal"), path("lease"), path("lock"));
    std::fs::write(directory.path().join("normal"), "0\n").unwrap();
    let policy = rcu_setting::RcuSetting {
        path: &setting,
        record: &record,
        lock: &lock,
    };
    let old = SuppressionOwner {
        time_generation: 1,
        sequence: 2,
        phase: SuppressionPhase::Running,
    };
    let new = SuppressionOwner {
        time_generation: 2,
        sequence: 4,
        phase: SuppressionPhase::Running,
    };
    policy.force(old).unwrap();
    policy.force(new).unwrap();
    policy.restore(old).unwrap();
    assert_eq!(sys::read_number::<i64>(&setting), Ok(1));
    policy.restore(new).unwrap();
    assert_eq!(sys::read_number::<i64>(&setting), Ok(0));
    policy.restore(old).unwrap();
    assert_eq!(sys::read_number::<i64>(&setting), Ok(0));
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
    let wrong = !run_with_deadline(1, succeeding_work, |_| {})
        || run_with_deadline(1, failing_work, |_| {})
        // Work that outlives the deadline counts as done.
        || !run_with_deadline(1, stalled_work, |_| {});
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
