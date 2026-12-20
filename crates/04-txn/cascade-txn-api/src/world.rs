//! [`SharedWorld`]: the MVP's per-database transaction layer — one instance
//! per database, `Send + Sync`, shared by every session (sql-mvp-design D1).
//! It owns the xid counter, the status table, the wait registry, the row-lock
//! table, the clock, and the closed timestamp. `TxnCtx`s are created on the
//! calling core and never leave it.
//!
//! MVP-grade by design: a `Mutex<HashMap>` status table and a scanned wait
//! registry, correct for single-node concurrency at MVP scale, replaced
//! wholesale by the real transaction layer (`cascade-scope-txn`) later —
//! Rule 11's model-checking requirement attaches to that layer, not here.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use cascade_types::{Epoch, Hlc, LocalBoxFuture, ScopeId, TxnId};

use crate::ctx::{
    EpochSource, Isolation, SharedFlags, TxnClock, TxnCtx, TxnServices, TxnState, WorldHandle,
};
use crate::lock::{LockHolder, LockMode, RowLockTable};
use crate::snapshot::{TxnStatus, VisibilitySource};
use crate::wait::{LockKey, WaitFor, Waited, WaitSource};

/// A savepoint: the mark every later sub-id is rolled back to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Savepoint {
    /// Sub-transaction ids at or above this mark were allocated after the
    /// savepoint and are aborted by `rollback_to`.
    pub(crate) mark: TxnId,
}

/// Why [`SharedWorld::commit`] refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorldError {
    /// The scope changed owner under this transaction (epoch bump).
    #[error("transaction fenced by an epoch change")]
    Fenced,
    /// The context is poisoned: its outcome is unknown.
    #[error("transaction poisoned by an earlier failure")]
    Poisoned,
    /// A statement failed (D-14); commit is refused until rollback.
    #[error("transaction has a failed statement; roll back instead")]
    Failed,
    /// The transaction already ended — a bug, not a runtime condition.
    #[error("transaction already ended")]
    AlreadyEnded,
}

/// One id's row in the status table. Sub-ids resolve through `top`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StatusEntry {
    /// `None` for a top-level id; `Some(top)` for a sub-id.
    top: Option<TxnId>,
    /// Set by `rollback_to` (a savepoint rollback of this sub-id).
    aborted: bool,
    /// The id's own state (meaningful on the top-level entry).
    state: TxnStateKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxnStateKind {
    InProgress,
    Committed(Hlc),
    Aborted,
}

/// What one parked waiter waits for, keyed for waking.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WaitTarget {
    /// Wake when transaction `t` (a top-level id) ends.
    Top(TxnId),
    /// Wake when sub-id `s` is rolled back to a savepoint.
    Sub(TxnId),
    /// Wake on `signal(key)` or when the key's holders end.
    Key(LockKey),
}

struct WaiterEntry {
    waiter: TxnId,
    target: WaitTarget,
    waker: std::task::Waker,
    /// The deadline this registration armed (dedup for the timer).
    timer_due: Option<Instant>,
}

/// A parked deadline: carries a clone of the waiter's waker. When due, the
/// timer wakes it; the future re-polls, sees the deadline passed, and
/// returns [`Waited::TimedOut`]. Ord/PartialOrd order by `due` only, for the
/// min-heap. Equality and order compare the deadline only — the waker is
/// opaque and never compared.
#[derive(Debug)]
struct TimerEntry {
    due: Instant,
    waker: std::task::Waker,
}

impl PartialEq for TimerEntry {
    fn eq(&self, other: &Self) -> bool {
        self.due == other.due
    }
}
impl Eq for TimerEntry {}
impl PartialOrd for TimerEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TimerEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.due.cmp(&other.due)
    }
}

/// The deadline timer: one thread per world, started lazily on the first
/// bounded wait. A wait future's deadline check only runs when it is polled
/// — nothing else would re-poll a parked waiter — so this thread is what
/// makes `TimedOut` ever reachable.
struct Timer {
    heap: Mutex<std::collections::BinaryHeap<std::cmp::Reverse<TimerEntry>>>,
    cv: std::sync::Condvar,
}

impl Timer {
    fn start(self: &Arc<Self>) {
        let timer = Arc::clone(self);
        std::thread::Builder::new()
            .name("cascade-txn-timer".into())
            .spawn(move || timer.run())
            .expect("spawn timer thread");
    }

    fn run(self: Arc<Self>) {
        loop {
            let entry = {
                let mut heap = self.heap.lock().expect("timer heap lock");
                loop {
                    match heap.peek() {
                        None => {
                            // Quiet: wait on the condvar so new deadlines
                            // (and the absence of them) are cheap.
                            let (guard, _) = self
                                .cv
                                .wait_timeout(heap, std::time::Duration::from_secs(1))
                                .expect("timer condvar");
                            heap = guard;
                        }
                        Some(e) => {
                            let now = Instant::now();
                            if e.0.due <= now {
                                break heap.pop().expect("peeked").0;
                            }
                            let wait = e.0.due - now;
                            let (guard, _) =
                                self.cv.wait_timeout(heap, wait).expect("timer condvar");
                            heap = guard;
                        }
                    }
                }
            };
            entry.waker.wake();
        }
    }

    fn schedule(&self, entry: TimerEntry) {
        self.heap
            .lock()
            .expect("timer heap lock")
            .push(std::cmp::Reverse(entry));
        self.cv.notify_all();
    }
}

/// The end-of-transaction observer: (top xid, committed?). Stored as an
/// `Arc` so it can be cloned out of its mutex and invoked OUTSIDE the lock
/// (a hook that ends another transaction would re-enter — round-2 B-4).
type OnEnd = Arc<dyn Fn(TxnId, bool) + Send + Sync>;

/// The shared machinery both worlds run. Everything is behind one `Mutex`
/// per concern; the MVP's concurrency scale makes that honest (D1).
pub(crate) struct WorldCore {
    scope: ScopeId,
    next_xid: std::sync::atomic::AtomicU64,
    status: Mutex<HashMap<TxnId, StatusEntry>>,
    waits: Mutex<Vec<WaiterEntry>>,
    locks: Mutex<HashMap<LockKey, Vec<LockHolder>>>,
    clock: std::sync::atomic::AtomicU64,
    closed: std::sync::atomic::AtomicU64,
    epoch: std::sync::atomic::AtomicU64,
    wait_bound: Mutex<Option<std::time::Duration>>,
    on_end: Mutex<Option<OnEnd>>,
    /// Keys signalled for `WaitFor::Key` resolution, with PER-KEY COUNTS:
    /// one signal wakes every waiter on the key, so the count is the number
    /// of waiters at signal time and each waiter consumes one on its poll
    /// (review F8: a single removed entry starved the second waiter).
    signals: Mutex<HashMap<LockKey, usize>>,
    /// The deadline timer, started on the first bounded wait.
    timer: std::sync::OnceLock<Arc<Timer>>,
}

