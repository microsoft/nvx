//! Templates and clones in the guest: the guest restore of each clone that a restore of a
//! template's snapshot starts, once its capture repaired it, for a guest init or agent, whether
//! or not it is PID 1.
//!
//! A platform template is a VM whose snapshot holds no tenant's root, so that every clone that a
//! restore of the snapshot starts can attach its own image, upper, and export. Its guest captures
//! through [`snapshot::capture`](crate::guest::snapshot::capture), with nothing mounted from the
//! devices that its clones replace, in one call that, in each clone that a restore of the
//! snapshot starts, also repairs the restore before it returns the [`Repaired`] clone, as the
//! [`snapshot`](crate::guest::snapshot) module tells. A failure names the [`CaptureStage`] that
//! failed and its [`CaptureCause`].
//!
//! # Repair
//!
//! In a clone, the capture repairs the restore before it returns, and before anything else runs,
//! in order:
//!
//! 1. checks that the restore holds its seed, and that its capture did not finish it;
//! 2. reads the online CPUs, which must be a prefix of the CPUs, those that the clone captured
//!    online. With a processor target, which may not be below them, it brings each CPU of the
//!    target's prefix that is offline online, through sysfs, as `nvx-snapshot` does, and verifies
//!    that the online CPUs are the target's prefix. Those are CPUs that the VM has had since its
//!    boot, offline until then, so no device is plugged;
//! 3. with a memory target, checks it before it adds any memory block: the kernel's memory block
//!    size must be 128 MiB, and the restore's ranges, aligned to it, must continue the RAM that
//!    the clone captured, in logical order: the first starts where the blocks that the kernel
//!    had before the activation end, and low RAM, which ends at 3 GiB, continues as high RAM at
//!    4 GiB, so that there is at most one range of each, and none enters the MMIO aperture
//!    between them. The host bounds the target by the snapshot's RAM capacity, of which the
//!    guest has no record: OpenVMM's restore refuses a target above it, in
//!    `validate_restore_memory_target`, as the host's plan of the clone does before its launch.
//!    The repair then adds each block of the ranges that the kernel lacks, through its memory
//!    probe interface, onlines each that is not online, and verifies that it is, as
//!    `nvx-snapshot` does;
//! 4. reseeds the kernel's random number generator with the seed, through
//!    [`reseed::reseed`](crate::guest::reseed::reseed), then drops the seed, which zeroes its
//!    bytes. Nothing before draws randomness, from `getrandom` or from `/dev/urandom`;
//! 5. finishes the restore through the time ABI, with the acknowledgement when
//!    the host gates its input until then, and the CPUs that it brought online, which hands the
//!    deferred time work to the time daemon: the restore checks, of the new CPUs too, the stall
//!    detectors' grace period and release, and the wall-clock discipline's fast cadence. The
//!    caller starts the daemon with [`TimeAbi::start_daemon`] at boot, before the capture, and
//!    supervises it. A finish without a running daemon fails with a violation of the time ABI's
//!    check C10, and in report-only mode, it runs the work itself before it returns. The work
//!    may end after the clone is ready, and its failures are fatal repair failures: the daemon
//!    reports them as violations of the time ABI, which stop the VM, with the time ABI's status,
//!    unless the ABI is report-only, since the daemon enforces it.
//!
//! This resource-activation path is for platform snapshots. With
//! [`RestoreMode::RestoreMachine`](crate::guest::snapshot::RestoreMode::RestoreMachine), a
//! frozen workload keeps its assembled root and captured resources: target resources, replacement
//! network settings and activation records are refused. After reseed, the caller's
//! [`MachineRepair`](crate::guest::snapshot::MachineRepair) refreshes identity and runs its hook,
//! each once and before acknowledgement. It thaws after capture returns, then reports resumed
//! Ready without constructing this module's activation state machine.
//!
//! It returns the [`Repaired`] clone: its new VM generation ID, its number of online CPUs, the
//! size of its online memory blocks, which a guest restore checks against the resources that its
//! record expects, when it acknowledged the restore, and the activation record that its restore
//! packet carried, [`Repaired::activation_record`], undecoded. The repair never brings a CPU
//! online twice nor adds a memory block twice, and runs the reseed and the finish at most once. A
//! failure is a [`RepairError`], which names the [`RepairStage`] that failed, its
//! [`RepairCause`], and the repair's [`RepairProgress`], and selects the status with which the
//! caller ends the VM, [`RepairError::status`], which `nvx::protocol::status` documents: the
//! capture fails with it, as a [`CaptureCause::Repair`], and the guest must end.
//!
//! # Strict mode
//!
//! The capture and the repair take the time ABI in strict mode, [`TimeAbi::strict`], unless the
//! kernel command line makes it report-only: a violation of the ABI fails them, after its
//! violation event, with [`TimeError::Violation`], whose
//! [`status`](crate::guest::time::Violation::status) is the one with which the ABI would have
//! stopped the VM, rather than stopping the VM, so that the caller owns the VM's exit status and
//! its shutdown. A capture request fails so in a clone whose restore the time ABI could not
//! repair, with 195, as a [`CaptureStage::Capture`] failure, and a repair, with 195 or 193, as
//! [`RepairError::status`] tells. The time daemon enforces the ABI all the same: a violation that
//! it reports stops the VM, unless the ABI is report-only.
//!
//! # Guest restore
//!
//! A repaired clone then takes its own configuration from the activation record that its restore
//! packet carried, through a [`GuestRestore`] of the [`Repaired`] clone, which holds no admission
//! fence and makes no system call. The host supplied the record at the clone's launch, and
//! OpenVMM sealed it in the packet before the first restored vCPU ran, so the clone takes nothing
//! of the host to activate: it activates as soon as it runs, while the host connects. The guest
//! restore is independent of any framing: the adapter hands it the guest-restore record that the
//! packet's activation record holds, passes it what it receives on the clone's NVXS session, each
//! a [`GuestRestoreInput`], and does what each [`GuestRestoreAction`] that it returns says. Its
//! [`GuestRestoreState`]s, in order, are:
//!
//! 1. pending: [`GuestRestore::accept`] decodes the record with
//!    [`GuestRestoreRecord::decode`](crate::guest_restore::GuestRestoreRecord::decode), and
//!    accepts it only as a clone's, with a restore section, that expects the CPU count and the
//!    memory size that the repair reports, before anything has a side effect. A packet without a
//!    record fails the guest restore;
//! 2. activating: the adapter applies the accepted record in its own space, which activates the
//!    root and the workload with its settings, as below, then reports the result to
//!    [`GuestRestore::complete`];
//! 3. applied, if the application completed before the host asked for Ready in its current
//!    session: the guest restore awaits the host's request, which makes it ready;
//! 4. ready, with the mappings pending: the application completed, and the host asked for Ready,
//!    which got what Ready reports beside the adapter's own identities, such as its build, a
//!    [`GuestRestoreReady`](crate::guest_restore::GuestRestoreReady): that the guest restore
//!    applied, with the record's transaction ID. The host's mapping table, which the record
//!    announced, and the start of the sandbox follow in the adapter's order, as after a cold boot;
//! 5. started: the adapter's order started the sandbox, which [`GuestRestore::start`] records.
//!
//! The clone's control session runs beside the guest restore. The clone takes the reset that the
//! restore queued for the session that the guest attached before the capture, which the adapter
//! acknowledges, and the host then asks for the clone's Ready, first in each of its sessions:
//! OpenVMM's broker refuses the guest's records while no host is attached, which the guest cannot
//! tell, so the guest answers the host's request rather than sending Ready unasked. A request for
//! Ready that comes while the record applies joins the guest restore, whose completion answers it,
//! one that comes once the record applied makes the clone ready, and gets its Ready, and one that
//! comes once it is ready gets the established Ready, without activating again: the clone is ready
//! only once a Ready answers the host, so that its deadline ends a clone whose host never asks. A
//! reset of the session, such as once the host's attachment ended, changes nothing of the guest
//! restore, whose record came with the restore, so that a later session gets the same Ready: it
//! abandons only a request for Ready of the earlier session. Any other request before the clone is
//! ready, and a guest restore that failed, wholly or partway, are final. The guest restore's
//! deadline, which the caller chooses, starts at the restore's acknowledgement, or, for a restore
//! that the host did not gate until one, when the caller makes the guest restore, and nothing
//! extends it: the adapter wakes by it, and [ticks](GuestRestore::tick) the guest restore then,
//! however slowly its input trickles in, and whether or not its output drains. A failure is a
//! [`GuestRestoreFailure`], which names the [`GuestRestoreState`] in which the guest restore
//! failed and its [`GuestRestoreCause`], and which every later call returns again. The guest
//! restore never powers the VM off: the adapter reports the failure, and ends the VM.
//!
//! The [guest-agent guidelines] give the order of a restore around the guest restore, from
//! [`GuestRestore::new`] to Ready, with nvx-init as the worked example, and the obligations of
//! its caller, which the guest restore enforces none of.
//!
//! [guest-agent guidelines]: https://github.com/microsoft/nvx/blob/dev/doc/guest-agent-guidelines.md
//!
//! Each adapter applies the record in its own space, and the library applies none of it.
//! nvx-init applies it with NVX's own space, internal reference code private to the crate, as a
//! cold boot assembles its root, by the guest restore's deadline, and starts no process. The
//! guidelines give the interface of that space and the rules that it keeps, which another init's
//! space may adapt, under [Build the space].
//!
//! [Build the space]: https://github.com/microsoft/nvx/blob/dev/doc/guest-agent-guidelines.md#build-the-space
//!
//! # Example
//!
//! ```no_run
//! use std::time::{Duration, Instant};
//!
//! use nvx::guest::restore::GuestRestore;
//! use nvx::guest::snapshot::{self, Captured, Devices, Disks, Disposition, RestoreMode};
//! use nvx::protocol::root::{DISTRO_MMIO_BASE, SCRATCH_MMIO_BASE};
//!
//! // At boot, the agent started the time daemon with `TimeAbi::start_daemon`, and supervises it.
//! let devices = Devices {
//!     distro: DISTRO_MMIO_BASE,
//!     scratch: SCRATCH_MMIO_BASE,
//!     filesystem_tag: "microvm".to_owned(),
//! };
//! let timeout = Duration::from_secs(30);
//! match snapshot::capture(&devices, Disks::Fresh, RestoreMode::ActivatePlatform, Instant::now() + timeout) {
//!     Ok(Captured::Restored(repaired)) => {
//!         // A clone continues here, repaired: its memory activated, its kernel reseeded, and its
//!         // restore acknowledged.
//!         println!("{} CPUs, {} bytes of memory", repaired.cpus(), repaired.memory());
//!         // Its fence-free guest restore takes the record of its restore packet, which the agent
//!         // applies at once, then answers its control session's request for Ready, and admits
//!         // executions only after Ready. This agent's host supplied the guest-restore record's
//!         // bytes alone as the clone's activation record, with no framing of its own.
//!         let mut restore = GuestRestore::new(&repaired, timeout, Instant::now());
//!         match restore.accept(Instant::now(), repaired.activation_record()) {
//!             Ok(record) => {
//!                 let mappings = record.configuration().mappings;
//!                 println!("activate {mappings} mappings by {:?}", restore.deadline());
//!             }
//!             // The agent ends the VM, after an error line.
//!             Err(failure) => eprintln!("{failure}"),
//!         }
//!     }
//!     Ok(Captured::Continued) => println!("the VM continued without a restore"),
//!     Err(failure) => match failure.disposition {
//!         // The guest goes on, and the agent reports the failure.
//!         Disposition::Resumed => eprintln!("{failure}"),
//!         // The agent ends the VM with the failure's status, after an error line.
//!         Disposition::MustEnd { status } => {
//!             eprintln!("{failure}");
//!             std::process::exit(status.into());
//!         }
//!         // A disposition that a later version adds cannot be known to be safe.
//!         _ => std::process::exit(125),
//!     },
//!     // Nor can an outcome that a later version adds.
//!     Ok(_) => std::process::exit(125),
//! }
//! ```
//!
//! # Privileges and effects
//!
//! The operations need the guest's root user and the privileges of the time ABI's calls, and the
//! reseed needs `CAP_SYS_ADMIN`. The capture reads the mount table of the caller's mount
//! namespace, which must be the one where the guest mounts its devices, such as its initial
//! namespace, and the repair reads the kernel's CPU and memory interfaces in sysfs, and writes
//! the states of the CPUs that it brings online and its memory interface. They mount nothing and
//! start no thread. An adopted rollback and a report-only finish without a running time daemon
//! run full deferred time work synchronously, with a bounded grace-period helper, and therefore
//! require a process with no other thread. They collect only their own child. Other paths start
//! no process and collect no child's status. They never power the VM off, so a caller that is
//! not PID 1 keeps its own reaping, transport, and shutdown. The guest restore needs no privilege, and
//! makes no system call and changes no admission fence: a record's application needs the
//! privileges of the adapter's own space.

