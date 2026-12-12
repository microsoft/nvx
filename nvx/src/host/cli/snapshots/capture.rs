//! A blockless capture, kept in the ordinary launch journal until it ends.
//!
//! With `--net`, the capture VM has a NIC under the complete deny-all policy, and the snapshot
//! keeps the NIC and its address, without a policy: each restore installs a policy of its own on
//! it.

use std::fs;
use std::path::Path;
use std::time::Instant;

use super::{Name, Store};
use crate::ErrorCode;
use crate::host::cli::args::{Parser, Receiver, Spec, Syntax, choice, integer};
use crate::host::cli::cpu_profile::cold_boot_request;
use crate::host::cli::deadline::{Deadline, RETRY_INTERVAL};
use crate::host::cli::run::processors;
use crate::host::cli::sandbox::{
    Artifacts, HYPERVISORS, MAX_MEMORY_MIB, check_hypervisor, error_with_cause,
    exited_during_startup, hypervisor, wait_for_exit,
};
use crate::host::cli::session::closes;
use crate::host::cli::store::{
    LockedState, StateDir, StateFile, is_random_staging, is_u64_suffix, split_staging,
};
use crate::host::cli::{Exit, Result, check_interrupt, io_error, output};
use crate::host::config::{
    BlockGeometry, Boot, Capacity, CaptureConfig, ConsoleAttachment, DiskCapture, Invariants,
    MEMORY_BLOCK_MIB, NetworkConfig, RootConfig, VmConfig,
};
use crate::host::network::{Access, NetworkPolicy};
use crate::host::paths;
use crate::host::process::{Exited, KILL_TIMEOUT, Process};
use crate::host::runtime::{LaunchOptions, Runtime};
use crate::host::sandbox::LOGICAL_BLOCK_SIZE;
use crate::host::session::{ControlSession, SessionError};
use crate::host::snapshot::{DESCRIPTION_FILE, KEY_FILE, MIB, OPENVMM_DIR, finish_capture};
use crate::host::transport;
use crate::host::vm::{self, Prepared, VmDir, VmOutputs};
use crate::host::vm_directory;
use crate::net::Ipv4Cidr;
use crate::protocol::view::{MachineIdMode, View};

/// The capture command parser.
const CAPTURE_SYNTAX: Syntax = Syntax {
    command: "snapshot capture",
    arguments: "[-h] --store-dir PATH [OPTIONS] NAME",
    help: "\
Capture a blockless VM before any workload or layered root exists.
The store's next capture command ends an interrupted attempt; it never resumes it.

positional arguments:
  NAME                  a new snapshot name

options:
  -h, --help            show this help message and exit
  --store-dir PATH      private named snapshot store; its parent must exist
  --hypervisor {auto,whp,kvm,mshv}
  --cpu-profile ID      OpenVMM CPU profile (default: auto)
  --processors COUNT   boot processors: 1, 2, 4 or 8 (default: 1)
  --processor-capacity COUNT
                        processor capacity, at least the boot processors
                        (default: boot processors)
  --memory-mib MIB      boot RAM, a multiple of 128 (default: 256)
  --memory-capacity-mib MIB
                        RAM capacity, a multiple of 128 of at least boot RAM
                        (default: boot RAM)
  --image-capacity-mib MIB
                        longest restore image (default: 1024)
  --scratch-mib MIB     dormant scratch length (default: 64)
  --net IPV4/PREFIX     a NIC at this address, which the snapshot keeps for its
                        restores, under a deny-all policy that each restore
                        replaces with its own (default: none)
  --timeout SECONDS    positive whole seconds for launch, capture and exit,
                        and each lock wait (default: 60)",
};

/// Capture's small, fixed option set.
const OPTIONS: [Spec; 11] = [
    Spec::one("--store-dir"),
    Spec::one("--hypervisor"),
    Spec::one("--cpu-profile"),
    Spec::one("--processors"),
    Spec::one("--processor-capacity"),
    Spec::one("--memory-mib"),
    Spec::one("--memory-capacity-mib"),
    Spec::one("--image-capacity-mib"),
    Spec::one("--scratch-mib"),
    Spec::one("--net"),
    Spec::one("--timeout"),
];

