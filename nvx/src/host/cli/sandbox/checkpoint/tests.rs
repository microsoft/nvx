#![cfg(target_os = "linux")]

use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::host::artifacts::{
    ArtifactDir, Guest, INITRAMFS_PROVENANCE_NAME, KERNEL_PROVENANCE_NAME, OPENVMM_PROVENANCE_NAME,
};
use crate::host::cli::sandbox::lifecycle::ProvisionConfig;
use crate::host::cli::sandbox::state::{RecordedDistro, RecordedScratch, serialize_launch};
use crate::host::cli::store::StateDir;
use crate::host::config::DiskCapture;
use crate::host::platform;
use crate::host::process::Opened;
use crate::host::runtime::{Hypervisor, LaunchOptions, Runtime};
use crate::host::sandbox::distro::DistroBinding;
use crate::host::sandbox::layer::{LayerRole, SandboxLayer};
use crate::host::snapshot::MANIFEST_NAME;
use crate::host::snapshot::tests::SnapshotFixture;
use crate::host::vm::{self, SavedVm, VmDir};
use crate::protocol::v2::{self, Frame};
use crate::protocol::{
    OUTER_DATA, OUTER_HEADER_LEN, OUTER_HOST_ATTACH, OUTER_READY, decode_outer_header, encode_outer,
};

const HELPER: &str = "host::cli::sandbox::checkpoint::tests::checkpoint_helper";
const COMMAND_HELPER: &str = "host::cli::sandbox::checkpoint::tests::checkpoint_command_helper";

#[test]
fn reusable_sealed_capture_returns_with_runtime_and_immutable_report_pending() {
    let fixture = Fixture::new(true, "sealed");
    fixture.checkpoint("B", 2.0).unwrap();
    assert!(fixture.live());
    let state = StateDir::open(fixture.saved.vm_dir.path()).unwrap();
    let locked = state.inspect_lock().unwrap();
    let plan = locked.capture_plan().unwrap().unwrap();
    assert!(plan.publication.is_none() && plan.retiring.is_some());
    assert!(locked.runtime().unwrap().is_some());
    let before = fs::read(state.path(StateFile::Outcome)).unwrap();
    assert_eq!(
        crate::host::report::read(&state.path(StateFile::Outcome))
            .unwrap()
            .unwrap()
            .teardown_complete,
        None
    );
    let snapshot = fixture
        .root
        .path()
        .join("store")
        .join("snapshots")
        .join("42");
    let description: Value =
        serde_json::from_slice(&fs::read(snapshot.join(DESCRIPTION_FILE)).unwrap()).unwrap();
    assert_eq!(
        description["retiring_producer"]["process"]["pid"],
        fixture.saved.process.pid
    );
    drop(locked);
    let lock = LifecycleLock::acquire(fixture.saved.vm_dir.path(), 2.0, false).unwrap();
    assert!(lock.finish_retirement(Deadline::after(2.0)).unwrap());
    assert!(!fixture.live());
    assert_eq!(fs::read(state.path(StateFile::Outcome)).unwrap(), before);
    assert!(snapshot.exists());
}

