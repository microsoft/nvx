use super::*;
use crate::host::cli::deadline::Deadline;
use crate::host::cli::sandbox::lock::LifecycleLock;
use crate::host::cli::store::{StateDir, StateFile};
use crate::host::snapshot::tests::workload_context;
use serde_json::json;

#[test]
fn private_scratch_cleanup_needs_no_capture_plan_and_preserves_external_files() {
    let (root, state) = state();
    fs::remove_file(state.path(StateFile::CapturePlan)).unwrap();
    file(&state.path(StateFile::Log));
    let private = StateDir::create(&state.dir().join(".openvmm-private-scratch-Ab3xY9")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(private.dir(), fs::Permissions::from_mode(0o775)).unwrap();
    }
    file(&private.dir().join("scratch.img"));
    let external = root.path().join("external-scratch.img");
    file(&external);
    file(&state.dir().join(".openvmm-private-scratch-foreign"));
    drop(LifecycleLock::acquire(state.dir(), 1.0, false).unwrap());
    assert!(!private.dir().exists());
    assert!(external.exists());
    assert!(
        state
            .dir()
            .join(".openvmm-private-scratch-foreign")
            .exists()
    );
}

#[test]
fn private_scratch_cleanup_refuses_unknown_children_and_links_without_partial_removal() {
    let (root, state) = state();
    fs::remove_file(state.path(StateFile::CapturePlan)).unwrap();
    file(&state.path(StateFile::Log));
    let path = state.dir().join(".openvmm-private-scratch-Ab3xY9");
    let private = StateDir::create(&path).unwrap();
    let image = private.dir().join("scratch.img");
    file(&image);
    file(&path.join("foreign"));
    assert!(LifecycleLock::acquire(state.dir(), 1.0, false).is_err());
    assert!(image.exists());
    fs::remove_file(path.join("foreign")).unwrap();
    let external = root.path().join("external.img");
    fs::hard_link(&image, &external).unwrap();
    assert!(LifecycleLock::acquire(state.dir(), 1.0, false).is_err());
    assert!(image.exists());
    fs::remove_file(&external).unwrap();
    fs::remove_file(&image).unwrap();
    file(&external);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&external, &image).unwrap();
    #[cfg(windows)]
    crate::host::tests::junction(&image, root.path());
    assert!(LifecycleLock::acquire(state.dir(), 1.0, false).is_err());
    assert!(external.exists());
}

#[test]
fn private_scratch_is_kept_until_the_exited_vms_inherited_log_claim_is_released() {
    let (_root, state) = state();
    fs::remove_file(state.path(StateFile::CapturePlan)).unwrap();
    let private = StateDir::create(&state.dir().join(".openvmm-private-scratch-Ab3xY9")).unwrap();
    file(&private.dir().join("scratch.img"));
    let log = platform::create_new(&state.path(StateFile::Log)).unwrap();
    platform::claim_log(&log).unwrap();
    let error = LifecycleLock::acquire(state.dir(), 1.0, false)
        .err()
        .unwrap();
    assert_eq!(error.code(), Some(ErrorCode::StillRunning));
    assert!(private.dir().join("scratch.img").exists());
    drop(log);
    drop(LifecycleLock::acquire(state.dir(), 1.0, false).unwrap());
    assert!(!private.dir().exists());
}

#[test]
fn private_scratch_without_log_claim_evidence_is_retained() {
    let (_root, state) = state();
    fs::remove_file(state.path(StateFile::CapturePlan)).unwrap();
    let private = StateDir::create(&state.dir().join(".openvmm-private-scratch-Ab3xY9")).unwrap();
    let image = private.dir().join("scratch.img");
    file(&image);
    let error = LifecycleLock::acquire(state.dir(), 1.0, false)
        .err()
        .unwrap();
    assert_eq!(error.code(), Some(ErrorCode::Io));
    assert!(image.exists());
}

