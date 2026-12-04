use std::cell::{Cell, RefCell};

use super::*;
use crate::guest::snapshot::{CaptureCause, CaptureStage, Disposition};
use crate::protocol::CaptureMode::{PlatformIdle, PlatformKill};

#[test]
fn unavailable_freezer_boot_keeps_its_distinct_exit_status_and_diagnostic() {
    let error = boot::freezer_error(freezer::FreezeFailure::from(Errno::ENODEV));
    let mut system = Fake::default();
    let result = cold_boot_failed(&mut system, error);
    finish(&mut system, result);
    let [Call::Report(line), Call::ShutDown(status)] = system.calls.as_slice() else {
        panic!("a failed freezer check reports and stops without admitting work");
    };
    assert!(
        line.starts_with("NVX-INIT-ERROR: workload snapshots require a private cgroup v2 freezer")
    );
    assert_eq!(
        *status,
        crate::protocol::status::WORKLOAD_FREEZER_UNAVAILABLE
    );
}

impl Capture {
    #[cfg(feature = "cli")]
    pub(crate) fn close_admission_fixture(&mut self) {
        let CaptureContext::Workload(workload) = &mut self.context else {
            unreachable!()
        };
        workload.freezer.close_admission().unwrap();
    }

    pub(crate) fn workload_fixture(capture_enabled: bool) -> (tempfile::TempDir, Self) {
        let directory = tempfile::tempdir().unwrap();
        let open = || {
            sys::open(
                &sys::path_c_string(directory.path()).unwrap(),
                OpenFlags::O_RDONLY | OpenFlags::O_DIRECTORY | OpenFlags::O_CLOEXEC,
                Mode::empty(),
            )
            .unwrap()
        };
        let machine = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(directory.path().join("machine-id"))
            .unwrap();
        let machine_id = FileDescriptor::from_owned(machine.into());
        machine_id
            .write_all(b"00000000000040008000000000000000\n")
            .unwrap();
        let workload = workload::Workload {
            roots: rooted::Roots {
                initramfs: open(),
                workload: open(),
                machine_id,
                scratch: None,
            },
            freezer: freezer::WorkloadFreezer::fixture(directory.path()),
            hostname: b"captured".to_vec(),
            hook: String::new(),
            family: capture_enabled.then_some(workload::Family::WorkloadStart),
        };
        let mut capture = Self::fixture(false);
        capture.context = CaptureContext::Workload(workload);
        (directory, capture)
    }

    /// Supplies only a helper registry; no unit check can sweep the host through this fixture.
    pub(crate) fn fixture(fresh: bool) -> Self {
        Self::new(
            Helpers {
                time: pid(42),
                announcer: Some(pid(43)),
            },
            if fresh {
                CaptureContext::Platform
            } else {
                CaptureContext::Rooted
            },
        )
    }

    /// Returns the activation record of the fixtures' clones: the workload's identity, UID 1000 and
    /// GID 1001, with the account flag, then the guest-restore record of a restore of a tmpfs
    /// upper named `restored`, which expects the resources of the repaired fixture.
    pub(crate) fn activation_payload() -> Vec<u8> {
        use crate::guest_restore::{
            Configuration, ExpectedResources, GuestRestoreRecord, Image, RestoreSection,
            TransactionId, Upper,
        };
        use crate::protocol::root::OverlayMode;
        use crate::protocol::view::{MachineIdMode, View};
        let repaired = crate::guest::snapshot::repair::tests::repaired_fixture();
        let record = GuestRestoreRecord::new(
            Some(RestoreSection {
                transaction: TransactionId::from_bytes([0x22; TransactionId::LEN]),
            }),
            Configuration {
                image: Image::Erofs { uuid: None },
                upper: Upper::Tmpfs {
                    max_memory_percent: 63,
                },
                overlay: OverlayMode::UntrustedLowers,
                export: None,
                mappings: 0,
                network: None,
                view: View {
                    hostname: b"restored".to_vec(),
                    machine_id: MachineIdMode::Image,
                },
                resources: ExpectedResources {
                    cpus: repaired.cpus(),
                    memory: repaired.memory(),
                },
            },
        )
        .unwrap();
        let mut payload = 1000u32.to_le_bytes().to_vec();
        payload.extend_from_slice(&1001u32.to_le_bytes());
        payload.push(1);
        payload.extend(record.encode());
        payload
    }

    /// Returns the capture of a clone whose restore packet carried the activation record
    /// `record`, if any, once its repair returned: its guest restore took neither the record nor
    /// the session's reset yet.
    pub(crate) fn restored_fixture(record: Option<&[u8]>) -> Self {
        let repaired = match record {
            Some(record) => crate::guest::snapshot::repair::tests::repaired_with_record(record),
            None => crate::guest::snapshot::repair::tests::repaired_fixture(),
        };
        let mut capture = Self::fixture(true);
        capture.restored(repaired);
        capture
    }

