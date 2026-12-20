use super::*;
use crate::ErrorKind;
use crate::host::config::{Boot, LayeredRoot, UpperConfig};
use crate::host::filesystem::{AggregateExport, Limits, NamedChild};
use crate::host::runtime::{ArtifactIdentity, CompatibilityIdentity, LaunchOptions};
use crate::host::snapshot::tests::{MIB, ManifestSpec, Proto};
use crate::net::MacAddress;
use crate::protocol::root::{OverlayMode, RootImage};
use crate::protocol::view::View;

pub(in crate::host) fn config() -> VmConfig {
    VmConfig {
        processors: 1,
        memory_mib: 256,
        root: RootConfig::Blockless,
        view: View {
            hostname: b"actor".to_vec(),
            machine_id: MachineIdMode::Image,
        },
        network: None,
        filesystem: None,
        console: ConsoleAttachment::Listener,
        boot: Some(Boot {
            command_line: "quiet".to_owned(),
            memory_capacity_mib: None,
            capture: None,
        }),
    }
}

pub(in crate::host) fn runtime() -> Runtime {
    Runtime {
        openvmm: "/missing/openvmm".into(),
        kernel: "/missing/kernel".into(),
        initramfs: "/missing/initramfs".into(),
        identity: RuntimeIdentity::new(
            ArtifactIdentity::sha256(&"a".repeat(64)).unwrap(),
            ArtifactIdentity::sha256(&"b".repeat(64)).unwrap(),
            ArtifactIdentity::sha256(&"c".repeat(64)).unwrap(),
            CompatibilityIdentity::new("blockless-offline").unwrap(),
        ),
        hypervisor: Hypervisor::Kvm,
        cpu_profile: Some("intel.icelake-sp.v1".to_owned()),
        windows_breakaway: false,
        options: LaunchOptions::default(),
    }
}

/// Retained OpenVMM inventory with the rooted-only block units omitted for this profile.
fn real_state_units() -> Vec<String> {
    [
        "vmtime",
        "time-abi",
        "input",
        "chipset",
        "lines/irq",
        "ioapic",
        "lines/bsp_lint",
        "pic",
        "pit",
        "microvm-portb",
        "microvm-shutdown",
        "microvm-snapshot-request",
        "rtc",
        "virtiofs-3489665024",
        "virtio-console-3489669120",
        "virtio-control-console-3489689600",
        "partition",
    ]
    .map(str::to_owned)
    .to_vec()
}

pub(in crate::host) fn manifest() -> ManifestSpec {
    let mut spec = ManifestSpec::template();
    spec.tier.clear();
    spec.restore_policy.clear();
    spec.consumed_sections = 0;
    spec.vp_count = 1;
    spec.memory_size = 256 * MIB;
    let contract = spec.contract();
    contract.blocks.clear();
    contract
        .devices
        .retain(|device| device.kind != "virtio-blk");
    contract.renumber();
    contract.state_units = real_state_units();
    contract.memory_ranges = vec![(0, 256 * MIB, 0)];
    contract.memory_capacity = 0;
    contract.memory_block_size = 0;
    contract.expansion_version = 0;
    contract.expansion_ranges.clear();
    contract.topology = (1, 1, 1, 1, vec![0]);
    contract.command_line = format!(
        "earlycon=xe9 console=hvc1 {} nvx_control_tty=hvc2",
        config().kernel_command_line().unwrap(),
    );
    contract.attachments[0].reconnect_policy = "recreate-listener".to_owned();
    contract.attachments[0].identity_kind = "unix-socket".to_owned();
    contract.attachments[0].identity = b"/private/console".to_vec();
    spec
}

fn refusal(change: impl FnOnce(&mut ManifestSpec), expected: &str) {
    let mut spec = manifest();
    change(&mut spec);
    let error = BlocklessSnapshotManifest::parse(&spec.encode()).unwrap_err();
    assert!(error.to_string().contains(expected), "{error}");
}

#[test]
fn blockless_launch_and_manifest_are_admitted_without_host_reads_or_placeholder_disks() {
    let config = config();
    let runtime = runtime();
    let context = BlocklessCaptureContext::at_launch(&config, &runtime, None).unwrap();
    let mut spec = manifest();
    let command_line = spec.contract().command_line.clone();
    let decoded = BlocklessSnapshotManifest::parse(&spec.encode()).unwrap();
    context
        .check_manifest(&decoded, &runtime.identity, [0x5a; 32], &command_line)
        .unwrap();
    assert_eq!(
        decoded.artifacts(),
        [
            SnapshotArtifact {
                name: MANIFEST_NAME,
                length: None
            },
            SnapshotArtifact {
                name: "memory.bin",
                length: Some(256 * MIB)
            },
            SnapshotArtifact {
                name: "state.bin",
                length: Some(65_536)
            },
        ]
    );
    assert!(SnapshotManifest::parse(&spec.encode()).is_err());
    assert_eq!(config.boot.unwrap().capture, None);
}

