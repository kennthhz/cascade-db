//! Write outcomes, conflicts, row locks, speculative insertions
//! (access-api design §5.4). Matched exhaustively by the executor on
//! purpose: a new outcome must be a compile error at every match (Rule 9).

use crate::ids::{IndexId, Tid};
use crate::locator::RowLocator;
use crate::row::RowRef;
use cascade_txn_api::LockMode;
use cascade_types::{Hlc, TxnId};

/// The result of one write attempt, returned as a *value* when the executor
/// can still decide what happens to this row.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    /// The write happened. The locator may differ from the input (the row
    /// moved).
    Done {
        /// The written row's locator (new location for heap updates and
        /// IOT key changes).
        locator: RowLocator,
    },
    /// Another transaction is in the way; the executor decides.
    Conflict(Conflict),
    /// A unique constraint refused the key.
    UniqueViolation {
        /// The refusing index.
        index: IndexId,
        /// The refused key.
        key: cascade_pgtypes::KeyBytes,
    },
    /// The row is gone for this snapshot, or SkipLocked skipped it.
    NotVisible,
}

/// The two conflict shapes a write can meet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conflict {
    /// Another transaction holds the row and has not ended. `holder` is its
    /// top-level id.
    InProgress {
        /// The holding transaction's top-level id.
        holder: TxnId,
    },
    /// Another transaction committed a change after our snapshot. `latest`
    /// is for `fetch_latest_committed`, not for `fetch`.
    CommittedAfterSnapshot {
        /// The newer commit's timestamp.
        commit_ts: Hlc,
        /// The newest version's locator, when known.
        latest: Option<RowLocator>,
    },
}

/// PostgreSQL's four row-lock modes (access layer §6.10); mirrors
/// `cascade_txn_api::LockMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowLockMode {
    /// `FOR KEY SHARE`.
    KeyShare,
    /// `FOR SHARE`.
    Share,
    /// `FOR NO KEY UPDATE`.
    NoKeyUpdate,
    /// `FOR UPDATE`.
    Update,
}

impl RowLockMode {
    /// The lock-manager mode this maps to.
    pub fn to_txn(self) -> LockMode {
        match self {
            RowLockMode::KeyShare => LockMode::KeyShare,
            RowLockMode::Share => LockMode::Share,
            RowLockMode::NoKeyUpdate => LockMode::NoKeyUpdate,
            RowLockMode::Update => LockMode::Update,
        }
    }

    /// Layer §6.10's compatibility table. Symmetric.
    pub fn conflicts_with(self, held: RowLockMode) -> bool {
        self.to_txn().conflicts_with(held.to_txn())
    }
}

/// Whether a blocked write may wait (C3: only `lock_row` takes this).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitPolicy {
    /// Wait through the seam, with the transaction layer's bound.
    Wait,
    /// Return `Conflict::InProgress` at once.
    DontWait,
    /// Skip the row: `NotVisible` from a write, no row from a scan.
    SkipLocked,
}

/// `lock_row`'s result: `row` is `Some` exactly when `outcome` is `Done`.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locked {
    /// The lock's outcome.
    pub outcome: WriteOutcome,
    /// The projected row, when acquired.
    pub row: Option<RowRef>,
}

/// The result of a speculative insertion (layer §6.9).
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub enum SpeculativeResult {
    /// Installed: must be completed or aborted before the statement ends.
    Installed(SpecToken),
    /// Another transaction is inserting the same key right now.
    KeyBusy(Conflict),
    /// The key is already taken by a committed row visible to us.
    UniqueViolation {
        /// The arbitrating index.
        index: IndexId,
        /// The taken key.
        key: cascade_pgtypes::KeyBytes,
    },
}

/// An installed speculative insertion (C4). Not `Clone`: it is consumed by
/// complete or abort.
#[derive(Debug, PartialEq, Eq)]
pub struct SpecToken {
    rel: crate::ids::RelId,
    id: cascade_txn_api::SpecId,
}

impl SpecToken {
    /// Engines construct tokens through this hidden constructor.
    #[doc(hidden)]
    pub fn engine_new(rel: crate::ids::RelId, id: cascade_txn_api::SpecId) -> Self {
        SpecToken { rel, id }
    }

    /// The relation the token belongs to.
    pub fn rel(&self) -> crate::ids::RelId {
        self.rel
    }

    /// The transaction-layer token id.
    #[doc(hidden)]
    pub fn id(&self) -> cascade_txn_api::SpecId {
        self.id
    }
}

/// The lock-manager key shape carried in outcomes that reference keys.
#[allow(dead_code)]
type KeyBytes = cascade_pgtypes::KeyBytes;

#[allow(unused)]
fn _tid_shape_check(_: Tid) {}
