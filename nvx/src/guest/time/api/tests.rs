use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::Ordering;

use super::*;
use crate::guest::sys::{ClockAdjustment, ClockDiscipline, FrequencyHold};
use crate::guest::time::NSEC_PER_MSEC;
use crate::guest::time::decoders::{HostClock, PACKET_DNS_SIZE};
use crate::guest::time::state::HostClockStatus;
use crate::guest::time::system::PORTB_TIME_WINDOW;
use crate::guest::time::system::tests::{FakeOps, isolated_time_test, sample_input, sample_tsc};
use crate::protocol::status;

impl Restore {
    /// Returns an unfinished restore to the new VM generation ID `generation_id`, with nothing to
    /// activate, as a test's fake capture returns one.
    pub(crate) fn to(generation_id: GenerationId) -> Self {
        Self {
            flags: 0,
            online_vp_count: 0,
            generation_id,
            memory_ranges: Vec::new(),
            network: None,
            activation: None,
            finished: false,
            seed: None,
        }
    }

    /// Returns the restore with `seed`, as a capture in the in-memory mode returns it.
    pub(crate) fn holding(mut self, seed: Seed) -> Self {
        self.seed = Some(seed);
        self
    }

    /// Returns a restore that carries network settings, including an otherwise empty policy.
    pub(crate) fn with_network(mut self, dns: Option<IpAddr>, announce: bool) -> Self {
        self.network = Some(RestoreNetwork::new(dns, announce));
        self
    }

    /// Returns the restore with the host's input gated until the guest acknowledges it.
    pub(crate) fn gated(mut self) -> Self {
        self.flags |= decoders::PACKET_ACK_REQUIRED;
        self
    }

    /// Returns the restore whose packet ends with the activation record `record`.
    pub(crate) fn with_activation_record(mut self, record: &[u8]) -> Self {
        self.flags |= decoders::PACKET_ACTIVATION;
        self.activation = Some(record.to_vec());
        self
    }

    /// Returns the restore that asks for `count` online processors.
    pub(crate) fn with_processor_target(mut self, count: u8) -> Self {
        self.online_vp_count = count;
        self
    }

    /// Returns the restore with a memory target, whose expansion ranges are `ranges`, each a
    /// start and a length.
    pub(crate) fn with_memory_target(mut self, ranges: &[(u64, u64)]) -> Self {
        self.flags |= decoders::PACKET_MEMORY_TARGET;
        self.with_memory_ranges(ranges)
    }

    /// Returns the restore that lists `ranges`, each a start and a length, whatever its flags
    /// select.
    pub(crate) fn with_memory_ranges(mut self, ranges: &[(u64, u64)]) -> Self {
        self.memory_ranges = ranges
            .iter()
            .map(|&(start, length)| MemoryRange { start, length })
            .collect();
        self
    }

    /// Returns the restore as one that its capture finished.
    pub(crate) fn finished_by_capture(mut self) -> Self {
        self.finished = true;
        self
    }
}

impl Violation {
    /// Returns the violation with which a strict call fails once the time ABI's part of a
    /// restore's repair failed, with `detail`, as the tests of the ABI's callers need one.
    pub(crate) fn of_repair(detail: &str) -> Self {
        Self::new(
            PowerOffStatus::Repair,
            ViolationCode::RepairClock,
            detail.as_bytes(),
        )
    }

    /// Returns the violation with which a strict finish fails without a running time daemon, a
    /// failure of check C10, as the tests of the ABI's callers need one.
    pub(crate) fn of_missing_daemon() -> Self {
        Self::new(
            PowerOffStatus::Conformance,
            ViolationCode::Conformance(CheckId::C10),
            b"the time daemon is not running",
        )
    }
}

/// Returns whether `error` holds the error number `errno`.
fn has_errno(error: &io::Error, errno: Errno) -> bool {
    error.raw_os_error() == Some(errno as i32)
}

#[test]
fn errors_print_the_diagnostics_of_nvx_time() {
    let cases = [
        (
            TimeError::from(PortError::Grant(Errno::EPERM)),
            format!("ioperm: {}", Errno::EPERM.desc()),
        ),
        (
            TimeError::from(PortError::Busy),
            format!("ioperm: {}", Errno::EBUSY.desc()),
        ),
        (
            TimeError::from(PortError::Revoke(Errno::ENOMEM)),
            format!("ioperm revoke: {}", Errno::ENOMEM.desc()),
        ),
        (
            TimeError::PortLock(Errno::EINTR.into()),
            String::from_utf8(system::portb_lock_failure(Errno::EINTR)).unwrap(),
        ),
        (
            TimeError::StateUnavailable,
            "the time state is unavailable".to_owned(),
        ),
        (
            TimeError::EntropyFile {
                path: PathBuf::from("/run/nvx/restore-entropy"),
                source: Errno::EACCES.into(),
            },
            format!("open /run/nvx/restore-entropy: {}", Errno::EACCES.desc()),
        ),
        (
            TimeError::GenerationIdUnavailable,
            "the VM generation ID is unavailable".to_owned(),
        ),
        (
            TimeError::Spawn(Errno::EAGAIN.into()),
            format!("fork: {}", Errno::EAGAIN.desc()),
        ),
        (
            TimeError::Violation(Violation::new(
                PowerOffStatus::Repair,
                ViolationCode::RepairPacket,
                b"restore packet version is 3",
            )),
            "G_REPAIR_PACKET: restore packet version is 3".to_owned(),
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text, "{error:?}");
    }
    let violation = Violation::new(
        PowerOffStatus::Conformance,
        ViolationCode::Conformance(CheckId::C10),
        b"detail",
    );
    assert_eq!(
        (violation.status(), violation.code(), violation.detail()),
        (193, "G_CONFORMANCE_C10", "detail")
    );
}

#[test]
fn an_expired_preparation_deadline_does_not_wait_for_boot_checks() {
    let (error, suppressed) = TimeAbi::report_only()
        .pre_capture_until(Instant::now())
        .unwrap_err();
    assert!(matches!(
        error,
        PreCaptureError::BootChecks(TimeError::Deadline)
    ));
    assert!(!suppressed);
    assert_eq!(sys::check_released(), Ok(()));
}

#[test]
fn strict_mode_keeps_report_only_mode_and_spares_the_daemon_and_the_preparation() {
    let enforcing = TimeAbi {
        report_only: false,
        strict: false,
    };
    assert!(!enforcing.is_strict() && !enforcing.runtime().is_strict());
    let strict = enforcing.strict();
    assert!(strict.is_strict() && !strict.is_report_only());
    assert!(strict.runtime().is_strict());
    // The daemon and the preparation of a capture enforce the ABI.
    let spared = strict.enforcing_runtime();
    assert!(!spared.is_strict() && !spared.report_only());
    // Report-only mode stays report-only.
    let report_only = TimeAbi::report_only().strict();
    assert!(report_only.is_report_only() && !report_only.is_strict());
    assert!(report_only.runtime().report_only() && !report_only.runtime().is_strict());
    assert_eq!(TimeAbi::report_only(), report_only);
}

#[test]
fn a_strict_call_fails_with_the_violation_that_stops_an_enforcing_one() {
    for (report_only, strict, power) in [
        (false, false, status::TIME_REPAIR),
        (false, true, 0),
        (true, false, 0),
        (true, true, 0),
    ] {
        let ops = FakeOps::new([]);
        let runtime = Runtime::new(&ops, report_only);
        let runtime = if strict { runtime.strict() } else { runtime };
        for read in [
            PacketRead::InvalidHeader(PacketError::Version(3)),
            PacketRead::Generation(3),
        ] {
            let target = RepairTarget {
                previous_id: GenerationId::from_bytes([1; GenerationId::LENGTH]),
                entropy: EntropySink::Seed,
                finish: false,
                daemon_pid: None,
            };
            let error = settled(&runtime, repair_restore(&runtime, read, target, 0));
            let Err(TimeError::Violation(violation)) = error else {
                panic!("{error:?}");
            };
            assert_eq!(violation.status(), status::TIME_REPAIR, "{violation}");
            assert!(violation.code().starts_with("G_REPAIR_"), "{violation}");
            // The call keeps no violation for the next one.
            assert_eq!(runtime.take_violation(), None);
        }
        assert_eq!(ops.power.load(Ordering::Relaxed), usize::from(power));
        // Each violation has its event, in its mode's form.
        let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
        let prefix = if report_only {
            "NVX-TIME-REPORT-VIOLATION: "
        } else {
            "NVX-TIME-ABI-VIOLATION: "
        };
        assert_eq!(console.matches(prefix).count(), 2, "{console}");
    }
}

