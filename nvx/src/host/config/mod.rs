//! The configuration of a VM, as one value that [`VmConfig::check`] checks without reading the
//! host: the VM's processors and memory, its [`RootConfig`], the [`View`] that its workload has
//! of it, its [`NetworkConfig`], the host paths that it exports, its [`ConsoleAttachment`], and
//! what only its cold boot takes, a [`Boot`], with what a capture of the VM adds, a
//! [`CaptureConfig`], whose [`CaptureIdentity`] names the capture's snapshots.
//! An internal renderer builds a whole cold launch for [`crate::host::vm::create`],
//! from that configuration and a
//! [`Runtime`], without opening runtime paths or allocating endpoints.

mod command_line;
mod disk_path;
mod identity;
mod invariants;
pub(in crate::host) mod snapshot;
pub(in crate::host) mod workload;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use self::snapshot::{SnapshotTier, StorageGenerationId};
use self::workload::{
    CapturedNetworkPolicy, WorkloadArtifactId, WorkloadProjection, WorkloadUpper,
};
use super::filesystem::{ExportPlan, FilesystemConfig, Owner, ReservedTargets};
use super::network::{self, NetworkPolicy};
use super::runtime::{GuestPowerAction, Hypervisor, Runtime};
use crate::error::{Error, Result};
use crate::net::Ipv4Cidr;
use crate::protocol::cmdline::{self, Parameter};
use crate::protocol::maps::HostMap;
use crate::protocol::root::{
    ImageFormat, Journal, OverlayMode, RAM_UPPER_CAPS, RootImage, RootLayout, RootUpper,
};
use crate::protocol::view::{self, MAX_HOSTNAME_BYTES, View};

pub(in crate::host) use self::command_line::check_argument_nuls;
use self::command_line::fit_arguments;
pub use self::command_line::{
    PROCESS_COMMAND_LINE_LIMIT, fit_process_command_line, process_command_line_units,
};
use self::disk_path::reject_container_backend;
#[cfg(feature = "cli")]
pub(in crate::host) use self::disk_path::reject_container_path;
pub(in crate::host) use self::disk_path::reject_disk_path;
pub use self::identity::CaptureIdentity;
pub use self::invariants::Invariants;
pub(in crate::host) use self::invariants::check_setting;

/// Bytes of the x86 kernel command line available to caller tokens, including the NUL.
pub const COMMAND_LINE_BUDGET: usize = 1024;

/// Room for the runtime's files and the VM's output paths, which
/// [`VmConfig::check_command_line`] keeps.
const OPENVMM_COMMAND_LINE_RESERVE: usize = 2048;

/// The guest address of a VM's NIC at a cold boot whose configuration names none, in the form
/// that [`Ipv4Cidr::parse`] reads.
pub const DEFAULT_GUEST_NETWORK: &str = "10.0.0.2/24";

/// The names of the cold boot tokens that OpenVMM's machine profile owns and supplies itself,
/// beside the `virtfs_*` ones that NVX reserves: the consoles, device discovery, the NIC's
/// bootstrap, the processor capacity, the capture tier, and the workload's identity and lifecycle.
/// OpenVMM refuses a caller's token that starts with one of them and `=`, byte for byte
/// (`doc/design/5.1-boot-protocol.md`, "Effective Command Line").
const PROFILE_PARAMETERS: [&str; 15] = [
    "earlycon",
    "console",
    "virtio_mmio.device",
    "virtnet_ip",
    "virtnet_mask",
    "virtnet_gw",
    "virtnet_dns",
    "virtnet_ip6",
    "virtnet_gw6",
    "virtnet_ingress",
    "nvx_snapshot_tier",
    "nr_cpus",
    "nvx_workload_uid",
    "nvx_workload_gid",
    "nvx_lifecycle",
];

/// The names of the cold boot tokens that the control console, which every cold boot attaches,
/// owns: its terminal, the order of driver probes, and device discovery. OpenVMM refuses a caller's
/// token with a value whose name is one of them as Linux compares names, a dash matching an
/// underscore (`doc/design/3.3-consoles.md`, "Control Console").
const CONTROL_CONSOLE_PARAMETERS: [&str; 3] = [
    "nvx_control_tty",
    "driver_async_probe",
    "virtio_mmio.device",
];

/// The names of the clock parameters that OpenVMM's time ABI refuses on the command line of every
/// cold boot, its `CLOCK_TOKENS`: the rates of the TSC and of the LAPIC timer, which the time ABI
/// declares to the guest itself. OpenVMM reads the command line as Linux's `parse_args` does, and
/// refuses a parameter with or without a value whose name is one of them as Linux compares names,
/// a dash matching an underscore, before the VM starts (`doc/design/5.1-boot-protocol.md`, "Cold
/// Boot Sequence"). The time ABI's other forbidden parameters reach the guest, which refuses them.
const CLOCK_PARAMETERS: [&str; 2] = ["tsc_early_khz", "lapic_timer_hz"];

/// The names of the tokens of OpenVMM's platform allowlist that a fresh capture supplies itself,
/// and which its caller's command line therefore may not hold: the consoles, device discovery,
/// the NIC's bootstrap, the capture tier and the processor capacity, which OpenVMM supplies,
/// `maxcpus`, which `nvx` adds when fewer processors than the capacity boot online, and the
/// control console's terminal (`doc/design/5.1-boot-protocol.md`, "Effective Command Line").
const CAPTURE_SUPPLIED_PARAMETERS: [&str; 13] = [
    "earlycon",
    "console",
    "virtio_mmio.device",
    "virtnet_ip",
    "virtnet_mask",
    "virtnet_gw",
    "virtnet_dns",
    "virtnet_ip6",
    "virtnet_gw6",
    "nvx_snapshot_tier",
    "nr_cpus",
    "maxcpus",
    "nvx_control_tty",
];

/// The processor counts of a microVM.
pub(in crate::host) const PROCESSOR_COUNTS: [u32; 4] = [1, 2, 4, 8];

/// The size of the blocks in which a restore grows a VM's memory, in MiB, of which a capture's
/// memory capacity is a multiple.
pub(in crate::host) const MEMORY_BLOCK_MIB: u64 = 128;

/// The configuration of a VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmConfig {
    /// The number of processors: 1, 2, 4, or 8, the counts that OpenVMM's microVM takes.
    pub processors: u32,
    /// The memory, in MiB: at least 1.
    pub memory_mib: u64,
    /// The root that the guest runs.
    pub root: RootConfig,
    /// The view that the VM's workload has of it.
    pub view: View,
    /// The VM's network, if it has a NIC.
    pub network: Option<NetworkConfig>,
    /// The host paths that the VM exports to its guest, if any.
    pub filesystem: Option<FilesystemConfig>,
    /// Where the output of the VM's boot console goes.
    pub console: ConsoleAttachment,
    /// What only a cold boot takes: a VM that boots needs it, and one that a snapshot restores
    /// takes none.
    pub boot: Option<Boot>,
}

