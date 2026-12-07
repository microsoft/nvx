use super::*;
use crate::host::cli::sandbox::checkpoint::{CaptureFailure, tests::Fixture};

#[test]
fn sealed_owned_capture_unlinks_only_matched_uppers_before_staging_and_retires_rest_after_exit() {
    for ram in [true, false] {
        let fixture = Fixture::owned(ram, "sealed");
        run_with(
            fixture.saved.vm_dir.path().to_str().unwrap(),
            fixture.root.path().join("store").to_str().unwrap(),
            &Name::try_from("B".to_owned()).unwrap(),
            &Artifacts {
                root: fixture.root.path().to_str(),
            },
            2.0,
            (request_and_wait, |state, stage| {
                let source = state.dir().join("openvmm");
                assert!(!source.join("memory.bin").exists());
                assert!(!source.join("scratch.img").exists());
                for name in ["manifest.bin", "state.bin", "resume.claim"] {
                    assert!(source.join(name).exists(), "{name} stays exit-only");
                }
                assert!(
                    state
                        .dir()
                        .join(transfer::SOURCE)
                        .join(crate::host::snapshot::KEY_FILE)
                        .exists()
                );
                assert!(state.dir().join(transfer::RECORD).exists());
                assert_eq!(fs::read_dir(stage).unwrap().count(), 0);
                check_links(&StoredSnapshot::open(&state.dir().join("capture"))?)?;
                Ok(())
            }),
        )
        .unwrap();
        assert!(fixture.live());
        let before = fs::read(fixture.saved.vm_dir.path().join("outcome.json")).unwrap();
        let lock = LifecycleLock::acquire(fixture.saved.vm_dir.path(), 2.0, false).unwrap();
        assert!(lock.finish_retirement(Deadline::after(2.0)).unwrap());
        assert!(!fixture.live());
        assert!(!fixture.saved.vm_dir.path().join("openvmm").exists());
        assert!(!fixture.saved.vm_dir.path().join(transfer::SOURCE).exists());
        assert!(fixture.saved.vm_dir.path().join(transfer::RECORD).exists());
        let successor = StoredSnapshot::open(
            &fixture
                .root
                .path()
                .join("store")
                .join("snapshots")
                .join("42"),
        )
        .unwrap();
        check_links(&successor).unwrap();
        assert_eq!(
            fs::read(fixture.saved.vm_dir.path().join("outcome.json")).unwrap(),
            before
        );
    }
}

#[test]
fn sealed_publication_failure_waits_for_exit_then_runs_cleanup_only() {
    let fixture = Fixture::owned(false, "sealed");
    let error = run_with(
        fixture.saved.vm_dir.path().to_str().unwrap(),
        fixture.root.path().join("store").to_str().unwrap(),
        &Name::try_from("B".to_owned()).unwrap(),
        &Artifacts {
            root: fixture.root.path().to_str(),
        },
        2.0,
        (request_and_wait, |_, _| {
            Err(Exit::error(
                ErrorCode::Io,
                "injected post-ack staging failure",
            ))
        }),
    )
    .unwrap_err();
    assert!(error.to_string().contains("continuation was lost"));
    assert!(!fixture.live());
    assert!(
        !fixture
            .root
            .path()
            .join("store")
            .join("snapshots")
            .join("42")
            .exists()
    );
    assert!(!fixture.saved.vm_dir.path().join("openvmm").exists());
    assert!(fixture.saved.vm_dir.path().join(transfer::RECORD).exists());
}

#[test]
fn exhausted_post_ack_budget_retains_runtime_claim_and_unpublished_output() {
    let fixture = Fixture::owned(false, "sealed");
    let reached = std::cell::Cell::new(false);
    let error = run_with(
        fixture.saved.vm_dir.path().to_str().unwrap(),
        fixture.root.path().join("store").to_str().unwrap(),
        &Name::try_from("B".to_owned()).unwrap(),
        &Artifacts {
            root: fixture.root.path().to_str(),
        },
        1.0,
        (request_and_wait, |_, _| {
            reached.set(true);
            std::thread::sleep(std::time::Duration::from_millis(1100));
            Err(Exit::error(
                ErrorCode::Io,
                "injected post-ack failure past budget",
            ))
        }),
    )
    .unwrap_err();
    assert!(
        reached.get(),
        "the failure must be after acknowledgement and upper unlinking"
    );
    assert_eq!(error.code(), Some(ErrorCode::VmmIndeterminate));
    assert!(fixture.live());
    assert!(
        fixture
            .saved
            .vm_dir
            .path()
            .join("openvmm")
            .join("resume.claim")
            .exists()
    );
    assert!(
        fixture
            .saved
            .vm_dir
            .path()
            .join(StateFile::Runtime.name())
            .exists()
    );
    assert!(fixture.saved.vm_dir.path().join("capture").exists());
    assert!(fixture.saved.vm_dir.path().join(transfer::RECORD).exists());
    assert!(
        !fixture
            .root
            .path()
            .join("store")
            .join("snapshots")
            .join("42")
            .exists()
    );
}

