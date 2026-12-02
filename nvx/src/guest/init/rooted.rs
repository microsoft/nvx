//! Descriptors for the bounded return to the initramfs during a rooted capture and repair.

use crate::guest::root::Root;
use crate::guest::sys::{self, Errno, FileDescriptor, Mode, OpenFlags};
use crate::guest::view::MachineId;

pub(super) struct Roots {
    pub(super) initramfs: FileDescriptor,
    pub(super) workload: FileDescriptor,
    pub(super) machine_id: FileDescriptor,
    pub(super) scratch: Option<FileDescriptor>,
}

impl Roots {
    pub(super) fn retain(root: &Root, machine_id: &MachineId) -> Result<Self, Errno> {
        let directory = |path: &std::path::Path| {
            sys::open(
                &sys::path_c_string(path)?,
                OpenFlags::O_RDONLY
                    | OpenFlags::O_DIRECTORY
                    | OpenFlags::O_NOFOLLOW
                    | OpenFlags::O_CLOEXEC,
                Mode::empty(),
            )
        };
        Ok(Self {
            initramfs: directory(std::path::Path::new("/"))?,
            workload: directory(root.path())?,
            machine_id: machine_id.open_backing()?,
            scratch: root.scratch().map(directory).transpose()?,
        })
    }

    pub(super) fn enter_initramfs(&self) -> Result<(), Errno> {
        sys::enter_root(&self.initramfs)
    }

    pub(super) fn enter_workload(&self) -> Result<(), Errno> {
        sys::enter_root(&self.workload)
    }
}
