//! Instance ownership transactions. Location is discovered, never recorded as a mutable phase.

pub(in crate::host::cli) mod fs;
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

pub(in crate::host::cli) use retire::{cleanup, retire_source, retire_upper_aliases};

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
    /// Retained after runtime cleanup so retirement always names the original launch.
    #[serde(deserialize_with = "Option::deserialize")]
    process: Option<crate::host::process::ProcessRef>,
    /// Assigned with the arm, so released recovery can remove even unreadable owned config.
    #[serde(deserialize_with = "Option::deserialize")]
    configuration: Option<OwnedFile>,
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
        left.process = None;
        right.process = None;
        left.configuration = None;
        right.configuration = None;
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
        match (&self.process, &other.process) {
            (Some(a), Some(b)) if a != b => {
                return Err(invalid(
                    "the transfer records name different original processes",
                ));
            }
            (None, Some(process)) => self.process = Some(process.clone()),
            _ => {}
        }
        match (&self.configuration, &other.configuration) {
            (Some(a), Some(b)) if a != b => {
                return Err(invalid(
                    "the transfer records name different imported configurations",
                ));
            }
            (None, Some(configuration)) => self.configuration = Some(configuration.clone()),
            _ => {}
        }
        Ok(())
    }

    fn state_directory(&self, state: &LockedState) -> Result<HeldDir> {
        if state.dir() != self.state {
            return Err(invalid("the transfer belongs to another sandbox"));
        }
        let directory = self.local_directory(state)?;
        let parent = HeldDir::open_parent(&self.parent)?;
        parent.require(self.parent_id)?;
        Ok(directory)
    }

    /// A moved original directory may only forfeit/clean locally; its canonical rights stay gone.
    fn local_directory(&self, state: &LockedState) -> Result<HeldDir> {
        state.directory()?;
        let directory = HeldDir::open(state.dir())?;
        directory.require(self.state_id)?;
        let parent = HeldDir::open_parent(state.dir().parent().expect("STATE has a parent"))?;
        if parent.identity()?.0 != self.store_id.0 {
            return Err(invalid(
                "the local instance STATE parent is on a different device",
            ));
        }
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
    /// Only the initial move constructs this authority; records cannot reconstruct it.
    _initial: (),
}

