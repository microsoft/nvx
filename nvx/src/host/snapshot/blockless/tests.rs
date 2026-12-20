use super::*;
use crate::host::config::VmConfig;
use crate::host::network::TapConfig;
use crate::host::runtime::Runtime;
pub(in crate::host) use crate::host::snapshot::manifest::blockless::tests::config;
use crate::host::snapshot::manifest::blockless::tests::{manifest, runtime};
use crate::host::snapshot::tests::{AttachmentSpec, ManifestSpec};
use crate::host::vm::create_private_dir;
use crate::net::MacAddress;
use std::os::unix::fs::PermissionsExt;
use std::sync::OnceLock;

/// All synthetic outputs share one genuine producer exit, not a new fork for every finish/retry.
fn exited_producer() -> &'static Exited {
    static EXITED: OnceLock<Exited> = OnceLock::new();
    EXITED.get_or_init(|| {
        let _socket_peers = crate::host::tests::blockless_capture_spawn_guard();
        capture::tests::exited()
    })
}

pub(in crate::host) fn tap() -> TapConfig {
    TapConfig {
        mac: MacAddress::parse("02:a8:1e:00:00:02").unwrap(),
    }
}

pub(in crate::host) fn pinned_runtime() -> Runtime {
    let mut runtime = runtime();
    runtime.identity.openvmm = ArtifactIdentity::sha256(P1M_OPENVMM_SHA256).unwrap();
    runtime
}

pub(in crate::host) fn tap_manifest() -> ManifestSpec {
    let mut spec = manifest();
    let mut network = ManifestSpec::with_network();
    let device = network
        .contract()
        .devices
        .iter()
        .find(|device| device.stable_id == "net:microvm0")
        .unwrap()
        .clone();
    let contract = spec.contract();
    contract.devices.insert(11, device);
    contract.renumber();
    contract
        .state_units
        .push("virtio-net-3489660928".to_owned());
    contract
        .command_line
        .push_str(" virtio_mmio.device=0x1000@0xd0000000:16");
    contract.attachments.insert(
        0,
        AttachmentSpec {
            stable_id: "net:microvm0".to_owned(),
            kind: "virtio-net".to_owned(),
            required: true,
            reconnect_policy: "require-inherited-attachment".to_owned(),
            identity_kind: "tap-fd".to_owned(),
            identity: b"linux-tap-vnet-hdr-1q".to_vec(),
            length: 0,
            reconnect_timeout_ms: 0,
        },
    );
    let network = network.network();
    network.profile = "tap".to_owned();
    network.guest_mac = tap().mac.octets().to_vec();
    network.ipv4 = [0; 4];
    network.prefix_length = 0;
    network.gateway = [0; 4];
    network.gateway_mac.clear();
    network.policy_mode.clear();
    network.policy_digest.clear();
    network.policy_required = false;
    network.policy_encoding_version = 0;
    network.ipv6.clear();
    network.ipv6_prefix_length = 0;
    network.ipv6_gateway.clear();
    contract.network = Some(network.clone());
    spec
}

pub(in crate::host) struct Fixture {
    _temporary: tempfile::TempDir,
    pub(in crate::host) dir: VmDir,
    pub(in crate::host) config: VmConfig,
    pub(in crate::host) runtime: Runtime,
    context: BlocklessCaptureContext,
    command_line: String,
    now: HostTime,
}

impl Fixture {
    pub(in crate::host) fn new(tapped: bool) -> Self {
        let temporary = tempfile::tempdir().unwrap();
        fs::set_permissions(temporary.path(), fs::Permissions::from_mode(0o700)).unwrap();
        create_private_dir(temporary.path()).unwrap();
        let dir = VmDir::open(temporary.path()).unwrap();
        let raw = dir.path().join(WORKLOAD_CAPTURE_DIR);
        create_private_dir(&raw).unwrap();
        let config = config();
        let runtime = pinned_runtime();
        let context =
            BlocklessCaptureContext::at_launch(&config, &runtime, tapped.then(tap)).unwrap();
        let mut spec = if tapped { tap_manifest() } else { manifest() };
        let command_line = spec.contract().command_line.clone();
        let now = HostTime::now().unwrap();
        let time = spec.time();
        time.host_id = now.host_id.to_vec();
        time.boot_id = now.boot_id.as_bytes().to_vec();
        time.capture_utc_ns = now.utc_ns;
        time.capture_monotonic_ns = now.monotonic_ns;
        time.cut_to_anchor_ns = None;
        platform::write_private(&raw.join(MANIFEST_NAME), &spec.encode()).unwrap();
        for (name, size) in [
            ("memory.bin", spec.memory_size),
            ("state.bin", spec.state_size),
        ] {
            platform::create_new(&raw.join(name))
                .unwrap()
                .set_len(size)
                .unwrap();
        }
        fs::write(
            dir.path().join(OUTCOME),
            br#"{"outcome":{"operation":"capture","category":"success","status_code":0}}"#,
        )
        .unwrap();
        Self {
            _temporary: temporary,
            dir,
            config,
            runtime,
            context,
            command_line,
            now,
        }
    }

