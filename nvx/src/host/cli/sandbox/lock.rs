//! The CLI store's recoverable lifecycle lock and removal of its owned files.

use super::error_with_cause;
use super::lifecycle::{CONFIG_NAME, LOCK_RETRY_INTERVAL, create_state_directory};
use crate::ErrorCode;
use crate::hex::is_lower_hex;
use crate::host::cli::deadline::Deadline;
use crate::host::cli::exec_lock;
use crate::host::cli::store::{LockedState, StateDir, StateFile, transition_in_progress};
use crate::host::cli::{Exit, Result, io_error};
use crate::host::paths;
use crate::host::platform;
use crate::host::vm::VmDir;
use std::io;
use std::path::{Path, PathBuf};

/// The exclusive lock that serializes the lifecycle transitions of a state directory: the
/// lifecycle lock of its sandbox's store, through which the transition changes the store's
/// records. Dropping it releases the lock.
pub(super) struct LifecycleLock {
    /// The state directory.
    state_dir: PathBuf,
    /// The sandbox's locked store.
    locked: LockedState,
    /// Recovery cannot be mistaken for the initial consuming preparation.
    recovered_instance: bool,
    restore_gate: Option<super::lifecycle::retirement::RestoreGate>,
}

impl LifecycleLock {
    /// Takes the lock of `state_dir` within `timeout` seconds.
    ///
    /// The directory must be private to the current user, as the store requires of its
    /// directory. A provision whose directory deprovision removed meanwhile creates it again; any
    /// other transition then fails, as for a path that names no directory.
    pub(super) fn acquire(state_dir: &Path, timeout: f64, provision: bool) -> Result<Self> {
        if !(timeout > 0.0 && timeout < f64::INFINITY) {
            return Err(Exit::error(
                ErrorCode::Unsupported,
                "lifecycle timeout must be finite and greater than 0",
            ));
        }
        let deadline = Deadline::after(timeout);
        loop {
            let taken = if provision {
                StateDir::create(state_dir)
            } else {
                StateDir::open(state_dir)
            }
            .and_then(|state| state.lock(deadline));
            let error = match taken {
                Ok(locked) => {
                    #[cfg(target_os = "linux")]
                    let recovered_instance =
                        crate::host::cli::snapshots::transfer::is_instance(&locked)?;
                    #[cfg(not(target_os = "linux"))]
                    let recovered_instance = false;
                    let lock = Self {
                        state_dir: state_dir.to_path_buf(),
                        locked,
                        recovered_instance,
                        restore_gate: None,
                    };
                    #[cfg(not(target_os = "linux"))]
                    if let Ok(config) = super::state::read_config(&state_dir.join(CONFIG_NAME))
                        && config
                            .get("source_mode")
                            .and_then(|mode| mode.get("Instance"))
                            .is_some()
                    {
                        crate::host::snapshot::SnapshotTier::InstanceCheckpoint
                            .require_clone()
                            .map_err(error_with_cause)?;
                    }
                    if provision {
                        VmDir::open(state_dir).map_err(|error| {
                            error_with_cause(
                                crate::Error::io(
                                    "sandbox state directory must be a private VM directory",
                                )
                                .with_source(error),
                            )
                        })?;
                    }
                    if lock.locked.retiring_producer()?.is_none()
                        && lock.locked.runtime().map_err(error_with_cause)?.is_none()
                        && (recovered_instance
                            || lock.locked.journal().map_err(error_with_cause)?.is_none())
                    {
                        super::capture::cleanup(&lock.locked)?;
                        if recovered_instance {
                            lock.remove_files(&[
                                StateFile::Capability,
                                StateFile::Socket,
                                StateFile::Journal,
                            ])?;
                        }
                    }
                    return Ok(lock);
                }
                Err(error) => error,
            };
            match error.code() {
                Some(ErrorCode::NotFound) if !provision && !state_dir.is_dir() => {
                    return Err(Exit::error(
                        ErrorCode::SandboxNotProvisioned,
                        format!(
                            "sandbox state path is not a plain directory: {}",
                            state_dir.display()
                        ),
                    ));
                }
                Some(ErrorCode::NotFound) => {
                    if deadline.passed() {
                        return Err(transition_in_progress());
                    }
                    if provision {
                        create_state_directory(state_dir)?;
                    }
                    continue;
                }
                _ if cfg!(windows)
                    && (platform::is_deleted(state_dir)
                        || platform::is_deleted(&state_dir.join(StateFile::Lock.name()))) => {}
                _ => return Err(error),
            }
            if !deadline.pause(LOCK_RETRY_INTERVAL)? {
                return Err(transition_in_progress());
            }
        }
    }

    /// Returns the sandbox's locked store.
    pub(super) fn locked(&mut self) -> &mut LockedState {
        &mut self.locked
    }

    pub(super) fn finish_retirement(&self, deadline: Deadline) -> Result<bool> {
        let Some(retired) = super::lifecycle::retirement::wait_pending(&self.locked, deadline)?
        else {
            return Ok(false);
        };
        if retired.forced {
            crate::host::cli::output::print_stderr(
                "warning: the durable capture's producer was forcibly retired",
            );
        }
        self.clear_runtime()?;
        Ok(true)
    }

