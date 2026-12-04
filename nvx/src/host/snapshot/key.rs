//! The compatibility key of a snapshot, [`SnapshotKey`].

use std::fmt;

use sha2::{Digest, Sha256};

use super::CaptureContext;
use super::canonical::{CanonicalError, Reader, Writer};
use super::manifest::{
    BlockGeometry, CpuProfile, FORMAT_VERSION, Machine, Nic, SnapshotManifest, TIME_ABI_VERSION,
    TimeContract, parse_profile_id,
};
use super::{SnapshotDisks, SnapshotTier, WorkloadSnapshot, WorkloadUpper};
use crate::error::{Error, Result};
use crate::guest_restore;
use crate::hex::{parse_hex, write_hex};
use crate::host::config::{ConsoleAttachment, DiskCapture, check_setting};
use crate::host::runtime::{Hypervisor, RuntimeIdentity};
use crate::host::sandbox::mount::MOUNT_TAG;

mod codec;
mod workload;

use codec::{read_machine, read_runtime, read_time, write_machine, write_runtime, write_time};

pub use crate::host::config::Invariants;

/// The domain of a key's identity: the bytes that precede its canonical encoding in the digest.
const KEY_DOMAIN: &[u8] = b"nvx snapshot key\0";

/// The generation of a CPU profile that a host derives, rather than a built-in one.
const HOST_GENERATION: &str = "host";

/// The versions of the representations through which a template's clones are restored, which
/// its runtime identity does not record: OpenVMM's snapshot format, the schema of its saved
/// device state, and its time ABI, and the guest-restore record that this crate writes to clones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Contracts {
    /// The version of OpenVMM's snapshot format, which the manifest decoder reads.
    snapshot: u64,
    /// The version of the schema of the saved device state that the manifest records, which
    /// OpenVMM alone interprets.
    device_state: u64,
    /// The version of OpenVMM's time ABI, which the manifest decoder reads.
    time: u64,
    /// [`guest_restore::VERSION`], as a `u64`, as the other versions are.
    activation: u64,
}

impl Contracts {
    /// Returns the versions of the capture whose manifest is `manifest`: the snapshot format and
    /// time ABI that the decoder read it in, the schema of its saved device state, and the
    /// guest-restore record that this crate writes.
    fn of(manifest: &SnapshotManifest) -> Self {
        Self {
            snapshot: FORMAT_VERSION,
            device_state: manifest.device_state_schema.into(),
            time: TIME_ABI_VERSION.into(),
            activation: guest_restore::VERSION.into(),
        }
    }

    /// Writes the versions.
    fn write(&self, writer: &mut Writer) {
        for version in [self.snapshot, self.device_state, self.time, self.activation] {
            writer.u64(version);
        }
    }

    /// Reads the versions.
    fn read(reader: &mut Reader<'_>) -> Result<Self, CanonicalError> {
        Ok(Self {
            snapshot: reader.u64("the snapshot format version")?,
            device_state: reader.u64("the device-state schema version")?,
            time: reader.u64("the time ABI version")?,
            activation: reader.u64("the activation contract version")?,
        })
    }
}

/// Returns the SHA-256 digest of `bytes` after `domain`.
fn digest(domain: &[u8], bytes: &[u8]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(domain);
    digest.update(bytes);
    digest.finalize().into()
}