/// Inputs of one capture, with no workload, mounts or caller command-line tokens.
pub(in crate::host::cli) struct Options {
    /// The private store.
    store_dir: String,
    /// The required name, filled by the parser.
    name: Option<Name>,
    /// The selected backend.
    hypervisor: &'static str,
    /// The requested CPU profile, which [`cold_boot_request`] accepts.
    cpu_profile: Option<String>,
    /// Boot processors and optional capacity.
    processors: u32,
    /// Maximum processors.
    processor_capacity: Option<u32>,
    /// Boot memory.
    memory_mib: u64,
    /// Maximum memory.
    memory_capacity_mib: Option<u64>,
    /// Maximum restore image size.
    image_mib: u64,
    /// Dormant scratch size.
    scratch_mib: u64,
    /// The address of the VM's NIC, if it has one.
    net: Option<Ipv4Cidr>,
    /// Bounded operation time.
    timeout: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            store_dir: String::new(),
            name: None,
            hypervisor: "auto",
            cpu_profile: None,
            processors: 1,
            processor_capacity: None,
            memory_mib: 256,
            memory_capacity_mib: None,
            image_mib: 1024,
            scratch_mib: 64,
            net: None,
            timeout: 60,
        }
    }
}

impl Receiver for Options {
    fn take(&mut self, name: &'static str, value: Option<&str>) -> std::result::Result<(), String> {
        let value = value.unwrap_or_default();
        match name {
            "NAME" => {
                self.name =
                    Some(Name::try_from(value.to_owned()).map_err(|error| error.to_string())?)
            }
            "--store-dir" => self.store_dir = value.to_owned(),
            "--hypervisor" => self.hypervisor = choice(value, &HYPERVISORS)?,
            "--cpu-profile" => self.cpu_profile = Some(cold_boot_request(value)?),
            "--processors" | "--processor-capacity" => {
                let count = processors(value)?;
                if name == "--processors" {
                    self.processors = count;
                } else {
                    self.processor_capacity = Some(count);
                }
            }
            "--memory-mib" => self.memory_mib = integer(value, 1..=MAX_MEMORY_MIB)?,
            "--memory-capacity-mib" => {
                self.memory_capacity_mib = Some(integer(value, 1..=MAX_MEMORY_MIB)?)
            }
            "--image-capacity-mib" => self.image_mib = integer(value, 1..=MAX_MEMORY_MIB)?,
            "--scratch-mib" => self.scratch_mib = integer(value, 1..=MAX_MEMORY_MIB)?,
            "--net" => self.net = Some(Ipv4Cidr::parse(value)?),
            "--timeout" => self.timeout = integer(value, 1..=u32::MAX)?,
            _ => unreachable!("the capture parser has a fixed option set"),
        }
        Ok(())
    }
}

/// Parses the options of a capture, which follow `capture`.
pub(in crate::host::cli) fn parse(arguments: &[String]) -> Result<(Options, Vec<String>)> {
    let mut options = Options::default();
    let extras = Parser::new(&OPTIONS, &[Spec::one("NAME")])
        .parse(arguments, &mut options)
        .map_err(|stop| Exit::from_stop(stop, &CAPTURE_SYNTAX))?;
    if options.store_dir.is_empty() {
        return Err(Exit::usage(
            &CAPTURE_SYNTAX,
            ErrorCode::ArgumentMissing,
            "--store-dir is required".to_owned(),
        ));
    }
    Ok((options, extras))
}

