use super::*;
use crate::host::cli::store::StateFile;
use crate::host::cli::store::tests::retirement::Fixture;
use crate::host::platform;
use crate::host::snapshot::{KEY_FILE, OPENVMM_DIR};
use std::fs;

#[test]
fn malformed_pending_report_cannot_block_a_proven_exited_launch() {
    use crate::host::cli::sandbox::lock::LifecycleLock;

    for problem in ["policy", "teardown", "json", "oversize"] {
        let mut fixture = Fixture::new(true);
        let mut report = fixture.report();
        match problem {
            "policy" => report["network_policy"]["mode"] = serde_json::json!(false),
            "teardown" => report["teardown"]["vm_stopped"] = serde_json::json!(true),
            "json" => {}
            "oversize" => report["network_policy"]["mode"] = serde_json::json!("r".repeat(4096)),
            _ => unreachable!(),
        }
        fixture.write_report(&report);
        if problem == "json" {
            fs::write(fixture.state.path(StateFile::Outcome), b"{ truncated").unwrap();
        }
        let before = fs::read(fixture.state.path(StateFile::Outcome)).unwrap();
        let acquire = || LifecycleLock::acquire(fixture.state.dir(), 0.1, false);
        assert_eq!(
            acquire().err().unwrap().code(),
            Some(ErrorCode::VmmIndeterminate)
        );
        fixture.exit();
        assert_eq!(
            LifecycleLock::acquire(fixture.state.dir(), 0.1, false)
                .err()
                .unwrap()
                .code(),
            Some(ErrorCode::VmmIndeterminate),
            "an inherited log claim must still fence cleanup"
        );
        fixture.release_log();
        let lock = LifecycleLock::acquire(fixture.state.dir(), 0.1, false).unwrap();
        assert!(!lock.finish_retirement(Deadline::after(0.1)).unwrap());
        assert_eq!(
            fs::read(fixture.state.path(StateFile::Outcome)).unwrap(),
            before,
            "ignoring a report after exit does not rewrite it"
        );
        assert!(fixture.state.path(StateFile::CapturePlan).exists());
        lock.clear_runtime().unwrap();
        assert!(!fixture.state.path(StateFile::Runtime).exists());
        assert!(!fixture.state.path(StateFile::CapturePlan).exists());
    }
}

#[test]
fn malformed_pending_report_never_overrides_a_replaced_runtime() {
    let mut fixture = Fixture::new(false);
    let mut report = fixture.report();
    report["teardown"]["vm_stopped"] = serde_json::json!(true);
    fixture.write_report(&report);
    fixture.exit();
    let mut saved = fixture.saved.clone();
    saved.process.start_time = u64::MAX;
    fixture.change_runtime(&saved);
    let locked = fixture.state.inspect_lock().unwrap();
    assert!(locked.retiring_producer().is_err());
    assert!(fixture.state.path(StateFile::CapturePlan).exists());
}

#[test]
fn permission_denied_producer_is_wait_only_for_unprivileged_callers() {
    if nix::unistd::Uid::effective().is_root() {
        eprintln!("skipping unprivileged-only PermissionDenied regression under root");
        return;
    }
    let mut fixture = Fixture::non_dumpable();
    fixture.pending(Duration::from_secs(2));
    let locked = fixture.state.inspect_lock().unwrap();
    let process = fixture.process();
    let plan = locked.capture_plan().unwrap().unwrap();
    assert!(
        !plan
            .check_held_producer(&locked, &fixture.saved, &process)
            .unwrap()
    );
    let error = wait_pending(&locked, Deadline::after(0.03)).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::VmmIndeterminate));
    assert!(!process.has_exited().unwrap());
    assert!(fixture.state.path(StateFile::Runtime).exists());
    fixture.exit();
    assert!(
        !wait_pending(&locked, Deadline::after(1.0))
            .unwrap()
            .unwrap()
            .forced
    );
}

