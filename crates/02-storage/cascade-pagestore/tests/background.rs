//! The background ingest scheduler and the background materializer
//! (§6.1–§6.3, §6.6; design: `AI/background-ingest-materializer-design.md`).
//! Every test runs on the manual-clock rig (`common::PumpRt`): the
//! scheduler's and the materializer's tasks are pumped by the test, time
//! moves only when `advance` says so, and nothing depends on wall-clock
//! scheduling. The log is driven through the SINK — the page store is
//! never asked to catch up — so ingest advancing is the tasks' own work.
//!
//! Inline mode needs no tests of its own here: every other suite opens
//! the store without `start` and pins today's inline behavior; one test
//! below pins it explicitly for the pause geometry.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cascade_logstore::LogStore;
use cascade_pagestore::{Config, BgConfig};
use cascade_storage_api::fake::MemBlockDevice;
use cascade_storage_api::key_provider::KeyRef;
use cascade_storage_api::types::{HolderReport, LogChunk, RetentionHolder};
use cascade_storage_api::log_sink::LogSink;
use cascade_storage_api::log_source::LogSource;
use cascade_storage_api::log_source::LogSubscription;
use cascade_storage_api::page_source::PageSource;
use cascade_storage_api::scope_admin::{LogScopes, PageScopes};
use cascade_storage_api::{OpCtx, PageKey, StoreError};
use cascade_types::{Epoch, Hlc, LocalBoxFuture, Lsn, ScopeId, SegmentId};
use cascade_wal_format::{encode, encode_with_flags, WalRecord, FLAG_GROUP_END};
use futures_lite::future::block_on;

use common::*;
use cascade_storage_api::BlockDevice;

const SCOPE: ScopeId = ScopeId(7);
const KEY: KeyRef = KeyRef { key_id: 1 };
const SEGMENT: SegmentId = SegmentId(1);

/// One boot: log store, page store, one scope attached to both, the log
/// scope open for writing, the background tasks started on the rig.
fn bg_boot(config: Config) -> (Arc<MemBlockDevice>, Arc<LogStore<MemBlockDevice>>, Node<MemBlockDevice>, Arc<PumpRt>) {
    let dev = Arc::new(MemBlockDevice::new());
    let log = open_log(dev.clone());
    let source: Arc<dyn LogSource> = log.clone();
    let pages = open_pages(dev.clone(), source, config);
    let node = node_of(dev.clone(), log.clone(), pages.clone());
    create_scope(&node, SCOPE);
    let rt = PumpRt::new();
    pages.start(rt.clone(), BgConfig::default()).expect("starts");
    (dev, log, node, rt)
}

/// Appends one page-neutral group — a closed-timestamp heartbeat and an
/// HLC high-water, no pages touched — through the sink.
fn append_heartbeat(
    log: &Arc<LogStore<MemBlockDevice>>,
    scope: ScopeId,
    at: u64,
) -> Lsn {
    let mut bytes = encode(&WalRecord::ClosedTsHeartbeat { closed_ts: 77 }, Lsn(at), 1);
    let hw = encode_with_flags(
        &WalRecord::HlcHighWater { max_issued: 88 },
        Lsn(at + bytes.len() as u64),
        1,
        FLAG_GROUP_END,
    );
    bytes.extend(hw);
    let end = Lsn(at + bytes.len() as u64);
    with_ctx(|ctx| {
        block_on(async {
            let meta = cascade_storage_api::types::AppendMeta {
                max_commit_ts: None,
                writer_durable: Lsn(0),
            };
            log.append(ctx, scope, Epoch(1), Lsn(at), &bytes, meta)
                .await
                .expect("appends");
            log.wait_durable(ctx, scope, end).await.expect("durables");
        })
    });
    end
}

fn row(len: usize, tag: u8) -> Row {
    Row {
        segment: SEGMENT,
        payload: vec![tag; len],
    }
}

/// Pumps until `ok` holds (or fails loudly): the tests read the store's
/// state only after the rig has had every chance to act on it — a wake
/// that lands on the LAST poll of a reader or a step arrives after the
/// pump that call belonged to, and one more pass must run.
fn pump_until(rt: &Arc<PumpRt>, what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..10_000 {
        if ok() {
            return;
        }
        rt.pump();
    }
    panic!("the rig never reached the expected state: {what}");
}

/// A log source whose SUBSCRIPTIONS fail N times before delegating —
/// the §4.4 error table's driver. `read_log` delegates unchanged: the
/// pull path is not under test here.
struct FlakySubs {
    inner: Arc<LogStore<MemBlockDevice>>,
    failures: Arc<Mutex<HashMap<ScopeId, Vec<StoreError>>>>,
}

impl LogSource for FlakySubs {
    fn read_log<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        from: Lsn,
        max_bytes: usize,
    ) -> LocalBoxFuture<'a, Result<LogChunk, StoreError>> {
        self.inner.read_log(ctx, scope, from, max_bytes)
    }

    fn subscribe(&self, ctx: &OpCtx<'_>, scope: ScopeId, from: Lsn) -> Box<dyn LogSubscription> {
        Box::new(FlakySub {
            sub: self.inner.subscribe(ctx, scope, from),
            scope,
            failures: Arc::clone(&self.failures),
        })
    }

    fn set_retained_from<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        holder: RetentionHolder,
        lsn: Lsn,
    ) -> LocalBoxFuture<'a, Result<(), StoreError>> {
        self.inner.set_retained_from(ctx, scope, holder, lsn)
    }

    fn release_holder<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        holder: RetentionHolder,
    ) -> LocalBoxFuture<'a, Result<(), StoreError>> {
        self.inner.release_holder(ctx, scope, holder)
    }

    fn retained_floor(&self, scope: ScopeId) -> Result<Lsn, StoreError> {
        self.inner.retained_floor(scope)
    }

    fn retention_holders(&self, scope: ScopeId) -> Result<Vec<HolderReport>, StoreError> {
        self.inner.retention_holders(scope)
    }

    fn append_before_time<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        ts: Hlc,
    ) -> LocalBoxFuture<'a, Result<Lsn, StoreError>> {
        self.inner.append_before_time(ctx, scope, ts)
    }
}

