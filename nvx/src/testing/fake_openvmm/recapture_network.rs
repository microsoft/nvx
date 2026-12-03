//! The test double's independent implementation of OpenVMM policy-digest encoding 1.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddrV4};

use sha2::{Digest, Sha256};

use super::{at_most_once, length_delimited, read_varint};
use crate::net::Cidr;

pub(super) fn check(values: &BTreeMap<&str, Vec<&str>>, contract: &[u8]) -> Result<(), String> {
    let networks = length_delimited(contract, 14)?;
    let requested = values.keys().any(|name| {
        name.starts_with("--network-")
            || matches!(
                *name,
                "--net" | "--host-loopback" | "--host-loopback-forward"
            )
    });
    let Some(network) = networks.last() else {
        return if requested {
            Err(
                "restore-time network resources cannot be added to a snapshot without a NIC"
                    .to_owned(),
            )
        } else {
            Ok(())
        };
    };
    if bytes(network, 9)? != b"portable"
        || at_most_once(values, "--network-profile")? != Some("portable")
    {
        return Err(
            "networked microVM snapshot restore requires --network-profile portable".to_owned(),
        );
    }
    let policy = policy(values, network)?;
    if integer(network, 10)? != 1
        || bytes(network, 6)? != policy.mode.as_bytes()
        || integer(network, 8)? != u64::from(policy.active)
        || bytes(network, 7)? != Sha256::digest(&policy.encoding).as_slice()
    {
        return Err("restore-time egress policy does not match the snapshot contract".to_owned());
    }
    Ok(())
}

fn bytes(message: &[u8], number: u64) -> Result<&[u8], String> {
    Ok(length_delimited(message, number)?
        .last()
        .copied()
        .unwrap_or_default())
}

fn integer(mut message: &[u8], number: u64) -> Result<u64, String> {
    let mut found = 0;
    while !message.is_empty() {
        let key = read_varint(&mut message)?;
        let length = match key & 7 {
            0 => {
                let value = read_varint(&mut message)?;
                if key >> 3 == number {
                    found = value;
                }
                continue;
            }
            1 => 8,
            2 => usize::try_from(read_varint(&mut message)?).map_err(|error| error.to_string())?,
            5 => 4,
            _ => return Err("the network contract has an unsupported wire type".to_owned()),
        };
        message = message
            .get(length..)
            .ok_or("the network contract is truncated")?;
    }
    Ok(found)
}

struct Policy {
    mode: &'static str,
    active: bool,
    encoding: Vec<u8>,
}

