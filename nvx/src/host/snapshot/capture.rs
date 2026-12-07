//! Post-exit capture validation and the two metadata files beside OpenVMM's snapshot.

use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    CaptureContext, DESCRIPTION_FILE, KEY_FILE, OPENVMM_DIR, SnapshotKey, SnapshotManifest,
    check_openvmm,
};
use crate::hex::hex;
use crate::host::config::DiskCapture;
use crate::host::platform::{self, open_regular, read_at_most, sync_dir, write_private};
use crate::host::process::Exited;
use crate::host::vm_directory::{OUTCOME, VmDir};
use crate::{Error, ErrorKind, Result};

/// Longest outcome report of a capture's VM that the capture reads, in bytes.
const MAX_REPORT_LEN: u64 = 1024 * 1024;
/// The finished workload artifact directory beneath its exited VM's directory.
pub const WORKLOAD_OUTPUT_DIR: &str = "capture";

/// Persisted reservation metadata, not permission to finish an abandoned command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::host) struct InstanceOutputIdentity {
    /// The original STATE, preventing publication into a substituted sandbox.
    pub(in crate::host) state: (u64, u64),
    /// The reserved finished-output directory.
    pub(in crate::host) output: (u64, u64),
    /// The empty key placeholder, never a precomputed image hash.
    key: (u64, u64),
    /// The empty description placeholder.
    description: (u64, u64),
}

/// The live command's non-cloneable output reservation.
pub(in crate::host) struct InstanceOutput(InstanceOutputIdentity);

#[cfg(all(feature = "cli", target_os = "linux"))]
impl InstanceOutput {
    /// Creates and syncs exact empty output before the capture request.
    pub(in crate::host) fn reserve(dir: &VmDir) -> Result<Self> {
        let output = dir.path().join(WORKLOAD_OUTPUT_DIR);
        match fs::symlink_metadata(&output) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(super::entry_error(&output, error)),
            Ok(_) => {
                return Err(Error::io(
                    "the instance finished-output reservation already exists",
                ));
            }
        }
        crate::host::vm_directory::create_private_dir(&output)?;
        for name in [KEY_FILE, DESCRIPTION_FILE] {
            platform::create_new(&output.join(name))
                .and_then(|file| file.sync_all())
                .map_err(|error| super::entry_error(&output.join(name), error))?;
        }
        let identity = |path: &Path| {
            platform::file_identity(path).map_err(|error| super::entry_error(path, error))
        };
        let reservation = Self(InstanceOutputIdentity {
            state: identity(dir.path())?,
            output: identity(&output)?,
            key: identity(&output.join(KEY_FILE))?,
            description: identity(&output.join(DESCRIPTION_FILE))?,
        });
        sync_dir(&output)?;
        sync_dir(dir.path())?;
        Ok(reservation)
    }

    /// Returns journal data, not a second finishing permit.
    pub(in crate::host) fn identity(&self) -> InstanceOutputIdentity {
        self.0
    }
}

#[cfg(all(feature = "cli", target_os = "linux"))]
impl InstanceOutputIdentity {
    /// Checks the original directory and both untouched zero-length placeholders.
    pub(in crate::host) fn check_empty(&self, dir: &VmDir) -> Result<()> {
        let output = dir.path().join(WORKLOAD_OUTPUT_DIR);
        if platform::file_identity(dir.path()).ok() != Some(self.state)
            || platform::file_identity(&output).ok() != Some(self.output)
        {
            return Err(Error::io(
                "the instance output or STATE reservation was replaced",
            ));
        }
        check_owned_output(&output)?;
        let entries = fs::read_dir(&output)
            .map_err(|error| super::entry_error(&output, error))?
            .count();
        if entries != 2 {
            return Err(Error::io(
                "the instance output reservation is not empty metadata",
            ));
        }
        for (name, identity) in [(KEY_FILE, self.key), (DESCRIPTION_FILE, self.description)] {
            let path = output.join(name);
            let file = open_regular(&path).map_err(|error| super::entry_error(&path, error))?;
            if platform::file_identity(&path).ok() != Some(identity)
                || file
                    .metadata()
                    .map_err(|error| super::entry_error(&path, error))?
                    .len()
                    != 0
            {
                return Err(Error::io(
                    "reserved instance metadata was replaced or populated",
                ));
            }
        }
        Ok(())
    }

