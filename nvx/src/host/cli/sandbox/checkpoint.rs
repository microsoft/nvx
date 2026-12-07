//! Managed workload capture: lifecycle then name lock, exit proof, and cleanup-only recovery.

use std::fs;
use std::io;
use std::path::Path;
use std::time::Instant;

use super::lifecycle::{Running, prepare_state_directory, require_config, running_vm};
use super::lock::LifecycleLock;
use super::state::{Config, read_config};
use super::{Artifacts, error_with_cause};
use crate::ErrorCode;
use crate::host::cli::deadline::{Deadline, RETRY_INTERVAL};
use crate::host::cli::exec_lock::ExecLock;
use crate::host::cli::snapshots::{LockedSnapshot, Name, Store};
#[cfg(target_os = "linux")]
use crate::host::cli::store::CaptureObservation;
use crate::host::cli::store::{CapturePlan, CapturePublication, LockedState, StateFile};
use crate::host::cli::{Exit, Result, check_interrupt, io_error};
use crate::host::config::DiskCapture;
use crate::host::paths;
use crate::host::platform;
use crate::host::process::{Exited, KILL_TIMEOUT, Process};
use crate::host::session::{CaptureResponse, ControlSession, SessionError};
#[cfg(target_os = "linux")]
use crate::host::snapshot::finish_sealed_workload_capture;
use crate::host::snapshot::{
    DESCRIPTION_FILE, KEY_FILE, OPENVMM_DIR, SnapshotTier, WORKLOAD_OUTPUT_DIR,
    finish_workload_capture,
};
use crate::host::transport;
use crate::host::vm::VmDir;
#[cfg(not(target_os = "linux"))]
use crate::protocol::CaptureMode;

#[derive(Clone, Copy)]
enum PublicationBoundary {
    NotPublished,
    Renamed,
    Durable,
}

#[derive(Debug)]
pub(super) struct CaptureFailure {
    pub(super) error: Exit,
    pub(super) conclusive: bool,
    pub(super) accepted: bool,
}

impl From<Exit> for CaptureFailure {
    fn from(error: Exit) -> Self {
        Self {
            error,
            conclusive: false,
            accepted: false,
        }
    }
}

#[derive(Debug)]
pub(super) enum CaptureProof {
    Exited(Exited),
    #[cfg(target_os = "linux")]
    Sealed(Box<crate::host::cli::SealedCapture>),
}

impl CaptureProof {
    pub(super) fn sealed(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            matches!(self, Self::Sealed(_))
        }
        #[cfg(not(target_os = "linux"))]
        false
    }
}

pub(super) type CaptureResult = std::result::Result<CaptureProof, CaptureFailure>;

pub(super) fn run(
    state_path: &str,
    store_path: &str,
    name: &Name,
    tier: SnapshotTier,
    artifacts: &Artifacts<'_>,
    timeout: f64,
) -> Result {
    #[cfg(target_os = "linux")]
    if tier == SnapshotTier::InstanceCheckpoint {
        return super::instance::checkpoint::run(state_path, store_path, name, artifacts, timeout);
    }
    run_with(
        state_path,
        store_path,
        (name, tier),
        artifacts,
        timeout,
        |source, target| fs::rename(source, target),
        request_and_wait,
    )
}

