//! The host's client of the guest agent that runs in a layered root: nvx-init, which serves NVX's
//! control protocol over a VM's control [`Connection`].
//!
//! [`Agent`] speaks that protocol, whose frames, payload codecs, and session stay private to this
//! crate. A program that launches VMs with [`vm`](super::vm) opens a [`Connection`] once the guest
//! acknowledged the session, wraps it in an [`Agent`], and from then on asks the guest agent to
//! map host paths, and to stop the VM. A [`Workload`] describes a program for the guest agent to
//! run, and [`Workload::validate`] checks it against what the guest agent accepts. Every call
//! takes a deadline, and fails with an [`AgentError`], whose [`AgentErrorKind`] tells a timeout, a
//! session that the VM closed or reset, the exit of the VM's process, and a refusal or violation
//! of the protocol apart.
//!
//! The guest agent serves one request at a time, and an agent is the one client of its
//! connection: while an [`Agent`] holds a [`Connection`], the program sends and receives nothing
//! on it. [`Agent::into_connection`] hands the connection back, where the agent left its stream.

use std::error::Error as StdError;
use std::fmt;
use std::time::Instant;

use super::session::{ControlSession, SessionError};
use super::vm::{Connection, ConnectionErrorKind, io_kind};
use crate::protocol::{self, HostMap, v2};
use crate::{Error, ErrorKind};

mod workload;

pub use workload::{Environment, Workload};

/// A client of the guest agent of a VM, over the VM's authenticated control [`Connection`].
///
/// The guest agent is nvx-init, the init of the layered roots that NVX builds, which serves the
/// control session once it booted. An agent is [`Send`], so a thread of the program's may block
/// on it.
///
/// An agent serves a VM that booted cold. A restored clone answers a ping with a `READY` that
/// reports its restore, which an agent does not interpret, so [`ping`](Agent::ping) refuses it
/// with [`AgentErrorKind::Protocol`] rather than discard a report that a restore checks. The
/// stream stays usable, but restores are not served.
///
/// A request that [`AgentErrorKind::InvalidRequest`] refuses sends nothing, so the agent stays
/// usable. After any other failure, a program treats the agent as ended: a failure of the stream
/// itself, such as a reset, a close, or a record that the protocol does not allow, ends it, and
/// later calls fail with [`AgentErrorKind::Ended`]. A call that times out may have ended it as
/// well, or have left its request outstanding, and the guest agent may still answer it, which a
/// later call refuses as an answer to another request. A refusal by the guest agent does not end
/// the stream, but a program does not rely on the guest agent's state after it.
///
/// # Example
///
/// ```no_run
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use std::time::{Duration, Instant};
///
/// use nvx::host::agent::Agent;
/// use nvx::host::vm;
/// # let prepared: vm::Prepared = unimplemented!();
///
/// let launched = vm::spawn(prepared)?;
/// let deadline = Instant::now() + Duration::from_secs(30);
/// let mut agent = Agent::new(launched.connect(deadline)?);
/// agent.ping(deadline)?;
/// // The guest agent shuts the VM down on request, and `vm::stop` waits for its process to exit.
/// let grace = Instant::now() + Duration::from_secs(10);
/// vm::stop(
///     &launched.process,
///     &launched.outputs,
///     |until| agent.stop(until).is_ok(),
///     grace,
///     grace + Duration::from_secs(10),
/// )?;
/// # Ok(())
/// # }
/// ```
pub struct Agent {
    /// The host's role of the session, which holds the connection.
    session: ControlSession,
}

impl Agent {
    /// Returns the client of the guest agent that serves `connection`.
    ///
    /// It sends nothing: the first call does.
    pub fn new(connection: Connection) -> Self {
        Self::from_session(ControlSession::from(connection.into_host()))
    }

    /// Returns the client that runs over `session`.
    pub(crate) fn from_session(session: ControlSession) -> Self {
        Self { session }
    }

    /// Returns the control connection where the agent left its stream: it may have ended, or hold
    /// the guest agent's unread answer to a request that timed out. The guest agent ends its
    /// session on data that is not a request of NVX's control protocol, so the program sends it
    /// nothing of its own.
    pub fn into_connection(self) -> Connection {
        Connection::from_host(self.session.connection)
    }

    /// Waits until `deadline` for the guest agent to acknowledge that it is ready.
    ///
    /// A `READY` that reports a restore, as a restored clone's does, is not an acknowledgement
    /// that an [`Agent`] takes: the call fails with [`AgentErrorKind::Protocol`].
    pub fn ping(&mut self, deadline: Instant) -> Result<(), AgentError> {
        self.call(|session| session.ping(deadline).map_err(Into::into))
    }

    /// Hands the guest agent the host mapping table `maps`, in as many requests as it takes, and
    /// waits until `deadline` for it to mount every entry.
    ///
    /// The guest agent refuses workloads until it mounted every entry of the table that the VM's
    /// kernel command line announced. A table that the protocol cannot carry, such as an empty
    /// one, fails with [`AgentErrorKind::InvalidRequest`] before anything is sent. The call stops
    /// at a request that the guest agent refuses, such as one with an entry that it could not
    /// mount, and fails with [`AgentErrorKind::Protocol`].
    pub fn map_host_paths(
        &mut self,
        maps: &[HostMap],
        deadline: Instant,
    ) -> Result<(), AgentError> {
        self.call(|session| {
            protocol::encode_maps_payloads(maps, v2::MAX_PAYLOAD)
                .map_err(|error| AgentError::invalid_request(error.into_message()))?;
            session.map_host_paths(maps, deadline).map_err(Into::into)
        })
    }

