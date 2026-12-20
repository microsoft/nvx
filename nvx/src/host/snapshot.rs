//! Strict snapshot directories, compatibility keys, manifests and restore-time eligibility.
//!
//! [`Snapshot::open`] checks the one snapshot format without reading its informational
//! description. The caller keeps the directory and its entries private and immutable while
//! using the opened snapshot.
//!
//! [`finish_capture`] validates an exited capture and writes its key and informational
//! description without publishing or removing any VM-directory entry.
//! [`finish_workload_capture`] checks and relocates an exited live capture's distinct output.
//!
//! [`SnapshotKey`] derives a compatibility key from a capture's context and manifest.
//! [`SnapshotManifest::read`] reads the manifest that OpenVMM wrote, and
//! [`TimeContract::eligibility`] checks its restore window at a [`HostTime`].
//! [`Snapshot::accepts`] checks a requested VM against that verified metadata.
//!
//! # Canonical encoding
//!
//! A key has one canonical encoding, which [`SnapshotKey::to_bytes`] writes. Its [`KeyIdentity`]
//! digests its compatibility projection, excluding capture-time anchors and identities, and the
//! workload section beyond tier and policy, with SHA-256 after a domain of its own.
//! The encoding starts with its version, and each value in
//! it has exactly one encoding:
//!
//! - An integer is its fixed number of little-endian bytes: one for a `u8`, two for a `u16`, four
//!   for a `u32`, and eight for a `u64`.
//! - A boolean is one byte, 0 or 1.
//! - A byte string of fixed length, such as a digest or an address, is its bytes.
//! - A byte string of variable length is its length, a `u32`, then its bytes. A text is the byte
//!   string of its UTF-8 encoding.
//! - An optional value is one byte: 0 without the value, and 1 before it.
//! - A list is its count, a `u32`, then its items in order.
//!
//! [`SnapshotKey::from_bytes`] refuses any other encoding, and bytes left after it. The vectors
//! in `tests/vectors/snapshot-key-v1.txt` fix version 1 of a key's encoding.

#[cfg(target_os = "linux")]
pub(in crate::host) mod blockless;
mod canonical;
mod capture;
pub(super) mod eligibility;
pub(super) mod key;
pub(super) mod manifest;
#[cfg(any(test, all(feature = "cli", target_os = "linux")))]
pub(in crate::host) mod saved_state;
#[cfg(test)]
pub(crate) mod tests;
mod wire;

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::host::config::{
    CaptureConfig, ConsoleAttachment, LayeredRoot, MEMORY_BLOCK_MIB, NicConfig, PROCESSOR_COUNTS,
    RootConfig, UpperConfig, VmConfig,
};
use crate::host::paths::{absolute, normalized};
use crate::host::runtime::{Hypervisor, Runtime, RuntimeIdentity};
use crate::host::{filesystem, platform, sandbox, seal};
use crate::net::Ipv4Cidr;
use crate::{Error, Result};

