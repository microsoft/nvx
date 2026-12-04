//! Instance ownership transactions. Location is discovered, never recorded as a mutable phase.

mod fs;
mod retire;
#[cfg(test)]
mod tests;

use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use self::fs::{FileIdentity, HeldDir, OwnedFile, read_record, write_record};
use super::{LockedSnapshot, Name, Store};
use crate::ErrorCode;
use crate::host::cli::deadline::Deadline;
use crate::host::cli::store::{LockedState, StateDir, StateFile};
use crate::host::cli::{Exit, Result};
use crate::host::platform;
use crate::host::snapshot::{
    DESCRIPTION_FILE, KEY_FILE, OPENVMM_DIR, SnapshotKey, SnapshotTier, StorageGenerationId,
    StoredSnapshot, WorkloadArtifactId,
};

pub(in crate::host::cli) use retire::{cleanup, retire_source};

/// STATE's transaction anchor survives source retirement until terminal release.
pub(in crate::host::cli) const RECORD: &str = "restore-transfer.json";
/// The real artifact wrapper, retaining the key after its raw child is unpacked.
pub(in crate::host::cli) const SOURCE: &str = "instance-source";

/// Any durable arm is irreversible, including an arm on only one side.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::host::cli) enum Arm {
    NotArmed,
    LaunchArmed { log: FileIdentity },
}

/// A durable identity assertion, not a launch permit or deletion authority by itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::host::cli) struct Transfer {
    version: u32,
    pub(in crate::host::cli) transaction: StorageGenerationId,
    pub(in crate::host::cli) artifact: WorkloadArtifactId,
    name: Name,
    store: PathBuf,
    store_id: FileIdentity,
    pub(in crate::host::cli) state: PathBuf,
    state_id: FileIdentity,
    parent: PathBuf,
    parent_id: FileIdentity,
    wrapper_id: FileIdentity,
    raw_id: FileIdentity,
    files: Vec<OwnedFile>,
    pub(in crate::host::cli) arm: Arm,
}

impl Transfer {
    fn check(&self) -> Result {
        if self.version != 1
            || !self.state.is_absolute()
            || !self.store.is_absolute()
            || self.state.parent() != Some(self.parent.as_path())
            || self.state.starts_with(&self.store)
            || self.store.starts_with(&self.state)
            || [self.state_id, self.parent_id, self.wrapper_id, self.raw_id]
                .iter()
                .any(|id| id.0 != self.store_id.0)
        {
            return Err(invalid("the transfer's locations or devices are invalid"));
        }
        let names: Vec<_> = self.files.iter().map(|file| file.name.as_str()).collect();
        if names
            != [
                KEY_FILE,
                DESCRIPTION_FILE,
                "manifest.bin",
                "memory.bin",
                "state.bin",
            ]
            && names
                != [
                    KEY_FILE,
                    DESCRIPTION_FILE,
                    "manifest.bin",
                    "memory.bin",
                    "scratch.img",
                    "state.bin",
                ]
        {
            return Err(invalid("the transfer's fixed file inventory is invalid"));
        }
        if self
            .files
            .iter()
            .any(|file| file.identity.0 != self.store_id.0)
        {
            return Err(invalid("a transfer file is on another device"));
        }
        Ok(())
    }

    /// Compares transaction authority before consulting reusable upper inode identities.
    fn same(&self, other: &Self) -> bool {
        let mut left = self.clone();
        let mut right = other.clone();
        left.arm = Arm::NotArmed;
        right.arm = Arm::NotArmed;
        left == right
    }

    fn merge(&mut self, other: &Self) -> Result {
        if !self.same(other) {
            return Err(invalid(
                "the transfer records disagree about transaction authority",
            ));
        }
        match (&self.arm, &other.arm) {
            (Arm::LaunchArmed { log: a }, Arm::LaunchArmed { log: b }) if a != b => {
                return Err(invalid("the armed records name different launch logs"));
            }
            (_, Arm::LaunchArmed { .. }) => self.arm = other.arm.clone(),
            _ => {}
        }
        Ok(())
    }

