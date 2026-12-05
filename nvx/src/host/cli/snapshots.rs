//! Named clone and consuming snapshots, exclusive locks, and the `snapshot` command.
//!
//! Names map to hexadecimal directory names under `snapshots/`. Each published directory
//! contains only the strict snapshot's three entries; its lock stays under `locks/`.
//! Completed private directories under `staging/` publish with one non-replacing rename.
//!
//! Each start of a restored sandbox links the snapshot's files into the sandbox's view of it
//! under the snapshot's lock, which [`LockedSnapshot::remove_view`] also takes to remove the
//! view.
//!
//! `snapshot capture` publishes a named snapshot, as [`capture`] describes. `snapshot restore`
//! either provisions a reusable clone or transfers an instance into one persistent sandbox.
//! Only clone starts may restore their source again; consumed instances are spent after exit.
//! The sandbox's NIC comes from the snapshot, which `snapshot capture --net` gives one, so a
//! restore takes no `--net`: the network options of a restore of a snapshot with a NIC are the
//! restore's own policy, at the NIC's address, as for `run --restore-snapshot`, and a snapshot
//! without a NIC takes none.

pub(super) mod capture;
#[cfg(target_os = "linux")]
pub(in crate::host::cli) mod transfer;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::args::{Parser, Receiver, Spec, Syntax, choice};
use super::deadline::Deadline;
use super::sandbox::state::SourceMode;
use super::sandbox::{self, Source};
use super::session::{ExecRequest, Session};
use super::store::{LockedState, StateDir};
use super::{Exit, Result, io_error, temporary_path};
use crate::hex::{hex, is_lower_hex};
use crate::host::config::NicConfig;
use crate::host::sandbox::options::SandboxOperation;
use crate::host::snapshot::{
    OPENVMM_DIR, Snapshot, SnapshotArtifact, SnapshotManifest, SnapshotTier, StorageGenerationId,
    StoredSnapshot,
};
use crate::host::vm::VmDir;
use crate::host::{filesystem, paths, platform};
use crate::{Error, ErrorCode};

/// The parser of the snapshot command.
const SYNTAX: Syntax = Syntax {
    command: "snapshot",
    arguments: "[-h] {capture,restore,release} ...",
    help: "\
positional arguments:
  {capture,restore,release}
    capture   capture a named snapshot
    restore   restore a managed sandbox from a named snapshot
    release   reconcile a consumed-name reservation after STATE is gone

options:
  -h, --help  show this help message and exit",
};

const RELEASE_SYNTAX: Syntax = Syntax {
    command: "snapshot release",
    arguments: "[-h] --store-dir PATH [--timeout TIMEOUT] NAME",
    help: "\
Release a consumed-name reservation only when its original STATE is proven
gone or no longer carries its transaction. A live or uncertain STATE keeps
the reservation: stop and deprovision it, never delete retained STATE.
This never deletes a named checkpoint and has no force option.

positional arguments:
  NAME                  the reserved snapshot name

options:
  -h, --help            show this help message and exit
  --store-dir PATH      the named snapshot store
  --timeout TIMEOUT     bounded name-lock wait, in seconds (default: 10)",
};

/// The name by which usage errors refer to the operation of the snapshot command.
const OPERATION: &str = "snapshot_operation";

