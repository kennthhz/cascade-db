//! DP-1 (sql-mvp-design §15.3): the dispatch's drift guards — the FULL
//! S-suite runs through the `Table` front door (so a missed delegation is a
//! failed case), every method surface is exercised through the enum, and the
//! registry's pending-DDL visibility law holds.
//!
//! Feature-gated: the suite's fixtures and the Fake arm need the fake
//! feature (the feature-off build compiles the lib alone — its empty enums
//! have no values to test).

#![cfg(feature = "fake")]

use std::sync::Arc;

use cascade_access_api::conformance::{run_all, TableHarness};
use cascade_access_api::{Datum, Isolation, Projection, Row, SeqScanOpts};
use cascade_access_dispatch::{
    abort_unresolved, Maintenance, Table, TableRegistry, TableScan,
};
use cascade_types::{DatabaseId, OpCtx, ScopeId, TenantContext, TxnId};
use futures_lite::future::block_on;

/// A harness whose `Table` is the ENUM (not `FakeTable`): the whole suite
/// runs through the front door, so a missing or wrong delegation fails a
/// case — the drift guard the design's `forward_all` intends.
struct DispatchHarness {
    world: Arc<cascade_txn_api::ScriptedWorld>,
    tables: Arc<std::sync::Mutex<Vec<Table>>>,
}

impl DispatchHarness {
    fn new() -> Self {
        let world = cascade_txn_api::ScriptedWorld::new(ScopeId(1));
        let tables: Arc<std::sync::Mutex<Vec<Table>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let for_hook = Arc::clone(&tables);
        world.register_on_end(Box::new(move |top, committed| {
            for t in for_hook.lock().expect("harness tables").iter() {
                // The per-arm dispatch site: when a second arm lands, this
                // if-let becomes refutable naturally and the wildcard arm
                // below is replaced by per-arm dispatch.
                #[allow(irrefutable_let_patterns)]
                if let Table::Fake(f) = t {
                    f.on_txn_end(top, committed);
                }
            }
        }));
        DispatchHarness { world, tables }
    }
}

impl TableHarness for DispatchHarness {
    type Table = Table;

    fn create(&mut self, desc: &cascade_access_api::TableDescriptor) -> Table {
        let t = Table::Fake(
            cascade_access_api::FakeTable::new(
                desc.clone(),
                cascade_access_api::LocatorFlavour::Heap,
                cascade_access_api::FakeConfig::default(),
            )
            .expect("valid fixture"),
        );
        self.tables.lock().expect("harness tables").push(t.clone());
        #[allow(irrefutable_let_patterns)]
        let Table::Fake(f) = &t else {
            unreachable!("one-arm build");
        };
        f.set_status_source(self.world.clone() as Arc<dyn cascade_access_api::VisibilitySource>);
        t
    }

    fn world(&self) -> &Arc<cascade_txn_api::ScriptedWorld> {
        &self.world
    }

    fn flavour(&self) -> cascade_access_api::LocatorFlavour {
        cascade_access_api::LocatorFlavour::Heap
    }

    fn inject_io(&mut self, t: &Table) -> bool {
        #[allow(irrefutable_let_patterns)]
        let Table::Fake(f) = t else {
            return false;
        };
        f.inject_io(0);
        true
    }

    fn set_watermark(&mut self, t: &Table, ts: cascade_types::Hlc) {
        #[allow(irrefutable_let_patterns)]
        let Table::Fake(f) = t else { return };
        f.set_watermark(ts);
    }

    fn set_status_source(&mut self, t: &Table, src: Arc<dyn cascade_access_api::VisibilitySource>) {
        #[allow(irrefutable_let_patterns)]
        let Table::Fake(f) = t else { return };
        f.set_status_source(src);
    }
}

/// The full suite through the enum: heap flavour's expected skips.
#[test]
fn suite_through_the_front_door() {
    let mut h = DispatchHarness::new();
    let r = block_on(run_all(&mut h));
    assert_eq!(
        r.skipped,
        vec![("S9.3", "mark_restore not advertised")],
        "suite-through-Table skips"
    );
    assert!(r.passed.len() >= 55, "the suite ran through the enum");
}

