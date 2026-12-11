//! The execution of a workload that the guest agent runs, with its events, its standard input,
//! and its cancellation.

use std::fmt;
use std::time::{Duration, Instant};

use super::{Abandoned, Agent, AgentError, AgentErrorKind};
use crate::host::session::ExecEvent as SessionEvent;
use crate::protocol::v2;

/// How long dropping an execution waits to send its cancellation.
const ABANDON_BUDGET: Duration = Duration::from_millis(250);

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
    /// The execution's memory cgroup recorded an out-of-memory kill; its status is 137.
    OutOfMemory,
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
            v2::Outcome::OutOfMemory => Self::OutOfMemory,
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
    /// The guest agent wrote this many more bytes of the standard input that
    /// [`Execution::send_stdin`] took into the workload's, which makes room for as many.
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

/// The workload that an [`Agent`] asked the guest agent to run: its events, its standard input,
/// and its cancellation.
///
/// An execution holds its agent, so one runs at a time, as the guest agent does. It ends with
/// the event that reports how the workload ended: [`ExecEvent::Exit`], or [`ExecEvent::Rejected`]
/// when the guest agent refused to run it. Afterward, only [`cancel`](Self::cancel), which does
/// nothing, succeeds; every other call fails with [`AgentErrorKind::Finished`].
///
/// Dropping an execution that has not ended abandons it: the drop asks the guest agent, within
/// 250 milliseconds, to cancel the workload, and the agent's next call that needs the guest agent
/// idle, which [`Agent::stop`] does not, discards the abandoned execution's remaining events,
/// within its deadline, before it sends anything.
///
/// A cancellation that the drop cannot send in that time, because a full stream holds it up,
/// ends the agent, as any write that times out does: the record may be half sent, so the stream
/// cannot carry another. The agent's next call, [`Agent::stop`] included, then fails with
/// [`AgentErrorKind::Ended`]. The guest agent kills a workload whose session it loses, and the
/// VM's stop ends the workload otherwise.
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
    /// Whether a cancellation went out.
    cancelled: bool,
    /// Whether the standard input ended.
    stdin_closed: bool,
}

impl<'a> Execution<'a> {
    /// Returns the execution that `request_id` names, which `agent` started.
    pub(super) fn new(agent: &'a mut Agent, request_id: u64) -> Self {
        Self {
            agent,
            request_id,
            finished: false,
            cancelled: false,
            stdin_closed: false,
        }
    }

    /// Waits until `deadline`, or without a time limit for `None`, for the next event.
    ///
    /// A deadline that has passed times out without receiving, so a poll passes one slightly
    /// ahead. A timeout leaves the execution running, and the next call receives what arrives
    /// later; a program that sends standard input polls this way between its sends.
    pub fn next_event(&mut self, deadline: Option<Instant>) -> Result<ExecEvent, AgentError> {
        self.running()?;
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

    /// Sends the next bytes of `data` as standard input of the workload, and returns how many it
    /// took, none while the guest agent has not acknowledged 64 KiB of the standard input that
    /// the program sent.
    ///
    /// A call takes at most what one request carries, so a program sends what remains with the
    /// next call. When it takes nothing, the program waits for an
    /// [`ExecEvent::StdinAcknowledged`], which [`next_event`](Self::next_event) returns, before
    /// it tries again. It fails with [`AgentErrorKind::InvalidRequest`] once the standard input
    /// ended.
    pub fn send_stdin(&mut self, data: &[u8], deadline: Instant) -> Result<usize, AgentError> {
        self.running()?;
        if self.stdin_closed {
            return Err(AgentError::invalid_request(
                "the standard input of the execution ended",
            ));
        }
        let request_id = self.request_id;
        self.agent.call(|session| {
            session
                .send_stdin(request_id, data, deadline)
                .map_err(Into::into)
        })
    }

    /// Ends the standard input of the workload after the bytes that the program sent. Ending it
    /// again does nothing.
    pub fn close_stdin(&mut self, deadline: Instant) -> Result<(), AgentError> {
        self.running()?;
        if !self.stdin_closed {
            let request_id = self.request_id;
            self.agent.call(|session| {
                session
                    .close_stdin(request_id, deadline)
                    .map_err(Into::into)
            })?;
            self.stdin_closed = true;
        }
        Ok(())
    }

    /// Asks the guest agent to end the workload.
    ///
    /// The execution goes on until its [`ExecEvent::Exit`], which reports [`Outcome::Cancelled`]
    /// when the request arrived before the workload ended on its own. A cancellation after the
    /// end of the execution does nothing.
    pub fn cancel(&mut self, deadline: Instant) -> Result<(), AgentError> {
        if self.finished {
            return Ok(());
        }
        let request_id = self.request_id;
        self.agent.call(|session| {
            session
                .cancel_exec(request_id, deadline)
                .map_err(Into::into)
        })?;
        self.cancelled = true;
        Ok(())
    }

    /// Fails unless the execution runs.
    fn running(&self) -> Result<(), AgentError> {
        if self.finished {
            return Err(AgentError::new(
                AgentErrorKind::Finished,
                "the execution already ended",
            ));
        }
        Ok(())
    }
}

impl Drop for Execution<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let request_id = self.request_id;
        let cancel_sent = self.cancelled
            || self
                .agent
                .session
                .cancel_exec(request_id, Instant::now() + ABANDON_BUDGET)
                .is_ok();
        self.agent.abandoned = Some(Abandoned {
            request_id,
            cancel_sent,
        });
    }
}

impl fmt::Debug for Execution<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Execution").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
