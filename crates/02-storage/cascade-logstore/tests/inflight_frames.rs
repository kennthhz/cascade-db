//! A frame held in flight (its sync parked) while other tasks act on the
//! store — the 02-storage review's H2 and H3.
//!
//! - H3: a waiter that loses the flush-leadership race must park until
//!   the leader is done. It used to retry at once, forever, without ever
//!   yielding: on one reactor the leader's I/O was then never polled.
//! - H2: `open_writer` must not return while a frame of the old epoch is
//!   in flight (§4.3 promise 1). It used to return the durable LSN from
//!   before that frame, which then published — handing the new writer
//!   LSNs that were already durable under the old epoch.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use cascade_logstore::LogStore;
use cascade_storage_api::fake::{test_ctx, MemBlockDevice};
use cascade_storage_api::log_sink::LogSink;
use cascade_storage_api::scope_admin::LogScopes;
use cascade_storage_api::{
    AppendMeta, BlockDevice, BlockHandle, FileId, FileName, IoError, KeyRef, OpCtx,
};
use cascade_types::{AlignedBuf, Epoch, Hlc, LocalBoxFuture, Lsn, ScopeId, SegmentId};
use cascade_wal_format::{encode, encode_with_flags, WalRecord, FLAG_GROUP_END};

const SCOPE: ScopeId = ScopeId(7);
const KEY: KeyRef = KeyRef { key_id: 1 };

/// Holds the next `sync` pending once armed, until released.
#[derive(Default)]
struct Gate {
    armed: AtomicBool,
    holding: AtomicBool,
    released: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl Gate {
    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
        if let Some(w) = self.waker.lock().unwrap().take() {
            w.wake();
        }
    }
}

struct Held(Arc<Gate>);

impl Future for Held {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0.released.load(Ordering::SeqCst) {
            return Poll::Ready(());
        }
        *self.0.waker.lock().unwrap() = Some(cx.waker().clone());
        if self.0.released.load(Ordering::SeqCst) {
            return Poll::Ready(());
        }
        Poll::Pending
    }
}

struct GatedDevice {
    inner: MemBlockDevice,
    gate: Arc<Gate>,
}

struct GatedHandle {
    inner: Box<dyn BlockHandle>,
    gate: Arc<Gate>,
}

impl BlockDevice for GatedDevice {
    fn local(&self) -> Box<dyn BlockHandle> {
        Box::new(GatedHandle {
            inner: self.inner.local(),
            gate: self.gate.clone(),
        })
    }
}