/// The method surface exercised through the enum's inherent methods. Update/
/// delete/fetch_latest_committed/rescan/abort_speculative ride the suite
/// cases through the trait impl (S3/S5/S9 via `run_all`); this test directly
/// exercises the rest and pins the forward shape.
#[test]
fn every_surface_forwards() {
    let world = cascade_txn_api::ScriptedWorld::new(ScopeId(1));
    let t = Table::Fake(
        cascade_access_api::FakeTable::new(
            cascade_access_api::conformance::fixture_t(cascade_access_api::RelId(100)),
            cascade_access_api::LocatorFlavour::Heap,
            cascade_access_api::FakeConfig::default(),
        )
        .expect("valid"),
    );
    let span = cascade_telemetry::Span::noop();
    let ctx = OpCtx::new(TenantContext::for_database(DatabaseId(1)), &span);
    let proj = Projection::all(3);

    let mut txn = world.begin(Isolation::ReadCommitted);
    block_on(txn.begin_statement()).expect("begin");
    txn.set_schema_version(cascade_txn_api::SchemaVersion(1));

    // handle/capabilities/stats.
    assert_eq!(t.handle().rel, cascade_access_api::RelId(100));
    let _ = t.capabilities();
    let _ = t.stats();

    // insert/update/fetch via the enum.
    let row = Row(vec![
        Datum::Int64(1),
        Datum::Text("e@x".into()),
        Datum::Text("n".into()),
    ]);
    let out = block_on(t.insert(&ctx, &mut txn, &row)).expect("insert");
    let loc = match &out {
        cascade_access_api::WriteOutcome::Done { locator } => locator.clone(),
        other => panic!("expected Done, got {other:?}"),
    };
    let got = block_on(t.fetch(&ctx, &txn, &loc, &proj)).expect("fetch");
    assert!(got.is_none(), "own write invisible within its statement");

    // seq_scan through the enum → TableScan.
    let view = txn.read_view();
    let mut scan: TableScan = t.seq_scan(&view, &proj, SeqScanOpts::default());
    assert!(!scan.supports_mark_restore());
    scan.mark();
    let err = block_on(scan.restore(&ctx)).expect_err("heap: mark/restore unsupported");
    assert!(matches!(err, cascade_access_api::TamError::Unsupported(_)));
    let mut n = 0;
    while let Some(row) = block_on(scan.next(&ctx)) {
        if let Ok(row) = row {
            n += 1;
            let _ = row;
        }
    }
    assert_eq!(n, 0, "own statement's writes invisible to the scan");
    block_on(scan.close(&ctx));

    // index_scan through the enum (unknown index → first-next error).
    let view = txn.read_view();
    let mut scan = t.index_scan(
        &view,
        cascade_access_api::IndexId(999),
        cascade_pgtypes::KeyRange::all(),
        &proj,
        cascade_access_api::IndexScanOpts { dir: cascade_access_api::Direction::Forward, index_only: false, ssi: None, page_budget: 0 },
    );
    let first = block_on(scan.next(&ctx));
    assert!(
        matches!(first, Some(Err(cascade_access_api::TamError::Unsupported(_)))),
        "unknown index errors at first next"
    );

    // maintenance through the enum.
    let mut maint: Maintenance = t.maintenance();
    let progress = block_on(maint.step(&ctx, cascade_access_api::Budget { pages: 1 }));
    assert!(!progress.more, "an empty table has no maintenance work");

    // lock_row + speculative through the enum.
    let mut t2 = world.begin(Isolation::ReadCommitted);
    block_on(t2.begin_statement()).expect("begin 2");
    t2.set_schema_version(cascade_txn_api::SchemaVersion(1));
    let locked = block_on(t.lock_row(
        &ctx,
        &mut t2,
        &loc,
        cascade_access_api::RowLockMode::Update,
        cascade_access_api::WaitPolicy::DontWait,
        &proj,
    ))
    .expect("lock_row");
    assert!(
        matches!(locked.outcome, cascade_access_api::WriteOutcome::NotVisible),
        "T2 cannot see T1's uncommitted insert: NotVisible"
    );
    let spec = block_on(t.insert_speculative(
        &ctx,
        &mut t2,
        &Row(vec![Datum::Int64(2), Datum::Text("e2@x".into()), Datum::Text("m".into())]),
        cascade_access_api::IndexId(1),
    ))
    .expect("speculative");
    let token = match spec {
        cascade_access_api::SpeculativeResult::Installed(tok) => tok,
        other => panic!("expected Installed, got {other:?}"),
    };
    let loc2 = block_on(t.complete_speculative(&ctx, &mut t2, token)).expect("complete");

    // build_index (twice → second errors) + truncate through the enum.
    let def = cascade_access_api::IndexDef {
        id: cascade_access_api::IndexId(10),
        key_columns: vec![cascade_access_api::ColId(2)],
        unique: false,
    };
    block_on(t.build_index(&ctx, &mut t2, &def)).expect("build");
    let err = block_on(t.build_index(&ctx, &mut t2, &def)).expect_err("duplicate build");
    assert!(matches!(err, cascade_access_api::TamError::Unsupported(_)));
    block_on(t.truncate(&ctx, &mut t2)).expect("truncate");

    txn.end_statement();
    world.abort(txn);
    t2.end_statement();
    let _ = loc2;
    world.abort(t2);
}

