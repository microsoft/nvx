use std::error::Error as _;
use std::io;

use super::*;

#[test]
fn session_failures_keep_their_kind_and_the_loss_of_the_session_is_told_apart() {
    for (error, kind, lost) in [
        (SessionError::TimedOut, AgentErrorKind::TimedOut, false),
        (SessionError::Closed, AgentErrorKind::Closed, true),
        (SessionError::Reset, AgentErrorKind::Reset, true),
        (SessionError::ProcessExited, AgentErrorKind::Exited, false),
        (
            SessionError::Protocol("refused".to_owned()),
            AgentErrorKind::Protocol,
            false,
        ),
        (
            SessionError::AuthenticationFailed,
            AgentErrorKind::Protocol,
            false,
        ),
    ] {
        let error = AgentError::from(error);
        assert_eq!(error.kind(), kind, "{error}");
        assert_eq!(error.is_lost(), lost, "{error}");
    }
}

#[test]
fn a_broken_stream_is_a_loss_and_other_host_failures_are_not() {
    for (error, expected) in [
        (
            SessionError::Io(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the stream failed",
            )),
            (AgentErrorKind::Closed, io::ErrorKind::BrokenPipe),
        ),
        (
            SessionError::Io(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
            (AgentErrorKind::Io, io::ErrorKind::PermissionDenied),
        ),
        (
            SessionError::Refused(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "another peer",
            )),
            (AgentErrorKind::Protocol, io::ErrorKind::PermissionDenied),
        ),
    ] {
        let error = AgentError::from(error);
        assert_eq!(error.kind(), expected.0);
        let source = error.source().unwrap().downcast_ref::<io::Error>().unwrap();
        assert_eq!(source.kind(), expected.1);
    }
}

#[test]
fn an_error_converts_into_the_crate_s_error_with_the_agent_error_as_its_source() {
    for (session, expected) in [
        (SessionError::TimedOut, ErrorKind::TimedOut),
        (SessionError::Reset, ErrorKind::Protocol),
        (SessionError::ProcessExited, ErrorKind::Exited),
        (
            SessionError::Io(io::Error::other("the host failed")),
            ErrorKind::Io,
        ),
    ] {
        let message = session.to_string();
        let error = Error::from(AgentError::from(session));
        assert_eq!(error.kind(), expected);
        assert_eq!(error.message(), message);
        assert!(error.source().unwrap().is::<AgentError>());
    }
}
