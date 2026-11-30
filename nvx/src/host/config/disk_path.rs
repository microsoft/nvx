//! The refusals of a block device's path that OpenVMM could not attach as the requested raw
//! image: one that its `--microvm-sandbox-block` value could not hold, and one whose extension
//! selects a container backend.

use std::path::Path;

use crate::error::{Error, Result};

/// Refuses a disk path that OpenVMM's `--microvm-sandbox-block` value could not hold: one with
/// a comma, semicolon, or improperly nested brackets. The message shows `path` as `shown`.
pub(in crate::host) fn reject_disk_path(path: &Path, shown: &str) -> Result<()> {
    let depth = path
        .to_string_lossy()
        .bytes()
        .try_fold(0_usize, |depth, byte| match byte {
            b'[' => Some(depth + 1),
            b']' => depth.checked_sub(1),
            b',' | b';' => None,
            _ => Some(depth),
        });
    if depth != Some(0) {
        return Err(Error::unsupported(format!(
            "disk paths containing commas, semicolons, or unbalanced brackets are unsupported: \
             {shown}"
        )));
    }
    Ok(())
}

/// Extensions for which every affected OpenVMM flow selects a container backend.
const CONTAINER_EXTENSIONS: [&str; 3] = ["vhd", "vhdx", "vmgs"];

/// Refuses a block path when OpenVMM would not attach it as the requested raw image: one whose
/// extension selects a container backend, `.iso` with `reject_iso`, which OpenVMM attaches raw
/// only to a read-only block that is not snapshot-capable, and `.vmdk` with `reject_vmdk`.
pub(super) fn reject_container_backend(
    path: &Path,
    shown: &str,
    reject_iso: bool,
    reject_vmdk: bool,
) -> Result<()> {
    let name = path.file_name().map(|name| name.to_string_lossy());
    let extension = match name.as_deref().unwrap_or_default().rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => extension,
        _ => "",
    };
    if CONTAINER_EXTENSIONS.contains(&extension)
        || (reject_vmdk && extension == "vmdk")
        || (reject_iso && extension == "iso")
    {
        return Err(Error::unsupported(format!(
            "disk paths ending in .{extension} are unsupported, since OpenVMM would not attach \
             them as raw images: {shown}"
        )));
    }
    Ok(())
}

/// Preserves the legacy sandbox refusal set used by snapshot and clone flows.
#[cfg_attr(
    not(feature = "cli"),
    allow(dead_code, reason = "only the CLI's sandboxes refuse container images")
)]
pub(in crate::host) fn reject_container_path(path: &Path, shown: &str) -> Result<()> {
    reject_container_backend(path, shown, true, false)
}

#[cfg(test)]
mod tests;
