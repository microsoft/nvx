//! The CLI's typed `config.json`, in format 10 only: one EROFS or GPT image by path,
//! a scratch upper by path or a RAM upper with its explicit cap, the image bindings,
//! and the workload's view, network and export, with the export's pins.
//!
//! Provision checks the same [`VmConfig`] that start reconstructs. Older records, those of format
//! 9 among them, are refused, not migrated, with the advice to deprovision the sandbox and
//! provision it again. Bindings still check the recorded caller-owned paths before launch, and the
//! caller keeps those paths stable while the VM uses them.
//!
//! Provision checks the images, the workload and the export plan of its options with
//! [`check_images`] and [`check_workload`], and each start checks them again in the record, with
//! [`Config::check`].
//!
//! The export is the [`ExportPlan`] of the shares, its paths only, which each start passes to the
//! VM's configuration once it has checked the [`Pins`] that the record holds beside it under
//! `export_pins`: the identities of the objects in it that a workload could move.
//!
//! The network is the [`NetworkRecord`] of the sandbox's network options, from which each start
//! builds the network's policy again, as provision built it.
//!
//! The configuration of a sandbox that `--cpu-profile` provisioned records that CPU profile under
//! `cpu_profile`, which each start requests of OpenVMM; that of a sandbox provisioned without it
//! records none, and each cold start then takes OpenVMM's default, `auto`, and each restore its
//! snapshot's profile.
//!
//! The configuration of a sandbox that `--processors` provisioned records that processor count
//! under `processors`, with which each cold start boots; that of a sandbox provisioned without it
//! records none, and each cold start then boots 1 processor. Each restore boots the processors that
//! its snapshot had online, whatever the configuration records.
//!
//! The configuration of a restored sandbox also records its [`Source`]: the name of its snapshot
//! under `source_snapshot`, the absolute path of the snapshot's store under `source_store`, and
//! a typed `source_mode`, distinguishing a platform workload argv from a resumed workload ID.
//! These are what
//! [`Config::source`] reads back for `start` to restore the sandbox and for `deprovision` to
//! remove its view of the snapshot. That of a sandbox that boots cold records none of them.
//!
//! The optional `workload` object records a workload-snapshot opt-in: tier, initial storage
//! generation and the authoritative workload projection, including the hook and lower binding.
//! All its fields are required. Launch-specific capture ownership belongs to `capture-plan.json`,
//! never to configuration.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::lifecycle::ProvisionConfig;
use super::{MAX_MEMORY_MIB, path_string, sandbox_network};
use crate::ErrorCode;
use crate::host::cli::cpu_profile;
use crate::host::cli::json::{Object, pretty_serde, read_object};
use crate::host::cli::network::{NativeRules, NetworkOptions};
use crate::host::cli::output;
use crate::host::cli::snapshots::Name as SnapshotName;
use crate::host::cli::{Exit, Result, io_error, io_message, temporary_path};
use crate::host::config::{
    Boot, Capacity, CaptureConfig, ConsoleAttachment, DiskCapture, LayeredRoot, NetworkConfig,
    NicConfig, PROCESSOR_COUNTS, RootConfig, UpperConfig, VmConfig, reject_container_path,
    reject_disk_path,
};
use crate::host::filesystem::{ExportPlan, Pins, PlannedExport, ReservedTargets};
use crate::host::paths;
use crate::host::platform;
use crate::host::sandbox::distro::{DISTRO_POLICY_REVISION, DistroBinding, DistroFormat};
use crate::host::sandbox::layer::{LayerRole, SandboxLayer};
use crate::host::sandbox::mount::{HostQueries, check_distinct_export_roots, os_error};
use crate::host::sandbox::scratch::ScratchBinding;
use crate::host::sandbox::{DEFAULT_ENTRYPOINT, has_kernel_separator, require_file};
use crate::host::snapshot::{
    CapturedHostLoopback, CapturedNetworkPolicy, DistroBindingRecord, Invariants, MIB,
    ScratchRestoreMode, Snapshot, SnapshotTier, StorageGenerationId, WorkloadArtifactId,
    WorkloadProjection, WorkloadRoot, WorkloadUpper,
};
use crate::net::is_valid_hostname;
use crate::protocol::root::{Journal, OverlayMode, RAM_UPPER_CAPS, RootImage};
use crate::protocol::view::{MachineIdMode, View};
use crate::protocol::workload_snapshot::WorkloadSnapshotConfig;
use crate::uuid::Uuid;

#[cfg(test)]
mod tests;

/// The typed image and upper configuration that provision writes and start reads.
const CONFIG_FORMAT: u64 = 10;
/// Every configuration format that `start` reads.
const CONFIG_FORMATS: [u64; 1] = [CONFIG_FORMAT];
/// What messages call a configuration.
const DESCRIPTION: &str = "sandbox configuration";

/// Atomically replaces `path` with the JSON `text` and a line end, with the line separator of the
/// host for each `\n`, in a temporary file of mode 0600 that then replaces `path`.
pub(super) fn write_json(path: &Path, text: &str) -> Result {
    let temporary = temporary_path(path)?;
    let text = output::line(text);
    let written = (|| -> Result {
        let failed = |error: std::io::Error| io_error(ErrorCode::Io, &error, &temporary);
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        let mut file = options
            .open(&temporary)
            .and_then(|mut file| file.write_all(text.as_bytes()).map(|()| file))
            .map_err(failed)?;
        file.flush().map_err(failed)?;
        drop(file);
        set_private(&temporary)?;
        std::fs::rename(&temporary, path).map_err(|error| {
            Exit::error(
                ErrorCode::Io,
                format!("{temporary:?} -> {}", io_message(&error, path)),
            )
        })
    })();
    let _ = std::fs::remove_file(&temporary);
    written
}

