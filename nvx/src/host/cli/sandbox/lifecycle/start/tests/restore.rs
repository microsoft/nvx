use crate::host::filesystem::FilesystemConfig;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};

use super::super::*;
use crate::guest_restore::{
    GuestRestoreReady, GuestRestoreRecord, Image, Network, Publication, Upper,
};
use crate::hex::hex;
use crate::host::artifacts::{
    ArtifactDir, Guest, INITRAMFS_PROVENANCE_NAME, KERNEL_PROVENANCE_NAME, OPENVMM_PROVENANCE_NAME,
};
use crate::host::cli::run;
use crate::host::cli::sandbox::lifecycle::{ProvisionConfig, deprovision};
use crate::host::cli::sandbox::sandbox_network;
use crate::host::cli::sandbox::state::{RecordedDistro, serialize_launch, write_json};
use crate::host::cli::snapshots::{self, Name};
use crate::host::cli::store::StateDir;
use crate::host::filesystem::{Bind, ExportChild, ExportPlan, Owner};
use crate::host::network::{Access, NetworkPolicy};
use crate::host::paths::resolve;
use crate::host::process::{Opened, Process, ProcessRef};
use crate::host::runtime::Hypervisor;
use crate::host::sandbox::distro::DistroBinding;
use crate::host::sandbox::layer::{LayerRole, SandboxLayer};
use crate::host::sandbox::mount::{plan_mounts, validate_mounts};
use crate::host::sandbox::options::sandbox_mounts;
use crate::host::sandbox::{DEFAULT_HOSTNAME, DEFAULT_WORKLOAD_IDENTITY};
use crate::host::snapshot::tests::RestoreFixture;
use crate::host::snapshot::{DESCRIPTION_FILE, KEY_FILE, OPENVMM_DIR};
use crate::protocol::root::RootImage;
use crate::protocol::v2::{self, Frame, Outcome};
use crate::protocol::{
    OUTER_DATA, OUTER_HEADER_LEN, OUTER_HOST_ATTACH, OUTER_READY, decode_outer_header,
    encode_exec_payload, encode_maps_payloads, encode_outer, status,
};

/// The codes of the requests of NVXC that the fake guest of the fixture's restores serves: the
/// request for its Ready, the mapping table and the workload's Start, and the end of its standard
/// input.
const PING: u8 = 0x01;
/// See [`PING`].
const MAPS: u8 = 0x06;
/// See [`PING`].
const EXEC: u8 = 0x02;
/// See [`PING`].
const STDIN_END: u8 = 0x0a;

/// The fake VMM and guest that the fixture's restores spawn in place of OpenVMM.
const HELPER: &str = "host::cli::sandbox::lifecycle::start::tests::restore::restore_helper";
/// The deprovision that [`deprovision_removes_a_restored_sandbox_from_inside_its_view`] runs.
const DEPROVISION_HELPER: &str =
    "host::cli::sandbox::lifecycle::start::tests::restore::deprovision_helper";
/// OpenVMM's restore-ready event.
const READY_EVENT: &[u8] = b"OPENVMM_RESTORE_READY_V1\n";
/// The workload of the fixture's restored sandboxes.
const WORKLOAD: [&str; 2] = ["/bin/echo", "restored"];

/// The name of the fixture's snapshot.
fn name() -> Name {
    Name::try_from("source".to_owned()).unwrap()
}

/// Returns the guest-restore record of an activation record's `payload`, after the workload's
/// UID, GID, and account flag.
fn activation(payload: &[u8]) -> (GuestRestoreRecord, (u32, u32, u8)) {
    let id = |at: usize| u32::from_le_bytes(payload[at..at + 4].try_into().unwrap());
    let record = GuestRestoreRecord::decode(&payload[9..]).unwrap();
    (record, (id(0), id(4), payload[8]))
}

/// A store whose one snapshot, `source`, restores the configuration of a [`RestoreFixture`],
/// and the fake VMs that the fixture's restores spawned, which it ends.
struct Fixture {
    /// The store, the state directories, and the fake VMs' recipes and traces.
    root: tempfile::TempDir,
    /// The configuration and runtime that the snapshot restores.
    restore: RestoreFixture,
    /// The store.
    store: Store,
    /// Each fake VM, with the OpenVMM arguments that it replaced, and whether every VM spawned
    /// before it had exited when it spawned.
    spawned: Mutex<Vec<(ProcessRef, Vec<OsString>, bool)>>,
}

impl Fixture {
    fn new(nic: bool) -> Self {
        Self::captured_by(nic, Hypervisor::Kvm)
    }

    /// Returns the fixture of [`new`](Self::new), whose snapshot `backend` captured.
    fn captured_by(nic: bool, backend: Hypervisor) -> Self {
        let mut restore = RestoreFixture::current(nic);
        restore.captured_by(backend);
        Self::with_restore(restore)
    }

    fn workload(ram: bool, networked: bool) -> Self {
        let mut restore = RestoreFixture::workload(ram, networked);
        restore.retime(crate::host::snapshot::HostTime::now().unwrap());
        restore.captured_by(HOST_BACKEND);
        Self::with_restore(restore)
    }

    fn with_restore(restore: RestoreFixture) -> Self {
        let root = tempfile::tempdir().unwrap();
        let store = Store::create(&root.path().join("store")).unwrap();
        let snapshot = restore.opened();
        {
            let held = store.lock(&name(), Deadline::after(10.0)).unwrap();
            let staged = held.stage().unwrap();
            for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
                fs::rename(snapshot.dir.join(entry), staged.dir().join(entry)).unwrap();
            }
            held.publish(staged).unwrap();
        }
        Self {
            root,
            restore,
            store,
            spawned: Mutex::new(Vec::new()),
        }
    }

    fn state(&self, state: &str) -> PathBuf {
        self.root.path().join(state)
    }

    fn source(&self) -> Source {
        let held = self.store.lock(&name(), Deadline::after(10.0)).unwrap();
        let snapshot = held.open().unwrap();
        Source {
            snapshot: name(),
            store: self.root.path().join("store"),
            mode: snapshot.key().workload().map_or_else(
                || SourceMode::Platform {
                    workload: WORKLOAD.map(str::to_owned).to_vec(),
                },
                |workload| SourceMode::Workload {
                    snapshot_id: workload.artifact_id,
                },
            ),
        }
    }

    /// Restores the snapshot into the state directory `state`, whose fake VM does as `behavior`
    /// says, as a start of a sandbox restored from it does.
    fn start(&self, state: &str, config: VmConfig, behavior: &str, timeout: f64) -> Result {
        self.start_with(state, config, behavior, timeout, false)
    }

    /// Restores the snapshot as [`start`](Self::start) does, forwarding the status of a workload
    /// that does not exit with status 0 if `forward_status`, as `run --restore-snapshot` asks.
    fn start_with(
        &self,
        state: &str,
        config: VmConfig,
        behavior: &str,
        timeout: f64,
        forward_status: bool,
    ) -> Result {
        let state_dir = self.state(state);
        let mut lock = LifecycleLock::acquire(&state_dir, timeout, true).unwrap();
        let source = self.source();
        let restore = Restore {
            source: &source,
            identity: (1000, 1001),
            forward_status,
        };
        launch_locked(
            &mut lock,
            &self.restore.runtime,
            config,
            Some(restore),
            None,
            timeout,
            |prepared| self.spawn(&state_dir, prepared, behavior),
        )
    }

    /// Spawns the fake VM of `behavior` in place of the OpenVMM of `prepared`.
    fn spawn(
        &self,
        state_dir: &Path,
        prepared: Prepared,
        behavior: &str,
    ) -> crate::Result<Launched> {
        if let Some(context) = prepared.capture_context() {
            let plan: Value = serde_json::from_slice(
                &fs::read(state_dir.join(StateFile::CapturePlan.name())).unwrap(),
            )
            .unwrap();
            assert_eq!(plan["context"], serde_json::to_value(context).unwrap());
            assert!(plan["process"].is_null());
            assert!(!state_dir.join(StateFile::Runtime.name()).exists());
        }
        let arguments = prepared.arguments().to_vec();
        let option = |name: &str| {
            arguments
                .windows(2)
                .find(|pair| pair[0] == name)
                .map(|pair| pair[1].to_str().unwrap().to_owned())
        };
        let ready = option("--restore-ready-path").unwrap();
        let recipe_path = state_dir.with_extension("json");
        let recipe = json!({
            "endpoint": prepared.outputs().endpoint, "ready": ready, "behavior": behavior,
            "trace": state_dir.with_extension("trace"), "outcome": prepared.outputs().outcome,
            "activation": option("--restore-activation-record"),
        });
        if let Some(view) = option("--restore-snapshot")
            && Path::new(&view).join("scratch.img").exists()
        {
            let private = state_dir.join(".openvmm-private-scratch-Ab3xY9");
            vm::create_private_dir(&private).unwrap();
            fs::copy(
                Path::new(&view).join("scratch.img"),
                private.join("scratch.img"),
            )
            .unwrap();
        }
        fs::write(&recipe_path, serde_json::to_vec(&recipe).unwrap()).unwrap();
        let mut spawned = self.spawned.lock().unwrap();
        let exited = spawned
            .iter()
            .all(|(reference, ..)| matches!(Process::open(reference), Ok(Opened::Exited(_))));
        // The helper starts where a VMM starts, which is not its VM directory on Windows, so its
        // recipe's path follows libtest's own arguments, as a filter that names no test.
        let mut helper = ["--exact", HELPER, "--ignored", "--nocapture"]
            .map(OsString::from)
            .to_vec();
        helper.push(recipe_path.into_os_string());
        let launched = vm::spawn(prepared.run_instead(std::env::current_exe().unwrap(), helper))?;
        spawned.push((launched.process.reference().clone(), arguments, exited));
        Ok(launched)
    }

    /// Returns the kind and payload of each NVXC request of the fake VM of `state`, in order.
    fn requests(&self, state: &str) -> Vec<(u8, Vec<u8>)> {
        fs::read_to_string(self.state(state).with_extension("trace"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let request: Value = serde_json::from_str(line).unwrap();
                let payload = request["payload"].as_str().unwrap();
                let payload = (0..payload.len())
                    .step_by(2)
                    .map(|at| u8::from_str_radix(&payload[at..at + 2], 16).unwrap())
                    .collect();
                (request["kind"].as_u64().unwrap() as u8, payload)
            })
            .collect()
    }

    fn spawned(&self) -> Vec<(ProcessRef, Vec<OsString>, bool)> {
        self.spawned.lock().unwrap().clone()
    }

    /// Returns the guest-restore record and the workload's identity of the activation record that
    /// the latest start of the state directory `state` handed its guest in its restore packet.
    fn activation(&self, state: &str) -> (GuestRestoreRecord, (u32, u32, u8)) {
        activation(&fs::read(self.state(state).join(StateFile::ActivationRecord.name())).unwrap())
    }

    /// Returns whether the fake VM `index` has exited, which it waits a few seconds for.
    fn exited(&self, index: usize) -> bool {
        match Process::open(&self.spawned()[index].0).unwrap() {
            Opened::Exited(_) => true,
            Opened::Running(process) => process
                .wait(Instant::now() + Duration::from_secs(5))
                .unwrap()
                .is_some(),
        }
    }

    /// Returns whether another restore could take the snapshot's lock at once.
    fn snapshot_free(&self) -> bool {
        self.store.lock(&name(), Deadline::after(0.0)).is_ok()
    }

    /// Returns how many entries the view of the snapshot in the state directory `state` has.
    fn view(&self, state: &str) -> usize {
        fs::read_dir(self.state(state).join(OPENVMM_DIR)).map_or(0, |entries| entries.count())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for (reference, ..) in self.spawned() {
            if let Ok(Opened::Running(process)) = Process::open(&reference) {
                let _ = process.kill();
                let _ = process.wait(Instant::now() + KILL_TIMEOUT);
            }
        }
    }
}