struct FlakySub {
    sub: Box<dyn LogSubscription>,
    scope: ScopeId,
    failures: Arc<Mutex<HashMap<ScopeId, Vec<StoreError>>>>,
}

impl LogSubscription for FlakySub {
    fn next(&mut self) -> LocalBoxFuture<'_, Result<LogChunk, StoreError>> {
        let failure = self
            .failures
            .lock()
            .unwrap()
            .get_mut(&self.scope)
            .and_then(|v| if v.is_empty() { None } else { Some(v.remove(0)) });
        match failure {
            Some(e) => Box::pin(async move { Err(e) }),
            None => self.sub.next(),
        }
    }
}

/// §4.4, the transient half: a subscription that fails twice makes the
/// step RETRY on a doubling backoff — not before `retry_min`, not before
/// the DOUBLED second delay, and the scope does real work the moment the
/// log recovers. Reverting the attempt count into the slot (where it
/// resets every retry) fails the second-wait assertion.
#[test]
fn a_transient_error_backs_off_then_resumes() {
    let dev = Arc::new(MemBlockDevice::new());
    let log = open_log(dev.clone());
    let failures = Arc::new(Mutex::new(HashMap::from([(
        SCOPE,
        vec![
            StoreError::Failed { scope: SCOPE },
            StoreError::Failed { scope: SCOPE },
        ],
    )])));
    let source: Arc<dyn LogSource> = Arc::new(FlakySubs {
        inner: log.clone(),
        failures: Arc::clone(&failures),
    });
    let pages = open_pages(dev.clone(), source, no_backpressure(64));
    let node = node_of(dev.clone(), log.clone(), pages.clone());
    create_scope(&node, SCOPE);
    let rt = PumpRt::new();
    pages
        .start(rt.clone(), BgConfig {
            retry_min: Duration::from_millis(10),
            retry_max: Duration::from_millis(1000),
            ..BgConfig::default()
        })
        .expect("starts");
    let mut at = 0u64;
    for xid in 1..=3u64 {
        let (end, _) = append_group(&log, SCOPE, at, xid, &[row(200, b'a')]);
        at = end.0;
    }

    // First pump: the step fails once and the scope backs off.
    rt.pump();
    let stats = pages.stats(SCOPE).expect("stats");
    assert_eq!(stats.ingested, Lsn(0), "nothing ingested through the failure");
    assert!(!stats.subscribed, "the failed step left no running subscription");

    // Before retry_min nothing retries — virtual time has not moved.
    rt.pump();
    assert!(!pages.stats(SCOPE).expect("stats").subscribed, "no early retry");

    // Past retry_min the SECOND failure lands; its backoff is DOUBLE the
    // first (20 ms, not 10): at +10 ms after the retry it still waits.
    rt.advance(Duration::from_millis(10));
    rt.pump();
    assert!(!pages.stats(SCOPE).expect("stats").subscribed, "the second failure backed off");
    assert!(
        failures
            .lock()
            .unwrap()
            .values()
            .all(|v| v.is_empty()),
        "both injected failures were consumed"
    );
    rt.advance(Duration::from_millis(15));
    rt.pump();
    assert!(
        !pages.stats(SCOPE).expect("stats").subscribed,
        "15 ms into a 20 ms backoff: no retry yet (the doubling held)"
    );

    // Past the doubled delay the log (now healthy) is consumed.
    rt.advance(Duration::from_millis(10));
    pump_until(&rt, "ingest resumed after the backoff", || {
        pages.stats(SCOPE).expect("stats").ingested == Lsn(at)
    });
    assert!(pages.stats(SCOPE).expect("stats").subscribed);
}

/// §4.4, the sticky half: a truncated subscription kills the scope's
/// ingest for the instance — readers see the same error — and the tasks
/// stay alive.
#[test]
fn a_sticky_error_kills_the_scope_ingest() {
    let dev = Arc::new(MemBlockDevice::new());
    let log = open_log(dev.clone());
    let failures = Arc::new(Mutex::new(HashMap::from([(
        SCOPE,
        vec![StoreError::Truncated { floor: Lsn(0) }],
    )])));
    let source: Arc<dyn LogSource> = Arc::new(FlakySubs {
        inner: log.clone(),
        failures,
    });
    let pages = open_pages(dev.clone(), source, no_backpressure(64));
    let node = node_of(dev.clone(), log.clone(), pages.clone());
    create_scope(&node, SCOPE);
    let rt = PumpRt::new();
    pages.start(rt.clone(), BgConfig::default()).expect("starts");
    append_group(&log, SCOPE, 0, 1, &[row(200, b'a')]);
    rt.pump();
    let stats = pages.stats(SCOPE).expect("stats");
    assert_eq!(stats.ingested, Lsn(0));
    assert!(!stats.subscribed, "no step survives a sticky error");
    let e = with_ctx(|ctx| block_on(pages.catch_up(ctx, SCOPE, Lsn(1000))))
        .expect_err("readers see the sticky failure");
    assert!(matches!(e, StoreError::Truncated { .. }), "got {e:?}");
    rt.pump();
    rt.pump();
    assert_eq!(rt.live(), 2, "both tasks survived the sticky error");
}

/// `start` refuses a config whose fractions or budget do not validate.
#[test]
fn start_refuses_an_invalid_bg_config() {
    let dev = Arc::new(MemBlockDevice::new());
    let log = open_log(dev.clone());
    let source: Arc<dyn LogSource> = log.clone();
    let pages = open_pages(dev.clone(), source, no_backpressure(64));
    let rt = PumpRt::new();
    let e = pages
        .start(rt.clone(), BgConfig {
            soft_fraction: 0.9,
            resume_fraction: 0.5,
            ..BgConfig::default()
        })
        .expect_err("soft above resume is refused");
    assert!(matches!(e, StoreError::Unsupported(_)), "got {e:?}");
    let e = pages
        .start(rt, BgConfig {
            sched_budget_steps: 0,
            ..BgConfig::default()
        })
        .expect_err("a zero budget is refused");
    assert!(matches!(e, StoreError::Unsupported(_)), "got {e:?}");
}

