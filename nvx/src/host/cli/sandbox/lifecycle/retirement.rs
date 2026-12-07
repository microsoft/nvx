//! D16 waits verify exit without finishing a capture or retiring another STATE's files.

use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::super::state::Source;
#[cfg(target_os = "linux")]
use super::stop::{StopOutcome, exit_after_grace, retirement_grace, wait_for_exit};
use crate::ErrorCode;
#[cfg(target_os = "linux")]
use crate::host::cli::check_interrupt;
use crate::host::cli::deadline::Deadline;
#[cfg(target_os = "linux")]
use crate::host::cli::deadline::RETRY_INTERVAL;
use crate::host::cli::snapshots::Store;
#[cfg(target_os = "linux")]
use crate::host::cli::store::StateDir;
use crate::host::cli::store::{LockedState, RetiringProducer};
use crate::host::cli::{Exit, Result};
#[cfg(target_os = "linux")]
use crate::host::process::WaitMethod;
use crate::host::process::{Opened, Process, ProcessRef};
use crate::host::snapshot::{DESCRIPTION_FILE, StoredSnapshot, WorkloadArtifactId};
#[cfg(target_os = "linux")]
use crate::host::vm::VmDir;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::host::cli) struct ProducerHint {
    pub(in crate::host::cli) state_dir: PathBuf,
    pub(in crate::host::cli) process: ProcessRef,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::host::cli) struct RestoreGate {
    hint: ProducerHint,
    artifact_id: WorkloadArtifactId,
}

#[derive(Debug)]
pub(in crate::host::cli::sandbox) struct Retired {
    pub(in crate::host::cli::sandbox) forced: bool,
}

impl Retired {
    pub(in crate::host::cli::sandbox) fn warn_if_forced(&self) {
        if self.forced {
            crate::host::cli::output::print_stderr(
                "warning: the durable capture's producer was forcibly retired",
            );
        }
    }
}

fn indeterminate(error: impl std::fmt::Display) -> Exit {
    Exit::error(
        ErrorCode::VmmIndeterminate,
        format!("capture producer retirement is unproved: {error}"),
    )
}

fn wait_error(error: Exit) -> Exit {
    if matches!(error, Exit::Interrupted) || error.code() == Some(ErrorCode::VmmIndeterminate) {
        error
    } else {
        indeterminate(error)
    }
}

pub(in crate::host::cli::sandbox) fn refuse(state: &LockedState) -> Result {
    if state.retiring_producer().map_err(wait_error)?.is_some() {
        return Err(Exit::error(
            ErrorCode::SandboxExited,
            "the captured sandbox's producer is retiring; exec is unavailable",
        ));
    }
    Ok(())
}

pub(in crate::host::cli::sandbox) fn wait_pending(
    state: &LockedState,
    deadline: Deadline,
) -> Result<Option<Retired>> {
    let Some(producer) = state.retiring_producer().map_err(wait_error)? else {
        return Ok(None);
    };
    wait(state, &producer, deadline).map(Some)
}

