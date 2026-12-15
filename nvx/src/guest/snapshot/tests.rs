use super::*;
use crate::guest::GenerationId;
use crate::guest::sys::Errno;
use crate::guest::time::{Restore, Violation};
use std::thread;
use std::time::Duration;

/// A capture seam that records ordering and requires each operation to be called once.
struct CaptureSystem {
    /// Calls in execution order.
    calls: Vec<&'static str>,
    /// The caller's deadline until the request context clears it.
    deadline: Option<Instant>,
    /// The original deadline, retained only to force expiry at a chosen test step.
    original_deadline: Instant,
    /// The calling namespace's mount table.
    table: Vec<u8>,
    /// The next preparation's result.
    preparation: Option<Result<(), PreCaptureError>>,
    /// The next generation read.
    generation: Option<Result<GenerationId, TimeError>>,
    /// The next request's outcome.
    outcome: Option<Result<CaptureOutcome, TimeError>>,
    /// A failure before the request begins.
    preflight_error: Option<TimeError>,
    /// Whether the generation read deliberately completes after the deadline.
    expire_generation: bool,
    /// Whether the unbounded request deliberately completes after the original deadline.
    expire_request: bool,
    /// Whether final capture preflight completes after the deadline.
    expire_preflight: bool,
}

impl CaptureSystem {
    /// Returns a successful template capture with the caller's deadline.
    fn new(deadline: Instant) -> Self {
        Self {
            calls: Vec::new(),
            deadline: Some(deadline),
            original_deadline: deadline,
            table: b"1 1 0:2 / / rw - rootfs rootfs rw\n".to_vec(),
            preparation: Some(Ok(())),
            generation: Some(Ok(GenerationId::from_bytes([7; GenerationId::LENGTH]))),
            outcome: Some(Ok(CaptureOutcome::Continued)),
            preflight_error: None,
            expire_generation: false,
            expire_request: false,
            expire_preflight: false,
        }
    }
}

impl System for CaptureSystem {
    fn mount_table(&mut self) -> io::Result<Vec<u8>> {
        self.calls.push("mounts");
        Ok(self.table.clone())
    }

    fn windows(&mut self, _: u64) -> io::Result<Vec<PathBuf>> {
        self.calls.push("window");
        Ok(Vec::new())
    }

    fn block_device(&mut self, _: DeviceNumber) -> io::Result<PathBuf> {
        panic!("this fixture has no block-backed mounts");
    }

    fn pre_capture_until(&mut self, deadline: Instant) -> Result<(), PreCaptureError> {
        assert_eq!(self.deadline, Some(deadline));
        self.calls.push("prepare");
        self.preparation.take().expect("preparation runs once")
    }

    fn generation_id(&mut self) -> Result<GenerationId, TimeError> {
        self.calls.push("generation");
        if self.expire_generation {
            expire(self.original_deadline);
        }
        self.generation.take().expect("generation is read once")
    }

    fn capture(&mut self, request: CaptureRequest) -> Result<CaptureOutcome, (TimeError, bool)> {
        assert_eq!(self.deadline, Some(self.original_deadline));
        if self.expire_preflight {
            expire(self.original_deadline);
        }
        sys::FileLock::check_deadline(self.deadline).map_err(|_| (TimeError::Deadline, false))?;
        if let Some(error) = self.preflight_error.take() {
            return Err((error, false));
        }
        self.calls.push("unbounded");
        self.deadline = None;
        assert_eq!(
            request,
            CaptureRequest::in_memory(
                ScratchPolicy::Fresh,
                GenerationId::from_bytes([7; GenerationId::LENGTH]),
            )
        );
        self.calls.push("request");
        if self.expire_request {
            expire(self.original_deadline);
        }
        self.outcome
            .take()
            .expect("capture is requested once")
            .map_err(|error| (error, true))
    }
}

/// Forces expiry only after the operation under test has started.
fn expire(deadline: Instant) {
    thread::sleep(deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(1));
    assert!(Instant::now() >= deadline);
}

/// The canonical MMIO identities, independent of the legacy root Device type.
fn capture_devices() -> Devices {
    Devices {
        distro: 0xd000_3000,
        scratch: 0xd000_6000,
        filesystem_tag: "microvm".into(),
    }
}

/// Runs the capture fixture on the existing live repair seam when no repair can reach it.
fn capture_with(
    system: &mut dyn System,
    devices: &Devices,
    deadline: Instant,
) -> Result<Captured, CaptureFailure> {
    super::capture_with(system, devices, deadline, repair::live_system())
}

