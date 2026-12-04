//! Canonical workload records appended in place to the version-1 key's disk section.

use std::path::PathBuf;

use crate::host::config::snapshot::{
    RestorePolicy, ScratchRestoreMode, SnapshotTier, StorageGenerationId,
};
use crate::host::config::workload::{
    BindingFormat, CapturedHostLoopback, CapturedNetworkPolicy, CapturedProxy, DistroBindingRecord,
    MAX_PATH_LEN, MAX_RULE_LEN, MAX_WORKLOAD_HOOK_LEN, WorkloadArtifactId, WorkloadProjection,
    WorkloadRoot, WorkloadSnapshot, WorkloadUpper,
};
use crate::host::network::MAX_RULES;
use crate::host::seal::{FileId, FileKind, FileSeal, SealScheme, SealTime};
use crate::host::snapshot::canonical::{CanonicalError, Reader, Writer};
use crate::protocol::view;
use crate::{Error, Result};

/// Converts a checked value's refusal to a canonical decoding error.
fn malformed(error: Error) -> CanonicalError {
    CanonicalError::new(error.message())
}

/// Writes only the workload fields that contribute to compatibility.
pub(in crate::host::snapshot) fn write_header(writer: &mut Writer, workload: &WorkloadSnapshot) {
    writer.text(workload.tier.as_str());
    writer.text(workload.restore_policy.as_str());
}

/// Writes the complete workload section, including its non-compatibility fields.
pub(in crate::host::snapshot) fn write(writer: &mut Writer, workload: &WorkloadSnapshot) {
    write_header(writer, workload);
    writer.fixed(workload.generation_id.as_bytes());
    writer.fixed(workload.artifact_id.as_bytes());
    let projection = &workload.projection;
    let lower = &projection.lower;
    writer.u32(lower.version);
    writer.text(match lower.format {
        BindingFormat::Erofs => "erofs",
        BindingFormat::Gpt => "gpt",
    });
    writer.text(&lower.identity);
    writer.text(lower.path.to_str().expect("a checked lower path is UTF-8"));
    write_seal(writer, &lower.image);
    writer.option(lower.manifest.as_ref(), write_seal);
    writer.u32(lower.policy_revision);
    writer.bool(lower.policy_accepted);
    match projection.root.upper {
        WorkloadUpper::Ram { max_memory_percent } => {
            writer.u8(0);
            writer.u8(max_memory_percent);
        }
        WorkloadUpper::Scratch {
            journal,
            restore_mode,
        } => {
            writer.u8(1);
            writer.bool(journal);
            writer.text(restore_mode.as_str());
        }
    }
    writer.bool(projection.root.trust_lowers);
    writer.option(
        projection.root.gpt_first_partition_bound.as_ref(),
        |writer, bound| writer.u64(*bound),
    );
    writer.bytes(&projection.hostname);
    writer.u32(projection.uid);
    writer.u32(projection.gid);
    writer.bool(projection.workload_snapshots);
    writer.text(&projection.hook);
    writer.option(projection.network.as_ref(), |writer, network| {
        writer.bool(network.allow_egress);
        writer.u8(match network.host_loopback {
            CapturedHostLoopback::Deny => 0,
            CapturedHostLoopback::Outbound => 1,
        });
        writer.list(&network.allow, |writer, rule| writer.text(rule));
        writer.list(&network.deny, |writer, rule| writer.text(rule));
        writer.option(network.proxy.as_ref(), |writer, proxy| {
            writer.u16(proxy.port);
            writer.option(proxy.scheme.as_ref(), |writer, scheme| writer.text(scheme));
        });
    });
}

/// Writes the metadata-only seal in field order, preserving signed timestamp bits.
fn write_seal(writer: &mut Writer, seal: &FileSeal) {
    writer.u32(seal.version);
    writer.text(match seal.scheme {
        SealScheme::Linux => "linux",
        SealScheme::Windows => "windows",
    });
    writer.u64(seal.device);
    writer.fixed(&seal.file_id.0.to_be_bytes());
    writer.text(match seal.kind {
        FileKind::Regular => "regular",
        FileKind::Directory => "directory",
        FileKind::Block => "block",
        FileKind::Character => "character",
        FileKind::Fifo => "fifo",
        FileKind::Socket => "socket",
        FileKind::Other => "other",
    });
    writer.u64(seal.length);
    write_timestamp(writer, &seal.modified);
    writer.option(seal.changed.as_ref(), write_timestamp);
}

/// Writes a seal timestamp, with two's-complement seconds and nanoseconds within that second.
fn write_timestamp(writer: &mut Writer, time: &SealTime) {
    writer.u64(time.seconds as u64);
    writer.u32(time.nanoseconds);
}

/// Reads a seal timestamp.
fn read_timestamp(reader: &mut Reader<'_>) -> Result<SealTime, CanonicalError> {
    Ok(SealTime {
        seconds: reader.u64("the seal timestamp seconds")? as i64,
        nanoseconds: reader.u32("the seal timestamp nanoseconds")?,
    })
}

/// Reads a complete regular-file seal.
fn read_seal(reader: &mut Reader<'_>) -> Result<FileSeal, CanonicalError> {
    let version = reader.u32("the seal version")?;
    let scheme = match reader.text(7, "the seal scheme")? {
        "linux" => SealScheme::Linux,
        "windows" => SealScheme::Windows,
        _ => return Err(CanonicalError::new("the seal scheme is unknown")),
    };
    let device = reader.u64("the seal device")?;
    let file_id = FileId(u128::from_be_bytes(reader.fixed("the seal file identity")?));
    let kind = match reader.text(9, "the seal kind")? {
        "regular" => FileKind::Regular,
        _ => return Err(CanonicalError::new("a lower seal must name a regular file")),
    };
    Ok(FileSeal {
        version,
        scheme,
        device,
        file_id,
        kind,
        length: reader.u64("the sealed length")?,
        modified: read_timestamp(reader)?,
        changed: reader.option("the seal change time", read_timestamp)?,
    })
}

