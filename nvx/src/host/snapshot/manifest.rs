//! The strict tiered manifest of a snapshot, which [`SnapshotManifest::read`] reads.
//!
//! OpenVMM writes `manifest.bin` into the directory of a snapshot that it publishes: one message
//! of the protobuf wire format, as its `mesh` encodes `openvmm.snapshot.SnapshotManifest`, of at
//! most [`MAX_MANIFEST_LEN`] bytes. It describes the machine that the snapshot restores, its time
//! contract and CPU profile, its sandbox blocks, the host attachments that a restore reconnects,
//! and the lengths of its artifacts. Restore treats it as authoritative, and so does a template's
//! [compatibility key](super::SnapshotKey), which projects its machine. [`SnapshotManifest`]
//! describes what the reader refuses.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use super::wire::{self, Field, Message, WireError};
use super::{RestorePolicy, ScratchRestoreMode, SnapshotDisks, SnapshotTier, StorageGenerationId};
use crate::error::{Error, ErrorCode, Result};
use crate::host::platform;
use crate::host::process::BootId;
use crate::host::runtime::Hypervisor;
pub use crate::host::sandbox::geometry::BlockGeometry;
use crate::net::GUEST_PREFIX_LENGTHS;

#[cfg(target_os = "linux")]
pub(super) mod blockless;
mod resources;

use resources::{
    check_order, decode_attachment, decode_device, decode_expansion_range, decode_memory_range,
    decode_topology,
};

/// Name of the manifest in a snapshot's directory.
pub const MANIFEST_NAME: &str = "manifest.bin";

/// Longest manifest that [`SnapshotManifest::read`] reads, in bytes: 1 MiB, the limit of
/// OpenVMM's own reader.
pub const MAX_MANIFEST_LEN: u64 = 1024 * 1024;

/// Version of OpenVMM's snapshot format that this decoder reads: the manifest of a capture, and
/// the artifacts that it describes. It must match `MANIFEST_VERSION` in OpenVMM's
/// `openvmm/openvmm_helpers/src/snapshot.rs`, which the ignored test `tests/openvmm_vectors.rs`
/// checks.
pub(super) const FORMAT_VERSION: u64 = 2;

/// The magic that identifies a manifest of version 2 of OpenVMM's snapshot format.
const FORMAT_MAGIC: &[u8] = b"OPENVMM_SNAPSHOT_V2\0";

/// Version of OpenVMM's microVM ABI that this decoder reads: the machine, its devices, and their
/// addresses, through which OpenVMM boots the guest and saves its state.
///
/// Version 1 of OpenVMM's v4 microVM offers no device `VIRTIO_F_ACCESS_PLATFORM` and no console
/// `VIRTIO_CONSOLE_F_SIZE`, and gives each virtio device an IOAPIC input of its own past the ISA
/// IRQs. The decoder refuses the snapshot of an earlier OpenVMM by its
/// [snapshot format](FORMAT_VERSION).
pub(crate) const MICROVM_ABI_VERSION: u32 = 1;

/// Version of OpenVMM's time ABI that this decoder reads: the guest's clocks and timers, and their
/// repair after a restore. It must match `TIME_ABI_VERSION` in OpenVMM's
/// `vmm_core/virt/src/time_abi/mod.rs`, which the ignored test `tests/openvmm_vectors.rs` checks.
///
/// Version 1 pairs each time sample's host UTC with the guest TSC on the host, and publishes the
/// host's clock correction with it, which the guest applies instead of estimating it.
pub(crate) const TIME_ABI_VERSION: u32 = 1;

/// The type of the root of a snapshot's saved state.
const SAVED_STATE_ROOT_TYPE: &str = "openvmm.SavedState";

/// The only architecture of a microVM.
const ARCHITECTURE: &str = "x86_64";

/// The page size of a microVM, in bytes.
const PAGE_SIZE: u32 = 4096;

/// The machine profile of a microVM.
const MACHINE_PROFILE: &str = "microvm";

/// Version of the boot layout of a microVM: OpenVMM's Linux-direct boot structures.
const BOOT_LAYOUT_VERSION: u32 = 1;

/// Version of the dormant filesystem slot of a microVM.
pub(super) const FILESYSTEM_SLOT_VERSION: u32 = 1;

/// Version of the restore-time memory expansion of a microVM.
const MEMORY_EXPANSION_VERSION: u32 = 1;

/// The configuration sections that a platform capture consumed.
const CONSUMED_INVARIANTS: u32 = 1;

/// Longest effective kernel command line of a microVM, in bytes, without its NUL.
pub(super) const MAX_COMMAND_LINE_LEN: usize = 2047;

/// Most memory ranges, or memory expansion ranges, of a machine.
pub(super) const MAX_MEMORY_RANGES: usize = 128;

/// Most devices of a machine.
pub(super) const MAX_DEVICES: usize = 64;

/// Most address ranges of one device.
pub(super) const MAX_DEVICE_RANGES: usize = 16;

/// Most feature banks, or queues, of one device.
pub(super) const MAX_DEVICE_WORDS: usize = 64;

/// Longest text of a machine other than its command line, such as a device ID, in bytes.
pub(super) const MAX_TEXT_LEN: usize = 256;

/// Most processors of a machine.
pub(super) const MAX_PROCESSORS: usize = 8;

/// Most sandbox blocks of a machine: one of each role of OpenVMM.
const MAX_BLOCKS: usize = 4;

/// Longest saved state of a snapshot, in bytes: 256 MiB, the limit of OpenVMM's restore.
pub(super) const MAX_STATE_LEN: u64 = 256 * 1024 * 1024;

/// Most names in a manifest's inventory of state units.
const MAX_STATE_UNITS: usize = 512;

/// Most host attachments in a manifest.
const MAX_ATTACHMENTS: usize = 64;

/// Longest identity of a host attachment, in bytes.
const MAX_ATTACHMENT_IDENTITY_LEN: usize = 4096;

/// Bytes of one entry of a CPU profile's effective CPUID record.
pub(super) const CPUID_ENTRY_LEN: usize = 44;

/// Most entries of a CPU profile's effective CPUID record.
pub(super) const MAX_CPUID_ENTRIES: usize = 1024;

pub(in crate::host) use crate::host::config::PROCESSOR_COUNTS;

/// Bytes of a SHA-256 digest.
const SHA256_LEN: usize = 32;

/// Bytes of a host or boot identity.
const HOST_IDENTITY_LEN: usize = 16;

/// Bytes of a snapshot ID, a GUID.
const SNAPSHOT_ID_LEN: usize = 16;

/// Bytes of an Ethernet MAC address, an IEEE 802 EUI-48.
const MAC_LEN: usize = 6;

/// Longest vendor or generation of a CPU profile ID, in bytes. OpenVMM bounds neither; NVX
/// bounds the words that a manifest and a key carry, well above those of any built-in profile.
const MAX_PROFILE_WORD_LEN: usize = 32;

/// Nanoseconds in a second.
const NANOS_PER_SECOND: i32 = 1_000_000_000;

/// The host clock from which a capture took its monotonic anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostClock {
    /// Linux's `CLOCK_BOOTTIME`, `linux-boottime` in a manifest.
    LinuxBoottime,
    /// Windows' interrupt time, in nanoseconds, `windows-interrupt-time` in a manifest.
    WindowsInterruptTime,
}

impl HostClock {
    /// Returns the clock's spelling in a manifest.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxBoottime => "linux-boottime",
            Self::WindowsInterruptTime => "windows-interrupt-time",
        }
    }

    /// Parses the spelling of a clock in a manifest.
    pub(in crate::host) fn parse(text: &str) -> Option<Self> {
        match text {
            "linux-boottime" => Some(Self::LinuxBoottime),
            "windows-interrupt-time" => Some(Self::WindowsInterruptTime),
            _ => None,
        }
    }
}

/// The complete time contract of a capture, retained by its manifest and snapshot key. Its
/// rates contribute to the key's compatibility identity; its capture anchor, host, boot and
/// lineage do not, so captures with different anchors can share that identity.
///
/// A restore uses the anchor to measure how long the capture has been down: on the same host
/// boot, by the host's monotonic clock, and otherwise by UTC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeContract {
    /// The declared TSC rate of the snapshot's lineage, in Hz.
    pub tsc_frequency_hz: u64,
    /// The tolerance of the TSC rate of a restoring host, in parts per million.
    pub tsc_tolerance_ppm: u32,
    /// The rate of the LAPIC timer, in Hz.
    pub apic_frequency_hz: u64,
    /// The TSC of the first virtual processor at the capture anchor.
    pub capture_tsc: u64,
    /// The host's UTC at the capture anchor, in nanoseconds since the Unix epoch.
    pub capture_utc_ns: u64,
    /// The host's monotonic time at the capture anchor, in nanoseconds, on
    /// [`host_clock`](Self::host_clock).
    pub capture_monotonic_ns: u64,
    /// The clock of [`capture_monotonic_ns`](Self::capture_monotonic_ns).
    pub host_clock: HostClock,
    /// The identity of the capturing host: its machine ID on Linux, and its machine GUID on
    /// Windows.
    pub host_id: [u8; 16],
    /// The boot of the capturing host, which a [`BootId`] of the same host compares with.
    pub boot_id: BootId,
    /// The time lineage counter: the generation counter of the captured VM process, which each
    /// restore of the snapshot increments.
    pub lineage: u32,
    /// The host's monotonic time from the cut of the saved VM time to the capture anchor, in
    /// nanoseconds, or `None` for zero, which the manifest's encoding omits.
    pub cut_to_anchor_ns: Option<u64>,
}