#[test]
fn a_call_holds_the_port_permission_for_its_transaction_alone() {
    // Port B offers no VM generation ID.
    let ops = FakeOps::new([0]);
    let runtime = Runtime::new(&ops, true);
    let error = released(read_generation_id(&runtime)).unwrap_err();
    assert!(
        matches!(error, TimeError::GenerationIdUnavailable),
        "{error:?}"
    );
    assert_eq!(ops.transactions(), 1);
    assert_eq!(sys::check_released(), Ok(()));
}

#[test]
fn a_refused_grant_fails_a_call_before_its_port_input_and_output() {
    let mut ops = FakeOps::new([u32::from(PORTB_GENERATION_ID_AVAILABLE)]);
    ops.grant_error = Some(Errno::EPERM);
    let runtime = Runtime::new(&ops, true);
    let error = released(read_generation_id(&runtime)).unwrap_err();
    assert!(
        matches!(&error, TimeError::PortAccess(source) if has_errno(source, Errno::EPERM)),
        "{error:?}"
    );
    assert_eq!(ops.input.lock().unwrap().len(), 1);
    assert!(ops.output.lock().unwrap().is_empty());
    assert_eq!(sys::check_released(), Ok(()));
}

#[test]
fn a_failed_revocation_fails_the_call_and_every_later_one_until_a_revocation_succeeds() {
    let mut ops = FakeOps::new([0, 0]);
    ops.revoke_error = Some(Errno::ENOMEM);
    let error = released(read_generation_id(&Runtime::new(&ops, true))).unwrap_err();
    assert!(
        matches!(&error, TimeError::PortRelease(source) if has_errno(source, Errno::ENOMEM)),
        "{error:?}"
    );
    assert!(matches!(released(Ok(())), Err(TimeError::PortRelease(_))));

    ops.revoke_error = None;
    let error = released(read_generation_id(&Runtime::new(&ops, true))).unwrap_err();
    assert!(
        matches!(error, TimeError::GenerationIdUnavailable),
        "{error:?}"
    );
    assert_eq!(sys::check_released(), Ok(()));
}