#[cfg(target_os = "linux")]
pub use self::blockless::{
    BlocklessCaptureError, BlocklessCaptureEvidence, BlocklessCapturedSnapshot,
    BlocklessRestoreIdentity, BlocklessSnapshot, CaptureFile, CaptureInventory,
    MAX_BLOCKLESS_METADATA_LEN, MAX_CAPTURE_FILES, P1M_OPENVMM_COMMIT, P1M_OPENVMM_SHA256,
    finish_blockless_capture,
};
#[cfg(feature = "cli")]
pub(in crate::host) use self::capture::InstanceOutputIdentity;
pub(super) use self::capture::check_snapshot;
pub use self::capture::{
    CapturedSnapshot, WORKLOAD_OUTPUT_DIR, finish_capture, finish_workload_capture,
};
#[cfg(all(feature = "cli", target_os = "linux"))]
pub(in crate::host) use self::capture::{InstanceOutput, finish_instance_capture};
pub use self::eligibility::{Downtime, DowntimeSource, Eligibility, HostTime, MAX_DOWNTIME_NS};
pub use self::key::{Invariants, KeyIdentity, SnapshotKey};
#[cfg(target_os = "linux")]
pub use self::manifest::blockless::{BlocklessCaptureContext, BlocklessSnapshotManifest};
pub use self::manifest::{
    BlockGeometry, HostClock, MANIFEST_NAME, MAX_MANIFEST_LEN, SnapshotArtifact, SnapshotManifest,
    TimeContract,
};
pub use crate::host::config::snapshot::{
    RestorePolicy, ScratchRestoreMode, SnapshotDisks, SnapshotTier, StorageGenerationId,
};
pub use crate::host::config::workload::{
    BindingFormat, CapturedHostLoopback, CapturedNetworkPolicy, CapturedProxy, DistroBindingRecord,
    MAX_WORKLOAD_HOOK_LEN, WorkloadArtifactId, WorkloadProjection, WorkloadRoot, WorkloadSnapshot,
    WorkloadUpper,
};
pub use crate::host::seal::{
    FileId as BindingFileId, FileKind as BindingFileKind, FileSeal as BindingSeal,
    SealScheme as BindingSealScheme, SealTime as BindingTime,
};

/// The canonical snapshot key.
pub const KEY_FILE: &str = "key.bin";
/// The informational description, whose contents [`Snapshot::open`] never reads.
pub const DESCRIPTION_FILE: &str = "snapshot.json";
/// The directory of OpenVMM's manifest, RAM and saved state.
pub const OPENVMM_DIR: &str = "openvmm";
/// A live capture's OpenVMM output, directly beneath its VM directory.
pub const WORKLOAD_CAPTURE_DIR: &str = "openvmm-capture";

/// The checked configuration, effective devices and bindings of a capture.
///
/// [`crate::host::vm::Prepared::capture_context`] returns it after checking the cold disks or
/// an inherited workload restore plan. Callers choose whether and how to persist it; creation writes no context,
/// key or snapshot description into the VM directory. A live context additionally records its
/// bound lower and the original resolved policy in its workload projection; a platform context
/// holds no clone policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureContext {
    /// Capture resources, invariants and verified image and scratch geometries.
    pub(crate) capture: CaptureConfig,
    /// The attached NIC's resolved address, without the capture's deny-all policy.
    pub(crate) nic: Option<NicConfig>,
    /// The saved boot-console policy, preserved when a restore substitutes a listener.
    pub(crate) console: ConsoleAttachment,
    /// The identities of the runtime artifacts and their contracts.
    pub(crate) runtime: RuntimeIdentity,
    /// The backend selected for the capture.
    pub(crate) hypervisor: Hypervisor,
    /// The requested CPU profile, or OpenVMM's default.
    pub(crate) cpu_profile: Option<String>,
}

/// A checked snapshot directory and its verified metadata, which
/// [`vm::create`](crate::host::vm::create) restores a VM from.
///
/// The caller must keep the directory and its entries private and immutable while using this
/// value. Opening checks them once; it neither watches them nor holds their files open.
#[derive(Debug)]
pub struct Snapshot {
    /// The absolute directory path, with its components preserved rather than its links resolved.
    pub(crate) dir: PathBuf,
    /// The bounded canonical key checked against the manifest.
    key: SnapshotKey,
    /// The strictly parsed metadata of OpenVMM's snapshot.
    manifest: SnapshotManifest,
    /// The captured NIC's checked address, without a network policy.
    nic: Option<NicConfig>,
}

/// Strict stored metadata for either fixed workload family or a platform template.
///
/// Inspection grants no clone or launch authority. In particular, an instance artifact must
/// never be linked into a restore view. Managed instance consumption is not available yet.
#[derive(Debug)]
pub struct StoredSnapshot {
    /// The caller-stable private artifact directory.
    pub(crate) dir: PathBuf,
    /// The canonical metadata authority.
    key: SnapshotKey,
    /// OpenVMM's validated metadata.
    manifest: SnapshotManifest,
    /// The checked captured address, without a network policy.
    nic: Option<NicConfig>,
}