#[test]
fn reusable_abandoned_capture_retirement_never_publishes_for_a_retry() {
    let fixture = Fixture::new(true, "publish");
    let raw = fixture.saved.vm_dir.path().join("openvmm-capture");
    vm::create_private_dir(&raw).unwrap();
    let manifest = fs::read(fixture.root.path().join("manifest.bin")).unwrap();
    let parsed = crate::host::snapshot::SnapshotManifest::parse(&manifest).unwrap();
    platform::write_private(&raw.join(MANIFEST_NAME), &manifest).unwrap();
    for (name, length) in [
        ("memory.bin", parsed.memory_len()),
        ("state.bin", parsed.state_len()),
    ] {
        let file = platform::create_new(&raw.join(name)).unwrap();
        platform::make_sparse(&file).unwrap();
        file.set_len(length).unwrap();
    }
    let (device, inode) = platform::file_identity(&raw).unwrap();
    let (memory_device, memory_inode) = platform::file_identity(&raw.join("memory.bin")).unwrap();
    let report = json!({
        "schema_version": 1, "instance_id": "de".repeat(16), "backend": "kvm",
        "outcome": {"operation": "capture", "category": "success", "status_code": 0},
        "network_policy": {
            "status": "not-requested", "status_code": 0, "mode": "none",
            "allow_rule_count": 0, "deny_rule_count": 0, "host_loopback": "none"
        },
        "teardown": {
            "guest_workload_stopped": null, "vm_stopped": null,
            "openvmm_process_terminated": null, "virtiofs_released": null,
            "network_released": null, "temporary_storage_removed": null,
            "control_channels_closed": null
        },
        "retirement": "pending", "producer": fixture.saved.process,
        "a_raw_mono_ns": crate::host::cli::store::capture_monotonic_ns().unwrap()
            .saturating_sub(2_000_000_000),
        "raw_directory": {"device": device, "inode": inode},
        "uppers": {
            "memory.bin": {
                "device": memory_device, "inode": memory_inode, "length": parsed.memory_len()
            }
        }
    });
    platform::write_private(
        &fixture.saved.vm_dir.path().join(StateFile::Outcome.name()),
        &serde_json::to_vec(&report).unwrap(),
    )
    .unwrap();
    let plan: CapturePlan = serde_json::from_slice(
        &fs::read(
            fixture
                .saved
                .vm_dir
                .path()
                .join(StateFile::CapturePlan.name()),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(plan.publication.is_none() && plan.retiring.is_none());
    assert!(fixture.checkpoint("retry", 2.0).is_err());
    assert!(fixture.requests().is_empty());
    assert!(!fixture.live());
    assert!(
        Store::open(&fixture.root.path().join("store"))
            .and_then(|store| {
                store
                    .lock(
                        &Name::try_from("retry".to_owned()).unwrap(),
                        Deadline::after(1.0),
                    )?
                    .inspect()
            })
            .is_err()
    );
    assert!(!raw.exists());
}

pub(in crate::host::cli::sandbox) struct Fixture {
    pub(in crate::host::cli::sandbox) root: tempfile::TempDir,
    _snapshot: SnapshotFixture,
    pub(in crate::host::cli::sandbox) saved: SavedVm,
}

impl Fixture {
    fn new(ram: bool, behavior: &str) -> Self {
        Self::new_tier(ram, behavior, SnapshotTier::WorkloadStart, false)
    }

    pub(in crate::host::cli::sandbox) fn instance(ram: bool, behavior: &str) -> Self {
        Self::new_tier(ram, behavior, SnapshotTier::InstanceCheckpoint, false)
    }

    pub(in crate::host::cli::sandbox) fn owned(ram: bool, behavior: &str) -> Self {
        Self::new_tier(ram, behavior, SnapshotTier::InstanceCheckpoint, true)
    }

    fn new_tier(ram: bool, behavior: &str, tier: SnapshotTier, owned: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let (mut snapshot, mut context) = if tier == SnapshotTier::InstanceCheckpoint {
            SnapshotFixture::instance(ram)
        } else {
            SnapshotFixture::workload(ram)
        };
        let DiskCapture::Live {
            generation_id,
            workload,
            ..
        } = &context.capture.disks
        else {
            unreachable!()
        };
        let artifacts = ArtifactDir::from_dir(root.path()).unwrap();
        for (artifact, provenance, field) in [
            (
                artifacts.openvmm(),
                OPENVMM_PROVENANCE_NAME,
                "executable_sha256",
            ),
            (artifacts.kernel(), KERNEL_PROVENANCE_NAME, "kernel_sha256"),
            (
                artifacts.initramfs(Guest::Alpine),
                INITRAMFS_PROVENANCE_NAME,
                "initramfs_sha256",
            ),
        ] {
            fs::create_dir_all(artifact.parent().unwrap()).unwrap();
            fs::write(artifact, b"fake").unwrap();
            let path = artifacts.artifact(provenance);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, json!({"format":1, field:"ab".repeat(32)}).to_string()).unwrap();
        }
        let runtime = Runtime {
            openvmm: artifacts.openvmm(),
            kernel: artifacts.kernel(),
            initramfs: artifacts.initramfs(Guest::Alpine),
            identity: artifacts.runtime_identity().unwrap(),
            hypervisor: Hypervisor::Kvm,
            cpu_profile: None,
            windows_breakaway: false,
            options: LaunchOptions::default(),
        };
        let layer = SandboxLayer::new(
            LayerRole::Distro,
            workload.lower.path.to_str().unwrap(),
            &workload.lower.identity,
        );
        let distro = RecordedDistro::new(
            &layer,
            DistroBinding::from_snapshot(&workload.lower).unwrap(),
        )
        .unwrap();
        let scratch = root.path().join("scratch.ext4");
        if !ram {
            platform::create_new(&scratch)
                .unwrap()
                .set_len(64 << 20)
                .unwrap();
        }
        let scratch = RecordedScratch::new((!ram).then_some(scratch.as_path())).unwrap();
        let options = ProvisionConfig {
            hypervisor: "kvm",
            cpu_profile: None,
            processors: Some(2),
            memory_mib: 512,
            cmdline: "",
            ram_upper_percent: Some(50),
            hostname: "workload",
            workload_identity: (1000, 1001),
            workload_snapshot_hook: Some(&workload.hook),
            workload_tier: tier,
            export: None,
            network: None,
        };
        let mut record: Value = serde_json::from_str(
            &serialize_launch(&distro, scratch.as_ref(), &options, None).unwrap(),
        )
        .unwrap();
        record["workload"]["generation_id"] = serde_json::to_value(generation_id).unwrap();
        let config = Config::new(record.as_object().unwrap().clone()).unwrap();
        let source = if owned {
            context.runtime = runtime.identity.clone();
            snapshot.preflight_state(&context, crate::host::snapshot::HostTime::now().unwrap());
            let store = Store::create(&root.path().join("store")).unwrap();
            let named = store
                .lock(
                    &Name::try_from("A".to_owned()).unwrap(),
                    Deadline::after(5.0),
                )
                .unwrap();
            let staged = named.stage().unwrap();
            for name in [
                crate::host::snapshot::KEY_FILE,
                crate::host::snapshot::DESCRIPTION_FILE,
                "openvmm",
            ] {
                fs::rename(snapshot.dir.join(name), staged.dir().join(name)).unwrap();
            }
            named.publish(staged).unwrap();
            drop(named);
            Some(store)
        } else {
            None
        };
        let trace = owned.then(crate::host::platform::durability::SyncTrace::start);
        let state = StateDir::create(&root.path().join("state")).unwrap();
        if !owned {
            platform::write_private(
                &state.path(StateFile::Config),
                &serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
        }
        let dir = VmDir::open(state.dir()).unwrap();
        let mut lock = state.lock(Deadline::after(5.0)).unwrap();
        let prepared = if let Some(store) = source {
            let named = store
                .lock(
                    &Name::try_from("A".to_owned()).unwrap(),
                    Deadline::after(5.0),
                )
                .unwrap();
            let transferred = named.transfer(&lock).unwrap();
            drop(named);
            crate::host::cli::sandbox::instance::tests::arm_prepared(transferred, &lock, &runtime)
        } else {
            vm::create(&runtime, &config.vm_config().unwrap(), None, &dir).unwrap()
        };
        if let Some(trace) = trace {
            eprintln!(
                "owned-pre-begin-syncs ram={ram}: {}",
                serde_json::to_string(&trace.finish()).unwrap()
            );
        }
        let manifest_path = root.path().join("manifest.bin");
        fs::write(
            &manifest_path,
            snapshot.capture_manifest(prepared.capture_context().unwrap()),
        )
        .unwrap();
        let recipe = json!({
            "endpoint": prepared.outputs().endpoint,
            "state": state.dir(), "behavior": behavior, "owned": owned,
            "manifest": manifest_path,
            "trace": root.path().join("requests"), "ready": root.path().join("ready"),
        });
        let recipe_path = root.path().join("recipe.json");
        fs::write(&recipe_path, serde_json::to_vec(&recipe).unwrap()).unwrap();
        let mut launch = lock.begin_launch(&prepared, &runtime.identity).unwrap();
        let mut arguments = ["--exact", HELPER, "--ignored", "--nocapture"]
            .map(OsString::from)
            .to_vec();
        arguments.push(recipe_path.into_os_string());
        let launched =
            vm::spawn(prepared.run_instead(std::env::current_exe().unwrap(), arguments)).unwrap();
        let saved = SavedVm {
            vm_dir: dir,
            endpoint: launched.outputs.endpoint.clone(),
            capability: *launched.capability.as_bytes(),
            process: launched.process.reference().clone(),
            runtime: runtime.identity,
        };
        launch.record_process(&saved.process).unwrap();
        launch.commit(&saved).unwrap();
        drop(lock);
        let until = Instant::now() + Duration::from_secs(5);
        while !root.path().join("ready").exists() {
            assert!(Instant::now() < until, "the fake VMM did not listen");
            thread::sleep(Duration::from_millis(5));
        }
        Self {
            root,
            _snapshot: snapshot,
            saved,
        }
    }

    fn checkpoint(&self, name: &str, timeout: f64) -> Result {
        run(
            self.saved.vm_dir.path().to_str().unwrap(),
            self.root.path().join("store").to_str().unwrap(),
            &Name::try_from(name.to_owned()).unwrap(),
            SnapshotTier::WorkloadStart,
            &Artifacts {
                root: self.root.path().to_str(),
            },
            timeout,
        )
    }

    pub(in crate::host::cli::sandbox) fn requests(&self) -> String {
        fs::read_to_string(self.root.path().join("requests")).unwrap_or_default()
    }

    pub(in crate::host::cli::sandbox) fn live(&self) -> bool {
        matches!(
            Process::open(&self.saved.process).unwrap(),
            Opened::Running(_)
        )
    }

    pub(in crate::host::cli::sandbox) fn ping(&self) {
        let Opened::Running(process) = Process::open(&self.saved.process).unwrap() else {
            panic!("source ended")
        };
        let until = Instant::now() + Duration::from_secs(2);
        let transport =
            transport::connect_verified(&self.saved.endpoint, process.reference(), until).unwrap();
        let mut session = ControlSession::attach(transport, &self.saved.capability, until).unwrap();
        session.ping(until).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(Opened::Running(process)) = Process::open(&self.saved.process) {
            let _ = process.kill();
            let _ = process.wait(Instant::now() + KILL_TIMEOUT);
        }
    }
}

#[test]
fn disabled_or_unplanned_checkpoints_never_contact_the_guest() {
    for disabled in [true, false] {
        let fixture = Fixture::new(true, "publish");
        if disabled {
            let path = fixture.saved.vm_dir.path().join(StateFile::Config.name());
            let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            config.as_object_mut().unwrap().remove("workload");
            platform::write_private(&path, &serde_json::to_vec(&config).unwrap()).unwrap();
        } else {
            fs::remove_file(
                fixture
                    .saved
                    .vm_dir
                    .path()
                    .join(StateFile::CapturePlan.name()),
            )
            .unwrap();
        }
        let error = fixture.checkpoint("B", 2.0).unwrap_err();
        assert!(error.message().unwrap().contains(if disabled {
            "--workload-snapshots"
        } else {
            "no capture plan"
        }));
        assert!(fixture.requests().is_empty());
        assert!(fixture.live());
    }
}

#[test]
fn mismatched_checkpoint_family_refuses_before_contact_or_store_creation() {
    for instance in [false, true] {
        let fixture = Fixture::new(true, "publish");
        let path = fixture.saved.vm_dir.path().join(StateFile::Config.name());
        if instance {
            let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            record["workload"]["tier"] = json!("InstanceCheckpoint");
            platform::write_private(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
        }
        let tier = if instance {
            SnapshotTier::WorkloadStart
        } else {
            SnapshotTier::InstanceCheckpoint
        };
        let error = run(
            fixture.saved.vm_dir.path().to_str().unwrap(),
            fixture.root.path().join("store").to_str().unwrap(),
            &Name::try_from("B".to_owned()).unwrap(),
            tier,
            &Artifacts {
                root: fixture.root.path().to_str(),
            },
            2.0,
        )
        .unwrap_err();
        assert!(error.message().unwrap().contains("fixed family"), "{error}");
        assert!(fixture.requests().is_empty());
        assert!(fixture.live());
        assert!(!fixture.root.path().join("store").exists());
    }
}

#[test]
fn future_instance_sources_are_refused_before_any_legacy_lifecycle_cleanup() {
    let fixture = Fixture::new(true, "publish");
    let state = fixture.saved.vm_dir.path();
    let path = state.join(StateFile::Config.name());
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["source_mode"] = json!({"Instance": {
        "artifact_id": vec![7;16], "transfer_id": vec![8;16],
    }});
    platform::write_private(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
    let plan = state.join(StateFile::CapturePlan.name());
    let before = fs::read(&plan).unwrap();
    let error = match LifecycleLock::acquire(state, 1.0, false) {
        Ok(_) => panic!("a future consuming source must not enter clone lifecycle"),
        Err(error) => error,
    };
    assert!(error.message().unwrap().contains("instance-checkpoint"));
    assert_eq!(fs::read(plan).unwrap(), before);
    assert!(fixture.requests().is_empty());
    assert!(fixture.live());
}

#[test]
fn a_plan_cannot_silently_change_the_fixed_capture_family() {
    let fixture = Fixture::new(true, "publish");
    let path = fixture
        .saved
        .vm_dir
        .path()
        .join(StateFile::CapturePlan.name());
    let mut plan: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    plan["context"]["capture"]["disks"]["Live"]["tier"] = json!("InstanceCheckpoint");
    platform::write_private(&path, &serde_json::to_vec(&plan).unwrap()).unwrap();
    let error = fixture.checkpoint("B", 2.0).unwrap_err();
    assert!(error.message().unwrap().contains("capture plan differs"));
    assert!(fixture.requests().is_empty());
    assert!(fixture.live());
}

#[test]
fn a_plan_for_another_process_never_contacts_the_guest() {
    let fixture = Fixture::new(true, "publish");
    let path = fixture
        .saved
        .vm_dir
        .path()
        .join(StateFile::CapturePlan.name());
    let mut plan: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    plan["process"]["pid"] = json!(u32::MAX);
    platform::write_private(&path, &serde_json::to_vec(&plan).unwrap()).unwrap();
    let error = fixture.checkpoint("B", 2.0).unwrap_err();
    assert!(error.message().unwrap().contains("does not belong"));
    assert!(fixture.requests().is_empty());
    assert!(fixture.live());
}

#[test]
fn a_rename_probe_refusal_keeps_the_source_running_without_guest_contact() {
    let fixture = Fixture::new(true, "publish");
    let error = run_with(
        fixture.saved.vm_dir.path().to_str().unwrap(),
        fixture.root.path().join("store").to_str().unwrap(),
        (
            &Name::try_from("B".to_owned()).unwrap(),
            SnapshotTier::WorkloadStart,
        ),
        &Artifacts {
            root: fixture.root.path().to_str(),
        },
        2.0,
        |source, target| {
            assert!(fs::read_dir(source).unwrap().next().is_none());
            assert!(!target.exists());
            let plan: CapturePlan = serde_json::from_slice(
                &fs::read(
                    fixture
                        .saved
                        .vm_dir
                        .path()
                        .join(StateFile::CapturePlan.name()),
                )
                .unwrap(),
            )
            .unwrap();
            let publication = plan.publication.unwrap();
            assert_eq!(target.file_name().unwrap(), publication.staging.as_str());
            assert_eq!(target.parent().unwrap(), publication.store.join("staging"));
            Err(io::Error::from_raw_os_error(18))
        },
        |_, _, _, _, _| panic!("the rename proof must precede any guest request"),
    )
    .unwrap_err();
    assert!(
        error.message().unwrap().contains("cannot rename"),
        "{error}"
    );
    assert!(fixture.requests().is_empty());
    assert!(fixture.live());
    let state = StateDir::open(fixture.saved.vm_dir.path()).unwrap();
    let locked = state.lock(Deadline::after(1.0)).unwrap();
    assert!(
        locked
            .capture_plan()
            .unwrap()
            .unwrap()
            .publication
            .is_none()
    );
    assert_eq!(
        fs::read_dir(fixture.root.path().join("store/staging"))
            .unwrap()
            .count(),
        0
    );
    assert!(fs::read_dir(state.dir()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".snapshot.")
    }));
    drop(locked);
    fixture.ping();
}

#[test]
fn changed_lower_seal_or_manifest_presence_refuses_before_contacting_the_guest() {
    for changed in ["ctime", "manifest"] {
        let fixture = Fixture::new(true, "publish");
        let config = Config::new(
            read_config(&fixture.saved.vm_dir.path().join(StateFile::Config.name())).unwrap(),
        )
        .unwrap();
        let lower = &config.workload().unwrap().projection.lower;
        if changed == "ctime" {
            let original = fs::metadata(&lower.path).unwrap();
            fs::set_permissions(&lower.path, fs::Permissions::from_mode(0o400)).unwrap();
            assert_eq!(fs::metadata(&lower.path).unwrap().len(), original.len());
        } else {
            let mut manifest = lower.path.as_os_str().to_os_string();
            manifest.push(crate::host::artifacts::DISTRO_MANIFEST_SUFFIX);
            fs::write(PathBuf::from(manifest), b"{}").unwrap();
        }
        let error = fixture.checkpoint("B", 2.0).unwrap_err();
        assert!(
            error.message().unwrap().contains("binding is stale"),
            "{changed}: {error}"
        );
        assert!(fixture.requests().is_empty());
        assert!(fixture.live());
        fixture.ping();
    }
}

#[test]
fn an_existing_name_or_state_inside_the_store_never_freezes_the_source() {
    let fixture = Fixture::new(true, "publish");
    let store = Store::create(&fixture.root.path().join("store")).unwrap();
    let name = Name::try_from("B".to_owned()).unwrap();
    let held = store.lock(&name, Deadline::after(1.0)).unwrap();
    let staged = held.stage().unwrap();
    let existing = SnapshotFixture::new();
    for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
        fs::rename(existing.dir.join(entry), staged.dir().join(entry)).unwrap();
    }
    held.publish(staged).unwrap();
    drop(held);
    let error = fixture.checkpoint("B", 2.0).unwrap_err();
    assert!(error.message().unwrap().contains("already exists"));
    let error = run(
        fixture.saved.vm_dir.path().to_str().unwrap(),
        fixture.root.path().to_str().unwrap(),
        &Name::try_from("C".to_owned()).unwrap(),
        SnapshotTier::WorkloadStart,
        &Artifacts {
            root: fixture.root.path().to_str(),
        },
        2.0,
    )
    .unwrap_err();
    assert!(
        error
            .message()
            .unwrap()
            .contains("outside the snapshot store"),
        "{error}"
    );
    assert!(fixture.requests().is_empty());
    fixture.ping();
}

#[test]
fn a_busy_refusal_and_a_rollback_leave_runtime_and_guest_usable() {
    for behavior in ["busy", "rollback"] {
        let fixture = Fixture::new(true, behavior);
        let before = fs::read(fixture.saved.vm_dir.path().join(StateFile::Runtime.name())).unwrap();
        let started = Instant::now();
        let error = fixture.checkpoint("B", 2.0).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(error.message().unwrap().contains(if behavior == "busy" {
            "busy"
        } else {
            "capture-continued"
        }));
        assert!(fixture.live());
        assert_eq!(
            fs::read(fixture.saved.vm_dir.path().join(StateFile::Runtime.name())).unwrap(),
            before
        );
        fixture.ping();
    }
}

#[test]
fn checkpoint_during_active_exec_refuses_without_resetting_its_session() {
    let fixture = Fixture::new(true, "publish");
    let state = StateDir::open(fixture.saved.vm_dir.path()).unwrap();
    let locked = state.lock(Deadline::after(1.0)).unwrap();
    let _exec = crate::host::cli::exec_lock::ExecLock::try_acquire(&locked)
        .unwrap()
        .unwrap();
    drop(locked);
    let started = Instant::now();
    let error = fixture.checkpoint("B", 2.0).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::SandboxBusy));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(fixture.requests().is_empty());
    assert!(fixture.live());
}