#[test]
fn source_identity_substitution_cannot_use_the_observing_unlink_exception() {
    let fixture = Fixture::owned(false, "sealed");
    let source = fixture.saved.vm_dir.path().join("openvmm");
    let error = run_with(
        fixture.saved.vm_dir.path().to_str().unwrap(),
        fixture.root.path().join("store").to_str().unwrap(),
        &Name::try_from("B".to_owned()).unwrap(),
        &Artifacts {
            root: fixture.root.path().to_str(),
        },
        2.0,
        (
            |state, endpoint, capability, process, deadline| {
                let proof = request_and_wait(state, endpoint, capability, process, deadline)?;
                fs::rename(
                    source.join("memory.bin"),
                    source.join("original-memory.bin"),
                )
                .unwrap();
                crate::host::platform::write_private(&source.join("memory.bin"), b"foreign upper")
                    .unwrap();
                Ok(proof)
            },
            |_, _| panic!("a substituted source must not reach staging"),
        ),
    )
    .unwrap_err();
    assert!(error.to_string().contains("lost"));
    assert_eq!(
        fs::read(source.join("memory.bin")).unwrap(),
        b"foreign upper"
    );
    assert!(
        !fixture
            .root
            .path()
            .join("store")
            .join("snapshots")
            .join("42")
            .exists()
    );
    assert!(fixture.saved.vm_dir.path().join(transfer::RECORD).exists());
}

#[test]
fn named_durability_survives_failed_retiring_bookkeeping_and_report_finds_encoded_name() {
    let fixture = Fixture::owned(false, "sealed");
    let plan_path = fixture
        .saved
        .vm_dir
        .path()
        .join(StateFile::CapturePlan.name());
    let saved_plan = fixture.saved.vm_dir.path().join("saved-capture-plan");
    let error = run_with(
        fixture.saved.vm_dir.path().to_str().unwrap(),
        fixture.root.path().join("store").to_str().unwrap(),
        &Name::try_from("B".to_owned()).unwrap(),
        &Artifacts {
            root: fixture.root.path().to_str(),
        },
        2.0,
        (request_and_wait, |_, _| {
            fs::rename(&plan_path, &saved_plan).unwrap();
            fs::create_dir(&plan_path).unwrap();
            Ok(())
        }),
    )
    .unwrap_err();
    assert!(error.to_string().contains("was published"));
    assert!(fixture.live());
    let snapshot = fixture
        .root
        .path()
        .join("store")
        .join("snapshots")
        .join("42");
    check_links(&StoredSnapshot::open(&snapshot).unwrap()).unwrap();
    fs::remove_dir(&plan_path).unwrap();
    fs::rename(&saved_plan, &plan_path).unwrap();
    let lock = LifecycleLock::acquire(fixture.saved.vm_dir.path(), 2.0, false).unwrap();
    assert!(lock.finish_retirement(Deadline::after(2.0)).unwrap());
    assert!(!fixture.live());
    check_links(&StoredSnapshot::open(&snapshot).unwrap()).unwrap();
    assert!(fixture.saved.vm_dir.path().join(transfer::RECORD).exists());
}

fn checkpoint(
    fixture: &Fixture,
    request: impl FnOnce(
        &LockedState,
        &str,
        &[u8; crate::protocol::CAPABILITY_LEN],
        &Process,
        Deadline,
    ) -> CaptureResult,
) -> Result {
    run_with(
        fixture.saved.vm_dir.path().to_str().unwrap(),
        fixture.root.path().join("store").to_str().unwrap(),
        &Name::try_from("B".to_owned()).unwrap(),
        &Artifacts {
            root: fixture.root.path().to_str(),
        },
        2.0,
        (request, |state, stage| {
            if let Some(record) = transfer::anchor(state)? {
                assert!(!state.dir().join(transfer::SOURCE).exists());
                assert!(!state.dir().join("openvmm").exists());
                assert!(state.dir().join("restore-transfer.json").exists());
                assert!(record.source().store.join("transfers/41.json").exists());
                assert_eq!(fs::read_dir(stage).unwrap().count(), 0);
                check_links(&StoredSnapshot::open(&state.dir().join("capture"))?)?;
            }
            Ok(())
        }),
    )
}

