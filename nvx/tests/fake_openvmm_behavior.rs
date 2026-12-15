//! Runs the `nvx-fake-openvmm` test double directly, as `nvx run` runs OpenVMM on the
//! terminal, and checks the behaviors of OpenVMM that it reproduces without running a VM.
#![cfg(all(
    feature = "host",
    feature = "testing",
    any(target_os = "linux", windows)
))]

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use nvx::host::runtime::Hypervisor;
use serde_json::{Value, json};

/// Runs the fake in `directory` as `nvx run` runs OpenVMM on the terminal: with two
/// processors and the backend of this host, and then `arguments`.
fn run_microvm(directory: &Path, arguments: &[&str]) -> std::process::Output {
    let hypervisor = Hypervisor::platform_default().expect("tests run on Linux or Windows");
    let mut command = Command::new(env!("CARGO_BIN_EXE_nvx-fake-openvmm"));
    command
        .args([
            "--single-process",
            "--machine",
            "microvm",
            "--processors",
            "2",
        ])
        .args(["--hypervisor", hypervisor.as_str()])
        .args(arguments)
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.spawn().unwrap().wait_with_output().unwrap()
}

fn text(data: &[u8]) -> String {
    String::from_utf8_lossy(data).into_owned()
}

#[test]
fn runs_boot_or_restore_a_microvm_on_the_terminal() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let path = |name: &str| root.join(name).to_str().unwrap().to_owned();
    fs::write(root.join("vmlinux"), b"kernel").unwrap();
    fs::write(root.join("initramfs.cpio.gz"), b"initrd").unwrap();
    fs::create_dir(root.join("reports")).unwrap();
    fs::create_dir(root.join("snapshot")).unwrap();
    let (kernel, initrd) = (path("vmlinux"), path("initramfs.cpio.gz"));
    let boot = [
        "--memory",
        "128M",
        "--kernel",
        &kernel,
        "--initrd",
        &initrd,
        "--virtio-console",
        "console",
    ];

    // A cold boot prints that it booted, writes its outcome report, records its command line next
    // to the kernel, and exits with 0.
    let report = root.join("reports").join("boot.json");
    let report_path = report.to_str().unwrap().to_owned();
    let mut arguments = boot.to_vec();
    arguments.extend(["--cpu-profile", "host", "--microvm-report", &report_path]);
    let output = run_microvm(root, &arguments);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        "nvx-fake-openvmm: booted the microVM\n"
    );
    assert_eq!(text(&output.stderr), "");
    let document: Value = serde_json::from_str(&fs::read_to_string(&report).unwrap()).unwrap();
    assert_eq!(
        document["outcome"],
        json!({"operation": "run", "category": "success", "status_code": 0})
    );
    assert_eq!(document["network_policy"]["status"], "not-requested");
    let recorded: Vec<String> =
        serde_json::from_str(&fs::read_to_string(root.join("fake-openvmm-reports.json")).unwrap())
            .unwrap();
    assert_eq!(recorded[recorded.len() - 1], report_path);

    // The kernel command line sets the status, also of a restore, which prints that it restored
    // the snapshot and records its command line next to it.
    let mut arguments = boot.to_vec();
    arguments.extend(["--cmdline", "quiet fake_exit_status=5"]);
    let output = run_microvm(root, &arguments);
    assert_eq!(output.status.code(), Some(5), "{}", text(&output.stderr));
    let snapshot = path("snapshot");
    let restore = [
        "--restore-snapshot",
        &snapshot,
        "--restore-processors",
        "1",
        "--cmdline",
        "fake_exit_status=6",
    ];
    fs::remove_file(root.join("fake-openvmm-.json")).unwrap();
    let output = run_microvm(root, &restore);
    assert_eq!(output.status.code(), Some(6), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        "nvx-fake-openvmm: restored the microVM\n"
    );
    let recorded: Vec<String> =
        serde_json::from_str(&fs::read_to_string(root.join("fake-openvmm-.json")).unwrap())
            .unwrap();
    assert_eq!(recorded[recorded.len() - restore.len()..], restore);

    // A restore without its snapshot fails as OpenVMM fails it, and OpenVMM refuses a command
    // line that it does not take with status 2.
    let missing = path("missing");
    let output = run_microvm(root, &["--restore-snapshot", &missing]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        format!("nvx-fake-openvmm: cannot restore {missing}: no such snapshot directory\n")
    );
    let output = run_microvm(root, &["--restore-snapshot", &snapshot, "--memory", "128M"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        text(&output.stderr),
        "nvx-fake-openvmm: a restore takes no --memory\n"
    );

    // As OpenVMM does, a restore takes the network profile and policy of a snapshot that has a NIC
    // without `--net`, whose addressing the snapshot saved, and refuses `--net`.
    let networked = [
        "--restore-snapshot",
        &snapshot,
        "--network-profile",
        "portable",
        "--network-egress",
        "deny",
    ];
    let output = run_microvm(root, &networked);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        "nvx-fake-openvmm: restored the microVM\n"
    );
    let output = run_microvm(root, &[&networked[..], &["--net", "10.0.0.2/24"]].concat());
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        text(&output.stderr),
        "nvx-fake-openvmm: restore takes microVM network addressing from saved state\n"
    );

    // Only a restore that replaces the policy of a NIC template may publish the guest's
    // listeners.
    let ingress = ["--network-ingress", "allow"];
    let output = run_microvm(root, &[&networked[..], &ingress].concat());
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        text(&output.stderr),
        "nvx-fake-openvmm: microVM snapshots do not support --network-ingress allow, whose \
         published guest listeners are live host attachments, except at a restore with \
         --restore-network-policy\n"
    );
    let output = run_microvm(
        root,
        &[&networked[..], &ingress, &["--restore-network-policy"]].concat(),
    );
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        "nvx-fake-openvmm: restored the microVM\n"
    );
}