    /// Returns the capture of a clone whose guest restore accepted the activation record of its
    /// restore packet, [`activation_payload`](Self::activation_payload), and took the session's
    /// reset, with that activation record.
    pub(crate) fn activation_fixture() -> (Self, Vec<u8>) {
        let payload = Self::activation_payload();
        let mut capture = Self::restored_fixture(Some(&payload));
        let restored = capture.restored.as_mut().unwrap();
        restored.accept(Instant::now()).unwrap();
        restored.reset(Instant::now()).unwrap();
        (capture, payload)
    }
}

#[test]
fn capture_preparation_and_acknowledgement_precede_one_synchronous_call() {
    let mut state = Capture::fixture(true);
    assert!(state.queue(17, PlatformKill));
    assert!(!state.queue(18, PlatformKill));
    let calls = RefCell::new(Vec::new());
    let deadline = state.pending.unwrap().2;
    let returned = state
        .perform_with(
            |kill, actual_deadline| {
                assert!(kill);
                assert_eq!(actual_deadline, deadline);
                calls.borrow_mut().push("kill-and-sweep");
                Ok(())
            },
            |request_id| {
                assert_eq!(request_id, 17);
                calls.borrow_mut().push("ack");
                Ok(())
            },
            |devices, disks, actual_deadline| {
                assert_eq!(*calls.borrow(), ["kill-and-sweep", "ack"]);
                assert_eq!(devices.distro, DISTRO_MMIO_BASE);
                assert_eq!(devices.scratch, SCRATCH_MMIO_BASE);
                assert_eq!(devices.filesystem_tag, "microvm");
                assert_eq!(disks, Disks::Fresh);
                assert_eq!(actual_deadline, deadline);
                calls.borrow_mut().push("capture");
                Ok(Captured::Continued)
            },
        )
        .unwrap();
    assert!(matches!(
        returned,
        Some(CaptureStep::Returned {
            request_id: 17,
            result: Ok(Captured::Continued)
        })
    ));
    assert_eq!(*calls.borrow(), ["kill-and-sweep", "ack", "capture"]);
    assert!(
        state
            .perform_with(
                |_, _| panic!("no second preparation"),
                |_| panic!("no second acknowledgement"),
                |_, _, _| panic!("no second snapshot call"),
            )
            .unwrap()
            .is_none()
    );
}

#[test]
fn refused_preparation_or_failed_acknowledgement_never_calls_snapshot() {
    for refusal in [Errno::EBUSY, Errno::EIO, Errno::ETIMEDOUT] {
        let mut state = Capture::fixture(true);
        assert!(state.queue(19, PlatformIdle));
        assert!(matches!(
            state
                .perform_with(
                    |kill, _| {
                        assert!(!kill);
                        Err(refusal)
                    },
                    |_| panic!("a refused request is not acknowledged"),
                    |_, _, _| panic!("a refused request does not capture"),
                )
                .unwrap(),
            Some(CaptureStep::Refused { request_id: 19, error }) if error == refusal
        ));
    }
    let mut state = Capture::fixture(true);
    assert!(state.queue(20, PlatformIdle));
    assert_eq!(
        state
            .perform_with(
                |_, _| Ok(()),
                |_| Err(Errno::EPIPE),
                |_, _, _| panic!("a failed acknowledgement does not capture"),
            )
            .err(),
        Some(Errno::EPIPE)
    );
}

#[test]
fn surviving_processes_time_out_the_capture_before_acknowledgement() {
    let mut state = Capture::fixture(true);
    assert!(state.queue(23, PlatformKill));
    let helpers = state.helpers;
    let deadline = state.pending.unwrap().2;
    let scans = Cell::new(0);
    let killed = RefCell::new(Vec::new());
    let returned = state
        .perform_with(
            |kill, actual_deadline| {
                assert!(kill);
                assert_eq!(actual_deadline, deadline);
                helpers.sweep_with(
                    || {
                        scans.set(scans.get() + 1);
                        assert!(scans.get() <= 2, "cleanup retried after expiry");
                        Ok(vec![pid(1), pid(42), pid(43), pid(51)])
                    },
                    |process| {
                        killed.borrow_mut().push(process.raw());
                        Ok(())
                    },
                    || {
                        if scans.get() == 2 {
                            Err(Errno::ETIMEDOUT)
                        } else {
                            Ok(())
                        }
                    },
                )
            },
            |_| panic!("timed-out cleanup is not acknowledged"),
            |_, _, _| panic!("timed-out cleanup does not capture"),
        )
        .unwrap();
    assert!(matches!(
        returned,
        Some(CaptureStep::Refused {
            request_id: 23,
            error: Errno::ETIMEDOUT,
        })
    ));
    assert_eq!(scans.get(), 2);
    assert_eq!(*killed.borrow(), [51]);
    assert!(!state.pending());
    assert_eq!(state.shutdown_status(), None);
    assert!(state.queue(24, PlatformIdle));
}