impl StoredSnapshot {
    /// Inspects the fixed inventory, key and manifest without preparing a restore.
    ///
    /// Uses the same private-directory, bounded metadata and exact artifact-length checks as
    /// [`Snapshot::open`], but also accepts instance-checkpoint metadata. Reads no RAM or disk
    /// body and retains no handles. The caller keeps all entries private and stable.
    pub fn open(dir: &Path) -> Result<Self> {
        Self::open_with(dir, false)
    }

    /// Inspects the transferred wrapper and its unpacked raw child, without clone authority.
    #[cfg(all(feature = "cli", target_os = "linux"))]
    pub(in crate::host) fn open_instance(wrapper: &Path, raw: &Path) -> Result<Self> {
        check_directory(wrapper, &[KEY_FILE, DESCRIPTION_FILE])?;
        let opened = Self::read_parts(wrapper.to_owned(), raw, false)?;
        if opened.key.tier() != SnapshotTier::InstanceCheckpoint {
            return Err(Error::unsupported(
                "owned restore requires instance-checkpoint",
            ));
        }
        Ok(opened)
    }

    /// Shares strict inventory checks, optionally rejecting resume before materialization parsing.
    fn open_with(dir: &Path, clone_only: bool) -> Result<Self> {
        let dir = absolute(&normalized(dir)).map_err(|error| entry_error(dir, error))?;
        check_directory(&dir, &[KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR])?;
        let raw = dir.join(OPENVMM_DIR);
        Self::read_parts(dir, &raw, clone_only)
    }

    /// Both inspectors use the same bounded metadata and fixed raw inventory.
    fn read_parts(dir: PathBuf, raw: &Path, clone_only: bool) -> Result<Self> {
        for path in [dir.join(KEY_FILE), dir.join(DESCRIPTION_FILE)] {
            check_file(&path)?;
        }
        let manifest = check_openvmm_with(raw, clone_only)?;
        let path = dir.join(KEY_FILE);
        let bytes = platform::open_regular(&path)
            .and_then(|file| {
                platform::read_at_most(file, SnapshotKey::MAX_LEN as u64, "a snapshot key")
            })
            .map_err(|error| entry_error(&path, error))?;
        let key = SnapshotKey::from_bytes(&bytes)?;
        key.check_manifest(&manifest)?;
        let nic = manifest
            .machine
            .nic
            .as_ref()
            .map(|nic| {
                Ipv4Cidr::new(nic.ipv4, nic.prefix_length)
                    .map(|guest_network| NicConfig { guest_network })
                    .map_err(|problem| {
                        Error::io(format!(
                            "the snapshot's captured NIC address is invalid: {problem}"
                        ))
                    })
            })
            .transpose()?;
        Ok(Self {
            dir,
            key,
            manifest,
            nic,
        })
    }

    /// Returns the checked canonical key.
    pub fn key(&self) -> &SnapshotKey {
        &self.key
    }

    /// Returns the strictly parsed manifest.
    pub fn manifest(&self) -> &SnapshotManifest {
        &self.manifest
    }

    /// The fixed captured address, without admitting network replacement.
    #[cfg(feature = "cli")]
    pub(in crate::host) fn nic(&self) -> Option<NicConfig> {
        self.nic
    }

    /// The consuming path's configuration/runtime equivalence, not a clone-type conversion.
    #[cfg(all(feature = "cli", target_os = "linux"))]
    pub(in crate::host) fn accepts_instance(
        &self,
        config: &VmConfig,
        runtime: &Runtime,
        now: &HostTime,
    ) -> Result<()> {
        if self.key.tier() != SnapshotTier::InstanceCheckpoint {
            return Err(Error::unsupported(
                "owned restore requires instance-checkpoint",
            ));
        }
        config.check()?;
        let RootConfig::Layered(root) = &config.root else {
            return Err(Error::unsupported(
                "an instance restore requires its captured layered root",
            ));
        };
        accepts_workload(&self.key, self.nic, config, root)?;
        if captured_console(&self.manifest)? == ConsoleAttachment::Listener
            && config.console != ConsoleAttachment::Listener
        {
            return Err(Error::unsupported(
                "instance boot console attachment policy changed",
            ));
        }
        accepts_runtime(&self.key, &self.manifest, runtime, now)
    }

