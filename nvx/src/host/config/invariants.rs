//! The invariant settings of a template that its key holds beyond its machine, and the check of
//! their names and values.

use std::collections::BTreeMap;

use crate::error::{Error, Result};

#[cfg(test)]
mod tests;

/// The invariant settings of a template that its key holds beyond its machine, such as the
/// isolation and resource settings of its guest, by name: what its adapter fixes for the
/// template and every clone of it, and no restore changes.
///
/// A name is 1 to [`MAX_NAME_LEN`](Self::MAX_NAME_LEN) bytes of lowercase ASCII letters, digits,
/// `.`, `-`, and `_`, which starts with a letter, and a value 0 to
/// [`MAX_VALUE_LEN`](Self::MAX_VALUE_LEN) printable ASCII characters, spaces included. A template
/// holds at most [`MAX_SETTINGS`](Self::MAX_SETTINGS) of them, in the order of their names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Invariants(BTreeMap<String, String>);

impl Invariants {
    /// Most settings of a template.
    pub const MAX_SETTINGS: usize = 64;
    /// Longest name of a setting, in bytes.
    pub const MAX_NAME_LEN: usize = 64;
    /// Longest value of a setting, in bytes.
    pub const MAX_VALUE_LEN: usize = 256;

    /// Returns no settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the settings with `name` set to `value`, which replaces any earlier value of
    /// `name`.
    ///
    /// Fails with [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) for a name or a value
    /// of another form than the [type](Self) allows, and for a new setting beyond
    /// [`MAX_SETTINGS`](Self::MAX_SETTINGS).
    pub fn with(mut self, name: &str, value: &str) -> crate::Result<Self> {
        check_setting(name, value).map_err(Error::unsupported)?;
        if !self.0.contains_key(name) && self.0.len() == Self::MAX_SETTINGS {
            return Err(Error::unsupported(format!(
                "a template holds at most {} invariant settings",
                Self::MAX_SETTINGS
            )));
        }
        self.0.insert(name.to_owned(), value.to_owned());
        Ok(self)
    }

    /// Returns the value of the setting `name`, if the settings hold it.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// Returns the settings, in the order of their names.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// Returns the number of settings.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns whether there are no settings.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl serde::Serialize for Invariants {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&self.0, serializer)
    }
}

impl<'de> serde::Deserialize<'de> for Invariants {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let settings = <BTreeMap<String, String> as serde::Deserialize>::deserialize(deserializer)?;
        settings
            .into_iter()
            .try_fold(Self::new(), |settings, (name, value)| {
                settings.with(&name, &value)
            })
            .map_err(serde::de::Error::custom)
    }
}

/// Explains why `name` and `value` are not an invariant setting, if they are not.
pub(in crate::host) fn check_setting(name: &str, value: &str) -> Result<(), String> {
    let name_valid = (1..=Invariants::MAX_NAME_LEN).contains(&name.len())
        && name.starts_with(|first: char| first.is_ascii_lowercase())
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-' | b'_')
        });
    if !name_valid {
        return Err(format!(
            "invariant setting {name:?} must be named by 1 to {} lowercase ASCII letters, digits, \
             '.', '-', or '_', starting with a letter",
            Invariants::MAX_NAME_LEN
        ));
    }
    if value.len() > Invariants::MAX_VALUE_LEN
        || !value.bytes().all(|byte| (0x20..0x7f).contains(&byte))
    {
        return Err(format!(
            "the value of invariant setting {name:?} must hold at most {} printable ASCII \
             characters",
            Invariants::MAX_VALUE_LEN
        ));
    }
    Ok(())
}