#[test]
fn checkpoint_needs_capture_outcome_and_proved_exit_before_publish() {
    for ram in [true, false] {
        let fixture = Fixture::new(ram, "publish");
        fixture.checkpoint("B", 2.0).unwrap();
        assert!(!fixture.live());
        let store = Store::open(&fixture.root.path().join("store")).unwrap();
        let name = Name::try_from("B".to_owned()).unwrap();
        let snapshot = store
            .lock(&name, Deadline::after(1.0))
            .unwrap()
            .open()
            .unwrap();
        assert_eq!(
            snapshot.key().tier(),
            crate::host::snapshot::SnapshotTier::WorkloadStart
        );
        assert_eq!(snapshot.key().scratch().is_none(), ram);
        for entry in [
            StateFile::Runtime,
            StateFile::Capability,
            StateFile::CapturePlan,
        ] {
            assert!(!fixture.saved.vm_dir.path().join(entry.name()).exists());
        }
        assert_eq!(
            fs::read_dir(fixture.root.path().join("store/staging"))
                .unwrap()
                .count(),
            0
        );
    }
    let fixture = Fixture::new(true, "wrong-outcome");
    let error = fixture.checkpoint("B", 2.0).unwrap_err();
    assert!(error.message().unwrap().contains("source has ended"));
    assert!(error.message().unwrap().contains("was not published"));
    assert!(!fixture.live());
    assert!(
        !fixture
            .saved
            .vm_dir
            .path()
            .join(StateFile::Runtime.name())
            .exists()
    );
}

