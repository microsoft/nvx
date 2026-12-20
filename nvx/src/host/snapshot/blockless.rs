//! Caller-owned flat blockless output and bounded, path-free restore identity.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::canonical::{Reader, Writer};
use super::{
    BlocklessCaptureContext, BlocklessSnapshotManifest, HostTime, MANIFEST_NAME, MAX_MANIFEST_LEN,
    WORKLOAD_CAPTURE_DIR, WORKLOAD_OUTPUT_DIR, capture, entry_error, manifest,
};
use crate::host::platform::{self, open_regular, read_at_most, sync_dir};
use crate::host::process::Exited;
use crate::host::runtime::{
    ArtifactIdentity, CompatibilityIdentity, MAX_IDENTITY_LEN, RuntimeIdentity,
};
use crate::host::vm_directory::{OUTCOME, VmDir};
use crate::{Error, Result};

/// Reviewed combined TAP/retirement source, also the SDK gitlink.
pub const P1M_OPENVMM_COMMIT: &str = "050287b376671912c99e28beea38ee9d116e7b21";
/// Digest of the single signed executable published for that source.
pub const P1M_OPENVMM_SHA256: &str =
    "f24e6a8304d70f90f64ae5ec2c69f2410131acbd4156f2ae2bcab14821a5f756";
/// SDK files leave one entry for the transport's handoff record in its 64-file view.
pub const MAX_CAPTURE_FILES: usize = 63;
/// Aggregate non-RAM metadata bound: the strict 1 MiB manifest and 256 MiB saved-state limits.
///
/// Both limits match the reviewed device's snapshot decoder. RAM has its exact captured length,
/// not this metadata allowance. The handoff identity has its separate [`BlocklessRestoreIdentity::MAX_LEN`].
pub const MAX_BLOCKLESS_METADATA_LEN: u64 = MAX_MANIFEST_LEN + manifest::MAX_STATE_LEN;

/// One plain, root-level file and its capture-time size, never a host path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureFile {
    /// Exact relative leaf; it is never renamed by the SDK.
    pub name: String,
    /// Bytes established by the capture contract.
    pub size: u64,
}

/// Bounded flat inventory, suitable for the transport without scans or layout mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureInventory(Vec<CaptureFile>);

impl CaptureInventory {
    /// Checks distinct portable leaves and representable sizes; accepts no reserved transport file.
    pub fn new(files: Vec<CaptureFile>) -> Result<Self> {
        let mut names = BTreeSet::new();
        if files.is_empty() || files.len() > MAX_CAPTURE_FILES {
            return Err(Error::unsupported(
                "capture inventory requires 1 to 63 SDK files",
            ));
        }
        for file in &files {
            if file.name.is_empty()
                || file.name.starts_with('.')
                || file.name.len() > 255
                || !file
                    .name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
                || matches!(
                    file.name.as_str(),
                    "nvx-handoff.json" | "complete" | "fs" | "rootfs" | "nvx"
                )
                || !names.insert(file.name.as_str())
                || file.size > i64::MAX as u64
            {
                return Err(Error::unsupported(
                    "capture inventory has an invalid name, count or size",
                ));
            }
        }
        Ok(Self(files))
    }

    /// Exact names and capture-time lengths, in SDK contract order.
    pub fn files(&self) -> &[CaptureFile] {
        &self.0
    }
}

/// Bounded restore identity binding exact manifest bytes to the capturing runtime.
///
/// Contains no paths, descriptors or credentials. It is not a reusable clone authorization;
/// the caller owns exclusive continuation claims and keeps the files private and immutable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlocklessRestoreIdentity {
    /// Published capture-runtime identities, excluding all artifact paths.
    runtime: RuntimeIdentity,
    /// Digest of the exact bounded capture manifest, including its time anchor.
    manifest: [u8; 32],
}

impl BlocklessRestoreIdentity {
    /// One SHA-256 plus four canonical text lengths and their decoder-bounded runtime identities.
    pub const MAX_LEN: usize = 32 + 4 * (4 + MAX_IDENTITY_LEN);