    pub(super) fn set_restore_gate(
        &mut self,
        gate: Option<super::lifecycle::retirement::RestoreGate>,
    ) {
        self.restore_gate = gate;
    }

    pub(super) fn restore_gate(&self) -> Option<&super::lifecycle::retirement::RestoreGate> {
        self.restore_gate.as_ref()
    }

    pub(super) fn require_startable(&self) -> Result {
        if self.recovered_instance {
            if let Some(saved) = self.locked.runtime().map_err(error_with_cause)? {
                match crate::host::process::Process::open(&saved.process)
                    .map_err(Exit::from_os_error)?
                {
                    crate::host::process::Opened::Running(_) => {
                        return Err(Exit::error(
                            ErrorCode::SandboxRunning,
                            "instance sandbox is already running; no second launch is permitted",
                        ));
                    }
                    crate::host::process::Opened::Exited(_) => self.clear_runtime()?,
                }
            }
            return Err(Exit::error(
                ErrorCode::SandboxExited,
                "instance source was reconciled and is spent, returned or released; explicitly restore a successor",
            ));
        }
        #[cfg(target_os = "linux")]
        crate::host::cli::snapshots::transfer::refuse_restart(&self.locked)?;
        Ok(())
    }

    /// Called only after exit proof, retaining the previous launch's log and outcome.
    pub(super) fn clear_runtime(&self) -> Result {
        super::capture::cleanup(&self.locked)?;
        self.remove_files(&[
            StateFile::Capability,
            StateFile::Socket,
            StateFile::Journal,
            StateFile::Runtime,
        ])
    }

    pub(super) fn clear_outputs(&self) -> Result {
        #[cfg(target_os = "linux")]
        crate::host::cli::snapshots::transfer::refuse_restart(&self.locked)?;
        self.remove_files(&[
            StateFile::Socket,
            StateFile::Log,
            StateFile::Outcome,
            StateFile::ActivationRecord,
        ])
    }

    fn remove_files(&self, names: &[StateFile]) -> Result {
        let directory = self.locked.directory()?;
        for name in names {
            directory.remove_file(name.name()).map_err(|error| {
                io_error(ErrorCode::Io, &error, &self.state_dir.join(name.name()))
            })?;
        }
        for entry in std::fs::read_dir(&self.state_dir).map_err(Exit::from_os_error)? {
            let name = entry.map_err(Exit::from_os_error)?.file_name();
            let name = name.to_str().ok_or_else(|| {
                Exit::error(ErrorCode::Io, "a sandbox file name is not valid Unicode")
            })?;
            if StateFile::owns_temporary(name) {
                directory.remove_file(name).map_err(Exit::from_os_error)?;
            }
        }
        directory.sync().map_err(Exit::from_os_error)
    }

    /// Moves the current directory of this process to the parent of the state directory if it is
    /// the state directory or lies below it, as deprovision does before it removes anything there.
    /// Windows keeps open the current directory of each process, which no deletion can share, so
    /// that a deprovision run from inside its state directory would otherwise fail, or wait out
    /// its timeout, for a hold of its own; Linux removes the current directory of a process, so
    /// the current directory stays there. It compares the file identity of the state directory
    /// with those of the ancestors of the current directory's resolved path, as [`paths::resolve`]
    /// gives it, or else of the path that the process keeps: the path of a link to a directory
    /// below the state directory, such as a junction to a restored sandbox's view, names none of
    /// that directory's ancestors.
    pub(super) fn leave_state_directory(&self) -> Result {
        if !cfg!(windows) {
            return Ok(());
        }
        let identity = platform::file_id(&self.state_dir).map_err(Exit::from_os_error)?;
        let inside = std::env::current_dir().is_ok_and(|current| {
            paths::resolve(&current)
                .unwrap_or(current)
                .ancestors()
                .any(|ancestor| platform::file_id(ancestor).is_ok_and(|id| id == identity))
        });
        match self.state_dir.parent() {
            Some(parent) if inside => std::env::set_current_dir(parent)
                .map_err(|error| io_error(ErrorCode::Io, &error, parent)),
            _ => Ok(()),
        }
    }

