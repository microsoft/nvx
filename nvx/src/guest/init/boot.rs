//! The fixed cold-boot and restored-space setup of the VM's shared layered root.

use std::ffi::{CString, OsStr};
use std::fmt;
use std::net::IpAddr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::gpt::Expected;
use crate::guest::mappings::{Access, Mapper, MappingTable, Reserved, SourceRoot, TargetRoot};
use crate::guest::restore::{
    self, Applied, ApplyError, GuestRestore, GuestRestoreAction, GuestRestoreCause,
    GuestRestoreFailure, GuestRestoreInput, GuestRestoreState, RootTemplate,
};
use crate::guest::root::{self, Assembly, Device, Root, ShareChild, ShareKind};
use crate::guest::sys::FileDescriptor;
use crate::guest::terminal::Terminal;
use crate::guest::view;
use crate::guest_restore;
use crate::protocol::cmdline::{self, Token};
use crate::protocol::export::{EXPORT_DIRECTORY, HostExport};
use crate::protocol::root::{
    DISTRO_MMIO_BASE, ImageFormat, RootLayout, RootUpper, SCRATCH_MMIO_BASE,
};
use crate::protocol::view::View;
use crate::protocol::workload_snapshot::WorkloadSnapshotConfig;
use crate::protocol::{self, ProtocolError, status};
use crate::{Error, Result};

mod account;
use super::freezer::{FreezeFailure, WorkloadFreezer};

/// The real switched root and the descriptors and account defaults its control caller inherits.
pub(super) struct Layered {
    pub(super) root: Root,
    pub(super) command_line: Vec<u8>,
    pub(super) control: FileDescriptor,
    pub(super) user: CString,
    pub(super) home: CString,
    pub(super) table: MappingTable,
    pub(super) mapper: Mapper,
    pub(super) export: Option<SourceRoot>,
    pub(super) capture: super::CaptureContext,
}

/// Initializes every fixed input before the VM's only switch; MAPS uses the retained handles.
pub(super) fn cold_boot(command_line: &[u8]) -> Result<Layered> {
    let tokens = Tokens::parse(command_line)?;
    let freezer =
        WorkloadFreezer::create(tokens.workload_snapshots.enabled).map_err(freezer_error)?;
    let mut root = root::assemble(&tokens.assembly).map_err(system_error)?;
    let export = match &tokens.filesystem {
        Filesystem::Export(export) => Some(
            root.mount_export(&export.tag, export.mode.into())
                .map_err(system_error)?,
        ),
        _ => None,
    };
    // The /run tmpfs must exist before a live share can be placed beneath it.
    root.mount_runtime(Some(Path::new("/run/nvx/time")))
        .map_err(system_error)?;
    if let Filesystem::Shared {
        tag,
        target,
        access,
        children,
    } = &tokens.filesystem
    {
        if children.is_empty() {
            root.mount_share(tag, target, *access)
                .map_err(system_error)?;
        } else {
            root.mount_aggregate(tag, *access, children)
                .map_err(system_error)?;
        }
    }
    let mut target = TargetRoot::open(root.path()).map_err(system_error)?;
    target
        .add_mount(&root.path().join("run"))
        .map_err(system_error)?;
    let mapper = Mapper::new(target, Reserved::container_root());
    let (user, home) = account::resolve(root.path(), tokens.identity, tokens.create_account)?;
    let control = Terminal::open(&tokens.control).map_err(system_error)?;
    control.configure_raw().map_err(system_error)?;
    let machine_id = view::apply(&mut root, &tokens.view, tokens.dns)?;
    let roots = tokens
        .workload_snapshots
        .enabled
        .then(|| super::rooted::Roots::retain(&root, &machine_id))
        .transpose()
        .map_err(system_error)?;
    root.switch().map_err(system_error)?;
    let capture = match (roots, freezer) {
        (Some(roots), Some(freezer)) => {
            super::CaptureContext::Workload(super::workload::Workload {
                roots,
                freezer,
                hostname: tokens.view.hostname,
                hook: tokens
                    .workload_snapshots
                    .hook
                    .expect("the codec requires a hook"),
                family: super::workload::Family::from_token(parameter(
                    command_line,
                    b"nvx_snapshot_tier",
                )?),
            })
        }
        (None, None) => super::CaptureContext::Rooted,
        _ => unreachable!("the opt-in owns both the roots and freezer"),
    };
    Ok(Layered {
        root,
        command_line: command_line.to_vec(),
        control: control.into_descriptor(),
        user,
        home,
        table: tokens.table,
        mapper,
        export,
        capture,
    })
}

