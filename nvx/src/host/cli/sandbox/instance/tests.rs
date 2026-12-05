use super::*;
use crate::host::cli::snapshots::{Name, Store};
use crate::host::cli::store::StateDir;
use crate::host::snapshot::tests::SnapshotFixture;
use crate::host::snapshot::{DESCRIPTION_FILE, KEY_FILE};
use std::fs;
use std::os::unix::fs::MetadataExt;

struct FakeHost {
    environment: Option<&'static str>,
    link: bool,
}

impl HostChecks for FakeHost {
    fn check(&self, _: &StoredSnapshot, _: &Runtime) -> Result {
        Ok(())
    }
    fn memory(&self, _: &File) -> Result {
        match self.environment {
            Some("page-size") => memory_environment(65536, Ok(false), Ok(())),
            Some("hugetlb") => memory_environment(4096, Ok(true), Ok(())),
            Some("filesystem") => {
                memory_environment(4096, Err(io::Error::from_raw_os_error(5)), Ok(()))
            }
            Some("pagemap") => {
                memory_environment(4096, Ok(false), Err(io::ErrorKind::PermissionDenied.into()))
            }
            _ => Ok(()),
        }
    }
    fn publication(&self, raw: &HeldDir, state: &HeldDir, name: &str, uppers: &[&File]) -> Result {
        if self.link {
            raw.probe_publication(state, name, uppers)
        } else {
            Err(Exit::error(
                ErrorCode::Unsupported,
                "synthetic EXDEV exact-link refusal",
            ))
        }
    }
}

struct Fixture {
    root: tempfile::TempDir,
    _snapshot: SnapshotFixture,
    store: Store,
    name: Name,
    state: std::path::PathBuf,
    runtime: Runtime,
}

impl Fixture {
    fn new(ram: bool) -> Self {
        Self::with_manifest(ram, |_| {})
    }

    fn with_manifest(
        ram: bool,
        edit: impl FnOnce(&mut crate::host::snapshot::tests::ManifestSpec),
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let store = Store::create(&root.path().join("store")).unwrap();
        let name = Name::try_from("A".to_owned()).unwrap();
        let (mut snapshot, context) = SnapshotFixture::instance(ram);
        snapshot.preflight_state(&context, HostTime::now().unwrap());
        snapshot.edit_instance_manifest(&context, edit);
        let named = store.lock(&name, Deadline::after(0.0)).unwrap();
        let staging = named.stage().unwrap();
        for name in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
            fs::rename(snapshot.dir.join(name), staging.dir().join(name)).unwrap();
        }
        named.publish(staging).unwrap();
        drop(named);
        let state = root.path().join("state");
        StateDir::create(&state).unwrap();
        let runtime = Runtime {
            openvmm: root.path().join("fake-vmm"),
            kernel: root.path().join("kernel"),
            initramfs: root.path().join("initramfs"),
            identity: context.runtime,
            hypervisor: Hypervisor::Kvm,
            cpu_profile: None,
            windows_breakaway: false,
            options: Default::default(),
        };
        Self {
            root,
            _snapshot: snapshot,
            store,
            name,
            state,
            runtime,
        }
    }
    fn take(&self, lock: &mut LifecycleLock) -> OwnedInstance {
        self.store
            .lock(&self.name, Deadline::after(0.0))
            .unwrap()
            .transfer(lock.locked())
            .unwrap()
    }
    fn named_exists(&self) -> bool {
        self.root
            .path()
            .join("store")
            .join("snapshots")
            .join(crate::hex::hex(self.name.to_string().as_bytes()))
            .exists()
    }
}