impl LockedSnapshot<'_> {
    /// The initial transaction inspects metadata without clone authority, before creating STATE.
    pub(in crate::host::cli) fn inspect_instance(&self) -> Result<StoredSnapshot> {
        let snapshot = self.inspect()?;
        if snapshot.key().tier() != SnapshotTier::InstanceCheckpoint {
            return Err(invalid("consuming restore requires instance-checkpoint"));
        }
        Ok(snapshot)
    }

    fn receipts(&self) -> Result<HeldDir> {
        self.check()?;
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

    /// Read-only inspection grants neither reuse nor a new reservation.
    pub(in crate::host::cli) fn require_unreserved(&self) -> Result {
        if let Some(record) = self.receipt()? {
            return Err(Exit::error(
                ErrorCode::Unavailable,
                format!(
                    "snapshot {} is consumed by sandbox {}; stop and deprovision that sandbox \
                     to release the name, never delete retained STATE",
                    self.name,
                    record.state.display()
                ),
            ));
        }
        Ok(())
    }

    /// Absence is synced under the same name lock before it grants name reuse (R7).
    pub(in crate::host::cli) fn sync_unreserved(&self) -> Result {
        self.require_unreserved()?;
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
        HeldDir::open(self.store.root.dir())?.require(expected.store_id)?;
        let Some(current) = self.compare(expected)? else {
            return self.receipts()?.sync();
        };
        let directory = self.receipts()?;
        // Re-read immediately before unlink; the caller still owns this name's lock.
        if self.receipt()?.as_ref() != Some(&current) {
            return Err(invalid("the consumed-name receipt changed during release"));
        }
        fs::remove_record(&directory, &current.receipt_name(), &current)
    }

    /// Creates both NotArmed records before moving the whole real artifact. Never copies.
    pub(in crate::host::cli) fn transfer(&self, state: &LockedState) -> Result<OwnedInstance> {
        self.transfer_checked(state, None)
    }

    pub(in crate::host::cli) fn transfer_from(
        &self,
        state: &LockedState,
        source: &crate::host::cli::sandbox::state::Source,
    ) -> Result<OwnedInstance> {
        let crate::host::cli::sandbox::state::SourceMode::Instance {
            artifact_id,
            transfer_id,
        } = source.mode
        else {
            return Err(invalid("consuming transfer requires an instance source"));
        };
        if source.snapshot != self.name || source.store != self.store.root.dir() {
            return Err(invalid(
                "consuming transfer changed its source name or store",
            ));
        }
        self.transfer_checked(state, Some((artifact_id, transfer_id)))
    }

    fn transfer_checked(
        &self,
        state: &LockedState,
        expected: Option<(WorkloadArtifactId, StorageGenerationId)>,
    ) -> Result<OwnedInstance> {
        platform::durability::phase("transfer");
        self.require_unreserved()?;
        let state_directory = HeldDir::open(state.dir())?;
        state.directory()?;
        state_directory.inventory(&[StateFile::Lock.name()])?;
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
        if expected
            .is_some_and(|(artifact, _)| snapshot.key().workload().unwrap().artifact_id != artifact)
        {
            return Err(invalid(
                "the named instance no longer matches the restore source",
            ));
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
            transaction: match expected {
                Some((_, transaction)) => transaction,
                None => StorageGenerationId::random()?,
            },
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
            process: None,
            configuration: None,
        };
        record.check()?;
        parent.sync()?;
        self.sync_unreserved()?;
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
        Ok(OwnedInstance {
            transfer: record,
            _initial: (),
        })
    }
}

/// Reads the anchor, including any interrupted owned replacement; malformed data fails closed.
pub(in crate::host::cli) fn anchor(state: &LockedState) -> Result<Option<Transfer>> {
    let directory = HeldDir::open(state.dir())?;
    let record: Option<Transfer> = read_record(&directory, RECORD)?;
    if let Some(record) = &record {
        record.check()?;
        record.local_directory(state)?;
    }
    Ok(record)
}

/// Classifies before legacy recovery, including unreadable config and missing-anchor evidence.
pub(in crate::host::cli) fn is_instance(state: &LockedState) -> Result<bool> {
    if anchor(state)?.is_some() {
        return Ok(true);
    }
    let directory = HeldDir::open(state.dir())?;
    if directory
        .names()?
        .iter()
        .any(|name| name == SOURCE || name.starts_with(&format!(".{RECORD}.")))
    {
        return Err(invalid(
            "instance ownership evidence has no readable transaction anchor",
        ));
    }
    if let Some(config) = fs::optional_json(&directory, StateFile::Config.name())?
        && config
            .get("source_mode")
            .and_then(|mode| mode.get("Instance"))
            .is_some()
    {
        return Err(invalid(
            "instance-checkpoint configuration has no transaction anchor; source is spent or released",
        ));
    }
    for name in [
        StateFile::Journal.name(),
        StateFile::Runtime.name(),
        StateFile::CapturePlan.name(),
    ] {
        if fs::optional_json(&directory, name)?
            .and_then(|value| value.get("transaction").cloned())
            .is_some_and(|transaction| !transaction.is_null())
        {
            return Err(invalid(
                "instance launch evidence has no transaction anchor; legacy cleanup is forbidden",
            ));
        }
    }
    if std::fs::symlink_metadata(directory.child(OPENVMM_DIR).join("resume.claim")).is_ok() {
        return Err(invalid(
            "a claimed instance source has no transaction anchor",
        ));
    }
    Ok(false)
}