/// Gives `path` mode 0600; on Windows, that only clears the read-only attribute.
fn set_private(path: &Path) -> Result {
    let error = |error: std::io::Error| io_error(ErrorCode::Io, &error, path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        use crate::host::platform::PRIVATE_FILE_MODE;

        std::fs::set_permissions(path, std::fs::Permissions::from_mode(PRIVATE_FILE_MODE))
            .map_err(error)
    }
    #[cfg(not(unix))]
    {
        let mut permissions = std::fs::metadata(path).map_err(error)?.permissions();
        if permissions.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            std::fs::set_permissions(path, permissions).map_err(error)?;
        }
        Ok(())
    }
}

/// Returns `path` resolved, as [`paths::resolve`] resolves it, as text. A `path` that cannot be
/// resolved fails with its I/O error, which names it.
fn resolved(path: &Path) -> Result<String> {
    path_string(path)?;
    path_string(&paths::resolve(path).map_err(|error| io_error(ErrorCode::Io, &error, path))?)
}

/// Refuses the workload of a sandbox: an `entrypoint` that is not an absolute path or that holds
/// whitespace, a control character, or a quote, an argument of `args` that is empty or holds one,
/// a `hostname` that is not a lowercase RFC 1123 label of up to 63 characters, and the root's UID
/// or GID in `identity`.
pub(super) fn check_workload(
    entrypoint: &str,
    args: &[String],
    hostname: &str,
    (uid, gid): (u32, u32),
) -> Result {
    let refused = |message: &str| Err(Exit::error(ErrorCode::Unsupported, message));
    if !entrypoint.starts_with('/') || has_kernel_separator(entrypoint) {
        return refused(
            "sandbox entrypoint must be an absolute path without whitespace, control characters, \
             or quotes",
        );
    }
    if args
        .iter()
        .any(|argument| argument.is_empty() || has_kernel_separator(argument))
    {
        return refused(
            "sandbox arguments must be nonempty and contain no whitespace, control characters, or \
             quotes",
        );
    }
    if !is_valid_hostname(hostname) {
        return refused("sandbox hostname must be a lowercase RFC 1123 label up to 63 characters");
    }
    if uid == 0 || gid == 0 {
        return refused("sandbox workload identity must be a non-root UID:GID");
    }
    Ok(())
}

/// Refuses the images of a sandbox before its launch: `distro`, and `scratch`, the scratch image
/// of an upper on scratch, must each be a regular file whose path, and the path to which it
/// resolves, has no comma, semicolon, or unbalanced bracket, and does not end in an extension
/// with which OpenVMM would not attach it as a raw image, and `scratch` must be a file other than
/// `distro`, which OpenVMM would otherwise attach as both the read-only layer and the writable
/// scratch. It also refuses `export`, if any, once its directories and files overlap, by path or
/// through a hard link or a bind mount, or once [`PlannedExport::verify`] refuses it.
///
/// A missing image fails with [`ErrorCode::Unavailable`], as `distro EROFS layer not found:
/// PATH`, `distro GPT image not found: PATH`, or `ext4 scratch image not found: PATH`. A scratch
/// image that is the distro layer, by path or through a hard or symbolic link, fails with
/// [`ErrorCode::Unsupported`], as `ext4 scratch image SCRATCH is the same file as the distro
/// EROFS layer LAYER; a sandbox needs a scratch image of its own`.
pub(super) fn check_images(
    distro: &SandboxLayer,
    scratch: Option<&Path>,
    export: Option<&PlannedExport>,
) -> Result {
    let image = match distro.format() {
        DistroFormat::Erofs => "distro EROFS layer",
        DistroFormat::Gpt => "distro GPT image",
    };
    let images = [
        (Some(distro.path()), image),
        (scratch, "ext4 scratch image"),
    ];
    for (path, description) in images {
        let Some(path) = path else {
            continue;
        };
        require_file(path, description)?;
        let shown = path.display().to_string();
        reject_disk_path(path, &shown)?;
        reject_container_path(path, &shown)?;
        // A provisioned sandbox records the resolved path, which must also fit OpenVMM's block
        // device option and name a raw image.
        let resolved = paths::resolve(path).map_err(|error| os_error(&error, Some(path)))?;
        if resolved != path {
            let shown = format!("{shown} resolves to {}", resolved.display());
            reject_disk_path(&resolved, &shown)?;
            reject_container_path(&resolved, &shown)?;
        }
    }
    if let Some(scratch) = scratch {
        let identity =
            |path: &Path| platform::file_id(path).map_err(|error| os_error(&error, Some(path)));
        if identity(scratch)? == identity(distro.path())? {
            return Err(Exit::error(
                ErrorCode::Unsupported,
                format!(
                    "ext4 scratch image {} is the same file as the {image} {}; a sandbox needs a \
                     scratch image of its own",
                    scratch.display(),
                    distro.path().display()
                ),
            ));
        }
    }
    if let Some(export) = export {
        check_distinct_export_roots(&export.description, &HostQueries::native())?;
        export.verify()?;
    }
    Ok(())
}

/// The distro layer that `provision` records, at the path that it records for it, with the
/// binding of the layer at that path, which `start` checks.
pub(super) struct RecordedDistro {
    /// The image at its resolved path, in its actual format.
    image: Image,
    /// The binding of the layer at that path.
    binding: DistroBinding,
}

impl RecordedDistro {
    /// Imports the key's authoritative binding. A stale binding fails without verification.
    pub(super) fn from_snapshot(record: &DistroBindingRecord) -> Result<Self> {
        let binding = DistroBinding::from_snapshot(record).map_err(super::error_with_cause)?;
        let format = match record.format {
            crate::host::config::workload::BindingFormat::Erofs => DistroFormat::Erofs,
            crate::host::config::workload::BindingFormat::Gpt => DistroFormat::Gpt,
        };
        let image = Image {
            path: path_string(&record.path)?,
            format,
            identity: record.identity.clone(),
        };
        binding.check(&image.layer(), DISTRO_POLICY_REVISION)?;
        Ok(Self { image, binding })
    }

