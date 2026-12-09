//! Tests of [`SnapshotKey`]: what a key holds, what it leaves out, and its canonical encoding.

use std::collections::HashSet;

use super::*;
use crate::ErrorCode;
use crate::host::config::NicConfig;
use crate::host::runtime::CompatibilityIdentity;
use crate::host::snapshot::tests::{self as support, MIB, ManifestSpec, artifact, network_context};
use crate::host::snapshot::{RestorePolicy, SnapshotTier};
use crate::net::Ipv4Cidr;

impl SnapshotKey {
    #[cfg(all(feature = "cli", target_os = "linux"))]
    pub(in crate::host) fn set_runtime_identity(&mut self, runtime: RuntimeIdentity) {
        self.runtime = runtime;
    }

    pub(in crate::host) fn set_workload_family(
        &mut self,
        tier: SnapshotTier,
        policy: RestorePolicy,
    ) {
        let workload = self.workload.as_mut().unwrap();
        workload.tier = tier;
        workload.restore_policy = policy;
    }

    pub(in crate::host) fn set_scratch_restore_mode(
        &mut self,
        mode: crate::host::snapshot::ScratchRestoreMode,
    ) {
        let workload = self.workload.as_mut().unwrap();
        let WorkloadUpper::Scratch { restore_mode, .. } = &mut workload.projection.root.upper
        else {
            panic!("the fixture requires paired scratch")
        };
        *restore_mode = mode;
    }
}

/// Returns the manifest that `spec` encodes.
fn manifest(spec: &ManifestSpec) -> SnapshotManifest {
    SnapshotManifest::parse(&spec.encode()).unwrap()
}

/// The specified suffix length, independently of the key writer, for locating the identity prefix.
fn capture_time_len(time: &TimeContract) -> usize {
    3 * 8
        + 4
        + time.host_clock.as_str().len()
        + 2 * 16
        + 4
        + 1
        + if time.cut_to_anchor_ns.is_some() {
            8
        } else {
            0
        }
}

/// Returns the key of the template that the capture of `context` made, whose manifest `spec`
/// encodes.
fn key(context: &CaptureContext, spec: &ManifestSpec) -> SnapshotKey {
    SnapshotKey::from_capture(context, &manifest(spec)).unwrap()
}

/// Returns the key of the template with a NIC of the tests.
fn network_key() -> SnapshotKey {
    key(&network_context(), &ManifestSpec::with_network())
}

/// A change to the context and the manifest of the capture of the template with a NIC of the
/// tests.
type Change = fn(&mut CaptureContext, &mut ManifestSpec);

/// Returns the identity of the key of the template with a NIC of the tests once `change` changes
/// it.
fn identity_after(change: Change) -> KeyIdentity {
    let (mut context, mut spec) = (network_context(), ManifestSpec::with_network());
    change(&mut context, &mut spec);
    key(&context, &spec).identity()
}

/// Returns the geometries of the placeholder image and of the dormant scratch that the capture of
/// `context` attaches.
fn disks(context: &mut CaptureContext) -> (&mut BlockGeometry, &mut BlockGeometry) {
    let DiskCapture::Fresh { image, scratch } = &mut context.capture.disks else {
        panic!("fresh fixture")
    };
    (image, scratch)
}

/// Returns the NIC at `network`, an IPv4 address and prefix length.
fn nic(network: &str) -> Option<NicConfig> {
    Some(NicConfig {
        guest_network: Ipv4Cidr::parse(network).unwrap(),
    })
}

/// Changes the RAM of a capture to `memory` bytes, below 3 GiB, of the same capacity.
fn set_memory(context: &mut CaptureContext, spec: &mut ManifestSpec, memory: u64) {
    context.capture.memory.boot = memory / MIB;
    spec.memory_size = memory;
    let contract = spec.contract();
    contract.memory_ranges = vec![(0, memory, 0)];
    contract.expansion_ranges = vec![(memory, contract.memory_capacity - memory)];
}

