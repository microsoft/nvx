//! Private suppression transactions. The lock protects both the owner and every detector write.

use super::*;
use crate::guest::parse::parse_decimal;
use crate::guest::time::cpu_mask::CpuMask;

/// Who may use an epoch: a preparing capture, a queued restore or its claimed worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SuppressionPhase {
    /// An active preparation, never adoptable by another capture.
    Capture,
    /// A restore whose step 7 has not been claimed.
    Restore,
    /// A claimed deferred restore, still adoptable before release.
    Running,
    /// A synchronous rollback, which must finish before another capture may prepare.
    Rollback,
}

/// A release right in the time ABI's 32-bit generation, not a storage generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SuppressionOwner {
    /// The restore packet's generation.
    pub(crate) time_generation: u32,
    /// A nonzero, checked 32-bit sequence, also carried exactly by the daemon signal.
    pub(crate) sequence: u32,
    /// The owner allowed to act in this epoch.
    pub(crate) phase: SuppressionPhase,
}

impl Display for SuppressionOwner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}:{}:{}",
            self.time_generation,
            self.sequence,
            match self.phase {
                SuppressionPhase::Capture => "capture",
                SuppressionPhase::Restore => "restore",
                SuppressionPhase::Running => "running",
                SuppressionPhase::Rollback => "rollback",
            }
        )
    }
}

impl SuppressionOwner {
    /// Parses the canonical private owner token, rejecting values outside the time ABI.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut fields = text.split(':');
        let owner = Self {
            time_generation: u32::try_from(parse_decimal(fields.next()?.as_bytes())?).ok()?,
            sequence: u32::try_from(parse_decimal(fields.next()?.as_bytes())?)
                .ok()
                .filter(|&value| value != 0)?,
            phase: match fields.next()? {
                "capture" => SuppressionPhase::Capture,
                "restore" => SuppressionPhase::Restore,
                "running" => SuppressionPhase::Running,
                "rollback" => SuppressionPhase::Rollback,
                _ => return None,
            },
        };
        (fields.next().is_none() && owner.to_string() == text).then_some(owner)
    }
}

/// The full deferred work that a takeover must either supersede or complete on rollback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RestoreObligation {
    /// The exact pending or running owner.
    pub(crate) owner: SuppressionOwner,
    /// Processors brought online by that restore.
    pub(crate) new_cpus: CpuMask,
    /// Readiness-path time recorded immediately before acknowledgement.
    pub(crate) readiness_us: i64,
}

impl Display for RestoreObligation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}/{}/{}",
            self.owner, self.new_cpus, self.readiness_us
        )
    }
}

impl RestoreObligation {
    /// Parses an obligation's owner, CPU list and nonnegative readiness time.
    fn parse(text: &str) -> Option<Self> {
        let mut fields = text.split('/');
        let obligation = Self {
            owner: SuppressionOwner::parse(fields.next()?)?,
            new_cpus: CpuMask::parse_new(fields.next()?.as_bytes())?,
            readiness_us: i64::try_from(parse_decimal(fields.next()?.as_bytes())?).ok()?,
        };
        (fields.next().is_none()
            && obligation.owner.phase != SuppressionPhase::Capture
            && obligation.to_string() == text)
            .then_some(obligation)
    }
}

/// A capture's exclusive release right and, on takeover, the work its rollback must complete.
///
/// The token survives separate `nvx-time` processes. It contains no entropy and is private to
/// the initramfs; neither an old trap nor a captured worker may act on a successor's owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PreparationToken {
    /// The only capture owner that this token may cancel.
    pub(crate) owner: SuppressionOwner,
    /// Deferred work that cancellation must run rather than merely restoring settings.
    pub(crate) superseded: Option<RestoreObligation>,
}

impl Display for PreparationToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{};", self.owner)?;
        match self.superseded {
            Some(restore) => restore.fmt(formatter),
            None => formatter.write_str("-"),
        }
    }
}