/// The root of a VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootConfig {
    /// The guest's own system, from its initramfs, without a block device.
    Blockless,
    /// A read-only image under an upper, which overlayfs combines.
    Layered(LayeredRoot),
}

/// A layered root: a read-only image under an upper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayeredRoot {
    /// The image, which OpenVMM opens by its path.
    pub image: PathBuf,
    /// The image's format, and the identity that the guest expects of the image, if any.
    pub format: RootImage,
    /// The most bytes that the first partition of a GPT disk may hold, if bounded: at least 1. An
    /// EROFS image has none.
    pub gpt_first_partition_bound: Option<u64>,
    /// Where the overlay keeps its upper.
    pub upper: UpperConfig,
    /// The overlay's mode.
    pub overlay: OverlayMode,
}

/// Where a layered root keeps the upper of its overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpperConfig {
    /// A whole-device ext4 filesystem on a scratch image.
    Scratch {
        /// The scratch image, which OpenVMM opens by its path.
        path: PathBuf,
        /// Whether the scratch's filesystem may have a journal.
        journal: Journal,
    },
    /// Restore-only paired scratch, privately materialized by OpenVMM from the artifact.
    PairedSnapshot {
        /// Whether the captured filesystem may have a journal.
        journal: Journal,
    },
    /// RAM, up to a cap.
    Ram {
        /// The most that the upper may hold, in percent of the VM's memory: 1 to 90.
        max_memory_percent: u8,
    },
}

impl UpperConfig {
    /// The cap of a RAM upper that a caller sets when it has no other: half of the VM's memory.
    pub const DEFAULT_MAX_MEMORY_PERCENT: u8 = 50;
}

/// Where the output of a VM's boot console goes. The console's device exists either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ConsoleAttachment {
    /// OpenVMM listens for a client of the console, and keeps the guest's output until one
    /// connects; on a restore of a console that its capture left disconnected, it discards the
    /// output while no client is connected, as the captured device does.
    Listener,
    /// OpenVMM discards the console's output.
    Disconnected,
}

/// The network of a VM: the address of its NIC, and the policy that OpenVMM enforces on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkConfig {
    /// The NIC's static address, if the caller names one. Without one, a cold boot takes
    /// [`DEFAULT_GUEST_NETWORK`], and a restore the snapshot's.
    pub guest_network: Option<Ipv4Cidr>,
    /// The policy that OpenVMM enforces on the VM's traffic.
    pub policy: NetworkPolicy,
}

/// The NIC that a VM has, with the static address that it settled on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct NicConfig {
    /// The NIC's static address.
    pub guest_network: Ipv4Cidr,
}

impl NetworkConfig {
    /// Resolves the address that a cold launch attaches, shared by preparation and rendering.
    pub(in crate::host) fn cold_nic(&self) -> Result<NicConfig> {
        Ok(NicConfig {
            guest_network: match self.guest_network {
                Some(address) => address,
                None => Ipv4Cidr::parse(DEFAULT_GUEST_NETWORK).map_err(Error::unsupported)?,
            },
        })
    }
}

/// What only a VM's cold boot takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boot {
    /// The caller's own kernel command-line tokens, to which NVX adds those of what it lowers.
    /// The root's tokens, `nvx_hostname`, `nvx_machine_id`, `nvx_maps` and `virtfs_*` are reserved,
    /// and so, outside a fresh platform capture, are those that OpenVMM's machine profile owns and supplies
    /// itself: `earlycon`, `console`, `virtio_mmio.device`, `nr_cpus`, the NIC's `virtnet_ip`,
    /// `virtnet_mask`, `virtnet_gw`, `virtnet_dns`, `virtnet_ip6`, `virtnet_gw6` and
    /// `virtnet_ingress`, `nvx_snapshot_tier`, `nvx_workload_uid`, `nvx_workload_gid`,
    /// `nvx_lifecycle`, and the control console's `nvx_control_tty` and `driver_async_probe`, and
    /// the clock parameters that OpenVMM's time ABI refuses at every cold boot, `tsc_early_khz` and
    /// `lapic_timer_hz`, with or without a value, whose names match with dashes and underscores
    /// alike. Every other token, including `nvx_entrypoint`, `nvx_arg` and `nvx_share`, is
    /// caller-owned.
    /// A fresh capture permits only OpenVMM's platform allowlist, which admits the kernel tuning
    /// parameters `mitigations=off`, `mitigations=auto`, `mitigations=auto,nosmt`,
    /// `no_timer_check`, `quiet`, and `loglevel=0` to `loglevel=7`, each parameter at most once,
    /// and refuses caller tokens whose tier, processor, console, device or network settings the
    /// builder supplies. It requires exactly one `nvx_sandbox=1` token, as the guest's init splits
    /// the command line.
    /// A live capture retains root, view and managed caller tokens, while the profile-owned
    /// tokens and clock parameters remain forbidden.
    pub command_line: String,
    /// Must be `None`: OpenVMM reserves a memory capacity only for a capture, so a capture's
    /// capacity is [`CaptureConfig::memory`]'s, and a cold boot without a capture reserves none.
    /// [`VmConfig::check`] refuses any capacity here, with or without [`Self::capture`], even one
    /// that matches the capture's.
    pub memory_capacity_mib: Option<u64>,
    /// What a capture of the VM adds, if the VM may be captured.
    pub capture: Option<CaptureConfig>,
}

/// What a capture adds to the configuration of the VM that it captures: how the snapshot treats
/// the disks, the processors and the memory that the VM boots with and that a restore may grow
/// it to, and the caller's invariant settings. The capture VM's own configuration gives the
/// rest, such as its NIC, its console, and its export.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CaptureConfig {
    /// How the snapshot treats the disks.
    pub disks: DiskCapture,
    /// The processors online at boot and their capacity: 1, 2, 4, or 8 each, and no more online
    /// at boot than the capacity.
    pub processors: Capacity,
    /// The memory at boot and its capacity, in MiB: some memory at boot, and a capacity of at
    /// least it, in multiples of 128 MiB.
    pub memory: Capacity,
    /// The caller's invariant settings, which NVX keeps without interpreting them.
    pub invariants: Invariants,
}

