//! Starting a managed sandbox and executing workloads in its running VM, and running one workload
//! in a VM of its own, without a state directory.

use std::cell::Cell;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Instant;

use serde_json::Value;

use super::directory::prepare_state_directory;
use super::outcome::{copy_openvmm_outcome, validate_outcome_destination};
use super::stop::StopOutcome;
use super::{
    CONFIG_NAME, Found, ProvisionConfig, connect, find_vm, mismatched, require_config, running_vm,
    runtime_for,
};
use crate::guest_restore::{GuestRestoreRecord, TransactionId};
use crate::hex::hex;
use crate::host::artifacts::compatibility::compatibility;
use crate::host::cli::artifacts::locate;
use crate::host::cli::deadline::{Deadline, RETRY_INTERVAL};
use crate::host::cli::download::Hold;
use crate::host::cli::exec_lock::ExecLock;
use crate::host::cli::output::ConsoleOutput;
use crate::host::cli::sandbox::lock::LifecycleLock;
use crate::host::cli::sandbox::state::{
    Config, RecordedDistro, RecordedScratch, Source, SourceMode, read_config, serialize_launch,
};
use crate::host::cli::sandbox::{
    Artifacts, Options, check_hypervisor, error_with_cause, export_tokens, path_string,
    refuse_own_files,
};
use crate::host::cli::session::{ExecRequest, ExecResult, Session, closes};
use crate::host::cli::shell::format_command;
use crate::host::cli::snapshots::Store;
use crate::host::cli::store::{self, StateFile};
use crate::host::cli::{Exit, Result, io_error, output, random_bytes};
use crate::host::config::{COMMAND_LINE_BUDGET, DiskCapture, RootConfig, UpperConfig, VmConfig};
use crate::host::platform;
use crate::host::process::{KILL_TIMEOUT, Process};
use crate::host::report::Report;
use crate::host::restore::{Attribution, RestoreError, RestoreEvidence};
use crate::host::restore_driver::{self, Cancel, ControlRestoreError, Workload};
use crate::host::runtime::{ArtifactIdentity, Runtime, RuntimeIdentity};
use crate::host::sandbox::distro::DISTRO_POLICY_REVISION;
use crate::host::sandbox::scratch::{CLAIM_RELEASE_WAIT, CheckedScratch};
use crate::host::session::{ExecEvent, SessionError};
use crate::host::snapshot::{OPENVMM_DIR, Snapshot, StorageGenerationId};
use crate::host::vm::{self, Launched, Prepared, SavedVm, VmDir, VmOutputs};
use crate::protocol::cmdline::{self, Parameter};
use crate::protocol::root::RootLayout;
use crate::protocol::v2::Outcome;
use crate::protocol::workload::WorkloadIdentity;
use crate::protocol::{self, HostMap, WorkloadEnvironment};
use crate::{ErrorCode, ErrorKind};

/// Starts a provisioned sandbox, as `start` does. A workload of a restored sandbox that does not
/// exit with status 0 fails the start with an error that names how it ended, or, if
/// `forward_status`, as `run --restore-snapshot` asks, ends it with [`Exit::Status`] of its
/// status, as `sandbox run` ends: 128 plus the signal's number for a workload that a signal ends.
pub(crate) fn start(
    state_path: &str,
    artifacts: &Artifacts<'_>,
    timeout: f64,
    forward_status: bool,
) -> Result {
    let deadline = Deadline::after(timeout);
    let state_dir = prepare_state_directory(state_path)?;
    super::retirement::before_reconcile(&state_dir, deadline)?;
    let gate = match read_config(&state_dir.join(CONFIG_NAME)) {
        Ok(record) => match Config::new(record)?.source()? {
            Some(source) if !source.is_instance() => {
                super::retirement::gate_source(&source, deadline)?
            }
            _ => None,
        },
        Err(_) => None,
    };
    let mut lock = LifecycleLock::acquire(&state_dir, timeout, false)?;
    lock.finish_retirement(deadline)?;
    lock.set_restore_gate(gate);
    start_locked(&state_dir, &mut lock, artifacts, timeout, forward_status)
}

/// Starts the sandbox of a locked state directory, as `_start` does, through the launch journal
/// of its store.
fn start_locked(
    state_dir: &Path,
    lock: &mut LifecycleLock,
    artifacts: &Artifacts<'_>,
    timeout: f64,
    forward_status: bool,
) -> Result {
    lock.require_startable()?;
    let config_path = state_dir.join(CONFIG_NAME);
    require_config(state_dir)?;
    let config = read_config(&config_path)?;
    // The release of a checkout without artifacts is downloaded before the runtime identity of a
    // recorded launch is read from their install metadata, and no download replaces them until
    // the start ends, once OpenVMM has read them, so that the runtime identity that the start
    // records is theirs. A configuration without a hypervisor is malformed, which reading it below
    // reports, and one of a hypervisor that this host's operating system cannot run, which a
    // provision that did not check it recorded, fails before anything is downloaded or launched.
    let _hold = match config.get("hypervisor").and_then(Value::as_str) {
        Some(hypervisor) => {
            check_hypervisor(hypervisor)?;
            Some(artifacts.ensure(hypervisor)?)
        }
        None => None,
    };
    match find_vm(lock, artifacts)? {
        Found::Nothing | Found::Exited => {}
        Found::Live(..) => {
            return Err(Exit::error(
                ErrorCode::SandboxRunning,
                "sandbox is already running or has stale runtime state",
            ));
        }
        Found::Mismatched(saved, _, differences) => return Err(mismatched(&saved, &differences)),
    }
    let config = Config::new(config)?;
    config.check()?;
    let source = config.source()?;
    let image = config.distro();
    let scratch_image = config.scratch();
    refuse_own_files(
        Some(("state directory", state_dir)),
        image.path(),
        scratch_image.as_deref(),
        config.export(),
        Some(&locate(artifacts.root)?),
    )?;
    // The view of each restore links the snapshot's files, which a share of the store would
    // give the guest to change.
    if let Some(source) = &source {
        refuse_own_files(
            Some(("snapshot store", &source.store)),
            image.path(),
            scratch_image.as_deref(),
            config.export(),
            None,
        )?;
    }
    let binding = config.distro_binding();
    let scratch_binding = config.scratch_binding()?;
    let distro = binding
        .check(&image, DISTRO_POLICY_REVISION)
        .map_err(binding_error)?;
    let scratch = match (scratch_binding, scratch_image) {
        (Some(scratch_binding), Some(scratch)) => Some(
            scratch_binding
                .check(&scratch, Instant::now() + CLAIM_RELEASE_WAIT)
                .map_err(binding_error)?,
        ),
        _ => None,
    };
    let vm_config = config.vm_config()?;
    check_command_line(&config, &vm_config)?;
    artifacts.require()?;
    let runtime = runtime_for(artifacts, &config, artifacts.launch_identity()?)?;
    let restore = source.as_ref().map(|source| Restore {
        source,
        identity: config.workload_identity(),
        forward_status,
    });
    let started = launch_locked(
        lock,
        &runtime,
        vm_config,
        restore,
        scratch,
        timeout,
        vm::spawn,
    );
    drop(distro);
    started
}

