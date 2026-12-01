use super::*;

fn state_dir(directory: &tempfile::TempDir) -> PathBuf {
    let state = directory.path().join("state");
    StateDir::create(&state).unwrap();
    state
}

#[test]
fn the_lock_excludes_other_holders_until_released() {
    let directory = tempfile::tempdir().unwrap();
    let state = state_dir(&directory);
    std::fs::write(state.join(CONFIG_NAME), "{}").unwrap();
    let held = LifecycleLock::acquire(&state, 10.0, false).unwrap();
    let started = std::time::Instant::now();
    let error = LifecycleLock::acquire(&state, 0.1, false).err().unwrap();
    assert!(started.elapsed() >= std::time::Duration::from_millis(100));
    assert_eq!(error.code(), Some(ErrorCode::SandboxBusy));
    assert_eq!(
        error.message(),
        Some("another lifecycle transition of the sandbox is still in progress")
    );
    drop(held);
    drop(LifecycleLock::acquire(&state, 10.0, false).unwrap());
}

#[test]
fn missing_state_directories_are_created_by_provision_alone() {
    let directory = tempfile::tempdir().unwrap();
    let state = state_dir(&directory);
    let missing = state.join("missing");
    let error = LifecycleLock::acquire(&missing, 1.0, false).err().unwrap();
    assert_eq!(error.code(), Some(ErrorCode::SandboxNotProvisioned));
    assert_eq!(
        error.message().unwrap(),
        format!(
            "sandbox state path is not a plain directory: {}",
            missing.display()
        )
    );
    // A provision creates the directory that deprovision removed meanwhile, and its parents.
    let nested = missing.join("nested");
    drop(LifecycleLock::acquire(&nested, 1.0, true).unwrap());
    assert!(nested.is_dir());
}

#[cfg(unix)]
#[test]
fn directories_that_others_may_access_are_refused() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let state = state_dir(&directory);
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
    let error = LifecycleLock::acquire(&state, 1.0, false).err().unwrap();
    assert_eq!(
        error.message().unwrap(),
        format!(
            "the sandbox store {} is accessible to other users (mode 755)",
            state.display()
        )
    );
}

#[cfg(windows)]
#[test]
fn provision_refuses_an_inherited_vm_directory_without_changing_it() {
    let directory = tempfile::tempdir().unwrap();
    let parent = directory.path().join("private-parent");
    StateDir::create(&parent).unwrap();
    let state = parent.join("inherited");
    std::fs::create_dir(&state).unwrap();
    StateDir::open(&state).unwrap();
    let refusal = VmDir::open(&state).unwrap_err().to_string();
    let identity = platform::file_id(&state).unwrap();
    std::fs::write(state.join("foreign.txt"), "keep").unwrap();
    let error = LifecycleLock::acquire(&state, 1.0, true).err().unwrap();
    assert_eq!(error.code(), Some(ErrorCode::Io));
    assert!(
        error
            .message()
            .unwrap()
            .contains("sandbox state directory must be a private VM directory")
    );
    assert_eq!(platform::file_id(&state).unwrap(), identity);
    assert_eq!(VmDir::open(&state).unwrap_err().to_string(), refusal);
    assert_eq!(
        std::fs::read_to_string(state.join("foreign.txt")).unwrap(),
        "keep"
    );
    assert!(!state.join(CONFIG_NAME).exists());
    let entries: Vec<_> = std::fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, [std::ffi::OsString::from("foreign.txt")]);
}

/// A deprovision requires a VM directory only of a restored sandbox, to remove its view, and
/// removes a cold sandbox whose state directory the store accepts but a VM directory would not.
#[cfg(windows)]
#[test]
fn deprovision_removes_a_cold_sandbox_whose_state_directory_is_no_vm_directory() {
    let directory = tempfile::tempdir().unwrap();
    let parent = directory.path().join("private-parent");
    StateDir::create(&parent).unwrap();
    let state = parent.join("inherited");
    std::fs::create_dir(&state).unwrap();
    VmDir::open(&state).unwrap_err();
    std::fs::write(state.join(CONFIG_NAME), "{}").unwrap();
    let artifacts = super::super::Artifacts { root: None };
    super::super::lifecycle::deprovision(state.to_str().unwrap(), &artifacts, 5.0).unwrap();
    assert!(!state.exists());
}

#[test]
fn removals_refuse_live_records_and_keep_foreign_files() {
    let directory = tempfile::tempdir().unwrap();
    let state = state_dir(&directory);
    std::fs::write(state.join(CONFIG_NAME), "{}").unwrap();
    for record in [StateFile::Journal, StateFile::Runtime] {
        let lock = LifecycleLock::acquire(&state, 10.0, false).unwrap();
        let path = state.join(record.name());
        std::fs::write(&path, "{}").unwrap();
        let error = lock.remove(10.0).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::SandboxRunning));
        assert_eq!(
            error.message(),
            Some("sandbox must be stopped before deprovision")
        );
        assert!(path.exists());
        assert!(state.join(CONFIG_NAME).exists());
        std::fs::remove_file(path).unwrap();
    }
    std::fs::write(state.join("exec.lock"), "owned").unwrap();
    let foreign_exec_names = [
        "exec.lock.foreign",
        ".exec.lock.42.tmp",
        ".exec.lock.x.tmp",
        ".exec.lock.42.tmp.more",
    ];
    for name in foreign_exec_names {
        std::fs::write(state.join(name), "keep").unwrap();
    }
    std::fs::write(state.join("foreign.txt"), "keep").unwrap();
    let lock = LifecycleLock::acquire(&state, 10.0, false).unwrap();
    let error = lock.remove(10.0).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::ForeignFiles));
    assert_eq!(
        std::fs::read_to_string(state.join("foreign.txt")).unwrap(),
        "keep"
    );
    for name in foreign_exec_names {
        assert_eq!(std::fs::read_to_string(state.join(name)).unwrap(), "keep");
    }
    assert!(!state.join("exec.lock").exists());
    assert!(!state.join(CONFIG_NAME).exists());
    assert!(!state.join(StateFile::Lock.name()).exists());
}

