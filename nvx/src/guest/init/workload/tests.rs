use super::*;

struct Fake {
    calls: Vec<&'static str>,
    fail: Option<&'static str>,
    open: bool,
    restore: bool,
    fatal: bool,
    capture_delay: Duration,
    original_deadline: Instant,
    roots: Option<[std::path::PathBuf; 2]>,
    active_root: usize,
}

impl Fake {
    fn new() -> Self {
        Self {
            calls: Vec::new(),
            fail: None,
            open: false,
            restore: false,
            fatal: false,
            capture_delay: Duration::ZERO,
            original_deadline: Instant::now() + Duration::from_secs(2),
            roots: None,
            active_root: 1,
        }
    }

    fn step(&mut self, step: &'static str) -> Result<(), Errno> {
        self.calls.push(step);
        if self.fail == Some(step) {
            Err(Errno::EIO)
        } else {
            Ok(())
        }
    }

    fn run(&mut self) -> CaptureStep {
        coordinate(self, 17, self.original_deadline).unwrap()
    }
}

#[test]
fn empty_hook_spawns_nothing() {
    struct Driver(usize);
    impl CaptureDriver for Driver {
        fn acknowledge(&mut self, _: u64) -> Result<(), Errno> {
            panic!("no capture")
        }
        fn runtime_hook(&mut self, _: &FileDescriptor, _: &str) -> io::Result<()> {
            self.0 += 1;
            Ok(())
        }
    }
    let (_directory, capture) = super::super::Capture::workload_fixture(true);
    let super::super::CaptureContext::Workload(workload) = capture.context else {
        unreachable!()
    };
    let mut driver = Driver(0);
    for (hook, expected) in [("", 0), ("true", 1)] {
        Machine {
            roots: &workload.roots,
            hostname: &workload.hostname,
            hook,
            driver: &mut driver,
        }
        .runtime_hook()
        .unwrap();
        assert_eq!(driver.0, expected);
    }
}

impl Operations for Fake {
    fn freeze_workload(&mut self, _: Instant) -> Result<(), Errno> {
        self.step("freeze-workload")
    }

    fn admitting(&self) -> bool {
        self.open
    }

    fn enter_initramfs(&mut self) -> Result<(), Errno> {
        self.active_root = 0;
        self.step("initramfs")
    }

    fn freeze_scratch(&mut self, _: Instant) -> Result<(), Errno> {
        self.step("freeze-scratch")
    }

    fn acknowledge(&mut self, _: u64) -> Result<(), Errno> {
        self.step("request-ack")
    }

    fn capture(&mut self, _: Instant) -> Result<Captured, CaptureFailure> {
        self.calls.push("capture-repair-restore-ack");
        if let Some(roots) = &self.roots {
            std::fs::write(
                roots[self.active_root].join("time-suppression"),
                b"detectors",
            )
            .unwrap();
        }
        std::thread::sleep(self.capture_delay);
        if self.fatal || self.fail == Some("capture") {
            return Err(CaptureFailure {
                stage: CaptureStage::Repair,
                cause: CaptureCause::Io(Errno::EIO.into()),
                disposition: if self.fatal {
                    Disposition::MustEnd { status: 47 }
                } else {
                    Disposition::Resumed
                },
            });
        }
        Ok(if self.restore {
            Captured::Restored(crate::guest::snapshot::repair::tests::repaired_fixture())
        } else {
            Captured::Continued
        })
    }

    fn enter_workload(&mut self) -> Result<(), Errno> {
        self.active_root = 1;
        self.step("workload-root")
    }

    fn thaw_scratch(&mut self) -> Result<(), Errno> {
        self.step("thaw-scratch")
    }

    fn thaw_workload(&mut self, deadline: Instant) -> Result<(), Errno> {
        assert!(deadline > Instant::now(), "thaw must get a fresh deadline");
        self.step("thaw-workload")?;
        self.open = true;
        Ok(())
    }
}

#[test]
fn workload_capture_does_not_sweep_or_kill_and_resumed_ready_follows_thaw() {
    for restore in [false, true] {
        let mut fake = Fake::new();
        fake.restore = restore;
        assert!(matches!(
            fake.run(),
            CaptureStep::Returned { result: Ok(_), .. }
        ));
        assert_eq!(
            fake.calls,
            [
                "freeze-workload",
                "initramfs",
                "freeze-scratch",
                "request-ack",
                "capture-repair-restore-ack",
                "workload-root",
                "thaw-scratch",
                "thaw-workload",
            ]
        );
        assert!(fake.open);
    }
}