    /// Cancels only a conclusively unused, still-empty reservation.
    pub(in crate::host) fn cancel(&self, dir: &VmDir) -> Result<()> {
        self.check_empty(dir)?;
        let output = dir.path().join(WORKLOAD_OUTPUT_DIR);
        for name in [KEY_FILE, DESCRIPTION_FILE] {
            fs::remove_file(output.join(name))
                .map_err(|error| super::entry_error(&output, error))?;
        }
        sync_dir(&output)?;
        fs::remove_dir(&output).map_err(|error| super::entry_error(&output, error))?;
        sync_dir(dir.path())
    }
}

/// The metadata of a finished capture, whose files the caller may now publish.
#[derive(Debug)]
pub struct CapturedSnapshot {
    /// The checked key written to [`KEY_FILE`].
    pub key: SnapshotKey,
}

/// Finishes a capture after its VM has provably exited.
///
/// `exited` must prove the exit of the VM that produced `dir` and `context`; the caller keeps
/// that association. Exit proof alone does not establish success: the outcome report must
/// record a successful capture, and the private OpenVMM snapshot must pass the existing strict
/// manifest, artifact and capture-context checks.
///
/// Writes [`KEY_FILE`] and the informational [`DESCRIPTION_FILE`] beside [`OPENVMM_DIR`].
/// The caller moves only those three entries into its own private snapshot directory and keeps
/// them immutable while using it. No other VM-directory entry is moved, removed or published.
/// A failure may be corrected and retried while the directory and capture context remain intact;
/// either metadata file may already have been replaced.
///
/// Fails with [`ErrorKind::Exited`] for an absent or unsuccessful capture outcome, with
/// [`ErrorKind::Io`] for invalid files or a context/manifest mismatch, and otherwise as
/// [`SnapshotManifest::read`] and the checked context's configuration do.
///
/// A caller cannot finish without exit proof:
///
/// ```compile_fail
/// use nvx::host::{snapshot::{CaptureContext, finish_capture}, vm::VmDir};
///
/// fn without_exit(dir: &VmDir, context: &CaptureContext) {
///     finish_capture(dir, context);
/// }
/// ```
pub fn finish_capture(
    dir: &VmDir,
    context: &CaptureContext,
    _exited: &Exited,
) -> Result<CapturedSnapshot> {
    if !matches!(context.capture.disks, DiskCapture::Fresh { .. }) {
        return Err(Error::unsupported(
            "finish a live capture with finish_workload_capture",
        ));
    }
    VmDir::open(dir.path())?;
    check_exit(&dir.path().join(OUTCOME))?;
    let manifest = check_openvmm(&dir.path().join(OPENVMM_DIR))?;
    let key = SnapshotKey::from_capture(context, &manifest)?;
    write_metadata(dir.path(), context, manifest, key, None)
}