impl PreparationToken {
    /// Parses the opaque shell token without accepting alternate or truncated encodings.
    pub(crate) fn parse(text: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(text).ok()?;
        let (owner, restore) = text.split_once(';')?;
        let token = Self {
            owner: SuppressionOwner::parse(owner)?,
            superseded: match restore {
                "-" => None,
                restore => Some(RestoreObligation::parse(restore)?),
            },
        };
        (token.owner.phase == SuppressionPhase::Capture
            && token.superseded.is_none_or(|restore| {
                matches!(
                    restore.owner.phase,
                    SuppressionPhase::Restore | SuppressionPhase::Running
                ) && restore.owner.time_generation == token.owner.time_generation
                    && restore.owner.sequence < token.owner.sequence
            })
            && token.to_string() == text)
            .then_some(token)
    }
}

/// Outcome of an atomic save-or-adopt transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Preparation {
    /// A new record saved settings that were not suppressed.
    Fresh(PreparationToken),
    /// A restore's original settings and deferred obligation were adopted intact.
    Adopted(PreparationToken),
    /// Another capture, or another time generation, owns the record.
    Pending,
}

/// Whether an operation still belongs to the expected owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnerResult<T = ()> {
    /// The operation retained its right and returned this value.
    Current(T),
    /// A later owner took over; no detector or result write was performed.
    Superseded,
}

/// Strict private state kept while detectors are suppressed or a release needs retrying.
#[derive(Debug)]
struct Record {
    /// The right governing all settings and result writes.
    owner: SuppressionOwner,
    /// The current or superseded restore, absent only for a fresh capture.
    restore: Option<RestoreObligation>,
    /// A release has begun, so partial writes must never be adopted as suppressed settings.
    release_started: bool,
    /// Published only after acknowledgement, before the daemon wakeup can coalesce.
    queued: bool,
    /// Original values, in the configured detectors' order.
    settings: Vec<(CString, i64)>,
}

impl Record {
    /// Encodes canonical private state without changing the saved values on adoption.
    fn text(&self) -> Vec<u8> {
        let mut text = format!("owner={}\nrestore=", self.owner);
        match self.restore {
            Some(restore) => text.push_str(&restore.to_string()),
            None => text.push('-'),
        }
        text.push('\n');
        text.push_str(if self.release_started {
            "release=started\n"
        } else {
            "release=ready\n"
        });
        text.push_str(if self.queued {
            "queued=1\n"
        } else {
            "queued=0\n"
        });
        for (path, value) in &self.settings {
            use std::fmt::Write as _;
            let _ = writeln!(text, "{}={value}", path.to_string_lossy());
        }
        text.into_bytes()
    }
}

/// The detector paths, private record and persistent lock/counter used by one suppression scope.
pub(crate) struct Suppression<'a> {
    /// Allowed detector paths and their suppressed values; only the first is required.
    pub(crate) detectors: &'a [(&'a CStr, i64)],
    /// The private suppression record.
    pub(crate) record: &'a CStr,
    /// Stable lock inode, holding issued-sequence and completed-release counters.
    pub(crate) lock: &'a CStr,
}

/// The initramfs's suppression scope, shared by every production caller.
pub(crate) const SUPPRESSION: Suppression<'static> = Suppression {
    detectors: &SUPPRESSED_DETECTORS,
    record: SUPPRESSION_PATH,
    lock: SUPPRESSION_LOCK_PATH,
};

