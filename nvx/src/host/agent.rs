//! The failures of the host's calls to the guest agent that runs in a layered root: nvx-init, which
//! serves NVX's control protocol over a VM's control connection.
//!
//! The protocol's frames, payload codecs, and session stay private to this crate. An
//! [`AgentError`]'s [`AgentErrorKind`] tells a timeout, a session that the VM closed or reset, the
//! exit of the VM's process, and a refusal or violation of the protocol apart.

use std::error::Error as StdError;
use std::fmt;

use super::session::SessionError;
use super::vm::{ConnectionErrorKind, io_kind};
use crate::{Error, ErrorKind};

/// Classification of an [`AgentError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AgentErrorKind {
    /// The deadline passed.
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
    /// Returns the classification of this failure.
    pub fn kind(&self) -> AgentErrorKind {
        self.kind
    }

    /// Returns whether the VM closed or reset the session, or the stream to it broke: the session
    /// ended, but the VM may still run, and a new [`Connection`](super::vm::Connection) may
    /// succeed.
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
            AgentErrorKind::Closed | AgentErrorKind::Reset | AgentErrorKind::Protocol => {
                ErrorKind::Protocol
            }
        };
        Error::new(kind, error.message.clone()).with_source(error)
    }
}

#[cfg(test)]
mod tests;
