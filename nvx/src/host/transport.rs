//! Verified connections to a VM and the host's NVXS driver, which the public
//! [`Connection`](crate::host::vm::Connection) wraps.
//!
//! [`connect_verified`] checks the recorded VM process and the endpoint's server before any
//! capability is sent. [`HostConnection`] runs the host's role of
//! [`protocol::nvxs`](crate::protocol::nvxs) over a platform [`Transport`], for NVX's control
//! protocol or any other application protocol.
//!
//! [`HostConnection::attach`] sends the launch capability and waits until the broker attaches the
//! host. [`send`](HostConnection::send) writes application bytes in as many DATA records as they
//! take, and [`receive`](HostConnection::receive) returns the payload of each DATA record from the
//! guest, in order. The connection reads at most 16 KiB at a time and keeps what it read until
//! the session consumes it, besides at most one partial record, so a receive that times out loses
//! nothing and callers can poll with short deadlines. A receive whose deadline has passed reads
//! without waiting until a record completes or the transport has nothing more.
//!
//! A failure that leaves the stream unusable ends the connection, and every later call fails with
//! [`HostConnectionError::Ended`]. A blocking send that times out during an earlier tail or
//! after writing its own data cannot resume. A deadline expiring just after the earlier tail
//! drained, before new data is encoded, leaves the connection usable.

use std::fmt;
use std::io;
use std::thread;
use std::time::{Duration, Instant};

use super::platform;
use super::process::{Opened, Process, ProcessRef};
use crate::protocol::CAPABILITY_LEN;
use crate::protocol::nvxs::{
    ErrorCode, HostEvent, HostSession, Identity, RecordType, SessionError,
};
use crate::{Error, ErrorKind, Result};

pub(crate) use super::platform::Transport;