fn system_error(error: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::io(format!("failed to boot the layered root: {error}")).with_source(error)
}

pub(super) fn freezer_error(failure: FreezeFailure) -> Error {
    classed(status::WORKLOAD_FREEZER_UNAVAILABLE)(
        Error::unavailable(format!(
            "workload snapshots require a private cgroup v2 freezer: {failure}"
        ))
        .with_source(failure),
    )
}

/// The boot inputs after the existing root and view codecs have checked them.
struct Tokens {
    assembly: Assembly,
    view: View,
    dns: Option<IpAddr>,
    filesystem: Filesystem,
    table: MappingTable,
    identity: (u32, u32),
    create_account: bool,
    control: PathBuf,
    workload_snapshots: WorkloadSnapshotConfig,
}

/// OpenVMM's one filesystem device: a managed export or the CLI's live shares.
#[derive(Debug)]
enum Filesystem {
    None,
    Export(HostExport),
    Shared {
        tag: String,
        target: PathBuf,
        access: Access,
        children: Vec<ShareChild>,
    },
}

impl Tokens {
    fn parse(command_line: &[u8]) -> Result<Self> {
        let layout = RootLayout::parse(command_line)
            .map_err(protocol_error)?
            .ok_or_else(|| Error::unsupported("a layered cold boot needs root tokens"))?;
        let view = protocol::view::parse(command_line)
            .map_err(protocol_error)?
            .ok_or_else(|| Error::unsupported("a layered cold boot needs view tokens"))?;
        let workload_snapshots =
            WorkloadSnapshotConfig::parse(command_line).map_err(protocol_error)?;
        if workload_snapshots.enabled && view.machine_id != protocol::view::MachineIdMode::Generated
        {
            return Err(Error::unsupported(
                "workload snapshots require nvx_machine_id=generated",
            ));
        }
        let table = MappingTable::announced(command_line).map_err(protocol_error)?;
        let filesystem = filesystem(command_line)?;
        if table.expected() != 0 && !matches!(filesystem, Filesystem::Export(_)) {
            return Err(Error::unsupported("nvx_maps needs the host export"));
        }
        let identity = parameter(command_line, b"nvx_identity")?
            .ok_or_else(|| Error::unsupported("a layered cold boot needs nvx_identity=UID:GID"))?;
        let ids: Vec<_> = identity.split(|&byte| byte == b':').collect();
        let [uid, gid] = ids[..] else {
            return Err(Error::unsupported("nvx_identity must be UID:GID"));
        };
        let id = |bytes| {
            super::parse_decimal(bytes)
                .filter(|&value| value != 0 && value < u64::from(u32::MAX))
                .map(|value| value as u32)
                .ok_or_else(|| Error::unsupported("nvx_identity needs nonzero decimal IDs"))
        };
        let create_account = match parameter(command_line, b"nvx_workload_account")? {
            None => false,
            Some(b"create") => true,
            Some(_) => return Err(Error::unsupported("nvx_workload_account must be create")),
        };
        let control = parameter(command_line, b"nvx_control_tty")?
            .ok_or_else(|| Error::unsupported("a layered cold boot needs nvx_control_tty"))?;
        if control.is_empty() || !control.iter().all(u8::is_ascii_alphanumeric) {
            return Err(Error::unsupported(
                "nvx_control_tty must name a device in /dev",
            ));
        }
        Ok(Self {
            assembly: assembly(layout),
            view,
            dns: cmdline::dns_server(command_line).map_err(protocol_error)?,
            filesystem,
            table,
            identity: (id(uid)?, id(gid)?),
            create_account,
            control: Path::new("/dev").join(OsStr::from_bytes(control)),
            workload_snapshots,
        })
    }
}