/// The CPU profile of a capture: its ID, `VENDOR.GENERATION.vREVISION`, the digest of its
/// canonical document, and the effective CPUID that the VM saw.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct CpuProfile {
    /// The vendor, such as `amd` or `intel`.
    pub(super) vendor: String,
    /// The generation, such as `genoa`, or `host` for a profile that a host derived.
    pub(super) generation: String,
    /// The revision.
    pub(super) revision: u32,
    /// The SHA-256 digest of the profile's canonical document.
    pub(super) digest: [u8; SHA256_LEN],
    /// The effective CPUID, as OpenVMM encodes it: entries of [`CPUID_ENTRY_LEN`] bytes.
    pub(super) effective_cpuid: Vec<u8>,
}

impl CpuProfile {
    /// Returns the profile's ID: `VENDOR.GENERATION.vREVISION`.
    pub(super) fn id(&self) -> String {
        format!("{}.{}.v{}", self.vendor, self.generation, self.revision)
    }
}

/// Returns whether `text` is one word of a CPU profile ID: 1 to [`MAX_PROFILE_WORD_LEN`]
/// lowercase ASCII letters, digits, or hyphens.
fn is_profile_word(text: &str) -> bool {
    (1..=MAX_PROFILE_WORD_LEN).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// Parses a CPU profile ID, `VENDOR.GENERATION.vREVISION`, whose revision is a positive decimal
/// number without leading zeros, into its vendor, generation, and revision.
pub(super) fn parse_profile_id(id: &str) -> Option<(String, String, u32)> {
    let mut words = id.split('.');
    let (vendor, generation, revision) = (words.next()?, words.next()?, words.next()?);
    let digits = revision.strip_prefix('v')?;
    if words.next().is_some()
        || !is_profile_word(vendor)
        || !is_profile_word(generation)
        || digits.is_empty()
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
        || digits.starts_with('0')
    {
        return None;
    }
    Some((
        vendor.to_owned(),
        generation.to_owned(),
        digits.parse().ok()?,
    ))
}

/// The declared rates of a capture's time contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Rates {
    /// The declared TSC rate, in Hz.
    pub(super) tsc_hz: u64,
    /// The rate of the LAPIC timer, in Hz.
    pub(super) apic_hz: u64,
    /// The rate policy: the tolerance of a restoring host's TSC rate, in parts per million.
    pub(super) tolerance_ppm: u32,
}

/// The processor topology of a machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(super) struct Topology {
    /// Sockets.
    pub(super) sockets: u32,
    /// Dies in each socket.
    pub(super) dies_per_socket: u32,
    /// Cores in each die.
    pub(super) cores_per_die: u32,
    /// Threads in each core.
    pub(super) threads_per_core: u32,
    /// The APIC ID of each processor.
    pub(super) apic_ids: Vec<u32>,
}

/// A range of guest-physical memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct MemoryRange {
    /// Its first guest-physical address.
    pub(super) start: u64,
    /// Its length, in bytes.
    pub(super) length: u64,
}

/// Returns the total length of `ranges`, unless a range is empty or ends beyond 2^64, or their
/// total does.
fn total_length(ranges: &[MemoryRange]) -> Option<u64> {
    ranges.iter().try_fold(0u64, |total, range| {
        if range.length == 0 {
            return None;
        }
        range.start.checked_add(range.length)?;
        total.checked_add(range.length)
    })
}

/// The memory of a machine: the RAM that it boots with, and the capacity to which a restore may
/// expand it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Memory {
    /// The RAM at boot, in bytes.
    pub(super) boot: u64,
    /// The RAM capacity, in bytes.
    pub(super) capacity: u64,
    /// The expansion block size, or 1 for a non-expanding workload contract.
    pub(super) block_size: u64,
    /// The ranges of the RAM at boot, in the order in which the memory file holds them.
    pub(super) ranges: Vec<MemoryRange>,
    /// The ranges that a restore may add, in their order.
    pub(super) expansion: Vec<MemoryRange>,
}

impl Memory {
    /// Explains why the memory is invalid, if it is.
    fn problem(&self) -> Option<String> {
        if self.ranges.is_empty()
            || self.ranges.len() > MAX_MEMORY_RANGES
            || total_length(&self.ranges) != Some(self.boot)
            || self.boot == 0
        {
            return Some(format!(
                "has {} bytes of RAM in {} ranges that do not hold it",
                self.boot,
                self.ranges.len()
            ));
        }
        if self.block_size == 0
            || self.capacity < self.boot
            || !self.boot.is_multiple_of(self.block_size)
            || !self.capacity.is_multiple_of(self.block_size)
        {
            return Some(format!(
                "has a RAM capacity of {} bytes in blocks of {} bytes for {} bytes of RAM",
                self.capacity, self.block_size, self.boot
            ));
        }
        if self.expansion.len() > MAX_MEMORY_RANGES
            || total_length(&self.expansion) != Some(self.capacity - self.boot)
        {
            return Some(
                "has memory expansion ranges that do not span its RAM capacity".to_owned(),
            );
        }
        None
    }
}

/// The address space of a device's range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum AddressSpace {
    /// Memory-mapped I/O, `mmio`.
    Mmio,
    /// Port I/O, `pmio`.
    Pmio,
}

impl AddressSpace {
    /// Returns the space's spelling in a manifest.
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Mmio => "mmio",
            Self::Pmio => "pmio",
        }
    }

    /// Parses the spelling of a space in a manifest.
    pub(super) fn parse(text: &str) -> Option<Self> {
        match text {
            "mmio" => Some(Self::Mmio),
            "pmio" => Some(Self::Pmio),
            _ => None,
        }
    }
}

/// An address range of a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct DeviceRange {
    /// Its address space.
    pub(super) space: AddressSpace,
    /// Its first address.
    pub(super) start: u64,
    /// Its length.
    pub(super) length: u64,
}

/// A guest-visible device of a machine, in the order of the machine's devices.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Device {
    /// Its stable ID, unique in the machine.
    pub(super) stable_id: String,
    /// Its kind, such as `virtio-blk`.
    pub(super) kind: String,
    /// The name of the unit of saved state that holds its state.
    pub(super) state_unit: String,
    /// Its transport, such as `virtio-mmio`, or empty for a platform device.
    pub(super) transport: String,
    /// Its address ranges.
    pub(super) ranges: Vec<DeviceRange>,
    /// Its interrupt, if it has one.
    pub(super) irq: Option<u32>,
    /// Its feature banks, 32 bits each.
    pub(super) feature_banks: Vec<u32>,
    /// Its queue count.
    pub(super) queue_count: u32,
    /// The largest size of each of its queues.
    pub(super) queue_max_sizes: Vec<u32>,
}

impl Device {
    /// Explains why the device is invalid, if it is.
    fn problem(&self) -> Option<String> {
        let texts = [&self.stable_id, &self.kind, &self.state_unit];
        if texts
            .into_iter()
            .chain([&self.transport])
            .any(|text| text.len() > MAX_TEXT_LEN)
            || texts.into_iter().any(String::is_empty)
        {
            return Some(format!(
                "has a device without an ID, a kind, or a state unit, or with one of more than \
                 {MAX_TEXT_LEN} bytes: {:?}",
                self.stable_id
            ));
        }
        if self.ranges.len() > MAX_DEVICE_RANGES
            || self.feature_banks.len() > MAX_DEVICE_WORDS
            || self.queue_max_sizes.len() > MAX_DEVICE_WORDS
        {
            return Some(format!(
                "has the device {:?} with more than {MAX_DEVICE_RANGES} ranges, or more than \
                 {MAX_DEVICE_WORDS} feature banks or queues",
                self.stable_id
            ));
        }
        None
    }
}

/// How a machine's virtio devices deliver their interrupts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Interrupts {
    /// The delivery mode, such as `edge-shared-status`.
    pub(super) mode: String,
    /// The guest-physical address of the shared interrupt-status page, or 0 without one.
    pub(super) status_page_start: u64,
    /// The length of the shared interrupt-status page, or 0 without one.
    pub(super) status_page_length: u64,
}

/// The IPv6 identity of a machine's fixed NIC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Ipv6Identity {
    /// The guest's address.
    pub(super) address: Ipv6Addr,
    /// The prefix length of the guest's network.
    pub(super) prefix_length: u8,
    /// The gateway's address.
    pub(super) gateway: Ipv6Addr,
}

/// The identity of the network policy that OpenVMM enforces on a machine's fixed NIC.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct PolicyIdentity {
    /// The policy's mode, as OpenVMM names it.
    pub(super) mode: String,
    /// The SHA-256 digest of the policy's canonical encoding, which OpenVMM computed.
    pub(super) digest: [u8; SHA256_LEN],
    /// Whether the policy is enforced.
    pub(super) required: bool,
    /// The version of the policy's canonical encoding, which 0 records for version 1.
    pub(super) encoding_version: u32,
}