impl BlockHandle for GatedHandle {
    fn open(&self, ctx: &OpCtx<'_>, name: &FileName, create: bool) -> LocalBoxFuture<'_, Result<FileId, IoError>> {
        self.inner.open(ctx, name, create)
    }
    fn read_at(&self, ctx: &OpCtx<'_>, f: FileId, off: u64, buf: AlignedBuf) -> LocalBoxFuture<'_, Result<AlignedBuf, IoError>> {
        self.inner.read_at(ctx, f, off, buf)
    }
    fn write_at(&self, ctx: &OpCtx<'_>, f: FileId, off: u64, buf: AlignedBuf) -> LocalBoxFuture<'_, Result<AlignedBuf, IoError>> {
        self.inner.write_at(ctx, f, off, buf)
    }
    fn sync(&self, ctx: &OpCtx<'_>, f: FileId) -> LocalBoxFuture<'_, Result<(), IoError>> {
        let fut = self.inner.sync(ctx, f);
        if self.gate.armed.swap(false, Ordering::SeqCst) {
            let gate = self.gate.clone();
            gate.holding.store(true, Ordering::SeqCst);
            return Box::pin(async move {
                Held(gate).await;
                fut.await
            });
        }
        fut
    }
    fn len(&self, f: FileId) -> LocalBoxFuture<'_, Result<u64, IoError>> {
        self.inner.len(f)
    }
    fn allocate(&self, ctx: &OpCtx<'_>, f: FileId, off: u64, len: u64) -> LocalBoxFuture<'_, Result<(), IoError>> {
        self.inner.allocate(ctx, f, off, len)
    }
    fn punch_hole(&self, ctx: &OpCtx<'_>, f: FileId, off: u64, len: u64) -> LocalBoxFuture<'_, Result<(), IoError>> {
        self.inner.punch_hole(ctx, f, off, len)
    }
    fn remove(&self, ctx: &OpCtx<'_>, name: &FileName) -> LocalBoxFuture<'_, Result<(), IoError>> {
        self.inner.remove(ctx, name)
    }
    fn rename(&self, ctx: &OpCtx<'_>, from: &FileName, to: &FileName) -> LocalBoxFuture<'_, Result<(), IoError>> {
        self.inner.rename(ctx, from, to)
    }
    fn list(&self) -> LocalBoxFuture<'_, Result<Vec<FileName>, IoError>> {
        self.inner.list()
    }
    fn sync_namespace(&self) -> LocalBoxFuture<'_, Result<(), IoError>> {
        self.inner.sync_namespace()
    }
}

fn meta(ts: u64) -> AppendMeta {
    AppendMeta {
        max_commit_ts: Some(Hlc(ts)),
        writer_durable: Lsn(0),
    }
}

fn group(xid: u64, at: u64, epoch: u64) -> Vec<u8> {
    let ins = encode(
        &WalRecord::HeapInsert {
            xid,
            segment: SegmentId(1),
            cell: vec![0x40 + xid as u8; 40],
        },
        Lsn(at),
        epoch,
    );
    let com = encode_with_flags(
        &WalRecord::CommitTxn {
            xid,
            commit_ts: Hlc(xid),
        },
        Lsn(at + ins.len() as u64),
        epoch,
        FLAG_GROUP_END,
    );
    let mut b = ins;
    b.extend(com);
    b
}

fn noop_waker() -> Waker {
    struct Noop;
    impl std::task::Wake for Noop {
        fn wake(self: Arc<Self>) {}
    }
    Waker::from(Arc::new(Noop))
}

/// Runs `f` on its own thread and fails the test if it does not finish:
/// the pre-fix behavior was a poll that never returned.
fn within(secs: u64, f: impl FnOnce() + Send + 'static) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(secs))
        .expect("the scenario finished (a poll that never returns is the H3 spin)");
}

fn rig() -> (Arc<LogStore<GatedDevice>>, Arc<Gate>) {
    let gate = Arc::new(Gate::default());
    let dev = Arc::new(GatedDevice {
        inner: MemBlockDevice::new(),
        gate: gate.clone(),
    });
    let store = futures_lite::future::block_on(LogStore::open(dev)).expect("opens");
    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);
    futures_lite::future::block_on(store.create_scope(&ctx, SCOPE, Epoch(1), KEY)).expect("scope");
    (store, gate)
}

#[test]
fn a_waiter_behind_an_in_flight_frame_parks_instead_of_spinning() {
    within(20, || {
        let (store, gate) = rig();
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 0);
        let g1 = group(1, 0, 1);
        let end1 = Lsn(g1.len() as u64);
        let g2 = group(2, end1.0, 1);
        let end2 = Lsn(end1.0 + g2.len() as u64);
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        futures_lite::future::block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(0), &g1, meta(1)))
            .expect("g1");
        gate.armed.store(true, Ordering::SeqCst);
        let mut leader = store.wait_durable(&ctx, SCOPE, end1);
        assert!(leader.as_mut().poll(&mut cx).is_pending(), "the leader parks in its sync");
        assert!(gate.holding.load(Ordering::SeqCst));

        // g2 is staged after the leader planned: its waiter must park.
        futures_lite::future::block_on(store.append(&ctx, SCOPE, Epoch(1), end1, &g2, meta(2)))
            .expect("g2");
        let mut waiter = store.wait_durable(&ctx, SCOPE, end2);
        assert!(waiter.as_mut().poll(&mut cx).is_pending(), "parks, never spins");

        gate.release();
        assert_eq!(futures_lite::future::block_on(leader).expect("leader"), end1);
        assert_eq!(futures_lite::future::block_on(waiter).expect("waiter"), end2);
    });
}

#[test]
fn open_writer_waits_for_an_in_flight_frame_of_the_old_epoch() {
    within(20, || {
        let (store, gate) = rig();
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 0);
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let g1 = group(1, 0, 1);
        let end1 = Lsn(g1.len() as u64);

        futures_lite::future::block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(0), &g1, meta(1)))
            .expect("g1");
        gate.armed.store(true, Ordering::SeqCst);
        let mut zombie = store.wait_durable(&ctx, SCOPE, end1);
        assert!(zombie.as_mut().poll(&mut cx).is_pending(), "the old epoch's frame is in flight");

        let mut open = store.open_writer(&ctx, SCOPE, Epoch(2));
        assert!(
            open.as_mut().poll(&mut cx).is_pending(),
            "the fence waits for the in-flight frame (§4.3 promise 1)"
        );
        gate.release();
        // The old epoch's frame completes first; it was durable before the fence.
        assert_eq!(futures_lite::future::block_on(zombie).expect("zombie"), end1);
        let start = futures_lite::future::block_on(open).expect("opens");
        assert_eq!(start, end1, "the new writer starts after the in-flight frame");

        // An epoch-2 append over the old frame's LSNs is not accepted as new.
        let forged = group(9, 0, 2);
        assert!(
            futures_lite::future::block_on(store.append(&ctx, SCOPE, Epoch(2), Lsn(0), &forged, meta(9)))
                .is_err()
        );
    });
}
