//! Persistent sandboxes on the CLI's store and caller-owned [`crate::host::vm`] interface.
//!
//! Provision refuses a configuration that every start would refuse, as a run of the same options
//! does, then records the typed image and upper, image bindings, network, and export with its pins.
//! Start journals the prepared capability and outputs before spawn, records the verified process,
//! and commits the matching saved VM only after authenticated readiness and mappings. Every
//! lifecycle command takes the CLI store's recoverable lock; indeterminate launches retain their
//! evidence.
//!
//! A restored sandbox, whose configuration names a named snapshot, restores it at each start in
//! place of a cold boot, under the snapshot's lock, through the blocking restore driver, which
//! readies the guest, maps the shares and runs the recorded workload.
//!
//! Exec and stop reattach with runtime and process verification. Stop requests NVXC shutdown,
//! waits for exit, then forces only the verified process. Deprovision removes only this stopped
//! sandbox's owned files, and a restored sandbox's view of its snapshot under the snapshot's
//! lock. No running sandbox from the old runtime store is migrated.
//!
//! A run launches the VM that a provision and a start would launch, in a temporary VM directory,
//! without a state directory, executes one workload over NVXC, and stops it the way stop does.

mod directory;
mod outcome;
pub(super) mod retirement;
mod start;
mod stop;

use std::path::Path;
use std::time::Duration;

use crate::ErrorCode;
use crate::host::artifacts::{Guest, KERNEL_NAME};
use crate::host::cli::artifacts::{Located, locate};
use crate::host::cli::deadline::Deadline;
use crate::host::cli::deadline::RETRY_INTERVAL;
use crate::host::cli::download::Hold;
use crate::host::cli::sandbox::lock::LifecycleLock;
use crate::host::cli::sandbox::state::{
    Config, NetworkRecord, RecordedDistro, RecordedScratch, Source, check_images, read_config,
    serialize_launch, write_json,
};
use crate::host::cli::sandbox::{Artifacts, error_with_cause, refuse_own_files};
use crate::host::cli::session::Session;
use crate::host::cli::snapshots::Store;
use crate::host::cli::store::StateFile;
use crate::host::cli::{Exit, Result};
use crate::host::filesystem::PlannedExport;
use crate::host::process::{Opened, Process};
use crate::host::runtime::{IdentityPart, LaunchOptions, Runtime, RuntimeIdentity};
use crate::host::sandbox::layer::SandboxLayer;
use crate::host::sandbox::require_file;
use crate::host::vm::SavedVm;

pub(crate) use self::directory::create_state_directory;
pub(super) use self::directory::prepare_state_directory;
use self::directory::provision_state_directory;
pub(crate) use self::outcome::{
    copy_openvmm_outcome, validate_outcome_destination, write_exec_outcome,
};
#[cfg(windows)]
pub(crate) use self::start::remove_abandoned_vm_directories;
use self::start::{check_record, check_restore};
pub(crate) use self::start::{exec_workload, exited_during_startup, run, start};
pub(crate) use self::stop::{deprovision, stop, wait_for_exit};

/// The launch configuration, the CLI's own record beside those of the store.
pub(crate) const CONFIG_NAME: &str = "config.json";
/// How often a caller retries a lifecycle lock that another caller holds, and the removal of a
/// state directory that open files still keep.
pub(crate) const LOCK_RETRY_INTERVAL: Duration = RETRY_INTERVAL;
/// The version of outcome reports.
const OUTCOME_SCHEMA_VERSION: u64 = 1;

/// The options of a launch, besides its images, that `provision` records.
pub(super) struct ProvisionConfig<'a> {
    /// `--hypervisor`, resolved.
    pub(super) hypervisor: &'a str,
    /// `--cpu-profile`, or `None` for OpenVMM's default, `auto`.
    pub(super) cpu_profile: Option<&'a str>,
    /// `--processors`, or `None` for 1.
    pub(super) processors: Option<u32>,
    /// `--memory-mib`.
    pub(super) memory_mib: u64,
    /// `--cmdline`.
    pub(super) cmdline: &'a str,
    /// The RAM upper's cap, or the default when omitted.
    pub(super) ram_upper_percent: Option<u8>,
    /// `--hostname`.
    pub(super) hostname: &'a str,
    /// `--workload-user`.
    pub(super) workload_identity: (u32, u32),
    /// The required hook of an opted-in workload boot, or `None` when disabled.
    pub(super) workload_snapshot_hook: Option<&'a str>,
    /// The fixed workload family; ordinary boots ignore the default when no hook is present.
    pub(super) workload_tier: crate::host::snapshot::SnapshotTier,
    /// The export plan of the shares, with its pins, if any.
    pub(super) export: Option<&'a PlannedExport>,
    /// The network options, or `None` without `--net`.
    pub(super) network: Option<&'a NetworkRecord>,
}

