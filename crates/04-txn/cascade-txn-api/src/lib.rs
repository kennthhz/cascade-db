//! The transaction seams engines consume (L4): snapshots, the visibility rule,
//! waiting, row locks, and the per-transaction context — plus, for the MVP, a
//! working single-node [`world::SharedWorld`] (the stand-in for the real
//! transaction layer) and a scripted [`fake::ScriptedWorld`] for the
//! conformance suites.
//!
//! Shapes follow [access-api design §4](../../05-access/cascade-access-api/AI/access-api-design.md);
//! the visibility truth tables follow the access layer design §6.6.
//!
//! Thread-affinity law (Rule 10): the world objects are `Send + Sync` (every
//! core shares one per database); [`TxnCtx`], [`ReadView`], and every future
//! they hand out are `!Send` — a transaction lives and dies on its own core.

#![deny(missing_docs)]

pub mod ctx;
pub mod lock;
pub mod snapshot;
pub mod wait;
pub mod world;

#[cfg(feature = "fake")]
pub mod fake;
#[cfg(feature = "fake")]
pub use fake::ScriptedWorld;

pub use ctx::{
    EpochSource, Fenced, Isolation, Liveness, Poison, ReadView, SchemaVersion, SpecId, StampPos,
    StmtCtx, TxnClock, TxnCtx, TxnServices,
};
pub use lock::{LockHolder, LockMode, RowLockTable};
pub use snapshot::{
    OwnView, RowVisibility, Snapshot, TxnStatus, Visibility, VisibilitySource,
};
pub use wait::{LockKey, WaitFor, Waited, WaitSource};
pub use world::{Savepoint, SharedWorld, WorldError};