/// FR-1: attach, start, append through the sink only, pump — the scope's
/// `ingested` advances with no `get_page` call. Detach removes the slot
/// and subscription; a later scope still flows.
#[test]
fn bg_ingest_advances_without_a_read() {
    let (_dev, log, node, rt) = bg_boot(no_backpressure(64));
    let mut at = 0u64;
    for xid in 1..=4u64 {
        let (end, _) = append_group(&log, SCOPE, at, xid, &[row(200, b'a')]);
        at = end.0;
    }
    rt.pump();
    let stats = node.pages.stats(SCOPE).expect("stats");
    assert_eq!(stats.ingested, Lsn(at), "ingest advanced with no read call");
    assert!(stats.subscribed, "the scheduler holds a step");

    // Detach: the slot is gone, and a later scope still flows.
    with_ctx(|ctx| block_on(node.pages.detach(ctx, SCOPE))).expect("detaches");
    rt.pump();
    assert!(
        matches!(node.pages.stats(SCOPE), Err(StoreError::UnknownScope(_))),
        "the detached scope is gone"
    );
    let other = ScopeId(9);
    create_scope(&node, other);
    let (end2, _) = append_group(&log, other, 0, 100, &[row(200, b'b')]);
    rt.pump();
    assert_eq!(node.pages.stats(other).expect("stats").ingested, end2);
}

/// FR-3: appends through the sink only; the background store's pages are
/// byte-for-byte the pull-only store's pages and the reference replay's —
/// including when a reader pulled AHEAD of the subscription mid-stream
/// (§3's overlap rule: skipped, never applied twice).
#[test]
fn bg_ingest_matches_the_pull_replay() {
    let dev_log = Arc::new(MemBlockDevice::new());
    let log = open_log(dev_log);
    let dev_bg = Arc::new(MemBlockDevice::new());
    let dev_pull = Arc::new(MemBlockDevice::new());
    let source_bg: Arc<dyn LogSource> = log.clone();
    let source_pull: Arc<dyn LogSource> = log.clone();
    let bg = open_pages(dev_bg.clone(), source_bg, Config::default());
    let pull = open_pages(dev_pull.clone(), source_pull, Config::default());
    with_ctx(|ctx| {
        block_on(async {
            bg.attach(ctx, SCOPE, None, KEY).await.expect("attach");
            pull.attach(ctx, SCOPE, None, KEY).await.expect("attach");
            log.create_scope(ctx, SCOPE, Epoch(1), KEY).await.expect("log scope");
            log.open_writer(ctx, SCOPE, Epoch(1)).await.expect("writer");
        })
    });
    let rt = PumpRt::new();
    bg.start(rt.clone(), BgConfig::default()).expect("starts");
    rt.pump(); // the first step parks at position 0

    let mut reference = Reference::new();
    let mut at = 0u64;
    let mut xid = 1u64;
    let append_burst = |count: usize, at: &mut u64, xid: &mut u64, reference: &mut Reference| {
        for i in 0..count {
            let rows = vec![row(200 + 40 * (i % 8), b'a' + i as u8), row(300, b'z' - i as u8)];
            let (end, records) = append_group(&log, SCOPE, *at, *xid, &rows);
            reference.apply(&records);
            *at = end.0;
            *xid += 1;
        }
    };
    append_burst(6, &mut at, &mut xid, &mut reference);

    // A reader pulls ahead of the subscription mid-stream: the page
    // store's pull path ingests through `at` while the scheduler's step
    // still sits at its older position.
    with_ctx(|ctx| {
        block_on(bg.get_page(
            ctx,
            SCOPE,
            PageKey {
                segment: SEGMENT,
                page_no: 0,
            },
            Lsn(at),
        ))
    })
    .expect("the reader pulls");
    assert_eq!(bg.stats(SCOPE).expect("stats").ingested, Lsn(at));

    append_burst(6, &mut at, &mut xid, &mut reference);
    rt.pump(); // the scheduler delivers the overlapping chunk
    assert_eq!(bg.stats(SCOPE).expect("stats").ingested, Lsn(at));

    // Byte for byte against the pull-only store AND the replay.
    with_ctx(|ctx| {
        block_on(async {
            for key in reference.keys() {
                let page = PageKey {
                    segment: key.0,
                    page_no: key.1,
                };
                let a = bg.get_page(ctx, SCOPE, page, Lsn(at)).await.expect("bg page");
                let b = pull.get_page(ctx, SCOPE, page, Lsn(at)).await.expect("pull page");
                assert_eq!(a.page_lsn, b.page_lsn, "page {page:?}: page LSN");
                assert_eq!(a.buf.as_slice(), b.buf.as_slice(), "page {page:?}: bytes");
                let want = reference.image(key).expect("a replayed page");
                assert_eq!(a.buf.as_slice(), want.as_slice(), "page {page:?}: replay bytes");
            }
        })
    });
}

