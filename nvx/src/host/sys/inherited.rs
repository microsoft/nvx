//! Descriptors that the process inherited from its caller, which the caller names by number, as
//! a supervisor names those of `nvx sandbox run --block-fd` and `--json-status-fd`.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

use nix::fcntl::OFlag;
use nix::libc;

use super::{Errno, LAST_STANDARD_STREAM};

/// What the process does with a descriptor that it inherited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DescriptorAccess {
    /// It reads the descriptor.
    Read,
    /// It writes the descriptor.
    Write,
}

/// Returns whether `descriptor`, a descriptor above the standard streams that the process
/// inherited, is open for `access`, as no descriptor opened with `O_PATH` is. It reads the flags
/// of the descriptor's open file description, and changes nothing.
///
/// A caller that names several descriptors checks each of them before it duplicates any with
/// [`duplicate_inherited`]: a duplicate takes the lowest free number above the standard streams,
/// which may be that of a descriptor that the caller named but the process never inherited, which
/// a later check would then find open. The caller also checks them before it opens any descriptor
/// of its own, which could take such a number too.
///
/// Fails with [`io::ErrorKind::InvalidInput`] for a standard stream, and with the error of
/// `fcntl` if it fails for another reason than a descriptor that is not open.
pub(crate) fn inherited_open_for(descriptor: RawFd, access: DescriptorAccess) -> io::Result<bool> {
    refuse_standard_stream(descriptor)?;
    // SAFETY: `F_GETFL` takes the descriptor by number and reads no memory of the process, and it
    // fails with `EBADF` for a number that no open descriptor has.
    let flags = match Errno::result(unsafe { libc::fcntl(descriptor, libc::F_GETFL) }) {
        Ok(flags) => OFlag::from_bits_retain(flags),
        Err(Errno::EBADF) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let mode = flags & OFlag::O_ACCMODE;
    let permitted = match access {
        DescriptorAccess::Read => mode == OFlag::O_RDONLY || mode == OFlag::O_RDWR,
        DescriptorAccess::Write => mode == OFlag::O_WRONLY || mode == OFlag::O_RDWR,
    };
    Ok(permitted && !flags.contains(OFlag::O_PATH))
}

/// Returns a close-on-exec duplicate of `descriptor`, a descriptor above the standard streams that
/// the process inherited, which refers to the same open file description and which the process
/// owns, so that no process that the caller starts inherits the description through it. It leaves
/// `descriptor` open and unchanged, whoever owns it.
///
/// Fails with [`io::ErrorKind::InvalidInput`] for a standard stream, and with the error of the
/// duplication, such as `EBADF` for a descriptor that is not open, or `EMFILE`.
pub(crate) fn duplicate_inherited(descriptor: RawFd) -> io::Result<OwnedFd> {
    refuse_standard_stream(descriptor)?;
    // SAFETY: `F_DUPFD_CLOEXEC` takes the descriptor by number and reads no memory of the
    // process, and it fails with `EBADF` for a number that no open descriptor has.
    let duplicate = Errno::result(unsafe {
        libc::fcntl(descriptor, libc::F_DUPFD_CLOEXEC, LAST_STANDARD_STREAM + 1)
    })?;
    // SAFETY: the duplication made the descriptor, which nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(duplicate) })
}

/// Opens anew for writing, without blocking, the pipe or FIFO that `pipe` refers to, through
/// `/proc/self/fd`, which makes an open file description of the process's own, so that its
/// `O_NONBLOCK` leaves the flags of the description that `pipe` shares with whoever passed it as
/// they are. A write through it that finds the pipe full fails with `EAGAIN` rather than waiting
/// for the reader, as when another writer of the pipe fills it after `poll` found room.
///
/// Fails as the open does, as for a pipe whose mode admits its owner alone, which another user
/// created, or for one that no reader holds open.
pub(crate) fn reopen_nonblocking(pipe: BorrowedFd<'_>) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(format!("/proc/self/fd/{}", pipe.as_raw_fd()))
}

/// Fails with [`io::ErrorKind::InvalidInput`] if `descriptor` is a standard stream, which no caller
/// names as a descriptor that the process inherited.
fn refuse_standard_stream(descriptor: RawFd) -> io::Result<()> {
    if descriptor <= LAST_STANDARD_STREAM {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a standard stream is not an inherited descriptor",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
