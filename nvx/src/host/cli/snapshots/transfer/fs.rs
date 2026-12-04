//! Descriptor-relative, bounded transaction I/O and timestamp-free identities.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use nix::fcntl::OFlag;
use serde::{Deserialize, Serialize};

use super::{Transfer, invalid};
use crate::ErrorCode;
use crate::host::cli::{Exit, Result};
use crate::host::platform;

/// In-place writes legitimately change mtime and ctime.
pub(in crate::host::cli) type FileIdentity = (u64, u64);
/// Records contain only bounded paths, IDs and the fixed inventory.
const MAX_RECORD: u64 = 64 * 1024;

fn opened(error: io::Error) -> Exit {
    Exit::error(
        if error.kind() == io::ErrorKind::NotFound {
            ErrorCode::NotFound
        } else {
            ErrorCode::Io
        },
        error.to_string(),
    )
}

#[derive(Debug)]
pub(in crate::host::cli) struct HeldDir {
    pub(super) path: PathBuf,
    file: File,
}

impl HeldDir {
    /// Performs OpenVMM's exact O_TMPFILE/link operation through the retained source directory.
    pub(in crate::host::cli) fn probe_publication(
        &self,
        destination: &Self,
        name: &str,
        uppers: &[&File],
    ) -> Result {
        use nix::fcntl::AtFlags;
        use nix::unistd::linkat;
        self.check()?;
        destination.absent(name)?;
        let temporary = OpenOptions::new()
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(OFlag::O_TMPFILE.bits())
            .open(self.child("."))
            .map_err(opened)?;
        let mount = Self::mount_id(&temporary)?;
        for file in uppers {
            if Self::mount_id(file)? != mount {
                return Err(invalid("instance publication crosses a mount boundary"));
            }
        }
        let linked = linkat(
            &temporary,
            "",
            &destination.file,
            name,
            AtFlags::AT_EMPTY_PATH,
        )
        .or_else(|_| {
            linkat(
                nix::fcntl::AT_FDCWD,
                &PathBuf::from("/proc/self/fd").join(temporary.as_raw_fd().to_string()),
                &destination.file,
                name,
                AtFlags::AT_SYMLINK_FOLLOW,
            )
        });
        linked.map_err(|error| {
            invalid(format!(
                "instance exact-file publication is unavailable: {error}"
            ))
        })?;
        let metadata = temporary.metadata().map_err(Exit::from_os_error)?;
        let owned = OwnedFile {
            name: name.to_owned(),
            identity: (metadata.dev(), metadata.ino()),
            length: 0,
        };
        owned.verify(destination, 1)?;
        destination.remove(name)?;
        destination.sync()
    }

