//! The execution of a workload that the guest agent runs, with its events.

use std::fmt;
use std::time::Instant;

use super::{Agent, AgentError, AgentErrorKind};
use crate::host::session::ExecEvent as SessionEvent;
use crate::protocol::v2;

/// How a workload ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Outcome {
    /// The workload exited; its status is the exit status.
    Exit,
    /// A signal ended the workload; its status is 128 plus the signal number.
    Signal,
    /// The workload's timeout elapsed, and the guest agent killed it.
    Timeout,
    /// A cancellation ended the workload.
    Cancelled,
    /// The guest agent could not supervise the workload.
    Failed,
}

impl From<v2::Outcome> for Outcome {
    fn from(outcome: v2::Outcome) -> Self {
        match outcome {
            v2::Outcome::Exit => Self::Exit,
            v2::Outcome::Signal => Self::Signal,
            v2::Outcome::Timeout => Self::Timeout,
            v2::Outcome::Cancelled => Self::Cancelled,
            v2::Outcome::Failed => Self::Failed,
        }
    }
}

/// An event of a running [`Execution`].
///
/// [`Exit`](Self::Exit) and [`Rejected`](Self::Rejected) end the execution, and no event follows.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExecEvent {
    /// A chunk of the workload's standard output.
    Stdout(Vec<u8>),
    /// A chunk of the workload's standard error.
    Stderr(Vec<u8>),
    /// The guest agent wrote this many more bytes of standard input into the workload's.
    StdinAcknowledged(u32),
    /// The workload ended.
    Exit {
        /// How it ended.
        outcome: Outcome,
        /// Its exit status, 128 plus the signal number for [`Outcome::Signal`].
        status: i32,
    },
    /// The guest agent refused the workload, and nothing of it runs any longer.
    Rejected {
        /// The guest's error number.
        status: i32,
        /// The error category, such as `launch-failed`, truncated to 64 characters.
        category: String,
    },
}

/// The workload that an [`Agent`] asked the guest agent to run, and its events.
///
/// An execution holds its agent, so one runs at a time, as the guest agent does. It ends with
/// the event that reports how the workload ended: [`ExecEvent::Exit`], or [`ExecEvent::Rejected`]
/// when the guest agent refused to run it. Afterward, [`next_event`](Self::next_event) fails with
/// [`AgentErrorKind::Finished`].
///
/// A program reads an execution to its end. Dropping one before its end leaves the workload
/// running and its events unread, which the agent's next call fails on as an answer to another
/// request.
///
/// A failure other than a timeout of [`next_event`](Self::next_event) leaves the agent to be
/// treated as ended, as [`Agent`] describes.
pub struct Execution<'a> {
    /// The agent that runs the execution.
    agent: &'a mut Agent,
    /// The request ID that the execution's frames carry.
    request_id: u64,
    /// Whether the guest agent reported the end of the execution.
    finished: bool,
}

impl<'a> Execution<'a> {
    /// Returns the execution that `request_id` names, which `agent` started.
    pub(super) fn new(agent: &'a mut Agent, request_id: u64) -> Self {
        Self {
            agent,
            request_id,
            finished: false,
        }
    }

    /// Waits until `deadline`, or without a time limit for `None`, for the next event.
    ///
    /// A deadline that has passed times out without receiving, so a poll passes one slightly
    /// ahead. A timeout leaves the execution running, and the next call receives what arrives
    /// later.
    pub fn next_event(&mut self, deadline: Option<Instant>) -> Result<ExecEvent, AgentError> {
        if self.finished {
            return Err(AgentError::new(
                AgentErrorKind::Finished,
                "the execution already ended",
            ));
        }
        let request_id = self.request_id;
        let event = self.agent.call(|session| {
            session
                .next_exec_event(request_id, deadline)
                .map_err(Into::into)
        })?;
        Ok(match event {
            SessionEvent::Stdout(data) => ExecEvent::Stdout(data),
            SessionEvent::Stderr(data) => ExecEvent::Stderr(data),
            SessionEvent::Acknowledged(count) => ExecEvent::StdinAcknowledged(count),
            SessionEvent::Exit { category, status } => {
                self.finished = true;
                ExecEvent::Exit {
                    outcome: category.into(),
                    status,
                }
            }
            SessionEvent::Rejected { status, category } => {
                self.finished = true;
                ExecEvent::Rejected { status, category }
            }
        })
    }
}

impl fmt::Debug for Execution<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Execution").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