/// Declares a 32-byte identity: the domain-separated SHA-256 digest of a canonical encoding.
macro_rules! identity {
    ($(#[$attribute:meta])* $name:ident, $what:literal) => {
        $(#[$attribute])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name([u8; 32]);

        impl $name {
            /// Returns the identity whose bytes are `bytes`.
            pub const fn from_bytes(bytes: [u8; 32]) -> Self {
                Self(bytes)
            }

            /// Returns the bytes of the identity.
            pub const fn as_bytes(&self) -> &[u8; 32] {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write_hex(formatter, &self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, concat!(stringify!($name), "({})"), self)
            }
        }

        impl std::str::FromStr for $name {
            type Err = Error;

            /// Parses the text form of the identity, 64 hexadecimal digits, failing with
            /// [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) for anything else.
            fn from_str(text: &str) -> Result<Self> {
                parse_hex(text).map(Self).ok_or_else(|| {
                    Error::unsupported(format!(
                        concat!("{:?} is not ", $what, ", which is 64 hexadecimal digits"),
                        text
                    ))
                })
            }
        }
    };
}

identity!(
    /// The compatibility identity of a [`SnapshotKey`]: the SHA-256 digest of its canonical
    /// compatibility projection, after the domain `nvx snapshot key` and a NUL. Capture-time
    /// anchors and the workload section beyond tier and policy do not contribute to it.
    ///
    /// Its text form, which `Display` writes and `FromStr` parses, is 64 lowercase hexadecimal
    /// digits; parsing also accepts uppercase ones.
    KeyIdentity,
    "a template key's identity"
);

/// The canonical encoding of a template's invariant settings, which its key holds.
impl Invariants {
    /// Writes the settings: a list of names and values.
    fn write(&self, writer: &mut Writer) {
        let settings: Vec<(&str, &str)> = self.iter().collect();
        writer.list(&settings, |writer, (name, value)| {
            writer.text(name);
            writer.text(value);
        });
    }

    /// Reads the settings, which must be in the strict order of their names.
    fn read(reader: &mut Reader<'_>) -> Result<Self, CanonicalError> {
        let settings = reader.list(Self::MAX_SETTINGS, "the invariant settings", |reader| {
            let name = reader.text(Self::MAX_NAME_LEN, "the name of a setting")?;
            let value = reader.text(Self::MAX_VALUE_LEN, "the value of a setting")?;
            check_setting(name, value).map_err(CanonicalError::new)?;
            Ok((name.to_owned(), value.to_owned()))
        })?;
        if settings.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
            return Err(CanonicalError::new(
                "the invariant settings are not in the strict order of their names",
            ));
        }
        settings
            .iter()
            .try_fold(Self::new(), |settings, (name, value)| {
                settings.with(name, value)
            })
            .map_err(|error| CanonicalError::new(error.message()))
    }
}

/// Returns why `profile` is no request of OpenVMM's `--cpu-profile`, which a capture makes:
/// `auto`, `host`, or a profile ID, `VENDOR.GENERATION.vREVISION`. Returns `None` for a request.
fn cpu_profile_problem(profile: &str) -> Option<String> {
    (profile != "auto" && profile != "host" && parse_profile_id(profile).is_none()).then(|| {
        format!(
            "CPU profile {profile:?} must be \"auto\", \"host\", or a profile ID, \
             VENDOR.GENERATION.vREVISION"
        )
    })
}

/// Returns whether a CPU-profile request names the captured effective profile.
pub(super) fn cpu_profile_matches(profile: &CpuProfile, requested: &str) -> bool {
    match requested {
        "auto" => true,
        "host" => profile.generation == HOST_GENERATION,
        requested => profile.id() == requested,
    }
}

/// Returns the guest's network on `nic`, its IPv4 address and prefix length, in its canonical
/// form.
fn guest_network_of(nic: &Nic) -> String {
    format!("{}/{}", nic.ipv4, nic.prefix_length)
}

/// The key of a snapshot: a canonical, versioned projection of the small metadata
/// that decides which clones a template can serve, and on which hosts.
///
/// A key holds, and nothing else:
///
/// - **Runtime and contracts:** the identities of OpenVMM, the guest kernel, and the guest
///   initramfs, and the compatibility identity that the caller names in its
///   [`RuntimeIdentity`]; and the versions of the key's encoding, of OpenVMM's snapshot format,
///   saved device state, and time ABI, and of the guest-restore record.
/// - **CPU and time:** the backend; the CPU profile's vendor, generation, revision, and the digest
///   of its canonical document, and the effective CPUID; the processor topology; and the TSC and
///   LAPIC timer rates that the time contract declares, and its rate policy, the tolerance of a
///   restoring host's TSC rate. The time ABI version is the time contract's.
/// - **Resources:** the processor capacity and the processors online at boot; the RAM at boot,
///   its capacity, the size of the blocks in which a restore expands it, and the ranges of both.
/// - **Boot:** the exact effective kernel command line, and its digest.
/// - **Disks:** the length and block sizes of the `distro`, which is the capacity of every clone's
///   image, and of the scratch.
/// - **Devices and isolation:** each device's ID, kind, state unit, transport, address ranges,
///   interrupt, features, and queues, and the interrupt delivery of the virtio devices; the
///   filesystem slot's version and tag; whether there is a NIC, and the fixed NIC's profile, MAC
///   addresses, addresses, prefixes, and gateways, with the identity of the network policy that
///   OpenVMM enforced there at the capture, the complete deny-all policy, which every restore of
///   the template replaces with its clone's own; and the template's [`Invariants`], its other
///   invariant isolation and resource settings.
///
/// The complete capture [`TimeContract`] is retained and encoded with the key, including its
/// anchor, host, boot and lineage counter, but those per-capture fields are not part of the
/// compatibility identity. The capture's creation time and artifact lengths remain in
/// [`SnapshotManifest`]. Nothing of a clone is part of the key: its image, upper, export, network
/// policy and settings, identity, or activation targets in a platform key. So a template with a NIC serves the
/// clones of every network policy at its guest's address.
///
/// The key comes from metadata alone: the artifacts' identities that their install metadata
/// records, the capture's inputs, and its manifest. It never reads or digests a binary,
/// an image, the RAM, or the saved state. A runtime that changes any of its artifacts therefore
/// makes templates of a new key, and restores none of the old key's: they are captured again.
///
/// Its [`identity`](Self::identity) is the SHA-256 digest of its
/// canonical compatibility prefix, after a domain that no other digest of this crate shares.
/// [`to_bytes`](Self::to_bytes) appends the per-capture time fields to that prefix.
/// Workload keys additionally persist their authoritative workload section; only its tier and
/// policy enter compatibility, not the storage generation, random artifact ID or projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotKey {
    /// The required workload section, absent only for a platform key.
    workload: Option<WorkloadSnapshot>,
    /// The runtime: OpenVMM, the guest kernel and initramfs, and the caller's compatibility.
    runtime: RuntimeIdentity,
    /// The versions of the representations through which clones are restored.
    contracts: Contracts,
    /// The machine, as the manifest describes it.
    machine: Machine,
    /// The tag of the filesystem slot.
    filesystem_tag: String,
    /// The invariant settings beyond the machine.
    invariants: Invariants,
    /// The complete time contract of this particular capture.
    time: TimeContract,
}