#[test]
fn each_part_of_the_key_changes_it() {
    let changes: &[(&str, Change)] = &[
        // Bundle and contracts.
        ("OpenVMM", |context, _| {
            context.runtime.openvmm = artifact('d')
        }),
        ("kernel", |context, _| {
            context.runtime.kernel = artifact('d')
        }),
        ("initramfs", |context, _| {
            context.runtime.initramfs = artifact('d')
        }),
        ("compatibility", |context, _| {
            context.runtime.compatibility = CompatibilityIdentity::new("other-v1").unwrap()
        }),
        // CPU and time.
        ("backend", |context, spec| {
            context.hypervisor = Hypervisor::Mshv;
            spec.contract().source_hypervisor = "mshv".to_owned();
        }),
        ("CPU vendor", |_, spec| {
            spec.cpu().id = "amd.icelake-sp.v1".to_owned();
        }),
        ("CPU generation", |_, spec| {
            spec.cpu().id = "intel.sapphirerapids.v1".to_owned();
        }),
        ("CPU profile revision", |_, spec| {
            spec.cpu().id = "intel.icelake-sp.v2".to_owned();
        }),
        ("CPU profile digest", |_, spec| spec.cpu().digest[31] ^= 1),
        ("effective CPUID", |_, spec| {
            spec.cpu().effective_cpuid[87] ^= 1
        }),
        ("sockets", |_, spec| spec.contract().topology.0 = 2),
        ("dies", |_, spec| spec.contract().topology.1 = 2),
        ("cores", |_, spec| spec.contract().topology.2 = 1),
        ("threads", |_, spec| spec.contract().topology.3 = 2),
        ("APIC IDs", |_, spec| {
            spec.contract().topology.4 = vec![0, 2]
        }),
        ("TSC rate", |_, spec| spec.time().tsc_hz += 1),
        ("LAPIC timer rate", |_, spec| spec.time().apic_hz += 1),
        ("rate policy", |_, spec| spec.time().tolerance_ppm += 1),
        // Resources.
        ("processors", |context, spec| {
            context.capture.processors.capacity = 4;
            context.capture.processors.boot = 4;
            spec.vp_count = 4;
            spec.contract().topology = (1, 1, 4, 1, vec![0, 1, 2, 3]);
        }),
        ("processors online at boot", |_, spec| {
            spec.contract().boot_online_vp_count = 2;
        }),
        ("RAM", |context, spec| set_memory(context, spec, 640 * MIB)),
        ("RAM capacity", |context, spec| {
            context.capture.memory.capacity = 1024;
            let contract = spec.contract();
            contract.memory_capacity = 1024 * MIB;
            contract.expansion_ranges = vec![(512 * MIB, 512 * MIB)];
        }),
        ("RAM block size", |_, spec| {
            spec.contract().memory_block_size = 64 * MIB;
        }),
        ("RAM ranges", |_, spec| {
            spec.contract().memory_ranges =
                vec![(0, 256 * MIB, 0), (4096 * MIB, 256 * MIB, 256 * MIB)];
        }),
        ("RAM expansion ranges", |_, spec| {
            spec.contract().expansion_ranges =
                vec![(512 * MIB, 512 * MIB), (4096 * MIB, 1024 * MIB)];
        }),
        // Boot.
        ("command line", |_, spec| {
            spec.contract().command_line.push_str(" quiet");
        }),
        // Disks.
        ("distro capacity", |context, spec| {
            disks(context).0.length *= 2;
            spec.contract().blocks[0].length *= 2;
        }),
        ("distro block sizes", |context, spec| {
            disks(context).0.physical_block_size = 512;
            spec.contract().blocks[0].physical_block_size = 512;
        }),
        ("scratch length", |context, spec| {
            disks(context).1.length *= 2;
            spec.contract().blocks[1].length *= 2;
        }),
        ("scratch geometry", |context, spec| {
            let (_, requested) = disks(context);
            requested.logical_block_size = 4096;
            requested.physical_block_size = 4096;
            let scratch = &mut spec.contract().blocks[1];
            scratch.logical_block_size = 4096;
            scratch.physical_block_size = 4096;
        }),
        // Devices and isolation.
        ("device ID", |_, spec| {
            spec.contract().devices[2].stable_id = "clock".to_owned();
        }),
        ("device kind", |_, spec| {
            spec.contract().devices[2].kind = "timer".to_owned();
        }),
        ("state unit", |_, spec| {
            spec.contract().devices[2].state_unit = "time".to_owned();
        }),
        ("device transport", |_, spec| {
            spec.contract().devices[14].transport = "virtio-pci".to_owned();
        }),
        ("MMIO", |_, spec| {
            spec.contract().devices[4].ranges[0].1 += 0x1000
        }),
        ("address space", |_, spec| {
            spec.contract().devices[8].ranges[0].0 = "mmio".to_owned();
        }),
        ("device ranges", |_, spec| {
            spec.contract().devices[3].ranges.pop();
        }),
        ("IRQ", |_, spec| spec.contract().devices[14].irq = Some(5)),
        ("an IRQ of 0", |_, spec| {
            spec.contract().devices[2].irq = Some(0)
        }),
        ("features", |_, spec| {
            spec.contract().devices[14].feature_banks[0] ^= 1;
        }),
        ("queue count", |_, spec| {
            let device = &mut spec.contract().devices[14];
            device.queue_count = 2;
            device.queue_max_sizes = vec![256, 256];
        }),
        ("queue sizes", |_, spec| {
            spec.contract().devices[14].queue_max_sizes[0] = 128;
        }),
        ("device order", |_, spec| {
            let contract = spec.contract();
            contract.devices.swap(3, 4);
            contract.renumber();
        }),
        ("interrupt delivery", |_, spec| {
            spec.contract().interrupt_mode = "edge".to_owned();
        }),
        ("interrupt-status page", |_, spec| {
            spec.contract().status_page.0 += 0x1000;
        }),
        ("NIC presence", |context, spec| {
            *context = support::context();
            *spec = ManifestSpec::template();
        }),
        ("network profile", |_, spec| {
            spec.network().profile = "strict".to_owned();
        }),
        ("guest MAC", |_, spec| spec.network().guest_mac[5] = 3),
        ("gateway MAC", |_, spec| spec.network().gateway_mac[5] = 3),
        ("IPv4 address", |context, spec| {
            context.nic = nic("10.0.0.3/24");
            spec.network().ipv4 = [10, 0, 0, 3];
        }),
        ("IPv4 prefix", |context, spec| {
            context.nic = nic("10.0.0.2/16");
            spec.network().prefix_length = 16;
        }),
        ("IPv4 gateway", |_, spec| {
            spec.network().gateway = [10, 0, 0, 9]
        }),
        ("IPv6 address", |_, spec| spec.network().ipv6[15] = 3),
        ("IPv6 prefix", |_, spec| {
            spec.network().ipv6_prefix_length = 64
        }),
        ("IPv6 gateway", |_, spec| {
            spec.network().ipv6_gateway[15] = 9
        }),
        ("IPv6 presence", |_, spec| {
            let network = spec.network();
            network.ipv6.clear();
            network.ipv6_prefix_length = 0;
            network.ipv6_gateway.clear();
        }),
        ("policy mode", |_, spec| {
            spec.network().policy_mode = "deny-all".to_owned();
        }),
        ("policy digest", |_, spec| {
            spec.network().policy_digest[0] ^= 1
        }),
        ("policy enforcement", |_, spec| {
            spec.network().policy_required = false;
        }),
        ("policy encoding", |_, spec| {
            spec.network().policy_encoding_version = 3;
        }),
        ("invariant setting", |context, _| {
            context.capture.invariants = Invariants::new()
                .with("isolation.seccomp", "strict")
                .unwrap();
        }),
    ];
    let base = network_key().identity();
    let mut identities = HashSet::from([base]);
    for (part, change) in changes {
        assert!(
            identities.insert(identity_after(*change)),
            "a change of the {part} leaves the key as it is, or as another change makes it"
        );
    }
    // Two values of one setting make two keys.
    let mut context = network_context();
    context.capture.invariants = Invariants::new()
        .with("isolation.seccomp", "relaxed")
        .unwrap();
    assert!(identities.insert(key(&context, &ManifestSpec::with_network()).identity()));
}

