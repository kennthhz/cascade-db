//! The table access contract every engine implements (L5), plus the
//! in-memory fake engine and the conformance suite — access-api design
//! §5–§9, with the Int32 delta (sql-mvp-design §4).
//!
//! The traits here are the *private plug the suites use*; the public API is
//! the dispatch enum in `cascade-access-dispatch` (A13). Every contract type
//! the executor sees is defined in this crate or re-exported through it.

#![deny(missing_docs)]

pub mod access;
pub mod caps;
pub mod descriptor;
pub mod error;
pub mod ids;
pub mod keys;
pub mod locator;
pub mod outcome;
pub mod row;
pub mod scan;

#[cfg(feature = "fake")]
pub mod fake;
#[cfg(feature = "fake")]
pub use fake::{FakeConfig, FakeMaint, FakeScan, FakeTable, LocatorFlavour};
#[cfg(feature = "conformance")]
pub mod conformance;

pub use access::{MaintenanceStep, RowScan, TableAccess};
pub use caps::{AmCapabilities, Budget, Progress, TableStats};
pub use descriptor::{ColumnDef, IndexDef, KeyShape, TableDescriptor, ToastPolicy};
pub use error::{FailCause, TamError};
pub use ids::{ColId, IndexId, RelId, StorageKind, TableHandle, Tid};
pub use keys::{encode_key, nonunique_entry_key, unique_probe_key};
pub use locator::{index_key_lock, RowLocator};
pub use outcome::{
    Conflict, Locked, RowLockMode, SpecToken, SpeculativeResult, WaitPolicy, WriteOutcome,
};
pub use row::{ColumnSet, ColumnType, Datum, Projection, Row, RowRef};
pub use scan::{
    Direction, IndexScanOpts, ResumeHint, ScanParams, ScanRow, SeqScanOpts, SsiReporter,
};

// The transaction context and views this contract consumes (L4).
pub use cascade_txn_api::{
    Isolation, LockKey, LockMode, ReadView, RowVisibility, Snapshot, SpecId, StampPos, TxnCtx,
    TxnStatus, Visibility, VisibilitySource, WaitSource,
};
/// The transaction context under its suite-facing alias.
pub use cascade_txn_api as txn;