#[test]
fn launch_refuses_layered_roots_off_grid_memory_and_implicit_identity() {
    let mut layered = config();
    layered.root = RootConfig::Layered(LayeredRoot {
        image: "/missing/image".into(),
        format: RootImage::erofs(None),
        gpt_first_partition_bound: None,
        upper: UpperConfig::Ram {
            max_memory_percent: 50,
        },
        overlay: OverlayMode::TrustedLowers,
    });
    let mut off_grid = config();
    off_grid.memory_mib = 255;
    let mut generated = config();
    generated.view.machine_id = MachineIdMode::Generated;
    let mut reserved = config();
    reserved.boot.as_mut().unwrap().command_line = "nvx_snapshot_tier=platform".to_owned();
    for config in [layered, off_grid, generated, reserved] {
        assert_eq!(
            BlocklessCaptureContext::at_launch(&config, &runtime(), None)
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );
    }
    for cpu_profile in [None, Some("auto".to_owned())] {
        let mut runtime = runtime();
        runtime.cpu_profile = cpu_profile;
        assert!(BlocklessCaptureContext::at_launch(&config(), &runtime, None).is_err());
    }
    let mut runtime = runtime();
    runtime.identity.kernel = ArtifactIdentity::new("caller-staged").unwrap();
    assert!(BlocklessCaptureContext::at_launch(&config(), &runtime, None).is_err());
}

#[test]
fn carrier_inventory_is_explicit_and_only_a_retired_slot_is_capturable() {
    let mut config = config();
    let export = AggregateExport {
        guest_target: "/run/nvx/shares".to_owned(),
        children: vec![NamedChild {
            name: "rootfs".to_owned(),
            root: "/missing/carrier".into(),
            file: false,
            writable: false,
        }],
        owner: Owner::Vmm,
        limits: Limits::default(),
    };
    config.filesystem = Some(FilesystemConfig::GuestAggregate(export.clone()));
    let runtime = runtime();
    let context = BlocklessCaptureContext::at_launch(&config, &runtime, None).unwrap();
    let mut spec = manifest();
    let decoded = BlocklessSnapshotManifest::parse(&spec.encode()).unwrap();
    context
        .check_manifest(
            &decoded,
            &runtime.identity,
            [0x5a; 32],
            &spec.contract().command_line,
        )
        .unwrap();
    spec.contract().filesystem = Some(Vec::new());
    assert!(BlocklessSnapshotManifest::parse(&spec.encode()).is_err());
    let mut writable = export.clone();
    writable.children[0].writable = true;
    let mut wrong_name = export;
    wrong_name.children[0].name = "other".to_owned();
    for export in [writable, wrong_name] {
        config.filesystem = Some(FilesystemConfig::GuestAggregate(export));
        assert!(BlocklessCaptureContext::at_launch(&config, &runtime, None).is_err());
    }
}

#[test]
fn tap_capture_refuses_a_manifest_without_its_captured_mac() {
    let tap = TapConfig {
        mac: MacAddress::parse("02:a8:1e:00:00:02").unwrap(),
    };
    let runtime = runtime();
    let context = BlocklessCaptureContext::at_launch(&config(), &runtime, Some(tap)).unwrap();
    let mut spec = manifest();
    let decoded = BlocklessSnapshotManifest::parse(&spec.encode()).unwrap();
    let error = context
        .check_manifest(
            &decoded,
            &runtime.identity,
            [0x5a; 32],
            &spec.contract().command_line,
        )
        .unwrap_err();
    assert!(error.to_string().contains("TAP presence or MAC"), "{error}");
    assert_eq!(error.kind(), ErrorKind::Unsupported);
}

#[test]
fn metadata_must_match_runtime_cpu_shape_and_exact_command_line() {
    let runtime = runtime();
    let context = BlocklessCaptureContext::at_launch(&config(), &runtime, None).unwrap();
    let mut spec = manifest();
    let command_line = spec.contract().command_line.clone();
    let decoded = BlocklessSnapshotManifest::parse(&spec.encode()).unwrap();
    let mut other_runtime = runtime.identity.clone();
    other_runtime.initramfs = ArtifactIdentity::sha256(&"d".repeat(64)).unwrap();
    for (identity, digest, command_line) in [
        (&other_runtime, [0x5a; 32], command_line.as_str()),
        (&runtime.identity, [0x5b; 32], command_line.as_str()),
        (&runtime.identity, [0x5a; 32], "quiet"),
    ] {
        assert!(
            context
                .check_manifest(&decoded, identity, digest, command_line)
                .is_err()
        );
    }
    spec.vp_count = 2;
    spec.contract().topology = (1, 1, 2, 1, vec![0, 1]);
    let decoded = BlocklessSnapshotManifest::parse(&spec.encode()).unwrap();
    assert!(
        context
            .check_manifest(&decoded, &runtime.identity, [0x5a; 32], &command_line)
            .is_err()
    );
}

