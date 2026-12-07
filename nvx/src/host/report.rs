//! OpenVMM's outcome report of a VM.
//!
//! OpenVMM writes a final outcome, or an immutable successful capture with retirement pending.
//! [`read`] summarizes it without free-form fields; pending teardown is not an exit proof.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use crate::{Error, Result};

/// Summary of an outcome report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// Category of the VM's outcome, such as `success`.
    pub category: Option<String>,
    /// Status code of the VM's outcome.
    pub status_code: Option<i64>,
    /// Whether every teardown step completed; `None` while capture retirement is pending.
    pub teardown_complete: Option<bool>,
}

/// Exact teardown steps shared by final and pending producer reports.
pub(in crate::host) const TEARDOWN_FIELDS: [&str; 7] = [
    "guest_workload_stopped",
    "vm_stopped",
    "openvmm_process_terminated",
    "virtiofs_released",
    "network_released",
    "temporary_storage_removed",
    "control_channels_closed",
];

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
/// The producer's observed filesystem object identity.
pub(in crate::host) struct FileIdentity {
    /// Filesystem device identifier.
    pub(in crate::host) device: u64,
    /// File identifier within that device.
    pub(in crate::host) inode: u64,
}

#[cfg_attr(
    not(feature = "cli"),
    allow(
        dead_code,
        reason = "identity pairs are consumed by CLI lifecycle proofs"
    )
)]
impl FileIdentity {
    /// Returns the pair used by the platform's identity checks.
    pub(in crate::host) fn pair(&self) -> (u64, u64) {
        (self.device, self.inode)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
/// Identity and exact published length of a captured upper.
pub(in crate::host) struct UpperIdentity {
    /// Filesystem device identifier.
    pub(in crate::host) device: u64,
    /// File identifier within that device.
    pub(in crate::host) inode: u64,
    /// Complete upper length in bytes.
    pub(in crate::host) length: u64,
}

#[cfg_attr(
    not(feature = "cli"),
    allow(
        dead_code,
        reason = "identity pairs are consumed by CLI lifecycle proofs"
    )
)]
impl UpperIdentity {
    /// Returns the pair used by the platform's identity checks.
    pub(in crate::host) fn pair(&self) -> (u64, u64) {
        (self.device, self.inode)
    }
}

#[derive(Clone, Debug)]
/// A structurally validated report, not a launch-bound seal or an exit proof.
#[cfg_attr(
    not(feature = "cli"),
    allow(
        dead_code,
        reason = "host-only readers validate this payload without using lifecycle identities"
    )
)]
pub(in crate::host) struct PendingCapture {
    /// Original process and boot that published the raw capture.
    pub(in crate::host) producer: crate::host::process::ProcessRef,
    /// Absolute same-boot CLOCK_MONOTONIC acknowledgement time.
    pub(in crate::host) a_raw_mono_ns: u64,
    /// Published raw directory's identity.
    pub(in crate::host) raw_directory: FileIdentity,
    /// Only memory.bin and optional paired scratch.img.
    pub(in crate::host) uppers: BTreeMap<String, UpperIdentity>,
}