fn protocol_error(error: ProtocolError) -> Error {
    Error::unsupported(error.to_string()).with_source(error)
}

/// Reads one CLI-owned parameter without accepting a bare name or a duplicate.
fn parameter<'a>(command_line: &'a [u8], name: &[u8]) -> Result<Option<&'a [u8]>> {
    let mut value = None;
    for token in cmdline::init_tokens(command_line).filter(|token| token.name == name) {
        if value.is_some() || token.value.is_none() {
            return Err(Error::unsupported(format!(
                "{} is repeated or has no value",
                name.escape_ascii()
            )));
        }
        value = token.value;
    }
    Ok(value)
}

fn assembly(layout: RootLayout) -> Assembly {
    let image = match layout.image.format {
        ImageFormat::Erofs => root::Image::Erofs {
            uuid: layout.image.identity,
        },
        ImageFormat::Gpt => root::Image::Gpt {
            expected: layout
                .image
                .identity
                .map_or_else(Expected::new, |guid| Expected::new().disk_guid(guid)),
            first_partition_bound: usize::try_from(
                layout.gpt_first_partition_bound.unwrap_or(u64::MAX),
            )
            .unwrap_or(usize::MAX),
        },
    };
    let upper = match layout.upper {
        RootUpper::Ram => root::Upper::Tmpfs {
            max_memory_percent: layout.max_memory_percent,
        },
        RootUpper::Scratch => root::Upper::Scratch {
            device: Device {
                mmio: SCRATCH_MMIO_BASE,
                sectors: None,
            },
            journal: match layout.journal.unwrap_or(protocol::root::Journal::Allowed) {
                protocol::root::Journal::Allowed => root::Journal::Allowed,
                protocol::root::Journal::Forbidden => root::Journal::Forbidden,
            },
        },
    };
    Assembly {
        runtime: PathBuf::from("/run/nvx"),
        distro: Device {
            mmio: DISTRO_MMIO_BASE,
            sectors: None,
        },
        image,
        upper,
        overlay: match layout
            .overlay
            .unwrap_or(protocol::root::OverlayMode::TrustedLowers)
        {
            protocol::root::OverlayMode::TrustedLowers => root::OverlayMode::TrustedLowers,
            protocol::root::OverlayMode::UntrustedLowers => root::OverlayMode::UntrustedLowers,
        },
        timeout: Duration::from_secs(30),
    }
}

fn filesystem(command_line: &[u8]) -> Result<Filesystem> {
    let directory = parameter(command_line, b"virtfs_dir")?;
    let tag = parameter(command_line, b"virtfs_tag")?;
    let mode = parameter(command_line, b"virtfs_mode")?;
    let aggregate = parameter(command_line, b"virtfs_aggregate")?;
    let children = cmdline::init_tokens(command_line)
        .filter(|token| token.name == b"nvx_share")
        .map(|Token { value, .. }| {
            value
                .ok_or_else(|| Error::unsupported("nvx_share has no value"))
                .and_then(share_child)
        })
        .collect::<Result<Vec<_>>>()?;
    if directory == Some(EXPORT_DIRECTORY.as_bytes()) && aggregate.is_some() {
        return HostExport::parse(command_line)
            .map_err(protocol_error)
            .map(|export| Filesystem::Export(export.expect("the export names its directory")));
    }
    let (Some(directory), Some(tag), Some(mode)) = (directory, tag, mode) else {
        if directory.is_none()
            && tag.is_none()
            && mode.is_none()
            && aggregate.is_none()
            && children.is_empty()
        {
            return Ok(Filesystem::None);
        }
        return Err(Error::unsupported("the live share bootstrap is incomplete"));
    };
    let tag = std::str::from_utf8(tag).map_err(|error| {
        Error::unsupported("the live share tag is not ASCII").with_source(error)
    })?;
    if tag.is_empty()
        || !tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(Error::unsupported("the live share tag is invalid"));
    }
    let target = PathBuf::from(OsStr::from_bytes(directory));
    match aggregate {
        Some(b"1") if directory == b"/run/nvx/shares" && !children.is_empty() => {}
        None if children.is_empty() => {}
        _ => return Err(Error::unsupported("the live share aggregate is invalid")),
    }
    Ok(Filesystem::Shared {
        tag: tag.to_owned(),
        target,
        access: access(mode)?,
        children,
    })
}