#[test]
fn a_preparation_that_may_leave_port_permission_fails_with_its_suppression() {
    let revoke = Err(PortError::Revoke(Errno::ENOMEM));
    // A preparation that suppressed the detectors holds their suppression.
    let error = released_preparation(Ok(()), revoke, None).unwrap_err();
    assert!(
        matches!(
            &error,
            PreCaptureError::PortRelease {
                error: TimeError::PortRelease(source),
                suppressed: true,
            } if has_errno(source, Errno::ENOMEM)
        ),
        "{error:?}"
    );
    assert!(error.holds_suppression());
    // One that kept the record of the settings that it could not restore holds it too.
    let kept = Err(PreCaptureError::Unrestored(Errno::EIO));
    let error = released_preparation(kept, revoke, None).unwrap_err();
    assert!(error.holds_suppression(), "{error:?}");
    // One that left the settings as they were holds nothing.
    for failed in [
        PreCaptureError::Pending,
        PreCaptureError::Suppression(Errno::EIO),
    ] {
        let error = released_preparation(Err(failed), revoke, None).unwrap_err();
        assert!(
            matches!(
                error,
                PreCaptureError::PortRelease {
                    suppressed: false,
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(!error.holds_suppression());
    }
    // Without port permission, the preparation's result stands.
    released_preparation(Ok(()), Ok(()), None).unwrap();
    let error = released_preparation(Err(PreCaptureError::Pending), Ok(()), None).unwrap_err();
    assert!(matches!(error, PreCaptureError::Pending), "{error:?}");
    assert!(!error.holds_suppression());
    let kept = Err(PreCaptureError::Unrestored(Errno::EIO));
    assert!(
        released_preparation(kept, Ok(()), None)
            .unwrap_err()
            .holds_suppression()
    );
}

#[test]
fn strict_preparation_keeps_its_first_diagnostic_revocation_after_a_successful_release() {
    let ops = FakeOps::new([]);
    ops.revoke_errors.lock().unwrap().extend([
        Some(Errno::ENOMEM),
        None,
        Some(Errno::EIO),
        None,
        None,
        None,
    ]);
    let mut runtime = Runtime::new(&ops, false).strict();
    runtime.deadline = Some(Instant::now() + std::time::Duration::from_secs(1));
    for (check, detail) in [
        (CheckId::C12, b"first".as_slice()),
        (CheckId::C11, b"second".as_slice()),
        (CheckId::C10, b"third".as_slice()),
    ] {
        runtime.conformance_failure(
            ViolationCode::Conformance(check),
            super::super::Phase::Capture,
            detail,
        );
    }
    assert_eq!(ops.transactions(), 3);
    assert_eq!(sys::check_released(), Ok(()));
    let violation = runtime.peek_violation().unwrap();
    assert_eq!(
        (violation.status(), violation.code(), violation.detail()),
        (193, "G_CONFORMANCE_C12", "first")
    );
    let (error, suppressed) = finished_preparation(&runtime, Ok(())).unwrap_err();
    assert!(suppressed);
    assert!(
        matches!(
            &error,
            PreCaptureError::PortRelease {
                error: TimeError::PortRelease(source),
                suppressed: true,
            } if has_errno(source, Errno::ENOMEM)
        ),
        "{error:?}"
    );
    assert_eq!(ops.power.load(Ordering::Relaxed), 0);
}

#[test]
fn strict_preparation_keeps_a_partial_grants_failed_rollback_after_a_successful_release() {
    let ops = FakeOps::new([]);
    ops.grant_errors
        .lock()
        .unwrap()
        .extend([None, Some(Errno::EPERM)]);
    ops.revoke_errors
        .lock()
        .unwrap()
        .extend([Some(Errno::ENOMEM), None]);
    let mut runtime = Runtime::new(&ops, false).strict();
    runtime.deadline = Some(Instant::now() + std::time::Duration::from_secs(1));
    runtime.conformance_failure(
        ViolationCode::Conformance(CheckId::C12),
        super::super::Phase::Capture,
        b"partial grant",
    );
    assert_eq!(sys::check_released(), Err(PortError::Revoke(Errno::ENOMEM)));
    runtime.conformance_failure(
        ViolationCode::Conformance(CheckId::C11),
        super::super::Phase::Capture,
        b"later release",
    );
    assert_eq!(sys::check_released(), Ok(()));
    let (error, suppressed) = finished_preparation(&runtime, Ok(())).unwrap_err();
    assert!(suppressed);
    assert!(
        matches!(
            &error,
            PreCaptureError::PortRelease {
                error: TimeError::PortRelease(source),
                suppressed: true,
            } if has_errno(source, Errno::ENOMEM)
        ),
        "{error:?}"
    );
    assert_eq!(ops.power.load(Ordering::Relaxed), 0);
}

#[test]
fn strict_preparation_keeps_a_samples_failed_revocation_after_successful_diagnostics() {
    let ops = FakeOps::new([u32::from(PORTB_TIME_WINDOW)]);
    ops.revoke_errors
        .lock()
        .unwrap()
        .extend([Some(Errno::ENOMEM), None]);
    let mut runtime = Runtime::new(&ops, false).strict();
    runtime.deadline = Some(Instant::now() + std::time::Duration::from_secs(1));
    assert_eq!(
        system::best_sample(&runtime, 0, NSEC_PER_MSEC, 0).unwrap_err(),
        system::SampleError::Ports(PortError::Revoke(Errno::ENOMEM))
    );
    runtime.conformance_failure(
        ViolationCode::Conformance(CheckId::C12),
        super::super::Phase::Capture,
        b"sample release",
    );
    assert_eq!(sys::check_released(), Ok(()));
    let (error, suppressed) = finished_preparation(&runtime, Ok(())).unwrap_err();
    assert!(suppressed);
    assert!(
        matches!(
            &error,
            PreCaptureError::PortRelease {
                error: TimeError::PortRelease(source),
                suppressed: true,
            } if has_errno(source, Errno::ENOMEM)
        ),
        "{error:?}"
    );
    assert_eq!(ops.power.load(Ordering::Relaxed), 0);
}

#[test]
fn a_bounded_capture_keeps_a_dropped_revocation_before_repair_diagnostics() {
    for bounded in [true, false] {
        let ops = FakeOps::new([]);
        ops.revoke_errors
            .lock()
            .unwrap()
            .extend([Some(Errno::ENOMEM), None]);
        let runtime = Runtime::new(&ops, false).strict();
        let ports = runtime.open_ports().unwrap();
        drop(ports);
        assert_eq!(sys::check_released(), Err(PortError::Revoke(Errno::ENOMEM)));
        let failure = repair_failed(&runtime, ViolationCode::RepairPacket, "invalid packet");
        assert_eq!(sys::check_released(), Ok(()));
        let (error, unbounded) = finished_capture(&runtime, Err(failure), bounded).unwrap_err();
        assert!(unbounded);
        if bounded {
            assert!(
                matches!(&error, TimeError::PortRelease(source) if has_errno(source, Errno::ENOMEM)),
                "{error:?}"
            );
        } else {
            assert!(
                matches!(&error, TimeError::Violation(violation)
                    if violation.status() == status::TIME_REPAIR && violation.code() == "G_REPAIR_PACKET"),
                "{error:?}"
            );
        }
        assert_eq!(ops.power.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn strict_preparation_keeps_the_boot_failure_stage_and_suppression_ownership() {
    let violation = Violation::of_missing_daemon();
    let boot = Err(PreCaptureError::BootChecks(TimeError::Violation(
        violation.clone(),
    )));
    let failure = released_preparation(boot, Ok(()), Some(violation)).unwrap_err();
    assert!(
        matches!(failure, PreCaptureError::BootChecks(TimeError::Violation(ref violation))
        if violation.status() == status::TIME_CONFORMANCE)
    );

    let failure = released_preparation(
        Ok(()),
        Err(PortError::Revoke(Errno::ENOMEM)),
        Some(Violation::of_missing_daemon()),
    )
    .unwrap_err();
    assert!(matches!(
        failure,
        PreCaptureError::PortRelease {
            suppressed: true,
            ..
        }
    ));
}

/// Returns the outcome of a cold boot that accepted no sample.
fn cold_boot() -> ColdBoot {
    ColdBoot {
        start_ns: 0,
        cpu_ns: 0,
        accepted_ns: None,
        failures: 1,
    }
}

#[test]
fn the_daemon_starts_only_in_a_process_without_other_threads() {
    assert!(!cold_boot().synchronized());
    // The test harness runs each test on a thread of its own.
    let error = TimeAbi::report_only()
        .start_daemon(cold_boot())
        .unwrap_err();
    assert!(
        matches!(&error, TimeError::Spawn(source) if has_errno(source, Errno::EBUSY)),
        "{error:?}"
    );
    assert_eq!(error.to_string(), format!("fork: {}", Errno::EBUSY.desc()));
}

#[test]
fn the_daemon_does_not_start_while_the_thread_may_hold_port_permission() {
    let mut ops = FakeOps::new([0]);
    ops.revoke_error = Some(Errno::ENOMEM);
    let _ = read_generation_id(&Runtime::new(&ops, true));
    let error = TimeAbi::report_only()
        .start_daemon(cold_boot())
        .unwrap_err();
    assert!(
        matches!(&error, TimeError::PortRelease(source) if has_errno(source, Errno::ENOMEM)),
        "{error:?}"
    );
}

#[test]
fn a_capture_refuses_an_entropy_path_with_a_nul_byte_before_its_transaction() {
    let ops = FakeOps::new([]);
    let mut runtime = Runtime::new(&ops, true);
    let request = CaptureRequest::new(
        ScratchPolicy::Fresh,
        GenerationId::from_bytes([1; GenerationId::LENGTH]),
        PathBuf::from(OsStr::from_bytes(b"restore\0entropy")),
    );
    let error = capture(&mut runtime, request).unwrap_err();
    assert!(
        matches!(&error, TimeError::EntropyFile { source, .. } if source.kind() == io::ErrorKind::InvalidInput),
        "{error:?}"
    );
    assert_eq!(ops.transactions(), 0);
}

#[test]
fn requests_and_restores_carry_the_abi_values() {
    assert_eq!(ScratchPolicy::Fresh.request(), 0);
    assert_eq!(ScratchPolicy::Paired.request(), 1);
    let range = MemoryRange {
        start: 1 << 32,
        length: 128 << 20,
    };
    let restore = Restore {
        flags: decoders::PACKET_ACK_REQUIRED | decoders::PACKET_MEMORY_TARGET,
        online_vp_count: 4,
        generation_id: GenerationId::from_bytes([7; GenerationId::LENGTH]),
        memory_ranges: vec![range],
        network: None,
        activation: None,
        finished: false,
        seed: None,
    };
    assert!(restore.acknowledgement_required() && restore.memory_target());
    assert!(!restore.finished());
    assert_eq!(restore.processor_target(), Some(4));
    assert_eq!(restore.memory_ranges(), [range]);
    assert_eq!(restore.network(), None);
    assert_eq!((range.start(), range.length()), (1 << 32, 128 << 20));
    assert_eq!(
        restore.generation_id(),
        GenerationId::from_bytes([7; GenerationId::LENGTH])
    );
    let dns_server = IpAddr::from([10, 0, 0, 1]);
    let networked = Restore {
        network: Some(RestoreNetwork::new(Some(dns_server), true)),
        ..restore
    };
    let network = networked.network().unwrap();
    assert_eq!(network.dns_server(), Some(dns_server));
    assert!(network.announces_listeners());
    let plain = Restore {
        flags: 0,
        online_vp_count: 0,
        memory_ranges: Vec::new(),
        network: None,
        activation: None,
        finished: true,
        ..networked
    };
    assert!(!plain.acknowledgement_required() && !plain.memory_target());
    assert!(plain.finished());
    assert_eq!(plain.processor_target(), None);
}

#[test]
fn cpu_sets_hold_the_cpus_that_the_abi_covers() {
    let set = [1, 2, 3, 6]
        .into_iter()
        .try_fold(CpuSet::new(), CpuSet::with)
        .unwrap();
    assert_eq!(set.to_string(), "1-3,6");
    assert_eq!(set.0.iter().collect::<Vec<_>>(), [1, 2, 3, 6]);
    assert_eq!(
        (set.0.len(), set.0.contains(6), set.0.contains(4)),
        (4, true, false)
    );
    assert_eq!(
        CpuSet::new().with(63).map(|set| set.to_string()),
        Some("63".to_owned())
    );
    assert_eq!(CpuSet::new().with(64), None);
    assert!(CpuSet::new().0.is_empty());
    assert_eq!(CpuSet::new().to_string(), "none");
    assert_eq!(CpuSet::from(CpuMask::parse(b"1-3,6").unwrap()), set);

    let finish = RestoreFinish::new().acknowledge().new_cpus(set);
    assert!(finish.acknowledge);
    assert_eq!(finish.new_cpus, set);
    assert_eq!(RestoreFinish::new(), RestoreFinish::default());
    assert!(TimeAbi::report_only().is_report_only());
}

#[test]
fn capture_requests_select_how_a_restore_hands_over_its_entropy() {
    let id = GenerationId::from_bytes([1; GenerationId::LENGTH]);
    let path = PathBuf::from("/run/nvx/restore-entropy");
    let file = CaptureRequest::new(ScratchPolicy::Paired, id, path.clone());
    assert_eq!(file.entropy, EntropyMode::File(path));
    let in_memory = CaptureRequest::in_memory(ScratchPolicy::Paired, id);
    assert_eq!(
        (in_memory.scratch, in_memory.generation_id, in_memory.finish),
        (ScratchPolicy::Paired, id, false)
    );
    assert_eq!(in_memory.entropy, EntropyMode::InMemory);
    let finishing = in_memory.clone().finish();
    assert_eq!(
        (finishing.entropy, finishing.finish),
        (EntropyMode::InMemory, true)
    );
    assert_ne!(file, in_memory);
}

#[test]
fn a_restore_hands_over_its_seed_once_and_formats_none_of_it() {
    let seed = Seed::from_bytes([7; Seed::LENGTH]);
    let mut restore = Restore {
        flags: 0,
        online_vp_count: 0,
        generation_id: seed.generation_id(),
        memory_ranges: Vec::new(),
        network: None,
        activation: None,
        finished: false,
        seed: Some(seed),
    };
    let text = format!("{restore:?}");
    assert!(text.ends_with(", seed: Some(Seed { .. }) }"), "{text}");
    let seed = restore.take_seed().unwrap();
    assert_eq!(seed.generation_id(), restore.generation_id());
    assert_eq!(*seed.bytes(), [7; Seed::LENGTH]);
    assert!(restore.take_seed().is_none());
    assert!(format!("{restore:?}").ends_with(", seed: None }"));
}

#[test]
fn the_file_mode_writes_the_entropy_and_the_in_memory_mode_returns_it() {
    let entropy: [u8; Seed::LENGTH] = std::array::from_fn(|index| index as u8 ^ 0x5a);
    let directory = tempfile::tempdir().unwrap();
    let file_path = directory.path().join("restore-entropy");
    let path = sys::path_c_string(&file_path).unwrap();
    let open = || sys::open(&path, ENTROPY_FLAGS, PRIVATE_FILE_MODE).unwrap();
    let sink = EntropySink::File {
        path: path.clone(),
        file: open(),
    };
    assert!(sink.deliver(Seed::from_bytes(entropy)).unwrap().is_none());
    assert_eq!(fs::read(&file_path).unwrap(), entropy);
    let mode = fs::metadata(&file_path).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o600);
    // The in-memory mode returns the seed, and writes nothing.
    let seed = EntropySink::Seed.deliver(Seed::from_bytes(entropy));
    assert_eq!(seed.unwrap().map(|seed| *seed.bytes()), Some(entropy));
    EntropySink::Seed.discard();
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    // A capture that continues removes the file mode's file.
    let file = open();
    EntropySink::File { path, file }.discard();
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
}

/// Returns the port input with which a restore answers a capture: port B's status, then a
/// packet of `generation`, which carries `entropy` and nothing to activate, in four-byte
/// reads, and then port B's status, with the time window, and a time sample of the
/// generation, within the bound.
fn restore_input(generation: u32, entropy: &[u8; Seed::LENGTH]) -> Vec<u32> {
    restore_input_with(generation, entropy, None)
}

/// Returns the port input of [`restore_input`], whose packet ends with the activation record
/// `record`, if any.
fn restore_input_with(
    generation: u32,
    entropy: &[u8; Seed::LENGTH],
    record: Option<&[u8]>,
) -> Vec<u32> {
    let mut packet = vec![0_u8; PACKET_HEADER_SIZE + Seed::LENGTH + PACKET_DNS_SIZE];
    packet[..4].copy_from_slice(b"OVR\x01");
    packet[8..12].copy_from_slice(&generation.to_le_bytes());
    packet[PACKET_HEADER_SIZE..][..Seed::LENGTH].copy_from_slice(entropy);
    if let Some(record) = record {
        packet[4] |= decoders::PACKET_ACTIVATION;
        packet.extend_from_slice(&u32::try_from(record.len()).unwrap().to_le_bytes());
        packet.extend_from_slice(record);
        // The device's last read of the packet returns bytes past it, which the guest ignores.
        packet.resize(packet.len().next_multiple_of(size_of::<u32>()), 0xee);
    }
    let words = packet
        .chunks(size_of::<u32>())
        .map(|word| u32::from_ne_bytes(word.try_into().unwrap()));
    let sample = sample_input(
        generation,
        FakeOps::REALTIME_NS as u64,
        sample_tsc(0),
        400,
        HostClock::default(),
    );
    std::iter::once(u32::from(PORTB_PACKET_AVAILABLE))
        .chain(words)
        .chain(std::iter::once(u32::from(PORTB_TIME_WINDOW)))
        .chain(sample)
        .collect()
}

#[test]
fn a_packet_read_takes_its_activation_record_before_the_time_sample() {
    let entropy: [u8; Seed::LENGTH] = std::array::from_fn(|index| index as u8 + 2);
    // Records whose last read is whole, and partial.
    for record in [&[0xa1, 0xa2, 0xa3, 0xa4][..], &[0xb1; 7][..]] {
        // Without port B's status, which the capture reads before the packet.
        let input = restore_input_with(1, &entropy, Some(record))[1..].to_vec();
        let ops = FakeOps::new(input);
        let runtime = Runtime::new(&ops, true);
        let ports = runtime.open_ports().unwrap();
        let read = read_packet(&runtime, &ports, 0);
        ports.release().unwrap();
        // The time sample after the record decodes only if the packet's reads took the record
        // whole, and nothing past it.
        let PacketRead::Packet(Ok((packet, Ok(_)))) = read else {
            panic!("the packet with a record of {} bytes failed", record.len());
        };
        assert_eq!(packet.activation.as_deref(), Some(record));
        assert!(ops.input.lock().unwrap().is_empty());
    }
}

/// A decoded restore packet and its accepted sample, using the existing capture input.
fn repair_input() -> (RestorePacket, SampleRead) {
    let entropy = [7; Seed::LENGTH];
    let ops = FakeOps::new(restore_input(1, &entropy)[1..].iter().copied());
    let runtime = Runtime::new(&ops, true);
    let ports = runtime.open_ports().unwrap();
    let read = read_packet(&runtime, &ports, 0);
    ports.release().unwrap();
    let PacketRead::Packet(Ok((packet, sample))) = read else {
        panic!("the restore fixture did not decode");
    };
    (packet, sample)
}

/// A repair that returns its seed and leaves completion to the caller.
fn repair_target() -> RepairTarget {
    RepairTarget {
        previous_id: GenerationId::from_bytes([1; GenerationId::LENGTH]),
        entropy: EntropySink::Seed,
        finish: false,
        daemon_pid: None,
    }
}

#[test]
fn repair_restore_records_the_clock_step_and_returns_the_restore() {
    isolated_time_test(
        "guest::time::api::tests::repair_restore_records_the_clock_step_and_returns_the_restore",
        || {
            let mut initial = TimeState::default();
            initial.discontinuities = 2;
            state_store(&initial).unwrap();
            let (mut packet, sample) = repair_input();
            let (result, mut sample) = sample.unwrap();
            sample.frequency = 6_553_600;
            sample.host.correction = 6_553_600;
            packet.header.flags = decoders::PACKET_MEMORY_TARGET | decoders::PACKET_ACTIVATION;
            packet.header.online_vp_count = 2;
            packet.header.range_count = 1;
            packet.header.downtime_ns = 5_000_000;
            packet.ranges = vec![(1 << 32, 128 << 20)];
            packet.activation = Some(vec![0xa1, 0xa2]);
            let ops = FakeOps::new([]);
            let runtime = Runtime::new(&ops, true);
            let start = clock_ns(sys::Clock::Monotonic) - 2_000_000_000;
            let elapsed_min = (clock_ns(sys::Clock::Monotonic) - start) / NSEC_PER_USEC;
            let realtime_min = clock_ns(sys::Clock::Realtime);
            let outcome = repair_restore(
                &runtime,
                PacketRead::Packet(Ok((packet, Ok((result, sample))))),
                repair_target(),
                start,
            )
            .unwrap();
            let realtime_max = clock_ns(sys::Clock::Realtime);
            let elapsed_max = (clock_ns(sys::Clock::Monotonic) - start) / NSEC_PER_USEC;
            let CaptureOutcome::Restored(mut restore) = outcome else {
                panic!("the repair returned no restore");
            };
            assert_eq!(restore.processor_target(), Some(2));
            assert!(restore.memory_target() && !restore.finished());
            assert_eq!(
                restore.memory_ranges(),
                [MemoryRange {
                    start: 1 << 32,
                    length: 128 << 20,
                }]
            );
            assert_eq!(restore.activation_record(), Some([0xa1, 0xa2].as_slice()));
            assert_eq!(
                restore.generation_id(),
                GenerationId::from_bytes([7; GenerationId::LENGTH])
            );
            assert_eq!(
                restore.take_seed().map(|seed| *seed.bytes()),
                Some([7; Seed::LENGTH])
            );
            assert_eq!(
                ops.adjustments.lock().unwrap().as_slice(),
                [
                    ClockAdjustment::Step {
                        seconds: 0,
                        nanoseconds: 50,
                    },
                    ClockAdjustment::Frequency(FrequencyHold {
                        scaled_ppm: 6_553_600,
                        maximum_error_us: 2,
                        estimated_error_us: 2,
                    }),
                ]
            );
            let state = state_load().unwrap();
            assert_eq!((runtime.generation(), state.generation), (1, 1));
            assert_eq!(state.discontinuities, 3);
            assert_eq!(state.last_discontinuity, Discontinuity::Restore);
            assert_eq!((state.last_step_ns, state.offset_ns), (50, 50));
            assert!((realtime_min..=realtime_max).contains(&state.last_step_realtime_ns));
            assert_eq!(state.last_downtime_ns, 5_000_000);
            assert_eq!(state.last_downtime_source, DowntimeSource::Monotonic);
            assert!(state.synchronized);
            assert_eq!(state.samples, 1);
            assert_eq!(state.frequency_ppb, 100_000);
            let check = state.check(Phase::Restore).unwrap();
            assert_eq!(check.status, Some(CheckStatus::Pending));
            assert_eq!(check.generation, 1);
            assert!((elapsed_min..=elapsed_max).contains(&check.elapsed_us));
            assert!(ops.console.lock().unwrap().is_empty());
        },
    );
}

#[test]
fn repair_restore_rejects_an_unchanged_vm_generation_id() {
    isolated_time_test(
        "guest::time::api::tests::repair_restore_rejects_an_unchanged_vm_generation_id",
        || {
            state_store(&TimeState::default()).unwrap();
            let (packet, sample) = repair_input();
            let target = RepairTarget {
                previous_id: packet.entropy.generation_id(),
                ..repair_target()
            };
            let ops = FakeOps::new([]);
            let runtime = Runtime::new(&ops, true);
            let error = repair_restore(
                &runtime,
                PacketRead::Packet(Ok((packet, sample))),
                target,
                clock_ns(sys::Clock::Monotonic),
            )
            .unwrap_err();
            let TimeError::Violation(violation) = error else {
                panic!("{error:?}");
            };
            assert_eq!(violation.code(), "G_REPAIR_GENERATION");
            assert_eq!(violation.detail(), "the VM generation ID did not change");
            assert_eq!(runtime.generation(), 0);
            assert!(ops.adjustments.lock().unwrap().is_empty());
            let state = state_load().unwrap();
            assert_eq!(
                (state.generation, state.discontinuities, state.samples),
                (0, 0, 0)
            );
        },
    );
}

#[test]
fn repair_restore_rejects_unusable_time_samples_before_adjusting_the_clock() {
    isolated_time_test(
        "guest::time::api::tests::repair_restore_rejects_unusable_time_samples_before_adjusting_the_clock",
        || {
            let (_, accepted) = repair_input();
            let (_, mut wide) = accepted.unwrap();
            wide.epsilon = 100_001;
            for (sample, code, detail) in [
                (
                    Ok((SampleResult::Wide, wide)),
                    "G_REPAIR_SAMPLE",
                    "time sample uncertainty 100001 ns exceeds 100000 ns",
                ),
                (
                    Err(SampleError::Generation {
                        sample: 2,
                        expected: 1,
                    }),
                    "G_REPAIR_GENERATION",
                    "time sample generation 2, expected 1",
                ),
                (
                    Err(SampleError::NoTimeWindow(0)),
                    "G_REPAIR_SAMPLE",
                    "portb status 0x00 has no time-sample window",
                ),
            ] {
                state_store(&TimeState::default()).unwrap();
                let (packet, _) = repair_input();
                let ops = FakeOps::new([]);
                let runtime = Runtime::new(&ops, true);
                let error = repair_restore(
                    &runtime,
                    PacketRead::Packet(Ok((packet, sample))),
                    repair_target(),
                    clock_ns(sys::Clock::Monotonic),
                )
                .unwrap_err();
                let TimeError::Violation(violation) = error else {
                    panic!("{error:?}");
                };
                assert_eq!(violation.code(), code);
                assert_eq!(violation.detail(), detail);
                let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
                assert!(
                    console.contains(code) && console.contains("phase=restore"),
                    "{console}"
                );
                assert!(ops.adjustments.lock().unwrap().is_empty());
                let state = state_load().unwrap();
                assert_eq!(
                    (state.generation, state.discontinuities, state.samples),
                    (0, 0, 0)
                );
            }
        },
    );
}

#[test]
fn repair_restore_reports_a_failed_clock_step_without_recording_a_restore() {
    isolated_time_test(
        "guest::time::api::tests::repair_restore_reports_a_failed_clock_step_without_recording_a_restore",
        || {
            state_store(&TimeState::default()).unwrap();
            let (packet, sample) = repair_input();
            let mut ops = FakeOps::new([]);
            ops.adjust_error = Some(Errno::EPERM);
            let runtime = Runtime::new(&ops, true);
            let error = repair_restore(
                &runtime,
                PacketRead::Packet(Ok((packet, sample))),
                repair_target(),
                clock_ns(sys::Clock::Monotonic),
            )
            .unwrap_err();
            let TimeError::Violation(violation) = error else {
                panic!("{error:?}");
            };
            assert_eq!(violation.code(), "G_REPAIR_CLOCK");
            assert_eq!(
                violation.detail(),
                format!("adjtimex: {}", Errno::EPERM.desc())
            );
            assert_eq!(
                ops.adjustments.lock().unwrap().as_slice(),
                [ClockAdjustment::Step {
                    seconds: 0,
                    nanoseconds: 50
                }]
            );
            let state = state_load().unwrap();
            assert_eq!(
                (state.generation, state.discontinuities, state.samples),
                (0, 0, 0)
            );
            assert!(!state.synchronized);
        },
    );
}

#[test]
fn restore_finish_records_the_restore_and_hands_it_to_the_daemon() {
    isolated_time_test(
        "guest::time::api::tests::restore_finish_records_the_restore_and_hands_it_to_the_daemon",
        || {
            for acknowledge in [false, true] {
                let mut state = TimeState::default();
                state.generation = 7;
                state.last_step_realtime_ns = clock_ns(sys::Clock::Realtime);
                state_store(&state).unwrap();
                let (reader, writer) = sys::create_pipe().unwrap();
                let child = match sys::tests::fork_isolated_test().unwrap() {
                    ForkResult::Child => {
                        // Only the receiver forks; the repair under test exits normally so
                        // its coverage is saved by the test harness.
                        drop(reader);
                        let outcome = std::panic::catch_unwind(|| {
                            let signals =
                                sys::SignalDescriptor::new(&[sys::Signal::SIGUSR1]).unwrap();
                            fs::write("/proc/self/comm", system::DAEMON_NAME.to_bytes()).unwrap();
                            writer.write_all(b"ready").unwrap();
                            drop(writer);
                            let events = sys::poll(
                                [sys::Pollable::Signals(&signals)],
                                Some(std::time::Duration::from_secs(5)),
                            )
                            .unwrap();
                            assert!(events[0].readable, "restore handoff was not received");
                            let event = signals.read().unwrap();
                            assert_eq!(event.signal, Some(sys::Signal::SIGUSR1));
                            assert!(event.queued);
                            assert_eq!(signals.read(), None);
                        });
                        sys::exit_immediately(u8::from(outcome.is_err()));
                    }
                    ForkResult::Parent(child) => child,
                };
                drop(writer);
                let mut ready = [0; 5];
                reader.read_exact(&mut ready).unwrap();
                assert_eq!(&ready, b"ready");
                fs::write("/run/nvx/time/daemon.pid", child.raw().to_string()).unwrap();
                let ops = FakeOps::new([]);
                let runtime = Runtime::new(&ops, false).strict();
                let request =
                    RestoreFinish::new().new_cpus(CpuSet::new().with(1).unwrap().with(3).unwrap());
                let result = restore_finish(
                    &runtime,
                    if acknowledge {
                        request.acknowledge()
                    } else {
                        request
                    },
                );
                let received = sys::wait(child);
                result.unwrap();
                assert_eq!(received, Some(sys::ChildStatus::Exited(0)));
                assert_eq!(
                    fs::read_to_string("/run/nvx/time-restore").unwrap(),
                    "generation=7\nnew_cpus=1,3\n"
                );
                assert_eq!(runtime.generation(), 7);
                let expected = if acknowledge {
                    vec![(Port::Snapshot, system::SNAPSHOT_ACKNOWLEDGE)]
                } else {
                    Vec::new()
                };
                assert_eq!(*ops.output.lock().unwrap(), expected);
                assert_eq!(ops.transactions(), usize::from(acknowledge));
                assert_eq!(sys::check_released(), Ok(()));
                assert!(ops.console.lock().unwrap().is_empty());
                assert_eq!(ops.power.load(Ordering::Relaxed), 0);
            }
        },
    );
}

#[test]
fn restore_finish_without_a_daemon_fails_before_acknowledging() {
    isolated_time_test(
        "guest::time::api::tests::restore_finish_without_a_daemon_fails_before_acknowledging",
        || {
            state_store(&TimeState::default()).unwrap();
            let ops = FakeOps::new([]);
            let runtime = Runtime::new(&ops, false).strict();
            let error = restore_finish(&runtime, RestoreFinish::new().acknowledge()).unwrap_err();
            let TimeError::Violation(violation) = error else {
                panic!("{error:?}");
            };
            assert_eq!(violation.code(), "G_CONFORMANCE_C10");
            assert_eq!(violation.detail(), "the time daemon is not running");
            assert!(
                ops.output
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|(port, _)| *port != Port::Snapshot)
            );
            assert_eq!(sys::check_released(), Ok(()));
            let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
            assert!(console.contains("G_CONFORMANCE_C10"), "{console}");
            assert_eq!(ops.power.load(Ordering::Relaxed), 0);
        },
    );
}

#[test]
fn restore_finish_requires_readable_state_and_a_writable_restore_record() {
    isolated_time_test(
        "guest::time::api::tests::restore_finish_requires_readable_state_and_a_writable_restore_record",
        || {
            for missing_state in [true, false] {
                if !missing_state {
                    state_store(&TimeState::default()).unwrap();
                    // A directory cannot be replaced by the atomic record write, even as root.
                    fs::create_dir("/run/nvx/time-restore").unwrap();
                }
                let ops = FakeOps::new([]);
                let runtime = Runtime::new(&ops, false).strict();
                let error =
                    restore_finish(&runtime, RestoreFinish::new().acknowledge()).unwrap_err();
                let TimeError::Violation(violation) = error else {
                    panic!("{error:?}");
                };
                assert_eq!(violation.code(), "G_REPAIR_CLOCK");
                if missing_state {
                    assert_eq!(violation.detail(), "the time state is unreadable");
                } else {
                    assert!(violation.detail().starts_with("record the restore: "));
                }
                assert!(
                    ops.output
                        .lock()
                        .unwrap()
                        .iter()
                        .all(|(port, _)| *port != Port::Snapshot)
                );
                assert_eq!(sys::check_released(), Ok(()));
                assert_eq!(ops.power.load(Ordering::Relaxed), 0);
            }
        },
    );
}

/// Private processor lists and stall-detector settings for capture preparation.
fn preparation_files() -> [sys::TmpfsMount<'static>; 4] {
    let kernel = sys::TmpfsMount::mount(c"nvx-test", c"/sys/kernel", c"mode=0755").unwrap();
    let devices = sys::TmpfsMount::mount(c"nvx-test", c"/sys/devices", c"mode=0755").unwrap();
    let settings = sys::TmpfsMount::mount(c"nvx-test", c"/proc/sys/kernel", c"mode=0755").unwrap();
    let modules = sys::TmpfsMount::mount(c"nvx-test", c"/sys/module", c"mode=0755").unwrap();
    fs::create_dir_all("/sys/devices/system/cpu").unwrap();
    fs::write("/sys/devices/system/cpu/possible", b"0\n").unwrap();
    fs::write("/sys/devices/system/cpu/online", b"0\n").unwrap();
    fs::create_dir_all("/sys/module/rcupdate/parameters").unwrap();
    for (path, value) in [
        (kernel::RCU_STALL_SUPPRESS, b"0\n".as_slice()),
        (kernel::RCU_STALL_COUNT, b"0\n".as_slice()),
        (kernel::SOFT_WATCHDOG, b"1\n".as_slice()),
        (kernel::HUNG_TASK_TIMEOUT, b"120\n".as_slice()),
    ] {
        fs::write(path.to_str().unwrap(), value).unwrap();
    }
    fs::write("/proc/self/comm", system::DAEMON_NAME.to_bytes()).unwrap();
    fs::write("/run/nvx/time/daemon.pid", std::process::id().to_string()).unwrap();
    let mut state = TimeState::default();
    state.generation = 7;
    state.tsc_hz = FakeOps::TSC_HZ;
    state.lapic_hz = 100_000_000;
    state.check_mut(Phase::Boot).unwrap().status = Some(CheckStatus::Ok);
    state_store(&state).unwrap();
    [kernel, devices, settings, modules]
}

/// Successful clocksource and timer checks for one online processor.
fn preparation_ops() -> FakeOps {
    let mut ops = FakeOps::new([]);
    for (path, text) in [
        (kernel::CURRENT_CLOCKSOURCE, b"tsc\n".as_slice()),
        (kernel::AVAILABLE_CLOCKSOURCES, b"tsc\n".as_slice()),
        (
            kernel::TIMER_LIST,
            b"Tick Device: mode: 1\nPer CPU device: 0\nClock Event Device: lapic\n\
              mode: 3\nevent_handler: hrtimer_interrupt\n"
                .as_slice(),
        ),
    ] {
        ops.files.insert(path.to_owned(), Ok(text.to_vec()));
    }
    ops
}

#[test]
fn pre_capture_saves_settings_records_checks_and_rejects_a_second_preparation() {
    isolated_time_test(
        "guest::time::api::tests::pre_capture_saves_settings_records_checks_and_rejects_a_second_preparation",
        || {
            let _files = preparation_files();
            let mut ops = preparation_ops();
            // Parsing blank timer-list lines makes the measured CPU time exceed a
            // millisecond, distinguishing microseconds from a nanosecond remainder.
            let timer_list = ops
                .files
                .get_mut(kernel::TIMER_LIST)
                .unwrap()
                .as_mut()
                .unwrap();
            timer_list.resize(timer_list.len() + 4 * 1024 * 1024, b'\n');
            let runtime = Runtime::new(&ops, false).strict();
            let elapsed_start = clock_ns(sys::Clock::Monotonic);
            let cpu_start = cpu_time_ns();
            pre_capture(&runtime).unwrap();
            let cpu_max_us = (cpu_time_ns() - cpu_start) / NSEC_PER_USEC;
            let elapsed_max_us = (clock_ns(sys::Clock::Monotonic) - elapsed_start) / NSEC_PER_USEC;
            assert_eq!(runtime.generation(), 7);
            assert_eq!(sys::read_number::<i64>(kernel::RCU_STALL_SUPPRESS), Ok(1));
            assert_eq!(sys::read_number::<i64>(kernel::SOFT_WATCHDOG), Ok(0));
            assert_eq!(sys::read_number::<i64>(kernel::HUNG_TASK_TIMEOUT), Ok(0));
            let saved = fs::read("/run/nvx/time-suppression").unwrap();
            for (path, value) in [
                (kernel::RCU_STALL_SUPPRESS, 0),
                (kernel::SOFT_WATCHDOG, 1),
                (kernel::HUNG_TASK_TIMEOUT, 120),
            ] {
                let line = format!("{}={value}\n", path.to_str().unwrap());
                assert!(
                    saved
                        .windows(line.len())
                        .any(|bytes| bytes == line.as_bytes())
                );
            }
            let state = state_load().unwrap();
            let check = state.check(Phase::Capture).unwrap();
            assert_eq!(check.status, Some(CheckStatus::Ok));
            assert_eq!((check.generation, check.cpus, check.failures), (7, 1, None));
            assert!(
                (1_000..=elapsed_max_us).contains(&check.elapsed_us),
                "elapsed_us: {} outside 1000..={elapsed_max_us}",
                check.elapsed_us
            );
            assert!(
                (1_000..=cpu_max_us).contains(&check.cpu_us),
                "cpu_us: {} outside 1000..={cpu_max_us}",
                check.cpu_us
            );
            assert!(matches!(
                pre_capture(&runtime),
                Err(PreCaptureError::Pending)
            ));
            assert_eq!(fs::read("/run/nvx/time-suppression").unwrap(), saved);
            system::suppression_restore(false).unwrap();
            assert_eq!(sys::read_number::<i64>(kernel::RCU_STALL_SUPPRESS), Ok(0));
            assert_eq!(sys::read_number::<i64>(kernel::SOFT_WATCHDOG), Ok(1));
            assert_eq!(sys::read_number::<i64>(kernel::HUNG_TASK_TIMEOUT), Ok(120));
            assert!(ops.console.lock().unwrap().is_empty());
        },
    );
}

#[test]
fn pre_capture_failed_checks_leave_the_detectors_enabled() {
    isolated_time_test(
        "guest::time::api::tests::pre_capture_failed_checks_leave_the_detectors_enabled",
        || {
            let _files = preparation_files();
            for missing_cpus in [false, true] {
                let mut ops = preparation_ops();
                if missing_cpus {
                    fs::remove_file("/sys/devices/system/cpu/online").unwrap();
                } else {
                    ops.files.insert(
                        kernel::CURRENT_CLOCKSOURCE.to_owned(),
                        Ok(b"hpet\n".to_vec()),
                    );
                }
                let runtime = Runtime::new(&ops, false).strict();
                let error = pre_capture(&runtime).unwrap_err();
                let PreCaptureError::CaptureChecks(TimeError::Violation(violation)) = error else {
                    panic!("{error:?}");
                };
                assert_eq!(violation.code(), "G_CONFORMANCE_C6");
                assert!(!Path::new("/run/nvx/time-suppression").exists());
                assert_eq!(sys::read_number::<i64>(kernel::RCU_STALL_SUPPRESS), Ok(0));
                assert_eq!(sys::read_number::<i64>(kernel::SOFT_WATCHDOG), Ok(1));
                assert_eq!(sys::read_number::<i64>(kernel::HUNG_TASK_TIMEOUT), Ok(120));
                assert_eq!(ops.power.load(Ordering::Relaxed), 0);
            }
        },
    );
}

#[test]
fn pre_capture_stops_waiting_for_pending_boot_checks_at_its_deadline() {
    isolated_time_test(
        "guest::time::api::tests::pre_capture_stops_waiting_for_pending_boot_checks_at_its_deadline",
        || {
            let _files = preparation_files();
            let mut state = state_load().unwrap();
            state.check_mut(Phase::Boot).unwrap().status = Some(CheckStatus::Pending);
            state_store(&state).unwrap();
            let ops = FakeOps::new([]);
            let mut runtime = Runtime::new(&ops, false).strict();
            runtime.deadline = Some(Instant::now() + std::time::Duration::from_millis(30));
            let error = pre_capture(&runtime).unwrap_err();
            assert!(matches!(
                error,
                PreCaptureError::BootChecks(TimeError::Deadline)
            ));
            assert!(Instant::now() >= runtime.deadline.unwrap());
            assert!(!Path::new("/run/nvx/time-suppression").exists());
            assert_eq!(sys::read_number::<i64>(kernel::RCU_STALL_SUPPRESS), Ok(0));
            assert!(ops.console.lock().unwrap().is_empty());
        },
    );
}

#[test]
fn pre_capture_reports_a_missing_required_detector_without_saving_suppression() {
    isolated_time_test(
        "guest::time::api::tests::pre_capture_reports_a_missing_required_detector_without_saving_suppression",
        || {
            let _files = preparation_files();
            fs::remove_file(Path::new(kernel::RCU_STALL_SUPPRESS.to_str().unwrap())).unwrap();
            let ops = preparation_ops();
            let runtime = Runtime::new(&ops, false).strict();
            let error = pre_capture(&runtime).unwrap_err();
            assert!(matches!(error, PreCaptureError::Suppression(Errno::ENOENT)));
            assert!(!error.holds_suppression());
            assert!(!Path::new("/run/nvx/time-suppression").exists());
            assert_eq!(sys::read_number::<i64>(kernel::SOFT_WATCHDOG), Ok(1));
            assert_eq!(sys::read_number::<i64>(kernel::HUNG_TASK_TIMEOUT), Ok(120));
            assert_ne!(
                state_load().unwrap().check(Phase::Capture).unwrap().status,
                Some(CheckStatus::Ok)
            );
        },
    );
}

/// Returns whether a file below `directory` holds `secret`, as bytes or in hexadecimal.
fn holds(directory: &Path, secret: &[u8]) -> bool {
    let hex = crate::hex::hex(secret);
    fs::read_dir(directory).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        if path.is_dir() {
            return holds(&path, secret);
        }
        let contents = fs::read(&path).unwrap();
        contents.windows(secret.len()).any(|bytes| bytes == secret)
            || contents
                .windows(hex.len())
                .any(|text| text == hex.as_bytes())
    })
}

/// Captures through the fakes, in the in-memory mode and then in the file mode, a restore,
/// then a VM that continues, and then a hold that the kernel refuses, on a tmpfs at `/run` in a
/// mount namespace of the process's own.
fn capture_in_each_mode() {
    sys::enter_private_mount_namespace().unwrap();
    let _run = sys::TmpfsMount::mount(c"nvx-test", c"/run", c"mode=0755").unwrap();
    system::make_runtime_directories();
    state_store(&TimeState::default()).unwrap();
    let previous = GenerationId::from_bytes([1; GenerationId::LENGTH]);
    let held = system::lock_portb().unwrap();
    let holder = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(1));
        drop(held);
    });
    let ops = FakeOps::new([0]);
    let mut runtime = Runtime::new(&ops, true);
    let deadline = Instant::now() + std::time::Duration::from_millis(250);
    runtime.deadline = Some(deadline);
    let result = capture(
        &mut runtime,
        CaptureRequest::in_memory(ScratchPolicy::Fresh, previous),
    );
    holder.join().unwrap();
    assert!(
        matches!(result, Err(TimeError::PortLock(ref error))
        if error.kind() == io::ErrorKind::TimedOut),
        "{result:?}"
    );
    assert_eq!(runtime.deadline, Some(deadline));
    assert_eq!(ops.transactions(), 1);
    assert!(
        !ops.output
            .lock()
            .unwrap()
            .iter()
            .any(|(port, _)| *port == Port::Snapshot)
    );
    assert!(sys::check_released().is_ok());
    writeln!(
        io::stderr(),
        "FINAL_CAPTURE_PORTB_DEADLINE_REGRESSION_EXERCISED"
    )
    .unwrap();
    let entropy: [u8; Seed::LENGTH] = std::array::from_fn(|index| index as u8 + 2);
    let secret = &entropy[GenerationId::LENGTH..];
    let path = Path::new("/run/nvx/restore-entropy");
    // The discipline that the capture finds: the frequency correction that the host's asks for,
    // and the status and error estimates of a synchronized clock.
    let found = ClockDiscipline {
        scaled_ppm: -983_040,
        maximum_error_us: 40,
        estimated_error_us: 2,
        status: 0x2081,
    };
    // Returns the capture's outcome, what it wrote to the kernel log and the console, and its
    // adjustments of the clock.
    let capture_with = |input: Vec<u32>, request| {
        let ops = FakeOps::new(input);
        *ops.discipline.lock().unwrap() = found;
        let outcome = capture(&mut Runtime::new(&ops, true), request).unwrap();
        let mut logged = ops.kernel_log.lock().unwrap().clone();
        logged.extend_from_slice(&ops.console.lock().unwrap());
        let adjustments = ops.adjustments.lock().unwrap().clone();
        (outcome, logged, adjustments)
    };
    // Every request first holds the clock at the declared rate, which the fake's 2 GHz is the
    // kernel's own, without the correction that it found, and keeps the status and the error
    // estimates that it found.
    let held = FrequencyHold {
        scaled_ppm: 0,
        maximum_error_us: 40,
        estimated_error_us: 2,
    };
    let pin = ClockAdjustment::Pin {
        hold: held,
        status: 0x2081,
    };

    // The in-memory mode returns the entropy as the restore's seed, and writes no file.
    let request = CaptureRequest::in_memory(ScratchPolicy::Fresh, previous);
    let (CaptureOutcome::Restored(mut restore), logged, adjustments) =
        capture_with(restore_input(1, &entropy), request)
    else {
        panic!("the in-memory capture restored nothing");
    };
    assert_eq!(logged, b"");
    // The repair of the restore reads the clock's frequency, which it pairs its time sample at,
    // and holds the host's correction after its step, as it did before.
    assert_eq!(adjustments[..2], [ClockAdjustment::Query, pin]);
    assert!(
        matches!(
            adjustments[2..],
            [
                ClockAdjustment::Query,
                ClockAdjustment::Step { .. },
                ClockAdjustment::Frequency(_)
            ]
        ),
        "{adjustments:?}"
    );
    let id = restore.generation_id().to_bytes();
    assert_eq!(id[..], entropy[..GenerationId::LENGTH]);
    assert_eq!(restore.take_seed().map(|seed| *seed.bytes()), Some(entropy));
    assert_eq!(restore.activation_record(), None);
    assert!(!path.exists() && !holds(Path::new("/run"), secret));
    let request = CaptureRequest::in_memory(ScratchPolicy::Fresh, previous);
    let (outcome, _, adjustments) = capture_with(vec![0], request);
    assert!(matches!(outcome, CaptureOutcome::Continued), "{outcome:?}");
    // A VM that continues resumes the frequency correction that it found.
    assert_eq!(
        adjustments,
        [
            ClockAdjustment::Query,
            pin,
            ClockAdjustment::SetFrequency(found.scaled_ppm),
        ]
    );

    // The file mode, which the tools keep, writes the entropy to a file that only its owner
    // may read and write, and the restore holds no seed.
    let request = CaptureRequest::new(ScratchPolicy::Paired, previous, path.to_owned());
    let (CaptureOutcome::Restored(mut restore), logged, _) =
        capture_with(restore_input(2, &entropy), request)
    else {
        panic!("the file mode's capture restored nothing");
    };
    assert_eq!(logged, b"");
    assert!(restore.take_seed().is_none());
    assert_eq!(fs::read(path).unwrap(), entropy);
    let mode = fs::metadata(path).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o600);
    // A VM that continues has the file removed.
    let request = CaptureRequest::new(ScratchPolicy::Fresh, previous, path.to_owned());
    let (outcome, _, _) = capture_with(vec![0], request);
    assert!(matches!(outcome, CaptureOutcome::Continued), "{outcome:?}");
    assert!(!path.exists());

    // A restore whose packet ends with an activation record hands the record over, undecoded.
    let record = [0xa1, 0xa2, 0xa3, 0xa4, 0xa5];
    let request = CaptureRequest::in_memory(ScratchPolicy::Fresh, previous);
    let (CaptureOutcome::Restored(restore), _, _) =
        capture_with(restore_input_with(3, &entropy, Some(&record)), request)
    else {
        panic!("the capture with an activation record restored nothing");
    };
    assert_eq!(restore.activation_record(), Some(&record[..]));

    // A kernel that refuses the hold fails the request before it writes the snapshot port, and
    // the failure's event reaches the debug console in a port transaction of its own.
    let mut ops = FakeOps::new([]);
    ops.adjust_error = Some(Errno::EPERM);
    let mut runtime = Runtime::new(&ops, true);
    let request = CaptureRequest::new(ScratchPolicy::Fresh, previous, path.to_owned());
    let error = capture(&mut runtime, request).unwrap_err();
    let TimeError::Violation(violation) = &error else {
        panic!("{error:?}");
    };
    assert_eq!(
        (violation.status(), violation.code()),
        (status::TIME_CONFORMANCE, "G_CONFORMANCE_C10")
    );
    assert_eq!(
        violation.detail(),
        format!(
            "cannot hold the clock at the declared rate: adjtimex: {}",
            Errno::EPERM.desc()
        )
    );
    let output = ops.output.lock().unwrap();
    assert!(
        output.iter().all(|&(port, _)| port == Port::PortbData),
        "{output:?}"
    );
    let event = String::from_utf8(output.iter().map(|&(_, byte)| byte).collect()).unwrap();
    assert!(event.contains("G_CONFORMANCE_C10"), "{event}");
    assert!(!path.exists());
}

