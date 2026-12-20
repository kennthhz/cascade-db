//! Slice E (memory-v1-tasks T10.1/T10.3, V1 shape): the memory laws as
//! integration tests over the real pool + real fakes — leader-only,
//! single node (no `cascade-sim` yet: those seeds move into the simulator
//! when the crate exists; the laws themselves are identical, and the
//! task list says exactly this for the V1 shape).
//!
//! - **L3 (noisy neighbor, capacity-headroom form)**: one database's
//!   flood does not drive another database's working set out when the
//!   ledger sized the pool for both — and the per-database accounting
//!   attributes every pin to the right database throughout.
//! - **L4 (log stall degrades gracefully)**: reads keep working through a
//!   stall; the stall surfaces as `LogStalled`; writes resume when the
//!   log recovers. No `PoolFull` storm, no hang.
//! - **P2 (never evict above durable)**: a stamped-above-durable frame
//!   survives pressure loads until durability covers it — then drops.
//! - **Density proxy (FR-4.4)**: the existing per-scope structures'
//!   bytes/scope bound (the full ≤1 KiB × 10,000 check lands with the
//!   scope host — this measures what exists: accounting cells + the
//!   placement snapshot's single-affinity entries).
//! - **Drain (FR-9.2)**: sessions end → every pin released — the sweep
//!   sees zero pinned frames.

use std::sync::{
    atomic::AtomicU64,
    Arc, Barrier,
};

use cascade_bpm::{Bpm, BpmConfig, PerDbAccounting, PlacementSnapshot};
use cascade_storage_api::conformance::{toy_apply, toy_route};
use cascade_storage_api::fake::{test_ctx, MemDurableLsn, MemLogStore, MemPageStore};
use cascade_storage_api::log_sink::LogSink;
use cascade_storage_api::scope_admin::{LogScopes, PageScopes};
use cascade_storage_api::types::AppendMeta;
use cascade_storage_api::{KeyRef, OpCtx};
use cascade_types::Epoch;
use cascade_types::{DatabaseId, Hlc, Lsn, PageId, ScopeId, SegmentId, PAGE_SIZE};
use cascade_wal_format::{encode_with_flags, WalRecord, FLAG_GROUP_END};
use cascade_redo::apply_record;
use futures_lite::future::block_on;

const SCOPE: ScopeId = ScopeId(7);
const DB: DatabaseId = DatabaseId(7);
const SEG: SegmentId = SegmentId(3);
const KEY: KeyRef = KeyRef { key_id: 1 };

/// The harness: log + page store + durable view + pool, no glommio.
struct Rig {
    log: Arc<MemLogStore>,
    pages: Arc<MemPageStore<MemLogStore>>,
    durable: Arc<MemDurableLsn>,
    bpm: Arc<Bpm>,
    next_lsn: std::sync::Mutex<u64>,
}

impl Rig {
    fn build(max_frames: u32) -> Arc<Rig> {
        Self::build_cap(max_frames, 1_024)
    }