/// Reads a required workload section, chosen by the saved command line, never by a version bump.
pub(in crate::host::snapshot) fn read(
    reader: &mut Reader<'_>,
    expected_tier: SnapshotTier,
) -> Result<WorkloadSnapshot, CanonicalError> {
    let tier = SnapshotTier::parse(reader.text(19, "the workload tier")?)
        .ok_or_else(|| CanonicalError::new("the workload tier is unknown"))?;
    let restore_policy = match (tier, reader.text(6, "the workload restore policy")?) {
        (SnapshotTier::WorkloadStart, "clone") => RestorePolicy::Clone,
        (SnapshotTier::InstanceCheckpoint, "resume") => RestorePolicy::Resume,
        _ => {
            return Err(CanonicalError::new(
                "the workload tier and restore policy disagree",
            ));
        }
    };
    if tier != expected_tier {
        return Err(CanonicalError::new(
            "the workload tier differs from its command line",
        ));
    }
    let generation_id = StorageGenerationId::from_bytes(reader.fixed("the storage generation")?)
        .map_err(malformed)?;
    let artifact_id = WorkloadArtifactId::from_bytes(reader.fixed("the artifact identity")?)
        .map_err(malformed)?;
    let version = reader.u32("the lower binding version")?;
    let format = match reader.text(5, "the lower format")? {
        "erofs" => BindingFormat::Erofs,
        "gpt" => BindingFormat::Gpt,
        _ => return Err(CanonicalError::new("the lower format is unknown")),
    };
    let identity = reader.text(36, "the lower UUID")?.to_owned();
    let path = PathBuf::from(reader.text(MAX_PATH_LEN, "the resolved lower path")?);
    let image = read_seal(reader)?;
    let manifest = reader.option("the lower manifest seal", read_seal)?;
    let policy_revision = reader.u32("the distro policy revision")?;
    let policy_accepted = reader.bool("the distro policy verdict")?;
    let lower = DistroBindingRecord {
        version,
        format,
        identity,
        path,
        image,
        manifest,
        policy_revision,
        policy_accepted,
    };
    let upper = match reader.u8("the workload upper shape")? {
        0 => WorkloadUpper::Ram {
            max_memory_percent: reader.u8("the RAM upper cap")?,
        },
        1 => WorkloadUpper::Scratch {
            journal: reader.bool("the scratch journal policy")?,
            restore_mode: match reader.text(14, "the scratch restore mode")? {
                "private-copy" => ScratchRestoreMode::PrivateCopy,
                "copy-on-write" => ScratchRestoreMode::CopyOnWrite,
                "direct-claimed" => ScratchRestoreMode::DirectClaimed,
                _ => {
                    return Err(CanonicalError::new("the scratch restore mode is unknown"));
                }
            },
        },
        _ => return Err(CanonicalError::new("the workload upper shape is unknown")),
    };
    let root = WorkloadRoot {
        upper,
        trust_lowers: reader.bool("the overlay mode")?,
        gpt_first_partition_bound: reader.option("the first partition bound", |reader| {
            reader.u64("the first partition bound")
        })?,
    };
    let hostname = reader
        .bytes(view::MAX_HOSTNAME_BYTES, "the captured hostname")?
        .to_vec();
    let uid = reader.u32("the captured user ID")?;
    let gid = reader.u32("the captured group ID")?;
    let workload_snapshots = reader.bool("the workload snapshot opt-in")?;
    let hook = reader
        .text(MAX_WORKLOAD_HOOK_LEN, "the runtime repair hook")?
        .to_owned();
    let network = reader.option("the captured network policy", |reader| {
        Ok(CapturedNetworkPolicy {
            allow_egress: reader.bool("the default egress policy")?,
            host_loopback: match reader.u8("the captured host-loopback mode")? {
                0 => CapturedHostLoopback::Deny,
                1 => CapturedHostLoopback::Outbound,
                _ => {
                    return Err(CanonicalError::new(
                        "the captured host-loopback mode is invalid",
                    ));
                }
            },
            allow: reader.list(MAX_RULES, "the captured allow rules", |reader| {
                Ok(reader
                    .text(MAX_RULE_LEN, "a captured allow rule")?
                    .to_owned())
            })?,
            deny: reader.list(MAX_RULES, "the captured deny rules", |reader| {
                Ok(reader
                    .text(MAX_RULE_LEN, "a captured deny rule")?
                    .to_owned())
            })?,
            proxy: reader.option("the captured proxy", |reader| {
                Ok(CapturedProxy {
                    port: reader.u16("the captured proxy port")?,
                    scheme: reader.option("the captured proxy scheme", |reader| {
                        Ok(reader.text(5, "the captured proxy scheme")?.to_owned())
                    })?,
                })
            })?,
        })
    })?;
    let projection = WorkloadProjection {
        lower,
        root,
        hostname,
        uid,
        gid,
        workload_snapshots,
        hook,
        network,
    };
    projection.check_tier(tier).map_err(malformed)?;
    Ok(WorkloadSnapshot {
        tier,
        restore_policy,
        generation_id,
        artifact_id,
        projection,
    })
}
