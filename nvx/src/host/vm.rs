//! A caller-owned VM directory, private to the current user, with fixed names for its files and
//! endpoints. The caller may keep files of its own under other names.
//!
//! [`create_private_dir`] creates a directory private to the current user, or checks an existing
//! one, and [`VmDir::open`] opens only one that is private: mode 0700 on Linux, or an owner-only
//! protected access control list on Windows. Neither changes an existing directory, since
//! restricting its permissions would not revoke access through files that others already opened.
//!
//! The library reserves the names documented below, and every name that starts with `.openvmm`,
//! which OpenVMM gives its temporary files. [`Capability`] holds the credential of a VM's control
//! endpoint, which the library never writes to a file. A caller keeps its own [`SavedVm`] values
//! for [`verify`] and [`attach`] after a restart, without a library-owned store.
//!
//! A [`Connection`], which [`Launched::connect`] and [`attach`] open, carries the bytes of the
//! caller's own protocol to and from the guest, and a [`Console`] those of a VM's boot console.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
#[cfg(feature = "cli")]
use std::time::Duration;
use std::time::Instant;

use crate::guest_restore::{
    Configuration, ExpectedResources, Export, ExportKind, GuestRestoreRecord, Image,
    RestoreSection, TransactionId, Upper,
};
use crate::host::config::{
    BlockGeometry, Capacity, CaptureConfig, ConsoleAttachment, DiskCapture, NetworkConfig,
    NicConfig, RootConfig, UpperConfig, VmConfig, check_argument_nuls, check_endpoint,
    console_arguments, fit_process_command_line, reject_disk_path, runtime_arguments,
};
use crate::host::filesystem;
use crate::host::network;
use crate::host::paths::{absolute, normalized};
use crate::host::platform;
use crate::host::report::{self, Report};
use crate::host::restore::ReadyListener;
use crate::host::runtime::{Hypervisor, Runtime, RuntimeIdentity};
#[cfg(all(feature = "cli", target_os = "linux"))]
use crate::host::snapshot::StoredSnapshot;
use crate::host::snapshot::{
    CaptureContext, HostTime, ScratchRestoreMode, Snapshot, SnapshotKey, SnapshotTier,
    StorageGenerationId, WORKLOAD_CAPTURE_DIR, WORKLOAD_OUTPUT_DIR, WorkloadArtifactId,
    WorkloadUpper, mib_bytes,
};
use crate::host::spawn;
#[cfg(feature = "cli")]
use crate::host::transport::{self, HostConnection};
use crate::host::vm_directory::{
    CONSOLE, CONTROL, RESTORE_READY, SOCKET_PATH_SIZE, check_sockets, io_error,
};
pub use crate::host::vm_directory::{VmDir, VmOutputs, create_private_dir};
use crate::host::{
    platform::inherit::Inherited,
    process::{Opened, Process, ProcessRef},
};
use crate::protocol::CAPABILITY_LEN;
use crate::{Error, Result};

#[cfg(target_os = "linux")]
mod blockless;
mod connection;
mod handle;

#[cfg(target_os = "linux")]
pub use blockless::{create_blockless_capture, create_blockless_restore};
pub use connection::{Connection, ConnectionError, ConnectionErrorKind, Console};
pub use handle::InheritedHandle;

/// A checked workload successor, independent of a cold launch's [`crate::host::config::Boot`].
///
/// A plan reserves the identities of one capture-capable restore. Preparation consumes it;
/// each new launch, including a restart from the same source, constructs another plan.
#[derive(Debug)]
pub struct CapturePlan {
    /// The immutable key against which preparation checks this reservation.
    source: SnapshotKey,
    /// Inherited capture inputs with this launch's reserved successor identities.
    capture: CaptureConfig,
    /// The saved boot-console contract, not the restore's substituted endpoint.
    console: ConsoleAttachment,
}

impl CapturePlan {
    /// Plans a self-contained successor of a reusable workload-start snapshot.
    ///
    /// Resources, disks, invariants and the workload projection come from the checked source.
    /// RAM keeps its storage generation; scratch reserves a fresh random nonzero generation
    /// different from the source's. Each plan also reserves an independent random artifact ID.
    /// This reads no artifact and creates no RAM or scratch file.
    ///
    /// Fails with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) for a platform or
    /// instance snapshot or unrepresentable capture resources, and with
    /// [`ErrorKind::Io`](crate::ErrorKind::Io) if drawing a random identity fails.
    pub fn workload_restore(snapshot: &Snapshot) -> Result<Self> {
        snapshot.require_clone()?;
        let key = snapshot.key();
        if key.tier() != SnapshotTier::WorkloadStart {
            return Err(Error::unsupported(
                "only workload-start restores can plan a successor",
            ));
        }
        let console = snapshot.captured_console()?;
        Self::successor(key, console)
    }

    /// Reserves an instance successor's fixed family and independent artifact identity.
    ///
    /// This metadata-only plan grants no ownership or launch authority. Instance consumption
    /// is not available through [`create`] or [`create_with_capture`]. Scratch requires
    /// direct-claimed ownership and reserves a fresh generation; RAM inherits its generation.
    pub fn instance_successor(snapshot: &crate::host::snapshot::StoredSnapshot) -> Result<Self> {
        let key = snapshot.key();
        if key.tier() != SnapshotTier::InstanceCheckpoint {
            return Err(Error::unsupported(
                "an instance successor requires instance-checkpoint",
            ));
        }
        Self::successor(
            key,
            crate::host::snapshot::captured_console(snapshot.manifest())?,
        )
    }

    /// Reserves a fixed family's capture without creating any execution-owned resource.
    fn successor(key: &SnapshotKey, console: ConsoleAttachment) -> Result<Self> {
        let workload = key
            .workload()
            .ok_or_else(|| Error::unsupported("a workload successor requires a workload key"))?;
        workload.projection.check_tier(workload.tier)?;
        let generation_id = if key.scratch().is_some() {
            loop {
                let fresh = StorageGenerationId::random()?;
                if fresh != workload.generation_id {
                    break fresh;
                }
            }
        } else {
            workload.generation_id
        };
        let artifact_id = loop {
            let fresh = WorkloadArtifactId::random()?;
            if fresh != workload.artifact_id {
                break fresh;
            }
        };
        let mib = |bytes: u64| {
            const MIB: u64 = 1024 * 1024;
            if !bytes.is_multiple_of(MIB) {
                return Err(Error::unsupported(
                    "workload capture memory must be expressed in whole MiB",
                ));
            }
            Ok(bytes / MIB)
        };
        let capture = CaptureConfig {
            disks: DiskCapture::Live {
                tier: workload.tier,
                image: key.distro(),
                scratch: key.scratch(),
                generation_id,
                artifact_id,
                workload: Box::new(workload.projection.clone()),
            },
            processors: Capacity {
                boot: u64::from(match key.boot_processors() {
                    0 => key.processors(),
                    count => count,
                }),
                capacity: u64::from(key.processors()),
            },
            memory: Capacity {
                boot: mib(key.memory())?,
                capacity: mib(key.memory_capacity())?,
            },
            invariants: key.invariants().clone(),
        };
        capture.check()?;
        Ok(Self {
            source: key.clone(),
            capture,
            console,
        })
    }
}

/// OpenVMM's snapshot files: a capture's destination and a restore's snapshot view.
const OPENVMM: &str = "openvmm";
/// The sparse placeholder image that a capture VM attaches.
pub(super) const CAPTURE_IMAGE: &str = "capture-image.raw";
/// The dormant scratch that a capture VM attaches.
pub(super) const CAPTURE_SCRATCH: &str = "capture-scratch.raw";
/// The activation record that a restore hands its guest in its restore packet.
pub(super) const ACTIVATION_RECORD: &str = "activation-record.bin";
/// OpenVMM's option that reads a restore's activation record.
const RESTORE_ACTIVATION_RECORD: &str = "--restore-activation-record";

/// The credential that the host presents at a VM's control endpoint.
///
/// The library never writes it to a file, and its `Debug` form hides it. A caller that must
/// reconnect after a restart keeps the bytes that [`as_bytes`](Self::as_bytes) returns.
pub struct Capability([u8; CAPABILITY_LEN]);

