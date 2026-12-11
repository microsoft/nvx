//! The decoder of the sandbox blocks of a manifest's machine contract, and the check that turns
//! a template's two blocks into the geometries of its distro and its scratch, which
//! [`Machine::problem`](super::Machine::problem) checks.

use super::{BlockGeometry, Problem, decode, field_error, invalid};

/// A sandbox block of the machine contract, as its fields encode it.
#[derive(Default)]
pub(super) struct RawBlock {
    /// Field 1.
    role: String,
    /// Field 2.
    read_only: bool,
    /// Fields 3, 7, and 8.
    geometry: (u64, u32, u32),
    /// Field 4.
    identity_kind: String,
    /// Field 5.
    identity: Vec<u8>,
    /// Field 6.
    artifact: String,
    /// Field 9.
    restore_mode: String,
}

/// Decodes `openvmm.snapshot.SnapshotMicrovmSandboxBlock`.
pub(super) fn decode_block(data: &[u8]) -> Result<RawBlock, String> {
    let what = "its sandbox block";
    let wire = field_error(what);
    let mut raw = RawBlock::default();
    decode(data, what, &[1, 2, 3, 4, 5, 6, 7, 8, 9], &[], |field| {
        match field.number {
            1 => raw.role = field.text().map_err(&wire)?.to_owned(),
            2 => raw.read_only = field.boolean().map_err(&wire)?,
            3 => raw.geometry.0 = field.uint64().map_err(&wire)?,
            4 => raw.identity_kind = field.text().map_err(&wire)?.to_owned(),
            5 => raw.identity = field.bytes().map_err(&wire)?.to_vec(),
            6 => raw.artifact = field.text().map_err(&wire)?.to_owned(),
            7 => raw.geometry.1 = field.uint32().map_err(&wire)?,
            8 => raw.geometry.2 = field.uint32().map_err(&wire)?,
            9 => raw.restore_mode = field.text().map_err(&wire)?.to_owned(),
            _ => unreachable!("the message refuses unknown fields"),
        }
        Ok(())
    })?;
    Ok(raw)
}

/// Checks the decoded sandbox blocks `raw`: a template's read-only `distro`, whose identity is
/// unbound, then its fresh scratch. Returns their geometries, which
/// [`Machine::problem`](super::Machine::problem) checks.
pub(super) fn check_blocks(raw: Vec<RawBlock>) -> Result<(BlockGeometry, BlockGeometry), Problem> {
    let not_template = || {
        invalid(
            "is not a template's: its sandbox blocks are not a read-only distro whose identity is \
             unbound and a fresh scratch",
        )
    };
    let [distro, scratch]: [RawBlock; 2] = raw.try_into().map_err(|_| not_template())?;
    let is = |block: &RawBlock, role: &str, read_only: bool, identity_kind: &str| {
        block.role == role
            && block.read_only == read_only
            && block.identity_kind == identity_kind
            && block.identity.is_empty()
            && block.artifact.is_empty()
            && block.restore_mode.is_empty()
    };
    if !is(&distro, "distro", true, "unbound") || !is(&scratch, "scratch", false, "fresh") {
        return Err(not_template());
    }
    let geometry = |block: &RawBlock| BlockGeometry {
        length: block.geometry.0,
        logical_block_size: block.geometry.1,
        physical_block_size: block.geometry.2,
    };
    Ok((geometry(&distro), geometry(&scratch)))
}
