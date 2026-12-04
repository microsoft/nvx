//! V9: rooted workload capture, rollback and independently repaired clones through the library.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::guest_restore::GuestRestoreReady;
use crate::host::config::workload::{
    BindingFormat, DistroBindingRecord, WorkloadArtifactId, WorkloadProjection, WorkloadRoot,
    WorkloadUpper,
};
use crate::host::config::{
    Boot, Capacity, CaptureConfig, ConsoleAttachment, DiskCapture, Invariants, LayeredRoot,
    RootConfig, UpperConfig, VmConfig,
};
use crate::host::runtime::{
    ArtifactIdentity, CompatibilityIdentity, Hypervisor, LaunchOptions, Runtime, RuntimeIdentity,
};
use crate::host::seal::FileSeal;
use crate::host::session::{self, ControlSession, ExecEvent};
use crate::host::snapshot::{
    CaptureContext, ScratchRestoreMode, Snapshot, StorageGenerationId, finish_workload_capture,
};
use crate::host::vm::{self, Launched, VmDir};
use crate::protocol::root::{Journal, OverlayMode};
use crate::protocol::view::{MachineIdMode, View};
use crate::protocol::workload_snapshot::WorkloadSnapshotConfig;
use crate::protocol::{CaptureMode, Workload, WorkloadEnvironment};

mod instance;

const TREE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../scripts/nvx_tools/microvm_test_scripts/workload-rooted-tree.sh.in"
));
const HOOK: &str = "set -eu;d=/dev/shm/nvx-v9;a=$(cat $d/parent);b=$(cat $d/grandchild);\
    sleep .1;test \"$a\" = \"$(cat $d/parent)\";test \"$b\" = \"$(cat $d/grandchild)\";\
    test \"$(cat /proc/self/cgroup)\" = 0::/;test \"$(id -u):$(id -g)\" = 1000:1001;\
    grep -q '^CapEff:.*0000000000000000$' /proc/self/status;\
    grep -q '^NoNewPrivs:.*1$' /proc/self/status;\
    printf '%s %s\\n' \"$a\" \"$b\" >$d/hook";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Inputs {
    backend: String,
    openvmm: PathBuf,
    kernel: PathBuf,
    initramfs: PathBuf,
    image: PathBuf,
    image_uuid: String,
    scratch_template: PathBuf,
    vm_dir: PathBuf,
    cpu_profile: Option<String>,
    memory_mib: u64,
    timeout_seconds: f64,
    #[serde(default)]
    cli: Option<Vec<String>>,
}

struct Running {
    launched: Launched,
    console: Option<std::thread::JoinHandle<io::Result<()>>>,
    timeout: Duration,
}

impl Drop for Running {
    fn drop(&mut self) {
        let now = Instant::now();
        let _ = vm::stop(
            &self.launched.process,
            &self.launched.outputs,
            |_| false,
            now,
            now + Duration::from_secs(10),
        );
        if let Some(console) = self.console.take() {
            let _ = console.join();
        }
    }
}

impl Running {
    fn connect(&self) -> ControlSession {
        let deadline = Instant::now() + self.timeout;
        let process = self.launched.process.reference();
        let transport = session::connect(
            &self.launched.outputs.endpoint,
            process.pid,
            process.start_time,
            deadline,
        )
        .unwrap();
        ControlSession::attach(transport, self.launched.capability.as_bytes(), deadline).unwrap()
    }

    fn stop(&self, session: &mut ControlSession) {
        session.stop(Instant::now() + self.timeout).unwrap();
        assert!(
            self.launched
                .process
                .wait(Instant::now() + self.timeout)
                .unwrap()
                .is_some()
        );
        let report = crate::host::report::read(&self.launched.outputs.outcome)
            .unwrap()
            .unwrap();
        assert_eq!(report.category.as_deref(), Some("success"));
        assert_eq!(report.status_code, Some(0));
        assert_eq!(report.teardown_complete, Some(true));
    }
}

fn runtime(inputs: &Inputs) -> Runtime {
    assert_eq!(inputs.backend, "kvm", "V9 currently proves only KVM");
    let artifact = ArtifactIdentity::new("nvx-workload-rooted-snapshot-fixture").unwrap();
    Runtime {
        openvmm: inputs.openvmm.clone(),
        kernel: inputs.kernel.clone(),
        initramfs: inputs.initramfs.clone(),
        identity: RuntimeIdentity::new(
            artifact.clone(),
            artifact.clone(),
            artifact,
            CompatibilityIdentity::new("nvx-workload-rooted-snapshot").unwrap(),
        ),
        hypervisor: Hypervisor::Kvm,
        cpu_profile: inputs.cpu_profile.clone(),
        windows_breakaway: false,
        options: LaunchOptions::default(),
    }
}

