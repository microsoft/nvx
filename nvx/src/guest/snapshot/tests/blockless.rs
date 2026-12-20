use super::*;

#[test]
fn blockless_ram_resume_keeps_a_live_share_refusal_typed_and_rollback_safe() {
    for mounted in [false, true] {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut system = CaptureSystem::new(deadline);
        system.policy = ScratchPolicy::Paired;
        if mounted {
            system.table = b"2 1 0:44 / /run/nvx/shares rw - virtiofs microvm rw\n".to_vec();
        }
        let result = super::super::capture_with(
            &mut system,
            &capture_devices(),
            Disks::Workload {
                upper: WorkloadUpper::Ram,
            },
            RestoreMode::ResumeMachine,
            deadline,
            repair::live_system(),
        );
        if mounted {
            let failure = result.unwrap_err();
            assert_eq!(failure.stage, CaptureStage::Mounts);
            assert!(
                matches!(failure.cause, CaptureCause::Mounted(ref mount) if mount.origin() == Origin::Filesystem)
            );
            assert_eq!(failure.disposition, Disposition::Resumed);
            assert!(!system.calls.contains(&"prepare"));
            assert!(!system.calls.contains(&"request"));
            assert!(!system.calls.contains(&"release"));
        } else {
            assert_eq!(result.unwrap(), Captured::Continued);
            assert!(system.calls.contains(&"request"));
            assert_eq!(system.calls.last(), Some(&"release"));
        }
    }
}