#[test]
fn a_competing_consume_after_state_creation_preserves_the_winner_and_no_losing_ownership() {
    for ram in [true, false] {
        let fixture = Fixture::new(ram);
        let competitor = StateDir::open(&fixture.state)
            .unwrap()
            .inspect_lock()
            .unwrap();
        let loser = fixture.root.path().join("loser");
        let expected = {
            let named = fixture
                .store
                .lock(&fixture.name, Deadline::after(1.0))
                .unwrap();
            let snapshot = named.inspect_instance().unwrap();
            super::super::state::Source {
                snapshot: fixture.name.clone(),
                store: fixture.root.path().join("store"),
                mode: super::super::state::SourceMode::Instance {
                    artifact_id: snapshot.key().workload().unwrap().artifact_id,
                    transfer_id: crate::host::snapshot::StorageGenerationId::random().unwrap(),
                },
            }
        };
        let inventory = || {
            let mut files = Vec::new();
            for directory in [OPENVMM_DIR, transfer::SOURCE] {
                for entry in fs::read_dir(competitor.dir().join(directory)).unwrap() {
                    let path = entry.unwrap().path();
                    let metadata = fs::metadata(&path).unwrap();
                    files.push((
                        path.clone(),
                        crate::host::platform::file_identity(&path).unwrap(),
                        metadata.len(),
                        metadata.modified().unwrap(),
                        metadata.nlink(),
                    ));
                }
            }
            files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            files
        };
        let receipt = fixture.root.path().join("store/transfers/41.json");
        let anchor = competitor.dir().join("restore-transfer.json");
        let mut before = None;
        let error = super::super::consume_owned(
            &fixture.root.path().join("store"),
            "A",
            &loser,
            1.0,
            Some(&expected),
            || {
                assert!(
                    loser
                        .join(crate::host::cli::store::StateFile::Lock.name())
                        .exists()
                );
                let owned = fixture
                    .store
                    .lock(&fixture.name, Deadline::after(1.0))?
                    .transfer(&competitor)?;
                before = Some((
                    fs::read(&receipt).unwrap(),
                    fs::read(&anchor).unwrap(),
                    inventory(),
                ));
                Ok((fixture.runtime.clone(), owned))
            },
        )
        .unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Unavailable));
        assert!(
            error
                .to_string()
                .ends_with("; instance reconciliation: no STATE transaction was created"),
            "{error}"
        );
        // Dropping an unprovisioned lifecycle removes its lock; inspection recreates only that lock.
        assert_eq!(fs::read_dir(&loser).unwrap().count(), 0);
        let loser = StateDir::open(&loser).unwrap().inspect_lock().unwrap();
        let entries = fs::read_dir(loser.dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries, [crate::host::cli::store::StateFile::Lock.name()]);
        let (receipt_before, anchor_before, files_before) = before.unwrap();
        assert_eq!(fs::read(receipt).unwrap(), receipt_before);
        assert_eq!(fs::read(anchor).unwrap(), anchor_before);
        assert_eq!(inventory(), files_before);
        assert!(!fixture.named_exists());
        assert!(
            !competitor
                .dir()
                .join(OPENVMM_DIR)
                .join("resume.claim")
                .exists()
        );
    }
}

#[test]
fn schema_cpuid_attachments_and_time_refusals_return_without_arm_spawn_or_claim() {
    use crate::host::snapshot::tests::ManifestSpec;
    let changes: &[fn(&mut ManifestSpec)] = &[
        |spec| spec.schema_version = 2,
        |spec| spec.cpu().effective_cpuid[4] = 2,
        |spec| spec.cpu().effective_cpuid[8] = 1,
        |spec| spec.contract().attachments.reverse(),
        |spec| spec.contract().attachments[1].required = true,
        |spec| spec.contract().attachments[1].identity_kind = "tcp-socket".into(),
        |spec| spec.contract().attachments[1].reconnect_policy = "recreate-listener".into(),
        |spec| spec.contract().attachments[0].identity_kind = "unknown".into(),
        |spec| spec.time().tsc_hz = 499_999_999,
        |spec| spec.time().tsc_hz = 10_000_000_001,
        |spec| spec.time().tolerance_ppm = 251,
        |spec| spec.time().apic_hz = 999_999_999,
        |spec| spec.time().lineage = u32::MAX,
    ];
    for ram in [true, false] {
        for (index, change) in changes.iter().enumerate() {
            let fixture = Fixture::with_manifest(ram, change);
            let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
            let owned = fixture.take(&mut lock);
            assert!(
                prepare_with(
                    owned,
                    lock.locked(),
                    &fixture.runtime,
                    &FakeHost {
                        environment: None,
                        link: true
                    },
                )
                .is_err(),
                "ram={ram} predicate={index}",
            );
            assert!(fixture.named_exists());
            assert!(lock.locked().journal().unwrap().is_none());
            assert!(transfer::anchor(lock.locked()).unwrap().is_none());
            let raw = fixture.root.path().join("store/snapshots/41/openvmm");
            assert!(!raw.join("resume.claim").exists());
        }
    }
}

