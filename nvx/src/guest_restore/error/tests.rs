//! Unit tests of the guest-restore error's messages.

use super::*;

#[test]
fn errors_name_the_limits_that_they_break() {
    for (error, message) in [
        (
            GuestRestoreError::FirstPartitionBound,
            "the bound of a GPT disk's first partition is 0",
        ),
        (
            GuestRestoreError::TmpfsMemoryPercent(91),
            "the tmpfs cap of 91% of the VM's memory is not 1 to 90%",
        ),
        (
            GuestRestoreError::ExportWithoutMappings,
            "the export has no mappings",
        ),
        (
            GuestRestoreError::MappingsWithoutExport,
            "the mappings have no export",
        ),
        (
            GuestRestoreError::TooManyMappings(4097),
            "4097 mappings are more than the 4096 that a record announces",
        ),
        (
            GuestRestoreError::ProxyEndpoint,
            "the proxy endpoint is not 1 to 255 visible ASCII characters without an @",
        ),
        (
            GuestRestoreError::Hostname,
            "the hostname is not 1 to 64 bytes without a NUL",
        ),
        (GuestRestoreError::Cpus, "the expected CPU count is 0"),
        (GuestRestoreError::Memory, "the expected memory size is 0"),
    ] {
        assert_eq!(error.to_string(), message);
    }
}
