use super::*;
use crate::host::snapshot::tests::SnapshotFixture;
use std::fs;
use std::os::unix::fs::MetadataExt;

struct Fixture {
    _root: tempfile::TempDir,
    store: Store,
    state: StateDir,
    name: Name,
}

impl Fixture {
    fn new(ram: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let store = Store::create(&root.path().join("store")).unwrap();
        let state = StateDir::create(&root.path().join("state")).unwrap();
        let name = Name::try_from("A".to_owned()).unwrap();
        let named = store.lock(&name, Deadline::after(0.0)).unwrap();
        let staged = named.stage().unwrap();
        let (snapshot, _) = SnapshotFixture::instance(ram);
        for name in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
            fs::rename(snapshot.dir.join(name), staged.dir().join(name)).unwrap();
        }
        named.publish(staged).unwrap();
        drop(named);
        Self {
            _root: root,
            store,
            state,
            name,
        }
    }

    fn take(&self, state: &LockedState) -> OwnedInstance {
        self.store
            .lock(&self.name, Deadline::after(0.0))
            .unwrap()
            .transfer(state)
            .unwrap()
    }

    fn arm(&self, state: &LockedState, record: &Transfer) -> Transfer {
        let log = platform::create_new(&state.path(StateFile::Log)).unwrap();
        let mut armed = record.clone();
        armed.arm = Arm::LaunchArmed {
            log: platform::opened_file_identity(&log).unwrap(),
        };
        let named = self.store.lock(&self.name, Deadline::after(0.0)).unwrap();
        write_record(
            &named.receipts().unwrap(),
            &record.receipt_name(),
            Some(record),
            &armed,
        )
        .unwrap();
        write_record(
            &HeldDir::open(state.dir()).unwrap(),
            RECORD,
            Some(record),
            &armed,
        )
        .unwrap();
        armed
    }
}

#[test]
fn not_armed_transfer_returns_the_real_inode_and_releases_last_for_both_uppers() {
    for ram in [true, false] {
        let fixture = Fixture::new(ram);
        let state = fixture.state.inspect_lock().unwrap();
        let trace = crate::host::platform::durability::SyncTrace::start();
        let owned = fixture.take(&state);
        let syncs = trace.finish();
        eprintln!(
            "instance-transfer-syncs ram={ram}: {}",
            serde_json::to_string(&syncs).unwrap()
        );
        let record = owned.transfer;
        let named = fixture
            .store
            .lock(&fixture.name, Deadline::after(0.0))
            .unwrap();
        assert!(!named.dir.exists());
        assert!(
            named
                .require_absent()
                .unwrap_err()
                .to_string()
                .contains("consumed by sandbox")
        );
        assert!(
            named
                .open()
                .unwrap_err()
                .to_string()
                .contains("consumed by sandbox")
        );
        assert_eq!(
            platform::file_identity(&state.dir().join(OPENVMM_DIR)).unwrap(),
            record.raw_id
        );
        drop(named);
        assert_eq!(reconcile(&state).unwrap(), Reconciled::Returned);
        assert!(!state.dir().join(SOURCE).exists());
        assert!(!state.dir().join(RECORD).exists());
        let named = fixture
            .store
            .lock(&fixture.name, Deadline::after(0.0))
            .unwrap();
        assert!(named.receipt().unwrap().is_none());
        assert_eq!(
            platform::file_identity(&named.dir).unwrap(),
            record.wrapper_id
        );
        let stored = StoredSnapshot::open(&named.dir).unwrap();
        assert_eq!(
            stored.key().workload().unwrap().artifact_id,
            record.artifact
        );
        assert_eq!(
            platform::file_identity(&named.dir.join(OPENVMM_DIR).join("memory.bin")).unwrap(),
            record
                .files
                .iter()
                .find(|file| file.name == "memory.bin")
                .unwrap()
                .identity
        );
    }
}