#[test]
fn each_contract_version_changes_the_key() {
    let base = network_key();
    let manifest = manifest(&ManifestSpec::with_network());
    base.check_manifest(&manifest).unwrap();
    let changes: [fn(&mut Contracts); 4] = [
        |contracts| contracts.snapshot += 1,
        |contracts| contracts.device_state += 1,
        |contracts| contracts.time += 1,
        |contracts| contracts.activation += 1,
    ];
    let mut identities = HashSet::from([base.identity()]);
    for change in changes {
        let mut other = base.clone();
        change(&mut other.contracts);
        other.check_manifest(&manifest).unwrap_err();
        assert!(identities.insert(other.identity()));
        // A key of other versions reads back as it is, so that a store can name what it holds.
        assert_eq!(SnapshotKey::from_bytes(&other.to_bytes()).unwrap(), other);
    }
}

#[test]
fn a_key_records_the_saved_state_schema_of_its_manifest() {
    let context = network_context();
    let mut spec = ManifestSpec::with_network();
    let base = key(&context, &spec);
    assert_eq!(base.contracts.device_state, 1);
    spec.schema_version = 2;
    let other = key(&context, &spec);
    assert_eq!(other.contracts.device_state, 2);
    assert_ne!(other.identity(), base.identity());
    // A key holds the schema of its own manifest, and no other.
    other.check_manifest(&manifest(&spec)).unwrap();
    base.check_manifest(&manifest(&spec)).unwrap_err();
}

#[test]
fn a_generations_own_metadata_leaves_the_key_as_it_is() {
    let changes: &[(&str, Change)] = &[
        ("capture time", |_, spec| spec.created_at.0 += 3600),
        ("OpenVMM version", |_, spec| {
            spec.openvmm_version = "1.2.3".to_owned();
        }),
        ("saved state length", |_, spec| spec.state_size *= 2),
        ("TSC anchor", |_, spec| spec.time().capture_tsc += 1),
        ("UTC anchor", |_, spec| spec.time().capture_utc_ns += 1),
        ("monotonic anchor", |_, spec| {
            spec.time().capture_monotonic_ns += 1
        }),
        ("host clock", |_, spec| {
            spec.time().host_clock = "windows-interrupt-time".to_owned();
        }),
        ("host ID", |_, spec| spec.time().host_id = vec![9; 16]),
        ("boot ID", |_, spec| spec.time().boot_id = vec![9; 16]),
        ("lineage counter", |_, spec| spec.time().lineage += 1),
        ("cut to the anchor", |_, spec| {
            spec.time().cut_to_anchor_ns = None
        }),
        ("a cut of 0", |_, spec| {
            spec.time().cut_to_anchor_ns = Some(0)
        }),
        ("attachments", |_, spec| spec.contract().attachments.clear()),
        ("state units", |_, spec| {
            spec.contract().state_units.push("extra".to_owned());
        }),
        ("CPU profile document", |_, spec| {
            spec.cpu().document = b"another document".to_vec();
        }),
        ("capture CPU signature", |_, spec| spec.cpu().signature += 1),
        // The capture requests a profile, which the key names as OpenVMM selected it.
        ("requested CPU profile", |context, _| {
            context.cpu_profile = Some("intel.icelake-sp.v1".to_owned());
        }),
    ];
    let base = network_key();
    for (part, change) in changes {
        assert_eq!(
            identity_after(*change),
            base.identity(),
            "a change of the {part} changes the key"
        );
    }
}

#[test]
fn complete_capture_time_round_trips_without_changing_compatibility_identity() {
    let base = network_key();
    for cut in [None, Some(0), Some(u64::MAX)] {
        let mut spec = ManifestSpec::with_network();
        let time = spec.time();
        time.capture_tsc = u64::MAX;
        time.capture_utc_ns = u64::MAX - 1;
        time.capture_monotonic_ns = u64::MAX - 2;
        time.host_clock = "windows-interrupt-time".to_owned();
        time.host_id = vec![0x31; 16];
        time.boot_id = vec![0x72; 16];
        time.lineage = u32::MAX;
        time.cut_to_anchor_ns = cut;
        let manifest = manifest(&spec);
        let key = SnapshotKey::from_capture(&network_context(), &manifest).unwrap();
        assert_eq!(key.time(), manifest.time());
        assert_ne!(key.to_bytes(), base.to_bytes());
        assert_eq!(key.identity(), base.identity());
        let decoded = SnapshotKey::from_bytes(&key.to_bytes()).unwrap();
        assert_eq!(decoded, key);
        assert_eq!(decoded.time(), manifest.time());
    }
}