#[test]
fn backend_profile_and_runtime_refusals_return_without_arm_spawn_or_claim() {
    use crate::host::runtime::CompatibilityIdentity;
    use crate::host::snapshot::tests::artifact;
    let changes: &[fn(&mut Runtime)] = &[
        |runtime| runtime.hypervisor = Hypervisor::Mshv,
        |runtime| runtime.cpu_profile = Some("amd.genoa.v2".into()),
        |runtime| runtime.identity.openvmm = artifact('d'),
        |runtime| runtime.identity.kernel = artifact('d'),
        |runtime| runtime.identity.initramfs = artifact('d'),
        |runtime| {
            runtime.identity.compatibility =
                CompatibilityIdentity::new("other-instance-v1").unwrap()
        },
    ];
    for (index, change) in changes.iter().enumerate() {
        let mut fixture = Fixture::new(false);
        change(&mut fixture.runtime);
        let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
        let owned = fixture.take(&mut lock);
        assert!(
            prepare_with(
                owned,
                lock.locked(),
                &fixture.runtime,
                &FakeHost {
                    environment: None,
                    link: true
                },
            )
            .is_err(),
            "runtime predicate={index}",
        );
        assert!(fixture.named_exists());
        assert!(lock.locked().journal().unwrap().is_none());
        assert!(transfer::anchor(lock.locked()).unwrap().is_none());
        assert!(
            !fixture
                .root
                .path()
                .join("store/snapshots/41/openvmm/resume.claim")
                .exists()
        );
    }
}

#[test]
fn owned_preparation_binds_listeners_and_direct_arguments_before_any_arm_or_spawn() {
    for ram in [true, false] {
        let fixture = Fixture::new(ram);
        let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
        let owned = fixture.take(&mut lock);
        let permit = prepare_with(
            owned,
            lock.locked(),
            &fixture.runtime,
            &FakeHost {
                environment: None,
                link: true,
            },
        )
        .unwrap();
        let args = permit
            .prepared
            .arguments()
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>();
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--snapshot-memory-restore-mode", "direct-claimed"])
        );
        assert!(args.iter().any(|arg| arg == "--restore-ready-path"));
        assert!(!args.iter().any(|arg| {
            [
                "--restore-memory",
                "--restore-processors",
                "--restore-activation-record",
                "--memory",
            ]
            .contains(&arg.as_ref())
        }));
        assert!(fixture.state.join("restore-ready.sock").exists());
        assert_eq!(
            transfer::anchor(lock.locked()).unwrap().unwrap().arm,
            transfer::Arm::NotArmed
        );
        assert!(lock.locked().journal().unwrap().is_none());
        assert!(
            !fixture
                .state
                .join(OPENVMM_DIR)
                .join("resume.claim")
                .exists()
        );
        for file in &permit.upper_files {
            file.try_lock().unwrap();
            file.unlock().unwrap();
        }
        drop(permit);
        assert_eq!(
            transfer::reconcile(lock.locked()).unwrap(),
            transfer::Reconciled::Returned
        );
        assert!(fixture.named_exists());
    }
}

#[test]
fn l1c_host_and_real_publication_refusals_never_arm_spawn_or_create_a_claim() {
    for (environment, link, diagnostic) in [
        (Some("page-size"), true, "E_IC_HOST_PAGE_SIZE"),
        (Some("pagemap"), true, "E_IC_PAGEMAP_UNAVAILABLE"),
        (Some("hugetlb"), true, "E_IC_HUGETLB"),
        (Some("filesystem"), true, "E_IC_MEMORY_FILESYSTEM"),
        (None, false, "EXDEV"),
    ] {
        let fixture = Fixture::new(true);
        let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
        let owned = fixture.take(&mut lock);
        let error = prepare_with(
            owned,
            lock.locked(),
            &fixture.runtime,
            &FakeHost { environment, link },
        )
        .err()
        .expect("host refusal must precede arming");
        assert!(error.to_string().contains(diagnostic), "{error}");
        assert!(fixture.named_exists());
        assert!(lock.locked().journal().unwrap().is_none());
        assert!(transfer::anchor(lock.locked()).unwrap().is_none());
    }
}