/// How a capture's snapshot treats the disks.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub enum DiskCapture {
    /// A fresh capture of a blockless VM, to which the capture attaches a placeholder of the
    /// image and a dormant scratch, which each restore replaces with its own.
    Fresh {
        /// The placeholder of the image: its length is the longest that a restore may attach.
        image: BlockGeometry,
        /// The dormant scratch.
        scratch: BlockGeometry,
    },
    /// A live, opted-in workload, with real generation-bound blocks.
    Live {
        /// The fixed rooted workload family, selected at provision.
        tier: SnapshotTier,
        /// The exact bound lower geometry, verified during preparation.
        image: BlockGeometry,
        /// The exact scratch geometry, absent for a RAM upper.
        scratch: Option<BlockGeometry>,
        /// The reserved storage generation for this launch's one capture.
        generation_id: StorageGenerationId,
        /// The independently drawn artifact identity.
        artifact_id: WorkloadArtifactId,
        /// Caller-vouched lower binding and captured configuration.
        workload: Box<WorkloadProjection>,
    },
}

/// A resource at boot, and the capacity to which a restore may grow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Capacity {
    /// The resource at boot.
    pub boot: u64,
    /// The capacity: at least the resource at boot.
    pub capacity: u64,
}

/// The length and block sizes of a VM's block device, such as its image or its scratch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct BlockGeometry {
    /// The length that the device presents, in bytes: nonzero, and a multiple of the logical
    /// block size.
    pub length: u64,
    /// The logical block size, in bytes: a power of two of at least 512.
    pub logical_block_size: u32,
    /// The physical block size, in bytes: a power of two of at least the logical block size.
    pub physical_block_size: u32,
}

impl BlockGeometry {
    /// Explains why the geometry is invalid, if it is, as a phrase whose subject is a size, such
    /// as "length 1000 is not a nonzero multiple of its logical block size".
    pub(in crate::host) fn problem(&self) -> Option<String> {
        /// The smallest logical block size of a block device, in bytes: the 512-byte sector in
        /// which Linux's block layer addresses every block device.
        const MIN_LOGICAL_BLOCK_SIZE: u32 = 512;

        if self.logical_block_size < MIN_LOGICAL_BLOCK_SIZE
            || !self.logical_block_size.is_power_of_two()
        {
            Some(format!(
                "logical block size {} is not a power of two of at least {MIN_LOGICAL_BLOCK_SIZE}",
                self.logical_block_size
            ))
        } else if self.physical_block_size < self.logical_block_size
            || !self.physical_block_size.is_power_of_two()
        {
            Some(format!(
                "physical block size {} is not a power of two of at least its logical block size",
                self.physical_block_size
            ))
        } else if self.length == 0
            || !self
                .length
                .is_multiple_of(u64::from(self.logical_block_size))
        {
            Some(format!(
                "length {} is not a nonzero multiple of its logical block size",
                self.length
            ))
        } else {
            None
        }
    }
}

impl VmConfig {
    /// Returns the configured export's mapping table, in exactly the order and form of
    /// [`ExportPlan::guest_table`], or an empty table without an NVX-managed export.
    ///
    /// This is a pure projection: it reads no host path and does not recheck the plan. A cold
    /// boot's rendered `nvx_maps` token counts these entries.
    pub fn mapping_table(&self) -> Vec<HostMap> {
        self.filesystem
            .as_ref()
            .and_then(FilesystemConfig::as_aggregate)
            .map_or_else(Vec::new, ExportPlan::guest_table)
    }

    /// Renders a cold boot's kernel command line without reading the host: the root's tokens,
    /// the view's tokens, the export's mapping count when present, then the caller's
    /// [`Boot::command_line`] without trimming or rewriting it.
    ///
    /// Fails with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) when
    /// [`check`](Self::check) refuses the configuration or when it has no [`Boot`]. A restore
    /// receives its view through its guest-restore record, not a kernel command line.
    /// A fresh capture renders only accepted platform tokens and its boot-online processor count;
    /// OpenVMM adds the single tier token from the capture's `--snapshot-tier platform` option.
    /// A live capture retains the layered root, view and managed tokens, and OpenVMM adds
    /// the fixed workload family's exact `nvx_snapshot_tier` token.
    pub fn kernel_command_line(&self) -> Result<String> {
        self.check()?;
        let boot = self
            .boot
            .as_ref()
            .ok_or_else(|| Error::unsupported("a kernel command line needs a cold boot's Boot"))?;
        if let Some(capture) = &boot.capture
            && matches!(capture.disks, DiskCapture::Fresh { .. })
        {
            return self.capture_command_line(boot, capture);
        }
        let mut tokens = Vec::new();
        if let RootConfig::Layered(root) = &self.root {
            let (upper, journal, max_memory_percent) = match &root.upper {
                UpperConfig::Scratch { journal, .. } => (RootUpper::Scratch, Some(*journal), None),
                UpperConfig::PairedSnapshot { .. } => {
                    return Err(Error::unsupported(
                        "a paired snapshot upper is restore-only",
                    ));
                }
                UpperConfig::Ram { max_memory_percent } => {
                    (RootUpper::Ram, None, Some(*max_memory_percent))
                }
            };
            tokens.extend(
                RootLayout {
                    image: root.format,
                    upper,
                    overlay: Some(root.overlay),
                    journal,
                    gpt_first_partition_bound: root.gpt_first_partition_bound,
                    max_memory_percent,
                }
                .tokens(),
            );
        }
        tokens.extend(
            view::tokens(&self.view)
                .map_err(|error| Error::unsupported(error.to_string()).with_source(error))?,
        );
        if let Some(export) = self
            .filesystem
            .as_ref()
            .and_then(FilesystemConfig::as_aggregate)
        {
            tokens.push(export.kernel_token());
        }
        if !boot.command_line.is_empty() {
            tokens.push(boot.command_line.clone());
        }
        let command_line = tokens.join(" ");
        if let Some(CaptureConfig {
            disks: DiskCapture::Live { tier, workload, .. },
            ..
        }) = &boot.capture
        {
            workload.check_command_line(&format!(
                "{command_line} nvx_snapshot_tier={}",
                tier.as_str()
            ))?;
        }
        Ok(command_line)
    }

