//! A detached cgroup v2 mount owned only by PID 1, never attached beneath the workload root.

use std::collections::BTreeSet;
use std::fmt;
use std::time::{Duration, Instant};

use crate::guest::sys::{self, Errno, FileDescriptor, Mode, OpenFlags};

const WORKLOAD: &std::ffi::CStr = c"nvx-workload";
const CHECK_TIMEOUT: Duration = Duration::from_secs(1);
const ROLLBACK_TIMEOUT: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(1);
const MAX_EVENTS_BYTES: usize = 4096;

/// The freeze failure and, when rollback failed too, the failure that requires ending the VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FreezeFailure {
    /// The original refusal or I/O failure.
    pub(crate) cause: Errno,
    /// A failed checked rollback; when present, no workload may be admitted again.
    pub(crate) thaw: Option<Errno>,
}

impl From<Errno> for FreezeFailure {
    fn from(cause: Errno) -> Self {
        Self { cause, thaw: None }
    }
}

impl fmt::Display for FreezeFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.cause.fmt(formatter)?;
        if let Some(thaw) = self.thaw {
            write!(formatter, "; failed to thaw the workload: {thaw}")?;
        }
        Ok(())
    }
}

impl std::error::Error for FreezeFailure {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admission {
    Open,
    Quiescing,
    Frozen,
    Repairing,
    Failed,
}

/// The retained mount and controls survive the root switch. Only a workload child's procs
/// descriptor leaves this owner, and that child closes it before executing workload code.
pub(crate) struct WorkloadFreezer {
    _mount: FileDescriptor,
    directory: FileDescriptor,
    state: State<Files>,
}

impl WorkloadFreezer {
    /// Creates nothing when disabled. An enabled boot checks an empty private subtree's
    /// freeze/thaw before admitting any workload.
    pub(crate) fn create(enabled: bool) -> Result<Option<Self>, FreezeFailure> {
        create_with(enabled, || {
            let mount = sys::mount_detached(&sys::CGROUP2)?;
            sys::create_directory_at(&mount, WORKLOAD, Mode::S_IRWXU)?;
            let directory = sys::open_beneath(
                &mount,
                WORKLOAD,
                OpenFlags::O_RDONLY | OpenFlags::O_DIRECTORY,
                Mode::empty(),
                false,
            )?;
            directory.set_mode(Mode::S_IRWXU)?;
            let status = sys::file_status(&directory)?;
            if status.kind != sys::FileKind::Directory || status.owner != 0 || status.mode != 0o700
            {
                return Err(Errno::EPERM.into());
            }
            let freeze = control(&directory, c"cgroup.freeze", OpenFlags::O_WRONLY)?;
            let events = control(&directory, c"cgroup.events", OpenFlags::O_RDONLY)?;
            control(&directory, c"cgroup.procs", OpenFlags::O_WRONLY)?.close()?;
            let mut freezer = Self {
                _mount: mount,
                directory,
                state: State {
                    io: Files { freeze, events },
                    admission: Admission::Open,
                },
            };
            freezer.freeze_until(Instant::now() + CHECK_TIMEOUT)?;
            freezer
                .thaw(Instant::now() + CHECK_TIMEOUT)
                .map_err(|cause| FreezeFailure {
                    cause,
                    thaw: Some(cause),
                })?;
            Ok(freezer)
        })
    }

    /// Opens the child's placement control in the parent, refusing starts until thaw completed.
    pub(crate) fn prepare_child(&self) -> Result<FileDescriptor, Errno> {
        self.state.admit()?;
        control(&self.directory, c"cgroup.procs", OpenFlags::O_WRONLY)
    }

    pub(crate) fn admit(&self) -> Result<(), Errno> {
        self.state.admit()
    }

    pub(crate) fn close_admission(&mut self) -> Result<(), Errno> {
        self.state.admit()?;
        self.state.admission = Admission::Quiescing;
        Ok(())
    }

    pub(crate) fn cancel_admission(&mut self) {
        if self.state.admission == Admission::Quiescing {
            self.state.admission = Admission::Open;
        }
    }

    /// Freezes by the caller's deadline. A failure attempts and verifies a thaw under a separate
    /// bounded rollback budget. The caller checks actual admission after failure: an already
    /// failed freezer can refuse before attempting rollback, without a new `thaw` error.
    pub(crate) fn freeze_until(&mut self, deadline: Instant) -> Result<(), FreezeFailure> {
        self.state.freeze_until(deadline)
    }

