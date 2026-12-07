//! Retirement recognition is not request adoption or permission to finish a capture.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{CapturePlan, LockedState, StateFile};
use crate::host::cli::store::StateDir;
use crate::host::platform;
use crate::host::process::{BootId, Opened, Process, ProcessRef};
use crate::host::runtime::Hypervisor;
use crate::host::snapshot::WorkloadArtifactId;
use crate::{Error, Result};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::host::cli) struct RetiringProducer {
    pub(in crate::host::cli) process: ProcessRef,
    pub(in crate::host::cli) artifact_id: WorkloadArtifactId,
    pub(in crate::host::cli) a_raw_mono_ns: u64,
}

impl RetiringProducer {
    #[allow(
        dead_code,
        reason = "request adoption is enabled after the producer pin"
    )]
    pub(in crate::host::cli) fn follows_request(&self, send_time: u64) -> bool {
        self.a_raw_mono_ns >= send_time
    }
}

#[cfg(target_os = "linux")]
pub(in crate::host::cli) fn capture_monotonic_ns() -> Result<u64> {
    let time = nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC)
        .map_err(|error| Error::io("cannot read the capture clock").with_source(error))?;
    u64::try_from(time.tv_sec())
        .ok()
        .and_then(|seconds| seconds.checked_mul(1_000_000_000))
        .zip(u64::try_from(time.tv_nsec()).ok())
        .and_then(|(seconds, nanos)| seconds.checked_add(nanos))
        .ok_or_else(|| Error::io("CLOCK_MONOTONIC is out of range"))
}

impl LockedState {
    /// Recognizes a sealed launch even if its observing CLI died before named publication.
    pub(in crate::host::cli) fn retiring_producer(
        &self,
    ) -> crate::host::cli::Result<Option<RetiringProducer>> {
        let Some(plan) = self.capture_plan()? else {
            return Ok(None);
        };
        self.retiring_from_plan(&plan).map_err(|error| {
            crate::host::cli::Exit::error(
                crate::ErrorCode::VmmIndeterminate,
                format!("cannot validate capture retirement: {error}"),
            )
        })
    }

    fn retiring_from_plan(&self, plan: &CapturePlan) -> Result<Option<RetiringProducer>> {
        if let Some(retiring) = &plan.retiring {
            if let Some(saved) = self.runtime()? {
                plan.check_producer(&saved)?;
            }
            check_binding(plan, self)?;
            return Ok(Some(retiring.clone()));
        }
        let Some(bytes) = super::super::files::read(self, StateFile::Outcome)? else {
            return Ok(None);
        };
        let report = match serde_json::from_slice::<Value>(&bytes) {
            Ok(report) => report,
            Err(error) => {
                return self.invalid_report_after_exit(
                    plan,
                    Error::io("the capture outcome is malformed").with_source(error),
                );
            }
        };
        // Ordinary reports remain the responsibility of their existing readers.
        if report.get("retirement").is_none() {
            return Ok(None);
        }
        let pending = match crate::host::report::pending_capture(&report) {
            Ok(Some(pending)) => pending,
            Ok(None) => return Ok(None),
            Err(error) => return self.invalid_report_after_exit(plan, error),
        };
        let failed = || Error::io("the sealed capture report is malformed");
        if bytes.len() > 4096
            || report.get("schema_version").and_then(Value::as_u64) != Some(1)
            || report.get("backend").and_then(Value::as_str) != Some("kvm")
            || !report
                .get("instance_id")
                .and_then(Value::as_str)
                .is_some_and(|id| crate::hex::is_lower_hex(id, 32))
            || report.get("retirement").and_then(Value::as_str) != Some("pending")
            || report.pointer("/outcome/operation").and_then(Value::as_str) != Some("capture")
            || report.pointer("/outcome/category").and_then(Value::as_str) != Some("success")
            || report
                .pointer("/outcome/status_code")
                .and_then(Value::as_i64)
                != Some(0)
            || !report.get("network_policy").is_some_and(Value::is_object)
            || plan.context.hypervisor != Hypervisor::Kvm
        {
            return Err(failed());
        }
        const TEARDOWN: [&str; 7] = [
            "guest_workload_stopped",
            "vm_stopped",
            "openvmm_process_terminated",
            "virtiofs_released",
            "network_released",
            "temporary_storage_removed",
            "control_channels_closed",
        ];
        let teardown = report
            .get("teardown")
            .and_then(Value::as_object)
            .ok_or_else(failed)?;
        if teardown.len() != TEARDOWN.len()
            || TEARDOWN
                .iter()
                .any(|name| !teardown.get(*name).is_some_and(Value::is_null))
        {
            return Err(failed());
        }
        let process = pending.producer;
        let saved = self
            .runtime()?
            .ok_or_else(|| Error::io("the sealed capture lost its runtime record"))?;
        plan.check_producer(&saved)?;
        if process != saved.process {
            return Err(Error::io(
                "the sealed capture report belongs to another producer",
            ));
        }
        if process.boot
            != BootId::current().map_err(|error| {
                Error::io("cannot identify the capture producer's boot").with_source(error)
            })?
        {
            return Ok(None);
        }
        let a_raw_mono_ns = pending.a_raw_mono_ns;
        let uppers = &pending.uppers;
        let scratch = match &plan.context.capture.disks {
            crate::host::config::DiskCapture::Live { scratch, .. } => scratch.is_some(),
            _ => unreachable!("the capture plan's disks are live"),
        };
        if uppers.len() != 1 + usize::from(scratch)
            || !uppers.contains_key("memory.bin")
            || scratch != uppers.contains_key("scratch.img")
        {
            return Err(failed());
        }
        check_binding(plan, self)?;
        if matches!(
            Process::open(&process)
                .map_err(|error| Error::io("cannot check the sealed producer").with_source(error))?,
            Opened::Running(_)
        ) {
            check_artifacts(plan, self, pending.raw_directory.pair(), uppers)?;
        }
        Ok(Some(RetiringProducer {
            process,
            artifact_id: plan.artifact_id(),
            a_raw_mono_ns,
        }))
    }