#[test]
fn forced_refusal_waits_for_a_brief_name_lock_and_completes_not_armed_cancellation() {
    for ram in [true, false] {
        for completed_return in [true, false] {
            let fixture = Fixture::new(ram);
            let state = fixture.state.inspect_lock().unwrap();
            let record = fixture.take(&state).transfer;
            if completed_return {
                let named = fixture
                    .store
                    .lock(&fixture.name, Deadline::after(1.0))
                    .unwrap();
                fs::rename(
                    state.dir().join(OPENVMM_DIR),
                    state.dir().join(SOURCE).join(OPENVMM_DIR),
                )
                .unwrap();
                fs::rename(state.dir().join(SOURCE), &named.dir).unwrap();
                platform::sync_dir(&named.dir).unwrap();
                platform::sync_dir(state.dir()).unwrap();
                platform::sync_dir(named.dir.parent().unwrap()).unwrap();
            }
            let store = fixture.store.root.dir().to_owned();
            let name = fixture.name.clone();
            let (held_send, held) = std::sync::mpsc::channel();
            let (release, release_recv) = std::sync::mpsc::channel();
            let holder = std::thread::spawn(move || {
                let store = Store::open(&store).unwrap();
                let _named = store.lock(&name, Deadline::after(2.0)).unwrap();
                held_send.send(()).unwrap();
                release_recv.recv().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(100));
            });
            held.recv().unwrap();
            assert!(
                fixture
                    .store
                    .lock(&fixture.name, Deadline::after(0.0))
                    .is_err()
            );
            release.send(()).unwrap();
            let outcome = reconcile(&state).unwrap();
            holder.join().unwrap();
            assert_eq!(
                outcome,
                if completed_return {
                    Reconciled::Cancelled
                } else {
                    Reconciled::Returned
                }
            );
            let named = fixture
                .store
                .lock(&fixture.name, Deadline::after(1.0))
                .unwrap();
            assert!(named.receipt().unwrap().is_none());
            assert_eq!(
                StoredSnapshot::open(&named.dir)
                    .unwrap()
                    .key()
                    .workload()
                    .unwrap()
                    .artifact_id,
                record.artifact
            );
            assert!(!state.dir().join(RECORD).exists());
            assert!(!named.dir.join(OPENVMM_DIR).join("resume.claim").exists());
        }
    }
}

#[test]
fn concurrent_consumers_can_transfer_the_real_artifact_only_once() {
    for ram in [true, false] {
        let fixture = Fixture::new(ram);
        let second = StateDir::create(&fixture._root.path().join("second")).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let mut workers = Vec::new();
        for path in [fixture.state.dir().to_owned(), second.dir().to_owned()] {
            let store = fixture.store.root.dir().to_owned();
            let name = fixture.name.clone();
            let start = barrier.clone();
            workers.push(std::thread::spawn(move || {
                let state = StateDir::open(&path).unwrap().inspect_lock().unwrap();
                let store = Store::open(&store).unwrap();
                start.wait();
                let result = store
                    .lock(&name, Deadline::after(2.0))
                    .unwrap()
                    .transfer(&state);
                (path, result.is_ok())
            }));
        }
        barrier.wait();
        let results = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(results.iter().filter(|(_, won)| *won).count(), 1);
        for (path, won) in results {
            if won {
                let state = StateDir::open(&path).unwrap().inspect_lock().unwrap();
                assert_eq!(reconcile(&state).unwrap(), Reconciled::Returned);
            } else {
                assert!(!path.join(RECORD).exists());
                assert!(!path.join(OPENVMM_DIR).exists());
            }
        }
    }
}