    /// Asks the guest agent to shut the VM down, and waits until `deadline` for its
    /// acknowledgement.
    ///
    /// The guest agent ends a workload that runs first. The VM's process exits afterward: a
    /// program calls this from the `graceful` callback of [`vm::stop`](super::vm::stop), which
    /// confirms the exit.
    pub fn stop(&mut self, deadline: Instant) -> Result<(), AgentError> {
        self.call(|session| session.stop(deadline).map_err(Into::into))
    }

    /// Runs `call` on the session, unless an earlier failure ended the agent.
    fn call<T>(
        &mut self,
        call: impl FnOnce(&mut ControlSession) -> Result<T, AgentError>,
    ) -> Result<T, AgentError> {
        if self.session.connection.check().is_err() {
            return Err(AgentError {
                kind: AgentErrorKind::Ended,
                message: "the agent ended after an earlier failure".to_owned(),
                source: None,
            });
        }
        call(&mut self.session)
    }
}

impl fmt::Debug for Agent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Agent").finish_non_exhaustive()
    }
}

/// Classification of an [`AgentError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AgentErrorKind {
    /// The deadline passed, which may have left the request outstanding, as [`Agent`] describes.
    TimedOut,
    /// The VM closed the session, or the stream to it broke.
    Closed,
    /// The VM reset the session.
    Reset,
    /// The VM's process exited.
    Exited,
    /// The guest agent sent what its protocol does not allow, refused the request, or answered it
    /// otherwise than as asked, or another process than the VM's serves its control endpoint.
    Protocol,
    /// Another I/O failure of the host.
    Io,
    /// The protocol cannot carry the request, which sent nothing: the agent stays usable.
    InvalidRequest,
    /// An earlier failure ended the agent.
    Ended,
}

/// Failure of a call to the guest agent: its [`AgentErrorKind`], a description, and an optional
/// cause.
///
/// It converts into the crate's [`Error`], whose source it then is.
#[derive(Debug)]
pub struct AgentError {
    /// Classification of the failure.
    kind: AgentErrorKind,
    /// Complete, user-facing description without a trailing period.
    message: String,
    /// Underlying error, when retaining it aids diagnostics.
    source: Option<Box<dyn StdError + Send + Sync + 'static>>,
}

impl AgentError {
    /// Returns the failure of a request that the protocol cannot carry.
    fn invalid_request(message: impl Into<String>) -> Self {
        Self {
            kind: AgentErrorKind::InvalidRequest,
            message: message.into(),
            source: None,
        }
    }

    /// Returns the classification of this failure.
    pub fn kind(&self) -> AgentErrorKind {
        self.kind
    }

    /// Returns whether the VM closed or reset the session, or the stream to it broke: the session
    /// ended, but the VM may still run, and a new [`Connection`] may succeed.
    pub fn is_lost(&self) -> bool {
        matches!(self.kind, AgentErrorKind::Closed | AgentErrorKind::Reset)
    }
}

impl fmt::Display for AgentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl StdError for AgentError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn StdError + 'static))
    }
}

impl From<SessionError> for AgentError {
    fn from(error: SessionError) -> Self {
        let message = error.to_string();
        let (kind, source): (_, Option<Box<dyn StdError + Send + Sync>>) = match error {
            SessionError::TimedOut => (AgentErrorKind::TimedOut, None),
            SessionError::Closed => (AgentErrorKind::Closed, None),
            SessionError::Reset => (AgentErrorKind::Reset, None),
            SessionError::ProcessExited => (AgentErrorKind::Exited, None),
            SessionError::Io(error) => {
                let kind = match io_kind(&error) {
                    ConnectionErrorKind::Closed => AgentErrorKind::Closed,
                    _ => AgentErrorKind::Io,
                };
                (kind, Some(Box::new(error)))
            }
            SessionError::Refused(error) => (AgentErrorKind::Protocol, Some(Box::new(error))),
            SessionError::Protocol(_) | SessionError::AuthenticationFailed => {
                (AgentErrorKind::Protocol, None)
            }
            #[cfg(feature = "cli")]
            SessionError::IncompatibleGuest => (AgentErrorKind::Protocol, None),
        };
        Self {
            kind,
            message,
            source,
        }
    }
}

impl From<AgentError> for Error {
    fn from(error: AgentError) -> Self {
        let kind = match error.kind {
            AgentErrorKind::TimedOut => ErrorKind::TimedOut,
            AgentErrorKind::Exited => ErrorKind::Exited,
            AgentErrorKind::Io => ErrorKind::Io,
            AgentErrorKind::InvalidRequest => ErrorKind::Unsupported,
            AgentErrorKind::Closed
            | AgentErrorKind::Reset
            | AgentErrorKind::Protocol
            | AgentErrorKind::Ended => ErrorKind::Protocol,
        };
        Error::new(kind, error.message.clone()).with_source(error)
    }
}

#[cfg(test)]
mod tests;
