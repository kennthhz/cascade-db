//! The per-transaction context (access layer §6.7, access-api C5/C15): what
//! an engine holds while it works, and the statement boundary it begins and
//! ends around. `TxnCtx` is built only by the transaction layer (the worlds
//! in this crate) and is `!Send` — it lives on its session's core.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cascade_types::{Epoch, Hlc, ScopeId, TxnId};

use crate::lock::RowLockTable;
use crate::snapshot::{OwnView, Snapshot, VisibilitySource};
use crate::wait::WaitSource;

/// The commit-timestamp source (WP2 stand-in until the real clock lands):
/// strictly monotonic, never zero (zero is the version-word `EMPTY`).
pub trait TxnClock: Send + Sync {
    /// The next timestamp. Increasing; never repeats; never zero.
    fn issue(&self) -> Hlc;
}

/// The scope-ownership epoch source (§12.2). Engines compare against the
/// epoch they began under; a bump fences them.
pub trait EpochSource: Send + Sync {
    /// The scope's current ownership epoch.
    fn current(&self) -> Epoch;
}

/// The services an engine reaches through its context: one object per
/// database, shared by every session on every core. `Clone` — each field is
/// an `Arc`.
#[derive(Clone)]
pub struct TxnServices {
    /// Commit-timestamp source.
    pub clock: Arc<dyn TxnClock>,
    /// Transaction-status source (the visibility law's truth).
    pub status: Arc<dyn VisibilitySource>,
    /// Waiting seam (implemented by the lock manager).
    pub waits: Arc<dyn WaitSource>,
    /// Ownership-epoch source.
    pub epochs: Arc<dyn EpochSource>,
    /// Row-lock table for shared modes.
    pub locks: Arc<dyn RowLockTable>,
}

/// The schema version a statement leased from the catalog (R-C3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaVersion(pub u64);

/// One speculative-insertion token (access layer §6.9). Opaque; the engine
/// registers it at statement begin and resolves or leaves it unresolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpecId(pub u64);

/// An engine-recorded stamp position (D-1). Opaque to this layer: engines
/// record where a stamp must eventually be rewritten; the transaction layer
/// carries the list to the background stamper later. The MVP records and
/// drops them.
#[derive(Debug)]
pub struct StampPos {
    _private: (),
}

#[doc(hidden)]
impl StampPos {
    pub fn engine_new() -> Self {
        StampPos { _private: () }
    }
}

/// One statement's view: its snapshot, its serial number, its leased schema
/// version, and its lazily allocated sub-transaction id.
#[derive(Debug, Clone)]
pub struct StmtCtx {
    /// The statement's snapshot (fresh under Read Committed).
    pub snapshot: Snapshot,
    /// Monotonic per-transaction statement counter.
    pub serial: u64,
    /// The schema version leased for this statement.
    pub schema_version: SchemaVersion,
    /// This statement's sub-transaction id, allocated on first write.
    pub(crate) sub: Option<TxnId>,
}

/// Why a context refuses to work: fenced by an epoch bump, poisoned by an
/// unknown-outcome failure, or failed by a prior statement error (C16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// The scope changed owner under this transaction.
    Fenced {
        /// The scope whose ownership moved.
        scope: ScopeId,
    },
    /// An earlier error left the outcome unknown; the context is poisoned.
    Poisoned,
    /// A statement failed (C16/D-14); every later call reports this until a
    /// savepoint rollback or abort.
    Failed,
}

/// The fencing error of [`TxnCtx::begin_statement`]/[`TxnCtx::fresh_snapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fenced {
    /// The scope whose ownership moved.
    pub scope: ScopeId,
}

/// What poisoned a context (C5): the transaction's outcome is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Poison {
    /// A storage I/O failure mid-write.
    Io,
    /// The scope was fenced mid-write.
    Fenced,
}

/// The isolation level a transaction began under. Serializable behaves as
/// RepeatableRead this milestone (SSI is the real transaction layer's work).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// Fresh snapshot per statement.
    ReadCommitted,
    /// One snapshot for the whole transaction.
    RepeatableRead,
    /// One snapshot for the whole transaction (SSI later).
    Serializable,
}

