//! The suite drivers (access-api design §9, C11): S1–S13 against the fake's
//! two flavours, with the exact expected skip lists asserted — an engine
//! cannot pass by omission without it showing. The flavour-vs-flavour
//! runner (C12's reduced shape: single-writer scripts, the conflict paths
//! being covered exhaustively by the S-groups) cross-checks the two
//! flavours' observable rows.

use std::sync::{Arc, Mutex};

use cascade_access_api::conformance::{run_all, SuiteReport, TableHarness};
use cascade_access_api::{
    ColumnSet, ColId, Datum, FakeConfig, FakeTable, Isolation, LocatorFlavour, Projection, RelId,
    Row, RowScan, SeqScanOpts, TableAccess, TableDescriptor, VisibilitySource,
};
use cascade_txn_api::ScriptedWorld;
use cascade_types::{DatabaseId, OpCtx, ScopeId, TenantContext};
use futures_lite::future::block_on;

/// The fake harness: one scripted world, tables registered for the
/// end-of-transaction dispatch (truncate's pending flag rides it).
struct FakeHarness {
    world: Arc<ScriptedWorld>,
    flavour: LocatorFlavour,
    tables: Arc<Mutex<Vec<FakeTable>>>,
}

impl FakeHarness {
    fn new(flavour: LocatorFlavour) -> Self {
        let world = ScriptedWorld::new(ScopeId(1));
        let tables: Arc<Mutex<Vec<FakeTable>>> = Arc::new(Mutex::new(Vec::new()));
        let for_hook = Arc::clone(&tables);
        // One observer dispatches the end-of-transaction event to every
        // table this harness created (S11.3's truncate pending flag).
        world.register_on_end(Box::new(move |top, committed| {
            for t in for_hook.lock().expect("harness tables").iter() {
                t.on_txn_end(top, committed);
            }
        }));
        FakeHarness { world, flavour, tables }
    }

    fn run_suite(&mut self) -> SuiteReport {
        block_on(run_all(self))
    }
}

impl TableHarness for FakeHarness {
    type Table = FakeTable;

    fn create(&mut self, desc: &TableDescriptor) -> FakeTable {
        let t = FakeTable::new(desc.clone(), self.flavour, FakeConfig::default())
            .expect("the suite fixtures are valid descriptors");
        self.tables.lock().expect("harness tables").push(t.clone());
        // Maintenance resolves statuses through the world (S12's
        // aborted-creator and committed-deleter verdicts).
        t.set_status_source(self.world.clone() as Arc<dyn VisibilitySource>);
        t
    }

    fn world(&self) -> &Arc<ScriptedWorld> {
        &self.world
    }

    fn flavour(&self) -> LocatorFlavour {
        self.flavour
    }

    fn inject_io(&mut self, t: &FakeTable) -> bool {
        t.inject_io(0);
        true
    }

    fn set_watermark(&mut self, t: &FakeTable, ts: cascade_types::Hlc) {
        t.set_watermark(ts);
    }

    fn set_status_source(&mut self, t: &FakeTable, src: Arc<dyn VisibilitySource>) {
        t.set_status_source(src);
    }
}

/// The exact expected skip lists: the heap flavour cannot mark/restore;
/// the IOT flavour advertises it and runs everything.
fn assert_skips(r: &SuiteReport, flavour: LocatorFlavour) {
    match flavour {
        LocatorFlavour::Heap => assert_eq!(
            r.skipped,
            vec![("S9.3", "mark_restore not advertised")],
            "heap flavour skips"
        ),
        LocatorFlavour::Iot => assert_eq!(r.skipped, vec![], "IOT flavour skips"),
    }
    // The EXACT case list per flavour (F13): a dropped or reordered case
    // shows. S12 counts as two passes (S12.1+S12.2).
    let mut expected: Vec<&'static str> = vec![
        "S2.1", "S2.2", "S2.3", "S2.4", "S2.5",
        "S3.1", "S3.2", "S3.3", "S3.4", "S3.5",
        "S4.1", "S4.2", "S4.3", "S4.4", "S4.5", "S4.6", "S4.7", "S4.9", "S4.10", "S4.11",
        "S5.1", "S5.2", "S5.3",
        "S6.1", "S6.2", "S6.3", "S6.4", "S6.5", "S6.6",
        "S7.1", "S7.2", "S7.3", "S7.4", "S7.5", "S7.6", "S7.7", "S7.8",
        "S8.1", "S8.2", "S8.3", "S8.4", "S8.5",
        "S9.1", "S9.2", "S9.4", "S9.5", "S9.6", "S9.7",
        "S10.1", "S10.2", "S10.3", "S10.4", "S10.5",
        "S11.1", "S11.2", "S11.3",
        "S12.1", "S12.2",
        "S13.1", "S13.2", "S13.3", "S13.4",
    ];
    if flavour == LocatorFlavour::Iot {
        expected.push("S9.3");
    }
    let mut got = r.passed.clone();
    got.sort();
    expected.sort();
    assert_eq!(got, expected, "the exact suite case list ({flavour:?})");
}