/// The checked inputs of a capture, which its context holds.
struct CaptureInputs<'a> {
    /// The runtime's artifact and compatibility identities.
    runtime: &'a RuntimeIdentity,
    /// The requested backend.
    hypervisor: Hypervisor,
    /// The requested CPU profile.
    cpu_profile: &'a str,
    /// The processor capacity.
    processors: u64,
    /// The processors online at boot.
    boot_processors: u64,
    /// The RAM at boot, in bytes.
    memory: u64,
    /// The RAM capacity, in bytes.
    memory_capacity: u64,
    /// The placeholder image's geometry.
    distro: &'a BlockGeometry,
    /// The dormant scratch's geometry.
    scratch: Option<&'a BlockGeometry>,
    /// The caller-vouched workload binding and captured configuration.
    workload: Option<WorkloadSnapshot>,
    /// The effective boot-console attachment of the capture.
    console: ConsoleAttachment,
    /// The resolved NIC address, without a network policy.
    guest_network: Option<String>,
    /// The caller's invariant settings.
    invariants: &'a Invariants,
}

impl SnapshotKey {
    /// Version of the canonical encoding of a key, its first two bytes.
    ///
    /// The saved `nvx_snapshot_tier` token selects the disk layout in place. Platform bytes are
    /// unchanged; workload keys carry optional scratch geometry and a required workload section.
    /// There is no separate legacy reader.
    ///
    /// Version 1 omits the guest build, appends the complete capture-time contract, and holds
    /// the snapshot's NIC, if it has one, with the identity of the complete
    /// deny-all policy under which the capture attached it, but no network policy of its clones.
    /// Its runtime holds the caller's compatibility identity, and no version of a contract that
    /// the caller drives its guest through. It has not been released, so no key that an earlier
    /// build encoded is supported. There is no migration.
    pub const VERSION: u16 = 1;

    /// Most bytes of a key's canonical encoding: what the largest key that a manifest of at most
    /// [`MAX_MANIFEST_LEN`](super::MAX_MANIFEST_LEN) bytes can describe takes, with room to spare.
    pub const MAX_LEN: usize = 256 * 1024;

