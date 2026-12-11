//! The single active execution's cgroup. Only an execution with limits touches the hierarchy.

use std::fs;
use std::path::Path;

use crate::guest::sys::{self, Errno, FileDescriptor, Mode, OpenFlags};
use crate::protocol::exec::ResourceLimits;

/// The guest agent runs one execution at a time and never reuses a live leaf.
const LEAF: &str = "/sys/fs/cgroup/nvx-exec";

/// Kernel operations on the owned leaf, including its nonblocking retirement.
pub(crate) trait ExecutionCgroup: Send {
    /// Opens the directory for atomic child placement.
    fn directory(&self) -> Result<FileDescriptor, Errno>;
    /// Whether the memory controller has recorded a kill.
    fn oom_killed(&self) -> Result<bool, Errno>;
    /// Ends remaining members, including those outside the leader's process group.
    fn kill(&self) -> Result<(), Errno>;
    /// Removes an empty leaf; a populated one remains owned.
    fn remove_if_empty(&mut self) -> Result<bool, Errno>;
}

/// Owns the newly created leaf until it is empty and removed.
pub(super) struct Leaf {
    /// Disarms drop after successful explicit removal.
    removed: bool,
    /// Only a request for a memory limit requires the memory controller's events.
    memory: bool,
}

impl Leaf {
    /// Configures the requested limits before the launcher can obtain a placement descriptor.
    pub(super) fn prepare(
        limits: ResourceLimits,
    ) -> Result<Option<Box<dyn ExecutionCgroup>>, Errno> {
        let controllers = match (limits.memory_max, limits.pids_max) {
            (None, None) => return Ok(None),
            (Some(_), None) => b"+memory".as_slice(),
            (None, Some(_)) => b"+pids",
            (Some(_), Some(_)) => b"+memory +pids",
        };
        sys::mount_cgroup2()?;
        sys::write_file(c"/sys/fs/cgroup/cgroup.subtree_control", controllers)?;
        // Never adopt a leftover or foreign leaf, even if it looks empty.
        fs::create_dir(LEAF).map_err(|error| sys::errno_of(&error))?;
        let leaf = Self {
            removed: false,
            memory: limits.memory_max.is_some(),
        };
        if let Some(bytes) = limits.memory_max {
            let path = c"/sys/fs/cgroup/nvx-exec/memory.max";
            sys::write_number(path, bytes)?;
            // Linux saturates very large values to "max". Never accept an unlimited result.
            if sys::read_number::<u64>(path)? > bytes.get() {
                return Err(Errno::ERANGE);
            }
            sys::write_number(c"/sys/fs/cgroup/nvx-exec/memory.oom.group", 1)?;
            leaf.oom_killed()?;
        }
        if let Some(tasks) = limits.pids_max {
            sys::write_number(c"/sys/fs/cgroup/nvx-exec/pids.max", tasks)?;
        }
        Ok(Some(Box::new(leaf)))
    }
}

impl ExecutionCgroup for Leaf {
    fn directory(&self) -> Result<FileDescriptor, Errno> {
        sys::open(
            c"/sys/fs/cgroup/nvx-exec",
            OpenFlags::O_DIRECTORY | OpenFlags::O_CLOEXEC | OpenFlags::O_NOFOLLOW,
            Mode::empty(),
        )
    }

    fn oom_killed(&self) -> Result<bool, Errno> {
        if !self.memory {
            return Ok(false);
        }
        counter("memory.events", "oom_kill").map(|count| count != 0)
    }

    fn kill(&self) -> Result<(), Errno> {
        sys::write_number(c"/sys/fs/cgroup/nvx-exec/cgroup.kill", 1)
    }

    fn remove_if_empty(&mut self) -> Result<bool, Errno> {
        match fs::remove_dir(LEAF).map_err(|error| sys::errno_of(&error)) {
            Ok(()) => {
                self.removed = true;
                Ok(true)
            }
            Err(Errno::EBUSY) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

impl Drop for Leaf {
    fn drop(&mut self) {
        if self.removed {
            return;
        }
        let cleanup = self.remove_if_empty().and_then(|empty| {
            if empty {
                return Ok(());
            }
            self.kill()?;
            self.remove_if_empty()?.then_some(()).ok_or(Errno::EBUSY)
        });
        if let Err(error) = cleanup {
            sys::write_standard_error(
                format!("nvx-init: cannot remove execution cgroup: {error}\n").as_bytes(),
            );
        }
    }
}

/// Reads a named kernel counter; a missing or malformed value is not a zero.
fn counter(file: &str, key: &str) -> Result<u64, Errno> {
    let events =
        fs::read_to_string(Path::new(LEAF).join(file)).map_err(|error| sys::errno_of(&error))?;
    events
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(' ')?;
            (name == key).then(|| value.parse().ok()).flatten()
        })
        .ok_or(Errno::EPROTO)
}
