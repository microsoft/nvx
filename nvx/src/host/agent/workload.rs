//! The workload that an [`Agent`](super::Agent) asks the guest agent to run.

use std::time::Duration;

use super::{AgentError, ResourceLimits};
use crate::protocol::{self, WorkloadEnvironment};

/// The environment that the guest agent gives a workload.
///
/// A variable is a name and a value. A name is not empty, has no `=`, and is unique among the
/// variables, and a name, a value, and the `=` between them together fill at most 4096 bytes,
/// without NUL bytes. At most 256 variables fit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Environment {
    /// The guest's default environment.
    #[default]
    Default,
    /// Exactly these variables; an empty list is an empty environment.
    Replaced(Vec<(String, String)>),
    /// These variables over the guest's default environment, each replacing the default variable
    /// of the same name.
    Layered(Vec<(String, String)>),
}

/// A workload for the guest agent to run: a program with its arguments, and where and how it runs.
///
/// A workload is a value that [`validate`](Self::validate) checks against what the guest agent
/// accepts, and that starts as [`Workload::new`] returns it, with the guest agent's defaults:
///
/// ```
/// use std::time::Duration;
///
/// use nvx::host::agent::{Environment, Workload};
///
/// let mut workload = Workload::new(["/bin/sh", "-c", "echo out; echo err >&2; exit 3"]);
/// workload.cwd = Some("/tmp".to_owned());
/// workload.environment = Environment::Layered(vec![("LANG".to_owned(), "C".to_owned())]);
/// workload.timeout = Some(Duration::from_secs(60));
/// workload.validate()?;
/// # Ok::<(), nvx::host::agent::AgentError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Workload {
    /// The program, an absolute guest path, followed by its arguments. At most 64 fit, each of 1
    /// to 4096 bytes without NUL bytes.
    pub argv: Vec<String>,
    /// The absolute guest directory, of at most 4096 bytes without NUL bytes, that the guest
    /// agent enters before it starts the program; `None` selects `/`.
    pub cwd: Option<String>,
    /// The program's environment.
    pub environment: Environment,
    /// How long the program may run before the guest agent ends it, from 1 millisecond to
    /// [`u32::MAX`] milliseconds, a shorter time rounded up to a whole millisecond; `None` lets it
    /// run without limit.
    pub timeout: Option<Duration>,
    /// Run as PID 1 in new PID, UTS, and mount namespaces with a private `/proc`. The guest
    /// root and initial hostname are unchanged. Isolation is off by default; when requested,
    /// the guest never falls back to a plain launch.
    pub isolate: bool,
    /// Per-execution memory and task limits; absent by default. A guest unable to enforce a
    /// requested limit refuses the execution.
    pub limits: ResourceLimits,
}

impl Workload {
    /// Returns the workload that runs `argv`, the program followed by its arguments, from `/`,
    /// in the guest's default environment and namespaces and without a timeout.
    pub fn new<I, S>(argv: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            argv: argv.into_iter().map(Into::into).collect(),
            cwd: None,
            environment: Environment::Default,
            timeout: None,
            isolate: false,
            limits: ResourceLimits::default(),
        }
    }

    /// Checks that the guest agent accepts the workload, which a call to run it checks as well.
    ///
    /// # Errors
    ///
    /// Fails with [`AgentErrorKind::InvalidRequest`](super::AgentErrorKind::InvalidRequest) when
    /// a field is outside the bounds that its documentation states, or the encoded request
    /// exceeds the size that the control protocol carries.
    pub fn validate(&self) -> Result<(), AgentError> {
        self.encode().map(drop)
    }

    /// Returns the payload of the request that runs the workload.
    pub(crate) fn encode(&self) -> Result<Vec<u8>, AgentError> {
        let timeout_ms = timeout_ms(self.timeout)?;
        let entries;
        let environment = match &self.environment {
            Environment::Default => WorkloadEnvironment::Default,
            Environment::Replaced(variables) => {
                entries = wire_entries(variables)?;
                WorkloadEnvironment::Replaced(&entries)
            }
            Environment::Layered(variables) => {
                entries = wire_entries(variables)?;
                WorkloadEnvironment::Layered(&entries)
            }
        };
        protocol::encode_exec_payload(&protocol::Workload {
            argv: self.argv.clone(),
            timeout_ms,
            cwd: self.cwd.as_deref(),
            environment,
            isolate: self.isolate,
            limits: self.limits,
        })
        .map_err(|error| AgentError::invalid_request(error.into_message()))
    }
}

/// Returns the protocol's timeout for `timeout`: zero, which disables it, for `None`.
fn timeout_ms(timeout: Option<Duration>) -> Result<u32, AgentError> {
    let Some(timeout) = timeout else {
        return Ok(0);
    };
    let milliseconds = u32::try_from(timeout.as_nanos().div_ceil(1_000_000)).ok();
    match milliseconds {
        Some(0) => Err(AgentError::invalid_request(
            "exec timeout must not be zero; use no timeout to run without limit",
        )),
        Some(milliseconds) => Ok(milliseconds),
        None => Err(AgentError::invalid_request(format!(
            "exec timeout must not exceed {} milliseconds",
            u32::MAX
        ))),
    }
}

/// Returns the `NAME=VALUE` entries of `variables`, which the protocol carries.
fn wire_entries(variables: &[(String, String)]) -> Result<Vec<String>, AgentError> {
    variables
        .iter()
        .map(|(name, value)| {
            if name.is_empty() || name.contains('=') {
                return Err(AgentError::invalid_request(format!(
                    "exec environment names must not be empty or contain '=', but got {name:?}"
                )));
            }
            Ok(format!("{name}={value}"))
        })
        .collect()
}

#[cfg(test)]
mod tests;