#[test]
fn retained_restore_state_errors_require_deprovision_instead_of_deletion() {
    let fixture = Fixture::new(true);
    let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
    let owned = fixture.take(&mut lock);
    fs::write(fixture.state.join("openvmm/manifest.bin"), b"broken").unwrap();
    let error = prepare_with(
        owned,
        lock.locked(),
        &fixture.runtime,
        &FakeHost {
            environment: None,
            link: true,
        },
    )
    .err()
    .unwrap();
    assert!(
        error
            .to_string()
            .contains("retained for safe reconciliation")
    );
    assert!(error.to_string().contains("nvx sandbox deprovision"));
    assert!(error.to_string().contains("never delete this STATE"));
    assert!(fixture.state.join("openvmm/memory.bin").exists());
    assert!(fixture.root.path().join("store/transfers/41.json").exists());
    assert!(lock.locked().journal().unwrap().is_none());
}

#[test]
fn same_length_saved_state_inventory_corruption_is_rejected_before_arm() {
    let fixture = Fixture::new(false);
    let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
    let owned = fixture.take(&mut lock);
    let path = fixture.state.join(OPENVMM_DIR).join("state.bin");
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.write_all_at(b"X", 3).unwrap();
    assert!(
        prepare_with(
            owned,
            lock.locked(),
            &fixture.runtime,
            &FakeHost {
                environment: None,
                link: true
            }
        )
        .is_err()
    );
    assert!(fixture.named_exists());
    assert!(transfer::anchor(lock.locked()).unwrap().is_none());
}

#[test]
fn a_competing_upper_holder_is_rejected_before_arm_and_rw_opens_never_resize() {
    let fixture = Fixture::new(false);
    let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
    let owned = fixture.take(&mut lock);
    let path = fixture.state.join(OPENVMM_DIR).join("scratch.img");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let length = file.metadata().unwrap().len();
    file.try_lock().unwrap();
    let result = prepare_with(
        owned,
        lock.locked(),
        &fixture.runtime,
        &FakeHost {
            environment: None,
            link: true,
        },
    );
    assert!(result.is_err());
    assert_eq!(file.metadata().unwrap().len(), length);
    assert!(fixture.named_exists());
}

#[test]
fn d13_cpu_corruption_exceptions_have_a_typed_irreversible_forfeiture_diagnostic() {
    let root = tempfile::tempdir().unwrap();
    let log = root.path().join("log");
    for reason in [
        "does not match its recorded digest",
        "but its embedded document is other",
        "breaks this OpenVMM's derivation policy",
    ] {
        platform::write_private(&log, format!("E_PROFILE_DIGEST: {reason}").as_bytes()).unwrap();
        let error = forfeiture(
            &log,
            platform::file_identity(&log).unwrap(),
            Exit::error(ErrorCode::Exited, "child refused"),
        );
        assert_eq!(error.code(), Some(ErrorCode::InstanceCpuProfileRejected));
        assert!(error.to_string().contains("forfeited after arm"));
        assert!(error.to_string().contains(reason));
    }
}

#[test]
fn forfeiture_diagnostic_keeps_only_a_bounded_final_few_log_lines() {
    let root = tempfile::tempdir().unwrap();
    let log = root.path().join("log");
    let mut text = "old private diagnostic\n".repeat(4000);
    text.push_str(&"x".repeat(8000));
    text.push_str("\nE_PROFILE_DIGEST: final refusal\n");
    platform::write_private(&log, text.as_bytes()).unwrap();
    let error = forfeiture(
        &log,
        platform::file_identity(&log).unwrap(),
        Exit::error(ErrorCode::Exited, "child refused"),
    );
    assert_eq!(error.code(), Some(ErrorCode::InstanceCpuProfileRejected));
    assert!(error.to_string().contains("final refusal"));
    assert!(!error.to_string().contains("old private diagnostic"));
    assert!(error.to_string().len() < 3000);
}