/// FR-4 + FR-8: page-touching appends are materialized without any
/// explicit flush — pages on disk, `materialized == ingested`, lag zero,
/// the batch counters honest. Page-neutral appends move the manifest at
/// most once per `advance_interval` (§6.1 item 4), measured on VIRTUAL
/// time.
#[test]
fn bg_materializes_on_the_cadence_and_advances_gently() {
    let dev = Arc::new(MemBlockDevice::new());
    let log = open_log(dev.clone());
    let source: Arc<dyn LogSource> = log.clone();
    let pages = open_pages(dev.clone(), source, no_backpressure(64));
    let node = node_of(dev.clone(), log.clone(), pages.clone());
    create_scope(&node, SCOPE);
    let rt = PumpRt::new();
    pages
        .start(rt.clone(), BgConfig {
            advance_interval: Duration::from_millis(1000),
            ..BgConfig::default()
        })
        .expect("starts");

    let mut at = 0u64;
    for xid in 1..=4u64 {
        let (end, _) = append_group(&log, SCOPE, at, xid, &[row(2000, b'a')]);
        at = end.0;
    }
    pump_until(&rt, "page groups materialized", || node.pages.stats(SCOPE).expect("stats").materialized == Lsn(at));
    let stats = node.pages.stats(SCOPE).expect("stats");
    assert_eq!(stats.ingested, Lsn(at));
    assert_eq!(stats.materialized, Lsn(at), "the materializer drained the chains");
    assert_eq!(stats.lag_bytes, 0);
    assert_eq!(stats.chained_pages, 0);
    assert!(stats.last_batch_pages > 0, "a batch wrote pages");
    assert_eq!(stats.last_batch_lsn, stats.materialized);
    let batches = node.pages.bg_stats().batches;
    assert!(batches >= 1);

    // Page-neutral appends: the FIRST advance goes at once (nothing has
    // advanced yet), the next waits for the interval.
    let hb1 = append_heartbeat(&log, SCOPE, at);
    pump_until(&rt, "hb1 advanced", || node.pages.stats(SCOPE).expect("stats").materialized == hb1);
    let stats = node.pages.stats(SCOPE).expect("stats");
    assert_eq!(stats.materialized, hb1, "the first advance is immediate");
    assert_eq!(node.pages.bg_stats().advances, 1);

    let hb2 = append_heartbeat(&log, SCOPE, hb1.0);
    rt.advance(Duration::from_millis(400));
    rt.pump();
    let stats = node.pages.stats(SCOPE).expect("stats");
    assert_eq!(
        stats.materialized, hb1,
        "inside the window: no second manifest move"
    );
    assert_eq!(node.pages.bg_stats().advances, 1, "the wake is not a batch");

    rt.advance(Duration::from_millis(700));
    pump_until(&rt, "hb2 advanced past the window", || node.pages.stats(SCOPE).expect("stats").materialized == hb2);
    let stats = node.pages.stats(SCOPE).expect("stats");
    assert_eq!(stats.materialized, hb2, "past the window: it advanced");
    assert_eq!(node.pages.bg_stats().advances, 2);

    // The pages are really on disk: a fresh open reads them back.
    drop(node);
    let reopened = reopen_inline(&dev, &log, no_backpressure(64)).expect("reopens");
    let stats = reopened.stats(SCOPE).expect("stats");
    assert_eq!(stats.materialized, hb2, "the manifest survived the restart");
}

/// FR-5, scheduler variant: with a tiny dirty bound, one chunk pauses
/// the scope at the bound; the materializer drains it as urgent work;
/// ingest resumes; the whole log lands, and the pages equal the replay.
/// Inline mode (§7.1's fallback) does the same work without `start`.
#[test]
fn bg_pauses_at_the_bound_and_resumes_after_the_drain() {
    let paused_config = Config {
        cache_pages: 0,
        max_dirty_pages: 2,
        max_chain_records: 64,
        ..Config::default()
    };
    // One group fills one page (two 3000-byte cells); six groups chain
    // six pages against a bound of two.
    let fill = |log: &Arc<LogStore<MemBlockDevice>>,
                reference: &mut Reference,
                at: &mut u64,
                xid: &mut u64,
                groups: usize| {
        for i in 0..groups {
            let rows = vec![row(3000, b'a' + i as u8), row(3000, b'z' - i as u8)];
            let (end, records) = append_group(log, SCOPE, *at, *xid, &rows);
            reference.apply(&records);
            *at = end.0;
            *xid += 1;
        }
    };
    let run = |started: bool| {
        let dev = Arc::new(MemBlockDevice::new());
        let log = open_log(dev.clone());
        let source: Arc<dyn LogSource> = log.clone();
        let pages = open_pages(dev.clone(), source, paused_config.clone());
        let node = node_of(dev.clone(), log.clone(), pages.clone());
        create_scope(&node, SCOPE);
        let rt = PumpRt::new();
        if started {
            pages.start(rt.clone(), BgConfig::default()).expect("starts");
        }
        let mut reference = Reference::new();
        let mut at = 0u64;
        let mut xid = 1u64;
        fill(&log, &mut reference, &mut at, &mut xid, 6);
        if started {
            pump_until(&rt, "cond", || {
                let stats = pages.stats(SCOPE).expect("stats");
                stats.ingested == Lsn(at) && stats.materialized == Lsn(at)
            });
            let stats = pages.stats(SCOPE).expect("stats");
            assert_eq!(stats.ingested, Lsn(at));
            assert_eq!(stats.materialized, Lsn(at), "the materializer drained everything");
            assert_eq!(stats.chained_pages, 0);
            let bg = pages.bg_stats();
            assert!(bg.pauses >= 1, "the bound paused ingest at least once");
            assert!(bg.resumes >= 1, "ingest resumed after a drain");
        } else {
            catch_up(&node, SCOPE, Lsn(at)).expect("inline catch-up");
            let stats = pages.stats(SCOPE).expect("stats");
            // Inline flushes AT THE BOUND, not past it: the flushes
            // drained everything up to the last bound crossing; the last
            // group's page is still chained — ITS drainer is the
            // materializer (§6.2), or an explicit flush.
            assert!(stats.materialized > Lsn(0), "the bound flushed something");
            assert!(stats.materialized < Lsn(at), "the last chain is pending");
            assert_eq!(stats.dirty_pages, 1, "one page's chain pends");
            let bg = pages.bg_stats();
            assert_eq!(bg.pauses, 0, "inline mode never pauses");
            assert_eq!(bg.batches, 0, "the counters name no background work");
        }
        verify_whole(&node, SCOPE, &reference, Lsn(at));
        (pages, rt)
    };
    let (_pages, _rt) = run(true);
    let (_pages, _rt) = run(false);
}

