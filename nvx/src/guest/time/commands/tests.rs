use super::*;
use crate::guest::sys::{ClockAdjustment, Errno};
use crate::guest::time::state::{CheckStatus, HostClockStatus, TimeState};
use crate::guest::time::system::tests::{
    FakeOps, isolated_time_test, sample_input, sample_reference,
};

fn sample_ops(reference_time: u64, host: decoders::HostClock) -> FakeOps {
    FakeOps::new(
        std::iter::once(u32::from(PORTB_TIME_WINDOW)).chain(sample_input(
            7,
            FakeOps::REALTIME_NS as u64 + 1_000,
            reference_time,
            400,
            host,
        )),
    )
}

#[test]
fn sample_prints_the_host_fields_and_calculated_correction_without_changing_the_clock() {
    isolated_time_test(
        "guest::time::commands::tests::sample_prints_the_host_fields_and_calculated_correction_without_changing_the_clock",
        || {
            for known_bounds in [false, true] {
                let ops = sample_ops(
                    sample_reference(0),
                    decoders::HostClock {
                        status: HostClockStatus::Synchronized,
                        disruption: 5,
                        correction: 6_553_600,
                        correction_bound: known_bounds.then_some(66),
                        max_error_us: known_bounds.then_some(2_000),
                    },
                );
                let mut out = Vec::new();
                let mut err = Vec::new();
                assert_eq!(
                    cmd_sample(&Runtime::new(&ops, false), &mut out, &mut err),
                    Ok(())
                );
                let correction_bound = if known_bounds { "66" } else { "unknown" };
                let max_error = if known_bounds { "2000" } else { "unknown" };
                assert_eq!(
                    String::from_utf8(out).unwrap(),
                    format!(
                        "flags=0x00 generation=7 status=synchronized utc_ns={} \
                         reference_time=10001 pairing_ns=400 disruption=5 correction=6553600 \
                         correction_bound={correction_bound} max_error_us={max_error} \
                         before=10000 after=10002 realtime_ns={} \
                         theta_ns=1200 epsilon_ns=1601 frequency=6553600 frequency_limited=0\n",
                        FakeOps::REALTIME_NS + 1_000,
                        FakeOps::REALTIME_NS,
                    )
                );
                assert!(err.is_empty(), "{err:?}");
                assert_eq!(*ops.adjustments.lock().unwrap(), [ClockAdjustment::Query]);
                assert_eq!(*ops.output.lock().unwrap(), [(Port::PortbStatus, 0xa7)]);
                assert!(ops.input.lock().unwrap().is_empty());
                assert_eq!(sys::check_released(), Ok(()));
            }
        },
    );
}

#[test]
fn sample_reports_access_window_and_decoding_failures_without_success_output() {
    isolated_time_test(
        "guest::time::commands::tests::sample_reports_access_window_and_decoding_failures_without_success_output",
        || {
            for case in 0..3 {
                let mut ops = sample_ops(sample_reference(0), decoders::HostClock::default());
                let expected = match case {
                    0 => {
                        ops.grant_error = Some(Errno::EPERM);
                        format!("nvx-time: ioperm: {}\n", Errno::EPERM.desc())
                    }
                    1 => {
                        *ops.input.lock().unwrap() = [0].into();
                        "nvx-time: portb status 0x00 has no time window\n".to_owned()
                    }
                    _ => {
                        ops.input.lock().unwrap()[1] = 0;
                        "nvx-time: time sample version is 0\n".to_owned()
                    }
                };
                let mut out = Vec::new();
                let mut err = Vec::new();
                assert_eq!(
                    cmd_sample(&Runtime::new(&ops, false), &mut out, &mut err),
                    Err(CommandError::Operation),
                    "case {case}"
                );
                assert!(out.is_empty(), "{out:?}");
                assert_eq!(String::from_utf8(err).unwrap(), expected);
                assert_eq!(*ops.adjustments.lock().unwrap(), [ClockAdjustment::Query]);
                assert_eq!(sys::check_released(), Ok(()));
            }
        },
    );
}

