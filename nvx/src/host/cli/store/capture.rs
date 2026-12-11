//! The durable ownership of one capture-capable launch, never a recovery publication request.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{LockedState, StateFile};
use crate::host::cli::snapshots::{Name, StagingName};
use crate::host::config::DiskCapture;
use crate::host::platform;
use crate::host::process::ProcessRef;
use crate::host::snapshot::CaptureContext;
use crate::host::snapshot::StorageGenerationId;
use crate::host::vm::SavedVm;
use crate::{Error, Result};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::host::cli) struct CapturePlan {
    format: u32,
    vm_dir: PathBuf,
    log_identity: (u64, u64),
    #[serde(deserialize_with = "Option::deserialize")]
    pub(in crate::host::cli) process: Option<ProcessRef>,
    pub(in crate::host::cli) context: CaptureContext,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(in crate::host::cli) publication: Option<CapturePublication>,
    /// The original consuming launch, absent for cold/clone captures.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(in crate::host::cli) transaction: Option<StorageGenerationId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::host::cli) struct CapturePublication {
    pub(in crate::host::cli) store: PathBuf,
    pub(in crate::host::cli) name: Name,
    pub(in crate::host::cli) staging: StagingName,
    /// Only instance publication reserves these identities before guest contact.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(in crate::host::cli) owned: Option<CaptureOwnership>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::host::cli) struct CaptureOwnership {
    pub(in crate::host::cli) staging: (u64, u64),
    pub(in crate::host::cli) output: crate::host::snapshot::InstanceOutputIdentity,
    pub(in crate::host::cli) abandoned: bool,
}

impl CapturePlan {
    pub(super) fn new(
        state: &LockedState,
        context: CaptureContext,
        log_identity: (u64, u64),
        transaction: Option<StorageGenerationId>,
    ) -> Result<Self> {
        let plan = Self {
            format: 1,
            vm_dir: state.dir().to_owned(),
            log_identity,
            process: None,
            context,
            publication: None,
            transaction,
        };
        plan.check(state)?;
        Ok(plan)
    }

    fn check(&self, state: &LockedState) -> Result<()> {
        #[cfg(target_os = "linux")]
        let moved = crate::host::cli::snapshots::transfer::anchor(state)
            .map_err(|error| Error::io(error.to_string()))?
            .is_some_and(|record| {
                self.vm_dir == record.state && self.transaction == Some(record.transaction)
            });
        #[cfg(not(target_os = "linux"))]
        let moved = false;
        if self.format != 1
            || self.vm_dir != state.dir() && !moved
            || !matches!(self.context.capture.disks, DiskCapture::Live { .. })
        {
            return Err(Error::io("the sandbox capture plan is malformed"));
        }
        if self
            .publication
            .as_ref()
            .is_some_and(|publication| !publication.store.is_absolute())
        {
            return Err(Error::io(
                "the capture publication must name an absolute store",
            ));
        }
        self.context.capture.check()
    }

    #[cfg(target_os = "linux")]
    pub(in crate::host::cli) fn check_instance(
        &self,
        transaction: StorageGenerationId,
        log: (u64, u64),
    ) -> Result<()> {
        if self.transaction != Some(transaction) || self.log_identity != log {
            return Err(Error::io(
                "the instance capture plan belongs to another launch",
            ));
        }
        Ok(())
    }

    pub(in crate::host::cli) fn prove_exit(&self, state: &LockedState) -> Result<()> {
        if self.vm_dir != state.dir() {
            return Err(Error::io("the capture plan is not this STATE's"));
        }
        if let Some(process) = &self.process
            && matches!(
                crate::host::process::Process::open(process)
                    .map_err(
                        |error| Error::io("cannot check the capture producer").with_source(error)
                    )?,
                crate::host::process::Opened::Running(_)
            )
        {
            return Err(Error::new(
                crate::ErrorKind::StillRunning,
                "the capture producer is still running",
            ));
        }
        if platform::log_claim_held(&state.path(StateFile::Log), self.log_identity).map_err(
            |error| Error::io("cannot check the original capture log").with_source(error),
        )? {
            return Err(Error::new(
                crate::ErrorKind::StillRunning,
                "the original capture log is still held",
            ));
        }
        Ok(())
    }

    pub(in crate::host::cli) fn check_live(&self, saved: &SavedVm) -> Result<()> {
        if self.publication.is_some()
            || self.process.as_ref() != Some(&saved.process)
            || self.context.runtime != saved.runtime
            || self.vm_dir != saved.vm_dir.path()
            || platform::file_identity(&saved.vm_dir.path().join(StateFile::Log.name()))
                .map_err(|error| Error::io("cannot identify the capture log").with_source(error))?
                != self.log_identity
        {
            return Err(Error::io(
                "the capture plan does not belong to the running sandbox",
            ));
        }
        Ok(())
    }
}

impl LockedState {
    pub(in crate::host::cli) fn capture_plan(&self) -> Result<Option<CapturePlan>> {
        let plan = self.read_record::<CapturePlan>(StateFile::CapturePlan)?;
        if let Some(plan) = &plan {
            plan.check(self)?;
        }
        Ok(plan)
    }

    pub(in crate::host::cli) fn write_capture_plan(&self, plan: &CapturePlan) -> Result<()> {
        plan.check(self)?;
        self.write_record(StateFile::CapturePlan, plan)
    }

    pub(in crate::host::cli) fn remove_capture_plan(&self) -> Result<()> {
        super::files::remove(self, StateFile::CapturePlan)
    }
}
