//! Offline admission and inspection of a fixed-shape, tierless blockless continuation.
//!
//! Admission uses the reviewed fixed TAP and retired filesystem-slot contracts.

use super::*;
use crate::host::config::{ConsoleAttachment, MEMORY_BLOCK_MIB, RootConfig, VmConfig};
use crate::host::filesystem::{FilesystemConfig, Owner};
use crate::host::network::TapConfig;
use crate::host::runtime::{Runtime, RuntimeIdentity};
use crate::protocol::view::MachineIdMode;
use serde::{Deserialize, Serialize};

/// A path- and handle-free admission record for a fixed-shape blockless launch.
///
/// This is an explicit, offline opt-in, separate from platform templates and layered workload
/// captures. It changes neither [`crate::host::config::Boot`] nor ordinary cold launches.
/// Caller-staged identities, resource growth, managed NICs and active host shares are not portable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlocklessCaptureContext {
    /// Fixed processors online at launch.
    processors: u32,
    /// Fixed RAM in bytes.
    memory: u64,
    /// Published runtime and guest-contract identities, without artifact paths.
    runtime: RuntimeIdentity,
    /// The launch's backend.
    hypervisor: Hypervisor,
    /// Explicit requested CPU profile.
    cpu_profile: String,
    /// SDK-rendered cold tokens that the effective command line must retain.
    command_line: String,
    /// Caller-attested single-queue TAP identity, without its descriptor.
    tap: Option<TapConfig>,
    /// Whether launch attaches a carrier that still requires retirement.
    carrier: bool,
}

impl BlocklessCaptureContext {
    /// Checks and records an eligible cold configuration without opening a path or descriptor.
    ///
    /// The memory is fixed, in multiples of 128 MiB, and the CPU profile must be explicit.
    /// Runtime artifact identities must be published SHA-256 identities; no artifact is hashed.
    /// A carrier, when present, is the read-only, VMM-owned `rootfs` aggregate at
    /// `/run/nvx/shares`. Admission does not assert that it has been unmounted or retired.
    pub fn at_launch(config: &VmConfig, runtime: &Runtime, tap: Option<TapConfig>) -> Result<Self> {
        config.check_command_line()?;
        if config.root != RootConfig::Blockless {
            return Err(Error::unsupported(
                "blockless capture requires a blockless root",
            ));
        }
        let boot = config.boot.as_ref().ok_or_else(|| {
            Error::unsupported("blockless capture admission requires a cold launch")
        })?;
        if boot.capture.is_some() {
            return Err(Error::unsupported(
                "blockless capture cannot reuse a platform or layered capture",
            ));
        }
        if boot.memory_capacity_mib.is_some() {
            return Err(Error::unsupported(
                "blockless capture refuses reserved growth capacity",
            ));
        }
        if crate::protocol::cmdline::parameters(boot.command_line.as_bytes())
            .any(|parameter| parameter.is_named("maxcpus") || parameter.is_named("mem"))
        {
            return Err(Error::unsupported(
                "blockless capture refuses caller resource overrides",
            ));
        }
        if config.view.machine_id != MachineIdMode::Image {
            return Err(Error::unsupported(
                "blockless capture requires image machine identity",
            ));
        }
        if !config.memory_mib.is_multiple_of(MEMORY_BLOCK_MIB) {
            return Err(Error::unsupported(
                "blockless capture requires fixed memory in multiples of 128 MiB",
            ));
        }
        let memory = config.memory_mib.checked_mul(1024 * 1024).ok_or_else(|| {
            Error::unsupported("blockless capture memory is not representable in bytes")
        })?;
        if config.network.is_some() {
            return Err(Error::unsupported(
                "blockless capture does not admit a managed network profile",
            ));
        }
        if config.console != ConsoleAttachment::Listener {
            return Err(Error::unsupported(
                "blockless capture requires a drained console listener",
            ));
        }
        if runtime.hypervisor != Hypervisor::Kvm {
            return Err(Error::unsupported(
                "blockless capture admission requires KVM",
            ));
        }
        let cpu_profile = runtime.cpu_profile.as_deref().ok_or_else(|| {
            Error::unsupported("blockless capture requires an explicit CPU profile")
        })?;
        if cpu_profile != "host" && parse_profile_id(cpu_profile).is_none() {
            return Err(Error::unsupported(
                "blockless capture CPU profile is not explicit",
            ));
        }
        for identity in [
            &runtime.identity.openvmm,
            &runtime.identity.kernel,
            &runtime.identity.initramfs,
        ] {
            let digest = identity.as_str().strip_prefix("sha256:").ok_or_else(|| {
                Error::unsupported("blockless capture requires published runtime digests")
            })?;
            crate::host::runtime::ArtifactIdentity::sha256(digest)?;
        }
        let carrier = match &config.filesystem {
            None => false,
            Some(FilesystemConfig::GuestAggregate(export))
                if export.guest_target == "/run/nvx/shares"
                    && export.owner == Owner::Vmm
                    && export.children.len() == 1
                    && export.children[0].name == "rootfs"
                    && !export.children[0].file
                    && !export.children[0].writable =>
            {
                true
            }
            Some(_) => {
                return Err(Error::unsupported(
                    "blockless capture admits only the read-only rootfs carrier inventory",
                ));
            }
        };
        Ok(Self {
            processors: config.processors,
            memory,
            runtime: runtime.identity.clone(),
            hypervisor: runtime.hypervisor,
            cpu_profile: cpu_profile.to_owned(),
            command_line: config.kernel_command_line()?,
            tap,
            carrier,
        })
    }