/// The fixed NIC of a machine, and the network policy that OpenVMM enforces on it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Nic {
    /// Its network profile, such as `portable`.
    pub(super) profile: String,
    /// The guest's MAC address.
    pub(super) guest_mac: [u8; MAC_LEN],
    /// The gateway's MAC address.
    pub(super) gateway_mac: [u8; MAC_LEN],
    /// The guest's IPv4 address.
    pub(super) ipv4: Ipv4Addr,
    /// The prefix length of the guest's IPv4 network.
    pub(super) prefix_length: u8,
    /// The gateway's IPv4 address.
    pub(super) gateway: Ipv4Addr,
    /// The guest's IPv6 identity, if it has one.
    pub(super) ipv6: Option<Ipv6Identity>,
    /// The network policy.
    pub(super) policy: PolicyIdentity,
}

impl Nic {
    /// Explains why the NIC is invalid, if it is.
    fn problem(&self) -> Option<String> {
        if [&self.profile, &self.policy.mode]
            .into_iter()
            .any(|text| text.is_empty() || text.len() > MAX_TEXT_LEN)
        {
            return Some("has a NIC without a network profile or a policy mode".to_owned());
        }
        if !GUEST_PREFIX_LENGTHS.contains(&self.prefix_length)
            || self
                .ipv6
                .is_some_and(|ipv6| !(1..=128).contains(&ipv6.prefix_length))
        {
            return Some("has a NIC with an invalid prefix length".to_owned());
        }
        None
    }
}

/// The machine of a template's capture, as its manifest describes it: what its key projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Machine {
    /// The backend that captured it.
    pub(super) hypervisor: Hypervisor,
    /// The CPU profile.
    pub(super) cpu: CpuProfile,
    /// The processor topology.
    pub(super) topology: Topology,
    /// The declared rates of the time contract.
    pub(super) rates: Rates,
    /// The processor capacity.
    pub(super) processors: u32,
    /// The processors online at boot, or 0 when a restore activates none.
    pub(super) boot_processors: u32,
    /// The memory.
    pub(super) memory: Memory,
    /// The effective kernel command line.
    pub(super) command_line: String,
    /// The SHA-256 digest of the effective kernel command line.
    pub(super) command_line_digest: [u8; SHA256_LEN],
    /// The read-only `distro` block device.
    pub(super) distro: BlockGeometry,
    /// The scratch block device.
    pub(super) scratch: Option<BlockGeometry>,
    /// The interrupt delivery of the virtio devices.
    pub(super) interrupts: Interrupts,
    /// The devices, in their order.
    pub(super) devices: Vec<Device>,
    /// The version of the dormant filesystem slot.
    pub(super) filesystem_slot: u32,
    /// The fixed NIC, if the machine has one.
    pub(super) nic: Option<Nic>,
}

impl Machine {
    /// Explains why the machine is invalid, if it is, as a phrase whose subject is the machine.
    ///
    /// Both a manifest and a key's canonical encoding must describe a valid machine.
    pub(super) fn problem(&self) -> Option<String> {
        let cpu = &self.cpu;
        if !is_profile_word(&cpu.vendor) || !is_profile_word(&cpu.generation) || cpu.revision == 0 {
            return Some(format!(
                "has the invalid CPU profile vendor {:?}, generation {:?}, and revision {}",
                cpu.vendor, cpu.generation, cpu.revision
            ));
        }
        if cpu.effective_cpuid.is_empty()
            || !cpu.effective_cpuid.len().is_multiple_of(CPUID_ENTRY_LEN)
            || cpu.effective_cpuid.len() > MAX_CPUID_ENTRIES * CPUID_ENTRY_LEN
        {
            return Some(format!(
                "has an effective CPUID of {} bytes, not 1 to {MAX_CPUID_ENTRIES} entries of \
                 {CPUID_ENTRY_LEN} bytes",
                cpu.effective_cpuid.len()
            ));
        }
        if !PROCESSOR_COUNTS.contains(&self.processors)
            || self.topology.apic_ids.len() != self.processors as usize
            || self.boot_processors > self.processors
            || (self.boot_processors != 0 && !PROCESSOR_COUNTS.contains(&self.boot_processors))
        {
            return Some(format!(
                "has {} processors, {} APIC IDs, and {} processors online at boot, which a \
                 microVM cannot have",
                self.processors,
                self.topology.apic_ids.len(),
                self.boot_processors
            ));
        }
        if self.rates.tsc_hz == 0 || self.rates.apic_hz == 0 {
            return Some("declares no TSC or LAPIC timer rate".to_owned());
        }
        if let Some(problem) = self.memory.problem() {
            return Some(problem);
        }
        if self.command_line.len() > MAX_COMMAND_LINE_LEN {
            return Some(format!(
                "has an effective command line of {} bytes, more than the {MAX_COMMAND_LINE_LEN} \
                 that a microVM's command line holds",
                self.command_line.len()
            ));
        }
        if self.command_line_digest != <[u8; SHA256_LEN]>::from(Sha256::digest(&self.command_line))
        {
            return Some("has an effective command line whose digest does not match it".to_owned());
        }
        for (role, geometry) in std::iter::once(("distro", self.distro))
            .chain(self.scratch.map(|scratch| ("scratch", scratch)))
        {
            if let Some(problem) = geometry.problem() {
                return Some(format!("has a {role} block whose {problem}"));
            }
        }
        if self.interrupts.mode.is_empty() || self.interrupts.mode.len() > MAX_TEXT_LEN {
            return Some("names no interrupt delivery mode".to_owned());
        }
        if self.devices.is_empty() || self.devices.len() > MAX_DEVICES {
            return Some(format!(
                "has {} devices, not 1 to {MAX_DEVICES}",
                self.devices.len()
            ));
        }
        for (index, device) in self.devices.iter().enumerate() {
            if let Some(problem) = device.problem() {
                return Some(problem);
            }
            if self.devices[..index]
                .iter()
                .any(|other| other.stable_id == device.stable_id)
            {
                return Some(format!(
                    "has the device ID {:?} more than once",
                    device.stable_id
                ));
            }
        }
        self.nic.as_ref().and_then(Nic::problem)
    }
}

/// The manifest of a template's capture, which OpenVMM wrote as `manifest.bin` in the snapshot's
/// directory: the machine that its clones restore, and what the capture recorded of itself.
///
/// [`read`](Self::read) reads it, bounded and strict: it reads at most [`MAX_MANIFEST_LEN`] bytes
/// of a manifest that is a regular file, not a link or other reparse point, and refuses a manifest
/// of any other version of OpenVMM's snapshot format, microVM ABI, boot layout, or time ABI than
/// it reads, a field that this format does not have, a field that is not of its type or that
/// appears twice, or truncated bytes. Platform captures require an unbound read-only `distro`
/// and fresh scratch. Workload captures require generation-bound blocks: one read-only `distro`
/// and either a RAM upper or paired scratch. No attached filesystem is admitted. Field 18's
/// independent OpenVMM snapshot ID is retained, including zero. It never reads another artifact.
///
/// The schema of the saved device state is OpenVMM's alone: the reader requires one, and records
/// it without interpreting it, and OpenVMM refuses to restore a saved state of a schema that it
/// does not read.
///
/// A template's [`SnapshotKey`](super::SnapshotKey) projects its machine and the schema of its
/// saved state. The rest is the capture's own: when it was taken, its [`TimeContract`]'s anchor,
/// host, boot, and lineage counter, and the lengths of its artifacts, in which the generations of
/// one key differ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotManifest {
    /// The captured tier.
    tier: SnapshotTier,
    /// The restore policy.
    restore_policy: RestorePolicy,
    /// The strict block contract.
    disks: SnapshotDisks,
    /// OpenVMM's independent snapshot ID, which may be zero.
    snapshot_id: [u8; 16],
    /// When OpenVMM created the snapshot.
    created_at: SystemTime,
    /// The version of the OpenVMM that captured it.
    openvmm_version: String,
    /// The length of the snapshot's saved state, `state.bin`, in bytes.
    state_len: u64,
    /// The version of the schema of the snapshot's saved device state, which OpenVMM interprets.
    pub(super) device_state_schema: u32,
    /// The time contract.
    time: TimeContract,
    /// The machine.
    pub(super) machine: Machine,
    /// The captured host attachments, retained by the same strict manifest parse.
    pub(super) attachments: Vec<Attachment>,
    /// Ordered state-unit inventory, retained for pre-arm framing checks.
    pub(in crate::host) state_units: Vec<String>,
    /// The bounded embedded document supplies only host-generation inputs before arm (D13).
    pub(in crate::host) cpu_document: Vec<u8>,
}

/// One fixed-name artifact authorized by the strict manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotArtifact {
    /// Its fixed basename within OpenVMM's snapshot directory.
    pub name: &'static str,
    /// Its exact length, or `None` for the separately bounded manifest itself.
    pub length: Option<u64>,
}

impl SnapshotArtifact {
    /// The safe basename union for recovery of an incomplete restore view.
    pub(in crate::host) const NAMES: [&str; 4] =
        [MANIFEST_NAME, "memory.bin", "scratch.img", "state.bin"];
}

impl SnapshotManifest {
    /// Reads the manifest of the snapshot in the directory `snapshot`: its [`MANIFEST_NAME`].
    ///
    /// The file is opened without following a link, or on Windows any other reparse point, and
    /// must be a regular file of at most [`MAX_MANIFEST_LEN`] bytes, which it reads without
    /// reading more. It then checks the manifest as [`parse`](Self::parse) does. The manifest is
    /// named by its path in `snapshot`, so `snapshot` and the directories above it must be ones
    /// that only the user, or an administrator, may change.
    ///
    /// Fails with [`ErrorKind::NotFound`](crate::ErrorKind::NotFound) if the manifest does not
    /// exist, with [`ErrorKind::Io`](crate::ErrorKind::Io) if it cannot be read, or is not a
    /// regular file of at most [`MAX_MANIFEST_LEN`] bytes, and otherwise as
    /// [`parse`](Self::parse) does.
    pub fn read(snapshot: &Path) -> Result<Self> {
        let (bytes, description) = read_manifest(snapshot)?;
        Self::parse_described(&bytes, &description, false)
    }

