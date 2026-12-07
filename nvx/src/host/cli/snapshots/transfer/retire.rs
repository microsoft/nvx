//! Exit-proven, manifest-first cleanup of one transaction's complete alias inventory.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use super::fs::{HeldDir, OwnedFile};
use super::{Arm, SOURCE, Transfer, invalid};
use crate::ErrorCode;
use crate::host::cli::deadline::Deadline;
use crate::host::cli::snapshots::Store;
use crate::host::cli::store::{CaptureEntry, LockedState, StateFile};
use crate::host::cli::{Exit, Result};
use crate::host::platform;
use crate::host::process::{Opened, Process};
use crate::host::snapshot::{
    DESCRIPTION_FILE, KEY_FILE, MANIFEST_NAME, OPENVMM_DIR, SnapshotArtifact,
};

/// A held description makes pathname rechecks independent of timestamps and inode reuse.
struct Entry {
    parent: HeldDir,
    owned: OwnedFile,
    file: File,
    preserve: bool,
}

#[derive(Default)]
struct Inventory {
    entries: Vec<Entry>,
    directories: Vec<(HeldDir, bool)>,
}

fn exited(state: &LockedState, record: &Transfer) -> Result {
    record.local_directory(state)?;
    for reference in state
        .runtime()?
        .map(|saved| saved.process)
        .into_iter()
        .chain(
            state
                .journal()?
                .and_then(|journal| journal.process().cloned()),
        )
        .chain(record.process.clone())
    {
        if matches!(
            Process::open(&reference).map_err(Exit::from_os_error)?,
            Opened::Running(_)
        ) {
            return Err(Exit::error(
                ErrorCode::StillRunning,
                "instance writer has not exited",
            ));
        }
    }
    match record.arm {
        Arm::LaunchArmed { log } => {
            let path = state.path(StateFile::Log);
            if platform::log_claim_held(&path, log).map_err(Exit::from_os_error)? {
                return Err(Exit::error(
                    ErrorCode::StillRunning,
                    "instance launch log is still held; all aliases retained",
                ));
            }
        }
        Arm::NotArmed => {
            if state.runtime()?.is_some() || state.journal()?.is_some() {
                return Err(invalid("NotArmed ownership contradicts launch evidence"));
            }
        }
    }
    Ok(())
}

impl Inventory {
    fn file(
        &mut self,
        parent: &HeldDir,
        name: &str,
        expected: Option<&OwnedFile>,
        preserve: bool,
    ) -> Result {
        let file = parent.open_file(name, false)?;
        let metadata = file.metadata().map_err(Exit::from_os_error)?;
        let owned = OwnedFile {
            name: name.to_owned(),
            identity: (metadata.dev(), metadata.ino()),
            length: metadata.len(),
        };
        if expected.is_some_and(|expected| expected != &owned) {
            return Err(invalid(format!(
                "refusing substituted instance artifact {name}"
            )));
        }
        self.entries.push(Entry {
            parent: HeldDir::open(&parent.path)?,
            owned,
            file,
            preserve,
        });
        Ok(())
    }

    fn raw(&mut self, path: &Path, record: Option<&Transfer>, preserve: bool) -> Result {
        let directory = HeldDir::open(path)?;
        if let Some(record) = record {
            directory.require(record.raw_id)?;
        }
        for name in directory.names()? {
            if name == "resume.claim" && record.is_none() {
                return Err(invalid(
                    "an unpublished successor has been claimed; its files are retained",
                ));
            }
            if !SnapshotArtifact::NAMES.contains(&name.as_str()) && name != "resume.claim" {
                return Err(invalid(format!("foreign instance raw artifact {name}")));
            }
            let expected =
                record.and_then(|record| record.files.iter().find(|file| file.name == name));
            self.file(&directory, &name, expected, preserve)?;
        }
        self.directories.push((directory, preserve));
        Ok(())
    }