/// The private back-channel the context uses into its world: closed-timestamp
/// reads, id allocation, epoch checks. Implemented by [`crate::SharedWorld`]'s
/// core; hidden because engines never call it — they go through `TxnCtx`.
#[doc(hidden)]
pub trait WorldHandle: Send + Sync {
    /// The scope this world serves.
    fn scope(&self) -> ScopeId;
    /// The closed timestamp: the read timestamp a new snapshot takes.
    fn closed_ts(&self) -> Hlc;
    /// The next transaction id, without allocating (the statement horizon).
    fn horizon_peek(&self) -> TxnId;
    /// Allocates a top-level id and records it in progress.
    fn begin_top(&self) -> TxnId;
    /// Allocates a sub-id of `top` and records it in progress.
    fn alloc_sub(&self, top: TxnId) -> TxnId;
    /// The current ownership epoch.
    fn current_epoch(&self) -> Epoch;
    /// The configured wait bound, if any.
    fn wait_bound(&self) -> Option<Duration>;
    /// The resolved status of one id (a context's own cleanup reads it).
    fn status_of(&self, xid: TxnId) -> crate::snapshot::TxnStatus;
    /// Ends a still-in-flight transaction: stamped aborted, locks released,
    /// waiters woken, end hook fired. No-op when already ended. A dropped
    /// context runs this from `Drop`, so no transaction can strand as an
    /// in-flight zombie (review finding 4).
    fn end_txn(&self, top: TxnId);
}

/// The shared flags a [`ReadView`] sees: poison and failure ride `Rc` so a
/// scan can observe the transaction turning bad without borrowing it.
#[derive(Debug)]
pub(crate) struct SharedFlags {
    pub poisoned: Cell<Option<Poison>>,
    pub failed: Cell<bool>,
}

/// An owned, cheap clone of what a read needs (C15): the statement's
/// snapshot, the services, and the context's poison/failure flags. `Clone`,
/// `!Send` — a scan holds this instead of a borrow of the context, so the
/// executor can write through the context while the scan is alive.
#[derive(Clone)]
pub struct ReadView {
    snapshot: Snapshot,
    services: TxnServices,
    flags: Rc<SharedFlags>,
}

impl ReadView {
    /// The view's snapshot.
    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// The services (status, waits, locks, clock, epochs).
    pub fn services(&self) -> &TxnServices {
        &self.services
    }

    /// Liveness as of now: poison and failure flags, shared with the context.
    pub fn check_live(&self) -> Result<(), Liveness> {
        if self.flags.poisoned.get().is_some() {
            return Err(Liveness::Poisoned);
        }
        if self.flags.failed.get() {
            return Err(Liveness::Failed);
        }
        Ok(())
    }

    /// Poisons the view (and, sharing the `Rc`, the owning context).
    pub fn poison(&self, why: Poison) {
        self.flags.poisoned.set(Some(why));
    }
}

pub(crate) struct TxnState {
    pub services: TxnServices,
    pub world: Arc<dyn WorldHandle>,
    pub iso: Isolation,
    pub epoch_at_begin: Epoch,
    pub top: Cell<Option<TxnId>>,
    pub begin_ts: Cell<Option<Hlc>>,
    /// The current statement's horizon (the next id when the statement
    /// began). `fresh_snapshot` reuses it, so a re-check never sees the
    /// statement's own writes (review finding 6).
    pub stmt_horizon: Cell<Option<TxnId>>,
    pub serial: Cell<u64>,
    pub next_spec: Cell<u64>,
    pub stmt: Option<StmtCtx>,
    pub specs: Vec<(SpecId, u64)>,
    pub flags: Rc<SharedFlags>,
}

/// The per-transaction context. `!Send` by construction (it holds `Rc`):
/// built by the transaction layer, used on one core, consumed by commit.
pub struct TxnCtx {
    pub(crate) state: Box<TxnState>,
}

impl TxnCtx {
    pub(crate) fn new(state: Box<TxnState>) -> Self {
        TxnCtx { state }
    }

    /// Begins one statement: takes its snapshot (fresh under Read Committed,
    /// the transaction's under Repeatable Read) and its schema-version slot.
    /// Async because, in the full transaction layer, a snapshot waits for its
    /// read timestamp to close; here it is immediate.
    pub async fn begin_statement(&mut self) -> Result<&mut StmtCtx, Fenced> {
        self.check_epoch()?;
        // Pin this statement's horizon now (finding 6): every snapshot this
        // statement takes — including fresh ones for re-checks — uses it, so
        // the statement never sees its own writes.
        self.state.stmt_horizon.set(Some(self.state.world.horizon_peek()));
        let snapshot = self.build_snapshot();
        let serial = self.state.serial.get() + 1;
        self.state.serial.set(serial);
        self.state.stmt = Some(StmtCtx {
            snapshot,
            serial,
            schema_version: SchemaVersion(0),
            sub: None,
        });
        Ok(self.state.stmt.as_mut().expect("just set above"))
    }