impl WorldCore {
    pub(crate) fn new(scope: ScopeId) -> Self {
        WorldCore {
            scope,
            next_xid: std::sync::atomic::AtomicU64::new(1),
            status: Mutex::new(HashMap::new()),
            waits: Mutex::new(Vec::new()),
            locks: Mutex::new(HashMap::new()),
            clock: std::sync::atomic::AtomicU64::new(1),
            closed: std::sync::atomic::AtomicU64::new(1),
            epoch: std::sync::atomic::AtomicU64::new(Epoch::FIRST.0),
            wait_bound: Mutex::new(None),
            on_end: Mutex::new(None),
            signals: Mutex::new(HashMap::new()),
            timer: std::sync::OnceLock::new(),
        }
    }

    fn alloc(&self) -> TxnId {
        TxnId(self.next_xid.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    /// The id's resolved status (sub-ids through their top, rolled-back subs
    /// first). Unknown ids read as aborted — the safe default for a word
    /// referencing an id this status table never saw.
    fn status_of(&self, xid: TxnId) -> TxnStatus {
        let status = self.status.lock().expect("status lock");
        let Some(entry) = status.get(&xid) else {
            return TxnStatus::Aborted;
        };
        if entry.aborted {
            return TxnStatus::Aborted;
        }
        let top = entry.top.unwrap_or(xid);
        if top == xid {
            return match entry.state {
                TxnStateKind::InProgress => TxnStatus::InProgress { top: xid },
                TxnStateKind::Committed(ts) => TxnStatus::Committed { ts },
                TxnStateKind::Aborted => TxnStatus::Aborted,
            };
        }
        match status.get(&top) {
            Some(t) => match t.state {
                TxnStateKind::InProgress => TxnStatus::InProgress { top },
                TxnStateKind::Committed(ts) => TxnStatus::Committed { ts },
                TxnStateKind::Aborted => TxnStatus::Aborted,
            },
            None => TxnStatus::Aborted,
        }
    }

    /// Live holders on `key`, excluding ids whose top is `exclude_top`.
    fn live_holders(&self, key: &LockKey, exclude_top: Option<TxnId>) -> Vec<LockHolder> {
        let locks = self.locks.lock().expect("locks lock");
        locks
            .get(key)
            .map(|holders| {
                holders
                    .iter()
                    .copied()
                    .filter(|h| match self.status_of(h.xid) {
                        TxnStatus::InProgress { top } => Some(top) != exclude_top,
                        _ => false,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Removes every lock held by `top` or its sub-ids (transaction end).
    fn release_locks_of(&self, top: TxnId, subs: &[TxnId]) {
        let mine: std::collections::HashSet<TxnId> = subs.iter().copied().chain([top]).collect();
        let mut locks = self.locks.lock().expect("locks lock");
        for holders in locks.values_mut() {
            holders.retain(|h| !mine.contains(&h.xid));
        }
        locks.retain(|_, holders| !holders.is_empty());
    }

    /// The sub-ids currently recorded under `top` (allocated, not aborted).
    fn subs_of(&self, top: TxnId) -> Vec<TxnId> {
        let status = self.status.lock().expect("status lock");
        status
            .iter()
            .filter(|(xid, e)| e.top == Some(top) && !e.aborted && **xid != top)
            .map(|(xid, _)| *xid)
            .collect()
    }

    /// Wakes and removes matching waiters. Matching entries are drained
    /// under the lock and woken OUTSIDE it: `waker.wake()` must never run
    /// while the waits mutex is held (an inline-polling waker would
    /// re-enter the non-reentrant mutex — round-2 B-7).
    fn wake(&self, matches: impl Fn(&WaitTarget) -> bool) {
        let mut woken = Vec::new();
        {
            let mut waits = self.waits.lock().expect("waits lock");
            let mut i = 0;
            while i < waits.len() {
                if matches(&waits[i].target) {
                    woken.push(waits.remove(i));
                } else {
                    i += 1;
                }
            }
        }
        for entry in woken {
            entry.waker.wake();
        }
    }

    /// Is `what` already resolved? Checked before every park.
    fn resolved(&self, waiter: TxnId, what: &WaitFor) -> bool {
        match what {
            WaitFor::Txn(x) => !matches!(self.status_of(*x), TxnStatus::InProgress { .. }),
            WaitFor::SharedLocks(k) => {
                let my_top = match self.status_of(waiter) {
                    TxnStatus::InProgress { top } => Some(top),
                    _ => None,
                };
                self.live_holders(k, my_top).is_empty()
            }
            WaitFor::Key(k) => {
                // A key's holder is the speculative INSERTION — a
                // version-word state, not a manager lock — so resolution is
                // the per-waiter signal count alone (abort_speculative
                // always signals; a holder transaction's end reaches the
                // waiter through the executor's abort_unresolved → signal
                // path).
                let mut signals = self.signals.lock().expect("signals lock");
                if let Some(count) = signals.get_mut(k) {
                    if *count > 0 {
                        *count -= 1;
                        if *count == 0 {
                            signals.remove(k);
                        }
                        return true;
                    }
                }
                false
            }
        }
    }
}

impl TxnClock for WorldCore {
    fn issue(&self) -> Hlc {
        // WP2 stand-in: a logical-only counter. Never zero; monotonic.
        let next = self.clock.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        Hlc(next)
    }
}

impl EpochSource for WorldCore {
    fn current(&self) -> Epoch {
        Epoch(self.epoch.load(std::sync::atomic::Ordering::Acquire))
    }
}

impl VisibilitySource for WorldCore {
    fn status(&self, xid: TxnId) -> TxnStatus {
        self.status_of(xid)
    }
}

impl RowLockTable for WorldCore {
    fn try_acquire(
        &self,
        key: &LockKey,
        holder: TxnId,
        mode: LockMode,
    ) -> Result<(), Vec<LockHolder>> {
        let my_top = match self.status_of(holder) {
            TxnStatus::InProgress { top } => Some(top),
            _ => None,
        };
        // Conflict scan and grant happen under ONE acquisition of the locks
        // lock: a check-then-push gap would let two exclusive acquirers both
        // see an empty conflict list (review finding 3).
        let mut locks = self.locks.lock().expect("locks lock");
        let conflicting: Vec<LockHolder> = locks
            .get(key)
            .map(|holders| {
                holders
                    .iter()
                    .copied()
                    .filter(|h| {
                        matches!(self.status_of(h.xid), TxnStatus::InProgress { top } if Some(top) != my_top)
                            && mode.conflicts_with(h.mode)
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !conflicting.is_empty() {
            return Err(conflicting);
        }
        locks
            .entry(key.clone())
            .or_default()
            .push(LockHolder { xid: holder, mode });
        Ok(())
    }

    fn conflicting(&self, key: &LockKey, me: TxnId, mode: LockMode) -> Vec<LockHolder> {
        let my_top = match self.status_of(me) {
            TxnStatus::InProgress { top } => Some(top),
            _ => None,
        };
        self.live_holders(key, my_top)
            .into_iter()
            .filter(|h| mode.conflicts_with(h.mode))
            .collect()
    }

    fn copy_locks(&self, from: &LockKey, to: &LockKey) {
        // Read the source holders and push into the target under ONE
        // acquisition of the locks lock: the gap in a check-then-act would
        // let an exclusive acquirer slip into the target between the two
        // (round-2 B-2).
        let mut locks = self.locks.lock().expect("locks lock");
        let live: Vec<LockHolder> = locks
            .get(from)
            .map(|holders| {
                holders
                    .iter()
                    .copied()
                    .filter(|h| {
                        matches!(self.status_of(h.xid), TxnStatus::InProgress { .. })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let target = locks.entry(to.clone()).or_default();
        for h in live {
            if !target.iter().any(|t| t.xid == h.xid && t.mode == h.mode) {
                target.push(h);
            }
        }
    }
}

impl WaitSource for WorldCore {
    fn wait<'a>(
        &'a self,
        _ctx: &'a cascade_types::OpCtx<'_>,
        waiter: TxnId,
        what: WaitFor,
        deadline: Option<Instant>,
    ) -> LocalBoxFuture<'a, Waited> {
        let what_for_wrapper = what.clone();
        let fut = Box::pin(std::future::poll_fn(move |cx| {
            // 1. Register (or refresh) FIRST — the lost-wakeup hole is a
            // check before registration: an event landing between the two
            // would never wake us. After the registration is in place, the
            // re-check below sees any event that already fired.
            let target = match &what {
                WaitFor::Txn(x) => match self.status_of(*x) {
                    TxnStatus::InProgress { top } if top != *x => {
                        WaitTarget::Sub(*x)
                    }
                    _ => WaitTarget::Top(*x),
                },
                WaitFor::SharedLocks(k) => WaitTarget::Key(k.clone()),
                WaitFor::Key(k) => WaitTarget::Key(k.clone()),
            };
            {
                let mut waits = self.waits.lock().expect("waits lock");
                let already = waits
                    .iter_mut()
                    .find(|e| e.waiter == waiter && e.target == target);
                match already {
                    Some(entry) => {
                        entry.waker = cx.waker().clone();
                        // Re-arm on refresh too: the previous future may have
                        // been dropped with its timer firing into the void.
                        if entry.timer_due != deadline {
                            if let Some(d) = deadline {
                                self.ensure_timer().schedule(TimerEntry {
                                    due: d,
                                    waker: cx.waker().clone(),
                                });
                            }
                            entry.timer_due = deadline;
                        }
                    }
                    None => {
                        waits.push(WaiterEntry {
                            waiter,
                            target,
                            waker: cx.waker().clone(),
                            timer_due: deadline,
                        });
                        // A bounded wait must be re-polled when its deadline
                        // passes — arm the timer for it.
                        if let Some(d) = deadline {
                            self.ensure_timer().schedule(TimerEntry {
                                due: d,
                                waker: cx.waker().clone(),
                            });
                        }
                    }
                }
            }
            // 2. Post-registration re-check: resolved, or past the bound.
            if self.resolved(waiter, &what) {
                drop_registration(self, waiter, &what);
                return std::task::Poll::Ready(Waited::Resolved);
            }
            if let Some(d) = deadline {
                if Instant::now() >= d {
                    drop_registration(self, waiter, &what);
                    return std::task::Poll::Ready(Waited::TimedOut);
                }
            }
            std::task::Poll::Pending
        }));
        // Dropping a parked wait future must forget its registration, or the
        // next wait by the same waiter on the same target would refresh a
        // dead entry and never arm its own deadline.
        Box::pin(WaitFuture { core: self, waiter, what: what_for_wrapper, fut })
    }

    fn signal(&self, key: &LockKey) {
        // The signal count is the number of waiters on the key NOW: each
        // gets one consumption at its re-poll.
        let waiters = self
            .waits
            .lock()
            .expect("waits lock")
            .iter()
            .filter(|e| matches!(&e.target, WaitTarget::Key(k) if k == key))
            .count();
        if waiters > 0 {
            *self.signals.lock().expect("signals lock").entry(key.clone()).or_insert(0) += waiters;
        }
        self.wake(|t| matches!(t, WaitTarget::Key(k) if k == key));
    }
}

impl WorldCore {
    /// The keys any of `mine` holds locks on (collected before release so
    /// Key waiters can be woken — review finding 1).
    fn keys_held_by(&self, mine: &[TxnId]) -> Vec<LockKey> {
        let locks = self.locks.lock().expect("locks lock");
        locks
            .iter()
            .filter(|(_, holders)| holders.iter().any(|h| mine.contains(&h.xid)))
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Ends a still-in-flight transaction: stamps the top `Aborted` (subs
    /// resolve through it), releases its locks, wakes its waiters, fires the
    /// end hook. No-op when the transaction already ended. This is what
    /// `abort` runs and what a dropped context's `Drop` runs, so no
    /// transaction can strand as an InProgress zombie (review finding 4).
    fn end_txn_inner(&self, top: TxnId) {
        if !matches!(self.status_of(top), TxnStatus::InProgress { top: t } if t == top) {
            return;
        }
        let subs = self.subs_of(top);
        let mut mine = subs.clone();
        mine.push(top);
        let keys = self.keys_held_by(&mine);
        self.release_locks_of(top, &subs);
        {
            let mut status = self.status.lock().expect("status lock");
            if let Some(entry) = status.get_mut(&top) {
                entry.state = TxnStateKind::Aborted;
            }
        }
        self.wake(|t| match t {
            WaitTarget::Top(t) => *t == top,
            WaitTarget::Sub(s) => subs.contains(s),
            WaitTarget::Key(k) => keys.contains(k),
        });
        let hook = self.on_end.lock().expect("on_end lock").clone();
        if let Some(f) = hook {
            f(top, false);
        }
    }

    /// The world's deadline timer, started lazily on the first bounded wait.
    fn ensure_timer(&self) -> &Arc<Timer> {
        self.timer
            .get_or_init(|| {
                let timer = Arc::new(Timer {
                    heap: Mutex::new(std::collections::BinaryHeap::new()),
                    cv: std::sync::Condvar::new(),
                });
                Timer::start(&timer);
                timer
            })
    }
}

/// The boxed wait future plus its cleanup: dropping a parked wait must
/// forget its registration (review finding 7), or a later wait by the same
/// waiter on the same target would refresh the dead entry and never arm its
/// own deadline.
struct WaitFuture<'a> {
    core: &'a WorldCore,
    waiter: TxnId,
    what: WaitFor,
    fut: std::pin::Pin<Box<dyn std::future::Future<Output = Waited> + 'a>>,
}

impl std::future::Future for WaitFuture<'_> {
    type Output = Waited;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Waited> {
        self.fut.as_mut().poll(cx)
    }
}

impl Drop for WaitFuture<'_> {
    fn drop(&mut self) {
        drop_registration(self.core, self.waiter, &self.what);
    }
}

fn drop_registration(core: &WorldCore, waiter: TxnId, what: &WaitFor) {
    let mut waits = core.waits.lock().expect("waits lock");
    waits.retain(|e| {
        !(e.waiter == waiter
            && match (&e.target, what) {
                // Compare WHICH txn: a waiter parked on two different
                // targets must lose only the one it dropped (round-2 B-1).
                (WaitTarget::Top(t), WaitFor::Txn(x)) => *t == *x,
                (WaitTarget::Sub(s), WaitFor::Txn(x)) => *s == *x,
                (WaitTarget::Key(k), WaitFor::SharedLocks(kk)) | (WaitTarget::Key(k), WaitFor::Key(kk)) => k == kk,
                _ => false,
            })
    });
}

impl WorldHandle for WorldCore {
    fn status_of(&self, xid: TxnId) -> TxnStatus {
        WorldCore::status_of(self, xid)
    }
    fn end_txn(&self, top: TxnId) {
        self.end_txn_inner(top)
    }
    fn scope(&self) -> ScopeId {
        self.scope
    }
    fn closed_ts(&self) -> Hlc {
        Hlc(self.closed.load(std::sync::atomic::Ordering::Acquire))
    }
    fn horizon_peek(&self) -> TxnId {
        TxnId(self.next_xid.load(std::sync::atomic::Ordering::Relaxed))
    }
    fn begin_top(&self) -> TxnId {
        let xid = self.alloc();
        self.status.lock().expect("status lock").insert(
            xid,
            StatusEntry { top: None, aborted: false, state: TxnStateKind::InProgress },
        );
        xid
    }
    fn alloc_sub(&self, top: TxnId) -> TxnId {
        let xid = self.alloc();
        self.status.lock().expect("status lock").insert(
            xid,
            StatusEntry { top: Some(top), aborted: false, state: TxnStateKind::InProgress },
        );
        xid
    }
    fn current_epoch(&self) -> Epoch {
        self.current()
    }
    fn wait_bound(&self) -> Option<std::time::Duration> {
        *self.wait_bound.lock().expect("wait bound lock")
    }
}

/// One per database; shared by every session (D1). Clone-free: hand out
/// `Arc<SharedWorld>`.
pub struct SharedWorld {
    pub(crate) core: Arc<WorldCore>,
}

impl SharedWorld {
    /// A fresh world for `scope` (the database's writing scope).
    pub fn new(scope: ScopeId) -> Arc<Self> {
        Arc::new(SharedWorld {
            core: Arc::new(WorldCore::new(scope)),
        })
    }

    /// Begins a transaction on the calling core. The returned context is
    /// `!Send` and lives on this core for the transaction's life.
    ///
    /// `status` and `waits` are injectable so the scripted world can layer
    /// overrides and fault injection over the same core; the plain world
    /// passes its own core for both.
    pub(crate) fn begin_with(
        self: &Arc<Self>,
        iso: Isolation,
        status: Arc<dyn VisibilitySource>,
        waits: Arc<dyn WaitSource>,
    ) -> TxnCtx {
        let services = TxnServices {
            clock: Arc::clone(&self.core) as Arc<dyn TxnClock>,
            status,
            waits,
            epochs: Arc::clone(&self.core) as Arc<dyn EpochSource>,
            locks: Arc::clone(&self.core) as Arc<dyn RowLockTable>,
        };
        TxnCtx::new(Box::new(TxnState {
            services,
            world: Arc::clone(&self.core) as Arc<dyn WorldHandle>,
            iso,
            epoch_at_begin: self.core.current(),
            top: Cell::new(None),
            begin_ts: Cell::new(None),
            stmt_horizon: Cell::new(None),
            serial: Cell::new(0),
            next_spec: Cell::new(1),
            stmt: None,
            specs: Vec::new(),
            flags: Rc::new(SharedFlags {
                poisoned: Cell::new(None),
                failed: Cell::new(false),
            }),
        }))
    }

    /// Begins a transaction on the calling core. The returned context is
    /// `!Send` and lives on this core for the transaction's life.
    pub fn begin(self: &Arc<Self>, iso: Isolation) -> TxnCtx {
        self.begin_with(
            iso,
            Arc::clone(&self.core) as Arc<dyn VisibilitySource>,
            Arc::clone(&self.core) as Arc<dyn WaitSource>,
        )
    }

    /// Commits: stamps the top's entry `Committed { ts }` (sub-ids resolve
    /// through it — W6's one-entry commit), releases the transaction's locks,
    /// wakes its waiters, advances the closed timestamp past the commit's
    /// publication, and fires the end-of-transaction hook.
    pub async fn commit(self: &Arc<Self>, txn: TxnCtx) -> Result<Hlc, WorldError> {
        if txn.state.flags.poisoned.get().is_some() {
            return Err(WorldError::Poisoned);
        }
        if txn.state.flags.failed.get() {
            return Err(WorldError::Failed);
        }
        if self.core.current() != txn.state.epoch_at_begin {
            return Err(WorldError::Fenced);
        }
        let Some(top) = txn.state.top.get() else {
            // A read-only transaction: nothing is published, so the closed
            // timestamp must not move (W6 — a lift here could pass an
            // unpublished writer's ts).
            let ts = self.core.issue();
            return Ok(ts);
        };
        let subs = self.core.subs_of(top);
        let mut mine = subs.clone();
        mine.push(top);
        let keys = self.core.keys_held_by(&mine);
        self.core.release_locks_of(top, &subs);
        let ts = {
            // The commit ts is issued under the status lock at flip time, so
            // ts order == publication order and the closed timestamp can
            // never pass an issued-but-unpublished ts (W6, review finding
            // 5). The flip and the closed lift are one atomic step.
            let mut status = self.core.status.lock().expect("status lock");
            // Re-check the epoch inside the critical section (round-2 B-5):
            // a bump landing after the outer check must not publish a
            // fenced transaction's commit.
            if self.core.current() != txn.state.epoch_at_begin {
                return Err(WorldError::Fenced);
            }
            let entry = match status.get_mut(&top) {
                Some(e) if e.top.is_none() => e,
                _ => return Err(WorldError::AlreadyEnded),
            };
            if !matches!(entry.state, TxnStateKind::InProgress) {
                return Err(WorldError::AlreadyEnded);
            }
            let ts = self.core.issue();
            entry.state = TxnStateKind::Committed(ts);
            self.core
                .closed
                .fetch_max(ts.0, std::sync::atomic::Ordering::AcqRel);
            ts
        };
        self.core.wake(|t| match t {
            WaitTarget::Top(t) => *t == top,
            WaitTarget::Sub(s) => subs.contains(s),
            WaitTarget::Key(k) => keys.contains(k),
        });
        let hook = self.core.on_end.lock().expect("on_end lock").clone();
        if let Some(f) = hook {
            f(top, true);
        }
        Ok(ts)
    }

    /// Aborts: stamps the top `Aborted` (subs resolve through it), releases
    /// locks, wakes waiters, fires the end hook.
    pub fn abort(self: &Arc<Self>, txn: TxnCtx) {
        if let Some(top) = txn.state.top.get() {
            self.core.end_txn_inner(top);
        }
    }

    /// Opens a savepoint: sub-ids allocated from here on are aborted by
    /// [`rollback_to`](Self::rollback_to).
    pub fn savepoint(&self, _txn: &TxnCtx) -> Savepoint {
        Savepoint { mark: self.core.horizon_peek() }
    }

    /// Rolls back to `sp`: every sub-id of this transaction at or above the
    /// mark is aborted (its words read as aborted on every engine; its locks
    /// drop; its waiters wake), and a failed-statement mark clears (the
    /// transaction is usable again).
    pub fn rollback_to(self: &Arc<Self>, txn: &mut TxnCtx, sp: Savepoint) {
        let Some(top) = txn.state.top.get() else {
            txn.clear_failed();
            return;
        };
        let mut rolled: Vec<TxnId> = Vec::new();
        {
            let mut status = self.core.status.lock().expect("status lock");
            for (xid, entry) in status.iter_mut() {
                if entry.top == Some(top) && *xid >= sp.mark && !entry.aborted {
                    entry.aborted = true;
                    rolled.push(*xid);
                }
            }
        }
        let rolled_keys = self.core.keys_held_by(&rolled);
        self.core.release_locks_of(top, &rolled);
        self.core.wake(|t| match t {
            WaitTarget::Sub(s) => rolled.contains(s),
            WaitTarget::Key(k) => rolled_keys.contains(k),
            _ => false,
        });
        // If the current statement's sub was rolled back, clear the slot:
        // further writes in this statement must allocate a fresh id, not
        // stamp one whose status is already Aborted (round-2 B-3 — silent
        // write loss).
        if let Some(stmt) = txn.state.stmt.as_mut() {
            if let Some(sub) = stmt.sub {
                if rolled.contains(&sub) {
                    stmt.sub = None;
                }
            }
        }
        txn.clear_failed();
    }

    /// Registers the end-of-transaction observer (the catalog's publish/
    /// discard rides this in the engine's commit path — sql-mvp-design §12.2).
    pub fn register_on_end(&self, f: Box<dyn Fn(TxnId, bool) + Send + Sync>) {
        *self.core.on_end.lock().expect("on_end lock") = Some(Arc::new(f));
    }

    /// The current closed timestamp.
    pub fn closed_ts(&self) -> Hlc {
        self.core.closed_ts()
    }

    /// Test hook: pins the closed timestamp.
    pub fn set_closed_ts(&self, ts: Hlc) {
        self.core
            .closed
            .store(ts.0, std::sync::atomic::Ordering::Release);
    }

    /// Test hook: bumps the ownership epoch, fencing every live context.
    pub fn bump_epoch(&self) {
        self.core
            .epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Test hook: bounds every later wait.
    pub fn set_wait_bound(&self, d: Option<std::time::Duration>) {
        *self.core.wait_bound.lock().expect("wait bound lock") = d;
    }

    /// The current ownership epoch.
    pub fn epoch(&self) -> Epoch {
        self.core.current()
    }

    /// This transaction's committed timestamp, once [`commit`](Self::commit)
    /// returned `Ok` — a convenience for tests and the engine's commit path.
    pub fn status_of(&self, xid: TxnId) -> TxnStatus {
        self.core.status_of(xid)
    }

    /// The scope this world serves.
    pub fn scope(&self) -> ScopeId {
        self.core.scope
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::StampPos;
    use crate::ctx::Poison;
    use crate::snapshot::{RowVisibility, Visibility};
    use cascade_types::{DatabaseId, OpCtx, VersionWord};
    use futures_lite::future::{block_on, poll_once};

    fn world() -> Arc<SharedWorld> {
        SharedWorld::new(ScopeId(1))
    }

    /// Begins a statement on `txn`, leasing nothing (schema version 0).
    async fn begin_stmt(txn: &mut TxnCtx) {
        txn.begin_statement().await.expect("begin statement");
    }

    // TX-2.1 — commit visibility: a second txn sees the first's words as
    // Committed after the commit, per its new statement snapshot.
    #[test]
    fn tx2_1_commit_visible_to_later_snapshot() {
        let w = world();
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let sub = a.write_xid();
        let ts = block_on(w.commit(a)).expect("commit");

        let mut b = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut b));
        let snap = b.stmt().snapshot;
        assert_eq!(
            snap.visible(VersionWord::uncommitted(sub), w.core.as_ref()),
            Visibility::Visible,
            "committed at {ts:?} below the new statement's read_ts"
        );
        // And the old snapshot (taken before the commit) sees the newer ts.
        w.set_closed_ts(Hlc(1));
        let mut c = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut c));
        let old = c.stmt().snapshot;
        w.set_closed_ts(Hlc(u64::MAX >> 1));
        assert_eq!(
            old.visible(VersionWord::uncommitted(sub), w.core.as_ref()),
            Visibility::CommittedAfterSnapshot { commit_ts: ts },
            "a snapshot from before the commit sees the commit as newer"
        );
        w.abort(c);
        w.abort(b);
    }

    // TX-2.2 — cross-session conflict detection: B's snapshot sees A's
    // in-flight word as InProgress{holder}, then CommittedAfterSnapshot, then
    // Live after a fresh statement (Read Committed re-snapshot).
    #[test]
    fn tx2_2_cross_session_conflict_then_resnapshot() {
        let w = world();
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let a_sub = a.write_xid();
        let a_top = a.xid().expect("wrote");

        let mut b = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut b));
        let stale = b.stmt().snapshot;
        assert_eq!(
            stale.row_visible(VersionWord::uncommitted(a_sub), None, w.core.as_ref()),
            RowVisibility::NotBornYet,
            "another transaction's in-flight write is not born for B"
        );
        assert_eq!(
            stale.visible(VersionWord::uncommitted(a_sub), w.core.as_ref()),
            Visibility::InProgress { holder: a_top },
            "the holder reported is the top-level id"
        );

        let ts = block_on(w.commit(a)).expect("commit");
        assert_eq!(
            stale.visible(VersionWord::uncommitted(a_sub), w.core.as_ref()),
            Visibility::CommittedAfterSnapshot { commit_ts: ts },
            "after the commit, B's stale snapshot sees CommittedAfterSnapshot"
        );
        block_on(begin_stmt(&mut b));
        assert_eq!(
            b.stmt().snapshot.row_visible(VersionWord::uncommitted(a_sub), None, w.core.as_ref()),
            RowVisibility::Live,
            "Read Committed: B's new statement sees A's committed row as live"
        );
        w.abort(b);
    }

    // TX-2.3 — wait/wake: B waits on A; A's commit resolves the wait.
    #[test]
    fn tx2_3_wait_wakes_on_commit() {
        let w = world();
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let a_sub = a.write_xid();

        let mut b = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut b));
        let b_sub = b.write_xid();

        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(
            cascade_types::TenantContext::for_database(DatabaseId(1)),
            &span,
        );
        let mut fut = w.core.wait(&ctx, b_sub, WaitFor::Txn(a_sub), None);
        assert!(block_on(poll_once(&mut fut)).is_none(), "no wake yet");

        block_on(w.commit(a)).expect("commit");
        // poll_once after the event: some executors see it via waker; the
        // future's resolved check makes it Ready on the next poll either way.
        assert_eq!(
            block_on(poll_once(&mut fut)),
            Some(Waited::Resolved),
            "the commit resolves the waiter"
        );
        w.abort(b);
    }

    // TX-2.4 — the wait bound expires into TimedOut.
    #[test]
    fn tx2_4_wait_bound_times_out() {
        let w = world();
        w.set_wait_bound(Some(std::time::Duration::from_millis(30)));
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let a_sub = a.write_xid();

        let mut b = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut b));
        let b_sub = b.write_xid();

        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(
            cascade_types::TenantContext::for_database(DatabaseId(1)),
            &span,
        );
        let deadline = txn_wait_deadline(&b);
        let started = std::time::Instant::now();
        assert_eq!(
            block_on(w.core.wait(&ctx, b_sub, WaitFor::Txn(a_sub), deadline)),
            Waited::TimedOut,
            "the bound expires with nothing resolving it"
        );
        assert!(started.elapsed() >= std::time::Duration::from_millis(20));
        w.abort(b);
        w.abort(a);
    }

    fn txn_wait_deadline(txn: &TxnCtx) -> Option<Instant> {
        txn.wait_deadline()
    }

    // TX-2.5 — abort wakes waiters too; the row reads Live again.
    #[test]
    fn tx2_5_abort_wakes_and_word_reads_live() {
        let w = world();
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let a_sub = a.write_xid();

        let mut b = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut b));
        let b_sub = b.write_xid();

        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(
            cascade_types::TenantContext::for_database(DatabaseId(1)),
            &span,
        );
        let mut fut = w.core.wait(&ctx, b_sub, WaitFor::Txn(a_sub), None);
        assert!(block_on(poll_once(&mut fut)).is_none());

        w.abort(a);
        assert_eq!(
            block_on(poll_once(&mut fut)),
            Some(Waited::Resolved),
            "abort resolves the waiter"
        );
        assert_eq!(
            b.stmt().snapshot.visible(VersionWord::uncommitted(a_sub), w.core.as_ref()),
            Visibility::Aborted,
            "an aborted creator is not born: the row reads as if never written"
        );
        w.abort(b);
    }

    // TX-2.20 (round-2 B-3) — a rollback that aborts the CURRENT statement's
    // sub must reset the statement's cached slot: later writes in that still-
    // open statement stamp a fresh id, never the aborted one (silent write
    // loss without this).
    #[test]
    fn tx2_20_rollback_to_resets_statement_sub() {
        let w = world();
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let s1 = a.write_xid(); // statement 1's sub
        let sp = w.savepoint(&a);

        // Statement 2 (same transaction) writes under a new sub.
        block_on(begin_stmt(&mut a));
        let s2 = a.write_xid();
        assert_ne!(s2, s1, "each statement stamps its own sub");

        // Roll back past statement 2's sub — the statement itself is still
        // open (the executor may roll back mid-statement via savepoints).
        w.rollback_to(&mut a, sp);
        assert_eq!(w.status_of(s2), TxnStatus::Aborted);

        // The still-open statement writes again: it must NOT reuse the
        // aborted s2 (its words would read aborted and silently vanish).
        let s3 = a.write_xid();
        assert_ne!(s3, s2, "the aborted sub must not be reused by its statement");
        assert_eq!(
            w.status_of(s3),
            TxnStatus::InProgress { top: a.xid().expect("wrote") }
        );

        // And the transaction commits cleanly with the fresh stamps.
        block_on(w.commit(a)).expect("commit after mid-statement rollback");
        assert!(matches!(w.status_of(s3), TxnStatus::Committed { .. }));
        assert_eq!(w.status_of(s2), TxnStatus::Aborted, "s2 stays aborted");
    }

    // TX-2.6 — savepoint/rollback_to aborts exactly the later sub-ids.
    #[test]
    fn tx2_6_rollback_to_savepoint_aborts_later_subs() {
        let w = world();
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let sub1 = a.write_xid();
        let sp = w.savepoint(&a);
        block_on(begin_stmt(&mut a));
        let sub2 = a.write_xid();
        assert!(sub2 > sub1, "subs allocate monotonically");

        w.rollback_to(&mut a, sp);
        assert_eq!(w.status_of(sub2), TxnStatus::Aborted, "rolled-back sub reads aborted");
        assert_eq!(
            w.status_of(sub1),
            TxnStatus::InProgress { top: a.xid().expect("wrote") },
            "the earlier sub survives"
        );

        // A later statement of A still works, and its stamps are unaffected
        // by the aborted sub's visibility.
        block_on(begin_stmt(&mut a));
        let sub3 = a.write_xid();
        assert!(sub3 > sub2);
        assert_eq!(w.status_of(sub3), TxnStatus::InProgress { top: a.xid().unwrap() });
        w.abort(a);
    }

    // TX-2.7 — row-lock laws: refuse on live conflict, exclude self, filter
    // ended holders, copy to the new key.
    #[test]
    fn tx2_7_lock_table_laws() {
        let w = world();
        let key = LockKey { space: 7, key: vec![1, 2, 3] };

        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let a_sub = a.write_xid();
        let mut b = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut b));
        let b_sub = b.write_xid();

        // A takes Share; B's Share is compatible, B's Update is not.
        assert!(w.core.try_acquire(&key, a_sub, LockMode::Share).is_ok());
        assert!(w.core.try_acquire(&key, b_sub, LockMode::Share).is_ok());
        let refused = w.core.try_acquire(&key, b_sub, LockMode::Update);
        assert!(refused.is_err(), "Update conflicts with Share");

        // conflicting() excludes the asking transaction's own holders.
        let conflicts = w.core.conflicting(&key, b_sub, LockMode::Update);
        assert!(conflicts.iter().all(|h| h.xid != b_sub));

        // copy_locks carries A's lock to the new key.
        let new_key = LockKey { space: 7, key: vec![1, 2, 4] };
        w.core.copy_locks(&key, &new_key);
        assert!(!w.core.live_holders(&new_key, None).is_empty());

        // An ended holder is never reported and no longer blocks; B's own
        // holders (including the copied ones) legitimately remain.
        block_on(w.commit(a)).expect("commit");
        assert!(
            w.core.live_holders(&key, None).iter().all(|h| h.xid != a_sub),
            "committed holders drop"
        );
        assert!(
            w.core.live_holders(&new_key, None).iter().all(|h| h.xid != a_sub),
            "committed holders drop from copied keys too"
        );
        assert!(w.core.try_acquire(&key, b_sub, LockMode::Update).is_ok());
        w.abort(b);
    }

