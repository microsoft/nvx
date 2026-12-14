//! Tests of a capture's identity: what changes it and what leaves it alone, and its text.

use std::collections::HashSet;
use std::time::Duration;

use super::*;
use crate::host::config::tests::{capture, captured, erofs, export, missing, runtime};
use crate::host::config::{Invariants, LayeredRoot, NetworkConfig, RootConfig, UpperConfig};
use crate::host::network::{Access, NetworkPolicy};
use crate::host::runtime::{
    ArtifactIdentity, CompatibilityIdentity, GuestPowerAction, Hypervisor, LaunchOptions,
};
use crate::net::Ipv4Cidr;
use crate::protocol::root::{Journal, OverlayMode, RootImage};
use crate::protocol::view::{MachineIdMode, View};
use crate::uuid::Uuid;

#[test]
fn equal_captures_have_one_identity_in_one_text() {
    let identity = capture().identity(&captured(), &runtime());
    assert_eq!(identity, capture().identity(&captured(), &runtime()));
    // A NIC that names no address takes the default one at a capture's cold boot.
    let explicit = VmConfig {
        network: Some(NetworkConfig {
            guest_network: Some(Ipv4Cidr::parse(DEFAULT_GUEST_NETWORK).unwrap()),
            policy: NetworkPolicy::new(Access::Deny),
        }),
        ..captured()
    };
    assert_eq!(capture().identity(&explicit, &runtime()), identity);

    let text = identity.to_string();
    assert_eq!(text.len(), 64);
    assert!(
        text.bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    assert_eq!(format!("{identity:?}"), format!("CaptureIdentity({text})"));
    let json = serde_json::to_string(&identity).unwrap();
    assert_eq!(json, format!("\"{text}\""));
    assert_eq!(
        serde_json::from_str::<CaptureIdentity>(&json).unwrap(),
        identity
    );
    assert_eq!(
        serde_json::from_str::<CaptureIdentity>(&json.to_uppercase()).unwrap(),
        identity
    );
    for invalid in ["\"\"", "\"abc\"", "64"] {
        assert!(
            serde_json::from_str::<CaptureIdentity>(invalid).is_err(),
            "{invalid}"
        );
    }
}

/// A change to the inputs of a capture's identity.
type Change = fn(&mut CaptureConfig, &mut VmConfig, &mut Runtime);

#[test]
fn each_input_that_identifies_a_capture_changes_its_identity() {
    let changes: &[(&str, Change)] = &[
        ("the OpenVMM", |_, _, runtime| {
            runtime.identity.openvmm = ArtifactIdentity::new("openvmm-2").unwrap();
        }),
        ("the kernel", |_, _, runtime| {
            runtime.identity.kernel = ArtifactIdentity::new("vmlinux-2").unwrap();
        }),
        ("the initramfs", |_, _, runtime| {
            runtime.identity.initramfs = ArtifactIdentity::new("initramfs-2").unwrap();
        }),
        ("the compatibility", |_, _, runtime| {
            runtime.identity.compatibility = CompatibilityIdentity::new("nvx-test-v2").unwrap();
        }),
        ("the hypervisor", |_, _, runtime| {
            runtime.hypervisor = Hypervisor::Mshv
        }),
        ("the CPU profile", |_, _, runtime| {
            runtime.cpu_profile = Some("auto".to_owned());
        }),
        ("the image's length", |capture, _, _| {
            let DiskCapture::Fresh { image, .. } = &mut capture.disks else {
                panic!("fresh fixture")
            };
            image.length *= 2;
        }),
        ("the image's logical blocks", |capture, _, _| {
            let DiskCapture::Fresh { image, .. } = &mut capture.disks else {
                panic!("fresh fixture")
            };
            image.logical_block_size = 4096;
        }),
        ("the image's physical blocks", |capture, _, _| {
            let DiskCapture::Fresh { image, .. } = &mut capture.disks else {
                panic!("fresh fixture")
            };
            image.physical_block_size = 512;
        }),
        ("the scratch's length", |capture, _, _| {
            let DiskCapture::Fresh { scratch, .. } = &mut capture.disks else {
                panic!("fresh fixture")
            };
            scratch.length *= 2;
        }),
        ("the scratch's logical blocks", |capture, _, _| {
            let DiskCapture::Fresh { scratch, .. } = &mut capture.disks else {
                panic!("fresh fixture")
            };
            scratch.logical_block_size = 4096;
        }),
        ("the scratch's physical blocks", |capture, _, _| {
            let DiskCapture::Fresh { scratch, .. } = &mut capture.disks else {
                panic!("fresh fixture")
            };
            scratch.physical_block_size = 512;
        }),
        ("the processors at boot", |capture, _, _| {
            capture.processors.boot = 2
        }),
        ("the processor capacity", |capture, _, _| {
            capture.processors.capacity = 4
        }),
        ("the memory at boot", |capture, _, _| {
            capture.memory.boot = 128
        }),
        ("the memory capacity", |capture, _, _| {
            capture.memory.capacity = 640
        }),
        ("another setting", |capture, _, _| {
            capture.invariants = capture
                .invariants
                .clone()
                .with("limits.pids", "512")
                .unwrap();
        }),
        ("a setting's value", |capture, _, _| {
            capture.invariants = capture
                .invariants
                .clone()
                .with("isolation.seccomp", "x")
                .unwrap();
        }),
        ("a setting's name", |capture, _, _| {
            capture.invariants = Invariants::new().with("isolation.mode", "strict").unwrap();
        }),
        ("no NIC", |_, config, _| config.network = None),
        ("the NIC's address", |_, config, _| {
            config.network.as_mut().unwrap().guest_network =
                Some(Ipv4Cidr::parse("10.1.0.2/24").unwrap());
        }),
        ("the console", |_, config, _| {
            config.console = ConsoleAttachment::Disconnected;
        }),
        ("an export", |_, config, _| {
            config.filesystem = Some(export("/mnt/work").into());
        }),
        ("the command line", |_, config, _| {
            config
                .boot
                .as_mut()
                .unwrap()
                .command_line
                .push_str(" debug");
        }),
        ("no boot", |_, config, _| config.boot = None),
    ];
    let base = capture().identity(&captured(), &runtime());
    let mut identities = HashSet::from([base]);
    for (what, change) in changes {
        let (mut capture, mut config, mut runtime) = (capture(), captured(), runtime());
        change(&mut capture, &mut config, &mut runtime);
        assert!(
            identities.insert(capture.identity(&config, &runtime)),
            "{what}"
        );
    }
}

#[test]
fn what_each_launch_or_clone_sets_leaves_the_identity_alone() {
    let changes: &[(&str, Change)] = &[
        ("the paths of the runtime", |_, _, runtime| {
            runtime.openvmm = missing("other-openvmm");
            runtime.kernel = missing("other-vmlinux");
            runtime.initramfs = missing("other-initramfs");
        }),
        ("the breakaway", |_, _, runtime| {
            runtime.windows_breakaway = true
        }),
        ("the launch options", |_, _, runtime| {
            runtime.options = LaunchOptions {
                guest_shutdown: GuestPowerAction::Halt,
                control_auth_timeout: Some(Duration::from_secs(9)),
            };
        }),
        ("the view", |_, config, _| {
            config.view = View {
                hostname: b"clone".to_vec(),
                machine_id: MachineIdMode::Image,
            };
        }),
        ("the policy", |_, config, _| {
            config.network.as_mut().unwrap().policy = NetworkPolicy::new(Access::Allow);
        }),
        ("the VM's processors and memory", |_, config, _| {
            config.processors = 2;
            config.memory_mib = 1024;
        }),
        // The VM of a supported capture is blockless, and each clone attaches its own root.
        ("a layered root", |_, config, _| {
            config.root = RootConfig::Layered(erofs())
        }),
        (
            "a layered root's format, identity, bound, upper and overlay",
            |_, config, _| {
                config.root = RootConfig::Layered(LayeredRoot {
                    format: RootImage::gpt(Some(Uuid::from_bytes([7; 16]))),
                    gpt_first_partition_bound: Some(64 * 1024),
                    upper: UpperConfig::Scratch {
                        path: missing("scratch.ext4"),
                        journal: Journal::Forbidden,
                    },
                    overlay: OverlayMode::UntrustedLowers,
                    ..erofs()
                });
            },
        ),
    ];
    let base = capture().identity(&captured(), &runtime());
    for (what, change) in changes {
        let (mut capture, mut config, mut runtime) = (capture(), captured(), runtime());
        change(&mut capture, &mut config, &mut runtime);
        assert_eq!(capture.identity(&config, &runtime), base, "{what}");
    }
    // Of an export, only that there is one: not its paths or targets.
    let with_export = |target| VmConfig {
        filesystem: Some(export(target).into()),
        ..captured()
    };
    assert_eq!(
        capture().identity(&with_export("/mnt/a"), &runtime()),
        capture().identity(&with_export("/mnt/b"), &runtime())
    );
}