#[test]
fn each_arm_sync_failure_forfeits_without_spawn_even_when_no_claim_was_created() {
    for ram in [true, false] {
        for ordinal in 1..=4 {
            let fixture = Fixture::new(ram);
            let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
            let owned = fixture.take(&mut lock);
            let permit = prepare_with(
                owned,
                lock.locked(),
                &fixture.runtime,
                &FakeHost {
                    environment: None,
                    link: true,
                },
            )
            .unwrap();
            let log = permit.prepared.log().try_clone().unwrap();
            let failure = crate::host::platform::durability::tests::FailSync::at("arm", ordinal);
            let spawns = std::cell::Cell::new(0);
            let error = permit
                .launch(&mut lock, &fixture.runtime, 1.0, |_| {
                    spawns.set(spawns.get() + 1);
                    Err(crate::Error::other("unexpected spawn"))
                })
                .unwrap_err();
            drop(failure);
            assert_eq!(spawns.get(), 0, "arm sync {ordinal}: {error}");
            assert!(error.to_string().contains("retained"), "{error}");
            assert!(!fixture.named_exists());
            assert!(fixture.state.join(OPENVMM_DIR).exists());
            assert!(matches!(
                transfer::anchor(lock.locked()).unwrap().unwrap().arm,
                transfer::Arm::LaunchArmed { .. }
            ));
            // No VMM spawned: release this description explicitly, including any parallel fork.
            log.unlock().unwrap();
            drop(log);
            assert_eq!(
                transfer::reconcile(lock.locked()).unwrap(),
                transfer::Reconciled::Spent
            );
            assert!(!fixture.state.join(OPENVMM_DIR).exists());
        }
    }
}

#[test]
fn replaced_ready_listener_refuses_before_arm_and_before_spawn() {
    let fixture = Fixture::new(true);
    let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
    let owned = fixture.take(&mut lock);
    let permit = prepare_with(
        owned,
        lock.locked(),
        &fixture.runtime,
        &FakeHost {
            environment: None,
            link: true,
        },
    )
    .unwrap();
    let ready = fixture.state.join("restore-ready.sock");
    fs::remove_file(&ready).unwrap();
    fs::write(&ready, b"foreign").unwrap();
    let spawns = std::cell::Cell::new(0);
    assert!(
        permit
            .launch(&mut lock, &fixture.runtime, 1.0, |_| {
                spawns.set(spawns.get() + 1);
                Err(crate::Error::other("unexpected spawn"))
            })
            .is_err()
    );
    assert_eq!(spawns.get(), 0);
    assert_eq!(
        transfer::anchor(lock.locked()).unwrap().unwrap().arm,
        transfer::Arm::NotArmed
    );
    assert_eq!(fs::read(ready).unwrap(), b"foreign");
    assert!(fixture.named_exists());
}

#[test]
fn a_real_spawned_profile_refusal_is_typed_forfeiture_and_never_opens_the_reused_name() {
    use std::ffi::OsString;
    let fixture = Fixture::new(true);
    let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
    let owned = fixture.take(&mut lock);
    let permit = prepare_with(
        owned,
        lock.locked(),
        &fixture.runtime,
        &FakeHost {
            environment: None,
            link: true,
        },
    )
    .unwrap();
    let replacement = fixture.root.path().join("store/snapshots/41");
    let error = permit
        .launch(&mut lock, &fixture.runtime, 2.0, |prepared| {
            crate::host::vm::create_private_dir(&replacement)?;
            platform::write_private(&replacement.join("foreign"), b"keep")?;
            vm::spawn(prepared.run_instead(
                std::env::current_exe().unwrap(),
                vec![
                    OsString::from("--exact"),
                    OsString::from("host::cli::sandbox::instance::tests::profile_rejection_helper"),
                    OsString::from("--ignored"),
                    OsString::from("--nocapture"),
                ],
            ))
        })
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::InstanceCpuProfileRejected));
    assert!(error.to_string().contains("forfeited"));
    assert!(!fixture.state.join(OPENVMM_DIR).exists());
    assert_eq!(fs::read(replacement.join("foreign")).unwrap(), b"keep");
    assert!(matches!(
        transfer::anchor(lock.locked()).unwrap().unwrap().arm,
        transfer::Arm::LaunchArmed { .. }
    ));
}

