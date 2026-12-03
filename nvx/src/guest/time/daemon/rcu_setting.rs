//! Temporary RCU policy is distinct from detector suppression and never serializes grace periods.

use super::*;
use std::ffi::CString;

/// An owner-fenced temporary policy, whose original value survives overlapping grace work.
pub(super) struct RcuSetting<'a> {
    /// The global RCU policy setting.
    pub(super) path: &'a CStr,
    /// Original value and current lease owner.
    pub(super) record: &'a CStr,
    /// Short metadata/write lock, never held over a grace period.
    pub(super) lock: &'a CStr,
}

/// The initramfs's temporary normal-grace-period policy.
pub(super) const RCU_SETTING: RcuSetting<'static> = RcuSetting {
    path: kernel::RCU_NORMAL,
    record: c"/run/nvx/time-rcu-normal",
    lock: c"/run/nvx/time-rcu-normal.lock",
};

impl RcuSetting<'_> {
    /// Parses the complete canonical lease record.
    fn load(&self) -> Result<(SuppressionOwner, i64), Errno> {
        let bytes = sys::read_file(self.record)?;
        let text = std::str::from_utf8(&bytes).map_err(|_| Errno::EINVAL)?;
        let mut lines = text.lines();
        let owner = lines
            .next()
            .and_then(|line| line.strip_prefix("owner="))
            .and_then(SuppressionOwner::parse)
            .ok_or(Errno::EINVAL)?;
        let saved = lines
            .next()
            .and_then(|line| line.strip_prefix("saved="))
            .and_then(|value| value.parse::<i64>().ok())
            .ok_or(Errno::EINVAL)?;
        if lines.next().is_some() || format!("owner={owner}\nsaved={saved}\n") != text {
            return Err(Errno::EINVAL);
        }
        Ok((owner, saved))
    }

    /// Replaces the lease owner while preserving the original, not another worker's forced value.
    pub(super) fn force(&self, owner: SuppressionOwner) -> Result<(), Errno> {
        let _lock = system::lock_file(self.lock, None)?;
        let saved = match self.load() {
            Ok((_, saved)) => saved,
            Err(Errno::ENOENT) => sys::read_number(self.path)?,
            Err(error) => return Err(error),
        };
        let temporary =
            CString::new([self.record.to_bytes(), b".tmp"].concat()).map_err(|_| Errno::EINVAL)?;
        system::replace_private_file(
            self.record,
            &temporary,
            format!("owner={owner}\nsaved={saved}\n").as_bytes(),
        )?;
        sys::write_number(self.path, RCU_NORMAL_FORCED)
    }

    /// Restores only the current lease; old descendants' cleanup is a no-op.
    pub(super) fn restore(&self, expected: SuppressionOwner) -> Result<(), Errno> {
        let _lock = system::lock_file(self.lock, None)?;
        let (owner, saved) = match self.load() {
            Ok(record) => record,
            Err(Errno::ENOENT) => return Ok(()),
            Err(error) => return Err(error),
        };
        if owner == expected {
            sys::write_number(self.path, saved)?;
            sys::unlink(self.record)?;
        }
        Ok(())
    }
}
