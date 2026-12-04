//! The fixed launch journal and the caller-saved VM's runtime record.

use std::fmt;
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::StateFile;
use super::files;
use super::locked::LockedState;
use crate::host::platform;
use crate::host::process::ProcessRef;
use crate::host::runtime::RuntimeIdentity;
use crate::host::snapshot::StorageGenerationId;
use crate::host::vm::{Prepared, SavedVm, VmDir, VmOutputs};
use crate::protocol::CAPABILITY_LEN;
use crate::{Error, Result};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::host::cli) struct LaunchJournal {
    pub(super) vm_dir: PathBuf,
    pub(super) capability: [u8; CAPABILITY_LEN],
    pub(super) log: PathBuf,
    pub(super) log_identity: (u64, u64),
    pub(super) outcome: PathBuf,
    pub(super) endpoint: String,
    pub(super) console: Option<String>,
    pub(super) runtime: RuntimeIdentity,
    pub(super) process: Option<ProcessRef>,
    /// Consuming launch identity, absent for cold and clone launches.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(in crate::host::cli) transaction: Option<StorageGenerationId>,
}

impl fmt::Debug for LaunchJournal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LaunchJournal")
            .field("vm_dir", &self.vm_dir)
            .field("log", &self.log)
            .field("log_identity", &self.log_identity)
            .field("outcome", &self.outcome)
            .field("endpoint", &self.endpoint)
            .field("console", &self.console)
            .field("runtime", &self.runtime)
            .field("process", &self.process)
            .finish_non_exhaustive()
    }
}

impl LaunchJournal {
    pub(super) fn prepared(
        state: &LockedState,
        prepared: &Prepared,
        runtime: &RuntimeIdentity,
    ) -> Result<Self> {
        let vm_dir = VmDir::open(state.dir())?;
        let VmOutputs {
            log,
            outcome,
            endpoint,
            console,
        } = prepared.outputs();
        if *log != vm_dir.path().join(StateFile::Log.name())
            || *outcome != vm_dir.path().join(StateFile::Outcome.name())
        {
            return Err(Error::other(
                "the prepared launch belongs to another sandbox directory",
            ));
        }
        platform::claim_log(prepared.log())
            .map_err(|error| Error::io("cannot claim the prepared VM log").with_source(error))?;
        let log_identity = platform::opened_file_identity(prepared.log())
            .map_err(|error| Error::io("cannot identify the prepared VM log").with_source(error))?;
        Ok(Self {
            vm_dir: vm_dir.path().to_path_buf(),
            capability: *prepared.capability().as_bytes(),
            log: log.clone(),
            log_identity,
            outcome: outcome.clone(),
            endpoint: endpoint.clone(),
            console: console.clone(),
            runtime: runtime.clone(),
            process: None,
            transaction: prepared.instance_transaction(),
        })
    }

    pub(in crate::host::cli) fn process(&self) -> Option<&ProcessRef> {
        self.process.as_ref()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RuntimeRecord {
    vm_dir: PathBuf,
    endpoint: String,
    capability: [u8; CAPABILITY_LEN],
    process: ProcessRef,
    runtime: RuntimeIdentity,
    /// The consuming launch's transaction, not its former source name.
    #[serde(deserialize_with = "Option::deserialize")]
    transaction: Option<StorageGenerationId>,
}

impl From<&SavedVm> for RuntimeRecord {
    fn from(saved: &SavedVm) -> Self {
        Self {
            vm_dir: saved.vm_dir.path().to_path_buf(),
            endpoint: saved.endpoint.clone(),
            capability: saved.capability,
            process: saved.process.clone(),
            runtime: saved.runtime.clone(),
            transaction: None,
        }
    }
}

impl LockedState {
    pub(in crate::host::cli) fn journal(&self) -> Result<Option<LaunchJournal>> {
        self.read_record(StateFile::Journal)
    }

    pub(in crate::host::cli) fn runtime(&self) -> Result<Option<SavedVm>> {
        let Some(record) = self.read_record::<RuntimeRecord>(StateFile::Runtime)? else {
            return Ok(None);
        };
        let vm_dir = VmDir::open(self.dir())?;
        #[cfg(target_os = "linux")]
        let instance = crate::host::cli::snapshots::transfer::anchor(self)
            .map_err(|error| Error::io(error.to_string()))?;
        #[cfg(target_os = "linux")]
        let moved = instance.as_ref().is_some_and(|instance| {
            record.vm_dir == instance.state && record.transaction == Some(instance.transaction)
        });
        #[cfg(not(target_os = "linux"))]
        let moved = false;
        if record.vm_dir != vm_dir.path() && !moved {
            return Err(Error::io(
                "the runtime record belongs to another sandbox directory",
            ));
        }
        #[cfg(target_os = "linux")]
        if let Some(anchor) = instance
            && record.transaction != Some(anchor.transaction)
        {
            return Err(Error::io(
                "the instance runtime belongs to another transaction",
            ));
        }
        Ok(Some(SavedVm {
            vm_dir,
            endpoint: record.endpoint,
            capability: record.capability,
            process: record.process,
            runtime: record.runtime,
        }))
    }

    pub(super) fn commit_runtime(
        &self,
        saved: &SavedVm,
        transaction: Option<StorageGenerationId>,
    ) -> Result<()> {
        let mut record = RuntimeRecord::from(saved);
        record.transaction = transaction;
        self.write_record(StateFile::Runtime, &record)
    }

    pub(super) fn capability(&self) -> Result<Option<[u8; CAPABILITY_LEN]>> {
        files::read(self, StateFile::Capability)?
            .map(|bytes| {
                bytes.try_into().map_err(|_| {
                    Error::io(format!(
                        "the sandbox capability must hold {CAPABILITY_LEN} bytes"
                    ))
                })
            })
            .transpose()
    }

    pub(super) fn read_record<T: DeserializeOwned>(&self, name: StateFile) -> Result<Option<T>> {
        files::read(self, name)?
            .map(|bytes| {
                serde_json::from_slice(&bytes).map_err(|error| {
                    Error::io(format!("cannot parse {}", self.path(name).display()))
                        .with_source(error)
                })
            })
            .transpose()
    }

    pub(super) fn write_record(&self, name: StateFile, record: &impl Serialize) -> Result<()> {
        let bytes = serde_json::to_vec(record).map_err(|error| {
            Error::io(format!("cannot serialize {}", self.path(name).display())).with_source(error)
        })?;
        files::replace(self, name, &bytes)
    }
}