    /// Derives the key from the checked creation context and OpenVMM's validated manifest.
    pub(super) fn from_capture(
        context: &CaptureContext,
        manifest: &SnapshotManifest,
    ) -> Result<Self> {
        context.capture.check()?;
        let cpu_profile = context.cpu_profile.as_deref().unwrap_or("auto");
        if let Some(problem) = cpu_profile_problem(cpu_profile) {
            return Err(Error::unsupported(problem));
        }
        let bytes = |mib: u64| {
            super::mib_bytes(mib)
                .ok_or_else(|| Error::unsupported("capture memory in MiB overflows bytes"))
        };
        let (image, scratch, workload) = match &context.capture.disks {
            DiskCapture::Fresh { image, scratch } => (image, Some(scratch), None),
            DiskCapture::Live {
                tier,
                image,
                scratch,
                generation_id,
                artifact_id,
                workload,
            } => (
                image,
                scratch.as_ref(),
                Some(WorkloadSnapshot {
                    tier: *tier,
                    restore_policy: tier.workload_policy().ok_or_else(|| {
                        Error::unsupported("a live capture requires a workload family")
                    })?,
                    generation_id: *generation_id,
                    artifact_id: *artifact_id,
                    projection: workload.as_ref().clone(),
                }),
            ),
        };
        Self::from_inputs(
            CaptureInputs {
                runtime: &context.runtime,
                hypervisor: context.hypervisor,
                cpu_profile,
                processors: context.capture.processors.capacity,
                boot_processors: context.capture.processors.boot,
                memory: bytes(context.capture.memory.boot)?,
                memory_capacity: bytes(context.capture.memory.capacity)?,
                distro: image,
                scratch,
                workload,
                console: context.console,
                guest_network: context.nic.map(|nic| nic.guest_network.to_string()),
                invariants: &context.capture.invariants,
            },
            manifest,
        )
    }

    /// Checks the manifest's machine against the capture's inputs and takes its effective shape.
    fn from_inputs(class: CaptureInputs<'_>, manifest: &SnapshotManifest) -> Result<Self> {
        let machine = &manifest.machine;
        let mismatch = |found: String, requested: String| {
            Err(Error::io(format!(
                "the capture does not match its class: {found}, but the class requests \
                 {requested}"
            )))
        };
        if machine.hypervisor != class.hypervisor {
            return mismatch(
                format!("its backend is {}", machine.hypervisor),
                class.hypervisor.to_string(),
            );
        }
        let profile = machine.cpu.id();
        // `auto` selects the built-in profile of the host's CPU, or falls back to a profile that
        // the host derives, whose generation is `host`, when no built-in profile serves it.
        let selected = cpu_profile_matches(&machine.cpu, class.cpu_profile);
        if !selected {
            return mismatch(
                format!("its CPU profile is {profile}"),
                class.cpu_profile.to_owned(),
            );
        }
        let boot_processors = match machine.boot_processors {
            0 => machine.processors,
            count => count,
        };
        if (u64::from(machine.processors), u64::from(boot_processors))
            != (class.processors, class.boot_processors)
        {
            let describe =
                |processors, online| format!("{processors} processors, {online} online at boot");
            return mismatch(
                format!(
                    "it has {}",
                    describe(u64::from(machine.processors), u64::from(boot_processors))
                ),
                describe(class.processors, class.boot_processors),
            );
        }
        if (machine.memory.boot, machine.memory.capacity) != (class.memory, class.memory_capacity) {
            let describe =
                |memory, capacity| format!("{memory} bytes of RAM, of a capacity of {capacity}");
            return mismatch(
                format!(
                    "it has {}",
                    describe(machine.memory.boot, machine.memory.capacity)
                ),
                describe(class.memory, class.memory_capacity),
            );
        }
        for (role, found, requested) in [
            ("distro", Some(machine.distro), Some(*class.distro)),
            ("scratch", machine.scratch, class.scratch.copied()),
        ] {
            if found != requested {
                return mismatch(
                    format!("its {role} geometry is {found:?}"),
                    format!("{requested:?}"),
                );
            }
        }
        let requested_network = class.guest_network;
        // An `Ipv4Cidr` displays a network in the canonical form that this writes.
        let found_network = machine.nic.as_ref().map(guest_network_of);
        if found_network != requested_network {
            let describe = |network: Option<String>| network.unwrap_or_else(|| "none".to_owned());
            return mismatch(
                format!("its NIC network is {}", describe(found_network)),
                describe(requested_network),
            );
        }
        match (&class.workload, manifest.tier()) {
            (None, SnapshotTier::Platform) => {}
            (Some(workload), SnapshotTier::WorkloadStart | SnapshotTier::InstanceCheckpoint) => {
                workload.check_manifest(manifest)?;
                let expected = match class.console {
                    ConsoleAttachment::Listener => "recreate-listener",
                    ConsoleAttachment::Disconnected => "discard-while-disconnected",
                };
                if !manifest.attachments.iter().any(|attachment| {
                    attachment.stable_id == "console:microvm-virtio0"
                        && attachment.reconnect_policy == expected
                }) {
                    return Err(Error::io(
                        "the live capture console differs from its checked attachment",
                    ));
                }
            }
            _ => {
                return Err(Error::io(
                    "the capture tier differs from its checked context",
                ));
            }
        }
        Ok(Self {
            workload: class.workload,
            runtime: class.runtime.clone(),
            contracts: Contracts::of(manifest),
            machine: machine.clone(),
            filesystem_tag: MOUNT_TAG.to_owned(),
            invariants: class.invariants.clone(),
            time: manifest.time().clone(),
        })
    }