    /// Converts metadata into clone-only authority, never for a resume tier.
    pub(in crate::host) fn into_clone(self) -> Result<Snapshot> {
        self.key.tier().require_clone()?;
        self.manifest.tier().require_clone()?;
        Ok(Snapshot {
            dir: self.dir,
            key: self.key,
            manifest: self.manifest,
            nic: self.nic,
        })
    }
}

impl Snapshot {
    /// Opens the one strict cloneable snapshot format without changing any entry.
    ///
    /// `dir` must be a private directory containing exactly [`KEY_FILE`], [`DESCRIPTION_FILE`]
    /// and [`OPENVMM_DIR`]. The latter must be a private directory containing exactly
    /// [`MANIFEST_NAME`], `memory.bin` and `state.bin`, plus `scratch.img` only for paired workload
    /// scratch. Every file must be regular, not a symbolic link or
    /// reparse point, and private to its owner. The manifest is read by
    /// [`SnapshotManifest::read`], its artifact lengths must match, and the bounded canonical
    /// key must be consistent with it. The description is required but its contents are never
    /// read, parsed or trusted.
    ///
    /// The caller must keep the directory and its entries private and immutable while using
    /// the returned snapshot. This check retains no open file handles or lock.
    ///
    /// Refuses instance-checkpoint artifacts with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported).
    /// Fails with [`ErrorKind::Io`](crate::ErrorKind::Io) for an unreadable or invalid directory,
    /// entry, length, key relationship or captured NIC address, and otherwise as
    /// [`SnapshotManifest::read`] and [`SnapshotKey::from_bytes`] do.
    pub fn open(dir: &Path) -> Result<Self> {
        StoredSnapshot::open_with(dir, true)?.into_clone()
    }

    /// Repeats the fixed-family fence at clone preparation boundaries.
    pub(in crate::host) fn require_clone(&self) -> Result<()> {
        self.key.tier().require_clone()?;
        self.manifest.tier().require_clone()
    }

    /// Returns the verified snapshot key.
    pub fn key(&self) -> &SnapshotKey {
        &self.key
    }

    /// Returns the strictly parsed OpenVMM manifest.
    pub fn manifest(&self) -> &SnapshotManifest {
        &self.manifest
    }

    /// Returns the captured NIC's presence and checked address, without a network policy.
    ///
    /// An unnamed restore address inherits this value. This accessor reads no snapshot entry.
    pub fn nic(&self) -> Option<NicConfig> {
        self.nic
    }

    /// Links the fixed snapshot inventory into a newly created restore view.
    ///
    /// The caller owns `destination` and records each successful link for rollback. Hard-link
    /// errors, including a different filesystem, retain their source; nothing is copied.
    pub(crate) fn link_restore_view(
        &self,
        destination: &Path,
        created: &mut Vec<PathBuf>,
    ) -> Result<()> {
        self.require_clone()?;
        for artifact in self.manifest.artifacts() {
            let name = artifact.name;
            let source = self.dir.join(OPENVMM_DIR).join(name);
            let path = destination.join(name);
            fs::hard_link(&source, &path).map_err(|error| {
                Error::io(format!(
                    "cannot hard-link snapshot artifact {} into restore view {}",
                    source.display(),
                    path.display()
                ))
                .with_source(error)
            })?;
            created.push(path);
        }
        Ok(())
    }