#[test]
fn canonical_keys_require_capture_time_and_a_known_host_clock() {
    let key = network_key();
    let mut prefix = Writer::default();
    key.write_compatibility(&mut prefix);
    let prefix = prefix.finish();
    assert_eq!(
        SnapshotKey::from_bytes(&prefix).unwrap_err().kind(),
        crate::ErrorKind::Io
    );
    let mut bytes = key.to_bytes();
    // Three anchors and the clock text's length precede its bytes.
    bytes[prefix.len() + 3 * 8 + 4] = b'?';
    let error = SnapshotKey::from_bytes(&bytes).unwrap_err();
    assert_eq!(error.kind(), crate::ErrorKind::Io);
    assert!(error.message().contains("host clock"), "{error}");
    assert!(error.message().contains("unknown"), "{error}");
}

#[test]
fn a_key_holds_what_its_capture_made() {
    let made = network_key();
    let mut context = network_context();
    assert_eq!(made.runtime(), &context.runtime);
    assert_eq!(made.hypervisor(), Hypervisor::Kvm);
    assert_eq!(made.cpu_profile(), "intel.icelake-sp.v1");
    assert_eq!((made.processors(), made.boot_processors()), (2, 0));
    assert_eq!(
        (
            made.memory(),
            made.memory_capacity(),
            made.memory_block_size()
        ),
        (512 * MIB, 2048 * MIB, 128 * MIB)
    );
    assert_eq!(
        made.command_line(),
        ManifestSpec::with_network().contract().command_line
    );
    let (image, scratch) = disks(&mut context);
    assert_eq!((made.distro(), made.scratch()), (*image, Some(*scratch)));
    assert!(made.has_network());
    assert_eq!(made.guest_network().as_deref(), Some("10.0.0.2/24"));
    let template = key(&support::context(), &ManifestSpec::template());
    assert!(!template.has_network());
    assert_eq!(template.guest_network(), None);
    assert_eq!(made.filesystem_tag(), "microvm");
    assert_eq!(made.invariants(), &Invariants::new());
}

/// Asserts that the capture of `context` whose manifest is `spec` does not match what `context`
/// requests, with a message that holds `expected`.
fn assert_mismatched(context: &CaptureContext, spec: &ManifestSpec, expected: &str) {
    let error = SnapshotKey::from_capture(context, &manifest(spec)).unwrap_err();
    assert_eq!(error.code(), ErrorCode::Io, "{error}");
    assert!(
        error
            .message()
            .starts_with("the capture does not match its class: ")
            && error.message().contains(expected),
        "{:?} lacks {expected:?}",
        error.message()
    );
}

#[test]
fn a_capture_that_does_not_match_its_class_is_refused() {
    let (template, with_network) = (ManifestSpec::template(), ManifestSpec::with_network());
    let base = support::context();
    let mut context = base.clone();
    context.hypervisor = Hypervisor::Mshv;
    assert_mismatched(
        &context,
        &template,
        "its backend is kvm, but the class requests mshv",
    );
    for requested in ["amd.genoa.v1", "intel.icelake-sp.v2", "host"] {
        context = base.clone();
        context.cpu_profile = Some(requested.to_owned());
        assert_mismatched(
            &context,
            &template,
            &format!("its CPU profile is intel.icelake-sp.v1, but the class requests {requested}"),
        );
    }
    context = base.clone();
    context.capture.processors.capacity = 4;
    context.capture.processors.boot = 4;
    assert_mismatched(
        &context,
        &template,
        "it has 2 processors, 2 online at boot, but the class requests 4 processors, 4 online at \
         boot",
    );
    // A capture whose processors are all online at boot does not serve a request that keeps some
    // offline.
    context = base.clone();
    context.capture.processors.boot = 1;
    assert_mismatched(
        &context,
        &template,
        "it has 2 processors, 2 online at boot, but the class requests 2 processors, 1 online",
    );
    let mut spec = template.clone();
    spec.contract().boot_online_vp_count = 1;
    assert_mismatched(
        &base,
        &spec,
        "it has 2 processors, 1 online at boot, but the class requests 2 processors, 2 online",
    );
    assert!(SnapshotKey::from_capture(&context, &manifest(&spec)).is_ok());
    context = base.clone();
    context.capture.memory.boot = 1024;
    assert_mismatched(
        &context,
        &template,
        "it has 536870912 bytes of RAM, of a capacity of 2147483648, but the class requests \
         1073741824 bytes of RAM",
    );
    context = base.clone();
    context.capture.memory.capacity = 4096;
    assert_mismatched(&context, &template, "of a capacity of 4294967296");
    context = base.clone();
    disks(&mut context).0.length *= 2;
    assert_mismatched(&context, &template, "its distro geometry is");
    context = base.clone();
    disks(&mut context).1.physical_block_size = 4096;
    assert_mismatched(&context, &template, "its scratch geometry is");
    assert_mismatched(
        &base,
        &with_network,
        "its NIC network is 10.0.0.2/24, but the class requests none",
    );
    assert_mismatched(
        &network_context(),
        &template,
        "its NIC network is none, but the class requests 10.0.0.2/24",
    );
    context = base.clone();
    context.nic = nic("10.0.0.3/24");
    assert_mismatched(
        &context,
        &with_network,
        "its NIC network is 10.0.0.2/24, but the class requests 10.0.0.3/24",
    );
}