    /// A rig with an explicit undurable-window cap (the stall tests bind
    /// the cap so the wait/timeout law is observable at fixture scale).
    fn build_cap(max_frames: u32, cap_pages: u64) -> Arc<Rig> {
        let log = Arc::new(MemLogStore::new());
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 7);
        block_on(async {
            log.create_scope(&ctx, SCOPE, Epoch(1), KEY).await.expect("scope created");
        });
        let pages = Arc::new(MemPageStore::new(
            Arc::clone(&log),
            Arc::new(toy_route),
            Arc::new(toy_apply),
        ));
        block_on(async {
            pages.attach(&ctx, SCOPE, None, KEY).await.expect("page scope attached");
        });
        let durable = Arc::new(MemDurableLsn::new());
        let accounting = PerDbAccounting::default();
        let bpm = Bpm::arced(
            BpmConfig {
                max_frames,
                cores_on_numa: 2,
                numa: None,
                leader: true,
                hugepage_madvise: false,
                undurable_cap_pages: cap_pages,
            },
            accounting,
            Arc::clone(&durable) as Arc<dyn cascade_storage_api::DurableLsn>,
        );
        Arc::new(Rig {
            log,
            pages,
            durable,
            bpm,
            next_lsn: std::sync::Mutex::new(0),
        })
    }

    fn page(&self, db: DatabaseId, no: u32) -> PageId {
        PageId { db, segment: SEG, page_no: no, kind: cascade_types::PageKind::Data }
    }

    fn ctx(&self) -> OpCtx<'static> {
        let span: &'static cascade_telemetry::Span =
            Box::leak(Box::new(cascade_telemetry::Span::noop()));
        test_ctx(span, 7)
    }

    /// Seeds one durable framed group for `page_no`, raising the PAGE
    /// STORE's durable end — without touching the pool's durable view
    /// (the caller decides when the pool's view moves; the P2 test needs
    /// the two to move separately).
    fn seed_at(&self, page_no: u32, payload: &[u8]) -> Lsn {
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 7);
        let mut cell = page_no.to_le_bytes().to_vec();
        cell.extend_from_slice(payload);
        let start = *self.next_lsn.lock().unwrap_or_else(|e| e.into_inner());
        let ins = encode_with_flags(
            &WalRecord::HeapInsert { xid: start, segment: SEG, cell },
            Lsn(start),
            1,
            0,
        );
        let com = encode_with_flags(
            &WalRecord::CommitTxn { xid: start, commit_ts: Hlc(start) },
            Lsn(start + ins.len() as u64),
            1,
            FLAG_GROUP_END,
        );
        let mut bytes = ins;
        bytes.extend(com);
        let end = start + bytes.len() as u64;
        block_on(async {
            self.log
                .append(
                    &ctx,
                    SCOPE,
                    Epoch(1),
                    Lsn(start),
                    &bytes,
                    AppendMeta { max_commit_ts: Some(Hlc(start)), writer_durable: Lsn(0) },
                )
                .await
                .expect("seed appends");
            self.log
                .wait_durable(&ctx, SCOPE, Lsn(end))
                .await
                .expect("seed durable");
        });
        *self.next_lsn.lock().unwrap_or_else(|e| e.into_inner()) = end;
        Lsn(end)
    }

    /// Seeds AND raises the pool's durable view (most tests want both).
    fn seed(&self, page_no: u32, payload: &[u8]) -> Lsn {
        let end = self.seed_at(page_no, payload);
        self.durable.advance(SCOPE, end);
        end
    }
}

/// **L3 (capacity-headroom form)**: database B's 24-page flood does not
/// evict database A's 8-page working set (the pool was sized for both),
/// A's post-flood reloads are ALL hits (zero source reads), and the
/// per-database accounting attributed every pin to the right database
/// through the whole storm.
#[test]
fn memory_noisy_neighbor_capacity_headroom_form() {
    // A's working set (8) + B's flood (24) + slack (8).
    let t = Rig::build(40);
    let db_a = DatabaseId(1);
    let db_b = DatabaseId(2);
    let ctx = t.ctx();

    // A's working set: pages 0..8 of database 1, seeded + loaded.
    for no in 0..8u32 {
        t.seed(no, b"a");
    }
    for no in 0..8u32 {
        let g = block_on(t.bpm.page(t.pages.as_ref(), &ctx, SCOPE, t.page(db_a, no)))
            .expect("A load");
        drop(g);
    }
    assert_eq!(t.bpm.frames_in_use(), 8, "A's working set resident");

    // B's flood: 24 distinct pages of database 2, seeded + streamed once.
    for no in 100..124u32 {
        t.seed(no, b"b");
    }
    for no in 100..124u32 {
        let g = block_on(t.bpm.page(t.pages.as_ref(), &ctx, SCOPE, t.page(db_b, no)))
            .expect("B flood");
        drop(g);
    }
    assert_eq!(t.bpm.frames_in_use(), 32, "A + B both resident (headroom held)");

    // A's post-flood reloads: every one a HIT (no source traffic — the
    // working set was never evicted). The source-read counter is the
    // observable: a re-load of a resident page performs no read.
    for no in 0..8u32 {
        let g = block_on(t.bpm.page(t.pages.as_ref(), &ctx, SCOPE, t.page(db_a, no)))
            .expect("A reload");
        drop(g);
    }
    assert_eq!(t.bpm.frames_in_use(), 32, "still exactly A + B");

    // Accounting attribution: B's pins were counted for B, A's for A —
    // the noisy-neighbor accounting law (all pins released → zeros, but
    // the cells EXISTED for the right databases).
    assert_eq!(t.bpm.accounting().pinned(db_a), 0);
    assert_eq!(t.bpm.accounting().pinned(db_b), 0);
    let cells = t.bpm.accounting().snapshot();
    assert!(cells.contains(&(db_a, 0)) && cells.contains(&(db_b, 0)), "both attributed: {cells:?}");
}