    /// Removes the sandbox and its state directory through the store, as deprovision does once no
    /// OpenVMM of the sandbox can run, waiting up to `timeout` seconds for open files, such as the
    /// lock files of other transitions, that keep the emptied directory, and releases the lock.
    pub(super) fn remove(self, timeout: f64) -> Result {
        #[cfg(target_os = "linux")]
        if crate::host::cli::snapshots::transfer::is_instance(&self.locked)? {
            return Err(Exit::error(
                ErrorCode::Io,
                "instance deprovision requires STATE-side terminal release first",
            ));
        }
        let directory = self.locked.directory()?;
        for name in [StateFile::Journal, StateFile::Runtime] {
            if directory
                .entry_id(name.name())
                .map_err(Exit::from_os_error)?
                .is_some()
            {
                return Err(Exit::error(
                    ErrorCode::SandboxRunning,
                    "sandbox must be stopped before deprovision",
                ));
            }
            super::capture::cleanup(&self.locked)?;
        }
        let state_dir = self.state_dir.clone();
        let identity = platform::file_id(&state_dir).map_err(Exit::from_os_error)?;
        let names: Vec<_> = StateFile::ALL
            .into_iter()
            .filter(|name| !matches!(name, StateFile::Lock | StateFile::Config))
            .chain([StateFile::Config])
            .collect();
        directory
            .remove_file(exec_lock::NAME)
            .map_err(|error| io_error(ErrorCode::Io, &error, &state_dir.join(exec_lock::NAME)))?;
        self.remove_files(&names)?;
        let foreign = remaining(&state_dir)?;
        if !foreign.is_empty() {
            return Err(foreign_files(foreign));
        }
        directory
            .remove_file(StateFile::Lock.name())
            .map_err(Exit::from_os_error)?;
        directory.sync().map_err(Exit::from_os_error)?;
        drop(self);
        let deadline = Deadline::after(timeout);
        loop {
            match platform::file_id(&state_dir) {
                Ok(current) if current == identity => {}
                Ok(_) => {
                    return platform::sync_dir(state_dir.parent().expect("STATE has a parent"))
                        .map_err(error_with_cause);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return platform::sync_dir(state_dir.parent().expect("STATE has a parent"))
                        .map_err(error_with_cause);
                }
                Err(error) => return Err(Exit::from_os_error(error)),
            }
            match std::fs::remove_dir(&state_dir) {
                Ok(()) => {
                    return platform::sync_dir(state_dir.parent().expect("STATE has a parent"))
                        .map_err(error_with_cause);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return platform::sync_dir(state_dir.parent().expect("STATE has a parent"))
                        .map_err(error_with_cause);
                }
                Err(error) => {
                    if state_dir.join(CONFIG_NAME).exists() {
                        return Err(Exit::error(
                            ErrorCode::SandboxProvisioned,
                            "sandbox was provisioned again while deprovision removed it",
                        ));
                    }
                    let foreign = remaining(&state_dir)?;
                    if !foreign.is_empty() {
                        return Err(foreign_files(foreign));
                    }
                    if !deadline.pause(LOCK_RETRY_INTERVAL)? {
                        return Err(io_error(ErrorCode::TimedOut, &error, &state_dir));
                    }
                }
            }
        }
    }
}

impl Drop for LifecycleLock {
    fn drop(&mut self) {
        if [StateFile::Config, StateFile::Journal, StateFile::Runtime]
            .into_iter()
            .all(|name| {
                matches!(std::fs::symlink_metadata(self.state_dir.join(name.name())),
                Err(error) if error.kind() == io::ErrorKind::NotFound)
            })
            && let Ok(directory) = self.locked.directory()
        {
            let _ = directory.remove_file(StateFile::Lock.name());
        }
    }
}

fn remaining(path: &Path) -> Result<Vec<String>> {
    std::fs::read_dir(path)
        .map_err(Exit::from_os_error)?
        .filter_map(|entry| {
            let name = match entry {
                Ok(entry) => entry.file_name(),
                Err(error) => return Some(Err(Exit::from_os_error(error))),
            };
            let name = match name.into_string() {
                Ok(name) => name,
                Err(_) => {
                    return Some(Err(Exit::error(
                        ErrorCode::Io,
                        "a sandbox file name is not valid Unicode",
                    )));
                }
            };
            // On a file system without POSIX deletion, the removed exec lock of an exec that is
            // still ending stays under its name until that exec closes it.
            let gone = name == exec_lock::NAME && platform::is_deleted(&path.join(&name));
            (name != StateFile::Lock.name() && !gone && !is_nfs_renamed(&name)).then_some(Ok(name))
        })
        .collect()
}

/// The number of hexadecimal digits after `.nfs` in the name that Linux's NFS client gives a
/// removed file that is still open: 16 of the file's ID and 8 of a counter.
const NFS_RENAMED_DIGITS: usize = 24;

/// Returns whether `name` is the name that Linux's NFS client gives a removed file that a process
/// still holds open, such as the lock file of another transition, until its last handle closes:
/// `.nfs` and [`NFS_RENAMED_DIGITS`] lowercase hexadecimal digits. Such a file keeps the emptied
/// state directory until it goes, so a removal waits for it, while another entry whose name starts
/// with `.nfs` is a file that NVX does not own.
fn is_nfs_renamed(name: &str) -> bool {
    name.strip_prefix(".nfs")
        .is_some_and(|digits| is_lower_hex(digits, NFS_RENAMED_DIGITS))
}

fn foreign_files(names: Vec<String>) -> Exit {
    Exit::error(
        ErrorCode::ForeignFiles,
        format!(
            "sandbox state directory contains files not owned by NVX: {}",
            names.join(", ")
        ),
    )
}

#[cfg(test)]
mod tests;
