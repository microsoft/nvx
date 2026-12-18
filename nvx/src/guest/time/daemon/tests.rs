use super::*;
use crate::guest::sys::{ClockAdjustment, FrequencyHold};
use crate::guest::time::system::tests::{
    FakeOps, FakePowerOff, isolated_time_test, sample_input, sample_reference,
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

/// A nonblocking log reader whose test-owned input preserves kernel record boundaries.
fn kernel_log_records(records: &[&[u8]]) -> FileDescriptor {
    let (reader, writer) = std::os::unix::net::UnixDatagram::pair().unwrap();
    reader.set_nonblocking(true).unwrap();
    for record in records {
        assert_eq!(writer.send(record).unwrap(), record.len());
    }
    FileDescriptor::from_owned(reader.into())
}

#[test]
fn kernel_log_draining_delivers_valid_messages_in_order_and_skips_malformed_records() {
    let log = kernel_log_records(&[
        b"6,1,100,-;first message\n SUBSYSTEM=test\n",
        b"no record header",
        b"4,2,200,-;second message\n",
        b"6,3,300,-;\xff\n",
    ]);
    let mut messages = Vec::new();
    assert_eq!(
        kmsg_drain(&log, |message| messages.push(message.to_vec())),
        Ok(())
    );
    assert_eq!(
        messages,
        [
            b"first message".to_vec(),
            b"second message".to_vec(),
            vec![0xff],
        ]
    );
    assert_eq!(
        kmsg_drain(&log, |_| panic!("the log was already drained")),
        Ok(())
    );
}

#[test]
fn kernel_log_draining_returns_at_end_of_file() {
    let (reader, writer) = sys::create_pipe().unwrap();
    writer.write_all(b"6,1,100,-;last message\n").unwrap();
    drop(writer);
    let mut messages = Vec::new();
    assert_eq!(
        kmsg_drain(&reader, |message| messages.push(message.to_vec())),
        Ok(())
    );
    assert_eq!(messages, [b"last message".to_vec()]);
}

#[test]
fn kernel_log_draining_propagates_read_errors() {
    let directory = sys::open(
        c"/",
        OpenFlags::O_RDONLY | OpenFlags::O_DIRECTORY,
        Mode::empty(),
    )
    .unwrap();
    assert_eq!(
        kmsg_drain(&directory, |_| panic!("a failed read has no message")),
        Err(Errno::EISDIR)
    );
}

#[test]
fn opening_the_kernel_log_skips_old_records_and_reads_new_ones() {
    isolated_time_test(
        "guest::time::daemon::tests::opening_the_kernel_log_skips_old_records_and_reads_new_ones",
        || {
            use std::io::Write;

            let _devices =
                sys::tests::TmpfsMount::mount(c"nvx-test", c"/dev", c"mode=0755").unwrap();
            std::fs::write("/dev/kmsg", b"6,1,100,-;old message\n").unwrap();
            let ops = FakeOps::new([]);
            let runtime = Runtime::new(&ops, true);
            let mut checks = Checks::empty(Phase::Boot);
            let log = open_kernel_log(&runtime, &mut checks).unwrap();
            assert_eq!(
                kmsg_drain(&log, |_| panic!("old records must be skipped")),
                Ok(())
            );
            let mut writer = std::fs::OpenOptions::new()
                .append(true)
                .open("/dev/kmsg")
                .unwrap();
            writer.write_all(b"6,2,200,-;new message\n").unwrap();
            let mut messages = Vec::new();
            assert_eq!(
                kmsg_drain(&log, |message| messages.push(message.to_vec())),
                Ok(())
            );
            assert_eq!(messages, [b"new message".to_vec()]);
            assert_eq!(checks.failures, 0);
            assert!(ops.console.lock().unwrap().is_empty());
        },
    );
}

#[test]
fn opening_the_kernel_log_reports_open_and_seek_failures() {
    isolated_time_test(
        "guest::time::daemon::tests::opening_the_kernel_log_reports_open_and_seek_failures",
        || {
            let _devices =
                sys::tests::TmpfsMount::mount(c"nvx-test", c"/dev", c"mode=0755").unwrap();
            for error in [Errno::ENOENT, Errno::ESPIPE] {
                if error == Errno::ESPIPE {
                    sys::tests::create_fifo(c"/dev/kmsg", Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
                }
                let ops = FakeOps::new([]);
                let runtime = Runtime::new(&ops, false).strict();
                let mut checks = Checks::empty(Phase::Boot);
                assert!(open_kernel_log(&runtime, &mut checks).is_none());
                assert_eq!(checks.failures, 1);
                let violation = runtime.take_violation().unwrap();
                assert_eq!(violation.code(), "G_CONFORMANCE_C4");
                assert_eq!(violation.status(), 193);
                assert_eq!(
                    violation.detail(),
                    format!("open /dev/kmsg: {}", error.desc())
                );
                let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
                assert_eq!(console.lines().count(), 1, "{console}");
                assert!(
                    console.contains("source=conformance phase=boot "),
                    "{console}"
                );
                assert_eq!(ops.power.load(std::sync::atomic::Ordering::Relaxed), 0);
            }
        },
    );
}

#[test]
fn the_kernel_watcher_ignores_ordinary_malformed_and_own_records() {
    isolated_time_test(
        "guest::time::daemon::tests::the_kernel_watcher_ignores_ordinary_malformed_and_own_records",
        || {
            let mut state = TimeState::default();
            state.violations = 9;
            system::state_store(&state).unwrap();
            let ops = FakeOps::new([]);
            let runtime = Runtime::new(&ops, false);
            let mut daemon = polling_daemon(0);
            daemon.kmsg = kernel_log_records(&[
                b"6,1,100,-;NET: Registered protocol family 2\n",
                b"Marking TSC unstable due to missing header",
                b"6,2,200,-;NVX-TIME-ABI-VIOLATION: detail=\"Marking TSC unstable due to test\"\n",
                b"6,3,300,-;ordinary message\n Marking TSC unstable due to metadata\n",
            ]);
            watch_kernel_log(&runtime, &daemon);
            assert!(ops.console.lock().unwrap().is_empty());
            assert!(ops.kernel_log.lock().unwrap().is_empty());
            assert!(ops.output.lock().unwrap().is_empty());
            assert_eq!(ops.power.load(std::sync::atomic::Ordering::Relaxed), 0);
            assert_eq!(state_load().unwrap().violations, 9);
        },
    );
}

#[test]
fn the_kernel_watcher_reports_each_problem_and_respects_report_only_mode() {
    isolated_time_test(
        "guest::time::daemon::tests::the_kernel_watcher_reports_each_problem_and_respects_report_only_mode",
        || {
            for report_only in [false, true] {
                system::state_store(&TimeState::default()).unwrap();
                let ops = FakeOps::new([]);
                let runtime = Runtime::new(&ops, report_only);
                runtime.set_generation(7);
                let mut daemon = polling_daemon(0);
                daemon.kmsg = kernel_log_records(&[
                    b"6,1,100,-;Marking TSC unstable due to test\n",
                    b"6,2,200,-;ordinary message\n",
                    b"4,3,300,-;rcu: INFO: test detected stalls on CPUs/tasks\n",
                ]);
                watch_kernel_log(&runtime, &daemon);
                let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
                let lines = console.lines().collect::<Vec<_>>();
                assert_eq!(lines.len(), 2, "{console}");
                for (line, code, message) in [
                    (
                        lines[0],
                        "G_TSC_UNSTABLE",
                        "Marking TSC unstable due to test",
                    ),
                    (
                        lines[1],
                        "G_RCU_STALL",
                        "rcu: INFO: test detected stalls on CPUs/tasks",
                    ),
                ] {
                    let prefix = if report_only {
                        "NVX-TIME-REPORT"
                    } else {
                        "NVX-TIME-ABI"
                    };
                    assert!(
                        line.starts_with(&format!("{prefix}-VIOLATION: v=1 code={code} ")),
                        "{line}"
                    );
                    assert!(
                        line.contains("source=watcher phase=runtime generation=7 "),
                        "{line}"
                    );
                    assert!(line.ends_with(&format!("detail=\"{message}\"")), "{line}");
                }
                assert_eq!(
                    ops.power.load(std::sync::atomic::Ordering::Relaxed),
                    if report_only { 0 } else { 194 }
                );
                assert_eq!(state_load().unwrap().violations, 2);
                watch_kernel_log(&runtime, &daemon);
                assert_eq!(
                    String::from_utf8(ops.console.lock().unwrap().clone()).unwrap(),
                    console
                );
                assert_eq!(state_load().unwrap().violations, 2);
            }
        },
    );
}

#[test]
fn the_kernel_watcher_limits_details_without_limiting_problem_detection() {
    isolated_time_test(
        "guest::time::daemon::tests::the_kernel_watcher_limits_details_without_limiting_problem_detection",
        || {
            for length in [399, 400, 464] {
                system::state_store(&TimeState::default()).unwrap();
                let message = format!("{}TSC ADJUST", "x".repeat(length - "TSC ADJUST".len()));
                let record = format!("6,1,100,-;{message}\n");
                let ops = FakeOps::new([]);
                let runtime = Runtime::new(&ops, false).strict();
                let mut daemon = polling_daemon(0);
                daemon.kmsg = kernel_log_records(&[record.as_bytes()]);
                watch_kernel_log(&runtime, &daemon);
                let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
                assert_eq!(console.lines().count(), 1, "{console}");
                assert!(console.contains("code=G_TSC_ADJUST "), "{console}");
                // The retained detail precedes the event formatter's separate size limit.
                let violation = runtime.take_violation().unwrap();
                assert_eq!(violation.detail(), &message[..length.min(400)]);
                assert_eq!(violation.code(), "G_TSC_ADJUST");
                assert_eq!(violation.status(), 194);
                assert_eq!(state_load().unwrap().violations, 1);
                assert_eq!(ops.power.load(std::sync::atomic::Ordering::Relaxed), 0);
            }
        },
    );
}

/// A private replacement for process settings, never the host's out-of-memory adjustment.
fn daemon_process_settings() -> sys::tests::TmpfsMount<'static> {
    let proc = sys::tests::TmpfsMount::mount(c"nvx-test", c"/proc", c"mode=0755").unwrap();
    std::fs::create_dir("/proc/self").unwrap();
    std::fs::write("/proc/self/oom_score_adj", b"0").unwrap();
    proc
}

#[test]
fn daemon_setup_preserves_its_clock_sample_and_arms_the_initial_poll() {
    isolated_time_test(
        "guest::time::daemon::tests::daemon_setup_preserves_its_clock_sample_and_arms_the_initial_poll",
        || {
            let _settings = daemon_process_settings();
            for accepted in [None, Some(123)] {
                let log = kernel_log_records(&[b"6,1,100,-;new message\n"]);
                let before = std::time::Instant::now();
                let daemon = setup_daemon(log, accepted).unwrap();
                assert_eq!(daemon.last_accepted_ns, accepted);
                assert_eq!(daemon.polls, 0);
                assert!(daemon.restore.is_none());
                assert!(daemon.worker.is_none());
                assert_eq!(std::fs::read("/proc/self/oom_score_adj").unwrap(), b"-1000");
                let Some(nix::sys::timer::Expiration::OneShot(remaining)) =
                    daemon.timer.expiration().unwrap()
                else {
                    panic!("the initial poll timer must be armed once");
                };
                let elapsed = before.elapsed();
                let remaining = Duration::from(remaining);
                assert!(remaining <= Duration::from_secs(16), "{remaining:?}");
                assert!(
                    remaining + elapsed >= Duration::from_secs(16),
                    "{remaining:?}, setup elapsed {elapsed:?}"
                );
                let blocked = nix::sys::signal::SigSet::thread_get_mask().unwrap();
                for signal in [Signal::SIGUSR1, Signal::SIGTERM, Signal::SIGCHLD] {
                    assert!(blocked.contains(signal), "{signal:?}");
                }
                let mut messages = Vec::new();
                kmsg_drain(&daemon.kmsg, |message| messages.push(message.to_vec())).unwrap();
                assert_eq!(messages, [b"new message".to_vec()]);
            }
        },
    );
}

#[test]
fn daemon_setup_returns_an_error_when_process_settings_cannot_be_written() {
    isolated_time_test(
        "guest::time::daemon::tests::daemon_setup_returns_an_error_when_process_settings_cannot_be_written",
        || {
            let _settings = daemon_process_settings();
            std::fs::remove_file("/proc/self/oom_score_adj").unwrap();
            let result = setup_daemon(kernel_log_records(&[]), Some(123));
            assert_eq!(result.err(), Some(Errno::ENOENT));
            assert!(!std::path::Path::new("/run/nvx/time/daemon.pid").exists());
        },
    );
}

#[test]
fn becoming_the_daemon_sets_its_name_and_replaces_the_published_pid() {
    isolated_time_test(
        "guest::time::daemon::tests::becoming_the_daemon_sets_its_name_and_replaces_the_published_pid",
        || {
            let _settings = daemon_process_settings();
            std::fs::write("/run/nvx/time/daemon.pid", b"old process\n").unwrap();
            let daemon = become_daemon(kernel_log_records(&[]), Some(123)).unwrap();
            assert_eq!(nix::sys::prctl::get_name().unwrap().as_c_str(), DAEMON_NAME);
            assert_eq!(
                std::fs::read("/run/nvx/time/daemon.pid").unwrap(),
                sys::current_process().line()
            );
            assert!(!std::path::Path::new("/run/nvx/time/daemon.pid.tmp").exists());
            assert_eq!(daemon.last_accepted_ns, Some(123));
            assert!(daemon.worker.is_none());
        },
    );
}

#[test]
fn a_failed_daemon_pid_publication_removes_its_temporary_record() {
    isolated_time_test(
        "guest::time::daemon::tests::a_failed_daemon_pid_publication_removes_its_temporary_record",
        || {
            let _settings = daemon_process_settings();
            std::fs::create_dir("/run/nvx/time/daemon.pid").unwrap();
            std::fs::write("/run/nvx/time/daemon.pid/keep", b"existing data").unwrap();
            let result = become_daemon(kernel_log_records(&[]), None);
            assert_eq!(result.err(), Some(Errno::EISDIR));
            assert_eq!(
                std::fs::read("/run/nvx/time/daemon.pid/keep").unwrap(),
                b"existing data"
            );
            assert!(!std::path::Path::new("/run/nvx/time/daemon.pid.tmp").exists());
        },
    );
}

/// Isolates boot inputs and makes host-only log and CPU-affinity operations fail predictably.
fn deferred_boot_files() -> [sys::tests::TmpfsMount<'static>; 3] {
    let proc = sys::tests::TmpfsMount::mount(c"nvx-test", c"/proc", c"mode=0755").unwrap();
    let devices =
        sys::tests::TmpfsMount::mount(c"nvx-test", c"/sys/devices", c"mode=0755").unwrap();
    let dev = sys::tests::TmpfsMount::mount(c"nvx-test", c"/dev", c"mode=0755").unwrap();
    std::fs::create_dir_all("/sys/devices/system/cpu").unwrap();
    std::fs::write("/sys/devices/system/cpu/possible", b"0\n").unwrap();
    std::fs::write("/sys/devices/system/cpu/online", b"0\n").unwrap();
    std::fs::write("/dev/kmsg", b"6,1,100,-;old message\n").unwrap();
    sys::tests::deny_system_call(nix::libc::SYS_syslog);
    sys::tests::deny_system_call(nix::libc::SYS_sched_setaffinity);
    [proc, devices, dev]
}

/// Valid nonprivileged boot evidence; the isolated host operations account for C1 and C4.
fn deferred_boot_ops() -> FakeOps {
    let mut ops = restore_runtime_ops();
    ops.files.insert(
        kernel::COMMAND_LINE.to_owned(),
        Ok(b"quiet clocksource=hyperv_clocksource_tsc_page tsc=reliable\n".to_vec()),
    );
    ops.files.insert(
        kernel::CPU_INFORMATION.to_owned(),
        Ok(b"processor: 0\ncpu MHz: 2000.000\n\
             flags: tsc constant_tsc nonstop_tsc tsc_known_freq rdtscp hypervisor arat\n"
            .to_vec()),
    );
    ops.paths.extend([
        (kernel::VMBUS.to_owned(), false),
        (kernel::CPU_FREQUENCY_POLICY.to_owned(), false),
    ]);
    ops.numbers.extend([
        (kernel::RCU_STALL_SUPPRESS.to_owned(), Ok(0)),
        (kernel::RCU_STALL_TIMEOUT.to_owned(), Ok(21)),
    ]);
    ops
}

#[test]
fn deferred_boot_checks_wait_and_return_their_results_and_log_reader() {
    isolated_time_test(
        "guest::time::daemon::tests::deferred_boot_checks_wait_and_return_their_results_and_log_reader",
        || {
            use std::io::Write;

            let _files = deferred_boot_files();
            let ops = deferred_boot_ops();
            let runtime = Runtime::new(&ops, true);
            let start = clock_ns(sys::Clock::Monotonic) + 20 * NSEC_PER_MSEC;
            let (checks, log) = deferred_boot_checks(&runtime, start, 0);
            assert!(clock_ns(sys::Clock::Monotonic) >= start);
            assert_eq!(checks.phase, Phase::Boot);
            assert_eq!(checks.possible, 1);
            assert_eq!(checks.online, CpuMask::EMPTY.with(0));
            assert_eq!(checks.cpuinfo.khz[0], Some(2_000_000));
            assert_eq!(checks.failures, 2);
            let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
            assert_eq!(console.lines().count(), 2, "{console}");
            assert!(console.contains("G_CONFORMANCE_C4"), "{console}");
            assert!(
                console.contains("no buffer for the -1-byte kernel log"),
                "{console}"
            );
            assert!(console.contains("G_CONFORMANCE_C1"), "{console}");
            assert!(console.contains("cannot run on cpu 0"), "{console}");
            let log = log.expect("the watcher must retain its log reader");
            kmsg_drain(&log, |_| panic!("old boot records must be skipped")).unwrap();
            let mut writer = std::fs::OpenOptions::new()
                .append(true)
                .open("/dev/kmsg")
                .unwrap();
            writer.write_all(b"6,2,200,-;later message\n").unwrap();
            let mut messages = Vec::new();
            kmsg_drain(&log, |message| messages.push(message.to_vec())).unwrap();
            assert_eq!(messages, [b"later message".to_vec()]);
            assert_eq!(ops.power.load(std::sync::atomic::Ordering::Relaxed), 0);
        },
    );
}

#[test]
fn deferred_boot_checks_keep_failures_from_initial_startup() {
    isolated_time_test(
        "guest::time::daemon::tests::deferred_boot_checks_keep_failures_from_initial_startup",
        || {
            let _files = deferred_boot_files();
            for prior_failures in [0, 3] {
                let ops = deferred_boot_ops();
                let runtime = Runtime::new(&ops, true);
                let (checks, log) =
                    deferred_boot_checks(&runtime, clock_ns(sys::Clock::Monotonic), prior_failures);
                assert!(log.is_some());
                assert_eq!(checks.failures, prior_failures + 2);
                let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
                assert_eq!(console.lines().count(), 2, "{console}");
                assert!(
                    console.lines().all(|line| line.contains("phase=boot ")),
                    "{console}"
                );
            }
        },
    );
}

#[test]
fn deferred_boot_checks_continue_when_the_kernel_log_is_unavailable() {
    isolated_time_test(
        "guest::time::daemon::tests::deferred_boot_checks_continue_when_the_kernel_log_is_unavailable",
        || {
            let _files = deferred_boot_files();
            std::fs::remove_file("/dev/kmsg").unwrap();
            let mut ops = deferred_boot_ops();
            ops.files
                .insert(kernel::TIMER_LIST.to_owned(), Err(Errno::EIO));
            let runtime = Runtime::new(&ops, true);
            let (checks, log) = deferred_boot_checks(&runtime, clock_ns(sys::Clock::Monotonic), 0);
            assert!(log.is_none());
            assert_eq!(checks.failures, 3);
            assert_eq!(checks.cpuinfo.khz[0], Some(2_000_000));
            let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
            assert_eq!(console.lines().count(), 3, "{console}");
            assert!(console.contains("G_CONFORMANCE_C4"), "{console}");
            assert!(console.contains("open /dev/kmsg:"), "{console}");
            assert!(console.contains("G_CONFORMANCE_C7"), "{console}");
            assert!(console.contains("/proc/timer_list"), "{console}");
            assert!(console.contains("G_CONFORMANCE_C1"), "{console}");
            assert!(!console.contains("no buffer"), "{console}");
            assert_eq!(ops.power.load(std::sync::atomic::Ordering::Relaxed), 0);
        },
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

/// Ends this test's loop group and collects its leader, including on assertion failure.
struct LoopChild(Option<ProcessId>);

impl LoopChild {
    fn wait(mut self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};

            let child = self.0.unwrap();
            let status = waitid(
                Id::Pid(nix::unistd::Pid::from_raw(child.raw())),
                WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
            )
            .unwrap();
            if status != WaitStatus::StillAlive {
                // Keep the leader unreaped until its group is killed, so its ID cannot be reused.
                let killed = sys::kill_process_group(child);
                let status = sys::wait(child);
                self.0 = None;
                assert!(matches!(killed, Ok(()) | Err(Errno::ESRCH)), "{killed:?}");
                assert_eq!(status, Some(ChildStatus::Exited(0)));
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "daemon loop did not finish"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for LoopChild {
    fn drop(&mut self) {
        if let Some(child) = self.0 {
            let killed = sys::kill_process_group(child);
            let status = sys::wait(child);
            assert!(matches!(killed, Ok(()) | Err(Errno::ESRCH)), "{killed:?}");
            assert!(status.is_some(), "loop child was not collected");
        }
    }
}

/// Runs the real loop alone; its fake power-off unwinds so assertions and coverage can finish.
fn exercise_daemon_loop<T>(
    mut daemon: Daemon,
    mut ops: FakeOps,
    prepare: impl FnOnce(&mut Daemon) -> T,
    drive: impl FnOnce(&Daemon, &std::os::unix::net::UnixDatagram),
    check: impl FnOnce(&FakeOps, T, FakePowerOff),
) {
    let (reader, writer) = std::os::unix::net::UnixDatagram::pair().unwrap();
    reader.set_nonblocking(true).unwrap();
    writer
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    daemon.kmsg = FileDescriptor::from_owned(reader.into());
    let (ready, announce) = sys::create_pipe().unwrap();
    match sys::tests::fork_isolated_test().unwrap() {
        ForkResult::Child => {
            nix::unistd::setpgid(nix::unistd::Pid::from_raw(0), nix::unistd::Pid::from_raw(0))
                .unwrap();
            drop(ready);
            drop(writer);
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sys::reset_child_signal();
                daemon.signals = SignalDescriptor::new(&DAEMON_SIGNALS).unwrap();
                ops.power_off_panics = true;
                let context = prepare(&mut daemon);
                announce.write_all(b"ready").unwrap();
                drop(announce);
                let runtime = Runtime::new(&ops, false);
                let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    daemon_loop(&runtime, daemon);
                }))
                .expect_err("the loop cannot return");
                let stopped = match stopped.downcast::<FakePowerOff>() {
                    Ok(stopped) => *stopped,
                    Err(unexpected) => std::panic::resume_unwind(unexpected),
                };
                check(&ops, context, stopped);
            }));
            // Unlike _exit, normal exit writes this loop process's coverage profile.
            std::process::exit(i32::from(outcome.is_err()));
        }
        ForkResult::Parent(child) => {
            let child = LoopChild(Some(child));
            let process = nix::unistd::Pid::from_raw(child.0.unwrap().raw());
            nix::unistd::setpgid(process, process).unwrap();
            drop(announce);
            assert!(ready.wait_readable(5000).unwrap(), "loop setup timed out");
            let mut message = [0; 5];
            ready.read_exact(&mut message).unwrap();
            assert_eq!(&message, b"ready");
            drive(&daemon, &writer);
            child.wait();
        }
    }
}

