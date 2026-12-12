//! The supervision of a `sandbox run` by the process that starts it, through descriptors that it
//! passes the run, on Linux hosts alone.
//!
//! - `--json-status-fd FD`: the run writes JSON records to the descriptor, one object per line.
//!   Once the VM is ready and has mapped its shares, before the workload runs, it writes
//!   `{"event":"ready","openvmm":{"pid":PID,"start_time":TICKS}}`, with the process ID of
//!   OpenVMM and its start time, the `starttime` field of `/proc/PID/stat`. It then writes one
//!   record of how the run ended, the last: `{"event":"exited","category":CATEGORY,
//!   "status_code":STATUS}`, with the exit category and status of the workload, as an outcome
//!   report of `exec` names them; `{"event":"failed","code":CODE,"message":MESSAGE}`, with the
//!   error that the run reports; or `{"event":"interrupted"}`, after Ctrl-C. A run that writes
//!   these records prints no `>> COMMAND` line, so that its standard output is the workload's.
//!   Each record takes at most `PIPE_BUF` bytes, which a pipe takes in one write, whole: the
//!   message of a `failed` record that would take more is its beginning, followed by `…`.
//!   It waits at most 10 seconds for room for its last record, after Ctrl-C too, as long as it
//!   waits for an OpenVMM that it terminated, and warns if it cannot write the record. A stream
//!   socket can take part of the record before the run gives up on it, which leaves a line
//!   without its newline: no record. Ctrl-C that arrives before any of the record is written
//!   makes it `interrupted`, as the run then ends.
//! - `--block-fd FD`: once the VM is ready, after the `ready` record, the run waits up to
//!   `--timeout` seconds for a byte on the descriptor before it runs the workload. A descriptor
//!   that ends before it holds a byte withholds the workload: the run stops the VM and fails with
//!   `workload-withheld`.
//!
//! A usage error, or a refusal of these options or of their descriptors, ends the run before any
//! record. Each descriptor must be one that the run inherited above the standard streams, open
//! for the access that the run needs, and that of `--json-status-fd` a pipe or a socket, whose
//! writes the run bounds without changing the flags of its open file description: it writes to a
//! pipe through a non-blocking description of its own, which it opens anew, or once the pipe has
//! room if Linux does not open it anew, and sends to a socket without waiting for room. The run
//! checks both before it opens anything, its duplicates of them included, so that none of its own
//! descriptors takes the number of one that it never inherited, and then works through
//! close-on-exec duplicates of them: neither reaches OpenVMM, and the run never closes the
//! original.

#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "linux")]
use std::io::{self, Read};
#[cfg(target_os = "linux")]
use std::os::fd::AsFd;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use serde::Serialize;

use super::Options;
use crate::ErrorCode;
#[cfg(target_os = "linux")]
use crate::host::cli::deadline::{Deadline, RETRY_INTERVAL};
use crate::host::cli::session::ExecResult;
use crate::host::cli::{Exit, Result};
#[cfg(target_os = "linux")]
use crate::host::cli::{check_interrupt, output, warn};
#[cfg(target_os = "linux")]
use crate::host::platform::{self, DescriptorAccess};
#[cfg(target_os = "linux")]
use crate::host::process::KILL_TIMEOUT;
use crate::host::process::ProcessRef;
use crate::host::sandbox::options::SandboxOperation;

/// The option that names the descriptor of the JSON records of a run.
const JSON_STATUS_FD: &str = "--json-status-fd";
/// The option that names the descriptor whose byte releases the workload of a run.
const BLOCK_FD: &str = "--block-fd";
/// The longest that a run waits for room for its last record on `--json-status-fd`, after Ctrl-C
/// too: as long as it waits for an OpenVMM that it terminated to exit, its longest wait after
/// Ctrl-C.
#[cfg(target_os = "linux")]
const LAST_RECORD_WAIT: Duration = KILL_TIMEOUT;
/// The most bytes that a record takes, its line end included: `PIPE_BUF`, which a pipe takes in
/// one write, whole, so that a pipe never holds part of a record, even one that its reader
/// stopped draining.
#[cfg(target_os = "linux")]
const RECORD_BYTES: usize = nix::libc::PIPE_BUF;
/// What ends the message of a `failed` record that [`RECORD_BYTES`] cut short.
#[cfg(target_os = "linux")]
const CUT_MARK: &str = "\u{2026}";

