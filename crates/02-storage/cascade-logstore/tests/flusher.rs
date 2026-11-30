//! §5.4 gates: the background flusher. Durability advances with no
//! waiter at all; staged groups within one window land in ONE frame
//! (group commit); a waiter in flusher mode parks, is woken by the
//! publish, and its latency is the window; the task dies with the store.
//!
//! The rig is a **manual-clock `Rt`**: `spawn_local` parks the task in a
//! queue and `sleep` resolves after N *pumps* of the queue — virtual
//! time, no threads, no executor library, fully deterministic. The
//! futures poll inline (the fake device completes within the poll), so
//! one pump drives a flush start-to-finish.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use cascade_logstore::{Config, LogStore};
use cascade_rt_api::Rt;
use cascade_storage_api::fake::{test_ctx, MemBlockDevice};
use cascade_storage_api::log_sink::LogSink;
use cascade_storage_api::scope_admin::LogScopes;
use cascade_storage_api::{AppendMeta, KeyRef};
use cascade_types::{Epoch, Hlc, Lsn, LocalBoxFuture, ScopeId, SegmentId};
use cascade_wal_format::{encode, encode_with_flags, WalRecord, FLAG_GROUP_END};
use futures_lite::future;

const SCOPE: ScopeId = ScopeId(7);
const KEY: KeyRef = KeyRef { key_id: 1 };

fn noop_waker() -> Waker {
    fn noop(_: *const ()) {}
    fn clone(p: *const ()) -> RawWaker {
        RawWaker::new(p, &VTABLE)
    }
    static VTABLE: RawWakerVTable =
        RawWakerVTable::new(clone, noop, noop, noop);
    // SAFETY: every vtable slot is a no-op — the waker records nothing,
    // so waking is definitionally lossless here (each pump re-polls
    // everything).
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

/// The manual-clock runtime: tasks queue; `pump` polls each once; a
/// `sleep` resolves on the pump after next.
///
/// The `unsafe Send/Sync` is the same story the production `Rt` tells:
/// the HANDLE crosses threads, the spawned futures never do — they live
/// in this test's single thread's queue and are pumped only there
/// (glommio keeps its `spawn_local` tasks in per-reactor state and its
/// handle is a unit struct; here the queue is the "reactor").
#[derive(Clone)]
struct PumpRt {
    tasks: std::rc::Rc<std::cell::RefCell<Vec<LocalBoxFuture<'static, ()>>>>,
    live: Arc<AtomicUsize>,
    window_ticks: usize,
}

// SAFETY: see the type doc — the !Send futures are confined to the one
// thread that spawned and pumps them; nothing hands the queue across a
// thread.
unsafe impl Send for PumpRt {}
unsafe impl Sync for PumpRt {}

impl PumpRt {
    fn new(window_ticks: usize) -> Self {
        PumpRt {
            tasks: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            live: Arc::new(AtomicUsize::new(0)),
            window_ticks,
        }
    }

    /// One virtual tick: poll every queued task once with a no-op waker.
    /// The futures poll inline (fake device), so a flush whose sleep has
    /// resolved runs start-to-finish inside this call.
    fn pump(&self) {
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut tasks = self.tasks.borrow_mut();
        let mut queued = Vec::new();
        for mut t in tasks.drain(..) {
            if matches!(t.as_mut().poll(&mut cx), Poll::Pending) {
                queued.push(t);
            }
        }
        *tasks = queued;
    }

    fn pump_n(&self, n: usize) {
        for _ in 0..n {
            self.pump();
        }
    }

    fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }
}

impl Rt for PumpRt {
    fn spawn_local(&self, fut: LocalBoxFuture<'static, ()>) {
        self.live.fetch_add(1, Ordering::Relaxed);
        let live = Arc::clone(&self.live);
        let wrapped: LocalBoxFuture<'static, ()> = Box::pin(async move {
            fut.await;
            live.fetch_sub(1, Ordering::Relaxed);
        });
        self.tasks.borrow_mut().push(wrapped);
    }

    fn now(&self) -> std::time::Instant {
        std::time::Instant::now()
    }

    fn sleep(&self, _dur: std::time::Duration) -> LocalBoxFuture<'static, ()> {
        let ticks = Arc::new(AtomicUsize::new(0));
        let window_ticks = self.window_ticks;
        Box::pin(async move {
            loop {
                let n = ticks.fetch_add(1, Ordering::Relaxed) + 1;
                if n >= window_ticks {
                    return;
                }
                future::yield_now().await;
            }
        })
    }
}

fn meta(ts: u64) -> AppendMeta {
    AppendMeta {
        max_commit_ts: Some(Hlc(ts)),
        writer_durable: Lsn(0),
    }
}