#[test]
fn heap_flavour_passes_the_suite() {
    let mut h = FakeHarness::new(LocatorFlavour::Heap);
    let r = h.run_suite();
    assert_skips(&r, LocatorFlavour::Heap);
}

#[test]
fn iot_flavour_passes_the_suite() {
    let mut h = FakeHarness::new(LocatorFlavour::Iot);
    let r = h.run_suite();
    assert_skips(&r, LocatorFlavour::Iot);
}

// ---- AC-2: the Int32 delta cases ----

mod int32 {
    use super::*;
    use cascade_access_api::{encode_key, unique_probe_key, ColId, ColumnType, KeyShape, IndexId};

    fn t_with_int4_pk() -> TableDescriptor {
        TableDescriptor {
            rel: RelId(300),
            kind: cascade_access_api::StorageKind::Iot,
            scope: ScopeId(1),
            schema_version: cascade_txn_api::SchemaVersion(1),
            columns: vec![
                cascade_access_api::ColumnDef {
                    id: ColId(0),
                    ty: ColumnType::Int4,
                    nullable: false,
                },
                cascade_access_api::ColumnDef {
                    id: ColId(1),
                    ty: ColumnType::Text,
                    nullable: true,
                },
            ],
            key: KeyShape::Primary(vec![ColId(0)]),
            indexes: vec![cascade_access_api::IndexDef {
                id: IndexId(1),
                key_columns: vec![ColId(0)],
                unique: true,
            }],
            toast: cascade_access_api::ToastPolicy::Never,
        }
    }

    /// AC-2.a — int4 keys use the i64 canonicalization: int4 and int8 keys
    /// interleave in numeric order.
    #[test]
    fn int4_keys_interleave_with_int8() {
        let i4 = |v: i32| encode_key(&Row(vec![Datum::Int32(v)]), &[ColId(0)]).expect("key");
        let i8 = |v: i64| encode_key(&Row(vec![Datum::Int64(v)]), &[ColId(0)]).expect("key");
        assert!(i4(i32::MIN) < i4(-1), "int4 negative ordering");
        assert!(i4(0) < i4(i32::MAX), "int4 positive ordering");
        assert!(i4(-1) < i8(0) && i8(0) < i4(1), "int4/int8 interleave");
        assert!(i8(i64::from(i32::MIN)) == i4(i32::MIN), "width canonicalization");
    }

    /// AC-2.b — unique probes skip NULL keys and reject NUL-bearing text.
    #[test]
    fn int4_probe_and_nulls() {
        let some = unique_probe_key(
            &Row(vec![Datum::Int32(7), Datum::Text("x".into())]),
            &[ColId(0)],
        )
        .expect("probe");
        assert!(some.is_some());
        let none = unique_probe_key(
            &Row(vec![Datum::Null, Datum::Text("x".into())]),
            &[ColId(0), ColId(1)],
        )
        .expect("probe");
        assert!(none.is_none(), "nulls are distinct — no probe");
    }

    /// AC-2.c — a descriptor with an Int4 key column validates.
    #[test]
    fn int4_descriptor_validates() {
        assert!(t_with_int4_pk().validate().is_ok());
    }

