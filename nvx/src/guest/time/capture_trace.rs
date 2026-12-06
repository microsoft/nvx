//! Opt-in capture diagnostics in the kernel ring, never the control or console streams.

use std::ffi::OsStr;
use std::sync::OnceLock;

use super::system::{PrivilegedOps, RealOps};
use crate::guest::sys;

/// The exact environment setting that enables capture phase diagnostics.
const ENVIRONMENT: &str = "NVX_CAPTURE_TRACE";
/// Each executable samples its environment once, before any capture can resume its memory.
static ENABLED: OnceLock<bool> = OnceLock::new();

/// A runtime's diagnostic choice, separated from its privileged-operation implementation.
pub(super) struct Trace {
    /// False avoids formatting, process-ID reads and kernel-log operations.
    pub(super) enabled: bool,
}

impl Trace {
    /// Creates a runtime without diagnostics, independent of its caller's environment.
    pub(super) const fn disabled() -> Self {
        Self { enabled: false }
    }

    /// Reads the process-wide opt-in without changing any capture or repair setting.
    pub(super) fn from_environment() -> Self {
        Self {
            enabled: *ENABLED.get_or_init(|| requested(std::env::var_os(ENVIRONMENT).as_deref())),
        }
    }

    /// Writes one debug-priority record; the kernel supplies its local_clock timestamp.
    pub(super) fn record(&self, phase: &str, generation: u32, ops: &dyn PrivilegedOps) {
        if self.enabled {
            let pid = sys::current_process().raw();
            let utc_ns = ops.realtime_ns();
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
        _ => return,
    };
    trace.record(&format!("{command}.command.{boundary}"), 0, &RealOps);
}

#[cfg(test)]
mod tests;
