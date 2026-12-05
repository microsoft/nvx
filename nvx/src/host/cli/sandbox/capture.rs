//! Exit-only cleanup of capture output and private restore scratch; never recovery publication.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::error_with_cause;
use crate::ErrorCode;
use crate::host::cli::deadline::Deadline;
use crate::host::cli::snapshots::Store;
use crate::host::cli::store::{CaptureEntry, LockedState, RestoreEntry, StateFile, split_staging};
use crate::host::cli::{Exit, Result, io_error};
use crate::host::platform;
use crate::host::sandbox::scratch::{CLAIM_RELEASE_WAIT, retry_claim};
use crate::host::snapshot::{DESCRIPTION_FILE, KEY_FILE, OPENVMM_DIR, SnapshotArtifact};
use crate::host::vm::VmDir;

/// Called only after the launch journal or the verified process has proved exit.
pub(super) fn cleanup(state: &LockedState) -> Result {
    #[cfg(target_os = "linux")]
    if crate::host::cli::snapshots::transfer::is_instance(state)? {
        let abandoned = state
            .capture_plan()?
            .and_then(|plan| plan.publication)
            .and_then(|publication| publication.owned)
            .is_some_and(|owned| owned.abandoned);
        crate::host::cli::snapshots::transfer::reconcile(state).map_err(|error| {
            Exit::error(
                error.code().unwrap_or(ErrorCode::Io),
                crate::host::cli::snapshots::transfer::retained_message(state, &error),
            )
        })?;
        if abandoned {
            crate::host::cli::output::print_stderr(
                "warning: instance continuation was lost; no named checkpoint was published",
            );
        }
        return Ok(());
    }
    let plan = state.capture_plan().map_err(error_with_cause)?;
    if let Some(plan) = &plan
        && matches!(
            plan.context.capture.disks,
            crate::host::config::DiskCapture::Live {
                tier: crate::host::snapshot::SnapshotTier::InstanceCheckpoint,
                ..
            }
        )
    {
        plan.prove_exit(state).map_err(error_with_cause)?;
        if let Some(owned) = plan
            .publication
            .as_ref()
            .and_then(|publication| publication.owned.as_ref())
        {
            if platform::file_identity(state.dir()).map_err(Exit::from_os_error)?
                != owned.output.state
            {
                return Err(foreign(state.dir(), "is not the reserved STATE"));
            }
            let output = state.dir().join(crate::host::snapshot::WORKLOAD_OUTPUT_DIR);
            match fs::symlink_metadata(&output) {
                Ok(_)
                    if platform::file_identity(&output).map_err(Exit::from_os_error)?
                        != owned.output.output =>
                {
                    return Err(foreign(&output, "is not the reserved finished output"));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(Exit::from_os_error(error)),
            }
        }
    }
    let mut inventory = Inventory::default();
    let mut private_scratch = false;
    for entry in fs::read_dir(state.dir()).map_err(Exit::from_os_error)? {
        let entry = entry.map_err(Exit::from_os_error)?;
        let name = entry.file_name();
        if name.to_str().and_then(RestoreEntry::named).is_some() {
            inventory.private_scratch(&entry.path())?;
            private_scratch = true;
            continue;
        }
        let Some(kind) = name
            .to_str()
            .filter(|_| plan.is_some())
            .and_then(CaptureEntry::named)
        else {
            continue;
        };
        match kind {
            CaptureEntry::Memory => inventory.file(&entry.path())?,
            CaptureEntry::Openvmm | CaptureEntry::Staging => inventory.openvmm(&entry.path())?,
            CaptureEntry::Finished => inventory.snapshot(&entry.path())?,
        }
    }
    if plan.is_none() && !private_scratch {
        return Ok(());
    }
    if private_scratch {
        let log = state.dir().join(StateFile::Log.name());
        match platform::file_identity(&log) {
            Ok(identity) => {
                let released = retry_claim(std::time::Instant::now() + CLAIM_RELEASE_WAIT, || {
                    platform::log_claim_held(&log, identity)
                        .map(|held| (!held).then_some(()))
                        .map_err(|error| {
                            crate::Error::io("cannot check the exited VM's log claim")
                                .with_source(error)
                        })
                })
                .map_err(error_with_cause)?;
                if released.is_none() {
                    return Err(Exit::error(
                        ErrorCode::StillRunning,
                        "the exited VM's log claim is still held; private scratch is retained",
                    ));
                }
            }
            Err(error) => return Err(io_error(ErrorCode::Io, &error, &log)),
        }
    }
    if let Some(publication) = plan.as_ref().and_then(|plan| plan.publication.as_ref()) {
        let probe = state.dir().join(publication.staging.as_str());
        match fs::symlink_metadata(&probe) {
            Ok(_) => inventory.probe(&probe)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(ErrorCode::Io, &error, &probe)),
        }
        if let Some(store) = Store::open_for_capture_cleanup(&publication.store)? {
            let named = store.lock(&publication.name, Deadline::after(10.0))?;
            let staged = named.staging_path(&publication.staging)?;
            match fs::symlink_metadata(&staged) {
                Ok(_) => {
                    if let Some(owned) = &publication.owned
                        && platform::file_identity(&staged).map_err(Exit::from_os_error)?
                            != owned.staging
                    {
                        return Err(foreign(&staged, "is not the reserved store staging"));
                    }
                    inventory.snapshot(&staged)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(ErrorCode::Io, &error, &staged)),
            }
            inventory.remove()?;
            platform::sync_dir(staged.parent().expect("a staging basename has a parent"))
                .map_err(error_with_cause)?;
        } else {
            inventory.remove()?;
        }
    } else {
        inventory.remove()?;
    }
    platform::sync_dir(state.dir()).map_err(error_with_cause)?;
    if plan.is_some() {
        state.remove_capture_plan().map_err(error_with_cause)?;
    }
    if plan
        .as_ref()
        .and_then(|plan| plan.publication.as_ref())
        .and_then(|publication| publication.owned.as_ref())
        .is_some_and(|owned| owned.abandoned)
    {
        crate::host::cli::output::print_stderr(
            "warning: instance continuation was lost; no named checkpoint was published",
        );
    }
    Ok(())
}