#[test]
fn a_class_selects_a_profile_as_openvmm_does() {
    let mut spec = ManifestSpec::template();
    spec.cpu().id = "intel.host.v1".to_owned();
    let mut context = support::context();
    // `auto` falls back to a profile that the host derives when no built-in profile serves the
    // host's CPU.
    for requested in ["auto", "host", "intel.host.v1"] {
        context.cpu_profile = Some(requested.to_owned());
        assert_eq!(key(&context, &spec).cpu_profile(), "intel.host.v1");
    }
    context.cpu_profile = Some("intel.icelake-sp.v1".to_owned());
    assert_mismatched(&context, &spec, "its CPU profile is intel.host.v1");
}

#[test]
fn captures_of_invalid_contexts_are_refused() {
    type ContextChange = fn(&mut CaptureContext);
    let cases: &[(ContextChange, &str)] = &[
        (
            |context| context.cpu_profile = Some("fastest".to_owned()),
            "CPU profile \"fastest\" must be \"auto\", \"host\", or a profile ID",
        ),
        (
            |context| context.capture.processors.capacity = 3,
            "a capture of 3 processors with 2 online at boot needs 1, 2, 4, or 8 of each",
        ),
        (
            |context| context.capture.processors.boot = 0,
            "a capture of 2 processors with 0 online at boot",
        ),
        (
            |context| context.capture.processors.boot = 4,
            "a capture of 2 processors can't have 4 online at boot",
        ),
        (
            |context| context.capture.memory.boot = 0,
            "a capture needs memory at boot",
        ),
        (
            |context| context.capture.memory.capacity = context.capture.memory.boot - 128,
            "is below its 512 MiB at boot",
        ),
        (
            |context| disks(context).0.logical_block_size = 256,
            "the image disk of a capture is invalid: its logical block size 256 is not a power \
             of two of at least 512",
        ),
        (
            |context| disks(context).1.length = 0,
            "the scratch disk of a capture is invalid: its length 0",
        ),
    ];
    for (change, expected) in cases {
        let mut context = network_context();
        change(&mut context);
        let error = SnapshotKey::from_capture(&context, &manifest(&ManifestSpec::with_network()))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::Unsupported, "{error}");
        assert!(
            error.message().contains(expected),
            "{:?} lacks {expected:?}",
            error.message()
        );
    }
}

#[test]
fn keys_read_back_from_their_canonical_encoding() {
    for made in [
        network_key(),
        key(&support::context(), &ManifestSpec::template()),
    ] {
        let bytes = made.to_bytes();
        assert_eq!(&bytes[..2], &[1, 0]);
        let read = SnapshotKey::from_bytes(&bytes).unwrap();
        assert_eq!(read, made);
        assert_eq!(read.to_bytes(), bytes);
        let mut digest = Sha256::new();
        digest.update(b"nvx snapshot key\0");
        digest.update(&bytes[..bytes.len() - capture_time_len(made.time())]);
        assert_eq!(
            made.identity().as_bytes(),
            &<[u8; 32]>::from(digest.finalize())
        );
    }
}

#[test]
fn keys_with_the_removed_guest_build_field_are_refused() {
    let made = network_key();
    let mut prefix = Writer::default();
    prefix.u16(SnapshotKey::VERSION);
    write_runtime(&mut prefix, made.runtime());
    let offset = prefix.finish().len();
    let mut field = Writer::default();
    field.text("guest-build-1");
    let mut old = made.to_bytes();
    old.splice(offset..offset, field.finish());
    assert_eq!(
        SnapshotKey::from_bytes(&old).unwrap_err().code(),
        ErrorCode::Io
    );
}

/// Returns the message of the refusal of the key bytes `bytes`, which must have the code `code`.
fn key_refusal(bytes: &[u8], code: ErrorCode) -> String {
    let error = SnapshotKey::from_bytes(bytes).unwrap_err();
    assert_eq!(error.code(), code, "{error}");
    error.message().to_owned()
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn snapshot_open_refuses_other_key_contracts_and_filesystem_tags() {
    use crate::host::platform::write_private;
    use crate::host::snapshot::{KEY_FILE, Snapshot};

    let changes: [fn(&mut SnapshotKey); 2] = [
        |key| key.contracts.snapshot += 1,
        |key| key.filesystem_tag.push_str("-other"),
    ];
    for change in changes {
        let fixture = support::SnapshotFixture::new();
        let mut key = Snapshot::open(&fixture.dir).unwrap().key().clone();
        change(&mut key);
        let bytes = key.to_bytes();
        assert!(SnapshotKey::from_bytes(&bytes).is_ok());
        write_private(&fixture.dir.join(KEY_FILE), &bytes).unwrap();
        let error = Snapshot::open(&fixture.dir).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Io, "{error}");
        assert!(error.message().contains("not consistent"), "{error}");
    }
}

#[test]
fn other_encodings_of_a_key_are_refused() {
    let key = network_key();
    let bytes = key.to_bytes();
    for version in [0u16, 2, u16::MAX] {
        let mut other = bytes.clone();
        other[..2].copy_from_slice(&version.to_le_bytes());
        assert_eq!(
            key_refusal(&other, ErrorCode::FormatUnsupported),
            format!(
                "the snapshot key has encoding version {version}; this build reads version 1 \
                 only"
            )
        );
    }
    let mut longer = bytes.clone();
    longer.push(0);
    assert_eq!(
        key_refusal(&longer, ErrorCode::Io),
        "the snapshot key is malformed: a byte follows the value"
    );
    for len in 0..bytes.len() {
        key_refusal(&bytes[..len], ErrorCode::Io);
    }
    assert_eq!(
        key_refusal(&[], ErrorCode::Io),
        "the snapshot key is malformed: the version is truncated"
    );
    let oversized = vec![0; SnapshotKey::MAX_LEN + 1];
    assert!(key_refusal(&oversized, ErrorCode::Io).contains("is longer than the"));
}