#[test]
#[ignore = "owned startup-failure subprocess; not a VM"]
fn profile_rejection_helper() {
    std::thread::sleep(std::time::Duration::from_millis(100));
    eprintln!(
        "fatal error: E_PROFILE_DIGEST: snapshot host CPU profile does not match its recorded digest"
    );
    std::process::exit(1);
}

#[test]
fn lifecycle_acquire_returns_packed_or_unpacked_not_armed_sources_before_generic_cleanup() {
    for packed in [false, true] {
        let fixture = Fixture::new(false);
        let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
        fixture.take(&mut lock);
        if packed {
            fs::rename(
                fixture.state.join(OPENVMM_DIR),
                fixture.state.join(SOURCE).join(OPENVMM_DIR),
            )
            .unwrap();
        }
        drop(lock);
        let lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
        assert!(fixture.named_exists());
        assert!(!fixture.state.join(OPENVMM_DIR).exists());
        assert!(!fixture.state.join(SOURCE).exists());
        assert!(
            lock.require_startable().is_err(),
            "terminal recovery must not continue a stale start"
        );
    }
}

pub(in crate::host::cli::sandbox) fn arm_prepared(
    owned: OwnedInstance,
    state: &LockedState,
    runtime: &Runtime,
) -> Prepared {
    let mut permit = prepare_with(
        owned,
        state,
        runtime,
        &FakeHost {
            environment: None,
            link: true,
        },
    )
    .unwrap();
    permit.arm(state).unwrap();
    permit.prepared
}

fn arm_without_spawn(fixture: &Fixture, lock: &mut LifecycleLock) -> transfer::Transfer {
    let owned = fixture.take(lock);
    let mut permit = prepare_with(
        owned,
        lock.locked(),
        &fixture.runtime,
        &FakeHost {
            environment: None,
            link: true,
        },
    )
    .unwrap();
    permit.arm(lock.locked()).unwrap();
    // No VMM was spawned; parallel test forks must not extend this fixture's log claim.
    permit.prepared.log().unlock().unwrap();
    permit.owned.transfer.clone()
}

#[test]
fn begin_launch_refuses_a_preflight_that_has_not_armed_its_source() {
    let fixture = Fixture::new(true);
    let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
    let owned = fixture.take(&mut lock);
    let permit = prepare_with(
        owned,
        lock.locked(),
        &fixture.runtime,
        &FakeHost {
            environment: None,
            link: true,
        },
    )
    .unwrap();
    assert!(
        lock.locked()
            .begin_launch(&permit.prepared, &fixture.runtime.identity)
            .is_err()
    );
    assert!(lock.locked().journal().unwrap().is_none());
    assert!(lock.locked().capture_plan().unwrap().is_none());
    assert_eq!(
        transfer::anchor(lock.locked()).unwrap().unwrap().arm,
        transfer::Arm::NotArmed
    );
}

#[test]
fn clone_view_cleanup_refuses_owned_state_when_both_manifests_are_unreadable() {
    let fixture = Fixture::new(true);
    let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
    let _owned = fixture.take(&mut lock);
    fs::write(fixture.state.join("openvmm/manifest.bin"), b"broken").unwrap();
    let named = fixture
        .store
        .lock(&fixture.name, Deadline::after(0.0))
        .unwrap();
    assert!(
        named
            .remove_view(&VmDir::open(&fixture.state).unwrap())
            .is_err()
    );
    assert!(fixture.state.join("openvmm/memory.bin").exists());
    assert!(fixture.state.join("restore-transfer.json").exists());
}