    /// Checks metadata against its launch and exact caller-recorded effective CPU and command line.
    ///
    /// `cpu_digest` and `effective_command_line` come from the launcher's resolved profile and
    /// rendering, not a destination's guesses. The manifest does not authenticate runtime files;
    /// the separately recorded runtime identity must equal this launch's. This reads no RAM.
    /// A carrier must have retired; a TAP must retain its exact captured guest MAC.
    pub fn check_manifest(
        &self,
        manifest: &BlocklessSnapshotManifest,
        runtime: &RuntimeIdentity,
        cpu_digest: [u8; 32],
        effective_command_line: &str,
    ) -> Result<()> {
        if self.tap != manifest.tap {
            return Err(Error::unsupported(
                "blockless capture TAP presence or MAC differs from its launch",
            ));
        }
        if &self.runtime != runtime
            || self.hypervisor != manifest.hypervisor
            || !super::super::key::cpu_profile_matches(&manifest.cpu, &self.cpu_profile)
            || manifest.cpu.digest != cpu_digest
        {
            return Err(Error::unsupported(
                "blockless capture runtime or CPU identity differs",
            ));
        }
        if self.processors != manifest.processors || self.memory != manifest.memory {
            return Err(Error::unsupported(
                "blockless capture shape differs from its launch",
            ));
        }
        if manifest.command_line != effective_command_line {
            return Err(Error::unsupported(
                "blockless capture effective command line differs",
            ));
        }
        let expected: Vec<_> = self.command_line.split_ascii_whitespace().collect();
        let effective: Vec<_> = effective_command_line.split_ascii_whitespace().collect();
        if expected.is_empty()
            || effective
                .windows(expected.len())
                .filter(|tokens| *tokens == expected)
                .count()
                != 1
        {
            return Err(Error::unsupported(
                "blockless capture command line lacks its launch tokens",
            ));
        }
        Ok(())
    }

    /// Whether this eligible launch must opt into aggregate retirement.
    pub(in crate::host) fn retires_carrier(&self) -> bool {
        self.carrier
    }

    /// The path-free runtime used at launch.
    pub(in crate::host) fn runtime(&self) -> &RuntimeIdentity {
        &self.runtime
    }
}