    fn wrapper(&mut self, path: &Path, record: Option<&Transfer>, preserve: bool) -> Result {
        let directory = HeldDir::open(path)?;
        if let Some(record) = record {
            directory.require(record.wrapper_id)?;
            if directory.names()?.iter().any(|name| name == KEY_FILE)
                && !record.key_matches(&directory)?
            {
                return Err(invalid("a local wrapper has a different artifact ID"));
            }
        }
        for name in directory.names()? {
            match name.as_str() {
                OPENVMM_DIR => self.raw(&directory.child(&name), record, preserve)?,
                KEY_FILE | DESCRIPTION_FILE => {
                    let expected = record
                        .and_then(|record| record.files.iter().find(|file| file.name == name));
                    self.file(&directory, &name, expected, preserve)?;
                }
                _ => return Err(invalid(format!("foreign instance wrapper entry {name}"))),
            }
        }
        self.directories.push((directory, preserve));
        Ok(())
    }

    fn verify(&self) -> Result {
        let mut counts = BTreeMap::new();
        for entry in &self.entries {
            *counts.entry(entry.owned.identity).or_insert(0_u64) += 1;
        }
        for entry in &self.entries {
            entry.parent.check()?;
            entry
                .owned
                .verify_file(&entry.file, counts[&entry.owned.identity])?;
            entry
                .owned
                .verify(&entry.parent, counts[&entry.owned.identity])?;
        }
        for (directory, _) in &self.directories {
            directory.check()?;
        }
        Ok(())
    }

    fn remove(self) -> Result {
        self.verify()?;
        let phase = |name: &str| match name {
            MANIFEST_NAME => 0,
            KEY_FILE | DESCRIPTION_FILE => 2,
            "resume.claim" => 3,
            _ => 1,
        };
        // A phase is durable before the next may invalidate its recovery evidence.
        for current in 0..4 {
            let mut parents = BTreeMap::new();
            for entry in self
                .entries
                .iter()
                .filter(|entry| !entry.preserve && phase(&entry.owned.name) == current)
            {
                let metadata = entry
                    .parent
                    .open_file(&entry.owned.name, false)?
                    .metadata()
                    .map_err(Exit::from_os_error)?;
                if (metadata.dev(), metadata.ino()) != entry.owned.identity
                    || metadata.len() != entry.owned.length
                {
                    return Err(invalid("an instance cleanup entry was replaced"));
                }
                entry.parent.remove(&entry.owned.name)?;
                parents.insert(entry.parent.identity()?, &entry.parent);
            }
            for parent in parents.into_values() {
                parent.sync()?;
            }
        }
        let mut directories = self
            .directories
            .into_iter()
            .filter_map(|(directory, preserve)| (!preserve).then_some(directory))
            .collect::<Vec<_>>();
        directories.sort_by_key(|directory| std::cmp::Reverse(directory.path.components().count()));
        let mut parents: BTreeMap<_, HeldDir> = BTreeMap::new();
        for directory in directories {
            directory.check()?;
            // A parent removed in this phase must sync its children before its own removal.
            if let Some(parent) = parents.remove(&directory.identity()?) {
                parent.sync()?;
            }
            let parent = HeldDir::open(
                directory
                    .path
                    .parent()
                    .expect("an owned child has a parent"),
            )?;
            fs::remove_dir(&directory.path).map_err(Exit::from_os_error)?;
            parents.insert(parent.identity()?, parent);
        }
        for parent in parents.into_values() {
            parent.sync()?;
        }
        Ok(())
    }
}

fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Exit::from_os_error(error)),
    }
}