impl Capability {
    /// Returns the credential's bytes.
    pub fn as_bytes(&self) -> &[u8; CAPABILITY_LEN] {
        &self.0
    }
}

impl fmt::Debug for Capability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Capability").finish_non_exhaustive()
    }
}

/// Returns a fresh launch capability, which is never all zero.
fn generate_capability() -> Result<[u8; CAPABILITY_LEN]> {
    let mut capability = [0u8; CAPABILITY_LEN];
    while capability == [0; CAPABILITY_LEN] {
        getrandom::fill(&mut capability).map_err(|error| {
            Error::other("cannot generate a control capability").with_source(error)
        })?;
    }
    Ok(capability)
}

/// Launch values that the caller saves and reloads to verify or attach to its VM.
///
/// The library never serializes, stores or locates them. The endpoint is the name chosen at
/// launch, not one newly generated from the directory. The `Debug` form hides the capability.
#[derive(Clone)]
pub struct SavedVm {
    /// The caller-owned private VM directory.
    pub vm_dir: VmDir,
    /// The control endpoint chosen at launch.
    pub endpoint: String,
    /// The launch credential's bytes, from [`Capability::as_bytes`].
    pub capability: [u8; CAPABILITY_LEN],
    /// The process's recorded ID, start time and host boot.
    pub process: ProcessRef,
    /// The runtime identity that the VM was launched with.
    pub runtime: RuntimeIdentity,
}

impl fmt::Debug for SavedVm {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SavedVm")
            .field("vm_dir", &self.vm_dir)
            .field("endpoint", &self.endpoint)
            .field("capability", &Capability(self.capability))
            .field("process", &self.process)
            .field("runtime", &self.runtime)
            .finish()
    }
}

/// Checks the saved runtime and process, returning the verified held process.
///
/// Opens no endpoint and reads no runtime artifact. A different runtime is
/// [`ErrorKind::RuntimeMismatch`](crate::ErrorKind::RuntimeMismatch), whose message names the
/// differing identity parts. An exited recorded process is [`ErrorKind::Exited`](crate::ErrorKind::Exited),
/// and an indeterminate process check is
/// [`ErrorKind::Io`](crate::ErrorKind::Io), retaining its original I/O source.
pub fn verify(saved: &SavedVm, runtime: &RuntimeIdentity) -> Result<Process> {
    if saved.runtime != *runtime {
        let parts: Vec<&str> = saved
            .runtime
            .differences(runtime)
            .iter()
            .map(|part| part.name())
            .collect();
        return Err(Error::new(
            crate::ErrorKind::RuntimeMismatch,
            format!(
                "the saved VM runtime does not match the current runtime, which differs in {}",
                parts.join(", ")
            ),
        ));
    }
    match Process::open(&saved.process)
        .map_err(|error| Error::io("cannot verify the saved VM process").with_source(error))?
    {
        Opened::Running(process) => Ok(process),
        Opened::Exited(_) => {
            let message = "the saved VM process exited";
            Err(Error::exited(message)
                .with_source(io::Error::new(io::ErrorKind::NotFound, message)))
        }
    }
}

/// A verified held VM process and its authenticated control connection.
#[derive(Debug)]
pub struct Attached {
    /// The process that matched the saved identity.
    pub process: Process,
    /// The connection attached with the saved launch capability.
    pub connection: Connection,
}

/// Verifies the saved VM, peer-verifies its endpoint and authenticates with its saved capability
/// by `deadline`.
///
/// Uses `runtime`'s identity without reading its artifacts. Failures of [`verify`] keep their
/// kinds and sources. A failure to connect has the kind that converting its [`ConnectionError`]
/// into an [`Error`] gives, and that `ConnectionError` as its source, which tells, for example, a
/// refused capability. A failure neither signals the VM nor changes the caller's saved values.
pub fn attach(saved: &SavedVm, runtime: &Runtime, deadline: Instant) -> Result<Attached> {
    let process = verify(saved, &runtime.identity)?;
    let connection =
        Connection::connect(&saved.endpoint, &saved.process, &saved.capability, deadline)?;
    Ok(Attached {
        process,
        connection,
    })
}

/// Verifies the saved VM, connects to its endpoint with `connect`, which lets the CLI observe the
/// verified transport, and authenticates once with the saved capability.
#[cfg(feature = "cli")]
pub(crate) fn attach_with_transport(
    saved: &SavedVm,
    runtime: &Runtime,
    deadline: Instant,
    connect: impl FnOnce(&str, &ProcessRef, Instant) -> Result<Box<dyn transport::Transport>>,
) -> Result<HostConnection> {
    verify(saved, &runtime.identity)?;
    let transport = connect(&saved.endpoint, &saved.process, deadline)?;
    Ok(HostConnection::attach(
        transport,
        &saved.capability,
        deadline,
    )?)
}

/// A complete launch handed to the caller's launcher, with all its resources owned.
///
/// The launcher supplies the capability on stdin through a pipe closed to writers before
/// spawning, and uses the opened log for stdout and stderr. It allows only the standard streams
/// and `inherit`, under their original descriptor or handle numbers, into the child.
///
/// A descriptor-based launcher clears close-on-exec only in the child between fork and exec,
/// never in the parent, and closes its parent copies after spawning. The TAP creator verifies
/// IFF_NO_PI, a single queue and the vnet header before transfer; NO_PI remains creator-attested.
/// Inherited raw-descriptor startup relies on that creator's ownership contract, not a general
/// RawFd soundness guarantee. The VMM needs no CAP_NET_ADMIN for the preconfigured TAP.
///
/// Follow [`spawn`](fn@spawn)'s launch contract: detach on Linux, clear only the child's owner
/// umask bits, and keep allowed descriptors close-on-exec in the caller; on Windows, use an
/// explicit handle list, restore temporary inheritability, give `CreateProcessW` the
/// extended-length form, `\\?\`, of a `program` path that reaches the legacy `MAX_PATH`, start
/// without a console in the log-named job, refuse a taken or untrusted job name, and honor
/// `breakaway_from_job`. Windows callers coordinate their other spawns with the inheritance
/// window. If setup fails after spawning, terminate and reap only that child before returning an
/// error. The caller journals recovery data and keeps the VM directory and runtime inputs stable;
/// this value starts no process. A restore retains its already-bound ready listener in `ready`,
/// outside the child inheritance allowlist.
#[derive(Debug)]
pub struct VmmCommand {
    /// The checked OpenVMM executable.
    pub program: PathBuf,
    /// The complete, checked arguments, without the executable.
    pub arguments: Vec<OsString>,
    /// The directory in which OpenVMM runs: on Windows, the system directory, and on other hosts,
    /// the VM directory. Every path in `arguments` is absolute.
    pub working_dir: PathBuf,
    /// The control credential, never written to disk by the library.
    pub capability: Capability,
    /// The already chosen output files and endpoints.
    pub outputs: VmOutputs,
    /// Owned resources allowed into the child besides its standard streams.
    pub inherit: Vec<InheritedHandle>,
    /// The same private log that preparation opened.
    pub log: File,
    /// Whether Windows leaves the caller's job, which must permit breakaway.
    pub breakaway_from_job: bool,
    /// The same restore-ready listener bound during creation, absent for a cold launch.
    pub ready: Option<ReadyListener>,
}