pub(crate) mod state;
#[cfg(test)]
mod tests;

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::GenerationId;
use super::root::{self, Paths};
use super::snapshot::DeviceNumber;
use super::sys;
use super::time::{
    CaptureOutcome, CaptureRequest, PreparationResult, PreparationToken, TimeAbi, TimeError,
};

pub(crate) use self::state::{Applied, ApplyError, RootTemplate, apply};
pub use self::state::{
    GuestRestore, GuestRestoreAction, GuestRestoreCause, GuestRestoreFailure, GuestRestoreInput,
    GuestRestoreState, MACHINE_ID_FILE, RESOLVER_FILE,
};
pub use super::snapshot::{MOUNT_TABLE_LIMIT, Mounted, Origin};
pub use super::snapshot::{
    RangeFault, RepairCause, RepairError, RepairProgress, RepairStage, Repaired,
};

/// The mount table of the calling process's mount namespace, below procfs.
const MOUNT_TABLE: &str = "self/mountinfo";
/// The directory of the block devices' sysfs entries, below sysfs, which names each by its
/// device number, `MAJ:MIN`.
const BLOCK_DEVICES: &str = "dev/block";

/// A stage of a capture, which a [`CaptureFailure`](crate::guest::snapshot::CaptureFailure)
/// names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CaptureStage {
    /// Closing a fence of workload admission, a stage that no capture has: the capture holds no
    /// fence, and its caller keeps its own executions still.
    Fence,
    /// Checking that nothing is mounted from the template's devices or an overlay.
    Mounts,
    /// Waiting for the time ABI's boot checks.
    BootChecks,
    /// Running the time ABI's capture checks, after which the calling thread must hold none of
    /// the permission for the time ABI's ports.
    CaptureChecks,
    /// Saving the stall detectors' settings and suppressing the detectors.
    Suppression,
    /// Reading the VM generation ID.
    GenerationId,
    /// Requesting the capture, and repairing the time of a restore.
    Capture,
    /// Restoring the stall detectors' settings.
    Release,
    /// Repairing the clone's resources, entropy and acknowledgement after a restore.
    Repair,
}

