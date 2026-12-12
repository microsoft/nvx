//! The control session of `nvx sandbox`, a port of the former
//! `scripts/nvx_tools/control_session.py` on the [`Agent`], the public client of the guest agent
//! that speaks version 2 of NVXC, and on the attachment and transports of
//! [`crate::host::session`].
//!
//! It keeps the observable behavior of the Python session:
//!
//! - [`Session::connect_unless_exited`] retries the endpoint every 25 ms until its timeout, then attaches with
//!   the capability within a fresh timeout. On Windows, it gives up at once on the errors that
//!   Python does not retry. On Linux, unsupported peer verification fails at once, retaining
//!   its diagnostic instead of reporting that the endpoint did not appear.
//! - Each operation bounds its request and its response by one timeout. A transfer that times
//!   out fails with `managed control request timed out` while it sends and `managed control
//!   response timed out` while it receives.
//! - An endpoint that closes, as OpenVMM closes it when it shuts down, ends the operation with
//!   [`Exit::EndpointClosed`], while a session that OpenVMM resets fails with `managed control
//!   session was reset`.
//! - `exec` refuses invalid requests before it sends anything, with Python's messages, and
//!   accepts the exit categories of `MANAGED_EXIT_CATEGORIES`; a refusal keeps its status and its
//!   category.
//! - A session whose transfer failed is closed, and refuses further requests.
//!
//! Unlike the Python session, it also hands the guest agent a host mapping table, as `start`
//! does for the shares of a sandbox: in order, and in as many requests as it takes.
//! [`Session::reattach`] verifies a saved VM and observes its transport before authentication;
//! [`Session::connect_launched_cancellable`], with which a cold run waits for the endpoint of the
//! OpenVMM that it launched, also stops waiting once that OpenVMM exits, where Python waited until
//! its timeout. `exec` streams, where Python buffered the workload's output: the workload reads
//! the command's standard input, until its end, and its output reaches the command's standard
//! output and error as it comes, without a total cap, through a [`ConsoleOutput`] each, which a
//! Windows console shows as text; and `exec` cancels the workload when it ends before the
//! workload does, on Ctrl-C or a failure, rather than leave it running until the session closes.
//!
//! The transports also wait in slices of at most 250 ms, as Python's do, so that Ctrl-C ends a
//! wait within that time, except while a request is being sent, which its timeout bounds, and
//! while a workload streams, whose loop checks for Ctrl-C itself.

use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use super::deadline::{Deadline, RETRY_INTERVAL, sleep};
use super::output::{self, ConsoleOutput};
use super::{Exit, Result, check_interrupt};
use crate::host::agent::{
    Agent, AgentError, AgentErrorKind, Environment, ExecEvent, Execution, Outcome, Workload,
};
use crate::host::platform::{self, Transport};
use crate::host::process::Process;
use crate::host::runtime::Runtime;
use crate::host::sandbox::options::validate_exec_environment;
use crate::host::session::ControlSession;
use crate::host::transport;
use crate::host::vm::{self, SavedVm};
use crate::protocol::exec::{MAX_ARGUMENT_BYTES, MAX_ARGUMENTS};
use crate::protocol::v2;
use crate::protocol::{CAPABILITY_LEN, HostMap};
use crate::{ErrorCode, ErrorKind};

/// The exit categories that `exec` accepts, `MANAGED_EXIT_CATEGORIES`, but the output limit,
/// which version 2 of NVXC does not have. A cancellation, whose end this session never waits
/// for, is not among them.
pub(super) const EXIT_CATEGORIES: [&str; 5] =
    ["exit", "timeout", "signal", "failed", "out-of-memory"];
/// The longest that one wait of a transport blocks before it checks for Ctrl-C.
const POLL_SLICE: Duration = Duration::from_millis(250);

/// The direction of the last transfer, for the message of a timeout.
const SENDING: u8 = 1;
/// See [`SENDING`].
const RECEIVING: u8 = 2;

/// Scoped foreground cancellation, including I/O already pending on its verified connection.
#[derive(Clone, Default)]
pub(super) struct AttachmentCancellation {
    /// Whether forwarding ended before the attachment did.
    cancelled: Arc<AtomicBool>,
    /// A duplicate of this attachment's connection, never another endpoint or process.
    #[cfg(any(target_os = "linux", windows))]
    transport: Arc<std::sync::Mutex<Option<platform::TransportHandle>>>,
}

impl AttachmentCancellation {
    /// Refuses new work after the foreground owner cancelled attachment.
    fn check(&self) -> io::Result<()> {
        if self.cancelled.load(Ordering::SeqCst) {
            Err(io::Error::other("foreground attachment cancelled"))
        } else {
            Ok(())
        }
    }