fn inventory(
    state: &LockedState,
    record: &Transfer,
    preserve: Option<&Path>,
    publication_locked: bool,
) -> Result<Inventory> {
    exited(state, record)?;
    let directory = record.local_directory(state)?;
    let wrapper = directory.path.join(SOURCE);
    let key_present = present(&wrapper.join(KEY_FILE))?;
    if !key_present {
        for raw in [directory.path.join(OPENVMM_DIR), wrapper.join(OPENVMM_DIR)] {
            if present(&raw)?
                && HeldDir::open(&raw)?
                    .names()?
                    .iter()
                    .any(|name| name != "resume.claim")
            {
                return Err(invalid(
                    "source payload has no associated artifact key; identities alone grant no cleanup authority",
                ));
            }
        }
    }
    let mut inventory = Inventory::default();
    for name in [SOURCE, OPENVMM_DIR] {
        let path = directory.path.join(name);
        if present(&path)? {
            if name == SOURCE {
                inventory.wrapper(&path, Some(record), false)?;
            } else {
                inventory.raw(&path, Some(record), false)?;
            }
        }
    }
    let plan = state.capture_plan()?;
    if let Some(plan) = &plan {
        let Arm::LaunchArmed { log } = record.arm else {
            return Err(invalid("an unarmed source cannot own a capture plan"));
        };
        plan.check_instance(record.transaction, log)?;
        for name in directory.names()? {
            let path = directory.path.join(&name);
            let keep = preserve == Some(path.as_path());
            match CaptureEntry::named(&name) {
                Some(CaptureEntry::Finished) => inventory.wrapper(&path, None, keep)?,
                Some(CaptureEntry::Openvmm | CaptureEntry::Staging) => {
                    inventory.raw(&path, None, keep)?
                }
                Some(CaptureEntry::Memory) => {
                    let memory = record
                        .files
                        .iter()
                        .find(|file| file.name == "memory.bin")
                        .unwrap();
                    let file = directory.open_file(&name, false)?;
                    let metadata = file.metadata().map_err(Exit::from_os_error)?;
                    if (metadata.dev(), metadata.ino()) != memory.identity
                        || metadata.len() != memory.length
                    {
                        return Err(invalid("a RAM temporary is not this instance's RAM inode"));
                    }
                    inventory.file(&directory, &name, None, false)?;
                }
                None if probe(&name) => {
                    let file = directory.open_file(&name, false)?;
                    if file.metadata().map_err(Exit::from_os_error)?.len() != 0 {
                        return Err(invalid("an instance link probe is not empty"));
                    }
                    inventory.file(&directory, &name, None, false)?;
                }
                None => {}
            }
        }
        // The destination lock is acquired by cleanup's caller, never together with the source.
        if plan.publication.is_some() && !publication_locked {
            return Err(invalid(
                "instance store-staging cleanup requires its destination lock",
            ));
        }
    }
    for entry in &inventory.entries {
        if ["memory.bin", "scratch.img"].contains(&entry.owned.name.as_str())
            && record.upper(&entry.owned.name).is_none_or(|expected| {
                expected.identity != entry.owned.identity || expected.length != entry.owned.length
            })
        {
            return Err(invalid(
                "a successor upper is not this transaction's claimed inode",
            ));
        }
    }
    Ok(inventory)
}

/// Retires A while preserving the verified successor, before any named staging is populated.
/// Q1 is only this accepted observing request's two identity-matched upper names.
pub(in crate::host::cli) fn retire_upper_aliases(
    state: &LockedState,
    record: &Transfer,
    sealed: &crate::host::cli::SealedCapture,
) -> Result {
    record.state_directory(state)?;
    if super::anchor(state)?.as_ref() != Some(record) {
        return Err(invalid("the observing capture's transaction changed"));
    }
    let Arm::LaunchArmed { log } = record.arm else {
        return Err(invalid(
            "only the original armed launch can retire upper aliases",
        ));
    };
    let plan = state
        .capture_plan()?
        .ok_or_else(|| invalid("the observing capture lost its plan"))?;
    if plan
        .publication
        .as_ref()
        .and_then(|publication| publication.owned.as_ref())
        .is_none_or(|owned| owned.abandoned)
    {
        return Err(invalid(
            "an abandoned capture cannot retire source upper aliases",
        ));
    }
    plan.check_instance(record.transaction, log)?;
    sealed.check_state(state)?;
    let source = HeldDir::open(&state.dir().join(OPENVMM_DIR))?;
    source.require(record.raw_id)?;
    if record.upper("scratch.img").is_some() != sealed.upper("scratch.img").is_some() {
        return Err(invalid(
            "the sealed scratch differs from the transfer record",
        ));
    }
    let mut held = Vec::new();
    for name in ["memory.bin", "scratch.img"] {
        let expected = match record.upper(name) {
            Some(expected) => expected,
            None if name == "scratch.img" => continue,
            None => return Err(invalid("the transfer record lost its RAM upper")),
        };
        let published = sealed
            .upper(name)
            .ok_or_else(|| invalid("the sealed capture lost an upper"))?;
        if published.pair() != expected.identity || published.length != expected.length {
            return Err(invalid("the sealed upper differs from the transfer record"));
        }
        held.push((expected, expected.verify(&source, 2)?));
    }
    for (expected, file) in &held {
        expected.verify_file(file, 2)?;
        expected.verify(&source, 2)?;
        source.remove(&expected.name)?;
    }
    source.sync()
}