#[test]
fn workload_restore_projects_the_key_and_waits_for_resumed_ready_without_start() {
    for ram in [true, false] {
        let fixture = Fixture::workload(ram, true);
        let state = fixture.state("state");
        let source = fixture.source();
        let root = artifact_root(&fixture.state("checkout"));
        let artifacts = Artifacts { root: Some(&root) };
        super::super::super::provision_workload(
            state.to_str().unwrap(),
            &source,
            HOST_BACKEND.as_str(),
            &artifacts,
            10.0,
        )
        .unwrap();
        let record = Config::new(read_config(&state.join(CONFIG_NAME)).unwrap()).unwrap();
        assert!(record.vm_config().unwrap().boot.is_none());
        assert!(record.scratch().is_none());
        assert!(record.scratch_binding().unwrap().is_none());
        assert_eq!(record.source().unwrap(), Some(source));
        fixture
            .start("state", record.vm_config().unwrap(), "ready", 10.0)
            .unwrap();
        assert_eq!(
            fixture
                .requests("state")
                .iter()
                .map(|(kind, _)| *kind)
                .collect::<Vec<_>>(),
            [PING]
        );
        assert!(!state.join(StateFile::ActivationRecord.name()).exists());
        let plan: Value =
            serde_json::from_slice(&fs::read(state.join(StateFile::CapturePlan.name())).unwrap())
                .unwrap();
        assert_eq!(
            plan["process"],
            serde_json::to_value(&fixture.spawned()[0].0).unwrap()
        );
        let generation = plan["context"]["capture"]["disks"]["Live"]["generation_id"].clone();
        assert_eq!(
            generation == serde_json::to_value(record.workload().unwrap().generation_id).unwrap(),
            ram
        );
        assert!(!state.join("openvmm-capture").exists());
        let unchanged_config = fs::read(state.join(CONFIG_NAME)).unwrap();
        let arguments = &fixture.spawned()[0].1;
        assert!(arguments.iter().any(|arg| arg == "--restore-generation-id"));
        assert!(arguments.iter().any(|arg| arg == "--snapshot-destination"));
        for forbidden in [
            "--restore-activation-record",
            "--restore-network-policy",
            "--restore-memory",
            "--restore-processors",
            "--restore-absent-scratch",
            "--net",
            "--kernel",
            "--cmdline",
        ] {
            assert!(!arguments.iter().any(|arg| arg == forbidden), "{forbidden}");
        }
        assert_eq!(
            arguments
                .iter()
                .filter(|arg| *arg == "--microvm-sandbox-block")
                .count(),
            1
        );
        assert_eq!(state.join(".openvmm-private-scratch-Ab3xY9").exists(), !ram);
        let Opened::Running(process) = Process::open(&fixture.spawned()[0].0).unwrap() else {
            panic!()
        };
        process.kill().unwrap();
        process
            .wait(Instant::now() + KILL_TIMEOUT)
            .unwrap()
            .unwrap();
        let lock = LifecycleLock::acquire(&state, 5.0, false).unwrap();
        lock.clear_runtime().unwrap();
        drop(lock);
        assert!(!state.join(".openvmm-private-scratch-Ab3xY9").exists());
        // A paired restart restores the original artifact, never a previous clone's upper.
        fixture
            .start("state", record.vm_config().unwrap(), "ready", 10.0)
            .unwrap();
        assert_eq!(fixture.spawned().len(), 2);
        let restarted: Value =
            serde_json::from_slice(&fs::read(state.join(StateFile::CapturePlan.name())).unwrap())
                .unwrap();
        assert_eq!(
            restarted["context"]["capture"]["disks"]["Live"]["generation_id"] == generation,
            ram
        );
        assert_eq!(fs::read(state.join(CONFIG_NAME)).unwrap(), unchanged_config);
    }
}

#[test]
fn workload_restore_refuses_cold_or_platform_ready_and_cleans_failed_start() {
    for behavior in ["cold-ready", "platform-ready"] {
        let fixture = Fixture::workload(false, false);
        let error = fixture
            .start("state", fixture.restore.config.clone(), behavior, 10.0)
            .unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Protocol), "{error:?}");
        assert!(fixture.exited(0));
        assert_eq!(
            fixture
                .requests("state")
                .iter()
                .map(|(kind, _)| *kind)
                .collect::<Vec<_>>(),
            [PING]
        );
        let state = fixture.state("state");
        assert!(!state.join(".openvmm-private-scratch-Ab3xY9").exists());
        assert!(!state.join(StateFile::Runtime.name()).exists());
        assert!(!state.join(StateFile::Journal.name()).exists());
    }
}

#[test]
fn workload_restore_refuses_explicit_overrides_before_provision() {
    let fixture = Fixture::workload(true, true);
    let store = fixture.root.path().join("store");
    let state = fixture.state("command");
    for (option, value) in [
        ("--hostname", "nvx"),
        ("--workload-user", "65534:65534"),
        ("--memory-mib", "256"),
        ("--memory-mib", "512"),
        ("--upper", "ram"),
        ("--ram-upper-percent", "50"),
        ("--layer-format", "erofs"),
        ("--scratch", "must-not-open"),
        ("--entrypoint", "/bin/sh"),
        ("--arg", "must-not-run"),
        ("--mount", "/data,must-not-open,ro"),
        ("--mount-owner", "vmm"),
        ("--network-profile", "portable"),
        ("--network-egress", "allow"),
        ("--network-ingress", "deny"),
        ("--network-egress-policy-file", "must-not-open"),
        ("--host-loopback", "deny"),
    ] {
        let arguments = [
            "restore",
            "source",
            "--store-dir",
            store.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            option,
            value,
        ]
        .map(str::to_owned);
        let (command, extras) = snapshots::parse(&arguments).unwrap();
        assert!(extras.is_empty());
        let error = snapshots::run(None, command).unwrap_err();
        assert_eq!(
            error.code(),
            Some(ErrorCode::Unsupported),
            "{option}: {error:?}"
        );
        assert!(error.message().unwrap().contains(option), "{error:?}");
        assert!(!state.exists(), "{option}");
    }
}