    /// Retains only the already verified connection before the handshake may use it.
    fn register(&self, transport: &dyn Transport) -> io::Result<()> {
        #[cfg(any(target_os = "linux", windows))]
        {
            let handle = transport.try_clone_handle()?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "attachment I/O cannot be cancelled",
                )
            })?;
            *self.locked_transport() = Some(handle);
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = transport;
        self.check()
    }

    /// Releases the cancellation duplicate once attachment no longer has pending I/O.
    fn attached(&self) {
        #[cfg(any(target_os = "linux", windows))]
        self.locked_transport().take();
    }

    /// Ends pending I/O; repeated calls also cover cancellation racing with an I/O submission.
    pub(super) fn cancel(&self) -> io::Result<()> {
        self.cancelled.store(true, Ordering::SeqCst);
        #[cfg(any(target_os = "linux", windows))]
        if let Some(handle) = &*self.locked_transport() {
            platform::interrupt_transfers(handle)?;
        }
        Ok(())
    }

    /// Locks the connection's duplicate, also once a thread panicked while it held the lock:
    /// each holder only stores, takes, or borrows the `Option`, so it stays valid, and the
    /// foreground's cancellation must still end the other thread's pending I/O.
    #[cfg(any(target_os = "linux", windows))]
    fn locked_transport(&self) -> std::sync::MutexGuard<'_, Option<platform::TransportHandle>> {
        self.transport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// What the transport observed of the failure of a transfer.
#[derive(Default)]
struct Probe {
    /// [`SENDING`] or [`RECEIVING`]: the direction of the transfer in progress.
    direction: AtomicU8,
    /// Whether the endpoint closed the stream.
    closed: AtomicBool,
    /// Whether Ctrl-C ended a wait.
    interrupted: AtomicBool,
    /// Whether a workload streams, whose loop, rather than a wait of the transport, ends at
    /// Ctrl-C, so that it can cancel the workload first.
    streaming: AtomicBool,
    /// The foreground owner's cancellation, absent for ordinary sessions.
    cancellation: Option<AttachmentCancellation>,
}

/// A transport that records what [`Probe`] reports, and waits in slices that Ctrl-C can end.
struct ProbedTransport {
    /// The platform's transport.
    inner: Box<dyn Transport>,
    /// What this transport observed.
    probe: Arc<Probe>,
}

/// The Win32 error codes that [`closes`] and [`raised_at_once`] recognize, with the values and
/// names of the Windows SDK. They are `i32`s, as [`io::Error::raw_os_error`] returns them, and
/// local, since this module compiles on every target and `windows-sys` only on Windows.
mod win32 {
    /// The pipe has ended.
    pub(super) const ERROR_BROKEN_PIPE: i32 = 109;
    /// The pipe is being closed.
    pub(super) const ERROR_NO_DATA: i32 = 232;
    /// No process is on the other end of the pipe.
    pub(super) const ERROR_PIPE_NOT_CONNECTED: i32 = 233;
    /// The environment is incorrect.
    pub(super) const ERROR_BAD_ENVIRONMENT: i32 = 10;
    /// A program was loaded with an incorrect format.
    pub(super) const ERROR_BAD_FORMAT: i32 = 11;
    /// The first of the codes through [`ERROR_INFLOOP_IN_RELOC_CHAIN`] that report an executable
    /// image that the loader refuses.
    pub(super) const ERROR_INVALID_STARTING_CODESEG: i32 = 188;
    /// The last of the codes from [`ERROR_INVALID_STARTING_CODESEG`] that report an executable
    /// image that the loader refuses.
    pub(super) const ERROR_INFLOOP_IN_RELOC_CHAIN: i32 = 202;
    /// The handle is invalid.
    pub(super) const ERROR_INVALID_HANDLE: i32 = 6;
    /// The target internal file identifier is incorrect.
    pub(super) const ERROR_INVALID_TARGET_HANDLE: i32 = 114;
    /// A handle to an open disk partition is used for an operation other than raw disk I/O.
    pub(super) const ERROR_DIRECT_ACCESS_HANDLE: i32 = 130;
    /// There are no child processes to wait for.
    pub(super) const ERROR_WAIT_NO_CHILDREN: i32 = 128;
    /// The application cannot run in Win32 mode.
    pub(super) const ERROR_CHILD_NOT_COMPLETE: i32 = 129;
    /// The storage control blocks were destroyed.
    pub(super) const ERROR_ARENA_TRASHED: i32 = 7;
    /// Not enough memory is available to process the command.
    pub(super) const ERROR_NOT_ENOUGH_MEMORY: i32 = 8;
    /// The storage control block address is invalid.
    pub(super) const ERROR_INVALID_BLOCK: i32 = 9;
    /// Not enough quota is available to process the command.
    pub(super) const ERROR_NOT_ENOUGH_QUOTA: i32 = 1816;
    /// The file exists.
    pub(super) const ERROR_FILE_EXISTS: i32 = 80;
    /// A file that already exists cannot be created.
    pub(super) const ERROR_ALREADY_EXISTS: i32 = 183;
    /// A file cannot move to a different disk drive.
    pub(super) const ERROR_NOT_SAME_DEVICE: i32 = 17;
    /// The directory name is invalid.
    pub(super) const ERROR_DIRECTORY: i32 = 267;
    /// The system cannot open the file: too many files are open.
    pub(super) const ERROR_TOO_MANY_OPEN_FILES: i32 = 4;
    /// There is not enough space on the disk.
    pub(super) const ERROR_DISK_FULL: i32 = 112;
    /// The directory is not empty.
    pub(super) const ERROR_DIR_NOT_EMPTY: i32 = 145;
    /// No mapping for the Unicode character exists in the target code page.
    pub(super) const ERROR_NO_UNICODE_TRANSLATION: i32 = 1113;
}