#[test]
fn instance_checkpoint_reserves_empty_output_and_store_staging_before_guest_contact() {
    for ram in [true, false] {
        let fixture = Fixture::instance(ram, "publish");
        checkpoint(
            &fixture,
            |state, endpoint, capability, process, deadline| {
                let plan: serde_json::Value = serde_json::from_slice(
                    &fs::read(fixture.saved.vm_dir.path().join("capture-plan.json")).unwrap(),
                )
                .unwrap();
                let staging = plan["publication"]["staging"].as_str().unwrap();
                let staged = fixture.root.path().join("store/staging").join(staging);
                assert!(staged.is_dir());
                assert_eq!(fs::read_dir(staged).unwrap().count(), 0);
                assert!(plan["publication"]["owned"].is_object());
                let output = fixture.saved.vm_dir.path().join("capture");
                assert_eq!(fs::read(output.join("key.bin")).unwrap().len(), 0);
                assert_eq!(fs::read(output.join("snapshot.json")).unwrap().len(), 0);
                request_and_wait(state, endpoint, capability, process, deadline)
            },
        )
        .unwrap();
        assert!(!fixture.live());
        let artifact = fixture.root.path().join("store/snapshots/42");
        assert_eq!(
            StoredSnapshot::open(&artifact).unwrap().key().tier(),
            SnapshotTier::InstanceCheckpoint
        );
    }
}

#[test]
fn cold_instance_alias_is_retired_before_named_publication() {
    let fixture = Fixture::instance(true, "alias");
    checkpoint(&fixture, request_and_wait).unwrap();
    assert!(
        !fixture
            .saved
            .vm_dir
            .path()
            .join(".openvmm-microvm-memory-Ab3xY9")
            .exists()
    );
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        fs::metadata(
            fixture
                .root
                .path()
                .join("store/snapshots/42/openvmm/memory.bin")
        )
        .unwrap()
        .nlink(),
        1
    );
}

#[test]
fn instance_busy_and_usable_rollback_cancel_only_empty_reservations_and_keep_exec_usable() {
    for owned in [false, true] {
        for ram in [true, false] {
            for behavior in ["busy", "rollback"] {
                let fixture = if owned {
                    Fixture::owned(ram, behavior)
                } else {
                    Fixture::instance(ram, behavior)
                };
                assert!(checkpoint(&fixture, request_and_wait).is_err());
                assert!(fixture.live());
                fixture.ping();
                assert!(!fixture.saved.vm_dir.path().join("capture").exists());
                assert_eq!(
                    fs::read_dir(fixture.root.path().join("store/staging"))
                        .unwrap()
                        .count(),
                    0
                );
                let plan: serde_json::Value = serde_json::from_slice(
                    &fs::read(fixture.saved.vm_dir.path().join("capture-plan.json")).unwrap(),
                )
                .unwrap();
                assert!(plan["publication"].is_null());
                if owned {
                    use std::os::unix::fs::MetadataExt;
                    assert_eq!(
                        fs::metadata(fixture.saved.vm_dir.path().join("openvmm/memory.bin"))
                            .unwrap()
                            .nlink(),
                        1
                    );
                    assert!(fixture.root.path().join("store/transfers/41.json").exists());
                }
            }
        }
    }
}