    /// Reads a clone input, refusing a resume tier before interpreting its materialization.
    pub(in crate::host) fn read_clone(snapshot: &Path) -> Result<Self> {
        let (bytes, description) = read_manifest(snapshot)?;
        Self::parse_described(&bytes, &description, true)
    }

    /// Parses and checks the bytes of a supported tiered manifest.
    ///
    /// Fails with [`ErrorKind::Io`](crate::ErrorKind::Io) for a manifest of another version of the
    /// snapshot format, machine ABI, boot layout, or time ABI than this build reads, for more than
    /// [`MAX_MANIFEST_LEN`] bytes, bytes that are not such a manifest, and a manifest that is not a
    /// template's, as [`SnapshotManifest`] describes.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        Self::parse_described(bytes, "the snapshot manifest", false)
    }

    /// Implements [`parse`](Self::parse), with messages that call the manifest `description`.
    fn parse_described(bytes: &[u8], description: &str, clone_only: bool) -> Result<Self> {
        let raw = decode_described(bytes, description, CAPTURE_TEMPLATE)?;
        if clone_only && raw.tier == SnapshotTier::InstanceCheckpoint.as_str() {
            SnapshotTier::InstanceCheckpoint.require_clone()?;
        }
        Self::from_raw(raw).map_err(|problem| problem.into_error(description, CAPTURE_TEMPLATE))
    }

    /// Returns when OpenVMM created the snapshot.
    pub fn created_at(&self) -> SystemTime {
        self.created_at
    }

    /// Returns the version of the OpenVMM that captured the snapshot, as it names itself.
    pub fn openvmm_version(&self) -> &str {
        &self.openvmm_version
    }

    /// Returns the backend that captured the snapshot.
    pub fn hypervisor(&self) -> Hypervisor {
        self.machine.hypervisor
    }

    /// Returns the time contract.
    pub fn time(&self) -> &TimeContract {
        &self.time
    }

    /// Returns the length of the snapshot's saved state, `state.bin`, in bytes.
    pub fn state_len(&self) -> u64 {
        self.state_len
    }

    /// Returns the length of the snapshot's RAM, `memory.bin`, in bytes: the RAM at boot.
    pub fn memory_len(&self) -> u64 {
        self.machine.memory.boot
    }

    /// Only the destination-generation projection is interpreted before arm; see D13.
    #[cfg(all(feature = "cli", target_os = "linux"))]
    pub(in crate::host) fn profile_record(&self) -> (String, [u8; 32], &[u8]) {
        (
            self.machine.cpu.id(),
            self.machine.cpu.digest,
            &self.cpu_document,
        )
    }

    /// The pre-claim schema and effective-CPUID framing, not the worker's opaque device state.
    #[cfg(all(feature = "cli", target_os = "linux"))]
    pub(in crate::host) fn check_instance_abi(&self) -> Result<()> {
        if self.device_state_schema != 1 {
            return Err(Error::unsupported("instance saved-state schema is not 1"));
        }
        for entry in self
            .machine
            .cpu
            .effective_cpuid
            .chunks_exact(CPUID_ENTRY_LEN)
        {
            let flag = u32::from_le_bytes(entry[4..8].try_into().expect("fixed CPUID entry"));
            let index = u32::from_le_bytes(entry[8..12].try_into().expect("fixed CPUID entry"));
            if !matches!((flag, index), (0, 0) | (1, _)) {
                return Err(Error::io(
                    "instance effective CPUID has an invalid subleaf encoding",
                ));
            }
        }
        let expected = if self.machine.nic.is_some() {
            &[
                "net:microvm0",
                "console:microvm-virtio0",
                "console:microvm-control0",
            ][..]
        } else {
            &["console:microvm-virtio0", "console:microvm-control0"][..]
        };
        if self
            .attachments
            .iter()
            .map(|attachment| attachment.stable_id.as_str())
            .collect::<Vec<_>>()
            != expected
        {
            return Err(Error::io(
                "instance host-attachment inventory is not canonical",
            ));
        }
        for attachment in &self.attachments {
            if attachment.required
                || attachment.length != 0
                || attachment.reconnect_timeout_ms != 0
                || std::str::from_utf8(&attachment.identity).is_err()
            {
                return Err(Error::io("instance host-attachment shape is invalid"));
            }
            let valid = match attachment.stable_id.as_str() {
                "console:microvm-control0" => {
                    attachment.kind == "virtio-control-console"
                        && attachment.reconnect_policy == "broker-authenticated-listener"
                        && attachment.identity_kind == "unix-socket"
                }
                "console:microvm-virtio0" => {
                    attachment.kind == "virtio-console"
                        && match attachment.reconnect_policy.as_str() {
                            "recreate-listener" => attachment.identity_kind == "unix-socket",
                            "discard-while-disconnected" => {
                                attachment.identity_kind == "disconnected"
                                    && attachment.identity == b"discard"
                            }
                            _ => false,
                        }
                }
                "net:microvm0" => {
                    attachment.kind == "virtio-net"
                        && attachment.reconnect_policy == "recreate-endpoint"
                        && attachment.identity_kind == "user-mode-nat"
                        && attachment.identity == b"consomme"
                }
                _ => false,
            };
            if !valid {
                return Err(Error::unsupported(
                    "instance host-attachment policy or namespace is unsupported",
                ));
            }
        }
        Ok(())
    }

    /// Returns the captured tier.
    pub fn tier(&self) -> SnapshotTier {
        self.tier
    }

    /// Returns the captured restore policy.
    pub fn restore_policy(&self) -> RestorePolicy {
        self.restore_policy
    }

    /// Returns the strict block contract.
    pub fn disks(&self) -> SnapshotDisks {
        self.disks
    }

    /// Returns OpenVMM's snapshot ID, independent of NVX's artifact ID.
    pub fn snapshot_id(&self) -> &[u8; 16] {
        &self.snapshot_id
    }

    /// Returns the exact artifact inventory, in name order, with declared lengths.
    ///
    /// Only a paired workload contract authorizes `scratch.img`. No manifest field can name an
    /// arbitrary artifact path.
    pub fn artifacts(&self) -> Vec<SnapshotArtifact> {
        SnapshotArtifact::NAMES
            .into_iter()
            .filter_map(|name| {
                let length = match name {
                    MANIFEST_NAME => None,
                    "memory.bin" => Some(self.memory_len()),
                    "state.bin" => Some(self.state_len()),
                    "scratch.img" => match self.disks {
                        SnapshotDisks::Paired { scratch, .. } => Some(scratch.length),
                        _ => return None,
                    },
                    _ => unreachable!("the artifact basenames are fixed"),
                };
                Some(SnapshotArtifact { name, length })
            })
            .collect()
    }

    /// Checks the decoded manifest `raw`, and returns the manifest.
    fn from_raw(raw: RawManifest) -> Result<Self, Problem> {
        check_header(&raw)?;
        // The version and the magic were checked before the manifest was decoded.
        let tier = SnapshotTier::parse(&raw.tier);
        let restore_policy = match (tier, raw.restore_policy.as_str(), raw.consumed_sections) {
            (Some(SnapshotTier::Platform), "clone", CONSUMED_INVARIANTS)
            | (Some(SnapshotTier::WorkloadStart), "clone", 7) => Some(RestorePolicy::Clone),
            (Some(SnapshotTier::InstanceCheckpoint), "resume", 7) => Some(RestorePolicy::Resume),
            _ => None,
        };
        if restore_policy.is_none() {
            return Err(invalid(format!(
                "is not a template's: it was captured at tier {:?} with restore policy {:?} after \
                 consuming configuration sections {:#x}, not at tier \"platform\" for clones after \
                 consuming its invariants alone",
                raw.tier, raw.restore_policy, raw.consumed_sections
            )));
        }
        let tier = tier.expect("a canonical tier was checked");
        let restore_policy = restore_policy.expect("a canonical policy was checked");
        let (seconds, nanos) = raw.created_at;
        let created_at = u64::try_from(seconds)
            .ok()
            .filter(|_| (0..NANOS_PER_SECOND).contains(&nanos))
            .and_then(|seconds| {
                SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds, nanos.unsigned_abs()))
            })
            .ok_or_else(|| {
                invalid(format!(
                    "has the invalid creation time of {seconds} seconds and {nanos} nanoseconds"
                ))
            })?;
        let Some(mut contract) = raw.contract else {
            return Err(invalid("has no machine contract"));
        };
        let attachments = std::mem::take(&mut contract.attachments);
        let state_units = std::mem::take(&mut contract.state_units);
        let cpu_document = contract
            .cpu_profile
            .as_ref()
            .map(|cpu| cpu.document.clone())
            .unwrap_or_default();
        if tier != SnapshotTier::Platform
            && attachments.iter().any(|attachment| {
                attachment.is_filesystem || attachment.stable_id.starts_with("fs:")
            })
        {
            return Err(invalid("workload snapshots do not support host shares"));
        }
        let (machine, time, disks) = check_contract(contract, raw.vp_count, raw.memory_size, tier)?;
        Ok(Self {
            tier,
            restore_policy,
            disks,
            snapshot_id: raw.snapshot_id,
            created_at,
            openvmm_version: raw.openvmm_version,
            state_len: raw.state_size,
            device_state_schema: raw.saved_state_schema_version,
            time,
            machine,
            attachments,
            state_units,
            cpu_document,
        })
    }
}

