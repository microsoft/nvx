//! The blockless guest settings owned by the CLI, beside the library's root and view tokens.

use crate::host::filesystem::ExportPlan;
use crate::host::sandbox::{
    has_kernel_separator, parse_named_workload_identity, parse_workload_id,
};
use crate::protocol::cmdline::Parameter;
use crate::protocol::export::SHARE;
use crate::{Error, Result};

/// Refusal of a workload identity that the caller's tokens name more than once.
const REPEATED_IDENTITY: &str = "a workload identity may be specified only once";

/// The name of the token that gives the blockless mode, which the CLI renders.
const MODE: &str = "nvx_mode";
/// The other name that the caller's tokens may give the blockless mode with.
const LIFECYCLE: &str = "nvx_lifecycle";
/// The name of the token that gives the workload identity as `UID:GID`, which the CLI renders.
const IDENTITY: &str = "nvx_identity";
/// The name of the token that gives the workload's UID, beside [`WORKLOAD_GID`].
const WORKLOAD_UID: &str = "nvx_workload_uid";
/// The name of the token that gives the workload's GID, beside [`WORKLOAD_UID`].
const WORKLOAD_GID: &str = "nvx_workload_gid";

/// The name of the token with which `nvx sandbox` hands the guest's init to the init of its
/// layered root, whose boot tokens a run never renders.
const SANDBOX: &str = "nvx_sandbox";

/// Renders both blockless modes and the planned boot binds, keeping other caller tokens.
///
/// The caller's tokens give each of the CLI's settings at most once: the blockless mode, with
/// `nvx_mode=` or `nvx_lifecycle=`, and the workload identity, with `nvx_identity=` or both of
/// `nvx_workload_uid=` and `nvx_workload_gid=`. A repeated one is refused, never resolved, and
/// `nvx_identity=` beside either of the others repeats the identity. They hold no `nvx_share`
/// token, with or without a value and in any dash spelling: the guest binds each that it reads,
/// and only the export's rows bind its shares, at the targets that its plan checked. Nor do they
/// hold an `nvx_sandbox` token, in any of those forms: `nvx_sandbox=1` hands the guest to the init
/// of a layered root, which needs the root's boot tokens, so that no run boots with it.
pub(super) fn render(command_line: &str, export: Option<&ExportPlan>) -> Result<String> {
    let (mut mode, mut uid, mut gid, mut identity) = (None, None, None, None);
    let mut caller = String::new();
    let mut tokens = Vec::new();
    for part in command_line.split_inclusive(|ch: char| ch.is_ascii_whitespace()) {
        let token = part.trim_ascii_end();
        let (name, value) = token.split_once('=').unwrap_or((token, ""));
        let parameter = Parameter {
            name: name.as_bytes(),
            value: None,
        };
        if parameter.is_named(SHARE) {
            return Err(Error::unsupported(format!(
                "{name} is owned by the run --mount option"
            )));
        }
        if parameter.is_named(SANDBOX) {
            return Err(Error::unsupported(format!(
                "{name} is owned by nvx sandbox, whose layered root a run does not boot"
            )));
        }
        let (setting, repeated) = match name {
            MODE | LIFECYCLE => (&mut mode, "the blockless mode may be specified only once"),
            WORKLOAD_UID => (&mut uid, REPEATED_IDENTITY),
            WORKLOAD_GID => (&mut gid, REPEATED_IDENTITY),
            IDENTITY => (&mut identity, REPEATED_IDENTITY),
            _ => {
                caller.push_str(part);
                continue;
            }
        };
        if setting.replace(value).is_some() {
            return Err(Error::unsupported(repeated));
        }
        caller.push_str(&part[token.len()..]);
    }
    let mode = mode.unwrap_or("one-shot");
    if !matches!(mode, "one-shot" | "managed") {
        return Err(Error::unsupported(
            "blockless mode must be one-shot or managed",
        ));
    }
    let identity = match (uid, gid, identity) {
        (None, None, None) => None,
        (None, None, Some(identity)) => Some(parse_named_workload_identity(IDENTITY, identity)?),
        (Some(uid), Some(gid), None) => Some((
            parse_workload_id(WORKLOAD_UID, uid)?,
            parse_workload_id(WORKLOAD_GID, gid)?,
        )),
        (_, _, Some(_)) => return Err(Error::unsupported(REPEATED_IDENTITY)),
        (Some(_), None, None) | (None, Some(_), None) => {
            return Err(Error::unsupported("a workload needs both its UID and GID"));
        }
    };
    tokens.push(format!("{MODE}={mode}"));
    if let Some((uid, gid)) = identity {
        tokens.push(format!("{IDENTITY}={uid}:{gid}"));
    }
    if let Some(export) = export {
        for (row, bind) in export.guest_table().into_iter().zip(&export.binds) {
            if [&row.source, &row.target]
                .into_iter()
                .any(|text| has_kernel_separator(text) || text.contains([',', '\\', '=']))
            {
                return Err(Error::unsupported(
                    "a planned boot share's source and target must each fit one kernel token",
                ));
            }
            let child = &export.children[bind.child];
            let file = if bind.source.is_empty() {
                child.file
            } else {
                let path = child.root.join(&bind.source);
                std::fs::metadata(&path)
                    .map_err(|error| {
                        Error::io(format!("cannot inspect boot share {}", path.display()))
                            .with_source(error)
                    })?
                    .is_file()
            };
            let access = if row.read_only { "ro" } else { "rw" };
            let kind = if file { ",file" } else { "" };
            tokens.push(format!(
                "{SHARE}={},{},{access}{kind}",
                row.source, row.target
            ));
        }
    }
    if !caller.is_empty() {
        tokens.insert(0, caller);
    }
    Ok(tokens.join(" "))
}

#[cfg(test)]
mod tests;