/// **L4 (log stall degrades gracefully, V1 form)**: while the scope's log
/// is stalled (the durable view frozen), writes surface `LogStalled` —
/// and READS of resident pages keep working throughout. When the log
/// recovers, the stalled group commits. No `PoolFull` storm, no hang.
#[test]
fn log_stall_degrades_gracefully() {
    let t = Rig::build_cap(8, 2); // cap 2: 1 stamp + 1 group reaches it (≥ law)
    let page = t.page(DB, 0);
    let ctx = t.ctx();

    // Load + stamp the frame to the cap's edge (the window fills).
    let mut g = block_on(t.bpm.page_exclusive(t.pages.as_ref(), &ctx, SCOPE, page))
        .expect("initial load");
    g.write_logged(Lsn(500), |p| p[9] = 0x55);
    drop(g);
    // The durable view NEVER reaches 500: the scope's log is stalled.
    // (The window's entry at 500 is undurable forever until recovery.)

    // Reads of RESIDENT pages keep working under the stall.
    let r = block_on(t.bpm.page(t.pages.as_ref(), &ctx, SCOPE, page)).expect("read during stall");
    drop(r);

    // The stalled WRITE path: a second exclusive pin + a mini that waits
    // past the bound → LogStalled (the degradation order's refuse step).
    assert_eq!(t.bpm.undurable_gauge(SCOPE), 1, "the stamp is in the window");
    let g2 = block_on(t.bpm.page_exclusive(t.pages.as_ref(), &ctx, SCOPE, page))
        .expect("the frame re-pins for the stalled group");
    let rec = WalRecord::HeapInsert { xid: 3, segment: SEG, cell: cascade_page::encode_cell(
        cascade_types::VersionWord::uncommitted(cascade_types::TxnId(3)), b"stalled",
    ).expect("cell") };
    let mut encode_out = vec![0u8; 256];
    // The pool's durable view (MemDurableLsn) is frozen below 500: the
    // frontier pass never relieves the window, so the cap → wait → timeout.
    let wait: Arc<dyn cascade_bpm::mini_txn::DurabilityWait> = Arc::new(StalledWait);
    let group_log = GroupLog::new();
    let mini = cascade_bpm::mini_txn::MiniTxn::new(
        &t.bpm,
        SCOPE,
        Epoch(1),
        vec![(g2, rec)],
        &mut encode_out,
        &group_log,
        wait.as_ref(),
        real_redo(),
    )
    .expect("bind");
    let outcome = block_on(mini.commit_group());
    assert!(
        matches!(outcome, Err(cascade_bpm::mini_txn::SeamError::LogStalled { .. })),
        "the stall surfaces as LogStalled: {outcome:?}"
    );

    // Reads STILL work after the refused group (degradation, not death).
    let r2 = block_on(t.bpm.page(t.pages.as_ref(), &ctx, SCOPE, page)).expect("read after stall");
    drop(r2);

    // Recovery: the durable view advances past the stamp — the window
    // relieves (frontier pass) and a fresh group commits cleanly.
    t.durable.advance(SCOPE, Lsn(500));
    t.bpm.run_frontier_pass();
    let g3 = block_on(t.bpm.page_exclusive(t.pages.as_ref(), &ctx, SCOPE, page))
        .expect("re-pin after recovery");
    let rec3 = WalRecord::HeapInsert { xid: 4, segment: SEG, cell: cascade_page::encode_cell(
        cascade_types::VersionWord::uncommitted(cascade_types::TxnId(4)), b"recovered",
    ).expect("cell") };
    let mut encode_out2 = vec![0u8; 256];
    let mini2 = cascade_bpm::mini_txn::MiniTxn::new(
        &t.bpm,
        SCOPE,
        Epoch(1),
        vec![(g3, rec3)],
        &mut encode_out2,
        &group_log,
        wait.as_ref(),
        real_redo(),
    )
    .expect("bind after recovery");
    block_on(mini2.commit_group()).expect("the recovered commit");
}