/// Connects to the endpoint served by the recorded VM process, retrying while the endpoint is
/// not yet available, until `deadline`.
///
/// Opens and holds the process with its recorded boot, ID and start time. Linux checks the Unix
/// socket's peer credentials and original peer pidfd, requiring `SO_PEERPIDFD` (Linux 6.5 or a
/// backport) without falling back to a numeric PID. Windows checks the named pipe's server
/// process ID. The held process is checked again after connection, before the transport can
/// send a capability.
///
/// A passed deadline is [`ErrorKind::TimedOut`], an exited recorded process
/// [`ErrorKind::Exited`], a refused or broken session [`ErrorKind::Protocol`], and an
/// indeterminate process check or other transport failure [`ErrorKind::Io`]. I/O failures
/// retain their original source; a confirmed exit, which no failure caused, has none.
pub(crate) fn connect_verified(
    endpoint: &str,
    reference: &ProcessRef,
    deadline: Instant,
) -> Result<Box<dyn Transport>> {
    /// Caps an endpoint attempt at 250 ms before rechecking the held VM process.
    const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(250);
    /// Pauses at most 25 ms between attempts to avoid spinning on an endpoint that is not ready.
    const RETRY_PAUSE: Duration = Duration::from_millis(25);

    let process = match Process::open(reference)
        .map_err(|error| Error::io("cannot verify the endpoint's VM process").with_source(error))?
    {
        Opened::Running(process) => process,
        Opened::Exited(_) => return Err(exited()),
    };
    let mut unavailable = None;
    loop {
        check_running(&process)?;
        let remaining = platform::time_until(deadline).ok_or_else(|| {
            Error::timed_out("the control connection timed out").with_source(
                unavailable
                    .take()
                    .unwrap_or_else(|| io::Error::from(io::ErrorKind::TimedOut)),
            )
        })?;
        let attempt =
            platform::connect_endpoint(endpoint, reference.pid, remaining.min(ATTEMPT_TIMEOUT));
        check_running(&process)?;
        match attempt {
            Ok(transport) => return Ok(transport),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                if Instant::now() >= deadline {
                    return Err(
                        Error::timed_out("the control connection timed out").with_source(error)
                    );
                }
                unavailable = Some(error);
            }
            Err(error) => {
                let kind = if error.kind() == io::ErrorKind::PermissionDenied {
                    ErrorKind::Protocol
                } else {
                    io_kind(&error)
                };
                return Err(
                    Error::new(kind, "cannot connect to the control endpoint").with_source(error)
                );
            }
        }
        thread::sleep(RETRY_PAUSE.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// Refuses an exited held VM, without relying on its numeric PID.
fn check_running(process: &Process) -> Result<()> {
    if process
        .has_exited()
        .map_err(|error| Error::io("cannot check the endpoint's VM process").with_source(error))?
    {
        return Err(exited());
    }
    Ok(())
}

/// Describes the verified absence of the recorded VM process, without a cause, which would only
/// repeat it wherever an error is shown with its cause.
fn exited() -> Error {
    Error::exited("the recorded VM process exited")
}

/// Classifies transport failures separately from broken-session conditions.
fn io_kind(error: &io::Error) -> ErrorKind {
    match error.kind() {
        io::ErrorKind::TimedOut => ErrorKind::TimedOut,
        io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::UnexpectedEof
        | io::ErrorKind::WriteZero => ErrorKind::Protocol,
        _ => ErrorKind::Io,
    }
}

/// Most bytes that one read from the transport takes.
const READ_CHUNK: usize = 16 * 1024;

/// Failure of a [`HostConnection`].
///
/// It converts into the crate's [`Error`], whose source is the original I/O or protocol error,
/// or otherwise this failure.
#[derive(Debug)]
pub(crate) enum HostConnectionError {
    /// The deadline passed. A receive that times out keeps what arrived, and the connection stays
    /// usable, as it does after a send whose deadline passed before it began.
    TimedOut,
    /// The broker closed the stream at a record boundary.
    Closed,
    /// The broker refused the host's attachment.
    Rejected(ErrorCode),
    /// The broker reset the session, which ended the host's attachment. The identity is the
    /// session's new one.
    Reset(Identity),
    /// The broker violated the protocol, or the stream ended inside a record.
    Protocol(SessionError),
    /// The transport failed.
    Io(io::Error),
    /// An earlier failure ended the connection.
    Ended,
}

impl fmt::Display for HostConnectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => formatter.write_str("the NVXS operation timed out"),
            Self::Closed => formatter.write_str("the broker closed the NVXS session"),
            Self::Rejected(code) => {
                write!(formatter, "the broker refused the NVXS attachment: {code}")
            }
            Self::Reset(identity) => write!(
                formatter,
                "the broker reset the NVXS session to epoch {}",
                identity.epoch
            ),
            Self::Protocol(error) => error.fmt(formatter),
            Self::Io(error) => write!(formatter, "NVXS I/O failed: {error}"),
            Self::Ended => formatter.write_str("an earlier failure ended the NVXS connection"),
        }
    }
}