pub(in crate::host::cli) fn retire_source(
    state: &LockedState,
    record: &Transfer,
    successor: &Path,
) -> Result {
    platform::durability::phase("retire-source");
    record.state_directory(state)?;
    if let Some(publication) = state.capture_plan()?.and_then(|plan| plan.publication) {
        let owned = publication
            .owned
            .ok_or_else(|| invalid("instance publication has no pre-contact reservation"))?;
        if owned.abandoned {
            return Err(invalid("an abandoned instance capture cannot publish"));
        }
        let staging = HeldDir::open(
            &publication
                .store
                .join("staging")
                .join(publication.staging.as_str()),
        )?;
        staging.require(owned.staging)?;
        staging.inventory(&[])?;
    }
    let all = inventory(state, record, Some(successor), true)?;
    all.remove()
}

/// Cleanup-only recovery never promotes an abandoned B and never looks up A by name.
pub(in crate::host::cli) fn cleanup(state: &LockedState, record: &Transfer) -> Result {
    if let Some(plan) = state.capture_plan()?
        && let Some(publication) = plan.publication
    {
        let store = match Store::open(&publication.store) {
            Ok(store) => store,
            Err(error) => {
                // B's raw directory moves whole, only after A retirement: no upper alias is
                // split between STATE and store staging. Retain unreachable remote data.
                inventory(state, record, None, true)?.remove()?;
                record.local_directory(state)?.sync()?;
                super::cleanup_endpoints(state, record, false)?;
                state.remove_capture_plan()?;
                crate::host::cli::output::print_stderr(&format!(
                    "warning: owned unpublished staging retained at {} in unreachable store: {error}",
                    publication
                        .store
                        .join("staging")
                        .join(publication.staging.as_str())
                        .display(),
                ));
                return Ok(());
            }
        };
        let named = store.lock(&publication.name, Deadline::after(10.0))?;
        let staged = named.staging_path(&publication.staging)?;
        // Include staging with all local aliases before testing global link counts.
        let mut local = inventory(state, record, None, true)?;
        if present(&staged)? {
            if let Some(owned) = &publication.owned {
                HeldDir::open(&staged)?.require(owned.staging)?;
            }
            local.wrapper(&staged, None, false)?;
        }
        local.remove()?;
        drop(named);
    } else {
        inventory(state, record, None, false)?.remove()?;
    }
    record.local_directory(state)?.sync()?;
    super::cleanup_endpoints(state, record, false)?;
    if state.capture_plan()?.is_some() {
        state.remove_capture_plan()?;
    }
    Ok(())
}

fn probe(name: &str) -> bool {
    name.strip_prefix(".openvmm-instance-link-probe-")
        .is_some_and(|suffix| {
            let fields = suffix.split('-').collect::<Vec<_>>();
            fields.len() == 2
                && fields.iter().all(|field| {
                    field
                        .parse::<u64>()
                        .is_ok_and(|value| value.to_string() == *field)
                })
        })
}