/// What a start restores in place of a cold boot: the named snapshot of a restored sandbox, and
/// the identity of the workload that the restore runs, and how a workload that does not exit with
/// status 0 ends it.
struct Restore<'a> {
    /// The snapshot and the workload, as the sandbox's configuration records them.
    source: &'a Source,
    /// The workload's UID and GID.
    identity: (u32, u32),
    /// Whether a workload that does not exit with status 0, such as one that a signal ends, ends
    /// the start with [`Exit::Status`] of its status, rather than with an error that names it.
    forward_status: bool,
}

/// Launches the VM of the sandbox of a locked state directory through the launch journal of its
/// store, with `spawn`: a cold boot of `config`, or a restore of `restore`, and commits it once
/// its guest is ready.
///
/// A restore holds its snapshot's lock from before it creates its view, which links the
/// snapshot's files into the state directory, until the start ends, past the restore-ready event
/// of the verified VM, or until the VM has verifiably exited: the lock first lets it remove the
/// view of an earlier start. It restores the snapshot's online processors and runs the restored
/// workload until it exits. A command that dies before the guest is ready leaves its journal,
/// whose recovery ends the VM, as for an interrupted cold boot. A start that cannot confirm that
/// its VM ended leaves the journal to the next command's recovery as well, and its lock goes with
/// the command.
///
/// A platform restore needs a fresh supplied scratch, so it refuses a restart after an earlier
/// view. A workload restart instead gets OpenVMM's fresh private copy and a new successor plan.
fn launch_locked(
    lock: &mut LifecycleLock,
    runtime: &Runtime,
    mut config: VmConfig,
    restore: Option<Restore<'_>>,
    scratch: Option<CheckedScratch>,
    timeout: f64,
    spawn: impl FnOnce(Prepared) -> crate::Result<Launched>,
) -> Result {
    if let Some(restore) = &restore {
        restore.source.require_clone()?;
    }
    let dir = VmDir::open(lock.locked().dir()).map_err(error_with_cause)?;
    if restore
        .as_ref()
        .is_some_and(|restore| !restore.source.is_workload())
        && matches!(&config.root, RootConfig::Layered(root)
            if matches!(root.upper, UpperConfig::Scratch { .. }))
        && fs::symlink_metadata(dir.path().join(OPENVMM_DIR)).is_ok()
    {
        return Err(Exit::error(
            ErrorCode::Unsupported,
            "an earlier start of this restored sandbox may have given its scratch image to a \
             guest, and a restore needs a fresh one; deprovision the sandbox and restore the \
             snapshot again with a fresh scratch image",
        ));
    }
    let store = restore
        .as_ref()
        .map(|restore| Store::open(&restore.source.store))
        .transpose()?;
    let held = match (&store, &restore) {
        (Some(store), Some(restore)) => {
            Some(store.lock(&restore.source.snapshot, Deadline::after(timeout))?)
        }
        _ => None,
    };
    let mut snapshot = None;
    if let Some(held) = &held {
        super::retirement::revalidate(&held.inspect()?, lock.restore_gate())?;
        held.remove_view(&dir)?;
        let opened = held.open()?;
        restore
            .as_ref()
            .expect("a held snapshot has a restore")
            .source
            .check_snapshot(&opened)?;
        config = restored_config(config, &opened);
        snapshot = Some(opened);
    }
    if let Some(capture) = config.boot.as_mut().and_then(|boot| boot.capture.as_mut())
        && let DiskCapture::Live {
            scratch: Some(_),
            generation_id,
            ..
        } = &mut capture.disks
    {
        loop {
            let fresh = StorageGenerationId::random().map_err(error_with_cause)?;
            if fresh != *generation_id {
                *generation_id = fresh;
                break;
            }
        }
    }
    lock.clear_outputs()?;
    let mut prepared = match snapshot
        .as_ref()
        .filter(|snapshot| snapshot.key().workload().is_some())
    {
        Some(snapshot) => {
            let capture = vm::CapturePlan::workload_restore(snapshot).map_err(error_with_cause)?;
            vm::create_with_capture(runtime, &config, snapshot, &dir, capture)
        }
        None => vm::create(runtime, &config, snapshot.as_ref(), &dir),
    }
    .map_err(error_with_cause)?;
    let activation = match (&snapshot, &restore) {
        (Some(_), Some(restore)) if !restore.source.is_workload() => {
            let record = prepared
                .guest_restore_record(TransactionId::from_bytes(random_bytes()?))
                .map_err(error_with_cause)?;
            // The guest takes its record, with the workload's identity, from its restore packet,
            // which OpenVMM seals before the first restored vCPU runs.
            let (uid, gid) = restore.identity;
            let identity = WorkloadIdentity {
                uid,
                gid,
                create_account: false,
            };
            let activation = protocol::encode_activation_record(&record, &identity)
                .map_err(|error| Exit::error(ErrorCode::Unsupported, error.into_message()))?;
            prepared
                .supply_activation_record(&activation)
                .map_err(error_with_cause)?;
            Some(record)
        }
        _ => None,
    };
    // OpenVMM opens a restore's scratch on Windows only while no other handle may write it, so
    // the claim's handle closes there, and the guard that OpenVMM inherits keeps the claim.
    #[cfg(windows)]
    let (scratch, guard) = match scratch {
        Some(scratch) if snapshot.is_some() => (None, Some(scratch.into_file())),
        scratch => (scratch, None),
    };
    #[cfg(windows)]
    for file in scratch
        .as_ref()
        .map(CheckedScratch::claim)
        .into_iter()
        .chain(&guard)
    {
        prepared.inherit(file.try_clone().map_err(Exit::from_os_error)?);
    }
    #[cfg(not(windows))]
    if let Some(scratch) = &scratch {
        prepared.inherit(scratch.file().try_clone().map_err(Exit::from_os_error)?);
    }
    let mut starting = lock
        .locked()
        .begin_launch(&prepared, &runtime.identity)
        .map_err(error_with_cause)?;
    let mut launched = match spawn(prepared) {
        Ok(launched) => launched,
        Err(error) => {
            drop(starting);
            // A spawn that could not confirm the end of its VM leaves it to the journal, whose
            // recovery ends the VM of a restore before the snapshot's lock goes.
            if held.is_some() {
                lock.locked()
                    .recover(Instant::now() + KILL_TIMEOUT)
                    .map_err(error_with_cause)?;
                lock.clear_runtime()?;
            }
            return Err(error_with_cause(error));
        }
    };
    let saved = SavedVm {
        vm_dir: dir,
        endpoint: launched.outputs.endpoint.clone(),
        capability: *launched.capability.as_bytes(),
        process: launched.process.reference().clone(),
        runtime: runtime.identity.clone(),
    };
    let maps = config.mapping_table();
    let mut stopping = false;
    // The restore driver's error of a restore that failed before its guest was ready.
    let mut failure = None;
    let ready = starting
        .record_process(&saved.process)
        .map_err(error_with_cause)
        .and_then(|()| match &restore {
            Some(restore) => restore_guest(
                &mut launched,
                activation.as_ref(),
                restore,
                &maps,
                timeout,
                &mut failure,
            ),
            _ => check_ready(&saved, runtime, timeout).and_then(|mut session| {
                if maps.is_empty() {
                    return Ok(());
                }
                session.map_host_paths(&maps, timeout).inspect_err(|error| {
                    if !matches!(error, Exit::Interrupted) {
                        match session.stop(timeout) {
                            Ok(()) => stopping = true,
                            Err(error) => output::print_stderr(&format!(
                                "warning: startup guest shutdown failed: {error}"
                            )),
                        }
                    }
                })
            }),
        });
    let Err(mut error) = ready else {
        return starting.commit(&saved).map_err(error_with_cause);
    };
    drop(starting);
    let grace = if stopping || matches!(error, Exit::EndpointClosed) {
        Deadline::after(timeout)
    } else {
        Deadline::after(0.0)
    };
    if let Err(wait) = super::stop::wait_for_exit(&launched.process, grace) {
        if !matches!(wait, Exit::Interrupted) {
            return Err(wait);
        }
        error = wait;
    }
    let now = Instant::now();
    let stopped = vm::stop(
        &launched.process,
        &launched.outputs,
        |_| false,
        now,
        now + KILL_TIMEOUT,
    )
    .map_err(error_with_cause)?;
    lock.locked()
        .recover(Instant::now() + KILL_TIMEOUT)
        .map_err(error_with_cause)?;
    lock.clear_runtime()?;
    // The VM has exited, which ends its claim of the scratch image and its use of the snapshot.
    drop((scratch, held));
    let report = stopped
        .report
        .map_err(|report| with_attribution(error_with_cause(report), failure.as_ref()))?;
    if stopped.self_exited && !stopping && !matches!(error, Exit::Interrupted) {
        return Err(exited_during_startup(
            report,
            failure.as_ref(),
            &launched.outputs.log,
        ));
    }
    Err(error)
}