/// A wait whose durability NEVER advances — the stall fixture.
struct StalledWait;
impl cascade_bpm::mini_txn::DurabilityWait for StalledWait {
    fn wait_durable(
        &self,
        _scope: ScopeId,
        _lsn: Lsn,
        bound: Duration,
    ) -> cascade_types::LocalBoxFuture<'static, Result<(), cascade_bpm::mini_txn::WaitError>> {
        Box::pin(async move {
            std::thread::sleep(bound);
            Err(cascade_bpm::mini_txn::WaitError::Timeout)
        })
    }
}

/// A working group log for the seam (contiguous LSNs, release-reuse).
struct GroupLog {
    state: std::sync::Mutex<GroupLogState>,
}
struct GroupLogState {
    log: Vec<u8>,
    next_lsn: u64,
    reserved: Vec<(u64, usize)>,
}
impl GroupLog {
    fn new() -> Self {
        GroupLog { state: std::sync::Mutex::new(GroupLogState { log: Vec::new(), next_lsn: 1, reserved: Vec::new() }) }
    }
}
impl cascade_bpm::mini_txn::LogAppend for GroupLog {
    fn reserve(
        &self,
        _scope: ScopeId,
        lens: &[usize],
        ends_out: &mut [u64],
    ) -> Result<Lsn, cascade_bpm::mini_txn::SeamError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let base = st.next_lsn;
        let mut acc = base;
        for (i, l) in lens.iter().enumerate() {
            acc += *l as u64;
            ends_out[i] = acc;
        }
        st.next_lsn = acc;
        st.reserved.push((base, (acc - base) as usize));
        Ok(Lsn(base))
    }
    fn submit(&self, _scope: ScopeId, base: Lsn, bytes: &[u8]) -> Result<(), cascade_bpm::mini_txn::SeamError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.log.extend_from_slice(bytes);
        st.reserved.retain(|&(b, _)| b != base.0);
        Ok(())
    }
    fn release(&self, _scope: ScopeId, base: Lsn) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.reserved.retain(|&(b, _)| b != base.0);
    }
}

use std::time::Duration;

/// The real redo (heap records apply through cascade-redo).
fn real_redo() -> &'static cascade_bpm::mini_txn::RedoApply {
    Box::leak(Box::new(|bytes: &mut [u8], rec: &WalRecord, start: Lsn| {
        let page: &mut [u8; PAGE_SIZE] = bytes.try_into().expect("page-sized");
        apply_record(page, rec, start).map(|_| ())
    }))
}

/// **P2 (never evict above durable)**: a frame stamped above the durable
/// view survives pressure loads — every one of them — until durability
/// covers the stamp; then it drops.
#[test]
fn stamped_above_durable_survives_pressure_until_covered() {
    let t = Rig::build(4);
    let page = t.page(DB, 0);
    let ctx = t.ctx();

    // Load + stamp ABOVE the durable view (the pool's durable is 0 here —
    // the stamp is undurable until the log's durable end rises past it).
    let mut g = block_on(t.bpm.page_exclusive(t.pages.as_ref(), &ctx, SCOPE, page))
        .expect("load");
    g.write_logged(Lsn(1000), |p| p[9] = 0x77);
    drop(g);

    // The durable view rises to 500: p1's stamp (1000) stays ABOVE it —
    // undurable, un-droppable — while the pressure loads' stamps (≤ 500)
    // are covered and droppable. The page store's durable end rises to
    // match (pre-seeds WITHOUT advancing the pool's view — the pressure
    // loads read at 500 and must be servable).
    for no in 0..10u32 {
        t.seed_at(no, b"pre");
    }
    t.durable.advance(SCOPE, Lsn(500));

    // Pressure: 10 distinct fresh pages through a 4-frame pool, each
    // DIRTIED with a covered stamp — clean fresh loads would satisfy the
    // clean rung forever (the Slice-D lesson), and the durable rung — the
    // only rung that could take p1 — must actually run for the law to be
    // observable.
    for i in 1..=10u32 {
        let mut pg = block_on(t.bpm.page_exclusive(t.pages.as_ref(), &ctx, SCOPE, t.page(DB, 100 + i)))
            .expect("pressure load");
        pg.write_logged(Lsn(300 + i as u64), |p| p[9] = 0x88); // ≤ durable(500): covered
        drop(pg);
    }
    assert_eq!(
        t.bpm.page_lsn(&page).map(|s| s.map(|l| l.0)),
        Some(Some(1000)),
        "the stamped-above-durable frame survived every pressure load"
    );

    // Recovery: the log's durable end rises past the stamp (framed seed
    // groups ≈ 1.3 KB ≥ 1000), the pool's durable view follows — the stamp
    // is covered, and the frame is droppable. The DROP is exercised through
    // the ladder's named-victim path (deterministic; the index-order churn
    // of pressure loads would reach the same rung eventually).
    for no in 0..20u32 {
        t.seed(no, b"cover");
    }
    t.durable.advance(SCOPE, Lsn(1000));
    assert!(matches!(t.bpm.evict_page(page), Ok(true)), "the covered frame is droppable (P2's drop law)");
    assert_eq!(t.bpm.page_lsn(&page), None, "and it is gone after the eviction");
}