impl fmt::Display for CaptureStage {
    /// Writes what the stage does, such as `check the mount table`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Fence => "fence workload admission",
            Self::Mounts => "check the mount table",
            Self::BootChecks => "wait for the time ABI's boot checks",
            Self::CaptureChecks => "run the time ABI's capture checks",
            Self::Suppression => "suppress the stall detectors",
            Self::GenerationId => "read the VM generation ID",
            Self::Capture => "request the capture",
            Self::Repair => "repair the restored clone",
            Self::Release => "restore the stall detectors",
        })
    }
}

/// Why a stage of a capture failed, which a
/// [`CaptureFailure`](crate::guest::snapshot::CaptureFailure) holds.
#[derive(Debug)]
#[non_exhaustive]
pub enum CaptureCause {
    /// A system call failed with this error: a read of the mount table or of a device's entries
    /// in procfs and sysfs, which names the file, a mount table longer than [`MOUNT_TABLE_LIMIT`]
    /// or of another form than the kernel's, or a save or restore of the stall detectors'
    /// settings.
    Io(io::Error),
    /// Something is mounted from a device from which the capture must find nothing mounted, or
    /// from an overlay.
    Mounted(Mounted),
    /// The stall detectors' settings are saved already, by a capture that is still pending, which
    /// restores them.
    Pending,
    /// A call of the time ABI failed: a violation that a strict or report-only call reports, or a
    /// failure of its ports, its time state, or its entropy file.
    Time(TimeError),
    /// The inline repair of a restored clone failed, with its existing stage and progress.
    Repair(RepairError),
}

