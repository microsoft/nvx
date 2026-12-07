//! Stopping a managed sandbox and removing a stopped sandbox's state.

use std::fs;
use std::time::{Duration, Instant};

use super::directory::prepare_state_directory;
use super::outcome::read_openvmm_outcome;
use super::{CONFIG_NAME, Found, Running, connect, differing_parts, found_vm, running};
use crate::ErrorCode;
use crate::host::cli::deadline::{Deadline, RETRY_INTERVAL};
use crate::host::cli::sandbox::lock::LifecycleLock;
use crate::host::cli::sandbox::state::{Config, read_config};
use crate::host::cli::sandbox::{Artifacts, error_with_cause};
use crate::host::cli::snapshots::Store;
use crate::host::cli::store::StateFile;
use crate::host::cli::{Exit, Result, check_interrupt, output};
use crate::host::process::Process;
use crate::host::runtime::IdentityPart;
use crate::host::snapshot::OPENVMM_DIR;
use crate::host::vm::{self, SavedVm, VmDir, VmOutputs};

/// How the stop of a sandbox's OpenVMM ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StopOutcome {
    /// OpenVMM exited without a forced termination: by the end of its graceful stop, or before
    /// a termination began.
    Graceful,
    /// A forced termination through OpenVMM's verified process ended it within its bound.
    Forced,
    /// OpenVMM still runs: it did not exit within the bound of its stop or termination.
    TimedOut,
}

/// Stops a running sandbox, and checks the outcome report that its OpenVMM wrote, unless another
/// runtime identity than the artifacts' started the VM.
///
/// A STOP acknowledgement is not exit proof. After its grace period the stop forces only the
/// verified process; an indeterminate exit retains the runtime record.
///
/// A VM of another runtime identity may speak other contracts, so the stop asks it nothing: it
/// ends the VM as [`terminate_mismatched`] does.
pub(crate) fn stop(state_path: &str, artifacts: &Artifacts<'_>, timeout: f64) -> Result {
    let deadline = Deadline::after(timeout);
    let state_dir = prepare_state_directory(state_path)?;
    let mut lock = LifecycleLock::acquire(&state_dir, timeout, false)?;
    if lock.finish_retirement(deadline)? {
        return Ok(());
    }
    let Running { saved, process } = match found_vm(&mut lock, artifacts)? {
        Found::Mismatched(saved, process, differences) => {
            return terminate_mismatched(&mut lock, &saved, &process, &differences, deadline);
        }
        found => running(&state_dir, found)?,
    };
    let memory_mib = lock
        .locked()
        .capture_plan()
        .map_err(error_with_cause)?
        .map(|plan| plan.context.capture.memory.boot)
        .or_else(|| {
            read_config(&state_dir.join(CONFIG_NAME))
                .ok()
                .and_then(|config| config.get("memory_mib").and_then(serde_json::Value::as_u64))
        })
        .unwrap_or(0);
    let grace = Deadline::at(deadline.slice_end(retirement_grace(memory_mib)));
    let requested = connect(
        &saved,
        artifacts,
        grace.remaining().unwrap_or_default().as_secs_f64(),
    )
    .and_then(|mut session| {
        // A grace that never passes leaves the guest's own stop unbounded too.
        session.stop(
            grace
                .remaining()
                .map_or(f64::INFINITY, |left| left.as_secs_f64()),
        )
    });
    if matches!(requested, Err(Exit::Interrupted)) {
        return requested;
    }
    let outputs = saved_outputs(&saved);
    let (outcome, stopped) = exit_after_grace(
        &process,
        &outputs,
        grace.remaining().unwrap_or_default(),
        deadline,
    )?;
    lock.clear_runtime()?;
    if let Err(error) = requested {
        output::print_stderr(&format!("warning: managed guest shutdown failed: {error}"));
    }
    if outcome == StopOutcome::Forced {
        output::print_stderr("warning: OpenVMM was forcibly terminated after managed stop");
    }
    let report = stopped.report.map_err(error_with_cause)?;
    if report.is_none() && outcome == StopOutcome::Forced {
        output::print_stderr("warning: the forced stop produced no outcome report");
        return Ok(());
    }
    read_openvmm_outcome(&state_dir.join(StateFile::Outcome.name())).map(drop)
}