/// Strict offline metadata for the existing tierless, disk-free snapshot format.
///
/// No placeholder disk, tier, clone policy or activation capacity is synthesized. An attached
/// active filesystem or host-dependent attachment is refused. This value cannot be passed to
/// the existing platform or layered restore APIs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlocklessSnapshotManifest {
    /// Fixed captured processors.
    processors: u32,
    /// RAM and its artifact length, in bytes.
    memory: u64,
    /// Declared saved-state length.
    state_len: u64,
    /// Capturing backend.
    hypervisor: Hypervisor,
    /// Checked effective CPU profile and CPUID.
    cpu: CpuProfile,
    /// The captured effective command line.
    command_line: String,
    /// The capture's time ABI and anchor.
    time: TimeContract,
    /// Fixed portable guest NIC identity, never its source descriptor.
    tap: Option<TapConfig>,
}

impl BlocklessSnapshotManifest {
    /// Decodes the bounded, strict existing wire format without reading any artifact body.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let description = "the blockless snapshot manifest";
        let raw = decode_described(bytes, description, "a blockless continuation")?;
        Self::from_raw(raw)
            .map_err(|problem| problem.into_error(description, "a blockless continuation"))
    }

    /// Returns the exact, fixed artifact inventory; no caller path is accepted.
    pub fn artifacts(&self) -> [SnapshotArtifact; 3] {
        [
            SnapshotArtifact {
                name: MANIFEST_NAME,
                length: None,
            },
            SnapshotArtifact {
                name: "memory.bin",
                length: Some(self.memory),
            },
            SnapshotArtifact {
                name: "state.bin",
                length: Some(self.state_len),
            },
        ]
    }

    /// Returns the capture's checked time contract for offline eligibility checks.
    pub fn time(&self) -> &TimeContract {
        &self.time
    }

    /// The captured single-queue TAP identity, if present.
    pub fn tap(&self) -> Option<TapConfig> {
        self.tap
    }

    /// Checks destination settings without admitting any source host mount or cold fallback.
    pub(in crate::host) fn accepts(&self, config: &VmConfig, runtime: &Runtime) -> Result<()> {
        config.check()?;
        if config.boot.is_some()
            || config.root != RootConfig::Blockless
            || config.filesystem.is_some()
            || config.network.is_some()
            || config.console != ConsoleAttachment::Listener
            || config.view.machine_id != MachineIdMode::Image
            || config.processors != self.processors
            || config.memory_mib.checked_mul(1024 * 1024) != Some(self.memory)
            || runtime.hypervisor != self.hypervisor
            || runtime
                .cpu_profile
                .as_deref()
                .is_none_or(|profile| !super::super::key::cpu_profile_matches(&self.cpu, profile))
        {
            return Err(Error::unsupported(
                "blockless restore requires the captured fixed shape and CPU, image identity, \
                 a fresh console, no Boot, managed NIC or host directory",
            ));
        }
        Ok(())
    }

    /// Checks the disk-free fixed-shape contract after strict wire decoding.
    fn from_raw(raw: RawManifest) -> Result<Self, Problem> {
        check_header(&raw)?;
        let (seconds, nanos) = raw.created_at;
        if seconds < 0
            || !(0..NANOS_PER_SECOND).contains(&nanos)
            || SystemTime::UNIX_EPOCH
                .checked_add(Duration::new(seconds.unsigned_abs(), nanos.unsigned_abs()))
                .is_none()
        {
            return Err(invalid(
                "blockless continuation has an invalid creation time",
            ));
        }
        if !raw.tier.is_empty() || !raw.restore_policy.is_empty() || raw.consumed_sections != 0 {
            return Err(invalid(
                "blockless continuation must be tierless without clone policy",
            ));
        }
        if !PROCESSOR_COUNTS.contains(&raw.vp_count)
            || raw.memory_size == 0
            || !raw
                .memory_size
                .is_multiple_of(MEMORY_BLOCK_MIB * 1024 * 1024)
        {
            return Err(invalid(
                "blockless continuation has an incompatible fixed shape",
            ));
        }
        let contract = raw
            .contract
            .ok_or_else(|| invalid("has no machine contract"))?;
        if contract.machine_profile != MACHINE_PROFILE
            || contract.abi_version != MICROVM_ABI_VERSION
            || contract.boot_layout_version != BOOT_LAYOUT_VERSION
        {
            return Err(Problem::Format(
                "has another microVM machine contract".to_owned(),
            ));
        }
        if !contract.blocks.is_empty()
            || contract
                .devices
                .iter()
                .any(|(device, _)| device.kind == "virtio-blk")
        {
            return Err(invalid(
                "blockless continuation must contain no block devices",
            ));
        }
        if contract.filesystem || contract.filesystem_slot_version != FILESYSTEM_SLOT_VERSION {
            return Err(invalid(
                "blockless continuation requires a retired dormant filesystem slot",
            ));
        }
        let tap = contract.network.as_ref().map(check_tap).transpose()?;
        if contract.expansion_version != 0
            || contract.memory_capacity != 0
            || contract.memory_block_size != 0
            || !contract.expansion_ranges.is_empty()
            || contract.boot_online_vp_count != 0
        {
            return Err(invalid(
                "blockless continuation must not reserve activation capacity",
            ));
        }
        let hypervisor = contract
            .source_hypervisor
            .parse::<Hypervisor>()
            .map_err(|_| invalid("has an unknown hypervisor"))?;
        if hypervisor != Hypervisor::Kvm {
            return Err(invalid("blockless continuation requires KVM"));
        }
        let cpu = check_cpu_profile(contract.cpu_profile)?;
        if !is_profile_word(&cpu.vendor)
            || !is_profile_word(&cpu.generation)
            || cpu.effective_cpuid.is_empty()
            || !cpu.effective_cpuid.len().is_multiple_of(CPUID_ENTRY_LEN)
            || cpu.effective_cpuid.len() > MAX_CPUID_ENTRIES * CPUID_ENTRY_LEN
            || contract.topology.apic_ids.len() != raw.vp_count as usize
            || contract
                .topology
                .sockets
                .checked_mul(contract.topology.dies_per_socket)
                .and_then(|count| count.checked_mul(contract.topology.cores_per_die))
                .and_then(|count| count.checked_mul(contract.topology.threads_per_core))
                != Some(raw.vp_count)
            || contract
                .topology
                .apic_ids
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != raw.vp_count as usize
        {
            return Err(invalid(
                "blockless continuation has an invalid CPU contract",
            ));
        }
        let time = check_time(contract.time)?;
        if time.tsc_frequency_hz == 0 || time.apic_frequency_hz == 0 {
            return Err(invalid("blockless continuation declares no clock rates"));
        }
        let mut offset = 0_u64;
        let mut ranges = Vec::new();
        for (start, length, file_offset) in contract.memory_ranges {
            if file_offset != offset {
                return Err(invalid(
                    "memory ranges do not fill the memory file in order",
                ));
            }
            offset = offset
                .checked_add(length)
                .ok_or_else(|| invalid("memory ranges overflow"))?;
            ranges.push(MemoryRange { start, length });
        }
        let memory = Memory {
            boot: raw.memory_size,
            capacity: raw.memory_size,
            block_size: 1,
            ranges,
            expansion: Vec::new(),
        };
        if let Some(problem) = memory.problem() {
            return Err(invalid(problem));
        }
        if contract.command_line.len() > MAX_COMMAND_LINE_LEN
            || contract.command_line.as_bytes().contains(&0)
            || contract.command_line_digest != Sha256::digest(&contract.command_line).as_slice()
            || crate::protocol::cmdline::parameters(contract.command_line.as_bytes())
                .any(|parameter| parameter.is_named("nvx_snapshot_tier"))
        {
            return Err(invalid(
                "blockless continuation has an invalid effective command line",
            ));
        }
        if crate::protocol::root::RootLayout::parse(contract.command_line.as_bytes())
            .map_err(|error| invalid(error.to_string()))?
            .is_some()
            || crate::protocol::view::parse(contract.command_line.as_bytes())
                .map_err(|error| invalid(error.to_string()))?
                .is_none_or(|view| view.machine_id != MachineIdMode::Image)
            || crate::protocol::cmdline::parameters(contract.command_line.as_bytes())
                .any(|parameter| parameter.is_named("maxcpus") || parameter.is_named("mem"))
        {
            return Err(invalid(
                "blockless continuation has incompatible root, identity or resource tokens",
            ));
        }
        if tap.is_some()
            && (contract
                .command_line
                .split_ascii_whitespace()
                .filter(|token| *token == "virtio_mmio.device=0x1000@0xd0000000:16")
                .count()
                != 1
                || crate::protocol::cmdline::parameters(contract.command_line.as_bytes()).any(
                    |parameter| {
                        [
                            "virtnet_ip",
                            "virtnet_mask",
                            "virtnet_gw",
                            "virtnet_dns",
                            "virtnet_ip6",
                            "virtnet_gw6",
                            "virtnet_ingress",
                        ]
                        .iter()
                        .any(|name| parameter.is_named(name))
                    },
                ))
        {
            return Err(invalid(
                "blockless TAP has incompatible discovery or NAT bootstrap tokens",
            ));
        }
        let devices = check_order(contract.devices)?;
        if devices.is_empty() || contract.interrupt_mode.is_empty() {
            return Err(invalid(
                "blockless continuation has no device or interrupt contract",
            ));
        }
        for (index, device) in devices.iter().enumerate() {
            if let Some(problem) = device.problem() {
                return Err(invalid(problem));
            }
            if devices[..index]
                .iter()
                .any(|other| other.stable_id == device.stable_id)
            {
                return Err(invalid("blockless continuation has duplicate device IDs"));
            }
            let kind = match device.stable_id.as_str() {
                "partition" => Some("partition"),
                "vmtime" => Some("clock"),
                "pic" => Some("pic"),
                "ioapic" => Some("ioapic"),
                "lapic" => Some("lapic"),
                "pit" => Some("pit"),
                "rtc" => Some("rtc"),
                "microvm-portb" => Some("portb"),
                "microvm-shutdown" => Some("shutdown"),
                "microvm-snapshot-request" => Some("snapshot-request"),
                "fs:microvm0" => Some("virtio-fs"),
                "console:microvm-virtio0" => Some("virtio-console"),
                "console:microvm-control0" => Some("virtio-control-console"),
                "net:microvm0" if tap.is_some() => Some("virtio-net"),
                _ if device.stable_id.strip_prefix("vp").is_some_and(|number| {
                    number
                        .parse::<u32>()
                        .is_ok_and(|index| index < raw.vp_count && number == index.to_string())
                }) =>
                {
                    Some("vcpu")
                }
                _ => None,
            };
            if kind != Some(device.kind.as_str()) {
                return Err(invalid(
                    "blockless continuation has an unsupported device inventory",
                ));
            }
            if device.stable_id == "net:microvm0"
                && (device.queue_count != 2
                    || device.queue_max_sizes != [256, 256]
                    || device.state_unit != "virtio-net-3489660928"
                    || device.transport != "virtio-mmio"
                    || device.feature_banks != [0x20, 1]
                    || device.irq != Some(16)
                    || device.ranges
                        != [DeviceRange {
                            space: AddressSpace::Mmio,
                            start: 0xd000_0000,
                            length: 0x1000,
                        }])
            {
                return Err(invalid("blockless TAP requires one captured queue pair"));
            }
        }
        if [
            "partition",
            "vp0",
            "vmtime",
            "pic",
            "ioapic",
            "lapic",
            "pit",
            "rtc",
            "microvm-portb",
            "microvm-shutdown",
            "microvm-snapshot-request",
            "fs:microvm0",
            "console:microvm-virtio0",
            "console:microvm-control0",
        ]
        .iter()
        .any(|required| !devices.iter().any(|device| device.stable_id == *required))
        {
            return Err(invalid(
                "blockless continuation lacks its fixed device inventory",
            ));
        }
        if tap.is_some()
            != devices
                .iter()
                .any(|device| device.stable_id == "net:microvm0")
        {
            return Err(invalid("blockless TAP device inventory differs"));
        }
        let units: std::collections::BTreeSet<_> =
            contract.state_units.iter().map(String::as_str).collect();
        if units.is_empty()
            || contract.state_units.len() > MAX_STATE_UNITS
            || contract.state_units.len() != units.len()
            || devices
                .iter()
                .any(|device| !units.contains(device.state_unit.as_str()))
        {
            return Err(invalid(
                "blockless continuation state-unit inventory must be nonempty, bounded, \
                 unique and contain every device unit",
            ));
        }
        let mut expected = Vec::new();
        if tap.is_some() {
            expected.push("net:microvm0");
        }
        expected.extend(["console:microvm-virtio0", "console:microvm-control0"]);
        if contract
            .attachments
            .iter()
            .map(|attachment| attachment.stable_id.as_str())
            .collect::<Vec<_>>()
            != expected
        {
            return Err(invalid(
                "blockless continuation has incompatible host-attachment inventory",
            ));
        }
        for attachment in contract.attachments {
            if attachment.stable_id == "net:microvm0" {
                if attachment.kind != "virtio-net"
                    || !attachment.required
                    || attachment.reconnect_policy != "require-inherited-attachment"
                    || attachment.identity_kind != "tap-fd"
                    || attachment.identity != b"linux-tap-vnet-hdr-1q"
                    || attachment.length != 0
                    || attachment.reconnect_timeout_ms != 0
                    || attachment.is_filesystem
                {
                    return Err(invalid(
                        "blockless TAP contains a host-dependent attachment",
                    ));
                }
                continue;
            }
            let valid = match attachment.stable_id.as_str() {
                "console:microvm-virtio0" => {
                    attachment.kind == "virtio-console"
                        && attachment.reconnect_policy == "recreate-listener"
                }
                "console:microvm-control0" => {
                    attachment.kind == "virtio-control-console"
                        && attachment.reconnect_policy == "broker-authenticated-listener"
                }
                _ => false,
            };
            if !valid
                || attachment.is_filesystem
                || attachment.required
                || attachment.identity_kind != "unix-socket"
                || attachment.length != 0
                || attachment.reconnect_timeout_ms != 0
            {
                return Err(invalid(
                    "blockless continuation has an incompatible host attachment",
                ));
            }
            if !devices
                .iter()
                .any(|device| device.stable_id == attachment.stable_id)
            {
                return Err(invalid("blockless attachment has no matching device"));
            }
        }
        Ok(Self {
            processors: raw.vp_count,
            memory: raw.memory_size,
            state_len: raw.state_size,
            hypervisor,
            cpu,
            command_line: contract.command_line,
            time,
            tap,
        })
    }
}

/// Matches the reviewed device's descriptor-free TAP identity, with no addressing or policy.
fn check_tap(network: &RawNetwork) -> Result<TapConfig, Problem> {
    let bytes: [u8; 6] = network
        .guest_mac
        .as_slice()
        .try_into()
        .map_err(|_| invalid("blockless TAP MAC must contain six bytes"))?;
    if network.profile != "tap"
        || bytes == [0; 6]
        || bytes[0] & 1 != 0
        || network.ipv4 != 0
        || network.prefix_length != 0
        || network.gateway != 0
        || !network.gateway_mac.is_empty()
        || !network.policy_mode.is_empty()
        || !network.policy_digest.is_empty()
        || network.policy_required
        || network.policy_encoding_version != 0
        || !network.ipv6.is_empty()
        || network.ipv6_prefix_length != 0
        || !network.ipv6_gateway.is_empty()
    {
        return Err(invalid(
            "blockless TAP contains unsupported addressing or policy",
        ));
    }
    Ok(TapConfig {
        mac: crate::net::MacAddress::new(bytes).map_err(invalid)?,
    })
}

#[cfg(test)]
pub(in crate::host) mod tests;