fn state() -> (tempfile::TempDir, StateDir) {
    let root = tempfile::tempdir().unwrap();
    let state = StateDir::create(&root.path().join("state")).unwrap();
    platform::write_private(&state.path(StateFile::Config), b"{}").unwrap();
    let (context, _) = workload_context(true);
    let record = json!({
        "format": 1,
        "vm_dir": state.dir(),
        "log_identity": [0, 0],
        "process": null,
        "context": context,
        "publication": null,
        "transaction": null,
        "retiring": null,
    });
    platform::write_private(
        &state.path(StateFile::CapturePlan),
        &serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    (root, state)
}

fn file(path: &Path) {
    platform::write_private(path, b"private capture content").unwrap();
}

#[test]
fn unpublished_capture_is_cleaned_not_rolled_forward() {
    let (_root, state) = state();
    for name in ["openvmm-capture", ".openvmm-capture.staging-123-0-0"] {
        let directory = StateDir::create(&state.dir().join(name)).unwrap();
        for name in SnapshotArtifact::NAMES {
            file(&directory.dir().join(name));
        }
    }
    let output = StateDir::create(&state.dir().join("capture")).unwrap();
    let openvmm = StateDir::create(&output.dir().join(OPENVMM_DIR)).unwrap();
    file(&openvmm.dir().join("memory.bin"));
    for name in [KEY_FILE, DESCRIPTION_FILE, ".key.bin.10.tmp"] {
        file(&output.dir().join(name));
    }
    file(&state.dir().join(".openvmm-microvm-memory-Ab3xY9"));
    file(&state.dir().join(".openvmm-foreign"));
    drop(LifecycleLock::acquire(state.dir(), 1.0, false).unwrap());
    assert!(!state.path(StateFile::CapturePlan).exists());
    for name in [
        "openvmm-capture",
        "capture",
        ".openvmm-capture.staging-123-0-0",
    ] {
        assert!(!state.dir().join(name).exists(), "{name}");
    }
    assert!(state.dir().join(".openvmm-foreign").exists());
}

#[test]
fn crashed_successor_cleanup_preserves_the_hard_linked_source_view_and_retries_safely() {
    let (root, state) = state();
    let source = StateDir::create(&root.path().join("A")).unwrap();
    let view = StateDir::create(&state.dir().join(OPENVMM_DIR)).unwrap();
    file(&source.dir().join("memory.bin"));
    fs::hard_link(
        source.dir().join("memory.bin"),
        view.dir().join("memory.bin"),
    )
    .unwrap();
    let identity = platform::file_id(&source.dir().join("memory.bin")).unwrap();
    let output = StateDir::create(&state.dir().join("openvmm-capture")).unwrap();
    file(&output.dir().join("memory.bin"));
    file(&output.dir().join("foreign"));
    assert!(LifecycleLock::acquire(state.dir(), 1.0, false).is_err());
    assert!(state.path(StateFile::CapturePlan).exists());
    assert!(output.dir().join("memory.bin").exists());
    fs::remove_file(output.dir().join("foreign")).unwrap();
    drop(LifecycleLock::acquire(state.dir(), 1.0, false).unwrap());
    assert!(!output.dir().exists());
    assert!(!state.path(StateFile::CapturePlan).exists());
    assert_eq!(
        platform::file_id(&view.dir().join("memory.bin")).unwrap(),
        identity
    );
    assert_eq!(
        fs::read(source.dir().join("memory.bin")).unwrap(),
        b"private capture content"
    );
}

#[test]
fn cleanup_after_the_named_commit_preserves_the_committed_successor() {
    use crate::host::snapshot::tests::SnapshotFixture;

    let (root, state) = state();
    let store_path = root.path().join("store");
    let store = Store::create(&store_path).unwrap();
    let name = crate::host::cli::snapshots::Name::try_from("B".to_owned()).unwrap();
    let named = store.lock(&name, Deadline::after(1.0)).unwrap();
    let reserved = named.reserve_staging().unwrap();
    let staged = named.stage_reserved(&reserved).unwrap();
    let (snapshot, _) = SnapshotFixture::workload(true);
    for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
        fs::rename(snapshot.dir.join(entry), staged.dir().join(entry)).unwrap();
    }
    let locked = state.lock(Deadline::after(1.0)).unwrap();
    let mut plan = locked.capture_plan().unwrap().unwrap();
    plan.publication = Some(crate::host::cli::store::CapturePublication {
        store: store_path,
        name: name.clone(),
        staging: reserved,
        owned: None,
    });
    locked.write_capture_plan(&plan).unwrap();
    let committed = named.publish(staged).unwrap();
    let identity = platform::file_id(&committed.dir.join(OPENVMM_DIR).join("memory.bin")).unwrap();
    drop((locked, named));
    drop(LifecycleLock::acquire(state.dir(), 1.0, false).unwrap());
    let retained = store
        .lock(&name, Deadline::after(1.0))
        .unwrap()
        .open()
        .unwrap();
    assert_eq!(
        platform::file_id(&retained.dir.join(OPENVMM_DIR).join("memory.bin")).unwrap(),
        identity
    );
    assert!(!state.path(StateFile::CapturePlan).exists());
}