impl fmt::Display for CaptureCause {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => formatter.write_str(&sys::describe(error)),
            Self::Mounted(mounted) => mounted.fmt(formatter),
            Self::Pending => formatter.write_str("a capture is already pending"),
            Self::Time(error) => error.fmt(formatter),
            Self::Repair(error) => error.fmt(formatter),
        }
    }
}

/// What a capture reads of the kernel and asks of the time ABI, which the tests' fake replaces.
pub(super) trait System: Send {
    /// Reads the mount table of the calling process's mount namespace, at most one byte more than
    /// [`MOUNT_TABLE_LIMIT`] of it.
    fn mount_table(&mut self) -> io::Result<Vec<u8>>;

    /// Returns the canonical sysfs directories of the virtio MMIO windows at `mmio` whose devices
    /// the kernel added, below which it creates their block devices and partitions.
    fn windows(&mut self, mmio: u64) -> io::Result<Vec<PathBuf>>;

    /// Returns the canonical sysfs directory of the block device whose number is `device`.
    fn block_device(&mut self, device: DeviceNumber) -> io::Result<PathBuf>;

    /// Prepares strictly by the caller deadline, retaining suppression ownership on failure.
    fn pre_capture_until(&mut self, deadline: Instant) -> PreparationResult;

    /// Restores the stall detectors' settings, as [`TimeAbi::cancel_capture`] does.
    fn cancel_capture(
        &mut self,
        token: PreparationToken,
    ) -> Result<(), super::time::CancellationError>;