#[test]
fn workload_restore_accepts_only_the_same_bound_lower_and_stale_binding_never_falls_back() {
    let fixture = Fixture::workload(true, false);
    let store = fixture.root.path().join("store");
    let state = fixture.state("command");
    let RootConfig::Layered(root) = &fixture.restore.config.root else {
        panic!()
    };
    let bound = fixture
        .store
        .lock(&name(), Deadline::after(10.0))
        .unwrap()
        .open()
        .unwrap()
        .key()
        .workload()
        .unwrap()
        .projection
        .lower
        .clone();
    let root_dir = artifact_root(&fixture.state("checkout"));
    let args = |layer: String| {
        [
            "restore".to_owned(),
            "source".to_owned(),
            "--store-dir".to_owned(),
            store.to_str().unwrap().to_owned(),
            "--state-dir".to_owned(),
            state.to_str().unwrap().to_owned(),
            "--layer".to_owned(),
            layer,
        ]
    };
    let given = format!("distro,{},{}", root.image.display(), bound.identity);
    let (command, _) = snapshots::parse(&args(given.clone())).unwrap();
    // The fake artifacts fail runtime compatibility only after successful metadata-only provision.
    let error = snapshots::run(Some(&root_dir), command).unwrap_err();
    assert!(
        error
            .message()
            .is_some_and(|message| message.starts_with(RUNTIME_IDENTITY_REFUSAL)),
        "{error:?}"
    );
    assert!(state.join(CONFIG_NAME).exists());
    deprovision(
        state.to_str().unwrap(),
        &Artifacts {
            root: Some(&root_dir),
        },
        5.0,
    )
    .unwrap();
    for layer in [
        format!(
            "distro,{},22222222-2222-2222-2222-222222222222",
            root.image.display()
        ),
        format!("distro,{},{}", store.display(), bound.identity),
    ] {
        let (command, _) = snapshots::parse(&args(layer)).unwrap();
        let error = snapshots::run(None, command).unwrap_err();
        assert!(
            error.message().unwrap().contains("same bound lower"),
            "{error:?}"
        );
        assert!(!state.exists());
    }
    OpenOptions::new()
        .write(true)
        .open(&root.image)
        .unwrap()
        .set_len(4096)
        .unwrap();
    let (command, _) = snapshots::parse(&args(given)).unwrap();
    let error = snapshots::run(None, command).unwrap_err();
    assert!(error.message().unwrap().contains("binding"), "{error:?}");
    assert!(!state.exists());
}

#[test]
fn run_restore_snapshot_refuses_a_workload_snapshot_before_provision() {
    let fixture = Fixture::workload(true, false);
    let state = fixture.state("one-off");
    let store = fixture.root.path().join("store");
    let error = run::run(
        None,
        run_options(&[
            "--restore-snapshot",
            "source",
            "--store-dir",
            store.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
        ]),
    )
    .unwrap_err();
    assert!(
        error
            .message()
            .unwrap()
            .contains("run cannot reattach a captured execution"),
        "{error:?}"
    );
    assert!(!state.exists());
}

#[test]
fn run_workload_refusal_precedes_bound_layer_checks() {
    let fixture = Fixture::workload(true, false);
    let state = fixture.state("one-off");
    let store = fixture.root.path().join("store");
    let layer = format!(
        "distro,{},22222222-2222-2222-2222-222222222222",
        fixture.state("non-bound.erofs").display()
    );
    let error = run::run(
        None,
        run_options(&[
            "--restore-snapshot",
            "source",
            "--store-dir",
            store.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--layer",
            &layer,
        ]),
    )
    .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported));
    assert_eq!(
        error.message(),
        Some(
            "workload snapshots restore with nvx snapshot restore; run cannot reattach a captured execution"
        )
    );
    assert!(!state.exists());
    assert!(fixture.spawned().is_empty());
}

/// Returns the configuration of a restore of `fixture`, of a GPT image if `gpt`, with an upper in
/// RAM if `ram`, one read-only share, and a policy that allows egress and publishes the guest's
/// listeners.
fn restored_config(fixture: &Fixture, gpt: bool, ram: bool) -> VmConfig {
    let mut config = fixture.restore.config.clone();
    let RootConfig::Layered(root) = &mut config.root else {
        unreachable!("the fixture restores a layered root");
    };
    if gpt {
        root.format = RootImage::gpt(None);
        root.gpt_first_partition_bound = Some(512 * 1024);
    }
    if ram {
        root.upper = UpperConfig::Ram {
            max_memory_percent: 33,
        };
    }
    let shared = fixture.root.path().join("work");
    fs::create_dir_all(&shared).unwrap();
    config.filesystem = Some(FilesystemConfig::Aggregate(ExportPlan {
        children: vec![ExportChild {
            root: shared,
            file: false,
            writable: false,
            denied: Vec::new(),
            allowed: Vec::new(),
            write: Vec::new(),
        }],
        binds: vec![Bind {
            child: 0,
            source: String::new(),
            target: "/work".to_owned(),
            read_only: true,
        }],
        owner: Owner::Vmm,
    }));
    let mut policy = NetworkPolicy::new(Access::Allow);
    policy.ingress = Access::Allow;
    config.network.as_mut().unwrap().policy = policy;
    config
}

#[test]
fn named_snapshots_restore_each_image_format_and_upper_with_their_own_policy_and_workload() {
    for (gpt, ram) in [(false, false), (false, true), (true, false), (true, true)] {
        let fixture = Fixture::new(true);
        let config = restored_config(&fixture, gpt, ram);
        let maps = config.mapping_table();
        fixture.start("state", config, "ready", 30.0).unwrap();
        let requests = fixture.requests("state");
        let kinds: Vec<u8> = requests.iter().map(|(kind, _)| *kind).collect();
        // The guest takes its record from its restore packet, and the host asks for its Ready.
        assert_eq!(kinds, [PING, MAPS, EXEC, STDIN_END]);
        assert!(requests[0].1.is_empty());
        let (record, identity) = fixture.activation("state");
        assert_eq!(identity, (1000, 1001, 0));
        let configuration = record.configuration();
        // The restore's own policy gives the guest its DNS server and announces its listeners.
        assert_eq!(
            configuration.network,
            Some(Network {
                dns: Some("10.42.0.1".parse().unwrap()),
                publication: Publication::Published,
                proxy: None,
            })
        );
        assert_eq!(matches!(configuration.image, Image::Gpt { .. }), gpt);
        assert_eq!(matches!(configuration.upper, Upper::Tmpfs { .. }), ram);
        assert_eq!(configuration.mappings, 1);
        // The snapshot's two online processors, of four.
        assert_eq!(configuration.resources.cpus, 2);
        assert_eq!(
            requests[1].1,
            encode_maps_payloads(&maps, v2::MAX_PAYLOAD).unwrap()[0]
        );
        let workload = protocol::Workload {
            argv: WORKLOAD.map(str::to_owned).to_vec(),
            timeout_ms: 0,
            cwd: None,
            environment: WorkloadEnvironment::Default,
        };
        assert_eq!(requests[2].1, encode_exec_payload(&workload).unwrap());
        let [(reference, arguments, _)] = &fixture.spawned()[..] else {
            panic!("one VM restores");
        };
        assert!(arguments.windows(2).any(|pair| {
            pair[0] == "--restore-activation-record"
                && Path::new(&pair[1])
                    == fixture
                        .state("state")
                        .join(StateFile::ActivationRecord.name())
        }));
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair[0] == "--network-ingress" && pair[1] == "allow")
        );
        assert!(
            arguments
                .iter()
                .any(|argument| argument == "--restore-network-policy")
        );
        assert_eq!(
            arguments
                .iter()
                .any(|argument| argument == "--restore-absent-scratch"),
            ram
        );
        // The VM runs on, committed with its view of the snapshot, whose lock is free again.
        let locked = StateDir::open(&fixture.state("state"))
            .unwrap()
            .lock(Deadline::after(5.0))
            .unwrap();
        assert_eq!(&locked.runtime().unwrap().unwrap().process, reference);
        assert!(locked.journal().unwrap().is_none());
        assert!(!fixture.exited(0));
        assert_eq!(fixture.view("state"), 3);
        assert!(fixture.snapshot_free());
    }
}

/// Returns `run ARGUMENTS`, parsed.
fn run_options(arguments: &[&str]) -> run::Options {
    let arguments: Vec<String> = arguments
        .iter()
        .map(|&argument| argument.to_owned())
        .collect();
    run::parse(&arguments).unwrap().0
}

