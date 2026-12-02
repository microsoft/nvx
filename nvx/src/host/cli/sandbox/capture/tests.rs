use super::*;
use crate::host::cli::deadline::Deadline;
use crate::host::cli::sandbox::lock::LifecycleLock;
use crate::host::cli::store::{StateDir, StateFile};
use crate::host::snapshot::tests::workload_context;
use serde_json::json;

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
