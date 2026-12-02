//! The error of a guest-restore record, and of what Ready reports about a guest restore: the
//! limit or the rule that the refused bytes or configuration break.

use std::fmt;

use super::{Field, MAX_MAPPINGS, MAX_PROXY_ENDPOINT_BYTES, MAX_RECORD_BYTES, VERSION};
use crate::protocol::root::RAM_UPPER_CAPS;
use crate::protocol::view::MAX_HOSTNAME_BYTES;

#[cfg(test)]
mod tests;

/// Why a guest-restore record, or what Ready reports about a guest restore, was refused: the limit
/// or the rule that it breaks.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum GuestRestoreError {
    /// A GPT disk's first-partition bound is 0.
    FirstPartitionBound,
    /// The tmpfs cap is outside 1 to 90 percent: this value.
    TmpfsMemoryPercent(u8),
    /// The configuration has an export, but no mappings.
    ExportWithoutMappings,
    /// The configuration has mappings, but no export.
    MappingsWithoutExport,
    /// The configuration announces more than [`MAX_MAPPINGS`] mappings, this many.
    TooManyMappings(usize),
    /// The proxy endpoint is empty, longer than [`MAX_PROXY_ENDPOINT_BYTES`], or holds a byte
    /// other than a visible ASCII character, or an `@`.
    ProxyEndpoint,
    /// The hostname is empty, longer than [`MAX_HOSTNAME_BYTES`], or holds a NUL.
    Hostname,
    /// The expected CPU count is 0.
    Cpus,
    /// The expected memory size is 0.
    Memory,
    /// The bytes hold more than [`MAX_RECORD_BYTES`]: this many.
    TooLong(usize),
    /// The bytes end inside the record's version or inside one of its fields.
    Truncated,
    /// The record's version is not [`VERSION`], but this one.
    Version(u16),
    /// A field has a tag that the record's version does not define: this one.
    UnknownField(u8),
    /// A field is repeated.
    DuplicateField(Field),
    /// A field follows a field whose tag is greater.
    FieldOrder(Field),
    /// A field's value holds another number of bytes than its contents take: this many.
    FieldLength(Field, usize),
    /// A field's value holds a code that the record's version does not define, or a form that
    /// no record takes, such as a mapping count of 0.
    FieldValue(Field),
    /// A field that every record holds is missing.
    MissingField(Field),
    /// A field that only a record with a network holds, its DNS server's or its proxy's, is
    /// present without one.
    WithoutNetwork(Field),
    /// The bytes of what Ready reports are neither `0`, nor `1` followed by a transaction ID.
    Ready,
}

impl fmt::Display for GuestRestoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FirstPartitionBound => {
                formatter.write_str("the bound of a GPT disk's first partition is 0")
            }
            Self::TmpfsMemoryPercent(percent) => write!(
                formatter,
                "the tmpfs cap of {percent}% of the VM's memory is not {} to {}%",
                RAM_UPPER_CAPS.start(),
                RAM_UPPER_CAPS.end()
            ),
            Self::ExportWithoutMappings => formatter.write_str("the export has no mappings"),
            Self::MappingsWithoutExport => formatter.write_str("the mappings have no export"),
            Self::TooManyMappings(mappings) => write!(
                formatter,
                "{mappings} mappings are more than the {MAX_MAPPINGS} that a record announces"
            ),
            Self::ProxyEndpoint => write!(
                formatter,
                "the proxy endpoint is not 1 to {MAX_PROXY_ENDPOINT_BYTES} visible ASCII \
                 characters without an @"
            ),
            Self::Hostname => write!(
                formatter,
                "the hostname is not 1 to {MAX_HOSTNAME_BYTES} bytes without a NUL"
            ),
            Self::Cpus => formatter.write_str("the expected CPU count is 0"),
            Self::Memory => formatter.write_str("the expected memory size is 0"),
            Self::TooLong(length) => write!(
                formatter,
                "the record's {length} bytes are more than the {MAX_RECORD_BYTES} that a record \
                 holds"
            ),
            Self::Truncated => {
                formatter.write_str("the record ends inside its version or one of its fields")
            }
            Self::Version(version) => {
                write!(
                    formatter,
                    "the record's version is {version}, not {VERSION}"
                )
            }
            Self::UnknownField(tag) => {
                write!(
                    formatter,
                    "the record holds a field of the unknown tag {tag:#04x}"
                )
            }
            Self::DuplicateField(field) => {
                write!(formatter, "the record repeats its {field} field")
            }
            Self::FieldOrder(field) => {
                write!(formatter, "the record's {field} field is out of order")
            }
            Self::FieldLength(field, length) => write!(
                formatter,
                "the record's {field} field holds {length} bytes, which its value never takes"
            ),
            Self::FieldValue(field) => write!(
                formatter,
                "the record's {field} field holds a value that no record takes"
            ),
            Self::MissingField(field) => write!(formatter, "the record has no {field} field"),
            Self::WithoutNetwork(field) => {
                write!(formatter, "the record has a {field} field but no network")
            }
            Self::Ready => formatter
                .write_str("what Ready reports is neither 0, nor 1 followed by a transaction ID"),
        }
    }
}

impl std::error::Error for GuestRestoreError {}