/// Only the name that Linux's NFS client gives a removed file that is still open, `.nfs` and 24
/// lowercase hexadecimal digits, keeps the emptied directory as NVX's: another entry whose name
/// starts with `.nfs`, even with hexadecimal digits alone, is foreign at once, rather than waited
/// for until the removal times out.
#[test]
fn removals_keep_foreign_files_whose_names_start_with_nfs() {
    let directory = tempfile::tempdir().unwrap();
    let state = state_dir(&directory);
    std::fs::write(state.join(CONFIG_NAME), "{}").unwrap();
    std::fs::create_dir(state.join(".nfs-user-data")).unwrap();
    let files = [".nfsrc", ".nfs1"];
    for name in files {
        std::fs::write(state.join(name), "keep").unwrap();
    }
    let lock = LifecycleLock::acquire(&state, 10.0, false).unwrap();
    let error = lock.remove(1.0).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::ForeignFiles));
    let message = error.message().unwrap();
    assert!(
        message.starts_with("sandbox state directory contains files not owned by NVX: "),
        "{message}"
    );
    for name in [".nfs-user-data", ".nfsrc", ".nfs1"] {
        assert!(message.contains(name), "{message}");
    }
    assert!(state.join(".nfs-user-data").is_dir());
    for name in files {
        assert_eq!(std::fs::read_to_string(state.join(name)).unwrap(), "keep");
    }
    assert!(!state.join(CONFIG_NAME).exists());
}

/// A removed file that Linux's NFS client keeps under the name that it gives it, `.nfs` and 24
/// lowercase hexadecimal digits, until its last handle closes, keeps the emptied directory: the
/// removal waits for it to go, then removes the directory.
#[test]
fn removals_wait_for_a_file_that_nfs_keeps_for_its_last_handle() {
    let directory = tempfile::tempdir().unwrap();
    let state = state_dir(&directory);
    std::fs::write(state.join(CONFIG_NAME), "{}").unwrap();
    // As Linux names one: 16 hexadecimal digits of the file's ID, then 8 of a counter.
    let renamed = state.join(".nfs000000000012d68700000001");
    std::fs::write(&renamed, "lock").unwrap();
    let lock = LifecycleLock::acquire(&state, 10.0, false).unwrap();
    let closer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        std::fs::remove_file(renamed).unwrap();
    });
    lock.remove(10.0).unwrap();
    closer.join().unwrap();
    assert!(!state.exists());
}

#[test]
fn removal_cleans_owned_temporaries_without_touching_a_neighbour() {
    let directory = tempfile::tempdir().unwrap();
    let state = state_dir(&directory);
    let neighbour = directory.path().join("neighbour");
    StateDir::create(&neighbour).unwrap();
    std::fs::write(neighbour.join(CONFIG_NAME), "neighbour").unwrap();
    std::fs::write(state.join(CONFIG_NAME), "{}").unwrap();
    for name in [
        ".runtime.json.42.tmp",
        ".config.json.0123456789abcdef0123456789abcdef.tmp",
        ".tmpAb12Cd",
        "openvmm.log",
        "outcome.json",
        "control.capability",
        "exec.lock",
    ] {
        std::fs::write(state.join(name), "owned").unwrap();
    }
    let lock = LifecycleLock::acquire(&state, 10.0, false).unwrap();
    lock.remove(10.0).unwrap();
    assert!(!state.exists());
    assert_eq!(
        std::fs::read_to_string(neighbour.join(CONFIG_NAME)).unwrap(),
        "neighbour"
    );
}

/// A file whose name only resembles that of a staging file of NVX, which NVX never writes, is a
/// file that NVX does not own: a removal keeps it, and names it among them (microsoft/nvx#2498).
#[test]
fn removals_keep_foreign_files_named_like_staging_files() {
    let directory = tempfile::tempdir().unwrap();
    let state = state_dir(&directory);
    std::fs::write(state.join(CONFIG_NAME), "{}").unwrap();
    let files = [
        ".runtime.json.007.tmp",
        ".launch.json.18446744073709551616.tmp",
        ".config.json.0123456789ABCDEF0123456789ABCDEF.tmp",
    ];
    for name in files {
        std::fs::write(state.join(name), "keep").unwrap();
    }
    let lock = LifecycleLock::acquire(&state, 10.0, false).unwrap();
    let error = lock.remove(1.0).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::ForeignFiles));
    let message = error.message().unwrap();
    for name in files {
        assert!(message.contains(name), "{message}");
        assert_eq!(std::fs::read_to_string(state.join(name)).unwrap(), "keep");
    }
    assert!(!state.join(CONFIG_NAME).exists());
}

#[test]
fn removals_remove_the_state_directory() {
    let directory = tempfile::tempdir().unwrap();
    let state = state_dir(&directory);
    std::fs::write(state.join(CONFIG_NAME), "{}").unwrap();
    let lock = LifecycleLock::acquire(&state, 10.0, false).unwrap();
    lock.remove(10.0).unwrap();
    assert!(!state.exists());
    let error = LifecycleLock::acquire(&state, 1.0, false).err().unwrap();
    assert_eq!(error.code(), Some(ErrorCode::SandboxNotProvisioned));
    assert_eq!(
        error.message().unwrap(),
        format!(
            "sandbox state path is not a plain directory: {}",
            state.display()
        )
    );
}