/// The parser of the restore command.
const RESTORE_SYNTAX: Syntax = Syntax {
    command: "snapshot restore",
    arguments: "[-h] --store-dir PATH --state-dir PATH [OPTIONS] NAME",
    help: "\
Restore a named snapshot into a new persistent sandbox, under its lock.
An instance-checkpoint transfers into that one sandbox, preserving identity
and continuation with direct-claimed RAM/scratch. A later start is spent;
explicitly restore its successor. Deprovision releases the consumed name.
A workload-start snapshot resumes its captured processes after repair and
thaw, without activation or a new workload. Settings come only from its key;
only --timeout, --hypervisor and an optional --layer naming the same bound
lower accompany the store and state paths. No scratch, root, identity, hook,
share, network or resource overrides are allowed. Each start restores it
again, privately copying a paired scratch and planning a successor.
sandbox checkpoint captures that successor and ends the source VM.

A platform snapshot takes the options of sandbox provision and runs its workload, the
entrypoint and its arguments, which must exit with status 0 within the
timeout. Each later start of the sandbox restores the snapshot again. The
sandbox's NIC comes from the snapshot, which snapshot capture --net gives one,
so a restore takes no --net: a snapshot with a NIC needs --network-profile,
and its network options are the restore's own policy, at the NIC's address;
a snapshot without a NIC takes no network options.

positional arguments:
  NAME                  the snapshot's name

options:
  -h, --help            show this help message and exit
  --store-dir PATH      the named snapshot store
  --state-dir STATE_DIR
  --layer ROLE,PATH,IMAGE_UUID
  --layer-format {erofs,gpt}
  --scratch SCRATCH
  --upper {scratch,ram}
  --ram-upper-percent PERCENT
  --entrypoint ENTRYPOINT
  --arg SANDBOX_ARG
  --hostname HOSTNAME
  --workload-user UID:GID
  --memory-mib MEMORY_MIB
  --timeout TIMEOUT
  --hypervisor {auto,whp,kvm,mshv}
  --mount GUEST_TARGET,HOST_PATH[,ro|rw]
  --mount-deny HOST_PATH
  --mount-allow HOST_PATH
  --mount-write HOST_PATH
  --mount-owner {vmm,caller}
  --network-profile {portable}
  --network-egress {allow,deny}
  --network-ingress {allow,deny}
  --network-egress-allow CIDR[:PROTOCOL[:PORT[-PORT]]]
  --network-egress-deny CIDR[:PROTOCOL[:PORT[-PORT]]]
  --network-egress-policy-file PATH
  --host-loopback {allow,deny}
  --network-proxy IPV4:TCP-PORT
  --host-loopback-forward HOST_LOOPBACK_FORWARD",
};

/// The options of `sandbox` that only an execution or a cold boot takes, which a restore lacks:
/// a restore's NIC, processors, and CPU profile come from its snapshot, which `snapshot capture
/// --net` gives a NIC, so it takes no `--net`, `--processors`, or `--cpu-profile`.
const NOT_RESTORED: [&str; 15] = [
    "--cwd",
    "--environment",
    "--environment-file",
    "--inherit-default-environment",
    "--exec-timeout-ms",
    "--wait",
    "--outcome-report",
    "--cmdline",
    "--dry-run",
    "--net",
    "--processors",
    "--cpu-profile",
    "--workload-snapshots",
    "--workload-snapshot-hook",
    "--tier",
];

/// A parsed `snapshot` command.
pub(super) enum Command {
    /// `snapshot capture ...`.
    Capture(capture::Options),
    /// `snapshot restore ...`.
    Restore(Box<RestoreOptions>),
    Release(ReleaseOptions),
}

pub(super) struct ReleaseOptions {
    name: Option<Name>,
    store_dir: String,
    timeout: f64,
}

impl Receiver for ReleaseOptions {
    fn take(&mut self, name: &'static str, value: Option<&str>) -> std::result::Result<(), String> {
        let value = value.unwrap_or_default();
        match name {
            "NAME" => {
                self.name =
                    Some(Name::try_from(value.to_owned()).map_err(|error| error.to_string())?)
            }
            "--store-dir" => self.store_dir = value.to_owned(),
            "--timeout" => {
                self.timeout = value
                    .parse::<f64>()
                    .ok()
                    .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                    .ok_or_else(|| {
                        format!("expected finite seconds greater than 0, not {value:?}")
                    })?
            }
            _ => unreachable!("release parser has a fixed option set"),
        }
        Ok(())
    }
}