/// A checked launch, with its capability, chosen outputs, and already opened log.
///
/// Creation starts no process; a restore binds its ready listener. The caller keeps the VM
/// directory and runtime inputs stable, and may journal the capability and outputs before a
/// later spawn.
/// Dropping a successful preparation closes its files but leaves its output paths to the caller.
#[derive(Debug)]
pub struct Prepared {
    /// The executable checked during creation.
    program: PathBuf,
    /// The private VM directory of the launch.
    dir: VmDir,
    /// The directory in which the child starts, as [`vmm_working_dir`] chooses it.
    working_dir: PathBuf,
    /// Whether the child leaves the caller's Windows job.
    windows_breakaway: bool,
    /// Whether this CLI-owned child keeps the caller's session, group, and console.
    foreground: bool,
    /// The control credential, never written to disk.
    capability: Capability,
    /// The launch's fixed file paths and chosen endpoints.
    outputs: VmOutputs,
    /// The newly created log, kept open rather than reopened by name.
    log: File,
    /// The complete arguments, checked against the actual runtime and output paths.
    arguments: Vec<OsString>,
    /// The checked launch configuration, including this launch's network policy.
    configuration: VmConfig,
    /// The effective NIC, whose presence and address a snapshot fixes for a restore.
    nic: Option<NicConfig>,
    /// A runtime-owned cold TAP attachment, separate from the cloneable configuration.
    #[cfg(target_os = "linux")]
    tap: Option<network::TapConfig>,
    /// Already opened resources added by the caller, retained until the preparation is dropped.
    inherit: Vec<InheritedHandle>,
    /// The checked context of a capture, absent for an ordinary cold launch or restore.
    capture_context: Option<CaptureContext>,
    /// The restore's listener, retained outside the child's inheritance allowlist.
    ready: Option<ReadyListener>,
    /// The restored tier, absent for cold boots.
    restored_tier: Option<SnapshotTier>,
    /// Only the internal consuming preparation may bind a launch to an ownership transaction.
    #[cfg(feature = "cli")]
    instance_transaction: Option<StorageGenerationId>,
}

impl Prepared {
    /// Used by the CLI journal, never inferred from a shared upper inode.
    #[cfg(feature = "cli")]
    pub(crate) fn instance_transaction(&self) -> Option<StorageGenerationId> {
        self.instance_transaction
    }

    /// Returns the effective NIC, or none when the launch attaches no NIC.
    ///
    /// A cold launch resolves an omitted address to
    /// [`DEFAULT_GUEST_NETWORK`](crate::host::config::DEFAULT_GUEST_NETWORK). A restore's
    /// resolved NIC retains its captured presence and address, independently of its policy.
    pub fn nic(&self) -> Option<NicConfig> {
        self.nic
    }

    /// Returns this preparation's runtime TAP configuration, if one was attached.
    #[cfg(target_os = "linux")]
    pub fn tap(&self) -> Option<network::TapConfig> {
        self.tap
    }

    /// Attaches an already configured TAP to a cold launch without a NIC or capture.
    ///
    /// Takes ownership of the same descriptor, which must be greater than two and close-on-exec
    /// in this process. It changes no descriptor flags. A refusal closes the supplied handle
    /// and changes no prepared state. The creator meets the preconditions of
    /// [`network::TapConfig`]; the launcher follows [`VmmCommand`]'s exact-number, child-only
    /// inheritance contract. The VMM needs no network-administration capability.
    ///
    /// Fails with [`crate::ErrorKind::Unsupported`] for an incompatible launch, descriptor or
    /// command line, and [`crate::ErrorKind::Io`] when reading descriptor flags fails.
    #[cfg(target_os = "linux")]
    pub fn attach_tap(
        &mut self,
        config: network::TapConfig,
        descriptor: impl Into<InheritedHandle>,
    ) -> Result<()> {
        let handle = descriptor.into();
        if self.ready.is_some() || self.capture_context.is_some() {
            return Err(Error::unsupported(
                "a TAP supports only cold launches without capture",
            ));
        }
        if self.nic.is_some() || self.tap.is_some() {
            return Err(Error::unsupported("the prepared launch already has a NIC"));
        }
        let descriptor = Self::checked_tap_descriptor(&handle)?;
        let mut arguments = self.arguments.clone();
        arguments.extend(network::tap_arguments(descriptor, config).map(OsString::from));
        check_argument_nuls(&arguments)?;
        fit_process_command_line(self.program.as_os_str(), &arguments, 0)?;
        self.arguments = arguments;
        self.tap = Some(config);
        self.inherit.push(handle);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    /// Shares exact-number, caller-close-on-exec admission between cold and blockless restore.
    fn checked_tap_descriptor(handle: &InheritedHandle) -> Result<i32> {
        use nix::fcntl::{FcntlArg, FdFlag, fcntl};
        use std::os::fd::{AsFd, AsRawFd};
        let descriptor = handle.as_fd().as_raw_fd();
        if descriptor <= 2 {
            return Err(Error::unsupported(
                "a TAP descriptor must be greater than two",
            ));
        }
        let flags = fcntl(handle.as_fd(), FcntlArg::F_GETFD).map_err(|error| {
            Error::io("cannot inspect the TAP descriptor flags").with_source(error)
        })?;
        if !FdFlag::from_bits_retain(flags).contains(FdFlag::FD_CLOEXEC) {
            return Err(Error::unsupported(
                "a TAP descriptor must be close-on-exec in the caller",
            ));
        }
        Ok(descriptor)
    }

    /// Builds a layered root's guest-restore record from this launch's checked, owned settings,
    /// preserving `tx` as its transaction. Reads no host path and opens no snapshot.
    ///
    /// The effective NIC supplies the network's presence and IPv4 and derived IPv6 gateways;
    /// this launch's policy supplies its DNS, publication and proxy, rather than a capture's.
    ///
    /// Fails with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) for a blockless
    /// root, which guest-restore records do not represent, memory that cannot fit in the record's
    /// byte count, or settings that [`Configuration::check`] refuses.
    pub fn guest_restore_record(&self, tx: TransactionId) -> Result<GuestRestoreRecord> {
        #[cfg(target_os = "linux")]
        if self.tap.is_some() {
            return Err(Error::unsupported(
                "a guest restore record does not support a TAP NIC",
            ));
        }
        if self
            .restored_tier
            .is_some_and(|tier| tier != SnapshotTier::Platform)
        {
            return Err(Error::unsupported(
                "workload restores do not take activation records",
            ));
        }
        let RootConfig::Layered(root) = &self.configuration.root else {
            return Err(Error::unsupported(
                "an activation record needs a layered root",
            ));
        };
        let image = match root.format.format {
            crate::protocol::root::ImageFormat::Erofs => Image::Erofs {
                uuid: root.format.identity,
            },
            crate::protocol::root::ImageFormat::Gpt => Image::Gpt {
                disk_guid: root.format.identity,
                first_partition_bound: root.gpt_first_partition_bound.unwrap_or(u64::MAX),
            },
        };
        let upper = match root.upper {
            UpperConfig::Ram { max_memory_percent } => Upper::Tmpfs { max_memory_percent },
            UpperConfig::Scratch { journal, .. } => Upper::Scratch { journal },
            UpperConfig::PairedSnapshot { .. } => {
                return Err(Error::unsupported(
                    "a paired snapshot upper takes no activation record",
                ));
            }
        };
        let network = match self.nic {
            None => None,
            Some(nic) => {
                let policy =
                    self.configuration.network.as_ref().ok_or_else(|| {
                        Error::unsupported("a prepared NIC needs a network policy")
                    })?;
                let gateway = crate::net::guest_gateway(&nic.guest_network.to_string())
                    .ok_or_else(|| Error::unsupported("the prepared NIC has no gateway"))?;
                /// The unique local prefix `fd00::/96` in whose last 32 bits OpenVMM embeds a
                /// microVM NIC's IPv4 identity to derive its IPv6 identity, as OpenVMM's
                /// `MICROVM_IPV6_PREFIX` does, so the IPv6 gateway is the IPv4 gateway in it.
                const MICROVM_IPV6_PREFIX: std::net::Ipv6Addr =
                    std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 0);
                let ipv6_gateway = std::net::Ipv6Addr::from(
                    u128::from(MICROVM_IPV6_PREFIX) | u128::from(gateway.to_bits()),
                );
                let dns = network::dns_server(&policy.policy, gateway, Some(ipv6_gateway))?;
                Some(policy.policy.activation_network(gateway, dns))
            }
        };
        let (export, mappings) = match &self.configuration.filesystem {
            None => (None, 0),
            Some(filesystem::FilesystemConfig::Aggregate(plan)) => (
                Some(Export {
                    kind: ExportKind::Aggregate,
                }),
                plan.binds.len(),
            ),
            Some(filesystem::FilesystemConfig::GuestAggregate(_)) => {
                return Err(Error::unsupported(
                    "a guest restore record does not support a guest-managed aggregate",
                ));
            }
        };
        let memory = mib_bytes(self.configuration.memory_mib)
            .ok_or_else(|| Error::unsupported("VM memory does not fit the record's byte count"))?;
        GuestRestoreRecord::new(
            Some(RestoreSection { transaction: tx }),
            Configuration {
                image,
                upper,
                overlay: root.overlay,
                export,
                mappings,
                network,
                view: self.configuration.view.clone(),
                resources: ExpectedResources {
                    cpus: self.configuration.processors,
                    memory,
                },
            },
        )
        .map_err(|error| {
            Error::unsupported(format!(
                "no activation record holds the prepared settings: {error}"
            ))
            .with_source(error)
        })
    }