    /// Returns the distro layer `layer` at the path that `provision` records, the path given,
    /// resolved, with a binding of the layer there: `binding`, which explicit
    /// verification of the layer at the path given made, if it holds at the recorded path, and
    /// otherwise the binding that explicit verification of the layer at the recorded path makes,
    /// which must then hold there.
    ///
    /// The check of `binding` at the recorded path reads nothing, and passes unless the paths name
    /// different manifests: when the path given is a link to a layer of another name, `start`
    /// checks the manifest beside the link's target, so `provision` verifies the layer there too.
    pub(super) fn new(distro: &SandboxLayer, binding: DistroBinding) -> Result<Self> {
        let path = resolved(distro.path())?;
        let image = Image {
            path,
            format: distro.format(),
            identity: distro.uuid().to_owned(),
        };
        let layer = image.layer();
        let binding = match binding.check(&layer, DISTRO_POLICY_REVISION) {
            Ok(_) => binding,
            Err(_) => {
                let binding = DistroBinding::verify(&layer)?;
                // Verification counts a manifest path whose lookup fails as no manifest, which
                // the check refuses: provision records no binding that every start would refuse.
                binding.check(&layer, DISTRO_POLICY_REVISION)?;
                binding
            }
        };
        Ok(Self { image, binding })
    }
}

/// The scratch image that `provision` records, at the path that it records for it, with the
/// binding of the image at that path, which `start` checks and claims.
pub(super) struct RecordedScratch {
    /// The image's path, resolved, as `provision` records it.
    path: String,
    /// The binding of the image at that path.
    binding: ScratchBinding,
}

impl RecordedScratch {
    /// Returns the scratch image `scratch` at the path that `provision` records, the path given,
    /// resolved, with a binding of the image there, which claims nothing, or `None` for an upper
    /// in RAM, which has no scratch image.
    pub(super) fn new(scratch: Option<&Path>) -> Result<Option<Self>> {
        let Some(scratch) = scratch else {
            return Ok(None);
        };
        let path = resolved(scratch)?;
        let binding = ScratchBinding::bind(Path::new(&path))?;
        Ok(Some(Self { path, binding }))
    }
}

/// The one image of a provisioned root.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    format: DistroFormat,
    path: String,
    identity: String,
}

impl Image {
    fn layer(&self) -> SandboxLayer {
        match self.format {
            DistroFormat::Erofs => SandboxLayer::new(LayerRole::Distro, &self.path, &self.identity),
            DistroFormat::Gpt => SandboxLayer::gpt(LayerRole::Distro, &self.path, &self.identity),
        }
    }
}

/// The upper's kind and exactly the fields that it needs.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
enum Upper {
    Scratch { path: String },
    Ram { max_memory_percent: u8 },
    PairedSnapshot { journal: bool },
}

/// The named snapshot from which each start of a restored sandbox restores it, and the workload
/// that each restore runs: the only association between a snapshot and the sandboxes that it
/// supplies, which their own configurations record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::host::cli) struct Source {
    /// The snapshot's name.
    pub(in crate::host::cli) snapshot: SnapshotName,
    /// The absolute path of the snapshot's store.
    pub(in crate::host::cli) store: PathBuf,
    /// Whether start activates a platform or resumes captured workload state.
    pub(in crate::host::cli) mode: SourceMode,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::host::cli) enum SourceMode {
    Platform {
        workload: Vec<String>,
    },
    Workload {
        snapshot_id: WorkloadArtifactId,
    },
    Instance {
        artifact_id: WorkloadArtifactId,
        transfer_id: StorageGenerationId,
    },
}

impl Source {
    pub(in crate::host::cli) fn require_clone(&self) -> Result {
        if matches!(self.mode, SourceMode::Instance { .. }) {
            SnapshotTier::InstanceCheckpoint
                .require_clone()
                .map_err(super::error_with_cause)?;
        }
        Ok(())
    }

    pub(in crate::host::cli) fn is_workload(&self) -> bool {
        matches!(self.mode, SourceMode::Workload { .. })
    }

    pub(in crate::host::cli) fn is_instance(&self) -> bool {
        matches!(self.mode, SourceMode::Instance { .. })
    }

    pub(in crate::host::cli) fn check_stored(
        &self,
        snapshot: &crate::host::snapshot::StoredSnapshot,
    ) -> Result {
        let matches = match (&self.mode, snapshot.key().tier(), snapshot.key().workload()) {
            (
                SourceMode::Instance { artifact_id, .. },
                SnapshotTier::InstanceCheckpoint,
                Some(workload),
            ) => *artifact_id == workload.artifact_id,
            (SourceMode::Workload { snapshot_id }, SnapshotTier::WorkloadStart, Some(workload)) => {
                *snapshot_id == workload.artifact_id
            }
            (SourceMode::Platform { .. }, SnapshotTier::Platform, None) => true,
            _ => false,
        };
        if matches {
            Ok(())
        } else {
            Err(Exit::error(
                ErrorCode::Unsupported,
                "the named snapshot no longer matches the restore source",
            ))
        }
    }

    pub(in crate::host::cli) fn check_snapshot(&self, snapshot: &Snapshot) -> Result {
        self.require_clone()?;
        snapshot.require_clone().map_err(super::error_with_cause)?;
        match (&self.mode, snapshot.key().workload()) {
            (SourceMode::Platform { .. }, None) => Ok(()),
            (SourceMode::Workload { snapshot_id }, Some(workload))
                if *snapshot_id == workload.artifact_id =>
            {
                Ok(())
            }
            _ => Err(Exit::error(
                ErrorCode::Unsupported,
                "the named snapshot no longer matches the sandbox's restore source",
            )),
        }
    }
}