#[test]
fn checkpoint_of_restored_sandbox_publishes_output_not_source_view() {
    use crate::host::cli::sandbox::state::{Source, SourceMode};

    for ram in [true, false] {
        let fixture = Fixture::new(ram, "publish");
        let state = fixture.saved.vm_dir.path();
        let store_path = fixture.root.path().join("store");
        let store = Store::create(&store_path).unwrap();
        let name = Name::try_from("A".to_owned()).unwrap();
        let named = store.lock(&name, Deadline::after(1.0)).unwrap();
        let staged = named.stage().unwrap();
        for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
            fs::rename(fixture._snapshot.dir.join(entry), staged.dir().join(entry)).unwrap();
        }
        let parent = named.publish(staged).unwrap().into_clone().unwrap();
        let source = Source {
            snapshot: name.clone(),
            store: store_path,
            mode: SourceMode::Workload {
                snapshot_id: parent.key().workload().unwrap().artifact_id,
            },
        };
        let config = Config::restored_workload(&parent, &source, "kvm").unwrap();
        platform::write_private(
            &state.join(StateFile::Config.name()),
            config.serialize().unwrap().as_bytes(),
        )
        .unwrap();
        let view = state.join(OPENVMM_DIR);
        vm::create_private_dir(&view).unwrap();
        let mut identities = Vec::new();
        for artifact in [MANIFEST_NAME, "memory.bin", "state.bin", "scratch.img"] {
            let path = parent.dir.join(OPENVMM_DIR).join(artifact);
            if path.exists() {
                fs::hard_link(&path, view.join(artifact)).unwrap();
                identities.push((artifact, platform::file_id(&path).unwrap()));
            }
        }
        let key = fs::read(parent.dir.join(KEY_FILE)).unwrap();
        drop(named);
        let error = fixture.checkpoint("A", 2.0).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Unsupported));
        assert!(fixture.requests().is_empty());
        fixture.checkpoint("B", 2.0).unwrap();
        let successor = store
            .lock(
                &Name::try_from("B".to_owned()).unwrap(),
                Deadline::after(1.0),
            )
            .unwrap()
            .open()
            .unwrap();
        assert_eq!(fs::read(parent.dir.join(KEY_FILE)).unwrap(), key);
        for (artifact, identity) in identities {
            assert_eq!(platform::file_id(&view.join(artifact)).unwrap(), identity);
            assert_ne!(
                platform::file_id(&successor.dir.join(OPENVMM_DIR).join(artifact)).unwrap(),
                identity,
                "{artifact}"
            );
        }
        let config =
            Config::new(read_config(&state.join(StateFile::Config.name())).unwrap()).unwrap();
        assert_eq!(config.source().unwrap(), Some(source));
        assert!(!state.join(StateFile::Runtime.name()).exists());
    }
}