/// Records the launch of the distro layer `distro`, at the path at which it was verified, with
/// the layer's binding, over `scratch`, the scratch image of an upper on scratch, with the options
/// of `config`, in a new state directory, as `provision` does, with the binding of its scratch
/// image at the path that it records for it, and `source`, the named snapshot that each start of
/// a sandbox of `snapshot restore` restores, or `None`. `layer` is the distro layer as given,
/// whose images it checks again, with the export plan, as [`check_images`] does.
///
/// Before it creates the state directory, it refuses the configuration if every start of the
/// sandbox would refuse it, as [`check_record`] checks it, as a run of the same options refuses
/// it before it launches anything, and, for a sandbox that restores `source`, as
/// [`check_restore`] checks it against the snapshot. It also refuses a directory in which OpenVMM
/// could not take the sockets of the sandbox's starts, as [`provision_state_directory`] checks
/// them. Once it holds the sandbox's lock, it binds the scratch image again, checks the
/// configuration with that binding again, as before, a restored sandbox's under the snapshot's
/// lock, which it takes while it holds the sandbox's, as each start does, and records it.
pub(crate) fn provision(
    state_path: &str,
    layer: &SandboxLayer,
    scratch: Option<&Path>,
    distro: &RecordedDistro,
    config: &ProvisionConfig<'_>,
    source: Option<&Source>,
    timeout: f64,
) -> Result {
    let record = || -> Result<String> {
        let scratch = RecordedScratch::new(scratch)?;
        let record = serialize_launch(distro, scratch.as_ref(), config, source)?;
        check_record(&record)?;
        if let Some(source) = source {
            check_restore(&record, source, timeout)?;
        }
        Ok(record)
    };
    record()?;
    let state_dir = provision_state_directory(state_path, source.is_some())?;
    let config_path = state_dir.join(CONFIG_NAME);
    let runtime_path = state_dir.join(StateFile::Runtime.name());
    let _lock = LifecycleLock::acquire(&state_dir, timeout, true)?;
    if config_path.exists() || runtime_path.exists() {
        return Err(Exit::error(
            ErrorCode::SandboxProvisioned,
            "sandbox is already provisioned",
        ));
    }
    check_images(layer, scratch, config.export)?;
    write_json(&config_path, &record()?)
}

/// Provisions only the key's captured settings, importing its lower binding without hashing.
pub(super) fn provision_workload(
    state_path: &str,
    source: &Source,
    hypervisor: &str,
    artifacts: &Artifacts<'_>,
    timeout: f64,
) -> Result {
    let _hold = match artifacts.hold() {
        Err(Exit::Interrupted) => return Err(Exit::Interrupted),
        held => held.unwrap_or_else(|_| Hold::none()),
    };
    let store = Store::open(&source.store)?;
    let record = || -> Result<String> {
        let held = store.lock(&source.snapshot, Deadline::after(timeout))?;
        let snapshot = held.open()?;
        let config = Config::restored_workload(&snapshot, source, hypervisor)?;
        let image = config.distro();
        let located = locate(artifacts.root).ok();
        for protected in [
            ("state directory", Path::new(state_path)),
            ("snapshot store", source.store.as_path()),
        ] {
            refuse_own_files(Some(protected), image.path(), None, None, located.as_ref())?;
        }
        let vm = config.vm_config()?;
        snapshot
            .accepts_configuration(&vm)
            .map_err(error_with_cause)?;
        snapshot
            .accepts_hypervisor(hypervisor.parse().map_err(error_with_cause)?)
            .map_err(error_with_cause)?;
        let text = config.serialize()?;
        check_record(&text)?;
        Ok(text)
    };
    record()?;
    let state_dir = provision_state_directory(state_path, true)?;
    let config_path = state_dir.join(CONFIG_NAME);
    let _lock = LifecycleLock::acquire(&state_dir, timeout, true)?;
    if config_path.exists() || state_dir.join(StateFile::Runtime.name()).exists() {
        return Err(Exit::error(
            ErrorCode::SandboxProvisioned,
            "sandbox is already provisioned",
        ));
    }
    write_json(&config_path, &record()?)
}

enum Found {
    /// No VM is recorded, or a start that was interrupted is over.
    Nothing,
    /// The recorded OpenVMM exited without a stop, and its runtime record is cleared.
    Exited,
    /// The VM runs under the runtime identity of the artifacts.
    Live(SavedVm, Process),
    /// The VM runs under another runtime identity, which differs in these parts.
    Mismatched(SavedVm, Process, Vec<IdentityPart>),
}

fn find_vm(lock: &mut LifecycleLock, artifacts: &Artifacts<'_>) -> Result<Found> {
    let Some(saved) = lock.locked().runtime().map_err(error_with_cause)? else {
        return Ok(Found::Nothing);
    };
    let process = match Process::open(&saved.process).map_err(|error| {
        Exit::error(
            ErrorCode::VmmIndeterminate,
            format!("cannot determine whether the OpenVMM process of the sandbox runs: {error}"),
        )
    })? {
        Opened::Running(process) => process,
        Opened::Exited(_) => {
            lock.clear_runtime()?;
            return Ok(Found::Exited);
        }
    };
    let runtime = artifacts.runtime_identity()?;
    let differences = saved.runtime.differences(&runtime);
    Ok(if differences.is_empty() {
        Found::Live(saved, process)
    } else {
        Found::Mismatched(saved, process, differences)
    })
}