#[test]
fn a_one_off_restore_installs_the_network_options_of_run_as_its_own_policy() {
    let fixture = Fixture::new(true);
    let options = run_options(&[
        "--restore-snapshot",
        "source",
        "--network-profile",
        "portable",
        "--network-egress",
        "deny",
        "--network-egress-allow",
        "10.42.0.1/32:udp:53",
        "--host-loopback",
        "allow",
        "--host-loopback-forward",
        "tcp:18080:8080",
    ]);
    // The run's options at the NIC of the snapshot, as `sandbox` lowers them and a start of the
    // sandbox records them.
    let nic = fixture
        .store
        .lock(&name(), Deadline::after(5.0))
        .unwrap()
        .open()
        .unwrap()
        .nic();
    let network = run::restored_network(options.network, nic).unwrap();
    let rules = network.egress_rules().unwrap();
    let mut config = fixture.restore.config.clone();
    config.network = sandbox_network(&network, &rules).unwrap();
    fixture.start("state", config, "ready", 30.0).unwrap();
    // The guest learns the DNS server that the policy lets it reach, and announces its listeners,
    // which the policy publishes on host loopback.
    let requests = fixture.requests("state");
    assert_eq!(requests[0].0, PING);
    assert_eq!(
        fixture.activation("state").0.configuration().network,
        Some(Network {
            dns: Some("10.42.0.1".parse().unwrap()),
            publication: Publication::Published,
            proxy: None,
        })
    );
    // OpenVMM installs the policy, egress, forwards, and host loopback, in place of the
    // snapshot's, at the NIC's address, which the restore does not name.
    let [(_, arguments, _)] = &fixture.spawned()[..] else {
        panic!("one VM restores");
    };
    for [option, value] in [
        ["--network-egress", "deny"],
        ["--network-egress-allow", "10.42.0.1/32:udp:53"],
        ["--host-loopback", "allow"],
        ["--host-loopback-forward", "tcp:18080:8080"],
    ] {
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair[0] == option && pair[1] == value),
            "{option} {value}: {arguments:?}"
        );
    }
    assert!(
        arguments
            .iter()
            .any(|argument| argument == "--restore-network-policy")
    );
    assert!(!arguments.iter().any(|argument| argument == "--net"));
}

#[test]
fn a_one_off_restore_refuses_the_network_options_of_a_snapshot_without_a_nic_before_it_provisions()
{
    let fixture = Fixture::new(false);
    let store = fixture.root.path().join("store");
    let state = fixture.state("state");
    let options = run_options(&[
        "--restore-snapshot",
        "source",
        "--store-dir",
        store.to_str().unwrap(),
        "--state-dir",
        state.to_str().unwrap(),
        "--layer",
        "distro,distro.erofs,11111111-1111-1111-1111-111111111111",
        "--upper",
        "ram",
        "--network-profile",
        "portable",
    ]);
    let error = run::run(None, options).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
    assert!(error.message().unwrap().contains("no NIC"), "{error:?}");
    assert!(!state.exists());
    assert!(fixture.spawned().is_empty());
}

#[test]
fn a_one_off_restore_ends_with_the_status_of_its_workload_once_its_vm_and_launch_have_ended() {
    let fixture = Fixture::new(false);
    let config = &fixture.restore.config;
    // A forwarded status changes nothing for a workload that exits with status 0.
    fixture
        .start_with("ready", config.clone(), "ready", 30.0, true)
        .unwrap();
    // Another status ends the start with that status, in place of the error of `snapshot
    // restore`, once the VM and its launch have ended, before the snapshot goes free, and so does
    // a signal's, 128 plus its number, as `sandbox run` ends.
    for (index, (state, status)) in [("failing", 3), ("signaled", 143)].into_iter().enumerate() {
        let error = fixture
            .start_with(state, config.clone(), state, 30.0, true)
            .unwrap_err();
        assert!(
            matches!(error, Exit::Status(found) if found == status),
            "{error:?}"
        );
        assert!(fixture.exited(index + 1));
        let locked = StateDir::open(&fixture.state(state))
            .unwrap()
            .lock(Deadline::after(5.0))
            .unwrap();
        assert!(locked.journal().unwrap().is_none());
        assert!(locked.runtime().unwrap().is_none());
        assert!(fixture.snapshot_free());
    }
}

#[test]
fn concurrent_restores_of_one_snapshot_wait_for_its_lock_until_the_first_vm_has_exited() {
    let fixture = Fixture::new(false);
    let config = &fixture.restore.config;
    let (first, second) = thread::scope(|scope| {
        let first = scope.spawn(|| fixture.start("first", config.clone(), "stall", 2.0));
        let until = Instant::now() + Duration::from_secs(20);
        while fixture.spawned().is_empty() {
            assert!(Instant::now() < until, "the first restore spawned no VM");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!fixture.snapshot_free());
        let second = fixture.start("second", config.clone(), "ready", 30.0);
        (first.join().unwrap(), second)
    });
    // The first VM never became ready, so its restore timed out and ended it, and the second VM
    // started only once the first had exited.
    assert_eq!(first.unwrap_err().code(), Some(ErrorCode::TimedOut));
    second.unwrap();
    let spawned = fixture.spawned();
    assert_eq!(spawned.len(), 2);
    assert!(spawned[1].2);
    assert!(fixture.exited(0));
    assert!(fixture.requests("first").is_empty());
    assert_eq!(fixture.requests("second").len(), 3);
    assert!(fixture.snapshot_free());
}

#[test]
fn a_failed_restore_ends_its_vm_and_its_launch_before_its_snapshot_goes_free() {
    for (behavior, code, message) in [
        ("malformed", ErrorCode::Protocol, "snapshot restore failed"),
        ("exit", ErrorCode::Exited, "OpenVMM exited during startup"),
        (
            "failing",
            ErrorCode::Other,
            "the restored workload ended with Exit status 3",
        ),
        // A guest that hangs up proves no exit: as for a cold start, its VM has the grace to exit
        // by itself before the start ends it.
        ("hangup", ErrorCode::Exited, "OpenVMM exited during startup"),
    ] {
        let fixture = Fixture::new(false);
        let error = fixture
            .start("state", fixture.restore.config.clone(), behavior, 30.0)
            .unwrap_err();
        assert_eq!(error.code(), Some(code), "{behavior}: {error:?}");
        assert!(
            error.message().is_some_and(|text| text.contains(message)),
            "{behavior}: {error:?}"
        );
        assert!(fixture.exited(0), "{behavior}");
        let locked = StateDir::open(&fixture.state("state"))
            .unwrap()
            .lock(Deadline::after(5.0))
            .unwrap();
        assert!(locked.journal().unwrap().is_none(), "{behavior}");
        assert!(locked.runtime().unwrap().is_none(), "{behavior}");
        assert!(fixture.snapshot_free(), "{behavior}");
    }
}

/// A restore whose guest fails before it is ready reports what the restore's evidence attributes
/// the failure to: the request, for a guest that ends its VM with the status of a root that does
/// not assemble, after the VM's outcome, the host, for an outcome report that cannot be read,
/// after the report's error, and nothing that it establishes for a malformed Ready.
#[test]
fn a_restore_that_fails_before_its_guest_is_ready_reports_its_attribution() {
    for (behavior, code, prefix, attribution) in [
        (
            "unusable-root",
            ErrorCode::Exited,
            "OpenVMM exited during startup: guest-exit status 54; restore failed during ",
            ": UnusableRoot, attributed to the request",
        ),
        (
            "unreadable-report",
            ErrorCode::Io,
            "cannot parse outcome report ",
            ": ReportUnreadable, attributed to the host",
        ),
        (
            "malformed",
            ErrorCode::Protocol,
            "snapshot restore failed: restore failed during ",
            ": Malformed, of unknown attribution",
        ),
    ] {
        let fixture = Fixture::new(false);
        let error = fixture
            .start("state", fixture.restore.config.clone(), behavior, 30.0)
            .unwrap_err();
        assert_eq!(error.code(), Some(code), "{behavior}: {error:?}");
        let message = error.message().unwrap_or_default();
        assert!(
            message.starts_with(prefix) && message.ends_with(attribution),
            "{behavior}: {message}"
        );
        assert!(fixture.exited(0), "{behavior}");
        assert!(fixture.snapshot_free(), "{behavior}");
    }
}

#[test]
fn a_restore_whose_spawn_cannot_confirm_that_its_vm_ended_recovers_it_before_its_snapshot_goes_free()
 {
    let fixture = Fixture::new(false);
    let state_dir = fixture.state("state");
    let mut lock = LifecycleLock::acquire(&state_dir, 30.0, true).unwrap();
    let source = fixture.source();
    let restore = Restore {
        source: &source,
        identity: (1000, 1001),
        forward_status: false,
    };
    let error = launch_locked(
        &mut lock,
        &fixture.restore.runtime,
        fixture.restore.config.clone(),
        Some(restore),
        None,
        30.0,
        |prepared| {
            // The VM runs, but the spawn cannot confirm that it ended.
            fixture.spawn(&state_dir, prepared, "stall")?;
            Err(crate::Error::new(
                ErrorKind::StillRunning,
                "the spawn cannot confirm that its VM ended",
            ))
        },
    )
    .unwrap_err();
    assert!(
        error
            .message()
            .is_some_and(|text| text.contains("cannot confirm that its VM ended")),
        "{error:?}"
    );
    // The journal's recovery ended the VM, which nothing recorded, before the snapshot went free.
    assert!(fixture.exited(0));
    assert!(lock.locked().journal().unwrap().is_none());
    assert!(fixture.snapshot_free());
}