#[test]
fn a_scan_that_finishes_after_expiry_neither_kills_nor_reports_success() {
    let helpers = Capture::fixture(true).helpers;
    for processes in [vec![], vec![pid(51)]] {
        let scanned = Cell::new(false);
        assert_eq!(
            helpers.sweep_with(
                || {
                    scanned.set(true);
                    Ok(processes.clone())
                },
                |_| panic!("a late scan must not kill"),
                || {
                    if scanned.get() {
                        Err(Errno::ETIMEDOUT)
                    } else {
                        Ok(())
                    }
                },
            ),
            Err(Errno::ETIMEDOUT)
        );
    }
}

#[test]
fn an_expired_preparation_deadline_is_refused_before_acknowledgement() {
    for budget in [Duration::ZERO, Duration::from_millis(5)] {
        let mut state = Capture::fixture(true);
        assert!(state.queue(25, PlatformKill));
        let deadline = Instant::now() + budget;
        state.pending.as_mut().unwrap().2 = deadline;
        let returned = state
            .perform_with(
                |_, actual_deadline| {
                    assert_eq!(actual_deadline, deadline);
                    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                    Ok(())
                },
                |_| panic!("expired preparation is not acknowledged"),
                |_, _, _| panic!("expired preparation does not capture"),
            )
            .unwrap();
        assert!(matches!(
            returned,
            Some(CaptureStep::Refused {
                request_id: 25,
                error: Errno::ETIMEDOUT,
            })
        ));
        assert!(!state.pending());
        assert_eq!(state.shutdown_status(), None);
    }
}

#[test]
fn an_old_epoch_drops_its_pending_capture_without_restarting_it() {
    let mut state = Capture::fixture(false);
    assert!(state.queue(21, PlatformKill));
    state.reset();
    let called = Cell::new(false);
    assert!(
        state
            .perform_with(
                |_, _| {
                    called.set(true);
                    Ok(())
                },
                |_| panic!("no stale acknowledgement"),
                |_, _, _| panic!("no stale capture"),
            )
            .unwrap()
            .is_none()
    );
    assert!(!called.get());
}

#[test]
fn fresh_capture_selects_the_rootless_control_entry_without_root_tokens() {
    assert_eq!(
        fresh_capture_control(
            b"nvx_sandbox=1 nvx_snapshot_tier=platform nvx_control_tty=ttyS1 quiet"
        )
        .unwrap(),
        Some(PathBuf::from("/dev/ttyS1"))
    );
    assert_eq!(
        fresh_capture_control(b"nvx_sandbox=1 nvx_control_tty=ttyS1").unwrap(),
        None
    );
    for extra in [
        "nvx_layer=distro,0xd0003000,erofs",
        "nvx_scratch=0xd0006000,ext4",
        "nvx_overlay_upper=ramfs",
        "nvx_hostname=626f78",
        "nvx_machine_id=image",
        "nvx_maps=0",
        "nvx_share=0",
        "nvx_identity=1000:1000",
        "nvx_workload_account=create",
        "nvx_workload_snapshots=1",
        "nvx_workload_snapshot_hook=",
        "nvx_workload_snapshots",
        "nvx_workload_snapshot_hook",
        "nvx_entrypoint=/bin/work",
        "nvx_arg=work",
        "nvx_env=HOME=/work",
        "nvx_cwd=/work",
        "virtfs_tag=microvm",
        "virtfs_dir=/work",
    ] {
        let command_line =
            format!("nvx_sandbox=1 nvx_snapshot_tier=platform nvx_control_tty=ttyS1 {extra}");
        assert!(
            fresh_capture_control(command_line.as_bytes()).is_err(),
            "{extra}"
        );
    }
    for command_line in [
        "nvx_snapshot_tier=platform nvx_control_tty=ttyS1",
        "nvx_sandbox=1 nvx_snapshot_tier=paired nvx_control_tty=ttyS1",
        "nvx_sandbox=1 nvx_snapshot_tier=platform nvx_snapshot_tier=platform nvx_control_tty=ttyS1",
        "nvx_sandbox=1 nvx_snapshot_tier=platform",
        "nvx_sandbox=1 nvx_snapshot_tier=platform nvx_control_tty=../ttyS1",
        "nvx_sandbox=1 nvx_snapshot_tier=platform nvx_control_tty=ttyS1 nvx_control_tty=ttyS2",
    ] {
        assert!(
            fresh_capture_control(command_line.as_bytes()).is_err(),
            "{command_line}"
        );
    }
}