/// Checks the saved-state framing shared by tiered and blockless inspection.
fn check_header(raw: &RawManifest) -> Result<(), Problem> {
    if raw.saved_state_schema_version == 0 {
        return Err(invalid("has no saved-state schema version"));
    }
    if raw.saved_state_root_type != SAVED_STATE_ROOT_TYPE {
        return Err(Problem::Format(format!(
            "has a saved state of root type {:?}",
            raw.saved_state_root_type
        )));
    }
    if raw.architecture != ARCHITECTURE || raw.page_size != PAGE_SIZE {
        return Err(invalid(format!(
            "describes a VM of architecture {:?} with {}-byte pages, not an x86-64 microVM",
            raw.architecture, raw.page_size
        )));
    }
    if !(1..=MAX_STATE_LEN).contains(&raw.state_size) {
        return Err(invalid(format!(
            "has a saved state of {} bytes, not 1 to {MAX_STATE_LEN}",
            raw.state_size
        )));
    }
    Ok(())
}

/// A host attachment of a snapshot's machine contract, `openvmm.snapshot.SnapshotAttachment`: an
/// endpoint outside the VM, such as the backend of a console, whose identity and reconnect
/// policy snapshot compatibility reads for a restore.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Attachment {
    /// The stable ID of the device that it attaches, such as `console:microvm-virtio0`.
    pub(crate) stable_id: String,
    /// How a restore reconnects it, such as `require-inherited-attachment`.
    pub(crate) reconnect_policy: String,
    /// Whether this is an attached host filesystem rather than the dormant device slot.
    pub(crate) is_filesystem: bool,
    /// Full non-hashed attachment contract needed for consuming preflight.
    pub(crate) kind: String,
    /// Whether this host attachment is required for restoration.
    pub(crate) required: bool,
    /// Backend namespace, such as a Unix listener or disconnected console.
    pub(crate) identity_kind: String,
    /// Opaque endpoint identity; consuming preflight validates only its contract.
    pub(crate) identity: Vec<u8>,
    /// Declared attachment length, zero for managed consoles and networking.
    pub(crate) length: u64,
    /// Captured reconnection timeout, zero for managed listeners.
    pub(crate) reconnect_timeout_ms: u64,
}

/// What a template's capture mends of a manifest of a format that this build does not read.
const CAPTURE_TEMPLATE: &str = "the template again with the runtime of this build";

/// Reads the manifest of the snapshot in the directory `snapshot`, its [`MANIFEST_NAME`], as
/// [`SnapshotManifest::read`] describes, and returns its bytes, with the description that names
/// it in messages.
fn read_manifest(snapshot: &Path) -> Result<(Vec<u8>, String)> {
    let path = snapshot.join(MANIFEST_NAME);
    let description = format!("the snapshot manifest {}", path.display());
    let bytes = platform::open_regular(&path)
        .and_then(|file| platform::read_at_most(file, MAX_MANIFEST_LEN, "a manifest"))
        .map_err(|error| {
            let code = match error.kind() {
                io::ErrorKind::NotFound => ErrorCode::NotFound,
                _ => ErrorCode::Io,
            };
            Error::new(code, format!("cannot read {description}")).with_source(error)
        })?;
    Ok((bytes, description))
}

/// Checks the length and the format of the manifest `bytes`, with messages that call it
/// `description`, and decodes it, as [`SnapshotManifest::parse`] describes; a capture of `again`
/// mends a format that this build does not read.
fn decode_described(bytes: &[u8], description: &str, again: &str) -> Result<RawManifest> {
    if bytes.len() as u64 > MAX_MANIFEST_LEN {
        return Err(Error::io(format!(
            "{description} holds {} bytes, more than the {MAX_MANIFEST_LEN} that a manifest may \
             hold",
            bytes.len()
        )));
    }
    check_format(bytes).map_err(|problem| problem.into_error(description, again))?;
    decode_manifest(bytes)
        .map_err(|problem| Error::io(format!("{description} is malformed: {problem}")))
}

/// Why a manifest is refused: one of another format, or one that is not a template's.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Problem {
    /// The manifest is of a format that this build does not read, which this describes.
    Format(String),
    /// The manifest is malformed, or not a template's, for the reason that this gives.
    Invalid(String),
}

impl Problem {
    /// Returns the error of the manifest that `description` names, whose format, if this build
    /// does not read it, a capture of `again` mends.
    fn into_error(self, description: &str, again: &str) -> Error {
        match self {
            Self::Format(problem) => Error::new(
                ErrorCode::FormatUnsupported,
                format!("{description} {problem}, which this build does not read; capture {again}"),
            ),
            Self::Invalid(problem) => Error::io(format!("{description} {problem}")),
        }
    }
}

/// Returns an invalid manifest's [`Problem`], which `problem` describes.
fn invalid(problem: impl Into<String>) -> Problem {
    Problem::Invalid(problem.into())
}

/// Checks the format of the manifest `bytes`, its version and magic, from its top-level fields
/// alone, whatever their numbers, so that a manifest of another version, whose fields this build
/// may not know, is reported as such.
fn check_format(bytes: &[u8]) -> Result<(), Problem> {
    let mut version = None;
    let mut magic = None;
    for field in wire::every_field(bytes) {
        let field = field.map_err(|error| invalid(format!("is malformed: it {error}")))?;
        // A field that appears twice is refused once the manifest is decoded.
        match field.number {
            1 => version = field.uint64().ok(),
            10 => magic = field.bytes().ok(),
            _ => {}
        }
    }
    let version = version.unwrap_or(0);
    if version != FORMAT_VERSION {
        return Err(Problem::Format(format!("has format version {version}")));
    }
    if magic != Some(FORMAT_MAGIC) {
        return Err(Problem::Format(
            "has another format magic than its version's".to_owned(),
        ));
    }
    Ok(())
}

/// Decodes the fields of the message `data`, whose type knows the fields `known`, and `repeated`,
/// which may appear more than once, with `each`, and describes the first problem as one of `what`.
fn decode<'a>(
    data: &'a [u8],
    what: &str,
    known: &[u32],
    repeated: &[u32],
    mut each: impl FnMut(Field<'a>) -> Result<(), String>,
) -> Result<(), String> {
    let mut message = Message::new(data, known, repeated);
    loop {
        match message.next_field() {
            Ok(Some(field)) => each(field)?,
            Ok(None) => return Ok(()),
            Err(error) => return Err(format!("{what} {error}")),
        }
    }
}

/// Returns a mapper of a [`WireError`] of a field of the message `what`.
fn field_error(what: &str) -> impl Fn(WireError) -> String + '_ {
    move |error| format!("{what} {error}")
}

/// Appends `item` to `items`, which may hold at most `limit` items of the field that `what`
/// names.
fn push_bounded<T>(items: &mut Vec<T>, item: T, limit: usize, what: &str) -> Result<(), String> {
    if items.len() == limit {
        return Err(format!("{what} hold more than {limit} items"));
    }
    items.push(item);
    Ok(())
}

/// The manifest, as its fields encode it.
#[derive(Default)]
struct RawManifest {
    /// Field 18, zero when omitted.
    snapshot_id: [u8; 16],
    /// Field 2: seconds and nanoseconds.
    created_at: (i64, i32),
    /// Field 3.
    openvmm_version: String,
    /// Field 4.
    memory_size: u64,
    /// Field 5.
    vp_count: u32,
    /// Field 6.
    page_size: u32,
    /// Field 7.
    architecture: String,
    /// Field 8.
    state_size: u64,
    /// Field 9.
    contract: Option<RawContract>,
    /// Field 11.
    saved_state_schema_version: u32,
    /// Field 12.
    saved_state_root_type: String,
    /// Field 13.
    tier: String,
    /// Field 14.
    restore_policy: String,
    /// Field 15.
    consumed_sections: u32,
}

/// Decodes `openvmm.snapshot.SnapshotManifest`, whose version, field 1, and magic, field 10,
/// [`check_format`] checked.
fn decode_manifest(data: &[u8]) -> Result<RawManifest, String> {
    let what = "it";
    let wire = field_error(what);
    let mut raw = RawManifest::default();
    decode(
        data,
        what,
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 18],
        &[],
        |field| {
            match field.number {
                1 => {
                    field.uint32().map_err(&wire)?;
                }
                2 => raw.created_at = decode_timestamp(field.bytes().map_err(&wire)?)?,
                3 => raw.openvmm_version = field.text().map_err(&wire)?.to_owned(),
                4 => raw.memory_size = field.uint64().map_err(&wire)?,
                5 => raw.vp_count = field.uint32().map_err(&wire)?,
                6 => raw.page_size = field.uint32().map_err(&wire)?,
                7 => raw.architecture = field.text().map_err(&wire)?.to_owned(),
                8 => raw.state_size = field.uint64().map_err(&wire)?,
                9 => raw.contract = Some(decode_contract(field.bytes().map_err(&wire)?)?),
                10 => {
                    field.bytes().map_err(&wire)?;
                }
                11 => raw.saved_state_schema_version = field.uint32().map_err(&wire)?,
                12 => raw.saved_state_root_type = field.text().map_err(&wire)?.to_owned(),
                13 => raw.tier = field.text().map_err(&wire)?.to_owned(),
                14 => raw.restore_policy = field.text().map_err(&wire)?.to_owned(),
                15 => raw.consumed_sections = field.uint32().map_err(&wire)?,
                18 => {
                    let id = field.bytes().map_err(&wire)?;
                    if id.len() != SNAPSHOT_ID_LEN {
                        return Err(format!(
                            "{what} has a snapshot ID of {} bytes, not {SNAPSHOT_ID_LEN}",
                            id.len()
                        ));
                    }
                    raw.snapshot_id.copy_from_slice(id);
                }
                _ => unreachable!("the message refuses unknown fields"),
            }
            Ok(())
        },
    )?;
    Ok(raw)
}

