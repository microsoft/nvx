use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};

use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl, open};
use nix::sys::stat::Mode;
use nix::unistd::pipe2;

use super::{DescriptorAccess, duplicate_inherited, inherited_open_for};

/// Returns whether `descriptor` closes on exec.
fn closes_on_exec(descriptor: &OwnedFd) -> bool {
    FdFlag::from_bits_retain(fcntl(descriptor, FcntlArg::F_GETFD).unwrap())
        .contains(FdFlag::FD_CLOEXEC)
}

#[test]
fn a_duplicate_closes_on_exec_and_shares_the_description_that_it_leaves_open() {
    let (reader, writer) = pipe2(OFlag::O_CLOEXEC).unwrap();
    let read_copy = duplicate_inherited(reader.as_raw_fd()).unwrap();
    let write_copy = duplicate_inherited(writer.as_raw_fd()).unwrap();
    // A plain duplicate would not close on exec, whatever its original does.
    assert!(closes_on_exec(&read_copy));
    assert!(closes_on_exec(&write_copy));
    assert_ne!(read_copy.as_raw_fd(), reader.as_raw_fd());
    File::from(write_copy).write_all(b"copy").unwrap();
    let mut read = [0; 4];
    File::from(read_copy).read_exact(&mut read).unwrap();
    assert_eq!(&read, b"copy");
    // The originals stay open once their copies are closed.
    let (mut reader, mut writer) = (File::from(reader), File::from(writer));
    writer.write_all(b"kept").unwrap();
    reader.read_exact(&mut read).unwrap();
    assert_eq!(&read, b"kept");
}

#[test]
fn a_descriptor_is_open_for_the_access_of_its_description_alone() {
    let (reader, writer) = pipe2(OFlag::O_CLOEXEC).unwrap();
    let path = open("/", OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty()).unwrap();
    let both = open("/dev/null", OFlag::O_RDWR | OFlag::O_CLOEXEC, Mode::empty()).unwrap();
    let (read, write) = (DescriptorAccess::Read, DescriptorAccess::Write);
    for (descriptor, access, open) in [
        (reader.as_raw_fd(), read, true),
        (reader.as_raw_fd(), write, false),
        (writer.as_raw_fd(), write, true),
        (writer.as_raw_fd(), read, false),
        (path.as_raw_fd(), read, false),
        (path.as_raw_fd(), write, false),
        (both.as_raw_fd(), read, true),
        (both.as_raw_fd(), write, true),
        // No process has this many descriptors open.
        (i32::MAX, read, false),
    ] {
        assert_eq!(
            inherited_open_for(descriptor, access).unwrap(),
            open,
            "{descriptor} for {access:?}"
        );
    }
    let error = duplicate_inherited(i32::MAX).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(nix::libc::EBADF), "{error}");
}

#[test]
fn a_standard_stream_is_no_inherited_descriptor() {
    for descriptor in 0..=2 {
        for error in [
            inherited_open_for(descriptor, DescriptorAccess::Read).unwrap_err(),
            duplicate_inherited(descriptor).unwrap_err(),
        ] {
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::InvalidInput,
                "{descriptor}"
            );
        }
    }
}