/// The descriptors through which a supervisor supervises a run, as the options of a
/// `sandbox run` name them.
#[cfg(target_os = "linux")]
pub(super) struct Supervision {
    /// `--json-status-fd`, if given, with what the run writes its records through, as
    /// [`status_writer`] returns it.
    status: Option<(i32, File)>,
    /// `--block-fd`, if given, with the duplicate of its descriptor.
    block: Option<(i32, File)>,
}

/// The supervision of a run, which only Linux hosts take: no other host has one.
#[cfg(not(target_os = "linux"))]
pub(super) enum Supervision {}

impl Supervision {
    /// Returns the supervision that `options` asks for, if any: the duplicates of the descriptors
    /// of `--json-status-fd` and `--block-fd`. Only a `sandbox run` that is not a dry run takes
    /// them, on a Linux host, and they must name different descriptors.
    ///
    /// Fails with `unsupported`, naming the option, for another operation, a dry run, another
    /// host, the same descriptor for both, a descriptor that is not open for writing for
    /// `--json-status-fd` or for reading for `--block-fd`, and a `--json-status-fd` that is
    /// neither a pipe nor a socket, checked in that order, and with `io` if a descriptor cannot
    /// be duplicated or checked. The run calls it before it opens anything, so that none of its
    /// own descriptors takes the number of one that it was not passed.
    pub(super) fn open(options: &Options) -> Result<Option<Self>> {
        let given = [
            (JSON_STATUS_FD, options.json_status_fd),
            (BLOCK_FD, options.block_fd),
        ];
        let Some(option) = given
            .into_iter()
            .find_map(|(option, descriptor)| descriptor.map(|_| option))
        else {
            return Ok(None);
        };
        if options.operation != SandboxOperation::Run {
            return Err(Exit::error(
                ErrorCode::Unsupported,
                format!("{option} is only valid for sandbox run"),
            ));
        }
        if options.dry_run {
            return Err(Exit::error(
                ErrorCode::Unsupported,
                format!("{option} is not valid for a dry run, which runs no workload"),
            ));
        }
        Self::inherit(option, options).map(Some)
    }
}

#[cfg(target_os = "linux")]
impl Supervision {
    /// Returns the supervision of the descriptors that `options` names, as [`open`](Self::open)
    /// checks and duplicates them once it has checked the operation.
    ///
    /// It checks both descriptors before it duplicates either: a duplicate takes the lowest free
    /// number above the standard streams, which may be the number of the other descriptor, if the
    /// run never inherited it, whose check would then find the duplicate open. It then checks
    /// what the duplicate of `--json-status-fd` is, and opens a pipe anew to write it without
    /// blocking, as [`status_writer`] does.
    fn inherit(_option: &str, options: &Options) -> Result<Self> {
        if options.json_status_fd.is_some() && options.json_status_fd == options.block_fd {
            return Err(Exit::error(
                ErrorCode::Unsupported,
                format!("{JSON_STATUS_FD} and {BLOCK_FD} must name different descriptors"),
            ));
        }
        let named = [
            (
                JSON_STATUS_FD,
                options.json_status_fd,
                DescriptorAccess::Write,
            ),
            (BLOCK_FD, options.block_fd, DescriptorAccess::Read),
        ];
        for (option, descriptor, access) in named {
            if let Some(descriptor) = descriptor {
                check_inherited(option, descriptor, access)?;
            }
        }
        let [status, block] = named.map(|(option, descriptor, _)| {
            descriptor
                .map(|descriptor| duplicate(option, descriptor))
                .transpose()
        });
        let (status, block) = (status?, block?);
        let status = match status {
            Some((descriptor, status)) => Some((descriptor, status_writer(descriptor, status)?)),
            None => None,
        };
        Ok(Self { status, block })
    }