fn access(mode: &[u8]) -> Result<Access> {
    match mode {
        b"ro" => Ok(Access::ReadOnly),
        b"rw" => Ok(Access::ReadWrite),
        _ => Err(Error::unsupported("a live share mode must be ro or rw")),
    }
}

fn share_child(value: &[u8]) -> Result<ShareChild> {
    let fields: Vec<_> = value.split(|&byte| byte == b',').collect();
    let (name, target, mode, kind) = match fields[..] {
        [name, target, mode] => (name, target, mode, ShareKind::Directory),
        [name, target, mode, b"file"] => (name, target, mode, ShareKind::File),
        _ => {
            return Err(Error::unsupported(
                "nvx_share must be CHILD,TARGET,MODE[,file]",
            ));
        }
    };
    let name = std::str::from_utf8(name)
        .map_err(|error| Error::unsupported("the share child is not ASCII").with_source(error))?;
    Ok(ShareChild {
        name: name.to_owned(),
        target: PathBuf::from(OsStr::from_bytes(target)),
        access: access(mode)?,
        kind,
    })
}

/// One repaired clone's guest restore and the space it owns across control epochs.
pub(crate) struct Restored {
    pub(crate) activation: GuestRestore,
    /// The bytes of the activation record of the clone's restore packet, until the guest restore
    /// accepts them, or `None` for a packet that carried none.
    record: Option<Box<[u8]>>,
    /// The guest-restore record that the guest restore accepted, and the workload identity that
    /// the activation record carried with it, until the space applies them.
    accepted: Option<(
        Box<guest_restore::GuestRestoreRecord>,
        protocol::workload::WorkloadIdentity,
    )>,
    /// The status of the class of an activation record that this refused before its guest
    /// restore took the record, which ends the VM.
    refused: Option<u8>,
    _applied: Option<Applied>,
}

pub(crate) enum RestoredState {
    ActivatePlatform(Box<Restored>),
    ResumeMachine,
}

impl RestoredState {
    pub(crate) fn platform(&self) -> Option<&Restored> {
        match self {
            Self::ActivatePlatform(restored) => Some(restored),
            Self::ResumeMachine => None,
        }
    }

    pub(crate) fn platform_mut(&mut self) -> Option<&mut Restored> {
        match self {
            Self::ActivatePlatform(restored) => Some(restored),
            Self::ResumeMachine => None,
        }
    }

    pub(crate) fn rootless(&self) -> bool {
        self.platform()
            .is_some_and(|restored| restored.activation.established().is_none())
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.platform()
            .and_then(|restored| restored.activation.deadline())
    }

    pub(crate) fn accept(&mut self, now: Instant) -> Result<()> {
        self.platform_mut()
            .map_or(Ok(()), |restored| restored.accept(now))
    }

    pub(crate) fn reset(&mut self, now: Instant) -> Result<()> {
        self.platform_mut()
            .map_or(Ok(()), |restored| restored.reset(now))
    }

    pub(crate) fn ready(&mut self, now: Instant) -> Result<GuestRestoreAction> {
        match self {
            Self::ActivatePlatform(restored) => restored.ready(now),
            Self::ResumeMachine => Ok(GuestRestoreAction::Ready(
                guest_restore::GuestRestoreReady::Resumed,
            )),
        }
    }

    pub(crate) fn failure_status(&mut self, now: Instant) -> Option<u8> {
        self.platform_mut()
            .and_then(|restored| restored.failure_status(now))
    }
}