/// The network options of a sandbox that `provision` records, from which each `start` builds the
/// network again with [`sandbox_network`], as `provision` built it: `--net`, `--network-egress`,
/// `--network-ingress`, `--host-loopback`, `--network-proxy`, and the `--host-loopback-forward`
/// options, as given, and the egress rules in OpenVMM's form, as
/// [`NetworkOptions::egress_rules`] resolved them, from a policy file's compile if one was given,
/// which no start reads again. The record requires every field, an option that was not given as
/// `null`.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NetworkRecord {
    /// `--net`: the guest's address and prefix.
    net: String,
    /// `--network-egress`, if given.
    #[serde(deserialize_with = "Option::deserialize")]
    egress: Option<String>,
    /// `--network-ingress`, if given.
    #[serde(deserialize_with = "Option::deserialize")]
    ingress: Option<String>,
    /// The rules that permit destinations.
    egress_allow: Vec<String>,
    /// The rules that block destinations.
    egress_deny: Vec<String>,
    /// `--host-loopback`, if given.
    #[serde(deserialize_with = "Option::deserialize")]
    host_loopback: Option<String>,
    /// The `--host-loopback-forward` options.
    host_loopback_forwards: Vec<String>,
    /// `--network-proxy`, if given.
    #[serde(deserialize_with = "Option::deserialize")]
    proxy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proxy_scheme: Option<String>,
}

impl NetworkRecord {
    /// Returns the record of the network that `network` describes with `rules`, the egress rules
    /// that [`NetworkOptions::egress_rules`] resolved, or `None` without `--net`. The caller
    /// checks the network with [`sandbox_network`] first.
    pub(super) fn new(network: &NetworkOptions, rules: &NativeRules) -> Option<Self> {
        Some(Self {
            net: network.net.clone()?,
            egress: network.network_egress.map(str::to_owned),
            ingress: network.network_ingress.map(str::to_owned),
            egress_allow: rules.allow.clone(),
            egress_deny: rules.deny.clone(),
            host_loopback: network.host_loopback.map(str::to_owned),
            host_loopback_forwards: network.host_loopback_forward.clone(),
            proxy: network.network_proxy.clone(),
            proxy_scheme: None,
        })
    }

    fn captured(policy: &CapturedNetworkPolicy, nic: NicConfig) -> Self {
        Self {
            net: nic.guest_network.to_string(),
            egress: Some(if policy.allow_egress { "allow" } else { "deny" }.to_owned()),
            ingress: Some("deny".to_owned()),
            egress_allow: policy.allow.clone(),
            egress_deny: policy.deny.clone(),
            host_loopback: match policy.host_loopback {
                CapturedHostLoopback::Deny => Some("deny".to_owned()),
                CapturedHostLoopback::Outbound => None,
            },
            host_loopback_forwards: Vec::new(),
            proxy: policy
                .proxy
                .as_ref()
                .map(|proxy| format!("{}:{}", nic.guest_network.gateway(), proxy.port)),
            proxy_scheme: policy.proxy.as_ref().and_then(|proxy| proxy.scheme.clone()),
        }
    }

    /// Returns the network that the record describes, as [`sandbox_network`] builds it from the
    /// options that it holds. A record whose options their parser or [`sandbox_network`] refuses
    /// fails as `sandbox configuration is malformed`, as the old plan's network did when read.
    fn config(&self) -> Result<NetworkConfig> {
        let mut network = NetworkOptions::default();
        let options = [
            ("--net", Some(&self.net)),
            ("--network-egress", self.egress.as_ref()),
            ("--network-ingress", self.ingress.as_ref()),
            ("--host-loopback", self.host_loopback.as_ref()),
            ("--network-proxy", self.proxy.as_ref()),
        ];
        let forwards = self
            .host_loopback_forwards
            .iter()
            .map(|forward| ("--host-loopback-forward", Some(forward)));
        for (name, value) in options.into_iter().chain(forwards) {
            if let Some(value) = value {
                network.take(name, value).map_err(|_| malformed())?;
            }
        }
        let rules = NativeRules {
            allow: self.egress_allow.clone(),
            deny: self.egress_deny.clone(),
        };
        let mut config = sandbox_network(&network, &rules)
            .ok()
            .flatten()
            .ok_or_else(malformed)?;
        if let Some(scheme) = &self.proxy_scheme {
            config.policy.proxy.as_mut().ok_or_else(malformed)?.scheme = Some(
                crate::host::network::ProxyScheme::from_name(scheme).map_err(|_| malformed())?,
            );
        }
        Ok(config)
    }
}

/// Returns the JSON text of the configuration that `provision` records for the options of
/// `config`, with `distro`, the distro layer at the path that `provision` verified and records,
/// and its binding, and `scratch`, the scratch image at the path that `provision` records, and its
/// binding, or `None` for an upper in RAM, once [`Config::check`] has checked it. The configuration
/// of a restored sandbox also records its `source`, without any index of the sandboxes that a
/// snapshot supplies; that of a sandbox that boots cold, whose `source` is `None`, records none.
pub(super) fn serialize_launch(
    distro: &RecordedDistro,
    scratch: Option<&RecordedScratch>,
    config: &ProvisionConfig<'_>,
    source: Option<&Source>,
) -> Result<String> {
    let (workload_uid, workload_gid) = config.workload_identity;
    let mut record = Config {
        format: CONFIG_FORMAT,
        image: distro.image.clone(),
        upper: match scratch {
            Some(scratch) => Upper::Scratch {
                path: scratch.path.clone(),
            },
            None => Upper::Ram {
                max_memory_percent: config
                    .ram_upper_percent
                    .unwrap_or(UpperConfig::DEFAULT_MAX_MEMORY_PERCENT),
            },
        },
        hostname: config.hostname.to_owned(),
        workload_uid,
        workload_gid,
        hypervisor: config.hypervisor.to_owned(),
        cpu_profile: config.cpu_profile.map(str::to_owned),
        processors: config.processors,
        memory_mib: config.memory_mib,
        network: config.network.cloned(),
        cmdline: config.cmdline.to_owned(),
        distro_binding: distro.binding.clone(),
        scratch_binding: scratch.map(|scratch| scratch.binding.clone()),
        export: config.export.map(|export| export.description.clone()),
        export_pins: config.export.map(|export| export.pins.clone()),
        source_snapshot: source.map(|source| source.snapshot.clone()),
        source_store: source
            .map(|source| path_string(&source.store))
            .transpose()?,
        source_mode: source.map(|source| source.mode.clone()),
        workload: None,
    };
    if let Some(hook) = config.workload_snapshot_hook {
        record.workload = Some(WorkloadConfig {
            tier: config.workload_tier,
            generation_id: StorageGenerationId::random().map_err(super::error_with_cause)?,
            projection: record.workload_projection(hook, config.workload_tier)?,
        });
    }
    record.check()?;
    record
        .vm_config()?
        .check()
        .map_err(super::error_with_cause)?;
    pretty_serde(&record, DESCRIPTION)
}