    /// Returns whether the run writes its records to `--json-status-fd`, and so prints no
    /// `>> COMMAND` line.
    pub(super) fn reports_status(&self) -> bool {
        self.status.is_some()
    }

    /// Releases the workload of the run whose VM is ready, and whose OpenVMM process is
    /// `openvmm`: writes the `ready` record to `--json-status-fd`, if given, then waits up to
    /// `timeout` seconds for a byte on `--block-fd`, if given.
    ///
    /// Fails with `workload-withheld` if `--block-fd` ends before it holds a byte, with
    /// `timed-out` if no byte arrives in time, with `io` if a descriptor fails, and with
    /// [`Exit::Interrupted`] once Ctrl-C arrives, also while the record waits for room.
    pub(super) fn release(&self, openvmm: &ProcessRef, timeout: f64) -> Result {
        if let Some((descriptor, status)) = &self.status {
            platform::write_interruptibly(status.as_fd(), ready(openvmm).line().as_bytes())
                .map_err(|error| {
                    if platform::interrupted() {
                        Exit::Interrupted
                    } else {
                        Exit::error(
                            ErrorCode::Io,
                            format!("cannot write to {JSON_STATUS_FD} {descriptor}: {error}"),
                        )
                    }
                })?;
        }
        match &self.block {
            Some((descriptor, block)) => await_release(*descriptor, block, timeout),
            None => Ok(()),
        }
    }

    /// Writes the last record of the run to `--json-status-fd`, if given, for a run that ended as
    /// `ended` says, as [`last_record`] words it. It writes even after Ctrl-C, since the record
    /// says how the run ended, as the error that the run reports on standard error does, but it
    /// waits at most [`LAST_RECORD_WAIT`] for room for the record, whatever Ctrl-C does, so that a
    /// reader that stopped reading cannot hold the run. Ctrl-C that arrives while it waits for room
    /// for a record that does not report Ctrl-C makes it write `interrupted` instead, since the
    /// command then ends as interrupted, as `main` reports it, whatever ended the run. It warns of
    /// a record that it cannot write, on a line of its own after standard error that the
    /// workload left without a line end, which changes nothing else of how the run ends.
    pub(super) fn finish(&self, ended: &Result<Option<ExecResult>>) {
        let Some((descriptor, status)) = &self.status else {
            return;
        };
        let deadline = Instant::now() + LAST_RECORD_WAIT;
        loop {
            let interrupted = platform::interrupted();
            let Some(record) = last_record(ended, interrupted) else {
                return;
            };
            let error = match platform::write_until(
                status.as_fd(),
                record.line().as_bytes(),
                deadline,
                !interrupted,
            ) {
                Ok(()) => return,
                // Ctrl-C arrived before any of the record went out: the next record reports it.
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => error,
            };
            let reason = if error.kind() == io::ErrorKind::TimedOut {
                format!("it had no room for the last record within {LAST_RECORD_WAIT:?}")
            } else {
                error.to_string()
            };
            if let Ok(Some(result)) = ended {
                output::end_stderr_line(result.stderr_end.as_slice());
            }
            warn(&format!(
                "cannot write to {JSON_STATUS_FD} {descriptor}: {reason}"
            ));
            return;
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl Supervision {
    /// Refuses the supervision that `option` asks for: this host takes none.
    fn inherit(option: &str, _options: &Options) -> Result<Self> {
        Err(Exit::error(
            ErrorCode::Unsupported,
            format!("{option} requires a Linux host"),
        ))
    }

    /// Never called: no supervision exists.
    pub(super) fn reports_status(&self) -> bool {
        match *self {}
    }

    /// Never called: no supervision exists.
    pub(super) fn release(&self, _openvmm: &ProcessRef, _timeout: f64) -> Result {
        match *self {}
    }

    /// Never called: no supervision exists.
    pub(super) fn finish(&self, _ended: &Result<Option<ExecResult>>) {
        match *self {}
    }
}

/// A JSON record that a supervised run writes to `--json-status-fd`.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "lowercase")]
enum Record<'a> {
    /// The VM is ready, and the workload runs once released.
    Ready {
        /// The OpenVMM process of the VM.
        openvmm: OpenVmm,
    },
    /// The workload ended, as its exit category and status say.
    Exited {
        /// The exit category of the workload, as an outcome report of `exec` names it.
        category: &'a str,
        /// The status of the workload, which the run exits with.
        status_code: i32,
    },
    /// The run failed with an error, which it reports on standard error too.
    Failed {
        /// The code of the error.
        code: &'static str,
        /// The message of the error, as the run reports it, or its beginning, as [`failed`] cuts
        /// it short, if the record would not fit in one write of a pipe.
        message: String,
    },
    /// Ctrl-C ended the run.
    Interrupted,
}

/// The OpenVMM process of the VM of a run, as the `ready` record names it.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Serialize)]
struct OpenVmm {
    /// Its process ID.
    pid: u32,
    /// Its start time: the `starttime` field of `/proc/PID/stat`, in clock ticks since boot.
    start_time: u64,
}

#[cfg(target_os = "linux")]
impl Record<'_> {
    /// Returns the record as the line that the run writes: its JSON, then a newline.
    fn line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("a record serializes");
        line.push('\n');
        line
    }
}