#[test]
fn an_existing_different_stdout_fails_closed_without_signalling() {
    let fixture = Fixture::wrong_stdout();
    fixture.pending(Duration::from_secs(2));
    let locked = fixture.state.inspect_lock().unwrap();
    let error = wait_pending(&locked, Deadline::after(0.03)).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::VmmIndeterminate));
    assert!(
        error
            .message()
            .unwrap()
            .contains("does not hold the original launch log")
    );
    assert!(!fixture.process().has_exited().unwrap());
    assert!(fixture.state.path(StateFile::Runtime).exists());
}

#[test]
fn an_uninspectable_retiring_producer_is_waited_but_never_signalled() {
    let mut fixture = Fixture::uninspectable();
    fixture.pending(Duration::from_secs(2));
    let locked = fixture.state.inspect_lock().unwrap();
    let error = wait_pending(&locked, Deadline::after(0.03)).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::VmmIndeterminate));
    assert!(!fixture.process().has_exited().unwrap());
    assert!(fixture.state.path(StateFile::Runtime).exists());
    fixture.exit();
    assert!(
        !wait_pending(&locked, Deadline::after(1.0))
            .unwrap()
            .unwrap()
            .forced
    );
}

#[test]
fn no_retiring_record_means_no_wait_or_signal_even_with_an_exhausted_budget() {
    let fixture = Fixture::new(false);
    let locked = fixture.state.inspect_lock().unwrap();
    assert!(
        wait_pending(&locked, Deadline::after(0.0))
            .unwrap()
            .is_none()
    );
    assert!(!fixture.process().has_exited().unwrap());
}

#[test]
fn acknowledgement_age_does_not_restart_the_grace_or_accept_a_future_clock() {
    assert_eq!(
        remaining_grace(128, 100, 100).unwrap(),
        Duration::from_secs(1)
    );
    assert_eq!(
        remaining_grace(128, 100, 500_000_100).unwrap(),
        Duration::from_millis(500)
    );
    assert_eq!(
        remaining_grace(128, 100, 2_000_000_100).unwrap(),
        Duration::ZERO
    );
    assert_eq!(
        remaining_grace(30 * 1024, 100, 2_200_000_100).unwrap(),
        Duration::from_millis(5300)
    );
    assert_eq!(
        remaining_grace(30 * 1024, 100, 8_000_000_100).unwrap(),
        Duration::ZERO
    );
    assert!(remaining_grace(128, 101, 100).is_err());
}

#[test]
fn an_aged_seal_forces_only_its_producer_and_keeps_ownership_and_report_intact() {
    let fixture = Fixture::new(false);
    fixture.pending(Duration::from_secs(2));
    let plan = fs::read(fixture.state.path(StateFile::CapturePlan)).unwrap();
    let report = fs::read(fixture.state.path(StateFile::Outcome)).unwrap();
    let memory = fixture
        .state
        .dir()
        .join(crate::host::snapshot::WORKLOAD_CAPTURE_DIR)
        .join("memory.bin");
    let identity = platform::file_identity(&memory).unwrap();
    let locked = fixture.state.inspect_lock().unwrap();
    let retired = wait_pending(&locked, Deadline::after(2.0))
        .unwrap()
        .unwrap();
    assert!(retired.forced);
    assert!(matches!(
        Process::open(&fixture.saved.process).unwrap(),
        Opened::Exited(_)
    ));
    assert_eq!(
        fs::read(fixture.state.path(StateFile::CapturePlan)).unwrap(),
        plan
    );
    assert_eq!(
        fs::read(fixture.state.path(StateFile::Outcome)).unwrap(),
        report
    );
    assert_eq!(platform::file_identity(&memory).unwrap(), identity);
    assert!(fixture.state.path(StateFile::Runtime).exists());
}