#[test]
fn runs_with_the_cli_tokens_run_their_one_shot_workload() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let path = |name: &str| root.join(name).to_str().unwrap().to_owned();
    fs::write(root.join("vmlinux"), b"kernel").unwrap();
    fs::write(root.join("initramfs.cpio.gz"), b"initrd").unwrap();
    fs::create_dir(root.join("reports")).unwrap();
    let (kernel, initrd) = (path("vmlinux"), path("initramfs.cpio.gz"));
    let boot = [
        "--memory",
        "128M",
        "--kernel",
        &kernel,
        "--initrd",
        &initrd,
        "--virtio-console",
        "console",
    ];

    // The workload runs once, with its output on the fake's, and the run ends with its status
    // and writes the outcome report of a run.
    let report = root.join("reports").join("one-shot.json");
    let report_path = report.to_str().unwrap().to_owned();
    let mut arguments = boot.to_vec();
    arguments.extend([
        "--cmdline",
        "nvx_mode=one-shot nvx_identity=1000:1000 nvx_entrypoint=/bin/echo nvx_arg=a nvx_arg=b",
        "--microvm-report",
        &report_path,
    ]);
    let output = run_microvm(root, &arguments);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "a b\n");
    let document: Value = serde_json::from_str(&fs::read_to_string(&report).unwrap()).unwrap();
    assert_eq!(
        document["outcome"],
        json!({"operation": "run", "category": "success", "status_code": 0})
    );
    assert_eq!(document["network_policy"]["status"], "not-requested");
    assert!(document["instance_id"].is_string(), "{document}");

    let mut arguments = boot.to_vec();
    arguments.extend([
        "--cmdline",
        "nvx_identity=1000:1000 nvx_entrypoint=/bin/false",
    ]);
    let output = run_microvm(root, &arguments);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output.stderr));
}

#[test]
fn restores_with_the_cli_tokens_resume_their_saved_guest() {
    // The guest that a snapshot saved read its tokens when it booted, so a restore with the CLI's
    // tokens runs no workload: it restores its snapshot, or fails as a restore whose snapshot does
    // not exist does.
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("snapshot")).unwrap();
    let tokens = "nvx_identity=1000:1000 nvx_entrypoint=/bin/echo nvx_arg=workload";
    let snapshot = root.join("snapshot").to_str().unwrap().to_owned();
    let output = run_microvm(
        root,
        &["--restore-snapshot", &snapshot, "--cmdline", tokens],
    );
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        "nvx-fake-openvmm: restored the microVM\n"
    );
    let missing = root.join("missing").to_str().unwrap().to_owned();
    let output = run_microvm(root, &["--restore-snapshot", &missing, "--cmdline", tokens]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        format!("nvx-fake-openvmm: cannot restore {missing}: no such snapshot directory\n")
    );
}