#[test]
fn decoder_refuses_active_shares_blocks_growth_and_incompatible_inventory() {
    refusal(
        |spec| spec.contract().filesystem = Some(Vec::new()),
        "dormant",
    );
    refusal(
        |spec| spec.contract().blocks = ManifestSpec::template().contract().blocks.clone(),
        "block devices",
    );
    refusal(
        |spec| {
            spec.contract()
                .devices
                .push(ManifestSpec::with_network().contract().devices[11].clone());
            spec.contract().renumber();
        },
        "unsupported device",
    );
    refusal(
        |spec| spec.contract().memory_capacity = 512 * MIB,
        "activation capacity",
    );
    refusal(
        |spec| spec.contract().devices[0].stable_id = "unknown:device".to_owned(),
        "unsupported device",
    );
    refusal(
        |spec| {
            spec.contract()
                .state_units
                .retain(|unit| unit != "partition")
        },
        "state-unit inventory",
    );
    refusal(
        |spec| spec.contract().state_units.push("time-abi".to_owned()),
        "state-unit inventory",
    );
    refusal(
        |spec| spec.contract().state_units.clear(),
        "state-unit inventory",
    );
    refusal(
        |spec| {
            spec.contract()
                .state_units
                .extend((0..MAX_STATE_UNITS).map(|index| format!("unit-{index}")))
        },
        "state units",
    );
    refusal(
        |spec| spec.contract().attachments[0].identity_kind = "directory".to_owned(),
        "host attachment",
    );
    refusal(
        |spec| spec.contract().command_line_digest = Some(vec![1; 32]),
        "command line",
    );
    refusal(
        |spec| {
            spec.contract().command_line = spec
                .contract()
                .command_line
                .replace("nvx_machine_id=image", "nvx_machine_id=generated")
        },
        "identity",
    );
    refusal(
        |spec| spec.contract().devices[0].kind = "unknown".to_owned(),
        "unsupported device",
    );
    refusal(
        |spec| {
            spec.contract().devices.remove(0);
            spec.contract().renumber();
        },
        "fixed device inventory",
    );
    refusal(|spec| spec.memory_size = 255 * MIB, "fixed shape");
    refusal(
        |spec| spec.contract().memory_ranges[0].2 = 1,
        "memory file in order",
    );
    refusal(|spec| spec.tier = "platform".to_owned(), "tierless");
}

#[test]
fn decoder_preserves_strict_wire_framing_and_format_refusals() {
    let spec = manifest();
    for bytes in [
        spec.encode()[..10].to_vec(),
        Proto::default().raw(&spec.encode()).some(999, 1).finish(),
        Proto::default().raw(&spec.encode()).some(5, 1).finish(),
    ] {
        assert!(BlocklessSnapshotManifest::parse(&bytes).is_err());
    }
    refusal(|spec| spec.version = 3, "format version");
    refusal(|spec| spec.schema_version = 0, "schema version");
}

/// Reviewer reproducer for P1M-3-REV #280118; not part of the reviewed head.
///
/// OpenVMM records `saved_state.inventory` (`openvmm_core/src/worker/dispatch/microvm.rs:603`):
/// every registered state unit, including units that no device names. At `1eccc6e3` these are
/// `time-abi` (`worker/dispatch/time_abi.rs:75`), `input` (`worker/dispatch.rs:2109`), `chipset`
/// (`vmotherboard/src/chipset/builder/mod.rs:210`) and `lines/*`
/// (`vmotherboard/src/chipset/line_sets.rs:40`). Real KVM captures on the evaluation host carry
/// exactly this inventory for these devices; OpenVMM's own validation
/// (`openvmm_helpers/src/snapshot/microvm.rs:2156-2172`) only requires each device's unit to be
/// listed once.
#[test]
fn reviewer_repro_280118_real_openvmm_inventory_is_accepted() {
    let mut spec = manifest();
    let device_units = spec.contract().state_units.clone();
    let real: Vec<String> = [
        "vmtime",
        "time-abi",
        "input",
        "chipset",
        "lines/irq",
        "ioapic",
        "lines/bsp_lint",
        "pic",
        "pit",
        "microvm-portb",
        "microvm-shutdown",
        "microvm-snapshot-request",
        "rtc",
        "virtiofs-3489665024",
        "virtio-console-3489669120",
        "virtio-control-console-3489689600",
        "partition",
    ]
    .map(str::to_owned)
    .to_vec();
    for unit in &device_units {
        assert!(
            real.contains(unit),
            "fixture device unit {unit:?} is not in the real inventory"
        );
    }
    assert!(BlocklessSnapshotManifest::parse(&spec.encode()).is_ok());
    spec.contract().state_units = real;
    let parsed = BlocklessSnapshotManifest::parse(&spec.encode());
    assert!(
        parsed.is_ok(),
        "the real OpenVMM state-unit inventory is refused: {}",
        parsed.unwrap_err()
    );
}