fn run_with(
    state_path: &str,
    store_path: &str,
    (name, tier): (&Name, SnapshotTier),
    artifacts: &Artifacts<'_>,
    timeout: f64,
    rename_probe: impl FnOnce(&Path, &Path) -> io::Result<()>,
    request: impl FnOnce(
        &LockedState,
        &str,
        &[u8; crate::protocol::CAPABILITY_LEN],
        &Process,
        Deadline,
    ) -> CaptureResult,
) -> Result {
    check_interrupt()?;
    let deadline = Deadline::after(timeout);
    let state = prepare_state_directory(state_path)?;
    super::lifecycle::retirement::before_reconcile(&state, deadline)?;
    #[cfg(target_os = "linux")]
    crate::host::cli::snapshots::outside_store(Path::new(store_path), &state)?;
    #[cfg(target_os = "linux")]
    match Store::open(Path::new(store_path)) {
        Ok(store) => store.reconcile_transfer_until(name, deadline)?,
        Err(error) if error.code() == Some(ErrorCode::NotFound) => {}
        Err(error) => return Err(error),
    }
    if deadline.passed() {
        return Err(Exit::error(
            ErrorCode::TimedOut,
            "checkpoint deadline passed",
        ));
    }
    let remaining = deadline
        .remaining()
        .map_or(timeout, |left| left.as_secs_f64());
    let mut lock = LifecycleLock::acquire(&state, remaining, false)?;
    if lock.finish_retirement(deadline)? {
        return Err(Exit::error(
            ErrorCode::SandboxExited,
            "the previous capture was retired cleanup-only; start or restore explicitly before checkpointing",
        ));
    }
    require_config(&state)?;
    let config = Config::new(read_config(&state.join(StateFile::Config.name()))?)?;
    let workload = config.workload().ok_or_else(|| {
        Exit::error(
            ErrorCode::Unsupported,
            "sandbox was not provisioned with --workload-snapshots",
        )
    })?;
    if tier != workload.tier {
        return Err(Exit::error(
            ErrorCode::Unsupported,
            format!(
                "checkpoint tier {} differs from the sandbox's fixed family {}; \
                 select --tier {}",
                tier.as_str(),
                workload.tier.as_str(),
                workload.tier.as_str(),
            ),
        ));
    }
    config.check()?;
    let _lower = workload
        .projection
        .lower
        .check()
        .map_err(error_with_cause)?;
    let Running { saved, process } = running_vm(&state, &mut lock, artifacts)?;
    let mut plan: CapturePlan = lock
        .locked()
        .capture_plan()
        .map_err(error_with_cause)?
        .ok_or_else(|| {
            Exit::error(
                ErrorCode::Unsupported,
                "sandbox has no capture plan for this launch",
            )
        })?;
    plan.check_live(&saved).map_err(error_with_cause)?;
    let DiskCapture::Live {
        tier: planned_tier,
        workload: captured,
        ..
    } = &plan.context.capture.disks
    else {
        unreachable!("the checked capture plan is live");
    };
    if *planned_tier != tier || **captured != workload.projection {
        return Err(Exit::error(
            ErrorCode::Io,
            "the capture plan differs from the sandbox's workload",
        ));
    }
    // Reattachment resets the previous control session, so refuse a streaming CLI execution
    // without connecting. The guest still owns final admission and freezer atomicity.
    let _exec = ExecLock::try_acquire(lock.locked())?.ok_or_else(|| {
        Exit::error(
            ErrorCode::SandboxBusy,
            "workload checkpoint refuses a managed execution still streaming to the host",
        )
    })?;
    let path = Path::new(store_path);
    let store_path = paths::resolve(path).map_err(|error| io_error(ErrorCode::Io, &error, path))?;
    crate::host::cli::snapshots::outside_store(&store_path, &state)?;
    if let Some(source) = config.source()?
        && source.store == store_path
        && source.snapshot == *name
    {
        return Err(Exit::error(
            ErrorCode::Unsupported,
            "checkpoint requires a different destination snapshot name from its source",
        ));
    }
    let store = Store::create(&store_path)?;
    store.check_checkpoint_state(&state)?;
    let named = store.lock(name, deadline)?;
    named.require_absent()?;
    probe_rename(
        &mut lock,
        &mut plan,
        &named,
        &store_path,
        name,
        rename_probe,
    )?;
    let captured = match request(
        lock.locked(),
        &saved.endpoint,
        &saved.capability,
        &process,
        deadline,
    ) {
        Ok(captured) => captured,
        Err(failure) => {
            if lock.locked().retiring_producer()?.is_some() {
                drop(named);
                let cleanup = lock.finish_retirement(deadline).and_then(|retired| {
                    if retired {
                        Ok(())
                    } else {
                        Err(indeterminate("retirement proof disappeared".to_owned()))
                    }
                });
                if let Err(wait) = &cleanup
                    && wait.code() == Some(ErrorCode::VmmIndeterminate)
                {
                    return Err(indeterminate(format!(
                        "capture failed; cleanup remains pending: {wait}; {}",
                        failure.error
                    )));
                }
                return Err(ended_without_publication(name, failure.error, cleanup));
            }
            if let Some(exited) = process.wait(Instant::now()).map_err(|error| {
                indeterminate(format!("cannot prove the source's exit: {error}"))
            })? {
                if failure.conclusive || !failure.accepted {
                    drop(named);
                    drop(process);
                    let cleanup = lock.clear_runtime();
                    return Err(ended_without_publication(name, failure.error, cleanup));
                }
                CaptureProof::Exited(exited)
            } else {
                return Err(failure.error);
            }
        }
    };
    let mut boundary = PublicationBoundary::NotPublished;
    let publication = publish_capture(
        &mut lock,
        &saved.vm_dir,
        &mut plan,
        &named,
        store_path,
        &captured,
        &mut boundary,
    );
    drop(named);
    if captured.sealed() {
        return match publication {
            Ok(()) => Ok(()),
            Err(error) if matches!(boundary, PublicationBoundary::Durable) => Err(Exit::error(
                error.code().unwrap_or(ErrorCode::Io),
                format!(
                    "snapshot {name} was published; producer retirement bookkeeping is pending: {error}"
                ),
            )),
            Err(error) => {
                let cleanup = lock.finish_retirement(deadline).and_then(|retired| {
                    if retired {
                        Ok(())
                    } else {
                        Err(indeterminate("retirement proof disappeared".to_owned()))
                    }
                });
                if let Err(wait) = &cleanup
                    && wait.code() == Some(ErrorCode::VmmIndeterminate)
                {
                    return Err(indeterminate(format!(
                        "publication failed ({error}); cleanup remains pending: {wait}"
                    )));
                }
                Err(with_cleanup(
                    publication_failure(name, boundary, error),
                    cleanup,
                ))
            }
        };
    }
    drop(process);
    let cleanup = lock.clear_runtime();
    match (publication, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(error)) => Err(Exit::error(
            error.code().unwrap_or(ErrorCode::Io),
            format!(
                "source has ended; snapshot {name} was published; capture cleanup failed: {error}"
            ),
        )),
        (Err(error), cleanup) => Err(with_cleanup(
            publication_failure(name, boundary, error),
            cleanup,
        )),
    }
}

