//! Pre-contact reservations and cleanup-only instance publication, shared by cold and owned VMs.

use std::fs;
use std::path::Path;
use std::time::Instant;

use super::super::Artifacts;
use super::super::checkpoint::{CaptureProof, CaptureResult, request_and_wait};
use super::super::lifecycle::{Running, prepare_state_directory, running_vm};
use super::super::lock::LifecycleLock;
use super::super::state::{Config, read_config};
use crate::ErrorCode;
use crate::host::cli::deadline::Deadline;
use crate::host::cli::exec_lock::ExecLock;
use crate::host::cli::snapshots::transfer;
use crate::host::cli::snapshots::transfer::fs::HeldDir;
use crate::host::cli::snapshots::{Name, Store};
use crate::host::cli::store::{
    CaptureOwnership, CapturePlan, CapturePublication, LockedState, StateFile,
};
use crate::host::cli::{Exit, Result};
use crate::host::paths;
use crate::host::process::Process;
use crate::host::snapshot::{
    InstanceOutput, SnapshotTier, StoredSnapshot, WORKLOAD_OUTPUT_DIR, finish_instance_capture,
    finish_sealed_instance_capture,
};

pub(in crate::host::cli) fn run(
    state_path: &str,
    store_path: &str,
    name: &Name,
    artifacts: &Artifacts<'_>,
    timeout: f64,
) -> Result {
    run_with(
        state_path,
        store_path,
        name,
        artifacts,
        timeout,
        (request_and_wait, |_, _| Ok(())),
    )
}