    /// Supplies the activation record of a restore's guest: `record`, the bytes that OpenVMM hands
    /// the restored guest at the end of its restore packet, sealed before the first restored vCPU
    /// runs, and passes through without interpreting them.
    ///
    /// Creates `activation-record.bin` in the VM directory, private to the current user whatever
    /// the umask, with `record`, and adds `--restore-activation-record` with its path to the
    /// arguments, which OpenVMM reads before any vCPU runs. OpenVMM takes a record only for a
    /// platform snapshot, gates the host's input until the guest acknowledges the restore, and
    /// refuses the restore otherwise. The record carries no secret: it reaches the guest in the
    /// clear, through the byte channel, whose packet the guest's repair reads, and consumes,
    /// before anything else runs. The caller frames the record: a guest-restore record that
    /// [`guest_restore_record`](Self::guest_restore_record) built holds the settings of a layered
    /// root's restore, which NVX's own launches precede with the workload's identity.
    ///
    /// Fails with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) for a cold launch, a
    /// second record, a record of no byte or of more than
    /// [`MAX_RECORD_BYTES`](crate::guest_restore::MAX_RECORD_BYTES), or arguments that no longer
    /// fit the command line, and with [`ErrorKind::Io`](crate::ErrorKind::Io) when the file
    /// cannot be created, as when it exists, made private, or written, after which it removes
    /// what it created and adds to the error a removal that fails.
    pub fn supply_activation_record(&mut self, record: &[u8]) -> Result<()> {
        if self.ready.is_none() {
            return Err(Error::unsupported(
                "only a restore takes an activation record",
            ));
        }
        if self
            .restored_tier
            .is_some_and(|tier| tier != SnapshotTier::Platform)
        {
            return Err(Error::unsupported(
                "workload restores do not take activation records",
            ));
        }
        if self
            .arguments
            .iter()
            .any(|argument| argument == RESTORE_ACTIVATION_RECORD)
        {
            return Err(Error::unsupported(
                "the restore has an activation record already",
            ));
        }
        if record.is_empty() || record.len() > crate::guest_restore::MAX_RECORD_BYTES {
            return Err(Error::unsupported(format!(
                "an activation record holds 1 to {} bytes, not {}",
                crate::guest_restore::MAX_RECORD_BYTES,
                record.len()
            )));
        }
        let path = self.dir.path().join(ACTIVATION_RECORD);
        let mut arguments = self.arguments.clone();
        arguments.extend([
            RESTORE_ACTIVATION_RECORD.into(),
            path.clone().into_os_string(),
        ]);
        check_argument_nuls(&arguments)?;
        fit_process_command_line(self.program.as_os_str(), &arguments, 0)?;
        let mut file = platform::private_options()
            .create_new(true)
            .open(&path)
            .map_err(|error| {
                Error::io(format!(
                    "cannot create the activation record {}",
                    path.display()
                ))
                .with_source(error)
            })?;
        let written = (|| {
            secure_new_file(&file, &format!("the activation record {}", path.display()))?;
            file.write_all(record)
                .and_then(|()| file.sync_all())
                .map_err(|error| {
                    Error::io(format!(
                        "cannot write the activation record {}",
                        path.display()
                    ))
                    .with_source(error)
                })
        })();
        if let Err(error) = written {
            drop(file);
            return Err(remove_created_file(error, "the activation record", &path));
        }
        self.arguments = arguments;
        Ok(())
    }

    /// Keeps this CLI launch in its caller's session, process group, and console.
    #[cfg(feature = "cli")]
    pub(crate) fn for_foreground(mut self) -> Self {
        self.foreground = true;
        self
    }

    /// Returns the credential to journal before a spawn or use when attaching a session.
    pub fn capability(&self) -> &Capability {
        &self.capability
    }

    /// Returns the launch's log, outcome, control, and optional boot-console names.
    pub fn outputs(&self) -> &VmOutputs {
        &self.outputs
    }

    /// Adds an already opened resource to the inheritance allowlist, transferring ownership.
    ///
    /// The resource is not reopened, and remains open for the lifetime of this preparation.
    pub fn inherit(&mut self, resource: impl Into<InheritedHandle>) {
        self.inherit.push(resource.into());
    }

    /// Returns the same opened log that creation made, for example to take a liveness claim.
    pub fn log(&self) -> &File {
        &self.log
    }

    /// Returns the complete, checked OpenVMM arguments without starting a process.
    pub fn arguments(&self) -> &[OsString] {
        &self.arguments
    }

    /// Returns the checked capture context for either a fresh or live capture.
    ///
    /// The caller chooses whether and how to persist it; creation writes no context file.
    pub fn capture_context(&self) -> Option<&CaptureContext> {
        self.capture_context.as_ref()
    }

    /// Transfers the complete checked launch to the caller's launcher.
    ///
    /// Moves the same opened log and inherited resources, without cloning, reopening, rendering
    /// arguments again or rediscovering paths. Moves a restore's same bound listener, without
    /// putting it in the child's inheritance allowlist. Starts no process or new listener. The
    /// caller follows [`VmmCommand`]'s launch contract and may retain its capability and outputs
    /// for recovery. Read [`nic`](Self::nic) or [`capture_context`](Self::capture_context), or
    /// build a [`guest_restore_record`](Self::guest_restore_record) and
    /// [supply](Self::supply_activation_record) a restore's activation record, before consuming the
    /// preparation.
    pub fn into_command(self) -> VmmCommand {
        VmmCommand {
            program: self.program,
            arguments: self.arguments,
            working_dir: self.working_dir,
            capability: self.capability,
            outputs: self.outputs,
            inherit: self.inherit,
            log: self.log,
            breakaway_from_job: self.windows_breakaway,
            ready: self.ready,
        }
    }
}

/// Creates an inspectable cold launch or snapshot restore in `dir`, without starting a process.
///
/// A cold launch needs [`VmConfig::boot`]; a restore refuses it and calls [`Snapshot::accepts`]
/// with this host's actual time. A restore hard-links only the snapshot's OpenVMM files into the
/// new, fixed `openvmm/` view, requiring the same filesystem, and binds its ready listener before
/// any spawn. Both launch paths retain that same listener. Nothing is copied or restored from a
/// snapshot-parent fallback. The successful view and all output paths remain caller-owned.
/// The caller keeps the directory and runtime inputs stable during creation and a later spawn.
/// Caller-relative runtime and block-image paths become absolute during creation, without
/// resolving links or `..` components; output paths come from `dir`.
///
/// The log is created anew, privately, and kept open in [`Prepared`]. Other outputs are reserved
/// names that OpenVMM creates when it runs: existing entries at those names are refused, not
/// replaced. A failure closes and removes only files that this invocation created, preserving
/// every pre-existing entry and the caller's inputs. The capability is never written to disk.
/// With `DiskCapture::Fresh`, creation prepares and verifies sparse placeholder disks for a
/// blockless root, with no export, and OpenVMM captures to `openvmm/` with a deny-all NIC.
/// `DiskCapture::Live` instead checks the real bound lower and optional real scratch, preserves
/// root, managed tokens and original egress policy, creates no disks, and reserves the distinct
/// direct-child `openvmm-capture/` destination. Both retain a checked capture context.
/// No key, description or context file is written.
/// A capture-capable workload restore instead uses [`create_with_capture`], without Boot.
///
/// On Linux the caller holds its per-snapshot lock from this call, including adding the hard
/// links, through a peer-verified restore-ready event or the VM's verified exit, and around
/// removing `openvmm/`. NVX acquires no lock; Windows needs none. A restore whose caller dies
/// before OpenVMM connects the restore-ready endpoint cannot complete: OpenVMM checks the
/// snapshot's files before that one connection, which it does not retry, and the dead caller's
/// endpoint no longer listens. After the connection OpenVMM no longer checks those files, so
/// the caller needs no durable record of its in-flight restores; it keeps the VM's process as it
/// does for any launch.
///
/// Fails as [`Snapshot::accepts`] does, or with
/// [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) for Boot on a restore, a missing
/// boot, a refused configuration, a block path that OpenVMM would not attach as a raw image,
/// including, on a restore, an image whose extension is a lowercase `iso`, unrepresentable Linux
/// socket names, or a complete Windows command line beyond the portable limit.
/// The final check includes the actual runtime and output paths, with no reserve, on every host.
/// Filesystem failures have kind [`ErrorKind::Io`](crate::ErrorKind::Io), retaining their source;
/// a rollback failure is reported along with the original error.
pub fn create(
    runtime: &Runtime,
    config: &VmConfig,
    from: Option<&Snapshot>,
    dir: &VmDir,
) -> Result<Prepared> {
    prepare(runtime, config, from.map(RestoreSource::Clone), dir, None)
}