/// Reads the configuration at `path`, which must be an object of one of the
/// [`CONFIG_FORMATS`], as [`read_object`] reads it, and fails as it does; a configuration of
/// another format, such as an older one, also says to deprovision the sandbox and provision it
/// again.
pub(super) fn read_config(path: &Path) -> Result<Object> {
    read_object(path, DESCRIPTION, "format", &CONFIG_FORMATS).map_err(|error| {
        match (error.code(), error.message()) {
            (Some(ErrorCode::FormatUnsupported), Some(message)) => Exit::error(
                ErrorCode::FormatUnsupported,
                format!("{message}; deprovision the sandbox and provision it again"),
            ),
            _ => error,
        }
    })
}

/// The sole configuration form, shared by provision's writer and start's reader.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    /// The format, which [`read_config`] checked.
    format: u64,
    image: Image,
    upper: Upper,
    /// The workload's hostname.
    hostname: String,
    /// The workload's UID.
    workload_uid: u32,
    /// The workload's GID.
    workload_gid: u32,
    /// The hypervisor that OpenVMM uses.
    hypervisor: String,
    /// The CPU profile that OpenVMM presents to the guest, as `--cpu-profile` gave it, absent for
    /// OpenVMM's default, `auto`, with which a restore takes its snapshot's profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpu_profile: Option<String>,
    /// The processors with which a cold start boots, 1, 2, 4, or 8, as `--processors` gave them,
    /// absent for 1; a restore boots those that its snapshot had online instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    processors: Option<u32>,
    /// The guest RAM in MiB, from 1 to [`MAX_MEMORY_MIB`].
    memory_mib: u64,
    /// The user's kernel command line.
    cmdline: String,
    #[serde(deserialize_with = "Option::deserialize")]
    export: Option<ExportPlan>,
    /// The pins of the export, which a record holds exactly when it holds an export.
    #[serde(deserialize_with = "Option::deserialize")]
    export_pins: Option<Pins>,
    distro_binding: DistroBinding,
    #[serde(deserialize_with = "Option::deserialize")]
    scratch_binding: Option<ScratchBinding>,
    #[serde(deserialize_with = "Option::deserialize")]
    network: Option<NetworkRecord>,
    /// The immutable named snapshot that supplies a restored sandbox's view, absent for a cold
    /// launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_snapshot: Option<SnapshotName>,
    /// The store of the snapshot of a restored sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_store: Option<String>,
    /// The platform argv or captured workload identity, never an empty-argv sentinel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_mode: Option<SourceMode>,
    /// The opt-in and immutable captured settings, absent for ordinary sandboxes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workload: Option<WorkloadConfig>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkloadConfig {
    pub(super) tier: SnapshotTier,
    pub(super) generation_id: StorageGenerationId,
    pub(super) projection: WorkloadProjection,
}

impl Config {
    /// Projects a workload key into a persistent, activation-free sandbox configuration.
    pub(super) fn restored_workload(
        snapshot: &Snapshot,
        source: &Source,
        hypervisor: &str,
    ) -> Result<Self> {
        source.check_snapshot(snapshot)?;
        Self::restored_workload_key(snapshot.key(), snapshot.nic(), source, hypervisor)
    }

    /// Imports exactly the consumed artifact, not the current holder of its former name.
    #[cfg(target_os = "linux")]
    pub(super) fn restored_instance(
        snapshot: &crate::host::snapshot::StoredSnapshot,
        source: &Source,
        hypervisor: &str,
    ) -> Result<Self> {
        if !matches!(source.mode, SourceMode::Instance { artifact_id, .. }
            if snapshot.key().tier() == SnapshotTier::InstanceCheckpoint
                && snapshot.key().workload().is_some_and(|w| w.artifact_id == artifact_id))
        {
            return Err(malformed());
        }
        Self::restored_workload_key(snapshot.key(), snapshot.nic(), source, hypervisor)
    }