    /// Renders a blockless capture without root, view, mapping or workload tokens.
    fn capture_command_line(&self, boot: &Boot, capture: &CaptureConfig) -> Result<String> {
        if self.root != RootConfig::Blockless {
            return Err(Error::unsupported("a fresh capture needs a blockless root"));
        }
        if self.filesystem.is_some() {
            return Err(Error::unsupported(
                "a fresh capture refuses any filesystem export",
            ));
        }
        if !capture.memory.boot.is_multiple_of(MEMORY_BLOCK_MIB) {
            return Err(Error::unsupported(format!(
                "a fresh capture's boot memory of {} MiB is not a multiple of {MEMORY_BLOCK_MIB} MiB",
                capture.memory.boot
            )));
        }
        let mut tuning = Vec::new();
        for token in boot.command_line.split_ascii_whitespace() {
            let name = token.split_once('=').map_or(token, |(name, _)| name);
            if !platform_command_line_token_is_invariant(token)
                || CAPTURE_SUPPLIED_PARAMETERS.contains(&name)
            {
                return Err(Error::unsupported(format!(
                    "Boot.command_line uses the forbidden platform capture token {name:?}"
                )));
            }
            if KERNEL_TUNING_PARAMETERS.contains(&token) {
                if tuning.contains(&name) {
                    return Err(Error::unsupported(format!(
                        "Boot.command_line repeats the kernel tuning parameter {name:?}, which a \
                         capture takes at most once"
                    )));
                }
                tuning.push(name);
            }
        }
        let mut sandbox = cmdline::init_tokens(boot.command_line.as_bytes())
            .filter(|token| token.name == b"nvx_sandbox");
        if sandbox.next().and_then(|token| token.value) != Some(b"1") || sandbox.next().is_some() {
            return Err(Error::unsupported(
                "a fresh capture needs exactly one nvx_sandbox=1 token",
            ));
        }
        let mut command_line = boot.command_line.clone();
        if capture.processors.boot < capture.processors.capacity {
            if !command_line.is_empty() {
                command_line.push(' ');
            }
            command_line.push_str(&format!("maxcpus={}", capture.processors.boot));
        }
        Ok(command_line)
    }

    /// Renders a cold boot's OpenVMM arguments from this configuration and
    /// `runtime`.
    ///
    /// `endpoint`, `report` and `console_endpoint` are already chosen output names, not launch
    /// settings: this method creates no directory, file, listener, or process, and uses paths as
    /// given. A [`ConsoleAttachment::Listener`] needs a nonempty `console_endpoint`; a
    /// [`ConsoleAttachment::Disconnected`] needs none and retains the console device with a
    /// discarded attachment. The control endpoint always listens and authenticates from stdin.
    /// Listener names must be distinct, with ASCII-case-insensitive comparison for WHP, and
    /// contain neither commas nor equals signs, which delimit OpenVMM's serial options.
    /// The caller runs `runtime.openvmm` with these arguments.
    ///
    /// [`crate::host::vm::create`] calls this internal whole-config renderer. Neither managed
    /// lifecycle nor workload-identity flags are rendered; the caller owns its guest tokens.
    /// `runtime.windows_breakaway` is process-launch behavior, not an OpenVMM argument.
    /// A capture's resources and tier are rendered here; creation adds its checked block paths
    /// and snapshot destination, then rechecks the complete command line.
    ///
    /// Fails with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) for a refused
    /// configuration, no [`Boot`], empty or NUL-containing required names
    /// or runtime paths, serial-option delimiters in listener names, duplicate listener names,
    /// non-Unicode export child roots, block paths that are not Unicode, hold
    /// disk-option delimiters or
    /// unbalanced brackets, or select a non-raw OpenVMM backend, an invalid authentication timeout,
    /// kernel text with double quotes or the standalone `--` delimiter, as Linux splits the text at
    /// whitespace, or a complete command line beyond the Windows limit.
    /// The complete limit check runs on every host, without a reserve.
    pub(in crate::host) fn openvmm_arguments(
        &self,
        runtime: &Runtime,
        endpoint: &str,
        report: &Path,
        console_endpoint: Option<&str>,
    ) -> Result<Vec<OsString>> {
        let command_line = self.control_kernel_command_line()?;
        if runtime.hypervisor == Hypervisor::Whp
            && self
                .filesystem
                .as_ref()
                .is_some_and(|export| export.owner() == Owner::Passthrough)
        {
            return Err(Error::unsupported(
                "the passthrough filesystem owner requires a Linux hypervisor",
            ));
        }
        check_endpoint(endpoint, "endpoint")?;
        for (name, path) in [
            ("Runtime.openvmm", runtime.openvmm.as_path()),
            ("Runtime.kernel", runtime.kernel.as_path()),
            ("Runtime.initramfs", runtime.initramfs.as_path()),
            ("report", report),
        ] {
            if path.as_os_str().is_empty() || path.as_os_str().to_string_lossy().contains('\0') {
                return Err(Error::unsupported(format!(
                    "{name} must name a path without a NUL"
                )));
            }
        }
        let console = self.console_backend(runtime, endpoint, console_endpoint)?;
        let mut arguments = self.device_arguments(false)?;
        let capture = self.boot.as_ref().and_then(|boot| boot.capture.as_ref());
        arguments.extend(boot_arguments(
            runtime.hypervisor,
            capture.map_or(self.memory_mib, |capture| capture.memory.boot),
            &runtime.kernel,
            &runtime.initramfs,
            &command_line,
        ));
        if let Some(capture) = capture {
            arguments.extend(capture.openvmm_arguments());
        }
        arguments.extend(console_arguments(&console, endpoint, report));
        arguments.extend(runtime_arguments(runtime)?);
        check_argument_nuls(&arguments)?;
        fit_process_command_line(runtime.openvmm.as_os_str(), &arguments, 0)?;
        Ok(arguments)
    }

    /// Renders the console attachment shared by cold boots and restores.
    pub(in crate::host) fn console_backend(
        &self,
        runtime: &Runtime,
        endpoint: &str,
        console_endpoint: Option<&str>,
    ) -> Result<String> {
        match (self.console, console_endpoint) {
            (ConsoleAttachment::Listener, Some(console_endpoint)) => {
                check_endpoint(console_endpoint, "console_endpoint")?;
                if console_endpoint == endpoint
                    || (runtime.hypervisor == Hypervisor::Whp
                        && console_endpoint.eq_ignore_ascii_case(endpoint))
                {
                    return Err(Error::unsupported(
                        "boot and control console listeners require distinct endpoints",
                    ));
                }
                Ok(format!("listen={console_endpoint}"))
            }
            (ConsoleAttachment::Disconnected, None) => Ok("none".to_owned()),
            (ConsoleAttachment::Listener, None) => Err(Error::unsupported(
                "a console listener needs console_endpoint",
            )),
            (ConsoleAttachment::Disconnected, Some(_)) => Err(Error::unsupported(
                "a disconnected console takes no console_endpoint",
            )),
        }
    }

    /// Renders checked devices at snapshot capacity, replacing only the captured NIC's policy.
    pub(in crate::host) fn restore_device_arguments(
        &self,
        capacity: u32,
        nic: Option<NicConfig>,
    ) -> Result<Vec<OsString>> {
        self.restore_devices(capacity, nic, false)
    }

    /// Renders a workload's original devices and policy, without platform activation options.
    pub(in crate::host) fn workload_restore_device_arguments(
        &self,
        nic: Option<NicConfig>,
    ) -> Result<Vec<OsString>> {
        self.restore_devices(self.processors, nic, true)
    }