/// A checkpoint runs this before destination reconciliation, with no name lock held.
pub(in crate::host::cli::sandbox) fn before_reconcile(state: &Path, deadline: Deadline) -> Result {
    #[cfg(target_os = "linux")]
    {
        let state = match StateDir::open(state) {
            Ok(state) => state,
            Err(error) if error.code() == Some(ErrorCode::NotFound) => return Ok(()),
            Err(error) => return Err(error),
        };
        if !state.may_be_retiring().map_err(indeterminate)? {
            return Ok(());
        }
        loop {
            match state.inspect_lock() {
                Ok(locked) => return wait_pending(&locked, deadline).map(drop),
                Err(error) if error.code() == Some(ErrorCode::SandboxBusy) => {
                    if !deadline.pause(RETRY_INTERVAL)? {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (state, deadline);
        Ok(())
    }
}

fn wait(state: &LockedState, producer: &RetiringProducer, deadline: Deadline) -> Result<Retired> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (state, producer, deadline);
        Err(indeterminate(
            "asynchronous retirement requires Linux pidfds",
        ))
    }
    #[cfg(target_os = "linux")]
    {
        if state.retiring_producer().map_err(wait_error)?.as_ref() != Some(producer) {
            return Err(indeterminate("the recorded producer changed"));
        }
        let plan = state
            .capture_plan()
            .map_err(indeterminate)?
            .ok_or_else(|| indeterminate("the capture plan is missing"))?;
        let mut forced = false;
        if let Opened::Running(process) = Process::open(&producer.process).map_err(indeterminate)? {
            if process.wait_method() != WaitMethod::Event {
                return Err(indeterminate("no pidfd is available"));
            }
            let saved = state
                .runtime()
                .map_err(indeterminate)?
                .ok_or_else(|| indeterminate("the live producer has no runtime record"))?;
            if plan
                .check_held_producer(state, &saved, &process)
                .map_err(indeterminate)?
            {
                let grace = remaining_grace(
                    plan.context.capture.memory.boot,
                    producer.a_raw_mono_ns,
                    crate::host::cli::store::capture_monotonic_ns().map_err(indeterminate)?,
                )?;
                let outputs = VmDir::open(state.dir())
                    .and_then(|dir| dir.outputs(false))
                    .map_err(indeterminate)?;
                let (outcome, _) =
                    exit_after_grace(&process, &outputs, grace, deadline).map_err(wait_error)?;
                forced = outcome == StopOutcome::Forced;
            } else if !wait_for_exit(&process, deadline).map_err(wait_error)? {
                return Err(indeterminate(
                    "the live producer's log is uninspectable; no signal was sent",
                ));
            }
        }
        loop {
            check_interrupt()?;
            match plan.prove_exit(state) {
                Ok(()) => return Ok(Retired { forced }),
                Err(error) if error.kind() == crate::ErrorKind::StillRunning => {
                    if !deadline.pause(RETRY_INTERVAL)? {
                        return Err(indeterminate(error));
                    }
                }
                Err(error) => return Err(indeterminate(error)),
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn remaining_grace(memory_mib: u64, a_raw_mono_ns: u64, now_mono_ns: u64) -> Result<Duration> {
    if a_raw_mono_ns > now_mono_ns {
        return Err(indeterminate(
            "the acknowledgement is ahead of CLOCK_MONOTONIC",
        ));
    }
    let elapsed = Duration::from_nanos(now_mono_ns - a_raw_mono_ns);
    Ok(retirement_grace(memory_mib).saturating_sub(elapsed))
}

/// Loads the hint under the name lock, but releases it before touching producer STATE.
pub(in crate::host::cli::sandbox) fn gate_source(
    source: &Source,
    deadline: Deadline,
) -> Result<Option<RestoreGate>> {
    let metadata = Store::open(&source.store)?
        .lock(&source.snapshot, deadline)?
        .inspect()?;
    source.check_stored(&metadata)?;
    gate_snapshot(&metadata, deadline)
}

pub(in crate::host::cli::sandbox) fn gate_snapshot(
    snapshot: &StoredSnapshot,
    deadline: Deadline,
) -> Result<Option<RestoreGate>> {
    let Some(gate) = read_hint(snapshot)? else {
        return Ok(None);
    };
    if exited(&gate.hint.process)? {
        return Ok(Some(gate));
    }
    #[cfg(target_os = "linux")]
    {
        loop {
            check_interrupt()?;
            let checked =
                StateDir::open(&gate.hint.state_dir).and_then(|state| state.inspect_lock());
            match checked {
                Ok(locked) => {
                    let checked = (|| {
                        let producer = locked
                            .retiring_producer()
                            .map_err(wait_error)?
                            .ok_or_else(|| indeterminate("the hinted STATE is not retiring"))?;
                        if producer.process != gate.hint.process
                            || producer.artifact_id != gate.artifact_id
                        {
                            return Err(indeterminate("the successor and producer do not match"));
                        }
                        Ok(producer)
                    })();
                    let producer = match checked {
                        Ok(producer) => producer,
                        Err(error) if !exited(&gate.hint.process)? => return Err(error),
                        Err(_) => return Ok(Some(gate)),
                    };
                    wait(&locked, &producer, deadline)?.warn_if_forced();
                    return Ok(Some(gate));
                }
                Err(error) => {
                    if exited(&gate.hint.process)? {
                        return Ok(Some(gate));
                    }
                    if error.code() != Some(ErrorCode::SandboxBusy)
                        || !deadline.pause(RETRY_INTERVAL)?
                    {
                        return Err(indeterminate(error));
                    }
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    Err(indeterminate(
        "a live retirement hint requires Linux pidfds",
    ))
}

/// Under target STATE/name locks, recheck rather than wait or acquire another STATE.
pub(in crate::host::cli::sandbox) fn revalidate(
    snapshot: &StoredSnapshot,
    checked: Option<&RestoreGate>,
) -> Result {
    let current = read_hint(snapshot)?;
    if checked.is_some() && current.as_ref() != checked {
        return Err(indeterminate(
            "the successor changed after its retirement gate",
        ));
    }
    if let Some(current) = current
        && !exited(&current.hint.process)?
    {
        return Err(indeterminate(
            "the successor now names a live producer; retry before taking target STATE",
        ));
    }
    Ok(())
}

fn exited(process: &ProcessRef) -> Result<bool> {
    Process::open(process)
        .map(|opened| matches!(opened, Opened::Exited(_)))
        .map_err(indeterminate)
}

fn read_hint(snapshot: &StoredSnapshot) -> Result<Option<RestoreGate>> {
    let path = snapshot.dir.join(DESCRIPTION_FILE);
    let bytes = crate::host::platform::open_regular(&path)
        .and_then(|file| {
            crate::host::platform::read_at_most(file, 1024 * 1024, "snapshot description")
        })
        .map_err(Exit::from_os_error)?;
    // The existing informational description has no required JSON schema.
    let Ok(description) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Ok(None);
    };
    let Some(value) = description.get("retiring_producer") else {
        return Ok(None);
    };
    let hint: ProducerHint = serde_json::from_value(value.clone()).map_err(indeterminate)?;
    if !hint.state_dir.is_absolute() {
        return Err(indeterminate("the producer STATE hint is not absolute"));
    }
    let artifact_id = snapshot
        .key()
        .workload()
        .ok_or_else(|| indeterminate("a retirement hint needs a workload artifact"))?
        .artifact_id;
    Ok(Some(RestoreGate { hint, artifact_id }))
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
