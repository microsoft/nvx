//! Authoritative, bounded workload metadata, independent of the command-line interface.

use std::fmt;
use std::fs::File;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::host::artifacts::DISTRO_MANIFEST_SUFFIX;
use crate::host::config::{LayeredRoot, UpperConfig};
use crate::host::network::{
    Access, EgressRule, HostLoopback, MAX_RULES, NetworkPolicy, NetworkProxy, ProxyScheme,
};
use crate::host::seal::{self, FileKind, FileSeal, SealScheme};
use crate::protocol::root::{ImageFormat, Journal, OverlayMode, RootImage, RootLayout, RootUpper};
use crate::protocol::view::{self, MachineIdMode};
use crate::protocol::workload_snapshot::WorkloadSnapshotConfig;
use crate::uuid::Uuid;
use crate::{Error, Result};

use super::snapshot::{RestorePolicy, ScratchRestoreMode, SnapshotTier, StorageGenerationId};

#[cfg(test)]
mod tests;

/// Longest persisted resolved lower path, in UTF-8 bytes.
pub(in crate::host) const MAX_PATH_LEN: usize = 4096;
pub use crate::protocol::workload_snapshot::MAX_WORKLOAD_HOOK_LEN;
/// Longest canonical native egress rule.
pub(in crate::host) const MAX_RULE_LEN: usize = 128;

/// A random artifact identity, not a content digest or storage generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WorkloadArtifactId(StorageGenerationId);

impl WorkloadArtifactId {
    /// Checks the identity's bytes, refusing zero.
    pub fn from_bytes(bytes: [u8; 16]) -> Result<Self> {
        StorageGenerationId::from_bytes(bytes).map(Self)
    }

    /// Draws an independent artifact identity from the host's random-number generator.
    pub fn random() -> Result<Self> {
        StorageGenerationId::random().map(Self)
    }

    /// Returns the identity's bytes.
    pub const fn as_bytes(&self) -> &[u8; 16] {
        self.0.as_bytes()
    }
}

impl fmt::Display for WorkloadArtifactId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::str::FromStr for WorkloadArtifactId {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        text.parse().map(Self)
    }
}

/// The format of a captured lower binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BindingFormat {
    /// An EROFS filesystem.
    Erofs,
    /// A GPT disk.
    Gpt,
}

/// Plain data from explicit lower verification, recorded before capture.
///
/// The CLI converts this to and from its distro binding. Neither this record nor its checks
/// hash a file. Seals detect accidental changes; callers keep the lower and its metadata private
/// and immutable, including throughout preparation and launch.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DistroBindingRecord {
    /// The binding format, currently 1.
    pub version: u32,
    /// The image format.
    pub format: BindingFormat,
    /// The canonical UUID of the filesystem or GPT disk.
    pub identity: String,
    /// The resolved image path.
    pub path: PathBuf,
    /// The image's metadata seal.
    pub image: FileSeal,
    /// Its manifest's seal, or the recorded absence of a manifest.
    #[serde(deserialize_with = "Option::deserialize")]
    pub manifest: Option<FileSeal>,
    /// The revision of the distro policy that verified the lower.
    pub policy_revision: u32,
    /// Whether that policy accepted the lower.
    pub policy_accepted: bool,
}

impl DistroBindingRecord {
    /// Returns the checked format and UUID that the guest expects.
    pub fn root_image(&self) -> Result<RootImage> {
        let identity = Uuid::parse(&self.identity)
            .ok_or_else(|| Error::unsupported("a lower binding requires a canonical UUID"))?;
        Ok(RootImage {
            format: match self.format {
                BindingFormat::Erofs => ImageFormat::Erofs,
                BindingFormat::Gpt => ImageFormat::Gpt,
            },
            identity: Some(identity),
        })
    }

    /// Checks the record's fields without opening a path.
    pub fn validate(&self) -> Result<()> {
        self.root_image()?;
        let path = self
            .path
            .to_str()
            .ok_or_else(|| Error::unsupported("a lower binding path must be UTF-8"))?;
        if self.version != 1
            || self.policy_revision == 0
            || !self.policy_accepted
            || !(self.path.is_absolute()
                || path.starts_with('/')
                || (path.as_bytes().get(1..3) == Some(b":\\")
                    && path.as_bytes()[0].is_ascii_alphabetic()))
            || path.len() > MAX_PATH_LEN
            || path.contains('\0')
        {
            return Err(Error::unsupported("the captured lower binding is invalid"));
        }
        for seal in std::iter::once(&self.image).chain(self.manifest.as_ref()) {
            if seal.version != 1
                || seal.kind != FileKind::Regular
                || seal.length == 0
                || seal.modified.nanoseconds >= 1_000_000_000
                || seal
                    .changed
                    .is_some_and(|time| time.nanoseconds >= 1_000_000_000)
                || (seal.scheme == SealScheme::Linux) != seal.changed.is_some()
            {
                return Err(Error::unsupported(
                    "the captured lower binding has an invalid seal",
                ));
            }
        }
        Ok(())
    }

