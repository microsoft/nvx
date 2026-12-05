use std::error::Error as _;
use std::io;

use super::*;
use crate::host::session::tests::{
    MAPS, PING, STOP, attached_recording, deadline, encode, outer, ready, ready_frame,
};
use crate::protocol::OUTER_RESET;
use crate::protocol::v2::Frame;

/// Returns the acknowledgement of a request: `STOPPED` for a stop, and an empty `READY` otherwise.
fn acknowledged(kind: u8, request_id: u64) -> Vec<u8> {
    if kind == STOP {
        encode(request_id, Frame::Stopped)
    } else {
        ready_frame(request_id, &[])
    }
}

#[test]
fn an_agent_pings_maps_and_stops_through_the_guest_agent() {
    let (session, requests) = attached_recording(acknowledged);
    let mut agent = Agent::from_session(session);
    let maps = [HostMap {
        source: "0".to_owned(),
        target: "/work".to_owned(),
        read_only: true,
    }];
    agent.ping(deadline()).unwrap();
    agent.map_host_paths(&maps, deadline()).unwrap();
    agent.stop(deadline()).unwrap();
    let requests = requests.lock().unwrap();
    let kinds: Vec<u8> = requests.iter().map(|(kind, _)| *kind).collect();
    assert_eq!(kinds, [PING, MAPS, STOP]);
    // A `MAPS` payload starts with the index of its first entry and the count of its entries.
    assert_eq!(requests[1].1[..8], [0, 0, 0, 0, 1, 0, 0, 0]);
}

#[test]
fn the_connection_returns_where_the_agent_left_the_stream() {
    let (session, requests) = attached_recording(acknowledged);
    let mut agent = Agent::from_session(session);
    agent.ping(deadline()).unwrap();
    let mut connection = agent.into_connection();
    connection
        .send(&encode(7, Frame::Ping), Some(deadline()))
        .unwrap();
    let reply = connection.receive(Some(deadline())).unwrap();
    assert_eq!(reply, ready_frame(7, &[]));
    Agent::new(connection).ping(deadline()).unwrap();
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[test]
fn failures_end_the_agent_and_the_loss_of_the_session_is_told_apart() {
    let (session, wire) = ready();
    wire.close();
    let mut agent = Agent::from_session(session);
    let error = agent.ping(deadline()).unwrap_err();
    assert_eq!(error.kind(), AgentErrorKind::Closed);
    assert!(error.is_lost());
    let error = agent.ping(deadline()).unwrap_err();
    assert_eq!(error.kind(), AgentErrorKind::Ended);
    assert!(!error.is_lost());
    assert_eq!(
        agent.stop(deadline()).unwrap_err().kind(),
        AgentErrorKind::Ended
    );
    assert_eq!(
        agent.map_host_paths(&[], deadline()).unwrap_err().kind(),
        AgentErrorKind::Ended
    );

    let (session, wire) = ready();
    wire.supply(&[outer(OUTER_RESET, 2, 1, &[])]);
    let mut agent = Agent::from_session(session);
    let error = agent.ping(deadline()).unwrap_err();
    assert_eq!(error.kind(), AgentErrorKind::Reset);
    assert!(error.is_lost());
    assert_eq!(
        agent.map_host_paths(&[], deadline()).unwrap_err().kind(),
        AgentErrorKind::Ended
    );

    let (session, _wire) = ready();
    let error = Agent::from_session(session)
        .ping(Instant::now())
        .unwrap_err();
    assert_eq!(error.kind(), AgentErrorKind::TimedOut);
    assert!(!error.is_lost());

    let (session, _requests) = attached_recording(|_, id| encode(id, Frame::Busy));
    let error = Agent::from_session(session).ping(deadline()).unwrap_err();
    assert_eq!(error.kind(), AgentErrorKind::Protocol);
    assert!(!error.is_lost());
    assert_eq!(
        error.to_string(),
        "the guest agent did not acknowledge readiness"
    );
}

#[test]
fn the_ready_of_a_restored_clone_is_refused_and_leaves_the_stream_usable() {
    // A restored clone's READY reports its restore, which an agent does not interpret, and which a
    // ping that took the READY for a plain acknowledgement would discard.
    fn restored(kind: u8, request_id: u64) -> Vec<u8> {
        if kind == STOP {
            encode(request_id, Frame::Stopped)
        } else {
            ready_frame(request_id, b"report")
        }
    }
    let (session, requests) = attached_recording(restored);
    let mut agent = Agent::from_session(session);
    let error = agent.ping(deadline()).unwrap_err();
    assert_eq!(error.kind(), AgentErrorKind::Protocol);
    assert!(!error.is_lost());
    assert_eq!(
        error.to_string(),
        "the guest agent did not acknowledge readiness"
    );
    agent.stop(deadline()).unwrap();
    let kinds: Vec<u8> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|(kind, _)| *kind)
        .collect();
    assert_eq!(kinds, [PING, STOP]);
}

#[test]
fn a_table_that_the_protocol_cannot_carry_sends_nothing_and_leaves_the_agent_usable() {
    let (session, requests) = attached_recording(acknowledged);
    let mut agent = Agent::from_session(session);
    let error = agent.map_host_paths(&[], deadline()).unwrap_err();
    assert_eq!(error.kind(), AgentErrorKind::InvalidRequest);
    assert!(requests.lock().unwrap().is_empty());
    agent.ping(deadline()).unwrap();
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(
        Error::from(error).kind(),
        ErrorKind::Unsupported,
        "a request that NVX cannot represent is unsupported"
    );
}

#[test]
fn an_agent_may_move_to_the_thread_that_blocks_on_it() {
    fn is_send<T: Send>() {}
    is_send::<Agent>();
}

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