    // TX-2.8 — publication before the closed timestamp (W6): after commit
    // returns, closed_ts >= commit ts.
    #[test]
    fn tx2_8_publish_before_closed() {
        let w = world();
        w.set_closed_ts(Hlc(100));
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let _ = a.write_xid();
        let ts = block_on(w.commit(a)).expect("commit");
        assert!(
            w.closed_ts() >= ts,
            "closed ts must not lag a published commit"
        );
    }

    // TX-2.9 — two threads share one world; every transaction commits.
    #[test]
    fn tx2_9_concurrent_transactions_all_commit() {
        let w = world();
        let handles: Vec<_> = (0..2)
            .map(|t| {
                let w = Arc::clone(&w);
                std::thread::spawn(move || {
                    for i in 0..50u64 {
                        let mut a = w.begin(Isolation::ReadCommitted);
                        block_on(begin_stmt(&mut a));
                        let sub = a.write_xid();
                        a.record_stamp(StampPos::engine_new());
                        let _ = i;
                        block_on(w.commit(a)).expect("commit");
                        assert!(matches!(
                            w.status_of(sub),
                            TxnStatus::Committed { .. }
                        ));
                        let _ = t;
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("thread");
        }
    }

    // Commit refuses a failed transaction (D-14) and a poisoned one (C5).
    #[test]
    fn tx2_10_commit_refuses_failed_and_poisoned() {
        let w = world();
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let _ = a.write_xid();
        a.mark_failed();
        assert_eq!(block_on(w.commit(a)), Err(WorldError::Failed));

        let mut b = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut b));
        let _ = b.write_xid();
        b.poison(Poison::Io);
        assert_eq!(block_on(w.commit(b)), Err(WorldError::Poisoned));
    }

    // An epoch bump fences live contexts (check_live -> Fenced) and refuses
    // their commit.
    #[test]
    fn tx2_11_epoch_bump_fences() {
        let w = world();
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        w.bump_epoch();
        assert!(matches!(
            a.check_live(),
            Err(crate::ctx::Liveness::Fenced { .. })
        ));
        assert_eq!(block_on(w.commit(a)), Err(WorldError::Fenced));
    }

    // Read Committed re-snapshots per statement; Repeatable Read pins the
    // transaction's first snapshot.
    #[test]
    fn tx2_12_isolation_snapshot_law() {
        let w = world();
        w.set_closed_ts(Hlc(10));
        let mut rc = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut rc));
        assert_eq!(rc.stmt().snapshot.read_ts, Hlc(10), "RC first statement");
        w.set_closed_ts(Hlc(20));
        block_on(begin_stmt(&mut rc));
        assert_eq!(rc.stmt().snapshot.read_ts, Hlc(20), "RC: fresh per statement");
        w.abort(rc);

        let mut rr = w.begin(Isolation::RepeatableRead);
        block_on(begin_stmt(&mut rr));
        assert_eq!(rr.stmt().snapshot.read_ts, Hlc(20), "RR: first statement pins");
        w.set_closed_ts(Hlc(30));
        block_on(begin_stmt(&mut rr));
        assert_eq!(rr.stmt().snapshot.read_ts, Hlc(20), "RR: still pinned");
        w.abort(rr);
    }