fn probe_rename(
    lock: &mut LifecycleLock,
    plan: &mut CapturePlan,
    named: &LockedSnapshot<'_>,
    store: &Path,
    name: &Name,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result {
    let staging = named.reserve_staging()?;
    let target = named.staging_path(&staging)?;
    let source = lock.locked().dir().join(staging.as_str());
    match fs::symlink_metadata(&target) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(ErrorCode::Io, &error, &target)),
        Ok(_) => {
            return Err(Exit::error(
                ErrorCode::Io,
                "the reserved rename probe already exists",
            ));
        }
    }
    plan.publication = Some(CapturePublication {
        store: store.to_owned(),
        name: name.clone(),
        staging: staging.clone(),
        owned: None,
    });
    lock.locked()
        .write_capture_plan(plan)
        .map_err(error_with_cause)?;
    let (mut local, mut staged) = (false, false);
    let probed: Result = (|| {
        crate::host::vm::create_private_dir(&source).map_err(error_with_cause)?;
        local = true;
        rename(&source, &target).map_err(|error| {
            Exit::error(
                ErrorCode::Unsupported,
                format!("workload checkpoint cannot rename from STATE to STORE/staging: {error}"),
            )
        })?;
        staged = true;
        Ok(())
    })();
    let cleanup = (|| {
        if local {
            super::capture::remove_probe(&source)?;
        }
        if staged {
            super::capture::remove_probe(&target)?;
        }
        platform::sync_dir(lock.locked().dir()).map_err(error_with_cause)?;
        platform::sync_dir(target.parent().expect("a staging basename has a parent"))
            .map_err(error_with_cause)
    })();
    if let Err(cleanup) = cleanup {
        return Err(with_cleanup(
            probed.err().unwrap_or_else(|| {
                Exit::error(ErrorCode::Io, "checkpoint rename probe cleanup failed")
            }),
            Err(cleanup),
        ));
    }
    plan.publication = None;
    lock.locked()
        .write_capture_plan(plan)
        .map_err(error_with_cause)?;
    probed
}