    fn state_directory(&self, state: &LockedState) -> Result<HeldDir> {
        state.directory()?;
        if state.dir() != self.state {
            return Err(invalid("the transfer belongs to another sandbox"));
        }
        let directory = HeldDir::open(state.dir())?;
        directory.require(self.state_id)?;
        let parent = HeldDir::open_parent(&self.parent)?;
        parent.require(self.parent_id)?;
        Ok(directory)
    }

    fn receipt_name(&self) -> String {
        format!("{}.json", crate::hex::hex(self.name.to_string().as_bytes()))
    }

    fn key_matches(&self, wrapper: &HeldDir) -> Result<bool> {
        let bytes = wrapper.read(KEY_FILE, SnapshotKey::MAX_LEN as u64)?;
        let key = SnapshotKey::from_bytes(&bytes)?;
        Ok(key
            .workload()
            .is_some_and(|workload| workload.artifact_id == self.artifact))
    }
}

/// The result of reconciliation cannot be used to launch a second VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::host::cli) enum Reconciled {
    Returned,
    Cancelled,
    Spent,
}

/// A moved, non-cloneable source. Only its initial preparation may produce a launch permit.
#[derive(Debug)]
pub(in crate::host::cli) struct OwnedInstance {
    pub(in crate::host::cli) transfer: Transfer,
}

impl LockedSnapshot<'_> {
    fn receipts(&self) -> Result<HeldDir> {
        self.store.check()?;
        HeldDir::open(self.store.transfers.dir())
    }

    fn receipt(&self) -> Result<Option<Transfer>> {
        let name = format!("{}.json", crate::hex::hex(self.name.to_string().as_bytes()));
        let record: Option<Transfer> = read_record(&self.receipts()?, &name)?;
        if let Some(record) = &record {
            record.check()?;
            if record.name != self.name
                || record.store
                    != std::fs::canonicalize(self.store.root.dir()).map_err(Exit::from_os_error)?
            {
                return Err(invalid(
                    "the consumed-name receipt belongs to a different name or store",
                ));
            }
            HeldDir::open(self.store.root.dir())?.require(record.store_id)?;
        }
        Ok(record)
    }

    /// Absence is synced under the same name lock before it grants name reuse (R7).
    pub(in crate::host::cli) fn require_unreserved(&self) -> Result {
        if let Some(record) = self.receipt()? {
            return Err(Exit::error(
                ErrorCode::Unavailable,
                format!(
                    "snapshot {} is consumed by sandbox {}",
                    self.name,
                    record.state.display()
                ),
            ));
        }
        self.receipts()?.sync()
    }

    fn compare(&self, expected: &Transfer) -> Result<Option<Transfer>> {
        let current = self.receipt()?;
        if current
            .as_ref()
            .is_some_and(|current| !current.same(expected))
        {
            return Ok(None);
        }
        Ok(current)
    }

    /// Called only after terminal STATE-side work, or with R3's narrowly scoped gone proof.
    fn release(&self, expected: &Transfer) -> Result {
        let Some(current) = self.compare(expected)? else {
            return self.receipts()?.sync();
        };
        let directory = self.receipts()?;
        // Re-read immediately before unlink; the caller still owns this name's lock.
        if self.receipt()?.as_ref() != Some(&current) {
            return Err(invalid("the consumed-name receipt changed during release"));
        }
        fs::remove_record(&directory, &current.receipt_name(), &current)?;
        directory.sync()
    }

    /// Creates both NotArmed records before moving the whole real artifact. Never copies.
    pub(in crate::host::cli) fn transfer(&self, state: &LockedState) -> Result<OwnedInstance> {
        self.require_unreserved()?;
        let state_directory = HeldDir::open(state.dir())?;
        state.directory()?;
        for name in [
            RECORD,
            SOURCE,
            OPENVMM_DIR,
            StateFile::Config.name(),
            StateFile::Journal.name(),
            StateFile::Runtime.name(),
            StateFile::CapturePlan.name(),
        ] {
            state_directory.absent(name)?;
        }
        let store = HeldDir::open(self.store.root.dir())?;
        let entries = HeldDir::open(self.store.entries.dir())?;
        let wrapper = HeldDir::open(&self.dir)?;
        let snapshot = StoredSnapshot::open(&wrapper.path)?;
        if snapshot.key().tier() != SnapshotTier::InstanceCheckpoint {
            return Err(invalid("owned transfer requires instance-checkpoint"));
        }
        let raw = HeldDir::open(&wrapper.child(OPENVMM_DIR))?;
        let mut files = Vec::new();
        for name in [KEY_FILE, DESCRIPTION_FILE] {
            files.push(OwnedFile::inspect(&wrapper, name, None)?);
        }
        for artifact in snapshot.manifest().artifacts() {
            files.push(OwnedFile::inspect(&raw, artifact.name, artifact.length)?);
        }
        let canonical_state = std::fs::canonicalize(state.dir()).map_err(Exit::from_os_error)?;
        let parent = HeldDir::open_parent(
            canonical_state
                .parent()
                .expect("a state directory has a parent"),
        )?;
        let record = Transfer {
            version: 1,
            transaction: StorageGenerationId::random()?,
            artifact: snapshot
                .key()
                .workload()
                .expect("instance has workload metadata")
                .artifact_id,
            name: self.name.clone(),
            store: std::fs::canonicalize(self.store.root.dir()).map_err(Exit::from_os_error)?,
            store_id: store.identity()?,
            state: canonical_state,
            state_id: state_directory.identity()?,
            parent: parent.path.clone(),
            parent_id: parent.identity()?,
            wrapper_id: wrapper.identity()?,
            raw_id: raw.identity()?,
            files,
            arm: Arm::NotArmed,
        };
        record.check()?;
        self.require_unreserved()?;
        write_record(&self.receipts()?, &record.receipt_name(), None, &record)?;
        write_record(&state_directory, RECORD, None, &record)?;
        record.state_directory(state)?;
        wrapper.check()?;
        entries.rename(
            self.dir.file_name().unwrap(),
            &state_directory,
            SOURCE.as_ref(),
        )?;
        entries.sync()?;
        state_directory.sync()?;
        let wrapper = HeldDir::open(&state_directory.child(SOURCE))?;
        wrapper.require(record.wrapper_id)?;
        wrapper.rename(OPENVMM_DIR.as_ref(), &state_directory, OPENVMM_DIR.as_ref())?;
        wrapper.sync()?;
        state_directory.sync()?;
        Ok(OwnedInstance { transfer: record })
    }
}