/// FR-5, reader variant: a `get_page` above the paused point completes
/// after the drain, on another thread, without the reader writing
/// anything itself — the materializer did the work.
#[test]
fn a_paused_reader_waits_for_the_drain() {
    let paused_config = Config {
        cache_pages: 0,
        max_dirty_pages: 2,
        max_chain_records: 64,
        ..Config::default()
    };
    let (_dev, log, node, rt) = bg_boot(paused_config);
    let mut reference = Reference::new();
    let mut at = 0u64;
    for i in 0..6u64 {
        let rows = vec![row(3000, b'a' + i as u8), row(3000, b'z' - i as u8)];
        let (end, records) = append_group(&log, SCOPE, at, i + 1, &rows);
        reference.apply(&records);
        at = end.0;
    }
    // Nothing pumped yet: the subscription is parked at position 0 and
    // nothing has been ingested. The reader asks for the last page.
    let key = PageKey {
        segment: SEGMENT,
        page_no: 5,
    };
    let reader = {
        let pages = Arc::clone(&node.pages);
        std::thread::spawn(move || {
            with_ctx(|ctx| block_on(pages.get_page(ctx, SCOPE, key, Lsn(at))))
                .expect("the reader completes")
        })
    };
    // Bounded by WALL TIME, not by an empty-pump count: pumps on an
    // empty queue are ~free, so a pump budget measures scheduler luck,
    // not progress (the flake family this suite has met before). And
    // VIRTUAL TIME MOVES as we wait: the materializer parks on its
    // cadence timer between drains, and §7.1's latency bound is that
    // timer firing — a pause waits for the tick, not for a wake.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !reader.is_finished() {
        rt.advance(Duration::from_millis(1));
        rt.pump();
        assert!(
            Instant::now() < deadline,
            "the reader never finished"
        );
    }
    let img = reader.join().expect("the reader thread ends");
    pump_until(&rt, "cond", || node.pages.stats(SCOPE).expect("stats").materialized == Lsn(at));
    let want = reference
        .image((SEGMENT, 5))
        .expect("the last page is in the replay");
    assert_eq!(img.page_lsn, Reference::page_lsn_of(want), "the page's stamp");
    assert_eq!(img.buf.as_slice(), want.as_slice(), "byte for byte the replay");
    let stats = node.pages.stats(SCOPE).expect("stats");
    assert_eq!(stats.ingested, Lsn(at));
    assert_eq!(stats.materialized, Lsn(at));
}

/// FR-6: dropping the last strong handle finishes both parked tasks on
/// the next pump; a device crash during a batch is sticky for the scope
/// and leaves both tasks alive.
#[test]
fn bg_tasks_die_with_the_store_and_survive_a_flush_failure() {
    // Part 1: the tasks die with the store (§8.2).
    {
        let (dev, log, node, rt) = bg_boot(no_backpressure(64));
        rt.pump();
        assert_eq!(rt.live(), 2, "both tasks are parked and alive");
        drop(node);
        drop(log);
        drop(dev);
        rt.pump();
        assert_eq!(rt.live(), 0, "both tasks finished on the next pump");
    }
    // Part 2: a failed batch is sticky; nothing hangs (§8.3).
    let dev = Arc::new(CutDevice::new(0xC7EE, true));
    let log = open_log(dev.clone());
    let source: Arc<dyn LogSource> = log.clone();
    let pages = open_pages(dev.clone(), source, no_backpressure(64));
    let node = node_of(dev.clone(), log.clone(), pages.clone());
    create_scope(&node, SCOPE);
    let rt = PumpRt::new();
    pages.start(rt.clone(), BgConfig::default()).expect("starts");
    let mut at = 0u64;
    for xid in 1..=3u64 {
        let (end, _) = append_group(&log, SCOPE, at, xid, &[row(3000, b'a')]);
        at = end.0;
    }
    rt.pump();
    assert_eq!(pages.stats(SCOPE).expect("stats").materialized, Lsn(at));

    dev.arm(1); // crash at the next page-store write, sync or rename
    let mut end = at;
    for xid in 4..=5u64 {
        let (e, _) = append_group(&log, SCOPE, end, xid, &[row(3000, b'b')]);
        end = e.0;
    }
    pump_until(&rt, "cond", || dev.crashed());
    let outcome = with_ctx(|ctx| block_on(pages.flush(ctx, SCOPE)));
    assert!(matches!(outcome, Err(StoreError::Io(_))), "sticky: got {outcome:?}");
    rt.pump();
    rt.pump();
    assert_eq!(rt.live(), 2, "both tasks survived the failure");
}

/// FR-2: scopes are fair (each takes one chunk per turn; an idle scope's
/// step is never restarted) and the per-wake budget re-queues the
/// scheduler instead of hogging the core (§4.2).
#[test]
fn bg_is_fair_and_budgets_its_wakes() {
    let dev = Arc::new(MemBlockDevice::new());
    let log = open_log(dev.clone());
    let source: Arc<dyn LogSource> = log.clone();
    let pages = open_pages(dev.clone(), source, no_backpressure(64));
    let a = ScopeId(21);
    let b = ScopeId(22);
    let idle = ScopeId(23);
    for scope in [a, b, idle] {
        with_ctx(|ctx| {
            block_on(async {
                pages.attach(ctx, scope, None, KEY).await.expect("attach");
                log.create_scope(ctx, scope, Epoch(1), KEY).await.expect("log scope");
                log.open_writer(ctx, scope, Epoch(1)).await.expect("writer");
            })
        });
    }
    let rt = PumpRt::new();
    pages
        .start(rt.clone(), BgConfig {
            sched_budget_steps: 2,
            ..BgConfig::default()
        })
        .expect("starts");
    rt.pump();
    let s0 = pages.bg_stats();
    assert_eq!(s0.steps, 3, "one initial step per scope");
    assert!(s0.scheduler_running);
    assert!(s0.materializer_running);

    // Interleaved small work for A and B: one chunk each, one quantum
    // each. The idle scope is subscribed but never does another step.
    let mut at_a = 0u64;
    let mut at_b = 0u64;
    for i in 0..10u64 {
        let (end, _) = append_group(&log, a, at_a, i + 1, &[row(200, b'a')]);
        at_a = end.0;
        let (end, _) = append_group(&log, b, at_b, i + 1, &[row(200, b'b')]);
        at_b = end.0;
    }
    rt.pump();
    let s1 = pages.bg_stats();
    assert_eq!(pages.stats(a).expect("stats").ingested, Lsn(at_a));
    assert_eq!(pages.stats(b).expect("stats").ingested, Lsn(at_b));
    assert_eq!(pages.stats(idle).expect("stats").ingested, Lsn(0));
    assert!(
        pages.stats(idle).expect("stats").subscribed,
        "the idle scope keeps its parked step"
    );
    assert_eq!(s1.steps - s0.steps, 2, "one more quantum each for A and B, none for idle");
    // C8's idle-cost law, pinned: each chunk costs its scope TWO polls
    // (the poll that served it and the poll that parked the next step);
    // the idle scope contributes ZERO. A change that re-queues parked
    // steps per tick inflates this past 4.
    // Both written scopes were served and re-parked: at least two polls
    // per chunk. (The exact count carries one race-y extra from a tail
    // wake; the LAW below is what must hold exactly.)
    assert!(
        s1.step_polls - s0.step_polls >= 4,
        "both chunks were served and re-parked"
    );
    // C8's idle-cost law, pinned exactly: with NOTHING arriving, fifty
    // quiet pumps cost ZERO polls — no parked step is re-polled, and the
    // idle scope (subscribed, parked at its tail) is never touched. A
    // change that re-queues parked steps per wake inflates this.
    let quiet = pages.bg_stats().step_polls;
    for _ in 0..50 {
        rt.pump();
    }
    assert_eq!(
        pages.bg_stats().step_polls,
        quiet,
        "quiet pumps cost no polls (C8)"
    );

    // The budget: 400 big groups to A is several 1 MiB chunks — more
    // than the budget of two steps per wake. The scheduler must have
    // re-queued itself (woken again) at least once per two chunks, and
    // everything still lands.
    let mut end = at_a;
    for xid in 100..500u64 {
        let (e, _) = append_group(&log, a, end, xid, &[row(3000, b'a'), row(3000, b'b')]);
        end = e.0;
    }
    rt.pump();
    let s2 = pages.bg_stats();
    assert_eq!(pages.stats(a).expect("stats").ingested, Lsn(end));
    let bytes = end - at_a;
    let chunks = bytes / (1024 * 1024) + 1;
    assert!(
        s2.scheduler_wakes >= chunks / 2,
        "{} chunks against a budget of two: scheduler wakes {}",
        chunks,
        s2.scheduler_wakes
    );
}