/// The options of `snapshot restore`: the snapshot's name and store, and those of the sandbox
/// that it provisions.
pub(super) struct RestoreOptions {
    /// `NAME`, which the parser requires.
    name: Option<Name>,
    /// `--store-dir`, which the parser requires.
    store_dir: String,
    /// The options of the sandbox, whose operation is `provision`.
    sandbox: sandbox::Options,
    /// Explicit options, distinguished from defaults for immutable workload restores.
    supplied: Vec<&'static str>,
}

impl Receiver for RestoreOptions {
    fn take(&mut self, name: &'static str, value: Option<&str>) -> std::result::Result<(), String> {
        if name.starts_with("--") {
            self.supplied.push(name);
        }
        let text = value.unwrap_or_default().to_owned();
        match name {
            "NAME" => self.name = Some(Name::try_from(text).map_err(|error| error.to_string())?),
            "--store-dir" => self.store_dir = text,
            _ => self.sandbox.take(name, value)?,
        }
        Ok(())
    }
}

/// Parses a `snapshot` command, and returns it with the arguments that its parser does not
/// recognize.
pub(super) fn parse(arguments: &[String]) -> Result<(Command, Vec<String>)> {
    let (index, mut extras) = Parser::new(&[], &[Spec::one(OPERATION)])
        .split_command(arguments, &mut |_: &'static str, _: Option<&str>| Ok(()))
        .map_err(|stop| Exit::from_stop(stop, &SYNTAX))?;
    let operation =
        choice(&arguments[index], &["capture", "restore", "release"]).map_err(|message| {
            Exit::usage(
                &SYNTAX,
                ErrorCode::ArgumentInvalid,
                format!("argument {OPERATION}: {message}"),
            )
        })?;
    let arguments = &arguments[index + 1..];
    if operation == "capture" {
        let (options, unrecognized) = capture::parse(arguments)?;
        extras.extend(unrecognized);
        return Ok((Command::Capture(options), extras));
    }
    if operation == "release" {
        let mut options = ReleaseOptions {
            name: None,
            store_dir: String::new(),
            timeout: 10.0,
        };
        extras.extend(
            Parser::new(
                &[Spec::one("--store-dir"), Spec::one("--timeout")],
                &[Spec::one("NAME")],
            )
            .parse(arguments, &mut options)
            .map_err(|stop| Exit::from_stop(stop, &RELEASE_SYNTAX))?,
        );
        if options.store_dir.is_empty() {
            return Err(Exit::usage(
                &RELEASE_SYNTAX,
                ErrorCode::ArgumentMissing,
                "--store-dir is required".to_owned(),
            ));
        }
        return Ok((Command::Release(options), extras));
    }
    let mut options = RestoreOptions {
        name: None,
        store_dir: String::new(),
        sandbox: sandbox::Options {
            operation: SandboxOperation::Provision,
            ..sandbox::Options::default()
        },
        supplied: Vec::new(),
    };
    extras.extend(
        Parser::new(&restore_options(), &[Spec::one("NAME")])
            .parse(arguments, &mut options)
            .map_err(|stop| Exit::from_stop(stop, &RESTORE_SYNTAX))?,
    );
    for (missing, option) in [
        (options.store_dir.is_empty(), "--store-dir"),
        (options.sandbox.state_dir.is_none(), "--state-dir"),
    ] {
        if missing {
            return Err(Exit::usage(
                &RESTORE_SYNTAX,
                ErrorCode::ArgumentMissing,
                format!("{option} is required"),
            ));
        }
    }
    Ok((Command::Restore(Box::new(options)), extras))
}

/// Returns the options of `snapshot restore`: those of `sandbox`, but those that only an
/// execution or a cold boot takes, and `--store-dir`.
pub(super) fn restore_options() -> Vec<Spec> {
    sandbox::OPTIONS
        .into_iter()
        .filter(|spec| !NOT_RESTORED.contains(&spec.name))
        .chain([Spec::one("--store-dir")])
        .collect()
}

/// Runs a `snapshot` command.
pub(super) fn run(root: Option<&str>, command: Command) -> Result {
    match command {
        Command::Capture(options) => capture::run(root, options),
        Command::Restore(options) => restore(root, *options),
        Command::Release(options) => release(options),
    }
}

fn release(options: ReleaseOptions) -> Result {
    if !(options.timeout > 0.0 && options.timeout.is_finite()) {
        return Err(Exit::error(
            ErrorCode::Unsupported,
            "release timeout must be finite and greater than 0",
        ));
    }
    let name = options.name.expect("release requires NAME");
    let path = paths::resolve(Path::new(&options.store_dir)).map_err(Exit::from_os_error)?;
    let store = Store::open(&path)?;
    #[cfg(target_os = "linux")]
    {
        let deadline = Deadline::after(options.timeout);
        store.reconcile_transfer_until(&name, deadline)?;
        store.lock(&name, deadline)?.sync_unreserved()?;
        super::output::print_stdout(&format!(
            "consumed-name reservation {name} released or already absent"
        ))
        .map_err(Exit::from_os_error)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (name, store);
        Err(Exit::error(
            ErrorCode::Unsupported,
            "consuming-instance reservation release requires Linux/KVM",
        ))
    }
}

/// Restores a new managed sandbox from a named snapshot, as `snapshot restore` does: provisions
/// the sandbox with the source that [`restore_source`] checks, and its network at the snapshot's
/// NIC, as [`run::restored_network`](super::run::restored_network) gives it, and starts it. It
/// refuses a `--hypervisor` that this host's operating system cannot run, as
/// [`sandbox::check_hypervisor`] does, before it opens the store or locks the snapshot, and the
/// network options of a snapshot without a NIC, and those of a snapshot with one without
/// `--network-profile`, before it provisions anything.
fn restore(root: Option<&str>, options: RestoreOptions) -> Result {
    let RestoreOptions {
        name,
        store_dir,
        sandbox: mut options,
        supplied,
    } = options;
    sandbox::check_hypervisor(options.hypervisor)?;
    let snapshot = name.expect("the parser requires a snapshot name");
    let (source, nic) = restore_source(snapshot, &store_dir, &options)?;
    if source.is_workload() || source.is_instance() {
        for option in supplied {
            if ![
                "--store-dir",
                "--state-dir",
                "--layer",
                "--timeout",
                "--hypervisor",
            ]
            .contains(&option)
            {
                return Err(Exit::error(
                    ErrorCode::Unsupported,
                    format!(
                        "workload snapshot restore takes captured settings; {option} is not allowed"
                    ),
                ));
            }
        }
        if !options.layers.is_empty() {
            let store = Store::open(&source.store)?;
            let held = store.lock(&source.snapshot, Deadline::after(options.timeout))?;
            let opened = held.inspect()?;
            source.check_stored(&opened)?;
            let bound = &opened
                .key()
                .workload()
                .expect("the checked source is a workload snapshot")
                .projection
                .lower;
            for layer in &options.layers {
                let given = paths::resolve(layer.path())
                    .map_err(|error| io_error(ErrorCode::Io, &error, layer.path()))?;
                if options.layers.len() != 1
                    || given != bound.path
                    || layer.uuid() != bound.identity
                {
                    return Err(Exit::error(
                        ErrorCode::Unsupported,
                        "--layer must name the workload snapshot's same bound lower",
                    ));
                }
            }
        }
    } else {
        options.network = super::run::restored_network(options.network, nic)?;
    }
    sandbox::restore(root, options, source)
}

/// Returns the source of a sandbox that restores the snapshot `snapshot` of the store at
/// `store_dir` with `options`, as `snapshot restore` and `run --restore-snapshot` provision one,
/// and the snapshot's NIC. Its workload is the sandbox's entrypoint and arguments.
///
/// Before the caller provisions anything, it refuses a state directory in the store, as each start
/// and deprovision of the sandbox refuses one before it removes anything, and a workload that is
/// not a valid exec request: each restored start sends the workload as one, not as boot tokens, so
/// it may contain whitespace, which `sandbox provision` refuses. It then opens the snapshot, so
/// that one that the store does not hold fails with `not-found`, as [`LockedSnapshot::open`]
/// says, and provisions nothing. A store or state directory that cannot be resolved fails with its
/// I/O error, which names it.
/// Resolution identifies the tier before optional workload layer checks, which only the
/// persistent restore performs; a one-off run can refuse workload snapshots first.
pub(super) fn restore_source(
    snapshot: Name,
    store_dir: &str,
    options: &sandbox::Options,
) -> Result<(Source, Option<NicConfig>)> {
    let store_dir = Path::new(store_dir);
    let store =
        paths::resolve(store_dir).map_err(|error| io_error(ErrorCode::Io, &error, store_dir))?;
    outside_store(
        &store,
        Path::new(options.state_dir.as_deref().unwrap_or_default()),
    )?;
    let workload: Vec<String> = std::iter::once(options.entrypoint.clone())
        .chain(options.args.iter().cloned())
        .collect();
    Session::exec_payload(&ExecRequest {
        arguments: workload.clone(),
        timeout_ms: 0,
        cwd: None,
        environment: None,
        inherit_default_environment: false,
    })?;
    let snapshots = Store::open(&store)?;
    let deadline = Deadline::after(options.timeout);
    #[cfg(target_os = "linux")]
    snapshots.reconcile_transfer_until(&snapshot, deadline)?;
    let held = snapshots.lock(&snapshot, deadline)?;
    let opened = held.inspect()?;
    let nic = opened.nic();
    let mode = match opened.key().tier() {
        SnapshotTier::InstanceCheckpoint => SourceMode::Instance {
            artifact_id: opened.key().workload().unwrap().artifact_id,
            transfer_id: StorageGenerationId::random()?,
        },
        SnapshotTier::WorkloadStart => SourceMode::Workload {
            snapshot_id: opened.key().workload().unwrap().artifact_id,
        },
        SnapshotTier::Platform => SourceMode::Platform { workload },
    };
    let source = Source {
        snapshot,
        store,
        mode,
    };
    Ok((source, nic))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub(super) struct Name(String);

impl std::fmt::Display for Name {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl TryFrom<String> for Name {
    type Error = Error;

    fn try_from(value: String) -> crate::Result<Self> {
        if !(1..=64).contains(&value.len())
            || !value.as_bytes()[0].is_ascii_alphanumeric()
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return Err(Error::unsupported(
                "a snapshot name must be 1 to 64 ASCII letters, digits, dots, underscores or \
                 hyphens, starting with a letter or digit",
            ));
        }
        Ok(Self(value))
    }
}

#[derive(Debug)]
pub(super) struct Store {
    root: StateDir,
    entries: StateDir,
    locks: StateDir,
    staging: StateDir,
    /// Lifecycle-bound reservations, separate from the immutable artifact inventory.
    transfers: StateDir,
}

impl Store {
    pub(super) fn check_checkpoint_state(&self, state: &Path) -> Result {
        outside_store(self.root.dir(), state)?;
        let device = |path| {
            platform::file_id(path)
                .map(|id| id.0)
                .map_err(Exit::from_os_error)
        };
        require_checkpoint_filesystem(device(state)?, device(self.staging.dir())?)
    }

    pub(super) fn create(root: &Path) -> Result<Self> {
        let root = StateDir::create(&std::path::absolute(root).map_err(Exit::from_os_error)?)?;
        let store = Self {
            entries: StateDir::create(&root.dir().join("snapshots"))?,
            locks: StateDir::create(&root.dir().join("locks"))?,
            staging: StateDir::create(&root.dir().join("staging"))?,
            transfers: StateDir::create(&root.dir().join("transfers"))?,
            root,
        };
        platform::sync_dir(store.root.dir())?;
        if let Some(parent) = store.root.dir().parent() {
            platform::sync_dir(parent)?;
        }
        Ok(store)
    }

    /// Opens an existing store, private to the current user, as [`create`](Self::create) makes
    /// it, without creating anything.
    pub(super) fn open(root: &Path) -> Result<Self> {
        let root = StateDir::open(&std::path::absolute(root).map_err(Exit::from_os_error)?)?;
        Ok(Self {
            entries: StateDir::open(&root.dir().join("snapshots"))?,
            locks: StateDir::open(&root.dir().join("locks"))?,
            staging: StateDir::open(&root.dir().join("staging"))?,
            transfers: StateDir::open(&root.dir().join("transfers"))?,
            root,
        })
    }

    pub(super) fn open_for_capture_cleanup(root: &Path) -> Result<Option<Self>> {
        for path in [root.to_owned(), root.join("staging")] {
            match StateDir::open(&path) {
                Ok(_) => {}
                Err(error) if error.code() == Some(ErrorCode::NotFound) => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        Self::open(root).map(Some)
    }

    fn check(&self) -> Result {
        for directory in [
            &self.root,
            &self.entries,
            &self.locks,
            &self.staging,
            &self.transfers,
        ] {
            StateDir::open(directory.dir())?;
        }
        Ok(())
    }

    pub(super) fn lock(&self, name: &Name, deadline: Deadline) -> Result<LockedSnapshot<'_>> {
        self.check()?;
        // Hex preserves case distinctions and avoids reserved host filenames.
        let directory = hex(name.0.as_bytes());
        let lock = StateDir::create(&self.locks.dir().join(&directory))?
            .lock(deadline)
            .map_err(|error| match error.code() {
                Some(ErrorCode::SandboxBusy) => Exit::error(
                    ErrorCode::SandboxBusy,
                    format!(
                        "another command still holds the lock of the snapshot {}",
                        name.0
                    ),
                ),
                _ => error,
            })?;
        Ok(LockedSnapshot {
            store: self,
            name: name.clone(),
            dir: self.entries.dir().join(directory),
            _lock: lock,
        })
    }
}

#[derive(Debug)]
pub(super) struct LockedSnapshot<'a> {
    store: &'a Store,
    name: Name,
    dir: PathBuf,
    _lock: LockedState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub(super) struct StagingName(String);

impl StagingName {
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for StagingName {
    type Error = Error;

    fn try_from(value: String) -> crate::Result<Self> {
        if !value
            .strip_prefix(".snapshot.")
            .and_then(|name| name.strip_suffix(".tmp"))
            .is_some_and(|random| is_lower_hex(random, super::UUID4_HEX_LEN))
        {
            return Err(Error::io(
                "the capture staging name is not an owned basename",
            ));
        }
        Ok(Self(value))
    }
}

fn require_checkpoint_filesystem(state_device: u64, staging_device: u64) -> Result {
    if state_device != staging_device {
        return Err(Exit::error(
            ErrorCode::Unsupported,
            "workload checkpoint requires the state directory and STORE/staging on the same filesystem",
        ));
    }
    Ok(())
}

impl LockedSnapshot<'_> {
    fn check(&self) -> Result {
        self.store.check()?;
        self._lock.directory()?;
        Ok(())
    }

    pub(super) fn name(&self) -> &Name {
        &self.name
    }

    pub(super) fn stage(&self) -> Result<StateDir> {
        self.stage_reserved(&self.reserve_staging()?)
    }

    pub(super) fn reserve_staging(&self) -> Result<StagingName> {
        let path = temporary_path(Path::new("snapshot"))?;
        StagingName::try_from(path.to_string_lossy().into_owned()).map_err(Into::into)
    }

    pub(super) fn staging_path(&self, name: &StagingName) -> Result<PathBuf> {
        self.store.check()?;
        Ok(self.store.staging.dir().join(&name.0))
    }

    pub(super) fn stage_reserved(&self, name: &StagingName) -> Result<StateDir> {
        let path = self.staging_path(name)?;
        crate::host::vm::create_private_dir(&path)?;
        StateDir::open(&path)
    }

    pub(super) fn require_absent(&self) -> Result {
        #[cfg(target_os = "linux")]
        self.sync_unreserved()?;
        match fs::symlink_metadata(&self.dir) {
            Ok(_) => Err(Exit::error(
                ErrorCode::Io,
                format!("snapshot {} already exists", self.name.0),
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error(ErrorCode::Io, &error, &self.dir)),
        }
    }

    /// Opens the snapshot of this lock's name, as [`Snapshot::open`] checks it.
    ///
    /// Fails with [`ErrorCode::NotFound`], naming the snapshot and the store, if the store holds no
    /// snapshot of the name, as when none was captured under it, and otherwise as
    /// [`Snapshot::open`] fails, naming the snapshot's entry in the store. The lock keeps captures
    /// from publishing the snapshot meanwhile.
    pub(super) fn open(&self) -> Result<Snapshot> {
        self.inspect()?.into_clone().map_err(Into::into)
    }

    /// Reads either family under the name lock without granting clone authority.
    pub(in crate::host::cli) fn inspect(&self) -> Result<StoredSnapshot> {
        self.store.check()?;
        #[cfg(target_os = "linux")]
        self.require_unreserved()?;
        if let Err(error) = fs::symlink_metadata(&self.dir)
            && error.kind() == io::ErrorKind::NotFound
        {
            return Err(Exit::error(
                ErrorCode::NotFound,
                format!(
                    "the snapshot store {} holds no snapshot named {}",
                    self.store.root.dir().display(),
                    self.name.0
                ),
            ));
        }
        StoredSnapshot::open(&self.dir).map_err(Into::into)
    }

    /// Removes the view of this snapshot that a restore created in `vm`, and on Linux the
    /// restore-ready socket of that restore, which this lock must cover, since removing the view
    /// changes the links of the snapshot's files. Refuses a view that is a link or holds anything
    /// else, which it leaves, and anything else in place of the socket, and, before it removes
    /// anything, a VM directory in the store, whose view could be a snapshot's own files.
    pub(super) fn remove_view(&self, vm: &VmDir) -> Result {
        outside_store(self.store.root.dir(), vm.path())?;
        #[cfg(target_os = "linux")]
        {
            for name in [transfer::RECORD, transfer::SOURCE] {
                match fs::symlink_metadata(vm.path().join(name)) {
                    Ok(_) => {
                        return Err(Exit::error(
                            ErrorCode::Unsupported,
                            "instance ownership cannot use clone-view cleanup",
                        ));
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(Exit::from_os_error(error)),
                }
            }
        }
        let manifest = SnapshotManifest::read(&vm.path().join(OPENVMM_DIR));
        if let Ok(manifest) = &manifest {
            manifest.tier().require_clone()?;
        }
        let foreign = |path: &Path| {
            Exit::error(
                ErrorCode::ForeignFiles,
                format!("{} is not a restore's own", path.display()),
            )
        };
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::FileTypeExt;

            let ready = PathBuf::from(vm.restore_ready_endpoint()?);
            match fs::symlink_metadata(&ready) {
                Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(&ready)
                    .map_err(|error| io_error(ErrorCode::Io, &error, &ready))?,
                Ok(_) => return Err(foreign(&ready)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(ErrorCode::Io, &error, &ready)),
            }
        }
        let view = vm.path().join(OPENVMM_DIR);
        match fs::symlink_metadata(&view) {
            Ok(metadata) if metadata.is_dir() && !filesystem::is_reparse_point(&metadata) => {}
            Ok(_) => return Err(foreign(&view)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(io_error(ErrorCode::Io, &error, &view)),
        }
        let inventory =
            match manifest.or_else(|_| SnapshotManifest::read(&self.dir.join(OPENVMM_DIR))) {
                Ok(manifest) => {
                    manifest.tier().require_clone()?;
                    manifest
                        .artifacts()
                        .into_iter()
                        .map(|artifact| artifact.name)
                        .collect()
                }
                Err(_) => SnapshotArtifact::NAMES.to_vec(),
            };
        for name in inventory {
            let path = view.join(name);
            match fs::remove_file(&path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(io_error(ErrorCode::Io, &error, &path));
                }
                _ => {}
            }
        }
        match fs::remove_dir(&view) {
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => Err(foreign(&view)),
            removed => removed.map_err(|error| io_error(ErrorCode::Io, &error, &view)),
        }
    }

    pub(super) fn publish(&self, staged: StateDir) -> Result<StoredSnapshot> {
        self.publish_tracked(staged)
            .map_err(|failure| failure.error)
    }

    pub(super) fn publish_tracked(
        &self,
        staged: StateDir,
    ) -> std::result::Result<StoredSnapshot, PublicationFailure> {
        self.publish_checked(staged, None)
    }

    #[cfg(target_os = "linux")]
    pub(in crate::host::cli) fn publish_instance(
        &self,
        staged: StateDir,
        identity: (u64, u64),
        artifact: crate::host::snapshot::WorkloadArtifactId,
    ) -> std::result::Result<StoredSnapshot, PublicationFailure> {
        self.publish_checked(staged, Some((identity, artifact)))
    }

    fn publish_checked(
        &self,
        staged: StateDir,
        owned: Option<((u64, u64), crate::host::snapshot::WorkloadArtifactId)>,
    ) -> std::result::Result<StoredSnapshot, PublicationFailure> {
        let mut renamed = false;
        let mut durable = false;
        let result = (|| {
            self.check()?;
            if staged.dir().parent() != Some(self.store.staging.dir()) {
                return Err(Exit::error(
                    ErrorCode::Io,
                    "only a private staging directory can publish a named snapshot",
                ));
            }
            let checked = StoredSnapshot::open(staged.dir())?;
            if let Some((identity, artifact)) = owned
                && (platform::file_identity(staged.dir()).map_err(Exit::from_os_error)? != identity
                    || checked
                        .key()
                        .workload()
                        .is_none_or(|workload| workload.artifact_id != artifact))
            {
                return Err(Exit::error(
                    ErrorCode::Io,
                    "instance publication staging identity or artifact changed",
                ));
            }
            self.require_absent()?;
            platform::sync_dir(staged.dir())?;
            platform::rename_no_replace(staged.dir(), &self.dir)
                .map_err(|error| io_error(ErrorCode::Io, &error, &self.dir))?;
            renamed = true;
            platform::sync_dir(self.store.entries.dir())?;
            platform::sync_dir(self.store.staging.dir())?;
            durable = true;
            let published = StoredSnapshot::open(&self.dir)?;
            if let Some((identity, artifact)) = owned
                && (platform::file_identity(&self.dir).map_err(Exit::from_os_error)? != identity
                    || published
                        .key()
                        .workload()
                        .is_none_or(|workload| workload.artifact_id != artifact))
            {
                return Err(Exit::error(
                    ErrorCode::Io,
                    "the named instance publication identity changed",
                ));
            }
            Ok(published)
        })();
        result.map_err(|error| PublicationFailure {
            error,
            renamed,
            durable,
        })
    }
}

pub(super) struct PublicationFailure {
    pub(super) error: Exit,
    pub(super) renamed: bool,
    pub(super) durable: bool,
}

/// Refuses `dir` in the snapshot store at `root`, once the links of both are resolved: the view
/// of a restore in that directory could take the files of the store's snapshots for its own. A
/// path that cannot be resolved fails with its I/O error, which names it.
pub(super) fn outside_store(root: &Path, dir: &Path) -> Result {
    let resolve =
        |path: &Path| paths::resolve(path).map_err(|error| io_error(ErrorCode::Io, &error, path));
    if resolve(dir)?.starts_with(resolve(root)?) {
        return Err(Exit::error(
            ErrorCode::Unsupported,
            "the sandbox's state directory must be outside the snapshot store",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