/// Decodes `google.protobuf.Timestamp` into its seconds and nanoseconds.
fn decode_timestamp(data: &[u8]) -> Result<(i64, i32), String> {
    let what = "its creation time";
    let wire = field_error(what);
    let mut timestamp = (0, 0);
    decode(data, what, &[1, 2], &[], |field| {
        match field.number {
            1 => timestamp.0 = field.int64().map_err(&wire)?,
            2 => timestamp.1 = field.int32().map_err(&wire)?,
            _ => unreachable!("the message refuses unknown fields"),
        }
        Ok(())
    })?;
    Ok(timestamp)
}

/// The machine contract, as its fields encode it.
#[derive(Default)]
struct RawContract {
    /// Field 1.
    machine_profile: String,
    /// Field 2.
    abi_version: u32,
    /// Field 3.
    source_hypervisor: String,
    /// Field 4.
    command_line: String,
    /// Field 5.
    command_line_digest: Vec<u8>,
    /// Field 6: start, length, and file offset.
    memory_ranges: Vec<(u64, u64, u64)>,
    /// Field 7.
    topology: Topology,
    /// Field 8: each device and its order.
    devices: Vec<(Device, u32)>,
    /// Field 9: how many names it holds.
    state_units: Vec<String>,
    /// Field 10.
    attachments: Vec<Attachment>,
    /// Field 11.
    time: Option<RawTime>,
    /// Field 12.
    cpu_profile: Option<RawCpuProfile>,
    /// Field 13.
    boot_layout_version: u32,
    /// Field 14.
    network: Option<RawNetwork>,
    /// Field 15: whether it is present.
    filesystem: bool,
    /// Field 16.
    blocks: Vec<RawBlock>,
    /// Field 17.
    filesystem_slot_version: u32,
    /// Field 18.
    boot_online_vp_count: u32,
    /// Field 19.
    interrupt_mode: String,
    /// Field 20.
    status_page_start: u64,
    /// Field 21.
    status_page_length: u64,
    /// Field 22.
    expansion_version: u32,
    /// Field 23.
    memory_capacity: u64,
    /// Field 24.
    memory_block_size: u64,
    /// Field 25.
    expansion_ranges: Vec<MemoryRange>,
}

/// Decodes `openvmm.snapshot.SnapshotMachineContract`.
fn decode_contract(data: &[u8]) -> Result<RawContract, String> {
    let what = "its machine contract";
    let wire = field_error(what);
    let mut raw = RawContract::default();
    decode(
        data,
        what,
        &[
            1, 2, 3, 4, 5, 7, 11, 12, 13, 14, 15, 17, 18, 19, 20, 21, 22, 23, 24,
        ],
        &[6, 8, 9, 10, 16, 25],
        |field| {
            match field.number {
                1 => raw.machine_profile = field.text().map_err(&wire)?.to_owned(),
                2 => raw.abi_version = field.uint32().map_err(&wire)?,
                3 => raw.source_hypervisor = field.text().map_err(&wire)?.to_owned(),
                4 => raw.command_line = field.text().map_err(&wire)?.to_owned(),
                5 => raw.command_line_digest = field.bytes().map_err(&wire)?.to_vec(),
                6 => {
                    let range = decode_memory_range(field.bytes().map_err(&wire)?)?;
                    push_bounded(
                        &mut raw.memory_ranges,
                        range,
                        MAX_MEMORY_RANGES,
                        "its memory ranges",
                    )?;
                }
                7 => raw.topology = decode_topology(field.bytes().map_err(&wire)?)?,
                8 => {
                    let index = raw.devices.len();
                    let device = decode_device(field.bytes().map_err(&wire)?, index)?;
                    push_bounded(&mut raw.devices, device, MAX_DEVICES, "its devices")?;
                }
                9 => {
                    let name = field.text().map_err(&wire)?;
                    if name.is_empty()
                        || name.len() > MAX_TEXT_LEN
                        || raw.state_units.len() == MAX_STATE_UNITS
                    {
                        return Err(format!(
                            "its state units hold more than {MAX_STATE_UNITS} items"
                        ));
                    }
                    raw.state_units.push(name.to_owned());
                }
                10 => {
                    let attachment =
                        decode_attachment(field.bytes().map_err(&wire)?, raw.attachments.len())?;
                    push_bounded(
                        &mut raw.attachments,
                        attachment,
                        MAX_ATTACHMENTS,
                        "its attachments",
                    )?;
                }
                13 => raw.boot_layout_version = field.uint32().map_err(&wire)?,
                14 => raw.network = Some(decode_network(field.bytes().map_err(&wire)?)?),
                15 => {
                    // A template's filesystem slot is dormant, so the policy of an attached
                    // filesystem is refused without its fields being read.
                    field.bytes().map_err(&wire)?;
                    raw.filesystem = true;
                }
                16 => {
                    let block = decode_block(field.bytes().map_err(&wire)?)?;
                    push_bounded(&mut raw.blocks, block, MAX_BLOCKS, "its sandbox blocks")?;
                }
                17 => raw.filesystem_slot_version = field.uint32().map_err(&wire)?,
                18 => raw.boot_online_vp_count = field.uint32().map_err(&wire)?,
                19 => raw.interrupt_mode = field.text().map_err(&wire)?.to_owned(),
                20 => raw.status_page_start = field.uint64().map_err(&wire)?,
                21 => raw.status_page_length = field.uint64().map_err(&wire)?,
                22 => raw.expansion_version = field.uint32().map_err(&wire)?,
                23 => raw.memory_capacity = field.uint64().map_err(&wire)?,
                24 => raw.memory_block_size = field.uint64().map_err(&wire)?,
                25 => {
                    let (start, length) = decode_expansion_range(field.bytes().map_err(&wire)?)?;
                    push_bounded(
                        &mut raw.expansion_ranges,
                        MemoryRange { start, length },
                        MAX_MEMORY_RANGES,
                        "its memory expansion ranges",
                    )?;
                }
                11 => raw.time = Some(decode_time(field.bytes().map_err(&wire)?)?),
                12 => raw.cpu_profile = Some(decode_cpu_profile(field.bytes().map_err(&wire)?)?),
                _ => unreachable!("the message refuses unknown fields"),
            }
            Ok(())
        },
    )?;
    Ok(raw)
}

/// The network of the machine contract, as its fields encode it.
#[derive(Default)]
struct RawNetwork {
    /// Field 9.
    profile: String,
    /// Field 1.
    ipv4: u32,
    /// Field 2.
    prefix_length: u32,
    /// Field 3.
    gateway: u32,
    /// Field 4.
    guest_mac: Vec<u8>,
    /// Field 5.
    gateway_mac: Vec<u8>,
    /// Field 6.
    policy_mode: String,
    /// Field 7.
    policy_digest: Vec<u8>,
    /// Field 8.
    policy_required: bool,
    /// Field 10.
    policy_encoding_version: u32,
    /// Field 11.
    ipv6: Vec<u8>,
    /// Field 12.
    ipv6_prefix_length: u32,
    /// Field 13.
    ipv6_gateway: Vec<u8>,
}

/// Decodes `openvmm.snapshot.SnapshotMicrovmNetwork`.
fn decode_network(data: &[u8]) -> Result<RawNetwork, String> {
    let what = "its network";
    let wire = field_error(what);
    let mut raw = RawNetwork::default();
    decode(
        data,
        what,
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13],
        &[],
        |field| {
            match field.number {
                1 => raw.ipv4 = field.uint32().map_err(&wire)?,
                2 => raw.prefix_length = field.uint32().map_err(&wire)?,
                3 => raw.gateway = field.uint32().map_err(&wire)?,
                4 => raw.guest_mac = field.bytes().map_err(&wire)?.to_vec(),
                5 => raw.gateway_mac = field.bytes().map_err(&wire)?.to_vec(),
                6 => raw.policy_mode = field.text().map_err(&wire)?.to_owned(),
                7 => raw.policy_digest = field.bytes().map_err(&wire)?.to_vec(),
                8 => raw.policy_required = field.boolean().map_err(&wire)?,
                9 => raw.profile = field.text().map_err(&wire)?.to_owned(),
                10 => raw.policy_encoding_version = field.uint32().map_err(&wire)?,
                11 => raw.ipv6 = field.bytes().map_err(&wire)?.to_vec(),
                12 => raw.ipv6_prefix_length = field.uint32().map_err(&wire)?,
                13 => raw.ipv6_gateway = field.bytes().map_err(&wire)?.to_vec(),
                _ => unreachable!("the message refuses unknown fields"),
            }
            Ok(())
        },
    )?;
    Ok(raw)
}