    /// Returns the compatibility identity, excluding this capture's time anchors and identities.
    ///
    /// The rates and time ABI remain compatibility inputs. Different capture times may have
    /// different [`to_bytes`](Self::to_bytes) with the same identity.
    pub fn identity(&self) -> KeyIdentity {
        let mut writer = Writer::default();
        self.write_compatibility(&mut writer);
        KeyIdentity(digest(KEY_DOMAIN, &writer.finish()))
    }

    /// Returns the runtime: the identities of OpenVMM, the guest kernel, and the guest initramfs,
    /// and the compatibility identity that the caller named.
    pub fn runtime(&self) -> &RuntimeIdentity {
        &self.runtime
    }

    /// Checks the manifest's complete machine, the versions that the key records of it and of
    /// this crate's own representations, and the filesystem tag.
    pub(super) fn check_manifest(&self, manifest: &SnapshotManifest) -> Result<()> {
        if self.machine != manifest.machine
            || &self.time != manifest.time()
            || self.contracts != Contracts::of(manifest)
            || self.filesystem_tag != MOUNT_TAG
        {
            return Err(Error::io(
                "the snapshot key is not consistent with its manifest and this format's contracts",
            ));
        }
        match (&self.workload, manifest.tier()) {
            (None, SnapshotTier::Platform) => {}
            (Some(workload), _) => workload.check_manifest(manifest)?,
            _ => {
                return Err(Error::io(
                    "the workload manifest requires a workload key section",
                ));
            }
        }
        Ok(())
    }

    /// Returns the workload section, absent for a platform template.
    pub fn workload(&self) -> Option<&WorkloadSnapshot> {
        self.workload.as_ref()
    }

    /// Returns the captured tier.
    pub fn tier(&self) -> SnapshotTier {
        self.workload
            .as_ref()
            .map_or(SnapshotTier::Platform, |workload| workload.tier)
    }

    /// Returns the backend.
    pub fn hypervisor(&self) -> Hypervisor {
        self.machine.hypervisor
    }

    /// Returns this snapshot's complete capture-time contract, as recorded by its manifest.
    ///
    /// Its capture anchors, host, boot and lineage are persisted, but do not change the
    /// compatibility [`identity`](Self::identity).
    pub fn time(&self) -> &TimeContract {
        &self.time
    }

    /// Returns the ID of the CPU profile, `VENDOR.GENERATION.vREVISION`.
    pub fn cpu_profile(&self) -> String {
        self.machine.cpu.id()
    }

    /// Returns the processor capacity.
    pub fn processors(&self) -> u32 {
        self.machine.processors
    }

    /// Returns the processors online at boot, or 0 when a restore activates none, as when they
    /// are all online at boot.
    pub fn boot_processors(&self) -> u32 {
        self.machine.boot_processors
    }

    /// Returns the RAM at boot, in bytes.
    pub fn memory(&self) -> u64 {
        self.machine.memory.boot
    }

    /// Returns the RAM capacity, in bytes.
    pub fn memory_capacity(&self) -> u64 {
        self.machine.memory.capacity
    }

    /// Returns the size of the blocks in which a restore expands the RAM, in bytes.
    pub fn memory_block_size(&self) -> u64 {
        self.machine.memory.block_size
    }

