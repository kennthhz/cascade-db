//! The traits (access-api design §6, C3): the plug the conformance suite is
//! written against. Only `cascade-access-dispatch` and test code name them;
//! production signatures use the dispatch enums. The futures are `!Send` on
//! purpose (thread-per-core, layer §6.1) — hence the lint allowance (C21).

use crate::caps::{Budget, Progress, TableStats, AmCapabilities};
use crate::descriptor::IndexDef;
use crate::ids::{IndexId, TableHandle};
use crate::locator::RowLocator;
use crate::outcome::{Locked, RowLockMode, SpecToken, SpeculativeResult, WaitPolicy, WriteOutcome};
use crate::row::{ColumnSet, Projection, Row, RowRef};
use crate::scan::{IndexScanOpts, ScanParams, ScanRow, SeqScanOpts};
use cascade_txn_api::{ReadView, TxnCtx};
use cascade_types::OpCtx;

/// The table access contract. Every implementation must, on entry:
/// 1. `txn.check_live()?` before anything else;
/// 2. for a write, refuse with `SchemaStale` when the statement's schema
///    version is older than the descriptor's;
/// 3. for a write, take `txn.write_xid()` only once it is known the call
///    will write.
#[allow(async_fn_in_trait)] // the futures must stay !Send (layer §6.1, C21)
pub trait TableAccess {
    /// The scan type this engine returns.
    type Scan: RowScan;

    /// The maintenance-step type this engine returns.
    type Maint: MaintenanceStep;

    /// The planner's name for this table in its scope.
    fn handle(&self) -> TableHandle;

    /// The engine's capability report (never load-bearing for correctness).
    fn capabilities(&self) -> &AmCapabilities;

    /// The planner's statistics.
    fn stats(&self) -> TableStats;

    /// Inserts one row (already NOT-NULL-validated by the executor).
    async fn insert(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        row: &Row,
    ) -> Result<WriteOutcome, TamError>;

    /// Updates the row at `loc` to `new`; `changed` names the changed
    /// columns.
    async fn update(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        loc: &RowLocator,
        new: &Row,
        changed: &ColumnSet,
    ) -> Result<WriteOutcome, TamError>;

    /// Deletes the row at `loc`.
    async fn delete(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        loc: &RowLocator,
    ) -> Result<WriteOutcome, TamError>;

    /// Locks the row (SELECT ... FOR ...), returning the row when acquired.
    async fn lock_row(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        loc: &RowLocator,
        mode: RowLockMode,
        wait: WaitPolicy,
        proj: &Projection,
    ) -> Result<Locked, TamError>;

    /// Upsert step 1: install a speculative insertion arbitrated by `index`.
    async fn insert_speculative(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        row: &Row,
        index: IndexId,
    ) -> Result<SpeculativeResult, TamError>;

    /// Upsert step 2: complete an installed speculative insertion.
    async fn complete_speculative(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        t: SpecToken,
    ) -> Result<RowLocator, TamError>;

    /// Aborts an installed speculative insertion (key freed, waiters woken).
    async fn abort_speculative(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        t: SpecToken,
    ) -> Result<(), TamError>;

    /// Reads the row at `loc` under the statement's snapshot.
    async fn fetch(
        &self,
        ctx: &OpCtx<'_>,
        txn: &TxnCtx,
        loc: &RowLocator,
        proj: &Projection,
    ) -> Result<Option<RowRef>, TamError>;

    /// Reads the newest committed version (Read Committed re-checks, heap
    /// §5.2): waits out in-flight holders, returns the newest live version.
    async fn fetch_latest_committed(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        loc: &RowLocator,
        proj: &Projection,
    ) -> Result<Option<(RowLocator, RowRef)>, TamError>;

    /// Opens a sequential scan. Does no work (layer §6.8).
    fn seq_scan(&self, view: &ReadView, proj: &Projection, opts: SeqScanOpts) -> Self::Scan;

    /// Opens an index scan over `range`. Does no work.
    fn index_scan(
        &self,
        view: &ReadView,
        index: IndexId,
        range: cascade_pgtypes::KeyRange,
        proj: &Projection,
        opts: IndexScanOpts,
    ) -> Self::Scan;

    /// DDL phase: builds (or verifies) one index.
    async fn build_index(
        &self,
        ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        def: &IndexDef,
    ) -> Result<(), TamError>;

    /// DDL phase: truncates the table (commit makes it permanent, abort
    /// clears it).
    async fn truncate(&self, ctx: &OpCtx<'_>, txn: &mut TxnCtx) -> Result<(), TamError>;

    /// The maintenance step handle (purge/vacuum, budgeted).
    fn maintenance(&self) -> Self::Maint;
}

/// One scan over one table. Owns its state: it holds a [`ReadView`], not a
/// borrow of the context, so the executor can write through the context
/// while the scan is alive (C15).
#[allow(async_fn_in_trait)]
pub trait RowScan {
    /// The next visible row, or `None` at the end.
    async fn next(&mut self, ctx: &OpCtx<'_>) -> Option<Result<ScanRow, TamError>>;

    /// Restarts with new parameters at the same snapshot (nested-loop join
    /// inner).
    async fn rescan(&mut self, ctx: &OpCtx<'_>, params: &ScanParams) -> Result<(), TamError>;

    /// Whether mark/restore is supported (merge joins).
    fn supports_mark_restore(&self) -> bool;

    /// Marks the current position (only where supported).
    fn mark(&mut self);

    /// Restores to the mark (only where supported).
    async fn restore(&mut self, ctx: &OpCtx<'_>) -> Result<(), TamError>;

    /// Closes the scan (engines release their pins).
    async fn close(&mut self, ctx: &OpCtx<'_>);
}

/// One bounded unit of background maintenance (purge/vacuum).
#[allow(async_fn_in_trait)]
pub trait MaintenanceStep {
    /// One budgeted step.
    async fn step(&mut self, ctx: &OpCtx<'_>, budget: Budget) -> Progress;
}

use crate::error::TamError;