    fn restored_workload_key(
        key: &crate::host::snapshot::SnapshotKey,
        nic: Option<crate::host::config::NicConfig>,
        source: &Source,
        hypervisor: &str,
    ) -> Result<Self> {
        let workload = key.workload().ok_or_else(malformed)?;
        let projection = &workload.projection;
        let distro = RecordedDistro::from_snapshot(&projection.lower)?;
        let record = Self {
            format: CONFIG_FORMAT,
            image: distro.image,
            upper: match projection.root.upper {
                WorkloadUpper::Ram { max_memory_percent } => Upper::Ram { max_memory_percent },
                WorkloadUpper::Scratch { journal, .. } => Upper::PairedSnapshot { journal },
            },
            hostname: String::from_utf8(projection.hostname.clone()).map_err(|_| malformed())?,
            workload_uid: projection.uid,
            workload_gid: projection.gid,
            hypervisor: hypervisor.to_owned(),
            cpu_profile: None,
            processors: Some(match key.boot_processors() {
                0 => key.processors(),
                online => online,
            }),
            memory_mib: key.memory() / MIB,
            cmdline: String::new(),
            export: None,
            export_pins: None,
            distro_binding: distro.binding,
            scratch_binding: None,
            network: match (&projection.network, nic) {
                (Some(policy), Some(nic)) => Some(NetworkRecord::captured(policy, nic)),
                (None, None) => None,
                _ => return Err(malformed()),
            },
            source_snapshot: Some(source.snapshot.clone()),
            source_store: Some(path_string(&source.store)?),
            source_mode: Some(source.mode.clone()),
            workload: Some(WorkloadConfig {
                tier: workload.tier,
                generation_id: workload.generation_id,
                projection: projection.clone(),
            }),
        };
        record.check()?;
        let vm = match &source.mode {
            SourceMode::Instance {
                artifact_id,
                transfer_id,
            } => record.owned_vm_config(*artifact_id, *transfer_id)?,
            _ => record.vm_config()?,
        };
        vm.check().map_err(super::error_with_cause)?;
        Ok(record)
    }

    pub(super) fn serialize(&self) -> Result<String> {
        pretty_serde(self, DESCRIPTION)
    }

    /// Returns the [`Source`] of a restored sandbox, or `None` for one that boots cold.
    ///
    /// A configuration that records only part of a source, a store that is not absolute, or an
    /// empty workload fails as `sandbox configuration is malformed`.
    pub(super) fn source(&self) -> Result<Option<Source>> {
        match (&self.source_snapshot, &self.source_store, &self.source_mode) {
            (None, None, None) => Ok(None),
            (Some(snapshot), Some(store), Some(mode))
                if Path::new(store).is_absolute()
                    && !matches!(mode, SourceMode::Platform { workload } if workload.is_empty()) =>
            {
                Ok(Some(Source {
                    snapshot: snapshot.clone(),
                    store: PathBuf::from(store),
                    mode: mode.clone(),
                }))
            }
            _ => Err(malformed()),
        }
    }

    /// Returns the fields of `object`, a configuration that [`read_config`] read, which fails as
    /// `sandbox configuration is malformed` without a field that it requires, with a value of
    /// another type, with a network that its record cannot build again, or with an export without
    /// its pins or pins without an export. A configuration without the field of a binding, of the
    /// network, of the export, or of the export's pins, such as one that `nvx` wrote before it
    /// recorded the pins beside the export, fails as `sandbox configuration has no ...`, with the
    /// advice to deprovision the sandbox and provision it again.
    ///
    /// Guest RAM that is a number, but not an integer from 1 to [`MAX_MEMORY_MIB`], the range of
    /// `--memory-mib`, fails as `sandbox configuration records N MiB of guest RAM`, which names
    /// that range and adds `deprovision the sandbox and provision it again`. `nvx.py` and earlier
    /// releases of `nvx` recorded any integer that `--memory-mib` gave, such as 0, -1, or 2^44,
    /// which OpenVMM refuses at every start. `provision` now refuses it, so such a sandbox is
    /// provisioned again rather than migrated.
    pub(super) fn new(object: Object) -> Result<Self> {
        for (name, description) in [
            ("distro_binding", "distro binding"),
            ("scratch_binding", "scratch binding"),
            ("network", "network policy"),
            ("export", "export plan"),
            ("export_pins", "export pins"),
        ] {
            if !object.contains_key(name) {
                return Err(Exit::error(
                    ErrorCode::FormatUnsupported,
                    format!(
                        "sandbox configuration has no {description}; deprovision the sandbox \
                         and provision it again"
                    ),
                ));
            }
        }
        if let Some(Value::Number(memory)) = object.get("memory_mib")
            && !memory
                .as_u64()
                .is_some_and(|memory| (1..=MAX_MEMORY_MIB).contains(&memory))
        {
            return Err(Exit::error(
                ErrorCode::FormatUnsupported,
                format!(
                    "sandbox configuration records {memory} MiB of guest RAM, not an integer \
                     between 1 and {MAX_MEMORY_MIB}; deprovision the sandbox and provision it \
                     again"
                ),
            ));
        }

        let config: Self =
            serde_json::from_value(Value::Object(object)).map_err(|_| malformed())?;
        // The network is checked as it is read, as the old plan's network was.
        if let Some(network) = &config.network {
            network.config()?;
        }
        if config.export.is_some() != config.export_pins.is_some() {
            return Err(malformed());
        }
        Ok(config)
    }

    /// Returns the hypervisor that OpenVMM uses.
    pub(super) fn hypervisor(&self) -> &str {
        &self.hypervisor
    }

    /// Returns the CPU profile that OpenVMM presents to the guest, or `None` for OpenVMM's
    /// default, `auto`, with which a restore takes its snapshot's profile.
    pub(super) fn cpu_profile(&self) -> Option<&str> {
        self.cpu_profile.as_deref()
    }

    /// Returns the user's kernel command line.
    pub(super) fn cmdline(&self) -> &str {
        &self.cmdline
    }