    /// Reads the VM generation ID, as [`TimeAbi::generation_id`] does.
    fn generation_id(&mut self) -> Result<GenerationId, TimeError>;

    /// Requests a capture, as [`TimeAbi::capture`] does.
    fn capture(&mut self, request: CaptureRequest) -> Result<CaptureOutcome, (TimeError, bool)>;
}

/// The guest's kernel, at the paths of its interfaces, and its time ABI.
struct LiveSystem {
    /// The directories of the kernel's interfaces.
    paths: Paths,
    /// The time ABI of [`live_abi`].
    abi: TimeAbi,
    /// The caller's pre-request deadline, cleared before the request.
    deadline: Option<Instant>,
}

/// Returns the live capture seam with an explicit optional pre-request deadline.
pub(super) fn capture_system(deadline: Option<Instant>) -> Box<dyn System> {
    Box::new(LiveSystem {
        paths: Paths::default(),
        abi: live_abi(),
        deadline,
    })
}

/// Returns the time ABI of the capture and of the repair: in strict mode, unless the kernel
/// command line makes it report-only.
pub(super) fn live_abi() -> TimeAbi {
    TimeAbi::new().strict()
}

impl System for LiveSystem {
    fn mount_table(&mut self) -> io::Result<Vec<u8>> {
        sys::FileLock::check_deadline(self.deadline)?;
        let path = self.paths.proc.join(MOUNT_TABLE);
        let mut table = Vec::new();
        File::open(&path)
            .and_then(|file| {
                file.take(MOUNT_TABLE_LIMIT as u64 + 1)
                    .read_to_end(&mut table)
            })
            .map_err(|error| at(&path, &error))?;
        sys::FileLock::check_deadline(self.deadline)?;
        Ok(table)
    }

    fn windows(&mut self, mmio: u64) -> io::Result<Vec<PathBuf>> {
        sys::FileLock::check_deadline(self.deadline)?;
        let windows = root::window_directories(&self.paths, mmio)
            .map_err(|error| at(&self.paths.proc.join("iomem"), &error))?;
        let mut directories = Vec::with_capacity(windows.len());
        for window in windows {
            sys::FileLock::check_deadline(self.deadline)?;
            match fs::canonicalize(&window) {
                Ok(directory) => directories.push(directory),
                // The kernel lists the window before it adds the window's device, from which
                // nothing is mounted yet.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(at(&window, &error)),
            }
        }
        sys::FileLock::check_deadline(self.deadline)?;
        Ok(directories)
    }

    fn block_device(&mut self, device: DeviceNumber) -> io::Result<PathBuf> {
        sys::FileLock::check_deadline(self.deadline)?;
        let path = self.paths.sys.join(BLOCK_DEVICES).join(device.to_string());
        let directory = fs::canonicalize(&path).map_err(|error| at(&path, &error))?;
        sys::FileLock::check_deadline(self.deadline)?;
        Ok(directory)
    }

    fn pre_capture_until(&mut self, deadline: Instant) -> PreparationResult {
        self.abi.pre_capture_until(deadline)
    }

    fn cancel_capture(
        &mut self,
        token: PreparationToken,
    ) -> Result<(), super::time::CancellationError> {
        self.abi.cancel_capture_until(token, self.deadline)
    }

    fn generation_id(&mut self) -> Result<GenerationId, TimeError> {
        self.abi.generation_id_until(self.deadline)
    }

    fn capture(&mut self, request: CaptureRequest) -> Result<CaptureOutcome, (TimeError, bool)> {
        let result = self.abi.capture_until(request, self.deadline);
        if result
            .as_ref()
            .err()
            .is_none_or(|(_, unbounded)| *unbounded)
        {
            self.deadline = None;
        }
        result
    }
}

/// Returns `error`, of an operation on `path`, as an error of the same kind whose text names the
/// path, such as `/proc/self/mountinfo: Permission denied`.
pub(super) fn at(path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("{}: {}", path.display(), sys::describe(error)),
    )
}