    /// AC-2.d — Int32 rows insert and fetch round-trip through the fake
    /// (the executor's Int32 path end-to-end).
    #[test]
    fn int32_roundtrip_through_the_engine() {
        let world = ScriptedWorld::new(ScopeId(1));
        let t = FakeTable::new(
            t_with_int4_pk(),
            LocatorFlavour::Iot,
            FakeConfig::default(),
        )
        .expect("valid");
        let mut txn = world.begin(Isolation::ReadCommitted);
        block_on(txn.begin_statement()).expect("begin");
        txn.set_schema_version(cascade_txn_api::SchemaVersion(1));
        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(TenantContext::for_database(DatabaseId(1)), &span);
        let row = Row(vec![Datum::Int32(42), Datum::Text("answer".into())]);
        let out = block_on(t.insert(&ctx, &mut txn, &row)).expect("insert int32");
        let loc = match out {
            cascade_access_api::WriteOutcome::Done { locator } => locator,
            other => panic!("expected Done, got {other:?}"),
        };
        txn.end_statement();
        block_on(txn.begin_statement()).expect("begin 2");
        txn.set_schema_version(cascade_txn_api::SchemaVersion(1));
        let got = block_on(t.fetch(&ctx, &txn, &loc, &Projection::all(2))).expect("fetch");
        assert_eq!(
            got.map(|r| r.values),
            Some(vec![Datum::Int32(42), Datum::Text("answer".into())]),
            "AC-2.d: the Int32 row round-trips"
        );
        txn.end_statement();
        world.abort(txn);
    }
}

// ---- C12 (reduced) — the two flavours agree on observable rows ----

/// A deterministic op script driven identically against one fresh world per
/// flavour; after each op the visible row set (by value) must match. The
/// conflict paths park by construction, so the script is single-writer; the
/// S-groups cover conflicts exhaustively with scripted interleaving.
#[test]
fn the_two_flavours_agree_on_observable_rows() {
    for seed in 0..32u64 {
        run_script(seed);
    }
}