fn publish_capture(
    lock: &mut LifecycleLock,
    dir: &VmDir,
    plan: &mut CapturePlan,
    named: &LockedSnapshot<'_>,
    store: std::path::PathBuf,
    captured: &CaptureProof,
    boundary: &mut PublicationBoundary,
) -> Result {
    match captured {
        CaptureProof::Exited(exited) => {
            plan.prove_exit(lock.locked()).map_err(error_with_cause)?;
            finish_workload_capture(dir, &plan.context, exited).map_err(error_with_cause)?;
        }
        #[cfg(target_os = "linux")]
        CaptureProof::Sealed(sealed) => {
            finish_sealed_workload_capture(dir, &plan.context, sealed).map_err(error_with_cause)?;
        }
    }
    let staging = named.reserve_staging()?;
    plan.publication = Some(CapturePublication {
        store,
        name: named.name().clone(),
        staging: staging.clone(),
        owned: None,
    });
    lock.locked()
        .write_capture_plan(plan)
        .map_err(error_with_cause)?;
    let staged = named.stage_reserved(&staging)?;
    let output = dir.path().join(WORKLOAD_OUTPUT_DIR);
    for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
        fs::rename(output.join(entry), staged.dir().join(entry))
            .map_err(|error| io_error(ErrorCode::Io, &error, &output.join(entry)))?;
    }
    match named.publish_tracked(staged) {
        Ok(_) => {
            *boundary = PublicationBoundary::Durable;
            plan.publication = None;
            #[cfg(target_os = "linux")]
            if let CaptureProof::Sealed(sealed) = captured {
                plan.retiring = Some(sealed.retiring());
            }
            lock.locked()
                .write_capture_plan(plan)
                .map_err(error_with_cause)
        }
        Err(failure) => {
            *boundary = if failure.durable {
                PublicationBoundary::Durable
            } else if failure.renamed {
                PublicationBoundary::Renamed
            } else {
                PublicationBoundary::NotPublished
            };
            Err(failure.error)
        }
    }
}

fn ended_without_publication(name: &Name, error: Exit, cleanup: Result) -> Exit {
    with_cleanup(
        publication_failure(name, PublicationBoundary::NotPublished, error),
        cleanup,
    )
}

fn publication_failure(name: &Name, boundary: PublicationBoundary, error: Exit) -> Exit {
    let boundary = match boundary {
        PublicationBoundary::NotPublished => "was not published",
        PublicationBoundary::Renamed => {
            "was renamed into the store, but publication durability is indeterminate"
        }
        PublicationBoundary::Durable => "was published",
    };
    Exit::error(
        error.code().unwrap_or(ErrorCode::Io),
        format!("source has ended; snapshot {name} {boundary}: {error}"),
    )
}

fn with_cleanup(error: Exit, cleanup: Result) -> Exit {
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => Exit::error(
            error.code().unwrap_or(ErrorCode::Io),
            format!("{error}; capture cleanup failed: {cleanup}"),
        ),
    }
}