/// Prepares a workload restore with its checked, independently planned successor.
///
/// Like [`create`], this starts no process. It keeps A's hard-linked restore view at
/// `openvmm/` and reserves the distinct sibling `openvmm-capture/` for B. Both the destination
/// and finished `capture/` output must be absent, including links. The caller persists the
/// returned [`Prepared::capture_context`] and output ownership before spawning.
/// No Boot, kernel tokens, automatic shared-RAM file or private scratch path is synthesized.
/// OpenVMM exports the worker's private CoW memory only when the guest requests capture.
///
/// The caller holds the same source lock and keeps the same inputs stable as for [`create`].
/// Fails as [`create`] does, or with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported)
/// if `capture` belongs to a different snapshot.
pub fn create_with_capture(
    runtime: &Runtime,
    config: &VmConfig,
    from: &Snapshot,
    dir: &VmDir,
    capture: CapturePlan,
) -> Result<Prepared> {
    prepare(
        runtime,
        config,
        Some(RestoreSource::Clone(from)),
        dir,
        Some(capture),
    )
}

/// Internal instance preparation never creates, links or removes a restore view.
#[cfg(all(feature = "cli", target_os = "linux"))]
pub(in crate::host) fn create_instance(
    runtime: &Runtime,
    config: &VmConfig,
    from: &StoredSnapshot,
    dir: &VmDir,
    capture: CapturePlan,
    transaction: StorageGenerationId,
) -> Result<Prepared> {
    let mut prepared = prepare(
        runtime,
        config,
        Some(RestoreSource::Instance(from)),
        dir,
        Some(capture),
    )?;
    prepared.instance_transaction = Some(transaction);
    Ok(prepared)
}

/// Metadata references are not ownership permits; the consuming caller supplies that authority.
#[derive(Clone, Copy)]
enum RestoreSource<'a> {
    /// A clone-only source, linked into a new restore view.
    Clone(&'a Snapshot),
    /// Already-transferred metadata; the initial caller holds its ownership permit.
    #[cfg(all(feature = "cli", target_os = "linux"))]
    Instance(&'a StoredSnapshot),
}

impl RestoreSource<'_> {
    /// Returns only clone authority, never a transferred instance source.
    fn as_clone(&self) -> Option<&Snapshot> {
        match self {
            Self::Clone(snapshot) => Some(snapshot),
            #[cfg(all(feature = "cli", target_os = "linux"))]
            Self::Instance(_) => None,
        }
    }

    /// The common immutable resource and family projection.
    fn key(&self) -> &SnapshotKey {
        match self {
            Self::Clone(s) => s.key(),
            #[cfg(all(feature = "cli", target_os = "linux"))]
            Self::Instance(s) => s.key(),
        }
    }

    /// The captured address, without policy replacement.
    fn nic(&self) -> Option<NicConfig> {
        match self {
            Self::Clone(s) => s.nic(),
            #[cfg(all(feature = "cli", target_os = "linux"))]
            Self::Instance(s) => s.nic(),
        }
    }
}