/// The bytes at the end of OpenVMM's log in which the lines that [`log_tail`] quotes begin.
const LOG_TAIL_BYTES: u64 = 4096;

/// The most lines of OpenVMM's log that [`log_tail`] quotes.
const LOG_TAIL_LINES: usize = 12;

/// The start of the line that begins the fatal error with which OpenVMM ends a failed launch.
const FATAL_ERROR: &str = "fatal error: ";

/// Returns the error of a launch whose OpenVMM exited on its own before its guest was ready, with
/// the category and status of `report`, its outcome report, if it holds them, and what the
/// restore driver's error `restore`, if any, attributes the failure to, as [`with_attribution`]
/// adds it. Unless the report names an end of the guest's own, `success` or `guest-exit`, the
/// error ends with the end of OpenVMM's log at `log`, as [`log_tail`] reads it: an OpenVMM that
/// fails on its own, as one that cannot set up a disk does, says why only in its log, which a run
/// removes with its VM directory. A capture's launch reports its OpenVMM's exit so too.
pub(crate) fn exited_during_startup(
    report: Option<Report>,
    restore: Option<&RestoreError>,
    log: &Path,
) -> Exit {
    if report.as_ref().is_some_and(|report| {
        report.category.as_deref() == Some("guest-exit")
            && report.status_code == Some(i64::from(protocol::status::WORKLOAD_FREEZER_UNAVAILABLE))
    }) {
        return Exit::error(
            ErrorCode::Exited,
            "workload snapshots require an available guest cgroup v2 freezer \
             (guest-exit status 60)",
        );
    }
    let guest_ended = report
        .as_ref()
        .and_then(|report| report.category.as_deref())
        .is_some_and(|category| matches!(category, "success" | "guest-exit"));
    let detail = match report {
        Some(report) => match (report.category, report.status_code) {
            (Some(category), Some(status)) => format!(": {category} status {status}"),
            _ => String::new(),
        },
        None => " without an outcome report".to_owned(),
    };
    let error = with_attribution(
        Exit::error(
            ErrorCode::Exited,
            format!("OpenVMM exited during startup{detail}"),
        ),
        restore,
    );
    let tail = if guest_ended { None } else { log_tail(log) };
    match (error, tail) {
        (Exit::Error { code, message }, Some(tail)) => {
            Exit::error(code, format!("{message}; OpenVMM's log ends with: {tail}"))
        }
        (error, _) => error,
    }
}