#[test]
fn successful_capture_report_without_output_is_not_capture_proof() {
    let fixture = Fixture::new(true, "no-output");
    let source = StateDir::create(&fixture.root.path().join("A-openvmm")).unwrap();
    let view = StateDir::create(&fixture.saved.vm_dir.path().join(OPENVMM_DIR)).unwrap();
    let bytes = fs::read(fixture.root.path().join("manifest.bin")).unwrap();
    let manifest = crate::host::snapshot::SnapshotManifest::parse(&bytes).unwrap();
    for artifact in manifest.artifacts() {
        let path = source.dir().join(artifact.name);
        if artifact.name == MANIFEST_NAME {
            platform::write_private(&path, &bytes).unwrap();
        } else {
            platform::create_new(&path)
                .unwrap()
                .set_len(artifact.length.unwrap())
                .unwrap();
        }
        fs::hard_link(&path, view.dir().join(artifact.name)).unwrap();
    }
    let source_memory = platform::file_id(&source.dir().join("memory.bin")).unwrap();
    let error = fixture.checkpoint("B", 2.0).unwrap_err();
    assert!(error.message().unwrap().contains("source has ended"));
    assert!(error.message().unwrap().contains("was not published"));
    assert!(!fixture.live());
    assert_eq!(
        platform::file_id(&view.dir().join("memory.bin")).unwrap(),
        source_memory,
        "a successful report must never substitute the hard-linked input view"
    );
    let store = Store::open(&fixture.root.path().join("store")).unwrap();
    assert!(
        store
            .lock(
                &Name::try_from("B".to_owned()).unwrap(),
                Deadline::after(1.0)
            )
            .unwrap()
            .open()
            .is_err()
    );
}

