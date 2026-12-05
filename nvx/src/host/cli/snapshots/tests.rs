use std::fs;
use std::path::Path;

use super::*;
use crate::host::snapshot::tests::{RestoreFixture, SnapshotFixture};
use crate::host::snapshot::{DESCRIPTION_FILE, KEY_FILE, MANIFEST_NAME, OPENVMM_DIR};
use crate::host::tests::released;

fn name(value: &str) -> Name {
    Name::try_from(value.to_owned()).unwrap()
}

fn staged(locked: &LockedSnapshot<'_>) -> StateDir {
    let fixture = SnapshotFixture::new();
    let staged = locked.stage().unwrap();
    for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
        fs::rename(fixture.dir.join(entry), staged.dir().join(entry)).unwrap();
    }
    staged
}

fn link_directory(link: &Path, target: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    crate::host::tests::junction(link, target);
}

#[test]
fn names_are_bounded_portable_components_with_distinct_mappings() {
    for invalid in [
        "",
        ".",
        "..",
        ".hidden",
        "../escape",
        "a/b",
        "a\\b",
        "a:b",
        "a b",
        "a\nb",
        "snapshot\u{e9}",
    ] {
        assert!(Name::try_from(invalid.to_owned()).is_err(), "{invalid:?}");
    }
    assert!(Name::try_from("a".repeat(65)).is_err());
    assert!(Name::try_from("a".repeat(64)).is_ok());
    let root = tempfile::tempdir().unwrap();
    let store = Store::create(&root.path().join("store")).unwrap();
    let mut mapped = Vec::new();
    for valid in ["a", "CON", "con.", "A", "name.1-2_3"] {
        let held = store.lock(&name(valid), Deadline::after(0.0)).unwrap();
        assert_eq!(held.dir.parent(), Some(store.entries.dir()));
        assert!(!held.dir.exists());
        assert!(!held._lock.dir().starts_with(&held.dir));
        mapped.push(
            held.dir
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_ascii_lowercase(),
        );
    }
    mapped.sort();
    mapped.dedup();
    assert_eq!(mapped.len(), 5);
}