/// Returns whether `error` tells that the endpoint closed the stream, as Python's
/// `_PEER_CLOSED` and `_PIPE_CLOSED_ERRORS` do.
pub(super) fn closes(error: &io::Error) -> bool {
    use win32::{ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED};

    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::WriteZero
            | io::ErrorKind::UnexpectedEof
    ) || (cfg!(windows)
        && matches!(
            error.raw_os_error(),
            Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED)
        ))
}

impl ProbedTransport {
    /// Returns the error with which a wait that Ctrl-C ended fails.
    fn interrupted(&self) -> io::Error {
        self.probe.interrupted.store(true, Ordering::SeqCst);
        io::Error::other("interrupted")
    }
}

impl Transport for ProbedTransport {
    fn read(&mut self, buffer: &mut [u8], timeout: Option<Duration>) -> io::Result<usize> {
        self.probe.direction.store(RECEIVING, Ordering::SeqCst);
        let deadline = timeout.map(|timeout| std::time::Instant::now() + timeout);
        loop {
            if platform::interrupted() && !self.probe.streaming.load(Ordering::SeqCst) {
                return Err(self.interrupted());
            }
            if let Some(cancellation) = &self.probe.cancellation {
                cancellation.check()?;
            }
            let left = deadline
                .map(|deadline| deadline.saturating_duration_since(std::time::Instant::now()));
            let slice = left.map_or(POLL_SLICE, |left| left.min(POLL_SLICE));
            match self.inner.read(buffer, Some(slice)) {
                Ok(count) => {
                    if count == 0 {
                        self.probe.closed.store(true, Ordering::SeqCst);
                    }
                    return Ok(count);
                }
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                    if left.is_some_and(|left| left <= slice) {
                        return Err(error);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    if closes(&error) {
                        self.probe.closed.store(true, Ordering::SeqCst);
                    }
                    return Err(error);
                }
            }
        }
    }

    fn write_all(&mut self, data: &[u8], timeout: Option<Duration>) -> io::Result<()> {
        self.probe.direction.store(SENDING, Ordering::SeqCst);
        if let Some(cancellation) = &self.probe.cancellation {
            cancellation.check()?;
        }
        // The platform's transports bound the whole write by `timeout`, however slowly the
        // endpoint drains it.
        match self.inner.write_all(data, timeout) {
            Ok(()) => {
                self.probe.direction.store(RECEIVING, Ordering::SeqCst);
                Ok(())
            }
            Err(error) => {
                if closes(&error) {
                    self.probe.closed.store(true, Ordering::SeqCst);
                }
                Err(error)
            }
        }
    }
}

/// A workload that [`Session::exec`] runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExecRequest {
    /// The program and its arguments.
    pub(super) arguments: Vec<String>,
    /// `--exec-timeout-ms`: the guest's deadline for the workload, in milliseconds, or 0 for none.
    pub(super) timeout_ms: u32,
    /// `--cwd`.
    pub(super) cwd: Option<String>,
    /// The environment, if one was given.
    pub(super) environment: Option<Vec<String>>,
    /// `--inherit-default-environment`.
    pub(super) inherit_default_environment: bool,
    /// `--isolate`.
    pub(super) isolate: bool,
    /// Limits that the guest must enforce for this request.
    pub(super) limits: crate::host::agent::ResourceLimits,
}

/// How a workload ended: `ManagedExecResult`, whose output already went to the standard streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExecResult {
    /// The workload's status.
    pub(super) returncode: i32,
    /// One of [`EXIT_CATEGORIES`].
    pub(super) category: &'static str,
    /// The last byte that the workload wrote to standard error, if any, which tells whether it
    /// left a line open there. A run returns none once a diagnostic of its own has ended that
    /// line.
    pub(super) stderr_end: Option<u8>,
}