/// Uses the identified artifacts, never an unlabelled OpenVMM override or a downloaded substitute.
/// Refuses a `--hypervisor` that this host's operating system cannot run, as
/// [`check_hypervisor`] does, and resources that no capture takes, as [`check_resources`] does,
/// before it creates the store.
pub(in crate::host::cli) fn run(root: Option<&str>, options: Options) -> Result {
    check_hypervisor(options.hypervisor)?;
    check_resources(&options)?;
    {
        let store = create_store(&options)?;
        let deadline = Deadline::after(f64::from(options.timeout));
        let _lock = store.root.lock(deadline)?;
        remove_capture(&store, deadline)?;
    }
    let artifacts = Artifacts { root };
    let _hold = artifacts.hold()?;
    let [openvmm, kernel, initramfs] = artifacts.require()?;
    let runtime = Runtime {
        openvmm: openvmm.into(),
        kernel: kernel.into(),
        initramfs: initramfs.into(),
        identity: artifacts.launch_identity()?,
        hypervisor: hypervisor(options.hypervisor).parse()?,
        cpu_profile: options.cpu_profile.clone(),
        windows_breakaway: false,
        options: LaunchOptions::default(),
    };
    capture(&options, &runtime, |prepared| {
        Ok(vm::spawn(prepared)?.process)
    })?;
    output::print_stdout("Snapshot captured").map_err(Exit::from_os_error)
}

/// Refuses, as [`ErrorCode::Unsupported`] in terms of the options, the resources that
/// [`CaptureConfig::check`] and a fresh capture's kernel command line would refuse in
/// `vm::create`, after the store exists: a processor capacity below the boot processors, boot
/// memory or a memory capacity that is not a multiple of [`MEMORY_BLOCK_MIB`], and a memory
/// capacity below the boot memory. The memory capacity defaults to the boot memory, so
/// `--memory-mib` alone answers for a default one.
fn check_resources(options: &Options) -> Result {
    let refused = |message: String| Err(Exit::error(ErrorCode::Unsupported, message));
    if let Some(capacity) = options.processor_capacity
        && capacity < options.processors
    {
        return refused(format!(
            "--processor-capacity {capacity} is below --processors {}",
            options.processors
        ));
    }
    if !options.memory_mib.is_multiple_of(MEMORY_BLOCK_MIB) {
        return refused(format!(
            "--memory-mib {} is not a multiple of {MEMORY_BLOCK_MIB} MiB",
            options.memory_mib
        ));
    }
    if let Some(capacity) = options.memory_capacity_mib {
        if !capacity.is_multiple_of(MEMORY_BLOCK_MIB) {
            return refused(format!(
                "--memory-capacity-mib {capacity} is not a multiple of {MEMORY_BLOCK_MIB} MiB"
            ));
        }
        if capacity < options.memory_mib {
            return refused(format!(
                "--memory-capacity-mib {capacity} is below --memory-mib {}",
                options.memory_mib
            ));
        }
    }
    Ok(())
}

/// Creates the store that `--store-dir` names, or opens it if it exists, where the option resolves
/// as `provision` resolves the state directory that it creates, with [`paths::resolve_to_create`]:
/// a `..` after a missing directory cancels that directory, and a link names its target, as
/// `snapshot restore` resolves its `--store-dir`. A path that does not resolve fails as an I/O
/// error that names it.
fn create_store(options: &Options) -> Result<Store> {
    let path = Path::new(&options.store_dir);
    let store =
        paths::resolve_to_create(path).map_err(|error| io_error(ErrorCode::Io, &error, path))?;
    Store::create(&store)
}