#[test]
fn caller_budget_expiry_never_forces_or_deletes_even_after_the_grace() {
    for (age, budget) in [(Duration::ZERO, 0.02), (Duration::from_secs(2), 0.0)] {
        let fixture = Fixture::new(false);
        fixture.pending(age);
        let plan = fs::read(fixture.state.path(StateFile::CapturePlan)).unwrap();
        let report = fs::read(fixture.state.path(StateFile::Outcome)).unwrap();
        let locked = fixture.state.inspect_lock().unwrap();
        let error = wait_pending(&locked, Deadline::after(budget)).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::VmmIndeterminate));
        assert!(!fixture.process().has_exited().unwrap());
        assert_eq!(
            fs::read(fixture.state.path(StateFile::CapturePlan)).unwrap(),
            plan
        );
        assert_eq!(
            fs::read(fixture.state.path(StateFile::Outcome)).unwrap(),
            report
        );
        assert!(fixture.state.path(StateFile::Runtime).exists());
    }
}

#[test]
fn an_exited_producer_is_not_signalled_again_and_its_inherited_log_still_fences_exit() {
    let mut fixture = Fixture::new(true);
    fixture.pending(Duration::from_secs(2));
    fixture.exit();
    let locked = fixture.state.inspect_lock().unwrap();
    let error = wait_pending(&locked, Deadline::after(0.02)).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::VmmIndeterminate));
    assert!(fixture.state.path(StateFile::CapturePlan).exists());
    assert!(fixture.state.path(StateFile::Runtime).exists());
    fixture.release_log();
    let retired = wait_pending(&locked, Deadline::after(1.0))
        .unwrap()
        .unwrap();
    assert!(!retired.forced);
    assert!(
        !wait_pending(&locked, Deadline::after(1.0))
            .unwrap()
            .unwrap()
            .forced
    );
}

#[test]
fn exec_refuses_a_retiring_producer_without_waiting_or_killing() {
    let fixture = Fixture::new(false);
    fixture.retiring(Duration::from_secs(2));
    let arguments = [
        "exec".to_owned(),
        format!("--state-dir={}", fixture.state.dir().display()),
        "--timeout=0.2".to_owned(),
        "/bin/true".to_owned(),
    ];
    let options = crate::host::cli::sandbox::parse(&arguments).unwrap().0;
    let error = crate::host::cli::sandbox::run(None, options).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::SandboxExited));
    assert!(error.message().unwrap().contains("retiring"));
    assert!(!fixture.process().has_exited().unwrap());
    assert!(fixture.state.path(StateFile::CapturePlan).exists());
}

#[test]
fn restore_gate_verifies_exit_without_recovery_or_any_producer_cleanup() {
    let fixture = Fixture::new(false);
    fixture.retiring(Duration::from_secs(2));
    let snapshot = fixture.published();
    let plan = fs::read(fixture.state.path(StateFile::CapturePlan)).unwrap();
    let runtime = fs::read(fixture.state.path(StateFile::Runtime)).unwrap();
    let memory = snapshot.dir.join(OPENVMM_DIR).join("memory.bin");
    let identity = platform::file_identity(&memory).unwrap();
    let gate = gate_snapshot(&snapshot, Deadline::after(2.0))
        .unwrap()
        .unwrap();
    assert!(matches!(
        Process::open(&fixture.saved.process).unwrap(),
        Opened::Exited(_)
    ));
    assert_eq!(
        fs::read(fixture.state.path(StateFile::CapturePlan)).unwrap(),
        plan
    );
    assert_eq!(
        fs::read(fixture.state.path(StateFile::Runtime)).unwrap(),
        runtime
    );
    assert!(fixture.state.path(StateFile::Config).exists());
    assert_eq!(platform::file_identity(&memory).unwrap(), identity);
    revalidate(&snapshot, Some(&gate)).unwrap();
}