    /// Checks whether this snapshot can restore `config` under `runtime` at `now`.
    ///
    /// A platform restore requires a layered root, processors from the effective boot count to capacity in
    /// counts of 1, 2, 4 or 8, and memory from boot to capacity in multiples of 128 MiB.
    /// An encoded boot processor count of zero means the entire capacity is already online.
    /// The image must fit the placeholder with the same logical and physical block sizes;
    /// a scratch upper must have the dormant scratch's complete geometry.
    ///
    /// NIC presence must match. A named address must equal the captured address; an unnamed
    /// one inherits it. Network policies are not compared. The boot console follows its
    /// captured attachment policy: one captured as a listener, `recreate-listener`, restores
    /// only as a listener, and one captured disconnected, `discard-while-disconnected`, restores
    /// disconnected or with a listener, which keeps discarding the guest's output while no
    /// client is connected. Neither its device nor the control console proves this attachment.
    /// The runtime must use the captured backend and CPU profile, and have the same runtime
    /// identity. An omitted profile or `auto` names the captured profile; `host` also names it
    /// when that profile is host-derived.
    ///
    /// A workload restore instead requires exact captured resources, the same metadata-bound
    /// lower and geometry, root, upper, hostname, generated machine ID and original resolved
    /// egress policy. It takes no Boot, host shares, activation or policy overrides.
    /// [`UpperConfig::PairedSnapshot`] names no external scratch and is valid only for a paired
    /// workload contract; a RAM upper has no scratch. Instance checkpoints are refused on open.
    ///
    /// Reads only the requested image and scratch metadata, never the snapshot entries again.
    /// The caller keeps the snapshot private and immutable, as [`open`](Self::open) requires.
    ///
    /// Fails with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) for a compatibility
    /// refusal, with [`ErrorKind::Unavailable`](crate::ErrorKind::Unavailable) for an ineligible
    /// time contract, and with [`ErrorKind::Io`](crate::ErrorKind::Io) for disk I/O failures.
    pub fn accepts(&self, config: &VmConfig, runtime: &Runtime, now: &HostTime) -> Result<()> {
        self.accepts_configuration(config)?;
        accepts_runtime(&self.key, &self.manifest, runtime, now)
    }

    /// Checks whether this snapshot can restore `config` as [`accepts`](Self::accepts) checks it,
    /// but for the runtime and the time: what `config` and the snapshot decide alone, which every
    /// restore of `config` decides alike, under any runtime and at any time. These are the root,
    /// the processors, the memory, the image, the scratch, the NIC, and the boot console.
    ///
    /// Reads only the requested image and scratch metadata. Fails as [`accepts`](Self::accepts)
    /// fails for these.
    pub(in crate::host) fn accepts_configuration(&self, config: &VmConfig) -> Result<()> {
        self.require_clone()?;
        config.check()?;
        if matches!(
            &config.filesystem,
            Some(super::filesystem::FilesystemConfig::GuestAggregate(_))
        ) {
            return Err(Error::unsupported(
                "snapshot restore does not support a guest-managed aggregate",
            ));
        }
        let RootConfig::Layered(root) = &config.root else {
            return Err(Error::unsupported(
                "a snapshot restore requires a layered root",
            ));
        };
        if self.manifest.tier() == SnapshotTier::WorkloadStart {
            self.accepts_workload(config, root)?;
            return self.accepts_console(config);
        }
        if matches!(root.upper, UpperConfig::PairedSnapshot { .. }) {
            return Err(Error::unsupported(
                "a paired snapshot upper requires a paired workload snapshot",
            ));
        }
        let capacity = self.key.processors();
        let boot = match self.key.boot_processors() {
            0 => capacity,
            boot => boot,
        };
        if !PROCESSOR_COUNTS.contains(&config.processors)
            || config.processors < boot
            || config.processors > capacity
        {
            return Err(Error::unsupported(format!(
                "snapshot processors must be 1, 2, 4 or 8, from boot {boot} to capacity \
                 {capacity}, not {}",
                config.processors
            )));
        }
        let memory = mib_bytes(config.memory_mib).ok_or_else(|| {
            Error::unsupported("snapshot memory in MiB overflows its byte length")
        })?;
        if memory < self.key.memory() || memory > self.key.memory_capacity() {
            return Err(Error::unsupported(format!(
                "snapshot memory must be from boot {} to capacity {} bytes, not {memory}",
                self.key.memory(),
                self.key.memory_capacity()
            )));
        }
        if !config.memory_mib.is_multiple_of(MEMORY_BLOCK_MIB) {
            return Err(Error::unsupported(format!(
                "snapshot memory must be aligned to {MEMORY_BLOCK_MIB} MiB"
            )));
        }
        let image = restore_geometry(&root.image, "image")?;
        let placeholder = self.key.distro();
        if image.length > placeholder.length {
            return Err(Error::unsupported(format!(
                "snapshot image length {} exceeds the placeholder's {} bytes",
                image.length, placeholder.length
            )));
        }
        if image.logical_block_size != placeholder.logical_block_size
            || image.physical_block_size != placeholder.physical_block_size
        {
            return Err(Error::unsupported(format!(
                "snapshot image block sizes {image:?} differ from the placeholder's \
                 {placeholder:?}"
            )));
        }
        if let UpperConfig::Scratch { path, .. } = &root.upper {
            let scratch = restore_geometry(path, "scratch")?;
            let captured = self.key.scratch().ok_or_else(|| {
                Error::io("a platform snapshot requires dormant scratch geometry")
            })?;
            if scratch != captured {
                return Err(Error::unsupported(format!(
                    "snapshot scratch geometry {scratch:?} differs from the dormant scratch's {captured:?}",
                )));
            }
        }
        match (&config.network, self.nic()) {
            (None, Some(_)) | (Some(_), None) => {
                return Err(Error::unsupported(
                    "snapshot NIC presence differs from the requested VM's",
                ));
            }
            (Some(network), Some(captured)) => {
                if network
                    .guest_network
                    .is_some_and(|address| address != captured.guest_network)
                {
                    return Err(Error::unsupported(format!(
                        "snapshot NIC address must remain {}",
                        captured.guest_network
                    )));
                }
            }
            (None, None) => {}
        }
        self.accepts_console(config)
    }

