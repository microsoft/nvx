//! Event-driven completion of the raw helper's own cgroup freeze request.

use std::time::{Duration, Instant};

use crate::guest::sys::{self, Errno, FileDescriptor};

/// The former 500 sleeps of 10 ms, now one absolute monotonic wait budget.
pub(super) const WAIT_BUDGET: Duration = Duration::from_secs(5);
/// Bounds malformed input while exceeding the kernel's small cgroup.events record.
const EVENTS_LIMIT: usize = 4096;

/// File and clock operations of a wait, separated from its freeze owner.
trait Events {
    /// Re-reads the same opened events file from offset zero.
    fn read(&mut self) -> Result<Vec<u8>, Errno>;
    /// Waits for a priority/error notification, never ordinary readability.
    fn changed(&mut self, remaining: Duration) -> Result<bool, Errno>;
    /// Reads the monotonic clock.
    fn now(&self) -> Instant;
}

/// The same open file description the shell established before its freeze write.
struct FileEvents<'a>(&'a FileDescriptor);

impl Events for FileEvents<'_> {
    fn read(&mut self) -> Result<Vec<u8>, Errno> {
        let mut bytes = [0; EVENTS_LIMIT + 1];
        let count = self.0.pread(&mut bytes, 0)?;
        match count {
            0 => Err(Errno::ENODEV),
            count if count > EVENTS_LIMIT => Err(Errno::EINVAL),
            count => Ok(bytes[..count].to_vec()),
        }
    }

    fn changed(&mut self, remaining: Duration) -> Result<bool, Errno> {
        sys::priority_or_error(self.0, remaining)
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Waits on the descriptor that the shell opened before writing cgroup.freeze.
///
/// This never writes or thaws the cgroup: the shell retains its rollback flags
/// throughout the wait, including when it receives a signal.
pub(super) fn wait(descriptor: &FileDescriptor, mut trace: impl FnMut(&str)) -> Result<(), Errno> {
    let mut events = FileEvents(descriptor);
    let deadline = events.now() + WAIT_BUDGET;
    wait_until(&mut events, deadline, &mut trace)
}

/// Rechecks state after every wake/interruption under one unchanged absolute deadline.
fn wait_until(
    events: &mut impl Events,
    deadline: Instant,
    trace: &mut impl FnMut(&str),
) -> Result<(), Errno> {
    trace("freezer.wait.begin");
    let result = loop {
        if events.now() >= deadline {
            break Err(Errno::ETIMEDOUT);
        }
        trace("freezer.read.begin");
        let bytes = match events.read() {
            Ok(bytes) => bytes,
            Err(Errno::EINTR) => continue,
            Err(error) => break Err(error),
        };
        trace("freezer.read.end");
        if events.now() >= deadline {
            break Err(Errno::ETIMEDOUT);
        }
        match frozen(&bytes) {
            Ok(true) => break Ok(()),
            Err(error) => break Err(error),
            Ok(false) => {}
        }
        let remaining = deadline.saturating_duration_since(events.now());
        trace("freezer.notification.begin");
        match events.changed(remaining) {
            Ok(_) | Err(Errno::EINTR) => {}
            Err(error) => break Err(error),
        }
        trace("freezer.notification.end");
    };
    trace(if result.is_ok() {
        "freezer.wait.end"
    } else {
        "freezer.wait.failed"
    });
    result
}

/// Requires a unique frozen flag while accepting unrelated kernel event counters.
fn frozen(bytes: &[u8]) -> Result<bool, Errno> {
    let mut value = None;
    for line in bytes.split(|&byte| byte == b'\n') {
        let mut fields = line
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty());
        if fields.next() != Some(b"frozen".as_slice()) {
            continue;
        }
        if value.is_some() {
            return Err(Errno::EINVAL);
        }
        value = match fields.next() {
            Some(b"0") => Some(false),
            Some(b"1") => Some(true),
            _ => return Err(Errno::EINVAL),
        };
        if fields.next().is_some() {
            return Err(Errno::EINVAL);
        }
    }
    value.ok_or(Errno::EINVAL)
}

#[cfg(test)]
mod tests;