/// An authenticated control session: `ControlSession` of the former `control_session.py`.
pub(super) struct Session {
    /// The client of the guest agent, until a transfer fails.
    inner: Option<Agent>,
    /// What its transport observed.
    probe: Arc<Probe>,
}

impl Session {
    /// Observes the same verified transport through attachment and later control operations.
    pub(super) fn reattach(saved: &SavedVm, runtime: &Runtime, timeout: f64) -> Result<Self> {
        let probe = Arc::new(Probe::default());
        let connection = vm::attach_with_transport(
            saved,
            runtime,
            Deadline::after(timeout).instant(),
            |endpoint, reference, deadline| loop {
                if platform::interrupted() {
                    probe.interrupted.store(true, Ordering::SeqCst);
                    return Err(crate::Error::io("control connection interrupted"));
                }
                let until = (std::time::Instant::now() + POLL_SLICE).min(deadline);
                match transport::connect_verified(endpoint, reference, until) {
                    Ok(inner) => {
                        return Ok(Box::new(ProbedTransport {
                            inner,
                            probe: Arc::clone(&probe),
                        }));
                    }
                    Err(error)
                        if error.kind() == ErrorKind::TimedOut
                            && std::time::Instant::now() < deadline => {}
                    Err(error) => return Err(error),
                }
            },
        )
        .map_err(|error| {
            if probe.interrupted.load(Ordering::SeqCst) {
                Exit::Interrupted
            } else if probe.closed.load(Ordering::SeqCst)
                || error.kind() == ErrorKind::Exited
                || std::error::Error::source(&error)
                    .and_then(|source| source.downcast_ref::<io::Error>())
                    .is_some_and(closes)
            {
                Exit::EndpointClosed
            } else {
                super::sandbox::error_with_cause(error)
            }
        })?;
        Ok(Self {
            inner: Some(Agent::from_session(connection.into())),
            probe,
        })
    }

    /// Connects to `endpoint`, which `process`, the OpenVMM process that a cold run launched,
    /// serves, as [`Self::connect_unless_exited`] does, but stops waiting for the endpoint once
    /// OpenVMM has exited, as `nvx::host::session::connect` does: an OpenVMM that exits before it
    /// serves its endpoint, as one that refuses its configuration does, then ends the wait at
    /// once, rather than at its timeout. A check that fails keeps the wait going until the
    /// timeout, as there. The foreground's output owner can cancel both wait phases through
    /// `cancellation`.
    pub(super) fn connect_launched_cancellable(
        endpoint: &str,
        process: &Process,
        capability: &[u8; CAPABILITY_LEN],
        timeout: f64,
        cancellation: AttachmentCancellation,
    ) -> Result<Self> {
        let pid = process.reference().pid;
        Self::connect_unless_exited(
            endpoint,
            pid,
            capability,
            timeout,
            || process.has_exited().is_ok_and(|exited| exited),
            Some(cancellation),
        )
    }

    /// Connects and attaches, but fails as soon as `exited`, which it calls
    /// after each attempt that finds no endpoint, tells that OpenVMM process `pid` has exited:
    /// with [`Exit::EndpointClosed`], as the session reports the `ProcessExited` of
    /// `nvx::host::session`.
    fn connect_unless_exited(
        endpoint: &str,
        pid: u32,
        capability: &[u8; CAPABILITY_LEN],
        timeout: f64,
        mut exited: impl FnMut() -> bool,
        cancellation: Option<AttachmentCancellation>,
    ) -> Result<Self> {
        let deadline = Deadline::after(timeout);
        let transport = loop {
            check_interrupt()?;
            if let Some(cancellation) = &cancellation {
                cancellation.check().map_err(Exit::from_os_error)?;
            }
            let slice = deadline
                .remaining()
                .map_or(POLL_SLICE, |left| left.min(POLL_SLICE));
            match platform::connect_endpoint(endpoint, pid, slice) {
                Ok(transport) => break transport,
                Err(error) => {
                    if (cfg!(target_os = "linux") && error.kind() == io::ErrorKind::Unsupported)
                        || (cfg!(windows) && error.raw_os_error().is_some_and(raised_at_once))
                    {
                        return Err(Exit::from_os_error(error));
                    }
                    // An OpenVMM that has exited serves no endpoint, whatever time is left.
                    if exited() {
                        return Err(Exit::EndpointClosed);
                    }
                    if deadline.passed() {
                        return Err(Exit::error(
                            ErrorCode::TimedOut,
                            format!(
                                "managed control endpoint did not become available: {endpoint}"
                            ),
                        ));
                    }
                    sleep(RETRY_INTERVAL)?;
                }
            }
        };
        Self::attach(transport, capability, timeout, cancellation)
    }