    /// Checks exact workload settings without opening any caller-provided scratch.
    fn accepts_workload(&self, config: &VmConfig, root: &LayeredRoot) -> Result<()> {
        accepts_workload(&self.key, self.nic, config, root)
    }

    /// Returns the saved policy, which a substituted listener does not change on recapture.
    pub(in crate::host) fn captured_console(&self) -> Result<ConsoleAttachment> {
        captured_console(&self.manifest)
    }

    /// Checks the boot-console attachment policy shared by all supported tiers.
    fn accepts_console(&self, config: &VmConfig) -> Result<()> {
        if self.captured_console()? == ConsoleAttachment::Listener
            && config.console != ConsoleAttachment::Listener
        {
            return Err(Error::unsupported(
                "snapshot boot console attachment policy does not match the requested console",
            ));
        }
        Ok(())
    }

    /// Checks the captured backend without reading runtime artifacts.
    #[cfg(feature = "cli")]
    pub(in crate::host) fn accepts_hypervisor(&self, hypervisor: Hypervisor) -> Result<()> {
        accepts_hypervisor(&self.key, hypervisor)
    }
}

/// Shared fixed-workload checks; neither caller gains the other's launch authority.
fn accepts_workload(
    key: &SnapshotKey,
    nic: Option<NicConfig>,
    config: &VmConfig,
    root: &LayeredRoot,
) -> Result<()> {
    let workload = key
        .workload()
        .ok_or_else(|| Error::io("a workload snapshot requires its authoritative key section"))?;
    let projection = &workload.projection;
    if config.boot.is_some() || config.filesystem.is_some() {
        return Err(Error::unsupported(
            "workload restores take neither Boot nor host shares",
        ));
    }
    if config.processors != key.processors() || mib_bytes(config.memory_mib) != Some(key.memory()) {
        return Err(Error::unsupported(
            "workload restore processors and memory must exactly match the capture",
        ));
    }
    let upper = matches!(
        (&root.upper, projection.root.upper),
        (UpperConfig::Ram { .. }, WorkloadUpper::Ram { .. })
            | (
                UpperConfig::PairedSnapshot { .. },
                WorkloadUpper::Scratch { .. }
            )
    );
    if !upper || !projection.root.matches(&projection.lower, root)? {
        return Err(Error::unsupported(
            "workload restore must keep the captured bound root and upper",
        ));
    }
    if config.view.hostname != projection.hostname
        || config.view.machine_id != crate::protocol::view::MachineIdMode::Generated
    {
        return Err(Error::unsupported(
            "workload restores refuse captured identity overrides",
        ));
    }
    let policy = config
        .network
        .as_ref()
        .map(|network| CapturedNetworkPolicy::from_policy(&network.policy))
        .transpose()?;
    if policy != projection.network {
        return Err(Error::unsupported(
            "workload restore must keep the original captured egress policy",
        ));
    }
    match (&config.network, nic) {
        (Some(network), Some(nic))
            if network
                .guest_network
                .is_none_or(|address| address == nic.guest_network) => {}
        (None, None) => {}
        _ => {
            return Err(Error::unsupported(
                "workload restore NIC address must match the capture",
            ));
        }
    }
    let image = absolute(&normalized(&root.image)).map_err(|error| {
        Error::io("cannot resolve the workload restore lower").with_source(error)
    })?;
    if image != normalized(&projection.lower.path) {
        return Err(Error::unsupported(
            "workload restore must keep the captured lower binding",
        ));
    }
    let lower = projection.lower.check()?;
    let geometry = sandbox::block_geometry(&lower, &image, "bound workload lower")?;
    if geometry != key.distro() {
        return Err(Error::unsupported(
            "workload restore lower geometry must exactly match the capture",
        ));
    }
    Ok(())
}

