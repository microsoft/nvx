//! Bounded SavedState and SavedStateUnit framing, without decoding opaque device payloads.

#[cfg(all(feature = "cli", target_os = "linux"))]
use std::fs::File;

#[cfg(all(feature = "cli", target_os = "linux"))]
use super::SnapshotManifest;
use super::wire::{Message, WireError};
#[cfg(all(feature = "cli", target_os = "linux"))]
use crate::host::platform;
#[cfg(all(feature = "cli", target_os = "linux"))]
use crate::{Error, Result};

/// OpenVMM's restore reader has the same state and inventory bounds.
#[cfg(all(feature = "cli", target_os = "linux"))]
const MAX_STATE: u64 = 256 * 1024 * 1024;
/// The manifest and worker's maximum inventory count.
const MAX_UNITS: usize = 512;
/// The same bounded metadata-name size as the manifest reader.
const MAX_NAME: usize = 256;

/// Reads only bounded saved-device state, never RAM or disk contents.
#[cfg(all(feature = "cli", target_os = "linux"))]
pub(in crate::host) fn check(file: File, manifest: &SnapshotManifest) -> Result<()> {
    if manifest.device_state_schema != 1 {
        return Err(Error::unsupported("instance saved-state schema is not 1"));
    }
    let bytes = platform::read_at_most(file, MAX_STATE, "saved state")
        .map_err(|error| Error::io("cannot read instance saved state").with_source(error))?;
    validate(&bytes, &manifest.state_units).map_err(|error| {
        Error::io(format!(
            "instance saved-state framing or inventory is invalid: {error}"
        ))
    })
}

/// Decodes root/unit/Any framing while leaving each device's actual payload opaque.
fn validate(bytes: &[u8], expected: &[String]) -> std::result::Result<(), WireError> {
    let mut root = Message::new(bytes, &[], &[1, 2]);
    let mut inventory = Vec::new();
    let mut units = Vec::new();
    while let Some(field) = root.next_field()? {
        match field.number {
            1 => {
                if units.len() == MAX_UNITS {
                    return Err(field.invalid("exceeds the unit bound"));
                }
                let mut unit = Message::new(field.bytes()?, &[1, 2], &[]);
                let mut name = None;
                let mut state = false;
                while let Some(field) = unit.next_field()? {
                    match field.number {
                        1 => {
                            let text = field.text()?;
                            if text.is_empty() || text.len() > MAX_NAME {
                                return Err(field.invalid("has an invalid unit name"));
                            }
                            name = Some(text.to_owned());
                        }
                        2 => {
                            // SavedStateBlob is transparent google.protobuf.Any.
                            let mut blob = Message::new(field.bytes()?, &[1, 2], &[]);
                            while let Some(field) = blob.next_field()? {
                                match field.number {
                                    1 => {
                                        field.text()?;
                                    }
                                    2 => {
                                        field.bytes()?;
                                    }
                                    _ => unreachable!(),
                                }
                            }
                            state = true;
                        }
                        _ => unreachable!(),
                    }
                }
                let name = name.ok_or_else(|| field.invalid("has no unit name"))?;
                if !state || units.contains(&name) {
                    return Err(field.invalid("has no state or duplicates a unit"));
                }
                units.push(name);
            }
            2 => {
                let text = field.text()?;
                if text.is_empty() || text.len() > MAX_NAME || inventory.len() == MAX_UNITS {
                    return Err(field.invalid("has an invalid inventory"));
                }
                inventory.push(text.to_owned());
            }
            _ => unreachable!(),
        }
    }
    if inventory != expected || units.iter().any(|name| !inventory.contains(name)) {
        return Err(WireError::Value {
            number: 2,
            problem: "differs from the manifest's ordered inventory".into(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests;