fn configuration(inputs: &Inputs, scratch: Option<&Path>, hook: Option<&str>) -> VmConfig {
    let image = File::open(&inputs.image).unwrap();
    let geometry =
        crate::host::sandbox::block_geometry(&image, &inputs.image, "bound lower").unwrap();
    let mut manifest = inputs.image.as_os_str().to_os_string();
    manifest.push(crate::host::artifacts::DISTRO_MANIFEST_SUFFIX);
    let manifest = match File::open(PathBuf::from(manifest)) {
        Ok(file) => Some(FileSeal::of(&file).unwrap()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => panic!("cannot seal the layer manifest: {error}"),
    };
    let lower = DistroBindingRecord {
        version: 1,
        format: BindingFormat::Erofs,
        identity: inputs.image_uuid.clone(),
        path: inputs.image.clone(),
        image: FileSeal::of(&image).unwrap(),
        manifest,
        policy_revision: 1,
        policy_accepted: true,
    };
    let view = View {
        hostname: b"rooted-workload".to_vec(),
        machine_id: MachineIdMode::Generated,
    };
    let upper = scratch.map_or(
        UpperConfig::Ram {
            max_memory_percent: 50,
        },
        |path| UpperConfig::Scratch {
            path: path.to_owned(),
            journal: Journal::Allowed,
        },
    );
    let capture = hook.map(|hook| CaptureConfig {
        disks: DiskCapture::Live {
            tier: crate::host::snapshot::SnapshotTier::WorkloadStart,
            image: geometry,
            scratch: scratch.map(|path| {
                crate::host::sandbox::block_geometry(&File::open(path).unwrap(), path, "scratch")
                    .unwrap()
            }),
            generation_id: StorageGenerationId::random().unwrap(),
            artifact_id: WorkloadArtifactId::random().unwrap(),
            workload: Box::new(WorkloadProjection {
                lower: lower.clone(),
                root: WorkloadRoot {
                    upper: scratch.map_or(
                        WorkloadUpper::Ram {
                            max_memory_percent: 50,
                        },
                        |_| WorkloadUpper::Scratch {
                            journal: true,
                            restore_mode: ScratchRestoreMode::PrivateCopy,
                        },
                    ),
                    trust_lowers: true,
                    gpt_first_partition_bound: None,
                },
                hostname: view.hostname.clone(),
                uid: 1000,
                gid: 1001,
                workload_snapshots: true,
                hook: hook.to_owned(),
                network: None,
            }),
        },
        processors: Capacity {
            boot: 1,
            capacity: 1,
        },
        memory: Capacity {
            boot: inputs.memory_mib,
            capacity: inputs.memory_mib,
        },
        invariants: Invariants::new(),
    });
    let tokens = WorkloadSnapshotConfig {
        enabled: hook.is_some(),
        hook: hook.map(str::to_owned),
    }
    .tokens()
    .unwrap()
    .join(" ");
    VmConfig {
        processors: 1,
        memory_mib: inputs.memory_mib,
        root: RootConfig::Layered(LayeredRoot {
            image: inputs.image.clone(),
            format: lower.root_image().unwrap(),
            gpt_first_partition_bound: None,
            upper,
            overlay: OverlayMode::TrustedLowers,
        }),
        view,
        network: None,
        filesystem: None,
        console: ConsoleAttachment::Listener,
        boot: Some(Boot {
            command_line: format!(
                "nvx_sandbox=1 nvx_mode=managed nvx_identity=1000:1001 nvx_workload_account=create {tokens}",
            ),
            memory_capacity_mib: None,
            capture,
        }),
    }
}

fn launch(
    inputs: &Inputs,
    runtime: &Runtime,
    config: &VmConfig,
    path: &Path,
    snapshot: Option<&Snapshot>,
) -> (Running, Option<CaptureContext>) {
    launch_with_arguments(inputs, runtime, config, path, snapshot, &[])
}

fn launch_with_arguments(
    inputs: &Inputs,
    runtime: &Runtime,
    config: &VmConfig,
    path: &Path,
    snapshot: Option<&Snapshot>,
    extra: &[std::ffi::OsString],
) -> (Running, Option<CaptureContext>) {
    vm::create_private_dir(path).unwrap();
    let dir = VmDir::open(path).unwrap();
    let mut prepared = vm::create(runtime, config, snapshot, &dir).unwrap();
    let context = prepared.capture_context().cloned();
    if !extra.is_empty() {
        let mut arguments = prepared.arguments().to_vec();
        arguments.extend_from_slice(extra);
        prepared = prepared.run_instead(runtime.openvmm.clone(), arguments);
    }
    (spawn_prepared(inputs, path, prepared), context)
}

fn spawn_prepared(inputs: &Inputs, path: &Path, prepared: vm::Prepared) -> Running {
    let timeout = Duration::from_secs_f64(inputs.timeout_seconds);
    let mut launched = vm::spawn(prepared).unwrap();
    let mut console = launched.console(Instant::now() + timeout).unwrap();
    let mut log = File::create(path.join("guest.log")).unwrap();
    let console = std::thread::spawn(move || {
        let mut bytes = [0; 4096];
        loop {
            match console.read(&mut bytes, Some(Instant::now() + timeout)) {
                Ok(0) => return Ok(()),
                Ok(count) => log.write_all(&bytes[..count])?,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        }
    });
    if let Some(ready) = &mut launched.ready {
        let mut bytes = Vec::new();
        let deadline = Instant::now() + timeout;
        while ready
            .receive(
                &launched.process,
                &mut bytes,
                4096,
                deadline.saturating_duration_since(Instant::now()),
            )
            .unwrap()
        {
            assert!(Instant::now() < deadline, "restore-ready timed out");
        }
        crate::protocol::restore_ready::parse_ready_event(&bytes).unwrap();
    }
    Running {
        launched,
        console: Some(console),
        timeout,
    }
}

fn exec(session: &mut ControlSession, argv: Vec<String>, timeout: Duration) -> Vec<u8> {
    let workload = Workload {
        argv,
        timeout_ms: 5_000,
        cwd: None,
        environment: WorkloadEnvironment::Default,
    };
    let payload = crate::protocol::encode_exec_payload(&workload).unwrap();
    let id = super::super::request_id().unwrap();
    let deadline = Instant::now() + timeout;
    session.start_exec(id, &payload, deadline).unwrap();
    session.close_stdin(id, deadline).unwrap();
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    loop {
        match session.next_exec_event(id, Some(deadline)).unwrap() {
            ExecEvent::Stdout(bytes) => stdout.extend(bytes),
            ExecEvent::Stderr(bytes) => stderr.extend(bytes),
            ExecEvent::Exit { category, status } => {
                assert_eq!(
                    category,
                    crate::protocol::v2::Outcome::Exit,
                    "{}",
                    String::from_utf8_lossy(&stderr)
                );
                assert_eq!(status, 0, "{}", String::from_utf8_lossy(&stderr));
                return stdout;
            }
            event => panic!(
                "unexpected EXEC event: {event:?}; {}",
                String::from_utf8_lossy(&stderr)
            ),
        }
    }
}

fn shell(session: &mut ControlSession, script: &str, timeout: Duration) -> String {
    String::from_utf8(exec(
        session,
        vec!["/bin/sh".into(), "-c".into(), script.into()],
        timeout,
    ))
    .unwrap()
}

fn counters(session: &mut ControlSession, timeout: Duration) -> [u64; 2] {
    let text = shell(
        session,
        "cat /dev/shm/nvx-v9/parent /dev/shm/nvx-v9/grandchild",
        timeout,
    );
    let values: Vec<_> = text
        .split_whitespace()
        .map(|number| number.parse().unwrap())
        .collect();
    values.try_into().expect("two whole counters")
}

fn progressing(session: &mut ControlSession, timeout: Duration) -> ([u64; 2], [u64; 2]) {
    let before = counters(session, timeout);
    std::thread::sleep(Duration::from_millis(100));
    let after = counters(session, timeout);
    assert!(
        after
            .iter()
            .zip(before)
            .all(|(after, before)| *after > before),
        "{before:?} -> {after:?}"
    );
    (before, after)
}

fn random_probe() -> String {
    // A standalone x86-64 ELF: getrandom(stack,16,0), require 16 bytes, write them, exit.
    // It uses no interpreter, library, entropy device or hash.
    let code: &[u8] = &[
        0x48, 0x83, 0xec, 0x10, 0xb8, 0x3e, 0x01, 0, 0, 0x48, 0x89, 0xe7, 0xbe, 0x10, 0, 0, 0,
        0x31, 0xd2, 0x0f, 0x05, 0x48, 0x83, 0xf8, 0x10, 0x75, 0x1d, 0xb8, 1, 0, 0, 0, 0xbf, 1, 0,
        0, 0, 0x48, 0x89, 0xe6, 0xba, 0x10, 0, 0, 0, 0x0f, 0x05, 0x31, 0xff, 0xb8, 0x3c, 0, 0, 0,
        0x0f, 0x05, 0xbf, 1, 0, 0, 0, 0xb8, 0x3c, 0, 0, 0, 0x0f, 0x05,
    ];
    let mut elf = vec![0; 120];
    elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    for (offset, value) in [(16, 2u16), (18, 62), (52, 64), (54, 56), (56, 1)] {
        elf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }
    elf[20..24].copy_from_slice(&1u32.to_le_bytes());
    for (offset, value) in [
        (24, 0x400078u64),
        (32, 64),
        (80, 0x400000),
        (96, 120 + code.len() as u64),
        (104, 120 + code.len() as u64),
        (112, 4096),
    ] {
        elf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    elf[64..68].copy_from_slice(&1u32.to_le_bytes());
    elf[68..72].copy_from_slice(&5u32.to_le_bytes());
    elf.extend_from_slice(code);
    elf.iter().map(|byte| format!("\\{byte:03o}")).collect()
}

fn start_tree(session: &mut ControlSession, timeout: Duration) -> String {
    shell(
        session,
        &TREE.replace("@GETRANDOM@", &random_probe()),
        timeout,
    )
}

fn ext4_features(path: &Path) -> (u32, u32) {
    let mut file = File::open(path).unwrap();
    file.seek(SeekFrom::Start(1024 + 0x5c)).unwrap();
    let mut flags = [0; 8];
    file.read_exact(&mut flags).unwrap();
    (
        u32::from_le_bytes(flags[..4].try_into().unwrap()),
        u32::from_le_bytes(flags[4..].try_into().unwrap()),
    )
}

fn capture_case(
    inputs: &Inputs,
    runtime: &Runtime,
    name: &str,
    scratch: bool,
    hook: &str,
) -> Value {
    let timeout = Duration::from_secs_f64(inputs.timeout_seconds);
    let root = inputs.vm_dir.parent().unwrap();
    let source = if name == "ram-empty" {
        inputs.vm_dir.clone()
    } else {
        root.join(name)
    };
    let scratch_path = scratch.then(|| {
        let path = root.join(format!("{name}.ext4"));
        fs::copy(&inputs.scratch_template, &path).unwrap();
        path
    });
    let config = configuration(inputs, scratch_path.as_deref(), Some(hook));
    let (running, context) = launch(inputs, runtime, &config, &source, None);
    let mut session = running.connect();
    session.ping(Instant::now() + timeout).unwrap();
    let placement = start_tree(&mut session, timeout);
    assert_eq!(placement, "self=0::/nvx-workload\ninit=0::/\n");
    fs::write(source.join("placement.txt"), &placement).unwrap();
    let source_id = shell(&mut session, "cat /etc/machine-id", timeout);
    let (_, at_capture) = progressing(&mut session, timeout);
    let scratch_incompat_before = scratch_path.as_deref().map(|path| {
        let (compatible, incompatible) = ext4_features(path);
        assert_ne!(compatible & 0x4, 0, "V9 must exercise an ext4 journal");
        assert_ne!(
            incompatible & 0x4,
            0,
            "the live writable scratch must need journal recovery before freeze",
        );
        incompatible
    });
    let request = session
        .capture(CaptureMode::Workload, Instant::now() + timeout)
        .unwrap();
    let exited = running
        .launched
        .process
        .wait(Instant::now() + timeout)
        .unwrap()
        .expect("capture must end its VM");
    assert!(
        session
            .capture_report(request, Instant::now() + timeout)
            .is_err()
    );
    finish_workload_capture(&VmDir::open(&source).unwrap(), &context.unwrap(), &exited).unwrap();
    drop(session);
    drop(running);
    let artifact = source.join("capture");
    assert_eq!(artifact.join("openvmm/scratch.img").exists(), scratch);
    let scratch_incompat_captured = scratch.then(|| {
        let (compatible, incompatible) = ext4_features(&artifact.join("openvmm/scratch.img"));
        assert_ne!(
            compatible & 0x4,
            0,
            "the capture must retain the ext4 journal"
        );
        assert_eq!(
            incompatible & 0x4,
            0,
            "FIFREEZE must flush the journal before scratch.img is captured",
        );
        incompatible
    });
    let snapshot = Snapshot::open(&artifact).unwrap();
    let mut restored_config = config.clone();
    restored_config.boot = None;
    if scratch {
        let RootConfig::Layered(root) = &mut restored_config.root else {
            unreachable!()
        };
        root.upper = UpperConfig::PairedSnapshot {
            journal: Journal::Allowed,
        };
    }
    let mut clones = Vec::new();
    for clone in 0..2 {
        let path = root.join(format!("{name}-clone-{clone}"));
        let started = Instant::now();
        let (running, context) = launch(inputs, runtime, &restored_config, &path, Some(&snapshot));
        assert!(context.is_none());
        let mut session = running.connect();
        assert_eq!(
            session.ready(Instant::now() + timeout).unwrap(),
            GuestRestoreReady::Resumed
        );
        let restore_ms = started.elapsed().as_secs_f64() * 1000.0;
        let id = shell(&mut session, "cat /etc/machine-id", timeout);
        assert_ne!(id, source_id);
        assert_eq!(
            shell(&mut session, "cat /proc/sys/kernel/hostname", timeout),
            "rooted-workload\n"
        );
        let random = exec(&mut session, vec!["/tmp/nvx-v9-random".into()], timeout);
        assert_eq!(
            random.len(),
            16,
            "the getrandom syscall must return 16 bytes"
        );
        let frozen = if hook.is_empty() {
            assert_eq!(
                shell(
                    &mut session,
                    "test ! -e /dev/shm/nvx-v9/hook; printf empty",
                    timeout
                ),
                "empty"
            );
            None
        } else {
            let marker = shell(&mut session, "cat /dev/shm/nvx-v9/hook", timeout);
            let values: Vec<u64> = marker
                .split_whitespace()
                .map(|value| value.parse().unwrap())
                .collect();
            assert_eq!(values.len(), 2);
            assert!(
                values
                    .iter()
                    .zip(at_capture)
                    .all(|(frozen, before)| *frozen >= before)
            );
            Some(values)
        };
        let (before, after) = progressing(&mut session, timeout);
        if let Some(frozen) = &frozen {
            assert!(
                after
                    .iter()
                    .zip(frozen)
                    .all(|(after, frozen)| after > frozen)
            );
        }
        clones.push(json!({
            "machineId": id.trim(), "getrandom": crate::hex::hex(&random),
            "frozenInHook": frozen, "before": before, "after": after,
            "hostname": "rooted-workload", "resumedReady": "02", "restoreMs": restore_ms,
        }));
        running.stop(&mut session);
        drop(session);
        drop(running);
    }
    assert_ne!(clones[0]["machineId"], clones[1]["machineId"]);
    assert_ne!(clones[0]["getrandom"], clones[1]["getrandom"]);
    json!({ "name": name, "scratch": scratch, "hook": if hook.is_empty() { "empty" } else { "checked" },
        "sourceMachineId": source_id.trim(), "atCapture": at_capture, "clones": clones,
        "scratchIncompatBefore": scratch_incompat_before,
        "scratchIncompatCaptured": scratch_incompat_captured })
}

fn disabled_case(inputs: &Inputs, runtime: &Runtime) -> Value {
    let timeout = Duration::from_secs_f64(inputs.timeout_seconds);
    let path = inputs.vm_dir.parent().unwrap().join("disabled");
    let (running, _) = launch(
        inputs,
        runtime,
        &configuration(inputs, None, None),
        &path,
        None,
    );
    let mut session = running.connect();
    session.ping(Instant::now() + timeout).unwrap();
    let before = shell(
        &mut session,
        "printf unchanged >/tmp/off; cat /proc/self/cgroup /proc/1/cgroup",
        timeout,
    );
    assert!(
        before.is_empty(),
        "disabled boot must create no cgroup hierarchy"
    );
    let failure = session
        .capture(CaptureMode::Workload, Instant::now() + timeout)
        .unwrap_err();
    assert!(failure.to_string().contains("unsupported-operation"));
    assert_eq!(
        shell(
            &mut session,
            "cat /tmp/off; cat /proc/self/cgroup /proc/1/cgroup",
            timeout
        ),
        "unchanged"
    );
    running.stop(&mut session);
    json!({ "noWorkloadCgroup": true, "refusal": failure.to_string(), "execUsable": true })
}

#[cfg(unix)]
fn rollback_case(inputs: &Inputs, runtime: &Runtime, scratch: bool) -> Value {
    use std::os::unix::fs::PermissionsExt;
    struct Permissions(PathBuf);
    impl Drop for Permissions {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }
    let timeout = Duration::from_secs_f64(inputs.timeout_seconds);
    let root = inputs.vm_dir.parent().unwrap();
    let path = root.join(if scratch {
        "rollback-scratch"
    } else {
        "rollback"
    });
    let scratch_path = scratch.then(|| {
        let path = root.join("rollback.ext4");
        fs::copy(&inputs.scratch_template, &path).unwrap();
        path
    });
    let (running, _) = launch(
        inputs,
        runtime,
        &configuration(inputs, scratch_path.as_deref(), Some("")),
        &path,
        None,
    );
    let mut session = running.connect();
    session.ping(Instant::now() + timeout).unwrap();
    start_tree(&mut session, timeout);
    let (_, before) = progressing(&mut session, timeout);
    let permissions = Permissions(path.clone());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).unwrap();
    let request = session
        .capture(CaptureMode::Workload, Instant::now() + timeout)
        .unwrap();
    let failure = session
        .capture_report(request, Instant::now() + timeout)
        .unwrap_err();
    assert!(
        failure.to_string().contains("capture-continued")
            || failure.to_string().contains("capture-failed")
    );
    drop(permissions);
    assert!(!path.join("openvmm-capture").exists());
    assert_eq!(
        shell(
            &mut session,
            "printf writable >/tmp/rollback-write; cat /tmp/rollback-write",
            timeout
        ),
        "writable",
    );
    let (_, after) = progressing(&mut session, timeout);
    assert!(
        after
            .iter()
            .zip(before)
            .all(|(after, before)| *after > before)
    );
    running.stop(&mut session);
    json!({ "before": before, "after": after, "report": failure.to_string(),
        "artifactPublished": false, "execUsable": true, "upperWritable": true, "scratch": scratch })
}

#[cfg(not(unix))]
fn rollback_case(_: &Inputs, _: &Runtime, _: bool) -> Value {
    panic!("V9 currently proves only KVM")
}

fn monotonic_program() -> String {
    let code = bytes_from_hex(
        "4883ec10b8e4000000bf010000004889e60f0585c07533488b0424b900ca9a3b480fafc1480344240848890424b801000000bf010000004889e6ba080000000f0531ffb83c0000000f05bf01000000b83c0000000f05",
    );
    let mut elf = vec![0_u8; 120];
    elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    for (offset, value) in [(16, 2_u16), (18, 62), (52, 64), (54, 56), (56, 1)] {
        elf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }
    elf[20..24].copy_from_slice(&1_u32.to_le_bytes());
    for (offset, value) in [
        (24, 0x400078_u64),
        (32, 64),
        (80, 0x400000),
        (96, (120 + code.len()) as u64),
        (104, (120 + code.len()) as u64),
        (112, 4096),
    ] {
        elf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    elf[64..68].copy_from_slice(&1_u32.to_le_bytes());
    elf[68..72].copy_from_slice(&5_u32.to_le_bytes());
    elf.extend(code);
    elf.iter().map(|byte| format!("\\{byte:03o}")).collect()
}

fn bytes_from_hex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks_exact(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn review_initramfs(inputs: &Inputs, directory: &Path) -> PathBuf {
    use std::process::{Command, Stdio};
    let source =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../guest/common/init"))
            .unwrap();
    let entry = "    exec /sbin/nvx-init \"$@\"";
    assert_eq!(source.matches(entry).count(), 1);
    let source = source.replace(
        entry,
        concat!(
            "    /sbin/nvx-time test suppression-barrier arm queued 10000\n",
            "    /sbin/nvx-time test suppression-barrier arm release-lock-held 200\n",
            "    exec /sbin/nvx-init \"$@\"",
        ),
    );
    let mut cpio = Vec::new();
    for (name, data, mode) in [
        ("init", source.as_bytes(), 0o100755_u32),
        ("TRAILER!!!", &b""[..], 0),
    ] {
        cpio.extend_from_slice(format!(
            "070701{ino:08x}{mode:08x}{uid:08x}{gid:08x}{links:08x}{mtime:08x}{size:08x}{major:08x}{minor:08x}{rmajor:08x}{rminor:08x}{namesize:08x}{check:08x}",
            ino=1, uid=0, gid=0, links=1, mtime=0, size=data.len(), major=0, minor=0,
            rmajor=0, rminor=0, namesize=name.len()+1, check=0,
        ).as_bytes());
        cpio.extend_from_slice(name.as_bytes());
        cpio.push(0);
        while cpio.len() % 4 != 0 {
            cpio.push(0);
        }
        cpio.extend_from_slice(data);
        while cpio.len() % 4 != 0 {
            cpio.push(0);
        }
    }
    let mut gzip = Command::new("gzip")
        .args(["-n", "-c"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    gzip.stdin.take().unwrap().write_all(&cpio).unwrap();
    let output = gzip.wait_with_output().unwrap();
    assert!(output.status.success());
    let path = directory.join("n1-review-initramfs.cpio.gz");
    let mut bytes = fs::read(&inputs.initramfs).unwrap();
    bytes.extend(output.stdout);
    fs::write(&path, bytes).unwrap();
    path
}

fn traces(log: &str, kind: &str) -> Vec<Value> {
    let prefix = format!("NVX-TIME-SUPPRESSION {kind} ");
    log.lines()
        .filter_map(|line| line.trim().strip_prefix(&prefix))
        .map(|line| {
            Value::Object(
                line.split_whitespace()
                    .filter_map(|field| {
                        let (key, value) = field.split_once('=')?;
                        Some((key.to_owned(), Value::String(value.to_owned())))
                    })
                    .collect(),
            )
        })
        .collect()
}

fn adopted_rollback_case(inputs: &Inputs, runtime: &Runtime, instance: bool) -> Value {
    let root = inputs.vm_dir.parent().unwrap();
    let timeout = Duration::from_secs_f64(inputs.timeout_seconds);
    let mut runtime = runtime.clone();
    runtime.initramfs = review_initramfs(inputs, root);
    let source = root.join("adopted-rollback-source");
    let mut config = configuration(inputs, None, Some(""));
    if instance {
        let DiskCapture::Live { tier, .. } = &mut config
            .boot
            .as_mut()
            .unwrap()
            .capture
            .as_mut()
            .unwrap()
            .disks
        else {
            unreachable!()
        };
        *tier = crate::host::snapshot::SnapshotTier::InstanceCheckpoint;
    }
    let (running, context) = launch(inputs, &runtime, &config, &source, None);
    let mut session = running.connect();
    session.ping(Instant::now() + timeout).unwrap();
    start_tree(&mut session, timeout);
    let monitor = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../scripts/nvx_tools/microvm_test_scripts/workload-rooted-rollback-monitor.sh.in",
    ))
    .replace("@MONOTONIC@", &monotonic_program());
    shell(&mut session, &monitor, timeout);
    let request = session
        .capture(CaptureMode::Workload, Instant::now() + timeout)
        .unwrap();
    let exited = running
        .launched
        .process
        .wait(Instant::now() + timeout)
        .unwrap()
        .unwrap();
    assert!(
        session
            .capture_report(request, Instant::now() + timeout)
            .is_err()
    );
    finish_workload_capture(&VmDir::open(&source).unwrap(), &context.unwrap(), &exited).unwrap();
    drop(session);
    drop(running);
    let artifact = source.join("capture");
    let mut restored = config.clone();
    restored.boot = None;
    let target = root.join("adopted-rollback-clone");
    let marker = root.join("n1-review-existing-publication-marker");
    fs::write(&marker, "force publication create_new failure\n").unwrap();
    let arguments = vec![
        "--snapshot-destination".into(),
        target.join("openvmm-capture").into_os_string(),
        "--x-snapshot-publish-pause".into(),
        marker.into_os_string(),
    ];
    let (running, context) = if instance {
        instance::retire_cold_aliases(&source, &artifact);
        (
            instance::raw_restore(inputs, &runtime, &artifact, &target, &arguments),
            None,
        )
    } else {
        let snapshot = Snapshot::open(&artifact).unwrap();
        launch_with_arguments(
            inputs,
            &runtime,
            &restored,
            &target,
            Some(&snapshot),
            &arguments,
        )
    };
    assert!(
        context.is_none(),
        "test arguments must not add production host capture planning"
    );
    let mut session = running.connect();
    assert_eq!(
        session.ready(Instant::now() + timeout).unwrap(),
        GuestRestoreReady::Resumed
    );
    let request = session
        .capture(CaptureMode::Workload, Instant::now() + timeout)
        .unwrap();
    let failure = session
        .capture_report(request, Instant::now() + timeout)
        .unwrap_err();
    assert!(failure.to_string().contains("capture-continued"));
    assert!(!target.join("openvmm-capture").exists());
    let observed = shell(
        &mut session,
        concat!(
            "set -eu; d=/dev/shm/nvx-v9; n=0;",
            "while [ ! -s $d/rollback-observed-ns ]; do n=$((n+1));test $n -lt 500;sleep .01;done;",
            "cat $d/rollback-observed-state;",
            "test \"$(cat $d/rollback-observed-rcu)\" = \"$(cat $d/original-rcu)\";",
            "printf writable >/tmp/n1-review-writable;cat /tmp/n1-review-writable",
        ),
        timeout,
    );
    assert!(
        observed.contains("capture_generation=1\n") && observed.contains("restore_status=ok\n")
    );
    let bytes = exec(
        &mut session,
        vec![
            "/bin/cat".into(),
            "/dev/shm/nvx-v9/rollback-observed-ns".into(),
        ],
        timeout,
    );
    let observed_ns = u64::from_le_bytes(bytes.try_into().expect("monotonic syscall result"));
    let (before, after) = progressing(&mut session, timeout);
    running.stop(&mut session);
    drop(session);
    drop(running);
    let log = fs::read_to_string(target.join("guest.log")).unwrap();
    fs::write(inputs.vm_dir.join("adopted-rollback-guest.log"), &log).unwrap();
    let preparation = traces(&log, "preparation")
        .into_iter()
        .find(|row| row["adopted"] == "1")
        .expect("rooted capture must take over the restore");
    let release = traces(&log, "release")
        .into_iter()
        .find(|row| row["owner"].as_str().unwrap().ends_with(":rollback"))
        .expect("synchronous rollback release");
    assert_eq!(release["frozen"], "1", "release must precede workload thaw");
    assert_eq!(release["record_present"], "0");
    assert!(
        observed_ns
            >= release["monotonic_ns"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
    );
    let grace = traces(&log, "grace")
        .into_iter()
        .find(|row| row["owner"].as_str().unwrap().ends_with(":rollback"))
        .expect("real bounded grace helper");
    assert!(
        grace["waiter_pid"]
            .as_str()
            .unwrap()
            .parse::<u32>()
            .unwrap()
            > 1
    );
    json!({ "preparation": preparation, "release": release, "grace": grace,
        "firstWorkloadObservationNs": observed_ns, "before": before, "after": after,
        "report": failure.to_string(), "restoreCheck": "ok", "workloadUsable": true })
}

#[test]
#[ignore = "boots VMs; run scripts/nvx.py test-microvm --scenario workload-rooted-snapshot"]
fn workload_rooted_snapshot() {
    let inputs: Inputs = serde_json::from_str(
        &std::env::var("NVX_WORKLOAD_ROOTED_SNAPSHOT").expect("the scenario supplies its inputs"),
    )
    .unwrap();
    let runtime = runtime(&inputs);
    assert!(HOOK.len() <= crate::protocol::workload_snapshot::MAX_WORKLOAD_HOOK_LEN);
    let mut cases = Vec::new();
    for (name, scratch, hook) in [
        ("ram-empty", false, ""),
        ("ram-hook", false, HOOK),
        ("scratch-hook", true, HOOK),
    ] {
        println!("V9 {name}");
        cases.push(capture_case(&inputs, &runtime, name, scratch, hook));
        fs::write(
            inputs.vm_dir.join("evidence.json"),
            serde_json::to_vec_pretty(&cases).unwrap(),
        )
        .unwrap();
    }
    let disabled = disabled_case(&inputs, &runtime);
    let rollback = json!({
        "ram": rollback_case(&inputs, &runtime, false),
        "scratch": rollback_case(&inputs, &runtime, true),
    });
    let adopted = adopted_rollback_case(&inputs, &runtime, false);
    let evidence = json!({ "captures": cases, "disabled": disabled, "rollback": rollback, "adoptedRollback": adopted });
    fs::write(
        inputs.vm_dir.join("evidence.json"),
        serde_json::to_vec_pretty(&evidence).unwrap(),
    )
    .unwrap();
    println!("V9 evidence: {evidence}");
}
