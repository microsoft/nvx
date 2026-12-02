//! Workload restore eligibility is exact and never substitutes platform activation.

use super::*;
use crate::host::filesystem::{Bind, ExportChild, ExportPlan, Owner};

/// Checks a compatibility refusal without changing the opened source.
fn rejected(fixture: &RestoreFixture, config: &VmConfig) {
    let error = fixture
        .opened()
        .accepts(config, &fixture.runtime, &fixture.now)
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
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