/// Reads the anchor, including any interrupted owned replacement; malformed data fails closed.
pub(in crate::host::cli) fn anchor(state: &LockedState) -> Result<Option<Transfer>> {
    let directory = HeldDir::open(state.dir())?;
    let record: Option<Transfer> = read_record(&directory, RECORD)?;
    if let Some(record) = &record {
        record.check()?;
        record.state_directory(state)?;
    }
    Ok(record)
}

/// A return is possible only with two complete NotArmed records and never-launched evidence.
pub(in crate::host::cli) fn reconcile(state: &LockedState) -> Result<Reconciled> {
    let Some(mut record) = anchor(state)? else {
        return Err(invalid("instance ownership has no transaction anchor"));
    };
    let store = match Store::open(&record.store) {
        Ok(store) => store,
        Err(_) => {
            cleanup(state, &record)?;
            return Ok(Reconciled::Spent);
        }
    };
    let named = store.lock(&record.name, Deadline::after(0.0))?;
    let own = named.compare(&record)?;
    if let Some(receipt) = &own {
        record.merge(receipt)?;
    }
    if record.arm != Arm::NotArmed || own.is_none() {
        drop(named);
        cleanup(state, &record)?;
        return Ok(Reconciled::Spent);
    }
    let directory = record.state_directory(state)?;
    for name in [
        StateFile::Journal.name(),
        StateFile::Runtime.name(),
        StateFile::CapturePlan.name(),
        "openvmm-capture",
        "capture",
    ] {
        directory
            .absent(name)
            .map_err(|_| invalid("NotArmed ownership contradicts launch or capture evidence"))?;
    }
    let packed = std::fs::symlink_metadata(&named.dir);
    let wrapper = match HeldDir::open(&directory.child(SOURCE)) {
        Ok(wrapper) => Some(wrapper),
        Err(error) if error.code() == Some(ErrorCode::NotFound) => None,
        Err(error) => return Err(error),
    };
    if packed.is_ok() {
        // This is the initial unmoved artifact, or an exact completed return, not inode discovery.
        if wrapper.is_some() {
            return Err(invalid("both the named source and a STATE source exist"));
        }
        directory.absent(OPENVMM_DIR)?;
        let packed = HeldDir::open(&named.dir)?;
        verify_complete(&record, &packed, None)?;
        finish_state(state, &record)?;
        named.release(&record)?;
        return Ok(Reconciled::Cancelled);
    }
    if let Err(error) = packed
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(Exit::from_os_error(error));
    }
    let wrapper =
        wrapper.ok_or_else(|| invalid("neither packed nor unpacked source can be proved"))?;
    let unpacked = match HeldDir::open(&directory.child(OPENVMM_DIR)) {
        Ok(raw) => Some(raw),
        Err(error) if error.code() == Some(ErrorCode::NotFound) => None,
        Err(error) => return Err(error),
    };
    verify_complete(&record, &wrapper, unpacked.as_ref())?;
    if let Some(raw) = unpacked {
        raw.check()?;
        directory.rename(OPENVMM_DIR.as_ref(), &wrapper, OPENVMM_DIR.as_ref())?;
        directory.sync()?;
        wrapper.sync()?;
    }
    // R4 is checked again at the actual no-replace return, with the source-name lock held.
    let receipt = named
        .compare(&record)?
        .ok_or_else(|| invalid("the source reservation was released; checkpoint forfeited"))?;
    if receipt.arm != Arm::NotArmed {
        return Err(invalid("the source was armed; checkpoint forfeited"));
    }
    let entries = HeldDir::open(named.store.entries.dir())?;
    entries.absent(named.dir.file_name().unwrap().to_str().unwrap())?;
    record.state_directory(state)?;
    wrapper.check()?;
    directory.rename(SOURCE.as_ref(), &entries, named.dir.file_name().unwrap())?;
    directory.sync()?;
    entries.sync()?;
    finish_state(state, &record)?;
    named.release(&record)?;
    Ok(Reconciled::Returned)
}