#[test]
fn a_key_that_holds_its_network_s_lowering_after_its_invariants_is_refused() {
    // A build that kept each network policy's template apart wrote version 1 with one more part:
    // OpenVMM's arguments to which the class lowered the network, a list of texts after the
    // invariant settings, empty for a template without a NIC. Its keys are malformed here, with
    // or without a NIC, rather than read without that part, so that a store that it created is
    // never misread.
    for (made, lowered) in [
        (
            network_key(),
            vec!["--net", "10.0.0.2/24", "--network-profile", "portable"],
        ),
        (
            key(&support::context(), &ManifestSpec::template()),
            Vec::new(),
        ),
    ] {
        let mut writer = Writer::default();
        writer.list(&lowered, |writer, argument| writer.text(argument));
        let part = writer.finish();
        let bytes = [made.to_bytes(), part.clone()].concat();
        assert!(part.len() > 1, "{part:?}");
        assert_eq!(
            key_refusal(&bytes, ErrorCode::Io),
            format!(
                "the snapshot key is malformed: {} bytes follow the value",
                part.len()
            )
        );
    }
}

#[test]
fn keys_of_machines_that_no_manifest_describes_are_refused() {
    type KeyChange = fn(&mut SnapshotKey);
    let cases: &[(KeyChange, &str)] = &[
        (
            |key| key.machine.command_line.push_str(" quiet"),
            "the machine has an effective command line whose digest does not match it",
        ),
        (
            |key| key.machine.devices.clear(),
            "the machine has 0 devices, not 1 to 64",
        ),
        (
            |key| key.machine.cpu.effective_cpuid.pop().map(drop).unwrap(),
            "the machine has an effective CPUID of 87 bytes",
        ),
        (
            |key| key.machine.processors = 3,
            "the machine has 3 processors",
        ),
        (
            |key| key.machine.distro.logical_block_size = 256,
            "the machine has a distro block whose logical block size 256",
        ),
        (
            |key| key.machine.filesystem_slot = 0,
            "the filesystem slot is not the dormant slot of version 1, with a tag",
        ),
        (
            |key| key.filesystem_tag.clear(),
            "the filesystem slot is not the dormant slot of version 1, with a tag",
        ),
        (
            |key| key.machine.cpu.revision = 0,
            "the machine has the invalid CPU profile vendor",
        ),
    ];
    for (change, expected) in cases {
        let mut changed = network_key();
        change(&mut changed);
        let message = key_refusal(&changed.to_bytes(), ErrorCode::Io);
        assert!(
            message.starts_with(&format!("the snapshot key is malformed: {expected}")),
            "{message:?} lacks {expected:?}"
        );
    }
    // Invariant settings out of the order of their names, which a key never writes.
    let mut context = network_context();
    context.capture.invariants = Invariants::new()
        .with("a", "1")
        .unwrap()
        .with("b", "2")
        .unwrap();
    let made = key(&context, &ManifestSpec::with_network());
    let mut bytes = made.to_bytes();
    let end = bytes.len() - capture_time_len(made.time());
    let tail = [
        1, 0, 0, 0, b'b', 1, 0, 0, 0, b'2', 1, 0, 0, 0, b'a', 1, 0, 0, 0, b'1',
    ];
    bytes[end - tail.len()..end].copy_from_slice(&tail);
    assert_eq!(
        key_refusal(&bytes, ErrorCode::Io),
        "the snapshot key is malformed: the invariant settings are not in the strict order of \
         their names"
    );
    // An artifact identity that a runtime identity refuses.
    let mut bytes = network_key().to_bytes();
    bytes[2 + 4 + "sha256:".len()] = b' ';
    assert!(
        key_refusal(&bytes, ErrorCode::Io).contains("artifact identity"),
        "{bytes:?}"
    );
}

#[test]
fn identities_have_a_text_form() {
    let identity = network_key().identity();
    let text = identity.to_string();
    assert_eq!(text.len(), 64);
    assert!(
        text.bytes()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase())
    );
    assert_eq!(text.parse::<KeyIdentity>().unwrap(), identity);
    assert_eq!(
        text.to_uppercase().parse::<KeyIdentity>().unwrap(),
        identity
    );
    assert_eq!(format!("{identity:?}"), format!("KeyIdentity({text})"));
    assert_eq!(KeyIdentity::from_bytes(*identity.as_bytes()), identity);
    let invalid = [
        text[1..].to_owned(),
        format!("{text}0"),
        format!("g{}", &text[1..]),
        String::new(),
        "é".to_owned(),
    ];
    for invalid in &invalid {
        let error = invalid.parse::<KeyIdentity>().unwrap_err();
        assert_eq!(error.code(), ErrorCode::Unsupported);
        assert_eq!(
            error.message(),
            format!("{invalid:?} is not a template key's identity, which is 64 hexadecimal digits")
        );
    }
}