    /// Checks the image and manifest from metadata alone, returning the same opened image.
    ///
    /// Never reads, maps, hashes, or re-verifies either file, and never replaces the binding.
    /// The caller retains the returned file while preparing and launching its VM.
    pub fn check(&self) -> Result<File> {
        self.validate()?;
        let check = |file: &File, expected: &FileSeal| -> Result<()> {
            let found = FileSeal::of(file).map_err(|error| {
                Error::io("cannot seal a captured lower binding").with_source(error)
            })?;
            if &found != expected {
                return Err(Error::unavailable("the captured lower binding is stale"));
            }
            Ok(())
        };
        let file = seal::open_guarded(&self.path).map_err(|error| {
            Error::io(format!(
                "cannot open captured lower {}",
                self.path.display()
            ))
            .with_source(error)
        })?;
        check(&file, &self.image)?;
        let mut name = self.path.as_os_str().to_os_string();
        name.push(DISTRO_MANIFEST_SUFFIX);
        let path = PathBuf::from(name);
        match (self.manifest.as_ref(), seal::open_guarded(&path)) {
            (Some(expected), Ok(file)) => check(&file, expected)?,
            (None, Err(error))
                if error.kind() == io::ErrorKind::NotFound
                    || crate::host::platform::name_too_long(&path, &error) => {}
            (_, Err(error)) if error.kind() != io::ErrorKind::NotFound => {
                return Err(
                    Error::io("cannot check the captured lower manifest").with_source(error)
                );
            }
            _ => {
                return Err(Error::unavailable(
                    "the captured lower manifest binding is stale",
                ));
            }
        }
        Ok(file)
    }
}

/// A captured proxy-only endpoint, resolved independently of a policy file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedProxy {
    /// The host loopback TCP port relayed through the guest gateway.
    pub port: u16,
    /// The optional URL scheme, `http` or `https`.
    #[serde(deserialize_with = "Option::deserialize")]
    pub scheme: Option<String>,
}

/// The loopback modes that a captured egress-only policy permits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CapturedHostLoopback {
    /// Deny access between the guest and host loopback.
    Deny,
    /// Permit guest-to-host-loopback egress without publishing guest listeners.
    Outbound,
}

/// The resolved original egress policy; restore never consults a mutable policy file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedNetworkPolicy {
    /// Whether unmatched egress is allowed.
    pub allow_egress: bool,
    /// The original loopback posture, including the default outbound-only mode.
    pub host_loopback: CapturedHostLoopback,
    /// Canonical native allow rules, in lowering order.
    pub allow: Vec<String>,
    /// Canonical native deny rules, in lowering order.
    pub deny: Vec<String>,
    /// The optional proxy-only endpoint.
    #[serde(deserialize_with = "Option::deserialize")]
    pub proxy: Option<CapturedProxy>,
}

impl CapturedNetworkPolicy {
    /// Projects a checked egress-only policy, refusing ingress, bidirectional loopback and forwards.
    pub fn from_policy(policy: &NetworkPolicy) -> Result<Self> {
        if policy.ingress != Access::Deny
            || policy.host_loopback == HostLoopback::Allow
            || !policy.host_loopback_forwards.is_empty()
        {
            return Err(Error::unsupported(
                "workload snapshots require egress-only networking",
            ));
        }
        let rules = policy.native_egress_rules()?;
        let captured = Self {
            allow_egress: policy.egress == Access::Allow,
            host_loopback: match policy.host_loopback {
                HostLoopback::Deny => CapturedHostLoopback::Deny,
                HostLoopback::Outbound => CapturedHostLoopback::Outbound,
                HostLoopback::Allow => unreachable!("bidirectional loopback was refused"),
            },
            allow: rules.allow,
            deny: rules.deny,
            proxy: policy.proxy.map(|proxy| CapturedProxy {
                port: proxy.port,
                scheme: proxy.scheme.map(|scheme| scheme.as_str().to_owned()),
            }),
        };
        captured.policy()?;
        Ok(captured)
    }