    /// Checks the recorded image, upper, workload and export at each start, as the plan of the
    /// sandbox profile checked them: a RAM upper's cap from 1 to 90 percent, or the configuration
    /// is malformed; the image's identity, a UUID in its canonical text; the workload, as
    /// [`check_workload`] checks it with the default entrypoint; the export plan and its pins, for
    /// the container root; and the images and the export plan with its pins, as [`check_images`]
    /// checks them, before [`vm_config`](Self::vm_config) passes the plan to the VM. A recorded CPU
    /// profile that `--cpu-profile` refuses, or a recorded processor count other than 1, 2, 4, or
    /// 8, which `--processors` refuses, makes the configuration malformed too.
    pub(super) fn check(&self) -> Result {
        let resumed = self.source()?.is_some_and(|source| {
            matches!(
                source.mode,
                SourceMode::Workload { .. } | SourceMode::Instance { .. },
            )
        });
        if !resumed && matches!(self.upper, Upper::PairedSnapshot { .. })
            || resumed && matches!(self.upper, Upper::Scratch { .. })
            || resumed
                && (self.workload.is_none()
                    || !self.cmdline.is_empty()
                    || self.cpu_profile.is_some()
                    || self.export.is_some())
        {
            return Err(malformed());
        }
        if let Some(workload) = &self.workload {
            workload
                .projection
                .check_tier(workload.tier)
                .map_err(super::error_with_cause)?;
            if workload.projection
                != self.workload_projection(&workload.projection.hook, workload.tier)?
                || self
                    .source()?
                    .as_ref()
                    .is_some_and(|source| match source.mode {
                        SourceMode::Platform { .. } => true,
                        SourceMode::Workload { .. } => workload.tier != SnapshotTier::WorkloadStart,
                        SourceMode::Instance { .. } => {
                            workload.tier != SnapshotTier::InstanceCheckpoint
                        }
                    })
            {
                return Err(malformed());
            }
        }
        if let Upper::Ram { max_memory_percent } = &self.upper
            && !RAM_UPPER_CAPS.contains(max_memory_percent)
        {
            return Err(malformed());
        }
        if self
            .cpu_profile
            .as_deref()
            .is_some_and(|profile| cpu_profile::request_problem(profile).is_some())
        {
            return Err(malformed());
        }
        if self
            .processors
            .is_some_and(|processors| !PROCESSOR_COUNTS.contains(&processors))
        {
            return Err(malformed());
        }
        let (distro, identity) = (self.distro(), self.workload_identity());
        if Uuid::parse(distro.uuid()).is_none() {
            let message = format!(
                "{} layer UUID is invalid: {:?}",
                distro.role(),
                distro.uuid()
            );
            return Err(Exit::error(ErrorCode::Unsupported, message));
        }
        check_workload(DEFAULT_ENTRYPOINT, &[], &self.hostname, identity)?;
        let export = self.planned_export();
        if let Some(export) = &export {
            export.check(ReservedTargets::CONTAINER_ROOT)?;
        }
        check_images(&distro, self.scratch().as_deref(), export.as_ref())
    }

    /// Returns the recorded image, as the distro layer that `start` checks.
    pub(super) fn distro(&self) -> SandboxLayer {
        self.image.layer()
    }

    /// Returns the recorded scratch image, spelled with its components alone, or `None` for an
    /// upper in RAM.
    pub(super) fn scratch(&self) -> Option<PathBuf> {
        match &self.upper {
            Upper::Scratch { path } => Some(paths::normalized(Path::new(path))),
            Upper::Ram { .. } | Upper::PairedSnapshot { .. } => None,
        }
    }

    /// Returns the workload's UID and GID.
    pub(super) fn workload_identity(&self) -> (u32, u32) {
        (self.workload_uid, self.workload_gid)
    }

    /// Returns the export plan of the shares, if any.
    pub(super) fn export(&self) -> Option<&ExportPlan> {
        self.export.as_ref()
    }

    /// Returns the export plan of the shares with its pins, if any.
    fn planned_export(&self) -> Option<PlannedExport> {
        Some(PlannedExport {
            description: self.export.clone()?,
            pins: self.export_pins.clone()?,
        })
    }

    /// The binding that start checks against the recorded image.
    pub(super) fn distro_binding(&self) -> &DistroBinding {
        &self.distro_binding
    }

    pub(super) fn workload(&self) -> Option<&WorkloadConfig> {
        self.workload.as_ref()
    }

    fn workload_projection(&self, hook: &str, tier: SnapshotTier) -> Result<WorkloadProjection> {
        if self.export.is_some() {
            return Err(Exit::error(
                ErrorCode::Unsupported,
                "workload snapshots do not support host shares",
            ));
        }
        let network = self
            .network
            .as_ref()
            .map(|network| {
                CapturedNetworkPolicy::from_policy(&network.config()?.policy)
                    .map_err(super::error_with_cause)
            })
            .transpose()?;
        Ok(WorkloadProjection {
            lower: self
                .distro_binding
                .snapshot_record(&self.distro())
                .map_err(super::error_with_cause)?,
            root: WorkloadRoot {
                upper: match self.upper {
                    Upper::Ram { max_memory_percent } => WorkloadUpper::Ram { max_memory_percent },
                    Upper::Scratch { .. } => WorkloadUpper::Scratch {
                        journal: true,
                        restore_mode: if tier == SnapshotTier::InstanceCheckpoint {
                            ScratchRestoreMode::DirectClaimed
                        } else {
                            ScratchRestoreMode::PrivateCopy
                        },
                    },
                    Upper::PairedSnapshot { journal } => WorkloadUpper::Scratch {
                        journal,
                        restore_mode: match self.workload_root().map(|root| root.upper) {
                            Some(WorkloadUpper::Scratch { restore_mode, .. }) => restore_mode,
                            _ => return Err(malformed()),
                        },
                    },
                },
                trust_lowers: self.workload_root().is_none_or(|root| root.trust_lowers),
                gpt_first_partition_bound: self
                    .workload_root()
                    .and_then(|root| root.gpt_first_partition_bound),
            },
            hostname: self.hostname.as_bytes().to_vec(),
            uid: self.workload_uid,
            gid: self.workload_gid,
            workload_snapshots: true,
            hook: hook.to_owned(),
            network,
        })
    }

    /// Reads the binding of the scratch image that the configuration records, which `start`
    /// checks and claims, or `None` for an upper in RAM, whose configuration records `null`.
    ///
    /// A configuration of an upper on scratch without one, as earlier releases of `nvx` wrote,
    /// fails as `sandbox configuration has no scratch binding`, and one that is not of the
    /// binding's serde form as `sandbox configuration is malformed`, as
    /// [`distro_binding`](Self::distro_binding) fails, and so does a configuration of an upper in
    /// RAM that records anything but `null`.
    pub(super) fn scratch_binding(&self) -> Result<Option<ScratchBinding>> {
        match (&self.upper, &self.scratch_binding) {
            (Upper::Scratch { .. }, Some(binding)) => Ok(Some(binding.clone())),
            (Upper::Ram { .. } | Upper::PairedSnapshot { .. }, None) => Ok(None),
            _ => Err(malformed()),
        }
    }

