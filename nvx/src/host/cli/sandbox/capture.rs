//! Exit-only cleanup of the fixed capture inventory. Recovery never finishes or publishes it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::error_with_cause;
use crate::ErrorCode;
use crate::host::cli::deadline::Deadline;
use crate::host::cli::snapshots::Store;
use crate::host::cli::store::{CaptureEntry, LockedState, split_staging};
use crate::host::cli::{Exit, Result, io_error};
use crate::host::platform;
use crate::host::snapshot::{DESCRIPTION_FILE, KEY_FILE, OPENVMM_DIR, SnapshotArtifact};

/// Called only after the launch journal or the verified process has proved exit.
pub(super) fn cleanup(state: &LockedState) -> Result {
    let Some(plan) = state.capture_plan().map_err(error_with_cause)? else {
        return Ok(());
    };
    let mut inventory = Inventory::default();
    for entry in fs::read_dir(state.dir()).map_err(Exit::from_os_error)? {
        let entry = entry.map_err(Exit::from_os_error)?;
        let Some(kind) = entry.file_name().to_str().and_then(CaptureEntry::named) else {
            continue;
        };
        match kind {
            CaptureEntry::Memory => inventory.file(&entry.path())?,
            CaptureEntry::Openvmm | CaptureEntry::Staging => inventory.openvmm(&entry.path())?,
            CaptureEntry::Finished => inventory.snapshot(&entry.path())?,
        }
    }
    if let Some(publication) = &plan.publication {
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
                Ok(_) => inventory.snapshot(&staged)?,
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
    state.remove_capture_plan().map_err(error_with_cause)
}

#[derive(Default)]
struct Inventory {
    files: Vec<PathBuf>,
    directories: Vec<PathBuf>,
}

impl Inventory {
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
        // A cold capture can hard-link its shared RAM into its own output. No link outside the
        // complete owned inventory may make cleanup claim a caller's file for its own.
        let mut identities = BTreeMap::new();
        for path in &self.files {
            let identity = platform::file_id(path).map_err(Exit::from_os_error)?;
            *identities.entry(identity).or_insert(0_u64) += 1;
        }
        #[cfg(unix)]
        for path in &self.files {
            use std::os::unix::fs::MetadataExt;
            let metadata = fs::symlink_metadata(path).map_err(Exit::from_os_error)?;
            let identity = platform::file_id(path).map_err(Exit::from_os_error)?;
            if metadata.nlink() != identities[&identity] {
                return Err(foreign(
                    path,
                    "has links outside this capture's owned inventory",
                ));
            }
        }
        for path in self.files {
            fs::remove_file(&path).map_err(|error| io_error(ErrorCode::Io, &error, &path))?;
        }
        for path in self.directories {
            platform::sync_dir(&path).map_err(error_with_cause)?;
            fs::remove_dir(&path).map_err(|error| io_error(ErrorCode::Io, &error, &path))?;
        }
        Ok(())
    }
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