/// Returns the end of OpenVMM's log at `path`, as the error of a launch that failed during
/// startup quotes it: of the lines that begin in its last [`LOG_TAIL_BYTES`] bytes, at most
/// [`LOG_TAIL_LINES`], from the last that begins OpenVMM's fatal error with `fatal error: `, or
/// else the last ones, without their trailing whitespace or the blank lines at their end. A
/// control character, which the guest may have written to the log, shows as Rust escapes it, such
/// as `\u{1b}`. A log that holds no text, whose last bytes begin no line, or that cannot be read,
/// has none, which leaves the error as it is.
fn log_tail(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let start = file.metadata().ok()?.len().saturating_sub(LOG_TAIL_BYTES);
    // The byte before the last bytes, if any, tells whether they begin a line: unless it ends
    // one, they begin with the rest of a line, which the tail leaves out.
    let from = start.saturating_sub(1);
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut bytes = Vec::new();
    file.take(start - from + LOG_TAIL_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    if start > 0 {
        let end = bytes.iter().position(|&byte| byte == b'\n')?;
        bytes.drain(..=end);
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines = text.lines().map(str::trim_end).collect::<Vec<_>>();
    let lines = match lines.iter().rposition(|line| line.starts_with(FATAL_ERROR)) {
        Some(fatal) => &lines[fatal..lines.len().min(fatal + LOG_TAIL_LINES)],
        None => {
            let end = lines.iter().rposition(|line| !line.is_empty())? + 1;
            &lines[end.saturating_sub(LOG_TAIL_LINES)..end]
        }
    };
    let end = lines.iter().rposition(|line| !line.is_empty())? + 1;
    let escape = |line: &&str| {
        line.chars()
            .map(|c| {
                if c.is_control() {
                    c.escape_debug().to_string()
                } else {
                    c.into()
                }
            })
            .collect::<String>()
    };
    Some(
        lines[..end]
            .iter()
            .map(escape)
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// Returns the error `error` of a restore that failed before its guest was ready, with the
/// restore driver's error `restore`, if it failed, and what its evidence, such as the guest's
/// status, attributes the failure to.
fn with_attribution(error: Exit, restore: Option<&RestoreError>) -> Exit {
    match (error, restore) {
        (Exit::Error { code, message }, Some(restore)) => {
            Exit::error(code, format!("{message}; {}", attributed(restore)))
        }
        (error, _) => error,
    }
}

/// Returns the message of the restore driver's `error`, with what its evidence attributes the
/// restore's failure to: the request, the host, the snapshot, or the guest's repair, or nothing
/// that it establishes.
fn attributed(error: &RestoreError) -> String {
    let attribution = match error.attribution {
        Attribution::Request => "attributed to the request",
        Attribution::Host => "attributed to the host",
        Attribution::Snapshot => "attributed to the snapshot",
        Attribution::Repair => "attributed to the guest's repair",
        Attribution::Unknown => "of unknown attribution",
    };
    format!("{error}, {attribution}")
}

/// Returns the error of a start whose distro layer or scratch image fails the check of its
/// binding: a binding that no longer holds needs a new provision, which verifies the layer and
/// binds the image again, while a scratch image that another sandbox claims, and a failure of the
/// host, do not. The error keeps its code.
fn binding_error(error: crate::Error) -> Exit {
    match error.kind() {
        ErrorKind::Io | ErrorKind::TimedOut => error.into(),
        _ => Exit::error(
            error.code(),
            format!(
                "{}; deprovision the sandbox and provision it again",
                error.message()
            ),
        ),
    }
}

/// Waits until the guest of a VM that starts answers on `endpoint`, which `launched`, the OpenVMM
/// process of the start, serves, or until OpenVMM exits, and returns the session, on which the
/// caller sends the guest what it needs before the launch commits. The guest's Ready names the
/// version of NVXC that it speaks, which the session requires.
fn check_ready(saved: &SavedVm, runtime: &Runtime, timeout: f64) -> Result<Session> {
    let mut session = Session::reattach(saved, runtime, timeout)?;
    session.ping(timeout)?;
    Ok(session)
}

/// Restores the guest of `launched` from its guest-restore `record` and runs the workload of
/// `restore` after the mapping table `maps`, through the blocking restore driver, within its own
/// budgets, which `timeout` seconds and Ctrl-C cut short, then forwards the workload's output
/// until it exits, which it must do with status 0 in those `timeout` seconds. Another status ends
/// the start with an error, or with [`Exit::Status`] of it if `restore` forwards it. A restore
/// that fails before its guest is ready fails with what its evidence attributes the failure to,
/// and keeps the restore driver's error in `failure`.
fn restore_guest(
    launched: &mut Launched,
    record: Option<&GuestRestoreRecord>,
    restore: &Restore<'_>,
    maps: &[HostMap],
    timeout: f64,
    failure: &mut Option<RestoreError>,
) -> Result {
    let workload = match &restore.source.mode {
        SourceMode::Platform { workload } => Some(Workload {
            exec: protocol::Workload {
                argv: workload.clone(),
                timeout_ms: 0,
                cwd: None,
                environment: WorkloadEnvironment::Default,
            },
            request_id: 1,
        }),
        SourceMode::Workload { .. } => None,
        SourceMode::Instance { .. } => {
            restore.source.require_clone()?;
            unreachable!("instance consumption is fenced")
        }
    };
    let deadline = Deadline::after(timeout);
    let cancel = Cancel::new(false);
    let restored = thread::scope(|scope| {
        // Dropping the sender, also as a panic unwinds, ends the watcher.
        let (_restoring, ended) = mpsc::channel::<()>();
        scope.spawn(|| {
            let ended = ended;
            while let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(RETRY_INTERVAL) {
                if platform::interrupted() || deadline.passed() {
                    cancel.store(true, Ordering::Release);
                }
            }
        });
        match (&workload, record) {
            (Some(workload), Some(record)) => {
                restore_driver::restore(launched, record, workload, maps, &cancel)
            }
            (None, None) => restore_driver::resume(launched, &cancel),
            _ => unreachable!("only a platform restore supplies activation"),
        }
    });
    // Closing the session at once can lose the workload's Start, so the start keeps the session
    // until the workload ends, reading its events in slices that let Ctrl-C through.
    let error = match restored {
        Ok(_) if workload.is_none() => return Ok(()),
        Ok(mut session) => {
            let workload = workload
                .as_ref()
                .expect("platform restores start a workload");
            let (mut stdout, mut stderr) = (ConsoleOutput::new(), ConsoleOutput::stderr());
            let ended = loop {
                if platform::interrupted() {
                    return Err(Exit::Interrupted);
                }
                let slice = deadline.slice_end(RETRY_INTERVAL);
                match session.next_exec_event(workload.request_id, Some(slice)) {
                    Ok(ExecEvent::Stdout(data)) => {
                        stdout.write_all(&data).map_err(Exit::from_os_error)?;
                    }
                    Ok(ExecEvent::Stderr(data)) => {
                        stderr.write_all(&data).map_err(Exit::from_os_error)?;
                    }
                    Ok(ExecEvent::Acknowledged(_)) => {}
                    Ok(ExecEvent::Exit {
                        category: Outcome::Exit,
                        status: 0,
                    }) => break Ok(Ok(())),
                    Ok(ExecEvent::Exit { status, .. }) if restore.forward_status => {
                        break Ok(Err(Exit::Status(status)));
                    }
                    Ok(ExecEvent::Exit { category, status }) => {
                        break Ok(Err(Exit::error(
                            ErrorCode::Other,
                            format!(
                                "the restored workload ended with {category:?} status {status}"
                            ),
                        )));
                    }
                    Ok(ExecEvent::Rejected { status, category }) => {
                        break Ok(Err(Exit::error(
                            ErrorCode::ExecRefused,
                            format!(
                                "the guest refused the restored workload: {category} ({status})"
                            ),
                        )));
                    }
                    Err(SessionError::TimedOut) if !deadline.passed() => {}
                    Err(_) if platform::interrupted() => return Err(Exit::Interrupted),
                    Err(error) => break Err(ControlRestoreError::Start(error)),
                }
            };
            let finished = stdout.finish().and_then(|()| stderr.finish());
            match ended {
                Ok(Ok(())) => return finished.map_err(Exit::from_os_error),
                Ok(Err(exit)) => return Err(exit),
                Err(error) => error,
            }
        }
        Err(_) if platform::interrupted() => return Err(Exit::Interrupted),
        Err(error) => error,
    };
    let code = match &error {
        _ if deadline.passed() => ErrorCode::TimedOut,
        ControlRestoreError::Machine(error) => match error.evidence {
            RestoreEvidence::Expired => ErrorCode::TimedOut,
            RestoreEvidence::Exited => ErrorCode::Exited,
            RestoreEvidence::Io | RestoreEvidence::HostFailure => ErrorCode::Io,
            _ => ErrorCode::Protocol,
        },
        ControlRestoreError::Maps(error) | ControlRestoreError::Start(error) => match error {
            SessionError::TimedOut => ErrorCode::TimedOut,
            // As for a cold start, a closed endpoint proves no exit, and gives OpenVMM its grace
            // to exit by itself before the start ends it. An endpoint that closes before it read
            // the end of the workload's input, which follows its Start, resets the stream.
            SessionError::ProcessExited | SessionError::Closed => return Err(Exit::EndpointClosed),
            SessionError::Io(error) if closes(error) => return Err(Exit::EndpointClosed),
            SessionError::Io(_) => ErrorCode::Io,
            _ => ErrorCode::Protocol,
        },
    };
    let message = match error {
        ControlRestoreError::Machine(error) => attributed(failure.insert(error)),
        error => error.to_string(),
    };
    Err(Exit::error(
        code,
        format!("snapshot restore failed: {message}"),
    ))
}

/// Runs a workload under exec admission. The lifecycle lock is released before connecting, so
/// a long workload cannot delay a stop.
///
/// Admission tries the sandbox's exec lock once at least, and retries it only before `wait`
/// seconds pass, even when a retry waited past them for the lifecycle lock, which
/// `response_timeout` bounds.
pub(crate) fn exec_workload(
    state_path: &str,
    artifacts: &Artifacts<'_>,
    request: &ExecRequest,
    response_timeout: f64,
    wait: f64,
) -> Result<ExecResult> {
    let busy = || {
        Exit::error(
            ErrorCode::SandboxBusy,
            "another exec in the sandbox is still in progress",
        )
    };
    let state_dir = prepare_state_directory(state_path)?;
    let deadline = Deadline::after(wait);
    let mut retry = false;
    let (_exec, running) = loop {
        let mut lock = LifecycleLock::acquire(&state_dir, response_timeout, false)?;
        super::retirement::refuse(lock.locked())?;
        require_config(&state_dir)?;
        if retry && deadline.passed() {
            return Err(busy());
        }
        if let Some(exec) = ExecLock::try_acquire(lock.locked())? {
            let running = running_vm(&state_dir, &mut lock, artifacts)?;
            break (exec, running);
        }
        drop(lock);
        retry = true;
        if !deadline.pause(RETRY_INTERVAL)? {
            return Err(busy());
        }
    };
    let mut session = connect(&running.saved, artifacts, response_timeout)?;
    session.exec(request, response_timeout)
}

/// Runs one workload in a VM of its own and stops the VM, as `sandbox run` does, and returns how
/// the workload ended, or nothing for a dry run, which launches nothing.
///
/// The VM is the one that `start` launches for the configuration that `provision` records for the
/// options of `provision`, with the distro layer `distro` at the path that `provision` records,
/// over `scratch`, the scratch image of an upper on scratch, as given, and with the options of
/// `options`: the run serializes that configuration and reads it back as `start` does, then
/// launches it as `start` does, but in a temporary VM directory rather than a state directory.
/// Before it downloads or launches anything, it refuses what `start` refuses of the configuration
/// and `exec` of `request`, after a missing artifact; it then refuses the shares that `start`
/// refuses, with its VM directory in place of a state directory, and those of the OpenVMM that it
/// runs, and prints the OpenVMM command as `>> COMMAND`.
///
/// Once nvx-init is ready and has mapped the shares, the run executes `request` over NVXC, asks
/// nvx-init to stop the VM, and waits up to `--timeout` seconds for the VM to exit before it
/// forces it down, as `stop` does: it terminates OpenVMM and waits up to `--timeout` seconds, and
/// at least [`KILL_TIMEOUT`], for it to exit, a wait that Ctrl-C ends. After Ctrl-C, it forces the
/// VM down at once, and waits [`KILL_TIMEOUT`] for it. A VM that exits before it is ready fails the
/// run as it fails `start`. Once the VM has exited, the run forwards OpenVMM's outcome report to
/// `--outcome-report`, if given, and removes the VM directory. A VM whose exit it cannot confirm
/// fails the run with `still-running`, after the workload's own failure, if any: the run then
/// removes the VM directory only if it terminated the VM, which runs no code of its own any
/// longer, even while it is stuck exiting. On Windows, the VM ends with the run, whatever ends
/// the run, as the job that owns a one-shot run's OpenVMM ensures. It holds `held`, the lock of
/// the downloads, until the VM is ready or has failed to be.
pub(crate) fn run(
    distro: &RecordedDistro,
    scratch: Option<&Path>,
    provision: &ProvisionConfig<'_>,
    artifacts: &Artifacts<'_>,
    options: &Options,
    request: &ExecRequest,
    held: Hold,
) -> Result<Option<ExecResult>> {
    let recorded = record(distro, scratch, provision).and_then(|config| {
        // As `start` does, refuse the user's own nvx_* tokens, and the command line that the
        // launch would refuse, such as one that holds double quotes.
        let vm_config = config.vm_config()?;
        check_command_line(&config, &vm_config)?;
        vm_config.check_command_line().map_err(error_with_cause)?;
        Session::exec_payload(request)?;
        Ok((config, vm_config))
    });
    // A run that its options refuse downloads nothing, and reports a missing artifact first.
    let hold = match recorded {
        Ok(_) => artifacts.ensure_under(held, provision.hypervisor)?,
        Err(_) => held,
    };
    artifacts.require()?;
    let (config, vm_config) = recorded?;
    let name = hex(&random_bytes::<RUN_NAME_RANDOM_BYTES>()?);
    let path = std::env::temp_dir().join(format!("{RUN_DIRECTORY}{name}"));
    refuse_own_files(
        Some(("VM directory", &path)),
        config.distro().path(),
        config.scratch().as_deref(),
        config.export(),
        Some(&locate(artifacts.root)?),
    )?;
    if !options.dry_run
        && let Some(report) = &options.outcome_report
    {
        validate_outcome_destination(report)?;
    }
    // A run never records or reattaches its VM, so it names no runtime identity of its artifacts.
    let identity = ArtifactIdentity::new(format!("unrecorded-run:{name}"))?;
    let runtime = runtime_for(
        artifacts,
        &config,
        RuntimeIdentity::new(
            identity.clone(),
            identity.clone(),
            identity,
            compatibility()?,
        ),
    )?;
    let images = if options.dry_run {
        None
    } else {
        let distro = config
            .distro_binding()
            .check(&config.distro(), DISTRO_POLICY_REVISION)
            .map_err(error_with_cause)?;
        let scratch = match (config.scratch_binding()?, config.scratch()) {
            (Some(binding), Some(scratch)) => Some(
                binding
                    .check(&scratch, Instant::now() + CLAIM_RELEASE_WAIT)
                    .map_err(error_with_cause)?,
            ),
            _ => None,
        };
        Some((distro, scratch))
    };
    if path.try_exists().map_err(Exit::from_os_error)? {
        return Err(Exit::error(
            ErrorCode::Io,
            "the temporary VM directory already exists",
        ));
    }
    #[cfg(windows)]
    if !options.dry_run {
        remove_abandoned_vm_directories(&std::env::temp_dir(), RUN_DIRECTORY);
    }
    vm::create_private_dir(&path).map_err(error_with_cause)?;
    let dir = VmDir::open(&path).map_err(error_with_cause)?;
    let timeout = options.timeout;
    let mut cleanup = true;
    // A diagnostic or an error of the run's own starts a line of its own after standard error
    // that the workload's output left open.
    let open_line = Cell::new(None);
    let end_line = || output::end_stderr_line(open_line.take().as_slice());
    let result = (|| {
        let mut prepared = vm::create(&runtime, &vm_config, None, &dir)
            .map_err(error_with_cause)?
            .for_foreground();
        let command = std::iter::once(path_string(&runtime.openvmm))
            .chain(prepared.arguments().iter().map(|argument| {
                argument.to_str().map(str::to_owned).ok_or_else(|| {
                    Exit::error(ErrorCode::Unsupported, "an OpenVMM argument is not Unicode")
                })
            }))
            .collect::<Result<Vec<_>>>()?;
        output::print_stdout(&format!(">> {}", format_command(&command)))
            .map_err(Exit::from_os_error)?;
        let Some((_, scratch)) = &images else {
            return Ok(None);
        };
        if let Some(scratch) = scratch {
            #[cfg(not(windows))]
            prepared.inherit(scratch.file().try_clone().map_err(Exit::from_os_error)?);
            #[cfg(windows)]
            prepared.inherit(scratch.claim().try_clone().map_err(Exit::from_os_error)?);
        }
        // The run holds its log until it returns, before it removes the VM directory, as OpenVMM
        // holds it until it exits, so that no other run takes the directory for an abandoned one.
        #[cfg(windows)]
        let _log = prepared.log().try_clone().map_err(Exit::from_os_error)?;
        let launched = vm::spawn(prepared).map_err(|error| {
            cleanup = error.kind() != ErrorKind::StillRunning;
            error_with_cause(error)
        })?;
        let saved = SavedVm {
            vm_dir: dir.clone(),
            endpoint: launched.outputs.endpoint.clone(),
            capability: *launched.capability.as_bytes(),
            process: launched.process.reference().clone(),
            runtime: runtime.identity.clone(),
        };
        let mut session = None;
        let ready = check_ready(&saved, &runtime, timeout).and_then(|ready| {
            let maps = vm_config.mapping_table();
            let session = session.insert(ready);
            if maps.is_empty() {
                Ok(())
            } else {
                session.map_host_paths(&maps, timeout)
            }
        });
        drop(hold);
        let started = ready.is_ok();
        let executed = ready.and_then(|()| {
            session
                .as_mut()
                .expect("a ready VM has a session")
                .exec(request, timeout)
        });
        open_line.set(executed.as_ref().ok().and_then(|result| result.stderr_end));
        // A failure that came before Ctrl-C is the workload's own; one that came after it may be
        // Ctrl-C's, as when the terminal's Ctrl-C also ends OpenVMM, which closes its endpoint.
        let ended_before_interrupt = !platform::interrupted();
        // A VM whose control endpoint closed is shutting down already.
        let requested = match session.take() {
            Some(mut session)
                if !matches!(executed, Err(Exit::Interrupted | Exit::EndpointClosed)) =>
            {
                Some(session.stop(timeout))
            }
            _ => None,
        };
        // So is one whose endpoint closed while it was asked to stop: it gets a stop's grace.
        let stopping = matches!(requested, Some(Ok(()) | Err(Exit::EndpointClosed)));
        let grace = if stopping || matches!(executed, Err(Exit::EndpointClosed)) {
            Deadline::after(timeout)
        } else {
            Deadline::after(0.0)
        };
        let mut executed = executed;
        // No record of the VM outlives the run, so it forces the VM down whatever ended the wait,
        // Ctrl-C included, which leaves the workload's own failure for the run to report below.
        match super::stop::wait_for_exit(&launched.process, grace) {
            Ok(_) | Err(Exit::Interrupted) => {}
            Err(error) => executed = Err(error),
        }
        let stopped = force_down(
            &launched.process,
            &launched.outputs,
            Deadline::after(timeout.max(KILL_TIMEOUT.as_secs_f64())),
        );
        // A run that Ctrl-C reached ends as interrupted, which is all that `main` reports of it, so
        // the run reports itself a failure of the workload that came before Ctrl-C, and below the
        // stop's.
        let interrupted = platform::interrupted();
        if interrupted
            && let Err(failure) = std::mem::replace(&mut executed, Err(Exit::Interrupted))
            && ended_before_interrupt
            && !matches!(failure, Exit::Interrupted)
        {
            end_line();
            failure.report();
        }
        let (self_exited, stopped) = match stopped {
            Ok(stopped) => stopped,
            Err(error) => {
                // A VM that a termination reached runs no code of its own any longer, even while
                // it is stuck exiting, as a second termination shows, so its directory can go;
                // one that no termination reached may still write there.
                cleanup = launched.process.kill().is_ok();
                if let Err(failure) = executed
                    && !matches!(failure, Exit::Interrupted)
                {
                    end_line();
                    failure.report();
                }
                if interrupted {
                    end_line();
                    error.report();
                    return Err(Exit::Interrupted);
                }
                return Err(error);
            }
        };
        cleanup = true;
        if let Some(report) = &options.outcome_report
            && let Err(error) = copy_openvmm_outcome(&launched.outputs.outcome, report)
        {
            end_line();
            error.report();
        }
        // Ctrl-C during the request ends the run as interrupted, which is no failed shutdown.
        if let Some(Err(error)) = &requested
            && !matches!(error, Exit::Interrupted)
        {
            end_line();
            output::print_stderr(&format!("warning: managed guest shutdown failed: {error}"));
        }
        if !started {
            let report = stopped.report.map_err(error_with_cause)?;
            if self_exited && !stopping && !matches!(executed, Err(Exit::Interrupted)) {
                return Err(exited_during_startup(report, None, &launched.outputs.log));
            }
        } else if executed.is_ok() && !self_exited {
            end_line();
            output::print_stderr("warning: OpenVMM was forcibly terminated after the run");
        }
        executed.map(Some)
    })();
    if cleanup && let Err(error) = remove_vm_directory(&dir) {
        end_line();
        output::print_stderr(&format!(
            "warning: cannot remove the temporary VM directory {}: {error}",
            dir.path().display()
        ));
    }
    if result.is_err() {
        end_line();
    }
    result
}

/// Forces down the VM of a run, whose verified process is `process`, once the run's grace has
/// passed, and returns whether OpenVMM exited before its termination, and what it left.
///
/// As `stop` does, it terminates OpenVMM and waits until `deadline` for it to exit, a wait that
/// Ctrl-C ends. Ctrl-C would end a wait that heeds it at once, so after Ctrl-C, before the stop or
/// during it, it terminates OpenVMM at once and waits [`KILL_TIMEOUT`] for it without heeding
/// Ctrl-C, as a run always did. An OpenVMM that has not exited by then fails the stop with
/// `still-running`.
fn force_down(
    process: &Process,
    outputs: &VmOutputs,
    deadline: Deadline,
) -> Result<(bool, vm::Stopped)> {
    match super::stop::force_exit(process, outputs, deadline) {
        Err(Exit::Interrupted) => {
            let now = Instant::now();
            vm::stop(process, outputs, |_| false, now, now + KILL_TIMEOUT)
                .map(|stopped| (stopped.self_exited, stopped))
                .map_err(error_with_cause)
        }
        forced => forced.map(|(outcome, stopped)| (outcome == StopOutcome::Graceful, stopped)),
    }
}

/// Returns the configuration that `provision` records for the options of `config`, with the
/// distro layer `distro` at the path that `provision` records, over `scratch`, the scratch image of
/// an upper on scratch, as given, as `start` reads it back and checks it, shares included.
fn record(
    distro: &RecordedDistro,
    scratch: Option<&Path>,
    config: &ProvisionConfig<'_>,
) -> Result<Config> {
    let scratch = RecordedScratch::new(scratch)?;
    read_record(&serialize_launch(distro, scratch.as_ref(), config, None)?)
}

/// Returns the configuration that `record`, a configuration that `provision` records, holds, as
/// `start` reads it back and checks it.
fn read_record(record: &str) -> Result<Config> {
    let config = Config::new(
        serde_json::from_str(record)
            .map_err(|error| Exit::error(ErrorCode::Other, error.to_string()))?,
    )?;
    config.check()?;
    Ok(config)
}

/// Refuses `record`, the configuration that `provision` is to record, if every start of its
/// sandbox would refuse it before it launches anything: its kernel command line, as
/// [`check_command_line`] refuses it, and the configuration's part of OpenVMM's command line.
/// A cold start renders that part as [`VmConfig::check_command_line_unreserved`] checks it,
/// whatever the names of its runtime and output files. The restore that starts a restored sandbox
/// renders no kernel command line, and the NIC of its snapshot rather than the configuration's, so
/// only the block paths of its root are checked, as [`VmConfig::check_block_paths`] checks them
/// for a restore.
pub(super) fn check_record(record: &str) -> Result {
    let config = read_record(record)?;
    let vm_config = config.vm_config()?;
    check_command_line(&config, &vm_config)?;
    match config.source()? {
        Some(_) => vm_config.check_block_paths(true),
        None => vm_config.check_command_line_unreserved(),
    }
    .map_err(error_with_cause)
}

/// Refuses `record`, the configuration that `provision` is to record for a sandbox that restores
/// `source`, if every restore of the snapshot would refuse it before it launches anything: if the
/// snapshot cannot restore the VM configuration that each start restores, as
/// [`restored_config`] gives it, whatever the runtime and the time of the restore, as
/// [`Snapshot::accepts_configuration`] checks it, such as memory outside the snapshot's range, an
/// image longer than its placeholder, or a scratch image of another geometry than its dormant
/// scratch's, and if the hypervisor that each start takes from `record` is not the snapshot's
/// backend, as [`Snapshot::accepts_hypervisor`] checks it. It reads the snapshot under its lock,
/// which it waits for until `timeout`, as each start does, and each start checks again, since the
/// store may hold another snapshot of the name by then.
pub(super) fn check_restore(record: &str, source: &Source, timeout: f64) -> Result {
    let config = read_record(record)?;
    let store = Store::open(&source.store)?;
    let held = store.lock(&source.snapshot, Deadline::after(timeout))?;
    let snapshot = held.open()?;
    source.check_snapshot(&snapshot)?;
    snapshot
        .accepts_configuration(&restored_config(config.vm_config()?, &snapshot))
        .map_err(error_with_cause)?;
    snapshot
        .accepts_hypervisor(config.hypervisor().parse().map_err(error_with_cause)?)
        .map_err(error_with_cause)
}

/// Returns `config`, the VM configuration of a restored sandbox, as each start restores
/// `snapshot` with it: without a boot, and with the processors that the snapshot has online, or
/// its whole capacity when it records none online at boot.
fn restored_config(mut config: VmConfig, snapshot: &Snapshot) -> VmConfig {
    let key = snapshot.key();
    config.boot = None;
    config.processors = match key.boot_processors() {
        0 => key.processors(),
        online => online,
    };
    config
}

/// Refuses the kernel command line that a start or a run of the sandbox of `config` launches, as
/// `vm`, its VM's configuration, renders it: one whose user's part holds a NUL, or a token that
/// the sandbox profile or the `--mount` option owns, an `nvx_*` or `virtfs_*` one, as Linux or
/// the guest's init reads it; one that, with the bootstrap tokens that OpenVMM appends for the
/// shares and a NUL, exceeds [`COMMAND_LINE_BUDGET`]; one from which the guest cannot read the
/// boot tokens of its root, as when the user's part adds a virtio-mmio device at the scratch
/// disk's base beside a RAM upper; and one that hides from Linux the tokens that OpenVMM appends
/// to it, with a `--` or an unclosed quote, as Linux reads them.
fn check_command_line(config: &Config, vm: &VmConfig) -> Result {
    if config.source()?.is_some_and(|source| source.is_workload()) {
        return Ok(());
    }
    let refused = |message: &str| Exit::error(ErrorCode::Unsupported, message);
    let user = config.cmdline().as_bytes();
    if user.contains(&0) {
        return Err(refused("kernel command line contains an embedded NUL"));
    }
    let guest = cmdline::init_tokens(user).map(|token| Parameter {
        name: token.name,
        value: token.value,
    });
    for Parameter { name, .. } in cmdline::parameters(user).chain(guest) {
        let owner = if name.starts_with(b"nvx_") || name.starts_with(b"nvx-") {
            "the sandbox profile"
        } else if name.starts_with(b"virtfs_") || name.starts_with(b"virtfs-") {
            "the sandbox --mount option"
        } else {
            continue;
        };
        let name = String::from_utf8_lossy(name);
        return Err(refused(&format!("{name} is owned by {owner}")));
    }
    let line = vm.kernel_command_line().map_err(error_with_cause)?;
    let shares = vm
        .filesystem
        .as_ref()
        .map_or(0, |plan| export_tokens(plan).len());
    if line.len() + shares + 1 > COMMAND_LINE_BUDGET {
        if config.workload().is_some() {
            return Err(refused(&format!(
                "sandbox kernel command line exceeds its {COMMAND_LINE_BUDGET}-byte x86 budget; \
                 shorten --workload-snapshot-hook or the other kernel parameters"
            )));
        }
        return Err(refused(&format!(
            "sandbox kernel command line exceeds its {COMMAND_LINE_BUDGET}-byte x86 budget; use \
             shorter arguments and kernel parameters"
        )));
    }
    RootLayout::parse(line.as_bytes()).map_err(|error| {
        refused(&format!(
            "sandbox kernel command line conflicts with the boot tokens of its root: {error}"
        ))
    })?;
    // Linux must read the tokens that OpenVMM appends, as it reads one after the line whose name
    // the user's part, which holds no `nvx_*` token, cannot spell.
    let appended = format!("{line} nvx_appended");
    if !matches!(
        cmdline::parameters(appended.as_bytes()).last(),
        Some(Parameter {
            name: b"nvx_appended",
            value: None
        })
    ) {
        return Err(refused(
            "sandbox kernel command line hides the tokens that OpenVMM appends to it",
        ));
    }
    Ok(())
}

/// The files that a sandbox's VM leaves in its VM directory besides staging files: OpenVMM's log
/// and outcome report, and its control socket on Linux.
const VM_FILES: [StateFile; 3] = [StateFile::Log, StateFile::Outcome, StateFile::Socket];

/// Removes the temporary VM directory of a run, with what its VM left in it, as
/// [`store::remove_vm_directory`] does: the [`VM_FILES`], and the staging file of a report that
/// OpenVMM did not finish writing. A directory that is gone already, as another run on Windows
/// removes one whose log nothing holds any longer, is removed.
fn remove_vm_directory(dir: &VmDir) -> Result {
    store::remove_vm_directory(dir, &VM_FILES.map(StateFile::name), |error, path| {
        io_error(ErrorCode::Io, &error, path)
    })
}

/// The name of a run's temporary VM directory, before the lowercase hexadecimal digits of
/// [`RUN_NAME_RANDOM_BYTES`] random bytes.
const RUN_DIRECTORY: &str = "nvx-sandbox-run-";

/// The random bytes of the name of a run's temporary VM directory, the 32 hexadecimal digits after
/// [`RUN_DIRECTORY`], whose 128 bits keep the VM directories of concurrent runs apart. `nvx run`
/// draws as many for its own directories, which `remove_abandoned_vm_directories` checks too.
const RUN_NAME_RANDOM_BYTES: usize = 16;

/// Removes the temporary VM directories in `parent` that runs left when they ended without
/// removing them, as a run that is terminated does, whose OpenVMM its job ends with it on Windows:
/// each directory whose name is `prefix` and the 32 lowercase hexadecimal digits of
/// [`RUN_NAME_RANDOM_BYTES`] random bytes, which is private to the user, as [`VmDir::open`]
/// requires, which holds nothing but what [`remove_vm_directory`] removes, and whose log no
/// process holds open any longer, as [`platform::log_released`] tells, neither the run, which
/// holds its log until it returns, nor its OpenVMM, which holds it until it exits. It leaves any
/// other directory as it is, such as one without a log, which a run creates before its log, or
/// one that holds a file of another name.
#[cfg(windows)]
pub(crate) fn remove_abandoned_vm_directories(parent: &Path, prefix: &str) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(digits) = name.to_str().and_then(|name| name.strip_prefix(prefix)) else {
            continue;
        };
        if !crate::hex::is_lower_hex(digits, 2 * RUN_NAME_RANDOM_BYTES) {
            continue;
        }
        // A link or another reparse point is no directory of a run, which `VmDir::open` refuses
        // too.
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(dir) = VmDir::open(&entry.path()) else {
            continue;
        };
        let Ok(files) = fs::read_dir(dir.path()) else {
            continue;
        };
        let nvx_files_only = files.into_iter().all(|file| {
            file.is_ok_and(|file| {
                file.file_name().to_str().is_some_and(|name| {
                    VM_FILES.iter().any(|owned| owned.name() == name)
                        || StateFile::owns_temporary(name)
                })
            })
        });
        if nvx_files_only
            && platform::log_released(&dir.path().join(StateFile::Log.name())).unwrap_or(false)
        {
            let _ = remove_vm_directory(&dir);
        }
    }
}

#[cfg(test)]
mod tests;