#[test]
fn each_terminal_owned_unlink_fault_keeps_the_receipt_until_state_cleanup_finishes() {
    let local_unlinks = {
        let fixture = Fixture::new(false);
        let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
        arm_without_spawn(&fixture, &mut lock);
        fs::read_dir(fixture.state.join(OPENVMM_DIR)).unwrap().count()
            + 2 // packed key and description
            + usize::from(fixture.state.join("restore-ready.sock").exists())
            + 2 // configuration and STATE transaction anchor
    };
    for ordinal in 1..=local_unlinks {
        let fixture = Fixture::new(false);
        let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
        arm_without_spawn(&fixture, &mut lock);
        drop(lock);
        let fault =
            crate::host::platform::durability::tests::FailSync::operation("*", "unlink", ordinal);
        let result = super::super::lifecycle::deprovision(
            fixture.state.to_str().unwrap(),
            &super::super::Artifacts { root: None },
            1.0,
        );
        assert!(result.is_err(), "unlink {ordinal} was not exercised");
        drop(fault);
        assert!(fixture.state.exists(), "unlink {ordinal}");
        assert!(
            fixture.root.path().join("store/transfers/41.json").exists(),
            "R1 unlink {ordinal}"
        );
        super::super::lifecycle::deprovision(
            fixture.state.to_str().unwrap(),
            &super::super::Artifacts { root: None },
            1.0,
        )
        .unwrap();
        assert!(!fixture.state.exists());
        assert!(!fixture.root.path().join("store/transfers/41.json").exists());
    }
}

#[test]
fn each_terminal_sync_fault_retains_authority_until_state_is_removed_and_r3_can_finish() {
    let deprovision = |fixture: &Fixture| {
        super::super::lifecycle::deprovision(
            fixture.state.to_str().unwrap(),
            &super::super::Artifacts { root: None },
            1.0,
        )
    };
    for ram in [true, false] {
        let count = {
            let fixture = Fixture::new(ram);
            let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
            arm_without_spawn(&fixture, &mut lock);
            drop(lock);
            let trace = crate::host::platform::durability::SyncTrace::start();
            deprovision(&fixture).unwrap();
            trace.finish().len()
        };
        assert!(count > 0);
        for ordinal in 1..=count {
            let fixture = Fixture::new(ram);
            let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
            arm_without_spawn(&fixture, &mut lock);
            drop(lock);
            let fault = crate::host::platform::durability::tests::FailSync::at("*", ordinal);
            let result = deprovision(&fixture);
            drop(fault);
            assert!(result.is_err(), "ram={ram} sync={ordinal}");
            if fixture.state.exists() {
                assert!(
                    fixture.root.path().join("store/transfers/41.json").exists(),
                    "R1 ram={ram} sync={ordinal}",
                );
                deprovision(&fixture).unwrap();
            }
            fixture.store.reconcile_transfer(&fixture.name).unwrap();
            let named = fixture
                .store
                .lock(&fixture.name, Deadline::after(0.0))
                .unwrap();
            let fault = crate::host::platform::durability::tests::FailSync::at("*", 1);
            assert!(
                named.require_absent().is_err(),
                "R7 ram={ram} sync={ordinal}"
            );
            drop(fault);
            named.require_absent().unwrap();
            assert!(!fixture.state.exists());
            assert!(!fixture.root.path().join("store/transfers/41.json").exists());
        }
    }
}

#[test]
fn receipt_unlink_failure_happens_only_after_durable_state_removal_and_r3_can_finish() {
    let fixture = Fixture::new(true);
    let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
    arm_without_spawn(&fixture, &mut lock);
    drop(lock);
    let fault = crate::host::platform::durability::tests::FailSync::operation(
        "receipt-release",
        "unlink",
        1,
    );
    let error = super::super::lifecycle::deprovision(
        fixture.state.to_str().unwrap(),
        &super::super::Artifacts { root: None },
        1.0,
    )
    .unwrap_err();
    drop(fault);
    assert!(
        error
            .to_string()
            .contains("deprovisioned; consumed-name receipt not released")
    );
    assert!(!fixture.state.exists());
    assert!(fixture.root.path().join("store/transfers/41.json").exists());
    fixture.store.reconcile_transfer(&fixture.name).unwrap();
    assert!(!fixture.root.path().join("store/transfers/41.json").exists());
}