/// The account and open mapping handles handed to the shared dispatcher after activation.
pub(crate) struct RestoreHandoff {
    pub(crate) workload: protocol::workload::WorkloadIdentity,
    pub(crate) user: CString,
    pub(crate) home: CString,
    pub(crate) proxy: Option<String>,
    pub(crate) table: MappingTable,
    pub(crate) mapper: Mapper,
    pub(crate) export: Option<SourceRoot>,
}

impl Restored {
    /// Anchors the guest restore once, even when the next session attaches later, and keeps the
    /// activation record of the clone's restore packet for [`accept`](Self::accept).
    pub(crate) fn new(repaired: &crate::guest::snapshot::Repaired, now: Instant) -> Self {
        Self {
            activation: GuestRestore::new(repaired, Duration::from_secs(30), now),
            record: repaired.activation_record().map(Box::from),
            accepted: None,
            refused: None,
            _applied: None,
        }
    }

    /// Accepts the activation record of the clone's restore packet, before anything has a side
    /// effect: the workload identity that nvx-init's host puts before the guest-restore record,
    /// which [`protocol::decode_activation_record`] reads, and the record, which the guest restore
    /// decodes and validates. A packet without a record fails the guest restore, and an
    /// activation record that does not decode is refused as the record's failure.
    pub(crate) fn accept(&mut self, now: Instant) -> Result<()> {
        let bytes = self.record.take();
        let (record, workload) = match bytes.as_deref().map(protocol::decode_activation_record) {
            None => (None, None),
            Some(Ok((_, workload))) => (
                bytes
                    .as_deref()
                    .map(|bytes| &bytes[protocol::ACTIVATION_IDENTITY_LEN..]),
                Some(workload),
            ),
            Some(Err(error)) => {
                self.refused = Some(status::GUEST_RESTORE_RECORD);
                return Err(protocol_error(error));
            }
        };
        let accepted = self
            .activation
            .accept(now, record)
            .map_err(activation_error)?;
        // The guest restore accepts no record from a packet without one, so the workload identity
        // came with the record that it accepted.
        if let Some(workload) = workload {
            self.accepted = Some((accepted, workload));
        }
        Ok(())
    }

    /// Takes a session's reset, the first one, which the restore queued, or a later one, which
    /// changes nothing of the guest restore but checks its deadline.
    pub(crate) fn reset(&mut self, now: Instant) -> Result<()> {
        self.activation
            .input(now, GuestRestoreInput::Reset)
            .map_err(activation_error)?;
        Ok(())
    }

    /// Takes the host's request for Ready, and returns what the guest restore answers it with.
    pub(crate) fn ready(&mut self, now: Instant) -> Result<GuestRestoreAction> {
        self.activation
            .input(now, GuestRestoreInput::Ready)
            .map_err(activation_error)
    }

    /// Returns the status with which nvx-init ends the VM once this guest restore has failed:
    /// that of an activation record that this refused, or else the one that [`class_status`]
    /// selects for the guest restore's failure, or `None` while it has not failed. A guest restore
    /// that is not ready fails once its deadline has passed at `now`, which this reports, as the
    /// session reports every other failure where it happens.
    pub(crate) fn failure_status(&mut self, now: Instant) -> Option<u8> {
        if self.refused.is_some() {
            return self.refused;
        }
        let reported = self.activation.state() == GuestRestoreState::Failed;
        let failure = self.activation.tick(now).err()?;
        if !reported {
            super::report_activation(&failure);
        }
        Some(class_status(&failure))
    }

