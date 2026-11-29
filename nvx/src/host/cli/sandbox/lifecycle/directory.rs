//! Creation and resolution of a sandbox's private state directory.

use std::path::{Path, PathBuf};

use crate::ErrorCode;
use crate::host::cli::sandbox::error_with_cause;
use crate::host::cli::store::StateDir;
use crate::host::cli::{Exit, Result, io_error};
use crate::host::paths;
use crate::host::vm_directory::check_sockets;

/// Returns the error for an I/O error that an operation on `path` met.
pub(super) fn os_error(error: &std::io::Error, path: &Path) -> Exit {
    io_error(ErrorCode::Io, error, path)
}

/// Creates `path` and its missing parents, with the default mode that the umask restricts, and no
/// error if `path` is a directory already.
fn make_directories(path: &Path) -> Result {
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => match parent(path) {
            Some(parent) => {
                make_directories(parent)?;
                make_directories_once(path)
            }
            None => Err(os_error(&error, path)),
        },
        Err(_) if path.is_dir() => Ok(()),
        Err(error) => Err(os_error(&error, path)),
    }
}

/// Creates `path` once its parent exists, with no error if it is a directory already.
fn make_directories_once(path: &Path) -> Result {
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(_) if path.is_dir() => Ok(()),
        Err(error) => Err(os_error(&error, path)),
    }
}

/// Returns the parent of `path`, or `None` for a root, or for a path of one relative component.
fn parent(path: &Path) -> Option<&Path> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
}

/// Creates the state directory at `path`, as provision does. An existing directory stays as it is,
/// and the CLI's store then refuses one that is not private to the current user; any other
/// existing path fails as creating a directory fails for a path that exists. A new directory is
/// created as [`StateDir::create`] creates it, private to the current user, below parents that
/// are created as needed, even when an existing one goes meanwhile: nothing else creates the
/// directory itself.
pub(crate) fn create_state_directory(path: &Path) -> Result {
    if path.is_dir() {
        return Ok(());
    }
    if std::fs::symlink_metadata(path).is_ok() {
        return Err(os_error(&already_exists(), path));
    }
    if let Some(parent) = parent(path) {
        make_directories(parent)?;
    }
    StateDir::create(path).map(drop)
}

/// Returns the error with which creating a directory fails for a path that exists.
/// Windows reports `ERROR_ALREADY_EXISTS` for this case.
fn already_exists() -> std::io::Error {
    #[cfg(windows)]
    let error = std::io::Error::from_raw_os_error(
        windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS as i32,
    );
    #[cfg(unix)]
    let error = std::io::Error::from_raw_os_error(nix::errno::Errno::EEXIST as i32);
    #[cfg(not(any(windows, unix)))]
    let error = std::io::Error::from(std::io::ErrorKind::AlreadyExists);
    error
}

/// Resolves the state directory at `path`, as `_prepare_state_directory` does. It must be a
/// directory and not a symbolic link. A `path` that cannot be resolved fails with its I/O error,
/// which names it, as [`os_error`] does.
pub(crate) fn prepare_state_directory(path: &str) -> Result<PathBuf> {
    let path = Path::new(path);
    plain_directory(paths::resolve(path).map_err(|error| os_error(&error, path))?)
}

/// Resolves the state directory at `path` and creates it, as provision does, once it has checked
/// that OpenVMM can take the sockets that each start of its sandbox gives it there, as `start`
/// checks them: the control socket, and the restore-ready socket of a sandbox that `restores` its
/// snapshot, as one that `snapshot restore` provisions does. The check and the creation take one
/// resolution of `path`, so that the directory that it creates is the one that it checked, with
/// its missing directories spelled as the host creates them, as [`paths::resolve_to_create`]
/// spells them, so that it is also the one whose files the sandbox's store names. It must then be
/// a directory and not a symbolic link. A `path` that cannot be resolved fails as in
/// [`prepare_state_directory`].
pub(crate) fn provision_state_directory(path: &str, restores: bool) -> Result<PathBuf> {
    let path = Path::new(path);
    let resolved = paths::resolve_to_create(path).map_err(|error| os_error(&error, path))?;
    check_sockets(&resolved, false, restores).map_err(error_with_cause)?;
    create_state_directory(&resolved)?;
    plain_directory(resolved)
}

/// Returns `resolved`, the resolved path of a state directory, if it names a directory and not a
/// symbolic link.
fn plain_directory(resolved: PathBuf) -> Result<PathBuf> {
    if resolved.is_symlink() || !resolved.is_dir() {
        return Err(Exit::error(
            ErrorCode::SandboxNotProvisioned,
            format!(
                "sandbox state path is not a plain directory: {}",
                resolved.display()
            ),
        ));
    }
    Ok(resolved)
}