    /// Attaches over a connected `transport` with `capability` within `timeout` seconds, as the
    /// second half of [`Self::connect_unless_exited`].
    fn attach(
        transport: Box<dyn Transport>,
        capability: &[u8; CAPABILITY_LEN],
        timeout: f64,
        cancellation: Option<AttachmentCancellation>,
    ) -> Result<Self> {
        if let Some(cancellation) = &cancellation {
            cancellation
                .register(transport.as_ref())
                .map_err(Exit::from_os_error)?;
        }
        let probe = Arc::new(Probe {
            cancellation,
            ..Probe::default()
        });
        let transport = Box::new(ProbedTransport {
            inner: transport,
            probe: Arc::clone(&probe),
        });
        let deadline = Deadline::after(timeout);
        probe.direction.store(SENDING, Ordering::SeqCst);
        let mut session = Self { inner: None, probe };
        let attached = ControlSession::attach(transport, capability, deadline.instant())
            .map_err(|error| session.failure(&AgentError::from(error)))?;
        session.inner = Some(Agent::from_session(attached));
        if let Some(cancellation) = &session.probe.cancellation {
            cancellation.attached();
        }
        Ok(session)
    }

    /// Runs `operation` on the open client, and closes the session if a transfer fails.
    fn call<T>(
        &mut self,
        operation: impl FnOnce(&mut Agent) -> std::result::Result<T, AgentError>,
    ) -> Result<T> {
        self.probe.direction.store(SENDING, Ordering::SeqCst);
        let result = operation(self.inner.as_mut().ok_or_else(closed)?);
        result.map_err(|error| self.fail(error))
    }

    /// Closes the session after a failed transfer, and returns the failure. A refusal of the guest
    /// agent, or an answer that the protocol does not allow, fails no transfer: the session stays,
    /// and its connection ends at a record that the protocol does not allow.
    fn fail(&mut self, error: AgentError) -> Exit {
        let kept = match error.kind() {
            AgentErrorKind::Protocol => io_cause(&error).is_none(),
            AgentErrorKind::Ended | AgentErrorKind::InvalidRequest | AgentErrorKind::Finished => {
                true
            }
            _ => false,
        };
        if !kept {
            self.inner = None;
        }
        self.failure(&error)
    }

    /// Returns what Python raises for `error`.
    fn failure(&self, error: &AgentError) -> Exit {
        if self.probe.interrupted.load(Ordering::SeqCst) {
            return Exit::Interrupted;
        }
        if let Some(cause) = io_cause(error) {
            return if self.probe.closed.load(Ordering::SeqCst) || closes(cause) {
                Exit::EndpointClosed
            } else {
                Exit::error(ErrorCode::Io, cause.to_string())
            };
        }
        match error.kind() {
            AgentErrorKind::TimedOut => Exit::error(
                ErrorCode::TimedOut,
                if self.probe.direction.load(Ordering::SeqCst) == SENDING {
                    "managed control request timed out"
                } else {
                    "managed control response timed out"
                },
            ),
            AgentErrorKind::Closed | AgentErrorKind::Exited => Exit::EndpointClosed,
            AgentErrorKind::Reset => {
                Exit::error(ErrorCode::Protocol, "managed control session was reset")
            }
            AgentErrorKind::Ended => Exit::error(
                ErrorCode::Protocol,
                "the control session ended after an earlier failure",
            ),
            AgentErrorKind::Protocol
            | AgentErrorKind::Io
            | AgentErrorKind::InvalidRequest
            | AgentErrorKind::Finished => {
                Exit::error(ErrorCode::Protocol, protocol_message(error.to_string()))
            }
        }
    }

    /// Waits until the guest agent acknowledges readiness, as `ControlSession.ping` does.
    pub(super) fn ping(&mut self, timeout: f64) -> Result {
        let deadline = Deadline::after(timeout).instant();
        self.call(|session| session.ping(deadline))
    }

    /// Hands the guest agent the host mapping table `maps`, in order and in as many `MAPS`
    /// requests as it takes, and waits until the agent has mounted every entry, all within
    /// `timeout` seconds. The agent refuses workloads until then, and refuses the rest of the
    /// table after an entry that it could not mount.
    pub(super) fn map_host_paths(&mut self, maps: &[HostMap], timeout: f64) -> Result {
        let deadline = Deadline::after(timeout).instant();
        self.call(|session| session.map_host_paths(maps, deadline))
    }