#[test]
fn runs_find_absolute_policy_paths_in_relative_share_roots() {
    // nvx run passes the host path of each share as given, which may be relative to the
    // working directory, and with several shares, absolute policy paths, which OpenVMM
    // attributes to the share whose root contains them once it has resolved both.
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("vmlinux"), b"kernel").unwrap();
    fs::write(root.join("initramfs.cpio.gz"), b"initrd").unwrap();
    for path in ["share/hidden/shown", "share/writable", "other", "outside"] {
        fs::create_dir_all(root.join(path)).unwrap();
    }
    let absolute = |relative: &str| root.join(relative).to_str().unwrap().to_owned();
    let (kernel, initrd) = (absolute("vmlinux"), absolute("initramfs.cpio.gz"));
    let boot = [
        "--memory",
        "128M",
        "--kernel",
        &kernel,
        "--initrd",
        &initrd,
        "--virtio-console",
        "console",
    ];
    // The aggregate's children that the guest binds at /data and /other, named by their index
    // and the first 32 hexadecimal digits of the SHA-256 digest of their target.
    let share = "0-bd47413b5c03dfc6e4b5b8143fe205ea,share,rw";
    let other = "1-bf2faee2596026620b5cbc997c2d7d45,other,ro";
    let aggregate = [
        "--mount-aggregate",
        "/run/nvx/shares",
        "--mount-child",
        share,
        "--mount-child",
        other,
    ];
    let (hidden, shown, writable) = (
        absolute("share/hidden"),
        absolute("share/hidden/shown"),
        absolute("share/writable"),
    );
    let policy = [
        "--mount-deny",
        &hidden,
        "--mount-allow",
        &shown,
        "--mount-write",
        &writable,
    ];
    let mut arguments = boot.to_vec();
    arguments.extend(aggregate);
    arguments.extend(policy);
    let output = run_microvm(root, &arguments);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        "nvx-fake-openvmm: booted the microVM\n"
    );

    // One share with a relative root takes absolute policy paths too, beside the relative ones
    // that OpenVMM resolves in it.
    let mut arguments = boot.to_vec();
    arguments.extend([
        "--mount",
        "/data,share,rw",
        "--mount-deny",
        &hidden,
        "--mount-allow",
        "hidden/shown",
    ]);
    let output = run_microvm(root, &arguments);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));

    // A path outside every share stays refused, as one that does not exist does.
    for path in [absolute("outside"), absolute("share/missing")] {
        let mut arguments = boot.to_vec();
        arguments.extend(aggregate);
        arguments.extend(["--mount-deny", &path]);
        let output = run_microvm(root, &arguments);
        assert_eq!(output.status.code(), Some(2), "{path}");
        assert_eq!(
            text(&output.stderr),
            format!("nvx-fake-openvmm: invalid --mount-deny {path}\n")
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_public_cold_launch_combines_named_children_inherited_fd_and_control_io() {
    use std::io::Read;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    use nvx::host::config::{Boot, ConsoleAttachment, RootConfig, VmConfig};
    use nvx::host::filesystem::{AggregateExport, FilesystemConfig, Limits, NamedChild, Owner};
    use nvx::host::network::TapConfig;
    use nvx::host::runtime::{
        ArtifactIdentity, CompatibilityIdentity, LaunchOptions, Runtime, RuntimeIdentity,
    };
    use nvx::host::vm;
    use nvx::protocol::view::{MachineIdMode, View};
    use sha2::{Digest, Sha256};

    struct Stop(vm::Launched);
    impl Drop for Stop {
        fn drop(&mut self) {
            let now = Instant::now();
            if let Err(error) = vm::stop(
                &self.0.process,
                &self.0.outputs,
                |_| false,
                now,
                now + Duration::from_secs(2),
            ) {
                eprintln!("the fake launch did not stop: {error}");
            }
        }
    }
    let frame = |kind, request: u64, payload: &[u8]| {
        [
            &b"NVXC"[..],
            &[2, kind, 0, 0],
            &request.to_le_bytes(),
            &0i32.to_le_bytes(),
            &u32::try_from(payload.len()).unwrap().to_le_bytes(),
            payload,
        ]
        .concat()
    };
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let kernel = root.join("kernel");
    let initramfs = root.join("initrd");
    fs::write(&kernel, b"fake kernel").unwrap();
    fs::write(&initramfs, b"fake initrd").unwrap();
    let identity = |path: &Path| {
        ArtifactIdentity::sha256(&format!("{:x}", Sha256::digest(fs::read(path).unwrap()))).unwrap()
    };
    let binary = Path::new(env!("CARGO_BIN_EXE_nvx-fake-openvmm"));
    let runtime = Runtime {
        openvmm: binary.to_path_buf(),
        identity: RuntimeIdentity::new(
            identity(binary),
            identity(&kernel),
            identity(&initramfs),
            CompatibilityIdentity::new("public-cold-fake").unwrap(),
        ),
        kernel,
        initramfs,
        hypervisor: Hypervisor::Kvm,
        cpu_profile: None,
        windows_breakaway: false,
        options: LaunchOptions::default(),
    };
    let children: Vec<_> = ["one", "two"]
        .into_iter()
        .map(|name| {
            let path = root.join(name);
            fs::create_dir(&path).unwrap();
            NamedChild {
                name: name.into(),
                root: path,
                file: false,
                writable: true,
            }
        })
        .collect();
    let expected_children: Vec<_> = children
        .iter()
        .map(|child| format!("{},{},rw", child.name, child.root.display()))
        .collect();
    let config = VmConfig {
        processors: 1,
        memory_mib: 128,
        root: RootConfig::Blockless,
        view: View {
            hostname: b"public-cold".to_vec(),
            machine_id: MachineIdMode::Image,
        },
        network: None,
        filesystem: Some(FilesystemConfig::GuestAggregate(AggregateExport {
            guest_target: "/run/nvx/shares".into(),
            children,
            owner: Owner::Passthrough,
            limits: Limits::Workload,
        })),
        console: ConsoleAttachment::Listener,
        boot: Some(Boot {
            command_line: "nvx_mode=managed nvx_identity=65534:65534".into(),
            memory_capacity_mib: None,
            capture: None,
        }),
    };
    let vm_path = root.join("vm");
    vm::create_private_dir(&vm_path).unwrap();
    let dir = vm::VmDir::open(&vm_path).unwrap();
    let mut prepared = vm::create(&runtime, &config, None, &dir).unwrap();
    // Only an inherited-descriptor stand-in; the fake creates no TAP or traffic.
    let (tap, mut tap_peer) = UnixStream::pair().unwrap();
    tap_peer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let number = tap.as_raw_fd().to_string();
    let tap: OwnedFd = tap.into();
    let tap_config = TapConfig {
        mac: nvx::net::MacAddress::parse("02:00:00:00:00:17").unwrap(),
    };
    prepared.attach_tap(tap_config, tap).unwrap();
    assert_eq!(prepared.tap(), Some(tap_config));
    let launched = Stop(vm::spawn(prepared).unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    let _console = launched.0.console(deadline).unwrap();
    let mut connection = launched.0.connect(deadline).unwrap_or_else(|error| {
        let log = fs::read_to_string(&launched.0.outputs.log);
        panic!("{error}: {log:?}")
    });
    assert!(!connection.has_pending_send());
    let ping = frame(1, 1, &[]);
    assert_eq!(connection.try_send(&ping).unwrap(), ping.len());
    connection.flush_send().unwrap();
    assert!(!connection.has_pending_send());
    assert_eq!(
        connection.receive(Some(deadline)).unwrap(),
        frame(0x81, 1, &[2])
    );
    connection.send(&frame(3, 2, &[]), Some(deadline)).unwrap();
    assert_eq!(
        connection.receive(Some(deadline)).unwrap(),
        frame(0x85, 2, &[])
    );
    assert!(launched.0.process.wait(deadline).unwrap().is_some());
    assert_eq!(tap_peer.read(&mut [0]).unwrap(), 0);
    let arguments: Vec<String> =
        serde_json::from_slice(&fs::read(root.join("fake-openvmm-vm.json")).unwrap()).unwrap();
    let values = |flag| {
        arguments
            .windows(2)
            .filter(|pair| pair[0] == flag)
            .map(|pair| pair[1].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(values("--net-tap-fd"), [number]);
    assert_eq!(values("--mount-child"), expected_children);
    let report: Value =
        serde_json::from_slice(&fs::read(&launched.0.outputs.outcome).unwrap()).unwrap();
    assert_eq!(
        report["outcome"],
        json!({"operation": "run", "category": "success", "status_code": 0})
    );
}