#[test]
fn proven_late_exit_publishes_unless_the_guest_conclusively_reported_failure() {
    for conclusive in [false, true] {
        let fixture = Fixture::new(true, "publish");
        let result = run_with(
            fixture.saved.vm_dir.path().to_str().unwrap(),
            fixture.root.path().join("store").to_str().unwrap(),
            (
                &Name::try_from("B".to_owned()).unwrap(),
                SnapshotTier::WorkloadStart,
            ),
            &Artifacts {
                root: fixture.root.path().to_str(),
            },
            2.0,
            |source, target| fs::rename(source, target),
            |state, endpoint, capability, process, deadline| {
                request_and_wait(state, endpoint, capability, process, deadline).unwrap();
                Err(CaptureFailure {
                    error: if conclusive {
                        Exit::error(ErrorCode::Protocol, "the guest reported capture-failed")
                    } else {
                        indeterminate("the final exit observation raced with an error".to_owned())
                    },
                    conclusive,
                    accepted: true,
                })
            },
        );
        assert_eq!(result.is_ok(), !conclusive);
        assert!(!fixture.live());
        if let Err(error) = result {
            assert!(error.message().unwrap().contains("source has ended"));
            assert!(!error.message().unwrap().contains("were retained"));
        }
        let store = Store::open(&fixture.root.path().join("store")).unwrap();
        assert_eq!(
            store
                .lock(
                    &Name::try_from("B".to_owned()).unwrap(),
                    Deadline::after(1.0)
                )
                .unwrap()
                .open()
                .is_ok(),
            !conclusive
        );
        for entry in [
            StateFile::Runtime,
            StateFile::Capability,
            StateFile::CapturePlan,
        ] {
            assert!(!fixture.saved.vm_dir.path().join(entry.name()).exists());
        }
    }
}

#[test]
fn successful_publication_clears_store_ownership_before_releasing_the_name_lock() {
    let fixture = Fixture::new(true, "publish");
    let Opened::Running(process) = Process::open(&fixture.saved.process).unwrap() else {
        panic!("source runs")
    };
    let exited = request_and_wait(
        &StateDir::open(fixture.saved.vm_dir.path())
            .unwrap()
            .inspect_lock()
            .unwrap(),
        &fixture.saved.endpoint,
        &fixture.saved.capability,
        &process,
        Deadline::after(2.0),
    )
    .unwrap();
    let mut lock = LifecycleLock::acquire(fixture.saved.vm_dir.path(), 2.0, false).unwrap();
    let mut plan = lock.locked().capture_plan().unwrap().unwrap();
    let store_path = fixture.root.path().join("store");
    let store = Store::create(&store_path).unwrap();
    let name = Name::try_from("B".to_owned()).unwrap();
    let named = store.lock(&name, Deadline::after(1.0)).unwrap();
    let mut boundary = PublicationBoundary::NotPublished;
    publish_capture(
        &mut lock,
        &fixture.saved.vm_dir,
        &mut plan,
        &named,
        store_path.clone(),
        &exited,
        &mut boundary,
    )
    .unwrap();
    assert!(
        lock.locked()
            .capture_plan()
            .unwrap()
            .unwrap()
            .publication
            .is_none()
    );
    let moved = fixture.root.path().join("moved-store");
    fs::rename(&store_path, &moved).unwrap();
    // Neither the still-held name lock nor the now-missing store may delay local cleanup.
    lock.clear_runtime().unwrap();
    assert!(
        !fixture
            .saved
            .vm_dir
            .path()
            .join(StateFile::CapturePlan.name())
            .exists()
    );
    crate::host::snapshot::Snapshot::open(&moved.join("snapshots/42")).unwrap();
    drop(named);
}

