use super::*;
use crate::host::cli::store::tests::retirement::Fixture;
use std::fs;

#[test]
fn a_live_producer_with_an_existing_different_stdout_cannot_create_a_seal() {
    let fixture = Fixture::wrong_stdout();
    let locked = fixture.state.inspect_lock().unwrap();
    let process = fixture.process();
    let mut observation = CaptureObservation::new(&locked, &process).unwrap();
    observation.accepted = true;
    observation.send_time = Some(0);
    fixture.pending(std::time::Duration::ZERO);
    assert!(observation.pending().is_err());
    assert!(!process.has_exited().unwrap());
}

#[test]
fn an_uninspectable_live_producer_can_only_complete_after_its_verified_exit() {
    let mut fixture = Fixture::uninspectable();
    let locked = fixture.state.inspect_lock().unwrap();
    let process = fixture.process();
    let mut observation = CaptureObservation::new(&locked, &process).unwrap();
    observation.accepted = true;
    observation.send_time = Some(0);
    fixture.pending(std::time::Duration::ZERO);
    assert!(observation.pending().unwrap().is_none());
    assert!(!process.has_exited().unwrap());
    fixture.exit();
    assert!(observation.pending().unwrap().is_some());
}

#[test]
fn preexisting_report_is_retirement_not_a_new_observing_request() {
    let fixture = Fixture::new(false);
    fixture.pending(std::time::Duration::ZERO);
    let before = fs::read(fixture.state.path(StateFile::Outcome)).unwrap();
    let locked = fixture.state.inspect_lock().unwrap();
    let process = fixture.process();
    assert!(CaptureObservation::new(&locked, &process).is_err());
    assert!(!process.has_exited().unwrap());
    assert_eq!(
        fs::read(fixture.state.path(StateFile::Outcome)).unwrap(),
        before
    );
}

#[test]
fn adoption_requires_acceptance_and_own_send_clock_in_both_directions_and_equality() {
    for difference in [-1_i8, 0, 1] {
        let fixture = Fixture::new(false);
        let locked = fixture.state.inspect_lock().unwrap();
        let process = fixture.process();
        let mut observation = CaptureObservation::new(&locked, &process).unwrap();
        let report = fixture.report();
        let a_raw = report["a_raw_mono_ns"].as_u64().unwrap();
        observation.send_time = Some(match difference {
            -1 => a_raw + 1,
            0 => a_raw,
            _ => a_raw - 1,
        });
        fixture.write_report(&report);
        assert!(
            observation.pending().unwrap().is_none(),
            "unaccepted requests have no seal"
        );
        observation.accepted = true;
        let sealed = observation.pending();
        if difference < 0 {
            assert_eq!(sealed.unwrap_err().kind(), crate::ErrorKind::Exited);
        } else {
            let sealed = sealed.unwrap().unwrap();
            sealed
                .check(&fixture.saved.vm_dir, &observation.plan.context)
                .unwrap();
            let mut other = observation.plan.context.clone();
            other.cpu_profile = Some("another-launch".to_owned());
            assert!(sealed.check(&fixture.saved.vm_dir, &other).is_err());
        }
        assert!(!process.has_exited().unwrap());
    }
}

#[test]
fn no_observer_pidfd_uses_exit_completion_without_a_sealed_permit() {
    let fixture = Fixture::new(false);
    let locked = fixture.state.inspect_lock().unwrap();
    let process = fixture.process();
    let mut observation = CaptureObservation::new(&locked, &process).unwrap();
    observation.accepted = true;
    observation.send_time = Some(0);
    observation.exit = None;
    fixture.pending(std::time::Duration::ZERO);
    assert!(observation.pending().unwrap().is_none());
    assert!(!process.has_exited().unwrap());
}

#[test]
fn a_replaced_upper_cannot_create_a_seal() {
    let fixture = Fixture::new(false);
    let locked = fixture.state.inspect_lock().unwrap();
    let process = fixture.process();
    let mut observation = CaptureObservation::new(&locked, &process).unwrap();
    observation.accepted = true;
    observation.send_time = Some(0);
    let mut report = fixture.report();
    report["uppers"]["memory.bin"]["inode"] = serde_json::json!(u64::MAX);
    fixture.write_report(&report);
    assert!(observation.pending().is_err());
    assert!(!process.has_exited().unwrap());
}