#[test]
fn a_later_start_restores_again_with_an_upper_in_ram_but_never_with_a_scratch_image_it_gave() {
    for ram in [true, false] {
        let fixture = Fixture::new(false);
        let mut config = fixture.restore.config.clone();
        if ram {
            let RootConfig::Layered(root) = &mut config.root else {
                unreachable!("the fixture restores a layered root");
            };
            root.upper = UpperConfig::Ram {
                max_memory_percent: 33,
            };
        }
        fixture
            .start("state", config.clone(), "ready", 30.0)
            .unwrap();
        let Opened::Running(first) = Process::open(&fixture.spawned()[0].0).unwrap() else {
            panic!("the restored VM runs");
        };
        first.kill().unwrap();
        assert!(fixture.exited(0));
        LifecycleLock::acquire(&fixture.state("state"), 5.0, false)
            .unwrap()
            .clear_runtime()
            .unwrap();
        let again = fixture.start("state", config, "ready", 30.0);
        if ram {
            again.unwrap();
            assert_eq!(fixture.spawned().len(), 2);
            assert_eq!(fixture.requests("state").len(), 6);
        } else {
            // The guest of the first start may have written the image, which a restore's guest
            // refuses: nothing launches, and the view stays for deprovision.
            let error = again.unwrap_err();
            assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
            assert_eq!(fixture.spawned().len(), 1);
            assert_eq!(fixture.requests("state").len(), 3);
        }
        assert_eq!(fixture.view("state"), 3, "{ram}");
        assert!(fixture.snapshot_free());
    }
}

/// A restore boots the processors that its snapshot had online, whatever the processors with
/// which the sandbox's configuration boots it cold, such as those that `--processors` records.
#[test]
fn a_restore_boots_the_processors_that_its_snapshot_had_online_whatever_its_record_holds() {
    for processors in [1, 4, 8] {
        let fixture = Fixture::new(false);
        let mut config = fixture.restore.config.clone();
        config.processors = processors;
        fixture.start("state", config, "ready", 30.0).unwrap();
        let (record, _) = fixture.activation("state");
        // The snapshot's two online processors, of four.
        assert_eq!(record.configuration().resources.cpus, 2, "{processors}");
    }
}

#[test]
fn a_restore_whose_command_dies_before_ready_never_activates_and_recovery_ends_its_vm() {
    let fixture = Fixture::new(false);
    let state_dir = fixture.state("state");
    vm::create_private_dir(&state_dir).unwrap();
    let state = StateDir::open(&state_dir).unwrap();
    {
        // What a restore's start does before its guest is ready.
        let held = fixture.store.lock(&name(), Deadline::after(5.0)).unwrap();
        let snapshot = held.open().unwrap();
        let runtime = &fixture.restore.runtime;
        let vm = VmDir::open(&state_dir).unwrap();
        let prepared = vm::create(runtime, &fixture.restore.config, Some(&snapshot), &vm).unwrap();
        let mut locked = state.lock(Deadline::after(5.0)).unwrap();
        let mut launch = locked.begin_launch(&prepared, &runtime.identity).unwrap();
        let launched = fixture.spawn(&state_dir, prepared, "stall").unwrap();
        launch.record_process(launched.process.reference()).unwrap();
        // The command dies here: its locks go, and its journal, VM, and view stay.
    }
    assert!(fixture.snapshot_free());
    assert!(!fixture.exited(0));
    let recovered = state.lock(Deadline::after(10.0)).unwrap();
    assert!(fixture.exited(0));
    assert!(recovered.journal().unwrap().is_none());
    assert!(recovered.runtime().unwrap().is_none());
    assert!(fixture.requests("state").is_empty());
    assert_eq!(fixture.view("state"), 3);
}

#[test]
fn deprovision_removes_a_restored_sandboxs_view_only_under_its_snapshots_lock() {
    let fixture = Fixture::new(false);
    let state_dir = fixture.state("state");
    vm::create_private_dir(&state_dir).unwrap();
    {
        let held = fixture.store.lock(&name(), Deadline::after(5.0)).unwrap();
        let snapshot = held.open().unwrap();
        let vm = VmDir::open(&state_dir).unwrap();
        let runtime = &fixture.restore.runtime;
        // A start's preparation, which links the view and writes the guest's activation record.
        let mut prepared =
            vm::create(runtime, &fixture.restore.config, Some(&snapshot), &vm).unwrap();
        prepared.supply_activation_record(b"record").unwrap();
        drop(prepared);
    }
    assert!(state_dir.join(StateFile::ActivationRecord.name()).exists());
    let source = fixture.source();
    // The record of a restored sandbox, of an EROFS image with an upper in RAM.
    let image = fixture.root.path().join("distro.erofs");
    fs::write(&image, b"distro layer\n").unwrap();
    let layer = SandboxLayer::new(
        LayerRole::Distro,
        image.to_str().unwrap(),
        "11111111-1111-1111-1111-111111111111",
    );
    let binding = DistroBinding::verify(&layer).unwrap();
    let options = ProvisionConfig {
        hypervisor: "kvm",
        cpu_profile: None,
        processors: None,
        memory_mib: 512,
        cmdline: "",
        ram_upper_percent: None,
        hostname: DEFAULT_HOSTNAME,
        workload_identity: DEFAULT_WORKLOAD_IDENTITY,
        workload_snapshot_hook: None,
        workload_tier: crate::host::snapshot::SnapshotTier::WorkloadStart,
        export: None,
        network: None,
    };
    let distro = RecordedDistro::new(&layer, binding).unwrap();
    let text = serialize_launch(&distro, None, &options, Some(&source)).unwrap();
    write_json(&state_dir.join(CONFIG_NAME), &text).unwrap();
    let state_path = state_dir.to_str().unwrap();
    let artifacts = Artifacts { root: None };
    let held = fixture.store.lock(&name(), Deadline::after(5.0)).unwrap();
    let error = deprovision(state_path, &artifacts, 0.5).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::SandboxBusy), "{error:?}");
    assert_eq!(fixture.view("state"), 3);
    assert!(state_dir.join(CONFIG_NAME).exists());
    drop(held);
    deprovision(state_path, &artifacts, 5.0).unwrap();
    assert!(!state_dir.exists());
    // The snapshot's own files stay whole.
    fixture
        .store
        .lock(&name(), Deadline::after(5.0))
        .unwrap()
        .open()
        .unwrap();
}

/// A deprovision whose current directory is a restored sandbox's view of its snapshot removes the
/// view and the state directory, which Windows keeps while they hold the current directory of a
/// process: as `deprovision ..` run from the view does, and one run from a link to the view, a
/// junction on Windows, whose path names no ancestor of the view. Each runs in a process of its
/// own, the helper, whose current directory the test sets.
#[test]
fn deprovision_removes_a_restored_sandbox_from_inside_its_view() {
    let fixture = Fixture::new(false);
    let image = fixture.root.path().join("distro.erofs");
    fs::write(&image, b"distro layer\n").unwrap();
    let layer = SandboxLayer::new(
        LayerRole::Distro,
        image.to_str().unwrap(),
        "11111111-1111-1111-1111-111111111111",
    );
    let options = ProvisionConfig {
        hypervisor: "kvm",
        cpu_profile: None,
        processors: None,
        memory_mib: 512,
        cmdline: "",
        ram_upper_percent: None,
        hostname: DEFAULT_HOSTNAME,
        workload_identity: DEFAULT_WORKLOAD_IDENTITY,
        workload_snapshot_hook: None,
        workload_tier: crate::host::snapshot::SnapshotTier::WorkloadStart,
        export: None,
        network: None,
    };
    let link = fixture.state("link");
    for (state, linked) in [("state", false), ("linked", true)] {
        let state_dir = fixture.state(state);
        vm::create_private_dir(&state_dir).unwrap();
        {
            let held = fixture.store.lock(&name(), Deadline::after(5.0)).unwrap();
            let snapshot = held.open().unwrap();
            let vm = VmDir::open(&state_dir).unwrap();
            vm::create(
                &fixture.restore.runtime,
                &fixture.restore.config,
                Some(&snapshot),
                &vm,
            )
            .unwrap();
        }
        let distro = RecordedDistro::new(&layer, DistroBinding::verify(&layer).unwrap()).unwrap();
        let text = serialize_launch(&distro, None, &options, Some(&fixture.source())).unwrap();
        write_json(&state_dir.join(CONFIG_NAME), &text).unwrap();
        let view = state_dir.join(OPENVMM_DIR);
        let (current_dir, state_path) = if linked {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&view, &link).unwrap();
            #[cfg(windows)]
            crate::host::tests::junction(&link, &view);
            (link.clone(), state_dir.to_str().unwrap())
        } else {
            (view, "..")
        };
        let mut helper = std::process::Command::new(std::env::current_exe().unwrap());
        helper
            .args(["--exact", DEPROVISION_HELPER, "--ignored", "--nocapture"])
            .arg(state_path)
            .current_dir(current_dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output = crate::host::tests::spawn_locked(&mut helper)
            .unwrap()
            .wait_with_output()
            .unwrap();
        assert!(output.status.success(), "{state}: {output:?}");
        assert!(!state_dir.exists(), "{state}");
    }
}

/// Deprovisions the state directory that the last argument names, from the current directory
/// that the test that runs it sets; its path follows libtest's own arguments, as a filter that
/// names no test.
#[test]
#[ignore = "the deprovision of a test of deprovision's current directory, which that test runs"]
fn deprovision_helper() {
    let state_path = std::env::args().next_back().unwrap();
    deprovision(&state_path, &Artifacts { root: None }, 5.0).unwrap();
}