#[test]
fn cleanup_preserves_foreign_or_linked_entries_and_keeps_its_plan() {
    let (root, state) = state();
    let output = StateDir::create(&state.dir().join("openvmm-capture")).unwrap();
    file(&output.dir().join("memory.bin"));
    file(&output.dir().join("foreign"));
    let error = LifecycleLock::acquire(state.dir(), 1.0, false)
        .err()
        .unwrap();
    assert_eq!(error.code(), Some(ErrorCode::ForeignFiles));
    assert!(output.dir().join("memory.bin").exists());
    assert!(state.path(StateFile::CapturePlan).exists());
    fs::remove_file(output.dir().join("foreign")).unwrap();
    let external = root.path().join("external");
    file(&external);
    #[cfg(unix)]
    {
        let linked = state.dir().join(".openvmm-microvm-memory-Ab3xY9");
        fs::hard_link(&external, &linked).unwrap();
        let error = LifecycleLock::acquire(state.dir(), 1.0, false)
            .err()
            .unwrap();
        assert_eq!(error.code(), Some(ErrorCode::ForeignFiles));
        assert!(external.exists());
        assert!(output.dir().join("memory.bin").exists());
        fs::remove_file(&linked).unwrap();
        std::os::unix::fs::symlink(&external, &linked).unwrap();
        assert!(LifecycleLock::acquire(state.dir(), 1.0, false).is_err());
        assert!(external.exists());
        fs::remove_file(&linked).unwrap();
    }
    drop(LifecycleLock::acquire(state.dir(), 1.0, false).unwrap());
    assert!(!output.dir().exists());
    assert!(external.exists());
}

#[test]
fn cleanup_accepts_only_internal_ram_aliases_and_requires_a_plan() {
    let (_root, state) = state();
    let output = StateDir::create(&state.dir().join("openvmm-capture")).unwrap();
    let memory = state.dir().join(".openvmm-microvm-memory-Ab3xY9");
    file(&memory);
    fs::hard_link(&memory, output.dir().join("memory.bin")).unwrap();
    let locked = state.lock(Deadline::after(1.0)).unwrap();
    cleanup(&locked).unwrap();
    assert!(!memory.exists());
    assert!(!output.dir().exists());
    file(&memory);
    cleanup(&locked).unwrap();
    assert!(memory.exists());
}

#[test]
fn crash_during_store_staging_removes_only_the_recorded_entry() {
    let (root, state) = state();
    let store = Store::create(&root.path().join("store")).unwrap();
    let name = crate::host::cli::snapshots::Name::try_from("B".to_owned()).unwrap();
    let named = store.lock(&name, Deadline::after(1.0)).unwrap();
    let reserved = named.reserve_staging().unwrap();
    let staged = named.stage_reserved(&reserved).unwrap();
    let openvmm = StateDir::create(&staged.dir().join(OPENVMM_DIR)).unwrap();
    file(&openvmm.dir().join("memory.bin"));
    file(&staged.dir().join(KEY_FILE));
    let other = named.stage().unwrap();
    file(&other.dir().join(DESCRIPTION_FILE));
    let locked = state.lock(Deadline::after(1.0)).unwrap();
    let mut plan = locked.capture_plan().unwrap().unwrap();
    plan.publication = Some(crate::host::cli::store::CapturePublication {
        store: root.path().join("store"),
        name,
        staging: reserved,
        owned: None,
    });
    locked.write_capture_plan(&plan).unwrap();
    drop((locked, named));
    // The destination lock is also the cleanup lock, in lifecycle -> snapshot order.
    drop(LifecycleLock::acquire(state.dir(), 1.0, false).unwrap());
    assert!(!staged.dir().exists());
    assert!(other.dir().join(DESCRIPTION_FILE).exists());
    assert!(!state.path(StateFile::CapturePlan).exists());
}

#[test]
fn missing_store_or_staging_does_not_block_local_capture_cleanup() {
    for missing in ["root", "staging"] {
        let (root, state) = state();
        let store_path = root.path().join("store");
        let store = Store::create(&store_path).unwrap();
        let name = crate::host::cli::snapshots::Name::try_from("B".to_owned()).unwrap();
        let named = store.lock(&name, Deadline::after(1.0)).unwrap();
        let reserved = named.reserve_staging().unwrap();
        let probe = state.dir().join(reserved.as_str());
        StateDir::create(&probe).unwrap();
        let output = StateDir::create(&state.dir().join("openvmm-capture")).unwrap();
        file(&output.dir().join("memory.bin"));
        let locked = state.lock(Deadline::after(1.0)).unwrap();
        let mut plan = locked.capture_plan().unwrap().unwrap();
        plan.publication = Some(crate::host::cli::store::CapturePublication {
            store: store_path.clone(),
            name,
            staging: reserved,
            owned: None,
        });
        locked.write_capture_plan(&plan).unwrap();
        drop((locked, named));
        drop(store);
        if missing == "root" {
            fs::rename(&store_path, root.path().join("moved-store")).unwrap();
        } else {
            fs::remove_dir(store_path.join("staging")).unwrap();
        }
        drop(LifecycleLock::acquire(state.dir(), 1.0, false).unwrap());
        assert!(!probe.exists());
        assert!(!output.dir().exists());
        assert!(!state.path(StateFile::CapturePlan).exists());
        LifecycleLock::acquire(state.dir(), 1.0, false)
            .unwrap()
            .remove(1.0)
            .unwrap();
        assert!(!state.dir().exists());
    }
}