/// A sandbox block of the machine contract, as its fields encode it.
#[derive(Default)]
struct RawBlock {
    /// Field 1.
    role: String,
    /// Field 2.
    read_only: bool,
    /// Fields 3, 7, and 8.
    geometry: (u64, u32, u32),
    /// Field 4.
    identity_kind: String,
    /// Field 5.
    identity: Vec<u8>,
    /// Field 6.
    artifact: String,
    /// Field 9.
    restore_mode: String,
}

/// Decodes `openvmm.snapshot.SnapshotMicrovmSandboxBlock`.
fn decode_block(data: &[u8]) -> Result<RawBlock, String> {
    let what = "its sandbox block";
    let wire = field_error(what);
    let mut raw = RawBlock::default();
    decode(data, what, &[1, 2, 3, 4, 5, 6, 7, 8, 9], &[], |field| {
        match field.number {
            1 => raw.role = field.text().map_err(&wire)?.to_owned(),
            2 => raw.read_only = field.boolean().map_err(&wire)?,
            3 => raw.geometry.0 = field.uint64().map_err(&wire)?,
            4 => raw.identity_kind = field.text().map_err(&wire)?.to_owned(),
            5 => raw.identity = field.bytes().map_err(&wire)?.to_vec(),
            6 => raw.artifact = field.text().map_err(&wire)?.to_owned(),
            7 => raw.geometry.1 = field.uint32().map_err(&wire)?,
            8 => raw.geometry.2 = field.uint32().map_err(&wire)?,
            9 => raw.restore_mode = field.text().map_err(&wire)?.to_owned(),
            _ => unreachable!("the message refuses unknown fields"),
        }
        Ok(())
    })?;
    Ok(raw)
}

/// The time contract, as its fields encode it.
#[derive(Default)]
struct RawTime {
    /// Field 1.
    abi_version: u32,
    /// Field 2.
    tsc_hz: u64,
    /// Field 3.
    tolerance_ppm: u32,
    /// Field 4.
    apic_hz: u64,
    /// Field 5.
    capture_tsc: u64,
    /// Field 6.
    capture_utc_ns: u64,
    /// Field 7.
    capture_monotonic_ns: u64,
    /// Field 8.
    host_clock: String,
    /// Field 9.
    host_id: Vec<u8>,
    /// Field 10.
    boot_id: Vec<u8>,
    /// Field 11.
    lineage: u32,
    /// Field 12.
    cut_to_anchor_ns: Option<u64>,
}

/// Decodes `openvmm.snapshot.SnapshotTimeContract`.
fn decode_time(data: &[u8]) -> Result<RawTime, String> {
    let what = "its time contract";
    let wire = field_error(what);
    let mut raw = RawTime::default();
    decode(
        data,
        what,
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
        &[],
        |field| {
            match field.number {
                1 => raw.abi_version = field.uint32().map_err(&wire)?,
                2 => raw.tsc_hz = field.uint64().map_err(&wire)?,
                3 => raw.tolerance_ppm = field.uint32().map_err(&wire)?,
                4 => raw.apic_hz = field.uint64().map_err(&wire)?,
                5 => raw.capture_tsc = field.uint64().map_err(&wire)?,
                6 => raw.capture_utc_ns = field.uint64().map_err(&wire)?,
                7 => raw.capture_monotonic_ns = field.uint64().map_err(&wire)?,
                8 => raw.host_clock = field.text().map_err(&wire)?.to_owned(),
                9 => raw.host_id = field.bytes().map_err(&wire)?.to_vec(),
                10 => raw.boot_id = field.bytes().map_err(&wire)?.to_vec(),
                11 => raw.lineage = field.uint32().map_err(&wire)?,
                12 => raw.cut_to_anchor_ns = Some(field.uint64().map_err(&wire)?),
                _ => unreachable!("the message refuses unknown fields"),
            }
            Ok(())
        },
    )?;
    Ok(raw)
}

/// The CPU profile record, as its fields encode it.
#[derive(Default)]
struct RawCpuProfile {
    /// Field 1.
    id: String,
    /// Field 2.
    digest: Vec<u8>,
    /// Field 3; never hashed here.
    document: Vec<u8>,
    /// Field 4.
    effective_cpuid: Vec<u8>,
}

/// Decodes `openvmm.snapshot.SnapshotCpuProfile`. Its canonical document, field 3, which its
/// digest names, and the capturing host's CPU signature, field 6, which is diagnostic, are not
/// kept.
fn decode_cpu_profile(data: &[u8]) -> Result<RawCpuProfile, String> {
    let what = "its CPU profile";
    let wire = field_error(what);
    let mut raw = RawCpuProfile::default();
    decode(data, what, &[1, 2, 3, 4, 6], &[], |field| {
        match field.number {
            1 => raw.id = field.text().map_err(&wire)?.to_owned(),
            2 => raw.digest = field.bytes().map_err(&wire)?.to_vec(),
            3 => raw.document = field.bytes().map_err(&wire)?.to_vec(),
            4 => raw.effective_cpuid = field.bytes().map_err(&wire)?.to_vec(),
            6 => {
                field.uint32().map_err(&wire)?;
            }
            _ => unreachable!("the message refuses unknown fields"),
        }
        Ok(())
    })?;
    Ok(raw)
}

/// Checks the decoded machine contract `raw` of a manifest that records `vp_count` processors and
/// `memory_size` bytes of RAM, and returns the machine and the time contract.
fn check_contract(
    raw: RawContract,
    vp_count: u32,
    memory_size: u64,
    tier: SnapshotTier,
) -> Result<(Machine, TimeContract, SnapshotDisks), Problem> {
    if raw.machine_profile != MACHINE_PROFILE
        || raw.abi_version != MICROVM_ABI_VERSION
        || raw.boot_layout_version != BOOT_LAYOUT_VERSION
    {
        return Err(Problem::Format(format!(
            "describes a machine of profile {:?}, ABI version {}, and boot layout version {}",
            raw.machine_profile, raw.abi_version, raw.boot_layout_version
        )));
    }
    let time = check_time(raw.time)?;
    let no_expansion = tier != SnapshotTier::Platform && raw.expansion_version == 0;
    if raw.expansion_version != MEMORY_EXPANSION_VERSION && !no_expansion {
        return Err(invalid(format!(
            "is not a template's: it declares memory expansion version {}, not version 1",
            raw.expansion_version
        )));
    }
    if no_expansion
        && (raw.memory_capacity != 0
            || raw.memory_block_size != 0
            || !raw.expansion_ranges.is_empty())
    {
        return Err(invalid(
            "has a capacity without a memory expansion contract",
        ));
    }
    if raw.filesystem_slot_version != FILESYSTEM_SLOT_VERSION || raw.filesystem {
        return Err(invalid(
            "is not a template's: its filesystem slot is not the dormant slot of version 1",
        ));
    }
    let hypervisor = raw.source_hypervisor.parse::<Hypervisor>().map_err(|_| {
        invalid(format!(
            "was captured by the unknown backend {:?}",
            raw.source_hypervisor
        ))
    })?;
    let cpu = check_cpu_profile(raw.cpu_profile)?;
    let command_line_digest = <[u8; SHA256_LEN]>::try_from(raw.command_line_digest.as_slice())
        .map_err(|_| invalid("has an effective command line whose digest is not 32 bytes"))?;
    // The RAM at boot fills the memory file from its start, range after range.
    let mut offset = 0u64;
    let mut ranges = Vec::with_capacity(raw.memory_ranges.len());
    for &(start, length, file_offset) in &raw.memory_ranges {
        if file_offset != offset {
            return Err(invalid(
                "has memory ranges that do not fill its memory file in order",
            ));
        }
        offset = offset.saturating_add(length);
        ranges.push(MemoryRange { start, length });
    }
    let disks = check_blocks(raw.blocks, tier, &raw.command_line)?;
    if tier != SnapshotTier::Platform {
        let block_ids: Vec<_> = raw
            .devices
            .iter()
            .filter(|(device, _)| device.kind == "virtio-blk")
            .map(|(device, _)| device.stable_id.as_str())
            .collect();
        let expected = if disks.scratch().is_some() {
            vec!["blk:sandbox:distro", "blk:sandbox:scratch"]
        } else {
            vec!["blk:sandbox:distro"]
        };
        if block_ids != expected {
            return Err(invalid(
                "workload block devices do not match their block contract",
            ));
        }
    }
    let nic = raw.network.map(check_network).transpose()?;
    let machine = Machine {
        hypervisor,
        cpu,
        topology: raw.topology,
        rates: Rates {
            tsc_hz: time.tsc_frequency_hz,
            apic_hz: time.apic_frequency_hz,
            tolerance_ppm: time.tsc_tolerance_ppm,
        },
        processors: vp_count,
        boot_processors: raw.boot_online_vp_count,
        memory: Memory {
            boot: memory_size,
            capacity: if no_expansion {
                memory_size
            } else {
                raw.memory_capacity
            },
            block_size: if no_expansion {
                1
            } else {
                raw.memory_block_size
            },
            ranges,
            expansion: raw.expansion_ranges,
        },
        command_line: raw.command_line,
        command_line_digest,
        distro: disks.distro(),
        scratch: disks.scratch(),
        interrupts: Interrupts {
            mode: raw.interrupt_mode,
            status_page_start: raw.status_page_start,
            status_page_length: raw.status_page_length,
        },
        devices: check_order(raw.devices)?,
        filesystem_slot: raw.filesystem_slot_version,
        nic,
    };
    if let Some(problem) = machine.problem() {
        return Err(invalid(problem));
    }
    Ok((machine, time, disks))
}