#[test]
fn privileged_captures_hand_over_the_entropy_in_their_mode() {
    if crate::guest::managed_agent::tests::isolate_process_test(
        "NVX_TIME_CAPTURE_PRIVILEGED_TEST_CHILD",
        "guest::time::api::tests::privileged_captures_hand_over_the_entropy_in_their_mode",
    ) {
        return;
    }
    if !sys::tests::holds_capability(sys::tests::CAP_SYS_ADMIN).unwrap() {
        return;
    }
    // A capture keeps its state, its locks, and the file mode's entropy file in `/run/nvx`,
    // so a child of the harness's process makes the calls alone in a mount namespace of its
    // own, which only a process with one thread may enter.
    match sys::tests::fork_isolated_test().unwrap() {
        ForkResult::Child => {
            let outcome = std::panic::catch_unwind(capture_in_each_mode);
            sys::exit_immediately(u8::from(outcome.is_err()));
        }
        ForkResult::Parent(child) => {
            assert_eq!(sys::wait(child), Some(sys::ChildStatus::Exited(0)));
        }
    }
}

/// Runs, through the fakes, cold boots whose initial sample fails check C12, in strict mode
/// and then in report-only mode, on a tmpfs at `/run` in a mount namespace of the process's
/// own.
fn cold_boot_in_strict_and_report_only_mode() {
    sys::enter_private_mount_namespace().unwrap();
    let _run = sys::TmpfsMount::mount(c"nvx-test", c"/run", c"mode=0755").unwrap();
    // Port B offers no time-sample window, so the initial sample fails check C12.
    let ops = FakeOps::new([0]);
    let runtime = Runtime::new(&ops, false).strict();
    let error = super::cold_boot(&runtime);
    let Err(TimeError::Violation(violation)) = error else {
        panic!("{error:?}");
    };
    assert_eq!(
        (violation.status(), violation.code()),
        (status::TIME_CONFORMANCE, "G_CONFORMANCE_C12")
    );
    // A strict cold boot stops where enforcing mode stops the VM, without stopping it: it
    // publishes no time state.
    assert_eq!(ops.power.load(Ordering::Relaxed), 0);
    assert!(state_load().is_err());
    assert_eq!(runtime.take_violation(), None);
    let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
    assert!(
        console.starts_with(
            "NVX-TIME-ABI-VIOLATION: v=1 code=G_CONFORMANCE_C12 source=conformance phase=boot "
        ),
        "{console}"
    );
    // A report-only cold boot goes on, and leaves the wall clock unsynchronized.
    let ops = FakeOps::new([0]);
    let boot = super::cold_boot(&Runtime::new(&ops, true)).unwrap();
    assert!(!boot.synchronized());
    assert_eq!(boot.failures, 1);
    assert!(!state_load().unwrap().synchronized);
    // A sample beyond the bound fails check C12 too.
    let host = HostClock {
        status: HostClockStatus::FreeRunning,
        disruption: 0,
        correction: 13_107_200,
        correction_bound: None,
        max_error_us: Some(16_000_000),
    };
    let utc_ns = FakeOps::REALTIME_NS as u64 + 1_000;
    let window = |pairing_ns| {
        std::iter::once(u32::from(PORTB_TIME_WINDOW))
            .chain(sample_input(0, utc_ns, sample_tsc(0), pairing_ns, host))
            .collect::<Vec<_>>()
    };
    let ops = FakeOps::new(window(150_000));
    let boot = super::cold_boot(&Runtime::new(&ops, true)).unwrap();
    assert_eq!((boot.synchronized(), boot.failures), (false, 1));
    let console = String::from_utf8(ops.console.lock().unwrap().clone()).unwrap();
    assert!(
        console.contains("time sample uncertainty 151026 ns exceeds 100000 ns"),
        "{console}"
    );
    // A sample within the bound steps the wall clock to host UTC, holds the frequency that
    // the host's correction asks for, and publishes the host's discipline. A free-running
    // host's error does not count.
    let ops = FakeOps::new(window(400));
    let boot = super::cold_boot(&Runtime::new(&ops, false).strict()).unwrap();
    assert_eq!((boot.synchronized(), boot.failures), (true, 0));
    assert_eq!(
        ops.adjustments.lock().unwrap().as_slice(),
        [
            ClockAdjustment::Query,
            ClockAdjustment::Step {
                seconds: 0,
                nanoseconds: 1_050,
            },
            ClockAdjustment::Frequency(FrequencyHold {
                scaled_ppm: 13_107_200,
                maximum_error_us: 2,
                estimated_error_us: 2,
            }),
        ]
    );
    let state = state_load().unwrap();
    assert!(state.synchronized);
    assert_eq!(
        (state.samples, state.offset_ns, state.uncertainty_ns),
        (1, 1_050, 1_426)
    );
    assert_eq!(
        (state.frequency_ppb, state.frequency_limited),
        (200_000, false)
    );
    assert_eq!(
        (
            state.host_status,
            state.host_correction_ppb,
            state.host_correction_bound_ppb,
            state.host_max_error_us
        ),
        (
            HostClockStatus::FreeRunning,
            200_000,
            None,
            Some(16_000_000)
        )
    );
    assert!(!state.host_test_hooks);
    // The state says when host test hooks altered the initial sample.
    let mut hooked = window(400);
    // The sample's first word, after port B's status, holds its version, flags, status, and
    // reserved bytes.
    hooked[1] |= u32::from_ne_bytes([0, 0x08, 0, 0]);
    let ops = FakeOps::new(hooked);
    let boot = super::cold_boot(&Runtime::new(&ops, false).strict()).unwrap();
    assert!(boot.synchronized());
    assert!(state_load().unwrap().host_test_hooks);
}

#[test]
fn a_privileged_strict_cold_boot_stops_at_its_violation() {
    if crate::guest::managed_agent::tests::isolate_process_test(
        "NVX_TIME_COLD_BOOT_PRIVILEGED_TEST_CHILD",
        "guest::time::api::tests::a_privileged_strict_cold_boot_stops_at_its_violation",
    ) {
        return;
    }
    if !sys::tests::holds_capability(sys::tests::CAP_SYS_ADMIN).unwrap() {
        return;
    }
    // A cold boot keeps its state and its locks in `/run/nvx`, which a child of the
    // harness's process holds alone in a mount namespace of its own.
    match sys::tests::fork_isolated_test().unwrap() {
        ForkResult::Child => {
            let outcome = std::panic::catch_unwind(cold_boot_in_strict_and_report_only_mode);
            sys::exit_immediately(u8::from(outcome.is_err()));
        }
        ForkResult::Parent(child) => {
            assert_eq!(sys::wait(child), Some(sys::ChildStatus::Exited(0)));
        }
    }
}