#[test]
fn actual_deprovision_finishes_locally_when_the_source_store_is_unreachable() {
    let fixture = Fixture::new(false);
    let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
    arm_without_spawn(&fixture, &mut lock);
    drop(lock);
    let moved_store = fixture.root.path().join("unreachable");
    fs::rename(fixture.root.path().join("store"), &moved_store).unwrap();
    let error = super::super::lifecycle::deprovision(
        fixture.state.to_str().unwrap(),
        &super::super::Artifacts { root: None },
        1.0,
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("deprovisioned; consumed-name receipt not released")
    );
    assert!(!fixture.state.exists());
    fs::rename(moved_store, fixture.root.path().join("store")).unwrap();
    fixture.store.reconcile_transfer(&fixture.name).unwrap();
    assert!(!fixture.root.path().join("store/transfers/41.json").exists());
}

#[test]
fn deprovision_of_moved_retired_a_preserves_reused_name_c_and_its_locked_upper_inodes() {
    for ram in [true, false] {
        let fixture = Fixture::new(ram);
        let mut lock = LifecycleLock::acquire(&fixture.state, 1.0, false).unwrap();
        let owned = fixture.take(&mut lock);
        let mut permit = prepare_with(
            owned,
            lock.locked(),
            &fixture.runtime,
            &FakeHost {
                environment: None,
                link: true,
            },
        )
        .unwrap();
        permit.arm(lock.locked()).unwrap();
        let record = permit.owned.transfer.clone();
        let launch = lock
            .locked()
            .begin_launch(&permit.prepared, &fixture.runtime.identity)
            .unwrap();
        drop(launch);
        drop(permit);
        let b = fixture.state.join("openvmm-capture");
        crate::host::vm::create_private_dir(&b).unwrap();
        for name in ["manifest.bin", "state.bin", "memory.bin", "scratch.img"] {
            if ram && name == "scratch.img" {
                continue;
            }
            let source = fixture.state.join(OPENVMM_DIR).join(name);
            if ["memory.bin", "scratch.img"].contains(&name) {
                fs::hard_link(source, b.join(name)).unwrap();
            } else {
                platform::write_private(&b.join(name), &fs::read(source).unwrap()).unwrap();
            }
        }
        transfer::retire_source(lock.locked(), &record, &b).unwrap();
        let external = fixture.root.path().join("B");
        fs::rename(&b, &external).unwrap();
        lock.locked().remove_capture_plan().unwrap();
        drop(lock);
        let moved = fixture.root.path().join("moved-state");
        fs::rename(&fixture.state, &moved).unwrap();
        fixture.store.reconcile_transfer(&fixture.name).unwrap();
        let named = fixture
            .store
            .lock(&fixture.name, Deadline::after(0.0))
            .unwrap();
        let staged = named.stage().unwrap();
        let (mut c, mut context) = SnapshotFixture::instance(ram);
        if let crate::host::config::DiskCapture::Live { artifact_id, .. } =
            &mut context.capture.disks
        {
            *artifact_id = crate::host::snapshot::WorkloadArtifactId::random().unwrap();
        }
        let c_key = c.instance_metadata(&context);
        assert_ne!(c_key.workload().unwrap().artifact_id, record.artifact);
        for name in ["memory.bin", "scratch.img"] {
            if ram && name == "scratch.img" {
                continue;
            }
            fs::remove_file(c.dir.join(OPENVMM_DIR).join(name)).unwrap();
            fs::hard_link(external.join(name), c.dir.join(OPENVMM_DIR).join(name)).unwrap();
        }
        for name in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
            fs::rename(c.dir.join(name), staged.dir().join(name)).unwrap();
        }
        named.publish(staged).unwrap();
        drop(named);
        let memory = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(external.join("memory.bin"))
            .unwrap();
        let scratch = (!ram).then(|| {
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(external.join("scratch.img"))
                .unwrap()
        });
        memory.try_lock().unwrap();
        if let Some(scratch) = &scratch {
            scratch.try_lock().unwrap();
        }
        super::super::lifecycle::deprovision(
            moved.to_str().unwrap(),
            &super::super::Artifacts { root: None },
            1.0,
        )
        .unwrap();
        assert!(!moved.exists());
        let c_path = fixture.root.path().join("store/snapshots/41");
        assert_eq!(StoredSnapshot::open(&c_path).unwrap().key(), &c_key);
        assert!(external.join("memory.bin").exists());
        assert!(!fixture.root.path().join("store/transfers/41.json").exists());
    }
}
