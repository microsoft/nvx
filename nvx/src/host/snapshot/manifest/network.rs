//! The decoder of the network record of a manifest's machine contract, its fixed NIC, and the
//! check that turns it into the [`Nic`] that [`Machine::problem`](super::Machine::problem)
//! checks.

use std::net::{Ipv4Addr, Ipv6Addr};

use super::{Ipv6Identity, MAC_LEN, Nic, PolicyIdentity, Problem, decode, field_error, invalid};
use crate::host::runtime::SHA256_LEN;

/// The network of the machine contract, as its fields encode it.
#[derive(Default)]
pub(super) struct RawNetwork {
    /// Field 9.
    profile: String,
    /// Field 1.
    ipv4: u32,
    /// Field 2.
    prefix_length: u32,
    /// Field 3.
    gateway: u32,
    /// Field 4.
    guest_mac: Vec<u8>,
    /// Field 5.
    gateway_mac: Vec<u8>,
    /// Field 6.
    policy_mode: String,
    /// Field 7.
    policy_digest: Vec<u8>,
    /// Field 8.
    policy_required: bool,
    /// Field 10.
    policy_encoding_version: u32,
    /// Field 11.
    ipv6: Vec<u8>,
    /// Field 12.
    ipv6_prefix_length: u32,
    /// Field 13.
    ipv6_gateway: Vec<u8>,
}

/// Decodes `openvmm.snapshot.SnapshotMicrovmNetwork`.
pub(super) fn decode_network(data: &[u8]) -> Result<RawNetwork, String> {
    let what = "its network";
    let wire = field_error(what);
    let mut raw = RawNetwork::default();
    decode(
        data,
        what,
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13],
        &[],
        |field| {
            match field.number {
                1 => raw.ipv4 = field.uint32().map_err(&wire)?,
                2 => raw.prefix_length = field.uint32().map_err(&wire)?,
                3 => raw.gateway = field.uint32().map_err(&wire)?,
                4 => raw.guest_mac = field.bytes().map_err(&wire)?.to_vec(),
                5 => raw.gateway_mac = field.bytes().map_err(&wire)?.to_vec(),
                6 => raw.policy_mode = field.text().map_err(&wire)?.to_owned(),
                7 => raw.policy_digest = field.bytes().map_err(&wire)?.to_vec(),
                8 => raw.policy_required = field.boolean().map_err(&wire)?,
                9 => raw.profile = field.text().map_err(&wire)?.to_owned(),
                10 => raw.policy_encoding_version = field.uint32().map_err(&wire)?,
                11 => raw.ipv6 = field.bytes().map_err(&wire)?.to_vec(),
                12 => raw.ipv6_prefix_length = field.uint32().map_err(&wire)?,
                13 => raw.ipv6_gateway = field.bytes().map_err(&wire)?.to_vec(),
                _ => unreachable!("the message refuses unknown fields"),
            }
            Ok(())
        },
    )?;
    Ok(raw)
}

/// Checks the decoded network `raw`, and returns the fixed NIC, which [`Machine::problem`](super::Machine::problem)
/// checks.
pub(super) fn check_network(raw: RawNetwork) -> Result<Nic, Problem> {
    let mac = |bytes: &[u8]| <[u8; MAC_LEN]>::try_from(bytes).ok();
    let (Some(guest_mac), Some(gateway_mac)) = (mac(&raw.guest_mac), mac(&raw.gateway_mac)) else {
        return Err(invalid("has a NIC whose MAC addresses are not 6 bytes"));
    };
    let prefix_length = u8::try_from(raw.prefix_length)
        .map_err(|_| invalid("has a NIC with an invalid prefix length"))?;
    let ipv6 = match (
        raw.ipv6.as_slice(),
        raw.ipv6_prefix_length,
        raw.ipv6_gateway.as_slice(),
    ) {
        ([], 0, []) => None,
        (address, prefix_length, gateway) => {
            let (Ok(address), Ok(prefix_length), Ok(gateway)) = (
                <[u8; 16]>::try_from(address),
                u8::try_from(prefix_length),
                <[u8; 16]>::try_from(gateway),
            ) else {
                return Err(invalid("has a NIC with an invalid IPv6 identity"));
            };
            Some(Ipv6Identity {
                address: Ipv6Addr::from(address),
                prefix_length,
                gateway: Ipv6Addr::from(gateway),
            })
        }
    };
    let digest = <[u8; SHA256_LEN]>::try_from(raw.policy_digest.as_slice())
        .map_err(|_| invalid("has a NIC whose policy digest is not 32 bytes"))?;
    Ok(Nic {
        profile: raw.profile,
        guest_mac,
        gateway_mac,
        ipv4: Ipv4Addr::from(raw.ipv4),
        prefix_length,
        gateway: Ipv4Addr::from(raw.gateway),
        ipv6,
        policy: PolicyIdentity {
            mode: raw.policy_mode,
            digest,
            required: raw.policy_required,
            encoding_version: raw.policy_encoding_version,
        },
    })
}