    /// Always attempts the thaw write, even after expiry, and reopens admission only after a
    /// complete events record confirms it before the deadline. Failure is terminal.
    pub(crate) fn thaw(&mut self, deadline: Instant) -> Result<(), Errno> {
        self.state.thaw(deadline)
    }
}

fn create_with<T>(
    enabled: bool,
    create: impl FnOnce() -> Result<T, FreezeFailure>,
) -> Result<Option<T>, FreezeFailure> {
    enabled.then(create).transpose()
}

fn control(
    directory: &FileDescriptor,
    name: &std::ffi::CStr,
    flags: OpenFlags,
) -> Result<FileDescriptor, Errno> {
    sys::open_beneath(directory, name, flags, Mode::empty(), false)
}

trait Io {
    fn set_frozen(&mut self, frozen: bool) -> Result<(), Errno>;
    fn events(&mut self) -> Result<Vec<u8>, Errno>;
    fn now(&self) -> Instant;
    fn pause(&mut self, deadline: Instant);
}

struct Files {
    freeze: FileDescriptor,
    events: FileDescriptor,
}

impl Io for Files {
    fn set_frozen(&mut self, frozen: bool) -> Result<(), Errno> {
        self.freeze.write_all(if frozen { b"1\n" } else { b"0\n" })
    }

    fn events(&mut self) -> Result<Vec<u8>, Errno> {
        let mut bytes = Vec::new();
        let mut buffer = [0; 256];
        loop {
            let count = match self.events.pread(&mut buffer, bytes.len() as u64) {
                Err(Errno::EINTR) => continue,
                result => result?,
            };
            if count == 0 {
                return Ok(bytes);
            }
            if bytes.len() + count > MAX_EVENTS_BYTES {
                return Err(Errno::EOVERFLOW);
            }
            bytes.extend_from_slice(&buffer[..count]);
        }
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn pause(&mut self, deadline: Instant) {
        std::thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(self.now())));
    }
}

struct State<I> {
    io: I,
    admission: Admission,
}

impl<I: Io> State<I> {
    fn admit(&self) -> Result<(), Errno> {
        if self.admission == Admission::Open {
            Ok(())
        } else {
            Err(Errno::EBUSY)
        }
    }

    fn freeze_until(&mut self, deadline: Instant) -> Result<(), FreezeFailure> {
        if !matches!(self.admission, Admission::Open | Admission::Quiescing) {
            return Err(Errno::EBUSY.into());
        }
        self.admission = Admission::Quiescing;
        let result = check_deadline(&self.io, deadline)
            .and_then(|()| self.io.set_frozen(true))
            .and_then(|()| wait_for(&mut self.io, true, deadline));
        if let Err(cause) = result {
            let rollback_deadline = self.io.now() + ROLLBACK_TIMEOUT;
            return Err(FreezeFailure {
                cause,
                thaw: self.thaw(rollback_deadline).err(),
            });
        }
        self.admission = Admission::Frozen;
        Ok(())
    }

    fn thaw(&mut self, deadline: Instant) -> Result<(), Errno> {
        if self.admission == Admission::Failed {
            return Err(Errno::EIO);
        }
        self.admission = Admission::Repairing;
        let result = self
            .io
            .set_frozen(false)
            .and_then(|()| wait_for(&mut self.io, false, deadline));
        self.admission = if result.is_ok() {
            Admission::Open
        } else {
            Admission::Failed
        };
        result
    }
}

fn check_deadline(io: &impl Io, deadline: Instant) -> Result<(), Errno> {
    if io.now() >= deadline {
        Err(Errno::ETIMEDOUT)
    } else {
        Ok(())
    }
}

fn wait_for(io: &mut impl Io, frozen: bool, deadline: Instant) -> Result<(), Errno> {
    loop {
        check_deadline(io, deadline)?;
        let observed = frozen_event(&io.events()?)?;
        check_deadline(io, deadline)?;
        if observed == frozen {
            return Ok(());
        }
        io.pause(deadline);
    }
}

/// Parses the whole key/value record, not a matching prefix or one selected line.
fn frozen_event(bytes: &[u8]) -> Result<bool, Errno> {
    let text = std::str::from_utf8(bytes).map_err(|_| Errno::EPROTO)?;
    let mut keys = BTreeSet::new();
    let mut populated = None;
    let mut frozen = None;
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        let key = fields.next().ok_or(Errno::EPROTO)?;
        let value = fields.next().ok_or(Errno::EPROTO)?;
        if fields.next().is_some()
            || !keys.insert(key)
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || value.is_empty()
            || !value.bytes().all(|byte| byte.is_ascii_digit())
            || value.parse::<u64>().is_err()
        {
            return Err(Errno::EPROTO);
        }
        if matches!(key, "populated" | "frozen") {
            let value = match value {
                "0" => false,
                "1" => true,
                _ => return Err(Errno::EPROTO),
            };
            if key == "frozen" {
                frozen = Some(value);
            } else {
                populated = Some(value);
            }
        }
    }
    populated.ok_or(Errno::EPROTO)?;
    frozen.ok_or(Errno::EPROTO)
}

#[cfg(test)]
mod tests;
