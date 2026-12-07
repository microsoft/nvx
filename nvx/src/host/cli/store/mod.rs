//! The CLI's own store of a sandbox: its private state directory, the fixed paths of the files
//! that the sandbox commands keep in it, and the lock that serializes their lifecycle
//! transitions.
//!
//! ```text
//! STATE/                  one sandbox, private to the current user
//!   config.json           the configuration of the provisioned sandbox
//!   sandbox.lock          the lock that serializes its lifecycle transitions
//!   exec.lock             the admission lock held through each managed exec
//!   launch.json           the journal of a start in progress, or of one that was interrupted
//!   runtime.json          the runtime record of its running VM
//!   control.capability    the control capability of its VM
//!   control.sock          the control endpoint of its VM, on Linux
//!   openvmm.log           OpenVMM's output
//!   outcome.json          OpenVMM's outcome report of the latest start
//!   capture-plan.json     checked launch, store-staging ownership and optional retirement
//!   openvmm-capture/      OpenVMM's workload capture, present only after publication
//!   capture/              finished workload output, moved to the named store after exit proof
//! ```
//!
//! The files have the names under which state directories have always kept them.
//!
//! The directory is private to the current user, since its records decide which process a later
//! command signals. On Linux, it belongs to the user with mode 0700, which OpenVMM also requires
//! of the directory of its control socket, and no one else may reach the files in it. On Windows,
//! a directory that the store creates has a protected access control list that allows the user
//! alone, which the files created in it inherit; one that it did not create may also allow SYSTEM
//! and the Administrators group, as one under the user's profile does. An existing directory that
//! others may access is refused rather than restricted, since they could have placed files in it,
//! or still hold them open. The store creates its files readable only by the current user.
//!
//! A locked launch writes its prepared capability and outputs before spawn, records the spawned
//! process durably, and publishes the caller's exact saved VM only at commit. Dropping an
//! uncommitted launch keeps its journal; these transitions do not recover or signal a process.
//! Its journal also identifies the inherited log claim: held means a launch process may run,
//! and released proves exit. An endpoint owner is held and rechecked before it is returned;
//! Linux additionally verifies that this process holds that launch's log.
//! Taking the next lock recovers an interrupted, uncommitted launch before allowing mutation:
//! it ends only a verified process, removes its journal and capability only after proved exit,
//! and refuses indeterminate recovery without changing that evidence.
//! A capture plan is written before spawn and bound to that launch's log and process. Lifecycle
//! cleanup removes only its typed outputs after exit proof, including recorded store staging
//! under the destination's name lock. It never completes or publishes an abandoned capture.
//! A retiring plan or a validated sealed report fences generic recovery. The owning lifecycle
//! command verifies producer exit and log-claim release before cleanup; a successor's inspection
//! gate verifies exit without recovering or cleaning the producer's store.
mod capture;
mod files;
mod launch;
mod liveness;
mod locked;
mod names;
mod record;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
pub(in crate::host::cli) use self::capture::CaptureObservation;
pub(in crate::host::cli) use self::capture::RetiringProducer;
#[cfg(target_os = "linux")]
pub(in crate::host) use self::capture::SealedCapture;
#[cfg(target_os = "linux")]
pub(in crate::host::cli) use self::capture::capture_monotonic_ns;
pub(in crate::host::cli) use self::capture::{CaptureOwnership, CapturePlan, CapturePublication};
pub(in crate::host::cli) use self::locked::{LockedState, open_lock, transition_in_progress};
pub(in crate::host::cli) use self::names::StateFile;
pub(in crate::host::cli) use self::names::{CaptureEntry, RestoreEntry};
pub(in crate::host::cli) use self::names::{is_random_staging, split_staging};
use crate::ErrorCode;
use crate::host::cli::{Exit, Result};
use crate::host::platform;
use crate::host::vm::VmDir;

/// Builds an error mapper for a failure to `context`, such as `cannot lock PATH`, that keeps the
/// I/O error that caused it: with the code [`ErrorCode::NotFound`] when a path does not exist, and
/// [`ErrorCode::Io`] otherwise.
fn failed(context: String) -> impl FnOnce(io::Error) -> Exit {
    move |error| {
        let code = match error.kind() {
            io::ErrorKind::NotFound => ErrorCode::NotFound,
            _ => ErrorCode::Io,
        };
        Exit::error(code, format!("{context}: {error}"))
    }
}

/// A sandbox's state directory, private to the current user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::host::cli) struct StateDir {
    /// The directory, as the command resolved it.
    dir: PathBuf,
}

impl StateDir {
    /// Creates the directory `dir`, whose parent must exist, private to the current user, or
    /// opens it if it exists already, which then must be private, as [`open`](Self::open)
    /// requires.
    pub(super) fn create(dir: &Path) -> Result<Self> {
        let problem = platform::create_store_dir(dir).map_err(failed(format!(
            "cannot create the sandbox store {}",
            dir.display()
        )))?;
        Self::private(dir, problem)
    }

    /// Opens the existing directory `dir`, which must be private to the current user, as
    /// [`create`](Self::create) makes it. Fails with [`ErrorCode::NotFound`] if it does not exist.
    pub(super) fn open(dir: &Path) -> Result<Self> {
        let problem = platform::check_store_dir(dir).map_err(failed(format!(
            "cannot open the sandbox store {}",
            dir.display()
        )))?;
        Self::private(dir, problem)
    }

    /// Returns the state directory `dir`, unless `problem` says why it is not private to the
    /// current user.
    fn private(dir: &Path, problem: Option<String>) -> Result<Self> {
        match problem {
            None => Ok(Self {
                dir: dir.to_path_buf(),
            }),
            Some(problem) => Err(Exit::error(
                ErrorCode::Io,
                format!("the sandbox store {} {problem}", dir.display()),
            )),
        }
    }

    /// Returns the directory.
    pub(in crate::host::cli) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns the path of `file` in the directory.
    pub(in crate::host::cli) fn path(&self, file: StateFile) -> PathBuf {
        self.dir.join(file.name())
    }
}

/// Removes the VM directory `dir` with what its VM left in it: the files named `files`, then each
/// entry whose name [`StateFile::owns_temporary`] accepts, such as the staging file of an outcome
/// report that OpenVMM did not finish writing, then the directory. A file or a directory that is
/// gone already counts as removed. Each failure is returned as `failed` maps it, with the path of
/// the file that it concerns, or with `dir`'s for the directory's listing and removal.
pub(in crate::host::cli) fn remove_vm_directory(
    dir: &VmDir,
    files: &[&str],
    failed: impl Fn(io::Error, &Path) -> Exit,
) -> Result {
    let remove = |path: &Path| match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(failed(error, path)),
    };
    for name in files {
        remove(&dir.path().join(name))?;
    }
    let entries = match fs::read_dir(dir.path()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(failed(error, dir.path())),
    };
    for entry in entries {
        let entry = entry.map_err(|error| failed(error, dir.path()))?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(StateFile::owns_temporary)
        {
            remove(&entry.path())?;
        }
    }
    match fs::remove_dir(dir.path()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed.map_err(|error| failed(error, dir.path())),
    }
}

#[cfg(test)]
pub(in crate::host::cli) mod tests;
