use super::*;
use crate::guest::sys::{ClockAdjustment, FrequencyHold};
use crate::guest::time::system::tests::{
    FakeOps, isolated_time_test, sample_input, sample_reference,
};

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
        SampleRejection::Reference,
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

#[test]
fn a_restore_signal_schedules_work_and_refreshes_the_accepted_time() {
    isolated_time_test(
        "guest::time::daemon::tests::a_restore_signal_schedules_work_and_refreshes_the_accepted_time",
        || {
            let ops = FakeOps::new([]);
            let runtime = Runtime::new(&ops, true);
            let mut daemon = polling_daemon(9);
            daemon.signals = SignalDescriptor::new(&[Signal::SIGUSR1]).unwrap();
            daemon.last_accepted_ns = Some(0);
            daemon.restore = Some(PendingRestore {
                due_ns: 0,
                readiness_us: 37,
            });
            let before = clock_ns(sys::Clock::Monotonic);
            // Raise in this thread: the harness's other thread does not block SIGUSR1.
            nix::sys::signal::raise(Signal::SIGUSR1).unwrap();
            handle_signals(&runtime, &mut daemon);
            let after = clock_ns(sys::Clock::Monotonic);
            let accepted = daemon.last_accepted_ns.unwrap();
            let pending = daemon.restore.unwrap();
            assert!((before..=after).contains(&accepted));
            assert_eq!(pending.due_ns, accepted + DEFERRED_START_NS);
            assert_eq!(pending.readiness_us, 0);
            assert_eq!(daemon.polls, 9);
            assert!(daemon.worker.is_none());
            assert_eq!(daemon.signals.read(), None);
            assert!(ops.console.lock().unwrap().is_empty());
        },
    );
}

/// Starts a child that ends with `status`, or by a signal, and leaves its status for the daemon.
fn finished_restore_child(status: Option<u8>) -> ProcessId {
    sys::reset_child_signal();
    let child = match sys::tests::fork_isolated_test().unwrap() {
        ForkResult::Child => match status {
            Some(status) => sys::exit_immediately(status),
            None => {
                sys::kill_process(ProcessId::from_positive(i64::from(std::process::id())).unwrap())
                    .unwrap();
                unreachable!("SIGKILL ends the child");
            }
        },
        ForkResult::Parent(child) => child,
    };
    let flags = nix::sys::wait::WaitPidFlag::WEXITED | nix::sys::wait::WaitPidFlag::WNOWAIT;
    nix::sys::wait::waitid(
        nix::sys::wait::Id::Pid(nix::unistd::Pid::from_raw(child.raw())),
        flags,
    )
    .unwrap();
    child
}

#[test]
fn an_exited_restore_worker_restarts_fast_polling_without_reporting_a_signal() {
    isolated_time_test(
        "guest::time::daemon::tests::an_exited_restore_worker_restarts_fast_polling_without_reporting_a_signal",
        || {
            for status in [0, 1] {
                let ops = FakeOps::new([]);
                let runtime = Runtime::new(&ops, true);
                let mut daemon = polling_daemon(9);
                daemon.timer.arm_after(Duration::from_nanos(1)).unwrap();
                assert!(
                    sys::poll(
                        [Pollable::Timer(&daemon.timer)],
                        Some(Duration::from_secs(1)),
                    )
                    .unwrap()[0]
                        .readable
                );
                let child = finished_restore_child(Some(status));
                daemon.worker = Some(RestoreWorker {
                    process: child,
                    promote_ns: Some(11),
                });
                reap_children(&runtime, &mut daemon);
                assert!(daemon.worker.is_none());
                assert_eq!(daemon.polls, 0);
                assert!(
                    !sys::poll([Pollable::Timer(&daemon.timer)], Some(Duration::ZERO)).unwrap()[0]
                        .readable
                );
                assert_eq!(sys::try_wait(child), Err(Errno::ECHILD));
                assert!(!sys::tests::has_child());
                assert!(ops.console.lock().unwrap().is_empty());
            }
        },
    );
}

#[test]
fn a_signaled_restore_worker_restarts_polling_and_reports_its_signal() {
    isolated_time_test(
        "guest::time::daemon::tests::a_signaled_restore_worker_restarts_polling_and_reports_its_signal",
        || {
            let ops = FakeOps::new([]);
            let runtime = Runtime::new(&ops, true);
            let mut daemon = polling_daemon(9);
            let child = finished_restore_child(None);
            daemon.worker = Some(RestoreWorker {
                process: child,
                promote_ns: Some(11),
            });
            reap_children(&runtime, &mut daemon);
            assert!(daemon.worker.is_none());
            assert_eq!(daemon.polls, 0);
            let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
            assert!(console.contains("G_REPAIR_CHECKS"), "{console}");
            assert!(
                console.contains("the restore work ended with signal 9"),
                "{console}"
            );
            assert!(console.contains("phase=restore"), "{console}");
            assert_eq!(ops.power.load(std::sync::atomic::Ordering::Relaxed), 0);
            assert_eq!(sys::try_wait(child), Err(Errno::ECHILD));
        },
    );
}

