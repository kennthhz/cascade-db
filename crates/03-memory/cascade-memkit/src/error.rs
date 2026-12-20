//! The kit's failure model: allocation failure is a **value**, never an
//! abort (FR-3.5; clippy.toml bans the abort path workspace-wide).
//!
//! Nothing in this crate — or anywhere above it — calls
//! `std::alloc::handle_alloc_error`. Every growth site names its memory
//! class and its cap at birth (FR-3.1), and a cap crossing surfaces here.

use std::fmt;

/// The kit's failure type (FR-3.2, FR-3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemError {
    /// An arena allocation crossed its statement's work-memory cap
    /// (FR-3.2). The executor translates this: spillable operators spill
    /// to `TempStore` (Class T), everything else fails the statement with
    /// PostgreSQL's out-of-memory SQLSTATE `54000` (FR-5.3).
    ArenaFull {
        /// The cap the arena was built with (bytes).
        cap: usize,
        /// The bytes this single allocation requested.
        requested: usize,
    },
    /// A meter operation ran with no meter attached (a context that never
    /// carried database identity). v1: recording is optional; caps are not.
    NoMeter,
}

impl fmt::Display for MemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MemError::ArenaFull { cap, requested } => {
                write!(f, "arena cap {cap} exceeded: requested {requested} more bytes")
            }
            MemError::NoMeter => write!(f, "no meter attached to this context"),
        }
    }
}

impl std::error::Error for MemError {}

/// Convenience alias for kit results.
pub type MemResult<T> = Result<T, MemError>;

/// Session admission failure (FR-5.4): the accept path refused a new
/// session because the ledger's live session budget is exhausted. The
/// session layer maps this to PostgreSQL `53300` (`too_many_connections`)
/// via `cascade-error` (task T7.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAdmitError {
    /// Live sessions or their live memory gauge is at the budget.
    BudgetExhausted,
}

impl fmt::Display for SessionAdmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionAdmitError::BudgetExhausted => {
                write!(f, "session memory budget exhausted")
            }
        }
    }
}

impl std::error::Error for SessionAdmitError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_full_reports_cap_and_request() {
        let e = MemError::ArenaFull { cap: 1024, requested: 32 };
        assert_eq!(
            e.to_string(),
            "arena cap 1024 exceeded: requested 32 more bytes"
        );
    }

    #[test]
    fn errors_are_values_not_panics() {
        // The FR-3.5 law, as a test: construction and matching are the only
        // things one can do with a failure here.
        let e: MemResult<i32> = Err(MemError::NoMeter);
        assert!(matches!(e, Err(MemError::NoMeter)));
    }
}