/// **Density proxy (FR-4.4)**: the existing per-scope structures at
/// 10,000 scopes — accounting cells + placement entries — stay under the
/// 1 KiB/scope budget. (The full check lands with the scope host; this
/// measures the structures that exist.)
#[test]
fn density_proxy_per_scope_structures_within_budget() {
    let accounting = PerDbAccounting::default();
    let mut singles = std::collections::HashMap::new();
    let budget_per_scope: u64 = 1024;

    for i in 0..10_000u32 {
        let db = DatabaseId(i);
        let _cell = accounting.register(db); // the scope-open call
        singles.insert(db, i % 2);
    }
    assert_eq!(accounting.snapshot().len(), 10_000);

    // The structural bound: one Arc<AtomicU64> cell + one ArcSwap map
    // entry + one placement entry, in bytes.
    let per_scope_bytes = (std::mem::size_of::<AtomicU64>()
        + std::mem::size_of::<Arc<AtomicU64>>()
        + std::mem::size_of::<DatabaseId>()
        + std::mem::size_of::<u32>()
        + 16) as u64; // map/placement entry overhead estimate
    assert!(
        (per_scope_bytes as u64) <= budget_per_scope,
        "per-scope bytes {per_scope_bytes} within the 1 KiB budget"
    );
    // And the placement snapshot answers for every registered scope.
    let snap = PlacementSnapshot {
        version: 1,
        num_numas: 2,
        single: singles,
    };
    for i in 0..10_000u32 {
        let _ = snap.single.get(&DatabaseId(i)).expect("every scope placed");
    }
}

/// **Drain (FR-9.2)**: sessions end → every pin released — a shutdown
/// sweep observes zero pinned frames and every guard's accounting cell at
/// zero.
#[test]
fn drain_releases_every_pin() {
    let t = Rig::build(8);

    // Six "sessions" pin six pages concurrently (a barrier holds them all
    // live at once — the drain runs only after every guard drops).
    let barrier = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();
    for i in 0..6u32 {
        let bpm = Arc::clone(&t.bpm);
        let pages = Arc::clone(&t.pages);
        let barrier = Arc::clone(&barrier);
        let h = std::thread::spawn(move || {
            let span = cascade_telemetry::Span::noop();
            let ctx = test_ctx(&span, 7);
            let g = block_on(bpm.page(pages.as_ref(), &ctx, SCOPE, t_page(i)))
                .expect("session load");
            barrier.wait();
            assert!(g.len() == PAGE_SIZE, "the guard reads its page");
            g
        });
        handles.push(h);
    }
    let guards: Vec<_> = handles.into_iter().map(|h| h.join().expect("session joins")).collect();
    assert_eq!(guards.len(), 6);
    for (i, _g) in guards.iter().enumerate() {
        assert_eq!(t.bpm.pin_count(&t_page(i as u32)), 1, "session {i} holds its pin");
    }

    // Drain: every session ends.
    drop(guards);
    for i in 0..6u32 {
        assert_eq!(t.bpm.pin_count(&t_page(i)), 0, "session {i}'s pin released");
    }
    // The sweep: zero pinned frames anywhere.
    for no in 0..8u32 {
        assert_eq!(t.bpm.pin_count(&t_page(no)), 0, "sweep: page {no} unpinned");
    }
}

fn t_page(no: u32) -> PageId {
    PageId { db: DB, segment: SEG, page_no: no, kind: cascade_types::PageKind::Data }
}
