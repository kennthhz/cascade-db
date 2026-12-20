//! The dispatch enums above the engines (L5): the public front door the
//! executor holds (access-api design §6.1/§7, A13). The enum's methods only
//! forward — the trait is the private plug the suites use, and this crate is
//! its one non-test consumer (impl `TableAccess for Table` so the whole
//! S-suite runs through the front door).
//!
//! Arm-adding law: when an engine lands, add its arm to every `match` in the
//! delegations below — the compiler's exhaustiveness check plus
//! `tests/dispatch.rs`'s full-surface calls are the drift guards (design
//! §7's `forward_all` intent, expressed as matches).

#![deny(missing_docs)]
// Feature-off build: every delegation parameter is unused (the enum is
// empty — no value can exist), but the methods stay UNCONDITIONAL because
// the trait impls (RowScan/TableAccess/MaintenanceStep) need them and the
// surface is stable per C2's empty-enum semantics.
#![cfg_attr(not(feature = "fake"), allow(unused_variables, unreachable_code, unreachable_patterns))]

pub mod registry;

#[cfg(feature = "fake")]
use cascade_access_api::fake::{FakeMaint, FakeScan, FakeTable};
use cascade_access_api::{
    AmCapabilities, Budget, ColumnSet, IndexDef, IndexId, Locked, MaintenanceStep, Progress,
    Projection, Row, RowLocator, RowRef, RowScan, ScanParams, ScanRow, SeqScanOpts,
    SpecToken, SpeculativeResult, TableAccess, TamError, WaitPolicy, WriteOutcome,
};
use cascade_types::OpCtx;

pub use registry::{TableEntry, TableRegistry};
pub use cascade_access_api::{RelId, TableHandle};
#[cfg(feature = "fake")]
pub use cascade_access_api::fake::LocatorFlavour;

/// The executor's table handle: one arm per engine (A13). Only the Fake arm
/// exists this milestone; the Heap/Iot arms land with their engines.
#[derive(Clone)]
pub enum Table {
    /// The in-memory multi-version engine (the suites' reference model).
    #[cfg(feature = "fake")]
    Fake(FakeTable),
}

impl Table {
    /// The planner's name for this table in its scope.
    pub fn handle(&self) -> cascade_access_api::TableHandle {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.handle(),
        }
    }

    /// The engine's capability report (never load-bearing for correctness).
    pub fn capabilities(&self) -> &AmCapabilities {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.capabilities(),
        }
    }

    /// The planner's statistics.
    pub fn stats(&self) -> cascade_access_api::TableStats {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.stats(),
        }
    }

    /// Inserts one row.
    pub async fn insert(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        row: &Row,
    ) -> Result<WriteOutcome, TamError> {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.insert(ctx, txn, row).await,
        }
    }

    /// Updates the row at `loc`.
    pub async fn update(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        loc: &RowLocator,
        new: &Row,
        changed: &ColumnSet,
    ) -> Result<WriteOutcome, TamError> {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.update(ctx, txn, loc, new, changed).await,
        }
    }

    /// Deletes the row at `loc`.
    pub async fn delete(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        loc: &RowLocator,
    ) -> Result<WriteOutcome, TamError> {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.delete(ctx, txn, loc).await,
        }
    }

    /// Locks the row (SELECT ... FOR ...).
    pub async fn lock_row(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        loc: &RowLocator,
        mode: cascade_access_api::RowLockMode,
        wait: WaitPolicy,
        proj: &Projection,
    ) -> Result<Locked, TamError> {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.lock_row(ctx, txn, loc, mode, wait, proj).await,
        }
    }

    /// Upsert step 1: install a speculative insertion arbitrated by `index`.
    pub async fn insert_speculative(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        row: &Row,
        index: IndexId,
    ) -> Result<SpeculativeResult, TamError> {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.insert_speculative(ctx, txn, row, index).await,
        }
    }

    /// Upsert step 2: complete an installed speculative insertion.
    pub async fn complete_speculative(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        token: SpecToken,
    ) -> Result<RowLocator, TamError> {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.complete_speculative(ctx, txn, token).await,
        }
    }

    /// Aborts an installed speculative insertion.
    pub async fn abort_speculative(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        token: SpecToken,
    ) -> Result<(), TamError> {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.abort_speculative(ctx, txn, token).await,
        }
    }

    /// Reads the row at `loc` under the statement's snapshot.
    pub async fn fetch(
        &self,
        ctx: &OpCtx<'_>,
        txn: &cascade_access_api::TxnCtx,
        loc: &RowLocator,
        proj: &Projection,
    ) -> Result<Option<RowRef>, TamError> {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.fetch(ctx, txn, loc, proj).await,
        }
    }

    /// Reads the newest committed version (Read Committed re-checks).
    pub async fn fetch_latest_committed(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        loc: &RowLocator,
        proj: &Projection,
    ) -> Result<Option<(RowLocator, RowRef)>, TamError> {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.fetch_latest_committed(ctx, txn, loc, proj).await,
        }
    }

    /// Opens a sequential scan. Does no work (layer §6.8).
    pub fn seq_scan(
        &self,
        view: &cascade_access_api::ReadView,
        proj: &Projection,
        opts: SeqScanOpts,
    ) -> TableScan {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => TableScan::Fake(t.seq_scan(view, proj, opts)),
        }
    }

    /// Opens an index scan over `range`. Does no work.
    pub fn index_scan(
        &self,
        view: &cascade_access_api::ReadView,
        index: IndexId,
        range: cascade_pgtypes::KeyRange,
        proj: &Projection,
        opts: cascade_access_api::IndexScanOpts,
    ) -> TableScan {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => TableScan::Fake(t.index_scan(view, index, range, proj, opts)),
        }
    }

    /// DDL phase: builds (or verifies) one index.
    pub async fn build_index(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        def: &IndexDef,
    ) -> Result<(), TamError> {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.build_index(ctx, txn, def).await,
        }
    }

    /// DDL phase: truncates the table.
    pub async fn truncate(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
    ) -> Result<(), TamError> {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => t.truncate(ctx, txn).await,
        }
    }

    /// The maintenance step handle (purge/vacuum, budgeted).
    pub fn maintenance(&self) -> Maintenance {
        match *self {
            #[cfg(feature = "fake")]
            Table::Fake(ref t) => Maintenance::Fake(t.maintenance()),
        }
    }
}