    /// Checks the workload of `request` and returns the payload of its exec request, as
    /// [`exec`](Self::exec) sends it, so that a caller can refuse a request before it starts a
    /// VM.
    pub(super) fn exec_payload(request: &ExecRequest) -> Result<Vec<u8>> {
        let refused = |message: &str| Exit::error(ErrorCode::Unsupported, message);
        let arguments = &request.arguments;
        if !(1..=MAX_ARGUMENTS).contains(&arguments.len()) {
            return Err(refused(&format!(
                "managed exec requires 1 through {MAX_ARGUMENTS} arguments"
            )));
        }
        for argument in arguments {
            if argument.is_empty() || argument.len() > MAX_ARGUMENT_BYTES || argument.contains('\0')
            {
                return Err(refused(&format!(
                    "managed exec argument is empty or exceeds {MAX_ARGUMENT_BYTES} bytes"
                )));
            }
        }
        if !arguments[0].starts_with('/') {
            return Err(refused("managed exec entrypoint must be absolute"));
        }
        if let Some(cwd) = &request.cwd
            && (cwd.is_empty()
                || cwd.len() > MAX_ARGUMENT_BYTES
                || cwd.contains('\0')
                || !cwd.starts_with('/'))
        {
            return Err(refused(&format!(
                "managed exec working directory must be an absolute path of at most \
                 {MAX_ARGUMENT_BYTES} bytes"
            )));
        }
        if let Some(entries) = &request.environment {
            validate_exec_environment(entries)?;
        }
        // The checks above leave only the size of the request for the encoder to refuse.
        Self::workload(request)
            .encode()
            .map_err(|_| refused("managed exec request exceeds the protocol limit"))
    }

    /// Returns the workload of `request`, which [`exec_payload`](Self::exec_payload) has checked.
    fn workload(request: &ExecRequest) -> Workload {
        let environment = match &request.environment {
            None => Environment::Default,
            Some(entries) => {
                let variables = entries
                    .iter()
                    .map(|entry| {
                        let (name, value) = entry.split_once('=').unwrap_or((entry, ""));
                        (name.to_owned(), value.to_owned())
                    })
                    .collect();
                if request.inherit_default_environment {
                    Environment::Layered(variables)
                } else {
                    Environment::Replaced(variables)
                }
            }
        };
        Workload {
            argv: request.arguments.clone(),
            cwd: request.cwd.clone(),
            environment,
            timeout: (request.timeout_ms != 0)
                .then(|| Duration::from_millis(request.timeout_ms.into())),
            isolate: request.isolate,
            limits: request.limits,
        }
    }

    /// Runs a workload and returns how it ended, as `ControlSession.exec` does: the request and
    /// every response must arrive within `response_timeout` seconds of its start. The workload
    /// reads this process's standard input until its end, and its standard output and error
    /// reach this process's as they come, through a [`ConsoleOutput`] each. Ctrl-C cancels it, and
    /// so does a failure that ends the call before the workload ends. An error that follows its
    /// output starts a line of its own, as callers find errors.
    pub(super) fn exec(
        &mut self,
        request: &ExecRequest,
        response_timeout: f64,
    ) -> Result<ExecResult> {
        let mut end = None;
        let (mut stdout, mut stderr) = (ConsoleOutput::new(), ConsoleOutput::stderr());
        let write = |to_stderr, data: &[u8]| {
            if to_stderr {
                end = data.last().copied();
                stderr.write_all(data)
            } else {
                stdout.write_all(data)
            }
        };
        let result = self.exec_with(
            request,
            response_timeout,
            read_stdin,
            platform::interrupted,
            write,
        );
        let finished = stdout.finish().and_then(|()| stderr.finish());
        let result = match (result, finished) {
            (Ok(_), Err(error)) => Err(Exit::from_os_error(error)),
            (result, _) => result,
        };
        if result.is_err() {
            output::end_stderr_line(end.as_slice());
        }
        result
    }