#[test]
fn sample_keeps_raw_evidence_but_omits_correction_when_pairing_fails() {
    isolated_time_test(
        "guest::time::commands::tests::sample_keeps_raw_evidence_but_omits_correction_when_pairing_fails",
        || {
            let ops = sample_ops(1, decoders::HostClock::default());
            let mut out = Vec::new();
            let mut err = Vec::new();
            assert_eq!(
                cmd_sample(&Runtime::new(&ops, false), &mut out, &mut err),
                Err(CommandError::Operation)
            );
            let out = String::from_utf8(out).unwrap();
            assert_eq!(out.lines().count(), 1);
            assert!(out.starts_with(&format!(
                "flags=0x00 generation=7 status=unknown utc_ns={} reference_time=1 pairing_ns=400 ",
                FakeOps::REALTIME_NS + 1_000
            )), "{out}");
            assert!(
                out.ends_with(&format!(
                    "before=10000 after=10002 realtime_ns={}\n",
                    FakeOps::REALTIME_NS
                )),
                "{out}"
            );
            for field in [
                "theta_ns=",
                "epsilon_ns=",
                "frequency=",
                "frequency_limited=",
            ] {
                assert!(!out.contains(field), "{out}");
            }
            assert_eq!(
                String::from_utf8(err).unwrap(),
                "nvx-time: time sample reference time 1 is outside the guest's reads 10000 to 10002\n"
            );
            assert_eq!(*ops.adjustments.lock().unwrap(), [ClockAdjustment::Query]);
            assert!(ops.input.lock().unwrap().is_empty());
            assert_eq!(sys::check_released(), Ok(()));
        },
    );
}

fn completed_status() -> TimeState {
    let mut state = TimeState::default();
    state.generation = 7;
    state.tsc_hz = 2_000_000_000;
    state.lapic_hz = 100_000_000;
    state.synchronized = true;
    let boot = state.check_mut(Phase::Boot).unwrap();
    boot.status = Some(CheckStatus::Ok);
    boot.cpus = 2;
    boot.elapsed_us = 100;
    boot.cpu_us = 40;
    boot.failures = Some(0);
    state
}

/// Supplies private CPU sets and daemon evidence for the command's real conformance checks.
fn command_check_files() -> [sys::tests::TmpfsMount<'static>; 2] {
    let devices =
        sys::tests::TmpfsMount::mount(c"nvx-test", c"/sys/devices", c"mode=0755").unwrap();
    let kernel = sys::tests::TmpfsMount::mount(c"nvx-test", c"/sys/kernel", c"mode=0755").unwrap();
    std::fs::create_dir_all("/sys/devices/system/cpu").unwrap();
    std::fs::write("/sys/devices/system/cpu/possible", b"0\n").unwrap();
    std::fs::write("/sys/devices/system/cpu/online", b"0\n").unwrap();
    std::fs::write("/sys/kernel/rcu_stall_count", b"0\n").unwrap();
    std::fs::write("/proc/self/comm", system::DAEMON_NAME.to_bytes()).unwrap();
    std::fs::write("/run/nvx/time/daemon.pid", sys::current_process().line()).unwrap();
    system::state_store(&completed_status()).unwrap();
    [devices, kernel]
}

fn command_check_ops() -> FakeOps {
    let mut ops = FakeOps::new([]);
    for path in [
        sys::kernel::CURRENT_CLOCKSOURCE,
        sys::kernel::AVAILABLE_CLOCKSOURCES,
    ] {
        ops.files.insert(
            path.to_owned(),
            Ok(b"hyperv_clocksource_tsc_page\n".to_vec()),
        );
    }
    ops.files.insert(
        sys::kernel::TIMER_LIST.to_owned(),
        Ok(
            b"Tick Device: mode: 1\nPer CPU device: 0\nClock Event Device: lapic\n\
             mode: 3\nevent_handler: hrtimer_interrupt\n"
                .to_vec(),
        ),
    );
    ops.msrs.extend([
        (sys::x86::msr::HV_TSC_FREQUENCY, Ok(2_000_000_000)),
        (sys::x86::msr::HV_REFERENCE_TSC, Ok(0x0123_4001)),
    ]);
    ops
}

#[test]
fn check_runs_the_requested_phase_and_publishes_success_for_the_current_generation() {
    isolated_time_test(
        "guest::time::commands::tests::check_runs_the_requested_phase_and_publishes_success_for_the_current_generation",
        || {
            let _files = command_check_files();
            for (phase, name, other) in [
                (Phase::Capture, b"capture".as_slice(), Phase::Restore),
                (Phase::Restore, b"restore".as_slice(), Phase::Capture),
            ] {
                system::state_store(&completed_status()).unwrap();
                let ops = command_check_ops();
                let runtime = Runtime::new(&ops, true);
                let mut err = Vec::new();
                assert_eq!(
                    cmd_check(
                        &runtime,
                        &[b"--phase", name, b"--new-cpus", b"none"],
                        &mut err
                    ),
                    Ok(())
                );
                let state = system::state_load().unwrap();
                let recorded = state.check(phase).unwrap();
                assert_eq!(recorded.status, Some(CheckStatus::Ok));
                assert_eq!(
                    (recorded.cpus, recorded.generation, recorded.failures),
                    (1, 7, Some(0))
                );
                assert!(recorded.elapsed_us >= 0 && recorded.cpu_us >= 0);
                assert_eq!(state.check(other).unwrap().status, None);
                assert_eq!(
                    state.check(Phase::Boot).unwrap(),
                    completed_status().check(Phase::Boot).unwrap()
                );
                assert_eq!(runtime.generation(), 7);
                assert_eq!((state.tsc_hz, state.lapic_hz), (2_000_000_000, 100_000_000));
                assert_eq!(
                    ops.msr_reads.lock().unwrap().is_empty(),
                    phase == Phase::Capture
                );
                assert!(err.is_empty(), "{err:?}");
                assert!(ops.console.lock().unwrap().is_empty());
                assert_eq!(sys::check_released(), Ok(()));
            }
        },
    );
}

