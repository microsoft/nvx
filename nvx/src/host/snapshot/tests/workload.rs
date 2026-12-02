//! Workload restore eligibility is exact and never substitutes platform activation.

use super::*;
use crate::host::filesystem::{Bind, ExportChild, ExportPlan, Owner};
use crate::host::network::HostLoopback;
use std::ffi::OsString;

/// Checks a compatibility refusal without changing the opened source.
fn rejected(fixture: &RestoreFixture, config: &VmConfig) {
    let error = fixture
        .opened()
        .accepts(config, &fixture.runtime, &fixture.now)
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
}

#[test]
fn default_outbound_loopback_survives_live_launch_key_and_restore_arguments() {
    use crate::host::platform::write_private;
    use crate::host::vm::{VmDir, create, create_private_dir};
    let mut policy = NetworkPolicy::new(Access::Allow);
    policy.host_loopback = HostLoopback::Outbound;
    let expected = super::super::CapturedNetworkPolicy::from_policy(&policy).unwrap();
    let (mut artifact, mut context) = SnapshotFixture::workload(true);
    workload_network(&mut context, &mut artifact.spec, &policy);
    let now = super::super::HostTime::now().unwrap();
    let time = artifact.spec.time();
    time.capture_utc_ns = now.utc_ns;
    time.capture_monotonic_ns = now.monotonic_ns;
    time.host_clock = now.clock.as_str().to_owned();
    time.host_id = now.host_id.to_vec();
    time.boot_id = now.boot_id.as_bytes().to_vec();
    time.cut_to_anchor_ns = Some(0);
    let mut config = crate::host::config::tests::live_capture(true);
    let DiskCapture::Live { workload, .. } = &context.capture.disks else {
        unreachable!()
    };
    let RootConfig::Layered(root) = &mut config.root else {
        unreachable!()
    };
    root.image = workload.lower.path.clone();
    config.network = Some(NetworkConfig {
        guest_network: None,
        policy,
    });
    config.boot.as_mut().unwrap().capture = Some(context.capture.clone());
    let runtime = Runtime {
        openvmm: artifact.root.path().join("unread-openvmm"),
        kernel: artifact.root.path().join("unread-kernel"),
        initramfs: artifact.root.path().join("unread-initramfs"),
        identity: context.runtime.clone(),
        hypervisor: context.hypervisor,
        cpu_profile: context.cpu_profile.clone(),
        windows_breakaway: false,
        options: LaunchOptions::default(),
    };
    let live_path = artifact.root.path().join("live");
    create_private_dir(&live_path).unwrap();
    let live = create(&runtime, &config, None, &VmDir::open(&live_path).unwrap()).unwrap();
    assert_eq!(live.capture_context(), Some(&context));
    let manifest = SnapshotManifest::parse(&artifact.spec.encode()).unwrap();
    let key = SnapshotKey::from_capture(live.capture_context().unwrap(), &manifest).unwrap();
    let decoded = SnapshotKey::from_bytes(&key.to_bytes()).unwrap();
    assert_eq!(
        decoded.workload().unwrap().projection.network.as_ref(),
        Some(&expected)
    );
    assert_eq!(
        expected.policy().unwrap().host_loopback,
        HostLoopback::Outbound
    );
    write_private(&artifact.dir.join(KEY_FILE), &key.to_bytes()).unwrap();
    write_private(
        &artifact.dir.join(OPENVMM_DIR).join(MANIFEST_NAME),
        &artifact.spec.encode(),
    )
    .unwrap();
    let snapshot = Snapshot::open(&artifact.dir).unwrap();
    config.boot = None;
    let restore_path = artifact.root.path().join("restore");
    create_private_dir(&restore_path).unwrap();
    let restored = create(
        &runtime,
        &config,
        Some(&snapshot),
        &VmDir::open(&restore_path).unwrap(),
    )
    .unwrap();
    fn network_arguments(arguments: &[OsString]) -> Vec<(OsString, OsString)> {
        arguments
            .windows(2)
            .filter(|pair| {
                [
                    "--network-profile",
                    "--network-egress",
                    "--network-ingress",
                    "--network-egress-allow",
                    "--network-egress-deny",
                    "--network-proxy",
                    "--host-loopback",
                ]
                .iter()
                .any(|name| pair[0] == *name)
            })
            .map(|pair| (pair[0].clone(), pair[1].clone()))
            .collect()
    }
    assert_eq!(
        network_arguments(live.arguments()),
        network_arguments(restored.arguments())
    );
    for arguments in [live.arguments(), restored.arguments()] {
        assert!(
            !arguments
                .iter()
                .any(|argument| argument == "--host-loopback")
        );
        assert!(
            !arguments
                .iter()
                .any(|argument| argument == "--restore-network-policy")
        );
    }
}