/// Returns a capture's inline repair result on the repair tests' existing kernel/time seam.
pub(super) fn capture_restored(
    restore: Restore,
    repair_system: Box<dyn repair::RepairSystem>,
) -> Result<Captured, CaptureFailure> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut system = CaptureSystem::new(deadline);
    system.outcome = Some(Ok(CaptureOutcome::Restored(restore)));
    let result = super::capture_with(&mut system, &capture_devices(), deadline, repair_system);
    assert_eq!(
        system.calls,
        [
            "mounts",
            "window",
            "window",
            "prepare",
            "generation",
            "unbounded",
            "request"
        ]
    );
    result
}

#[test]
fn fresh_capture_orders_the_existing_steps_and_does_not_deadline_the_request() {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut system = CaptureSystem::new(deadline);
    system.expire_request = true;
    assert_eq!(
        capture_with(&mut system, &capture_devices(), deadline).unwrap(),
        Captured::Continued
    );
    assert!(Instant::now() > deadline);
    assert_eq!(
        system.calls,
        [
            "mounts",
            "window",
            "window",
            "prepare",
            "generation",
            "unbounded",
            "request",
        ]
    );
}

#[test]
fn a_pre_request_failure_resumes_the_guest() {
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut system = CaptureSystem::new(deadline);
    system.generation = Some(Err(TimeError::GenerationIdUnavailable));
    let failure = capture_with(&mut system, &capture_devices(), deadline).unwrap_err();
    assert_eq!(failure.stage, CaptureStage::GenerationId);
    assert_eq!(failure.disposition, Disposition::Resumed);
    assert_eq!(system.calls.last(), Some(&"generation"));
    assert!(!system.calls.contains(&"request"));
}

#[test]
fn a_failed_time_preparation_names_its_stage() {
    for (error, stage) in [
        (
            PreCaptureError::BootChecks(TimeError::PortAccess(Errno::EPERM.into())),
            CaptureStage::BootChecks,
        ),
        (
            PreCaptureError::CaptureChecks(TimeError::StateUnavailable),
            CaptureStage::CaptureChecks,
        ),
        (
            PreCaptureError::CaptureChecks(TimeError::Deadline),
            CaptureStage::CaptureChecks,
        ),
    ] {
        let case = format!("{error:?}");
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut system = CaptureSystem::new(deadline);
        system.preparation = Some(Err(error));
        let failure = capture_with(&mut system, &capture_devices(), deadline).unwrap_err();
        assert_eq!(failure.stage, stage, "{case}");
        assert!(matches!(failure.cause, CaptureCause::Time(_)), "{case}");
        assert_eq!(failure.disposition, Disposition::Resumed, "{case}");
        assert_eq!(
            system.calls,
            ["mounts", "window", "window", "prepare"],
            "{case}"
        );
    }
}

#[test]
fn final_capture_preflight_keeps_the_deadline_and_resumes_the_guest() {
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut system = CaptureSystem::new(deadline);
    system.preflight_error = Some(TimeError::PortLock(io::Error::from_raw_os_error(
        Errno::EACCES as i32,
    )));
    let failure = capture_with(&mut system, &capture_devices(), deadline).unwrap_err();
    assert_eq!(system.deadline, Some(deadline));
    assert!(!system.calls.contains(&"request"));
    assert_eq!(failure.stage, CaptureStage::CaptureChecks);
    assert_eq!(failure.disposition, Disposition::Resumed);
    assert!(matches!(
        failure.cause,
        CaptureCause::Time(TimeError::PortLock(_))
    ));
}

#[test]
fn final_capture_preflight_expiry_never_requests_capture() {
    let deadline = Instant::now() + Duration::from_millis(20);
    let mut system = CaptureSystem::new(deadline);
    system.expire_preflight = true;
    let failure = capture_with(&mut system, &capture_devices(), deadline).unwrap_err();
    assert_eq!(system.deadline, Some(deadline));
    assert!(!system.calls.contains(&"request"));
    assert_eq!(failure.stage, CaptureStage::CaptureChecks);
    assert!(matches!(
        failure.cause,
        CaptureCause::Time(TimeError::Deadline)
    ));
    assert_eq!(failure.disposition, Disposition::Resumed);
}