#[test]
fn publication_is_strict_whole_and_cannot_replace_or_move_a_published_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::create(&root.path().join("store")).unwrap();
    let held = store.lock(&name("first"), Deadline::after(0.0)).unwrap();
    let pending = staged(&held);
    fs::write(pending.dir().join("log"), b"not a snapshot entry").unwrap();
    assert!(held.publish(pending.clone()).is_err());
    assert!(pending.dir().exists());
    assert!(!held.dir.exists());
    fs::remove_file(pending.dir().join("log")).unwrap();
    let expected = Snapshot::open(pending.dir()).unwrap();
    let key = fs::read(pending.dir().join(KEY_FILE)).unwrap();
    let published = held.publish(pending.clone()).unwrap();
    assert!(!pending.dir().exists());
    assert_eq!(published.key(), expected.key());
    assert_eq!(published.manifest(), expected.manifest());
    let mut entries: Vec<_> = fs::read_dir(&held.dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    entries.sort();
    assert_eq!(entries, [KEY_FILE, OPENVMM_DIR, DESCRIPTION_FILE]);
    let files = [
        held.dir.join(KEY_FILE),
        held.dir.join(DESCRIPTION_FILE),
        held.dir.join(OPENVMM_DIR).join(MANIFEST_NAME),
        held.dir.join(OPENVMM_DIR).join("memory.bin"),
        held.dir.join(OPENVMM_DIR).join("state.bin"),
    ];
    let unchanged = || {
        files
            .iter()
            .map(|path| {
                let metadata = fs::metadata(path).unwrap();
                (
                    platform::file_id(path).unwrap(),
                    metadata.len(),
                    metadata.modified().unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let before = unchanged();
    let replacement = staged(&held);
    assert!(held.publish(replacement.clone()).is_err());
    assert!(replacement.dir().exists());
    assert!(held.publish(StateDir::open(&held.dir).unwrap()).is_err());
    assert_eq!(fs::read(held.dir.join(KEY_FILE)).unwrap(), key);
    assert_eq!(
        fs::read(held.dir.join(DESCRIPTION_FILE)).unwrap(),
        b"not JSON"
    );
    assert_eq!(held.open().unwrap().key(), published.key());
    assert_eq!(unchanged(), before);
}

#[test]
fn instance_publication_inspects_both_sides_without_granting_a_clone_or_view_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::create(&root.path().join("store")).unwrap();
    let held = store.lock(&name("instance"), Deadline::after(1.0)).unwrap();
    let staged = held.stage().unwrap();
    let (fixture, _) = SnapshotFixture::instance(false);
    for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
        fs::rename(fixture.dir.join(entry), staged.dir().join(entry)).unwrap();
    }
    let stored = held
        .publish_tracked(staged)
        .map_err(|error| error.error)
        .unwrap();
    assert_eq!(
        stored.key().tier(),
        crate::host::snapshot::SnapshotTier::InstanceCheckpoint
    );
    let error = held.open().unwrap_err();
    assert!(error.message().unwrap().contains("instance-checkpoint"));
    let path = root.path().join("vm");
    crate::host::vm::create_private_dir(&path).unwrap();
    let vm = VmDir::open(&path).unwrap();
    let view = path.join(OPENVMM_DIR);
    crate::host::vm::create_private_dir(&view).unwrap();
    for artifact in stored.manifest().artifacts() {
        fs::hard_link(
            held.dir.join(OPENVMM_DIR).join(artifact.name),
            view.join(artifact.name),
        )
        .unwrap();
    }
    let error = held.remove_view(&vm).unwrap_err();
    assert!(error.message().unwrap().contains("instance-checkpoint"));
    assert_eq!(
        fs::read_dir(view).unwrap().count(),
        stored.manifest().artifacts().len()
    );
    assert!(!held.dir.join(OPENVMM_DIR).join("resume.claim").exists());
}

#[test]
fn invalid_or_linked_directories_never_publish_or_open() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::create(&root.path().join("store")).unwrap();
    let held = store.lock(&name("first"), Deadline::after(0.0)).unwrap();
    let pending = staged(&held);
    crate::host::platform::write_private(&pending.dir().join(KEY_FILE), b"bad key").unwrap();
    assert!(held.publish(pending.clone()).is_err());
    assert!(!held.dir.exists());
    let valid = staged(&held);
    let expected = Snapshot::open(valid.dir()).unwrap();
    let identity = platform::file_id(valid.dir()).unwrap();
    let key = fs::read(valid.dir().join(KEY_FILE)).unwrap();
    let linked = held.stage().unwrap();
    fs::remove_dir(linked.dir()).unwrap();
    link_directory(linked.dir(), valid.dir());
    assert!(held.publish(linked).is_err());
    assert!(!held.dir.exists());
    link_directory(&held.dir, valid.dir());
    assert!(held.open().is_err());
    assert!(held.publish(staged(&held)).is_err());
    assert_eq!(platform::file_id(valid.dir()).unwrap(), identity);
    assert_eq!(fs::read(valid.dir().join(KEY_FILE)).unwrap(), key);
    assert_eq!(Snapshot::open(valid.dir()).unwrap().key(), expected.key());
    let alias = root.path().join("alias");
    link_directory(&alias, store.root.dir());
    assert!(Store::create(&alias).is_err());
}

#[test]
fn opening_a_name_that_the_store_does_not_hold_fails_as_not_found_naming_the_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::create(&root.path().join("store")).unwrap();
    let held = store.lock(&name("absent"), Deadline::after(0.0)).unwrap();
    let error = held.open().unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NotFound), "{error:?}");
    let expected = format!(
        "the snapshot store {} holds no snapshot named absent",
        store.root.dir().display()
    );
    assert_eq!(error.message(), Some(expected.as_str()));
}

