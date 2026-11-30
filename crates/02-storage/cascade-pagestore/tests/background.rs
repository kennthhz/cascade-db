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

use std::sync::Arc;
use std::time::Duration;

use cascade_logstore::LogStore;
use cascade_pagestore::{Config, BgConfig};
use cascade_storage_api::fake::MemBlockDevice;
use cascade_storage_api::key_provider::KeyRef;
use cascade_storage_api::log_sink::LogSink;
use cascade_storage_api::log_source::LogSource;
use cascade_storage_api::page_source::PageSource;
use cascade_storage_api::scope_admin::{LogScopes, PageScopes};
use cascade_storage_api::{PageKey, StoreError};
use cascade_types::{Epoch, Lsn, ScopeId, SegmentId};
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
    let mut pumps = 0usize;
    while !reader.is_finished() {
        rt.pump();
        pumps += 1;
        assert!(pumps < 100_000, "the reader never finished");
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
