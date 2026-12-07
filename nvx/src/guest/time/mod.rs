//! `nvx-time`, the guest side of NVX's time ABI, and the typed calls through which any
//! guest init or agent runs the ABI's boot steps in its own process.
//!
//! [`TimeAbi`] runs the cold-boot time step and, separately, starts the time daemon, a process
//! that the caller supervises; it reads the VM generation ID, with typed results and errors.
//! Each call holds the permission for OpenVMM's ports only for its port transactions, on the
//! calling thread, and no call waits for a child that it did not start:
//!
//! ```no_run
//! use nvx::guest::time::TimeAbi;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let abi = TimeAbi::new();
//! // At boot, before the process starts any thread.
//! let daemon = abi.start_daemon(abi.cold_boot()?)?;
//! // The caller supervises the process `daemon`.
//! # let _ = daemon;
//! # Ok(())
//! # }
//! ```
//!
//! The ABI's capture request, which repairs the time of a restore, and the restore's finish are
//! private: [`snapshot::capture`](crate::guest::snapshot::capture) runs them, and hands the
//! restore's fresh entropy to its repair in memory, as an owned
//! [`Seed`](crate::guest::reseed::Seed), while `nvx-time capture` writes it to a file. `nvx-time`
//! runs each step through the same calls, and the rest of the ABI itself.
//!
//! A violation of the ABI stops the VM in enforcing mode, the mode of the command tools, with a
//! status that `nvx::protocol::status` publishes: 193 for a conformance check, 194 for the time
//! daemon's watcher, and 195 for the repair of a restore. A caller that owns the VM's exit
//! status and its shutdown takes the ABI in strict mode, with [`TimeAbi::strict`], in which a
//! call fails with the violation instead, whose [`status`](Violation::status) the caller ends the
//! VM with.
//!
//! `nvx-time` runs the conformance checks, the violation watcher and the wall-clock discipline
//! in one daemon, a separate process, and the snapshot agent's time steps: the guest preparation
//! steps of the architecture guide's section 5.3.2 and the guest repair steps of its section
//! 5.5.7, which the comments cite by number. Section 3.2.10 is the contract that it enforces. It
//! prints nothing on success: checks record their results in the state file, and only violation
//! events reach the console. It keeps the check IDs, the guest codes, and the formats of the
//! output lines and the state file of the C program that it replaced.
//!
//! `nvx-time test NAME ARGUMENTS...` runs one of the C program's test hooks, which exercise its
//! decoders, formats, and process structure without the hypervisor.

mod api;
mod capture_trace;
mod checks;
mod commands;
mod cpu_mask;
mod daemon;
mod decoders;
mod events;
mod freezer;
mod state;
mod system;
mod test_mode;

use std::ffi::CString;
use std::io::{self, Write};
use std::process::ExitCode;

pub(crate) use api::{
    CancellationError, CaptureOutcome, CaptureRequest, CpuSet, MemoryRange, PreCaptureError,
    PreparationResult, Restore, RestoreFinish, ScratchPolicy,
};
pub use api::{ColdBoot, TimeAbi, TimeError, Violation};
pub(crate) use system::PreparationToken;

use super::status::{CommandError, run_main};
use super::sys;

/// Nanoseconds in one second.
const NSEC_PER_SEC: i64 = 1_000_000_000;
/// Nanoseconds in one millisecond.
const NSEC_PER_MSEC: i64 = 1_000_000;
/// Nanoseconds in one microsecond.
const NSEC_PER_USEC: i64 = 1_000;
/// Maximum processor count represented by the time ABI's fixed CPU masks.
pub(crate) const MAX_CPUS: usize = 64;
/// Delay between restore readiness and deferred check work.
const DEFERRED_START_NS: i64 = 150 * NSEC_PER_MSEC;
/// Deadline after which idle-priority work is promoted.
const IDLE_BOUND_NS: i64 = 100 * NSEC_PER_MSEC;
/// Most arguments that a command line may hold besides `--report-only`, as many as the C
/// program's fixed argument array.
const MAX_ARGUMENTS: usize = 32;

/// The phase in which a check or event occurs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Initial guest boot.
    Boot,
    /// Snapshot capture preparation.
    Capture,
    /// Post-snapshot restore repair.
    Restore,
    /// Continuous daemon operation.
    Runtime,
}

impl Phase {
    /// Persisted check phases in state-file order.
    const CHECKS: [Self; 3] = [Self::Boot, Self::Capture, Self::Restore];

    /// Returns the stable lowercase phase token used in output records.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Boot => "boot",
            Self::Capture => "capture",
            Self::Restore => "restore",
            Self::Runtime => "runtime",
        }
    }

    /// Returns this phase's position in the three persisted check records.
    fn check_index(self) -> Option<usize> {
        Self::CHECKS.iter().position(|&phase| phase == self)
    }
}

/// Byte-exact command help printed for malformed invocations.
const USAGE: &[u8] = br#"usage: nvx-time [--report-only] COMMAND
  boot
  check --phase capture|restore [--new-cpus LIST]
  pre-capture [--owner-output [--generation-output]]
  wait-frozen --events-fd FD
  capture 0|1 GENERATION_ID ENTROPY_FILE [--finish] [--owner TOKEN]
  cancel-capture --owner TOKEN
  restore-finish [--ack] [--new-cpus LIST]
  status
  sample
  generation-id
  exhaustive
  test NAME ARGUMENTS...

Silent pre-capture is only for callers that always proceed to capture.
Use --owner-output whenever cancellation may be needed.
"#;

/// Runs `nvx-time` with the process's arguments. It exits with 0 on success, 1 when a command
/// or a check fails, or 2 for an invalid command line. Explicit cancellation preserves a
/// strict rollback violation's 193/195 status so its owner can terminate without thawing.
#[doc(hidden)]
pub fn main() -> ExitCode {
    run_main(|args| run(args, &mut sys::Stdout::new(), &mut io::stderr()))
}

/// Dispatches one argument vector, program name first, to a command.
fn run(args: &[CString], out: &mut dyn Write, err: &mut dyn Write) -> Result<(), CommandError> {
    if let Some(command) = args
        .iter()
        .skip(1)
        .find(|arg| arg.as_bytes() != b"--report-only")
    {
        capture_trace::command("entry", command.as_bytes());
    }
    let mut arguments = Vec::with_capacity(args.len().min(MAX_ARGUMENTS));
    let mut report_only = false;
    for argument in args.iter().skip(1) {
        if argument.as_bytes() == b"--report-only" {
            report_only = true;
        } else if arguments.len() < MAX_ARGUMENTS {
            arguments.push(argument.as_bytes());
        } else {
            sys::report(err, &[USAGE]);
            return Err(CommandError::Usage);
        }
    }
    let Some((&command, rest)) = arguments.split_first() else {
        sys::report(err, &[USAGE]);
        return Err(CommandError::Usage);
    };
    if command == b"test" {
        return test_mode::run(rest, out);
    }
    capture_trace::command("parsed", command);
    commands::run(&arguments, report_only, out, err)
}

#[cfg(test)]
mod tests;