    fn finish(&self) -> std::result::Result<BlocklessCapturedSnapshot, BlocklessCaptureError> {
        let exited = exited_producer();
        finish_blockless_capture(
            &self.dir,
            &self.context,
            exited,
            [0x5a; 32],
            &self.command_line,
            &self.now,
        )
    }

    pub(in crate::host) fn snapshot(&self) -> BlocklessSnapshot {
        let result = self.finish().unwrap();
        BlocklessSnapshot::open(&result.output, &result.identity).unwrap()
    }
}

#[test]
fn public_finish_exports_only_exact_flat_capture_time_files_and_is_retryable() {
    for tapped in [false, true] {
        let fixture = Fixture::new(tapped);
        let result = fixture.finish().unwrap();
        assert_eq!(result.output, fixture.dir.path().join("capture"));
        assert!(!fixture.dir.path().join(WORKLOAD_CAPTURE_DIR).exists());
        assert_eq!(
            result
                .inventory
                .files()
                .iter()
                .map(|file| file.name.as_str())
                .collect::<Vec<_>>(),
            ["manifest.bin", "memory.bin", "state.bin"]
        );
        assert_eq!(result.inventory.files()[1].size, 256 * 1024 * 1024);
        assert_eq!(result.inventory.files()[2].size, 65_536);
        assert!(result.inventory.files()[0].size > 0);
        assert!(fixture.dir.path().join(OUTCOME).exists());
        let reopened = BlocklessRestoreIdentity::from_bytes(&result.identity.to_bytes()).unwrap();
        assert_eq!(reopened, result.identity);
        assert_eq!(
            BlocklessSnapshot::open(&result.output, &reopened)
                .unwrap()
                .manifest()
                .tap(),
            tapped.then(tap)
        );
        assert_eq!(fixture.finish().unwrap().identity, result.identity);
    }
}

