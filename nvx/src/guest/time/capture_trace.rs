//! Opt-in kernel-ring markers or buffered native timing printed after a command's outcome.

use std::ffi::OsStr;
use std::io::Write;
use std::sync::{Mutex, OnceLock};

use super::system::{PrivilegedOps, RealOps, clock_ns};
use crate::guest::sys;

/// The exact environment setting that enables capture phase diagnostics.
const ENVIRONMENT: &str = "NVX_CAPTURE_TRACE";
/// Each executable samples its environment once, before any capture can resume its memory.
static ENABLED: OnceLock<bool> = OnceLock::new();
/// Buffered timing does not wake the kernel-log watcher.
static MEMORY_ENABLED: OnceLock<bool> = OnceLock::new();
/// A command records only a bounded number of diagnostics.
const RECORD_LIMIT: usize = 512;
/// One executable's phase buffer, shared by its typed ABI call runtimes.
static RECORDS: Mutex<Vec<Record>> = Mutex::new(Vec::new());

/// A stamp kept without log output until its command has an outcome.
struct Record {
    /// Capture boundary name.
    phase: String,
    /// Generation known at the boundary, not at the later print.
    generation: u32,
    /// Guest process that recorded the stamp.
    pid: i32,
    /// Monotonic nanoseconds at the boundary.
    timestamp_ns: i64,
    /// Guest UTC for independent host-clock alignment.
    utc_ns: i64,
}

/// A runtime's diagnostic choice, separated from its privileged-operation implementation.
pub(super) struct Trace {
    /// False avoids formatting, process-ID reads and kernel-log operations.
    pub(super) enabled: bool,
    /// Timing accumulates in memory instead of writing the kernel log.
    pub(super) memory: bool,
}

impl Trace {
    /// Creates a runtime without diagnostics, independent of its caller's environment.
    pub(super) const fn disabled() -> Self {
        Self {
            enabled: false,
            memory: false,
        }
    }

    /// Reads the process-wide opt-in without changing any capture or repair setting.
    pub(super) fn from_environment() -> Self {
        let memory = *MEMORY_ENABLED
            .get_or_init(|| requested(std::env::var_os("NVX_CAPTURE_TIMING").as_deref()));
        Self {
            enabled: memory
                || *ENABLED.get_or_init(|| requested(std::env::var_os(ENVIRONMENT).as_deref())),
            memory,
        }
    }

    /// Records one phase: a kernel local_clock marker, or a buffered monotonic/UTC stamp.
    pub(super) fn record(&self, phase: &str, generation: u32, ops: &dyn PrivilegedOps) {
        if self.enabled {
            let pid = sys::current_process().raw();
            let utc_ns = ops.realtime_ns();
            if self.memory {
                let timestamp_ns = clock_ns(sys::Clock::Monotonic);
                let mut records = RECORDS.lock().unwrap_or_else(|error| error.into_inner());
                if records.len() < RECORD_LIMIT {
                    records.push(Record {
                        phase: phase.to_owned(),
                        generation,
                        pid,
                        timestamp_ns,
                        utc_ns,
                    });
                }
                return;
            }
            let record = format!(
                "<7>NVX-CAPTURE-PHASE: v=1 component=time phase={phase} pid={pid} utc_ns={utc_ns} generation={generation}\n",
            );
            ops.write_kernel_log(record.as_bytes(), None);
        }
    }
}

/// Rejects truthy spellings so an inherited unrelated value cannot enable diagnostics.
fn requested(value: Option<&OsStr>) -> bool {
    value == Some(OsStr::new("1"))
}

/// Marks CLI startup separately from the typed ABI steps and leaves other commands untouched.
pub(super) fn command(boundary: &str, command: &[u8]) {
    let trace = Trace::from_environment();
    if !trace.enabled {
        return;
    }
    let command = match command {
        b"generation-id" => "generation-id",
        b"pre-capture" => "pre-capture",
        b"capture" => "capture",
        b"wait-frozen" => "wait-frozen",
        _ => return,
    };
    trace.record(&format!("{command}.command.{boundary}"), 0, &RealOps);
}

/// Prints buffered timing only once the command's result and port release are settled.
pub(super) fn finish(out: &mut dyn Write) {
    if MEMORY_ENABLED.get() == Some(&true) {
        flush_records(out);
    }
}

/// Takes the buffer before writing, so formatting and I/O are outside its recorded work.
fn flush_records(out: &mut dyn Write) {
    let records = std::mem::take(&mut *RECORDS.lock().unwrap_or_else(|error| error.into_inner()));
    for record in records {
        let _ = writeln!(
            out,
            "NVX-CAPTURE-TIMING: v=1 component=time phase={} pid={} timestamp_ns={} utc_ns={} generation={}",
            record.phase, record.pid, record.timestamp_ns, record.utc_ns, record.generation,
        );
    }
}

#[cfg(test)]
mod tests;
