//! The identity of a capture, which names its snapshots: [`CaptureIdentity`], and the digest from
//! which [`CaptureConfig::identity`] makes it.

use std::fmt;

use sha2::{Digest, Sha256};

use super::{
    BlockGeometry, CaptureConfig, ConsoleAttachment, DEFAULT_GUEST_NETWORK, DiskCapture, VmConfig,
};
use crate::guest_restore;
use crate::hex::{parse_hex, write_hex};
use crate::host::runtime::Runtime;

#[cfg(test)]
mod tests;

/// The domain of a capture's identity: the bytes that precede what identifies the capture in its
/// digest.
const CAPTURE_DOMAIN: &[u8] = b"nvx capture\0";

/// The identity of a capture. A platform capture uses a domain-separated compatibility digest;
/// a live capture uses its random artifact ID followed by 16 zero bytes, without hashing.
/// [`CaptureConfig::identity`] returns it.
///
/// It displays as 64 lowercase hexadecimal digits, and serializes as that text.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CaptureIdentity([u8; 32]);

impl fmt::Display for CaptureIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(formatter, &self.0)
    }
}

impl fmt::Debug for CaptureIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "CaptureIdentity({self})")
    }
}

impl serde::Serialize for CaptureIdentity {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for CaptureIdentity {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <String as serde::Deserialize>::deserialize(deserializer)?;
        parse_hex(&text).map(Self).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "{text:?} is not a capture's identity, which is 64 hexadecimal digits"
            ))
        })
    }
}

impl CaptureConfig {
    /// Returns the identity of this capture of a VM of the configuration `config` on `runtime`,
    /// which names its snapshots: equal for equal inputs, and another when anything that tells
    /// captures apart differs.
    ///
    /// A live capture returns its independently drawn artifact ID followed by 16 zero bytes,
    /// without hashing its workload or deriving an ID from its contents. The CLI publishes
    /// workload artifacts by their [`crate::host::snapshot::WorkloadArtifactId`] directly.
    ///
    /// A fresh capture identifies a blockless VM from the
    /// values alone: it reads nothing on the host, refuses no configuration, which creating the
    /// capture checks, and digests nothing of the VM's root. It digests the runtime's identity,
    /// whose OpenVMM identity stands for OpenVMM's snapshot format, saved device state, and time
    /// ABI, and whose compatibility identity stands for whatever its caller drives the guest
    /// through; the version of the guest-restore record that this crate writes; the hypervisor,
    /// and the CPU profile that the runtime requests; the capture's disks, processors, memory,
    /// and invariant settings; and of the VM, its NIC's address, which is
    /// [`DEFAULT_GUEST_NETWORK`] when the configuration names none, its console attachment,
    /// whether it exports host paths, and its boot's command line. It digests no path, nothing of
    /// a launch's options or of the view that each clone's guest restore sets, no network policy,
    /// which each restore replaces, and not the VM's own processors and memory, for which the
    /// capture's count.
    pub fn identity(&self, config: &VmConfig, runtime: &Runtime) -> CaptureIdentity {
        if let DiskCapture::Live { artifact_id, .. } = &self.disks {
            let mut identity = [0; 32];
            identity[..16].copy_from_slice(artifact_id.as_bytes());
            return CaptureIdentity(identity);
        }
        let mut fed = Identifying(Sha256::new_with_prefix(CAPTURE_DOMAIN));
        let identity = &runtime.identity;
        for artifact in [&identity.openvmm, &identity.kernel, &identity.initramfs] {
            fed.text(artifact.as_str());
        }
        fed.text(identity.compatibility.as_str());
        fed.number(u64::from(guest_restore::VERSION));
        fed.text(runtime.hypervisor.as_str());
        fed.optional_text(runtime.cpu_profile.as_deref());
        match &self.disks {
            DiskCapture::Fresh { image, scratch } => {
                fed.text("fresh");
                fed.geometry(image);
                fed.geometry(scratch);
            }
            DiskCapture::Live { .. } => unreachable!("live captures use their random artifact ID"),
        }
        for resource in [self.processors, self.memory] {
            fed.number(resource.boot);
            fed.number(resource.capacity);
        }
        fed.number(self.invariants.len() as u64);
        for (name, value) in self.invariants.iter() {
            fed.text(name);
            fed.text(value);
        }
        let address = config.network.as_ref().map(|network| {
            network.guest_network.map_or_else(
                || DEFAULT_GUEST_NETWORK.to_owned(),
                |address| address.to_string(),
            )
        });
        fed.optional_text(address.as_deref());
        fed.text(match config.console {
            ConsoleAttachment::Listener => "listener",
            ConsoleAttachment::Disconnected => "disconnected",
        });
        fed.number(u64::from(config.filesystem.is_some()));
        fed.optional_text(config.boot.as_ref().map(|boot| boot.command_line.as_str()));
        CaptureIdentity(fed.0.finalize().into())
    }
}

/// What identifies a capture, fed to its digest in a fixed order: each number in 8 bytes, and
/// each text after its length, so that no two sequences of values feed the same bytes.
struct Identifying(Sha256);

impl Identifying {
    /// Feeds a number.
    fn number(&mut self, number: u64) {
        self.0.update(number.to_be_bytes());
    }

    /// Feeds a text, after its length.
    fn text(&mut self, text: &str) {
        self.number(text.len() as u64);
        self.0.update(text.as_bytes());
    }

    /// Feeds whether there is a text, and the text if there is one.
    fn optional_text(&mut self, text: Option<&str>) {
        self.number(u64::from(text.is_some()));
        if let Some(text) = text {
            self.text(text);
        }
    }

    /// Feeds a geometry: its length and its block sizes.
    fn geometry(&mut self, geometry: &BlockGeometry) {
        self.number(geometry.length);
        self.number(u64::from(geometry.logical_block_size));
        self.number(u64::from(geometry.physical_block_size));
    }
}