    /// Shares device validation while keeping tier-specific restore options separate.
    fn restore_devices(
        &self,
        capacity: u32,
        nic: Option<NicConfig>,
        workload: bool,
    ) -> Result<Vec<OsString>> {
        self.check()?;
        if self.boot.is_some() {
            return Err(Error::unsupported("a snapshot restore does not take Boot"));
        }
        if matches!(&self.filesystem, Some(FilesystemConfig::GuestAggregate(_))) {
            return Err(Error::unsupported(
                "snapshot restore does not support a guest-managed aggregate",
            ));
        }
        let mut config = self.clone();
        config.processors = capacity;
        match (config.network.as_mut(), nic) {
            (Some(network), Some(nic)) => network.guest_network = Some(nic.guest_network),
            (None, None) => {}
            _ => {
                return Err(Error::unsupported(
                    "snapshot NIC presence differs from the requested VM's",
                ));
            }
        }
        let mut arguments = config.device_arguments(true)?;
        if let Some(at) = arguments.iter().position(|argument| argument == "--net") {
            if workload {
                arguments.drain(at..at + 2);
            } else {
                arguments.splice(at..at + 2, ["--restore-network-policy".into()]);
            }
        }
        if !workload
            && matches!(
                self.root,
                RootConfig::Layered(LayeredRoot {
                    upper: UpperConfig::Ram { .. },
                    ..
                })
            )
        {
            arguments.push("--restore-absent-scratch".into());
        }
        Ok(arguments)
    }

    /// Checks the configuration's part of a cold boot's OpenVMM command line on every
    /// host, without reading or changing the host, with 2048 UTF-16 code units reserved for the
    /// runtime's files, launch options, and the VM's output paths.
    ///
    /// The reserve foresees runtime-file and output names of up to 260 code units each, Windows'
    /// `MAX_PATH`. It does not certify arbitrary runtime paths or
    /// CPU-profile names: [`crate::host::vm::create`] checks the complete command line with the
    /// actual runtime and output names, without a reserve.
    /// A listener's backend prefix is counted here; its endpoint name stays in the reserve.
    ///
    /// Fails with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) for a refused
    /// configuration or no [`Boot`], an unlowerable non-capture network policy, a
    /// NUL-containing argument, a non-Unicode export child root or block path, one that OpenVMM's
    /// disk syntax cannot hold literally, or one whose
    /// extension selects a non-raw backend, kernel text with double quotes or the standalone `--`
    /// delimiter, as Linux splits the text at whitespace, or insufficient room for the reserve.
    pub fn check_command_line(&self) -> Result<()> {
        fit_arguments(&self.cold_arguments()?, OPENVMM_COMMAND_LINE_RESERVE)
    }