#[test]
fn workload_key_round_trips_tier_policy_generation_and_identity() {
    for ram in [true, false] {
        let (context, spec) = support::workload_context(ram);
        let made = key(&context, &spec);
        let decoded = SnapshotKey::from_bytes(&made.to_bytes()).unwrap();
        assert_eq!(decoded, made);
        decoded.check_manifest(&manifest(&spec)).unwrap();
        let workload = decoded.workload().unwrap();
        assert_eq!(workload.generation_id.as_bytes(), &[3; 16]);
        assert_eq!(workload.artifact_id.as_bytes(), &[4; 16]);
        assert_eq!(decoded.tier(), SnapshotTier::WorkloadStart);
        let mut changed = made.clone();
        let section = changed.workload.as_mut().unwrap();
        section.generation_id = super::super::StorageGenerationId::from_bytes([8; 16]).unwrap();
        section.artifact_id = super::super::WorkloadArtifactId::from_bytes([9; 16]).unwrap();
        section.projection.lower.image.file_id.0 += 1;
        assert_ne!(made.to_bytes(), changed.to_bytes());
        assert_eq!(made.identity(), changed.identity());
        changed.workload.as_mut().unwrap().restore_policy = RestorePolicy::Resume;
        assert_ne!(made.identity(), changed.identity());
    }
}

#[test]
fn ram_upper_key_has_no_scratch_geometry() {
    let (context, spec) = support::workload_context(true);
    let made = key(&context, &spec);
    assert_eq!(made.scratch(), None);
    let decoded = SnapshotKey::from_bytes(&made.to_bytes()).unwrap();
    assert_eq!(decoded.scratch(), None);
    assert!(matches!(
        decoded.workload().unwrap().projection.root.upper,
        super::super::WorkloadUpper::Ram { .. }
    ));
}

#[test]
fn workload_key_rejects_noncanonical_truncated_and_mismatched_metadata() {
    let (context, mut spec) = support::workload_context(false);
    let made = key(&context, &spec);
    let bytes = made.to_bytes();
    for length in 0..bytes.len() {
        assert!(
            SnapshotKey::from_bytes(&bytes[..length]).is_err(),
            "{length}"
        );
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(SnapshotKey::from_bytes(&trailing).is_err());
    let mut changed = made.clone();
    changed.workload.as_mut().unwrap().projection.hook = "true".to_owned();
    assert!(SnapshotKey::from_bytes(&changed.to_bytes()).is_err());
    let mut changed = made.clone();
    changed
        .workload
        .as_mut()
        .unwrap()
        .projection
        .lower
        .policy_accepted = false;
    assert!(SnapshotKey::from_bytes(&changed.to_bytes()).is_err());
    let mut changed = made;
    changed.workload.as_mut().unwrap().tier = SnapshotTier::InstanceCheckpoint;
    assert!(SnapshotKey::from_bytes(&changed.to_bytes()).is_err());
    let mut different_console = context.clone();
    different_console.console = crate::host::config::ConsoleAttachment::Listener;
    assert!(SnapshotKey::from_capture(&different_console, &manifest(&spec)).is_err());
    spec.contract().blocks[0].identity = vec![8; 16];
    spec.contract().blocks[1].identity = vec![8; 16];
    assert!(SnapshotKey::from_capture(&context, &manifest(&spec)).is_err());
}

#[test]
fn platform_key_vectors_remain_identical() {
    for (name, bytes, values) in vectors("KEY") {
        let key = SnapshotKey::from_bytes(&bytes).unwrap();
        assert_eq!(key.tier(), SnapshotTier::Platform, "{name}");
        assert_eq!(key.to_bytes(), bytes, "{name}");
        assert_eq!(values, [key.identity().to_string()], "{name}");
    }
}

#[test]
fn workload_key_conformance_vectors() {
    let vectors = vectors("WORKLOAD_KEY");
    assert_eq!(vectors.len(), 4);
    for (name, bytes, values) in vectors {
        let key = SnapshotKey::from_bytes(&bytes).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(key.to_bytes(), bytes, "{name}");
        assert_eq!(values, [key.identity().to_string()], "{name}");
        assert_eq!(key.tier(), SnapshotTier::WorkloadStart);
        assert_eq!(key.scratch().is_some(), name == "PAIRED_UPPER");
        if name.starts_with("NIC_") {
            use crate::host::snapshot::CapturedHostLoopback;
            assert!(key.has_network());
            let policy = key.workload().unwrap().projection.network.as_ref().unwrap();
            if name == "NIC_OUTBOUND_RULES" {
                assert!(policy.allow_egress);
                assert_eq!(policy.host_loopback, CapturedHostLoopback::Outbound);
                assert_eq!(policy.allow, ["198.51.100.0/24:tcp:443"]);
                assert_eq!(policy.deny, ["192.0.2.0/24"]);
                assert!(policy.proxy.is_none());
            } else {
                assert_eq!(policy.host_loopback, CapturedHostLoopback::Deny);
                let proxy = policy.proxy.as_ref().unwrap();
                assert_eq!(proxy.port, 3128);
                assert_eq!(proxy.scheme.as_deref(), Some("https"));
            }
        }
    }
}

#[test]
fn workload_key_refuses_bidirectional_or_unknown_loopback_encodings() {
    let (_, bytes, _) = vectors("WORKLOAD_KEY")
        .into_iter()
        .find(|(name, ..)| *name == "NIC_OUTBOUND_RULES")
        .unwrap();
    let rule = b"198.51.100.0/24:tcp:443";
    let start = bytes
        .windows(rule.len())
        .position(|value| value == rule)
        .unwrap();
    // The loopback byte precedes the allow count and first rule's text length.
    for mode in [2, 255] {
        let mut invalid = bytes.clone();
        invalid[start - 9] = mode;
        let error = SnapshotKey::from_bytes(&invalid).unwrap_err();
        assert!(error.message().contains("host-loopback mode"), "{error}");
    }
}

/// The conformance vectors of version 1 of the canonical encoding of keys.
const VECTORS: &str = include_str!("../../../../tests/vectors/snapshot-key-v1.txt");

/// The versions of the contracts that the vectors hold.
const VECTOR_CONTRACTS: Contracts = Contracts {
    snapshot: 6,
    device_state: 1,
    time: 1,
    activation: 1,
};

/// Returns each vector of `kind`: its name, its bytes, and its values.
fn vectors(kind: &str) -> Vec<(&'static str, Vec<u8>, Vec<&'static str>)> {
    VECTORS
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split('|');
            (fields.next() == Some(kind)).then(|| {
                let name = fields.next().expect("a vector has a name");
                let hex = fields.next().expect("a vector has bytes");
                let bytes = (0..hex.len())
                    .step_by(2)
                    .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
                    .collect();
                (name, bytes, fields.collect())
            })
        })
        .collect()
}