fn verify_complete(record: &Transfer, wrapper: &HeldDir, unpacked: Option<&HeldDir>) -> Result {
    wrapper.require(record.wrapper_id)?;
    if !record.key_matches(wrapper)? {
        return Err(invalid("the source key has a different artifact ID"));
    }
    let packed;
    let raw = match unpacked {
        Some(raw) => {
            wrapper.inventory(&[KEY_FILE, DESCRIPTION_FILE])?;
            raw
        }
        None => {
            wrapper.inventory(&[KEY_FILE, DESCRIPTION_FILE, OPENVMM_DIR])?;
            packed = HeldDir::open(&wrapper.child(OPENVMM_DIR))?;
            &packed
        }
    };
    raw.require(record.raw_id)?;
    raw.inventory(
        &record.files[2..]
            .iter()
            .map(|file| file.name.as_str())
            .collect::<Vec<_>>(),
    )?;
    for file in &record.files {
        file.verify(
            if [KEY_FILE, DESCRIPTION_FILE].contains(&file.name.as_str()) {
                wrapper
            } else {
                raw
            },
            1,
        )?;
    }
    Ok(())
}

/// Removes only this transaction's launchable configuration and anchors, STATE-side first.
pub(in crate::host::cli) fn finish_state(state: &LockedState, record: &Transfer) -> Result {
    let directory = record.state_directory(state)?;
    let config = fs::optional_json(&directory, StateFile::Config.name())?;
    if let Some(config) = config {
        if !carries(&config, record.transaction)? {
            return Err(invalid(
                "the sandbox configuration belongs to a different transaction",
            ));
        }
        directory.remove(StateFile::Config.name())?;
    }
    fs::remove_record(&directory, RECORD, record)?;
    directory.sync()
}