#[test]
fn exclusive_snapshot_locks_wait_and_other_names_remain_independent() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::create(&root.path().join("store")).unwrap();
    let first = store.lock(&name("first"), Deadline::after(0.0)).unwrap();
    let other_handle = Store::create(store.root.dir()).unwrap();
    assert!(matches!(
        other_handle.lock(&name("first"), Deadline::after(0.0)),
        Err(Exit::Error {
            code: ErrorCode::SandboxBusy,
            ..
        })
    ));
    let second = store.lock(&name("second"), Deadline::after(0.0)).unwrap();
    assert_ne!(first._lock.dir(), second._lock.dir());
    drop(first);
    assert!(released(|| {
        other_handle
            .lock(&name("first"), Deadline::after(0.0))
            .is_ok()
    }));
    assert_eq!(fs::read_dir(store.entries.dir()).unwrap().count(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn shared_directories_and_linked_locks_are_refused_without_restricting_them() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let root = tempfile::tempdir().unwrap();
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(Store::create(&shared).is_err());
    assert_eq!(
        fs::metadata(&shared).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let store = Store::create(&root.path().join("store")).unwrap();
    let held = store.lock(&name("first"), Deadline::after(0.0)).unwrap();
    let pending = staged(&held);
    fs::set_permissions(pending.dir(), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(held.publish(pending).is_err());
    let lock = held._lock.path(super::super::store::StateFile::Lock);
    drop(held);
    fs::remove_file(&lock).unwrap();
    let target = root.path().join("target");
    fs::write(&target, b"unchanged").unwrap();
    symlink(&target, &lock).unwrap();
    assert!(store.lock(&name("first"), Deadline::after(0.0)).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"unchanged");
}

#[cfg(windows)]
#[test]
fn shared_directory_acls_are_refused_before_publication() {
    use std::process::{Command, Stdio};

    let allow_everyone = |path: &Path| {
        let status = crate::host::tests::spawn_locked(
            Command::new("icacls")
                .arg(path)
                .args(["/grant", "*S-1-1-0:(OI)(CI)(F)"])
                .stdout(Stdio::null()),
        )
        .unwrap()
        .wait()
        .unwrap();
        assert!(status.success());
    };
    let root = tempfile::tempdir().unwrap();
    let shared = StateDir::create(&root.path().join("shared")).unwrap();
    allow_everyone(shared.dir());
    assert!(Store::create(shared.dir()).is_err());
    assert!(platform::check_store_dir(shared.dir()).unwrap().is_some());
    let store = Store::create(&root.path().join("store")).unwrap();
    let held = store.lock(&name("first"), Deadline::after(0.0)).unwrap();
    let pending = staged(&held);
    allow_everyone(&pending.dir().join(OPENVMM_DIR));
    assert!(held.publish(pending.clone()).is_err());
    assert!(pending.dir().exists());
    assert!(!held.dir.exists());
}

/// Parses the `snapshot` command line `arguments`.
fn command(arguments: &[&str]) -> Result<(Command, Vec<String>)> {
    parse(
        &arguments
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect::<Vec<_>>(),
    )
}

#[test]
fn checkpoint_requires_a_same_filesystem_and_uses_only_owned_staging_basenames() {
    require_checkpoint_filesystem(1, 1).unwrap();
    let error = require_checkpoint_filesystem(1, 2).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported));
    assert!(error.message().unwrap().contains("same filesystem"));
    for name in [
        "../snapshot",
        ".snapshot.x.tmp",
        "/snapshot",
        ".snapshot.0123456789abcdef0123456789abcdef.tmp/extra",
        ".snapshot.0123456789ABCDEF0123456789abcdef.tmp",
    ] {
        assert!(StagingName::try_from(name.to_owned()).is_err());
    }
}

#[test]
fn restore_resolution_uses_the_callers_deadline_even_before_receipt_inspection() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::create(&root.path().join("store")).unwrap();
    let snapshot_name = name("A");
    let named = store.lock(&snapshot_name, Deadline::after(1.0)).unwrap();
    named.publish(staged(&named)).unwrap();
    drop(named);
    let state = root.path().join("target");
    for timeout in [0.02, 2.0] {
        let path = store.root.dir().to_owned();
        let snapshot = snapshot_name.clone();
        let (ready, held) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let store = Store::open(&path).unwrap();
            let _named = store.lock(&snapshot, Deadline::after(1.0)).unwrap();
            ready.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
        });
        held.recv().unwrap();
        let result = restore_source(
            snapshot_name.clone(),
            store.root.dir().to_str().unwrap(),
            &sandbox::Options {
                state_dir: Some(state.to_str().unwrap().to_owned()),
                timeout,
                ..Default::default()
            },
        );
        holder.join().unwrap();
        if timeout < 1.0 {
            assert_eq!(result.unwrap_err().code(), Some(ErrorCode::SandboxBusy));
        } else {
            assert_eq!(result.unwrap().0.snapshot, snapshot_name);
        }
        assert!(!state.exists());
    }
}