#[test]
fn workload_tier_reaches_cold_boot_only_with_opt_in_and_root_tokens() {
    let root = "nvx_layer=distro,0xd0003000,erofs nvx_overlay_upper=ramfs";
    let opt_in = "nvx_workload_snapshots=1 nvx_workload_snapshot_hook=";
    for tier in ["workload-start", "instance-checkpoint"] {
        let base = format!("nvx_sandbox=1 nvx_snapshot_tier={tier}");
        let valid = format!("{base} {root} {opt_in}");
        assert_eq!(fresh_capture_control(valid.as_bytes()).unwrap(), None);
        for line in [
            format!("{base} {root}"),
            format!("{base} {root} nvx_workload_snapshots=1"),
            format!("{base} {opt_in}"),
            format!("{base} {root} {opt_in} nvx_workload_snapshot_hook="),
            format!("nvx_snapshot_tier={tier} {root} {opt_in}"),
        ] {
            assert!(fresh_capture_control(line.as_bytes()).is_err(), "{line}");
        }
    }
}

#[test]
fn workload_capture_keeps_its_family_across_session_reset_and_resumed_ready() {
    for family in [
        workload::Family::WorkloadStart,
        workload::Family::InstanceCheckpoint,
    ] {
        let (_directory, mut capture) = Capture::workload_fixture(true);
        let CaptureContext::Workload(workload) = &mut capture.context else {
            unreachable!()
        };
        workload.family = Some(family);
        assert!(capture.supports(crate::protocol::CaptureMode::Workload));
        capture.restored(crate::guest::snapshot::repair::tests::repaired_fixture());
        capture.reset();
        let CaptureContext::Workload(workload) = &capture.context else {
            unreachable!()
        };
        assert_eq!(workload.family, Some(family));
        assert!(matches!(
            capture.restored,
            Some(RestoredState::ResumeMachine)
        ));
    }
}

#[test]
fn fatal_capture_status_goes_directly_to_pid1_shutdown_without_starting_work() {
    for status in [0, 41, 194] {
        let mut capture = Capture::fixture(true);
        assert!(capture.queue(22, PlatformIdle));
        let returned = capture
            .perform_with(
                |_, _| Ok(()),
                |_| Ok(()),
                |_, _, _| {
                    Err(CaptureFailure {
                        stage: CaptureStage::Capture,
                        cause: CaptureCause::Io(io::Error::other("capture cannot resume")),
                        disposition: Disposition::MustEnd { status },
                    })
                },
            )
            .unwrap();
        let Some(CaptureStep::Returned {
            result: Err(failure),
            ..
        }) = returned
        else {
            panic!("the fatal disposition is retained");
        };
        let Disposition::MustEnd { status: actual } = failure.disposition else {
            panic!("a fatal capture cannot resume");
        };
        capture.must_end(actual);
        let mut system = Fake::default();
        finish(&mut system, Ok(capture.shutdown_status().unwrap()));
        assert_eq!(system.calls, [Call::ShutDown(status)]);
    }
}

#[test]
fn completed_resume_can_queue_next_capture_and_reset_reopens_unstarted_admission() {
    let (_directory, mut capture) = Capture::workload_fixture(true);
    capture.restored(crate::guest::snapshot::repair::tests::repaired_fixture());
    assert!(!capture.rootless());
    assert!(matches!(
        capture.restored,
        Some(RestoredState::ResumeMachine)
    ));
    assert!(capture.supports(crate::protocol::CaptureMode::Workload));
    assert!(capture.queue(31, crate::protocol::CaptureMode::Workload));
    assert_eq!(capture.admit(), Err(Errno::EBUSY));
    capture.reset();
    assert_eq!(capture.admit(), Ok(()));
    assert!(capture.queue(32, crate::protocol::CaptureMode::Workload));
}

#[test]
fn a_workload_capture_requires_both_the_opt_in_and_the_workload_start_tier() {
    assert!(!Capture::fixture(false).supports(crate::protocol::CaptureMode::Workload));
    let (_directory, capture) = Capture::workload_fixture(false);
    assert!(!capture.supports(crate::protocol::CaptureMode::Workload));
    let (_directory, capture) = Capture::workload_fixture(true);
    assert!(capture.supports(crate::protocol::CaptureMode::Workload));
    assert!(!capture.supports(PlatformKill));
}