/// Writes metadata only after the outcome, manifest, artifacts and context have been checked.
fn write_metadata(
    dir: &Path,
    context: &CaptureContext,
    manifest: SnapshotManifest,
    key: SnapshotKey,
    retiring: Option<serde_json::Value>,
) -> Result<CapturedSnapshot> {
    let time = manifest.time();
    let mut description = json!({
        "key": key.identity().to_string(),
        "runtime": key.runtime(),
        "hypervisor": key.hypervisor(),
        "cpuProfile": key.cpu_profile(),
        "capture": context.capture,
        "nic": context.nic,
        "console": context.console,
        "createdAt": manifest.created_at(),
        "openvmmVersion": manifest.openvmm_version(),
        "memoryLen": manifest.memory_len(),
        "stateLen": manifest.state_len(),
        "time": {
            "tscFrequencyHz": time.tsc_frequency_hz,
            "tscTolerancePpm": time.tsc_tolerance_ppm,
            "apicFrequencyHz": time.apic_frequency_hz,
            "captureTsc": time.capture_tsc,
            "captureUtcNs": time.capture_utc_ns,
            "captureMonotonicNs": time.capture_monotonic_ns,
            "hostClock": time.host_clock.as_str(),
            "hostId": hex(&time.host_id),
            "bootId": time.boot_id,
            "lineage": time.lineage,
            "cutToAnchorNs": time.cut_to_anchor_ns,
        },
    });
    if let Some(retiring) = retiring {
        description["retiring_producer"] = retiring;
    }
    let description = serde_json::to_vec_pretty(&description).map_err(|error| {
        Error::other("cannot encode the snapshot description").with_source(error)
    })?;
    write_private(&dir.join(KEY_FILE), &key.to_bytes())?;
    write_private(&dir.join(DESCRIPTION_FILE), &description)?;
    sync_dir(dir)?;
    Ok(CapturedSnapshot { key })
}

/// Finishes a live workload capture after proof that its producing VM has exited.
///
/// The caller associates `exited`, `dir` and the checked launch `context`, as for
/// [`finish_capture`]. The original VM's `outcome.json` must report operation `capture`,
/// category `success` and status 0. Neither a disconnect nor a successful exit alone suffices.
///
/// Validates the real lower binding from metadata and OpenVMM's private, manifest-derived
/// inventory at `VM/openvmm-capture`, then moves it to `VM/capture/openvmm` and writes the key and
/// informational description in `VM/capture`. The restore view `VM/openvmm` and every log,
/// endpoint and outcome remain untouched. Publishes nothing to a store.
///
/// A pre-existing output is refused while the original source exists. After a successful move,
/// a failed metadata write may be retried against the same owned output, proof and context.
/// The caller keeps all directories private and immutable throughout finishing.
///
/// Fails with [`ErrorKind::Exited`] for an absent or unsuccessful original outcome, with
/// [`ErrorKind::Unsupported`] for a non-live context, and otherwise as the strict snapshot,
/// binding, context and filesystem checks do.
pub fn finish_workload_capture(
    dir: &VmDir,
    context: &CaptureContext,
    _exited: &Exited,
) -> Result<CapturedSnapshot> {
    finish_live_capture(dir, context, None, None)
}

/// Only the observing command holds this reservation; recovery has no finishing entry point.
#[cfg(all(feature = "cli", target_os = "linux"))]
pub(in crate::host) fn finish_instance_capture(
    dir: &VmDir,
    context: &CaptureContext,
    _exited: &Exited,
    reservation: InstanceOutput,
) -> Result<CapturedSnapshot> {
    finish_live_capture(dir, context, Some(reservation.0), None)
}

/// Only an accepted observing request may finish reusable output before producer exit.
#[cfg(all(feature = "cli", target_os = "linux"))]
pub(in crate::host) fn finish_sealed_workload_capture(
    dir: &VmDir,
    context: &CaptureContext,
    sealed: &crate::host::cli::SealedCapture,
) -> Result<CapturedSnapshot> {
    sealed.check(dir, context)?;
    finish_live_capture(dir, context, None, Some(sealed.producer_hint()))
}

/// The observing command keeps its instance reservation and sealed proof separate from exit.
#[cfg(all(feature = "cli", target_os = "linux"))]
pub(in crate::host) fn finish_sealed_instance_capture(
    dir: &VmDir,
    context: &CaptureContext,
    sealed: &crate::host::cli::SealedCapture,
    reservation: InstanceOutput,
) -> Result<CapturedSnapshot> {
    sealed.check(dir, context)?;
    finish_live_capture(
        dir,
        context,
        Some(reservation.0),
        Some(sealed.producer_hint()),
    )
}