    /// Returns the exact effective kernel command line.
    pub fn command_line(&self) -> &str {
        &self.machine.command_line
    }

    /// Returns the distro geometry: platform capacity, or the exact bound workload lower.
    pub fn distro(&self) -> BlockGeometry {
        self.machine.distro
    }

    /// Returns the scratch geometry, absent for a workload RAM upper.
    pub fn scratch(&self) -> Option<BlockGeometry> {
        self.machine.scratch
    }

    /// Returns whether the template has a NIC.
    pub fn has_network(&self) -> bool {
        self.machine.nic.is_some()
    }

    /// Returns the guest's network on the template's NIC, its IPv4 address and prefix length, in
    /// its canonical form, such as `10.0.0.2/24`, which OpenVMM restores from the snapshot with the
    /// NIC, or `None` for a template without a NIC. The template serves
    /// the clones of every network policy at that address.
    pub fn guest_network(&self) -> Option<String> {
        self.machine.nic.as_ref().map(guest_network_of)
    }

    /// Returns the tag of the filesystem slot, on which a clone's export is bound.
    pub fn filesystem_tag(&self) -> &str {
        &self.filesystem_tag
    }

    /// Returns the invariant settings beyond the machine.
    pub fn invariants(&self) -> &Invariants {
        &self.invariants
    }