impl Suppression<'_> {
    /// Validates the complete record before returning any path or owner from it.
    fn load(&self) -> Result<Record, Errno> {
        let bytes = sys::read_file(self.record)?;
        let text = std::str::from_utf8(&bytes).map_err(|_| Errno::EINVAL)?;
        let mut lines = text.lines();
        let owner = lines
            .next()
            .and_then(|line| line.strip_prefix("owner="))
            .and_then(SuppressionOwner::parse)
            .ok_or(Errno::EINVAL)?;
        let restore = match lines
            .next()
            .and_then(|line| line.strip_prefix("restore="))
            .ok_or(Errno::EINVAL)?
        {
            "-" => None,
            text => Some(RestoreObligation::parse(text).ok_or(Errno::EINVAL)?),
        };
        let release_started = match lines.next() {
            Some("release=ready") => false,
            Some("release=started") => true,
            _ => return Err(Errno::EINVAL),
        };
        let queued = match lines.next() {
            Some("queued=0") => false,
            Some("queued=1") if owner.phase == SuppressionPhase::Restore => true,
            _ => return Err(Errno::EINVAL),
        };
        if (owner.phase != SuppressionPhase::Capture
            && restore.is_none_or(|restore| restore.owner != owner))
            || (owner.phase == SuppressionPhase::Capture
                && restore.is_some_and(|restore| {
                    restore.owner.time_generation != owner.time_generation
                        || restore.owner.sequence >= owner.sequence
                }))
        {
            return Err(Errno::EINVAL);
        }
        let mut settings = Vec::new();
        let mut next = 0;
        for line in lines {
            let (path, value) = line.split_once('=').ok_or(Errno::EINVAL)?;
            let offset = self.detectors[next..]
                .iter()
                .position(|(known, _)| known.to_bytes() == path.as_bytes())
                .ok_or(Errno::EINVAL)?;
            if settings.is_empty() && offset != 0 {
                return Err(Errno::EINVAL);
            }
            next += offset + 1;
            let value = value.parse::<i64>().map_err(|_| Errno::EINVAL)?;
            settings.push((CString::new(path).map_err(|_| Errno::EINVAL)?, value));
        }
        let record = Record {
            owner,
            restore,
            release_started,
            queued,
            settings,
        };
        if record.settings.is_empty()
            || record.text() != bytes
            || u64::from(owner.sequence) > self.counters()?.0
        {
            return Err(Errno::EINVAL);
        }
        Ok(record)
    }

    /// Reads the highest issued sequence and the last completed release epoch.
    fn counters(&self) -> Result<(u64, u64), Errno> {
        let text = sys::read_file(self.lock)?;
        if text.is_empty() {
            return Ok((0, 0));
        }
        let text = std::str::from_utf8(&text).map_err(|_| Errno::EINVAL)?;
        let mut lines = text.lines();
        let issued = lines
            .next()
            .and_then(|line| line.parse::<u64>().ok())
            .ok_or(Errno::EINVAL)?;
        let released = lines
            .next()
            .and_then(|line| line.parse::<u64>().ok())
            .ok_or(Errno::EINVAL)?;
        (released <= issued && format!("{issued:020}\n{released:020}\n") == text)
            .then_some((issued, released))
            .ok_or(Errno::EINVAL)
    }

    /// Reserves a fresh sequence under the already-held lock, without pre-reseed randomness.
    fn next_owner(
        &self,
        time_generation: u64,
        phase: SuppressionPhase,
    ) -> Result<SuppressionOwner, Errno> {
        let (issued, released) = self.counters()?;
        let time_generation = u32::try_from(time_generation).map_err(|_| Errno::EOVERFLOW)?;
        let sequence = u32::try_from(issued.checked_add(1).ok_or(Errno::EOVERFLOW)?)
            .map_err(|_| Errno::EOVERFLOW)?;
        // The lock's inode never changes. Retaining its counter after record removal prevents
        // a stale cancellation from matching another capture in the same time generation.
        sys::write_file(
            self.lock,
            format!("{sequence:020}\n{released:020}\n").as_bytes(),
        )?;
        Ok(SuppressionOwner {
            time_generation,
            sequence,
            phase,
        })
    }

    /// Atomically changes private metadata; a failed write leaves the old owner recoverable.
    fn store(&self, record: &Record, deadline: Option<Instant>) -> Result<(), Errno> {
        let temporary =
            CString::new([self.record.to_bytes(), b".tmp"].concat()).map_err(|_| Errno::EINVAL)?;
        let file = CreatedFile::create(&temporary, false, PRIVATE_FILE_MODE)?;
        file.write_all(&record.text())?;
        FileLock::check_deadline(deadline)?;
        file.rename(self.record)
    }

    /// Saves fresh values or adopts a same-generation restore, retaining a token on partial save.
    pub(crate) fn save_or_adopt_until(
        &self,
        generation: u64,
        deadline: Option<Instant>,
        mut write: impl FnMut(&CStr, i64) -> Result<(), Errno>,
    ) -> Result<Preparation, (SaveError, Option<PreparationToken>)> {
        let _lock = FileLock::acquire(self.lock, PRIVATE_FILE_MODE, deadline)
            .map_err(|error| (SaveError::Undone(error), None))?;
        match self.load() {
            Ok(mut record) => {
                if record.release_started {
                    return Err((SaveError::Unusable(Errno::EIO), None));
                }
                if matches!(
                    record.owner.phase,
                    SuppressionPhase::Capture | SuppressionPhase::Rollback
                ) || u64::from(record.owner.time_generation) != generation
                {
                    return Ok(Preparation::Pending);
                }
                let owner = self
                    .next_owner(generation, SuppressionPhase::Capture)
                    .map_err(|error| (SaveError::Undone(error), None))?;
                let token = PreparationToken {
                    owner,
                    superseded: record.restore,
                };
                record.owner = owner;
                record.queued = false;
                self.store(&record, deadline)
                    .map_err(|error| (SaveError::Undone(error), None))?;
                return Ok(Preparation::Adopted(token));
            }
            Err(Errno::ENOENT) => {}
            Err(error) => return Err((SaveError::Undone(error), None)),
        }
        let mut settings = Vec::new();
        for (index, &(path, _)) in self.detectors.iter().enumerate() {
            FileLock::check_deadline(deadline).map_err(|error| (SaveError::Undone(error), None))?;
            if let Err(error) = sys::check_exists(path) {
                if index == 0 {
                    return Err((SaveError::Undone(error), None));
                }
                continue;
            }
            let value =
                sys::read_number::<i64>(path).map_err(|error| (SaveError::Undone(error), None))?;
            settings.push((path.to_owned(), value));
        }
        let owner = self
            .next_owner(generation, SuppressionPhase::Capture)
            .map_err(|error| (SaveError::Undone(error), None))?;
        let token = PreparationToken {
            owner,
            superseded: None,
        };
        let record = Record {
            owner,
            restore: None,
            release_started: false,
            queued: false,
            settings,
        };
        self.store(&record, deadline)
            .map_err(|error| (SaveError::Undone(error), None))?;
        for (written, (path, _)) in record.settings.iter().enumerate() {
            let suppressed = self
                .detectors
                .iter()
                .find(|(known, _)| *known == path.as_c_str())
                .ok_or((SaveError::Kept(Errno::EINVAL), Some(token)))?
                .1;
            if let Err(error) =
                FileLock::check_deadline(deadline).and_then(|()| write(path, suppressed))
            {
                let mut undone = true;
                for (path, value) in &record.settings[..=written] {
                    undone &= FileLock::check_deadline(deadline)
                        .and_then(|()| write(path, *value))
                        .is_ok();
                }
                if undone
                    && FileLock::check_deadline(deadline)
                        .and_then(|()| sys::unlink(self.record))
                        .is_ok()
                {
                    return Err((SaveError::Undone(error), None));
                }
                return Err((SaveError::Kept(error), Some(token)));
            }
        }
        Ok(Preparation::Fresh(token))
    }

    /// Transfers a captured record to a fresh pending owner before any acknowledgement.
    pub(crate) fn begin_restore(
        &self,
        generation: u64,
        new_cpus: CpuMask,
        readiness_us: i64,
    ) -> Result<RestoreObligation, Errno> {
        let _lock = FileLock::acquire(self.lock, PRIVATE_FILE_MODE, None)?;
        let mut record = self.load()?;
        if record.release_started {
            return Err(Errno::EIO);
        }
        if record.owner.phase != SuppressionPhase::Capture
            || u64::from(record.owner.time_generation).checked_add(1) != Some(generation)
        {
            return Err(Errno::EINVAL);
        }
        let owner = self.next_owner(generation, SuppressionPhase::Restore)?;
        let restore = RestoreObligation {
            owner,
            new_cpus,
            readiness_us: readiness_us.max(0),
        };
        record.owner = owner;
        record.restore = Some(restore);
        record.queued = false;
        self.store(&record, None)?;
        Ok(restore)
    }

    /// Publishes this exact obligation only after acknowledgement. A stale sender may not
    /// publish another capture's work.
    pub(crate) fn queue_restore(&self, owner: SuppressionOwner) -> Result<OwnerResult, Errno> {
        let OwnerResult::Current(_lock) = self.lock_if_owner(owner, false, None)? else {
            return Ok(OwnerResult::Superseded);
        };
        let mut record = self.load()?;
        if owner.phase != SuppressionPhase::Restore || record.release_started {
            return Err(Errno::EINVAL);
        }
        record.queued = true;
        self.store(&record, None)?;
        Ok(OwnerResult::Current(()))
    }

    /// Reads only post-acknowledgement published work. Standard signals can coalesce, so an
    /// older allocated sequence is a wakeup, not authority to start unpublished work.
    pub(crate) fn pending_restore(
        &self,
        sequence: u32,
    ) -> Result<Option<RestoreObligation>, Errno> {
        let _lock = FileLock::acquire(self.lock, PRIVATE_FILE_MODE, None)?;
        if u64::from(sequence) > self.counters()?.0 {
            return Err(Errno::EINVAL);
        }
        match self.load() {
            Ok(record) if record.release_started => Err(Errno::EIO),
            Ok(record) if record.owner.phase == SuppressionPhase::Restore && record.queued => {
                Ok(record.restore)
            }
            Ok(_) | Err(Errno::ENOENT) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Atomically claims queued work, or discards it if capture already took over.
    pub(crate) fn claim_restore(
        &self,
        restore: RestoreObligation,
    ) -> Result<OwnerResult<RestoreObligation>, Errno> {
        let OwnerResult::Current(_lock) = self.lock_if_owner(restore.owner, false, None)? else {
            return Ok(OwnerResult::Superseded);
        };
        let mut record = self.load()?;
        if restore.owner.phase != SuppressionPhase::Restore
            || record.restore != Some(restore)
            || record.release_started
        {
            return Err(Errno::EINVAL);
        }
        let mut restore = restore;
        restore.owner.phase = SuppressionPhase::Running;
        record.owner = restore.owner;
        record.restore = Some(restore);
        record.queued = false;
        self.store(&record, None)?;
        Ok(OwnerResult::Current(restore))
    }

    /// Tests an owner while the caller holds the lock. A released restore still owns its
    /// C7/result tail across a same-generation fresh capture, which adopted no obligation.
    fn is_current(&self, owner: SuppressionOwner, allow_released: bool) -> Result<bool, Errno> {
        let released = allow_released
            && owner.phase != SuppressionPhase::Capture
            && self.counters()?.1 == u64::from(owner.sequence);
        match self.load() {
            Ok(record) => Ok(record.owner == owner
                || (released
                    && record.owner.phase == SuppressionPhase::Capture
                    && record.owner.time_generation == owner.time_generation
                    && record.restore.is_none())),
            Err(Errno::ENOENT) => Ok(released),
            Err(error) => Err(error),
        }
    }

    /// Returns a held lock while the exact owner or its valid post-release tail is current.
    pub(crate) fn lock_if_owner(
        &self,
        owner: SuppressionOwner,
        allow_released: bool,
        deadline: Option<Instant>,
    ) -> Result<OwnerResult<FileLock>, Errno> {
        let lock = FileLock::acquire(self.lock, PRIVATE_FILE_MODE, deadline)?;
        let current = self.is_current(owner, allow_released)?;
        Ok(if current {
            OwnerResult::Current(lock)
        } else {
            OwnerResult::Superseded
        })
    }

    /// Compares the owner, restores all settings and unlinks under one lock; failure keeps state.
    pub(crate) fn release_if_owner(
        &self,
        owner: SuppressionOwner,
        deadline: Option<Instant>,
        mut write: impl FnMut(&CStr, i64) -> Result<(), Errno>,
    ) -> Result<OwnerResult, Errno> {
        let OwnerResult::Current(_lock) = self.lock_if_owner(owner, true, deadline)? else {
            return Ok(OwnerResult::Superseded);
        };
        let mut record = match self.load() {
            Ok(record) => record,
            Err(Errno::ENOENT) => return Ok(OwnerResult::Current(())),
            Err(error) => return Err(error),
        };
        if record.owner != owner {
            // A fresh capture can coexist with the old restore's result tail, not its release.
            return Ok(OwnerResult::Current(()));
        }
        record.release_started = true;
        self.store(&record, deadline)?;
        for (path, value) in record.settings {
            FileLock::check_deadline(deadline)?;
            write(&path, value)?;
        }
        FileLock::check_deadline(deadline)?;
        let (issued, released) = self.counters()?;
        let released = if owner.phase == SuppressionPhase::Capture {
            released
        } else {
            u64::from(owner.sequence)
        };
        sys::write_file(
            self.lock,
            format!("{issued:020}\n{released:020}\n").as_bytes(),
        )?;
        sys::unlink(self.record)?;
        Ok(OwnerResult::Current(()))
    }

    /// Returns a taken-over obligation with a fresh owner, so even an old running worker of
    /// that restore cannot compete with the synchronous rollback.
    pub(crate) fn rollback(
        &self,
        token: PreparationToken,
        deadline: Option<Instant>,
    ) -> Result<OwnerResult<Option<RestoreObligation>>, Errno> {
        let OwnerResult::Current(_lock) = self.lock_if_owner(token.owner, false, deadline)? else {
            return Ok(OwnerResult::Superseded);
        };
        let mut record = self.load()?;
        if record.restore != token.superseded {
            return Err(Errno::EINVAL);
        }
        let Some(mut restore) = token.superseded else {
            return Ok(OwnerResult::Current(None));
        };
        restore.owner = self.next_owner(
            u64::from(token.owner.time_generation),
            SuppressionPhase::Rollback,
        )?;
        record.owner = restore.owner;
        record.restore = Some(restore);
        record.queued = false;
        self.store(&record, None)?;
        Ok(OwnerResult::Current(Some(restore)))
    }

    /// Names the private completion notification beside this scope's suppression record.
    fn completion_path(&self) -> Result<CString, Errno> {
        CString::new([self.record.to_bytes(), b".complete"].concat()).map_err(|_| Errno::EINVAL)
    }

    /// Publishes successful synchronous completion before waking the daemon. The latest
    /// owner survives standard-signal coalescing; a stale caller cannot publish over new work.
    pub(crate) fn complete_restore(&self, owner: SuppressionOwner) -> Result<OwnerResult, Errno> {
        let OwnerResult::Current(_lock) = self.lock_if_owner(owner, true, None)? else {
            return Ok(OwnerResult::Superseded);
        };
        let path = self.completion_path()?;
        let temporary =
            CString::new([path.to_bytes(), b".tmp"].concat()).map_err(|_| Errno::EINVAL)?;
        replace_private_file(&path, &temporary, format!("{owner}\n").as_bytes())?;
        Ok(OwnerResult::Current(()))
    }

    /// Consumes only a completion whose released epoch is still current.
    pub(crate) fn take_completion(&self) -> Result<Option<SuppressionOwner>, Errno> {
        let _lock = FileLock::acquire(self.lock, PRIVATE_FILE_MODE, None)?;
        let path = self.completion_path()?;
        let text = match sys::read_file(&path) {
            Ok(text) => text,
            Err(Errno::ENOENT) => return Ok(None),
            Err(error) => return Err(error),
        };
        let owner = std::str::from_utf8(&text)
            .ok()
            .and_then(|text| text.strip_suffix('\n'))
            .and_then(SuppressionOwner::parse)
            .ok_or(Errno::EINVAL)?;
        let current = self.is_current(owner, true)?;
        sys::unlink(&path)?;
        Ok(current.then_some(owner))
    }
}
