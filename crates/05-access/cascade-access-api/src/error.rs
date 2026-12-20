//! Engine errors and their SQLSTATEs (access-api design §5.8, C17).

use crate::ids::IndexId;
use cascade_pgtypes::KeyBytes;
use cascade_txn_api::SchemaVersion;
use cascade_types::{ScopeId, TxnId};

/// Every engine error carries its PostgreSQL SQLSTATE through
/// [`TamError::sqlstate`] (C17), so the executor raises the right code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TamError {
    /// Storage I/O failed; the transaction's outcome is unknown.
    #[error("storage I/O failed: {0}")]
    Io(String),
    /// The scope changed owner under this transaction.
    #[error("scope {scope:?} changed owner under this transaction")]
    Fenced {
        /// The fenced scope.
        scope: ScopeId,
    },
    /// The schema changed; the statement must restart at a leased version.
    #[error("schema changed; statement must restart at version {min_leased:?} or later")]
    SchemaStale {
        /// The lowest version the statement may restart at.
        min_leased: SchemaVersion,
    },
    /// The lock manager picked this transaction as the deadlock victim.
    #[error("deadlock detected")]
    Deadlock,
    /// A lock wait outlived the user's `lock_timeout`.
    #[error("lock wait exceeded lock_timeout")]
    LockTimeout,
    /// The context is poisoned by an earlier failure (C16: the original L5
    /// cause is not carried — L4 remembers only that a failure happened).
    #[error("transaction is poisoned by an earlier failure")]
    Poisoned,
    /// The statement failed after changing rows (D-14): commit is blocked
    /// until a savepoint rollback or abort.
    #[error("statement failed after changing rows: {cause}")]
    StatementFailed {
        /// Why the statement failed.
        cause: FailCause,
    },
    /// A row exceeds the engine's maximum size.
    #[error("row of {len} bytes exceeds the maximum of {max}")]
    RowTooLarge {
        /// The row's encoded size.
        len: usize,
        /// The maximum allowed.
        max: usize,
    },
    /// A signature or feature exists before its implementation (C7).
    #[error("not supported: {0}")]
    Unsupported(&'static str),
}

/// The cause recorded inside a [`TamError::StatementFailed`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum FailCause {
    /// A unique index refused the key.
    #[error("duplicate key in index {index:?}")]
    UniqueViolation {
        /// The refusing index.
        index: IndexId,
        /// The refused key.
        key: KeyBytes,
    },
    /// A wait for another transaction outlived its bound, after the row
    /// step (so it is a failure, not a value).
    #[error("wait for transaction {holder:?} expired")]
    WaitExpired {
        /// The waited-for transaction's top id.
        holder: TxnId,
    },
    /// Every call after the first failure, until a savepoint rollback or
    /// abort (C16).
    #[error("current transaction is aborted")]
    PriorFailure,
}

impl TamError {
    /// The PostgreSQL SQLSTATE a client sees (C17's mapping).
    pub fn sqlstate(&self) -> &'static str {
        match self {
            TamError::Io(_) => "58030",                          // io_error
            TamError::Fenced { .. } => "08007",                  // connection_failure
            TamError::SchemaStale { .. } => "40001",             // serialization_failure
            TamError::Deadlock => "40P01",                       // deadlock_detected
            TamError::LockTimeout => "55P03",                    // lock_not_available
            TamError::Poisoned => "25P02",                       // in_failed_sql_transaction
            TamError::StatementFailed { cause } => match cause {
                FailCause::UniqueViolation { .. } => "23505",    // unique_violation
                FailCause::WaitExpired { .. } => "55P03",        // lock_not_available
                FailCause::PriorFailure => "25P02",              // in_failed_sql_transaction
            },
            TamError::RowTooLarge { .. } => "54000",             // program_limit_exceeded
            TamError::Unsupported(_) => "0A000",                 // feature_not_supported
        }
    }

    /// `Io` and `Fenced` leave the transaction's outcome unknown: the
    /// context must be poisoned before returning (layer §6.11).
    pub fn poisons(&self) -> bool {
        matches!(self, TamError::Io(_) | TamError::Fenced { .. })
    }
}

impl From<cascade_txn_api::Liveness> for TamError {
    fn from(l: cascade_txn_api::Liveness) -> Self {
        match l {
            cascade_txn_api::Liveness::Fenced { scope } => TamError::Fenced { scope },
            cascade_txn_api::Liveness::Poisoned => TamError::Poisoned,
            cascade_txn_api::Liveness::Failed => {
                TamError::StatementFailed { cause: FailCause::PriorFailure }
            }
        }
    }
}

impl From<cascade_txn_api::Fenced> for TamError {
    fn from(f: cascade_txn_api::Fenced) -> Self {
        TamError::Fenced { scope: f.scope }
    }
}