#[test]
fn invalid_missing_and_busy_producer_states_fail_while_live_but_not_after_exit() {
    for failure in ["invalid", "missing", "busy"] {
        let mut fixture = Fixture::new(false);
        fixture.retiring(Duration::from_secs(2));
        let snapshot = fixture.published();
        let busy = match failure {
            "invalid" => {
                let mut saved = fixture.saved.clone();
                saved.process.start_time = u64::MAX;
                fixture.change_runtime(&saved);
                None
            }
            "missing" => {
                fs::rename(
                    fixture.state.dir(),
                    fixture.root.path().join("retained-state"),
                )
                .unwrap();
                None
            }
            "busy" => Some(fixture.state.inspect_lock().unwrap()),
            _ => unreachable!(),
        };
        let error = gate_snapshot(&snapshot, Deadline::after(0.02)).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::VmmIndeterminate), "{failure}");
        assert!(!fixture.process().has_exited().unwrap(), "{failure}");
        fixture.exit();
        gate_snapshot(&snapshot, Deadline::after(0.0)).unwrap();
        assert!(snapshot.dir.join(OPENVMM_DIR).join("memory.bin").exists());
        drop(busy);
    }
}

#[test]
fn a_different_successor_artifact_never_grants_force_authority() {
    let mut fixture = Fixture::new(false);
    fixture.retiring(Duration::from_secs(2));
    let snapshot = fixture.published();
    let locked = fixture.state.inspect_lock().unwrap();
    let mut context = locked.capture_plan().unwrap().unwrap().context;
    drop(locked);
    let crate::host::config::DiskCapture::Live { artifact_id, .. } = &mut context.capture.disks
    else {
        unreachable!();
    };
    *artifact_id = WorkloadArtifactId::from_bytes([0x47; 16]).unwrap();
    fixture
        .snapshot
        .preflight_state(&context, crate::host::snapshot::HostTime::now().unwrap());
    let changed = StoredSnapshot::open(&snapshot.dir).unwrap();
    assert!(
        gate_snapshot(&changed, Deadline::after(0.1))
            .unwrap_err()
            .message()
            .unwrap()
            .contains("do not match")
    );
    assert!(!fixture.process().has_exited().unwrap());
}

#[test]
fn a_clone_restart_gates_the_producer_before_trying_its_own_state_lock() {
    use crate::host::cli::sandbox::state::{Config, SourceMode};
    use crate::host::cli::snapshots::Name;

    let fixture = Fixture::new(false);
    fixture.retiring(Duration::from_secs(2));
    let snapshot = fixture.published();
    let store_path = fixture.root.path().join("store");
    let store = Store::create(&store_path).unwrap();
    let name = Name::try_from("B".to_owned()).unwrap();
    let named = store.lock(&name, Deadline::after(1.0)).unwrap();
    let staged = named.stage().unwrap();
    for name in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
        fs::rename(snapshot.dir.join(name), staged.dir().join(name)).unwrap();
    }
    let published = named.publish(staged).unwrap();
    drop(named);
    let source = Source {
        store: store_path,
        snapshot: name,
        mode: SourceMode::Workload {
            snapshot_id: published.key().workload().unwrap().artifact_id,
        },
    };
    let record = Config::restored_workload(&published.into_clone().unwrap(), &source, "kvm")
        .unwrap()
        .serialize()
        .unwrap();
    let target = StateDir::create(&fixture.root.path().join("target")).unwrap();
    platform::write_private(&target.path(StateFile::Config), record.as_bytes()).unwrap();
    let target_lock = target.inspect_lock().unwrap();
    let error = super::super::start(
        target.dir().to_str().unwrap(),
        &crate::host::cli::sandbox::Artifacts { root: None },
        0.1,
        false,
    )
    .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::SandboxBusy));
    assert!(matches!(
        Process::open(&fixture.saved.process).unwrap(),
        Opened::Exited(_)
    ));
    assert!(fixture.state.path(StateFile::CapturePlan).exists());
    drop(target_lock);
}