fn policy(values: &BTreeMap<&str, Vec<&str>>, network: &[u8]) -> Result<Policy, String> {
    let address = |number| -> Result<[u8; 4], String> {
        Ok(u32::try_from(integer(network, number)?)
            .map_err(|error| error.to_string())?
            .to_be_bytes())
    };
    let guest = address(1)?;
    let gateway = address(3)?;
    let prefix = u8::try_from(integer(network, 2)?).map_err(|error| error.to_string())?;
    let mac = bytes(network, 4)?;
    if !(1..=30).contains(&prefix) || mac.len() != 6 {
        return Err("the snapshot network identity is invalid".to_owned());
    }
    let action = |name, default| -> Result<u8, String> {
        match at_most_once(values, name)? {
            Some("allow") => Ok(0),
            Some("deny") => Ok(1),
            None => Ok(default),
            Some(_) => Err(format!("invalid {name}")),
        }
    };
    let default = action("--network-egress", 0)?;
    let allow = rules(values, "--network-egress-allow")?;
    let deny = rules(values, "--network-egress-deny")?;
    let has_rules = !allow.is_empty() || !deny.is_empty();
    let mode = if has_rules {
        "rules"
    } else if default == 1 {
        "deny-all"
    } else {
        "allow-all"
    };
    let mut encoding = vec![1];
    encoding.extend(guest);
    encoding.push(prefix);
    encoding.extend(mac);
    encoding.extend(gateway);
    if has_rules {
        encoding.extend([5, default]);
        append_rules(&mut encoding, &allow)?;
        append_rules(&mut encoding, &deny)?;
    } else {
        encoding.push(if default == 1 { 4 } else { 0 });
    }
    let proxy = at_most_once(values, "--network-proxy")?
        .map(str::parse::<SocketAddrV4>)
        .transpose()
        .map_err(|error| error.to_string())?;
    if proxy
        .as_ref()
        .is_some_and(|proxy| proxy.ip().octets() != gateway || proxy.port() == 0)
    {
        return Err("the proxy must name a nonzero port at the captured gateway".to_owned());
    }
    let next_hop = (has_rules
        && (default == 0 || allow.iter().any(|rule| !rule.destination.is_ipv6())))
        || proxy.is_some();
    encoding.push(0xff);
    encoding.extend(u64::from(next_hop).to_be_bytes());
    if next_hop {
        encoding.extend(gateway);
    }
    encoding.push(action("--host-loopback", 0)?);
    match proxy {
        Some(proxy) => {
            encoding.push(1);
            encoding.extend(proxy.ip().octets());
            encoding.extend(proxy.port().to_be_bytes());
        }
        None => encoding.push(0),
    }
    let guest_ipv6 = bytes(network, 11)?;
    if guest_ipv6.is_empty() {
        encoding.push(0);
    } else {
        let gateway_ipv6 = bytes(network, 13)?;
        let prefix = u8::try_from(integer(network, 12)?).map_err(|error| error.to_string())?;
        if guest_ipv6.len() != 16 || gateway_ipv6.len() != 16 || prefix > 128 {
            return Err("the snapshot IPv6 identity is invalid".to_owned());
        }
        encoding.push(1);
        encoding.extend(guest_ipv6);
        encoding.push(prefix);
        encoding.extend(gateway_ipv6);
    }
    encoding.push(if action("--network-ingress", 1)? == 0 {
        0
    } else if action("--host-loopback", 1)? == 0 {
        2
    } else {
        1
    });
    Ok(Policy {
        mode,
        active: default == 1 || !deny.is_empty(),
        encoding,
    })
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Rule {
    destination: Cidr,
    transport: u8,
    first: u16,
    last: u16,
}

fn rules(values: &BTreeMap<&str, Vec<&str>>, name: &str) -> Result<Vec<Rule>, String> {
    let mut rules = values
        .get(name)
        .into_iter()
        .flatten()
        .map(|value| {
            let split = if let Some(slash) = value.find('/') {
                value[slash..].find(':').map(|index| slash + index)
            } else if value.parse::<IpAddr>().is_ok() {
                None
            } else {
                value
                    .rmatch_indices(':')
                    .map(|(index, _)| index)
                    .find(|index| value[..*index].parse::<IpAddr>().is_ok())
            };
            let (destination, selector) = split.map_or((*value, None), |index| {
                (&value[..index], Some(&value[index + 1..]))
            });
            let destination = Cidr::parse_masked(destination)?;
            let selector: Vec<_> =
                selector.map_or_else(Vec::new, |value| value.split(':').collect());
            let (transport, port) = match selector.as_slice() {
                [] => (0, None),
                ["tcp"] => (1, None),
                ["udp"] => (2, None),
                ["icmp"] => (3, None),
                ["tcp", port] => (1, Some(*port)),
                ["udp", port] => (2, Some(*port)),
                _ => return Err(format!("invalid egress rule {value}")),
            };
            let parse = |value: &str| -> Result<u16, String> {
                value
                    .parse::<u16>()
                    .ok()
                    .filter(|value| *value != 0)
                    .ok_or_else(|| format!("invalid egress port {value}"))
            };
            let (first, last) = match port {
                None => (0, 0),
                Some(port) => match port.split_once('-') {
                    Some((first, last)) => (parse(first)?, parse(last)?),
                    None => {
                        let port = parse(port)?;
                        (port, port)
                    }
                },
            };
            if last < first {
                return Err("the egress port range is reversed".to_owned());
            }
            Ok(Rule {
                destination,
                transport,
                first,
                last,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    rules.sort_unstable();
    rules.dedup();
    Ok(rules)
}

fn append_rules(encoding: &mut Vec<u8>, rules: &[Rule]) -> Result<(), String> {
    encoding.extend((rules.len() as u64).to_be_bytes());
    for rule in rules {
        let destination = rule.destination.to_string();
        let (address, prefix) = destination
            .split_once('/')
            .ok_or("invalid canonical CIDR")?;
        match address
            .parse::<IpAddr>()
            .map_err(|error| error.to_string())?
        {
            IpAddr::V4(address) => {
                encoding.push(4);
                encoding.extend(address.octets());
            }
            IpAddr::V6(address) => {
                encoding.push(6);
                encoding.extend(address.octets());
            }
        }
        encoding.push(prefix.parse::<u8>().map_err(|error| error.to_string())?);
        let range = rule.first != rule.last;
        encoding.push(if range {
            rule.transport + 3
        } else {
            rule.transport
        });
        encoding.extend(rule.first.to_be_bytes());
        if range {
            encoding.extend(rule.last.to_be_bytes());
        }
    }
    Ok(())
}
