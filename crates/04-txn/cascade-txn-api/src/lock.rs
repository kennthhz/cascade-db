//! Row locks held in the lock manager (access layer A11, access-api C14):
//! shared modes and the shared-mode half of row locking. Exclusive row locks
//! live in version words on the heap; the IOT keeps every row lock here.

use cascade_types::TxnId;

use crate::wait::LockKey;

/// PostgreSQL's four row-lock modes (access layer §6.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LockMode {
    /// `FOR KEY SHARE`: blocks only key-modifying updates.
    KeyShare,
    /// `FOR SHARE`.
    Share,
    /// `FOR NO KEY UPDATE`.
    NoKeyUpdate,
    /// `FOR UPDATE` — the mode every delete and key-changing update takes.
    Update,
}

impl LockMode {
    /// The symmetric compatibility table of access layer §6.10: does `self`,
    /// requested now, conflict with `held`?
    pub fn conflicts_with(self, held: LockMode) -> bool {
        use LockMode::*;
        match (self, held) {
            (KeyShare, Update) | (Update, KeyShare) => true,
            (Share, NoKeyUpdate)
            | (NoKeyUpdate, Share)
            | (Share, Update)
            | (Update, Share) => true,
            (NoKeyUpdate, NoKeyUpdate)
            | (NoKeyUpdate, Update)
            | (Update, NoKeyUpdate)
            | (Update, Update) => true,
            (KeyShare, KeyShare) | (KeyShare, Share) | (Share, KeyShare) => false,
            (KeyShare, NoKeyUpdate) | (NoKeyUpdate, KeyShare) => false,
            (Share, Share) => false,
        }
    }
}

/// One live lock on a key: who holds it, in which mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockHolder {
    /// The holding transaction's id (a sub-id, resolvable through its top).
    pub xid: TxnId,
    /// The mode held.
    pub mode: LockMode,
}

/// The row-lock table (access-api C14): non-blocking acquire, conflicting
/// holders, and carrying locks to a row's new version. Release at transaction
/// end and on savepoint rollback is the transaction layer's job, never the
/// caller's.
pub trait RowLockTable: Send + Sync {
    /// Non-blocking. `Ok` when granted; otherwise the conflicting holders
    /// that are still live.
    fn try_acquire(&self, key: &LockKey, holder: TxnId, mode: LockMode) -> Result<(), Vec<LockHolder>>;

    /// Live holders of the key whose mode conflicts with `mode`, excluding
    /// `me`'s own transaction.
    fn conflicting(&self, key: &LockKey, me: TxnId, mode: LockMode) -> Vec<LockHolder>;

    /// Records on `to` every live lock held on `from` (locks follow the row
    /// to its new version, access layer §6.10).
    fn copy_locks(&self, from: &LockKey, to: &LockKey);
}

#[cfg(test)]
mod tests {
    use super::*;

    // The compatibility matrix, asserted symmetric and complete.
    #[test]
    fn key_share_conflicts_only_with_update() {
        use LockMode::*;
        assert!(KeyShare.conflicts_with(Update));
        assert!(Update.conflicts_with(KeyShare));
        assert!(!KeyShare.conflicts_with(KeyShare));
        assert!(!KeyShare.conflicts_with(Share));
        assert!(!Share.conflicts_with(KeyShare));
        assert!(!KeyShare.conflicts_with(NoKeyUpdate));
        assert!(!NoKeyUpdate.conflicts_with(KeyShare));
    }

    #[test]
    fn share_conflicts_with_key_update_modes() {
        use LockMode::*;
        assert!(Share.conflicts_with(NoKeyUpdate));
        assert!(NoKeyUpdate.conflicts_with(Share));
        assert!(Share.conflicts_with(Update));
        assert!(Update.conflicts_with(Share));
        assert!(!Share.conflicts_with(Share));
    }

    #[test]
    fn update_family_conflicts_with_itself() {
        use LockMode::*;
        for a in [NoKeyUpdate, Update] {
            for b in [NoKeyUpdate, Update] {
                assert!(a.conflicts_with(b), "{a:?} must conflict with {b:?}");
            }
        }
    }
}
