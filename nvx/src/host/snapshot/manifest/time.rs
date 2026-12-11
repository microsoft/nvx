//! The decoder of the time contract of a manifest's machine contract, and the check that turns
//! it into the [`TimeContract`] that the manifest records.

use super::{
    HOST_IDENTITY_LEN, HostClock, Problem, TIME_ABI_VERSION, TimeContract, decode, field_error,
    invalid,
};
use crate::host::process::BootId;

/// The time contract, as its fields encode it.
#[derive(Default)]
pub(super) struct RawTime {
    /// Field 1.
    abi_version: u32,
    /// Field 2.
    tsc_hz: u64,
    /// Field 3.
    tolerance_ppm: u32,
    /// Field 4.
    apic_hz: u64,
    /// Field 5.
    capture_tsc: u64,
    /// Field 6.
    capture_utc_ns: u64,
    /// Field 7.
    capture_monotonic_ns: u64,
    /// Field 8.
    host_clock: String,
    /// Field 9.
    host_id: Vec<u8>,
    /// Field 10.
    boot_id: Vec<u8>,
    /// Field 11.
    lineage: u32,
    /// Field 12.
    cut_to_anchor_ns: Option<u64>,
}

/// Decodes `openvmm.snapshot.SnapshotTimeContract`.
pub(super) fn decode_time(data: &[u8]) -> Result<RawTime, String> {
    let what = "its time contract";
    let wire = field_error(what);
    let mut raw = RawTime::default();
    decode(
        data,
        what,
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
        &[],
        |field| {
            match field.number {
                1 => raw.abi_version = field.uint32().map_err(&wire)?,
                2 => raw.tsc_hz = field.uint64().map_err(&wire)?,
                3 => raw.tolerance_ppm = field.uint32().map_err(&wire)?,
                4 => raw.apic_hz = field.uint64().map_err(&wire)?,
                5 => raw.capture_tsc = field.uint64().map_err(&wire)?,
                6 => raw.capture_utc_ns = field.uint64().map_err(&wire)?,
                7 => raw.capture_monotonic_ns = field.uint64().map_err(&wire)?,
                8 => raw.host_clock = field.text().map_err(&wire)?.to_owned(),
                9 => raw.host_id = field.bytes().map_err(&wire)?.to_vec(),
                10 => raw.boot_id = field.bytes().map_err(&wire)?.to_vec(),
                11 => raw.lineage = field.uint32().map_err(&wire)?,
                12 => raw.cut_to_anchor_ns = Some(field.uint64().map_err(&wire)?),
                _ => unreachable!("the message refuses unknown fields"),
            }
            Ok(())
        },
    )?;
    Ok(raw)
}

/// Checks the decoded time contract `raw`, and returns it.
pub(super) fn check_time(raw: Option<RawTime>) -> Result<TimeContract, Problem> {
    let Some(raw) = raw else {
        return Err(invalid("has no time contract"));
    };
    if raw.abi_version != TIME_ABI_VERSION {
        return Err(Problem::Format(format!(
            "has a time contract of time ABI version {}",
            raw.abi_version
        )));
    }
    let host_clock = HostClock::parse(&raw.host_clock).ok_or_else(|| {
        invalid(format!(
            "has a time contract of the unknown host clock {:?}",
            raw.host_clock
        ))
    })?;
    let identity = |bytes: &[u8], what: &str| {
        <[u8; HOST_IDENTITY_LEN]>::try_from(bytes).map_err(|_| {
            invalid(format!(
                "has a time contract whose {what} is {} bytes, not {HOST_IDENTITY_LEN}",
                bytes.len()
            ))
        })
    };
    Ok(TimeContract {
        tsc_frequency_hz: raw.tsc_hz,
        tsc_tolerance_ppm: raw.tolerance_ppm,
        apic_frequency_hz: raw.apic_hz,
        capture_tsc: raw.capture_tsc,
        capture_utc_ns: raw.capture_utc_ns,
        capture_monotonic_ns: raw.capture_monotonic_ns,
        host_clock,
        host_id: identity(&raw.host_id, "host identity")?,
        boot_id: BootId::from_bytes(identity(&raw.boot_id, "boot identity")?),
        lineage: raw.lineage,
        cut_to_anchor_ns: raw.cut_to_anchor_ns,
    })
}