fn group_bytes(xid: u64, body: &[u8], at: u64) -> Vec<u8> {
    let ins = encode(
        &WalRecord::HeapInsert {
            xid,
            segment: SegmentId(1),
            cell: body.to_vec(),
        },
        Lsn(at),
        1,
    );
    let com = encode_with_flags(
        &WalRecord::CommitTxn {
            xid,
            commit_ts: Hlc(xid),
        },
        Lsn(at + ins.len() as u64),
        1,
        FLAG_GROUP_END,
    );
    let mut b = ins;
    b.extend(com);
    b
}

fn open() -> Arc<LogStore<MemBlockDevice>> {
    let store = block_on_open();
    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);
    future::block_on(store.create_scope(&ctx, SCOPE, Epoch(1), KEY)).expect("scope");
    store
}

fn block_on_open() -> Arc<LogStore<MemBlockDevice>> {
    future::block_on(LogStore::open_with(
        Arc::new(MemBlockDevice::new()),
        Config::default(),
    ))
    .expect("opens")
}

#[test]
fn durability_advances_without_any_waiter_within_the_window() {
    let rt = PumpRt::new(2); // the sleep resolves on the second pump
    let store = open();
    store.start_flusher(Arc::new(rt.clone()), std::time::Duration::from_millis(1));

    // Append with NO waiter — the slice-3 store would never flush this.
    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);
    let g = group_bytes(1, &[0xA5; 32], 0);
    future::block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(0), &g, meta(1)))
        .expect("appends");
    assert_eq!(store.durable_lsn(SCOPE).expect("durable"), Lsn(0));
    assert_eq!(store.frames_written(), 1, "the scope-create control frame only");

    // One tick of the window is not enough; the next tick flushes.
    rt.pump();
    assert_eq!(store.durable_lsn(SCOPE).expect("durable"), Lsn(0), "mid-window");
    rt.pump_n(2);
    assert_eq!(
        store.durable_lsn(SCOPE).expect("durable"),
        Lsn(g.len() as u64),
        "the background flusher covered the staged bytes"
    );
    assert_eq!(store.frames_written(), 2);
}

/// Group commit (§5.4 item 5): everything staged within one window
/// lands in ONE frame — three appends during a tick, one frame written.
#[test]
fn staged_groups_within_one_window_land_in_one_frame() {
    let rt = PumpRt::new(3);
    let store = open();
    store.start_flusher(Arc::new(rt.clone()), std::time::Duration::from_millis(1));

    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);
    let mut at = 0u64;
    for i in 1..=3u64 {
        let g = group_bytes(i, &[0x11 * i as u8; 32], at);
        future::block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(at), &g, meta(i)))
            .expect("appends");
        at += g.len() as u64;
    }
    let before = store.frames_written();
    // Two full windows: the first resolves the sleep, the second runs
    // the flush — ONE frame carrying all three groups.
    rt.pump_n(4);
    assert_eq!(store.durable_lsn(SCOPE).expect("durable"), Lsn(at));
    assert_eq!(
        store.frames_written() - before,
        1,
        "group commit: one frame per window, not one per append"
    );
}

/// A waiter in flusher mode parks (no inline flush), and the background
/// publish wakes it — its latency is the window, not its own janitorial
/// flush.
#[test]
fn a_waiter_parks_and_is_woken_by_the_background_publish() {
    let rt = PumpRt::new(2);
    let store = open();
    store.start_flusher(Arc::new(rt.clone()), std::time::Duration::from_millis(1));

    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);
    let g = group_bytes(1, &[0x5A; 32], 0);
    future::block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(0), &g, meta(1)))
        .expect("appends");

    // The waiter: pump it once — in flusher mode it must PARK (no
    // inline flush), so the poll returns Pending. (`Pin<Box<dyn Future>>`
    // is `Unpin`, so a plain `Pin::new` polls it.)
    let mut wait = store.wait_durable(&ctx, SCOPE, Lsn(g.len() as u64));
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(
        matches!(
            std::future::Future::poll(wait.as_mut(), &mut cx),
            Poll::Pending
        ),
        "flusher mode parks the waiter instead of inline-flushing"
    );

    // Two window ticks: the flusher flushes, the publish wakes — but
    // the waker is a no-op, so the WAITER must be pumped; its next poll
    // sees the durable LSN and resolves.
    rt.pump_n(3);
    assert_eq!(store.durable_lsn(SCOPE).expect("durable"), Lsn(g.len() as u64));
    assert!(
        matches!(
            std::future::Future::poll(wait.as_mut(), &mut cx),
            Poll::Ready(Ok(_))
        ),
        "the parked waiter resolves once the flusher published"
    );
}

/// The task dies with the store: it holds the store through a Weak, so
/// the last strong handle dropping ends it on its next wake — a
/// fire-and-forget task that would otherwise pin the store forever.
#[test]
fn the_flusher_task_exits_when_the_store_drops() {
    let rt = PumpRt::new(1);
    let store = open();
    store.start_flusher(Arc::new(rt.clone()), std::time::Duration::from_millis(1));
    assert_eq!(rt.live(), 1, "the flusher task is live");
    drop(store);
    rt.pump();
    assert_eq!(rt.live(), 0, "the Weak-upgrade failure ended the task");
}