#[test]
fn persistent_restore_resolves_instance_family_without_clone_authority_or_new_state() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::create(&root.path().join("store")).unwrap();
    let snapshot_name = name("A");
    let named = store.lock(&snapshot_name, Deadline::after(1.0)).unwrap();
    let (fixture, _) = SnapshotFixture::instance(false);
    let staged = named.stage().unwrap();
    for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
        fs::rename(fixture.dir.join(entry), staged.dir().join(entry)).unwrap();
    }
    let stored = named.publish(staged).unwrap();
    let artifact = stored.key().workload().unwrap().artifact_id;
    drop(named);
    let state = root.path().join("state");
    let options = sandbox::Options {
        state_dir: Some(state.to_str().unwrap().to_owned()),
        ..Default::default()
    };
    let (source, _) =
        restore_source(snapshot_name, store.root.dir().to_str().unwrap(), &options).unwrap();
    assert!(
        matches!(source.mode, SourceMode::Instance { artifact_id, .. } if artifact_id == artifact)
    );
    assert!(source.require_clone().is_err());
    assert!(!state.exists());
}

#[test]
fn instance_restore_refuses_explicit_captured_setting_overrides_before_provisioning() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::create(&root.path().join("store")).unwrap();
    let snapshot_name = name("A");
    let named = store.lock(&snapshot_name, Deadline::after(1.0)).unwrap();
    let (fixture, _) = SnapshotFixture::instance(true);
    let staged = named.stage().unwrap();
    for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
        fs::rename(fixture.dir.join(entry), staged.dir().join(entry)).unwrap();
    }
    named.publish(staged).unwrap();
    drop(named);
    let state = root.path().join("state");
    for (flag, value) in [
        ("--memory-mib", "512"),
        ("--hostname", "override"),
        ("--entrypoint", "/bin/true"),
        ("--upper", "ram"),
    ] {
        let (parsed, extras) = command(&[
            "restore",
            "A",
            "--store-dir",
            store.root.dir().to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            flag,
            value,
        ])
        .unwrap();
        assert!(extras.is_empty());
        let error = run(None, parsed).unwrap_err();
        assert!(error.to_string().contains(flag), "{error}");
        assert!(!state.exists());
        assert!(store.entries.dir().join("41/openvmm/memory.bin").exists());
    }
}

#[test]
fn release_parser_has_no_force_or_state_override_and_requires_a_store() {
    let (parsed, extras) =
        command(&["release", "A", "--store-dir", "store", "--timeout", "2"]).unwrap();
    assert!(matches!(parsed, Command::Release(_)));
    assert!(extras.is_empty());
    assert!(command(&["release", "A"]).is_err());
    assert!(command(&["release", "A", "--store-dir", "store", "--timeout", "nan"]).is_err());
    let (_, extras) = command(&["release", "A", "--store-dir", "store", "--force"]).unwrap();
    assert_eq!(extras, ["--force"]);
}

#[cfg(target_os = "linux")]
#[test]
fn reservation_release_is_idempotent_and_never_deletes_a_named_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::create(&root.path().join("store")).unwrap();
    let held = store.lock(&name("A"), Deadline::after(1.0)).unwrap();
    held.publish(staged(&held)).unwrap();
    let key = fs::read(held.dir.join(KEY_FILE)).unwrap();
    drop(held);
    for _ in 0..2 {
        let (parsed, extras) = command(&[
            "release",
            "A",
            "--store-dir",
            store.root.dir().to_str().unwrap(),
        ])
        .unwrap();
        assert!(extras.is_empty());
        run(None, parsed).unwrap();
        assert_eq!(
            fs::read(store.entries.dir().join("41/key.bin")).unwrap(),
            key
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn public_release_retains_a_live_transaction_and_releases_only_strict_gone_state() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::create(&root.path().join("store")).unwrap();
    let snapshot_name = name("A");
    let held = store.lock(&snapshot_name, Deadline::after(1.0)).unwrap();
    let (fixture, _) = SnapshotFixture::instance(true);
    let staging = held.stage().unwrap();
    for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
        fs::rename(fixture.dir.join(entry), staging.dir().join(entry)).unwrap();
    }
    held.publish(staging).unwrap();
    let state = StateDir::create(&root.path().join("state")).unwrap();
    let locked = state.inspect_lock().unwrap();
    let _owned = held.transfer(&locked).unwrap();
    drop(held);
    let release = || {
        command(&[
            "release",
            "A",
            "--store-dir",
            store.root.dir().to_str().unwrap(),
        ])
        .unwrap()
        .0
    };
    let error = run(None, release()).unwrap_err();
    assert!(error.to_string().contains("consumed by sandbox"));
    assert!(store.transfers.dir().join("41.json").exists());
    let moved = root.path().join("moved-state");
    fs::rename(state.dir(), &moved).unwrap();
    run(None, release()).unwrap();
    assert!(!store.transfers.dir().join("41.json").exists());
    assert!(moved.join("openvmm/memory.bin").exists());
}