pub(in crate::host::cli) fn run_with(
    state_path: &str,
    store_path: &str,
    name: &Name,
    artifacts: &Artifacts<'_>,
    timeout: f64,
    hooks: (
        impl FnOnce(
            &LockedState,
            &str,
            &[u8; crate::protocol::CAPABILITY_LEN],
            &Process,
            Deadline,
        ) -> CaptureResult,
        impl FnOnce(&crate::host::cli::store::LockedState, &Path) -> Result,
    ),
) -> Result {
    let (request, before_staging) = hooks;
    let deadline = Deadline::after(timeout);
    let state = prepare_state_directory(state_path)?;
    super::super::lifecycle::retirement::before_reconcile(&state, deadline)?;
    // R8: destination reconciliation must not run beneath this sandbox's lifecycle lock.
    let store_path = paths::resolve(Path::new(store_path)).map_err(Exit::from_os_error)?;
    crate::host::cli::snapshots::outside_store(&store_path, Path::new(state_path))?;
    match Store::open(&store_path) {
        Ok(store) => store.reconcile_transfer_until(name, deadline)?,
        Err(error) if error.code() == Some(ErrorCode::NotFound) => {}
        Err(error) => return Err(error),
    }
    if deadline.passed() {
        return Err(Exit::error(
            ErrorCode::TimedOut,
            "instance checkpoint deadline passed",
        ));
    }
    let remaining = deadline
        .remaining()
        .map_or(timeout, |left| left.as_secs_f64());
    let mut lock = LifecycleLock::acquire(&state, remaining, false)?;
    if lock.finish_retirement(deadline)? {
        return Err(Exit::error(
            ErrorCode::SandboxExited,
            "the previous instance capture was retired cleanup-only; explicitly restore a successor",
        ));
    }
    let config = Config::new(read_config(&state.join(StateFile::Config.name()))?)?;
    let workload = config.workload().ok_or_else(|| {
        Exit::error(
            ErrorCode::Unsupported,
            "sandbox has no workload capture family",
        )
    })?;
    if workload.tier != SnapshotTier::InstanceCheckpoint {
        return Err(Exit::error(
            ErrorCode::Unsupported,
            "checkpoint tier instance-checkpoint differs from the sandbox's fixed family",
        ));
    }
    let record = transfer::anchor(lock.locked())?;
    if record.is_some() && lock.locked().runtime()?.is_none() {
        return Err(Exit::error(
            ErrorCode::SandboxExited,
            "instance source is spent; explicitly restore a named successor before checkpointing",
        ));
    }
    config.check()?;
    let _lower = workload.projection.lower.check()?;
    let Running { saved, process } = running_vm(&state, &mut lock, artifacts)?;
    let mut plan = lock
        .locked()
        .capture_plan()?
        .ok_or_else(|| Exit::error(ErrorCode::Io, "instance launch has no capture plan"))?;
    plan.check_live(&saved)?;
    if !matches!(&plan.context.capture.disks,
        crate::host::config::DiskCapture::Live { tier: SnapshotTier::InstanceCheckpoint, workload: captured, .. }
            if **captured == workload.projection)
    {
        return Err(Exit::error(
            ErrorCode::Io,
            "the capture plan differs from the sandbox's fixed instance family",
        ));
    }
    if let Some(record) = &record {
        record.require_reservation()?;
        let transfer::Arm::LaunchArmed { log } = record.arm else {
            return Err(Exit::error(
                ErrorCode::Io,
                "a running instance has no durable arm",
            ));
        };
        plan.check_instance(record.transaction, log)?;
    } else if plan.transaction.is_some() {
        return Err(Exit::error(
            ErrorCode::Io,
            "instance capture transaction lost its anchor",
        ));
    }
    let _exec = ExecLock::try_acquire(lock.locked())?.ok_or_else(|| {
        Exit::error(
            ErrorCode::SandboxBusy,
            "workload checkpoint refuses a managed execution still streaming to the host",
        )
    })?;
    let store = Store::create(&store_path)?;
    store.check_checkpoint_state(&state)?;
    if config
        .source()?
        .is_some_and(|source| source.store == store_path && source.snapshot == *name)
    {
        return Err(Exit::error(
            ErrorCode::Unsupported,
            "checkpoint requires a different destination name from its source",
        ));
    }
    let named = store.lock(name, deadline)?;
    named.require_absent()?;
    let state_pin = HeldDir::open(&state)?;
    state_pin.absent("openvmm-capture")?;
    state_pin.absent(WORKLOAD_OUTPUT_DIR)?;
    let staging = named.reserve_staging()?;
    let stage_path = named.staging_path(&staging)?;
    let local_probe = state.join(staging.as_str());
    state_pin.absent(staging.as_str())?;
    plan.publication = Some(CapturePublication {
        store: store_path,
        name: name.clone(),
        staging: staging.clone(),
        owned: None,
    });
    lock.locked().write_capture_plan(&plan)?;
    let reservation: Result<_> = (|| {
        crate::host::vm::create_private_dir(&local_probe)?;
        let id = crate::host::platform::file_identity(&local_probe).map_err(Exit::from_os_error)?;
        let target_parent = HeldDir::open(stage_path.parent().expect("staging has a parent"))?;
        state_pin.rename(
            staging.as_str().as_ref(),
            &target_parent,
            staging.as_str().as_ref(),
        )?;
        state_pin.sync()?;
        target_parent.sync()?;
        let staged = HeldDir::open(&stage_path)?;
        staged.require(id)?;
        staged.inventory(&[])?;
        let output = InstanceOutput::reserve(&saved.vm_dir)?;
        let publication = plan.publication.as_mut().expect("reservation is journaled");
        publication.owned = Some(CaptureOwnership {
            staging: id,
            output: output.identity(),
            abandoned: false,
        });
        lock.locked().write_capture_plan(&plan)?;
        Ok((staged, output))
    })();
    let (staged, output) = match reservation {
        Ok(reservation) => reservation,
        Err(error) => {
            let cleanup = cancel_empty(
                lock.locked(),
                &mut plan,
                &saved.vm_dir,
                &stage_path,
                &local_probe,
            );
            return Err(with_cleanup(error, cleanup));
        }
    };
    let captured = match request(
        lock.locked(),
        &saved.endpoint,
        &saved.capability,
        &process,
        deadline,
    ) {
        Ok(captured) => captured,
        Err(failure) => {
            let exited = process
                .wait(Instant::now())
                .map_err(Exit::from_os_error)?
                .is_some();
            if failure.conclusive && !exited && !state.join("openvmm-capture").exists() {
                let cleanup = cancel_empty(
                    lock.locked(),
                    &mut plan,
                    &saved.vm_dir,
                    &stage_path,
                    &local_probe,
                );
                return Err(with_cleanup(failure.error, cleanup));
            }
            plan.publication
                .as_mut()
                .unwrap()
                .owned
                .as_mut()
                .unwrap()
                .abandoned = true;
            lock.locked().write_capture_plan(&plan)?;
            drop(named);
            if lock.locked().retiring_producer()?.is_some() {
                let cleanup = lock.finish_retirement(deadline).and_then(|retired| {
                    if retired {
                        Ok(())
                    } else {
                        Err(Exit::error(
                            ErrorCode::VmmIndeterminate,
                            "retirement proof disappeared",
                        ))
                    }
                });
                if let Err(wait) = &cleanup
                    && wait.code() == Some(ErrorCode::VmmIndeterminate)
                {
                    return Err(Exit::error(
                        ErrorCode::VmmIndeterminate,
                        format!(
                            "instance capture failed; cleanup remains pending: {wait}; {}",
                            failure.error
                        ),
                    ));
                }
                return Err(with_cleanup(lost(failure.error), cleanup));
            }
            if exited {
                let cleanup = lock.clear_runtime();
                return Err(with_cleanup(lost(failure.error), cleanup));
            }
            return Err(Exit::error(
                ErrorCode::VmmIndeterminate,
                format!(
                    "indeterminate; a later commit/exit will be discarded, so continuation may be lost: {}",
                    failure.error
                ),
            ));
        }
    };
    let mut renamed = false;
    let mut durable = false;
    let publication: Result = (|| {
        if let CaptureProof::Exited(_) = &captured {
            plan.prove_exit(lock.locked())?;
        }
        state_pin.check()?;
        staged.check()?;
        staged.inventory(&[])?;
        match &captured {
            CaptureProof::Exited(exited) => {
                finish_instance_capture(&saved.vm_dir, &plan.context, exited, output)?;
            }
            CaptureProof::Sealed(sealed) => {
                finish_sealed_instance_capture(&saved.vm_dir, &plan.context, sealed, output)?;
            }
        }
        let finished = state.join(WORKLOAD_OUTPUT_DIR);
        let snapshot = StoredSnapshot::open(&finished)?;
        if snapshot.key().tier() != SnapshotTier::InstanceCheckpoint {
            return Err(Exit::error(
                ErrorCode::Io,
                "successor changed instance family",
            ));
        }
        match &captured {
            CaptureProof::Exited(_) => {
                if let Some(record) = &record {
                    transfer::retire_source(lock.locked(), record, &finished)?;
                } else {
                    super::super::capture::retire_cold_instance(lock.locked(), &finished)?;
                }
            }
            CaptureProof::Sealed(sealed) => {
                if let Some(record) = &record {
                    transfer::retire_upper_aliases(lock.locked(), record, sealed)?;
                }
            }
        }
        crate::host::platform::durability::phase("instance-staging");
        // A and all automatic aliases are gone before B's first entry enters store staging.
        check_links(&snapshot)?;
        state_pin.check()?;
        staged.check()?;
        before_staging(lock.locked(), &stage_path)?;
        let finished_pin = HeldDir::open(&finished)?;
        for entry in [
            crate::host::snapshot::KEY_FILE,
            crate::host::snapshot::DESCRIPTION_FILE,
            "openvmm",
        ] {
            finished_pin.rename(entry.as_ref(), &staged, entry.as_ref())?;
        }
        finished_pin.sync()?;
        staged.sync()?;
        state_pin.sync()?;
        check_links(&StoredSnapshot::open(&stage_path)?)?;
        let expected = snapshot
            .key()
            .workload()
            .expect("checked instance family")
            .artifact_id;
        crate::host::platform::durability::phase("instance-publish");
        match named.publish_instance(
            crate::host::cli::store::StateDir::open(&stage_path)?,
            plan.publication
                .as_ref()
                .unwrap()
                .owned
                .as_ref()
                .unwrap()
                .staging,
            expected,
        ) {
            Ok(_) => {
                renamed = true;
                durable = true;
            }
            Err(failure) => {
                renamed = failure.renamed;
                durable = failure.durable;
                return Err(failure.error);
            }
        }
        crate::host::platform::durability::phase("instance-bookkeeping");
        plan.publication = None;
        if let CaptureProof::Sealed(sealed) = &captured {
            plan.retiring = Some(sealed.retiring());
        }
        lock.locked().write_capture_plan(&plan)?;
        Ok(())
    })();
    drop(named);
    if captured.sealed() {
        return match publication {
            Ok(()) => Ok(()),
            Err(error) if durable => Err(Exit::error(
                error.code().unwrap_or(ErrorCode::Io),
                format!(
                    "named instance checkpoint was published; producer retirement bookkeeping is pending: {error}"
                ),
            )),
            Err(error) => {
                let cleanup = lock.finish_retirement(deadline).and_then(|retired| {
                    if retired {
                        Ok(())
                    } else {
                        Err(Exit::error(
                            ErrorCode::VmmIndeterminate,
                            "retirement proof disappeared",
                        ))
                    }
                });
                if let Err(wait) = &cleanup
                    && wait.code() == Some(ErrorCode::VmmIndeterminate)
                {
                    return Err(Exit::error(
                        ErrorCode::VmmIndeterminate,
                        format!(
                            "instance publication failed ({error}); cleanup remains pending: {wait}"
                        ),
                    ));
                }
                let error = if renamed {
                    Exit::error(
                        ErrorCode::VmmIndeterminate,
                        format!(
                            "named instance checkpoint was renamed; durability is uncertain; final name preserved: {error}"
                        ),
                    )
                } else {
                    lost(error)
                };
                Err(with_cleanup(error, cleanup))
            }
        };
    }
    drop(process);
    crate::host::platform::durability::phase("instance-cleanup");
    let cleanup = lock.clear_runtime();
    match publication {
        Ok(()) => cleanup.map_err(|error| {
            Exit::error(
                error.code().unwrap_or(ErrorCode::Io),
                format!("named instance checkpoint was published; STATE cleanup failed: {error}"),
            )
        }),
        Err(error) if durable => Err(with_cleanup(
            Exit::error(
                error.code().unwrap_or(ErrorCode::Io),
                format!(
                    "named instance checkpoint was published; final bookkeeping failed: {error}"
                ),
            ),
            cleanup,
        )),
        Err(error) if renamed => Err(with_cleanup(
            Exit::error(
                ErrorCode::VmmIndeterminate,
                format!(
                    "named instance checkpoint was renamed; durability is uncertain; final name preserved: {error}"
                ),
            ),
            cleanup,
        )),
        Err(error) => Err(with_cleanup(lost(error), cleanup)),
    }
}