    /// Checks the configuration's part of a cold boot's OpenVMM command line as
    /// [`check_command_line`](Self::check_command_line) does, but with nothing reserved for the
    /// runtime's files, launch options, and the VM's output paths: it refuses only what every cold
    /// boot of the configuration refuses, whatever their names, since the complete command line of
    /// one holds these arguments, or longer ones, and more.
    ///
    /// Fails as [`check_command_line`](Self::check_command_line) does, but for the room of the
    /// reserve.
    #[cfg_attr(
        not(feature = "cli"),
        allow(dead_code, reason = "only the CLI provisions sandboxes")
    )]
    pub(in crate::host) fn check_command_line_unreserved(&self) -> Result<()> {
        fit_arguments(&self.cold_arguments()?, 0)
    }

    /// Returns the configuration's part of a cold boot's OpenVMM command line, which
    /// [`check_command_line`](Self::check_command_line) measures, once it has refused what that
    /// refuses but for the room that the arguments take.
    fn cold_arguments(&self) -> Result<Vec<OsString>> {
        let command_line = self.control_kernel_command_line()?;
        let mut arguments = self.device_arguments(false)?;
        let capture = self.boot.as_ref().and_then(|boot| boot.capture.as_ref());
        arguments.extend([
            "--memory".into(),
            format!(
                "{}M",
                capture.map_or(self.memory_mib, |capture| capture.memory.boot)
            )
            .into(),
            "--cmdline".into(),
            command_line.into(),
            "--virtio-console".into(),
            match self.console {
                ConsoleAttachment::Listener => "listen=",
                ConsoleAttachment::Disconnected => "none",
            }
            .into(),
        ]);
        if let Some(capture) = capture {
            arguments.extend(capture.openvmm_arguments());
        }
        check_argument_nuls(&arguments)?;
        Ok(arguments)
    }

    /// Renders a boot's kernel text that OpenVMM's control console accepts: without double quotes
    /// and without a standalone `--`, which Linux finds between any bytes that [`cmdline::is_space`]
    /// accepts, such as a vertical tab or the 0xa0 that ends `à`, and after which it would not read
    /// the devices that OpenVMM appends.
    fn control_kernel_command_line(&self) -> Result<String> {
        let command_line = self.kernel_command_line()?;
        if command_line.contains('"')
            || command_line
                .as_bytes()
                .split(|&byte| cmdline::is_space(byte))
                .any(|token| token == b"--")
        {
            return Err(Error::unsupported(
                "boot.command_line cannot contain double quotes or a standalone -- with the \
                 OpenVMM control console",
            ));
        }
        Ok(command_line)
    }

    /// Refuses the block paths of a layered root that OpenVMM's `--microvm-sandbox-block` cannot
    /// take as the root's raw images, which a cold boot and a `restore` render alike: a path that
    /// is not Unicode, that OpenVMM's disk syntax cannot hold literally, or whose extension selects
    /// a non-raw backend. A restore makes every block snapshot-capable, so it also refuses a
    /// read-only image whose extension is a lowercase `iso`, which OpenVMM attaches raw only on a
    /// cold boot. A blockless root has none.
    ///
    /// Fails with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported).
    pub(in crate::host) fn check_block_paths(&self, snapshot_capable: bool) -> Result<()> {
        let RootConfig::Layered(root) = &self.root else {
            return Ok(());
        };
        let scratch = match &root.upper {
            UpperConfig::Scratch { path, .. } => Some(path),
            UpperConfig::Ram { .. } | UpperConfig::PairedSnapshot { .. } => None,
        };
        for (path, writable) in [(Some(&root.image), false), (scratch, true)]
            .into_iter()
            .filter_map(|(path, writable)| path.map(|path| (path, writable)))
        {
            if path.to_str().is_none() {
                return Err(Error::unsupported(
                    "block paths must be Unicode for OpenVMM's string arguments",
                ));
            }
            let shown = path.display().to_string();
            reject_disk_path(path, &shown)?;
            reject_container_backend(path, &shown, writable || snapshot_capable, true)?;
        }
        Ok(())
    }

    /// Renders only the configuration's devices, for a `restore` or a cold boot; no runtime or
    /// output name is needed.
    fn device_arguments(&self, restore: bool) -> Result<Vec<OsString>> {
        let capture = self.boot.as_ref().and_then(|boot| boot.capture.as_ref());
        let mut arguments = vec![
            "--machine".into(),
            "microvm".into(),
            "--processors".into(),
            capture
                .map_or(u64::from(self.processors), |capture| {
                    capture.processors.capacity
                })
                .to_string()
                .into(),
        ];
        self.check_block_paths(
            restore
                || capture.is_some_and(|capture| matches!(capture.disks, DiskCapture::Live { .. })),
        )?;
        if let RootConfig::Layered(root) = &self.root {
            let mut image = OsString::from("distro:file:");
            image.push(&root.image);
            image.push(",ro");
            arguments.extend(["--microvm-sandbox-block".into(), image]);
            if let UpperConfig::Scratch { path, .. } = &root.upper {
                let mut scratch = OsString::from("scratch:file:");
                scratch.push(path);
                arguments.extend(["--microvm-sandbox-block".into(), scratch]);
            }
        }
        if let Some(network) = &self.network {
            let guest_network = network.cold_nic()?.guest_network.to_string();
            let mut nic = if capture
                .is_some_and(|capture| matches!(capture.disks, DiskCapture::Fresh { .. }))
            {
                network::template_arguments(&guest_network)
            } else {
                network::openvmm_arguments(Some(&network.policy), &guest_network)?
            };
            if nic.is_empty() {
                // A configured NIC remains present even under the deny-all posture.
                nic = network::template_arguments(&guest_network);
            }
            arguments.extend(nic.into_iter().map(OsString::from));
        }
        if let Some(export) = &self.filesystem {
            if export.as_aggregate().is_some_and(|plan| {
                plan.children
                    .iter()
                    .any(|child| child.root.to_str().is_none())
            }) {
                return Err(Error::unsupported(
                    "filesystem export child roots must be Unicode for OpenVMM's string arguments",
                ));
            }
            arguments.extend(export.openvmm_arguments().into_iter().map(OsString::from));
        }
        Ok(arguments)
    }

    /// Checks the whole configuration without reading the host: it opens no path, and checks no
    /// support of the host.
    ///
    /// Fails with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported), naming the first
    /// refusal in the order of the fields: a processor count other than 1, 2, 4, or 8, which
    /// OpenVMM's microVM would refuse at every launch; no memory; a layered root without an image
    /// path, with a bound of an EROFS image's first partition or a bound of 0, with a scratch upper
    /// without a path, or with a RAM upper whose cap is not 1 to 90 percent; a hostname that is
    /// empty, longer than [`MAX_HOSTNAME_BYTES`], or holds a NUL; an export that
    /// [`ExportPlan::check`] refuses for the root, whose error is the source; a boot's capture
    /// that [`CaptureConfig::check`] refuses; a boot memory capacity, which only a capture
    /// reserves; caller boot tokens that collide with the root's,
    /// the view's, `nvx_maps`, or any `virtfs_*` name; and, outside a fresh capture, a caller boot token
    /// that OpenVMM's machine profile owns, which [`Boot::command_line`] lists, and which OpenVMM
    /// would refuse at every launch, and then a caller's clock parameter that OpenVMM's time ABI
    /// refuses at every cold boot, `tsc_early_khz` or `lapic_timer_hz`.
    ///
    /// The NIC's address is checked when it is built, and the network's policy where it is
    /// lowered, with the guest's address. Boot tokens are read as both Linux and the guest's init
    /// read them, with dashes and underscores matching as Linux matches parameter names, those
    /// that OpenVMM's machine profile owns as OpenVMM reads them, split at ASCII whitespace, and
    /// the time ABI's clock parameters as Linux and OpenVMM's time ABI read them.
    /// [`kernel_command_line`](Self::kernel_command_line) appends accepted caller text unchanged.
    pub fn check(&self) -> Result<()> {
        if !PROCESSOR_COUNTS.contains(&self.processors) {
            return Err(Error::unsupported(format!(
                "VmConfig.processors must be 1, 2, 4, or 8, the counts that OpenVMM's microVM \
                 takes, not {}",
                self.processors
            )));
        }
        if self.memory_mib == 0 {
            return Err(Error::unsupported("a VM needs memory"));
        }
        let reserved = match &self.root {
            RootConfig::Blockless => ReservedTargets::BLOCKLESS_ROOT,
            RootConfig::Layered(root) => {
                root.check()?;
                if self.boot.is_some() && matches!(root.upper, UpperConfig::PairedSnapshot { .. }) {
                    return Err(Error::unsupported(
                        "a paired snapshot upper is restore-only",
                    ));
                }
                ReservedTargets::CONTAINER_ROOT
            }
        };
        if !view::is_hostname(&self.view.hostname) {
            return Err(Error::unsupported(format!(
                "the hostname is not 1 to {MAX_HOSTNAME_BYTES} bytes without a NUL"
            )));
        }
        if let Some(plan) = &self.filesystem {
            plan.check(reserved).map_err(|error| {
                Error::unsupported("the export plan is invalid").with_source(error)
            })?;
        }
        if let Some(capture) = self.boot.as_ref().and_then(|boot| boot.capture.as_ref()) {
            capture.check()?;
            if let DiskCapture::Live { workload, .. } = &capture.disks {
                let RootConfig::Layered(root) = &self.root else {
                    return Err(Error::unsupported("a live capture requires a layered root"));
                };
                if self.filesystem.is_some() {
                    return Err(Error::unsupported(
                        "workload snapshots do not support host shares",
                    ));
                }
                if !workload.root.matches(&workload.lower, root)?
                    || self.view.hostname != workload.hostname
                    || self.view.machine_id != crate::protocol::view::MachineIdMode::Generated
                    || u64::from(self.processors) != capture.processors.boot
                    || self.memory_mib != capture.memory.boot
                {
                    return Err(Error::unsupported(
                        "the live capture configuration differs from its workload projection",
                    ));
                }
                let network = self
                    .network
                    .as_ref()
                    .map(|network| CapturedNetworkPolicy::from_policy(&network.policy))
                    .transpose()?;
                if network != workload.network {
                    return Err(Error::unsupported(
                        "the live capture must keep its original egress policy",
                    ));
                }
            }
        }
        if let Some(boot) = &self.boot {
            // OpenVMM takes `--memory-capacity` only with `--snapshot-destination`.
            if boot.memory_capacity_mib.is_some() {
                return Err(Error::unsupported(
                    "Boot.memory_capacity_mib must be None, since OpenVMM reserves a memory \
                     capacity only for a capture; use CaptureConfig.memory.capacity instead",
                ));
            }
            let guest = cmdline::init_tokens(boot.command_line.as_bytes()).map(|token| Parameter {
                name: token.name,
                value: token.value,
            });
            for parameter in cmdline::parameters(boot.command_line.as_bytes()).chain(guest) {
                if [
                    "nvx_layer",
                    "nvx_scratch",
                    "nvx_overlay_upper",
                    "nvx_overlay_mode",
                    "nvx_scratch_journal",
                    "nvx_first_partition_bound",
                    "nvx_ram_upper_percent",
                    "nvx_hostname",
                    "nvx_machine_id",
                    "nvx_maps",
                ]
                .iter()
                .any(|name| parameter.is_named(name))
                    || parameter.name.starts_with(b"virtfs_")
                    || parameter.name.starts_with(b"virtfs-")
                {
                    return Err(Error::unsupported(format!(
                        "Boot.command_line uses the reserved token {:?}",
                        String::from_utf8_lossy(parameter.name)
                    )));
                }
            }
            let platform_capture = boot
                .capture
                .as_ref()
                .is_some_and(|capture| matches!(capture.disks, DiskCapture::Fresh { .. }));
            if !platform_capture && let Some(name) = profile_owned_token(&boot.command_line) {
                return Err(Error::unsupported(format!(
                    "Boot.command_line uses the token {name:?}, which OpenVMM's machine profile \
                     owns"
                )));
            }
            if !platform_capture && let Some(name) = clock_parameter(&boot.command_line) {
                return Err(Error::unsupported(format!(
                    "Boot.command_line sets the clock parameter {name:?}, which OpenVMM's time ABI \
                     refuses at every cold boot"
                )));
            }
        }
        Ok(())
    }
}