/// Returns the parts of a runtime identity that `differences` names, as messages list them.
fn differing_parts(differences: &[IdentityPart]) -> String {
    let parts: Vec<&str> = differences.iter().map(|part| part.name()).collect();
    parts.join(", ")
}

/// Returns the error of a transition other than stop on a VM that another runtime identity than
/// the artifacts' started, which differs in `differences`: the CLI does not drive it, since it may
/// speak other contracts, and only its stop ends it.
fn mismatched(saved: &SavedVm, differences: &[IdentityPart]) -> Exit {
    Exit::error(
        ErrorCode::RuntimeMismatch,
        format!(
            "sandbox runs under another runtime identity than these artifacts, which differ in \
             {}, so it is not driven: stop it to terminate its OpenVMM process {} without a \
             guest shutdown",
            differing_parts(differences),
            saved.process.pid
        ),
    )
}

/// The running VM of a sandbox, and the capability with which its control session attaches.
pub(super) struct Running {
    /// The VM.
    pub(super) saved: SavedVm,
    /// The held, identity-verified process.
    pub(super) process: Process,
}

/// Returns the running VM of the sandbox in the locked store of `state_dir`, as exec requires it.
pub(super) fn running_vm(
    state_dir: &Path,
    lock: &mut LifecycleLock,
    artifacts: &Artifacts<'_>,
) -> Result<Running> {
    let found = found_vm(lock, artifacts)?;
    running(state_dir, found)
}

/// Finds the sandbox's VM as [`find_vm`] does, for an operation other than a start, which holds
/// no download lock of its own: while it reads the runtime identity of the artifacts, which only a
/// recorded launch needs, it holds the lock of their downloads, as [`Artifacts::hold`] says, so
/// that no download replaces them meanwhile. A sandbox that records no launch needs neither the
/// artifacts nor their root.
fn found_vm(lock: &mut LifecycleLock, artifacts: &Artifacts<'_>) -> Result<Found> {
    if lock.locked().runtime().map_err(error_with_cause)?.is_none() {
        return Ok(Found::Nothing);
    }
    let _hold = artifacts.hold()?;
    find_vm(lock, artifacts)
}

/// Returns the running VM that `found` describes in the locked store of `state_dir`, as exec and
/// stop require it, with its control capability.
fn running(state_dir: &Path, found: Found) -> Result<Running> {
    let (saved, process) = match found {
        Found::Live(saved, process) => (saved, process),
        Found::Nothing => {
            // A directory without the configuration of a sandbox holds no provisioned one, which
            // a start would report too, rather than one that is stopped.
            require_config(state_dir)?;
            return Err(Exit::error(
                ErrorCode::SandboxNotRunning,
                "sandbox is not running",
            ));
        }
        Found::Exited => {
            return Err(Exit::error(
                ErrorCode::SandboxExited,
                "sandbox runtime state is stale because the OpenVMM process is not running",
            ));
        }
        Found::Mismatched(saved, _, differences) => return Err(mismatched(&saved, &differences)),
    };
    Ok(Running { saved, process })
}

pub(super) fn runtime_for(
    artifacts: &Artifacts<'_>,
    config: &Config,
    identity: RuntimeIdentity,
) -> Result<Runtime> {
    let Located { dir, openvmm } = locate(artifacts.root)?;
    Ok(Runtime {
        openvmm,
        kernel: dir.artifact(KERNEL_NAME),
        initramfs: dir.initramfs(Guest::Alpine),
        identity,
        hypervisor: config.hypervisor().parse().map_err(error_with_cause)?,
        cpu_profile: config.cpu_profile().map(str::to_owned),
        windows_breakaway: false,
        options: LaunchOptions::default(),
    })
}

fn connect(saved: &SavedVm, artifacts: &Artifacts<'_>, timeout: f64) -> Result<Session> {
    let _hold = artifacts.hold()?;
    let config = Config::new(read_config(&saved.vm_dir.path().join(CONFIG_NAME))?)?;
    let runtime = runtime_for(artifacts, &config, artifacts.runtime_identity()?)?;
    Session::reattach(saved, &runtime, timeout)
}

/// Checks that `state_dir` holds the configuration of a provisioned sandbox: a directory without
/// it holds none, whatever else it holds.
pub(super) fn require_config(state_dir: &Path) -> Result {
    require_file(&state_dir.join(CONFIG_NAME), "sandbox configuration")
        .map_err(|error| Exit::error(ErrorCode::SandboxNotProvisioned, error.message()))
}

#[cfg(test)]
mod tests;