#[test]
fn the_snapshot_parser_selects_capture_or_a_restore_with_the_options_of_a_provision() {
    let Ok((Command::Capture(_), extras)) = command(&["capture", "name", "--store-dir", "store"])
    else {
        panic!("capture parses");
    };
    assert!(extras.is_empty());
    let layer = "distro,image.gpt,11111111-1111-1111-1111-111111111111";
    let Ok((Command::Restore(options), extras)) = command(&[
        "restore",
        "name",
        "--store-dir",
        "store",
        "--state-dir",
        "state",
        "--layer",
        layer,
        "--layer-format",
        "gpt",
        "--upper",
        "ram",
        "--ram-upper-percent",
        "25",
        "--entrypoint",
        "/bin/echo",
        "--arg",
        "restored",
        "--workload-user",
        "1000:1001",
    ]) else {
        panic!("restore parses");
    };
    assert!(extras.is_empty());
    assert_eq!(options.name, Some(name("name")));
    assert_eq!(options.store_dir, "store");
    let sandbox = options.sandbox;
    assert_eq!(sandbox.operation, SandboxOperation::Provision);
    assert_eq!(sandbox.state_dir.as_deref(), Some("state"));
    assert_eq!(sandbox.layers.len(), 1);
    // The restored sandbox's typed record takes provision's image format and RAM upper cap.
    assert_eq!(
        sandbox.layer_format,
        Some(crate::host::sandbox::distro::DistroFormat::Gpt)
    );
    assert_eq!(sandbox.upper, Some(crate::protocol::root::RootUpper::Ram));
    assert_eq!(sandbox.ram_upper_percent, Some(25));
    assert_eq!(
        (sandbox.entrypoint.as_str(), sandbox.args.as_slice()),
        ("/bin/echo", ["restored".to_owned()].as_slice())
    );
    assert_eq!(sandbox.workload_user, (1000, 1001));
    // A restore needs its snapshot, its store, and its sandbox's state directory.
    for arguments in [
        &["restore", "name", "--state-dir", "state"][..],
        &["restore", "name", "--store-dir", "store"],
        &["restore", "--store-dir", "store", "--state-dir", "state"],
        &[
            "restore",
            "../escape",
            "--store-dir",
            "store",
            "--state-dir",
            "state",
        ],
        &["bogus"],
    ] {
        let Err(Exit::Usage { code, .. }) = command(arguments) else {
            panic!("{arguments:?} is a usage error");
        };
        let expected = if arguments.contains(&"../escape") || arguments == ["bogus"] {
            ErrorCode::ArgumentInvalid
        } else {
            ErrorCode::ArgumentMissing
        };
        assert_eq!(code, expected, "{arguments:?}");
    }
    // A restore's sandbox runs no execution and boots nothing cold, so it takes none of their
    // options.
    for option in NOT_RESTORED {
        let Ok((_, extras)) = command(&[
            "restore",
            "name",
            "--store-dir",
            "store",
            "--state-dir",
            "state",
            option,
        ]) else {
            panic!("{option} parses as an unrecognized argument");
        };
        assert_eq!(extras, [option], "{option}");
    }
    for arguments in [
        &["--help"][..],
        &["restore", "--help"],
        &["capture", "--help"],
    ] {
        assert!(
            matches!(command(arguments), Err(Exit::Help(_))),
            "{arguments:?}"
        );
    }
    RESTORE_SYNTAX.assert_lists(&restore_options());
}