/// Finishes ordinary live output or the observing instance command's exact reservation.
fn finish_live_capture(
    dir: &VmDir,
    context: &CaptureContext,
    reservation: Option<InstanceOutputIdentity>,
    retiring: Option<serde_json::Value>,
) -> Result<CapturedSnapshot> {
    let DiskCapture::Live { workload, .. } = &context.capture.disks else {
        return Err(Error::unsupported(
            "a workload capture requires a live capture context",
        ));
    };
    context.capture.check()?;
    VmDir::open(dir.path())?;
    check_exit(&dir.path().join(OUTCOME))?;
    let _lower = workload.lower.check()?;
    let source = dir.path().join(super::WORKLOAD_CAPTURE_DIR);
    let output = dir.path().join(WORKLOAD_OUTPUT_DIR);
    let target = output.join(OPENVMM_DIR);
    let source_exists = match fs::symlink_metadata(&source) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(super::entry_error(&source, error)),
    };
    let path = if source_exists {
        #[cfg(all(feature = "cli", target_os = "linux"))]
        if let Some(reservation) = reservation {
            reservation.check_empty(dir)?;
        }
        match fs::symlink_metadata(&output) {
            Ok(_) if reservation.is_some() => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(super::entry_error(&output, error)),
            Ok(_) => {
                return Err(Error::io(
                    "the owned workload capture output already exists",
                ));
            }
        }
        &source
    } else {
        check_owned_output(&output)?;
        &target
    };
    let manifest = check_openvmm(path)?;
    let key = SnapshotKey::from_capture(context, &manifest)?;
    if source_exists {
        if reservation.is_none() {
            crate::host::vm_directory::create_private_dir(&output)?;
        }
        if let Err(error) = fs::rename(&source, &target) {
            let cleanup = fs::remove_dir(&output).err();
            return Err(Error::io(format!(
                "cannot move workload capture {} to {}; empty-output cleanup: {cleanup:?}",
                source.display(),
                target.display()
            ))
            .with_source(error));
        }
        sync_dir(&output)?;
        sync_dir(dir.path())?;
    }
    check_owned_output(&output)?;
    write_metadata(&output, context, manifest, key, retiring)
}

/// Checks only fixed owned output names, never treating a mutable manifest as path authority.
fn check_owned_output(path: &Path) -> Result<()> {
    if let Some(problem) =
        platform::check_snapshot_dir(path).map_err(|error| super::entry_error(path, error))?
    {
        return Err(Error::io(format!(
            "the workload capture output {} {problem}",
            path.display()
        )));
    }
    for entry in fs::read_dir(path).map_err(|error| super::entry_error(path, error))? {
        let entry = entry.map_err(|error| super::entry_error(path, error))?;
        let name = entry.file_name();
        match name.to_str() {
            Some(OPENVMM_DIR) => {}
            Some(KEY_FILE | DESCRIPTION_FILE) => {
                super::check_file(&entry.path())?;
            }
            _ => {
                return Err(Error::io(format!(
                    "the workload capture output holds foreign entry {name:?}"
                )));
            }
        }
    }
    Ok(())
}

/// The outcome report of a VM, as OpenVMM writes it, of which a capture reads the outcome.
#[derive(Deserialize)]
struct OutcomeReport {
    /// The outcome of the VM.
    outcome: Outcome,
}

/// The outcome of a VM, as its outcome report records it.
#[derive(Deserialize)]
struct Outcome {
    /// The operation of the VM: `capture` for a VM that OpenVMM captures.
    operation: String,
    /// The category of the outcome: `success` for a capture that OpenVMM published.
    category: String,
    /// The status code of the outcome: 0 for a capture that OpenVMM published.
    status_code: i64,
}