#[test]
fn check_reports_failures_and_records_results_only_after_cpu_sets_are_loaded() {
    isolated_time_test(
        "guest::time::commands::tests::check_reports_failures_and_records_results_only_after_cpu_sets_are_loaded",
        || {
            for unreadable_cpus in [false, true] {
                let _files = command_check_files();
                let mut ops = command_check_ops();
                if unreadable_cpus {
                    std::fs::remove_file("/sys/devices/system/cpu/online").unwrap();
                } else {
                    ops.files
                        .insert(sys::kernel::CURRENT_CLOCKSOURCE.to_owned(), Err(Errno::EIO));
                }
                let runtime = Runtime::new(&ops, true);
                let mut err = Vec::new();
                assert_eq!(
                    cmd_check(&runtime, &[b"--phase", b"restore"], &mut err),
                    Err(CommandError::Operation)
                );
                assert!(
                    err.is_empty(),
                    "conformance events are the command's diagnostic"
                );
                let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
                assert!(console.contains("code=G_CONFORMANCE_C6 "), "{console}");
                assert!(console.contains("phase=restore generation=7 "), "{console}");
                let state = system::state_load().unwrap();
                let recorded = state.check(Phase::Restore).unwrap();
                if unreadable_cpus {
                    assert_eq!(recorded.status, None);
                    assert_eq!(console.lines().count(), 1, "{console}");
                    assert!(console.contains("cannot read the CPU sets"), "{console}");
                    assert!(ops.msr_reads.lock().unwrap().is_empty());
                } else {
                    assert_eq!(recorded.status, Some(CheckStatus::Fail));
                    // The clocksource violation also makes the later daemon-health check fail.
                    assert_eq!(
                        (recorded.cpus, recorded.generation, recorded.failures),
                        (1, 7, Some(2))
                    );
                    assert_eq!(console.lines().count(), 2, "{console}");
                    assert!(console.contains("clocksource sysfs:"), "{console}");
                    assert!(console.contains("code=G_CONFORMANCE_C10 "), "{console}");
                    assert!(!ops.msr_reads.lock().unwrap().is_empty());
                }
                assert_eq!(state.violations, if unreadable_cpus { 1 } else { 2 });
                assert_eq!(ops.power.load(std::sync::atomic::Ordering::Relaxed), 0);
                assert_eq!(sys::check_released(), Ok(()));
            }
        },
    );
}

#[test]
fn check_rejects_invalid_arguments_before_touching_state_or_privileged_operations() {
    isolated_time_test(
        "guest::time::commands::tests::check_rejects_invalid_arguments_before_touching_state_or_privileged_operations",
        || {
            system::state_store(&completed_status()).unwrap();
            let before = system::state_load().unwrap().to_string();
            let invalid: &[&[&[u8]]] = &[
                &[][..],
                &[b"--phase".as_slice()][..],
                &[b"--phase".as_slice(), b"boot"][..],
                &[b"--new-cpus".as_slice(), b"none"][..],
                &[b"--phase".as_slice(), b"restore", b"--new-cpus"][..],
                &[b"--phase".as_slice(), b"restore", b"--new-cpus", b"bad"][..],
                &[b"--phase".as_slice(), b"capture", b"--unknown", b"x"][..],
            ];
            for &arguments in invalid {
                let ops = FakeOps::new([]);
                let runtime = Runtime::new(&ops, true);
                let mut err = Vec::new();
                assert_eq!(
                    cmd_check(&runtime, arguments, &mut err),
                    Err(CommandError::Usage),
                    "{arguments:?}"
                );
                assert_eq!(
                    err,
                    b"usage: nvx-time check --phase capture|restore [--new-cpus LIST]\n"
                );
                assert_eq!(runtime.generation(), 0);
                assert_eq!(system::state_load().unwrap().to_string(), before);
                assert!(ops.permissions.lock().unwrap().is_empty());
                assert!(ops.msr_reads.lock().unwrap().is_empty());
                assert!(ops.adjustments.lock().unwrap().is_empty());
                assert!(ops.console.lock().unwrap().is_empty());
            }
        },
    );
}