#[test]
fn a_restore_refuses_a_state_directory_in_its_snapshot_store_before_it_provisions() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("store");
    let state = store.join("snapshots").join(hex(b"first"));
    let Ok((Command::Restore(options), _)) = command(&[
        "restore",
        "first",
        "--store-dir",
        store.to_str().unwrap(),
        "--state-dir",
        state.to_str().unwrap(),
    ]) else {
        panic!("restore parses");
    };
    let error = restore(None, *options).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
    assert!(!store.exists());
}

#[test]
fn a_restore_refuses_a_workload_that_is_not_a_valid_exec_request_before_it_provisions() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("store");
    let state = root.path().join("state");
    let restore_of = [
        "restore",
        "first",
        "--store-dir",
        store.to_str().unwrap(),
        "--state-dir",
        state.to_str().unwrap(),
    ];
    for (workload, expected) in [
        (
            &["--entrypoint", "echo"][..],
            "managed exec entrypoint must be absolute",
        ),
        (
            &["--arg", "x"].repeat(64)[..],
            "managed exec requires 1 through 64 arguments",
        ),
    ] {
        let Ok((Command::Restore(options), _)) = command(&[&restore_of[..], workload].concat())
        else {
            panic!("restore parses");
        };
        let error = restore(None, *options).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
        let message = error.message().unwrap_or_default();
        assert!(message.contains(expected), "{message}");
    }
    assert!(!store.exists());
    assert!(!state.exists());
}

#[test]
fn a_restore_of_a_name_that_its_store_does_not_hold_fails_as_not_found_before_it_provisions() {
    let root = tempfile::tempdir().unwrap();
    let store_dir = root.path().join("store");
    let store = Store::create(&store_dir).unwrap();
    let held = store.lock(&name("first"), Deadline::after(0.0)).unwrap();
    held.publish(staged(&held)).unwrap();
    drop(held);
    let state = root.path().join("state");
    let Ok((Command::Restore(options), _)) = command(&[
        "restore",
        "absent",
        "--store-dir",
        store_dir.to_str().unwrap(),
        "--state-dir",
        state.to_str().unwrap(),
    ]) else {
        panic!("restore parses");
    };
    let error = restore(None, *options).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NotFound), "{error:?}");
    let message = error.message().unwrap_or_default();
    assert!(
        message.starts_with("the snapshot store ")
            && message.ends_with(" holds no snapshot named absent"),
        "{message}"
    );
    assert!(!state.exists());
}

#[test]
fn a_restore_takes_its_network_at_the_nic_of_its_snapshot_before_it_provisions() {
    let root = tempfile::tempdir().unwrap();
    let store_dir = root.path().join("store");
    let store = Store::create(&store_dir).unwrap();
    for (snapshot, nic) in [("plain", false), ("networked", true)] {
        let fixture = RestoreFixture::new(nic);
        let opened = fixture.opened();
        let held = store.lock(&name(snapshot), Deadline::after(0.0)).unwrap();
        let staged = held.stage().unwrap();
        for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
            fs::rename(opened.dir.join(entry), staged.dir().join(entry)).unwrap();
        }
        held.publish(staged).unwrap();
    }
    let state = root.path().join("state");
    let refusal = |snapshot: &str, network: &[&str]| {
        let mut arguments = vec![
            "restore",
            snapshot,
            "--store-dir",
            store_dir.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--upper",
            "ram",
        ];
        arguments.extend(network);
        let Ok((Command::Restore(options), extras)) = command(&arguments) else {
            panic!("{arguments:?} parses");
        };
        assert!(extras.is_empty());
        let error = restore(None, *options).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
        assert!(!state.exists(), "{arguments:?}");
        error.message().unwrap().to_owned()
    };
    // A snapshot without a NIC takes no network option, and one with a NIC needs the profile.
    assert!(refusal("plain", &["--network-profile", "portable"]).contains("no NIC"));
    assert!(refusal("networked", &[]).contains("needs --network-profile"));
    // With the profile, the options take the address of the snapshot's NIC, which the restore does
    // not name: the provision gets past its check of a network without one, and refuses the
    // missing image.
    let message = refusal(
        "networked",
        &["--network-profile", "portable", "--network-egress", "deny"],
    );
    assert!(message.contains("requires --layer"), "{message}");
}

