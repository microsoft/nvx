//! The opt-in tokens of a capture-capable workload boot.
//!
//! Disabled boots carry neither token. Enabled boots carry exactly
//! `nvx_workload_snapshots=1` and `nvx_workload_snapshot_hook=HEX`, where `HEX` is the
//! lowercase hexadecimal encoding of a UTF-8 shell command. An explicitly empty hook starts no
//! process; an absent hook is an error. Quotes and unencoded command text are not accepted.
//!
//! The codec's [`MAX_WORKLOAD_HOOK_LEN`] is an upper bound of 512 decoded UTF-8 bytes, not a
//! reachable CLI hook limit. The hex-encoded hook must fit together with all other NVX-rendered
//! tokens and the terminating NUL in the rendered command line's 1,024-byte budget,
//! `COMMAND_LINE_BUDGET`. Workload-snapshot provisioning will check this by rendering the full
//! command line; the codec bound alone does not establish that a hook fits.

use super::{ProtocolError, cmdline, violation};
use crate::hex::{hex, parse_hex};

/// Name of the opt-in parameter, whose sole value is `1`.
pub const ENABLED_PARAMETER: &str = "nvx_workload_snapshots";
/// Name of the required hook parameter, whose value may be empty.
pub const HOOK_PARAMETER: &str = "nvx_workload_snapshot_hook";
/// The two parameter names, for boot routes that must refuse either token.
pub const PARAMETERS: [&str; 2] = [ENABLED_PARAMETER, HOOK_PARAMETER];
/// Codec upper bound in UTF-8 bytes before hex encoding, also subject to the module's rendered
/// command-line budget.
pub const MAX_WORKLOAD_HOOK_LEN: usize = 512;

/// An explicit workload-snapshot opt-in and its required runtime repair command.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct WorkloadSnapshotConfig {
    /// Whether the boot must create a private workload freezer.
    pub enabled: bool,
    /// The shell command, or `None` only when disabled. An empty command starts no process.
    pub hook: Option<String>,
}

impl WorkloadSnapshotConfig {
    /// Reads exact names with [`cmdline::init_tokens`], refusing bare names, duplicates, partial
    /// pairs, noncanonical hex, non-UTF-8 commands, NULs and hooks longer than the shared limit.
    pub fn parse(command_line: &[u8]) -> Result<Self, ProtocolError> {
        let mut enabled = false;
        let mut hook = None;
        for token in cmdline::init_tokens(command_line) {
            let Some((name, value)) = cmdline::boot_parameter(&PARAMETERS, token)? else {
                continue;
            };
            if name == ENABLED_PARAMETER {
                if enabled {
                    return Err(cmdline::repeated_parameter(name));
                }
                cmdline::require_value(name, value, "1")?;
                enabled = true;
            } else {
                if hook.is_some() {
                    return Err(cmdline::repeated_parameter(name));
                }
                hook = Some(decode_hook(value)?);
            }
        }
        let config = Self { enabled, hook };
        config.check()?;
        Ok(config)
    }

    /// Renders neither token when disabled, or the enabled token and canonical hook token.
    pub fn tokens(&self) -> Result<Vec<String>, ProtocolError> {
        self.check()?;
        Ok(match &self.hook {
            None => Vec::new(),
            Some(hook) => vec![
                format!("{ENABLED_PARAMETER}=1"),
                format!("{HOOK_PARAMETER}={}", hex(hook.as_bytes())),
            ],
        })
    }

    /// Checks the paired opt-in and hook presence, and the decoded command's bounds.
    fn check(&self) -> Result<(), ProtocolError> {
        if self.enabled != self.hook.is_some() {
            return Err(violation(
                "workload snapshots need both nvx_workload_snapshots=1 and \
                 nvx_workload_snapshot_hook (an empty value starts no process)",
            ));
        }
        if let Some(hook) = &self.hook
            && (hook.len() > MAX_WORKLOAD_HOOK_LEN || hook.contains('\0'))
        {
            return Err(violation(format!(
                "the workload snapshot hook must contain at most {MAX_WORKLOAD_HOOK_LEN} \
                 UTF-8 bytes without a NUL before hex encoding"
            )));
        }
        Ok(())
    }
}

/// Decodes the bounded canonical hex value without accepting a NUL or invalid UTF-8.
fn decode_hook(value: &[u8]) -> Result<String, ProtocolError> {
    let malformed = || {
        violation(format!(
            "nvx_workload_snapshot_hook must encode at most {MAX_WORKLOAD_HOOK_LEN} UTF-8 \
             bytes as lowercase hexadecimal without a NUL"
        ))
    };
    if value.len() > MAX_WORKLOAD_HOOK_LEN * 2 || value.iter().any(u8::is_ascii_uppercase) {
        return Err(malformed());
    }
    let bytes = value
        .chunks(2)
        .map(|pair| parse_hex::<1>(pair).map(|[byte]| byte))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(malformed)?;
    if bytes.contains(&0) {
        return Err(malformed());
    }
    String::from_utf8(bytes).map_err(|_| malformed())
}

#[cfg(test)]
mod tests;