#[test]
fn status_prints_completed_checks_and_synchronization_in_both_reporting_modes() {
    isolated_time_test(
        "guest::time::commands::tests::status_prints_completed_checks_and_synchronization_in_both_reporting_modes",
        || {
            system::state_store(&completed_status()).unwrap();
            for report_only in [false, true] {
                let ops = FakeOps::new([]);
                let mut out = Vec::new();
                assert_eq!(
                    cmd_status(&Runtime::new(&ops, report_only), &mut out),
                    Ok(())
                );
                let prefix = if report_only {
                    "NVX-TIME-REPORT"
                } else {
                    "NVX-TIME-ABI"
                };
                let failures = if report_only { " failures=0" } else { "" };
                assert_eq!(
                    String::from_utf8(out).unwrap(),
                    format!(
                        "{prefix}: v=1 phase=boot status=ok cpus=2 tsc_hz=2000000000 \
                         lapic_hz=100000000 generation=0 elapsed_us=100 cpu_us=40{failures}\n\
                         {prefix}: v=1 phase=runtime status=synchronized generation=7 \
                         discontinuities=0 offset_ns=0 uncertainty_ns=0 rejected_samples=0 \
                         last_sample_error=none\n"
                    )
                );
                assert!(ops.adjustments.lock().unwrap().is_empty());
                assert!(ops.permissions.lock().unwrap().is_empty());
            }
        },
    );
}

#[test]
fn status_prints_failed_checks_but_returns_failure_even_in_report_only_mode() {
    isolated_time_test(
        "guest::time::commands::tests::status_prints_failed_checks_but_returns_failure_even_in_report_only_mode",
        || {
            let mut state = completed_status();
            let restore = state.check_mut(Phase::Restore).unwrap();
            restore.status = Some(CheckStatus::Fail);
            restore.generation = 7;
            restore.cpus = 2;
            restore.failures = Some(3);
            system::state_store(&state).unwrap();
            for report_only in [false, true] {
                let ops = FakeOps::new([]);
                let mut out = Vec::new();
                assert_eq!(
                    cmd_status(&Runtime::new(&ops, report_only), &mut out),
                    Err(CommandError::Operation)
                );
                let out = String::from_utf8(out).unwrap();
                let prefix = if report_only {
                    "NVX-TIME-REPORT"
                } else {
                    "NVX-TIME-ABI"
                };
                let failures = if report_only { " failures=3" } else { "" };
                assert_eq!(out.lines().count(), 3, "{out}");
                assert!(out.lines().all(|line| line.starts_with(prefix)), "{out}");
                assert!(out.contains("phase=boot status=ok "), "{out}");
                assert!(
                    out.contains(&format!(
                        "phase=restore status=fail cpus=2 tsc_hz=2000000000 lapic_hz=100000000 \
                     generation=7 elapsed_us=0 cpu_us=0{failures}\n"
                    )),
                    "{out}"
                );
                assert!(out.contains("phase=runtime status=synchronized "), "{out}");
                assert_eq!(system::state_load().unwrap().violations, 0);
                assert!(ops.console.lock().unwrap().is_empty());
            }
        },
    );
}

#[test]
fn capture_requests_are_plain_decimal_zero_or_one() {
    for (text, expected) in [
        (b"0".as_slice(), Some(0)),
        (b"1", Some(1)),
        (b"01", Some(1)),
        (b"2", None),
        (b"", None),
        (b"+1", None),
        (b"-0", None),
        (b" 1", None),
        (b"1x", None),
        (b"999999999999999999999999999999999999", None),
    ] {
        assert_eq!(parse_capture_request(text), expected, "{text:?}");
    }
}

#[test]
fn capture_keeps_the_file_mode_and_its_entropy_file() {
    let id = b"000102030405060708090a0b0c0d0e0f";
    let previous = GenerationId::from_bytes(std::array::from_fn(|index| index as u8));
    let path = b"/run/nvx/restore-entropy";
    let file =
        |scratch| CaptureRequest::new(scratch, previous, PathBuf::from("/run/nvx/restore-entropy"));
    assert_eq!(
        capture_request(&[b"0", id, path]),
        Some(file(ScratchPolicy::Fresh))
    );
    assert_eq!(
        capture_request(&[b"1", id, path, b"--finish"]),
        Some(file(ScratchPolicy::Paired).finish())
    );
    for arguments in [
        &[b"0".as_slice(), id, path, b"--fin"][..],
        &[b"2", id, path],
        &[b"0", &id[1..], path],
        &[b"0", id, b"restore\0entropy"],
        &[b"0", id],
    ] {
        assert_eq!(capture_request(arguments), None, "{arguments:?}");
    }
}
