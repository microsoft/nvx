//! Tier, policy and storage values shared by configuration, capture and restore.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use crate::hex::{parse_hex, write_hex};
use crate::{Error, Result};

use super::BlockGeometry;

/// The captured configuration's scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SnapshotTier {
    /// An unbound platform template.
    Platform,
    /// A reusable, repaired workload clone point.
    WorkloadStart,
    /// A single continuation, which NVX does not restore.
    InstanceCheckpoint,
}

impl SnapshotTier {
    /// Returns the fixed restore policy of a rooted workload family.
    pub(in crate::host) const fn workload_policy(self) -> Option<RestorePolicy> {
        match self {
            Self::Platform => None,
            Self::WorkloadStart => Some(RestorePolicy::Clone),
            Self::InstanceCheckpoint => Some(RestorePolicy::Resume),
        }
    }

    /// Keeps instance artifacts out of every clone-only preparation path.
    pub(in crate::host) fn require_clone(self) -> Result<()> {
        if self == Self::InstanceCheckpoint {
            return Err(Error::unsupported(
                "instance-checkpoint snapshots require store-level claim transfer; \
                 managed consumption is not available",
            ));
        }
        Ok(())
    }

    /// Returns OpenVMM's spelling of the tier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Platform => "platform",
            Self::WorkloadStart => "workload-start",
            Self::InstanceCheckpoint => "instance-checkpoint",
        }
    }

    /// Parses OpenVMM's spelling.
    pub(in crate::host) fn parse(text: &str) -> Option<Self> {
        match text {
            "platform" => Some(Self::Platform),
            "workload-start" => Some(Self::WorkloadStart),
            "instance-checkpoint" => Some(Self::InstanceCheckpoint),
            _ => None,
        }
    }

    /// Reads the canonical tier token, or the unchanged platform layout when absent.
    pub(in crate::host) fn command_line(command_line: &str) -> Result<Self, String> {
        let tokens: Vec<_> = command_line
            .split_ascii_whitespace()
            .filter(|token| {
                token
                    .split('=')
                    .next()
                    .is_some_and(|name| name.replace('-', "_") == "nvx_snapshot_tier")
            })
            .collect();
        if tokens.is_empty() {
            return Ok(Self::Platform);
        }
        let [token] = tokens.as_slice() else {
            return Err("requires exactly one canonical nvx_snapshot_tier token".to_owned());
        };
        token
            .strip_prefix("nvx_snapshot_tier=")
            .and_then(Self::parse)
            .ok_or_else(|| "has a noncanonical nvx_snapshot_tier token".to_owned())
    }
}

/// Whether restoration creates a clone or resumes one continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RestorePolicy {
    /// Restore independent clones.
    Clone,
    /// Resume once, with store-level claim transfer.
    Resume,
}

impl RestorePolicy {
    /// Returns OpenVMM's spelling of the policy.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clone => "clone",
            Self::Resume => "resume",
        }
    }
}

/// A nonzero, random storage generation, independent of artifact and time-ABI identities.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct StorageGenerationId([u8; 16]);

impl StorageGenerationId {
    /// Checks a generation's bytes, refusing zero.
    pub fn from_bytes(bytes: [u8; 16]) -> Result<Self> {
        if bytes == [0; 16] {
            return Err(Error::unsupported("a storage generation must be nonzero"));
        }
        Ok(Self(bytes))
    }

    /// Draws a fresh generation from the host's random-number generator.
    pub fn random() -> Result<Self> {
        loop {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).map_err(|error| {
                Error::io("cannot draw a storage generation").with_source(error)
            })?;
            if bytes != [0; 16] {
                return Ok(Self(bytes));
            }
        }
    }

    /// Returns the generation's bytes.
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl fmt::Display for StorageGenerationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(formatter, &self.0)
    }
}

impl std::str::FromStr for StorageGenerationId {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let bytes = parse_hex(text).ok_or_else(|| {
            Error::unsupported("a storage generation needs 32 hexadecimal digits")
        })?;
        Self::from_bytes(bytes)
    }
}

impl<'de> Deserialize<'de> for StorageGenerationId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::from_bytes(<[u8; 16]>::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

/// How OpenVMM attaches a snapshot's paired scratch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScratchRestoreMode {
    /// Copy allocated data into a private file.
    PrivateCopy,
    /// Require a filesystem copy-on-write clone; never fall back to copying.
    CopyOnWrite,
    /// Claim and attach the real single-use instance artifact.
    DirectClaimed,
}

impl ScratchRestoreMode {
    /// Returns OpenVMM's spelling of the mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PrivateCopy => "private-copy",
            Self::CopyOnWrite => "copy-on-write",
            Self::DirectClaimed => "direct-claimed",
        }
    }
}

/// The strict block contract of a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SnapshotDisks {
    /// Unbound platform blocks, replaced by each clone.
    Fresh {
        /// The read-only placeholder.
        distro: BlockGeometry,
        /// The dormant scratch.
        scratch: BlockGeometry,
    },
    /// A bound lower with its upper entirely in captured RAM.
    RamUpper {
        /// The exact read-only lower.
        distro: BlockGeometry,
        /// Its storage generation.
        generation: StorageGenerationId,
    },
    /// A bound lower and paired scratch, private for clones or claimed by one instance.
    Paired {
        /// The exact read-only lower.
        distro: BlockGeometry,
        /// The exact paired scratch.
        scratch: BlockGeometry,
        /// The shared storage generation.
        generation: StorageGenerationId,
        /// The required scratch attachment ownership.
        restore_mode: ScratchRestoreMode,
    },
}

impl SnapshotDisks {
    /// Returns the lower's geometry.
    pub const fn distro(self) -> BlockGeometry {
        match self {
            Self::Fresh { distro, .. }
            | Self::RamUpper { distro, .. }
            | Self::Paired { distro, .. } => distro,
        }
    }

    /// Returns the scratch geometry, absent for a RAM upper.
    pub const fn scratch(self) -> Option<BlockGeometry> {
        match self {
            Self::Fresh { scratch, .. } | Self::Paired { scratch, .. } => Some(scratch),
            Self::RamUpper { .. } => None,
        }
    }

    /// Returns the storage generation, absent for a platform template.
    pub const fn generation(self) -> Option<StorageGenerationId> {
        match self {
            Self::Fresh { .. } => None,
            Self::RamUpper { generation, .. } | Self::Paired { generation, .. } => Some(generation),
        }
    }
}