/// Shares output ownership and rollback without deriving a restore's capture from Boot.
fn prepare(
    runtime: &Runtime,
    config: &VmConfig,
    from: Option<RestoreSource<'_>>,
    dir: &VmDir,
    recapture: Option<CapturePlan>,
) -> Result<Prepared> {
    if let Some(snapshot) = from {
        if let Some(snapshot) = snapshot.as_clone() {
            snapshot.require_clone()?;
        }
        if recapture
            .as_ref()
            .is_some_and(|plan| &plan.source != snapshot.key())
        {
            return Err(Error::unsupported(
                "the capture plan belongs to a different restore snapshot",
            ));
        }
        if config.boot.is_some() {
            return Err(Error::unsupported(
                "restoring a Snapshot does not take Boot",
            ));
        }
        match snapshot {
            RestoreSource::Clone(snapshot) => {
                snapshot.accepts(config, runtime, &HostTime::now()?)?
            }
            #[cfg(all(feature = "cli", target_os = "linux"))]
            RestoreSource::Instance(snapshot) => {
                snapshot.accepts_instance(config, runtime, &HostTime::now()?)?
            }
        }
    } else if config.boot.is_none() {
        return Err(Error::unsupported("creating a cold VM needs Boot"));
    }
    let capture = config.boot.as_ref().and_then(|boot| boot.capture.as_ref());
    if capture.is_some() {
        config.kernel_command_line()?;
    }
    VmDir::open(dir.path())?;
    let working_dir = vmm_working_dir(dir.path())?;
    let outputs = dir.outputs(config.console == ConsoleAttachment::Listener)?;
    let ready_endpoint = if from.is_some() && !cfg!(windows) {
        Some(dir.restore_ready_endpoint()?)
    } else {
        None
    };
    if !cfg!(windows) {
        check_sockets(
            dir.path(),
            outputs.console.is_some(),
            ready_endpoint.is_some(),
        )?;
        let canonical = filesystem::canonicalize(dir.path())
            .map_err(|error| io_error("resolve", dir.path(), error))?;
        for name in std::iter::once(CONTROL)
            .chain(outputs.console.as_ref().map(|_| CONSOLE))
            .chain(ready_endpoint.as_ref().map(|_| RESTORE_READY))
        {
            let endpoint = canonical.join(name);
            if endpoint.to_str().is_none() || endpoint.as_os_str().len() >= SOCKET_PATH_SIZE {
                return Err(Error::unsupported(format!(
                    "the canonical VM socket {} must be valid Unicode and shorter than \
                     {SOCKET_PATH_SIZE} bytes",
                    endpoint.display(),
                )));
            }
        }
    }
    let resolve = |path: &Path| -> Result<PathBuf> {
        // Keep invalid spellings for the renderer's existing required-path checks.
        if path.as_os_str().is_empty() || path.as_os_str().to_string_lossy().contains('\0') {
            return Ok(path.to_owned());
        }
        absolute(path).map_err(|error| {
            Error::io(format!("cannot resolve VM input {}", path.display())).with_source(error)
        })
    };
    let runtime = Runtime {
        openvmm: resolve(&runtime.openvmm)?,
        kernel: resolve(&runtime.kernel)?,
        initramfs: resolve(&runtime.initramfs)?,
        ..runtime.clone()
    };
    let mut config = config.clone();
    if let RootConfig::Layered(root) = &mut config.root {
        root.image = resolve(&root.image)?;
        if let UpperConfig::Scratch { path, .. } = &mut root.upper {
            *path = resolve(path)?;
        }
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, platform::PRIVATE_FILE_MODE);
    let log = options.open(&outputs.log).map_err(|error| {
        Error::io(format!(
            "cannot create the VM log {}",
            outputs.log.display()
        ))
        .with_source(error)
    })?;
    let mut created = Vec::new();
    let view = dir.path().join(OPENVMM);
    let mut created_view = false;
    let mut ready = None;
    let checked = (|| {
        secure_new_file(&log, "the new VM log")?;
        unused_output(&outputs.outcome)?;
        if !cfg!(windows) {
            unused_output(Path::new(&outputs.endpoint))?;
            if let Some(console) = &outputs.console {
                unused_output(Path::new(console))?;
            }
        }
        let capability = Capability(generate_capability()?);
        if let Some(snapshot) = from {
            if matches!(snapshot, RestoreSource::Clone(_)) {
                unused_output(&view)?;
            }
            if recapture.is_some() {
                unused_output(&dir.path().join(WORKLOAD_CAPTURE_DIR))?;
                unused_output(&dir.path().join(WORKLOAD_OUTPUT_DIR))?;
            }
            if let Some(endpoint) = &ready_endpoint {
                unused_output(Path::new(endpoint))?;
            }
            // The private directory stays caller-stable; setup can fail after creating it.
            if let Some(snapshot) = snapshot.as_clone() {
                created_view = true;
                create_private_dir(&view)?;
                snapshot.link_restore_view(&view, &mut created)?;
            }
            // Binding can leave its new socket if later listener setup fails.
            if let Some(endpoint) = &ready_endpoint {
                created.push(PathBuf::from(endpoint));
            }
            let listener = ReadyListener::bind(dir)?;
            let arguments = restore_arguments(
                &runtime,
                &config,
                snapshot,
                dir,
                &outputs,
                listener.endpoint(),
                recapture.as_ref(),
            )?;
            ready = Some(listener);
            let context = recapture.as_ref().map(|plan| CaptureContext {
                capture: plan.capture.clone(),
                nic: snapshot.nic(),
                console: plan.console,
                runtime: runtime.identity.clone(),
                hypervisor: runtime.hypervisor,
                cpu_profile: Some(snapshot.key().cpu_profile()),
            });
            return Ok((capability, arguments, snapshot.nic(), context));
        }
        let mut arguments = config.openvmm_arguments(
            &runtime,
            &outputs.endpoint,
            &outputs.outcome,
            outputs.console.as_deref(),
        )?;
        let nic = config
            .network
            .as_ref()
            .map(NetworkConfig::cold_nic)
            .transpose()?;
        let capture_context = match capture {
            Some(capture) if matches!(capture.disks, DiskCapture::Live { .. }) => {
                let destination = dir.path().join(WORKLOAD_CAPTURE_DIR);
                unused_output(&destination)?;
                unused_output(&dir.path().join(WORKLOAD_OUTPUT_DIR))?;
                let context = live_capture_context(&runtime, &config, capture, nic)?;
                arguments.extend([
                    "--snapshot-destination".into(),
                    destination.into_os_string(),
                ]);
                fit_process_command_line(runtime.openvmm.as_os_str(), &arguments, 0)?;
                Some(context)
            }
            Some(capture) => {
                let image_path = dir.path().join(CAPTURE_IMAGE);
                let scratch_path = dir.path().join(CAPTURE_SCRATCH);
                let destination = dir.path().join(OPENVMM);
                for path in [&image_path, &scratch_path, &destination] {
                    unused_output(path)?;
                }
                for path in [&image_path, &scratch_path] {
                    if path.to_str().is_none() {
                        return Err(Error::unsupported(
                            "capture block paths must be Unicode for OpenVMM",
                        ));
                    }
                    reject_disk_path(path, &path.display().to_string())?;
                }
                arguments.extend([
                    "--microvm-sandbox-block".into(),
                    format!("distro:file:{},ro", image_path.display()).into(),
                    "--microvm-sandbox-block".into(),
                    format!("scratch:file:{}", scratch_path.display()).into(),
                    "--snapshot-destination".into(),
                    destination.into_os_string(),
                ]);
                fit_process_command_line(runtime.openvmm.as_os_str(), &arguments, 0)?;
                let DiskCapture::Fresh { image, scratch } = &capture.disks else {
                    return Err(Error::unsupported(
                        "live capture lowering requires bound workload disks",
                    ));
                };
                let image = capture_disk(&image_path, *image, &mut created)?;
                let scratch = capture_disk(&scratch_path, *scratch, &mut created)?;
                Some(CaptureContext {
                    capture: CaptureConfig {
                        disks: DiskCapture::Fresh { image, scratch },
                        ..capture.clone()
                    },
                    nic,
                    console: config.console,
                    runtime: runtime.identity.clone(),
                    hypervisor: runtime.hypervisor,
                    cpu_profile: runtime.cpu_profile.clone(),
                })
            }
            None => None,
        };
        Ok((capability, arguments, nic, capture_context))
    })();
    match checked {
        Ok((capability, arguments, nic, capture_context)) => Ok(Prepared {
            program: runtime.openvmm.clone(),
            dir: dir.clone(),
            working_dir,
            windows_breakaway: runtime.windows_breakaway,
            foreground: false,
            capability,
            outputs,
            log,
            arguments,
            configuration: config,
            nic,
            #[cfg(target_os = "linux")]
            tap: None,
            inherit: Vec::new(),
            capture_context,
            ready,
            restored_tier: from.map(|snapshot| snapshot.key().tier()),
            #[cfg(feature = "cli")]
            instance_transaction: None,
        }),
        Err(mut error) => {
            drop(log);
            drop(ready);
            for path in created.iter().rev() {
                error = remove_created_file(error, "created VM entry", path);
            }
            if created_view {
                error = after_removal(error, "created restore view", &view, fs::remove_dir(&view));
            }
            Err(remove_created_file(
                error,
                "the created VM log",
                &outputs.log,
            ))
        }
    }
}

/// Checks a live capture's real bound lower and optional writable scratch, without creating disks.
fn live_capture_context(
    runtime: &Runtime,
    config: &VmConfig,
    capture: &CaptureConfig,
    nic: Option<NicConfig>,
) -> Result<CaptureContext> {
    let DiskCapture::Live {
        image,
        scratch,
        workload,
        ..
    } = &capture.disks
    else {
        return Err(Error::unsupported(
            "a live context needs live capture disks",
        ));
    };
    let RootConfig::Layered(root) = &config.root else {
        return Err(Error::unsupported("a live capture needs a layered root"));
    };
    if normalized(&root.image) != normalized(&workload.lower.path) {
        return Err(Error::unsupported(
            "a live capture must keep its bound lower path",
        ));
    }
    let lower = workload.lower.check()?;
    let actual_image = crate::host::sandbox::block_geometry(&lower, &root.image, "bound lower")?;
    if &actual_image != image {
        return Err(Error::unsupported(
            "the live capture lower geometry differs from its bound disk",
        ));
    }
    match (scratch, &root.upper) {
        (None, UpperConfig::Ram { .. }) => {}
        (Some(expected), UpperConfig::Scratch { path, .. }) => {
            let file = crate::host::seal::open_read(path).map_err(|error| {
                Error::io(format!(
                    "cannot open live capture scratch {}",
                    path.display()
                ))
                .with_source(error)
            })?;
            if !file
                .metadata()
                .map_err(|error| {
                    Error::io("cannot examine live capture scratch").with_source(error)
                })?
                .is_file()
                || crate::host::sandbox::block_geometry(&file, path, "live scratch")? != *expected
            {
                return Err(Error::unsupported(
                    "the live capture scratch geometry differs from its real disk",
                ));
            }
        }
        _ => {
            return Err(Error::unsupported(
                "the live capture upper differs from its checked disks",
            ));
        }
    }
    Ok(CaptureContext {
        capture: capture.clone(),
        nic,
        console: config.console,
        runtime: runtime.identity.clone(),
        hypervisor: runtime.hypervisor,
        cpu_profile: runtime.cpu_profile.clone(),
    })
}