/// Checks that the outcome report records a capture that OpenVMM published successfully.
fn check_exit(path: &Path) -> Result<()> {
    let description = format!("the outcome report {}", path.display());
    let file = match open_regular(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Error::exited(format!(
                "the VM of the capture ended without {description}"
            )));
        }
        Err(error) => {
            return Err(Error::io(format!("cannot read {description}")).with_source(error));
        }
    };
    let bytes = read_at_most(file, MAX_REPORT_LEN, "an outcome report")
        .map_err(|error| Error::io(format!("cannot read {description}")).with_source(error))?;
    let report: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| Error::io(format!("{description} is malformed")).with_source(error))?;
    crate::host::report::pending_capture(&report)?;
    let report: OutcomeReport = serde_json::from_value(report)
        .map_err(|error| Error::io(format!("{description} is malformed")).with_source(error))?;
    let Outcome {
        operation,
        category,
        status_code,
    } = report.outcome;
    if operation != "capture" || category != "success" || status_code != 0 {
        return Err(Error::exited(format!(
            "the VM of the capture ended without a capture: {description} records the outcome \
             {category} with status {status_code} of the operation {operation}"
        )));
    }
    Ok(())
}

/// Preserves the legacy capture's directory, strict manifest, regular artifact and length checks.
pub(in crate::host) fn check_snapshot(snapshot: &Path) -> Result<SnapshotManifest> {
    check_snapshot_with_policy(snapshot, false)
}

/// Checks a complete capture inventory, with an early resume fence for clone inputs.
pub(super) fn check_snapshot_with_policy(
    snapshot: &Path,
    clone_only: bool,
) -> Result<SnapshotManifest> {
    let what = "the snapshot of the capture";
    let problem = platform::check_snapshot_dir(snapshot).map_err(|error| {
        Error::io(format!("cannot open {what} {}", snapshot.display())).with_source(error)
    })?;
    if let Some(problem) = problem {
        return Err(Error::io(format!(
            "{what} {} {problem}",
            snapshot.display()
        )));
    }
    let manifest = if clone_only {
        SnapshotManifest::read_clone(snapshot)
    } else {
        SnapshotManifest::read(snapshot)
    }
    .map_err(|error| {
        if error.kind() != ErrorKind::NotFound {
            return error;
        }
        let (_, message, source) = error.into_parts();
        let error = Error::io(message);
        match source {
            Some(source) => error.with_source(source),
            None => error,
        }
    })?;
    let mut names = fs::read_dir(snapshot)
        .and_then(|entries| {
            entries
                .map(|entry| {
                    entry?.file_name().into_string().map_err(|name| {
                        io::Error::other(format!("the snapshot entry {name:?} is not Unicode"))
                    })
                })
                .collect::<io::Result<Vec<_>>>()
        })
        .map_err(|error| super::entry_error(snapshot, error))?;
    names.sort();
    let artifacts = manifest.artifacts();
    let expected: Vec<_> = artifacts.iter().map(|artifact| artifact.name).collect();
    if names != expected {
        return Err(Error::io(format!(
            "{what} {} holds {}, not exactly its manifest-derived artifacts {expected:?}",
            snapshot.display(),
            names.join(", ")
        )));
    }
    for artifact in artifacts {
        let path = snapshot.join(artifact.name);
        let refused = |problem: String| {
            Error::io(format!(
                "the artifact {} of {what} {problem}",
                path.display()
            ))
        };
        let file =
            open_regular(&path).map_err(|error| refused(format!("cannot be used: {error}")))?;
        if let Some(problem) = platform::private_file_problem(&file)
            .map_err(|error| refused(format!("cannot be checked: {error}")))?
        {
            return Err(refused(problem));
        }
        let found = file
            .metadata()
            .map_err(|error| refused(format!("cannot be examined: {error}")))?
            .len();
        if let Some(length) = artifact.length
            && found != length
        {
            return Err(refused(format!(
                "is {found} bytes long, not the {length} bytes that its manifest records"
            )));
        }
    }
    Ok(manifest)
}

#[cfg(test)]
mod tests;
