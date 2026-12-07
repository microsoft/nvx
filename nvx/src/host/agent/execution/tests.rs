use std::time::Duration;

use super::*;
use crate::host::agent::Workload;
use crate::host::session::tests::{
    EXEC, PING, Requests, deadline, encode, outer, ready, ready_frame, responding,
};
use crate::protocol::OUTER_DATA;
use crate::protocol::v2::Frame;
use crate::{Error, ErrorKind};

/// Returns the kinds of the requests that the guest agent received.
fn kinds(requests: &Requests) -> Vec<u8> {
    let requests = requests.lock().unwrap();
    requests.iter().map(|(kind, _)| *kind).collect()
}

#[test]
fn an_execution_streams_its_events_until_the_exit_and_then_refuses_calls() {
    let (session, requests) = responding(Box::new(|kind, id| match kind {
        EXEC => vec![
            encode(id, Frame::Stdout(b"hi")),
            encode(id, Frame::Stderr(b"warn")),
            encode(
                id,
                Frame::Exit {
                    status: 3,
                    outcome: v2::Outcome::Exit,
                },
            ),
        ],
        _ => vec![ready_frame(id, &[])],
    }));
    let mut agent = Agent::from_session(session);
    let workload = Workload::new(["/bin/echo", "hi"]);
    let mut execution = agent.exec(&workload, deadline()).unwrap();
    let events: Vec<_> = (0..3)
        .map(|_| execution.next_event(Some(deadline())).unwrap())
        .collect();
    assert_eq!(
        events,
        [
            ExecEvent::Stdout(b"hi".to_vec()),
            ExecEvent::Stderr(b"warn".to_vec()),
            ExecEvent::Exit {
                outcome: Outcome::Exit,
                status: 3
            },
        ]
    );
    let error = execution.next_event(Some(deadline())).unwrap_err();
    assert_eq!(error.kind(), AgentErrorKind::Finished);
    assert_eq!(Error::from(error).kind(), ErrorKind::Unsupported);
    // The agent serves the next request once the execution ended.
    agent.ping(deadline()).unwrap();
    assert_eq!(kinds(&requests), [EXEC, PING]);
    assert_eq!(requests.lock().unwrap()[0].1, workload.encode().unwrap());
}

#[test]
fn every_outcome_and_a_rejection_end_the_execution() {
    for (outcome, expected) in [
        (v2::Outcome::Exit, Outcome::Exit),
        (v2::Outcome::Signal, Outcome::Signal),
        (v2::Outcome::Timeout, Outcome::Timeout),
        (v2::Outcome::Cancelled, Outcome::Cancelled),
        (v2::Outcome::Failed, Outcome::Failed),
    ] {
        let (session, _) = responding(Box::new(move |_, id| {
            vec![encode(id, Frame::Exit { status: 9, outcome })]
        }));
        let mut agent = Agent::from_session(session);
        let mut execution = agent
            .exec(&Workload::new(["/bin/true"]), deadline())
            .unwrap();
        assert_eq!(
            execution.next_event(Some(deadline())).unwrap(),
            ExecEvent::Exit {
                outcome: expected,
                status: 9
            }
        );
    }
    let (session, _) = responding(Box::new(|_, id| {
        vec![encode(
            id,
            Frame::Error {
                status: 2,
                category: b"cwd-failed",
            },
        )]
    }));
    let mut agent = Agent::from_session(session);
    let mut execution = agent
        .exec(&Workload::new(["/bin/pwd"]), deadline())
        .unwrap();
    assert_eq!(
        execution.next_event(Some(deadline())).unwrap(),
        ExecEvent::Rejected {
            status: 2,
            category: "cwd-failed".to_owned()
        }
    );
    let error = execution.next_event(Some(deadline())).unwrap_err();
    assert_eq!(error.kind(), AgentErrorKind::Finished);
}

#[test]
fn a_workload_that_cannot_be_encoded_sends_nothing_and_leaves_the_agent_usable() {
    let (session, requests) = responding(Box::new(|_, id| vec![ready_frame(id, &[])]));
    let mut agent = Agent::from_session(session);
    let error = agent
        .exec(&Workload::new(Vec::<String>::new()), deadline())
        .unwrap_err();
    assert_eq!(error.kind(), AgentErrorKind::InvalidRequest);
    assert!(requests.lock().unwrap().is_empty());
    agent.ping(deadline()).unwrap();
}

#[test]
fn an_ended_agent_refuses_a_workload_before_validating_it() {
    let (session, wire) = ready();
    wire.close();
    let mut agent = Agent::from_session(session);
    assert_eq!(
        agent.ping(deadline()).unwrap_err().kind(),
        AgentErrorKind::Closed
    );
    let error = agent
        .exec(&Workload::new(Vec::<String>::new()), deadline())
        .unwrap_err();
    assert_eq!(error.kind(), AgentErrorKind::Ended);
}

#[test]
fn a_poll_that_times_out_leaves_the_execution_running() {
    let (session, wire) = ready();
    let mut agent = Agent::from_session(session);
    let mut execution = agent
        .exec(&Workload::new(["/bin/cat"]), deadline())
        .unwrap();
    let soon = Instant::now() + Duration::from_millis(10);
    let error = execution.next_event(Some(soon)).unwrap_err();
    assert_eq!(error.kind(), AgentErrorKind::TimedOut);
    let frame = encode(execution.request_id, Frame::Stdout(b"late"));
    wire.supply(&[outer(OUTER_DATA, 1, 1, &frame)]);
    assert_eq!(
        execution.next_event(Some(deadline())).unwrap(),
        ExecEvent::Stdout(b"late".to_vec())
    );
}