/// Renders a restore without cold-boot inputs or a store/lease dependency.
fn restore_arguments(
    runtime: &Runtime,
    config: &VmConfig,
    snapshot: RestoreSource<'_>,
    dir: &VmDir,
    outputs: &VmOutputs,
    ready: &str,
    recapture: Option<&CapturePlan>,
) -> Result<Vec<OsString>> {
    let key = snapshot.key();
    let nic = snapshot.nic();
    check_endpoint(&outputs.endpoint, "endpoint")?;
    check_endpoint(ready, "restore-ready endpoint")?;
    for (name, path) in [
        ("Runtime.openvmm", runtime.openvmm.as_path()),
        ("report", outputs.outcome.as_path()),
    ] {
        if path.as_os_str().is_empty() || path.as_os_str().to_string_lossy().contains('\0') {
            return Err(Error::unsupported(format!(
                "{name} must name a path without a NUL"
            )));
        }
    }
    for endpoint in std::iter::once(&outputs.endpoint).chain(outputs.console.as_ref()) {
        if endpoint == ready
            || (runtime.hypervisor == Hypervisor::Whp && endpoint.eq_ignore_ascii_case(ready))
        {
            return Err(Error::unsupported(
                "restore-ready and console endpoints must be distinct",
            ));
        }
    }
    let console = config.console_backend(runtime, &outputs.endpoint, outputs.console.as_deref())?;
    let workload = key.workload();
    let mut arguments = if workload.is_some() {
        config.workload_restore_device_arguments(nic)?
    } else {
        config.restore_device_arguments(key.processors(), nic)?
    };
    arguments.extend([
        "--single-process".into(),
        "--hypervisor".into(),
        key.hypervisor().as_str().into(),
        "--restore-snapshot".into(),
        dir.path().join(OPENVMM).into_os_string(),
    ]);
    if key.tier() == SnapshotTier::InstanceCheckpoint {
        arguments.extend([
            "--snapshot-memory-restore-mode".into(),
            "direct-claimed".into(),
        ]);
    }
    if workload.is_none() && key.boot_processors() != 0 {
        arguments.extend([
            "--restore-processors".into(),
            config.processors.to_string().into(),
        ]);
    }
    if let Some(plan) = recapture {
        arguments.extend([
            "--snapshot-destination".into(),
            dir.path().join(WORKLOAD_CAPTURE_DIR).into_os_string(),
        ]);
        if let DiskCapture::Live {
            scratch: Some(_),
            generation_id,
            workload,
            ..
        } = &plan.capture.disks
        {
            arguments.extend([
                "--snapshot-generation-id".into(),
                generation_id.to_string().into(),
            ]);
            if let WorkloadUpper::Scratch { restore_mode, .. } = workload.root.upper
                && restore_mode != ScratchRestoreMode::PrivateCopy
            {
                arguments.extend([
                    "--snapshot-scratch-restore-mode".into(),
                    restore_mode.as_str().into(),
                ]);
            }
        }
    }
    if let Some(workload) = workload {
        arguments.extend([
            "--restore-generation-id".into(),
            workload.generation_id.to_string().into(),
        ]);
    } else {
        arguments.extend([
            "--restore-memory".into(),
            format!("{}M", config.memory_mib).into(),
        ]);
    }
    arguments.extend(["--restore-ready-path".into(), ready.into()]);
    arguments.extend(console_arguments(
        &console,
        &outputs.endpoint,
        &outputs.outcome,
    ));
    arguments.extend(runtime_arguments(&Runtime {
        cpu_profile: Some(key.cpu_profile()),
        ..runtime.clone()
    })?);
    check_argument_nuls(&arguments)?;
    fit_process_command_line(runtime.openvmm.as_os_str(), &arguments, 0)?;
    Ok(arguments)
}

/// A detached VM owned by its caller.
///
/// Dropping this value closes the process handle, not the VM. Its outputs remain caller-owned,
/// and its capability is the same credential returned by the preparation.
#[derive(Debug)]
pub struct Launched {
    /// The verified process, held independently of the child handle used during spawn.
    pub process: Process,
    /// The preparation's output files and endpoints.
    pub outputs: VmOutputs,
    /// The control credential, never written to disk.
    pub capability: Capability,
    /// The preparation's same restore-ready listener, absent for a cold launch.
    pub ready: Option<ReadyListener>,
    /// Retains only a foreground caller's child, for its status, and on Windows its job, which
    /// ends the child once this is dropped.
    #[cfg(feature = "cli")]
    child: ForegroundChild,
}

/// Reaps a foreground child on release without adding `Drop` to the public launch value; on
/// Windows, the release closes the job that ends the child if it still runs, as the job does when
/// its caller ends, however that ends.
#[cfg(feature = "cli")]
#[derive(Debug)]
struct ForegroundChild(Option<spawn::Launched>);

impl Launched {
    /// Opens the VM's control connection by `deadline`, once its own process serves the control
    /// endpoint, and authenticates with the launch capability.
    ///
    /// Returns once the VM accepted the capability and the guest acknowledged the session, which
    /// tells nothing of whether the guest's application is ready. Fails as [`Connection`]
    /// describes: with [`ConnectionErrorKind::Exited`] when the VM's process exits first, for
    /// example.
    pub fn connect(&self, deadline: Instant) -> Result<Connection, ConnectionError> {
        Connection::connect(
            &self.outputs.endpoint,
            self.process.reference(),
            self.capability.as_bytes(),
            deadline,
        )
    }

    /// Connects to the VM's boot console by `deadline`, as [`Console::connect`] does.
    pub fn console(&self, deadline: Instant) -> Result<Console> {
        Console::connect(&self.outputs, self.process.reference(), deadline)
    }
}

#[cfg(feature = "cli")]
impl Drop for ForegroundChild {
    fn drop(&mut self) {
        if let Some(child) = self.0.take() {
            child.detach();
        }
    }
}

#[cfg(feature = "cli")]
impl Launched {
    /// Polls the owned child independently of its optional outcome report.
    pub(crate) fn wait_status(&mut self, timeout: Duration) -> io::Result<Option<i32>> {
        Ok(self
            .child_mut()?
            .wait_timeout(timeout)?
            .map(|status| status as i32))
    }

    /// Returns the owned child, whose status [`Self::wait_status`] polls.
    fn child_mut(&mut self) -> io::Result<&mut spawn::Launched> {
        self.child
            .0
            .as_mut()
            .ok_or_else(|| io::Error::other("the VM has no child owned by this caller"))
    }
}

/// Returns the directory in which the VMM of the VM directory `dir` starts: on Windows, the
/// system directory, such as `C:\Windows\System32`, and on other hosts, `dir`.
///
/// Windows starts no process in a directory whose absolute path exceeds 258 UTF-16 code units,
/// whatever its prefix and whether the host enables long paths, while a VM directory's path may
/// be longer. OpenVMM uses its working directory only to resolve the relative paths of its
/// arguments, and [`create`] gives it absolute ones, so a VMM on Windows starts in the system
/// directory, which every host has, whose path is short, and which only administrators may
/// change: a relative path that a caller lets through names no file that another user could have
/// placed there, and OpenVMM cannot create a file there. On other hosts, which have no such
/// limit, the VMM starts in its VM directory.
///
/// Fails on Windows as `GetSystemDirectoryW` fails.
fn vmm_working_dir(dir: &Path) -> Result<PathBuf> {
    #[cfg(windows)]
    {
        let _ = dir;
        platform::system_directory().map_err(|error| {
            Error::io("cannot read the system directory in which the VMM starts").with_source(error)
        })
    }
    #[cfg(not(windows))]
    Ok(dir.to_owned())
}

/// Starts a prepared launch and returns its verified, detached process and any ready listener.
///
/// The capability reaches OpenVMM only on standard input, followed by end-of-file. The opened
/// log becomes standard output and error without reopening its path. Only the preparation's
/// owned inheritance allowlist and standard streams reach the child.
///
/// On Linux the child starts in a new session, with the caller's umask without its owner's bits;
/// the caller's umask is unchanged. On Windows it starts without a console, in its log-named
/// job, outside the caller's job when the runtime requests breakaway. A taken or untrusted log
/// job name is refused. Other processes started during its inheritance window never join that
/// job, but may inherit its handles: Windows callers coordinate their own other spawns, for
/// example with their own lock around this function and their other process starts. The
/// library's inheritance lock remains internal to this spawn.
///
/// The caller keeps the directory and runtime inputs stable through creation and spawn.
/// A failure after child creation terminates only that child and waits for its confirmed exit.
/// Output paths are not removed. Host failures have kind [`ErrorKind::Io`](crate::ErrorKind::Io),
/// retaining their source. An unconfirmed exit has kind
/// [`ErrorKind::StillRunning`](crate::ErrorKind::StillRunning), with the original error.
pub fn spawn(prepared: Prepared) -> Result<Launched> {
    spawn_verified(prepared, spawn::Launched::process)
}

/// A confirmed VM exit, with the outcome-report read kept separate from exit proof.
#[derive(Debug)]
pub struct Stopped {
    /// Exit was confirmed before any forced termination was attempted.
    pub self_exited: bool,
    /// Forced termination through the verified process was attempted.
    pub forced: bool,
    /// The outcome summary, missing report, or report-read error after confirmed exit.
    pub report: Result<Option<Report>>,
}