/// Runs a single launch. The spawn callback consumes exactly the journaled preparation.
fn capture(
    options: &Options,
    runtime: &Runtime,
    spawn: impl FnOnce(Prepared) -> crate::Result<Process>,
) -> Result {
    let store = create_store(options)?;
    let deadline = Deadline::after(f64::from(options.timeout));
    // This persistent outer lock protects removal of the inner VM directory and its lock file.
    let _capture_lock = store.root.lock(deadline)?;
    remove_capture(&store, deadline)?;
    let name = options
        .name
        .as_ref()
        .expect("the parser requires a snapshot name");
    let named = store.lock(name, deadline)?;
    match fs::symlink_metadata(&named.dir) {
        Ok(_) => {
            return Err(Exit::error(
                ErrorCode::Io,
                "the named snapshot already exists",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(ErrorCode::Io, &error, &named.dir)),
    }
    let state = StateDir::create(&store.root.dir().join("capture"))?;
    let mut locked = state.lock(deadline)?;
    let dir = VmDir::open(state.dir())?;
    let mut geometry = disk_geometry(&dir)?;
    // The parser bounds both lengths by MAX_MEMORY_MIB, whose bytes fit in a u64.
    geometry.length = options.image_mib * MIB;
    let config = VmConfig {
        processors: options.processors,
        memory_mib: options.memory_mib,
        root: RootConfig::Blockless,
        view: View {
            hostname: b"nvx-capture".to_vec(),
            machine_id: MachineIdMode::Image,
        },
        // The complete deny-all policy is the one that a restore may replace with its own.
        network: options.net.map(|address| NetworkConfig {
            guest_network: Some(address),
            policy: NetworkPolicy::new(Access::Deny),
        }),
        filesystem: None,
        console: ConsoleAttachment::Disconnected,
        boot: Some(Boot {
            memory_capacity_mib: None,
            command_line: "nvx_sandbox=1".to_owned(),
            capture: Some(CaptureConfig {
                disks: DiskCapture::Fresh {
                    image: geometry,
                    scratch: BlockGeometry {
                        length: options.scratch_mib * MIB,
                        ..geometry
                    },
                },
                processors: Capacity {
                    boot: u64::from(options.processors),
                    capacity: u64::from(options.processor_capacity.unwrap_or(options.processors)),
                },
                memory: Capacity {
                    boot: options.memory_mib,
                    capacity: options.memory_capacity_mib.unwrap_or(options.memory_mib),
                },
                invariants: Invariants::new(),
            }),
        }),
    };
    let prepared = vm::create(runtime, &config, None, &dir)?;
    let context = prepared
        .capture_context()
        .cloned()
        .expect("boot.capture was checked");
    let capability = *prepared.capability().as_bytes();
    let outputs = prepared.outputs().clone();
    let mut launch = locked.begin_launch(&prepared, &runtime.identity)?;
    check_interrupt()?;
    let process = spawn(prepared).map_err(error_with_cause)?;
    let result = (|| {
        launch
            .record_process(process.reference())
            .map_err(error_with_cause)?;
        drop(launch);
        request_and_wait(&process, &outputs, &capability, deadline)
    })();
    let exited = match result {
        Ok(exited) => exited,
        Err(Exit::Interrupted) => return Err(Exit::Interrupted),
        Err(error) => {
            // OpenVMM closes its control session as it ends the VM, as one that refuses its
            // configuration does: as a start does, the capture lets it exit on its own until the
            // deadline, and then fails as such a start fails, with OpenVMM's report and log.
            let ended = error.code() == Some(ErrorCode::Exited);
            if ended && let Err(Exit::Interrupted) = wait_for_exit(&process, deadline) {
                return Err(Exit::Interrupted);
            }
            let now = Instant::now();
            let cleanup_failed = |cleanup: crate::Error| {
                Exit::error(
                    cleanup.code(),
                    format!(
                        "{}; ending its capture VM failed: {}",
                        error.message().unwrap_or_default(),
                        error_with_cause(cleanup).message().unwrap_or_default()
                    ),
                )
            };
            let stopped = vm::stop(&process, &outputs, |_| false, now, now + KILL_TIMEOUT)
                .map_err(cleanup_failed)?;
            let report = stopped.report.map_err(cleanup_failed)?;
            if stopped.self_exited && ended {
                return Err(exited_during_startup(report, None, &outputs.log));
            }
            return Err(error);
        }
    };
    check_interrupt()?;
    finish_capture(&dir, &context, &exited).map_err(error_with_cause)?;
    check_interrupt()?;
    let staged = named.stage()?;
    let publication: Result = (|| {
        for entry in [KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR] {
            fs::rename(dir.path().join(entry), staged.dir().join(entry))
                .map_err(|error| io_error(ErrorCode::Io, &error, &dir.path().join(entry)))?;
        }
        named.publish(staged.clone())?;
        Ok(())
    })();
    if let Err(error) = publication {
        return Err(match fs::remove_dir_all(staged.dir()) {
            Ok(()) => error,
            Err(cleanup) if cleanup.kind() == std::io::ErrorKind::NotFound => error,
            Err(cleanup) => Exit::error(
                ErrorCode::Io,
                format!(
                    "{}; cannot remove capture staging {}: {cleanup}",
                    error.message().unwrap_or_default(),
                    staged.dir().display()
                ),
            ),
        });
    }
    drop(locked);
    drop(process);
    remove_capture(&store, Deadline::after(KILL_TIMEOUT.as_secs_f64())).map_err(|error| {
        Exit::error(
            error.code().unwrap_or(ErrorCode::Io),
            format!(
                "snapshot was published; capture VM cleanup failed: {}",
                error.message().unwrap_or_default()
            ),
        )
    })
}

/// The probe file through which [`disk_geometry`] reads the block geometry of a VM's filesystem.
const GEOMETRY_PROBE: &str = "geometry.raw";

/// Reads the geometry through the existing block-device helper on this VM's filesystem.
fn disk_geometry(dir: &VmDir) -> Result<BlockGeometry> {
    let path = dir.path().join(GEOMETRY_PROBE);
    let file = crate::host::platform::create_new(&path)
        .map_err(|error| io_error(ErrorCode::Io, &error, &path))?;
    // One logical block is the shortest length that `block_geometry` accepts.
    file.set_len(u64::from(LOGICAL_BLOCK_SIZE))
        .map_err(|error| io_error(ErrorCode::Io, &error, &path))?;
    let geometry = crate::host::sandbox::block_geometry(&file, &path, "capture probe")?;
    drop(file);
    fs::remove_file(&path).map_err(|error| io_error(ErrorCode::Io, &error, &path))?;
    Ok(geometry)
}

/// Marks, as an empty file, a capture directory whose launch journal proved it owned, until its
/// removal ends.
///
/// Recovery deletes the journal before the directory's other files go, so this marker keeps them
/// owned when their removal fails or is interrupted partway.
const REMOVING: &str = "removing";

/// Normal launch recovery must prove exit before the reserved capture directory can be removed.
fn remove_capture(store: &Store, deadline: Deadline) -> Result {
    let path = store.root.dir().join("capture");
    let state = match StateDir::open(&path) {
        Ok(state) => state,
        Err(error) if error.code() == Some(ErrorCode::NotFound) => return Ok(()),
        Err(error) => return Err(error),
    };
    let journaled = state
        .path(StateFile::Journal)
        .try_exists()
        .map_err(Exit::from_os_error)?;
    let marker = path.join(REMOVING);
    // Only the empty regular file that a removal creates proves ownership.
    let marked = match fs::symlink_metadata(&marker) {
        Ok(metadata) => metadata.file_type().is_file() && metadata.len() == 0,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(Exit::from_os_error(error)),
    };
    let owned = journaled || marked;
    for entry in fs::read_dir(&path).map_err(Exit::from_os_error)? {
        let entry = entry.map_err(Exit::from_os_error)?;
        let name = entry.file_name();
        let known = StateFile::ALL.iter().any(|file| name == file.name())
            || [
                GEOMETRY_PROBE,
                vm::CAPTURE_IMAGE,
                vm::CAPTURE_SCRATCH,
                vm_directory::CONSOLE,
                KEY_FILE,
                DESCRIPTION_FILE,
                OPENVMM_DIR,
            ]
            .iter()
            .any(|file| name == *file)
            || (marked && name == REMOVING)
            || name.to_str().is_some_and(|name| {
                name.starts_with(".openvmm") || (owned && capture_temporary(name))
            });
        let empty_lock = name == StateFile::Lock.name()
            && entry.metadata().map_err(Exit::from_os_error)?.len() == 0;
        if !known || name == StateFile::Config.name() || (!owned && !empty_lock) {
            return Err(Exit::error(
                ErrorCode::Io,
                format!(
                    "refusing to remove unowned capture content {}",
                    entry.path().display()
                ),
            ));
        }
    }
    if journaled {
        if !marked {
            crate::host::platform::create_new(&marker)
                .map_err(|error| io_error(ErrorCode::Io, &error, &marker))?;
        }
        // An earlier attempt may have created the marker without making it durable.
        crate::host::platform::sync_dir(&path).map_err(error_with_cause)?;
    }
    let locked: LockedState = state.lock(deadline)?;
    if locked.runtime()?.is_some() {
        return Err(Exit::error(
            ErrorCode::Io,
            "a capture directory cannot hold a committed VM",
        ));
    }
    for entry in fs::read_dir(&path).map_err(Exit::from_os_error)? {
        let entry = entry.map_err(Exit::from_os_error)?;
        let name = entry.file_name();
        if name == StateFile::Lock.name() || name == REMOVING {
            continue;
        }
        let kind = entry.file_type().map_err(Exit::from_os_error)?;
        let entry = entry.path();
        let removed = if kind.is_dir() {
            fs::remove_dir_all(&entry)
        } else {
            fs::remove_file(&entry)
        };
        removed.map_err(|error| io_error(ErrorCode::Io, &error, &entry))?;
    }
    if owned {
        crate::host::platform::sync_dir(&path).map_err(error_with_cause)?;
        fs::remove_file(&marker).map_err(|error| io_error(ErrorCode::Io, &error, &marker))?;
    }
    drop(locked);
    fs::remove_dir_all(&path).map_err(|error| io_error(ErrorCode::Io, &error, &path))
}

fn capture_temporary(name: &str) -> bool {
    if is_random_staging(name) {
        return true;
    }
    let Some((file, suffix)) = split_staging(name) else {
        return false;
    };
    [
        StateFile::Journal.name(),
        StateFile::Capability.name(),
        StateFile::Outcome.name(),
        KEY_FILE,
        DESCRIPTION_FILE,
    ]
    .contains(&file)
        && is_u64_suffix(suffix)
}

/// Uses authentication and the actual held process, never the capture acknowledgement as exit.
///
/// Until the VM exits, which ends the control session, it reads the session too: the guest agent
/// reports there a capture that took no snapshot, after which the guest runs on, and that report
/// fails the capture at once.
fn request_and_wait(
    process: &Process,
    outputs: &VmOutputs,
    capability: &[u8; crate::protocol::CAPABILITY_LEN],
    deadline: Deadline,
) -> Result<Exited> {
    let until = deadline.instant();
    let transport = transport::connect_verified(&outputs.endpoint, process.reference(), until);
    check_interrupt()?;
    let attached = ControlSession::attach(transport.map_err(error_with_cause)?, capability, until);
    check_interrupt()?;
    let mut session = attached.map_err(control_error)?;
    let requested = session.capture(false, until);
    check_interrupt()?;
    let request_id = requested.map_err(control_error)?;
    let mut session = Some(session);
    loop {
        check_interrupt()?;
        let step = deadline.slice_end(RETRY_INTERVAL);
        if deadline.passed() {
            return Err(Exit::error(
                ErrorCode::TimedOut,
                "capture VM did not exit before its deadline",
            ));
        }
        let wait = match session
            .as_mut()
            .map(|session| session.capture_report(request_id, step))
        {
            Some(Ok(())) => Instant::now(),
            Some(Err(error @ SessionError::Protocol(_))) => return Err(control_error(error)),
            Some(Err(_)) => {
                session = None;
                step
            }
            None => step,
        };
        let exited = process.wait(wait).map_err(Exit::from_os_error)?;
        if let Some(exited) = exited {
            if deadline.passed() {
                return Err(Exit::error(
                    ErrorCode::TimedOut,
                    "capture VM exit was not confirmed before its deadline",
                ));
            }
            return Ok(exited);
        }
    }
}

/// Keeps control failures explicit, including the distinction between timeout and I/O. A session
/// that OpenVMM closed or broke, as it does once it ends, fails with `exited`, as one whose
/// OpenVMM had exited does.
fn control_error(error: SessionError) -> Exit {
    let code = match &error {
        SessionError::TimedOut => ErrorCode::TimedOut,
        SessionError::Closed | SessionError::ProcessExited => ErrorCode::Exited,
        SessionError::Io(error) if closes(error) => ErrorCode::Exited,
        SessionError::Io(_) | SessionError::Refused(_) => ErrorCode::Io,
        _ => ErrorCode::Protocol,
    };
    Exit::error(code, format!("capture control failed: {error}"))
}

#[cfg(test)]
mod tests;