#[test]
fn selected_instance_artifact_is_rechecked_before_creating_transfer_records() {
    let fixture = Fixture::new(true);
    let state = fixture.state.inspect_lock().unwrap();
    let named = fixture
        .store
        .lock(&fixture.name, Deadline::after(1.0))
        .unwrap();
    let snapshot = named.inspect_instance().unwrap();
    let transaction = StorageGenerationId::random().unwrap();
    let mut source = crate::host::cli::sandbox::state::Source {
        snapshot: fixture.name.clone(),
        store: fixture.store.root.dir().to_owned(),
        mode: crate::host::cli::sandbox::state::SourceMode::Instance {
            artifact_id: WorkloadArtifactId::random().unwrap(),
            transfer_id: transaction,
        },
    };
    assert!(named.transfer_from(&state, &source).is_err());
    assert!(named.receipt().unwrap().is_none());
    assert!(named.dir.exists());
    source.mode = crate::host::cli::sandbox::state::SourceMode::Instance {
        artifact_id: snapshot.key().workload().unwrap().artifact_id,
        transfer_id: transaction,
    };
    let owned = named.transfer_from(&state, &source).unwrap();
    assert_eq!(owned.transfer.transaction, transaction);
}

#[test]
fn public_release_finishes_when_terminal_state_records_are_already_removed() {
    for ram in [true, false] {
        let fixture = Fixture::new(ram);
        let state = fixture.state.inspect_lock().unwrap();
        let record = fixture.take(&state).transfer;
        fixture.arm(&state, &record);
        let release = Release::after_cleanup(&state).unwrap().unwrap();
        drop(release);
        assert!(!state.dir().join(RECORD).exists());
        drop(state);
        let command = super::super::Command::Release(super::super::ReleaseOptions {
            name: Some(fixture.name.clone()),
            store_dir: fixture.store.root.dir().to_str().unwrap().to_owned(),
            timeout: 1.0,
        });
        super::super::run(None, command).unwrap();
        assert!(
            fixture
                .store
                .lock(&fixture.name, Deadline::after(1.0))
                .unwrap()
                .receipt()
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn public_release_retries_unlink_durability_before_it_grants_reuse() {
    for ram in [true, false] {
        let fixture = Fixture::new(ram);
        let state = fixture.state.inspect_lock().unwrap();
        let record = fixture.take(&state).transfer;
        fixture.arm(&state, &record);
        let release = Release::after_cleanup(&state).unwrap().unwrap();
        let path = state.dir().to_owned();
        drop(state);
        fs::remove_dir_all(&path).unwrap();
        platform::sync_dir(path.parent().unwrap()).unwrap();
        let fault = crate::host::platform::durability::tests::FailSync::at("receipt-release", 2);
        assert!(release.release().is_err());
        drop(fault);
        assert!(!fixture.store.transfers.dir().join("41.json").exists());
        let command = || {
            super::super::Command::Release(super::super::ReleaseOptions {
                name: Some(fixture.name.clone()),
                store_dir: fixture.store.root.dir().to_str().unwrap().to_owned(),
                timeout: 1.0,
            })
        };
        let fault = crate::host::platform::durability::tests::FailSync::at("*", 1);
        assert!(super::super::run(None, command()).is_err());
        drop(fault);
        super::super::run(None, command()).unwrap();
        fixture
            .store
            .lock(&fixture.name, Deadline::after(1.0))
            .unwrap()
            .require_absent()
            .unwrap();
    }
}

#[test]
fn each_not_armed_return_sync_failure_retains_the_original_artifact_and_can_finish() {
    for ram in [true, false] {
        let count = {
            let fixture = Fixture::new(ram);
            let state = fixture.state.inspect_lock().unwrap();
            fixture.take(&state);
            let trace = crate::host::platform::durability::SyncTrace::start();
            assert_eq!(reconcile(&state).unwrap(), Reconciled::Returned);
            trace.finish().len()
        };
        for ordinal in 1..=count {
            let fixture = Fixture::new(ram);
            let state = fixture.state.inspect_lock().unwrap();
            let record = fixture.take(&state).transfer;
            let fault =
                crate::host::platform::durability::tests::FailSync::at("instance-return", ordinal);
            assert!(
                reconcile(&state).is_err(),
                "return sync {ordinal} not exercised"
            );
            drop(fault);
            if anchor(&state).unwrap().is_some() {
                reconcile(&state).unwrap();
            }
            drop(state);
            fixture.store.reconcile_transfer(&fixture.name).unwrap();
            let named = fixture
                .store
                .lock(&fixture.name, Deadline::after(1.0))
                .unwrap();
            named.sync_unreserved().unwrap();
            assert_eq!(
                StoredSnapshot::open(&named.dir)
                    .unwrap()
                    .key()
                    .workload()
                    .unwrap()
                    .artifact_id,
                record.artifact
            );
            assert!(!named.dir.join(OPENVMM_DIR).join("resume.claim").exists());
        }
    }
}

#[test]
fn a_durable_arm_on_either_side_forfeits_even_before_spawn_or_claim() {
    for ram in [true, false] {
        for arm_store in [false, true] {
            let fixture = Fixture::new(ram);
            let state = fixture.state.inspect_lock().unwrap();
            let owned = fixture.take(&state);
            let record = owned.transfer;
            let log = platform::create_new(&state.path(StateFile::Log)).unwrap();
            let mut armed = record.clone();
            armed.arm = Arm::LaunchArmed {
                log: platform::opened_file_identity(&log).unwrap(),
            };
            if arm_store {
                let named = fixture
                    .store
                    .lock(&fixture.name, Deadline::after(0.0))
                    .unwrap();
                write_record(
                    &named.receipts().unwrap(),
                    &record.receipt_name(),
                    Some(&record),
                    &armed,
                )
                .unwrap();
            } else {
                write_record(
                    &HeldDir::open(state.dir()).unwrap(),
                    RECORD,
                    Some(&record),
                    &armed,
                )
                .unwrap();
            }
            drop(log);
            assert_eq!(reconcile(&state).unwrap(), Reconciled::Spent);
            assert!(!state.dir().join(OPENVMM_DIR).exists());
            assert!(!state.dir().join(SOURCE).exists());
            assert!(
                state.dir().join(RECORD).exists(),
                "retirement is not terminal"
            );
            let named = fixture
                .store
                .lock(&fixture.name, Deadline::after(0.0))
                .unwrap();
            assert!(!named.dir.exists());
            assert!(named.receipt().unwrap().is_some());
            drop(named);
            let release = Release::after_cleanup(&state).unwrap().unwrap();
            assert!(!state.dir().join(RECORD).exists());
            assert!(
                fixture
                    .store
                    .lock(&fixture.name, Deadline::after(0.0))
                    .unwrap()
                    .receipt()
                    .unwrap()
                    .is_some()
            );
            assert!(
                release.release().is_err(),
                "R1 must keep the receipt until STATE removal"
            );
            let path = state.dir().to_owned();
            drop(state);
            fs::remove_dir_all(&path).unwrap();
            platform::sync_dir(path.parent().unwrap()).unwrap();
            release.release().unwrap();
            fixture
                .store
                .lock(&fixture.name, Deadline::after(0.0))
                .unwrap()
                .require_absent()
                .unwrap();
        }
    }
}

#[test]
fn read_only_snapshot_inspection_has_no_receipt_absence_sync() {
    let fixture = Fixture::new(true);
    let named = fixture
        .store
        .lock(&fixture.name, Deadline::after(0.0))
        .unwrap();
    let trace = crate::host::platform::durability::SyncTrace::start();
    named.inspect_instance().unwrap();
    assert!(named.open().is_err());
    assert!(trace.finish().is_empty());
}

#[test]
fn an_interrupted_armed_replacement_is_never_treated_as_not_armed() {
    let fixture = Fixture::new(true);
    let state = fixture.state.inspect_lock().unwrap();
    let record = fixture.take(&state).transfer;
    let log = platform::create_new(&state.path(StateFile::Log)).unwrap();
    let mut armed = record.clone();
    armed.arm = Arm::LaunchArmed {
        log: platform::opened_file_identity(&log).unwrap(),
    };
    let temporary = format!(".{RECORD}.{}.tmp", record.transaction);
    platform::write_private(
        &state.dir().join(temporary),
        &serde_json::to_vec(&armed).unwrap(),
    )
    .unwrap();
    platform::sync_dir(state.dir()).unwrap();
    assert_eq!(reconcile(&state).unwrap(), Reconciled::Spent);
    assert!(!state.dir().join(OPENVMM_DIR).exists());
}

#[test]
fn a_held_original_log_prevents_source_and_alias_retirement() {
    let fixture = Fixture::new(false);
    let state = fixture.state.inspect_lock().unwrap();
    let record = fixture.take(&state).transfer;
    let armed = fixture.arm(&state, &record);
    let log = platform::open_regular(&state.path(StateFile::Log)).unwrap();
    platform::claim_log(&log).unwrap();
    assert_eq!(
        cleanup(&state, &armed).unwrap_err().code(),
        Some(ErrorCode::StillRunning)
    );
    assert!(state.dir().join(OPENVMM_DIR).join("memory.bin").exists());
    drop(log);
    cleanup(&state, &armed).unwrap();
}

#[test]
fn returns_require_the_own_receipt_and_never_replace_an_occupied_name() {
    for foreign in [false, true] {
        let fixture = Fixture::new(true);
        let state = fixture.state.inspect_lock().unwrap();
        let record = fixture.take(&state).transfer;
        let named = fixture
            .store
            .lock(&fixture.name, Deadline::after(0.0))
            .unwrap();
        if foreign {
            let mut other = record.clone();
            other.transaction = StorageGenerationId::random().unwrap();
            write_record(
                &named.receipts().unwrap(),
                &record.receipt_name(),
                Some(&record),
                &other,
            )
            .unwrap();
        } else {
            named.release(&record).unwrap();
        }
        crate::host::vm::create_private_dir(&named.dir).unwrap();
        platform::write_private(&named.dir.join("unrelated"), b"new artifact").unwrap();
        drop(named);
        assert_eq!(reconcile(&state).unwrap(), Reconciled::Spent);
        let named = fixture
            .store
            .lock(&fixture.name, Deadline::after(0.0))
            .unwrap();
        assert_eq!(
            fs::read(named.dir.join("unrelated")).unwrap(),
            b"new artifact"
        );
        assert_eq!(named.receipt().unwrap().is_some(), foreign);
    }
    let fixture = Fixture::new(true);
    let state = fixture.state.inspect_lock().unwrap();
    fixture.take(&state);
    let named = fixture
        .store
        .lock(&fixture.name, Deadline::after(0.0))
        .unwrap();
    crate::host::vm::create_private_dir(&named.dir).unwrap();
    platform::write_private(&named.dir.join("unrelated"), b"keep").unwrap();
    drop(named);
    assert!(reconcile(&state).is_err());
    assert!(state.dir().join(OPENVMM_DIR).join("memory.bin").exists());
}

#[test]
fn r3_requires_an_accessible_same_device_parent_and_no_live_transaction() {
    for ram in [true, false] {
        let fixture = Fixture::new(ram);
        let state = fixture.state.inspect_lock().unwrap();
        let record = fixture.take(&state).transfer;
        drop(state);
        fixture.store.reconcile_transfer(&fixture.name).unwrap();
        assert!(
            fixture
                .store
                .lock(&fixture.name, Deadline::after(0.0))
                .unwrap()
                .receipt()
                .unwrap()
                .is_some()
        );
        let moved = fixture._root.path().join("moved-state");
        fs::rename(fixture.state.dir(), &moved).unwrap();
        fixture.store.reconcile_transfer(&fixture.name).unwrap();
        assert!(
            fixture
                .store
                .lock(&fixture.name, Deadline::after(0.0))
                .unwrap()
                .receipt()
                .unwrap()
                .is_none()
        );
        fs::rename(&moved, fixture.state.dir()).unwrap();
        let state = fixture.state.inspect_lock().unwrap();
        assert_eq!(reconcile(&state).unwrap(), Reconciled::Spent);
        assert!(
            !fixture
                .store
                .entries
                .dir()
                .join(crate::hex::hex(record.name.to_string().as_bytes()))
                .exists()
        );
    }
}

#[test]
fn r3_keeps_retired_transactions_carried_only_by_config_or_launch_records() {
    for file in [
        StateFile::Config,
        StateFile::Journal,
        StateFile::Runtime,
        StateFile::CapturePlan,
    ] {
        let fixture = Fixture::new(true);
        let state = fixture.state.inspect_lock().unwrap();
        let record = fixture.take(&state).transfer;
        let armed = fixture.arm(&state, &record);
        cleanup(&state, &armed).unwrap();
        let directory = HeldDir::open(state.dir()).unwrap();
        super::fs::remove_record(&directory, RECORD, &armed).unwrap();
        platform::write_private(
            &state.path(file),
            &serde_json::to_vec(
                &serde_json::json!({"source": {"transfer_id": record.transaction}}),
            )
            .unwrap(),
        )
        .unwrap();
        drop(state);
        fixture.store.reconcile_transfer(&fixture.name).unwrap();
        assert!(
            fixture
                .store
                .lock(&fixture.name, Deadline::after(0.0))
                .unwrap()
                .receipt()
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn state_records_and_directory_substitution_are_not_cleanup_authority() {
    let fixture = Fixture::new(true);
    let state = fixture.state.inspect_lock().unwrap();
    let record = fixture.take(&state).transfer;
    let directory = HeldDir::open(state.dir()).unwrap();
    let moved = fixture._root.path().join("moved");
    fs::rename(state.dir(), &moved).unwrap();
    crate::host::vm::create_private_dir(state.dir()).unwrap();
    platform::write_private(&state.dir().join("foreign"), b"keep").unwrap();
    assert!(record.state_directory(&state).is_err());
    assert!(directory.remove("foreign").is_err());
    assert_eq!(fs::read(state.dir().join("foreign")).unwrap(), b"keep");
    assert!(moved.join(OPENVMM_DIR).join("memory.bin").exists());
}

#[test]
fn malformed_records_and_foreign_temporaries_block_reuse_without_deleting_data() {
    let fixture = Fixture::new(true);
    let named = fixture
        .store
        .lock(&fixture.name, Deadline::after(0.0))
        .unwrap();
    let receipt = format!(
        "{}.json",
        crate::hex::hex(fixture.name.to_string().as_bytes())
    );
    platform::write_private(&named.receipts().unwrap().child(&receipt), b"{bad").unwrap();
    assert!(named.open().is_err());
    assert!(named.require_absent().is_err());
    assert!(named.dir.join(OPENVMM_DIR).join("memory.bin").exists());
}

#[test]
fn source_payload_changes_do_not_turn_timestamps_into_identity_cas_keys() {
    use std::io::{Seek, SeekFrom, Write};
    let fixture = Fixture::new(false);
    let state = fixture.state.inspect_lock().unwrap();
    let record = fixture.take(&state).transfer;
    let armed = fixture.arm(&state, &record);
    let path = state.dir().join(OPENVMM_DIR).join("scratch.img");
    let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(123)).unwrap();
    file.write_all(b"guest write").unwrap();
    file.sync_all().unwrap();
    cleanup(&state, &armed).unwrap();
    assert!(!path.exists());
}

#[test]
fn unreachable_store_does_not_prevent_exit_proven_local_terminal_cleanup() {
    let fixture = Fixture::new(true);
    let state = fixture.state.inspect_lock().unwrap();
    let record = fixture.take(&state).transfer;
    fixture.arm(&state, &record);
    let moved_store = fixture._root.path().join("unreachable-store");
    fs::rename(fixture.store.root.dir(), moved_store).unwrap();
    let release = Release::after_cleanup(&state).unwrap().unwrap();
    assert!(!state.dir().join(OPENVMM_DIR).exists());
    assert!(!state.dir().join(RECORD).exists());
    assert!(
        release
            .release()
            .unwrap_err()
            .to_string()
            .contains("consumed-name receipt not released")
    );
    assert!(!state.dir().join(RECORD).exists());
}

#[test]
fn retirement_counts_source_and_successor_aliases_then_ignores_a_running_successor() {
    for ram in [true, false] {
        let fixture = Fixture::new(ram);
        let state = fixture.state.inspect_lock().unwrap();
        let record = fixture.take(&state).transfer;
        let armed = fixture.arm(&state, &record);
        let (_, context) = SnapshotFixture::instance(ram);
        let plan = serde_json::json!({
            "format": 1, "vm_dir": state.dir(),
            "log_identity": match armed.arm { Arm::LaunchArmed { log } => log, _ => unreachable!() },
            "process": null, "context": context, "publication": null,
            "transaction": record.transaction,
            "retiring": null,
        });
        platform::write_private(
            &state.path(StateFile::CapturePlan),
            &serde_json::to_vec(&plan).unwrap(),
        )
        .unwrap();
        let successor = state.dir().join("openvmm-capture");
        crate::host::vm::create_private_dir(&successor).unwrap();
        for file in record.files.iter().skip(2) {
            let source = state.dir().join(OPENVMM_DIR).join(&file.name);
            if ["memory.bin", "scratch.img"].contains(&file.name.as_str()) {
                fs::hard_link(source, successor.join(&file.name)).unwrap();
            } else {
                platform::write_private(&successor.join(&file.name), &fs::read(source).unwrap())
                    .unwrap();
            }
        }
        retire_source(&state, &armed, &successor).unwrap();
        assert!(!state.dir().join(SOURCE).exists());
        assert!(!state.dir().join(OPENVMM_DIR).exists());
        assert!(state.dir().join(RECORD).exists());
        assert_eq!(
            fs::metadata(successor.join("memory.bin")).unwrap().nlink(),
            1
        );
        let named_b = fixture._root.path().join("published-B");
        fs::rename(&successor, &named_b).unwrap();
        state.remove_capture_plan().unwrap();
        let b_memory = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(named_b.join("memory.bin"))
            .unwrap();
        b_memory.try_lock().unwrap();
        cleanup(&state, &armed).unwrap();
        assert!(
            named_b.join("memory.bin").exists(),
            "deprovision of retired A must not follow B's inode lock"
        );
    }
}

#[test]
fn restored_old_state_cannot_confuse_a_new_artifact_sharing_both_upper_inodes_with_a_return() {
    let fixture = Fixture::new(false);
    let state = fixture.state.inspect_lock().unwrap();
    let record = fixture.take(&state).transfer;
    drop(state);
    let moved = fixture._root.path().join("moved-state");
    fs::rename(fixture.state.dir(), &moved).unwrap();
    fixture.store.reconcile_transfer(&fixture.name).unwrap();
    let named = fixture
        .store
        .lock(&fixture.name, Deadline::after(0.0))
        .unwrap();
    let stage = named.stage().unwrap();
    let (mut fresh, mut context) = SnapshotFixture::instance(false);
    if let crate::host::config::DiskCapture::Live { artifact_id, .. } = &mut context.capture.disks {
        *artifact_id = WorkloadArtifactId::random().unwrap();
    }
    let key = fresh.instance_metadata(&context);
    assert_ne!(key.workload().unwrap().artifact_id, record.artifact);
    platform::write_private(&fresh.dir.join(KEY_FILE), &key.to_bytes()).unwrap();
    for name in ["memory.bin", "scratch.img"] {
        fs::remove_file(fresh.dir.join(OPENVMM_DIR).join(name)).unwrap();
        fs::hard_link(
            moved.join(OPENVMM_DIR).join(name),
            fresh.dir.join(OPENVMM_DIR).join(name),
        )
        .unwrap();
    }
    for name in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
        fs::rename(fresh.dir.join(name), stage.dir().join(name)).unwrap();
    }
    named.publish(stage).unwrap();
    drop(named);
    fs::rename(&moved, fixture.state.dir()).unwrap();
    let state = fixture.state.inspect_lock().unwrap();
    // Unexplained external links retain the stale local data, never grant rights over C.
    assert!(reconcile(&state).is_err());
    let named = fixture
        .store
        .lock(&fixture.name, Deadline::after(0.0))
        .unwrap();
    assert_eq!(StoredSnapshot::open(&named.dir).unwrap().key(), &key);
    assert!(named.receipt().unwrap().is_none());
    assert!(state.dir().join(RECORD).exists());
}

#[test]
fn r3_busy_and_malformed_evidence_preserve_the_receipt() {
    let fixture = Fixture::new(true);
    let state = fixture.state.inspect_lock().unwrap();
    fixture.take(&state);
    fixture.store.reconcile_transfer(&fixture.name).unwrap();
    drop(state);
    platform::write_private(&fixture.state.dir().join(RECORD), b"{broken").unwrap();
    assert!(fixture.store.reconcile_transfer(&fixture.name).is_err());
    let named = fixture
        .store
        .lock(&fixture.name, Deadline::after(0.0))
        .unwrap();
    assert!(named.receipt().unwrap().is_some());
}

#[test]
fn each_transfer_sync_failure_reconciles_identity_without_arming_or_copying() {
    for ram in [true, false] {
        let count = {
            let fixture = Fixture::new(ram);
            let state = fixture.state.inspect_lock().unwrap();
            let trace = crate::host::platform::durability::SyncTrace::start();
            fixture.take(&state);
            trace.finish().len()
        };
        for ordinal in 1..=count {
            let fixture = Fixture::new(ram);
            let state = fixture.state.inspect_lock().unwrap();
            let before = {
                let named = fixture
                    .store
                    .lock(&fixture.name, Deadline::after(0.0))
                    .unwrap();
                platform::file_identity(&named.dir.join(OPENVMM_DIR).join("memory.bin")).unwrap()
            };
            let failed =
                crate::host::platform::durability::tests::FailSync::at("transfer", ordinal);
            let result = fixture
                .store
                .lock(&fixture.name, Deadline::after(0.0))
                .unwrap()
                .transfer(&state);
            assert!(result.is_err(), "sync {ordinal} was not exercised");
            drop(failed);
            if anchor(&state).unwrap().is_some() {
                reconcile(&state).unwrap();
            }
            drop(state);
            fixture.store.reconcile_transfer(&fixture.name).unwrap();
            let named = fixture
                .store
                .lock(&fixture.name, Deadline::after(0.0))
                .unwrap();
            assert!(named.receipt().unwrap().is_none(), "sync {ordinal}");
            assert_eq!(
                platform::file_identity(&named.dir.join(OPENVMM_DIR).join("memory.bin")).unwrap(),
                before
            );
            assert!(!named.dir.join(OPENVMM_DIR).join("resume.claim").exists());
        }
    }
}

#[test]
fn moved_state_has_cleanup_only_rights_and_does_not_inspect_a_reused_name() {
    for ram in [true, false] {
        let fixture = Fixture::new(ram);
        let state = fixture.state.inspect_lock().unwrap();
        fixture.take(&state);
        drop(state);
        let moved = fixture._root.path().join("moved");
        fs::rename(fixture.state.dir(), &moved).unwrap();
        fixture.store.reconcile_transfer(&fixture.name).unwrap();
        let named = fixture
            .store
            .lock(&fixture.name, Deadline::after(0.0))
            .unwrap();
        crate::host::vm::create_private_dir(&named.dir).unwrap();
        platform::write_private(&named.dir.join("foreign-new-artifact"), b"keep").unwrap();
        drop(named);
        let state = StateDir::open(&moved).unwrap().inspect_lock().unwrap();
        assert_eq!(reconcile(&state).unwrap(), Reconciled::Spent);
        assert!(!moved.join(OPENVMM_DIR).exists());
        assert_eq!(
            fs::read(fixture.store.entries.dir().join("41/foreign-new-artifact")).unwrap(),
            b"keep"
        );
        assert!(anchor(&state).unwrap().is_some());
    }
}