#[derive(Default)]
struct Inventory {
    files: Vec<PathBuf>,
    directories: Vec<PathBuf>,
}

impl Inventory {
    fn private_scratch(&mut self, path: &Path) -> Result {
        VmDir::open(path.parent().expect("private scratch is a direct VM child"))
            .map_err(error_with_cause)?;
        #[cfg(unix)]
        let entries = {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            // OpenVMM's temporary directory follows its umask. The checked private parent
            // prevents access through group/other bits, but the child must still be ours.
            let directory = fs::OpenOptions::new()
                .read(true)
                .custom_flags(
                    (nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_DIRECTORY).bits(),
                )
                .open(path)
                .map_err(|error| io_error(ErrorCode::ForeignFiles, &error, path))?;
            if directory.metadata().map_err(Exit::from_os_error)?.uid()
                != nix::unistd::Uid::effective().as_raw()
            {
                return Err(foreign(path, "is not owned by the current user"));
            }
            fs::read_dir(path).map_err(|error| io_error(ErrorCode::Io, &error, path))?
        };
        #[cfg(not(unix))]
        let entries = self.directory(path)?;
        for entry in entries {
            let entry = entry.map_err(Exit::from_os_error)?;
            if entry.file_name() != "scratch.img" {
                return Err(foreign(
                    &entry.path(),
                    "is not the fixed private scratch image",
                ));
            }
            self.file(&entry.path())?;
        }
        self.directories.push(path.to_owned());
        Ok(())
    }

    fn probe(&mut self, path: &Path) -> Result {
        if let Some(entry) = self.directory(path)?.next() {
            return Err(foreign(
                &entry.map_err(Exit::from_os_error)?.path(),
                "is not an empty rename probe",
            ));
        }
        self.directories.push(path.to_owned());
        Ok(())
    }

    fn directory(&self, path: &Path) -> Result<fs::ReadDir> {
        if let Some(problem) = platform::check_snapshot_dir(path).map_err(Exit::from_os_error)? {
            return Err(foreign(path, &problem));
        }
        fs::read_dir(path).map_err(|error| io_error(ErrorCode::Io, &error, path))
    }

    fn file(&mut self, path: &Path) -> Result {
        let file = platform::open_regular(path)
            .map_err(|error| io_error(ErrorCode::ForeignFiles, &error, path))?;
        if let Some(problem) = platform::private_file_problem(&file).map_err(Exit::from_os_error)? {
            return Err(foreign(path, &problem));
        }
        self.files.push(path.to_owned());
        Ok(())
    }