    /// Reconstructs and validates the exact resolved policy, without reading a policy file.
    pub fn policy(&self) -> Result<NetworkPolicy> {
        let mut policy = NetworkPolicy::new(if self.allow_egress {
            Access::Allow
        } else {
            Access::Deny
        });
        policy.host_loopback = match self.host_loopback {
            CapturedHostLoopback::Deny => HostLoopback::Deny,
            CapturedHostLoopback::Outbound => HostLoopback::Outbound,
        };
        for (rules, allow) in [(&self.allow, true), (&self.deny, false)] {
            if rules.len() > MAX_RULES || rules.iter().any(|rule| rule.len() > MAX_RULE_LEN) {
                return Err(Error::unsupported(
                    "the captured egress rules exceed their bounds",
                ));
            }
            for rule in rules {
                let rule = EgressRule::parse_native(rule)?;
                policy = if allow {
                    policy.with_allow(rule)
                } else {
                    policy.with_deny(rule)
                };
            }
        }
        policy.proxy = self
            .proxy
            .as_ref()
            .map(|proxy| -> Result<NetworkProxy> {
                Ok(NetworkProxy {
                    port: proxy.port,
                    scheme: proxy
                        .scheme
                        .as_deref()
                        .map(ProxyScheme::from_name)
                        .transpose()?,
                })
            })
            .transpose()?;
        let rules = policy.native_egress_rules()?;
        if rules.allow != self.allow || rules.deny != self.deny {
            return Err(Error::unsupported(
                "the captured egress rules are not canonical",
            ));
        }
        // This checks proxy-only constraints as well as native rules.
        crate::host::network::openvmm_arguments(Some(&policy), "10.0.0.2/24")?;
        Ok(policy)
    }
}

/// The captured upper and its immutable restore policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkloadUpper {
    /// The upper is inside captured RAM.
    Ram {
        /// Its cap as a percentage of guest memory.
        max_memory_percent: u8,
    },
    /// OpenVMM privately materializes clone scratch or claims an instance's real artifact.
    Scratch {
        /// Whether the filesystem may have a journal.
        journal: bool,
        /// The required materialization mode.
        restore_mode: ScratchRestoreMode,
    },
}

/// The captured layered root, without a source sandbox's writable scratch path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadRoot {
    /// The upper's shape and policy.
    pub upper: WorkloadUpper,
    /// Whether overlayfs trusts lower xattrs.
    pub trust_lowers: bool,
    /// A GPT first-partition bound, absent for EROFS.
    #[serde(deserialize_with = "Option::deserialize")]
    pub gpt_first_partition_bound: Option<u64>,
}

impl WorkloadRoot {
    /// Builds the root-token contract using the checked lower's identity.
    pub(in crate::host) fn layout(&self, lower: &DistroBindingRecord) -> Result<RootLayout> {
        let (upper, journal, max_memory_percent) = match self.upper {
            WorkloadUpper::Ram { max_memory_percent } => {
                (RootUpper::Ram, None, Some(max_memory_percent))
            }
            WorkloadUpper::Scratch { journal, .. } => (
                RootUpper::Scratch,
                Some(if journal {
                    Journal::Allowed
                } else {
                    Journal::Forbidden
                }),
                None,
            ),
        };
        Ok(RootLayout {
            image: lower.root_image()?,
            upper,
            overlay: Some(if self.trust_lowers {
                OverlayMode::TrustedLowers
            } else {
                OverlayMode::UntrustedLowers
            }),
            journal,
            gpt_first_partition_bound: self.gpt_first_partition_bound,
            max_memory_percent,
        })
    }

    /// Compares the caller's root shape without opening a scratch image.
    pub(in crate::host) fn matches(
        &self,
        lower: &DistroBindingRecord,
        root: &LayeredRoot,
    ) -> Result<bool> {
        let layout = self.layout(lower)?;
        let upper = match (&root.upper, self.upper) {
            (
                UpperConfig::Ram {
                    max_memory_percent: a,
                },
                WorkloadUpper::Ram {
                    max_memory_percent: b,
                },
            ) => *a == b,
            (
                UpperConfig::Scratch { journal, .. },
                WorkloadUpper::Scratch {
                    journal: expected, ..
                },
            ) => (*journal == Journal::Allowed) == expected,
            (
                UpperConfig::PairedSnapshot { journal },
                WorkloadUpper::Scratch {
                    journal: expected, ..
                },
            ) => (*journal == Journal::Allowed) == expected,
            _ => false,
        };
        Ok(upper
            && root.format == layout.image
            && root.overlay
                == layout
                    .overlay
                    .expect("the projection records an overlay mode")
            && root.gpt_first_partition_bound == self.gpt_first_partition_bound)
    }
}