    /// Returns the canonical persisted encoding, which [`from_bytes`](Self::from_bytes) reads.
    ///
    /// [`identity`](Self::identity) digests the compatibility prefix, items 1 through 8 below,
    /// excluding item 9's per-capture time fields.
    ///
    /// Version 1 holds, in order, each value encoded as the [module](super) describes:
    ///
    /// 1. [`VERSION`](Self::VERSION), a `u16`.
    /// 2. The runtime and contracts: the OpenVMM, kernel, and initramfs identities, and the
    ///    compatibility identity, texts; and the snapshot format, device-state schema, time ABI,
    ///    and guest-restore record versions, `u64`s.
    /// 3. CPU and time: the backend, a text, as OpenVMM spells it; the CPU profile's vendor and
    ///    generation, texts, its revision, a `u32`, and its digest, 32 bytes; the effective
    ///    CPUID, a byte string, as OpenVMM encodes it; the sockets, the dies of each socket, the
    ///    cores of each die, and the threads of each core, `u32`s, and the APIC IDs, a list of
    ///    `u32`s; the TSC rate and the LAPIC timer rate in Hz, `u64`s, and the rate tolerance in
    ///    parts per million, a `u32`.
    /// 4. Resources: the processor capacity and the processors online at boot, `u32`s; the RAM at
    ///    boot, its capacity, and its block size, `u64`s; and the ranges of the RAM at boot, then
    ///    those that a restore may add, each a list of ranges of a `u64` start and a `u64` length.
    /// 5. Boot: the effective command line, a text, and its SHA-256 digest, 32 bytes.
    /// 6. Disks: the `distro`'s length, a `u64`, and its logical and physical block sizes, `u32`s;
    ///    then the scratch's.
    /// 7. Devices and isolation: the interrupt delivery mode, a text, and the start and length of
    ///    the shared interrupt-status page, `u64`s; the devices, a list, each with its stable ID,
    ///    kind, state unit, and transport, texts, its address ranges, a list of an address space,
    ///    `mmio` or `pmio`, a text, a start, and a length, `u64`s, its optional interrupt, a
    ///    `u32`, its feature banks, a list of `u32`s, its queue count, a `u32`, and the largest
    ///    size of each queue, a list of `u32`s; the filesystem slot's version, a `u32`, and tag,
    ///    a text; the optional NIC, with its profile, a text, the guest's and the gateway's MAC
    ///    addresses, 6 bytes each, the guest's IPv4 address, 4 bytes, its prefix length, a `u8`,
    ///    the gateway's IPv4 address, 4 bytes, the optional IPv6 identity, with the guest's
    ///    address, 16 bytes, its prefix length, a `u8`, and the gateway's address, 16 bytes, and
    ///    the network policy's mode, a text, digest, 32 bytes, whether it is required, a boolean,
    ///    and encoding version, a `u32`.
    /// 8. The invariant settings, a list of names and values, each a text, in name order.
    /// 9. The capture-specific time contract: the capture TSC, UTC and monotonic anchors,
    ///    `u64`s; the host clock, a text; the host and boot identities, 16 bytes each; the lineage,
    ///    a `u32`; and the optional cut-to-anchor interval, a `u64`. The complete contract's rates
    ///    are already encoded in item 3.
    ///
    /// For a workload token, item 6 instead holds distro geometry, optional scratch geometry,
    /// then the required workload section: tier and policy texts, 16-byte storage generation,
    /// independent 16-byte random artifact ID, and the bounded typed workload projection.
    /// Only that section's tier and policy enter [`identity`](Self::identity); the rest is
    /// persisted authority, not compatibility. Platform keys retain every existing byte.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut writer = Writer::default();
        self.write_prefix(&mut writer, true);
        write_time(&mut writer, &self.time);
        writer.finish()
    }

    /// Writes exactly the compatibility prefix that the key's identity digests.
    fn write_compatibility(&self, writer: &mut Writer) {
        self.write_prefix(writer, false);
    }

    /// Writes a persisted prefix or its compatibility-only projection.
    fn write_prefix(&self, writer: &mut Writer, complete: bool) {
        writer.u16(Self::VERSION);
        write_runtime(writer, &self.runtime);
        self.contracts.write(writer);
        write_machine(
            writer,
            &self.machine,
            &self.filesystem_tag,
            self.workload.as_ref(),
            complete,
        );
        self.invariants.write(writer);
    }

    /// Reads a key from its canonical encoding, as [`to_bytes`](Self::to_bytes) writes it.
    ///
    /// The bytes must be the key's one encoding, of version [`VERSION`](Self::VERSION), with no
    /// value of another form than a key derived from a manifest has, and no byte left over.
    ///
    /// Fails with [`ErrorKind::Io`](crate::ErrorKind::Io) for a key of another version, and for
    /// bytes that are not such a key.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > Self::MAX_LEN {
            return Err(Error::io(format!(
                "a snapshot key of {} bytes is longer than the {} bytes that a key may hold",
                bytes.len(),
                Self::MAX_LEN
            )));
        }
        let mut reader = Reader::new(bytes);
        let malformed =
            |error: CanonicalError| Error::io(format!("the snapshot key is malformed: {error}"));
        let version = reader.u16("the version").map_err(malformed)?;
        if version != Self::VERSION {
            return Err(Error::new(
                crate::ErrorCode::FormatUnsupported,
                format!(
                    "the snapshot key has encoding version {version}; this build reads version {} \
                     only",
                    Self::VERSION
                ),
            ));
        }
        let read = |reader: &mut Reader<'_>| -> Result<Self, CanonicalError> {
            let runtime = read_runtime(reader)?;
            let contracts = Contracts::read(reader)?;
            let (machine, filesystem_tag, workload) = read_machine(reader)?;
            let invariants = Invariants::read(reader)?;
            let time = read_time(reader, machine.rates)?;
            Ok(Self {
                runtime,
                contracts,
                machine,
                filesystem_tag,
                invariants,
                time,
                workload,
            })
        };
        let key = read(&mut reader).map_err(malformed)?;
        reader.finish().map_err(malformed)?;
        Ok(key)
    }
}

impl WorkloadSnapshot {
    /// Compares manifest-owned workload fields without scanning any artifact.
    pub(super) fn check_manifest(&self, manifest: &SnapshotManifest) -> Result<()> {
        self.projection.check_tier(self.tier)?;
        let mode = match (self.projection.root.upper, manifest.disks()) {
            (WorkloadUpper::Ram { .. }, SnapshotDisks::RamUpper { .. }) => true,
            (
                WorkloadUpper::Scratch { restore_mode, .. },
                SnapshotDisks::Paired {
                    restore_mode: captured,
                    ..
                },
            ) => restore_mode == captured,
            _ => false,
        };
        if self.tier != manifest.tier()
            || self.restore_policy != manifest.restore_policy()
            || Some(self.generation_id) != manifest.disks().generation()
            || !mode
            || self.projection.network.is_some() != manifest.machine.nic.is_some()
            || self.projection.lower.image.length != manifest.disks().distro().length
        {
            return Err(Error::io("the workload key differs from its manifest"));
        }
        self.projection
            .check_command_line(&manifest.machine.command_line)
    }
}

#[cfg(test)]
mod tests;