/// Stops a VM, returning only after its verified process has exited.
///
/// Unless exit is already confirmed, calls `graceful` with `grace`, bounded by `deadline`,
/// then waits until that grace deadline. The callback must respect the supplied deadline;
/// its boolean request result is not exit proof. If exit is still unconfirmed, attempts
/// forced termination and waits until `deadline`. A failed termination is harmless only
/// when that final wait confirms exit.
///
/// An unconfirmed exit fails with [`ErrorKind::StillRunning`](crate::ErrorKind::StillRunning),
/// retaining host errors. The caller keeps the process in that case. A process that the forced
/// termination reached, but that has not exited by `deadline`, is stuck exiting, and the error
/// says so: it runs no code of its own any longer, but the host has not let it exit, as Windows
/// keeps a process whose I/O a driver neither completes nor cancels.
/// Report-read errors have kind [`ErrorKind::Io`](crate::ErrorKind::Io)
/// inside [`Stopped::report`], never hiding confirmed exit.
pub fn stop(
    process: &Process,
    outputs: &VmOutputs,
    graceful: impl FnOnce(Instant) -> bool,
    grace: Instant,
    deadline: Instant,
) -> Result<Stopped> {
    let failure = |kill_error: Option<&io::Error>| {
        let mut message = format!(
            "cannot confirm exit of VM process {}",
            process.reference().pid
        );
        if let Some(error) = kill_error {
            message.push_str(&format!("; forced termination failed: {error}"));
        }
        Error::new(crate::ErrorKind::StillRunning, message)
    };
    let wait = |until| {
        process
            .wait(until)
            .map_err(|error| failure(None).with_source(error))
    };
    let self_exited = if wait(Instant::now())?.is_some() {
        true
    } else {
        let grace = grace.min(deadline);
        graceful(grace);
        wait(grace)?.is_some()
    };
    if !self_exited {
        let kill_error = process.kill().err();
        let exited = process
            .wait(deadline)
            .map_err(|error| failure(kill_error.as_ref()).with_source(error))?;
        if exited.is_none() {
            return Err(match kill_error {
                Some(source) => failure(Some(&source)).with_source(source),
                None => Error::new(
                    crate::ErrorKind::StillRunning,
                    format!(
                        "cannot confirm exit of VM process {}: it is stuck exiting after its forced \
                         termination",
                        process.reference().pid
                    ),
                ),
            });
        }
    }
    Ok(Stopped {
        self_exited,
        forced: !self_exited,
        report: report::read(&outputs.outcome),
    })
}

/// Keeps the child owned until its process identity is verified, or its exit is confirmed.
fn spawn_verified(
    prepared: Prepared,
    verify: impl FnOnce(&spawn::Launched) -> io::Result<Process>,
) -> Result<Launched> {
    spawn_verified_with_cleanup(prepared, verify, spawn::Launched::kill_and_confirm_exit)
}

/// Keeps cleanup proof distinct from a request to terminate the owned child.
fn spawn_verified_with_cleanup(
    prepared: Prepared,
    verify: impl FnOnce(&spawn::Launched) -> io::Result<Process>,
    cleanup: impl FnOnce(spawn::Launched) -> io::Result<()>,
) -> Result<Launched> {
    let Prepared {
        program,
        working_dir,
        windows_breakaway,
        foreground,
        capability,
        outputs,
        log,
        arguments,
        inherit,
        ready,
        ..
    } = prepared;
    let command = spawn::VmmCommand {
        program,
        arguments,
        working_dir,
        breakaway_from_job: windows_breakaway,
        inherit: inherit.iter().map(Inherited::new).collect(),
    };
    let child = spawn::spawn_vm_with_mode(&command, capability.as_bytes(), log, foreground)
        .map_err(|error| {
            let unconfirmed = error
                .get_ref()
                .and_then(|source| source.downcast_ref::<Error>())
                .is_some_and(|source| source.kind() == crate::ErrorKind::StillRunning);
            Error::new(
                if unconfirmed {
                    crate::ErrorKind::StillRunning
                } else {
                    crate::ErrorKind::Io
                },
                "cannot spawn the VM",
            )
            .with_source(error)
        })?;
    let process = match verify(&child) {
        Ok(process) => process,
        Err(error) => {
            let (kind, message) = match cleanup(child) {
                Ok(()) => (
                    crate::ErrorKind::Io,
                    "cannot verify the spawned VM".to_owned(),
                ),
                Err(cleanup) => (
                    crate::ErrorKind::StillRunning,
                    format!("cannot verify the spawned VM; cannot confirm its exit: {cleanup}"),
                ),
            };
            return Err(Error::new(kind, message).with_source(error));
        }
    };
    #[cfg(feature = "cli")]
    let child = if foreground {
        Some(child)
    } else {
        child.detach();
        None
    };
    #[cfg(not(feature = "cli"))]
    child.detach();
    Ok(Launched {
        process,
        outputs,
        capability,
        ready,
        #[cfg(feature = "cli")]
        child: ForegroundChild(child),
    })
}

/// Creates one private sparse capture disk and verifies the geometry OpenVMM presents.
fn capture_disk(
    path: &Path,
    expected: BlockGeometry,
    created: &mut Vec<PathBuf>,
) -> Result<BlockGeometry> {
    let failed = |error| {
        Error::io(format!("cannot create capture disk {}", path.display())).with_source(error)
    };
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, platform::PRIVATE_FILE_MODE);
    let file = options.open(path).map_err(failed)?;
    created.push(path.to_owned());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        file.set_permissions(fs::Permissions::from_mode(platform::PRIVATE_FILE_MODE))
            .map_err(failed)?;
    }
    if let Some(problem) = platform::private_file_problem(&file).map_err(failed)? {
        return Err(Error::io(format!(
            "the capture disk {} {problem}",
            path.display()
        )));
    }
    platform::make_sparse(&file).map_err(failed)?;
    file.set_len(expected.length).map_err(failed)?;
    let actual = crate::host::sandbox::block_geometry(&file, path, "capture disk")?;
    if actual != expected {
        return Err(Error::unsupported(format!(
            "capture disk {} has actual geometry {actual:?}, not requested {expected:?}",
            path.display()
        )));
    }
    Ok(actual)
}

/// Makes the new file `file`, which `what` names, private to the current user, and refuses it
/// unless the host confirms that it is.
///
/// On Unix, the umask may have cleared bits of the mode that the file was created with, even the
/// owner's permission to read it, which OpenVMM then could not open, so the mode is set again
/// through the file.
fn secure_new_file(file: &File, what: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        file.set_permissions(fs::Permissions::from_mode(platform::PRIVATE_FILE_MODE))
            .map_err(|error| Error::io(format!("cannot make {what} private")).with_source(error))?;
    }
    if let Some(problem) = platform::private_file_problem(file)
        .map_err(|error| Error::io(format!("cannot check {what}")).with_source(error))?
    {
        return Err(Error::io(format!("{what} {problem}")));
    }
    Ok(())
}

/// Adds to `error` that `what` at `path` could not be removed, unless `removal` succeeded or the
/// entry was already gone.
fn after_removal(error: Error, what: &str, path: &Path, removal: io::Result<()>) -> Error {
    match removal {
        Err(cleanup) if cleanup.kind() != io::ErrorKind::NotFound => Error::new(
            error.kind(),
            format!(
                "{error}; cannot remove {what} {}: {cleanup}",
                path.display()
            ),
        )
        .with_source(error),
        _ => error,
    }
}

/// Removes the file at `path`, which `what` names and which the operation that failed with
/// `error` created, and adds to `error` a removal that fails, as [`after_removal`] does.
fn remove_created_file(error: Error, what: &str, path: &Path) -> Error {
    after_removal(error, what, path, fs::remove_file(path))
}

/// Refuses an existing output entry without opening, replacing, or removing it.
fn unused_output(path: &Path) -> Result<()> {
    let error = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => error,
        Ok(_) => io::Error::new(io::ErrorKind::AlreadyExists, "the output already exists"),
    };
    Err(Error::io(format!("cannot reserve VM output {}", path.display())).with_source(error))
}

#[cfg(test)]
mod tests;