    /// Applies the accepted record, and switches one restored space, retaining its root and
    /// handing over its mapper, or returns `None` once the record applied, or with none accepted.
    pub(crate) fn apply(
        &mut self,
        mut announce: impl FnMut(guest_restore::Publication, Option<std::net::Ipv4Addr>) -> Result<()>,
    ) -> Result<Option<RestoreHandoff>> {
        let Some((record, workload)) = self.accepted.take() else {
            return Ok(None);
        };
        let command_line = std::fs::read("/proc/cmdline").map_err(activation_error)?;
        let template = RootTemplate {
            runtime: "/run/nvx".into(),
            distro: Device {
                mmio: DISTRO_MMIO_BASE,
                sectors: None,
            },
            scratch: Device {
                mmio: SCRATCH_MMIO_BASE,
                sectors: None,
            },
            timeout: Duration::from_secs(30),
            filesystem_tag: "microvm".into(),
            gateway: cmdline::gateway(&command_line).map_err(protocol_error)?,
        };
        let (applied, handoff) = restore_in_order(
            self.activation.deadline(),
            || {
                restore::apply(&record, &template, self.activation.deadline())
                    .map_err(activation_error)
            },
            |applied| {
                applied
                    .root_mut()
                    .mount_runtime(Some(Path::new("/run/nvx/time")))
                    .map_err(activation_error)?;
                let mut target =
                    TargetRoot::open(applied.root().path()).map_err(activation_error)?;
                target
                    .add_mount(&applied.root().path().join("run"))
                    .map_err(activation_error)?;
                let (user, home) = account::resolve(
                    applied.root().path(),
                    (workload.uid, workload.gid),
                    workload.create_account,
                )
                .map_err(classed(status::GUEST_RESTORE_WORKLOAD))?;
                Ok(RestoreHandoff {
                    workload,
                    user,
                    home,
                    proxy: applied.proxy().map(str::to_owned),
                    table: u32::try_from(record.configuration().mappings)
                        .ok()
                        .and_then(MappingTable::new)
                        .ok_or_else(|| {
                            Error::unsupported("the restored mapping count is invalid")
                        })?,
                    mapper: Mapper::new(target, Reserved::container_root()),
                    export: applied.take_export(),
                })
            },
            |applied| {
                if applied.publication() == guest_restore::Publication::Published {
                    announce(applied.publication(), applied.gateway())
                        .map_err(classed(status::GUEST_RESTORE_NETWORK))?;
                }
                Ok(())
            },
            |applied| applied.root_mut().switch().map_err(activation_error),
            |applied| applied.teardown().map_err(activation_error),
        )?;
        self._applied = Some(applied);
        Ok(Some(handoff))
    }
}