impl std::error::Error for HostConnectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Protocol(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<HostConnectionError> for Error {
    fn from(error: HostConnectionError) -> Self {
        let kind = match &error {
            HostConnectionError::TimedOut => ErrorKind::TimedOut,
            HostConnectionError::Io(error) => io_kind(error),
            _ => ErrorKind::Protocol,
        };
        let result = Self::new(kind, error.to_string());
        match error {
            HostConnectionError::Protocol(source) => result.with_source(source),
            HostConnectionError::Io(source) => result.with_source(source),
            source => result.with_source(source),
        }
    }
}

/// The host's end of an NVXS session over a platform transport.
pub(crate) struct HostConnection {
    /// Transport connected to the broker's host endpoint.
    transport: Box<dyn Transport>,
    /// The host's role of the session, which holds the identity that the broker attached the host
    /// to.
    pub(crate) session: HostSession,
    /// Bytes read from the transport.
    input: Box<[u8]>,
    /// Start of the bytes in `input` that the session has not consumed.
    start: usize,
    /// End of the bytes in `input`.
    end: usize,
    /// Records encoded for the transport.
    output: Vec<u8>,
    /// Start of the encoded output not yet written.
    output_offset: usize,
    /// Whether a failure ended the connection.
    ended: bool,
}

impl HostConnection {
    /// Attaches the host to the broker over `transport` with the launch `capability`, and waits
    /// until `deadline` while the broker asks the host to wait for the guest.
    pub(crate) fn attach(
        transport: Box<dyn Transport>,
        capability: &[u8; CAPABILITY_LEN],
        deadline: Instant,
    ) -> Result<Self, HostConnectionError> {
        let mut connection = Self {
            transport,
            session: HostSession::new(),
            input: vec![0; READ_CHUNK].into_boxed_slice(),
            start: 0,
            end: 0,
            output: Vec::new(),
            output_offset: 0,
            ended: false,
        };
        connection
            .session
            .attach(capability, &mut connection.output)
            .map_err(HostConnectionError::Protocol)?;
        let timeout = remaining(Some(deadline))?;
        connection.write(timeout)?;
        loop {
            match connection.next_event(Some(deadline))? {
                // A broker that keeps the host waiting past the deadline times the attachment
                // out, however many WAIT records it sends.
                HostEvent::Wait => {
                    remaining(Some(deadline))?;
                }
                HostEvent::Attached(_) => return Ok(connection),
                HostEvent::Rejected(code) => return Err(HostConnectionError::Rejected(code)),
                // The session reports these only once the broker attached the host.
                HostEvent::Data(_) => return Err(unexpected(RecordType::Data)),
                HostEvent::Reset(_) => return Err(unexpected(RecordType::Reset)),
            }
        }
    }

    /// Sends `data` to the guest by `deadline`, or without a time limit, in as many DATA records
    /// as it takes, of at most [`OUTER_MAX_PAYLOAD`](crate::protocol::OUTER_MAX_PAYLOAD) bytes
    /// each.
    ///
    /// Data that fits one record travels in one, so an application protocol that needs one frame
    /// per record sends frames that fit. Empty data flushes any pending tail.
    pub(crate) fn send(
        &mut self,
        data: &[u8],
        deadline: Option<Instant>,
    ) -> Result<(), HostConnectionError> {
        self.check()?;
        if self.output_offset < self.output.len() {
            let timeout = remaining(deadline)?;
            self.write(timeout)?;
        }
        let mut rest = data;
        let mut wrote = false;
        while !rest.is_empty() {
            let timeout = match remaining(deadline) {
                Ok(timeout) => timeout,
                Err(error) if wrote => return Err(self.end(error)),
                Err(error) => return Err(error),
            };
            let taken = self
                .session
                .send(rest, &mut self.output)
                .map_err(|error| self.end(HostConnectionError::Protocol(error)))?;
            self.write(timeout)?;
            wrote = true;
            rest = &rest[taken..];
        }
        Ok(())
    }

    /// Accepts one DATA record's payload without waiting, after flushing any previous tail.
    ///
    /// Zero means empty input or a previous tail still blocked; the count is not wire progress.
    #[cfg(target_os = "linux")]
    pub(crate) fn try_send(&mut self, data: &[u8]) -> Result<usize, HostConnectionError> {
        self.flush_send()?;
        if self.has_pending_send() || data.is_empty() {
            return Ok(0);
        }
        let taken = self
            .session
            .send(data, &mut self.output)
            .map_err(|error| self.end(HostConnectionError::Protocol(error)))?;
        self.flush_send()?;
        Ok(taken)
    }

    /// Flushes the exact encoded suffix without waiting, retaining it on would-block.
    #[cfg(target_os = "linux")]
    pub(crate) fn flush_send(&mut self) -> Result<(), HostConnectionError> {
        self.check()?;
        while self.has_pending_send() {
            match self.transport.try_write(&self.output[self.output_offset..]) {
                Ok(0) => {
                    return Err(self.end(HostConnectionError::Io(io::ErrorKind::WriteZero.into())));
                }
                Ok(written) => self.output_offset += written,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(self.end(HostConnectionError::Io(error))),
            }
        }
        self.output.clear();
        self.output_offset = 0;
        Ok(())
    }

    /// Reports retained encoded bytes, even after an error makes them impossible to send.
    #[cfg(target_os = "linux")]
    pub(crate) fn has_pending_send(&self) -> bool {
        self.output_offset < self.output.len()
    }

    /// Returns the payload of the next DATA record from the guest, waiting until `deadline`, or
    /// without a time limit.
    ///
    /// Once `deadline` has passed, it reads only what the transport holds, without waiting, and
    /// times out when that completes no record.
    pub(crate) fn receive(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<Vec<u8>, HostConnectionError> {
        self.check()?;
        let error = match self.next_event(deadline)? {
            HostEvent::Data(payload) => return Ok(payload),
            HostEvent::Reset(identity) => HostConnectionError::Reset(identity),
            // The session reports these only while the broker attaches the host.
            HostEvent::Wait => unexpected(RecordType::Wait),
            HostEvent::Attached(_) => unexpected(RecordType::Ready),
            HostEvent::Rejected(_) => unexpected(RecordType::Error),
        };
        Err(self.end(error))
    }

    /// Returns the connected transport's descriptor, which polls readable once the broker sent
    /// what the connection has not read.
    #[cfg(target_os = "linux")]
    pub(crate) fn as_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.transport.as_fd()
    }

    /// Returns the session's next event, reading from the transport until a record completes.
    ///
    /// Once `deadline` has passed, each read takes only what the transport holds, so the loop
    /// ends when the transport runs dry: a record completes within a bounded number of reads.
    fn next_event(&mut self, deadline: Option<Instant>) -> Result<HostEvent, HostConnectionError> {
        loop {
            if self.start < self.end {
                let (consumed, event) = self
                    .session
                    .receive(&self.input[self.start..self.end])
                    .map_err(|error| self.end(HostConnectionError::Protocol(error)))?;
                self.start += consumed;
                match event {
                    Some(event) => return Ok(event),
                    None => continue,
                }
            }
            let timeout = match remaining(deadline) {
                Ok(timeout) => timeout,
                Err(_) => Some(Duration::ZERO),
            };
            match self.transport.read(&mut self.input, timeout) {
                Ok(0) => {
                    let error = match self.session.disconnect() {
                        Ok(()) => HostConnectionError::Closed,
                        Err(error) => HostConnectionError::Protocol(error),
                    };
                    return Err(self.end(error));
                }
                Ok(count) => {
                    self.start = 0;
                    self.end = count.min(self.input.len());
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                    return Err(HostConnectionError::Io(error));
                }
                Err(error) => return Err(self.end(HostConnectionError::Io(error))),
            }
        }
    }

    /// Writes the encoded records within `timeout`, ending the connection if that fails.
    fn write(&mut self, timeout: Option<Duration>) -> Result<(), HostConnectionError> {
        self.transport
            .write_all(&self.output[self.output_offset..], timeout)
            .map_err(|error| self.end(HostConnectionError::Io(error)))?;
        self.output.clear();
        self.output_offset = 0;
        Ok(())
    }

    /// Fails if an earlier failure ended the connection.
    fn check(&self) -> Result<(), HostConnectionError> {
        if self.ended {
            Err(HostConnectionError::Ended)
        } else {
            Ok(())
        }
    }

    /// Ends the connection with `error`, and returns it.
    fn end(&mut self, error: HostConnectionError) -> HostConnectionError {
        self.ended = true;
        error
    }
}

/// Converts a deadline into the time left, failing once it has passed.
fn remaining(deadline: Option<Instant>) -> Result<Option<Duration>, HostConnectionError> {
    deadline
        .map(|deadline| platform::time_until(deadline).ok_or(HostConnectionError::TimedOut))
        .transpose()
}

/// Returns the failure for an event that the session reports in no state that the connection
/// calls it in.
fn unexpected(record_type: RecordType) -> HostConnectionError {
    HostConnectionError::Protocol(SessionError::Unexpected(record_type))
}

#[cfg(test)]
pub(crate) mod tests;