#[test]
fn an_unrelated_child_does_not_change_the_restore_worker_or_polling() {
    isolated_time_test(
        "guest::time::daemon::tests::an_unrelated_child_does_not_change_the_restore_worker_or_polling",
        || {
            let ops = FakeOps::new([]);
            let runtime = Runtime::new(&ops, true);
            let mut daemon = polling_daemon(9);
            let child = finished_restore_child(Some(0));
            daemon.worker = Some(RestoreWorker {
                process: absent_process(),
                promote_ns: Some(11),
            });
            reap_children(&runtime, &mut daemon);
            let worker = daemon.worker.unwrap();
            assert_eq!(worker.process, absent_process());
            assert_eq!(worker.promote_ns, Some(11));
            assert_eq!(daemon.polls, 9);
            assert!(ops.console.lock().unwrap().is_empty());
            assert_eq!(sys::try_wait(child), Err(Errno::ECHILD));
        },
    );
}

#[test]
fn restore_records_select_only_the_current_generations_new_cpus() {
    isolated_time_test(
        "guest::time::daemon::tests::restore_records_select_only_the_current_generations_new_cpus",
        || {
            let mut state = TimeState::default();
            state.generation = 7;
            system::state_store(&state).unwrap();
            assert_eq!(parse_restore_state(), Ok((CpuMask::EMPTY, 7)));
            for (record, expected) in [
                (
                    "generation=7\nnew_cpus=1,3-4\n",
                    CpuMask::parse_new(b"1,3-4").unwrap(),
                ),
                ("generation=6\nnew_cpus=1,3-4\n", CpuMask::EMPTY),
                ("generation=7\nnew_cpus=none\n", CpuMask::EMPTY),
            ] {
                std::fs::write("/run/nvx/time-restore", record).unwrap();
                assert_eq!(parse_restore_state(), Ok((expected, 7)), "{record}");
            }
        },
    );
}

#[test]
fn invalid_restore_state_reports_a_failure_without_starting_a_worker() {
    isolated_time_test(
        "guest::time::daemon::tests::invalid_restore_state_reports_a_failure_without_starting_a_worker",
        || {
            for malformed_record in [false, true] {
                if malformed_record {
                    system::state_store(&TimeState::default()).unwrap();
                    std::fs::write("/run/nvx/time-restore", b"generation=bad\n").unwrap();
                }
                let detail = if malformed_record {
                    "the restore record is malformed"
                } else {
                    "the time state is unreadable"
                };
                assert_eq!(parse_restore_state(), Err(detail.as_bytes().to_vec()));
                let ops = FakeOps::new([]);
                let runtime = Runtime::new(&ops, true);
                runtime.set_generation(19);
                let mut daemon = polling_daemon(9);
                start_restore(
                    &runtime,
                    &mut daemon,
                    PendingRestore {
                        due_ns: clock_ns(sys::Clock::Monotonic),
                        readiness_us: 37,
                    },
                );
                assert!(daemon.worker.is_none());
                assert_eq!(daemon.polls, 9);
                assert_eq!(runtime.generation(), 19);
                assert!(!sys::tests::has_child());
                let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
                assert!(console.contains("G_REPAIR_CHECKS"), "{console}");
                assert!(console.contains("phase=restore"), "{console}");
                assert!(console.contains(detail), "{console}");
            }
        },
    );
}

#[test]
fn a_refused_restore_fork_reports_a_failure_without_tracking_a_worker() {
    isolated_time_test(
        "guest::time::daemon::tests::a_refused_restore_fork_reports_a_failure_without_tracking_a_worker",
        || {
            let mut state = TimeState::default();
            state.generation = 7;
            system::state_store(&state).unwrap();
            let ops = FakeOps::new([]);
            let runtime = Runtime::new(&ops, true);
            let mut daemon = polling_daemon(9);
            // The harness's waiting thread makes the production fork refuse with EBUSY.
            start_restore(
                &runtime,
                &mut daemon,
                PendingRestore {
                    due_ns: clock_ns(sys::Clock::Monotonic),
                    readiness_us: 37,
                },
            );
            assert!(daemon.worker.is_none());
            assert_eq!(daemon.polls, 9);
            assert_eq!(runtime.generation(), 7);
            assert!(!sys::tests::has_child());
            let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
            assert!(console.contains("G_REPAIR_CHECKS"), "{console}");
            assert!(console.contains("phase=restore"), "{console}");
            assert!(
                console.contains(&format!(
                    "cannot start the restore work: {}",
                    Errno::EBUSY.desc()
                )),
                "{console}"
            );
        },
    );
}