/// Returns the status of `nvx::protocol::status` with which nvx-init ends the VM once its
/// clone's guest restore failed with `failure`, that of the failure's class:
///
/// - [`GUEST_RESTORE_DEADLINE`](status::GUEST_RESTORE_DEADLINE): the deadline passed before the
///   guest restore was ready, as for a clone whose host never asked for its Ready;
/// - [`GUEST_RESTORE_PROTOCOL`](status::GUEST_RESTORE_PROTOCOL): the host sent a request other
///   than its request for Ready before the guest restore was ready;
/// - [`GUEST_RESTORE_RECORD`](status::GUEST_RESTORE_RECORD): the restore packet carried no
///   activation record, or its record does not decode, breaks a limit, or is a cold boot's;
/// - [`GUEST_RESTORE_RESOURCES`](status::GUEST_RESTORE_RESOURCES): the record expects other
///   resources than the repaired VM has;
/// - for a failed application of the record, that of its first cause that names a class: the
///   [`ApplyError`] of the record's application, whose GPT disk and root's assembly are the
///   root's, [`GUEST_RESTORE_ROOT`](status::GUEST_RESTORE_ROOT), whose machine ID and view are the
///   workload's, [`GUEST_RESTORE_WORKLOAD`](status::GUEST_RESTORE_WORKLOAD), whose host export is
///   [`GUEST_RESTORE_EXPORT`](status::GUEST_RESTORE_EXPORT), and whose network settings are
///   [`GUEST_RESTORE_NETWORK`](status::GUEST_RESTORE_NETWORK); the workload's account and hostname,
///   `GUEST_RESTORE_WORKLOAD`; the announcer of the network's listeners, `GUEST_RESTORE_NETWORK`;
///   or else the root's, `GUEST_RESTORE_ROOT`, whose runtime file systems and switch the other
///   steps are;
/// - [`GUEST_RESTORE_ORDER`](status::GUEST_RESTORE_ORDER): nvx-init's own order accepted a record
///   twice, completed a guest restore that did not run, or started the workload before the guest
///   restore was ready.
fn class_status(failure: &GuestRestoreFailure) -> u8 {
    match failure.cause() {
        GuestRestoreCause::Expired => status::GUEST_RESTORE_DEADLINE,
        GuestRestoreCause::Request => status::GUEST_RESTORE_PROTOCOL,
        GuestRestoreCause::Missing | GuestRestoreCause::Record(_) | GuestRestoreCause::Cold => {
            status::GUEST_RESTORE_RECORD
        }
        GuestRestoreCause::Resources { .. } => status::GUEST_RESTORE_RESOURCES,
        GuestRestoreCause::Failed(error) => {
            let error: &(dyn std::error::Error + 'static) = &**error;
            std::iter::successors(Some(error), |error| error.source())
                .find_map(|error| match error.downcast_ref::<ApplyError>() {
                    Some(ApplyError::Gpt(_) | ApplyError::Assembly(_)) => {
                        Some(status::GUEST_RESTORE_ROOT)
                    }
                    Some(ApplyError::View { .. }) => Some(status::GUEST_RESTORE_WORKLOAD),
                    Some(ApplyError::Export { .. }) => Some(status::GUEST_RESTORE_EXPORT),
                    Some(ApplyError::Network { .. }) => Some(status::GUEST_RESTORE_NETWORK),
                    None => error
                        .downcast_ref::<Classed>()
                        .map(|classed| classed.status),
                })
                .unwrap_or(status::GUEST_RESTORE_ROOT)
        }
        GuestRestoreCause::Accept | GuestRestoreCause::Completion | GuestRestoreCause::Start => {
            status::GUEST_RESTORE_ORDER
        }
    }
}

/// The failure of a step of a restored space whose class is not the root's, with the status of
/// its class, which [`class_status`] finds among an application's causes.
#[derive(Debug)]
struct Classed {
    /// The status of the step's class.
    status: u8,
    /// The step's failure, whose message and causes this keeps.
    error: Error,
}

impl fmt::Display for Classed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(formatter)
    }
}

impl std::error::Error for Classed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(&self.error)
    }
}

/// Returns a step's failure with its message, classed with `status`.
fn classed(status: u8) -> impl FnOnce(Error) -> Error {
    move |error| Error::new(error.code(), error.message()).with_source(Classed { status, error })
}

/// Preserves a boot check's distinct status instead of collapsing it into PID 1's generic 125.
pub(super) fn cold_boot_status(error: &Error) -> Option<u8> {
    std::iter::successors(Some(error as &dyn std::error::Error), |error| {
        error.source()
    })
    .find_map(|cause| {
        cause
            .downcast_ref::<Classed>()
            .map(|classed| classed.status)
    })
}

/// Closes prepared handles before tearing down a space whose setup failed.
fn restore_in_order<T, R>(
    deadline: Option<Instant>,
    apply: impl FnOnce() -> Result<T>,
    mount_runtime: impl FnOnce(&mut T) -> Result<R>,
    announce: impl FnOnce(&T) -> Result<()>,
    switch: impl FnOnce(&mut T) -> Result<()>,
    teardown: impl FnOnce(T) -> Result<()>,
) -> Result<(T, R)> {
    let check = || {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            Err(Error::io(
                "the activation deadline expired before the next space step",
            ))
        } else {
            Ok(())
        }
    };
    check()?;
    let mut applied = apply()?;
    let result = check()
        .and_then(|()| mount_runtime(&mut applied))
        .and_then(|retained| {
            check()?;
            announce(&applied)?;
            check()?;
            switch(&mut applied)?;
            Ok(retained)
        });
    match result {
        Ok(retained) => Ok((applied, retained)),
        Err(error) => match teardown(applied) {
            Ok(()) => Err(error),
            Err(cleanup) => {
                Err(Error::io(format!("{error}; cleanup failed: {cleanup}")).with_source(error))
            }
        },
    }
}

fn activation_error(error: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::io(format!("failed to activate the restored root: {error}")).with_source(error)
}

#[cfg(test)]
mod tests;