/// A start of a restored sandbox refuses a share of its snapshot store, through which the guest
/// could change the snapshot's files that the view of each restore links, before it takes the
/// snapshot's lock or launches anything.
#[test]
fn a_restored_start_refuses_a_share_of_its_snapshot_store() {
    let fixture = Fixture::new(false);
    let state_dir = fixture.state("state");
    vm::create_private_dir(&state_dir).unwrap();
    let image = fixture.root.path().join("distro.erofs");
    fs::write(&image, b"distro layer\n").unwrap();
    let layer = SandboxLayer::new(
        LayerRole::Distro,
        image.to_str().unwrap(),
        "11111111-1111-1111-1111-111111111111",
    );
    let binding = DistroBinding::verify(&layer).unwrap();
    let store = fixture.root.path().join("store");
    let mounts = sandbox_mounts(&[format!("/data,{},rw", store.display())], &[], None).unwrap();
    validate_mounts(&mounts).unwrap();
    let export = plan_mounts(&mounts).unwrap();
    let options = ProvisionConfig {
        hypervisor: if cfg!(windows) { "whp" } else { "kvm" },
        cpu_profile: None,
        processors: None,
        memory_mib: 512,
        cmdline: "",
        ram_upper_percent: None,
        hostname: DEFAULT_HOSTNAME,
        workload_identity: DEFAULT_WORKLOAD_IDENTITY,
        workload_snapshot_hook: None,
        workload_tier: crate::host::snapshot::SnapshotTier::WorkloadStart,
        export: export.as_ref(),
        network: None,
    };
    let distro = RecordedDistro::new(&layer, binding).unwrap();
    let source = fixture.source();
    let text = serialize_launch(&distro, None, &options, Some(&source)).unwrap();
    write_json(&state_dir.join(CONFIG_NAME), &text).unwrap();
    let root = fixture.state("checkout");
    let artifacts = Artifacts {
        root: Some(root.to_str().unwrap()),
    };
    let error = start(state_dir.to_str().unwrap(), &artifacts, 5.0, false).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
    let message = error.message().unwrap_or_default();
    assert!(
        message.contains("overlaps the sandbox's snapshot store"),
        "{message}"
    );
    assert_eq!(fixture.view("state"), 0);
    assert!(fixture.spawned().is_empty());
}

/// A distro layer that the fixture's snapshot restores: one 4 KiB block, which fits its 4 MiB
/// placeholder, with its block sizes.
const RESTORED_LAYER: [u8; 4096] = [0; 4096];

/// A backend that this host's operating system runs, other than the KVM that captured the snapshot
/// of [`Fixture::new`], which `snapshot restore` refuses before it provisions anything.
const OTHER_BACKEND: &str = if cfg!(windows) { "whp" } else { "mshv" };

/// This host's own backend, which captures the snapshot of the restores that pass the checks of
/// their provision: each start of their sandboxes then ends before it launches or links anything,
/// since the fakes of [`artifact_root`] have another runtime identity than the snapshot's, which
/// only a start checks.
const HOST_BACKEND: Hypervisor = if cfg!(windows) {
    Hypervisor::Whp
} else {
    Hypervisor::Kvm
};

/// The start of the refusal of a start whose runtime identity is not its snapshot's.
const RUNTIME_IDENTITY_REFUSAL: &str = "snapshot runtime identity differs";