/// Returns the name of the first parameter of `command_line`, a cold boot's caller tokens, that is
/// one of [`CLOCK_PARAMETERS`], read as OpenVMM's time ABI reads it: as Linux's `parse_args` splits
/// the command line, which [`cmdline::parameters`] does, with or without a value, and with names
/// compared as Linux compares them.
fn clock_parameter(command_line: &str) -> Option<String> {
    cmdline::parameters(command_line.as_bytes())
        .find(|parameter| {
            CLOCK_PARAMETERS
                .iter()
                .any(|clock| parameter.is_named(clock))
        })
        .map(|parameter| String::from_utf8_lossy(parameter.name).into_owned())
}

/// Returns the name of the first token of `command_line`, a cold boot's caller tokens, that
/// OpenVMM's machine profile owns, read as OpenVMM reads it: split at ASCII whitespace, a token
/// whose name, up to its first `=`, is one of [`PROFILE_PARAMETERS`], or, as Linux compares names,
/// one of [`CONTROL_CONSOLE_PARAMETERS`].
fn profile_owned_token(command_line: &str) -> Option<&str> {
    command_line.split_ascii_whitespace().find_map(|token| {
        let (name, _) = token.split_once('=')?;
        let parameter = Parameter {
            name: name.as_bytes(),
            value: None,
        };
        (PROFILE_PARAMETERS.contains(&name)
            || CONTROL_CONSOLE_PARAMETERS
                .iter()
                .any(|owned| parameter.is_named(owned)))
        .then_some(name)
    })
}

/// The kernel tuning parameters that OpenVMM admits on the command line of a capture of its
/// platform tier (microsoft/nvx#995). Like the allowlist's other tokens, each is fixed when the
/// guest's kernel boots, is the same for every restore, and carries no tenant data; a capture takes
/// each parameter at most once, as OpenVMM does.
pub(crate) const KERNEL_TUNING_PARAMETERS: [&str; 13] = [
    "mitigations=off",
    "mitigations=auto",
    "mitigations=auto,nosmt",
    "no_timer_check",
    "quiet",
    "loglevel=0",
    "loglevel=1",
    "loglevel=2",
    "loglevel=3",
    "loglevel=4",
    "loglevel=5",
    "loglevel=6",
    "loglevel=7",
];

/// OpenVMM's named platform snapshot command-line allowlist.
fn platform_command_line_token_is_invariant(token: &str) -> bool {
    matches!(
        token,
        "earlycon=xe9"
            | "console=hvc0"
            | "console=hvc1"
            | "reboot=t"
            | "panic=-1"
            | "nvx_sandbox=1"
            | "nvx_config=0xd0010000,65536"
            | "nvx_snapshot_tier=platform"
            | "nvx_control_tty=hvc2"
    ) || token.starts_with("nr_cpus=")
        || token.starts_with("maxcpus=")
        || KERNEL_TUNING_PARAMETERS.contains(&token)
        || [
            "virtio_mmio.device=",
            "virtnet_ip=",
            "virtnet_mask=",
            "virtnet_gw=",
            "virtnet_dns=",
            "virtnet_ip6=",
            "virtnet_gw6=",
        ]
        .iter()
        .any(|prefix| token.starts_with(prefix))
}

impl LayeredRoot {
    /// Checks the root's fields, as [`VmConfig::check`] describes.
    fn check(&self) -> Result<()> {
        if self.image.as_os_str().is_empty() {
            return Err(Error::unsupported("the layered root names no image"));
        }
        match (self.format.format, self.gpt_first_partition_bound) {
            (ImageFormat::Erofs, Some(_)) => {
                return Err(Error::unsupported(
                    "an EROFS image has no first partition to bound, as a GPT disk has",
                ));
            }
            (_, Some(0)) => {
                return Err(Error::unsupported(
                    "the bound of a GPT disk's first partition is 0, but a partition holds at \
                     least one block",
                ));
            }
            _ => {}
        }
        match &self.upper {
            UpperConfig::Scratch { path, .. } if path.as_os_str().is_empty() => Err(
                Error::unsupported("the scratch upper names no scratch image"),
            ),
            UpperConfig::Ram { max_memory_percent }
                if !RAM_UPPER_CAPS.contains(max_memory_percent) =>
            {
                Err(Error::unsupported(format!(
                    "the RAM upper's cap of {max_memory_percent}% of the VM's memory is not {} to \
                     {}%",
                    RAM_UPPER_CAPS.start(),
                    RAM_UPPER_CAPS.end()
                )))
            }
            _ => Ok(()),
        }
    }
}