/// Shared backend equivalence for clone and consuming preparation.
fn accepts_hypervisor(key: &SnapshotKey, hypervisor: Hypervisor) -> Result<()> {
    let captured = key.hypervisor();
    if hypervisor != captured {
        return Err(Error::unsupported(format!(
            "snapshot backend {captured} differs from the runtime's hypervisor {hypervisor}"
        )));
    }
    Ok(())
}

/// Shares runtime, requested profile and fresh time eligibility without changing family authority.
fn accepts_runtime(
    key: &SnapshotKey,
    manifest: &SnapshotManifest,
    runtime: &Runtime,
    now: &HostTime,
) -> Result<()> {
    accepts_hypervisor(key, runtime.hypervisor)?;
    if !key::cpu_profile_matches(
        &manifest.machine.cpu,
        runtime.cpu_profile.as_deref().unwrap_or("auto"),
    ) {
        return Err(Error::unsupported(format!(
            "snapshot CPU profile must remain {}",
            key.cpu_profile()
        )));
    }
    if &runtime.identity != key.runtime() {
        return Err(Error::unsupported(format!(
            "snapshot runtime identity differs in {:?}",
            key.runtime().differences(&runtime.identity)
        )));
    }
    let eligibility = manifest.time().eligibility(now);
    if !eligibility.is_eligible() {
        return Err(Error::unavailable(format!(
            "snapshot time contract is {eligibility}"
        )));
    }
    Ok(())
}
/// Returns the immutable boot-console policy, not a restore's substituted endpoint.
pub(in crate::host) fn captured_console(manifest: &SnapshotManifest) -> Result<ConsoleAttachment> {
    let console = manifest
        .attachments
        .iter()
        .find(|attachment| attachment.stable_id == "console:microvm-virtio0");
    match console.map(|attachment| attachment.reconnect_policy.as_str()) {
        Some("recreate-listener") => Ok(ConsoleAttachment::Listener),
        Some("discard-while-disconnected") => Ok(ConsoleAttachment::Disconnected),
        _ => Err(Error::unsupported(
            "snapshot boot console attachment policy is unsupported",
        )),
    }
}

/// The bytes in a mebibyte, the unit in which a VM's configuration and a capture give memory and
/// disk lengths.
pub(in crate::host) const MIB: u64 = 1024 * 1024;

/// Returns `mib` mebibytes in bytes, or `None` when that overflows a `u64`.
pub(in crate::host) fn mib_bytes(mib: u64) -> Option<u64> {
    mib.checked_mul(MIB)
}

