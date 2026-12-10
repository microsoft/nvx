//! The compatibility of the bundled guests with the programs that drive them, NVX's CLI or a
//! program that uses the guest agent client of the `agent` feature: the versions of the contracts
//! that they share, which such a program names in the runtime identity of each VM that it starts.
//!
//! A VM's [`RuntimeIdentity`](crate::host::runtime::RuntimeIdentity) holds whatever
//! [`CompatibilityIdentity`] its caller names, and a program that drives the bundled guests names
//! [`compatibility`], which joins the versions below. The CLI drives only the VMs whose runtime
//! identity is the one that its artifacts give, so each version changes whenever a guest that a
//! build of the earlier version started could not be driven as one that a build of the later
//! version starts:
//!
//! - [`BOOT_CONTRACT_VERSION`] is the contract between a program and the guests that it boots: the
//!   microVM ABI, the kernel command-line tokens through which the program configures the guest,
//!   such as the boot tokens of a layered root in [`protocol::root`](crate::protocol::root) and
//!   those that [`boot_command_line`](crate::host::agent::boot_command_line) renders, and the root
//!   that the bundled init assembles from them. It changes with any of them, such as a token that
//!   is added, removed, or read another way, an image format or upper of a layered root, or a
//!   change to how the guest assembles or mounts that root.
//! - [`CONTROL_SESSION_PROTOCOL_VERSION`] is the version of the control session, through which a
//!   program reaches the guest agent over OpenVMM's control console. It changes with the session's
//!   framing, records, credits, or authentication.
//!
//! The guest-agent requests carried by the control session have no separate compatibility marker.
//! `nvx download` checks the release manifest's `boot_contract_version` and
//! `control_session_protocol_version`, as well as its microVM ABI, time ABI, and restore-packet
//! versions.

use crate::error::Result;
use crate::host::runtime::CompatibilityIdentity;

/// Version of the boot contract between a program and the bundled guests that it boots: the microVM
/// ABI, the kernel command-line tokens that configure the guest, which
/// [`boot_command_line`](crate::host::agent::boot_command_line) renders for a layered root, and the
/// root that the bundled init assembles from them. It changes with any of them, such as a token
/// that is added, removed, or read another way, an image format or upper of a layered root, or a
/// change to how the guest assembles or mounts that root.
///
/// Until version 3, the runtime identity recorded the microVM ABI version, 2, as the boot
/// contract. Version 3 names the format of a layered root's image, `erofs` or `gpt`, in its boot
/// token, and keeps the root's upper in RAM if asked. Version 4 boots guests on microVM ABI 3.
/// Version 5 boots them on OpenVMM's v4 microVM, whose restore packet and time samples the guest
/// decodes at version 1.
pub const BOOT_CONTRACT_VERSION: u64 = 5;
/// Version of the control session through which a program reaches the bundled guest agent.
pub const CONTROL_SESSION_PROTOCOL_VERSION: u64 = 1;
/// Version of the restore packet that the bundled guest decodes, which a release must declare. It
/// must match the guest's decoder and `RESTORE_PACKET_VERSION` in OpenVMM's
/// `vm/devices/chipset_resources/src/microvm_time.rs`, which the ignored test
/// `tests/openvmm_vectors.rs` checks.
#[cfg(feature = "cli")]
pub(crate) const RESTORE_PACKET_VERSION: u64 = 1;

/// Returns the compatibility identity that a program names in the runtime identity of each VM that
/// it starts from the bundled guests: `nvx-boot-vB+nvxs-vS`, of the
/// [boot contract](BOOT_CONTRACT_VERSION) and [control session](CONTROL_SESSION_PROTOCOL_VERSION).
pub fn compatibility() -> Result<CompatibilityIdentity> {
    CompatibilityIdentity::new(format!(
        "nvx-boot-v{BOOT_CONTRACT_VERSION}+nvxs-v{CONTROL_SESSION_PROTOCOL_VERSION}"
    ))
}

#[cfg(test)]
mod tests;