#[test]
fn strict_time_status_is_retained() {
    for violation in [
        Violation::of_missing_daemon(),
        Violation::of_repair("repair failed"),
    ] {
        let status = violation.status();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut system = CaptureSystem::new(deadline);
        system.preparation = Some(Err(PreCaptureError::CaptureChecks(TimeError::Violation(
            violation,
        ))));
        let failure = capture_with(&mut system, &capture_devices(), deadline).unwrap_err();
        assert_eq!(failure.disposition, Disposition::MustEnd { status });
        assert_eq!(failure.stage, CaptureStage::CaptureChecks);
        assert!(!system.calls.contains(&"generation"));
    }
}

#[test]
fn port_release_is_fatal_and_keeps_its_cause_at_each_time_stage() {
    for stage in [
        CaptureStage::CaptureChecks,
        CaptureStage::GenerationId,
        CaptureStage::Capture,
    ] {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut system = CaptureSystem::new(deadline);
        let port = || TimeError::PortRelease(Errno::ENOMEM.into());
        match stage {
            CaptureStage::CaptureChecks => {
                system.preparation = Some(Err(PreCaptureError::PortRelease(port())));
            }
            CaptureStage::GenerationId => system.generation = Some(Err(port())),
            CaptureStage::Capture => system.outcome = Some(Err(port())),
            _ => unreachable!(),
        }
        let failure = capture_with(&mut system, &capture_devices(), deadline).unwrap_err();
        assert_eq!(failure.stage, stage);
        assert!(
            matches!(failure.cause, CaptureCause::Time(TimeError::PortRelease(ref error))
            if error.raw_os_error() == Some(Errno::ENOMEM as i32))
        );
        assert_eq!(
            failure.disposition,
            Disposition::MustEnd {
                status: status::TIME_REPAIR
            }
        );
    }
}

#[test]
fn an_expired_pre_request_deadline_prevents_capture() {
    let deadline = Instant::now();
    let mut system = CaptureSystem::new(deadline);
    let failure = capture_with(&mut system, &capture_devices(), deadline).unwrap_err();
    assert_eq!(failure.stage, CaptureStage::Mounts);
    assert_eq!(failure.disposition, Disposition::Resumed);
    assert!(system.calls.is_empty());

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut system = CaptureSystem::new(deadline);
    system.expire_generation = true;
    let failure = capture_with(&mut system, &capture_devices(), deadline).unwrap_err();
    assert_eq!(failure.stage, CaptureStage::GenerationId);
    assert!(matches!(failure.cause, CaptureCause::Io(ref error)
        if error.raw_os_error() == Some(Errno::ETIMEDOUT as i32)));
    assert_eq!(failure.disposition, Disposition::Resumed);
    assert!(!system.calls.contains(&"request"));
    assert_eq!(system.calls.last(), Some(&"generation"));
}

#[test]
fn a_fresh_restore_refuses_even_an_otherwise_empty_network_policy() {
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut system = CaptureSystem::new(deadline);
    system.outcome = Some(Ok(CaptureOutcome::Restored(
        Restore::to(GenerationId::from_bytes([8; GenerationId::LENGTH])).with_network(None, false),
    )));
    let failure = capture_with(&mut system, &capture_devices(), deadline).unwrap_err();
    assert_eq!(failure.stage, CaptureStage::Capture);
    assert!(matches!(failure.cause, CaptureCause::Io(ref error)
        if error.kind() == io::ErrorKind::Unsupported && error.to_string().contains("network")));
    assert_eq!(
        failure.disposition,
        Disposition::MustEnd {
            status: status::TIME_REPAIR
        }
    );
    assert_eq!(system.calls.last(), Some(&"request"));
}

#[test]
fn an_unseeded_restore_must_end() {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut system = CaptureSystem::new(deadline);
    system.outcome = Some(Ok(CaptureOutcome::Restored(Restore::to(
        GenerationId::from_bytes([8; GenerationId::LENGTH]),
    ))));
    let failure = capture_with(&mut system, &capture_devices(), deadline).unwrap_err();
    assert_eq!(failure.stage, CaptureStage::Repair);
    assert_eq!(
        failure.disposition,
        Disposition::MustEnd {
            status: status::REPAIR_RESTORE
        }
    );
    assert!(matches!(failure.cause, CaptureCause::Repair(ref error)
        if matches!(error.cause(), RepairCause::NoSeed)));
    assert_eq!(system.calls.last(), Some(&"request"));
}

#[test]
fn a_request_failure_never_reports_that_the_guest_resumed() {
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut system = CaptureSystem::new(deadline);
    system.outcome = Some(Err(TimeError::StateUnavailable));
    let failure = capture_with(&mut system, &capture_devices(), deadline).unwrap_err();
    assert_eq!(failure.stage, CaptureStage::Capture);
    assert_eq!(
        failure.disposition,
        Disposition::MustEnd {
            status: status::TIME_REPAIR
        }
    );
}