    /// Runs a workload as [`exec`](Self::exec) does, with the chunks that `input` returns the
    /// receiver of, until it disconnects, as its standard input, or a read of it fails, `write`
    /// for its standard output, or its standard error if its first argument holds, and
    /// `interrupted` for Ctrl-C.
    fn exec_with(
        &mut self,
        request: &ExecRequest,
        response_timeout: f64,
        input: impl FnOnce() -> mpsc::Receiver<io::Result<Vec<u8>>>,
        interrupted: impl Fn() -> bool,
        mut write: impl FnMut(bool, &[u8]) -> io::Result<()>,
    ) -> Result<ExecResult> {
        if !(response_timeout > 0.0 && response_timeout < f64::INFINITY) {
            return Err(Exit::error(
                ErrorCode::Unsupported,
                "managed exec response timeout must be positive and finite",
            ));
        }
        Self::exec_payload(request)?;
        let workload = Self::workload(request);
        let deadline = Deadline::after(response_timeout);
        self.probe.direction.store(SENDING, Ordering::SeqCst);
        let agent = self.inner.as_mut().ok_or_else(closed)?;
        let result = match agent.exec(&workload, deadline.instant()) {
            Ok(mut execution) => {
                self.probe.streaming.store(true, Ordering::SeqCst);
                let result = Self::stream(
                    &self.probe,
                    &mut execution,
                    deadline,
                    &input(),
                    &interrupted,
                    &mut write,
                );
                self.probe.streaming.store(false, Ordering::SeqCst);
                // Dropping an execution that has not ended asks the guest agent, within one wait
                // slice, to end it, as it would otherwise run until the session closes. The
                // direction stays that of the failure, which the cancellation's own write, or its
                // timeout, would otherwise replace in the message.
                let direction = self.probe.direction.load(Ordering::SeqCst);
                drop(execution);
                self.probe.direction.store(direction, Ordering::SeqCst);
                result
            }
            Err(error) => Err(Failure::Agent(error)),
        };
        result.map_err(|failure| match failure {
            Failure::Agent(error) => self.fail(error),
            Failure::Exit(exit) => exit,
        })
    }

    /// Streams `execution` until it ends or `deadline` passes, as [`exec_with`](Self::exec_with)
    /// does, with no more than the window of its standard input unacknowledged, which
    /// [`Execution::send_stdin`] keeps.
    fn stream(
        probe: &Probe,
        execution: &mut Execution<'_>,
        deadline: Deadline,
        input: &mpsc::Receiver<io::Result<Vec<u8>>>,
        interrupted: &impl Fn() -> bool,
        write: &mut impl FnMut(bool, &[u8]) -> io::Result<()>,
    ) -> std::result::Result<ExecResult, Failure> {
        let (mut pending, mut open, mut stderr_end) = (Vec::new(), true, None);
        loop {
            if interrupted() {
                return Err(Exit::Interrupted.into());
            }
            probe.direction.store(SENDING, Ordering::SeqCst);
            if open && pending.is_empty() {
                match input.try_recv() {
                    Ok(Ok(chunk)) => pending = chunk,
                    // An end of the input would hand the workload what it read as all of it.
                    Ok(Err(error)) => {
                        return Err(Exit::error(
                            ErrorCode::Io,
                            format!("cannot read standard input: {error}"),
                        )
                        .into());
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => {
                        open = false;
                        execution.close_stdin(deadline.instant())?;
                    }
                }
            }
            if !pending.is_empty() {
                let sent = execution.send_stdin(&pending, deadline.instant())?;
                pending.drain(..sent);
            }
            probe.direction.store(RECEIVING, Ordering::SeqCst);
            let slice = deadline.slice_end(RETRY_INTERVAL);
            let written = match execution.next_event(Some(slice)) {
                Err(error) if error.kind() == AgentErrorKind::TimedOut && !deadline.passed() => {
                    Ok(())
                }
                Err(error) => return Err(error.into()),
                Ok(ExecEvent::Stdout(data)) => write(false, &data),
                Ok(ExecEvent::Stderr(data)) => {
                    stderr_end = data.last().copied();
                    write(true, &data)
                }
                Ok(ExecEvent::StdinAcknowledged(_)) => Ok(()),
                Ok(ExecEvent::Exit { outcome, status }) => {
                    return Ok(ExecResult {
                        returncode: status,
                        category: exit_category(outcome)?,
                        stderr_end,
                    });
                }
                Ok(ExecEvent::Rejected { status, category }) => {
                    return Err(Exit::error(
                        ErrorCode::ExecRefused,
                        format!(
                            "managed guest rejected exec (status={status}, category={category})"
                        ),
                    )
                    .into());
                }
            };
            // Ctrl-C ends a write, after which the next turn cancels the workload.
            if let Err(error) = written
                && !interrupted()
            {
                return Err(Exit::from_os_error(error).into());
            }
        }
    }

    /// Asks the guest agent to shut the VM down, as `ControlSession.stop` does.
    pub(super) fn stop(&mut self, timeout: f64) -> Result {
        let deadline = Deadline::after(timeout).instant();
        self.call(|agent| agent.stop(deadline))
    }
}

/// How the streaming of an execution failed.
enum Failure {
    /// A call of the client failed, which closes the session.
    Agent(AgentError),
    /// The command failed to run the workload, or the workload ended otherwise than as asked.
    Exit(Exit),
}

impl From<AgentError> for Failure {
    fn from(error: AgentError) -> Self {
        Self::Agent(error)
    }
}

impl From<Exit> for Failure {
    fn from(exit: Exit) -> Self {
        Self::Exit(exit)
    }
}

/// Returns the failure of a request on a session that a failed transfer closed.
fn closed() -> Exit {
    Exit::error(ErrorCode::Protocol, "managed control session is closed")
}

/// Returns the I/O error that caused `error`, if one did.
fn io_cause(error: &AgentError) -> Option<&io::Error> {
    std::error::Error::source(error).and_then(|source| source.downcast_ref::<io::Error>())
}

/// Returns the category of [`EXIT_CATEGORIES`] of a workload that ended with `outcome`, the
/// outcome's name, or fails for a cancellation, whose end no execution of this session reports.
fn exit_category(outcome: Outcome) -> Result<&'static str> {
    match outcome {
        Outcome::Exit => Ok("exit"),
        Outcome::Timeout => Ok("timeout"),
        Outcome::Signal => Ok("signal"),
        Outcome::OutOfMemory => Ok("out-of-memory"),
        Outcome::Failed => Ok("failed"),
        Outcome::Cancelled => Err(Exit::error(
            ErrorCode::Protocol,
            "managed guest returned an unsupported exit category",
        )),
    }
}