fn cancel_empty(
    state: &crate::host::cli::store::LockedState,
    plan: &mut CapturePlan,
    vm: &crate::host::vm::VmDir,
    stage: &Path,
    probe: &Path,
) -> Result {
    if let Some(owned) = plan
        .publication
        .as_ref()
        .and_then(|publication| publication.owned.as_ref())
    {
        owned.output.cancel(vm)?;
    }
    for path in [probe, stage] {
        match fs::symlink_metadata(path) {
            Ok(_) => {
                let directory = HeldDir::open(path)?;
                if let Some(owned) = plan
                    .publication
                    .as_ref()
                    .and_then(|publication| publication.owned.as_ref())
                    && path == stage
                {
                    directory.require(owned.staging)?;
                }
                directory.inventory(&[])?;
                fs::remove_dir(path).map_err(Exit::from_os_error)?;
                crate::host::platform::sync_dir(path.parent().unwrap())?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Exit::from_os_error(error)),
        }
    }
    plan.publication = None;
    state.write_capture_plan(plan)?;
    Ok(())
}

fn check_links(snapshot: &StoredSnapshot) -> Result {
    use std::os::unix::fs::MetadataExt;
    for name in ["memory.bin", "scratch.img"] {
        if name == "scratch.img" && snapshot.key().scratch().is_none() {
            continue;
        }
        let file = crate::host::platform::open_regular(&snapshot.dir.join("openvmm").join(name))
            .map_err(Exit::from_os_error)?;
        if file.metadata().map_err(Exit::from_os_error)?.nlink() != 1 {
            return Err(Exit::error(
                ErrorCode::Io,
                "instance successor still has predecessor or unexplained aliases",
            ));
        }
    }
    Ok(())
}

fn lost(error: Exit) -> Exit {
    Exit::error(
        error.code().unwrap_or(ErrorCode::Io),
        format!("instance continuation was lost; no named checkpoint was published: {error}"),
    )
}

fn with_cleanup(error: Exit, cleanup: Result) -> Exit {
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => Exit::error(
            error.code().unwrap_or(ErrorCode::Io),
            format!("{error}; cleanup retained evidence: {cleanup}"),
        ),
    }
}

#[cfg(test)]
mod tests;