/// Returns the context of the capture that the vectors call `name`, with the runtime that they
/// hold.
fn vector_context(name: &str) -> CaptureContext {
    let mut context = if name == "NETWORK" {
        let mut context = network_context();
        context.capture.invariants = Invariants::new()
            .with("isolation.seccomp", "strict")
            .unwrap()
            .with("limits.pids", "512")
            .unwrap();
        context
    } else {
        support::context()
    };
    context.runtime = RuntimeIdentity::new(
        artifact('a'),
        artifact('b'),
        artifact('c'),
        CompatibilityIdentity::new("nvx-boot-v3+nvxs-v1+nvx-microvm-v2-control-v2").unwrap(),
    );
    context
}

/// Returns the manifest of the capture that the vectors call `name`, as microVM ABI 2 captured it:
/// every virtio device but the NIC also offered access-platform (bit 33), each console also
/// offered its size (bit 0), each virtio device interrupted on an ISA IRQ, which its discovery
/// token named, and the digest of the NIC's policy had encoding version 4.
fn vector_spec(name: &str) -> ManifestSpec {
    let mut spec = match name {
        "TEMPLATE" => ManifestSpec::template(),
        "NETWORK" => ManifestSpec::with_network(),
        "HOST_PROFILE" => {
            let mut spec = ManifestSpec::template();
            spec.cpu().id = "intel.host.v1".to_owned();
            spec
        }
        _ => panic!("no capture is named {name}"),
    };
    if let Some(network) = &mut spec.contract().network {
        network.policy_encoding_version = 4;
    }
    // Each virtio device's MMIO base, interrupt in ABI 3, and ISA IRQ in ABI 2, on KVM.
    const ISA_IRQS: [(u64, u32, u32); 6] = [
        (0xd000_0000, 16, 10),
        (0xd000_1000, 17, 6),
        (0xd000_2000, 18, 7),
        (0xd000_3000, 19, 4),
        (0xd000_6000, 22, 11),
        (0xd000_7000, 23, 3),
    ];
    let contract = spec.contract();
    for device in &mut contract.devices {
        if device.transport == "virtio-mmio" {
            if device.kind != "virtio-net" {
                device.feature_banks[1] |= 1 << (33 - 32);
                if device.kind.ends_with("console") {
                    device.feature_banks[0] |= 1;
                }
            }
            let (base, irq, isa_irq) = ISA_IRQS
                .into_iter()
                .find(|(base, ..)| device.ranges[0].1 == *base)
                .expect("a virtio device has a fixed slot");
            assert_eq!(device.irq, Some(irq), "{base:#x}");
            device.irq = Some(isa_irq);
            contract.command_line = contract.command_line.replacen(
                &format!("virtio_mmio.device=0x1000@{base:#x}:{irq}"),
                &format!("virtio_mmio.device=0x1000@{base:#x}:{isa_irq}"),
                1,
            );
        }
    }
    spec
}

#[test]
fn the_conformance_vectors_decode_and_encode() {
    let keys = vectors("KEY");
    let names: Vec<&str> = keys.iter().map(|(name, ..)| *name).collect();
    assert_eq!(names, ["TEMPLATE", "NETWORK", "HOST_PROFILE", "MINIMAL"]);
    for (name, bytes, values) in keys {
        let key = SnapshotKey::from_bytes(&bytes).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(key.to_bytes(), bytes, "{name}");
        assert_eq!(values, [key.identity().to_string()], "{name}");
        if name != "MINIMAL" {
            // The key that this crate derives from the capture is the vector's, but for the
            // versions of the contracts, which are this crate's.
            let derived =
                SnapshotKey::from_capture(&vector_context(name), &manifest(&vector_spec(name)))
                    .unwrap_or_else(|error| panic!("{name}: {error}"));
            let derived = SnapshotKey {
                contracts: VECTOR_CONTRACTS,
                ..derived
            };
            assert_eq!(derived, key, "{name}");
        }
    }
    let versions = vectors("INVALID_KEY_VERSION");
    assert_eq!(versions.len(), 3);
    for (name, bytes, _) in versions {
        let error = SnapshotKey::from_bytes(&bytes).expect_err(name);
        assert_eq!(
            error.code(),
            ErrorCode::FormatUnsupported,
            "{name}: {error}"
        );
    }
    let invalid = vectors("INVALID_KEY");
    assert_eq!(invalid.len(), 23);
    for (name, bytes, _) in invalid {
        let error = SnapshotKey::from_bytes(&bytes).expect_err(name);
        assert_eq!(error.code(), ErrorCode::Io, "{name}: {error}");
    }
}