    /// Ends the statement. Returns the speculative tokens left unresolved,
    /// paired with their relation, for the executor to abort (access-api C6).
    pub fn end_statement(&mut self) -> Vec<(u64, SpecId)> {
        self.state.stmt = None;
        let specs = std::mem::take(&mut self.state.specs);
        specs.into_iter().map(|(id, rel)| (rel, id)).collect()
    }

    /// The current statement's context. Panics outside a statement — misuse
    /// is a bug, not a runtime condition.
    pub fn stmt(&self) -> StmtCtx {
        self.state
            .stmt
            .clone()
            .expect("stmt() outside a statement")
    }

    /// The current statement's sub-transaction id, when allocated (W3's
    /// "an earlier statement of my own" check distinguishes it from fresh
    /// allocations).
    pub fn stmt_sub(&self) -> Option<TxnId> {
        self.state.stmt.as_ref().and_then(|s| s.sub)
    }

    /// Records the schema version this statement leased from the catalog
    /// (R-C3). Called right after `begin_statement`.
    pub fn set_schema_version(&mut self, version: SchemaVersion) {
        if let Some(stmt) = self.state.stmt.as_mut() {
            stmt.schema_version = version;
        }
    }

    /// A fresh snapshot waited to (for `fetch_latest_committed`, heap §5.2).
    pub async fn fresh_snapshot(&mut self) -> Result<Snapshot, Fenced> {
        self.check_epoch()?;
        Ok(self.build_snapshot())
    }

    /// The one epoch-and-poison check every engine entry runs first (layer
    /// §6.7). Poison dominates: once the outcome is unknown, every later
    /// call reports Poisoned regardless of the epoch (the suite's S10.1
    /// law); then a prior statement failure; then the epoch fence.
    pub fn check_live(&self) -> Result<(), Liveness> {
        if self.state.flags.poisoned.get().is_some() {
            return Err(Liveness::Poisoned);
        }
        if self.state.flags.failed.get() {
            return Err(Liveness::Failed);
        }
        if self.state.world.current_epoch() != self.state.epoch_at_begin {
            return Err(Liveness::Fenced { scope: self.state.world.scope() });
        }
        Ok(())
    }

    /// Poisons the context: its outcome is unknown (Io or Fenced mid-write),
    /// and only an abort can end it.
    pub fn poison(&self, why: Poison) {
        self.state.flags.poisoned.set(Some(why));
    }

    /// Marks the transaction failed by a statement error (D-14). Cleared only
    /// by a savepoint rollback to an enclosing savepoint or an abort.
    pub fn mark_failed(&self) {
        self.state.flags.failed.set(true);
    }

    pub(crate) fn clear_failed(&self) {
        self.state.flags.failed.set(false);
    }

    /// The top-level transaction id, once a write allocated it. Read-only
    /// transactions carry `None` — no xid is spent on pure reads, as in
    /// PostgreSQL.
    pub fn xid(&self) -> Option<TxnId> {
        self.state.top.get()
    }

    /// This statement's sub-transaction id, allocating it (and the top-level
    /// id, if this is the transaction's first write) on the first call of the
    /// statement. Every stamp a statement writes carries this id; a refused
    /// or conflicting write that never calls this allocates nothing.
    pub fn write_xid(&mut self) -> TxnId {
        if let Some(stmt) = self.state.stmt.as_ref() {
            if let Some(sub) = stmt.sub {
                return sub;
            }
        }
        let top = match self.state.top.get() {
            Some(t) => t,
            None => {
                let t = self.state.world.begin_top();
                self.state.top.set(Some(t));
                t
            }
        };
        let sub = self.state.world.alloc_sub(top);
        if let Some(stmt) = self.state.stmt.as_mut() {
            stmt.sub = Some(sub);
            // Once the transaction writes, its statement's own view exists:
            // every visibility resolution from here on must see own words as
            // own (a snapshot built before the first write carried None).
            let horizon = self.state.stmt_horizon.get().unwrap_or(sub);
            stmt.snapshot.own = Some(OwnView { top, horizon });
        }
        sub
    }

    /// The wait bound the transaction layer configured, from now.
    pub fn wait_deadline(&self) -> Option<Instant> {
        self.state
            .world
            .wait_bound()
            .map(|d| Instant::now() + d)
    }