    /// Canonical bytes for a transport-owned handoff; no SDK metadata file is added.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut writer = Writer::default();
        writer.fixed(&self.manifest);
        for identity in [
            self.runtime.openvmm.as_str(),
            self.runtime.kernel.as_str(),
            self.runtime.initramfs.as_str(),
            self.runtime.compatibility.as_str(),
        ] {
            writer.text(identity);
        }
        writer.finish()
    }

    /// Strictly reads the bounded handoff identity, refusing truncated, trailing or unpinned input.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > Self::MAX_LEN {
            return Err(Error::unsupported(
                "blockless restore identity exceeds its decoder bound",
            ));
        }
        let decode = || {
            let mut reader = Reader::new(bytes);
            let manifest = reader.fixed("manifest identity")?;
            let mut texts = Vec::new();
            for _ in 0..4 {
                let bytes = reader.bytes(MAX_IDENTITY_LEN, "runtime identity")?;
                texts.push(
                    std::str::from_utf8(bytes)
                        .map_err(|error| super::canonical::CanonicalError::new(error.to_string()))?
                        .to_owned(),
                );
            }
            reader.finish()?;
            Ok::<_, super::canonical::CanonicalError>((manifest, texts))
        };
        let (manifest, texts) = decode().map_err(|error| {
            Error::unsupported(format!("invalid blockless restore identity: {error}"))
        })?;
        let identity = Self {
            manifest,
            runtime: RuntimeIdentity::new(
                ArtifactIdentity::new(texts[0].clone())?,
                ArtifactIdentity::new(texts[1].clone())?,
                ArtifactIdentity::new(texts[2].clone())?,
                CompatibilityIdentity::new(texts[3].clone())?,
            ),
        };
        check_runtime(&identity.runtime)?;
        Ok(identity)
    }

    /// The exact path-free runtime binding used for both capture and restore.
    pub fn runtime(&self) -> &RuntimeIdentity {
        &self.runtime
    }
}

/// An inspected flat blockless continuation, distinct from clone and layered snapshots.
#[derive(Debug)]
pub struct BlocklessSnapshot {
    /// The caller's immutable private flat restore source.
    pub(in crate::host) dir: PathBuf,
    /// Strictly decoded fixed machine and retired-slot contract.
    manifest: BlocklessSnapshotManifest,
    /// The caller-supplied binding checked against the manifest.
    identity: BlocklessRestoreIdentity,
    /// Exact contract-derived file lengths, without reading artifact bodies.
    inventory: CaptureInventory,
}

impl BlocklessSnapshot {
    /// Opens only the same flat SDK output and exact identity; reads metadata, never RAM.
    ///
    /// The caller retains exclusive continuation ownership and immutable private files.
    pub fn open(dir: &Path, identity: &BlocklessRestoreIdentity) -> Result<Self> {
        check_runtime(&identity.runtime)?;
        let (dir, manifest, bytes, inventory) = inspect(dir)?;
        if Sha256::digest(&bytes).as_slice() != identity.manifest {
            return Err(Error::unsupported(
                "blockless restore manifest identity differs",
            ));
        }
        Ok(Self {
            dir,
            manifest,
            identity: identity.clone(),
            inventory,
        })
    }

    /// Strict fixed-shape, retired-slot metadata.
    pub fn manifest(&self) -> &BlocklessSnapshotManifest {
        &self.manifest
    }

    /// Exact relative capture files; includes no completion or handoff record.
    pub fn inventory(&self) -> &CaptureInventory {
        &self.inventory
    }

    /// The path-free identity of this exact continuation.
    pub fn identity(&self) -> &BlocklessRestoreIdentity {
        &self.identity
    }
}

/// A committed public finish result. Publishing and exclusive claim transfer remain caller-owned.
#[derive(Debug)]
pub struct BlocklessCapturedSnapshot {
    /// Flat output leaf under the original VM directory, separate from all VM inputs and endpoints.
    pub output: PathBuf,
    /// Exact capture-time relative files and lengths, not a directory scan result.
    pub inventory: CaptureInventory,
    /// Bounded path-free binding for the same flat restore.
    pub identity: BlocklessRestoreIdentity,
}

/// What failed before public finish could establish committed output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlocklessCaptureEvidence {
    /// Exit/outcome or publication is missing or uncertain. Never infer rollback or retry capture.
    Uncertain,
    /// Successful device outcome, but incomplete, invalid or mismatched SDK output.
    Partial,
    /// The strict time ABI no longer admits restore. Inputs are retained.
    Expired,
    /// Destination time precedes the capture anchor. Inputs are retained.
    Early,
}

/// A failed finish retains every source and output, and never authorizes recapture or source resume.
#[derive(Debug)]
pub struct BlocklessCaptureError {
    /// Evidence, not a cleanup or rollback policy.
    pub evidence: BlocklessCaptureEvidence,
    /// Original SDK failure.
    pub source: Error,
}

impl std::fmt::Display for BlocklessCaptureError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "blockless capture {:?}: {}",
            self.evidence, self.source
        )
    }
}