#[test]
fn daemon_loop_cleanup_ends_workers_even_when_the_loop_has_exited() {
    isolated_time_test(
        "guest::time::daemon::tests::daemon_loop_cleanup_ends_workers_even_when_the_loop_has_exited",
        || {
            nix::sys::prctl::set_child_subreaper(true).unwrap();
            sys::reset_child_signal();
            for exit in [None, Some(0), Some(1)] {
                let (reader, writer) = sys::create_pipe().unwrap();
                let leader = match sys::tests::fork_isolated_test().unwrap() {
                    ForkResult::Child => {
                        drop(reader);
                        nix::unistd::setpgid(
                            nix::unistd::Pid::from_raw(0),
                            nix::unistd::Pid::from_raw(0),
                        )
                        .unwrap();
                        match sys::tests::fork_isolated_test().unwrap() {
                            ForkResult::Child => {
                                writer
                                    .write_all(&sys::current_process().raw().to_ne_bytes())
                                    .unwrap();
                                loop {
                                    nix::unistd::pause();
                                }
                            }
                            ForkResult::Parent(_) => {
                                drop(writer);
                                if let Some(status) = exit {
                                    sys::exit_immediately(status);
                                }
                                loop {
                                    nix::unistd::pause();
                                }
                            }
                        }
                    }
                    ForkResult::Parent(child) => LoopChild(Some(child)),
                };
                let process = nix::unistd::Pid::from_raw(leader.0.unwrap().raw());
                nix::unistd::setpgid(process, process).unwrap();
                drop(writer);
                assert!(reader.wait_readable(5000).unwrap());
                let mut bytes = [0; size_of::<i32>()];
                reader.read_exact(&mut bytes).unwrap();
                let worker =
                    ProcessId::from_positive(i64::from(i32::from_ne_bytes(bytes))).unwrap();
                let result = std::panic::catch_unwind(|| {
                    if exit.is_some() {
                        leader.wait();
                    } else {
                        // This is the same cleanup used when a parent assertion or timeout unwinds.
                        drop(leader);
                    }
                });
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let status = loop {
                    if let Some(status) = sys::try_wait(worker).unwrap() {
                        break Some(status);
                    }
                    if std::time::Instant::now() >= deadline {
                        sys::kill_process(worker).unwrap();
                        sys::wait(worker);
                        break None;
                    }
                    thread::sleep(Duration::from_millis(1));
                };
                assert_eq!(
                    status,
                    Some(ChildStatus::Signaled(9)),
                    "worker survived cleanup"
                );
                assert_eq!(
                    reader.read(&mut [0]).unwrap(),
                    0,
                    "worker retained the output pipe"
                );
                assert_eq!(result.is_err(), exit == Some(1));
                assert!(!sys::tests::has_child());
            }
        },
    );
}