    fn invalid_report_after_exit(
        &self,
        plan: &CapturePlan,
        error: Error,
    ) -> Result<Option<RetiringProducer>> {
        if let Some(saved) = self.runtime()? {
            plan.check_producer(&saved)?;
        }
        if plan.process.is_some() {
            match plan.prove_exit(self) {
                // After exit and original-log release the report grants no authority.
                Ok(()) => return Ok(None),
                Err(proof) if proof.kind() == crate::ErrorKind::StillRunning => {}
                Err(proof) => return Err(proof),
            }
        }
        Err(error)
    }
}

impl StateDir {
    /// A lock-free cue only; signalling still requires locked launch and artifact validation.
    pub(in crate::host::cli) fn may_be_retiring(&self) -> Result<bool> {
        let Some(bytes) = super::super::files::read(self, StateFile::CapturePlan)? else {
            return Ok(false);
        };
        let plan: Value = serde_json::from_slice(&bytes).map_err(|error| {
            Error::io("cannot inspect the capture retirement cue").with_source(error)
        })?;
        if plan.get("retiring").is_some_and(|value| !value.is_null()) {
            return Ok(true);
        }
        let Some(bytes) = super::super::files::read(self, StateFile::Outcome)? else {
            return Ok(false);
        };
        Ok(serde_json::from_slice::<Value>(&bytes)
            .ok()
            .is_some_and(|report| report.get("retirement").is_some()))
    }
}

fn check_artifacts(
    plan: &CapturePlan,
    state: &LockedState,
    raw_identity: (u64, u64),
    uppers: &std::collections::BTreeMap<String, crate::host::report::UpperIdentity>,
) -> Result<()> {
    use crate::host::snapshot::{OPENVMM_DIR, WORKLOAD_CAPTURE_DIR, WORKLOAD_OUTPUT_DIR};

    let mut candidates = vec![
        state.dir().join(WORKLOAD_CAPTURE_DIR),
        state.dir().join(WORKLOAD_OUTPUT_DIR).join(OPENVMM_DIR),
    ];
    if let Some(publication) = &plan.publication {
        candidates.push(
            publication
                .store
                .join("staging")
                .join(publication.staging.as_str())
                .join(OPENVMM_DIR),
        );
        candidates.push(
            publication
                .store
                .join("snapshots")
                .join(crate::hex::hex(publication.name.to_string().as_bytes()))
                .join(OPENVMM_DIR),
        );
    }
    for directory in candidates {
        match std::fs::symlink_metadata(&directory) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(Error::io("cannot find sealed capture artifacts").with_source(error));
            }
            Ok(_) => {}
        }
        let failed =
            |error| Error::io("cannot inspect sealed capture artifacts").with_source(error);
        if let Some(problem) = platform::check_snapshot_dir(&directory).map_err(failed)? {
            return Err(Error::io(format!("the sealed raw directory {problem}")));
        }
        if platform::file_identity(&directory).map_err(failed)? != raw_identity {
            return Err(Error::io("the sealed raw directory was replaced"));
        }
        for (name, expected) in uppers {
            let file = platform::open_regular(&directory.join(name)).map_err(failed)?;
            if platform::opened_file_identity(&file).map_err(failed)? != expected.pair()
                || file.metadata().map_err(failed)?.len() != expected.length
            {
                return Err(Error::io(
                    "the sealed capture upper was replaced or resized",
                ));
            }
        }
        return Ok(());
    }
    Err(Error::io(
        "the live sealed capture has no owned artifact directory",
    ))
}

fn check_binding(plan: &CapturePlan, state: &LockedState) -> Result<()> {
    if plan.vm_dir != state.dir()
        || platform::file_identity(&state.path(StateFile::Log)).map_err(|error| {
            Error::io("cannot identify the retiring producer's log").with_source(error)
        })? != plan.log_identity
    {
        return Err(Error::io("the retiring producer does not own this STATE"));
    }
    state
        .directory()
        .map_err(|error| Error::io(error.to_string()))?;
    #[cfg(target_os = "linux")]
    match crate::host::cli::snapshots::transfer::anchor(state)
        .map_err(|error| Error::io(error.to_string()))?
    {
        Some(anchor) => {
            let crate::host::cli::snapshots::transfer::Arm::LaunchArmed { log } = anchor.arm else {
                return Err(Error::io("a retiring instance has no durable arm"));
            };
            plan.check_instance(anchor.transaction, log)?;
        }
        None if plan.transaction.is_some() => {
            return Err(Error::io("the retiring instance lost its transaction"));
        }
        None => {}
    }
    Ok(())
}