/// Checks the decoded time contract `raw`, and returns it.
fn check_time(raw: Option<RawTime>) -> Result<TimeContract, Problem> {
    let Some(raw) = raw else {
        return Err(invalid("has no time contract"));
    };
    if raw.abi_version != TIME_ABI_VERSION {
        return Err(Problem::Format(format!(
            "has a time contract of time ABI version {}",
            raw.abi_version
        )));
    }
    let host_clock = HostClock::parse(&raw.host_clock).ok_or_else(|| {
        invalid(format!(
            "has a time contract of the unknown host clock {:?}",
            raw.host_clock
        ))
    })?;
    let identity = |bytes: &[u8], what: &str| {
        <[u8; HOST_IDENTITY_LEN]>::try_from(bytes).map_err(|_| {
            invalid(format!(
                "has a time contract whose {what} is {} bytes, not {HOST_IDENTITY_LEN}",
                bytes.len()
            ))
        })
    };
    Ok(TimeContract {
        tsc_frequency_hz: raw.tsc_hz,
        tsc_tolerance_ppm: raw.tolerance_ppm,
        apic_frequency_hz: raw.apic_hz,
        capture_tsc: raw.capture_tsc,
        capture_utc_ns: raw.capture_utc_ns,
        capture_monotonic_ns: raw.capture_monotonic_ns,
        host_clock,
        host_id: identity(&raw.host_id, "host identity")?,
        boot_id: BootId::from_bytes(identity(&raw.boot_id, "boot identity")?),
        lineage: raw.lineage,
        cut_to_anchor_ns: raw.cut_to_anchor_ns,
    })
}

/// Checks the decoded CPU profile record `raw`, and returns the profile.
fn check_cpu_profile(raw: Option<RawCpuProfile>) -> Result<CpuProfile, Problem> {
    let Some(raw) = raw else {
        return Err(invalid("has no CPU profile"));
    };
    let (vendor, generation, revision) = parse_profile_id(&raw.id).ok_or_else(|| {
        invalid(format!(
            "has the CPU profile {:?}, which is not VENDOR.GENERATION.vREVISION",
            raw.id
        ))
    })?;
    let digest = <[u8; SHA256_LEN]>::try_from(raw.digest.as_slice())
        .map_err(|_| invalid("has a CPU profile whose digest is not 32 bytes"))?;
    Ok(CpuProfile {
        vendor,
        generation,
        revision,
        digest,
        effective_cpuid: raw.effective_cpuid,
    })
}

/// Checks the decoded sandbox blocks `raw`: a template's read-only `distro`, whose identity is
/// unbound, then its fresh scratch. Returns their geometries, which [`Machine::problem`] checks.
fn check_blocks(
    raw: Vec<RawBlock>,
    tier: SnapshotTier,
    command_line: &str,
) -> Result<SnapshotDisks, Problem> {
    let geometry = |block: &RawBlock| BlockGeometry {
        length: block.geometry.0,
        logical_block_size: block.geometry.1,
        physical_block_size: block.geometry.2,
    };
    if tier != SnapshotTier::Platform {
        if SnapshotTier::command_line(command_line).map_err(invalid)? != tier {
            return Err(invalid(
                "has a tier that differs from its nvx_snapshot_tier token",
            ));
        }
        let upper: Vec<_> = command_line
            .split_ascii_whitespace()
            .filter(|token| {
                token
                    .split('=')
                    .next()
                    .is_some_and(|name| name.replace('-', "_") == "nvx_overlay_upper")
            })
            .collect();
        let ram = match upper.as_slice() {
            [] => false,
            ["nvx_overlay_upper=ramfs"] => true,
            _ => return Err(invalid("requires exactly one canonical RAM upper token")),
        };
        if ram
            && command_line.split_ascii_whitespace().any(|token| {
                token
                    .split('=')
                    .next()
                    .is_some_and(|name| name.replace('-', "_") == "nvx_scratch")
            })
        {
            return Err(invalid("a RAM upper must have no scratch token"));
        }
        let generation = |block: &RawBlock| -> Result<StorageGenerationId, Problem> {
            if block.identity_kind != "generation" {
                return Err(invalid(
                    "workload blocks require storage generation identities",
                ));
            }
            let bytes = block
                .identity
                .as_slice()
                .try_into()
                .map_err(|_| invalid("a storage generation must be 16 bytes"))?;
            StorageGenerationId::from_bytes(bytes).map_err(|error| invalid(error.message()))
        };
        let Some(distro) = raw.first() else {
            return Err(invalid("workload snapshots require a bound distro"));
        };
        if distro.role != "distro"
            || !distro.read_only
            || !distro.artifact.is_empty()
            || !distro.restore_mode.is_empty()
        {
            return Err(invalid(
                "workload snapshots require one read-only bound distro",
            ));
        }
        let generation_id = generation(distro)?;
        if ram {
            if raw.len() != 1 {
                return Err(invalid("a RAM upper must have no scratch or extra blocks"));
            }
            return Ok(SnapshotDisks::RamUpper {
                distro: geometry(distro),
                generation: generation_id,
            });
        }
        let [_, scratch] = raw.as_slice() else {
            return Err(invalid(
                "a paired upper requires exactly distro and scratch",
            ));
        };
        if scratch.role != "scratch" || scratch.read_only || scratch.artifact != "scratch.img" {
            return Err(invalid(
                "a paired upper requires writable scratch with artifact scratch.img",
            ));
        }
        if generation(scratch)? != generation_id {
            return Err(invalid(
                "workload blocks do not share one storage generation",
            ));
        }
        let restore_mode = match scratch.restore_mode.as_str() {
            "" | "private-copy" => ScratchRestoreMode::PrivateCopy,
            "copy-on-write" => ScratchRestoreMode::CopyOnWrite,
            "direct-claimed" if tier == SnapshotTier::InstanceCheckpoint => {
                ScratchRestoreMode::DirectClaimed
            }
            _ => {
                return Err(invalid(
                    "a workload upper requires private-copy or copy-on-write scratch",
                ));
            }
        };
        return Ok(SnapshotDisks::Paired {
            distro: geometry(distro),
            scratch: geometry(scratch),
            generation: generation_id,
            restore_mode,
        });
    }
    let not_template = || {
        invalid(
            "is not a template's: its sandbox blocks are not a read-only distro whose identity is \
             unbound and a fresh scratch",
        )
    };
    let [distro, scratch]: [RawBlock; 2] = raw.try_into().map_err(|_| not_template())?;
    let is = |block: &RawBlock, role: &str, read_only: bool, identity_kind: &str| {
        block.role == role
            && block.read_only == read_only
            && block.identity_kind == identity_kind
            && block.identity.is_empty()
            && block.artifact.is_empty()
            && block.restore_mode.is_empty()
    };
    if !is(&distro, "distro", true, "unbound") || !is(&scratch, "scratch", false, "fresh") {
        return Err(not_template());
    }
    Ok(SnapshotDisks::Fresh {
        distro: geometry(&distro),
        scratch: geometry(&scratch),
    })
}

/// Checks the decoded network `raw`, and returns the fixed NIC, which [`Machine::problem`]
/// checks.
fn check_network(raw: RawNetwork) -> Result<Nic, Problem> {
    let mac = |bytes: &[u8]| <[u8; MAC_LEN]>::try_from(bytes).ok();
    let (Some(guest_mac), Some(gateway_mac)) = (mac(&raw.guest_mac), mac(&raw.gateway_mac)) else {
        return Err(invalid("has a NIC whose MAC addresses are not 6 bytes"));
    };
    let prefix_length = u8::try_from(raw.prefix_length)
        .map_err(|_| invalid("has a NIC with an invalid prefix length"))?;
    let ipv6 = match (
        raw.ipv6.as_slice(),
        raw.ipv6_prefix_length,
        raw.ipv6_gateway.as_slice(),
    ) {
        ([], 0, []) => None,
        (address, prefix_length, gateway) => {
            let (Ok(address), Ok(prefix_length), Ok(gateway)) = (
                <[u8; 16]>::try_from(address),
                u8::try_from(prefix_length),
                <[u8; 16]>::try_from(gateway),
            ) else {
                return Err(invalid("has a NIC with an invalid IPv6 identity"));
            };
            Some(Ipv6Identity {
                address: Ipv6Addr::from(address),
                prefix_length,
                gateway: Ipv6Addr::from(gateway),
            })
        }
    };
    let digest = <[u8; SHA256_LEN]>::try_from(raw.policy_digest.as_slice())
        .map_err(|_| invalid("has a NIC whose policy digest is not 32 bytes"))?;
    Ok(Nic {
        profile: raw.profile,
        guest_mac,
        gateway_mac,
        ipv4: Ipv4Addr::from(raw.ipv4),
        prefix_length,
        gateway: Ipv4Addr::from(raw.gateway),
        ipv6,
        policy: PolicyIdentity {
            mode: raw.policy_mode,
            digest,
            required: raw.policy_required,
            encoding_version: raw.policy_encoding_version,
        },
    })
}

#[cfg(test)]
mod tests;