    fn openvmm(&mut self, path: &Path) -> Result {
        for entry in self.directory(path)? {
            let entry = entry.map_err(Exit::from_os_error)?;
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|name| SnapshotArtifact::NAMES.contains(&name))
            {
                return Err(foreign(&entry.path(), "is not a capture artifact"));
            }
            self.file(&entry.path())?;
        }
        self.directories.push(path.to_owned());
        Ok(())
    }

    fn snapshot(&mut self, path: &Path) -> Result {
        for entry in self.directory(path)? {
            let entry = entry.map_err(Exit::from_os_error)?;
            let name = entry.file_name();
            match name.to_str() {
                Some(OPENVMM_DIR) => self.openvmm(&entry.path())?,
                Some(KEY_FILE | DESCRIPTION_FILE) => self.file(&entry.path())?,
                Some(name) if metadata_temporary(name) => self.file(&entry.path())?,
                _ => return Err(foreign(&entry.path(), "is not owned capture metadata")),
            }
        }
        self.directories.push(path.to_owned());
        Ok(())
    }

    fn remove(self) -> Result {
        self.remove_preserving(None)
    }

    fn remove_preserving(mut self, preserve: Option<&Path>) -> Result {
        // A cold capture can hard-link its shared RAM into its own output. No link outside the
        // complete owned inventory may make cleanup claim a caller's file for its own.
        let mut identities = BTreeMap::new();
        for path in &self.files {
            let identity = platform::file_id(path).map_err(Exit::from_os_error)?;
            *identities.entry(identity).or_insert(0_u64) += 1;
        }
        for path in &self.files {
            let identity = platform::file_id(path).map_err(Exit::from_os_error)?;
            if link_count(path)? != identities[&identity] {
                return Err(foreign(
                    path,
                    "has links outside this capture's owned inventory",
                ));
            }
        }
        self.files.sort_by_key(
            |path| match path.file_name().and_then(|name| name.to_str()) {
                Some(crate::host::snapshot::MANIFEST_NAME) => 0,
                Some("resume.claim") => 2,
                _ => 1,
            },
        );
        for path in self
            .files
            .into_iter()
            .filter(|path| preserve.is_none_or(|preserve| !path.starts_with(preserve)))
        {
            fs::remove_file(&path).map_err(|error| io_error(ErrorCode::Io, &error, &path))?;
            if path
                .file_name()
                .is_some_and(|name| name == crate::host::snapshot::MANIFEST_NAME)
            {
                platform::sync_dir(path.parent().expect("artifact has a parent"))
                    .map_err(error_with_cause)?;
            }
        }
        for path in self
            .directories
            .into_iter()
            .filter(|path| preserve.is_none_or(|preserve| !path.starts_with(preserve)))
        {
            platform::sync_dir(&path).map_err(error_with_cause)?;
            fs::remove_dir(&path).map_err(|error| io_error(ErrorCode::Io, &error, &path))?;
        }
        Ok(())
    }
}

/// Cold instance publication retires only owned automatic aliases, never caller scratch.
#[cfg(target_os = "linux")]
pub(super) fn retire_cold_instance(state: &LockedState, output: &Path) -> Result {
    let plan = state
        .capture_plan()?
        .ok_or_else(|| foreign(state.dir(), "has no capture ownership"))?;
    plan.prove_exit(state)?;
    if plan.transaction.is_some() {
        return Err(foreign(state.dir(), "is not a cold instance launch"));
    }
    let mut inventory = Inventory::default();
    inventory.snapshot(output)?;
    for entry in fs::read_dir(state.dir()).map_err(Exit::from_os_error)? {
        let entry = entry.map_err(Exit::from_os_error)?;
        if entry.file_name().to_str().and_then(CaptureEntry::named) == Some(CaptureEntry::Memory) {
            inventory.file(&entry.path())?;
        }
    }
    inventory.remove_preserving(Some(output))?;
    platform::sync_dir(state.dir()).map_err(error_with_cause)
}

fn link_count(path: &Path) -> Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(fs::symlink_metadata(path)
            .map_err(Exit::from_os_error)?
            .nlink())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let file = platform::open_regular(path).map_err(Exit::from_os_error)?;
        // SAFETY: this output-only structure accepts an all-zero initial value.
        let mut information: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the live file handle and writable output structure outlast the call.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
            return Err(Exit::from_os_error(std::io::Error::last_os_error()));
        }
        Ok(u64::from(information.nNumberOfLinks))
    }
    #[cfg(not(any(unix, windows)))]
    Err(Exit::error(
        ErrorCode::Unsupported,
        "cannot check owned file links on this host",
    ))
}

fn metadata_temporary(name: &str) -> bool {
    split_staging(name).is_some_and(|(file, suffix)| {
        [KEY_FILE, DESCRIPTION_FILE].contains(&file)
            && suffix
                .parse::<u64>()
                .is_ok_and(|value| value.to_string() == suffix)
    })
}

pub(super) fn remove_probe(path: &Path) -> Result {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_error(ErrorCode::Io, &error, path)),
        Ok(_) => {}
    }
    let mut inventory = Inventory::default();
    inventory.probe(path)?;
    inventory.remove()
}

fn foreign(path: &Path, problem: &str) -> Exit {
    Exit::error(
        ErrorCode::ForeignFiles,
        format!(
            "refusing to remove capture entry {}: {problem}",
            path.display()
        ),
    )
}

#[cfg(test)]
mod tests;