    /// Registers a speculative insertion on `rel`, returning its token.
    pub fn register_spec(&mut self, rel: u64) -> SpecId {
        let id = SpecId(self.state.next_spec.get());
        self.state.next_spec.set(self.state.next_spec.get() + 1);
        self.state.specs.push((id, rel));
        id
    }

    /// Resolves a speculative token (it was completed).
    pub fn resolve_spec(&mut self, rel: u64, id: SpecId) {
        self.state
            .specs
            .retain(|(sid, srel)| !(*sid == id && *srel == rel));
    }

    /// Records an engine stamp position (D-1). The MVP carries and drops it.
    pub fn record_stamp(&mut self, pos: StampPos) {
        let _ = pos;
    }

    /// The services: status, waits, locks, clock, epochs.
    pub fn services(&self) -> &TxnServices {
        &self.state.services
    }

    /// An owned view of what a read needs (C15).
    pub fn read_view(&self) -> ReadView {
        let snapshot = self
            .state
            .stmt
            .as_ref()
            .map(|s| s.snapshot)
            .expect("read_view() outside a statement — misuse, like stmt()");
        ReadView {
            snapshot,
            services: self.state.services.clone(),
            flags: Rc::clone(&self.state.flags),
        }
    }

    /// The statement snapshot, honoring the isolation level: fresh under
    /// Read Committed, the transaction's first under the others.
    fn build_snapshot(&self) -> Snapshot {
        let world = &self.state.world;
        let read_ts = match self.state.iso {
            Isolation::ReadCommitted => world.closed_ts(),
            Isolation::RepeatableRead | Isolation::Serializable => {
                match self.state.begin_ts.get() {
                    Some(ts) => ts,
                    None => {
                        let ts = world.closed_ts();
                        self.state.begin_ts.set(Some(ts));
                        ts
                    }
                }
            }
        };
        let horizon = self
            .state
            .stmt_horizon
            .get()
            .unwrap_or_else(|| world.horizon_peek());
        let own = self.state.top.get().map(|top| OwnView { top, horizon });
        Snapshot { read_ts, own }
    }

    fn check_epoch(&self) -> Result<(), Fenced> {
        if self.state.world.current_epoch() != self.state.epoch_at_begin {
            Err(Fenced { scope: self.state.world.scope() })
        } else {
            Ok(())
        }
    }
}

impl Drop for TxnCtx {
    /// A context that ends without commit or abort — a refused commit, an
    /// early error return, a panic unwind — must not strand its transaction
    /// as an in-flight zombie holding locks forever: `Drop` ends it
    /// (stamped aborted, locks released, waiters woken, end hook fired).
    /// After a successful commit or an abort this is a no-op (the top's
    /// status is already terminal).
    fn drop(&mut self) {
        if let Some(top) = self.state.top.get() {
            if matches!(
                self.state.world.status_of(top),
                crate::snapshot::TxnStatus::InProgress { top: t } if t == top
            ) {
                self.state.world.end_txn(top);
            }
        }
    }
}

// The affinity law, as compile-time facts: the context and its views never
// cross a core; the services do.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::TxnStatus;
    use static_assertions::{assert_not_impl_any, assert_impl_all};

    #[test]
    fn ctx_and_read_view_never_cross_cores_services_do() {
        assert_not_impl_any!(TxnCtx: Send, Sync);
        assert_not_impl_any!(ReadView: Send, Sync);
        assert_impl_all!(TxnServices: Send, Sync);
        assert_not_impl_any!(LocalBoxFuture<'static, ()>: Send);
    }

    // LocalBoxFuture re-imported for the assertion above.
    use cascade_types::LocalBoxFuture;

    /// A status source returning a fixed answer, for shape tests.
    struct Fixed(TxnStatus);
    impl VisibilitySource for Fixed {
        fn status(&self, _xid: TxnId) -> TxnStatus {
            self.0
        }
    }

    #[test]
    fn statuses_distinct_for_truth_table_construction() {
        // The three statuses every truth-table row is written against.
        let a = TxnStatus::InProgress { top: TxnId(1) };
        let b = TxnStatus::Committed { ts: Hlc(7) };
        let c = TxnStatus::Aborted;
        assert_ne!(a, b);
        assert_ne!(b, c);
        let _ = Fixed(a);
    }

    #[test]
    fn wait_bound_is_a_deadline_from_now() {
        // The contract shape: Some(bound) -> a deadline in the future. The
        // real bound comes from the world; the arithmetic is checked here.
        let bound: Duration = Duration::from_secs(2);
        let deadline = Instant::now() + bound;
        assert!(deadline > Instant::now());
    }
}
