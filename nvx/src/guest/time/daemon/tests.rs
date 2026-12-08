use super::*;
use crate::guest::sys::{ClockAdjustment, FrequencyHold};
use crate::guest::time::system::tests::{FakeOps, sample_input, sample_tsc};
use std::io::Write;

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

/// Runs polling assertions alone, with real locks and state on a private `/run`.
fn isolated_poll(test: &str, check: fn()) {
    if std::env::var_os("NVX_TIME_POLL_TEST_CHILD").is_some() {
        let _run = sys::TmpfsMount::mount(c"nvx-test", c"/run", c"mode=0755").unwrap();
        system::make_runtime_directories();
        check();
        writeln!(std::io::stderr(), "NVX_TIME_POLL_ASSERTIONS_EXERCISED").unwrap();
        return;
    }
    let mut diagnostics = String::new();
    for privileged in [false, true] {
        let route = if privileged { "sudo" } else { "userns" };
        let mut command = std::process::Command::new(if privileged { "sudo" } else { "unshare" });
        if privileged {
            // sudo resets the environment; keep the child marker and coverage output path.
            command.args([
                "-n",
                "--preserve-env=NVX_TIME_POLL_TEST_CHILD,TMPDIR,TEMP,TMP,LLVM_PROFILE_FILE",
                "/usr/bin/unshare",
            ]);
        } else {
            command.args(["--user", "--map-root-user"]);
        }
        let output = command
            .args(["--mount", "--propagation", "private"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("NVX_TIME_POLL_TEST_CHILD", "1")
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap_or_else(|error| panic!("{diagnostics}\n{route} helper: {error}"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        diagnostics.push_str(&format!("{route}: {}\n{stdout}\n{stderr}\n", output.status));
        if output.status.success() {
            assert!(
                stdout.contains("test result: ok. 1 passed")
                    && stderr.contains("NVX_TIME_POLL_ASSERTIONS_EXERCISED"),
                "{diagnostics}"
            );
            std::io::stderr().write_all(diagnostics.as_bytes()).unwrap();
            return;
        }
        assert!(
            !privileged
                && output.status.code() == Some(1)
                && stderr.contains("unshare:")
                && (stderr.contains("Operation not permitted")
                    || stderr.contains("Permission denied")),
            "{diagnostics}"
        );
    }
    unreachable!("both namespace setup failures must fail the test");
}

/// A daemon with valid, unused descriptors; polling does not start its event loop.
fn polling_daemon(polls: i32) -> Daemon {
    Daemon {
        kmsg: sys::open(kernel::NULL_DEVICE, OpenFlags::O_RDONLY, Mode::empty()).unwrap(),
        signals: SignalDescriptor::new(&[]).unwrap(),
        timer: Timer::new().unwrap(),
        polls,
        last_accepted_ns: None,
        restore: None,
        worker: None,
    }
}

/// One accepted sample, 1,050 ns ahead of the guest clock, with a host disruption counter.
fn polling_ops(disruption: u32) -> FakeOps {
    FakeOps::new(
        std::iter::once(u32::from(system::PORTB_TIME_WINDOW)).chain(sample_input(
            0,
            FakeOps::REALTIME_NS as u64 + 1_000,
            sample_tsc(0),
            400,
            decoders::HostClock {
                disruption,
                correction: 6_553_600,
                ..decoders::HostClock::default()
            },
        )),
    )
}

#[test]
fn discipline_polls_accept_samples_with_the_initial_and_steady_correction_modes() {
    isolated_poll(
        "guest::time::daemon::tests::discipline_polls_accept_samples_with_the_initial_and_steady_correction_modes",
        || {
            for (polls, time_constant) in [(0, 4), (3, 4), (4, 6)] {
                system::state_store(&TimeState::default()).unwrap();
                let ops = polling_ops(5);
                let mut daemon = polling_daemon(polls);
                let before = clock_ns(sys::Clock::Monotonic);
                discipline_poll(&Runtime::new(&ops, true), &mut daemon);
                let after = clock_ns(sys::Clock::Monotonic);
                assert_eq!(daemon.polls, polls + 1);
                let accepted = daemon.last_accepted_ns.unwrap();
                assert!((before..=after).contains(&accepted));
                let state = state_load().unwrap();
                assert_eq!(
                    (state.samples, state.rejected_samples, state.synchronized),
                    (1, 0, true)
                );
                assert_eq!((state.host_disruption, state.offset_ns), (5, 1_050));
                let corrections = ops
                    .adjustments
                    .lock()
                    .unwrap()
                    .iter()
                    .copied()
                    .filter(|adjustment| *adjustment != ClockAdjustment::Query)
                    .collect::<Vec<_>>();
                assert!(matches!(
                    corrections.as_slice(),
                    [ClockAdjustment::Slew { time_constant: actual, .. }]
                        if *actual == time_constant
                ));
                assert!(ops.input.lock().unwrap().is_empty());
            }
        },
    );
}

#[test]
fn discipline_polls_record_rejections_without_refreshing_the_last_accepted_time() {
    isolated_poll(
        "guest::time::daemon::tests::discipline_polls_record_rejections_without_refreshing_the_last_accepted_time",
        || {
            system::state_store(&TimeState::default()).unwrap();
            let ops = FakeOps::new([0]);
            let mut daemon = polling_daemon(4);
            let accepted = clock_ns(sys::Clock::Monotonic);
            daemon.last_accepted_ns = Some(accepted);
            discipline_poll(&Runtime::new(&ops, true), &mut daemon);
            assert_eq!((daemon.polls, daemon.last_accepted_ns), (5, Some(accepted)));
            let state = state_load().unwrap();
            assert_eq!(
                (
                    state.samples,
                    state.rejected_samples,
                    state.last_sample_error
                ),
                (0, 1, SampleRejection::Invalid)
            );
            assert!(state.synchronized);
            assert!(
                ops.adjustments
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|adjustment| *adjustment == ClockAdjustment::Query)
            );
            assert!(ops.input.lock().unwrap().is_empty());
        },
    );
}

#[test]
fn discipline_polls_restart_fast_sampling_after_an_established_disruption() {
    isolated_poll(
        "guest::time::daemon::tests::discipline_polls_restart_fast_sampling_after_an_established_disruption",
        || {
            let mut state = TimeState::default();
            state.samples = 1;
            state.host_disruption = 4;
            system::state_store(&state).unwrap();
            let ops = polling_ops(5);
            let mut daemon = polling_daemon(4);
            discipline_poll(&Runtime::new(&ops, true), &mut daemon);
            assert_eq!(daemon.polls, 0);
            assert!(daemon.last_accepted_ns.is_some());
            let state = state_load().unwrap();
            assert_eq!((state.samples, state.host_disruption), (2, 5));
            assert!(state.synchronized);
        },
    );
}

#[test]
fn discipline_polls_report_only_nonzero_stall_counts() {
    isolated_poll(
        "guest::time::daemon::tests::discipline_polls_report_only_nonzero_stall_counts",
        || {
            let _kernel =
                sys::TmpfsMount::mount(c"nvx-test", c"/sys/kernel", c"mode=0755").unwrap();
            for stalls in [0, 1] {
                std::fs::write("/sys/kernel/rcu_stall_count", format!("{stalls}\n")).unwrap();
                system::state_store(&TimeState::default()).unwrap();
                let ops = FakeOps::new([0]);
                let mut daemon = polling_daemon(0);
                discipline_poll(&Runtime::new(&ops, true), &mut daemon);
                let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
                if stalls == 0 {
                    assert!(console.is_empty(), "{console}");
                } else {
                    assert!(console.contains("G_RCU_STALL"), "{console}");
                    assert!(console.contains("source=watcher"), "{console}");
                    assert!(console.contains("phase=runtime"), "{console}");
                    assert!(console.contains("rcu_stall_count is 1"), "{console}");
                }
                assert_eq!(ops.power.load(std::sync::atomic::Ordering::Relaxed), 0);
                assert_eq!(state_load().unwrap().rejected_samples, 1);
            }
        },
    );
}

/// Supplies the processor register, clocksource, and timer information for one online CPU.
fn restore_runtime_ops() -> FakeOps {
    let mut ops = FakeOps::new([]);
    for (path, text) in [
        (kernel::CURRENT_CLOCKSOURCE, b"tsc\n".as_slice()),
        (kernel::AVAILABLE_CLOCKSOURCES, b"tsc\n".as_slice()),
    ] {
        ops.files.insert(path.to_owned(), Ok(text.to_vec()));
    }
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

/// Test-owned processor information and cleanup settings, never the host's sysfs settings.
fn restore_files() -> (sys::TmpfsMount<'static>, sys::TmpfsMount<'static>) {
    let kernel = sys::TmpfsMount::mount(c"nvx-test", c"/sys/kernel", c"mode=0755").unwrap();
    let devices = sys::TmpfsMount::mount(c"nvx-test", c"/sys/devices", c"mode=0755").unwrap();
    std::fs::create_dir_all("/sys/devices/system/cpu").unwrap();
    std::fs::write("/sys/devices/system/cpu/possible", b"0\n").unwrap();
    std::fs::write("/sys/devices/system/cpu/online", b"0\n").unwrap();
    std::fs::write("/sys/kernel/rcu_normal", b"0\n").unwrap();
    std::fs::write("/sys/kernel/rcu_stall_count", b"0\n").unwrap();
    std::fs::write("/proc/self/comm", DAEMON_NAME.to_bytes()).unwrap();
    std::fs::write("/run/nvx/time/daemon.pid", std::process::id().to_string()).unwrap();
    let mut state = TimeState::default();
    state.generation = 7;
    state.tsc_hz = FakeOps::TSC_HZ;
    state.lapic_hz = 100_000_000;
    system::state_store(&state).unwrap();
    (kernel, devices)
}

/// Starts elapsed and CPU accounting before synchronous restore work.
fn restore_timing() -> RestoreTiming {
    RestoreTiming {
        start_ns: clock_ns(sys::Clock::Monotonic),
        readiness_us: 37,
        cpu_base_ns: cpu_time_ns(),
        ..empty_restore_timing()
    }
}

#[test]
fn restore_work_records_successful_checks_and_restores_the_cleanup_setting() {
    isolated_poll(
        "guest::time::daemon::tests::restore_work_records_successful_checks_and_restores_the_cleanup_setting",
        || {
            let _files = restore_files();
            let ops = restore_runtime_ops();
            let mut timing = restore_timing();
            timing.start_ns -= 2 * NSEC_PER_SEC;
            timing.prior_cpu_ns = 2 * NSEC_PER_SEC;
            let elapsed_min_us = timing.readiness_us
                + (clock_ns(sys::Clock::Monotonic) - timing.start_ns) / NSEC_PER_USEC;
            let cpu_min_us =
                (timing.prior_cpu_ns + cpu_time_ns() - timing.cpu_base_ns) / NSEC_PER_USEC;
            assert!(restore_work(
                &Runtime::new(&ops, true),
                CpuMask::EMPTY,
                false,
                &timing,
            ));
            let elapsed_max_us = timing.readiness_us
                + (clock_ns(sys::Clock::Monotonic) - timing.start_ns) / NSEC_PER_USEC;
            let cpu_max_us =
                (timing.prior_cpu_ns + cpu_time_ns() - timing.cpu_base_ns) / NSEC_PER_USEC;
            let state = state_load().unwrap();
            let check = state.check(Phase::Restore).unwrap();
            assert_eq!(check.status, Some(super::super::state::CheckStatus::Ok));
            assert_eq!(
                (check.cpus, check.generation, check.failures),
                (1, 7, Some(0))
            );
            assert!(
                (elapsed_min_us..=elapsed_max_us).contains(&check.elapsed_us),
                "elapsed_us: {} outside {elapsed_min_us}..={elapsed_max_us}",
                check.elapsed_us
            );
            assert!(
                (cpu_min_us..=cpu_max_us).contains(&check.cpu_us),
                "cpu_us: {} outside {cpu_min_us}..={cpu_max_us}",
                check.cpu_us
            );
            assert_eq!(
                std::fs::read_to_string("/sys/kernel/rcu_normal")
                    .unwrap()
                    .trim(),
                "0"
            );
            assert!(ops.console.lock().unwrap().is_empty());
        },
    );
}

#[test]
fn restore_work_reports_unreadable_cpu_sets_and_skips_processor_checks() {
    isolated_poll(
        "guest::time::daemon::tests::restore_work_reports_unreadable_cpu_sets_and_skips_processor_checks",
        || {
            let _files = restore_files();
            std::fs::remove_file("/sys/devices/system/cpu/online").unwrap();
            let ops = restore_runtime_ops();
            assert!(restore_work(
                &Runtime::new(&ops, true),
                CpuMask::EMPTY,
                false,
                &restore_timing(),
            ));
            assert!(ops.msr_cpus.lock().unwrap().is_empty());
            let state = state_load().unwrap();
            let check = state.check(Phase::Restore).unwrap();
            assert_eq!(check.status, Some(super::super::state::CheckStatus::Fail));
            assert_eq!((check.cpus, check.failures), (0, Some(1)));
            let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
            assert!(console.contains("G_CONFORMANCE_C6"), "{console}");
            assert!(console.contains("phase=restore"), "{console}");
            assert!(console.contains("cannot read the CPU sets"), "{console}");
        },
    );
}

#[test]
fn restore_work_reports_failed_cleanup_but_still_releases_suppression_and_records() {
    isolated_poll(
        "guest::time::daemon::tests::restore_work_reports_failed_cleanup_but_still_releases_suppression_and_records",
        || {
            let _files = restore_files();
            std::fs::remove_file("/sys/kernel/rcu_normal").unwrap();
            std::fs::write("/run/nvx/detector", b"1").unwrap();
            std::fs::write("/run/nvx/time-suppression", b"/run/nvx/detector=0\n").unwrap();
            let ops = restore_runtime_ops();
            assert!(!restore_work(
                &Runtime::new(&ops, true),
                CpuMask::EMPTY,
                false,
                &restore_timing(),
            ));
            assert_eq!(std::fs::read("/run/nvx/detector").unwrap(), b"0");
            assert!(!std::path::Path::new("/run/nvx/time-suppression").exists());
            assert!(
                state_load()
                    .unwrap()
                    .check(Phase::Restore)
                    .unwrap()
                    .status
                    .is_some()
            );
            let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
            assert!(console.contains("G_REPAIR_SUPPRESSION"), "{console}");
            assert!(console.contains("phase=restore"), "{console}");
            assert!(
                console.contains("the RCU grace-period release failed"),
                "{console}"
            );
        },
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
