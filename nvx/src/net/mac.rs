//! Validated unicast addresses for guest network interfaces.

use std::fmt;

/// A nonzero unicast MAC address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacAddress(
    /// The validated six octets.
    [u8; 6],
);

impl MacAddress {
    /// Checks the octets, refusing zero, multicast and broadcast addresses.
    pub fn new(octets: [u8; 6]) -> Result<Self, String> {
        if octets == [0; 6] || octets[0] & 1 != 0 {
            return Err("a guest MAC address must be nonzero and unicast".to_owned());
        }
        Ok(Self(octets))
    }

    /// Parses six two-digit hexadecimal octets separated by colons.
    pub fn parse(value: &str) -> Result<Self, String> {
        let invalid = || format!("{value:?} is not a six-octet colon-separated MAC address");
        if value.len() != 17 || !value.is_ascii() {
            return Err(invalid());
        }
        let mut parts = value.split(':');
        let mut octets = [0; 6];
        for octet in &mut octets {
            let part = parts.next().ok_or_else(invalid)?;
            if part.len() != 2 || !part.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            *octet = u8::from_str_radix(part, 16).map_err(|_| invalid())?;
        }
        if parts.next().is_some() {
            return Err(invalid());
        }
        Self::new(octets)
    }

    /// Returns the six validated octets.
    pub fn octets(self) -> [u8; 6] {
        self.0
    }
}

impl fmt::Display for MacAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, octet) in self.0.iter().enumerate() {
            if index != 0 {
                formatter.write_str(":")?;
            }
            write!(formatter, "{octet:02x}")?;
        }
        Ok(())
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for MacAddress {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for MacAddress {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <String as serde::Deserialize>::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests;