/// Reads a requested regular disk's geometry without waiting for a Linux FIFO writer.
fn restore_geometry(path: &Path, description: &str) -> Result<BlockGeometry> {
    let file = seal::open_read(path).map_err(|error| {
        Error::io(format!(
            "cannot open snapshot restore {description} {}",
            path.display()
        ))
        .with_source(error)
    })?;
    let metadata = file.metadata().map_err(|error| {
        Error::io(format!(
            "cannot examine snapshot restore {description} {}",
            path.display()
        ))
        .with_source(error)
    })?;
    if !metadata.is_file() {
        return Err(Error::unsupported(format!(
            "the snapshot restore {description} {} is not a regular file",
            path.display()
        )));
    }
    sandbox::block_geometry(&file, path, description)
}

/// Adds the snapshot format's per-file owner-only checks to the legacy capture checks.
fn check_openvmm(path: &Path) -> Result<SnapshotManifest> {
    check_openvmm_with(path, false)
}

/// Shares per-file privacy checks while retaining the early clone-only tier refusal.
fn check_openvmm_with(path: &Path, clone_only: bool) -> Result<SnapshotManifest> {
    let manifest = if clone_only {
        capture::check_snapshot_with_policy(path, true)?
    } else {
        check_snapshot(path)?
    };
    for artifact in manifest.artifacts() {
        check_file(&path.join(artifact.name))?;
    }
    Ok(manifest)
}

/// Names the failing snapshot entry while retaining its I/O error.
fn entry_error(path: &Path, error: io::Error) -> Error {
    Error::io(format!("cannot examine snapshot entry {}", path.display())).with_source(error)
}

/// Checks one private directory and its exact fixed entry-name inventory.
fn check_directory(path: &Path, expected: &[&str]) -> Result<()> {
    if let Some(problem) =
        platform::check_snapshot_dir(path).map_err(|error| entry_error(path, error))?
    {
        return Err(Error::io(format!(
            "the snapshot directory {} {problem}",
            path.display()
        )));
    }
    let mut found = fs::read_dir(path)
        .and_then(|entries| {
            entries
                .map(|entry| Ok(entry?.file_name()))
                .collect::<io::Result<Vec<_>>>()
        })
        .map_err(|error| entry_error(path, error))?;
    let mut expected: Vec<OsString> = expected.iter().map(|name| OsString::from(*name)).collect();
    found.sort();
    expected.sort();
    if found != expected {
        return Err(Error::io(format!(
            "the snapshot directory {} holds {found:?}, not exactly {expected:?}",
            path.display()
        )));
    }
    Ok(())
}

/// Checks a regular private file from metadata alone, without reading its contents.
fn check_file(path: &Path) -> Result<fs::Metadata> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, READ_CONTROL,
        };

        fs::OpenOptions::new()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|error| entry_error(path, error))?
    };
    #[cfg(windows)]
    let metadata = file.metadata().map_err(|error| entry_error(path, error))?;
    #[cfg(not(windows))]
    let metadata = fs::symlink_metadata(path).map_err(|error| entry_error(path, error))?;
    if !metadata.is_file() || filesystem::is_reparse_point(&metadata) {
        return Err(Error::io(format!(
            "the snapshot entry {} is not a regular file, or is a link or reparse point",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        use super::sys::GROUP_AND_OTHER_BITS;

        if metadata.uid() != nix::unistd::Uid::effective().as_raw()
            || nix::sys::stat::Mode::from_bits_truncate(metadata.mode() as nix::libc::mode_t)
                .intersects(GROUP_AND_OTHER_BITS)
        {
            return Err(Error::io(format!(
                "the snapshot file {} is not private to the current user",
                path.display()
            )));
        }
    }
    #[cfg(windows)]
    if let Some(problem) =
        platform::private_file_problem(&file).map_err(|error| entry_error(path, error))?
    {
        return Err(Error::io(format!(
            "the snapshot file {} {problem}",
            path.display()
        )));
    }
    Ok(metadata)
}