impl std::error::Error for BlocklessCaptureError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Finishes only a successfully reported, exited capture from its original checked launch.
///
/// Checks the manifest-derived flat inventory and capture-time sizes before moving the distinct
/// `openvmm-capture` output to `capture`. Writes no key, nested directory or completion file.
/// A failed finish preserves all inputs; a failed final sync can be retried against the same
/// output, original context and exit proof. EOF, missing reports and refused captures never commit.
/// The caller associates `exited` with this producing VM, as for [`super::finish_capture`].
pub fn finish_blockless_capture(
    dir: &VmDir,
    context: &BlocklessCaptureContext,
    _exited: &Exited,
    cpu_digest: [u8; 32],
    effective_command_line: &str,
    now: &HostTime,
) -> std::result::Result<BlocklessCapturedSnapshot, BlocklessCaptureError> {
    let failed = |evidence| move |source| BlocklessCaptureError { evidence, source };
    VmDir::open(dir.path()).map_err(failed(BlocklessCaptureEvidence::Uncertain))?;
    capture::check_exit(&dir.path().join(OUTCOME))
        .map_err(failed(BlocklessCaptureEvidence::Uncertain))?;
    let finish = || {
        check_runtime(context.runtime())?;
        let raw = dir.path().join(WORKLOAD_CAPTURE_DIR);
        let output = dir.path().join(WORKLOAD_OUTPUT_DIR);
        let source = match fs::symlink_metadata(&raw) {
            Ok(_) => {
                match fs::symlink_metadata(&output) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(entry_error(&output, error)),
                    Ok(_) => return Err(Error::io("blockless finished output already exists")),
                }
                raw.clone()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => output.clone(),
            Err(error) => return Err(entry_error(&raw, error)),
        };
        let (_, manifest, bytes, inventory) = inspect(&source)?;
        context.check_manifest(
            &manifest,
            context.runtime(),
            cpu_digest,
            effective_command_line,
        )?;
        Ok((raw, output, source, manifest, bytes, inventory))
    };
    let (raw, output, source, manifest, bytes, inventory) =
        finish().map_err(failed(BlocklessCaptureEvidence::Partial))?;
    let eligibility = manifest.time().eligibility(now);
    if !eligibility.is_eligible() {
        return Err(BlocklessCaptureError {
            evidence: if matches!(eligibility, super::Eligibility::Early { .. }) {
                BlocklessCaptureEvidence::Early
            } else {
                BlocklessCaptureEvidence::Expired
            },
            source: Error::unsupported(format!("blockless capture: {eligibility}")),
        });
    }
    let commit = || {
        if source == raw {
            fs::rename(&raw, &output).map_err(|error| entry_error(&output, error))?;
        }
        sync_dir(&output)?;
        sync_dir(dir.path())?;
        Ok(BlocklessCapturedSnapshot {
            output,
            inventory,
            identity: BlocklessRestoreIdentity {
                runtime: context.runtime().clone(),
                manifest: Sha256::digest(bytes).into(),
            },
        })
    };
    commit().map_err(failed(BlocklessCaptureEvidence::Uncertain))
}

/// Requires the reviewed executable and published guest identities without reading runtime files.
pub(in crate::host) fn check_runtime(runtime: &RuntimeIdentity) -> Result<()> {
    if runtime.openvmm != ArtifactIdentity::sha256(P1M_OPENVMM_SHA256)? {
        return Err(Error::unsupported(
            "blockless capture/restore requires the reviewed OpenVMM executable digest",
        ));
    }
    for identity in [&runtime.kernel, &runtime.initramfs] {
        let digest = identity.as_str().strip_prefix("sha256:").ok_or_else(|| {
            Error::unsupported("blockless runtime requires published SHA-256 identities")
        })?;
        ArtifactIdentity::sha256(digest)?;
    }
    Ok(())
}

/// Checks a private flat source against its bounded manifest-derived names, sizes and file privacy.
fn inspect(
    dir: &Path,
) -> Result<(
    PathBuf,
    BlocklessSnapshotManifest,
    Vec<u8>,
    CaptureInventory,
)> {
    let dir = VmDir::open(dir)?.path().to_owned();
    let path = dir.join(MANIFEST_NAME);
    let bytes = open_regular(&path)
        .and_then(|file| read_at_most(file, MAX_MANIFEST_LEN, "a blockless manifest"))
        .map_err(|error| entry_error(&path, error))?;
    let manifest = BlocklessSnapshotManifest::parse(&bytes)?;
    let inventory = CaptureInventory::new(
        manifest
            .artifacts()
            .into_iter()
            .map(|artifact| CaptureFile {
                name: artifact.name.to_owned(),
                size: artifact.length.unwrap_or(bytes.len() as u64),
            })
            .collect(),
    )?;
    let names = fs::read_dir(&dir)
        .and_then(|entries| {
            entries
                .map(|entry| Ok(entry?.file_name()))
                .collect::<std::io::Result<BTreeSet<_>>>()
        })
        .map_err(|error| entry_error(&dir, error))?;
    let expected = inventory
        .files()
        .iter()
        .map(|file| std::ffi::OsString::from(&file.name))
        .collect();
    if names != expected {
        return Err(Error::io(
            "blockless output differs from its exact flat SDK inventory",
        ));
    }
    for artifact in inventory.files() {
        let path = dir.join(&artifact.name);
        let file = open_regular(&path).map_err(|error| entry_error(&path, error))?;
        if platform::private_file_problem(&file)
            .map_err(|error| entry_error(&path, error))?
            .is_some()
            || file
                .metadata()
                .map_err(|error| entry_error(&path, error))?
                .len()
                != artifact.size
        {
            return Err(Error::io(format!(
                "blockless artifact {} has invalid privacy or capture-time size",
                artifact.name
            )));
        }
    }
    Ok((dir, manifest, bytes, inventory))
}

#[cfg(test)]
pub(in crate::host) mod tests;