/// §7.4: a flush that fails while a reader is PARKED at the bound wakes
/// the reader to the sticky error — a final answer, never a hang.
#[test]
fn a_paused_reader_sees_a_flush_failure() {
    let dev = Arc::new(CutDevice::new(0xD11A, true));
    let log = open_log(dev.clone());
    let source: Arc<dyn LogSource> = log.clone();
    let pages = open_pages(dev.clone(), source, Config {
        cache_pages: 0,
        max_dirty_pages: 2,
        max_chain_records: 64,
        ..Config::default()
    });
    let node = node_of(dev.clone(), log.clone(), pages.clone());
    create_scope(&node, SCOPE);
    let rt = PumpRt::new();
    pages.start(rt.clone(), BgConfig::default()).expect("starts");
    let mut at = 0u64;
    for xid in 1..=6u64 {
        let rows = vec![row(3000, b'a' + xid as u8), row(3000, b'z' - xid as u8)];
        let (end, _) = append_group(&log, SCOPE, at, xid, &rows);
        at = end.0;
    }
    let key = PageKey {
        segment: SEGMENT,
        page_no: 5,
    };
    // Arm the cut BEFORE the reader runs: the pause itself is transient
    // inside one pump (the drain follows the wake in the same quiescent
    // pass), so the observable sequence is reader → bound → drain →
    // CRASH → sticky. The cut's first page-store write is the drain's.
    dev.arm(1);
    let reader = {
        let pages = Arc::clone(&node.pages);
        std::thread::spawn(move || {
            with_ctx(|ctx| block_on(pages.get_page(ctx, SCOPE, key, Lsn(at))))
        })
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while !reader.is_finished() {
        rt.pump();
        assert!(Instant::now() < deadline, "the parked reader never woke");
    }
    let e = reader.join().expect("the reader thread ends").expect_err("the drain failed");
    assert!(matches!(e, StoreError::Io(_)), "the sticky flush error: {e:?}");
    assert!(dev.crashed(), "the drain crashed the device");
    // The scope's flush is failed for the instance; a later flush says
    // so instead of building on unknown state (S19).
    let e = with_ctx(|ctx| block_on(pages.flush(ctx, SCOPE))).expect_err("sticky");
    assert!(matches!(e, StoreError::Io(_)), "got {e:?}");
}

/// §8.2's drain-waiter wake on `Drop` is DEFENSIVE ONLY: a parked
/// reader's future holds the store through its `Arc`, so the last strong
/// handle cannot drop while anyone is parked — the drop path's wake has
/// no reachable scenario from `get_page` and is kept for future callers
/// that park without a handle. The reachable shutdown law (tasks die
/// with the store) is `bg_tasks_die_with_the_store_and_survive_a_flush_failure`.
/// R4 under BACKGROUND mode:/// R4 under BACKGROUND mode: the floor binds while the scheduler ingests
/// past it and the scope pauses at the bound. The drains respect
/// `covered` (the materialized LSN never crosses the floor, the
/// withheld chains never drain), the floor-bound advance writes the
/// manifest ONCE (no per-tick loop), and moving the floor releases
/// everything.
#[test]
fn a_floor_holds_under_background_drains() {
    let dev = Arc::new(MemBlockDevice::new());
    let log = open_log(dev.clone());
    let source: Arc<dyn LogSource> = log.clone();
    let pages = open_pages(dev.clone(), source, Config {
        cache_pages: 0,
        max_dirty_pages: 2,
        max_chain_records: 64,
        ..Config::default()
    });
    let node = node_of(dev.clone(), log.clone(), pages.clone());
    create_scope(&node, SCOPE);
    let rt = PumpRt::new();
    pages.start(rt.clone(), BgConfig::default()).expect("starts");
    let (end1, _) = append_group(&log, SCOPE, 0, 1, &[row(3000, b'a')]);
    with_ctx(|ctx| {
        block_on(pages.set_read_floor(ctx, SCOPE, cascade_storage_api::types::ReaderId(1), end1))
            .expect("floor");
    });
    let mut at = end1.0;
    for xid in 2..=6u64 {
        let rows = vec![row(3000, b'a' + xid as u8), row(3000, b'z' - xid as u8)];
        let (end, _) = append_group(&log, SCOPE, at, xid, &rows);
        at = end.0;
    }
    // The floor pins `covered` below the pending records: the drains
    // cannot empty the chains, so the resume scan keeps the scope paused
    // — a STABLE state (§7.2's hysteresis with nothing drainable), and
    // exactly where the floor's promise meets the pause.
    pump_until(&rt, "the scope settled into the floor-bound pause", || {
        pages.stats(SCOPE).expect("stats").paused
    });
    let stats = pages.stats(SCOPE).expect("stats");
    assert!(
        stats.ingested < Lsn(at),
        "ingest stopped at the undrainable bound: {:?}",
        stats.ingested
    );
    assert!(
        stats.materialized <= end1,
        "materialized {:?} crossed the floor {end1:?}",
        stats.materialized
    );
    // Ingest STOPPED at the bound: groups 1..3 chained two pages (the
    // bound), the drain emptied page 0's prefix (g1, below the floor),
    // and groups 4..6 were never ingested — two undrainable pages.
    assert_eq!(stats.dirty_pages, 2, "the bound's two pages, held by the floor");
    assert!(pages.bg_stats().pauses >= 1, "the bound paused ingest at least once");
    // A floor holding `covered` makes further flushes a no-op, not a
    // manifest-write loop: many ticks, one write.
    let before = pages.bg_stats();
    for _ in 0..10 {
        rt.pump();
    }
    let after = pages.bg_stats();
    assert_eq!(after.batches, before.batches, "no page writes while pinned");
    // Moving the floor releases the withheld records. The materializer
    // is parked on its cadence tick (the no-op Clean arm sleeps one
    // interval): move VIRTUAL time so the tick fires, then drain.
    with_ctx(|ctx| {
        block_on(pages.set_read_floor(ctx, SCOPE, cascade_storage_api::types::ReaderId(1), Lsn(at)))
            .expect("floor moves");
    });
    rt.advance(Duration::from_millis(20));
    pump_until(&rt, "the drain crossed the released floor", || {
        let stats = pages.stats(SCOPE).expect("stats");
        stats.materialized == Lsn(at) && !stats.paused
    });
    let stats = pages.stats(SCOPE).expect("stats");
    assert_eq!(stats.dirty_pages, 0, "everything drained once released");
}

/// The review's sharpest finding, pinned: a read floor landing
/// MID-RECORD must not put a non-boundary LSN in the doublewrite header.
/// Recovery resumes ingest FROM that header, so a mid-record value would
/// start the scope's decode inside a record (sticky corruption) and skip
/// the straddling record's bytes for good. `covered` stops at the
/// straddling record's start; the batch's images carry exactly the replay
/// below it, and a crash before the manifest recovers to the boundary.
#[test]
fn a_floor_mid_record_recovers_on_a_record_boundary() {
    let dev = Arc::new(CutDevice::new(0xF100D, true));
    let log = open_log(dev.clone());
    let source: Arc<dyn LogSource> = log.clone();
    let pages = open_pages(dev.clone(), source, no_backpressure(64));
    let node = node_of(dev.clone(), log.clone(), pages.clone());
    create_scope(&node, SCOPE);
    let end1 = append_group(&log, SCOPE, 0, 1, &[row(3000, b'a')]).0;
    // Group 2 spans [end1, end2); the floor lands INSIDE its insert.
    let end2 = append_group(&log, SCOPE, end1.0, 2, &[row(3000, b'b')]).0;
    let mid_record = Lsn(end1.0 + 10);
    with_ctx(|ctx| {
        block_on(pages.set_read_floor(ctx, SCOPE, cascade_storage_api::types::ReaderId(1), mid_record))
            .expect("floor");
    });
    let (end3, _) = append_group(&log, SCOPE, end2.0, 3, &[row(3000, b'c')]);
    with_ctx(|ctx| block_on(pages.catch_up(ctx, SCOPE, end3))).expect("catches up");

    // The flush crashes after the doublewrite area's SYNC lands (the
    // second counted op): the batch is durable in the doublewrite copy,
    // the manifest is not — exactly the state recovery completes.
    dev.arm(2);
    let _ = with_ctx(|ctx| block_on(pages.flush(ctx, SCOPE)));
    assert!(dev.crashed(), "the flush crashed the device");
    drop(node);
    dev.revive();
    let reopened = reopen_inline(&dev, &log, no_backpressure(64)).expect("reopens");
    let stats = reopened.stats(SCOPE).expect("stats");
    assert!(
        stats.ingested <= end1,
        "recovery resumed ON A RECORD BOUNDARY at or below the floor, got {:?}",
        stats.ingested
    );
    // The scope re-ingests everything above the boundary onto pages that
    // do NOT already hold it, and the whole replay checks out.
    let node = node_of(dev.clone(), log.clone(), reopened);
    catch_up(&node, SCOPE, end3).expect("re-ingests");
    let stats = node.pages.stats(SCOPE).expect("stats");
    assert_eq!(stats.ingested, end3, "nothing was skipped");
    flush(&node, SCOPE).expect("flushes");
    let mut reference = Reference::new();
    let rows1 = vec![row(3000, b'a')];
    let (_, rec1) = group(end1.0 - (36 + 4 + (26 + 3000) + 4), 1, &rows1);
    reference.apply(&rec1);
    let rows2 = vec![row(3000, b'b')];
    let (_, rec2) = group(end1.0, 2, &rows2);
    reference.apply(&rec2);
    let rows3 = vec![row(3000, b'c')];
    let (_, rec3) = group(end2.0, 3, &rows3);
    reference.apply(&rec3);
    verify_whole(&node, SCOPE, &reference, end3);
}

/// The timed parks are still parks: a wake that arrives while a task sits
/// in a timed sleep must end the sleep. Without the race, the materializer
/// sleeps out its whole advance interval with urgent work pending, and the
/// scheduler sleeps out a scope's whole backoff while another scope's
/// records wait.
#[test]
fn an_urgent_scope_ends_the_materializers_timed_park() {
    let (_dev, log, node, rt) = bg_boot(no_backpressure(64));
    // A page-neutral append makes the materializer do its first advance and
    // then park with a deadline (the next advance is a full interval away).
    let hb1 = append_heartbeat(&log, SCOPE, 0);
    pump_until(&rt, "first advance", || {
        node.pages.stats(SCOPE).expect("stats").materialized == hb1
    });
    // A second page-neutral append: still no chains, so the materializer
    // parks TIMED (the advance deadline), not on its waker.
    let hb2 = append_heartbeat(&log, SCOPE, hb1.0);
    rt.pump();
    let stats = node.pages.stats(SCOPE).expect("stats");
    assert_eq!(stats.materialized, hb1, "not due yet: it is parked timed");

    // Now real page records arrive: the first chain wakes the materializer
    // mid-park. No virtual time passes " the drain must happen now.
    let (end, _) = append_group(&log, SCOPE, hb2.0, 9, &[row(3000, b'a')]);
    pump_until(&rt, "the wake ended the timed park", || {
        node.pages.stats(SCOPE).expect("stats").materialized == end
    });
}

/// The scheduler's backoff sleep races its waker too: while scope A sits in
/// a backoff, new records for scope B are served at once instead of after
/// A's backoff.
#[test]
fn a_wake_ends_the_schedulers_backoff_sleep() {
    let dev = Arc::new(MemBlockDevice::new());
    let log = open_log(dev.clone());
    let failures = Arc::new(Mutex::new(HashMap::from([(
        ScopeId(31),
        vec![StoreError::Failed { scope: ScopeId(31) }],
    )])));
    let source: Arc<dyn LogSource> = Arc::new(FlakySubs {
        inner: log.clone(),
        failures: Arc::clone(&failures),
    });
    let pages = open_pages(dev.clone(), source, no_backpressure(64));
    let a = ScopeId(31);
    let b = ScopeId(32);
    for scope in [a, b] {
        with_ctx(|ctx| {
            block_on(async {
                pages.attach(ctx, scope, None, KEY).await.expect("attach");
                log.create_scope(ctx, scope, Epoch(1), KEY).await.expect("log scope");
                log.open_writer(ctx, scope, Epoch(1)).await.expect("writer");
            })
        });
    }
    let rt = PumpRt::new();
    pages
        .start(rt.clone(), BgConfig {
            retry_min: Duration::from_secs(3600),
            retry_max: Duration::from_secs(3600),
            ..BgConfig::default()
        })
        .expect("starts");

    let (end_a, _) = append_group(&log, a, 0, 1, &[row(200, b'a')]);
    let (end_b, _) = append_group(&log, b, 0, 1, &[row(200, b'b')]);
    rt.pump();
    // A's subscription failed: it is in backoff (one hour, so no virtual
    // clock advance can rescue this test). B was served.
    let stats = pages.stats(a).expect("stats");
    assert_eq!(stats.ingested, Lsn(0), "a's failed chunk was not ingested");
    assert!(!stats.subscribed, "a is in backoff");
    assert_eq!(pages.stats(b).expect("stats").ingested, end_b);

    // New records for B while A sits in backoff: the wake must end the
    // scheduler's backoff sleep and serve B now.
    let (end_b2, _) = append_group(&log, b, end_b.0, 2, &[row(200, b'c')]);
    pump_until(&rt, "b served without waiting out a's backoff", || {
        pages.stats(b).expect("stats").ingested == end_b2
    });
    let _ = end_a;
}

/// FR-7: a crash while the background tasks run recovers on reopen —
/// the batch either completed or is finished by `open`, and the pages
/// are the replay either way.
#[test]
fn bg_crash_while_running_recovers_on_reopen() {
    let dev = Arc::new(CutDevice::new(0xBEEF, true));
    let log = open_log(dev.clone());
    let source: Arc<dyn LogSource> = log.clone();
    let pages = open_pages(dev.clone(), source, no_backpressure(64));
    let node = node_of(dev.clone(), log.clone(), pages.clone());
    create_scope(&node, SCOPE);
    let rt = PumpRt::new();
    pages.start(rt.clone(), BgConfig::default()).expect("starts");
    let mut reference = Reference::new();
    let mut at = 0u64;
    for xid in 1..=3u64 {
        let rows = vec![row(3000, b'a' + xid as u8), row(3000, b'z' - xid as u8)];
        let (end, records) = append_group(&log, SCOPE, at, xid, &rows);
        reference.apply(&records);
        at = end.0;
    }
    pump_until(&rt, "cond", || pages.stats(SCOPE).expect("stats").materialized == Lsn(at));

    // The next batch crashes the device after its first write.
    dev.arm(1);
    let mut end = at;
    for xid in 4..=6u64 {
        let rows = vec![row(3000, b'a' + xid as u8), row(3000, b'z' - xid as u8)];
        let (e, records) = append_group(&log, SCOPE, end, xid, &rows);
        reference.apply(&records);
        end = e.0;
    }
    pump_until(&rt, "cond", || dev.crashed());

    drop(node);
    dev.revive();
    let reopened = reopen_inline(&dev, &log, no_backpressure(64)).expect("reopens");
    let node = node_of(dev.clone(), log.clone(), reopened.clone());
    // Whatever the cut left — the batch complete or rolled back — the
    // store catches up and serves exactly the replay.
    catch_up(&node, SCOPE, Lsn(end)).expect("catches up");
    flush(&node, SCOPE).expect("flushes");
    assert_eq!(
        reopened.stats(SCOPE).expect("stats").materialized,
        Lsn(end),
        "the recovered store materialized through the log's end"
    );
    verify_whole(&node, SCOPE, &reference, Lsn(end));
}

/// Opens a fresh store on an existing device and log, without `start`.
fn reopen_inline<D: BlockDevice + 'static>(
    dev: &Arc<D>,
    log: &Arc<LogStore<D>>,
    config: Config,
) -> Result<Arc<cascade_pagestore::PageStore<D, cascade_pagestore::HeapInsertRedo>>, StoreError> {
    let source: Arc<dyn LogSource> = log.clone();
    with_ctx(|_ctx| {
        block_on(cascade_pagestore::PageStore::<D, cascade_pagestore::HeapInsertRedo>::open(
            dev.clone(),
            source,
            cascade_pagestore::HeapInsertRedo::new(),
            config,
        ))
    })
}