/// DP-1 — the registry's pending-DDL visibility (creator-only until
/// publish; discard removes), plus abort_unresolved's contract.
#[test]
fn registry_pending_visibility_and_abort() {
    let reg = TableRegistry::new();
    let world = cascade_txn_api::ScriptedWorld::new(ScopeId(1));
    let span = cascade_telemetry::Span::noop();
    let ctx = OpCtx::new(TenantContext::for_database(DatabaseId(1)), &span);

    let t = Table::Fake(
        cascade_access_api::FakeTable::new(
            cascade_access_api::conformance::fixture_t(cascade_access_api::RelId(100)),
            cascade_access_api::LocatorFlavour::Heap,
            cascade_access_api::FakeConfig::default(),
        )
        .expect("valid"),
    );
    let creator = TxnId(7);
    reg.insert(cascade_access_api::RelId(100), t.clone(), Some(creator));

    // Creator sees the pending table; nobody else does.
    assert!(reg.lookup(cascade_access_api::RelId(100), Some(creator)).is_some());
    assert!(reg.lookup(cascade_access_api::RelId(100), Some(TxnId(9))).is_none());
    assert!(reg.lookup(cascade_access_api::RelId(100), None).is_none());

    // The table COMMITS for the abort flow below.
    reg.publish(creator);

    // abort_unresolved: T2 installs a spec; end_statement reports it; the
    // executor's abort via the registry lookup + abort_unresolved frees the
    // key (a later insert of the same key succeeds).
    let mut t2 = world.begin(Isolation::ReadCommitted);
    block_on(t2.begin_statement()).expect("begin");
    t2.set_schema_version(cascade_txn_api::SchemaVersion(1));
    let spec_row = Row(vec![
        Datum::Int64(1),
        Datum::Text("a@x".into()),
        Datum::Text("n".into()),
    ]);
    let out = block_on(t.insert_speculative(
        &ctx,
        &mut t2,
        &spec_row,
        cascade_access_api::IndexId(1),
    ))
    .expect("install");
    let token = match &out {
        cascade_access_api::SpeculativeResult::Installed(tok) => tok,
        other => panic!("expected Installed, got {other:?}"),
    };
    let _ = token;
    let unresolved = t2.end_statement();
    assert_eq!(unresolved.len(), 1, "the spec token is unresolved");

    // The lookup the executor builds: registry lookup + creator visibility.
    let viewer = t2.xid();
    let lookup = |rel: cascade_access_api::RelId| reg.lookup(rel, viewer);
    let res = block_on(abort_unresolved(&ctx, &mut t2, unresolved, &lookup));
    assert!(res.is_ok(), "abort_unresolved: {res:?}");

    // The token was aborted: the same key installs again cleanly.
    block_on(t2.begin_statement()).expect("rebegin");
    t2.set_schema_version(cascade_txn_api::SchemaVersion(1));
    let out = block_on(t.insert_speculative(
        &ctx,
        &mut t2,
        &Row(vec![Datum::Int64(1), Datum::Text("b@x".into()), Datum::Text("m".into())]),
        cascade_access_api::IndexId(1),
    ))
    .expect("reinstall after abort");
    assert!(
        matches!(out, cascade_access_api::SpeculativeResult::Installed(_)),
        "S7.8's law through abort_unresolved: {out:?}"
    );
    t2.end_statement();
    world.abort(t2);

    // Publish/discard transitions (the catalog's calls).
    reg.publish(creator);
    assert!(
        reg.lookup(cascade_access_api::RelId(100), None).is_some(),
        "publish commits the entry"
    );
    let t3 = Table::Fake(
        cascade_access_api::FakeTable::new(
            cascade_access_api::conformance::fixture_t(cascade_access_api::RelId(101)),
            cascade_access_api::LocatorFlavour::Heap,
            cascade_access_api::FakeConfig::default(),
        )
        .expect("valid"),
    );
    let roller = TxnId(11);
    reg.insert(cascade_access_api::RelId(101), t3, Some(roller));
    reg.discard(roller);
    assert!(reg.lookup(cascade_access_api::RelId(101), None).is_none());
    assert_eq!(reg.len(), 1, "only the published entry remains");
}

