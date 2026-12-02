//! The first V9 proof: a live-capture launch switches roots, places EXEC in the private freezer,
//! keeps its controls unreachable, and stops without requesting a snapshot.

use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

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
use crate::host::snapshot::StorageGenerationId;
use crate::host::vm::{self, Launched, VmDir};
use crate::protocol::root::OverlayMode;
use crate::protocol::view::{MachineIdMode, View};
use crate::protocol::workload_snapshot::WorkloadSnapshotConfig;
use crate::protocol::{Workload, WorkloadEnvironment};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Inputs {
    backend: String,
    openvmm: PathBuf,
    kernel: PathBuf,
    initramfs: PathBuf,
    image: PathBuf,
    image_uuid: String,
    vm_dir: PathBuf,
    cpu_profile: Option<String>,
    memory_mib: u64,
    timeout_seconds: f64,
}

struct Running(Launched);

impl Drop for Running {
    fn drop(&mut self) {
        let now = Instant::now();
        let _ = vm::stop(
            &self.0.process,
            &self.0.outputs,
            |_| false,
            now,
            now + Duration::from_secs(10),
        );
    }
}

fn configuration(inputs: &Inputs) -> VmConfig {
    let image = File::open(&inputs.image).unwrap();
    let geometry =
        crate::host::sandbox::block_geometry(&image, &inputs.image, "bound lower").unwrap();
    let mut manifest = inputs.image.as_os_str().to_os_string();
    manifest.push(crate::host::artifacts::DISTRO_MANIFEST_SUFFIX);
    let manifest = match File::open(PathBuf::from(manifest)) {
        Ok(file) => Some(FileSeal::of(&file).unwrap()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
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
    let snapshot = WorkloadSnapshotConfig {
        enabled: true,
        hook: Some(String::new()),
    };
    let root = WorkloadRoot {
        upper: WorkloadUpper::Ram {
            max_memory_percent: 50,
        },
        trust_lowers: true,
        gpt_first_partition_bound: None,
    };
    let view = View {
        hostname: b"rooted-workload".to_vec(),
        machine_id: MachineIdMode::Generated,
    };
    let capture = CaptureConfig {
        disks: DiskCapture::Live {
            image: geometry,
            scratch: None,
            generation_id: StorageGenerationId::random().unwrap(),
            artifact_id: WorkloadArtifactId::random().unwrap(),
            workload: Box::new(WorkloadProjection {
                lower: lower.clone(),
                root,
                hostname: view.hostname.clone(),
                uid: 1000,
                gid: 1001,
                workload_snapshots: true,
                hook: String::new(),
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
    };
    VmConfig {
        processors: 1,
        memory_mib: inputs.memory_mib,
        root: RootConfig::Layered(LayeredRoot {
            image: inputs.image.clone(),
            format: lower.root_image().unwrap(),
            gpt_first_partition_bound: None,
            upper: UpperConfig::Ram {
                max_memory_percent: 50,
            },
            overlay: OverlayMode::TrustedLowers,
        }),
        view,
        network: None,
        filesystem: None,
        console: ConsoleAttachment::Listener,
        boot: Some(Boot {
            command_line: format!(
                "nvx_sandbox=1 nvx_mode=managed nvx_identity=1000:1001 \
                 nvx_workload_account=create {}",
                snapshot.tokens().unwrap().join(" "),
            ),
            memory_capacity_mib: None,
            capture: Some(capture),
        }),
    }
}

#[test]
#[ignore = "boots a VM; run scripts/nvx.py test-microvm --scenario workload-rooted-snapshot"]
fn workload_rooted_snapshot() {
    let inputs: Inputs = serde_json::from_str(
        &std::env::var("NVX_WORKLOAD_ROOTED_SNAPSHOT").expect("the scenario supplies its inputs"),
    )
    .unwrap();
    let timeout = Duration::from_secs_f64(inputs.timeout_seconds);
    let artifact = ArtifactIdentity::new("nvx-workload-rooted-snapshot-fixture").unwrap();
    let runtime = Runtime {
        openvmm: inputs.openvmm.clone(),
        kernel: inputs.kernel.clone(),
        initramfs: inputs.initramfs.clone(),
        identity: RuntimeIdentity::new(
            artifact.clone(),
            artifact.clone(),
            artifact,
            CompatibilityIdentity::new("nvx-workload-rooted-snapshot").unwrap(),
        ),
        hypervisor: match inputs.backend.as_str() {
            "kvm" => Hypervisor::Kvm,
            "mshv" => Hypervisor::Mshv,
            "whp" => Hypervisor::Whp,
            backend => panic!("unknown backend {backend}"),
        },
        cpu_profile: inputs.cpu_profile.clone(),
        windows_breakaway: false,
        options: LaunchOptions::default(),
    };
    vm::create_private_dir(&inputs.vm_dir).unwrap();
    let dir = VmDir::open(&inputs.vm_dir).unwrap();
    let prepared = vm::create(&runtime, &configuration(&inputs), None, &dir).unwrap();
    let running = Running(vm::spawn(prepared).unwrap());
    let launched = &running.0;
    let mut console = launched.console(Instant::now() + timeout).unwrap();
    let mut log = File::create(inputs.vm_dir.join("guest.log")).unwrap();
    let copy = std::thread::spawn(move || -> io::Result<()> {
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
    let process = launched.process.reference();
    let deadline = Instant::now() + timeout;
    let transport = session::connect(
        &launched.outputs.endpoint,
        process.pid,
        process.start_time,
        deadline,
    )
    .unwrap();
    let mut session =
        ControlSession::attach(transport, launched.capability.as_bytes(), deadline).unwrap();
    session.ping(deadline).unwrap();
    let script = r#"set -eu
printf 'self='; cat /proc/self/cgroup
printf 'init='; cat /proc/1/cgroup
test ! -e /sys/fs/cgroup/nvx-workload/cgroup.procs
for fd in /proc/self/fd/*; do
    target=$(readlink "$fd" 2>/dev/null) || continue
    case "$target" in *cgroup*) exit 90;; esac
done
"#;
    let workload = Workload {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        timeout_ms: 5_000,
        cwd: None,
        environment: WorkloadEnvironment::Default,
    };
    let payload = crate::protocol::encode_exec_payload(&workload).unwrap();
    let deadline = Instant::now() + timeout;
    session.start_exec(17, &payload, deadline).unwrap();
    session.close_stdin(17, deadline).unwrap();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    loop {
        match session.next_exec_event(17, Some(deadline)).unwrap() {
            ExecEvent::Stdout(bytes) => stdout.extend(bytes),
            ExecEvent::Stderr(bytes) => stderr.extend(bytes),
            ExecEvent::Exit { category, status } => {
                assert_eq!(category, crate::protocol::v2::Outcome::Exit);
                assert_eq!(status, 0, "{}", String::from_utf8_lossy(&stderr));
                break;
            }
            event => panic!("unexpected EXEC event: {event:?}"),
        }
    }
    assert!(stderr.is_empty(), "{}", String::from_utf8_lossy(&stderr));
    assert_eq!(stdout, b"self=0::/nvx-workload\ninit=0::/\n");
    std::fs::write(inputs.vm_dir.join("placement.txt"), &stdout).unwrap();
    session.stop(Instant::now() + timeout).unwrap();
    assert!(
        launched
            .process
            .wait(Instant::now() + timeout)
            .unwrap()
            .is_some()
    );
    copy.join().unwrap().unwrap();
    let report = crate::host::report::read(&launched.outputs.outcome)
        .unwrap()
        .unwrap();
    assert_eq!(report.category.as_deref(), Some("success"));
    assert_eq!(report.status_code, Some(0));
    assert_eq!(report.teardown_complete, Some(true));
}