#[test]
fn acknowledgement_outlives_the_deadline_and_lost_observation_is_indeterminate() {
    let fixture = Fixture::new(true, "delayed");
    let started = Instant::now();
    fixture.checkpoint("B", 0.1).unwrap();
    assert!(started.elapsed() >= Duration::from_millis(300));
    let fixture = Fixture::new(true, "disconnect");
    let error = fixture.checkpoint("B", 0.1).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::VmmIndeterminate));
    assert!(fixture.live());
    assert!(
        fixture
            .saved
            .vm_dir
            .path()
            .join(StateFile::Runtime.name())
            .exists()
    );
    assert!(
        fixture
            .saved
            .vm_dir
            .path()
            .join(StateFile::CapturePlan.name())
            .exists()
    );
    assert!(fixture.saved.vm_dir.path().join("openvmm-capture").exists());
    assert_eq!(
        fs::read_dir(fixture.root.path().join("store/snapshots"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn ctrl_c_after_acknowledgement_does_not_abandon_publication() {
    let fixture = Fixture::new(true, "signal");
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", COMMAND_HELPER, "--ignored", "--nocapture"])
        .env("NVX_CHECKPOINT_TEST_ROOT", fixture.root.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut command = crate::host::tests::spawn_locked(&mut command).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while !fixture.root.path().join("acknowledged").exists() {
        assert!(Instant::now() < until, "the capture was not acknowledged");
        thread::sleep(Duration::from_millis(5));
    }
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(command.id() as i32),
        nix::sys::signal::Signal::SIGINT,
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while command.try_wait().unwrap().is_none() {
        if Instant::now() >= until {
            command.kill().unwrap();
            command.wait().unwrap();
            panic!("the checkpoint did not finish after its source exited");
        }
        thread::sleep(Duration::from_millis(10));
    }
    let output = command.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!fixture.live());
    assert!(fixture.root.path().join("completed").exists());
    let store = Store::open(&fixture.root.path().join("store")).unwrap();
    store
        .lock(
            &Name::try_from("B".to_owned()).unwrap(),
            Deadline::after(1.0),
        )
        .unwrap()
        .open()
        .unwrap();
}

#[test]
#[ignore = "checkpoint command in its own signal-handling process"]
fn checkpoint_command_helper() {
    platform::watch_interrupts().unwrap();
    let root = PathBuf::from(std::env::var_os("NVX_CHECKPOINT_TEST_ROOT").unwrap());
    let arguments = [
        OsString::from("--root"),
        root.as_os_str().to_owned(),
        "sandbox".into(),
        "checkpoint".into(),
        "--state-dir".into(),
        root.join("state").into_os_string(),
        "--store-dir".into(),
        root.join("store").into_os_string(),
        "--timeout=0.1".into(),
        "B".into(),
    ];
    let mut owns_interruption = false;
    crate::host::cli::run(&arguments, &mut owns_interruption).unwrap();
    assert!(owns_interruption);
    assert!(platform::interrupted());
    fs::write(root.join("completed"), b"published despite Ctrl-C").unwrap();
}

#[test]
fn publication_failure_reports_ended_source_keeps_parent_and_retains_cleanup_ownership() {
    let fixture = Fixture::new(true, "stage-failure");
    let store = Store::create(&fixture.root.path().join("store")).unwrap();
    let name = Name::try_from("A".to_owned()).unwrap();
    let named = store.lock(&name, Deadline::after(1.0)).unwrap();
    let staged = named.stage().unwrap();
    let parent = SnapshotFixture::new();
    for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
        fs::rename(parent.dir.join(entry), staged.dir().join(entry)).unwrap();
    }
    let parent = named.publish(staged).unwrap();
    let key = fs::read(parent.dir.join(KEY_FILE)).unwrap();
    drop(named);
    let error = fixture.checkpoint("B", 2.0).unwrap_err();
    assert!(
        error.message().unwrap().contains("source has ended"),
        "{error}"
    );
    assert!(
        error.message().unwrap().contains("was not published"),
        "{error}"
    );
    assert!(!fixture.live());
    let plan = fixture
        .saved
        .vm_dir
        .path()
        .join(StateFile::CapturePlan.name());
    assert!(plan.exists(), "failed cleanup must retain its owner");
    let recorded: Value = serde_json::from_slice(&fs::read(plan).unwrap()).unwrap();
    assert_eq!(recorded["publication"]["name"], "B");
    fs::set_permissions(
        fixture.root.path().join("store/staging"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    crate::host::cli::sandbox::lifecycle::deprovision(
        fixture.saved.vm_dir.path().to_str().unwrap(),
        &Artifacts {
            root: fixture.root.path().to_str(),
        },
        2.0,
    )
    .unwrap();
    assert_eq!(fs::read(parent.dir.join(KEY_FILE)).unwrap(), key);
    store
        .lock(&name, Deadline::after(1.0))
        .unwrap()
        .open()
        .unwrap();
}

fn record(stream: &mut impl Read) -> (u8, Vec<u8>) {
    let mut header = [0; OUTER_HEADER_LEN];
    stream.read_exact(&mut header).unwrap();
    let header = decode_outer_header(&header).unwrap();
    let mut bytes = vec![0; header.length];
    stream.read_exact(&mut bytes).unwrap();
    (header.record_type, bytes)
}

#[test]
#[ignore = "authenticated fake VMM subprocess, not real KVM evidence"]
fn checkpoint_helper() {
    let recipe: Value = serde_json::from_slice(
        &fs::read(PathBuf::from(std::env::args_os().last().unwrap())).unwrap(),
    )
    .unwrap();
    let state = PathBuf::from(recipe["state"].as_str().unwrap());
    let mut capability = Vec::new();
    std::io::stdin().read_to_end(&mut capability).unwrap();
    let server = UnixListener::bind(recipe["endpoint"].as_str().unwrap()).unwrap();
    if recipe["owned"].as_bool().unwrap_or(false) {
        platform::write_private(&state.join("openvmm/resume.claim"), b"owned fake claim").unwrap();
    }
    fs::write(recipe["ready"].as_str().unwrap(), b"ready").unwrap();
    for epoch in 1.. {
        let mut stream = server.accept().unwrap().0;
        let (kind, bytes) = record(&mut stream);
        assert_eq!(kind, OUTER_HOST_ATTACH);
        assert_eq!(bytes, capability);
        stream
            .write_all(&encode_outer(OUTER_READY, &[7; 16], epoch, 0, &[]).unwrap())
            .unwrap();
        let (kind, bytes) = record(&mut stream);
        assert_eq!(kind, OUTER_DATA);
        let (request, frame) = Frame::decode(&bytes).unwrap();
        let trace = recipe["trace"].as_str().unwrap();
        let mut log = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(trace)
            .unwrap();
        writeln!(log, "{frame:?}").unwrap();
        let capture = matches!(frame, Frame::Capture(_));
        if capture {
            assert_eq!(frame, Frame::Capture(&[2]));
        }
        let behavior = recipe["behavior"].as_str().unwrap();
        let reply = if capture && behavior == "busy" {
            Frame::Error {
                status: 16,
                category: b"busy",
            }
        } else {
            Frame::Ready {
                version: v2::VERSION,
                activation: &[],
            }
        }
        .encode(request)
        .unwrap();
        stream
            .write_all(&encode_outer(OUTER_DATA, &[7; 16], epoch, 1, &reply).unwrap())
            .unwrap();
        if !capture || behavior == "busy" {
            continue;
        }
        if behavior == "signal" {
            fs::write(state.parent().unwrap().join("acknowledged"), b"ack").unwrap();
            thread::sleep(Duration::from_secs(3));
        }
        if behavior == "rollback" {
            let reply = Frame::Error {
                status: 11,
                category: b"capture-continued",
            }
            .encode(request)
            .unwrap();
            stream
                .write_all(&encode_outer(OUTER_DATA, &[7; 16], epoch, 2, &reply).unwrap())
                .unwrap();
            continue;
        }
        if behavior == "delayed" {
            thread::sleep(Duration::from_millis(350));
        }
        let manifest_bytes = fs::read(recipe["manifest"].as_str().unwrap()).unwrap();
        let manifest = crate::host::snapshot::SnapshotManifest::parse(&manifest_bytes).unwrap();
        if behavior != "no-output" {
            let output = StateDir::create(&state.join("openvmm-capture")).unwrap();
            for artifact in manifest.artifacts() {
                let path = output.dir().join(artifact.name);
                if artifact.name == MANIFEST_NAME {
                    platform::write_private(&path, &manifest_bytes).unwrap();
                } else if recipe["owned"].as_bool().unwrap_or(false)
                    && ["memory.bin", "scratch.img"].contains(&artifact.name)
                {
                    fs::hard_link(state.join("openvmm").join(artifact.name), &path).unwrap();
                } else if recipe["owned"].as_bool().unwrap_or(false) && artifact.name == "state.bin"
                {
                    fs::copy(state.join("openvmm/state.bin"), &path).unwrap();
                } else {
                    platform::create_new(&path)
                        .unwrap()
                        .set_len(artifact.length.unwrap())
                        .unwrap();
                }
            }
            if behavior == "alias" {
                fs::hard_link(
                    output.dir().join("memory.bin"),
                    state.join(".openvmm-microvm-memory-Ab3xY9"),
                )
                .unwrap();
            }
        }
        let operation = if behavior == "wrong-outcome" {
            "run"
        } else {
            "capture"
        };
        let report = if behavior == "sealed" {
            let plan: CapturePlan =
                serde_json::from_slice(&fs::read(state.join("capture-plan.json")).unwrap())
                    .unwrap();
            let raw = state.join("openvmm-capture");
            let (device, inode) = platform::file_identity(&raw).unwrap();
            let mut uppers = serde_json::Map::new();
            for name in ["memory.bin", "scratch.img"] {
                let path = raw.join(name);
                if !path.exists() {
                    continue;
                }
                let (device, inode) = platform::file_identity(&path).unwrap();
                uppers.insert(name.to_owned(), json!({
                    "device": device, "inode": inode, "length": fs::metadata(path).unwrap().len(),
                }));
            }
            json!({
                "schema_version": 1, "instance_id": "ba".repeat(16), "backend": "kvm",
                "outcome": {"operation": "capture", "category": "success", "status_code": 0},
                "network_policy": {
                    "status": "not-requested", "status_code": 0, "mode": "none",
                    "allow_rule_count": 0, "deny_rule_count": 0, "host_loopback": "none"
                },
                "teardown": crate::host::report::TEARDOWN_FIELDS.into_iter()
                    .map(|name| (name.to_owned(), Value::Null)).collect::<serde_json::Map<String, Value>>(),
                "retirement": "pending", "producer": plan.process.unwrap(),
                "a_raw_mono_ns": crate::host::cli::store::capture_monotonic_ns().unwrap(),
                "raw_directory": {"device": device, "inode": inode}, "uppers": uppers,
            })
        } else {
            json!({
                "outcome":{"operation":operation,"category":"success","status_code":0},
            })
        };
        let temporary = state.join(".fake-outcome.tmp");
        platform::write_private(&temporary, &serde_json::to_vec(&report).unwrap()).unwrap();
        platform::rename_no_replace(&temporary, &state.join("outcome.json")).unwrap();
        if behavior == "stage-failure" {
            fs::set_permissions(
                state.parent().unwrap().join("store/staging"),
                fs::Permissions::from_mode(0o500),
            )
            .unwrap();
        }
        if behavior == "disconnect" || behavior == "sealed" {
            drop(stream);
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
        std::process::exit(0);
    }
}