/// Returns an artifact root with the fakes and provenance whose presence a start checks before
/// it launches anything, which no start of these tests runs.
fn artifact_root(root: &Path) -> String {
    let dir = ArtifactDir::from_dir(root).unwrap();
    for (artifact, provenance, field) in [
        (dir.openvmm(), OPENVMM_PROVENANCE_NAME, "executable_sha256"),
        (dir.kernel(), KERNEL_PROVENANCE_NAME, "kernel_sha256"),
        (
            dir.initramfs(Guest::Alpine),
            INITRAMFS_PROVENANCE_NAME,
            "initramfs_sha256",
        ),
    ] {
        for (path, contents) in [
            (artifact, "fake".to_owned()),
            (
                dir.artifact(provenance),
                json!({ "format": 1, field: "ab".repeat(32) }).to_string(),
            ),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
    }
    root.to_str().unwrap().to_owned()
}

/// `snapshot restore` provisions a sandbox whose configuration records the snapshot, the store as
/// the command resolved it, and the workload, an exec request that may hold whitespace and
/// quotes, which no boot token can, and starts it as a restore of that snapshot: a start under
/// another runtime identity than the snapshot's, which only a start checks, fails before it
/// launches or links anything, and leaves the sandbox provisioned.
#[test]
fn snapshot_restore_records_its_source_and_starts_a_restore_of_it() {
    let fixture = Fixture::captured_by(false, HOST_BACKEND);
    let root = artifact_root(&fixture.state("checkout"));
    let layer = fixture.state("distro.erofs");
    fs::write(&layer, RESTORED_LAYER).unwrap();
    let store = fixture.root.path().join("store");
    let state = fixture.state("command");
    let workload = ["/bin/echo", "a \"restored\" sandbox"];
    let arguments = [
        "restore",
        "source",
        "--store-dir",
        store.to_str().unwrap(),
        "--state-dir",
        state.to_str().unwrap(),
        "--layer",
        &format!(
            "distro,{},11111111-1111-1111-1111-111111111111",
            layer.display()
        ),
        "--upper",
        "ram",
        "--hypervisor",
        HOST_BACKEND.as_str(),
        "--memory-mib",
        "512",
        "--entrypoint",
        workload[0],
        "--arg",
        workload[1],
        "--timeout",
        "10",
    ]
    .map(str::to_owned);
    let (command, unrecognized) = snapshots::parse(&arguments).unwrap();
    assert!(unrecognized.is_empty(), "{unrecognized:?}");
    let error = snapshots::run(Some(&root), command).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
    assert!(
        error
            .message()
            .is_some_and(|message| message.starts_with(RUNTIME_IDENTITY_REFUSAL)),
        "{error:?}"
    );
    let record = read_config(&state.join(CONFIG_NAME)).unwrap();
    assert_eq!(record["source_snapshot"], "source");
    assert_eq!(
        record["source_mode"],
        json!({"Platform": {"workload": workload}})
    );
    assert_eq!(
        Config::new(record).unwrap().source().unwrap(),
        Some(Source {
            snapshot: name(),
            store: resolve(&store).unwrap(),
            mode: SourceMode::Platform {
                workload: workload.map(str::to_owned).to_vec()
            },
        })
    );
    assert_eq!(fixture.view("command"), 0);
    assert!(fixture.snapshot_free());
    let artifacts = Artifacts {
        root: Some(root.as_str()),
    };
    deprovision(state.to_str().unwrap(), &artifacts, 5.0).unwrap();
    assert!(!state.exists());
}

/// `snapshot restore` refuses a share that reaches its snapshot store, whose files the view of
/// each restore links, as every start of its sandbox would refuse it: before it records the
/// sandbox, so that no provisioned sandbox stays behind, which a corrected restore into the same
/// state directory would find provisioned.
#[test]
fn snapshot_restore_refuses_a_share_of_its_snapshot_store_before_it_provisions() {
    let fixture = Fixture::new(false);
    let root = artifact_root(&fixture.state("checkout"));
    let layer = fixture.state("distro.erofs");
    fs::write(&layer, "distro").unwrap();
    let store = fixture.root.path().join("store");
    let state = fixture.state("command");
    // The store itself, and a directory inside it.
    for shared in [store.clone(), store.join("snapshots")] {
        let arguments = [
            "restore",
            "source",
            "--store-dir",
            store.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--layer",
            &format!(
                "distro,{},11111111-1111-1111-1111-111111111111",
                layer.display()
            ),
            "--upper",
            "ram",
            "--hypervisor",
            if cfg!(windows) { "whp" } else { "kvm" },
            "--mount",
            &format!("/data,{},ro", shared.display()),
        ]
        .map(str::to_owned);
        let (command, unrecognized) = snapshots::parse(&arguments).unwrap();
        assert!(unrecognized.is_empty(), "{unrecognized:?}");
        let error = snapshots::run(Some(&root), command).unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
        let message = error.message().unwrap_or_default();
        assert!(
            message.contains("overlaps the sandbox's snapshot store"),
            "{message}"
        );
        assert!(!state.exists(), "{}", shared.display());
    }
    assert!(fixture.snapshot_free());
    assert!(fixture.spawned().is_empty());
}

/// `snapshot restore` refuses a configuration that its snapshot cannot restore, whatever the
/// runtime and the time of a restore, as every start of its sandbox would refuse it: before it
/// records the sandbox, so that no provisioned sandbox stays behind, which a corrected restore
/// into the same state directory would find provisioned. The fixture's snapshot boots with 512 MiB
/// of a 2048 MiB capacity, over a 4 MiB placeholder and a 2 MiB dormant scratch.
#[test]
fn snapshot_restore_refuses_a_configuration_that_its_snapshot_cannot_restore_before_it_provisions()
{
    const MIB: u64 = 1024 * 1024;
    let fixture = Fixture::captured_by(false, HOST_BACKEND);
    let root = artifact_root(&fixture.state("checkout"));
    let store = fixture.root.path().join("store");
    let state = fixture.state("command");
    let layer = fixture.state("distro.erofs");
    let scratch = fixture.state("scratch.ext4");
    let restore = |memory: Option<&str>, layer_length: u64, scratch_length: Option<u64>| {
        fs::File::create(&layer)
            .unwrap()
            .set_len(layer_length)
            .unwrap();
        let mut arguments = vec![
            "restore".to_owned(),
            "source".to_owned(),
            "--store-dir".to_owned(),
            store.display().to_string(),
            "--state-dir".to_owned(),
            state.display().to_string(),
            "--layer".to_owned(),
            format!(
                "distro,{},11111111-1111-1111-1111-111111111111",
                layer.display()
            ),
            "--hypervisor".to_owned(),
            HOST_BACKEND.as_str().to_owned(),
            "--timeout".to_owned(),
            "10".to_owned(),
        ];
        if let Some(memory) = memory {
            arguments.extend(["--memory-mib".to_owned(), memory.to_owned()]);
        }
        match scratch_length {
            Some(length) => {
                fs::File::create(&scratch).unwrap().set_len(length).unwrap();
                arguments.extend(["--scratch".to_owned(), scratch.display().to_string()]);
            }
            None => arguments.extend(["--upper".to_owned(), "ram".to_owned()]),
        }
        let (command, unrecognized) = snapshots::parse(&arguments).unwrap();
        assert!(unrecognized.is_empty(), "{unrecognized:?}");
        snapshots::run(Some(&root), command).unwrap_err()
    };
    for (memory, layer_length, scratch_length, refusal) in [
        // The sandbox's default memory, 256 MiB, below the snapshot's boot memory.
        (
            None,
            4096,
            None,
            "snapshot memory must be from boot 536870912 to capacity 2147483648 bytes, not \
             268435456",
        ),
        (
            Some("2176"),
            4096,
            None,
            "snapshot memory must be from boot 536870912 to capacity 2147483648 bytes, not \
             2281701376",
        ),
        (
            Some("600"),
            4096,
            None,
            "snapshot memory must be aligned to 128 MiB",
        ),
        (
            Some("512"),
            4 * MIB + 4096,
            None,
            "snapshot image length 4198400 exceeds the placeholder's 4194304 bytes",
        ),
        (
            Some("512"),
            4096,
            Some(MIB),
            "differs from the dormant scratch's",
        ),
    ] {
        let error = restore(memory, layer_length, scratch_length);
        assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
        let message = error.message().unwrap_or_default();
        assert!(message.contains(refusal), "{message}");
        assert!(!state.exists(), "{message}");
    }
    assert!(fixture.snapshot_free());
    assert!(fixture.spawned().is_empty());
    // Nothing stays behind, so a corrected restore into the same state directory provisions its
    // sandbox, whose start another runtime identity than the snapshot's then ends.
    let error = restore(Some("512"), 4096, None);
    assert!(
        error
            .message()
            .is_some_and(|message| message.starts_with(RUNTIME_IDENTITY_REFUSAL)),
        "{error:?}"
    );
    assert!(state.join(CONFIG_NAME).exists());
    let artifacts = Artifacts {
        root: Some(root.as_str()),
    };
    deprovision(state.to_str().unwrap(), &artifacts, 5.0).unwrap();
    assert!(!state.exists());
    assert!(fixture.snapshot_free());
}

/// `snapshot restore` refuses another backend than the one that captured its snapshot, which each
/// start of its sandbox takes from the sandbox's configuration, and every start would refuse:
/// before it records the sandbox, so that no provisioned sandbox stays behind, which a restore
/// under the snapshot's backend into the same state directory would find provisioned. The refusal
/// names both backends, and `run --restore-snapshot` refuses another backend alike.
#[test]
fn snapshot_restore_refuses_another_backend_than_its_snapshots_before_it_provisions() {
    let fixture = Fixture::new(false);
    let root = artifact_root(&fixture.state("checkout"));
    let layer = fixture.state("distro.erofs");
    fs::write(&layer, RESTORED_LAYER).unwrap();
    let layer = format!(
        "distro,{},11111111-1111-1111-1111-111111111111",
        layer.display()
    );
    let store = fixture.root.path().join("store");
    let state = fixture.state("command");
    // A configuration that the snapshot restores, but under another backend than its own, KVM.
    let options = [
        "--store-dir",
        store.to_str().unwrap(),
        "--state-dir",
        state.to_str().unwrap(),
        "--layer",
        layer.as_str(),
        "--upper",
        "ram",
        "--hypervisor",
        OTHER_BACKEND,
        "--memory-mib",
        "512",
        "--timeout",
        "10",
    ];
    let refusal =
        format!("snapshot backend kvm differs from the runtime's hypervisor {OTHER_BACKEND}");
    let arguments: Vec<String> = ["restore", "source"]
        .into_iter()
        .chain(options)
        .map(str::to_owned)
        .collect();
    let (command, unrecognized) = snapshots::parse(&arguments).unwrap();
    assert!(unrecognized.is_empty(), "{unrecognized:?}");
    let error = snapshots::run(Some(&root), command).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
    assert_eq!(error.message(), Some(refusal.as_str()));
    assert!(!state.exists());
    let one_off: Vec<&str> = ["--restore-snapshot", "source"]
        .into_iter()
        .chain(options)
        .collect();
    let error = run::run(Some(&root), run_options(&one_off)).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
    assert_eq!(error.message(), Some(refusal.as_str()));
    assert!(!state.exists());
    assert!(fixture.snapshot_free());
    assert!(fixture.spawned().is_empty());
}

/// `snapshot restore` refuses a hypervisor that this host's operating system cannot run, which
/// every start of its sandbox would fail on, before it opens the store or locks the snapshot, so
/// that it reports that refusal and leaves the store as it was, whatever the snapshot.
#[test]
fn snapshot_restore_refuses_a_hypervisor_that_this_host_cannot_run_before_it_locks_the_snapshot() {
    let fixture = Fixture::new(false);
    let root = artifact_root(&fixture.state("checkout"));
    let layer = fixture.state("distro.erofs");
    fs::write(&layer, "distro").unwrap();
    let store = fixture.root.path().join("store");
    let state = fixture.state("command");
    let (hypervisor, refusal) = if cfg!(windows) {
        ("kvm", "hypervisor kvm is not supported on windows")
    } else {
        ("whp", "hypervisor whp is not supported on linux")
    };
    let locks = || fs::read_dir(store.join("locks")).unwrap().count();
    let before = locks();
    // A snapshot that the store lacks, whose lock a restore that got as far as the store creates.
    let arguments = [
        "restore",
        "absent",
        "--store-dir",
        store.to_str().unwrap(),
        "--state-dir",
        state.to_str().unwrap(),
        "--layer",
        &format!(
            "distro,{},11111111-1111-1111-1111-111111111111",
            layer.display()
        ),
        "--upper",
        "ram",
        "--hypervisor",
        hypervisor,
        "--timeout",
        "10",
    ]
    .map(str::to_owned);
    let (command, unrecognized) = snapshots::parse(&arguments).unwrap();
    assert!(unrecognized.is_empty(), "{unrecognized:?}");
    let error = snapshots::run(Some(&root), command).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
    assert_eq!(error.message(), Some(refusal));
    assert_eq!(locks(), before);
    assert!(!state.exists());
}

/// On Linux, each start of a sandbox of `snapshot restore` also gives OpenVMM the restore-ready
/// socket in its state directory, six bytes longer than the control socket: `snapshot restore`
/// refuses a state directory in which OpenVMM could not take it, as every start would, before it
/// provisions anything, though a sandbox that boots cold could start there.
#[cfg(unix)]
#[test]
fn snapshot_restore_refuses_a_state_directory_whose_restore_ready_socket_openvmm_cannot_take() {
    let fixture = Fixture::new(false);
    let root = artifact_root(&fixture.state("checkout"));
    let layer = fixture.state("distro.erofs");
    // A configuration that the snapshot restores, so that only the state directory is refused.
    fs::write(&layer, RESTORED_LAYER).unwrap();
    let store = fixture.root.path().join("store");
    // `STATE/restore-ready.sock` is 108 bytes long, and `STATE/control.sock` 102.
    let parent = resolve(fixture.root.path()).unwrap();
    let name_bytes = 108usize
        .checked_sub(parent.as_os_str().len() + "/".len() + "/restore-ready.sock".len())
        .expect("a short temporary directory is needed for the socket boundary");
    let state = parent.join("s".repeat(name_bytes));
    let arguments = [
        "restore",
        "source",
        "--store-dir",
        store.to_str().unwrap(),
        "--state-dir",
        state.to_str().unwrap(),
        "--layer",
        &format!(
            "distro,{},11111111-1111-1111-1111-111111111111",
            layer.display()
        ),
        "--upper",
        "ram",
        "--hypervisor",
        "kvm",
        "--memory-mib",
        "512",
        "--timeout",
        "10",
    ]
    .map(str::to_owned);
    let (command, unrecognized) = snapshots::parse(&arguments).unwrap();
    assert!(unrecognized.is_empty(), "{unrecognized:?}");
    let error = snapshots::run(Some(&root), command).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
    let expected = format!(
        "the VM socket {}/restore-ready.sock must be shorter than 108 bytes and hold no ',' or '='",
        state.display()
    );
    assert_eq!(error.message(), Some(expected.as_str()));
    assert!(!state.exists());
    assert!(fixture.snapshot_free());
}

/// `run --restore-snapshot` takes the workloads that `snapshot restore` takes, exec requests that
/// may hold whitespace and quotes, which no boot token can: its one-off provisions the sandbox and
/// starts a restore of the snapshot, which another runtime identity than the snapshot's ends
/// before it launches or links anything, and then removes the sandbox.
#[test]
fn a_one_off_restore_takes_the_workloads_of_snapshot_restore() {
    let fixture = Fixture::captured_by(false, HOST_BACKEND);
    let root = artifact_root(&fixture.state("checkout"));
    let layer = fixture.state("distro.erofs");
    fs::write(&layer, RESTORED_LAYER).unwrap();
    let layer = format!(
        "distro,{},11111111-1111-1111-1111-111111111111",
        layer.display()
    );
    let store = fixture.root.path().join("store");
    let state = fixture.state("one-off");
    let options = run_options(&[
        "--restore-snapshot",
        "source",
        "--store-dir",
        store.to_str().unwrap(),
        "--state-dir",
        state.to_str().unwrap(),
        "--layer",
        &layer,
        "--upper",
        "ram",
        "--hypervisor",
        HOST_BACKEND.as_str(),
        "--memory-mib",
        "512",
        "--entrypoint",
        "/bin/echo",
        "--arg",
        "a \"restored\" sandbox",
        "--timeout",
        "10",
    ]);
    let error = run::run(Some(&root), options).unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error:?}");
    assert!(
        error
            .message()
            .is_some_and(|message| message.starts_with(RUNTIME_IDENTITY_REFUSAL)),
        "{error:?}"
    );
    assert!(!state.exists());
    assert!(fixture.snapshot_free());
}