/// Validates the one pending shape without granting launch, exit or publication authority.
pub(in crate::host) fn pending_capture(report: &Value) -> Result<Option<PendingCapture>> {
    if report.get("retirement").is_none() {
        return Ok(None);
    }
    let invalid = || Error::io("the pending capture outcome report is malformed");
    let root = report.as_object().ok_or_else(invalid)?;
    const FIELDS: [&str; 11] = [
        "schema_version",
        "instance_id",
        "backend",
        "outcome",
        "network_policy",
        "teardown",
        "retirement",
        "producer",
        "a_raw_mono_ns",
        "raw_directory",
        "uppers",
    ];
    if root.len() != FIELDS.len()
        || FIELDS.iter().any(|field| !root.contains_key(*field))
        || report["schema_version"].as_u64() != Some(1)
        || !matches!(report["backend"].as_str(), Some("kvm" | "auto"))
        || !report["instance_id"].as_str().is_some_and(|id| {
            id.len() == 32
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        })
        || report["retirement"].as_str() != Some("pending")
    {
        return Err(invalid());
    }
    let outcome = report["outcome"].as_object().ok_or_else(invalid)?;
    if outcome.len() != 3
        || outcome.get("operation").and_then(Value::as_str) != Some("capture")
        || outcome.get("category").and_then(Value::as_str) != Some("success")
        || outcome.get("status_code").and_then(Value::as_i64) != Some(0)
    {
        return Err(invalid());
    }
    let policy = report["network_policy"].as_object().ok_or_else(invalid)?;
    const POLICY: [&str; 6] = [
        "status",
        "status_code",
        "mode",
        "allow_rule_count",
        "deny_rule_count",
        "host_loopback",
    ];
    if policy.len() != POLICY.len()
        || POLICY.iter().any(|field| !policy.contains_key(*field))
        || !matches!(policy["status"].as_str(), Some("applied" | "not-requested"))
        || policy["status_code"].as_u64() != Some(0)
        || !matches!(
            policy["mode"].as_str(),
            Some("none" | "allow-all" | "rules")
        )
        || !matches!(
            policy["host_loopback"].as_str(),
            Some("none" | "allow" | "deny")
        )
        || policy["allow_rule_count"].as_u64().is_none()
        || policy["deny_rule_count"].as_u64().is_none()
    {
        return Err(invalid());
    }
    let teardown = report["teardown"].as_object().ok_or_else(invalid)?;
    if teardown.len() != TEARDOWN_FIELDS.len()
        || TEARDOWN_FIELDS
            .iter()
            .any(|name| !teardown.get(*name).is_some_and(Value::is_null))
    {
        return Err(invalid());
    }
    let producer: crate::host::process::ProcessRef =
        serde_json::from_value(report["producer"].clone())
            .map_err(|error| invalid().with_source(error))?;
    if producer.pid == 0
        || report["producer"]
            .as_object()
            .is_none_or(|value| value.len() != 3)
    {
        return Err(invalid());
    }
    let raw_directory = serde_json::from_value(report["raw_directory"].clone())
        .map_err(|error| invalid().with_source(error))?;
    let uppers: BTreeMap<String, UpperIdentity> = serde_json::from_value(report["uppers"].clone())
        .map_err(|error| invalid().with_source(error))?;
    if !uppers.contains_key("memory.bin")
        || uppers.is_empty()
        || uppers.len() > 2
        || uppers.iter().any(|(name, upper)| {
            !matches!(name.as_str(), "memory.bin" | "scratch.img") || upper.length == 0
        })
    {
        return Err(invalid());
    }
    Ok(Some(PendingCapture {
        producer,
        a_raw_mono_ns: report["a_raw_mono_ns"].as_u64().ok_or_else(invalid)?,
        raw_directory,
        uppers,
    }))
}

/// Reads the report at `path`, or returns `Ok(None)` if it is missing.
///
/// An unreadable or malformed report fails with [`ErrorKind::Io`](crate::ErrorKind::Io),
/// retaining the underlying filesystem or JSON error.
pub fn read(path: &Path) -> Result<Option<Report>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(
                Error::io(format!("cannot read outcome report {}", path.display()))
                    .with_source(error),
            );
        }
    };
    let report: Value = serde_json::from_slice(&bytes).map_err(|error| {
        Error::io(format!("cannot parse outcome report {}", path.display())).with_source(error)
    })?;
    let pending = pending_capture(&report)?.is_some();
    let mut summary = Report::default();
    if let Some(outcome) = report.get("outcome") {
        summary.category = outcome
            .get("category")
            .and_then(Value::as_str)
            .map(str::to_owned);
        summary.status_code = outcome.get("status_code").and_then(Value::as_i64);
    }
    if !pending && let Some(teardown) = report.get("teardown").and_then(Value::as_object) {
        let complete = teardown.values().all(|step| step.as_bool() == Some(true));
        summary.teardown_complete = Some(complete);
    }
    Ok(Some(summary))
}

#[cfg(test)]
mod tests;