#[test]
fn paired_view_recovery_handles_partial_or_missing_manifests_without_arbitrary_names() {
    for (missing_view_manifest, missing_source_manifest) in
        [(false, false), (true, false), (true, true)]
    {
        let root = tempfile::tempdir().unwrap();
        let store = Store::create(&root.path().join("store")).unwrap();
        let held = store.lock(&name("paired"), Deadline::after(0.0)).unwrap();
        let (fixture, _) = SnapshotFixture::workload(false);
        let staged = held.stage().unwrap();
        for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
            fs::rename(fixture.dir.join(entry), staged.dir().join(entry)).unwrap();
        }
        let source = held.publish(staged).unwrap().into_clone().unwrap();
        let path = root.path().join("vm");
        crate::host::vm::create_private_dir(&path).unwrap();
        let vm = VmDir::open(&path).unwrap();
        let view = path.join(OPENVMM_DIR);
        crate::host::vm::create_private_dir(&view).unwrap();
        source.link_restore_view(&view, &mut Vec::new()).unwrap();
        if missing_view_manifest {
            fs::remove_file(view.join(MANIFEST_NAME)).unwrap();
        }
        if missing_source_manifest {
            fs::remove_file(held.dir.join(OPENVMM_DIR).join(MANIFEST_NAME)).unwrap();
        }
        let foreign = view.join("scratch.img.foreign");
        fs::write(&foreign, b"preserve").unwrap();
        let error = held.remove_view(&vm).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::ForeignFiles));
        assert_eq!(fs::read(&foreign).unwrap(), b"preserve");
        assert!(!view.join("scratch.img").exists());
        assert_eq!(
            fs::metadata(held.dir.join(OPENVMM_DIR).join("scratch.img"))
                .unwrap()
                .len(),
            64 * 1024 * 1024
        );
        fs::remove_file(foreign).unwrap();
        held.remove_view(&vm).unwrap();
        assert!(!view.exists());
        if !missing_source_manifest {
            held.open().unwrap();
        }
    }
}

/// Returns a store with the published snapshot `first`, and a VM directory with a view of it.
fn restored_view(root: &Path) -> (Store, VmDir) {
    fs::create_dir_all(root).unwrap();
    let store = Store::create(&root.join("store")).unwrap();
    let held = store.lock(&name("first"), Deadline::after(0.0)).unwrap();
    held.publish(staged(&held)).unwrap();
    let path = root.join("vm");
    crate::host::vm::create_private_dir(&path).unwrap();
    let vm = VmDir::open(&path).unwrap();
    let view = path.join(OPENVMM_DIR);
    crate::host::vm::create_private_dir(&view).unwrap();
    for name in crate::host::snapshot::tests::PLATFORM_ARTIFACTS {
        fs::hard_link(held.dir.join(OPENVMM_DIR).join(name), view.join(name)).unwrap();
    }
    drop(held);
    (store, vm)
}

#[test]
fn removing_a_view_takes_only_the_snapshots_links_and_keeps_the_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let (store, vm) = restored_view(root.path());
    let held = store.lock(&name("first"), Deadline::after(0.0)).unwrap();
    held.remove_view(&vm).unwrap();
    assert!(!vm.path().join(OPENVMM_DIR).exists());
    held.remove_view(&vm).unwrap();
    held.open().unwrap();
    // A view that holds anything else keeps it, and one that is a link keeps its target.
    let (store, vm) = restored_view(&root.path().join("extra"));
    fs::write(vm.path().join(OPENVMM_DIR).join("other"), b"kept").unwrap();
    let held = store.lock(&name("first"), Deadline::after(0.0)).unwrap();
    let error = held.remove_view(&vm).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::ForeignFiles), "{error:?}");
    assert_eq!(
        fs::read(vm.path().join(OPENVMM_DIR).join("other")).unwrap(),
        b"kept"
    );
    let (store, vm) = restored_view(&root.path().join("linked"));
    let view = vm.path().join(OPENVMM_DIR);
    let target = root.path().join("target");
    fs::rename(&view, &target).unwrap();
    link_directory(&view, &target);
    let held = store.lock(&name("first"), Deadline::after(0.0)).unwrap();
    let error = held.remove_view(&vm).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::ForeignFiles), "{error:?}");
    assert_eq!(fs::read_dir(&target).unwrap().count(), 3);
    // A VM directory in the store, here the snapshot's own, whose `openvmm/` holds the snapshot's
    // files, is refused before anything goes.
    let own = VmDir::open(&held.dir).unwrap();
    let error = held.remove_view(&own).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
    held.open().unwrap();
}