#[test]
fn instance_lost_observation_never_takes_the_workload_start_late_exit_publication_fallback() {
    let fixture = Fixture::instance(false, "publish");
    let error = checkpoint(
        &fixture,
        |state, endpoint, capability, process, deadline| {
            request_and_wait(state, endpoint, capability, process, deadline).unwrap();
            Err(CaptureFailure {
                conclusive: false,
                accepted: true,
                error: Exit::error(
                    ErrorCode::VmmIndeterminate,
                    "observation abandoned before the late exit was checked",
                ),
            })
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("instance continuation was lost"));
    assert!(!fixture.root.path().join("store/snapshots/42").exists());
    assert!(!fixture.saved.vm_dir.path().join("openvmm-capture").exists());
    assert!(!fixture.saved.vm_dir.path().join("capture").exists());
}

#[test]
fn a_substituted_reserved_staging_directory_is_retained_and_never_receives_checkpoint_data() {
    let fixture = Fixture::instance(true, "publish");
    let foreign = fixture.root.path().join("foreign");
    let error = checkpoint(
        &fixture,
        |state, endpoint, capability, process, deadline| {
            let plan: serde_json::Value = serde_json::from_slice(
                &fs::read(fixture.saved.vm_dir.path().join("capture-plan.json")).unwrap(),
            )
            .unwrap();
            let staged = fixture
                .root
                .path()
                .join("store/staging")
                .join(plan["publication"]["staging"].as_str().unwrap());
            fs::rename(&staged, &foreign).unwrap();
            crate::host::vm::create_private_dir(&staged).unwrap();
            fs::write(staged.join("foreign"), b"keep").unwrap();
            request_and_wait(state, endpoint, capability, process, deadline)
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("lost"));
    assert!(!fixture.root.path().join("store/snapshots/42").exists());
    assert!(foreign.is_dir());
    let staging = fs::read_dir(fixture.root.path().join("store/staging"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(fs::read(staging.join("foreign")).unwrap(), b"keep");
    assert!(!staging.join("openvmm").exists());
}

#[test]
fn owned_checkpoint_retires_a_before_the_first_staging_entry_and_keeps_its_receipt() {
    use std::os::unix::fs::MetadataExt;
    for ram in [true, false] {
        let fixture = Fixture::owned(ram, "publish");
        let state = fixture.saved.vm_dir.path();
        let ram_inode = fs::metadata(state.join("openvmm/memory.bin"))
            .unwrap()
            .ino();
        let trace = crate::host::platform::durability::SyncTrace::start();
        checkpoint(&fixture, request_and_wait).unwrap();
        let retirement = trace
            .finish()
            .into_iter()
            .filter(|sample| sample.phase == "retire-source")
            .collect::<Vec<_>>();
        eprintln!(
            "owned-retirement-syncs ram={ram}: {}",
            serde_json::to_string(&retirement).unwrap()
        );
        let raw = fixture.root.path().join("store/snapshots/42/openvmm");
        assert_eq!(
            fs::metadata(raw.join("memory.bin")).unwrap().ino(),
            ram_inode
        );
        assert_eq!(fs::metadata(raw.join("memory.bin")).unwrap().nlink(), 1);
        if !ram {
            assert_eq!(fs::metadata(raw.join("scratch.img")).unwrap().nlink(), 1);
        }
        assert!(!state.join("openvmm").exists());
        assert!(!state.join(transfer::SOURCE).exists());
        assert!(state.join("restore-transfer.json").exists());
        assert!(fixture.root.path().join("store/transfers/41.json").exists());
        assert!(!state.join("capture-plan.json").exists());
        assert!(!state.join("runtime.json").exists());
    }
}

#[test]
fn owned_checkpoint_requires_its_receipt_and_original_plan_before_guest_contact() {
    for receipt in [true, false] {
        let fixture = Fixture::owned(false, "publish");
        if receipt {
            fs::remove_file(fixture.root.path().join("store/transfers/41.json")).unwrap();
        } else {
            let mut lock = LifecycleLock::acquire(fixture.saved.vm_dir.path(), 2.0, false).unwrap();
            let mut plan = lock.locked().capture_plan().unwrap().unwrap();
            plan.transaction = Some(crate::host::snapshot::StorageGenerationId::random().unwrap());
            lock.locked().write_capture_plan(&plan).unwrap();
        }
        assert!(
            checkpoint(&fixture, |_, _, _, _, _| panic!(
                "unowned capture contacted guest"
            ))
            .is_err()
        );
        assert!(fixture.requests().is_empty());
        assert!(fixture.live());
    }
}

#[test]
fn start_reports_a_live_owned_instance_as_running_without_starting_again() {
    let fixture = Fixture::owned(true, "publish");
    let error = crate::host::cli::sandbox::lifecycle::start(
        fixture.saved.vm_dir.path().to_str().unwrap(),
        &Artifacts {
            root: fixture.root.path().to_str(),
        },
        2.0,
        false,
    )
    .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::SandboxRunning));
    assert!(error.to_string().contains("already running"));
    assert!(fixture.live());
    assert!(fixture.requests().is_empty());
}

fn cleanup_assertions(fixture: &Fixture) {
    let state = fixture.saved.vm_dir.path();
    for name in [
        "openvmm",
        transfer::SOURCE,
        "openvmm-capture",
        "capture",
        "capture-plan.json",
    ] {
        assert!(!state.join(name).exists(), "retained {name}");
    }
    assert!(state.join("restore-transfer.json").exists());
    assert!(fixture.root.path().join("store/transfers/41.json").exists());
    assert!(!fixture.root.path().join("store/snapshots/42").exists());
    assert_eq!(
        fs::read_dir(fixture.root.path().join("store/staging"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn owned_lost_observation_after_exit_discards_a_b_and_the_store_reservation() {
    for ram in [true, false] {
        let fixture = Fixture::owned(ram, "publish");
        let error = checkpoint(
            &fixture,
            |state, endpoint, capability, process, deadline| {
                request_and_wait(state, endpoint, capability, process, deadline).unwrap();
                Err(CaptureFailure {
                    conclusive: false,
                    accepted: true,
                    error: Exit::error(ErrorCode::VmmIndeterminate, "lost owned observation"),
                })
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("instance continuation was lost"));
        cleanup_assertions(&fixture);
    }
}

#[test]
fn owned_indeterminate_capture_discards_a_later_commit_during_lifecycle_cleanup() {
    for ram in [true, false] {
        let fixture = Fixture::owned(ram, "publish");
        let error = checkpoint(&fixture, |_, _, _, _, _| {
            Err(CaptureFailure {
                conclusive: false,
                accepted: false,
                error: Exit::error(ErrorCode::VmmIndeterminate, "unobserved owned capture"),
            })
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("a later commit/exit will be discarded")
        );
        assert!(fixture.live());
        let mut lock = LifecycleLock::acquire(fixture.saved.vm_dir.path(), 2.0, false).unwrap();
        assert!(
            lock.locked()
                .capture_plan()
                .unwrap()
                .unwrap()
                .publication
                .unwrap()
                .owned
                .unwrap()
                .abandoned
        );
        drop(lock);
        let crate::host::process::Opened::Running(process) =
            Process::open(&fixture.saved.process).unwrap()
        else {
            panic!("fake exited before late capture");
        };
        request_and_wait(
            &crate::host::cli::store::StateDir::open(fixture.saved.vm_dir.path())
                .unwrap()
                .inspect_lock()
                .unwrap(),
            &fixture.saved.endpoint,
            &fixture.saved.capability,
            &process,
            Deadline::after(2.0),
        )
        .unwrap();
        let lock = LifecycleLock::acquire(fixture.saved.vm_dir.path(), 2.0, false).unwrap();
        lock.clear_runtime().unwrap();
        cleanup_assertions(&fixture);
    }
}

fn captured_owned(fixture: &Fixture) -> (LifecycleLock, transfer::Transfer, std::path::PathBuf) {
    let mut lock = LifecycleLock::acquire(fixture.saved.vm_dir.path(), 2.0, false).unwrap();
    let record = transfer::anchor(lock.locked()).unwrap().unwrap();
    record.require_reservation().unwrap();
    let mut plan = lock.locked().capture_plan().unwrap().unwrap();
    let store = Store::open(&fixture.root.path().join("store")).unwrap();
    let named = store
        .lock(
            &Name::try_from("B".to_owned()).unwrap(),
            Deadline::after(2.0),
        )
        .unwrap();
    named.require_absent().unwrap();
    let staging = named.reserve_staging().unwrap();
    let staged = named.stage_reserved(&staging).unwrap();
    let output = InstanceOutput::reserve(&fixture.saved.vm_dir).unwrap();
    plan.publication = Some(CapturePublication {
        store: fixture.root.path().join("store"),
        name: Name::try_from("B".to_owned()).unwrap(),
        staging,
        owned: Some(CaptureOwnership {
            staging: crate::host::platform::file_identity(staged.dir()).unwrap(),
            output: output.identity(),
            abandoned: false,
        }),
    });
    lock.locked().write_capture_plan(&plan).unwrap();
    let crate::host::process::Opened::Running(process) =
        Process::open(&fixture.saved.process).unwrap()
    else {
        panic!("fake exited before capture");
    };
    let exited = request_and_wait(
        lock.locked(),
        &fixture.saved.endpoint,
        &fixture.saved.capability,
        &process,
        Deadline::after(2.0),
    )
    .unwrap();
    let CaptureProof::Exited(exited) = exited else {
        panic!("the exit-only fake unexpectedly sealed");
    };
    finish_instance_capture(&fixture.saved.vm_dir, &plan.context, &exited, output).unwrap();
    drop(named);
    (lock, record, fixture.saved.vm_dir.path().join("capture"))
}

fn staging(lock: &mut LifecycleLock) -> std::path::PathBuf {
    let publication = lock
        .locked()
        .capture_plan()
        .unwrap()
        .unwrap()
        .publication
        .unwrap();
    publication
        .store
        .join("staging")
        .join(publication.staging.as_str())
}

#[test]
fn committed_instance_with_invalid_output_is_lost_without_promotion_or_retry() {
    for ram in [true, false] {
        let fixture = Fixture::owned(ram, "publish");
        let error = checkpoint(
            &fixture,
            |state, endpoint, capability, process, deadline| {
                let exited =
                    request_and_wait(state, endpoint, capability, process, deadline).unwrap();
                fs::write(
                    fixture
                        .saved
                        .vm_dir
                        .path()
                        .join("openvmm-capture/manifest.bin"),
                    b"bad",
                )
                .unwrap();
                Ok(exited)
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("instance continuation was lost"));
        cleanup_assertions(&fixture);
        let start = crate::host::cli::sandbox::lifecycle::start(
            fixture.saved.vm_dir.path().to_str().unwrap(),
            &Artifacts {
                root: fixture.root.path().to_str(),
            },
            2.0,
            false,
        )
        .unwrap_err();
        assert!(start.to_string().contains("spent"));
    }
}

#[test]
fn loss_between_owned_retirement_and_staging_never_rolls_forward() {
    for ram in [true, false] {
        let fixture = Fixture::owned(ram, "publish");
        let error = run_with(
            fixture.saved.vm_dir.path().to_str().unwrap(),
            fixture.root.path().join("store").to_str().unwrap(),
            &Name::try_from("B".to_owned()).unwrap(),
            &Artifacts {
                root: fixture.root.path().to_str(),
            },
            2.0,
            (request_and_wait, |state, staged| {
                assert!(!state.dir().join("openvmm").exists());
                assert!(!state.dir().join(transfer::SOURCE).exists());
                assert_eq!(fs::read_dir(staged).unwrap().count(), 0);
                Err(Exit::error(
                    ErrorCode::Io,
                    "injected retire-to-publish loss",
                ))
            }),
        )
        .unwrap_err();
        assert!(error.to_string().contains("instance continuation was lost"));
        cleanup_assertions(&fixture);
    }
}

#[test]
fn renamed_instance_with_failed_parent_sync_keeps_the_possible_final_name() {
    for ram in [true, false] {
        for ordinal in [3, 4] {
            let fixture = Fixture::owned(ram, "publish");
            let fault =
                crate::host::platform::durability::tests::FailSync::at("instance-publish", ordinal);
            let error = checkpoint(&fixture, request_and_wait).unwrap_err();
            drop(fault);
            assert_eq!(error.code(), Some(ErrorCode::VmmIndeterminate));
            assert!(error.to_string().contains("durability is uncertain"));
            let path = fixture.root.path().join("store/snapshots/42");
            check_links(&StoredSnapshot::open(&path).unwrap()).unwrap();
            assert!(!fixture.saved.vm_dir.path().join("openvmm").exists());
            assert!(fixture.root.path().join("store/transfers/41.json").exists());
            let lock = LifecycleLock::acquire(fixture.saved.vm_dir.path(), 2.0, false).unwrap();
            lock.clear_runtime().unwrap();
            assert!(path.exists());
        }
    }
}

#[test]
fn durable_named_instance_survives_failed_final_bookkeeping() {
    for ram in [true, false] {
        let fixture = Fixture::owned(ram, "publish");
        let fault =
            crate::host::platform::durability::tests::FailSync::at("instance-bookkeeping", 1);
        let error = checkpoint(&fixture, request_and_wait).unwrap_err();
        drop(fault);
        assert!(
            error
                .to_string()
                .contains("named instance checkpoint was published")
        );
        let path = fixture.root.path().join("store/snapshots/42");
        check_links(&StoredSnapshot::open(&path).unwrap()).unwrap();
        assert!(fixture.root.path().join("store/transfers/41.json").exists());
        let lock = LifecycleLock::acquire(fixture.saved.vm_dir.path(), 2.0, false).unwrap();
        lock.clear_runtime().unwrap();
        assert!(path.exists());
    }
}

#[test]
fn durable_named_instance_survives_state_cleanup_sync_failure_and_retry() {
    for ram in [true, false] {
        let fixture = Fixture::owned(ram, "publish");
        let fault = crate::host::platform::durability::tests::FailSync::at("instance-cleanup", 1);
        let error = checkpoint(&fixture, request_and_wait).unwrap_err();
        drop(fault);
        assert!(
            error
                .to_string()
                .contains("named instance checkpoint was published; STATE cleanup failed"),
            "{error}"
        );
        let path = fixture.root.path().join("store/snapshots/42");
        let published = StoredSnapshot::open(&path).unwrap();
        check_links(&published).unwrap();
        let receipt = fixture.root.path().join("store/transfers/41.json");
        let receipt_before = fs::read(&receipt).unwrap();
        let mut lock = LifecycleLock::acquire(fixture.saved.vm_dir.path(), 2.0, false).unwrap();
        assert!(lock.locked().runtime().unwrap().is_some());
        lock.clear_runtime().unwrap();
        assert!(lock.locked().runtime().unwrap().is_none());
        assert!(lock.locked().capture_plan().unwrap().is_none());
        assert_eq!(StoredSnapshot::open(&path).unwrap().key(), published.key());
        check_links(&StoredSnapshot::open(&path).unwrap()).unwrap();
        assert_eq!(fs::read(receipt).unwrap(), receipt_before);
    }
}

#[test]
fn abandoned_instance_command_cannot_launch_again_or_publish_from_another_checkpoint() {
    for ram in [true, false] {
        let fixture = Fixture::owned(ram, "publish");
        let old_process = fixture.saved.process.clone();
        let error = checkpoint(&fixture, |_, _, _, _, _| {
            Err(CaptureFailure {
                conclusive: false,
                accepted: false,
                error: Exit::error(ErrorCode::VmmIndeterminate, "lost command"),
            })
        })
        .unwrap_err();
        assert!(error.to_string().contains("will be discarded"));
        let refused = checkpoint(&fixture, |_, _, _, _, _| {
            panic!("abandoned capture was requested again")
        })
        .unwrap_err();
        assert!(refused.to_string().contains("capture plan"));
        let running = crate::host::cli::sandbox::lifecycle::start(
            fixture.saved.vm_dir.path().to_str().unwrap(),
            &Artifacts {
                root: fixture.root.path().to_str(),
            },
            2.0,
            false,
        )
        .unwrap_err();
        assert_eq!(running.code(), Some(ErrorCode::SandboxRunning));
        {
            let mut lock = LifecycleLock::acquire(fixture.saved.vm_dir.path(), 2.0, false).unwrap();
            assert_eq!(
                lock.locked().runtime().unwrap().unwrap().process,
                old_process
            );
        }
        let crate::host::process::Opened::Running(process) = Process::open(&old_process).unwrap()
        else {
            panic!("continuation was killed")
        };
        request_and_wait(
            &crate::host::cli::store::StateDir::open(fixture.saved.vm_dir.path())
                .unwrap()
                .inspect_lock()
                .unwrap(),
            &fixture.saved.endpoint,
            &fixture.saved.capability,
            &process,
            Deadline::after(2.0),
        )
        .unwrap();
        let spent = crate::host::cli::sandbox::lifecycle::start(
            fixture.saved.vm_dir.path().to_str().unwrap(),
            &Artifacts {
                root: fixture.root.path().to_str(),
            },
            2.0,
            false,
        )
        .unwrap_err();
        assert!(spent.to_string().contains("spent"));
        cleanup_assertions(&fixture);
    }
}

#[test]
fn owned_cleanup_counts_source_output_and_empty_partial_or_full_store_staging() {
    for ram in [true, false] {
        for populated in 0..=3 {
            let fixture = Fixture::owned(ram, "publish");
            let (mut lock, record, output) = captured_owned(&fixture);
            let staged = staging(&mut lock);
            if populated > 0 {
                transfer::retire_source(lock.locked(), &record, &output).unwrap();
            }
            for entry in ["key.bin", "snapshot.json", "openvmm"]
                .into_iter()
                .take(populated)
            {
                fs::rename(output.join(entry), staged.join(entry)).unwrap();
            }
            transfer::cleanup(lock.locked(), &record).unwrap();
            cleanup_assertions(&fixture);
        }
    }
}

#[test]
fn owned_retirement_rechecks_reserved_staging_before_unlinking_a() {
    for invalid in 0..4 {
        let fixture = Fixture::owned(false, "publish");
        let (mut lock, record, output) = captured_owned(&fixture);
        let original = lock.locked().capture_plan().unwrap().unwrap();
        let mut plan = original.clone();
        let staged = staging(&mut lock);
        let publication = plan.publication.as_mut().unwrap();
        match invalid {
            0 => publication.owned = None,
            1 => publication.owned.as_mut().unwrap().abandoned = true,
            2 => {
                publication.owned.as_mut().unwrap().staging =
                    crate::host::platform::file_identity(fixture.saved.vm_dir.path()).unwrap()
            }
            _ => fs::write(staged.join("foreign"), b"keep").unwrap(),
        }
        lock.locked().write_capture_plan(&plan).unwrap();
        assert!(
            transfer::retire_source(lock.locked(), &record, &output).is_err(),
            "guard {invalid}"
        );
        assert!(
            fixture
                .saved
                .vm_dir
                .path()
                .join("openvmm/memory.bin")
                .exists()
        );
        assert!(output.join("openvmm/memory.bin").exists());
        if invalid == 3 {
            fs::remove_file(staged.join("foreign")).unwrap();
        }
        lock.locked().write_capture_plan(&original).unwrap();
        transfer::cleanup(lock.locked(), &record).unwrap();
        cleanup_assertions(&fixture);
    }
}

#[test]
fn owned_cleanup_rechecks_staging_identity_before_removing_any_payload() {
    for ram in [true, false] {
        let fixture = Fixture::owned(ram, "publish");
        let (mut lock, record, output) = captured_owned(&fixture);
        let original = lock.locked().capture_plan().unwrap().unwrap();
        let mut wrong = original.clone();
        wrong
            .publication
            .as_mut()
            .unwrap()
            .owned
            .as_mut()
            .unwrap()
            .staging = crate::host::platform::file_identity(fixture.saved.vm_dir.path()).unwrap();
        lock.locked().write_capture_plan(&wrong).unwrap();
        assert!(transfer::cleanup(lock.locked(), &record).is_err());
        assert!(
            fixture
                .saved
                .vm_dir
                .path()
                .join("openvmm/memory.bin")
                .exists()
        );
        assert!(output.join("openvmm/memory.bin").exists());
        assert!(fixture.root.path().join("store/transfers/41.json").exists());
        lock.locked().write_capture_plan(&original).unwrap();
        transfer::cleanup(lock.locked(), &record).unwrap();
        cleanup_assertions(&fixture);
    }
}

#[test]
fn owned_retirement_sync_and_unlink_faults_retry_without_releasing_the_source() {
    for (operation, ordinal) in [("sync", 1), ("unlink", 2)] {
        let fixture = Fixture::owned(false, "publish");
        let (mut lock, record, output) = captured_owned(&fixture);
        let fault = crate::host::platform::durability::tests::FailSync::operation(
            "retire-source",
            operation,
            ordinal,
        );
        assert!(transfer::retire_source(lock.locked(), &record, &output).is_err());
        drop(fault);
        assert!(fixture.root.path().join("store/transfers/41.json").exists());
        transfer::retire_source(lock.locked(), &record, &output).unwrap();
        check_links(&StoredSnapshot::open(&output).unwrap()).unwrap();
        transfer::cleanup(lock.locked(), &record).unwrap();
        cleanup_assertions(&fixture);
    }
}

#[test]
fn owned_unreachable_store_cleanup_removes_local_data_and_retains_remote_staging() {
    for populated in [false, true] {
        let fixture = Fixture::owned(false, "publish");
        let (mut lock, record, output) = captured_owned(&fixture);
        let staged = staging(&mut lock);
        if populated {
            transfer::retire_source(lock.locked(), &record, &output).unwrap();
            for entry in ["key.bin", "snapshot.json", "openvmm"] {
                fs::rename(output.join(entry), staged.join(entry)).unwrap();
            }
        }
        let store = fixture.root.path().join("store");
        let unavailable = fixture.root.path().join("unreachable");
        fs::rename(&store, &unavailable).unwrap();
        transfer::cleanup(lock.locked(), &record).unwrap();
        let state = fixture.saved.vm_dir.path();
        for name in ["openvmm", transfer::SOURCE, "capture", "capture-plan.json"] {
            assert!(!state.join(name).exists(), "{name}");
        }
        assert!(state.join("restore-transfer.json").exists());
        assert!(unavailable.join("transfers/41.json").exists());
        let retained = unavailable.join(staged.strip_prefix(&store).unwrap());
        assert!(retained.is_dir());
        assert_eq!(retained.join("openvmm/memory.bin").exists(), populated);
    }
}