/// Returns the record of the `ready` event of the VM whose OpenVMM process is `openvmm`.
#[cfg(target_os = "linux")]
fn ready(openvmm: &ProcessRef) -> Record<'static> {
    Record::Ready {
        openvmm: OpenVmm {
            pid: openvmm.pid,
            start_time: openvmm.start_time,
        },
    }
}

/// Returns the last record of a run that ended as `ended` says, which ran its workload if it holds
/// its result, after Ctrl-C if `interrupted`, which ends the run as interrupted whatever else
/// ended it, or nothing for a run that ran nothing, as a dry run does, which no supervisor
/// supervises.
#[cfg(target_os = "linux")]
fn last_record(ended: &Result<Option<ExecResult>>, interrupted: bool) -> Option<Record<'_>> {
    Some(match ended {
        _ if interrupted => Record::Interrupted,
        Err(Exit::Interrupted) => Record::Interrupted,
        Ok(Some(result)) => Record::Exited {
            category: result.category,
            status_code: result.returncode,
        },
        Ok(None) => return None,
        Err(error) => failed(
            error.code().unwrap_or(ErrorCode::Other).as_str(),
            error.to_string(),
        ),
    })
}

/// Returns the `failed` record of an error of `code` that the run reports with `message`, whose
/// message, if the record would otherwise take more than [`RECORD_BYTES`], is the longest
/// beginning of `message`, cut at a character boundary, that fits before [`CUT_MARK`].
#[cfg(target_os = "linux")]
fn failed(code: &'static str, message: String) -> Record<'static> {
    let fits = |record: &Record<'_>| record.line().len() <= RECORD_BYTES;
    let whole = Record::Failed { code, message };
    if fits(&whole) {
        return whole;
    }
    let Record::Failed { message, .. } = whole else {
        unreachable!("the record is a failed one");
    };
    let cut = |end: usize| Record::Failed {
        code,
        message: format!("{}{CUT_MARK}", &message[..end]),
    };
    // JSON writes each character of a string as one byte or more, so a record grows with the
    // beginning of the message that it keeps: the beginnings that fit precede those that do not.
    let ends: Vec<usize> = message.char_indices().map(|(end, _)| end).collect();
    let fitting = ends.partition_point(|&end| fits(&cut(end)));
    cut(fitting.checked_sub(1).map_or(0, |last| ends[last]))
}

/// Refuses `descriptor`, the value of `option`, unless the run inherited it open for `access`.
///
/// Fails with `unsupported` for a descriptor that is not open for `access`, and with `io` if the
/// check fails.
#[cfg(target_os = "linux")]
fn check_inherited(option: &str, descriptor: i32, access: DescriptorAccess) -> Result {
    match platform::inherited_open_for(descriptor, access) {
        Ok(true) => Ok(()),
        Ok(false) => {
            let purpose = match access {
                DescriptorAccess::Read => "reading",
                DescriptorAccess::Write => "writing",
            };
            Err(Exit::error(
                ErrorCode::Unsupported,
                format!("{option} {descriptor} is not a descriptor open for {purpose}"),
            ))
        }
        Err(error) => Err(Exit::error(
            ErrorCode::Io,
            format!("cannot check {option} {descriptor}: {error}"),
        )),
    }
}

/// Returns `descriptor`, the value of `option`, which [`check_inherited`] accepted, with its
/// close-on-exec duplicate.
///
/// Fails with `io` if the duplication fails.
#[cfg(target_os = "linux")]
fn duplicate(option: &str, descriptor: i32) -> Result<(i32, File)> {
    platform::duplicate_inherited(descriptor)
        .map(|duplicate| (descriptor, File::from(duplicate)))
        .map_err(|error| {
            Exit::error(
                ErrorCode::Io,
                format!("cannot duplicate {option} {descriptor}: {error}"),
            )
        })
}

/// Returns what the run writes the records of `--json-status-fd`, its `descriptor`, through,
/// given `status`, its duplicate, which must be a pipe or a socket, whose writes the run bounds
/// without changing the flags of the description that `status` shares with the caller. The run
/// sends to a socket, `status` itself, without waiting for room. It writes to a pipe through a
/// non-blocking description of its own, which it opens anew, so that a write that another writer
/// of the pipe left without room fails at once, and the run waits for room again, rather than for
/// the reader; a pipe that Linux does not open anew, such as one that another user created, it
/// writes through `status` once the pipe has room. A write to another file, such as a terminal
/// whose output is stopped, could wait for room indefinitely, whatever Ctrl-C does.
///
/// Fails with `unsupported` for another file, and with `io` if the check fails.
#[cfg(target_os = "linux")]
fn status_writer(descriptor: i32, status: File) -> Result<File> {
    use std::os::unix::fs::FileTypeExt;

    let kind = status
        .metadata()
        .map_err(|error| {
            Exit::error(
                ErrorCode::Io,
                format!("cannot check {JSON_STATUS_FD} {descriptor}: {error}"),
            )
        })?
        .file_type();
    if kind.is_socket() {
        return Ok(status);
    }
    if !kind.is_fifo() {
        return Err(Exit::error(
            ErrorCode::Unsupported,
            format!("{JSON_STATUS_FD} {descriptor} is neither a pipe nor a socket"),
        ));
    }
    Ok(platform::reopen_nonblocking(status.as_fd()).unwrap_or(status))
}

/// Waits up to `timeout` seconds for a byte on `block`, the duplicate of `descriptor` of
/// `--block-fd`, and reads it, which releases the workload.
///
/// Fails with `workload-withheld` if the descriptor ends before it holds a byte, with `timed-out`
/// once `timeout` seconds pass, with `io` if the descriptor fails, and with [`Exit::Interrupted`]
/// once Ctrl-C arrives.
#[cfg(target_os = "linux")]
fn await_release(descriptor: i32, mut block: &File, timeout: f64) -> Result {
    let failed = |error: io::Error| {
        Exit::error(
            ErrorCode::Io,
            format!("cannot read {BLOCK_FD} {descriptor}: {error}"),
        )
    };
    let deadline = Deadline::after(timeout);
    loop {
        check_interrupt()?;
        if deadline.passed() {
            return Err(Exit::error(
                ErrorCode::TimedOut,
                format!("no byte arrived on {BLOCK_FD} {descriptor} within {timeout} seconds"),
            ));
        }
        // A signal, as Ctrl-C's, ends the wait with nothing to read, and the next turn checks
        // for Ctrl-C.
        if !platform::wait_readable(block, Some(deadline.slice(RETRY_INTERVAL))).map_err(failed)? {
            continue;
        }
        match block.read(&mut [0; 1]) {
            Ok(0) => {
                return Err(Exit::error(
                    ErrorCode::WorkloadWithheld,
                    format!("{BLOCK_FD} {descriptor} ended before it held a byte"),
                ));
            }
            Ok(_) => return Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => return Err(failed(error)),
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