fn wait_for_loop(mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "daemon loop made no expected progress"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

fn stop_loop(writer: &std::os::unix::net::UnixDatagram) {
    let record = b"6,2,200,-;Marking TSC unstable due to loop test\n";
    assert_eq!(writer.send(record).unwrap(), record.len());
}

fn assert_loop_violation(ops: &FakeOps, code: &str, status: PowerOffStatus) {
    let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
    assert_eq!(console.lines().count(), 1, "{console}");
    assert!(console.contains(&format!("code={code} ")), "{console}");
    assert_eq!(
        ops.power.load(std::sync::atomic::Ordering::Relaxed),
        usize::from(status.code())
    );
    assert_eq!(state_load().unwrap().violations, 1);
}

#[test]
fn daemon_loop_dispatches_timer_events_and_rearms_the_polling_cadence() {
    isolated_time_test(
        "guest::time::daemon::tests::daemon_loop_dispatches_timer_events_and_rearms_the_polling_cadence",
        || {
            let _kernel =
                sys::tests::TmpfsMount::mount(c"nvx-test", c"/sys/kernel", c"mode=0755").unwrap();
            std::fs::write("/sys/kernel/rcu_stall_count", b"0\n").unwrap();
            for (polls, period) in [(2, FAST_PERIOD), (3, SLOW_PERIOD)] {
                system::state_store(&TimeState::default()).unwrap();
                exercise_daemon_loop(
                    polling_daemon(polls),
                    polling_ops(5),
                    |daemon| daemon.timer.arm_after(Duration::from_nanos(1)).unwrap(),
                    |daemon, writer| {
                        wait_for_loop(|| {
                            let Some(nix::sys::timer::Expiration::OneShot(remaining)) =
                                daemon.timer.expiration().unwrap()
                            else {
                                return false;
                            };
                            let remaining = Duration::from(remaining);
                            state_load().unwrap().samples == 1
                                && remaining <= period
                                && remaining > period - Duration::from_secs(1)
                        });
                        stop_loop(writer);
                    },
                    |ops, (), _| {
                        let state = state_load().unwrap();
                        assert_eq!((state.samples, state.rejected_samples), (1, 0));
                        assert_eq!((state.host_disruption, state.offset_ns), (5, 1_200));
                        assert!(state.synchronized);
                        let adjustments = ops.adjustments.lock().unwrap();
                        let corrections = adjustments
                            .iter()
                            .filter(|&&adjustment| adjustment != ClockAdjustment::Query)
                            .collect::<Vec<_>>();
                        assert!(matches!(
                            corrections.as_slice(),
                            [ClockAdjustment::Slew { .. }]
                        ));
                        assert!(ops.input.lock().unwrap().is_empty());
                        assert_loop_violation(ops, "G_TSC_UNSTABLE", PowerOffStatus::Violation);
                    },
                );
            }
        },
    );
}

#[test]
fn daemon_loop_dispatches_kernel_messages_to_the_watcher() {
    isolated_time_test(
        "guest::time::daemon::tests::daemon_loop_dispatches_kernel_messages_to_the_watcher",
        || {
            system::state_store(&TimeState::default()).unwrap();
            exercise_daemon_loop(
                polling_daemon(0),
                FakeOps::new([]),
                |_| {},
                |_, writer| {
                    writer.send(b"6,1,100,-;ordinary boot message\n").unwrap();
                    stop_loop(writer);
                },
                |ops, (), _| {
                    assert_loop_violation(ops, "G_TSC_UNSTABLE", PowerOffStatus::Violation);
                    let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
                    assert!(
                        console.contains("source=watcher phase=runtime generation=0 "),
                        "{console}"
                    );
                    assert!(
                        console.contains("Marking TSC unstable due to loop test"),
                        "{console}"
                    );
                    assert_eq!(state_load().unwrap().samples, 0);
                    assert!(ops.adjustments.lock().unwrap().is_empty());
                },
            );
        },
    );
}

#[test]
fn daemon_loop_wakes_for_pending_restore_work_without_starting_it_early() {
    isolated_time_test(
        "guest::time::daemon::tests::daemon_loop_wakes_for_pending_restore_work_without_starting_it_early",
        || {
            system::state_store(&TimeState::default()).unwrap();
            std::fs::write("/run/nvx/time-restore", b"generation=bad\n").unwrap();
            exercise_daemon_loop(
                polling_daemon(0),
                FakeOps::new([]),
                |daemon| {
                    let due_ns = clock_ns(sys::Clock::Monotonic) + 50 * NSEC_PER_MSEC;
                    daemon.restore = Some(PendingRestore {
                        due_ns,
                        readiness_us: 37,
                    });
                    due_ns
                },
                |_, _| {},
                |ops, due_ns, stopped| {
                    assert!(
                        stopped.monotonic_ns >= due_ns,
                        "restore started before its deadline"
                    );
                    assert_loop_violation(ops, "G_REPAIR_CHECKS", PowerOffStatus::Repair);
                    let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
                    assert!(
                        console.contains("the restore record is malformed"),
                        "{console}"
                    );
                    assert!(!sys::tests::has_child());
                },
            );
        },
    );
}

#[test]
fn daemon_loop_keeps_pending_restore_work_behind_an_active_worker() {
    isolated_time_test(
        "guest::time::daemon::tests::daemon_loop_keeps_pending_restore_work_behind_an_active_worker",
        || {
            let _kernel =
                sys::tests::TmpfsMount::mount(c"nvx-test", c"/sys/kernel", c"mode=0755").unwrap();
            std::fs::write("/sys/kernel/rcu_stall_count", b"0\n").unwrap();
            system::state_store(&TimeState::default()).unwrap();
            std::fs::write("/run/nvx/time-restore", b"generation=bad\n").unwrap();
            let supervisor = sys::current_process();
            exercise_daemon_loop(
                polling_daemon(0),
                polling_ops(5),
                |daemon| {
                    // This live test process stands in for a tracked worker; it is never signaled.
                    daemon.worker = Some(RestoreWorker {
                        process: supervisor,
                        promote_ns: None,
                    });
                    daemon.restore = Some(PendingRestore {
                        due_ns: 0,
                        readiness_us: 37,
                    });
                    daemon.timer.arm_after(Duration::from_nanos(1)).unwrap();
                },
                |daemon, writer| {
                    wait_for_loop(|| {
                        state_load().unwrap().samples == 1
                            && daemon.timer.expiration().unwrap().is_some_and(|expiration| {
                                matches!(expiration, nix::sys::timer::Expiration::OneShot(remaining)
                                    if Duration::from(remaining) > Duration::from_secs(15))
                            })
                    });
                    stop_loop(writer);
                },
                |ops, (), _| {
                    assert_eq!(state_load().unwrap().samples, 1);
                    assert_loop_violation(ops, "G_TSC_UNSTABLE", PowerOffStatus::Violation);
                    assert!(!sys::tests::has_child());
                },
            );
        },
    );
}

#[test]
fn daemon_loop_reaps_a_completed_worker_and_restarts_fast_polling() {
    isolated_time_test(
        "guest::time::daemon::tests::daemon_loop_reaps_a_completed_worker_and_restarts_fast_polling",
        || {
            system::state_store(&TimeState::default()).unwrap();
            exercise_daemon_loop(
                polling_daemon(9),
                FakeOps::new([]),
                |daemon| {
                    let worker = finished_restore_child(Some(0));
                    daemon.worker = Some(RestoreWorker {
                        process: worker,
                        promote_ns: None,
                    });
                    worker
                },
                |daemon, writer| {
                    wait_for_loop(|| {
                        daemon
                            .timer
                            .expiration()
                            .unwrap()
                            .is_some_and(|expiration| {
                                matches!(expiration, nix::sys::timer::Expiration::OneShot(remaining)
                                if Duration::from(remaining) > Duration::from_secs(15)
                                    && Duration::from(remaining) <= FAST_PERIOD)
                            })
                    });
                    stop_loop(writer);
                },
                |ops, worker, _| {
                    assert_eq!(sys::try_wait(worker), Err(Errno::ECHILD));
                    assert!(!sys::tests::has_child());
                    assert_eq!(state_load().unwrap().samples, 0);
                    assert!(ops.adjustments.lock().unwrap().is_empty());
                    assert_loop_violation(ops, "G_TSC_UNSTABLE", PowerOffStatus::Violation);
                },
            );
        },
    );
}

/// Waits for the worker's published result and for the loop to collect every child.
fn wait_for_loop_restore(daemon: &Daemon) {
    let process = checks::daemon_pid().expect("the test loop must be published");
    let children = format!("/proc/{0}/task/{0}/children", process.raw());
    wait_for_loop(|| {
        state_load()
            .unwrap()
            .check(Phase::Restore)
            .unwrap()
            .status
            .is_some()
            && std::fs::read_to_string(&children)
                .unwrap()
                .trim()
                .is_empty()
            && daemon
                .timer
                .expiration()
                .unwrap()
                .is_some_and(|expiration| {
                    matches!(expiration, nix::sys::timer::Expiration::OneShot(remaining)
                        if Duration::from(remaining) > Duration::from_secs(15)
                            && Duration::from(remaining) <= FAST_PERIOD)
                })
    });
}

fn assert_loop_restore(ops: &FakeOps) {
    let state = state_load().unwrap();
    let check = state.check(Phase::Restore).unwrap();
    assert_eq!(check.status, Some(super::super::state::CheckStatus::Ok));
    assert_eq!((check.cpus, check.generation, check.failures), (1, 7, None));
    assert!(check.cpu_us >= 0);
    assert_eq!(state.samples, 0);
    assert!(!sys::tests::has_child());
    assert_loop_violation(ops, "G_TSC_UNSTABLE", PowerOffStatus::Violation);
}

#[test]
fn daemon_loop_runs_a_signaled_restore_and_collects_its_worker() {
    isolated_time_test(
        "guest::time::daemon::tests::daemon_loop_runs_a_signaled_restore_and_collects_its_worker",
        || {
            let _files = restore_files();
            exercise_daemon_loop(
                polling_daemon(9),
                restore_runtime_ops(),
                |_| {
                    sys::set_command_name(DAEMON_NAME).unwrap();
                    std::fs::write("/run/nvx/time/daemon.pid", sys::current_process().line())
                        .unwrap();
                },
                |daemon, writer| {
                    let process = checks::daemon_pid().unwrap();
                    let sent_ns = clock_ns(sys::Clock::Monotonic);
                    sys::queue_user_signal(process, 37).unwrap();
                    wait_for_loop_restore(daemon);
                    assert!(
                        clock_ns(sys::Clock::Monotonic) >= sent_ns + DEFERRED_START_NS,
                        "restore completed before its deferred start"
                    );
                    stop_loop(writer);
                },
                |ops, (), _| {
                    assert_loop_restore(ops);
                    assert!(
                        state_load()
                            .unwrap()
                            .check(Phase::Restore)
                            .unwrap()
                            .elapsed_us
                            >= 37
                    );
                    let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
                    assert!(console.contains("phase=runtime generation=7 "), "{console}");
                },
            );
        },
    );
}

#[test]
fn daemon_loop_starts_pending_restore_after_collecting_the_previous_worker() {
    isolated_time_test(
        "guest::time::daemon::tests::daemon_loop_starts_pending_restore_after_collecting_the_previous_worker",
        || {
            let _files = restore_files();
            exercise_daemon_loop(
                polling_daemon(9),
                restore_runtime_ops(),
                |daemon| {
                    sys::set_command_name(DAEMON_NAME).unwrap();
                    std::fs::write("/run/nvx/time/daemon.pid", sys::current_process().line())
                        .unwrap();
                    let worker = finished_restore_child(Some(0));
                    daemon.worker = Some(RestoreWorker {
                        process: worker,
                        promote_ns: None,
                    });
                    daemon.restore = Some(PendingRestore {
                        due_ns: clock_ns(sys::Clock::Monotonic),
                        readiness_us: 53,
                    });
                    worker
                },
                |daemon, writer| {
                    wait_for_loop_restore(daemon);
                    stop_loop(writer);
                },
                |ops, previous_worker, _| {
                    assert_eq!(sys::try_wait(previous_worker), Err(Errno::ECHILD));
                    assert_loop_restore(ops);
                    assert!(
                        state_load()
                            .unwrap()
                            .check(Phase::Restore)
                            .unwrap()
                            .elapsed_us
                            >= 53
                    );
                },
            );
        },
    );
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