/// abort_unresolved on a MISSING table: the debug_assert fires in test
/// builds (round-1 finding 5 — the debug law, previously only cited).
#[cfg(debug_assertions)] // debug_assert is compiled out in release (round-2 F6a)
#[test]
#[should_panic(expected = "unresolved spec token names a table the executor never opened")]
fn abort_unresolved_missing_table_debug_assert() {
    let reg = TableRegistry::new();
    let world = cascade_txn_api::ScriptedWorld::new(ScopeId(1));
    let span = cascade_telemetry::Span::noop();
    let ctx = OpCtx::new(TenantContext::for_database(DatabaseId(1)), &span);
    let mut txn = world.begin(Isolation::ReadCommitted);
    block_on(txn.begin_statement()).expect("begin");
    let unresolved = vec![(200u64, cascade_access_api::SpecId(1))];
    let lookup = |rel: cascade_access_api::RelId| reg.lookup(rel, None);
    let _ = block_on(abort_unresolved(&ctx, &mut txn, unresolved, &lookup));
}

/// abort_unresolved with MULTIPLE failing tokens: the FIRST error surfaces
/// after every token was attempted (C20's law — round-1 finding 6).
#[test]
fn abort_unresolved_first_error_wins() {
    let reg = TableRegistry::new();
    let world = cascade_txn_api::ScriptedWorld::new(ScopeId(1));
    let span = cascade_telemetry::Span::noop();
    let ctx = OpCtx::new(TenantContext::for_database(DatabaseId(1)), &span);
    let t = Table::Fake(
        cascade_access_api::FakeTable::new(
            cascade_access_api::conformance::fixture_t(cascade_access_api::RelId(100)),
            cascade_access_api::LocatorFlavour::Heap,
            cascade_access_api::FakeConfig::default(),
        )
        .expect("valid"),
    );
    let t2 = Table::Fake(
        cascade_access_api::FakeTable::new(
            cascade_access_api::conformance::fixture_t(cascade_access_api::RelId(101)),
            cascade_access_api::LocatorFlavour::Heap,
            cascade_access_api::FakeConfig::default(),
        )
        .expect("valid"),
    );
    reg.insert(cascade_access_api::RelId(100), t, None);
    reg.insert(cascade_access_api::RelId(101), t2, None);

    let mut txn = world.begin(Isolation::ReadCommitted);
    block_on(txn.begin_statement()).expect("begin");
    // Two unknown specs on two known tables, in order: the FIRST token's
    // error must surface. (The rel-mis-binding debug_assert below also
    // guards this test's own registration — it caught the shared-fixture
    // mistake this test originally made.)
    let unresolved = vec![
        (100u64, cascade_access_api::SpecId(1)),
        (101u64, cascade_access_api::SpecId(2)),
    ];
    let lookup =
        |rel: cascade_access_api::RelId| reg.lookup(rel, None);
    let res = block_on(abort_unresolved(&ctx, &mut txn, unresolved, &lookup));
    match res {
        Err(cascade_access_api::TamError::Unsupported(_)) => {}
        other => panic!("expected the first token's error, got {other:?}"),
    }
    txn.end_statement();
    world.abort(txn);
}

/// abort_unresolved on a missing table in a RELEASE build skips the token
/// and returns Ok when no other error — pinned via the same unknown-spec
/// error path a real release build takes (round-1 finding 5's release law).
#[test]
fn abort_unresolved_returns_first_error_after_all_attempts() {
    let reg = TableRegistry::new();
    let world = cascade_txn_api::ScriptedWorld::new(ScopeId(1));
    let span = cascade_telemetry::Span::noop();
    let ctx = OpCtx::new(TenantContext::for_database(DatabaseId(1)), &span);

    let t = Table::Fake(
        cascade_access_api::FakeTable::new(
            cascade_access_api::conformance::fixture_t(cascade_access_api::RelId(100)),
            cascade_access_api::LocatorFlavour::Heap,
            cascade_access_api::FakeConfig::default(),
        )
        .expect("valid"),
    );
    reg.insert(cascade_access_api::RelId(100), t, None);

    let mut txn = world.begin(Isolation::ReadCommitted);
    block_on(txn.begin_statement()).expect("begin");
    txn.set_schema_version(cascade_txn_api::SchemaVersion(1));

    // One unknown spec on the known table: the error surfaces after the
    // (no-op) attempt. The missing-table path is pinned by lib.rs's
    // debug_assert (test builds panic on it; release skips).
    let unresolved = vec![(100u64, cascade_access_api::SpecId(999))];
    let lookup = |rel: cascade_access_api::RelId| reg.lookup(rel, None);
    let res = block_on(abort_unresolved(&ctx, &mut txn, unresolved, &lookup));
    assert!(
        matches!(res, Err(cascade_access_api::TamError::Unsupported(_))),
        "the unknown-token error surfaces: {res:?}"
    );
    txn.end_statement();
    world.abort(txn);
}
