//! Canonical host paths, file identities, and the text of relative host paths.

use std::fs;
use std::path::{Path, PathBuf};

#[cfg(feature = "cli")]
use super::FileIdentity;
#[cfg(feature = "cli")]
use crate::error::{Error, Result};
#[cfg(feature = "cli")]
use crate::host::paths;
#[cfg(feature = "cli")]
use crate::host::platform;
pub(in crate::host) use crate::host::platform::is_reparse_point;

/// Returns the stable device-and-file identity of `path` for rename detection.
#[cfg(feature = "cli")]
pub(super) fn identity(path: &Path) -> Result<FileIdentity> {
    platform::file_identity(path)
        .map(|(device, index)| FileIdentity { device, index })
        .map_err(|error| {
            Error::unsupported(format!("cannot identify {}", path.display())).with_source(error)
        })
}

/// Path of `path` relative to `root`, `/`-separated; empty for the root itself.
pub(super) fn relative_text(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in relative.components() {
        parts.push(component.as_os_str().to_str()?);
    }
    Some(parts.join("/"))
}

/// Resolves links and returns a path without the Windows verbatim prefix, which must still name
/// the object that the resolved path names.
///
/// Windows reads a path without the prefix differently: it drops a trailing period or space of a
/// name, among other things. A path that resolves to itself again names the same object; one that
/// only the verbatim prefix keeps, such as that of a directory whose name ends in a period, would
/// name another object, or none, so it is refused.
pub(in crate::host) fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    let canonical = fs::canonicalize(path)?;
    let Some(stripped) = strip_verbatim(&canonical) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "network paths are unsupported",
        ));
    };
    if stripped != canonical && !fs::canonicalize(&stripped).is_ok_and(|again| again == canonical) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "only a verbatim path names it, as with a name that ends in a period or a space",
        ));
    }
    Ok(stripped)
}

/// Resolves `path` as the crate resolves every host path, [`paths::resolve_with`], with the links
/// of its existing paths resolved as [`canonicalize`] resolves them, and returns the resolved path
/// and whether it names an existing object: a `..` after a missing directory cancels that
/// directory, so that `missing/../denied` names `denied`, on every host.
///
/// Fails as [`canonicalize`] fails for a path for another reason than that it does not exist.
#[cfg(feature = "cli")]
pub(super) fn canonicalize_lenient(path: &Path) -> std::io::Result<(PathBuf, bool)> {
    let resolved = paths::resolve_with(path, &canonicalize)?;
    match canonicalize(&resolved) {
        Ok(canonical) => Ok((canonical, true)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((resolved, false)),
        Err(error) => Err(error),
    }
}

/// Resolves `path` as [`canonicalize_lenient`] resolves it, and returns the path that
/// [`canonicalize`] gives the object that it names, which must exist.
///
/// Fails as [`canonicalize`] fails, and with [`std::io::ErrorKind::NotFound`] for a path that names
/// no object.
#[cfg(feature = "cli")]
pub(super) fn canonicalize_existing(path: &Path) -> std::io::Result<PathBuf> {
    canonicalize(&paths::resolve_with(path, &canonicalize)?)
}

#[cfg(windows)]
/// Removes a local Windows verbatim prefix and rejects UNC paths.
fn strip_verbatim(path: &Path) -> Option<PathBuf> {
    let text = path.to_str()?;
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.starts_with("UNC\\") => None,
        Some(rest) => Some(PathBuf::from(rest)),
        None if text.starts_with(r"\\") => None,
        None => Some(path.to_path_buf()),
    }
}

#[cfg(not(windows))]
/// Returns the unchanged path on hosts without Windows verbatim prefixes.
fn strip_verbatim(path: &Path) -> Option<PathBuf> {
    Some(path.to_path_buf())
}

/// Returns a lossily decoded path for user-facing diagnostics.
pub(super) fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