    /// The shared projection checked at provision and consumed unchanged at start.
    pub(super) fn vm_config(&self) -> Result<VmConfig> {
        if let Some(source) = self.source()? {
            source.require_clone()?;
        }
        let resumed = self.source()?.is_some_and(|source| source.is_workload());
        self.vm_config_with(resumed)
    }

    /// Only transaction-bound internal preparation may lower a consuming configuration.
    pub(super) fn owned_vm_config(
        &self,
        artifact: WorkloadArtifactId,
        transaction: StorageGenerationId,
    ) -> Result<VmConfig> {
        if !self.source()?.is_some_and(|source| {
            source.mode
                == (SourceMode::Instance {
                    artifact_id: artifact,
                    transfer_id: transaction,
                })
        }) {
            return Err(malformed());
        }
        self.vm_config_with(true)
    }

    fn vm_config_with(&self, resumed: bool) -> Result<VmConfig> {
        let identity = Some(Uuid::parse(&self.image.identity).ok_or_else(malformed)?);
        let format = match self.image.format {
            DistroFormat::Erofs => RootImage::erofs(identity),
            DistroFormat::Gpt => RootImage::gpt(identity),
        };
        let upper = match &self.upper {
            Upper::Scratch { path } => UpperConfig::Scratch {
                path: PathBuf::from(path),
                journal: Journal::Allowed,
            },
            Upper::Ram { max_memory_percent } => UpperConfig::Ram {
                max_memory_percent: *max_memory_percent,
            },
            Upper::PairedSnapshot { journal } => UpperConfig::PairedSnapshot {
                journal: if *journal {
                    Journal::Allowed
                } else {
                    Journal::Forbidden
                },
            },
        };
        let (uid, gid) = self.workload_identity();
        let mut command_line = format!("nvx_sandbox=1 nvx_mode=managed nvx_identity={uid}:{gid}");
        if let Some(workload) = &self.workload {
            for token in (WorkloadSnapshotConfig {
                enabled: true,
                hook: Some(workload.projection.hook.clone()),
            })
            .tokens()
            .map_err(|error| Exit::error(ErrorCode::Unsupported, error.into_message()))?
            {
                command_line.push(' ');
                command_line.push_str(&token);
            }
        }
        if !self.cmdline.is_empty() {
            command_line.push(' ');
            command_line.push_str(&self.cmdline);
        }
        let network = self
            .network
            .as_ref()
            .map(NetworkRecord::config)
            .transpose()?;
        let capture = self
            .workload
            .as_ref()
            .filter(|_| !resumed)
            .map(|workload| -> Result<_> {
                let lower = workload
                    .projection
                    .lower
                    .check()
                    .map_err(super::error_with_cause)?;
                let image = crate::host::sandbox::block_geometry(
                    &lower,
                    Path::new(&self.image.path),
                    "bound lower",
                )
                .map_err(super::error_with_cause)?;
                let scratch = self
                    .scratch()
                    .map(|path| {
                        let file = crate::host::seal::open_read(&path)
                            .map_err(|error| io_error(ErrorCode::Io, &error, &path))?;
                        crate::host::sandbox::block_geometry(&file, &path, "live scratch")
                            .map_err(super::error_with_cause)
                    })
                    .transpose()?;
                let processors = u64::from(self.processors.unwrap_or(1));
                Ok(CaptureConfig {
                    disks: DiskCapture::Live {
                        tier: workload.tier,
                        image,
                        scratch,
                        generation_id: workload.generation_id,
                        artifact_id: WorkloadArtifactId::random()
                            .map_err(super::error_with_cause)?,
                        workload: Box::new(workload.projection.clone()),
                    },
                    processors: Capacity {
                        boot: processors,
                        capacity: processors,
                    },
                    memory: Capacity {
                        boot: self.memory_mib,
                        capacity: self.memory_mib,
                    },
                    invariants: Invariants::new(),
                })
            })
            .transpose()?;
        Ok(VmConfig {
            processors: self.processors.unwrap_or(1),
            memory_mib: self.memory_mib,
            root: RootConfig::Layered(LayeredRoot {
                image: PathBuf::from(&self.image.path),
                format,
                gpt_first_partition_bound: self
                    .workload_root()
                    .and_then(|root| root.gpt_first_partition_bound),
                upper,
                overlay: if self.workload_root().is_none_or(|root| root.trust_lowers) {
                    OverlayMode::TrustedLowers
                } else {
                    OverlayMode::UntrustedLowers
                },
            }),
            view: View {
                hostname: self.hostname.as_bytes().to_vec(),
                // As the sandbox agent did, nvx-init gives the workload a machine ID of the VM's
                // own.
                machine_id: MachineIdMode::Generated,
            },
            network,
            filesystem: self.export.clone().map(Into::into),
            console: ConsoleAttachment::Disconnected,
            boot: (!resumed).then_some(Boot {
                command_line,
                memory_capacity_mib: None,
                capture,
            }),
        })
    }

    fn workload_root(&self) -> Option<&WorkloadRoot> {
        self.source_mode.as_ref().filter(|mode| {
            matches!(
                mode,
                SourceMode::Workload { .. } | SourceMode::Instance { .. }
            )
        })?;
        Some(&self.workload.as_ref()?.projection.root)
    }
}

/// Returns the error of a configuration that is not of the form that this build reads.
fn malformed() -> Exit {
    Exit::error(ErrorCode::Io, "sandbox configuration is malformed")
}