fn run_script(seed: u64) {
    // xorshift for the script decisions.
    let mut rng = seed | 1;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    struct Driver {
        world: Arc<ScriptedWorld>,
        t: FakeTable,
        txn: Option<cascade_txn_api::TxnCtx>,
        span: cascade_telemetry::Span,
    }
    let drive = |flavour: LocatorFlavour| -> Driver {
        let world = ScriptedWorld::new(ScopeId(1));
        let t = FakeTable::new(
            cascade_access_api::conformance::fixture_t(RelId(400)),
            flavour,
            FakeConfig::default(),
        )
        .expect("valid");
        let mut txn = world.begin(Isolation::ReadCommitted);
        block_on(txn.begin_statement()).expect("begin");
        txn.set_schema_version(cascade_txn_api::SchemaVersion(1));
        Driver { world, t, txn: Some(txn), span: cascade_telemetry::Span::noop() }
    };
    let mut a = drive(LocatorFlavour::Heap);
    let mut b = drive(LocatorFlavour::Iot);
    let mut next_id = 1i64;

    fn ctx_on(span: &cascade_telemetry::Span) -> OpCtx<'_> {
        OpCtx::new(TenantContext::for_database(DatabaseId(1)), span)
    }
    let visible_ids = |d: &mut Driver| -> Vec<String> {
        let txn = d.txn.as_mut().expect("open");
        let view = txn.read_view();
        let mut scan = d.t.seq_scan(&view, &Projection::all(3), SeqScanOpts::default());
        let mut ids = Vec::new();
        for _ in 0..200 {
            match block_on(scan.next(&ctx_on(&d.span))) {
                Some(Ok(row)) => ids.push(format!("{:?}", row.row.values[0])),
                Some(Err(e)) => panic!("unexpected scan error: {e}"),
                None => break,
            }
        }
        ids.sort();
        ids
    };
    for _ in 0..40 {
        let op = next() % 6;
        let id = (next() % 5) as i64;
        let ins_id = next_id;
        next_id += 1;
        for d in [&mut a, &mut b] {
            match op {
                0 => {
                    // Insert a row with a fresh id and unique email (pk
                    // duplicates are S7's business, not the runner's).
                    // `ins_id` was drawn once, before the loop: both drivers
                    // must run the identical script.
                    let email = format!("{ins_id}-{seed}-{}@script", next());
                    let row = Row(vec![
                        Datum::Int64(ins_id),
                        Datum::Text(email),
                        Datum::Text("v".into()),
                    ]);
                    let out = {
                        let ctxv = ctx_on(&d.span);
                        block_on(d.t.as_table().insert(&ctxv, d.txn.as_mut().expect("open"), &row))
                    };
                    let _ = out.expect("script insert");
                }
                1 => {
                    // End and begin a statement (re-leasing the schema
                    // version, as the catalog would at the new statement).
                    d.txn.as_mut().expect("open").end_statement();
                    block_on(
                        d.txn
                            .as_mut()
                            .expect("open")
                            .begin_statement(),
                    )
                    .expect("begin");
                    d.txn
                        .as_mut()
                        .expect("open")
                        .set_schema_version(cascade_txn_api::SchemaVersion(1));
                }
                2 => {
                    // Commit and begin a new transaction.
                    let txn = d.txn.take().expect("open");
                    block_on(d.world.commit(txn)).expect("script commit");
                    let mut txn = d.world.begin(Isolation::ReadCommitted);
                    block_on(txn.begin_statement()).expect("begin");
                    txn.set_schema_version(cascade_txn_api::SchemaVersion(1));
                    d.txn = Some(txn);
                }
                3 => {
                    // Update a row's name through a scan.
                    let target = {
                        let txn = d.txn.as_mut().expect("open");
                        let view = txn.read_view();
                        let mut scan =
                            d.t.seq_scan(&view, &Projection::all(3), SeqScanOpts::default());
                        let mut found = None;
                        for _ in 0..200 {
                            let ctxv = ctx_on(&d.span);
                            match block_on(scan.next(&ctxv)) {
                                Some(Ok(row)) => {
                                    if row.row.values[0] == Datum::Int64(id) {
                                        found = Some((row.loc.clone(), row.row.values.clone()));
                                        break;
                                    }
                                }
                                Some(Err(e)) => panic!("scan error: {e}"),
                                None => break,
                            }
                        }
                        found
                    };
                    if let Some((loc, vals)) = target {
                        let new_row = Row(vec![
                            vals[0].clone(),
                            vals[1].clone(),
                            Datum::Text(format!("u-{seed}-{id}")),
                        ]);
                        let out = {
                            let ctxv = ctx_on(&d.span);
                            block_on(d.t.as_table().update(
                                &ctxv,
                                d.txn.as_mut().expect("open"),
                                &loc,
                                &new_row,
                                &ColumnSet(vec![ColId(2)]),
                            ))
                        };
                        let _ = out.expect("script update");
                    }
                }
                4 => {
                    // Delete a row by scan.
                    let target = {
                        let txn = d.txn.as_mut().expect("open");
                        let view = txn.read_view();
                        let mut scan =
                            d.t.seq_scan(&view, &Projection::all(3), SeqScanOpts::default());
                        let mut found = None;
                        for _ in 0..200 {
                            let ctxv = ctx_on(&d.span);
                            match block_on(scan.next(&ctxv)) {
                                Some(Ok(row)) => {
                                    if row.row.values[0] == Datum::Int64(id) {
                                        found = Some(row.loc.clone());
                                        break;
                                    }
                                }
                                Some(Err(e)) => panic!("scan error: {e}"),
                                None => break,
                            }
                        }
                        found
                    };
                    if let Some(loc) = target {
                        let out = {
                            let ctxv = ctx_on(&d.span);
                            block_on(d.t.as_table().delete(
                                &ctxv,
                                d.txn.as_mut().expect("open"),
                                &loc,
                            ))
                        };
                        let _ = out.expect("script delete");
                    }
                }
                _ => {
                    // Abort and begin a new transaction.
                    let txn = d.txn.take().expect("open");
                    d.world.abort(txn);
                    let mut txn = d.world.begin(Isolation::ReadCommitted);
                    block_on(txn.begin_statement()).expect("begin");
                    txn.set_schema_version(cascade_txn_api::SchemaVersion(1));
                    d.txn = Some(txn);
                }
            }
        }
        assert_eq!(
            visible_ids(&mut a),
            visible_ids(&mut b),
            "seed {seed} op {op}: the flavours must agree on visible rows"
        );
    }
}

// A tiny shim so the driver can reach the table through the Driver struct's
// field without a second borrow of the closure state.
trait AsTable {
    fn as_table(&self) -> &FakeTable;
}
impl AsTable for FakeTable {
    fn as_table(&self) -> &FakeTable {
        self
    }
}
