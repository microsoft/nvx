//! Application frames (magic `NVXC`), which outer data records carry between the host client and
//! the guest agent.
//!
//! A frame is a 24-byte header (the magic, the version, the frame kind, two zero flags bytes, the
//! request ID, a status, and the payload length) followed by the payload. Responses repeat the ID
//! of their request. `v2` holds version 2, NVXC's only version, which carries every control path
//! and streams an execution's standard input, output and error. This module holds the codes of
//! its kinds and its error categories, with which NVX's guest agents and the fake OpenVMM serve
//! it, the payload of the capture request, and the activation record that NVX's host hands a
//! restored clone in its restore packet.

#[cfg(all(feature = "guest", target_os = "linux", target_arch = "x86_64"))]
use super::array;
#[cfg(any(
    feature = "cli",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
use super::{ProtocolError, violation};
#[cfg(any(
    feature = "cli",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
use crate::guest_restore::GuestRestoreRecord;

#[cfg(any(
    feature = "cli",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
use self::workload::{WORKLOAD_IDS, WorkloadIdentity};

/// Shared identity data.
#[cfg(any(
    feature = "cli",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) mod workload {
    use std::ops::RangeInclusive;

    /// The user and group IDs that a workload may run as: not root, and not `-1` as `(uid_t)-1`
    /// and `(gid_t)-1`, which `setresuid` and `setresgid` read as "leave unchanged", so that
    /// accepting it would leave the workload's user or group root's.
    pub(crate) const WORKLOAD_IDS: RangeInclusive<u32> = 1..=u32::MAX - 1;

    /// The identity that workloads run as: a user and group ID in [`WORKLOAD_IDS`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct WorkloadIdentity {
        /// User ID.
        pub(crate) uid: u32,
        /// Primary group ID.
        pub(crate) gid: u32,
        /// Whether the guest creates an account for the IDs if its image lacks a usable one,
        /// replacing an image account for the UID whose primary group or home does not fit.
        pub(crate) create_account: bool,
    }
}

#[cfg(any(
    feature = "cli",
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) mod v2;

/// Length of an application frame header.
#[cfg(any(
    feature = "cli",
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const APP_HEADER_LEN: usize = 24;

/// Request that the guest agent acknowledge readiness with [`APP_READY`].
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const APP_PING: u8 = 1;
/// Request that the guest agent run a workload; the payload is an `EXEC` payload.
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const APP_EXEC: u8 = 2;
/// Request that the guest agent shut the VM down, which it acknowledges with [`APP_STOPPED`].
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const APP_STOP: u8 = 3;
/// Request that the guest agent terminate the workload of the request with the frame's ID.
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const APP_CANCEL: u8 = 4;
/// Request that the guest agent mount entries of the host mapping table; the payload is a `MAPS`
/// payload.
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const APP_MAPS: u8 = 6;
/// Request that nvx-init capture the VM in the payload's capture mode.
#[cfg(all(feature = "guest", target_os = "linux", target_arch = "x86_64"))]
pub(crate) const APP_CAPTURE: u8 = 7;
/// Response that acknowledges a request.
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const APP_READY: u8 = 0x81;
/// Response that carries a chunk of a workload's standard output.
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const APP_STDOUT: u8 = 0x82;
/// Response that carries a chunk of a workload's standard error.
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const APP_STDERR: u8 = 0x83;
/// Response that ends a workload: the status is its exit status, and the payload how it ended,
/// as [`v2::Outcome`] names it.
#[cfg(all(feature = "guest", target_os = "linux", target_arch = "x86_64"))]
pub(crate) const APP_EXIT: u8 = 0x84;
/// Response that acknowledges [`APP_STOP`].
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const APP_STOPPED: u8 = 0x85;
/// Response that refuses a request: the status is an error number, and the payload an error
/// category such as [`LAUNCH_FAILED`].
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const APP_ERROR: u8 = 0xff;

/// Error category with which a guest agent refuses a request kind that it does not know, or one
/// that its state does not take.
#[cfg(any(
    feature = "cli",
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const UNSUPPORTED_OPERATION: &[u8] = b"unsupported-operation";
/// Error category with which a guest agent refuses a malformed request.
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const INVALID_REQUEST: &str = "invalid-request";
/// Error category with which a guest agent refuses a request while a workload runs.
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const BUSY: &str = "busy";
/// Error category with which a guest agent reports a workload that it could not launch.
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const LAUNCH_FAILED: &str = "launch-failed";
/// Error category with which a guest agent reports a working directory that the workload cannot
/// enter. The status is the guest's error number, and nothing of the workload ran.
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const CWD_FAILED: &str = "cwd-failed";
/// Error category with which a guest agent refuses a workload until it has applied every host
/// mapping that the kernel command line announced.
#[cfg(any(
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const MAPPINGS_INCOMPLETE: &str = "mappings-incomplete";
/// Error category with which a guest agent reports a host mapping that it could not apply. The
/// status is the guest's error number.
#[cfg(any(
    feature = "cli",
    feature = "testing",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const MAPPING_FAILED: &str = "mapping-failed";

/// Decoded application frame.
#[cfg(all(feature = "guest", target_os = "linux", target_arch = "x86_64"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AppFrame<'a> {
    /// One of the `APP_*` frame kinds.
    pub(crate) kind: u8,
    /// ID of the request, which its responses repeat.
    pub(crate) request_id: u64,
    /// Status of a response; zero in requests.
    pub(crate) status: i32,
    /// Payload that follows the header.
    pub(crate) payload: &'a [u8],
}