#[test]
fn a_mount_refusal_never_prepares_or_requests_capture() {
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut system = CaptureSystem::new(deadline);
    system.table = b"1 1 0:2 / /root rw - overlay overlay rw\n".to_vec();
    let failure = capture_with(&mut system, &capture_devices(), deadline).unwrap_err();
    assert_eq!(failure.stage, CaptureStage::Mounts);
    assert!(
        matches!(failure.cause, CaptureCause::Mounted(ref mounted) if mounted.origin() == Origin::Overlay)
    );
    assert_eq!(failure.disposition, Disposition::Resumed);
    assert!(!system.calls.contains(&"prepare"));
}

/// Returns the line that the kernel writes for a mount of `filesystem` from `source` at
/// `mount_point`, on the device `device`, with the optional fields `optional`.
fn line(device: &str, mount_point: &str, optional: &str, filesystem: &str, source: &str) -> String {
    format!("36 25 {device} / {mount_point} rw,relatime{optional} - {filesystem} {source} rw")
}

#[test]
fn a_line_tells_the_device_mount_point_type_and_source_of_its_mount() {
    let text = line(
        "254:2",
        "/run/nvx/layers/p2",
        " shared:7 master:1",
        "ext4",
        "/dev/vda2",
    );
    assert_eq!(
        Line::parse(text.as_bytes()),
        Some(Line {
            device: DeviceNumber {
                major: 254,
                minor: 2
            },
            mount_point: PathBuf::from("/run/nvx/layers/p2"),
            filesystem: b"ext4".to_vec(),
            source: b"/dev/vda2".to_vec(),
        })
    );
    // Without optional fields or the file system's options.
    let parsed = Line::parse(b"1 1 0:2 / / rw - rootfs rootfs").unwrap();
    assert_eq!(parsed.device, DeviceNumber { major: 0, minor: 2 });
    assert_eq!(parsed.filesystem, b"rootfs");
    assert_eq!(parsed.source, b"rootfs");
    // A source that the mounter left empty, and file system options of any form.
    let parsed = Line::parse(b"36 25 0:50 / /mnt rw - tmpfs  rw  x").unwrap();
    assert_eq!(parsed.filesystem, b"tmpfs");
    assert_eq!(parsed.source, b"");
    assert_eq!(
        DeviceNumber {
            major: 259,
            minor: 0
        }
        .to_string(),
        "259:0"
    );
}

#[test]
fn escaped_fields_are_unescaped() {
    let text = line(
        "0:31",
        "/mnt/a\\040b\\011c\\012d\\134e",
        "",
        "virt\\134iofs",
        "tag\\040x",
    );
    let parsed = Line::parse(text.as_bytes()).unwrap();
    assert_eq!(parsed.mount_point, Path::new("/mnt/a b\tc\nd\\e"));
    assert_eq!(parsed.filesystem, b"virt\\iofs");
    assert_eq!(parsed.source, b"tag x");
    // A backslash that starts no escape stays, and so does one before a byte above 0o377.
    assert_eq!(unescape(b"a\\b\\04\\400\\377"), b"a\\b\\04\\400\xff");
}

#[test]
fn lines_of_another_form_are_refused() {
    for text in [
        "",
        "36 25 254:2 / /mnt rw - ext4",
        "36 25 254:2 / /mnt rw shared:1 ext4 /dev/vda rw",
        "36 25 254:2 / /mnt rw",
        "x 25 254:2 / /mnt rw - ext4 /dev/vda rw",
        "36 -1 254:2 / /mnt rw - ext4 /dev/vda rw",
        "36 25 254 / /mnt rw - ext4 /dev/vda rw",
        "36 25 254:x / /mnt rw - ext4 /dev/vda rw",
        "36 25 4294967296:0 / /mnt rw - ext4 /dev/vda rw",
        "36 25 +254:0 / /mnt rw - ext4 /dev/vda rw",
        "36 25  254:0 / /mnt rw - ext4 /dev/vda rw",
        "36 25 254:0 /  /mnt rw - ext4 /dev/vda rw",
        "36 25 254:0 / /mnt rw  shared:1 - ext4 /dev/vda rw",
        "36 25 254:0 / /mnt rw -  ext4 /dev/vda rw",
    ] {
        assert_eq!(Line::parse(text.as_bytes()), None, "{text:?}");
    }
}
