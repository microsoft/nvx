//! The decoder of the CPU profile record of a manifest's machine contract, and the check that
//! turns it into the [`CpuProfile`] of its machine.

use super::{CpuProfile, Problem, decode, field_error, invalid, parse_profile_id};
use crate::host::runtime::SHA256_LEN;

/// The CPU profile record, as its fields encode it.
#[derive(Default)]
pub(super) struct RawCpuProfile {
    /// Field 1.
    id: String,
    /// Field 2.
    digest: Vec<u8>,
    /// Field 4.
    effective_cpuid: Vec<u8>,
}

/// Decodes `openvmm.snapshot.SnapshotCpuProfile`. Its canonical document, field 3, which its
/// digest names, and the capturing host's CPU signature, field 6, which is diagnostic, are not
/// kept.
pub(super) fn decode_cpu_profile(data: &[u8]) -> Result<RawCpuProfile, String> {
    let what = "its CPU profile";
    let wire = field_error(what);
    let mut raw = RawCpuProfile::default();
    decode(data, what, &[1, 2, 3, 4, 6], &[], |field| {
        match field.number {
            1 => raw.id = field.text().map_err(&wire)?.to_owned(),
            2 => raw.digest = field.bytes().map_err(&wire)?.to_vec(),
            3 => {
                field.bytes().map_err(&wire)?;
            }
            4 => raw.effective_cpuid = field.bytes().map_err(&wire)?.to_vec(),
            6 => {
                field.uint32().map_err(&wire)?;
            }
            _ => unreachable!("the message refuses unknown fields"),
        }
        Ok(())
    })?;
    Ok(raw)
}

/// Checks the decoded CPU profile record `raw`, and returns the profile.
pub(super) fn check_cpu_profile(raw: Option<RawCpuProfile>) -> Result<CpuProfile, Problem> {
    let Some(raw) = raw else {
        return Err(invalid("has no CPU profile"));
    };
    let (vendor, generation, revision) = parse_profile_id(&raw.id).ok_or_else(|| {
        invalid(format!(
            "has the CPU profile {:?}, which is not VENDOR.GENERATION.vREVISION",
            raw.id
        ))
    })?;
    let digest = <[u8; SHA256_LEN]>::try_from(raw.digest.as_slice())
        .map_err(|_| invalid("has a CPU profile whose digest is not 32 bytes"))?;
    Ok(CpuProfile {
        vendor,
        generation,
        revision,
        digest,
        effective_cpuid: raw.effective_cpuid,
    })
}