#[test]
fn workload_accepts_exact_bound_lower_but_not_platform_substitution() {
    for ram in [true, false] {
        let fixture = RestoreFixture::workload(ram, false);
        fixture
            .opened()
            .accepts(&fixture.config, &fixture.runtime, &fixture.now)
            .unwrap();
        let mut substituted = fixture.config.clone();
        let RootConfig::Layered(root) = &mut substituted.root else {
            unreachable!()
        };
        let replacement = fixture.snapshot.root.path().join("replacement.erofs");
        let file = crate::host::platform::create_new(&replacement).unwrap();
        file.set_len(1024 * MIB).unwrap();
        root.image = replacement;
        rejected(&fixture, &substituted);

        let mut substituted = fixture.config.clone();
        let RootConfig::Layered(root) = &mut substituted.root else {
            unreachable!()
        };
        root.format = RootImage::erofs(Some(crate::uuid::Uuid::from_bytes([7; 16])));
        rejected(&fixture, &substituted);
        fixture
            .opened()
            .accepts(&fixture.config, &fixture.runtime, &fixture.now)
            .unwrap();
    }
}

#[test]
fn workload_accepts_refuses_resource_policy_and_upper_overrides() {
    let changes: &[fn(&mut VmConfig)] = &[
        |config| config.processors = 1,
        |config| config.memory_mib += 128,
        |config| config.memory_mib -= 128,
        |config| config.view.hostname = b"override".to_vec(),
        |config| config.view.machine_id = MachineIdMode::Image,
        |config| config.network.as_mut().unwrap().policy = NetworkPolicy::new(Access::Deny),
        |config| {
            config.network.as_mut().unwrap().guest_network =
                Some(Ipv4Cidr::parse("10.0.0.3/24").unwrap())
        },
        |config| {
            let RootConfig::Layered(root) = &mut config.root else {
                unreachable!()
            };
            root.upper = UpperConfig::Scratch {
                path: root.image.with_file_name("must-not-open"),
                journal: Journal::Allowed,
            };
        },
        |config| {
            let RootConfig::Layered(root) = &mut config.root else {
                unreachable!()
            };
            root.overlay = OverlayMode::UntrustedLowers;
        },
    ];
    for ram in [true, false] {
        let fixture = RestoreFixture::workload(ram, true);
        fixture
            .opened()
            .accepts(&fixture.config, &fixture.runtime, &fixture.now)
            .unwrap();
        for change in changes {
            let mut config = fixture.config.clone();
            change(&mut config);
            rejected(&fixture, &config);
        }
        let mut config = fixture.config.clone();
        config.filesystem = Some(ExportPlan {
            children: vec![ExportChild {
                root: fixture.snapshot.root.path().to_owned(),
                file: false,
                writable: false,
                denied: vec![],
                allowed: vec![],
                write: vec![],
            }],
            binds: vec![Bind {
                child: 0,
                source: String::new(),
                target: "/work".to_owned(),
                read_only: true,
            }],
            owner: Owner::Vmm,
        });
        rejected(&fixture, &config);
    }
}

#[test]
fn workload_binding_changes_fail_without_reverification() {
    let fixture = RestoreFixture::workload(true, false);
    let RootConfig::Layered(root) = &fixture.config.root else {
        unreachable!()
    };
    std::fs::OpenOptions::new()
        .write(true)
        .open(&root.image)
        .unwrap()
        .set_len(512)
        .unwrap();
    let error = fixture
        .opened()
        .accepts(&fixture.config, &fixture.runtime, &fixture.now)
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unavailable);
    assert!(error.message().contains("binding is stale"));
}

#[test]
fn paired_upper_is_restore_only_and_requires_a_paired_workload() {
    let paired = UpperConfig::PairedSnapshot {
        journal: Journal::Allowed,
    };
    let platform = RestoreFixture::new(false);
    let mut config = platform.config.clone();
    let RootConfig::Layered(root) = &mut config.root else {
        unreachable!()
    };
    root.upper = paired.clone();
    rejected(&platform, &config);
    let ram = RestoreFixture::workload(true, false);
    let mut config = ram.config.clone();
    let RootConfig::Layered(root) = &mut config.root else {
        unreachable!()
    };
    root.upper = paired.clone();
    rejected(&ram, &config);
    let mut cold = crate::host::config::tests::live_capture(false);
    let RootConfig::Layered(root) = &mut cold.root else {
        unreachable!()
    };
    root.upper = paired;
    assert!(cold.check().is_err());
}
