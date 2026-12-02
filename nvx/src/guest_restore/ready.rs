//! What Ready reports about a guest restore, which the [module](super#ready) describes:
//! [`GuestRestoreReady::of`] returns it for a record, [`GuestRestoreReady::encode`] writes its
//! canonical encoding, and [`GuestRestoreReady::decode`] reads it back.

use super::{GuestRestoreError, GuestRestoreReady, GuestRestoreRecord, TransactionId};

#[cfg(test)]
mod tests;

/// The byte of a cold boot's report, which has no transaction.
const COLD: u8 = 0;
/// The byte of a clone's report, before its transaction ID.
const CLONE: u8 = 1;
/// The byte of a repaired, thawed workload root's report, without a transaction.
const RESUMED: u8 = 2;

impl GuestRestoreReady {
    /// The bytes of a cold boot's report: a `0`.
    pub const COLD_LEN: usize = 1;

    /// The bytes of a clone's report: a `1`, and its transaction ID.
    pub const CLONE_LEN: usize = Self::COLD_LEN + TransactionId::LEN;

    /// The bytes of a rooted resume's report: a `2`, without any payload.
    pub const RESUMED_LEN: usize = 1;

    /// Returns what Ready reports about the guest restore of `record`: the transaction ID of a
    /// clone's restore, and nothing more for a cold boot.
    pub fn of(record: &GuestRestoreRecord) -> Self {
        match record.restore() {
            Some(restore) => Self::Activated {
                transaction: restore.transaction,
            },
            None => Self::Cold,
        }
    }

    /// Returns the transaction of a platform activation, or none for cold and resumed roots.
    pub fn transaction(&self) -> Option<TransactionId> {
        match self {
            Self::Activated { transaction } => Some(*transaction),
            Self::Cold | Self::Resumed => None,
        }
    }

    /// Returns the report's canonical encoding, as the [module](super#ready) describes it:
    /// `0` for a cold boot, `1` and a platform clone's transaction ID, or `2` for a rooted resume.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(Self::CLONE_LEN);
        match self {
            Self::Cold => bytes.push(COLD),
            Self::Activated { transaction } => {
                bytes.push(CLONE);
                bytes.extend_from_slice(transaction.as_bytes());
            }
            Self::Resumed => bytes.push(RESUMED),
        }
        bytes
    }

    /// Reads a report from its canonical encoding, as the [module](super#ready) describes it.
    ///
    /// Fails with [`GuestRestoreError::Ready`] unless the bytes are `0`, `1` and a transaction
    /// ID, or `2`, and nothing more.
    pub fn decode(bytes: &[u8]) -> Result<Self, GuestRestoreError> {
        match bytes {
            [COLD] => Ok(Self::Cold),
            [RESUMED] => Ok(Self::Resumed),
            [CLONE, transaction @ ..] => Ok(Self::Activated {
                transaction: TransactionId::from_bytes(
                    transaction
                        .try_into()
                        .map_err(|_| GuestRestoreError::Ready)?,
                ),
            }),
            _ => Err(GuestRestoreError::Ready),
        }
    }
}