/// The scan front door (A13): forwards [`crate_access::RowScan`].
pub enum TableScan {
    /// The fake engine's scan.
    #[cfg(feature = "fake")]
    Fake(FakeScan),
}

impl TableScan {
    /// The next visible row, or `None` at the end.
    pub async fn next(&mut self, ctx: &OpCtx<'_>) -> Option<Result<ScanRow, TamError>> {
        match *self {
            #[cfg(feature = "fake")]
            TableScan::Fake(ref mut s) => s.next(ctx).await,
        }
    }

    /// Restarts with new parameters at the same snapshot.
    pub async fn rescan(
        &mut self,
        ctx: &OpCtx<'_>,
        params: &ScanParams,
    ) -> Result<(), TamError> {
        match *self {
            #[cfg(feature = "fake")]
            TableScan::Fake(ref mut s) => s.rescan(ctx, params).await,
        }
    }

    /// Whether mark/restore is supported (merge joins).
    pub fn supports_mark_restore(&self) -> bool {
        match *self {
            #[cfg(feature = "fake")]
            TableScan::Fake(ref s) => s.supports_mark_restore(),
        }
    }

    /// Marks the current position (only where supported).
    pub fn mark(&mut self) {
        match *self {
            #[cfg(feature = "fake")]
            TableScan::Fake(ref mut s) => s.mark(),
        }
    }

    /// Restores to the mark (only where supported).
    pub async fn restore(&mut self, ctx: &OpCtx<'_>) -> Result<(), TamError> {
        match *self {
            #[cfg(feature = "fake")]
            TableScan::Fake(ref mut s) => s.restore(ctx).await,
        }
    }

    /// Closes the scan (engines release their pins).
    pub async fn close(&mut self, ctx: &OpCtx<'_>) {
        match *self {
            #[cfg(feature = "fake")]
            TableScan::Fake(ref mut s) => s.close(ctx).await,
        }
    }
}

/// The scan's trait impl over the enum: lets `type Scan = TableScan`
/// satisfy the contract's associated type while production code keeps
/// calling the inherent methods.
impl RowScan for TableScan {
    async fn next(&mut self, ctx: &OpCtx<'_>) -> Option<Result<ScanRow, TamError>> {
        TableScan::next(self, ctx).await
    }

    async fn rescan(&mut self, ctx: &OpCtx<'_>, params: &ScanParams) -> Result<(), TamError> {
        TableScan::rescan(self, ctx, params).await
    }

    fn supports_mark_restore(&self) -> bool {
        TableScan::supports_mark_restore(self)
    }

    fn mark(&mut self) {
        TableScan::mark(self)
    }

    async fn restore(&mut self, ctx: &OpCtx<'_>) -> Result<(), TamError> {
        TableScan::restore(self, ctx).await
    }

    async fn close(&mut self, ctx: &OpCtx<'_>) {
        TableScan::close(self, ctx).await
    }
}

/// The maintenance front door (A13).
pub enum Maintenance {
    /// The fake engine's purge/vacuum step.
    #[cfg(feature = "fake")]
    Fake(FakeMaint),
}

impl Maintenance {
    /// One budgeted step.
    pub async fn step(&mut self, ctx: &OpCtx<'_>, budget: Budget) -> Progress {
        match *self {
            #[cfg(feature = "fake")]
            Maintenance::Fake(ref mut m) => m.step(ctx, budget).await,
        }
    }
}

impl MaintenanceStep for Maintenance {
    async fn step(&mut self, ctx: &OpCtx<'_>, budget: Budget) -> Progress {
        Maintenance::step(self, ctx, budget).await
    }
}