#[test]
fn rooted_capture_writes_the_daemons_suppression_record() {
    let initramfs = tempfile::tempdir().unwrap();
    let workload = tempfile::tempdir().unwrap();
    let mut fake = Fake::new();
    fake.roots = Some([initramfs.path().to_owned(), workload.path().to_owned()]);
    assert!(matches!(
        fake.run(),
        CaptureStep::Returned { result: Ok(_), .. }
    ));
    assert_eq!(
        std::fs::read(initramfs.path().join("time-suppression")).unwrap(),
        b"detectors"
    );
    assert!(!workload.path().join("time-suppression").exists());
    assert_eq!(fake.active_root, 1);
}

#[test]
fn scratch_failure_rolls_back_freezer_before_refusing_the_request() {
    let mut fake = Fake::new();
    fake.fail = Some("freeze-scratch");
    assert!(matches!(
        fake.run(),
        CaptureStep::Refused {
            error: Errno::EIO,
            ..
        }
    ));
    assert_eq!(
        fake.calls,
        [
            "freeze-workload",
            "initramfs",
            "freeze-scratch",
            "workload-root",
            "thaw-scratch",
            "thaw-workload"
        ]
    );
    assert!(fake.open);
}

#[test]
fn failed_cleanup_is_terminal_and_never_thaws_a_workload_over_unusable_storage() {
    for step in ["workload-root", "thaw-scratch", "thaw-workload"] {
        let mut fake = Fake::new();
        fake.fail = Some(step);
        assert!(matches!(
            fake.run(),
            CaptureStep::Returned {
                result: Err(CaptureFailure {
                    disposition: Disposition::MustEnd { status: FAILURE },
                    ..
                }),
                ..
            }
        ));
        assert!(!fake.open);
        assert_eq!(fake.calls.last(), Some(&step));
    }
}

#[test]
fn a_failed_freeze_uses_actual_admission_state_not_only_its_optional_thaw_error() {
    for open in [false, true] {
        let mut fake = Fake::new();
        fake.fail = Some("freeze-workload");
        fake.open = open;
        match fake.run() {
            CaptureStep::Refused { .. } if open => {}
            CaptureStep::Returned {
                result:
                    Err(CaptureFailure {
                        disposition: Disposition::MustEnd { .. },
                        ..
                    }),
                ..
            } if !open => {}
            _ => panic!("a failed freezer must never reopen admission"),
        }
        assert_eq!(fake.calls, ["freeze-workload"]);
    }
}

#[test]
fn capture_rollback_thaws_with_a_new_budget_even_after_the_original_deadline() {
    let mut fake = Fake::new();
    fake.original_deadline = Instant::now() + Duration::from_millis(20);
    fake.capture_delay = Duration::from_millis(25);
    fake.fail = Some("capture");
    assert!(matches!(
        fake.run(),
        CaptureStep::Returned {
            result: Err(CaptureFailure {
                disposition: Disposition::Resumed,
                ..
            }),
            ..
        }
    ));
    assert!(Instant::now() >= fake.original_deadline);
    assert!(fake.open);
    assert_eq!(
        &fake.calls[fake.calls.len() - 3..],
        ["workload-root", "thaw-scratch", "thaw-workload"]
    );
}

#[test]
fn hook_or_identity_failure_never_acks_the_restore_or_thaws() {
    let mut fake = Fake::new();
    fake.fatal = true;
    assert!(matches!(
        fake.run(),
        CaptureStep::Returned {
            result: Err(CaptureFailure {
                disposition: Disposition::MustEnd { status: 47 },
                ..
            }),
            ..
        }
    ));
    assert!(!fake.open);
    assert_eq!(fake.calls.last(), Some(&"capture-repair-restore-ack"));
    assert!(!fake.calls.contains(&"thaw-scratch"));
}

#[test]
fn failed_request_acknowledgement_still_restores_the_root_and_storage() {
    let mut fake = Fake::new();
    fake.fail = Some("request-ack");
    let deadline = fake.original_deadline;
    assert_eq!(coordinate(&mut fake, 17, deadline).err(), Some(Errno::EIO));
    assert!(fake.open);
    assert!(!fake.calls.contains(&"capture-repair-restore-ack"));
}