#[test]
fn missing_failed_or_malformed_outcome_never_commits_or_removes_inputs() {
    for outcome in [
        None,
        Some(b"{}".as_slice()),
        Some(br#"{"outcome":{"operation":"capture","category":"error","status_code":1}}"#),
    ] {
        let fixture = Fixture::new(false);
        let path = fixture.dir.path().join(OUTCOME);
        if let Some(bytes) = outcome {
            fs::write(path, bytes).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
        assert_eq!(
            fixture.finish().unwrap_err().evidence,
            BlocklessCaptureEvidence::Uncertain
        );
        assert!(
            fixture
                .dir
                .path()
                .join(WORKLOAD_CAPTURE_DIR)
                .join("memory.bin")
                .exists()
        );
        assert!(!fixture.dir.path().join(WORKLOAD_OUTPUT_DIR).exists());
    }
}

#[test]
fn partial_wrong_size_nested_reserved_and_dot_outputs_never_commit() {
    for name in [
        "state.bin",
        "manifest.bin",
        "nested/file",
        "nvx-handoff.json",
        ".complete",
        "complete",
    ] {
        let fixture = Fixture::new(false);
        let raw = fixture.dir.path().join(WORKLOAD_CAPTURE_DIR);
        match name {
            "state.bin" => fs::OpenOptions::new()
                .write(true)
                .open(raw.join(name))
                .unwrap()
                .set_len(1)
                .unwrap(),
            "manifest.bin" => fs::remove_file(raw.join(name)).unwrap(),
            "nested/file" => fs::create_dir(raw.join("nested")).unwrap(),
            _ => fs::write(raw.join(name), b"extra").unwrap(),
        }
        assert_eq!(
            fixture.finish().unwrap_err().evidence,
            BlocklessCaptureEvidence::Partial
        );
        assert!(raw.exists());
        assert!(!fixture.dir.path().join(WORKLOAD_OUTPUT_DIR).exists());
    }
}

#[test]
fn inventory_rejects_64_files_duplicate_nonflat_reserved_dot_and_unrepresentable_sizes() {
    let files = |count| {
        (0..count)
            .map(|index| CaptureFile {
                name: format!("file-{index}"),
                size: index,
            })
            .collect()
    };
    assert!(CaptureInventory::new(files(63)).is_ok());
    assert!(CaptureInventory::new(files(64)).is_err());
    for name in [
        "",
        ".hidden",
        "../state",
        "a/b",
        "a\\b",
        "nvx-handoff.json",
        "complete",
        "fs",
        "rootfs",
        "nvx",
        "x:y",
    ] {
        assert!(
            CaptureInventory::new(vec![CaptureFile {
                name: name.into(),
                size: 1
            }])
            .is_err(),
            "{name}"
        );
    }
    assert!(
        CaptureInventory::new(vec![
            CaptureFile {
                name: "same".into(),
                size: 1
            };
            2
        ])
        .is_err()
    );
    assert!(
        CaptureInventory::new(vec![CaptureFile {
            name: "file".into(),
            size: u64::MAX
        }])
        .is_err()
    );
}

#[test]
fn bounded_identity_and_metadata_refuse_truncation_trailing_pin_and_changed_manifest() {
    let fixture = Fixture::new(false);
    let result = fixture.finish().unwrap();
    let bytes = result.identity.to_bytes();
    for length in [0, 32, bytes.len() - 1] {
        assert!(BlocklessRestoreIdentity::from_bytes(&bytes[..length]).is_err());
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(BlocklessRestoreIdentity::from_bytes(&trailing).is_err());
    assert!(
        BlocklessRestoreIdentity::from_bytes(&vec![0; BlocklessRestoreIdentity::MAX_LEN + 1])
            .is_err()
    );
    let mut wrong = result.identity.clone();
    wrong.runtime.openvmm = ArtifactIdentity::sha256(&"a".repeat(64)).unwrap();
    assert!(BlocklessRestoreIdentity::from_bytes(&wrong.to_bytes()).is_err());
    let path = result.output.join(MANIFEST_NAME);
    let mut changed = fs::read(&path).unwrap();
    changed.push(0);
    platform::write_private(&path, &changed).unwrap();
    assert!(BlocklessSnapshot::open(&result.output, &result.identity).is_err());
    platform::write_private(&path, &vec![0; MAX_MANIFEST_LEN as usize + 1]).unwrap();
    assert!(BlocklessSnapshot::open(&result.output, &result.identity).is_err());
}

#[test]
fn expired_output_is_preserved_and_cannot_become_committed() {
    let mut fixture = Fixture::new(false);
    fixture.now.monotonic_ns += super::super::MAX_DOWNTIME_NS + 1;
    assert_eq!(
        fixture.finish().unwrap_err().evidence,
        BlocklessCaptureEvidence::Expired
    );
    assert!(fixture.dir.path().join(WORKLOAD_CAPTURE_DIR).exists());
}

#[test]
fn early_destination_time_and_oversized_saved_state_preserve_the_original_output() {
    let mut early = Fixture::new(false);
    early.now.monotonic_ns -= 1;
    assert_eq!(
        early.finish().unwrap_err().evidence,
        BlocklessCaptureEvidence::Early
    );
    let fixture = Fixture::new(false);
    let raw = fixture.dir.path().join(WORKLOAD_CAPTURE_DIR);
    let mut spec = manifest();
    spec.state_size = manifest::MAX_STATE_LEN + 1;
    platform::write_private(&raw.join(MANIFEST_NAME), &spec.encode()).unwrap();
    assert_eq!(
        fixture.finish().unwrap_err().evidence,
        BlocklessCaptureEvidence::Partial
    );
    assert!(raw.exists());
}

#[test]
fn tap_contract_rejects_source_dependent_mount_network_and_descriptor_identity() {
    for change in 0..7 {
        let mut spec = tap_manifest();
        match change {
            0 => spec.contract().filesystem = Some(Vec::new()),
            1 => spec.network().gateway_mac = vec![1; 6],
            2 => spec.contract().attachments[0].identity = b"/source/tap".to_vec(),
            3 => spec.contract().devices[11].queue_count = 4,
            4 => spec.network().guest_mac = vec![1; 6],
            5 => spec
                .contract()
                .command_line
                .push_str(" virtnet_ip=10.0.0.2"),
            _ => spec.contract().devices[11].feature_banks.clear(),
        }
        assert!(
            BlocklessSnapshotManifest::parse(&spec.encode()).is_err(),
            "{change}"
        );
    }
}