/// The trait impl over the enum: the suite's plug now names the front door,
/// so the whole S-suite runs through it (DP-1/AC-1.3's law). Production code
/// still names the enum's inherent methods, never this trait.
impl TableAccess for Table {
    type Scan = TableScan;
    type Maint = Maintenance;

    fn handle(&self) -> TableHandle {
        Table::handle(self)
    }

    fn capabilities(&self) -> &AmCapabilities {
        Table::capabilities(self)
    }

    fn stats(&self) -> cascade_access_api::TableStats {
        Table::stats(self)
    }

    async fn insert(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        row: &Row,
    ) -> Result<WriteOutcome, TamError> {
        Table::insert(self, ctx, txn, row).await
    }

    async fn update(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        loc: &RowLocator,
        new: &Row,
        changed: &ColumnSet,
    ) -> Result<WriteOutcome, TamError> {
        Table::update(self, ctx, txn, loc, new, changed).await
    }

    async fn delete(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        loc: &RowLocator,
    ) -> Result<WriteOutcome, TamError> {
        Table::delete(self, ctx, txn, loc).await
    }

    async fn lock_row(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        loc: &RowLocator,
        mode: cascade_access_api::RowLockMode,
        wait: WaitPolicy,
        proj: &Projection,
    ) -> Result<Locked, TamError> {
        Table::lock_row(self, ctx, txn, loc, mode, wait, proj).await
    }

    async fn insert_speculative(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        row: &Row,
        index: IndexId,
    ) -> Result<SpeculativeResult, TamError> {
        Table::insert_speculative(self, ctx, txn, row, index).await
    }

    async fn complete_speculative(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        t: SpecToken,
    ) -> Result<RowLocator, TamError> {
        Table::complete_speculative(self, ctx, txn, t).await
    }

    async fn abort_speculative(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        t: SpecToken,
    ) -> Result<(), TamError> {
        Table::abort_speculative(self, ctx, txn, t).await
    }

    async fn fetch(
        &self,
        ctx: &OpCtx<'_>,
        txn: &cascade_access_api::TxnCtx,
        loc: &RowLocator,
        proj: &Projection,
    ) -> Result<Option<RowRef>, TamError> {
        Table::fetch(self, ctx, txn, loc, proj).await
    }

    async fn fetch_latest_committed(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        loc: &RowLocator,
        proj: &Projection,
    ) -> Result<Option<(RowLocator, RowRef)>, TamError> {
        Table::fetch_latest_committed(self, ctx, txn, loc, proj).await
    }

    fn seq_scan(
        &self,
        view: &cascade_access_api::ReadView,
        proj: &Projection,
        opts: SeqScanOpts,
    ) -> TableScan {
        Table::seq_scan(self, view, proj, opts)
    }

    fn index_scan(
        &self,
        view: &cascade_access_api::ReadView,
        index: IndexId,
        range: cascade_pgtypes::KeyRange,
        proj: &Projection,
        opts: cascade_access_api::IndexScanOpts,
    ) -> TableScan {
        Table::index_scan(self, view, index, range, proj, opts)
    }

    async fn build_index(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
        def: &IndexDef,
    ) -> Result<(), TamError> {
        Table::build_index(self, ctx, txn, def).await
    }

    async fn truncate(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut cascade_access_api::TxnCtx,
    ) -> Result<(), TamError> {
        Table::truncate(self, ctx, txn).await
    }

    fn maintenance(&self) -> Maintenance {
        Table::maintenance(self)
    }
}

/// Aborts the speculative tokens a statement left unresolved (access-api C6,
/// design §7's free function). The executor calls it with `end_statement`'s
/// list and a lookup from relation id to the statement's open tables. A
/// relation with no table is a bug: `debug_assert!` and go on with the rest;
/// the FIRST error is returned after every token was attempted.
///
/// The lookup returns `Table` by value (`Table` is `Clone` — the fake arm is
/// `Arc`-backed), so no borrow of the registry survives the awaits.
pub async fn abort_unresolved(
    ctx: &OpCtx<'_>,
    txn: &mut cascade_access_api::TxnCtx,
    unresolved: Vec<(u64, cascade_access_api::SpecId)>,
    lookup: &dyn Fn(RelId) -> Option<Table>,
) -> Result<(), TamError> {
    let mut first_err: Option<TamError> = None;
    for (rel, spec_id) in unresolved {
        let rel = RelId(rel);
        match lookup(rel) {
            Some(table) => {
                // The looked-up table must BE the token's relation (a
                // mis-bound lookup would silently abort the wrong table's
                // spec — round-1 finding 9).
                debug_assert_eq!(
                    table.handle().rel,
                    rel,
                    "abort_unresolved: lookup mis-bound rel {rel:?}"
                );
                let token = cascade_access_api::SpecToken::engine_new(rel, spec_id);
                if let Err(e) = table.abort_speculative(ctx, txn, token).await {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
            None => {
                debug_assert!(
                    false,
                    "unresolved spec token names a table the executor never opened: {rel:?}"
                );
            }
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}