fn stop_verified(
    saved: &SavedVm,
    process: &Process,
    deadline: Deadline,
) -> Result<(StopOutcome, vm::Stopped)> {
    force_exit(process, &saved_outputs(saved), deadline)
}

fn saved_outputs(saved: &SavedVm) -> VmOutputs {
    VmOutputs {
        log: saved.vm_dir.path().join(StateFile::Log.name()),
        outcome: saved.vm_dir.path().join(StateFile::Outcome.name()),
        endpoint: saved.endpoint.clone(),
        console: None,
    }
}

pub(super) fn retirement_grace(memory_mib: u64) -> Duration {
    let nanos = (u128::from(memory_mib) * 250_000_000).div_ceil(1024);
    Duration::new(
        (nanos / 1_000_000_000) as u64,
        (nanos % 1_000_000_000) as u32,
    )
    .max(Duration::from_secs(1))
}

pub(super) fn exit_after_grace(
    process: &Process,
    outputs: &VmOutputs,
    grace: Duration,
    deadline: Deadline,
) -> Result<(StopOutcome, vm::Stopped)> {
    with_exit_grace(
        grace,
        deadline,
        |until| wait_for_exit(process, until),
        |until| force_exit(process, outputs, until),
    )
}

pub(super) fn with_exit_grace<T>(
    grace: Duration,
    deadline: Deadline,
    wait: impl FnOnce(Deadline) -> Result<bool>,
    terminate: impl FnOnce(Deadline) -> Result<T>,
) -> Result<T> {
    let grace = Deadline::at(deadline.slice_end(grace));
    if !wait(grace)? && deadline.passed() {
        return Err(Exit::error(
            ErrorCode::VmmIndeterminate,
            "the caller's exit deadline passed; the producer and its files are retained",
        ));
    }
    terminate(deadline)
}

/// Ends the OpenVMM of `outputs` through its verified process without a guest shutdown, as
/// [`terminate_within`] does by `deadline`, and returns how its stop ended and what it left.
///
/// Fails if Ctrl-C ends the wait, or with the error of [`vm::stop`] if OpenVMM has not exited by
/// `deadline`, which says that OpenVMM is stuck exiting if the termination reached it.
pub(super) fn force_exit(
    process: &Process,
    outputs: &VmOutputs,
    deadline: Deadline,
) -> Result<(StopOutcome, vm::Stopped)> {
    let (mut stopped, mut failure) = (None, None);
    let outcome = terminate_within(
        deadline,
        |bound| {
            let now = Instant::now();
            match vm::stop(process, outputs, |_| false, now, now + bound) {
                Ok(result) => {
                    let outcome = if result.forced {
                        StopOutcome::Forced
                    } else {
                        StopOutcome::Graceful
                    };
                    stopped = Some(result);
                    Ok(outcome)
                }
                Err(error) if error.kind() == crate::ErrorKind::StillRunning => {
                    failure = Some(error);
                    Ok(StopOutcome::TimedOut)
                }
                Err(error) => Err(error_with_cause(error)),
            }
        },
        |deadline| wait_for_exit(process, deadline),
    )?;
    if outcome == StopOutcome::TimedOut {
        return Err(error_with_cause(
            failure.expect("an unconfirmed stop retained its failure"),
        ));
    }
    Ok((
        outcome,
        stopped.expect("a confirmed stop returned its report result"),
    ))
}

fn terminate_mismatched(
    lock: &mut LifecycleLock,
    saved: &SavedVm,
    process: &Process,
    differences: &[IdentityPart],
    deadline: Deadline,
) -> Result {
    let (outcome, stopped) = stop_verified(saved, process, deadline)?;
    lock.clear_runtime()?;
    if let Err(error) = stopped.report {
        output::print_stderr(&format!(
            "warning: stopped VM outcome could not be read: {error}"
        ));
    }
    let ended = match outcome {
        StopOutcome::Forced => "was terminated without a guest shutdown",
        StopOutcome::Graceful => "had exited",
        StopOutcome::TimedOut => unreachable!("an unconfirmed stop returns an error"),
    };
    output::print_stderr(&format!(
        "warning: sandbox ran under another runtime identity than these artifacts, which differ \
         in {}: its OpenVMM process {} {ended}",
        differing_parts(differences),
        saved.process.pid
    ));
    Ok(())
}