#[test]
fn starting_restore_tracks_the_worker_and_its_promotion_deadline() {
    isolated_time_test(
        "guest::time::daemon::tests::starting_restore_tracks_the_worker_and_its_promotion_deadline",
        || {
            sys::reset_child_signal();
            match sys::tests::fork_isolated_test().unwrap() {
                ForkResult::Parent(child) => {
                    assert_eq!(sys::wait(child), Some(ChildStatus::Exited(0)));
                }
                ForkResult::Child => {
                    // This caller has one thread, so the real worker fork can succeed.
                    // Normal process exit saves its coverage, unlike the worker's _exit.
                    let outcome = std::panic::catch_unwind(|| {
                        let _files = restore_files();
                        let ops = restore_runtime_ops();
                        let runtime = Runtime::new(&ops, true);
                        let mut daemon = polling_daemon(9);
                        let restore = PendingRestore {
                            due_ns: clock_ns(sys::Clock::Monotonic) - NSEC_PER_SEC,
                            readiness_us: 37,
                        };
                        start_restore(&runtime, &mut daemon, restore);
                        let worker = daemon.worker.expect("restore worker was not started");
                        let killed = sys::kill_process(worker.process);
                        let status = sys::wait(worker.process);
                        assert!(matches!(killed, Ok(()) | Err(Errno::ESRCH)), "{killed:?}");
                        assert!(status.is_some(), "worker was not a waitable child");
                        assert!(!sys::tests::has_child());
                        assert_eq!(runtime.generation(), 7);
                        assert_eq!(daemon.polls, 9);
                        assert_eq!(worker.promote_ns, Some(restore.due_ns + IDLE_BOUND_NS));
                        assert!(ops.console.lock().unwrap().is_empty());
                    });
                    std::process::exit(i32::from(outcome.is_err()));
                }
            }
        },
    );
}

/// One accepted sample, 1,200 ns ahead of the guest clock, with a host disruption counter.
fn polling_ops(disruption: u32) -> FakeOps {
    FakeOps::new(
        std::iter::once(u32::from(system::PORTB_TIME_WINDOW)).chain(sample_input(
            0,
            FakeOps::REALTIME_NS as u64 + 1_000,
            sample_reference(0),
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
    isolated_time_test(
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
                assert_eq!((state.host_disruption, state.offset_ns), (5, 1_200));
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
    isolated_time_test(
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
    isolated_time_test(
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
    isolated_time_test(
        "guest::time::daemon::tests::discipline_polls_report_only_nonzero_stall_counts",
        || {
            let _kernel =
                sys::tests::TmpfsMount::mount(c"nvx-test", c"/sys/kernel", c"mode=0755").unwrap();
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
    ops.msrs
        .insert(sys::x86::msr::HV_TSC_FREQUENCY, Ok(2_000_000_000));
    ops.msrs.insert(
        sys::x86::msr::HV_REFERENCE_TSC,
        Ok(0x0123_4000 | sys::x86::msr::HV_REFERENCE_TSC_ENABLE),
    );
    for path in [kernel::CURRENT_CLOCKSOURCE, kernel::AVAILABLE_CLOCKSOURCES] {
        ops.files.insert(
            path.to_owned(),
            Ok(b"hyperv_clocksource_tsc_page\n".to_vec()),
        );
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
fn restore_files() -> (
    sys::tests::TmpfsMount<'static>,
    sys::tests::TmpfsMount<'static>,
) {
    let kernel = sys::tests::TmpfsMount::mount(c"nvx-test", c"/sys/kernel", c"mode=0755").unwrap();
    let devices =
        sys::tests::TmpfsMount::mount(c"nvx-test", c"/sys/devices", c"mode=0755").unwrap();
    std::fs::create_dir_all("/sys/devices/system/cpu").unwrap();
    std::fs::write("/sys/devices/system/cpu/possible", b"0\n").unwrap();
    std::fs::write("/sys/devices/system/cpu/online", b"0\n").unwrap();
    std::fs::write("/sys/kernel/rcu_stall_count", b"0\n").unwrap();
    std::fs::write("/proc/self/comm", DAEMON_NAME.to_bytes()).unwrap();
    std::fs::write("/run/nvx/time/daemon.pid", std::process::id().to_string()).unwrap();
    let mut state = TimeState::default();
    state.generation = 7;
    state.tsc_hz = 2_000_000_000;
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
fn restore_work_records_successful_checks() {
    isolated_time_test(
        "guest::time::daemon::tests::restore_work_records_successful_checks",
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
            restore_work(&Runtime::new(&ops, true), CpuMask::EMPTY, &timing);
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
            assert!(ops.console.lock().unwrap().is_empty());
        },
    );
}

#[test]
fn restore_work_reports_unreadable_cpu_sets_and_skips_processor_checks() {
    isolated_time_test(
        "guest::time::daemon::tests::restore_work_reports_unreadable_cpu_sets_and_skips_processor_checks",
        || {
            let _files = restore_files();
            std::fs::remove_file("/sys/devices/system/cpu/online").unwrap();
            let ops = restore_runtime_ops();
            restore_work(&Runtime::new(&ops, true), CpuMask::EMPTY, &restore_timing());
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
    Runtime::new(&ops, true).repair_failure(ViolationCode::RepairChecks, b"revoke");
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