/// Returns the receiver of the chunks of this process's standard input, which a thread of its own
/// reads until the input ends, or a read fails, whose error ends them, or no one receives them
/// any longer.
fn read_stdin() -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            let mut chunk = vec![0; v2::MAX_PAYLOAD];
            match input.read(&mut chunk) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Ok(0) => return,
                Ok(count) => {
                    chunk.truncate(count);
                    if sender.send(Ok(chunk)).is_err() {
                        return;
                    }
                }
                Err(error) => {
                    let _ = sender.send(Err(error));
                    return;
                }
            }
        }
    });
    receiver
}

/// Returns Python's message for a violation of the protocol that `nvx::host::session` reports.
///
/// The two sessions report the same violations of records that have one fault, and their
/// messages differ only where Python folds a case into a broader one, and where Python named the
/// guest agent `managed guest`.
fn protocol_message(message: String) -> String {
    match message.as_str() {
        "control attach response carried a payload" => {
            "control attach response carried an invalid payload".to_owned()
        }
        "control endpoint returned an oversized outer record" => {
            "control endpoint returned an invalid outer record".to_owned()
        }
        // Python checks the length of the frame with the record that carries it.
        "control endpoint returned a truncated application frame" => {
            "control endpoint returned an invalid data record".to_owned()
        }
        // The client reports the rejection of the capability, which Python names otherwise.
        "the control endpoint rejected the sandbox capability" => {
            "control capability authentication failed".to_owned()
        }
        _ => match message.strip_prefix("the guest agent ") {
            Some(rest) => format!("managed guest {rest}"),
            None => message,
        },
    }
}

/// Returns whether Python's `_NamedPipeStream.connect` raises the Windows error `code` at once
/// instead of retrying: those that CPython maps to an `errno` other than `ENOENT`, `EACCES`,
/// `EBUSY`, `EAGAIN`, and `EINVAL`, its default.
fn raised_at_once(code: i32) -> bool {
    use win32::*;

    matches!(
        code,
        // E2BIG.
        ERROR_BAD_ENVIRONMENT
        // ENOEXEC.
        | ERROR_BAD_FORMAT
        | ERROR_INVALID_STARTING_CODESEG
            ..=ERROR_INFLOOP_IN_RELOC_CHAIN
        // EBADF.
        | ERROR_INVALID_HANDLE
        | ERROR_INVALID_TARGET_HANDLE
        | ERROR_DIRECT_ACCESS_HANDLE
        // ECHILD.
        | ERROR_WAIT_NO_CHILDREN
        | ERROR_CHILD_NOT_COMPLETE
        // ENOMEM.
        | ERROR_ARENA_TRASHED
        | ERROR_NOT_ENOUGH_MEMORY
        | ERROR_INVALID_BLOCK
        | ERROR_NOT_ENOUGH_QUOTA
        // EEXIST.
        | ERROR_FILE_EXISTS
        | ERROR_ALREADY_EXISTS
        // EXDEV.
        | ERROR_NOT_SAME_DEVICE
        // ENOTDIR.
        | ERROR_DIRECTORY
        // EMFILE.
        | ERROR_TOO_MANY_OPEN_FILES
        // ENOSPC.
        | ERROR_DISK_FULL
        // EPIPE.
        | ERROR_BROKEN_PIPE
        | ERROR_NO_DATA
        // ENOTEMPTY.
        | ERROR_DIR_NOT_EMPTY
        // EILSEQ.
        | ERROR_NO_UNICODE_TRANSLATION
    )
}

#[cfg(test)]
mod tests;