pub(super) fn request_and_wait(
    state: &LockedState,
    endpoint: &str,
    capability: &[u8; crate::protocol::CAPABILITY_LEN],
    process: &Process,
    deadline: Deadline,
) -> CaptureResult {
    let until = deadline.instant();
    #[cfg(target_os = "linux")]
    let mut observation = CaptureObservation::new(state, process).map_err(error_with_cause)?;
    #[cfg(not(target_os = "linux"))]
    let _ = state;
    check_interrupt()?;
    let transport = transport::connect_verified(endpoint, process.reference(), until)
        .map_err(error_with_cause)?;
    check_interrupt()?;
    let mut session =
        ControlSession::attach(transport, capability, until).map_err(control_error)?;
    check_interrupt()?;
    #[cfg(target_os = "linux")]
    let response = observation.request(&mut session, until).map_err(|error| {
        indeterminate(format!("capture acknowledgement was not observed: {error}"))
    })?;
    #[cfg(not(target_os = "linux"))]
    let response = session
        .capture_response(CaptureMode::Workload, until)
        .map_err(|error| {
            indeterminate(format!("capture acknowledgement was not observed: {error}"))
        })?;
    let request_id = match response {
        CaptureResponse::Accepted(request_id) => request_id,
        CaptureResponse::Refused(error) => {
            return Err(CaptureFailure {
                error: control_error(error),
                conclusive: true,
                accepted: false,
            });
        }
    };
    wait_after_ack(
        process,
        session,
        request_id,
        #[cfg(target_os = "linux")]
        &mut observation,
    )
}

/// After acknowledgement only the guest's report or verified exit resolves capture. Loss of
/// observation keeps the runtime and plan intact, and never authorizes terminating the source.
fn wait_after_ack(
    process: &Process,
    session: ControlSession,
    request_id: u64,
    #[cfg(target_os = "linux")] observation: &mut CaptureObservation<'_>,
) -> CaptureResult {
    let mut session = Some(session);
    let mut disconnected = None;
    loop {
        if let Some(connected) = &mut session {
            match connected.poll_capture_report(request_id, Instant::now()) {
                Ok(None) => {}
                Ok(Some((status, category))) => {
                    return Err(CaptureFailure {
                        error: Exit::error(
                            ErrorCode::Protocol,
                            format!(
                                "the guest agent captured no snapshot: {category} (status {status})"
                            ),
                        ),
                        conclusive: true,
                        accepted: true,
                    });
                }
                Err(error) => {
                    disconnected = Some((Instant::now() + KILL_TIMEOUT, error.to_string()));
                    session = None;
                }
            }
        }
        #[cfg(target_os = "linux")]
        match observation.pending() {
            Ok(Some(sealed)) => return Ok(CaptureProof::Sealed(Box::new(sealed))),
            Ok(None) => {}
            Err(error) => {
                return Err(CaptureFailure {
                    conclusive: error.kind() == crate::ErrorKind::Exited,
                    accepted: true,
                    error: error_with_cause(error),
                });
            }
        }
        match process.wait(Instant::now()) {
            Ok(Some(exited)) => return Ok(CaptureProof::Exited(exited)),
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(CaptureFailure {
                    error: indeterminate(format!("cannot prove the source's exit: {error}")),
                    conclusive: false,
                    accepted: true,
                });
            }
        }
        if let Some((until, error)) = &disconnected
            && Instant::now() >= *until
        {
            return Err(CaptureFailure {
                error: indeterminate(format!(
                    "capture observation was lost ({error}) and the source's exit is unproved"
                )),
                conclusive: false,
                accepted: true,
            });
        }
        #[cfg(target_os = "linux")]
        observation
            .wait_activity(
                session.as_ref(),
                disconnected
                    .as_ref()
                    .map_or(Instant::now() + RETRY_INTERVAL, |(until, _)| *until),
            )
            .map_err(|error| CaptureFailure {
                error: error_with_cause(error),
                conclusive: false,
                accepted: true,
            })?;
        #[cfg(not(target_os = "linux"))]
        std::thread::sleep(RETRY_INTERVAL);
    }
}

fn indeterminate(reason: String) -> Exit {
    Exit::error(
        ErrorCode::VmmIndeterminate,
        format!(
            "workload checkpoint is indeterminate: {reason}; the VM was not terminated and its \
         runtime and capture plan were retained"
        ),
    )
}

fn control_error(error: SessionError) -> Exit {
    let code = match error {
        SessionError::TimedOut => ErrorCode::TimedOut,
        SessionError::Io(_) | SessionError::Refused(_) => ErrorCode::Io,
        SessionError::Closed | SessionError::ProcessExited => ErrorCode::Exited,
        _ => ErrorCode::Protocol,
    };
    Exit::error(code, format!("workload checkpoint control failed: {error}"))
}

#[cfg(test)]
pub(super) mod tests;