/// The capture request's one-byte mode, shared by the host and guest.
#[cfg(any(
    feature = "cli",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(all(feature = "guest", target_os = "linux", target_arch = "x86_64")),
    allow(
        dead_code,
        reason = "the host constructs only a subset of the guest's capture modes"
    )
)]
pub(crate) enum CaptureMode {
    /// Capture an idle, rootless platform boot without killing processes.
    PlatformIdle,
    /// Kill and sweep executions before capturing a rootless platform boot.
    PlatformKill,
    /// Freeze and capture an opted-in workload.
    Workload,
}

/// Encodes the capture request's mode in its existing one-byte payload.
#[cfg(feature = "cli")]
pub(crate) fn encode_capture_payload(mode: CaptureMode) -> [u8; 1] {
    [match mode {
        CaptureMode::PlatformIdle => 0,
        CaptureMode::PlatformKill => 1,
        CaptureMode::Workload => 2,
    }]
}

/// Decodes exactly one known capture mode.
#[cfg(all(feature = "guest", target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn decode_capture_payload(payload: &[u8]) -> Result<CaptureMode, ProtocolError> {
    match payload {
        [0] => Ok(CaptureMode::PlatformIdle),
        [1] => Ok(CaptureMode::PlatformKill),
        [2] => Ok(CaptureMode::Workload),
        _ => Err(violation(
            "the capture request must contain one known capture mode",
        )),
    }
}

/// The bytes of the workload identity that begins NVX's activation record: the UID and the GID,
/// each a little-endian `u32`, and the account-creation flag.
#[cfg(any(
    feature = "cli",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
pub(crate) const ACTIVATION_IDENTITY_LEN: usize = 9;

/// Positions of the fields of the workload identity that begins NVX's activation record, which
/// the format lays out in this order, with no padding, and which [`encode_activation_record`] and
/// [`decode_activation_record`] share.
#[cfg(any(
    feature = "cli",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
mod field {
    use std::ops::Range;

    /// Bytes of the UID, a little-endian `u32`.
    pub(super) const UID: Range<usize> = 0..4;
    /// Bytes of the GID, a little-endian `u32`.
    pub(super) const GID: Range<usize> = 4..8;
    /// Byte of the account-creation flag, exactly 0 or 1, which ends the identity.
    pub(super) const CREATE_ACCOUNT: usize = 8;
}

// The fields tile the identity in order, and each range holds exactly the bytes of its field's
// type, so that the identity's slices and `array`'s copies always fit.
#[cfg(any(
    feature = "cli",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
const _: () = {
    assert!(field::UID.start == 0);
    assert!(field::UID.end == field::GID.start);
    assert!(field::GID.end == field::CREATE_ACCOUNT);
    assert!(field::CREATE_ACCOUNT + 1 == ACTIVATION_IDENTITY_LEN);
    assert!(field::UID.end - field::UID.start == size_of::<u32>());
    assert!(field::GID.end - field::GID.start == size_of::<u32>());
};

/// Encodes the activation record that NVX's host hands a restored clone in its restore packet:
/// the persistent workload identity, then the existing guest-restore record.
///
/// The prefix is the UID and GID as little-endian `u32`s, then the account-creation flag as
/// exactly 0 or 1. The remainder is the guest-restore record's unchanged encoding.
#[cfg(feature = "cli")]
pub(crate) fn encode_activation_record(
    record: &GuestRestoreRecord,
    workload: &WorkloadIdentity,
) -> Result<Vec<u8>, ProtocolError> {
    check_workload_identity(workload)?;
    let mut identity = [0; ACTIVATION_IDENTITY_LEN];
    identity[field::UID].copy_from_slice(&workload.uid.to_le_bytes());
    identity[field::GID].copy_from_slice(&workload.gid.to_le_bytes());
    identity[field::CREATE_ACCOUNT] = u8::from(workload.create_account);
    let record = record.encode();
    let mut payload = Vec::with_capacity(ACTIVATION_IDENTITY_LEN + record.len());
    payload.extend_from_slice(&identity);
    payload.extend_from_slice(&record);
    Ok(payload)
}

/// Decodes NVX's activation record: the persistent workload identity and the guest-restore record
/// that follows it.
#[cfg(all(feature = "guest", target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn decode_activation_record(
    payload: &[u8],
) -> Result<(GuestRestoreRecord, WorkloadIdentity), ProtocolError> {
    let prefix = payload
        .get(..ACTIVATION_IDENTITY_LEN)
        .ok_or_else(|| violation("the activation record is truncated"))?;
    let workload = WorkloadIdentity {
        uid: u32::from_le_bytes(array(&prefix[field::UID])),
        gid: u32::from_le_bytes(array(&prefix[field::GID])),
        create_account: match prefix[field::CREATE_ACCOUNT] {
            0 => false,
            1 => true,
            _ => {
                return Err(violation(
                    "the activation record has an invalid account flag",
                ));
            }
        },
    };
    check_workload_identity(&workload)?;
    let record = GuestRestoreRecord::decode(&payload[ACTIVATION_IDENTITY_LEN..])
        .map_err(|error| violation(format!("invalid guest-restore record: {error}")))?;
    Ok((record, workload))
}

/// Checks that the workload's UID and GID both lie in [`WORKLOAD_IDS`].
#[cfg(any(
    feature = "cli",
    all(feature = "guest", target_os = "linux", target_arch = "x86_64")
))]
fn check_workload_identity(workload: &WorkloadIdentity) -> Result<(), ProtocolError> {
    if !WORKLOAD_IDS.contains(&workload.uid) || !WORKLOAD_IDS.contains(&workload.gid) {
        return Err(violation(
            "activation workload requires a non-root UID and GID below u32::MAX",
        ));
    }
    Ok(())
}