    pub(in crate::host::cli) fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, true)
    }

    /// The descriptor's kernel mount ID, the same namespace as STATX_MNT_ID.
    fn mount_id(file: &File) -> Result<u64> {
        let path = PathBuf::from("/proc/self/fdinfo").join(file.as_raw_fd().to_string());
        let bytes = platform::read_at_most(
            File::open(path).map_err(opened)?,
            4096,
            "descriptor mount identity",
        )
        .map_err(opened)?;
        std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
            })
            .ok_or_else(|| invalid("cannot identify the instance descriptor's mount"))
    }

    pub(super) fn open_parent(path: &Path) -> Result<Self> {
        Self::open_with(path, false)
    }

    fn open_with(path: &Path, private: bool) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(path)
            .map_err(opened)?;
        let metadata = file.metadata().map_err(Exit::from_os_error)?;
        if private
            && (metadata.uid() != nix::unistd::Uid::effective().as_raw()
                || metadata.mode() & 0o077 != 0)
        {
            return Err(invalid(
                "an ownership directory is not private to the current user",
            ));
        }
        let held = Self {
            path: std::fs::canonicalize(path).map_err(Exit::from_os_error)?,
            file,
        };
        held.check()?;
        Ok(held)
    }

    pub(in crate::host::cli) fn identity(&self) -> Result<FileIdentity> {
        let metadata = self.file.metadata().map_err(Exit::from_os_error)?;
        Ok((metadata.dev(), metadata.ino()))
    }

    pub(in crate::host::cli) fn require(&self, expected: FileIdentity) -> Result {
        self.check()?;
        if self.identity()? != expected {
            return Err(invalid("an ownership directory was replaced"));
        }
        Ok(())
    }

    pub(in crate::host::cli) fn check(&self) -> Result {
        let metadata = std::fs::symlink_metadata(&self.path).map_err(Exit::from_os_error)?;
        if !metadata.is_dir() || (metadata.dev(), metadata.ino()) != self.identity()? {
            return Err(invalid("an ownership directory pathname was substituted"));
        }
        Ok(())
    }

    /// `/proc/self/fd` names this retained directory, not a mutable pathname ancestor.
    pub(in crate::host::cli) fn child(&self, name: impl AsRef<Path>) -> PathBuf {
        PathBuf::from("/proc/self/fd")
            .join(self.file.as_raw_fd().to_string())
            .join(name)
    }

    pub(in crate::host::cli) fn open_file(&self, name: &str, writable: bool) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(writable)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(self.child(name))
            .map_err(opened)?;
        let metadata = file.metadata().map_err(Exit::from_os_error)?;
        if !metadata.is_file()
            || metadata.uid() != nix::unistd::Uid::effective().as_raw()
            || metadata.mode() & 0o077 != 0
        {
            return Err(invalid(format!(
                "{name} is not an owned private regular file"
            )));
        }
        Ok(file)
    }

    pub(in crate::host::cli) fn read(&self, name: &str, bound: u64) -> Result<Vec<u8>> {
        platform::read_at_most(self.open_file(name, false)?, bound, "an ownership record")
            .map_err(Exit::from_os_error)
    }

    pub(in crate::host::cli) fn absent(&self, name: &str) -> Result {
        self.check()?;
        match std::fs::symlink_metadata(self.child(name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(Exit::from_os_error(error)),
            Ok(_) => Err(invalid(format!("owned destination {name} already exists"))),
        }
    }

    pub(in crate::host::cli) fn inventory(&self, expected: &[&str]) -> Result {
        let mut actual = self.names()?;
        let mut expected = expected
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>();
        actual.sort();
        expected.sort();
        if actual != expected {
            return Err(invalid("the owned artifact inventory changed"));
        }
        Ok(())
    }

    pub(in crate::host::cli) fn names(&self) -> Result<Vec<String>> {
        self.check()?;
        std::fs::read_dir(self.child("."))
            .map_err(Exit::from_os_error)?
            .map(|entry| {
                entry
                    .map_err(Exit::from_os_error)?
                    .file_name()
                    .into_string()
                    .map_err(|_| invalid("an owned entry has a non-Unicode basename"))
            })
            .collect()
    }

    pub(in crate::host::cli) fn rename(&self, name: &OsStr, to: &Self, target: &OsStr) -> Result {
        self.check()?;
        to.check()?;
        platform::rename_no_replace(&self.child(name), &to.child(target))
            .map_err(Exit::from_os_error)
    }

    pub(in crate::host::cli) fn remove(&self, name: &str) -> Result {
        self.check()?;
        #[cfg(test)]
        platform::durability::tests::before_operation("unlink").map_err(Exit::from_os_error)?;
        match nix::unistd::unlinkat(&self.file, name, nix::unistd::UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(nix::errno::Errno::ENOENT) => Ok(()),
            Err(error) => Err(Exit::from_os_error(error.into())),
        }
    }

    pub(in crate::host::cli) fn sync(&self) -> Result {
        self.check()?;
        platform::durability::sync(&self.file, "directory").map_err(Exit::from_os_error)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::host::cli) struct OwnedFile {
    pub(in crate::host::cli) name: String,
    pub(in crate::host::cli) identity: FileIdentity,
    pub(in crate::host::cli) length: u64,
}

impl OwnedFile {
    pub(in crate::host::cli) fn inspect(
        directory: &HeldDir,
        name: &str,
        length: Option<u64>,
    ) -> Result<Self> {
        let file = directory.open_file(name, false)?;
        let metadata = file.metadata().map_err(Exit::from_os_error)?;
        if length.is_some_and(|expected| expected != metadata.len()) || metadata.nlink() != 1 {
            return Err(invalid(format!(
                "{name} requires its exact length and nlink == 1"
            )));
        }
        Ok(Self {
            name: name.to_owned(),
            identity: (metadata.dev(), metadata.ino()),
            length: metadata.len(),
        })
    }

    pub(in crate::host::cli) fn verify(&self, directory: &HeldDir, links: u64) -> Result<File> {
        let file = directory.open_file(&self.name, false)?;
        self.verify_file(&file, links)?;
        Ok(file)
    }

    pub(in crate::host::cli) fn verify_file(&self, file: &File, links: u64) -> Result {
        let metadata = file.metadata().map_err(Exit::from_os_error)?;
        if (metadata.dev(), metadata.ino()) != self.identity
            || metadata.len() != self.length
            || metadata.nlink() != links
        {
            return Err(invalid(format!(
                "{} identity, length or nlink changed",
                self.name
            )));
        }
        Ok(())
    }
}

fn temporary(name: &str, record: &Transfer) -> String {
    format!(".{name}.{}.tmp", record.transaction)
}

pub(super) fn optional_json(directory: &HeldDir, name: &str) -> Result<Option<serde_json::Value>> {
    // Classification reads do not grant deletion authority. The private parent also protects
    // ordinary configuration files whose owner did not restrict their individual mode.
    let read = platform::open_regular(&directory.child(name))
        .and_then(|file| platform::read_at_most(file, 1024 * 1024, "lifecycle evidence"))
        .map_err(opened);
    match read {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| invalid(format!("malformed ownership evidence {name}: {error}"))),
        Err(error) if error.code() == Some(ErrorCode::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

fn decode(directory: &HeldDir, name: &str) -> Result<Transfer> {
    let bytes = directory.read(name, MAX_RECORD)?;
    let record: Transfer = serde_json::from_slice(&bytes)
        .map_err(|error| invalid(format!("malformed transfer record {name}: {error}")))?;
    record.check()?;
    Ok(record)
}

/// Interrupted replacement files participate in the irreversible-arm decision.
pub(super) fn read_record(directory: &HeldDir, name: &str) -> Result<Option<Transfer>> {
    let mut record = match decode(directory, name) {
        Ok(record) => Some(record),
        Err(error) if error.code() == Some(ErrorCode::NotFound) => None,
        Err(error) => return Err(error),
    };
    for candidate in directory.names()? {
        if candidate.starts_with(&format!(".{name}.")) && candidate.ends_with(".tmp") {
            let replacement = decode(directory, &candidate)?;
            if candidate != temporary(name, &replacement) {
                return Err(invalid("an ownership replacement has a foreign basename"));
            }
            match &mut record {
                Some(record) => record.merge(&replacement)?,
                None => record = Some(replacement),
            }
        }
    }
    Ok(record)
}

pub(super) fn write_record(
    directory: &HeldDir,
    name: &str,
    expected: Option<&Transfer>,
    record: &Transfer,
) -> Result {
    if read_record(directory, name)?.as_ref() != expected {
        return Err(invalid(
            "transfer compare-and-swap refused a changed record",
        ));
    }
    let bytes = serde_json::to_vec(record).map_err(|error| invalid(error.to_string()))?;
    if bytes.len() as u64 > MAX_RECORD {
        return Err(invalid("a transfer record exceeds its bound"));
    }
    let temporary = temporary(name, record);
    let mut file =
        platform::create_new(&directory.child(&temporary)).map_err(Exit::from_os_error)?;
    file.write_all(&bytes)
        .and_then(|()| platform::durability::sync(&file, "file"))
        .map_err(Exit::from_os_error)?;
    directory.check()?;
    if expected.is_some() {
        std::fs::rename(directory.child(&temporary), directory.child(name))
            .map_err(Exit::from_os_error)?;
    } else {
        directory.rename(temporary.as_ref(), directory, name.as_ref())?;
    }
    directory.sync()
}

pub(super) fn remove_record(directory: &HeldDir, name: &str, record: &Transfer) -> Result {
    let current =
        read_record(directory, name)?.ok_or_else(|| invalid("a transfer record disappeared"))?;
    if !current.same(record) {
        return Err(invalid(
            "transfer compare-and-swap refused foreign authority",
        ));
    }
    // Replacements first: a crash may keep the final record, never hide an irreversible arm.
    let replacement = temporary(name, record);
    if directory.names()?.contains(&replacement) {
        directory.remove(&replacement)?;
    }
    directory.remove(name)?;
    directory.sync()
}