/// Authoritative workload settings captured in a key, not in informational JSON.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadProjection {
    /// The verified lower binding.
    pub lower: DistroBindingRecord,
    /// The root's shape.
    pub root: WorkloadRoot,
    /// The captured hostname, retained by clones.
    pub hostname: Vec<u8>,
    /// The workload's user ID.
    pub uid: u32,
    /// The workload's group ID.
    pub gid: u32,
    /// The required capture opt-in.
    pub workload_snapshots: bool,
    /// The runtime repair command; an empty value starts no process.
    pub hook: String,
    /// The original resolved policy, absent without a NIC.
    #[serde(deserialize_with = "Option::deserialize")]
    pub network: Option<CapturedNetworkPolicy>,
}

impl WorkloadProjection {
    /// Checks the fixed family's scratch ownership, without preparing a restore.
    pub(in crate::host) fn check_tier(&self, tier: SnapshotTier) -> Result<()> {
        self.check()?;
        if tier.workload_policy().is_none() {
            return Err(Error::unsupported(
                "a live capture requires a workload family",
            ));
        }
        if matches!(self.root.upper, WorkloadUpper::Scratch { restore_mode, .. }
            if (tier == SnapshotTier::InstanceCheckpoint)
                != (restore_mode == ScratchRestoreMode::DirectClaimed))
        {
            return Err(Error::unsupported(
                "workload-start requires private scratch; instance-checkpoint requires \
                 direct-claimed scratch",
            ));
        }
        Ok(())
    }

    /// Checks bounded fields and their typed root and policy, without opening host paths.
    pub fn check(&self) -> Result<()> {
        self.lower.validate()?;
        if self.hook.len() > MAX_WORKLOAD_HOOK_LEN {
            return Err(Error::unsupported(format!(
                "the workload snapshot hook is {} UTF-8 bytes; at most {MAX_WORKLOAD_HOOK_LEN} \
                 fit before hex encoding, and the rendered command line may lower that limit",
                self.hook.len()
            )));
        }
        if !self.workload_snapshots
            || !view::is_hostname(&self.hostname)
            || self.hook.contains('\0')
        {
            return Err(Error::unsupported(
                "the captured workload projection is invalid",
            ));
        }
        let tokens = self.root.layout(&self.lower)?.tokens().join(" ");
        RootLayout::parse(tokens.as_bytes())
            .map_err(|error| Error::unsupported(error.to_string()))?;
        if let Some(network) = &self.network {
            network.policy()?;
        }
        Ok(())
    }

    /// Checks the projection against the immutable effective guest command line.
    pub(in crate::host) fn check_command_line(&self, command_line: &str) -> Result<()> {
        self.check()?;
        let layout = RootLayout::parse(command_line.as_bytes())
            .map_err(|error| Error::io(format!("the workload root tokens are invalid: {error}")))?;
        let captured_view = view::parse(command_line.as_bytes())
            .map_err(|error| Error::io(format!("the workload view tokens are invalid: {error}")))?;
        if layout.as_ref() != Some(&self.root.layout(&self.lower)?)
            || captured_view.as_ref().is_none_or(|view| {
                view.hostname != self.hostname || view.machine_id != MachineIdMode::Generated
            })
        {
            return Err(Error::io(
                "the workload projection differs from its captured root or view",
            ));
        }
        let snapshot_tokens = WorkloadSnapshotConfig {
            enabled: self.workload_snapshots,
            hook: Some(self.hook.clone()),
        }
        .tokens()
        .map_err(|error| Error::unsupported(error.to_string()))?;
        for expected in snapshot_tokens
            .into_iter()
            .chain([format!("nvx_identity={}:{}", self.uid, self.gid)])
        {
            let (name, _) = expected
                .split_once('=')
                .expect("a rendered token has a value");
            let tokens: Vec<_> = command_line
                .split_ascii_whitespace()
                .filter(|token| {
                    token
                        .split('=')
                        .next()
                        .is_some_and(|found| found.replace('-', "_") == name)
                })
                .collect();
            if tokens != [expected.as_str()] {
                return Err(Error::io(format!(
                    "the workload projection differs from its {name} token"
                )));
            }
        }
        Ok(())
    }
}

/// The workload section of a version-1 key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadSnapshot {
    /// The workload tier.
    pub tier: SnapshotTier,
    /// Its restore policy.
    pub restore_policy: RestorePolicy,
    /// The bound storage generation.
    pub generation_id: StorageGenerationId,
    /// A separately drawn identity used for publication.
    pub artifact_id: WorkloadArtifactId,
    /// The captured workload's authoritative configuration.
    pub projection: WorkloadProjection,
}