impl CaptureConfig {
    /// The capacity, tier and optional generation shared by capture checks and rendering.
    fn openvmm_arguments(&self) -> Vec<OsString> {
        let mut arguments = vec![
            "--memory-capacity".into(),
            format!("{}M", self.memory.capacity).into(),
            "--snapshot-tier".into(),
        ];
        match &self.disks {
            DiskCapture::Fresh { .. } => arguments.push("platform".into()),
            DiskCapture::Live {
                tier,
                generation_id,
                workload,
                ..
            } => {
                arguments.extend([
                    tier.as_str().into(),
                    "--snapshot-generation-id".into(),
                    generation_id.to_string().into(),
                ]);
                if let WorkloadUpper::Scratch { restore_mode, .. } = workload.root.upper {
                    arguments.extend([
                        "--snapshot-scratch-restore-mode".into(),
                        restore_mode.as_str().into(),
                    ]);
                }
            }
        }
        arguments
    }

    /// Checks the capture's settings without reading the host.
    ///
    /// Fails with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) for processors online
    /// at boot or a processor capacity other than 1, 2, 4, or 8, more processors online at boot
    /// than the capacity, no memory at boot, a memory capacity below the memory at boot or not a
    /// multiple of 128 MiB, and a disk whose geometry is invalid.
    /// Live resources equal their capacities, and their upper and original policy must match
    /// their checked workload projection.
    pub fn check(&self) -> Result<()> {
        let Capacity { boot, capacity } = self.processors;
        let supported =
            |count: u64| u32::try_from(count).is_ok_and(|count| PROCESSOR_COUNTS.contains(&count));
        if !supported(boot) || !supported(capacity) {
            return Err(Error::unsupported(format!(
                "a capture of {capacity} processors with {boot} online at boot needs 1, 2, 4, \
                 or 8 of each"
            )));
        }
        if boot > capacity {
            return Err(Error::unsupported(format!(
                "a capture of {capacity} processors can't have {boot} online at boot"
            )));
        }
        let Capacity { boot, capacity } = self.memory;
        if boot == 0 {
            return Err(Error::unsupported("a capture needs memory at boot"));
        }
        if capacity < boot {
            return Err(Error::unsupported(format!(
                "a capture's memory capacity of {capacity} MiB is below its {boot} MiB at boot"
            )));
        }
        if !capacity.is_multiple_of(MEMORY_BLOCK_MIB) {
            return Err(Error::unsupported(format!(
                "a capture's memory capacity of {capacity} MiB is not a multiple of \
                 {MEMORY_BLOCK_MIB} MiB"
            )));
        }
        match &self.disks {
            DiskCapture::Fresh { image, scratch } => {
                for (disk, geometry) in [("image", image), ("scratch", scratch)] {
                    if let Some(problem) = geometry.problem() {
                        return Err(Error::unsupported(format!(
                            "the {disk} disk of a capture is invalid: its {problem}"
                        )));
                    }
                }
            }
            DiskCapture::Live {
                tier,
                image,
                scratch,
                workload,
                ..
            } => {
                for geometry in std::iter::once(image).chain(scratch.as_ref()) {
                    if let Some(problem) = geometry.problem() {
                        return Err(Error::unsupported(format!("a live capture disk {problem}")));
                    }
                }
                workload.check_tier(*tier)?;
                if self.processors.boot != self.processors.capacity
                    || self.memory.boot != self.memory.capacity
                {
                    return Err(Error::unsupported(
                        "a live capture cannot reserve activation capacity",
                    ));
                }
                if scratch.is_some() != matches!(workload.root.upper, WorkloadUpper::Scratch { .. })
                {
                    return Err(Error::unsupported(
                        "the live capture disks and upper disagree",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// The OpenVMM arguments of the inputs that every cold boot names.
fn boot_arguments(
    hypervisor: Hypervisor,
    memory_mib: u64,
    kernel: &Path,
    initrd: &Path,
    kernel_command_line: &str,
) -> Vec<OsString> {
    let memory = format!("{memory_mib}M");
    [
        OsStr::new("--single-process"),
        OsStr::new("--hypervisor"),
        OsStr::new(hypervisor.as_str()),
        OsStr::new("--memory"),
        OsStr::new(&memory),
        OsStr::new("--kernel"),
        kernel.as_os_str(),
        OsStr::new("--initrd"),
        initrd.as_os_str(),
        OsStr::new("--cmdline"),
        OsStr::new(kernel_command_line),
    ]
    .map(OsStr::to_os_string)
    .into()
}

/// Common console, control authentication, and report arguments of a cold launch.
pub(in crate::host) fn console_arguments(
    console: &str,
    endpoint: &str,
    report: &Path,
) -> Vec<OsString> {
    let control = format!("listen={endpoint}");
    [
        OsStr::new("--virtio-console"),
        OsStr::new(console),
        OsStr::new("--microvm-control-console"),
        OsStr::new(&control),
        OsStr::new("--microvm-control-auth-stdin"),
        OsStr::new("--microvm-report"),
        report.as_os_str(),
    ]
    .map(OsStr::to_os_string)
    .into()
}

/// Runtime options common to cold boots and restores.
pub(in crate::host) fn runtime_arguments(runtime: &Runtime) -> Result<Vec<OsString>> {
    let mut arguments = Vec::new();
    if let Some(profile) = &runtime.cpu_profile {
        if profile.is_empty() {
            return Err(Error::unsupported("Runtime.cpu_profile must not be empty"));
        }
        arguments.extend(["--cpu-profile".into(), profile.as_str().into()]);
    }
    let shutdown = match runtime.options.guest_shutdown {
        GuestPowerAction::Exit => "exit",
        GuestPowerAction::Halt => "halt",
        GuestPowerAction::Reset => "reset",
    };
    arguments.extend(["--guest-shutdown-action".into(), shutdown.into()]);
    if let Some(timeout) = runtime.options.control_auth_timeout {
        /// Bounds the control authentication wait rendered as `--microvm-control-auth-timeout-ms`
        /// to its accepted maximum of 60000 milliseconds.
        const MAX_CONTROL_AUTH_TIMEOUT: Duration = Duration::from_secs(60);
        if timeout < Duration::from_millis(1)
            || timeout > MAX_CONTROL_AUTH_TIMEOUT
            || timeout.subsec_nanos() % 1_000_000 != 0
        {
            return Err(Error::unsupported(
                "LaunchOptions.control_auth_timeout must be whole milliseconds from 1 to 60000",
            ));
        }
        arguments.extend([
            "--microvm-control-auth-timeout-ms".into(),
            timeout.as_millis().to_string().into(),
        ]);
    }
    Ok(arguments)
}

/// Refuses caller-selected endpoint names that OpenVMM's serial options cannot hold literally.
pub(in crate::host) fn check_endpoint(endpoint: &str, name: &str) -> Result<()> {
    if endpoint.is_empty() || endpoint.contains(['\0', ',', '=']) {
        return Err(Error::unsupported(format!(
            "{name} must name a nonempty endpoint without a NUL, comma, or equals sign",
        )));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
