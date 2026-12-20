//! The conformance suite's harness, report, fixtures, and shared helpers
//! (access-api design §9.1). The groups themselves live in `groups.rs` —
//! written once, run against every engine.

use std::sync::Arc;

use cascade_telemetry::Span;
use cascade_txn_api::{ScriptedWorld, TxnCtx, VisibilitySource};
use cascade_types::{DatabaseId, Hlc, OpCtx, TenantContext};

use crate::access::TableAccess;
use crate::descriptor::{ColumnDef, IndexDef, KeyShape, TableDescriptor};
use crate::fake::LocatorFlavour;
use crate::ids::{ColId, IndexId, RelId};
use crate::row::{ColumnType, Datum, Projection, Row};

/// The plug every engine's tests provide (design §9.1): fresh tables per
/// descriptor, the scripted world, the flavour's locator expectations.
pub trait TableHarness {
    /// The table type under test.
    type Table: TableAccess;

    /// A fresh, empty table for the descriptor.
    fn create(&mut self, desc: &TableDescriptor) -> Self::Table;

    /// The scripted transaction world.
    fn world(&self) -> &Arc<ScriptedWorld>;

    /// The locator movement this flavour expects.
    fn flavour(&self) -> LocatorFlavour;

    /// Arms I/O injection on the table's next entry (S10.2). Returns false
    /// when the harness cannot inject — the case records a skip.
    fn inject_io(&mut self, _t: &Self::Table) -> bool {
        false
    }

    /// Pins the maintenance watermark (S12). Default: no-op.
    fn set_watermark(&mut self, _t: &Self::Table, _ts: Hlc) {}

    /// Wires the status source maintenance resolves through (S12). Default:
    /// no-op.
    fn set_status_source(&mut self, _t: &Self::Table, _src: Arc<dyn VisibilitySource>) {}
}

/// The full suite report: passed case ids and capability-gated skips.
#[derive(Debug, Default)]
pub struct SuiteReport {
    /// Passed case ids, in run order.
    pub passed: Vec<&'static str>,
    /// Capability-gated skips: (case id, reason).
    pub skipped: Vec<(&'static str, &'static str)>,
}

impl SuiteReport {
    /// Records one passed case.
    pub fn pass(&mut self, id: &'static str) {
        self.passed.push(id);
    }

    /// Records one capability-gated skip.
    pub fn skip(&mut self, id: &'static str, reason: &'static str) {
        self.skipped.push((id, reason));
    }
}

/// Runs S2–S13 against `h` (design §9.1). Each case panics with its id on
/// failure; capability-gated cases land in `skipped` — the driver asserts
/// the exact expected skip list, so an engine cannot pass by omission
/// without it showing.
pub async fn run_all<H: TableHarness>(h: &mut H) -> SuiteReport {
    let mut r = SuiteReport::default();
    super::groups::s2_basic(h, &mut r).await;
    super::groups::s3_update_delete(h, &mut r).await;
    super::groups::s4_conflicts(h, &mut r).await;
    super::groups::s5_recheck(h, &mut r).await;
    super::groups::s6_row_locks(h, &mut r).await;
    super::groups::s7_unique(h, &mut r).await;
    super::groups::s8_speculative(h, &mut r).await;
    super::groups::s9_scans(h, &mut r).await;
    super::groups::s10_errors(h, &mut r).await;
    super::groups::s11_ddl(h, &mut r).await;
    super::groups::s12_maintenance(h, &mut r).await;
    super::groups::s13_statements(h, &mut r).await;
    r
}

// ---- fixtures (design §9.1) ----

/// `t(id int8 PRIMARY KEY, email text UNIQUE, name text)` — the suite's
/// main fixture. Works on both flavours: the flavour is the harness's
/// choice; the descriptor's key shape drives the engine's organizing key.
pub fn fixture_t(rel: RelId) -> TableDescriptor {
    TableDescriptor {
        rel,
        kind: crate::ids::StorageKind::Iot,
        scope: cascade_types::ScopeId(1),
        schema_version: cascade_txn_api::SchemaVersion(1),
        columns: vec![
            ColumnDef { id: ColId(0), ty: ColumnType::Int8, nullable: false },
            ColumnDef { id: ColId(1), ty: ColumnType::Text, nullable: true },
            ColumnDef { id: ColId(2), ty: ColumnType::Text, nullable: true },
        ],
        key: KeyShape::Primary(vec![ColId(0)]),
        indexes: vec![
            IndexDef { id: IndexId(1), key_columns: vec![ColId(0)], unique: true },
            IndexDef { id: IndexId(2), key_columns: vec![ColId(1)], unique: true },
        ],
        toast: crate::descriptor::ToastPolicy::Never,
    }
}

/// A table with no key (the heap-only shape): `u(id int8, val text)`.
pub fn fixture_nopk(rel: RelId) -> TableDescriptor {
    TableDescriptor {
        rel,
        kind: crate::ids::StorageKind::Heap,
        scope: cascade_types::ScopeId(1),
        schema_version: cascade_txn_api::SchemaVersion(1),
        columns: vec![
            ColumnDef { id: ColId(0), ty: ColumnType::Int8, nullable: false },
            ColumnDef { id: ColId(1), ty: ColumnType::Text, nullable: true },
        ],
        key: KeyShape::None,
        indexes: vec![],
        toast: crate::descriptor::ToastPolicy::Never,
    }
}

/// One row for [`fixture_t`]: (id, email, name).
pub fn row_t(id: i64, email: &str, name: &str) -> Row {
    Row(vec![
        Datum::Int64(id),
        Datum::Text(email.to_string()),
        Datum::Text(name.to_string()),
    ])
}

/// One row for [`fixture_nopk`]: (id, val).
#[allow(dead_code)]
pub fn row_u(id: i64, val: &str) -> Row {
    Row(vec![Datum::Int64(id), Datum::Text(val.to_string())])
}

// ---- shared helpers ----

/// A context over a fresh no-op span (each case creates its own span so the
/// borrow lives through the case's futures).
pub fn ctx<'a>(span: &'a Span) -> OpCtx<'a> {
    OpCtx::new(TenantContext::for_database(DatabaseId(1)), span)
}

/// Begins one statement and leases the fixtures' schema version (1) —
/// the caller-obligation analog of the catalog's lease (R-C3).
pub async fn bs(txn: &mut TxnCtx) {
    txn.begin_statement().await.expect("begin statement");
    txn.set_schema_version(cascade_txn_api::SchemaVersion(1));
}

/// Ends one statement.
pub fn es(txn: &mut TxnCtx) {
    txn.end_statement();
}

/// Commits, expecting success; returns the commit timestamp.
pub async fn commit_ok(world: &Arc<ScriptedWorld>, txn: TxnCtx) -> Hlc {
    world.commit(txn).await.expect("commit")
}

/// The all-columns projection for an n-column table.
pub fn proj_all(n: u16) -> Projection {
    Projection::all(n)
}