/// Ends an OpenVMM by identity-verified forced termination, and waits until `deadline` for it to
/// exit: `terminate` calls [`vm::stop`] in a short slice, and `wait` polls for exit with Ctrl-C.
///
/// The termination waits for one retry interval at most, and `wait` for the rest, so that Ctrl-C
/// ends the wait for an OpenVMM that does not exit at once, as one in uninterruptible I/O. Once
/// that one has exited, a second termination finds it exited, signals nothing, and clears its
/// record, and the result is [`StopOutcome::Forced`] all the same. One that still runs at the
/// deadline is [`StopOutcome::TimedOut`], and Ctrl-C fails the termination: both keep the record.
pub(super) fn terminate_within(
    deadline: Deadline,
    mut terminate: impl FnMut(Duration) -> Result<StopOutcome>,
    wait: impl FnOnce(Deadline) -> Result<bool>,
) -> Result<StopOutcome> {
    check_interrupt()?;
    // A termination's bound is positive, though the deadline may have passed.
    let bound = deadline.slice(RETRY_INTERVAL).max(Duration::from_nanos(1));
    match terminate(bound)? {
        StopOutcome::TimedOut if wait(deadline)? => match terminate(bound)? {
            StopOutcome::TimedOut => Ok(StopOutcome::TimedOut),
            StopOutcome::Graceful | StopOutcome::Forced => Ok(StopOutcome::Forced),
        },
        outcome => Ok(outcome),
    }
}

/// Waits until the OpenVMM of `vmm` exits or `deadline` passes, and returns whether it exited,
/// failing if Ctrl-C arrives first.
pub(crate) fn wait_for_exit(process: &Process, deadline: Deadline) -> Result<bool> {
    loop {
        check_interrupt()?;
        let slice = deadline.slice(RETRY_INTERVAL);
        if process
            .wait(Instant::now() + slice)
            .map_err(Exit::from_os_error)?
            .is_some()
        {
            return Ok(true);
        }
        if deadline.passed() {
            return Ok(false);
        }
    }
}

/// Removes a stopped sandbox and its state directory, as `deprovision` does.
///
/// A deprovision whose current directory lies in the state directory first leaves it, as
/// [`LifecycleLock::leave_state_directory`] does, before it removes anything there. A restored
/// sandbox's view of its snapshot goes first, under the snapshot's lock, since its removal changes
/// the links of the snapshot's files.
pub(crate) fn deprovision(state_path: &str, artifacts: &Artifacts<'_>, timeout: f64) -> Result {
    let deadline = Deadline::after(timeout);
    let state_dir = prepare_state_directory(state_path)?;
    let mut lock = LifecycleLock::acquire(&state_dir, timeout, false)?;
    lock.finish_retirement(deadline)?;
    match found_vm(&mut lock, artifacts)? {
        Found::Nothing | Found::Exited => {}
        Found::Live(..) | Found::Mismatched(..) => {
            return Err(Exit::error(
                ErrorCode::SandboxRunning,
                "sandbox must be stopped before deprovision",
            ));
        }
    }
    lock.leave_state_directory()?;
    #[cfg(target_os = "linux")]
    let release = crate::host::cli::snapshots::transfer::Release::after_cleanup(lock.locked())?;
    // The store accepts a state directory that a VM directory would not, such as an earlier
    // release's, so deprovision requires a VM directory only to remove a view from one.
    if fs::symlink_metadata(state_dir.join(OPENVMM_DIR)).is_ok()
        && let Some(source) = Config::new(read_config(&state_dir.join(CONFIG_NAME))?)?.source()?
    {
        let vm = VmDir::open(&state_dir).map_err(error_with_cause)?;
        Store::open(&source.store)?
            .lock(&source.snapshot, Deadline::after(timeout))?
            .remove_view(&vm)?;
    }
    // No OpenVMM of the sandbox runs, and a start that was interrupted is over, so the store
    // removes the sandbox: its files and the configuration, then refuses files that are not
    // NVX's, and otherwise removes its lock file, while it still holds the lock, and the
    // directory.
    lock.remove(timeout)?;
    #[cfg(target_os = "linux")]
    if let Some(release) = release {
        release.release()?;
    }
    Ok(())
}