/// Generic restart never reacquires a consuming source or silently boots cold.
pub(in crate::host::cli) fn refuse_restart(state: &LockedState) -> Result {
    if is_instance(state)? {
        return Err(Exit::error(
            ErrorCode::SandboxExited,
            "instance source is spent; explicitly restore a successor checkpoint",
        ));
    }
    Ok(())
}

pub(in crate::host::cli) fn check_launch(
    state: &LockedState,
    prepared: &crate::host::vm::Prepared,
) -> Result {
    match (anchor(state)?, prepared.instance_transaction()) {
        (None, None) => Ok(()),
        (Some(record), Some(transaction))
            if record.transaction == transaction
                && matches!(record.arm, Arm::LaunchArmed { log }
                if platform::opened_file_identity(prepared.log()).is_ok_and(|id| id == log)) =>
        {
            Ok(())
        }
        _ => Err(invalid(
            "only an initial typed instance preparation may begin an armed launch",
        )),
    }
}

pub(in crate::host::cli) fn check_journal(
    state: &LockedState,
    transaction: Option<StorageGenerationId>,
    log: (u64, u64),
) -> Result {
    match (anchor(state)?, transaction) {
        (Some(record), Some(transaction))
            if transaction == record.transaction && record.arm == (Arm::LaunchArmed { log }) =>
        {
            Ok(())
        }
        (None, None) => Ok(()),
        _ => Err(invalid(
            "instance launch journal contradicts its transaction or original log",
        )),
    }
}