/// Reads one record of the control endpoint, or `None` once the host has gone.
fn read_record(stream: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    let mut header = [0; OUTER_HEADER_LEN];
    stream.read_exact(&mut header).ok()?;
    let header = decode_outer_header(&header).unwrap();
    let mut payload = vec![0; header.length];
    stream.read_exact(&mut payload).ok()?;
    Some((header.record_type, payload))
}

/// Serves one session of the host as the guest of the recipe's behavior does, and traces its
/// requests, and the end of the standard input of the workload that the Start runs.
fn serve(stream: &mut (impl Read + Write), capability: &[u8], epoch: u64, recipe: &Value) {
    let Some((kind, payload)) = read_record(stream) else {
        return;
    };
    assert_eq!((kind, payload.as_slice()), (OUTER_HOST_ATTACH, capability));
    let ready = encode_outer(OUTER_READY, &[7; 16], epoch, 0, &[]).unwrap();
    if stream.write_all(&ready).is_err() {
        return;
    }
    let trace = recipe["trace"].as_str().unwrap();
    // Traces the frame of a DATA record, and returns its kind, its request ID and its payload.
    let request = |frame: &[u8]| {
        let (request_id, _) = Frame::decode(frame).unwrap();
        let (kind, payload) = (frame[5], &frame[24..]);
        let line = json!({"kind": kind, "payload": hex(payload)});
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(trace)
            .unwrap();
        writeln!(file, "{line}").unwrap();
        (kind, request_id, payload.to_vec())
    };
    let mut sequence = 1;
    while let Some((kind, frame)) = read_record(stream) {
        assert_eq!(kind, OUTER_DATA);
        let (kind, request_id, payload) = request(&frame);
        // A guest that hangs up does once it has the workload's Start, which it never answers.
        if kind == EXEC && recipe["behavior"] == "hangup" {
            return;
        }
        let ready = |activation: &[u8]| {
            let frame = Frame::Ready {
                version: v2::VERSION,
                activation,
            };
            frame.encode(request_id).unwrap()
        };
        let replies = match kind {
            PING if recipe["behavior"] == "malformed" => vec![ready(&[0])],
            // The guest cannot assemble its root, and powers off with the status of the failure's
            // class, which OpenVMM reports, and then exits with, or reports unreadably.
            PING if matches!(
                recipe["behavior"].as_str(),
                Some("unusable-root" | "unreadable-report")
            ) =>
            {
                let code = status::GUEST_RESTORE_ROOT;
                let report = json!({
                    "schema_version": 1,
                    "outcome": {"operation": "managed", "category": "guest-exit", "status_code": code},
                    "teardown": {"workers": true},
                });
                let report = match recipe["behavior"].as_str() {
                    Some("unreadable-report") => "{ truncated".to_owned(),
                    _ => report.to_string(),
                };
                fs::write(recipe["outcome"].as_str().unwrap(), report).unwrap();
                std::process::exit(code.into());
            }
            // The guest took its record from its restore packet, whose activation record the
            // launch supplied, and reports its transaction to the host's request for Ready.
            PING => {
                assert!(payload.is_empty());
                let reported = match recipe["behavior"].as_str() {
                    Some("cold-ready") => GuestRestoreReady::Cold,
                    Some("platform-ready") => GuestRestoreReady::Activated {
                        transaction: TransactionId::from_bytes([1; 16]),
                    },
                    _ => match recipe["activation"].as_str() {
                        Some(path) => {
                            GuestRestoreReady::of(&activation(&fs::read(path).unwrap()).0)
                        }
                        None => GuestRestoreReady::Resumed,
                    },
                };
                vec![ready(&reported.encode())]
            }
            MAPS => vec![ready(&[])],
            // The workload reads its standard input until its end, which follows the Start,
            // writes its output, then exits, with status 3 if it fails, or SIGTERM ends it.
            _ => {
                let (_, end) = read_record(stream).unwrap();
                assert_eq!(request(&end), (STDIN_END, request_id, Vec::new()));
                let (status, outcome) = match recipe["behavior"].as_str() {
                    Some("failing") => (3, Outcome::Exit),
                    Some("signaled") => (143, Outcome::Signal),
                    _ => (0, Outcome::Exit),
                };
                [
                    Frame::Stdout(b"restored\n"),
                    Frame::Exit { status, outcome },
                ]
                .map(|frame| frame.encode(request_id).unwrap())
                .to_vec()
            }
        };
        for reply in replies {
            let record = encode_outer(OUTER_DATA, &[7; 16], epoch, sequence, &reply).unwrap();
            if stream.write_all(&record).is_err() {
                return;
            }
            sequence += 1;
        }
    }
}

#[test]
#[ignore = "the fake VMM and guest of a test restore; not real-VM restore proof"]
fn restore_helper() {
    let mut capability = Vec::new();
    std::io::stdin().read_to_end(&mut capability).unwrap();
    let recipe = PathBuf::from(std::env::args_os().last().unwrap());
    let recipe: Value = serde_json::from_slice(&fs::read(recipe).unwrap()).unwrap();
    let field = |name: &str| recipe[name].as_str().unwrap().to_owned();
    if recipe["behavior"] == "exit" {
        std::process::exit(3);
    }
    #[cfg(target_os = "linux")]
    let server = std::os::unix::net::UnixListener::bind(field("endpoint")).unwrap();
    #[cfg(windows)]
    let server = platform::tests::control_server(&field("endpoint"));
    if recipe["behavior"] == "stall" {
        // The VM serves its control endpoint, but its guest never becomes ready.
        loop {
            #[cfg(target_os = "linux")]
            thread::sleep(Duration::from_secs(1));
            #[cfg(windows)]
            {
                platform::tests::accept_control(&server);
                // Each client keeps the pipe until it hangs up.
                let _ = std::io::copy(&mut &server, &mut std::io::sink());
                platform::tests::disconnect_control(&server);
            }
        }
    }
    #[cfg(target_os = "linux")]
    let mut event = std::os::unix::net::UnixStream::connect(field("ready")).unwrap();
    #[cfg(windows)]
    let mut event = OpenOptions::new()
        .write(true)
        .open(field("ready").replace('/', "\\"))
        .unwrap();
    event.write_all(READY_EVENT).unwrap();
    drop(event);
    for epoch in 1.. {
        #[cfg(target_os = "linux")]
        let mut stream = server.accept().unwrap().0;
        #[cfg(windows)]
        let mut stream = {
            platform::tests::accept_control(&server);
            &server
        };
        serve(&mut stream, &capability, epoch, &recipe);
        #[cfg(windows)]
        platform::tests::disconnect_control(&server);
        if recipe["behavior"] == "hangup" {
            // The VM exits by itself, a while after its guest hung up.
            #[cfg(target_os = "linux")]
            drop(stream);
            thread::sleep(Duration::from_secs(2));
            std::process::exit(4);
        }
    }
}
