use super::*;
use crate::host::filesystem::{AggregateExport, FilesystemConfig, Limits, NamedChild, Owner};
use crate::host::runtime::ArtifactIdentity;
use crate::host::snapshot::blockless::tests::{Fixture, config, pinned_runtime, tap};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;

fn descriptor() -> InheritedHandle {
    File::open("/dev/null").unwrap().into()
}

fn directory() -> tempfile::TempDir {
    let temporary = tempfile::tempdir().unwrap();
    fs::set_permissions(temporary.path(), fs::Permissions::from_mode(0o700)).unwrap();
    create_private_dir(temporary.path()).unwrap();
    temporary
}

#[test]
fn explicit_capture_derives_real_retirement_flag_and_plain_cold_has_none() {
    let mut config = config();
    let carrier = directory();
    config.filesystem = Some(FilesystemConfig::GuestAggregate(AggregateExport {
        guest_target: "/run/nvx/shares".into(),
        children: vec![NamedChild {
            name: "rootfs".into(),
            root: carrier.path().into(),
            file: false,
            writable: false,
        }],
        owner: Owner::Vmm,
        limits: Limits::default(),
    }));
    let runtime = pinned_runtime();
    for eligible in [false, true] {
        let temporary = directory();
        let dir = VmDir::open(temporary.path()).unwrap();
        let prepared = if eligible {
            create_blockless_capture(&runtime, &config, &dir, Some((tap(), descriptor())))
                .unwrap()
                .0
        } else {
            create(&runtime, &config, None, &dir).unwrap()
        };
        assert_eq!(
            prepared
                .arguments()
                .iter()
                .filter(|arg| *arg == "--microvm-mount-retire-on-capture")
                .count(),
            usize::from(eligible)
        );
        assert_eq!(
            prepared
                .arguments()
                .iter()
                .filter(|arg| *arg == "--snapshot-destination")
                .count(),
            usize::from(eligible)
        );
    }
    let temporary = directory();
    let dir = VmDir::open(temporary.path()).unwrap();
    config.filesystem = None;
    let prepared = create_blockless_capture(&runtime, &config, &dir, None)
        .unwrap()
        .0;
    assert!(
        !prepared
            .arguments()
            .iter()
            .any(|arg| arg == "--microvm-mount-retire-on-capture")
    );
}

#[test]
fn restore_uses_same_flat_output_fresh_tap_and_no_host_mount_or_cold_boot() {
    let fixture = Fixture::new(true);
    let snapshot = fixture.snapshot();
    let mut config = fixture.config.clone();
    config.boot = None;
    let temporary = directory();
    let dir = VmDir::open(temporary.path()).unwrap();
    let handle = descriptor();
    let fd = std::os::fd::AsFd::as_fd(&handle).as_raw_fd();
    let prepared = create_blockless_restore(
        &fixture.runtime,
        &config,
        &snapshot,
        &dir,
        Some((tap(), handle)),
    )
    .unwrap();
    for forbidden in [
        "--mount",
        "--mount-aggregate",
        "--kernel",
        "--initrd",
        "--snapshot-destination",
        "--restore-activation-record",
        "--restore-memory",
        "--restore-processors",
        "--microvm-mount-retire-on-capture",
    ] {
        assert!(
            !prepared.arguments().iter().any(|arg| arg == forbidden),
            "{forbidden}"
        );
    }
    let value = |flag| {
        prepared
            .arguments()
            .windows(2)
            .find(|pair| pair[0] == flag)
            .unwrap()[1]
            .clone()
    };
    assert_eq!(
        value("--restore-snapshot"),
        fixture.dir.path().join("capture")
    );
    assert_eq!(value("--net-tap-fd"), OsString::from(fd.to_string()));
    assert_eq!(value("--net-mac"), "02:a8:1e:00:00:02");
    assert!(prepared.ready.is_some());
    assert_eq!(prepared.inherit.len(), 1);
    assert!(!dir.path().join("openvmm").exists());
    let command = prepared.into_command();
    assert!(command.ready.is_some());
    assert_eq!(command.inherit.len(), 1);
}

#[test]
fn restore_rejects_mount_boot_shape_runtime_and_wrong_or_missing_tap_before_outputs() {
    let fixture = Fixture::new(true);
    let snapshot = fixture.snapshot();
    for case in 0..6 {
        let mut config = fixture.config.clone();
        config.boot = None;
        let mut runtime = fixture.runtime.clone();
        let mut supplied = Some((tap(), descriptor()));
        match case {
            0 => config.boot = fixture.config.boot.clone(),
            1 => config.processors = 2,
            2 => runtime.identity.initramfs = ArtifactIdentity::sha256(&"d".repeat(64)).unwrap(),
            3 => supplied = None,
            4 => {
                supplied.as_mut().unwrap().0.mac =
                    crate::net::MacAddress::parse("02:a8:1e:00:00:03").unwrap()
            }
            _ => {
                config.filesystem = Some(FilesystemConfig::GuestAggregate(AggregateExport {
                    guest_target: "/run/nvx/shares".into(),
                    children: Vec::new(),
                    owner: Owner::Vmm,
                    limits: Limits::default(),
                }))
            }
        }

        let temporary = directory();
        let dir = VmDir::open(temporary.path()).unwrap();
        assert!(
            create_blockless_restore(&runtime, &config, &snapshot, &dir, supplied).is_err(),
            "{case}"
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0, "{case}");
    }
}

#[test]
fn ineligible_explicit_capture_refuses_growth_and_unreviewed_runtime_without_new_outputs() {
    for growth in [false, true] {
        let mut config = config();
        let mut runtime = pinned_runtime();
        if growth {
            config.boot.as_mut().unwrap().memory_capacity_mib = Some(512);
        } else {
            runtime.identity.openvmm = ArtifactIdentity::sha256(&"a".repeat(64)).unwrap();
        }
        let temporary = directory();
        let dir = VmDir::open(temporary.path()).unwrap();
        assert!(create_blockless_capture(&runtime, &config, &dir, None).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