/// A return is possible only with two complete NotArmed records and never-launched evidence.
pub(in crate::host::cli) fn reconcile(state: &LockedState) -> Result<Reconciled> {
    let Some(mut record) = anchor(state)? else {
        return Err(invalid("instance ownership has no transaction anchor"));
    };
    if state.dir() != record.state {
        cleanup(state, &record)?;
        return Ok(Reconciled::Spent);
    }
    if record.arm != Arm::NotArmed {
        cleanup(state, &record)?;
        return Ok(Reconciled::Spent);
    }
    let store = match Store::open(&record.store) {
        Ok(store) => store,
        Err(_) => {
            cleanup(state, &record)?;
            return Ok(Reconciled::Spent);
        }
    };
    let named = store.lock(&record.name, Deadline::after(10.0))?;
    let own = named.compare(&record)?;
    if let Some(receipt) = &own {
        record.merge(receipt)?;
    }
    if record.arm != Arm::NotArmed || own.is_none() {
        drop(named);
        if let Some(previous) = anchor(state)?
            && previous != record
        {
            write_record(
                &record.state_directory(state)?,
                RECORD,
                Some(&previous),
                &record,
            )?;
        }
        cleanup(state, &record)?;
        return Ok(Reconciled::Spent);
    }
    platform::durability::phase("instance-return");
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
        packed.sync()?;
        HeldDir::open(named.store.entries.dir())?.sync()?;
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

pub(in crate::host::cli) fn retained_message(state: &LockedState, error: &Exit) -> String {
    format!(
        "retained for safe reconciliation: {error}; stop the sandbox if running, then \
         deprovision STATE {} with nvx sandbox deprovision; never delete this STATE",
        state.dir().display(),
    )
}

impl OwnedInstance {
    /// Reopens only the transferred STATE identities; never a source-name lookup.
    pub(in crate::host::cli) fn metadata(&self, state: &LockedState) -> Result<StoredSnapshot> {
        let record = &self.transfer;
        let directory = record.state_directory(state)?;
        let wrapper = HeldDir::open(&directory.child(SOURCE))?;
        let raw = HeldDir::open(&directory.child(OPENVMM_DIR))?;
        verify_complete(record, &wrapper, Some(&raw))?;
        StoredSnapshot::open_instance(&wrapper.path, &raw.path).map_err(Into::into)
    }

    /// Rechecks the original name's receipt, never its current artifact.
    pub(in crate::host::cli) fn require_reservation(&self) -> Result {
        self.transfer.require_reservation()
    }

    /// Only Preflight can construct the private arming authority.
    pub(in crate::host::cli) fn arm(
        &mut self,
        state: &LockedState,
        log: &std::fs::File,
        _: &crate::host::cli::sandbox::instance::ArmAuthority,
    ) -> Result {
        let record = &self.transfer;
        if record.arm != Arm::NotArmed || anchor(state)?.as_ref() != Some(record) {
            return Err(invalid("instance transfer was already armed or changed"));
        }
        let store = Store::open(&record.store)?;
        let named = store.lock(&record.name, Deadline::after(10.0))?;
        if named.receipt()?.as_ref() != Some(record) {
            return Err(invalid(
                "instance transfer reservation was released or changed",
            ));
        }
        let mut armed = record.clone();
        let log_identity = platform::opened_file_identity(log).map_err(Exit::from_os_error)?;
        if platform::file_identity(&state.path(StateFile::Log)).map_err(Exit::from_os_error)?
            != log_identity
        {
            return Err(invalid(
                "the original instance launch log was substituted before arm",
            ));
        }
        armed.arm = Arm::LaunchArmed { log: log_identity };
        armed.configuration = Some(OwnedFile::inspect(
            &record.state_directory(state)?,
            StateFile::Config.name(),
            None,
        )?);
        write_record(
            &named.receipts()?,
            &record.receipt_name(),
            Some(record),
            &armed,
        )?;
        write_record(
            &record.state_directory(state)?,
            RECORD,
            Some(record),
            &armed,
        )?;
        self.transfer = armed;
        Ok(())
    }
}

impl Transfer {
    pub(in crate::host::cli) fn require_reservation(&self) -> Result {
        let store = Store::open(&self.store)?;
        let named = store.lock(&self.name, Deadline::after(10.0))?;
        let receipt = named
            .compare(self)?
            .ok_or_else(|| invalid("instance source reservation is released"))?;
        let mut merged = self.clone();
        merged.merge(&receipt)?;
        Ok(())
    }

    pub(in crate::host::cli) fn source(&self) -> crate::host::cli::sandbox::state::Source {
        crate::host::cli::sandbox::state::Source {
            snapshot: self.name.clone(),
            store: self.store.clone(),
            mode: crate::host::cli::sandbox::state::SourceMode::Instance {
                artifact_id: self.artifact,
                transfer_id: self.transaction,
            },
        }
    }

    pub(in crate::host::cli) fn upper(&self, name: &str) -> Option<&OwnedFile> {
        self.files.iter().find(|file| file.name == name)
    }

    pub(in crate::host::cli) fn record_process(
        &mut self,
        state: &LockedState,
        process: &crate::host::process::ProcessRef,
    ) -> Result {
        let previous = anchor(state)?.ok_or_else(|| invalid("instance launch lost its anchor"))?;
        if &previous != self || self.arm == Arm::NotArmed || self.process.is_some() {
            return Err(invalid(
                "instance launch process cannot be recorded twice or before arm",
            ));
        }
        let mut next = self.clone();
        next.process = Some(process.clone());
        write_record(&self.state_directory(state)?, RECORD, Some(self), &next)?;
        *self = next;
        Ok(())
    }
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
    let directory = record.local_directory(state)?;
    cleanup_endpoints(state, record, record.arm == Arm::NotArmed)?;
    if let Some(expected) = &record.configuration {
        match directory.open_file(StateFile::Config.name(), false) {
            Ok(file) => {
                expected.verify_file(&file, 1)?;
                directory.remove(StateFile::Config.name())?;
            }
            Err(error) if error.code() == Some(ErrorCode::NotFound) => {}
            Err(error) => return Err(error),
        }
    } else if let Some(config) = fs::optional_json(&directory, StateFile::Config.name())? {
        if !carries(&config, record.transaction)? {
            return Err(invalid(
                "the sandbox configuration belongs to a different transaction",
            ));
        }
        directory.remove(StateFile::Config.name())?;
    }
    fs::remove_record(&directory, RECORD, record)
}

/// Fixed endpoints belong to this transaction's private, never-shared STATE namespace.
pub(in crate::host::cli) fn cleanup_endpoints(
    state: &LockedState,
    record: &Transfer,
    never_launched: bool,
) -> Result {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let directory = record.local_directory(state)?;
    for name in ["restore-ready.sock", "console.sock"] {
        let metadata = match std::fs::symlink_metadata(directory.child(name)) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(Exit::from_os_error(error)),
        };
        if !metadata.file_type().is_socket()
            || metadata.uid() != nix::unistd::Uid::effective().as_raw()
            || metadata.nlink() != 1
        {
            return Err(invalid("a substituted instance endpoint is retained"));
        }
        directory.remove(name)?;
    }
    let probe = format!(".nvx-instance-link-probe-{}", record.transaction);
    if std::fs::symlink_metadata(directory.child(&probe)).is_ok() {
        OwnedFile::inspect(&directory, &probe, Some(0))?.verify(&directory, 1)?;
        directory.remove(&probe)?;
    }
    if never_launched {
        match directory.open_file(StateFile::Log.name(), false) {
            Ok(log) => {
                let id = platform::opened_file_identity(&log).map_err(Exit::from_os_error)?;
                if platform::log_claim_held(&state.path(StateFile::Log), id)
                    .map_err(Exit::from_os_error)?
                {
                    return Err(Exit::error(
                        ErrorCode::StillRunning,
                        "unarmed instance's launch log is unexpectedly held",
                    ));
                }
                OwnedFile::inspect(&directory, StateFile::Log.name(), None)?;
                directory.remove(StateFile::Log.name())?;
            }
            Err(error) if error.code() == Some(ErrorCode::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    directory.sync()
}

/// Retained outside STATE until the final matched release (also after local deprovision).
pub(in crate::host::cli) struct Release {
    record: Transfer,
    local_state: PathBuf,
    local_parent: PathBuf,
    parent_identity: FileIdentity,
}

impl Release {
    pub(in crate::host::cli) fn after_cleanup(state: &LockedState) -> Result<Option<Self>> {
        let Some(record) = anchor(state)? else {
            return Ok(None);
        };
        cleanup(state, &record)?;
        finish_state(state, &record)?;
        let local_state = state.dir().to_owned();
        let local_parent = local_state.parent().expect("STATE has a parent").to_owned();
        let parent_identity = HeldDir::open_parent(&local_parent)?.identity()?;
        Ok(Some(Self {
            record,
            local_state,
            local_parent,
            parent_identity,
        }))
    }

    /// Never recreates STATE if the store is unavailable (R10).
    pub(in crate::host::cli) fn release(&self) -> Result {
        platform::durability::phase("receipt-release");
        let result = (|| {
            let parent = HeldDir::open_parent(&self.local_parent)?;
            parent.require(self.parent_identity)?;
            parent.absent(
                self.local_state
                    .file_name()
                    .unwrap()
                    .to_str()
                    .ok_or_else(|| invalid("STATE basename is not Unicode"))?,
            )?;
            parent.sync()?;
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
        self.reconcile_transfer_until(name, Deadline::after(10.0))
    }

    pub(in crate::host::cli) fn reconcile_transfer_until(
        &self,
        name: &Name,
        deadline: Deadline,
    ) -> Result {
        let record = {
            let named = self.lock(name, deadline)?;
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
                let named = self.lock(name, deadline)?;
                parent.check()?;
                parent.absent(record.state.file_name().unwrap().to_str().unwrap())?;
                named.release(&record)
            }
            Err(error) => Err(Exit::from_os_error(error)),
            Ok(_) => {
                let state = match StateDir::open(&record.state)?.inspect_lock() {
                    Ok(state) => state,
                    Err(error) if error.code() == Some(ErrorCode::SandboxBusy) => return Ok(()),
                    Err(error) => return Err(error),
                };
                let named = self.lock(name, deadline)?;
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
                    StateFile::Runtime.name(),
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