/// Retained outside STATE until the final matched release (also after local deprovision).
pub(in crate::host::cli) struct Release {
    record: Transfer,
}

impl Release {
    pub(in crate::host::cli) fn after_cleanup(state: &LockedState) -> Result<Option<Self>> {
        let Some(record) = anchor(state)? else {
            return Ok(None);
        };
        cleanup(state, &record)?;
        finish_state(state, &record)?;
        Ok(Some(Self { record }))
    }

    /// Never recreates STATE if the store is unavailable (R10).
    pub(in crate::host::cli) fn release(self) -> Result {
        let result = (|| {
            let store = Store::open(&self.record.store)?;
            store
                .lock(&self.record.name, Deadline::after(10.0))?
                .release(&self.record)
        })();
        result.map_err(|error| {
            Exit::error(
                error.code().unwrap_or(ErrorCode::Io),
                format!("deprovisioned; consumed-name receipt not released: {error}"),
            )
        })
    }
}

impl Store {
    /// Runs before provisioning a new STATE, never while another lifecycle lock is held (R8).
    pub(in crate::host::cli) fn reconcile_transfer(&self, name: &Name) -> Result {
        let record = {
            let named = self.lock(name, Deadline::after(10.0))?;
            named.receipt()?
        };
        let Some(record) = record else { return Ok(()) };
        let parent = HeldDir::open_parent(&record.parent)?;
        if parent.identity()?.0 != record.parent_id.0 {
            return Err(invalid(
                "the recorded STATE parent is on a different device",
            ));
        }
        match std::fs::symlink_metadata(&record.state) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let named = self.lock(name, Deadline::after(10.0))?;
                parent.check()?;
                parent.absent(record.state.file_name().unwrap().to_str().unwrap())?;
                named.release(&record)
            }
            Err(error) => Err(Exit::from_os_error(error)),
            Ok(_) => {
                let state = StateDir::open(&record.state)?.inspect_lock()?;
                let named = self.lock(name, Deadline::after(10.0))?;
                if named.compare(&record)?.is_none() {
                    return Ok(());
                }
                let directory = HeldDir::open(state.dir())?;
                if directory.identity()?.0 != record.state_id.0 {
                    return Err(invalid("the recorded STATE is on a different device"));
                }
                if read_record(&directory, RECORD)?
                    .is_some_and(|anchor| anchor.transaction == record.transaction)
                {
                    return Ok(());
                }
                for name in [
                    StateFile::Config.name(),
                    StateFile::Journal.name(),
                    StateFile::CapturePlan.name(),
                    RECORD,
                ] {
                    if let Some(value) = fs::optional_json(&directory, name)?
                        && carries(&value, record.transaction)?
                    {
                        return Ok(());
                    }
                }
                for wrapper in [directory.child(SOURCE), directory.child("capture")] {
                    match HeldDir::open(&wrapper) {
                        Ok(wrapper) => {
                            if record.key_matches(&wrapper)? {
                                return Ok(());
                            }
                        }
                        Err(error) if error.code() == Some(ErrorCode::NotFound) => {}
                        Err(error) => return Err(error),
                    }
                }
                named.release(&record)
            }
        }
    }
}

fn carries(value: &serde_json::Value, transaction: StorageGenerationId) -> Result<bool> {
    let transaction =
        serde_json::to_value(transaction).map_err(|error| invalid(error.to_string()))?;
    fn contains(value: &serde_json::Value, target: &serde_json::Value) -> bool {
        value == target
            || match value {
                serde_json::Value::Object(fields) => {
                    fields.values().any(|value| contains(value, target))
                }
                serde_json::Value::Array(values) => {
                    values.iter().any(|value| contains(value, target))
                }
                _ => false,
            }
    }
    Ok(contains(value, &transaction))
}

fn invalid(message: impl Into<String>) -> Exit {
    Exit::error(ErrorCode::Io, message)
}