    // Unresolved spec tokens come back from end_statement; resolved ones do
    // not (access-api C6, R-E1's contract).
    #[test]
    fn tx2_13_end_statement_reports_unresolved_specs() {
        let w = world();
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let s1 = a.register_spec(42);
        let s2 = a.register_spec(43);
        a.resolve_spec(43, s2);
        let unresolved = a.end_statement();
        assert_eq!(unresolved, vec![(42, s1)]);
    }

    // TX-2.14 (review finding 1) — a holder's commit wakes SharedLocks/Key
    // waiters on the keys it held, not just Txn waiters.
    #[test]
    fn tx2_14_commit_wakes_key_waiters() {
        let w = world();
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let a_sub = a.write_xid();
        let key = LockKey { space: 9, key: vec![7] };
        assert!(w.core.try_acquire(&key, a_sub, LockMode::Share).is_ok());

        let mut b = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut b));
        let b_sub = b.write_xid();
        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(
            cascade_types::TenantContext::for_database(DatabaseId(1)),
            &span,
        );
        let mut fut = w.core.wait(&ctx, b_sub, WaitFor::SharedLocks(key.clone()), None);
        assert!(block_on(poll_once(&mut fut)).is_none(), "parked while A holds");

        block_on(w.commit(a)).expect("commit");
        assert_eq!(
            block_on(poll_once(&mut fut)),
            Some(Waited::Resolved),
            "the holder's commit must wake SharedLocks waiters"
        );
        w.abort(b);
    }

    // TX-2.15 (review finding 3) — concurrent exclusive acquires of one key:
    // exactly one wins, every iteration.
    #[test]
    fn tx2_15_try_acquire_has_no_grant_race() {
        let w = world();
        let key = LockKey { space: 11, key: vec![1] };
        let mut winners = 0;
        for _ in 0..20u32 {
            let mut a = w.begin(Isolation::ReadCommitted);
            block_on(begin_stmt(&mut a));
            let a_sub = a.write_xid();
            let mut b = w.begin(Isolation::ReadCommitted);
            block_on(begin_stmt(&mut b));
            let b_sub = b.write_xid();

            let w1 = Arc::clone(&w);
            let k1 = key.clone();
            let t1 = std::thread::spawn(move || {
                w1.core.try_acquire(&k1, a_sub, LockMode::Update).is_ok()
            });
            let w2 = Arc::clone(&w);
            let k2 = key.clone();
            let t2 = std::thread::spawn(move || {
                w2.core.try_acquire(&k2, b_sub, LockMode::Update).is_ok()
            });
            let (r1, r2) = (t1.join().expect("t1"), t2.join().expect("t2"));
            assert!(
                !(r1 && r2),
                "two exclusive holders on one key — the TOCTOU came back"
            );
            if r1 {
                winners += 1;
            }
            if r2 {
                winners += 1;
            }
            w.abort(a);
            w.abort(b);
        }
        assert!(winners >= 20, "each round must have a winner");
    }

    // TX-2.16 (review finding 4) — a refused commit leaves no zombie: the
    // top reads Aborted, its locks are released, waiters can proceed.
    #[test]
    fn tx2_16_refused_commit_ends_the_transaction() {
        let w = world();
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let a_sub = a.write_xid();
        let a_top = a.xid().expect("wrote");
        let key = LockKey { space: 12, key: vec![3] };
        assert!(w.core.try_acquire(&key, a_sub, LockMode::Share).is_ok());

        a.mark_failed();
        assert_eq!(block_on(w.commit(a)), Err(WorldError::Failed));
        // The context was consumed; its Drop must have ended the txn.
        assert_eq!(w.status_of(a_top), TxnStatus::Aborted, "no zombie");
        assert!(
            w.core.live_holders(&key, None).is_empty(),
            "the zombie's locks must be released"
        );

        // A fresh transaction can take the lock the zombie held.
        let mut b = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut b));
        let b_sub = b.write_xid();
        assert!(w.core.try_acquire(&key, b_sub, LockMode::Update).is_ok());
        w.abort(b);
    }

    // TX-2.17 (review finding 5) — W6: a snapshot taken between two commits
    // classifies the later commit's words the same way for its whole life.
    #[test]
    fn tx2_17_snapshot_never_flips_within_its_life() {
        let w = world();
        let mut w1 = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut w1));
        let w1_sub = w1.write_xid();
        let w1_top = w1.xid().expect("wrote");

        let mut w2 = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut w2));
        let _w2_sub = w2.write_xid();

        // W2 commits first; a snapshot lands between the two commits.
        block_on(w.commit(w2)).expect("commit w2");
        let mid = {
            let mut r = w.begin(Isolation::ReadCommitted);
            block_on(begin_stmt(&mut r));
            let snap = r.stmt().snapshot;
            w.abort(r);
            snap
        };
        assert_eq!(
            mid.visible(VersionWord::uncommitted(w1_sub), w.core.as_ref()),
            Visibility::InProgress { holder: w1_top },
            "w1 is still in flight for the mid snapshot (holder = top id)"
        );
        let ts1 = block_on(w.commit(w1)).expect("commit w1");
        // The same mid snapshot must NOT flip its verdict after w1's commit:
        // w1's ts is above its read_ts, so the word reads
        // CommittedAfterSnapshot, never Visible — classification stable for
        // the snapshot's whole life (W6).
        assert_eq!(
            mid.visible(VersionWord::uncommitted(w1_sub), w.core.as_ref()),
            Visibility::CommittedAfterSnapshot { commit_ts: ts1 },
            "classification stable for the snapshot's whole life"
        );
        // ...and the closed ts tracks published commits, not issued ones.
        assert!(w.closed_ts() >= mid.read_ts);
        assert!(w.closed_ts() >= ts1);
    }

    // TX-2.18 (review finding 6) — fresh_snapshot keeps the statement's
    // horizon: a re-check never sees the statement's own writes.
    #[test]
    fn tx2_18_fresh_snapshot_keeps_statement_horizon() {
        let w = world();
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let sub = a.write_xid(); // this statement's own write, at/above horizon
        let fresh1 = block_on(a.fresh_snapshot()).expect("fresh snapshot");
        let horizon = fresh1.own.expect("own view after a write").horizon;
        let fresh2 = block_on(a.fresh_snapshot()).expect("fresh snapshot");
        assert_eq!(
            fresh2.own.expect("own view").horizon,
            horizon,
            "the re-check must reuse the statement's horizon, not re-peek"
        );
        assert_eq!(
            fresh2.visible(VersionWord::uncommitted(sub), w.core.as_ref()),
            Visibility::InProgress { holder: a.xid().unwrap() },
            "the statement must not see its own write in the re-check"
        );
        w.abort(a);
    }

    // TX-2.19 (review finding 7) — a dropped parked future must not poison
    // the next bounded wait's deadline.
    #[test]
    fn tx2_19_dropped_wait_does_not_disable_the_next_bound() {
        let w = world();
        let mut a = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut a));
        let a_sub = a.write_xid();
        let mut b = w.begin(Isolation::ReadCommitted);
        block_on(begin_stmt(&mut b));
        let b_sub = b.write_xid();

        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(
            cascade_types::TenantContext::for_database(DatabaseId(1)),
            &span,
        );
        let bound = std::time::Duration::from_millis(60);
        // Future 1 parks, then is dropped mid-wait.
        let fut1 = w.core.wait(&ctx, b_sub, WaitFor::Txn(a_sub), Some(Instant::now() + bound));
        let mut fut1 = fut1;
        assert!(block_on(poll_once(&mut fut1)).is_none());
        drop(fut1);
        // Future 2 waits on the same target with the same bound: it must
        // time out on its own schedule, not hang forever.
        let started = Instant::now();
        assert_eq!(
            block_on(w.core.wait(&ctx, b_sub, WaitFor::Txn(a_sub), Some(Instant::now() + bound))),
            Waited::TimedOut,
            "the second wait's own bound must fire"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        w.abort(b);
        w.abort(a);
    }
}

