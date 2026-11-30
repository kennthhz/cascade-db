//! Background ingest and the background materializer (storage-layer-design.md
//! §6.1–§6.3, §6.6; the design of record is
//! `AI/background-ingest-materializer-design.md`).
//!
//! Two tasks, started by [`PageStore::start`] on the calling core:
//!
//! - **The scheduler** (§6.2): one task that owns every scope's
//!   [`LogSubscription`] in TASK-LOCAL state — `Box<dyn LogSubscription>`
//!   is `!Send` and its `next()` future borrows it, so it cannot live in
//!   the store's `Send + Sync` state (D2). Each scope has at most one
//!   in-flight STEP (wait for a chunk, take the ingest gate, ingest it);
//!   steps are polled only when their own waker fires, from a FIFO ready
//!   queue (D4) — an idle scope costs one registered waker in the log
//!   store and no polls at all (C8). One chunk is the quantum; a
//!   per-wake budget makes the task yield to its core.
//! - **The materializer** (§6.3): one task that turns pending chains
//!   into doublewrite batches through the same `flush` the housekeeper
//!   and the tests call — one batch per tick, then a re-check; urgent
//!   scopes first (a paused scope never waits behind more than one
//!   batch), then soft-full scopes, then chains oldest-first, then
//!   advance-only manifest moves at their own cadence.
//!
//! The chain bound (§7): with the tasks running, ingest PAUSES at the
//! bound — the ingester stops at a record boundary, marks the scope
//! urgent, and waits for the materializer's drain epoch; without the
//! tasks, it inline-flushes as it always did (D1's fallback: every suite
//! that never calls `start` runs unchanged).
//!
//! The gate order is unchanged (C4): steps and readers take only the
//! ingest gate; the materializer takes the flush gate (inside `flush`)
//! and, inside the batch, the home gate — never an ingest gate, so a
//! reader or step holding an ingest gate can never wait on the
//! materializer while the materializer waits on it. Both tasks hold the
//! store WEAKLY and never a strong handle while parked (§8.2); the
//! store's `Drop` wakes them, because an idle task has no timer that
//! would otherwise notice (C8). Errors never end a task (§8.3): a dead
//! task would strand every future waiter on every scope.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use cascade_rt_api::Rt;
use cascade_storage_api::log_source::LogSubscription;
use cascade_storage_api::{BlockDevice, OpCtx, StoreError, TenantContext};
use cascade_types::{DatabaseId, ScopeId};

use crate::{lock, PageStore, Progress, RedoPlan};

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// The background tasks' tunables (§11), separate from [`crate::Config`]
/// so that `open`'s signature and every store that never starts the
/// tasks stay unchanged. The defaults are starting values, to be tuned
/// by benchmark.
#[derive(Debug, Clone, PartialEq)]
pub struct BgConfig {
    /// The scheduler yields to its core after this many completed steps.
    pub sched_budget_steps: usize,
    /// ...or after this much time, measured with `Rt::now`.
    pub sched_budget_time: Duration,
    /// While any scope has chains, a materializer tick at least this
    /// often bounds how long a lightly written page waits to reach disk
    /// (§6.1 item 3) — and with it, how far retention lags.
    pub materialize_interval: Duration,
    /// Advance-only manifest moves at most this often (§6.1 item 4):
    /// every closed-timestamp heartbeat on an otherwise idle scope must
    /// not cost a manifest write and two syncs.
    pub advance_interval: Duration,
    /// ...unless a scope's lag exceeds this many bytes, which advances
    /// sooner.
    pub advance_lag_bytes: u64,
    /// A scope whose chains reach this fraction of either bound wakes the
    /// materializer (§6.1 item 2): in steady state the pause is never hit.
    pub soft_fraction: f32,
    /// Ingest resumes at or below this fraction of both bounds (§7.2's
    /// hysteresis — without the gap, ingest and the materializer would
    /// alternate one record at a time).
    pub resume_fraction: f32,
    /// A transient error's first retry delay (§4.4's backoff).
    pub retry_min: Duration,
    /// The backoff's ceiling.
    pub retry_max: Duration,
}

impl Default for BgConfig {
    fn default() -> Self {
        BgConfig {
            sched_budget_steps: 16,
            sched_budget_time: Duration::from_micros(500),
            materialize_interval: Duration::from_millis(20),
            advance_interval: Duration::from_secs(1),
            advance_lag_bytes: 64 * 1024 * 1024,
            soft_fraction: 0.5,
            resume_fraction: 0.75,
            retry_min: Duration::from_millis(10),
            retry_max: Duration::from_secs(1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BgConfigError {
    /// `soft_fraction` must be in `(0, resume_fraction]`, `resume_fraction`
    /// in `[soft_fraction, 1)`.
    Fractions,
    /// The backoff must start above zero and never exceed its ceiling.
    Backoff,
    /// A step budget of zero would never run a step.
    Budget,
}

impl BgConfigError {
    pub(crate) fn message(self) -> &'static str {
        match self {
            BgConfigError::Fractions => {
                "page store bg config: need 0 < soft_fraction <= resume_fraction < 1"
            }
            BgConfigError::Backoff => {
                "page store bg config: retry_min must be above zero and at most retry_max"
            }
            BgConfigError::Budget => {
                "page store bg config: sched_budget_steps must be at least 1"
            }
        }
    }
}

impl BgConfig {
    /// Checks the values `start` depends on.
    pub fn validate(&self) -> Result<(), BgConfigError> {
        if !(0.0 < self.soft_fraction
            && self.soft_fraction <= self.resume_fraction
            && self.resume_fraction < 1.0)
        {
            return Err(BgConfigError::Fractions);
        }
        if self.retry_min.is_zero() || self.retry_min > self.retry_max {
            return Err(BgConfigError::Backoff);
        }
        if self.sched_budget_steps == 0 {
            return Err(BgConfigError::Budget);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Stats
// ---------------------------------------------------------------------------

/// Store-wide background counters (§10, FR-8): plain atomics updated by
/// the tasks, read by tests after pumping the rig — no polling inside
/// the tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BgStats {
    pub scheduler_running: bool,
    pub materializer_running: bool,
    /// Park exits of the scheduler task.
    pub scheduler_wakes: u64,
    /// Steps started (one owns one chunk).
    pub steps: u64,
    /// Polls of step futures — what the idle-cost law counts (§4.2).
    pub step_polls: u64,
    /// Materializer batches that wrote pages.
    pub batches: u64,
    /// Advance-only manifest moves.
    pub advances: u64,
    /// Chain-bound pauses.
    pub pauses: u64,
    /// Resumes after a drain.
    pub resumes: u64,
}

#[derive(Default)]
pub(crate) struct Counters {
    pub(crate) scheduler_running: AtomicBool,
    pub(crate) materializer_running: AtomicBool,
    pub(crate) scheduler_wakes: AtomicU64,
    pub(crate) steps: AtomicU64,
    pub(crate) step_polls: AtomicU64,
    pub(crate) batches: AtomicU64,
    pub(crate) advances: AtomicU64,
    pub(crate) pauses: AtomicU64,
    pub(crate) resumes: AtomicU64,
}

impl Counters {
    pub(crate) fn load(&self) -> BgStats {
        BgStats {
            scheduler_running: self.scheduler_running.load(Ordering::Acquire),
            materializer_running: self.materializer_running.load(Ordering::Acquire),
            scheduler_wakes: self.scheduler_wakes.load(Ordering::Relaxed),
            steps: self.steps.load(Ordering::Relaxed),
            step_polls: self.step_polls.load(Ordering::Relaxed),
            batches: self.batches.load(Ordering::Relaxed),
            advances: self.advances.load(Ordering::Relaxed),
            pauses: self.pauses.load(Ordering::Relaxed),
            resumes: self.resumes.load(Ordering::Relaxed),
        }
    }
}

// ---------------------------------------------------------------------------
// The shared state
// ---------------------------------------------------------------------------

/// What the store and both tasks share. `Send + Sync` — the log store
/// wakes the wakers from another core. It holds NOTHING that points back
/// at the store: the tasks keep the store `Weak` (§8.2), so dropping the
/// last strong handle frees it and `Drop` wakes both tasks through this.
pub(crate) struct BgShared {
    /// Set by the store's `Drop`; a task that sees it drops its state
    /// and returns.
    pub(crate) shutdown: AtomicBool,
    /// Bumped (after `scopes_gen`) by every attach and detach: the
    /// scheduler's park checks it under its waker lock, so a scope-set
    /// change that lands between the loop's reconcile and the park is
    /// never missed (M4) — `wake_sched` alone finds no waker then.
    pub(crate) gen_bumps: AtomicU64,
    /// The scheduler's park waker and the materializer's. `None` while
    /// the task is not parked; the park's check-and-register happens
    /// under the same lock the waker is taken from — the barrier that
    /// rules out a lost wakeup.
    sched_waker: Mutex<Option<Waker>>,
    mat_waker: Mutex<Option<Waker>>,
    /// The scheduler's ready queue (§4.2): scope ids whose step waker
    /// fired (or that a resume or a completed quantum re-queued), FIFO,
    /// WITH the deduplication bit under the SAME lock: popping the scope
    /// and clearing its bit must be one atomic step, or a wake landing
    /// between them sees the scope still queued and is swallowed — the
    /// scope ends up in neither structure.
    ready: Mutex<ReadyQueue>,
    /// §7.3's drain epoch: the materializer bumps it after every batch —
    /// success or failure — and drain waiters park for the next value.
    pub(crate) drain_epoch: AtomicU64,
    /// The paused readers, registered with the epoch they saw. The bump
    /// takes this lock AFTER the increment and wakes everyone; a waiter
    /// registers UNDER this lock after re-checking the epoch, so check
    /// and registration cannot straddle a bump.
    pub(crate) drain_waiters: Mutex<Vec<(u64, Waker)>>,
    /// Scopes that hit the chain bound (§6.1 item 1): the materializer
    /// serves them before anything else, oldest request first.
    urgent: Mutex<Vec<ScopeId>>,
    /// The tasks' configuration (§11).
    pub(crate) cfg: BgConfig,
    /// The counters of §10.
    pub(crate) stats: Counters,
}

/// The ready queue and its dedup bit, atomically (§4.2).
#[derive(Default)]
struct ReadyQueue {
    queued: std::collections::HashSet<ScopeId>,
    order: VecDeque<ScopeId>,
}

fn wake_slot(m: &Mutex<Option<Waker>>) {
    let w = lock(m).take();
    if let Some(w) = w {
        w.wake();
    }
}

impl BgShared {
    pub(crate) fn new(cfg: BgConfig) -> Self {
        BgShared {
            shutdown: AtomicBool::new(false),
            gen_bumps: AtomicU64::new(0),
            sched_waker: Mutex::new(None),
            mat_waker: Mutex::new(None),
            ready: Mutex::new(ReadyQueue::default()),
            drain_epoch: AtomicU64::new(0),
            drain_waiters: Mutex::new(Vec::new()),
            urgent: Mutex::new(Vec::new()),
            cfg,
            stats: Counters::default(),
        }
    }

    pub(crate) fn wake_sched(&self) {
        wake_slot(&self.sched_waker);
    }

    pub(crate) fn wake_mat(&self) {
        wake_slot(&self.mat_waker);
    }

    /// Queues a scope for the scheduler, deduplicated (§4.2): a scope
    /// already queued is not queued twice. Wakes the scheduler's park.
    pub(crate) fn queue(&self, scope: ScopeId) {
        let mut q = lock(&self.ready);
        if !q.queued.insert(scope) {
            return;
        }
        q.order.push_back(scope);
        drop(q);
        self.wake_sched();
    }

    /// Takes the next queued scope, FIFO — popping and clearing the
    /// dedup bit in ONE lock hold, so a concurrent wake in between is
    /// never swallowed by the dedup check.
    pub(crate) fn pop_ready(&self) -> Option<ScopeId> {
        let mut q = lock(&self.ready);
        let scope = q.order.pop_front()?;
        q.queued.remove(&scope);
        Some(scope)
    }

    pub(crate) fn ready_is_empty(&self) -> bool {
        lock(&self.ready).order.is_empty()
    }

    /// Marks a scope urgent materializer work (§6.1 item 1): the
    /// materializer serves it before anything else, oldest request
    /// first. Deduplicated; wakes the materializer's park.
    pub(crate) fn mark_urgent(&self, scope: ScopeId) {
        {
            let mut u = lock(&self.urgent);
            if u.contains(&scope) {
                return;
            }
            u.push(scope);
        }
        self.wake_mat();
    }

    pub(crate) fn pop_urgent(&self) -> Option<ScopeId> {
        let mut u = lock(&self.urgent);
        if u.is_empty() {
            None
        } else {
            Some(u.remove(0))
        }
    }

}

// ---------------------------------------------------------------------------
// Steps and their wakers
// ---------------------------------------------------------------------------

/// A step's output: the scope, the subscription handed back (None on the
/// paths that drop it — D5), and what the scheduler does next.
type StepOutput = (ScopeId, Option<Box<dyn LogSubscription>>, StepOutcome);
type StepFut = Pin<Box<dyn Future<Output = StepOutput> + 'static>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// A step future is in the ready set: waiting for a chunk, waiting
    /// for the gate, or ingesting. The step owns the subscription and
    /// hands it back.
    Running,
    /// Paused at the chain bound (D1, D5): no subscription, no future.
    /// The materializer's drain resume re-queues the scope.
    Paused,
    /// Waiting to retry after a transient error (§4.4), until `at`.
    /// The attempt COUNT lives in the scheduler's `backoff_attempts`
    /// map: the slot is `Running` while a step runs, so an attempt read
    /// from it would reset on every retry and the backoff would never
    /// double.
    Backoff { at: Instant },
    /// Ingest failed stickily, or the log scope is gone (§4.4). Holds
    /// nothing until the scope is detached (and attached again).
    Dead,
}

enum StepOutcome {
    /// Re-queue at the back: one chunk was the quantum (D4).
    Continue,
    /// The chunk was already consumed by a reader's pull (§3's overlap
    /// rule): drop the subscription and resubscribe from `ingested`.
    Resync,
    /// The chain bound paused the scope (§7.3); the subscription is
    /// dropped and the slot waits for the materializer's drain.
    Paused,
    /// A transient error (§4.4): back off, then resubscribe.
    Retry,
    /// A sticky error (§4.4): the scope's ingest failed for the instance
    /// — its cause is already in the scope state, where readers and
    /// tests see it.
    Dead,
    /// The store is gone; the task winds down.
    Shutdown,
}

/// A step's private waker (§4.2): waking it queues the scope —
/// deduplicated — and wakes the scheduler's park. `Send + Sync`, because
/// the log store's flusher wakes it from another core.
struct StepWake {
    shared: Arc<BgShared>,
    scope: ScopeId,
}

impl std::task::Wake for StepWake {
    fn wake(self: Arc<Self>) {
        self.shared.queue(self.scope);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.shared.queue(self.scope);
    }
}

fn classify_sub_error(e: &StoreError) -> StepOutcome {
    match e {
        // §4.4, sticky data: the scope's ingest is permanently unable to
        // proceed (CONTEXT.md invariant 6 — `ingest_pushed` marked it).
        StoreError::Truncated { .. } | StoreError::Corruption { .. }
        | StoreError::Unsupported(_) => StepOutcome::Dead,
        // The log scope is gone: a later detach removes the slot.
        StoreError::UnknownScope(_) => StepOutcome::Dead,
        // A failed epoch is followed by a reopen (§8.1), after which the
        // durable log reads again; the page store cannot know when, so
        // it retries. Everything else unexpected retries too.
        _ => StepOutcome::Retry,
    }
}

/// One step (§4.1): wait for a chunk, upgrade the store, take the ingest
/// gate, ingest the chunk through the shared record path.
async fn step<D: BlockDevice + 'static, P: RedoPlan + 'static>(
    store: Weak<PageStore<D, P>>,
    scope: ScopeId,
    mut sub: Box<dyn LogSubscription>,
) -> StepOutput {
    // 1. Park on the log, holding the subscription only: no page-store
    // handle (the subscription holds the log store, not the page store —
    // there is no cycle; §8.2).
    let chunk = match sub.next().await {
        Ok(chunk) => chunk,
        Err(e) => {
            let outcome = classify_sub_error(&e);
            // §4.4's sticky half: the subscription error never reaches
            // `ingest_pushed`, so the step marks the scope itself —
            // readers must see the same error, not a healthy scope that
            // silently stopped.
            if matches!(outcome, StepOutcome::Dead) {
                if let Some(store) = store.upgrade() {
                    store.note_ingest_failure(scope, &e);
                }
            }
            return (scope, None, outcome);
        }
    };
    // 2. Upgrade only now; a dropped store ends the step.
    let Some(store) = store.upgrade() else {
        return (scope, Some(sub), StepOutcome::Shutdown);
    };
    // 3. The ingest gate — fair, FIFO, cancel-safe — then the shared
    // record path. The gate releases before any return: a Paused step
    // never waits while holding a gate (§7.3).
    let gate = store.ingest_gate(scope);
    let _ingesting = gate.lock().await;
    let chunk_end = chunk.end;
    match store.ingest_pushed(scope, chunk).await {
        Ok(Progress::Done { ingested }) => {
            if ingested > chunk_end {
                // A reader's pull consumed past this chunk (§3's overlap
                // rule): drop the subscription — the next step
                // resubscribes from `ingested`, so the scheduler stops
                // re-reading log a reader already consumed.
                (scope, None, StepOutcome::Resync)
            } else {
                (scope, Some(sub), StepOutcome::Continue)
            }
        }
        Ok(Progress::Paused { .. }) => (scope, None, StepOutcome::Paused),
        Err(e) => (scope, None, classify_sub_error(&e)),
    }
}

// ---------------------------------------------------------------------------
// The scheduler
// ---------------------------------------------------------------------------

/// Scheduler sharding (D11): scopes are assigned by hash so a later
/// multi-shard deployment only changes `SHARDS` and runs one task per
/// shard. One shard today, and it is this one.
const THIS_SHARD: u32 = 0;

fn shard_of(_scope: ScopeId) -> u32 {
    // D11: scopes are assigned by hash so a later multi-shard deployment
    // only widens this into `hash % SHARDS` with one task per shard. One
    // shard today — every scope maps to it.
    THIS_SHARD
}

/// The scheduler task (§4): reconcile, then drain the ready queue under
/// the per-wake budget, then park — with one backoff timer only while a
/// scope waits in backoff, with no timer at all otherwise (§4.2, C8).
/// Never returns an error and never panics on a scope's failure (§8.3).
pub(crate) async fn scheduler_task<D: BlockDevice + 'static, P: RedoPlan + 'static>(
    store: Weak<PageStore<D, P>>,
    shared: Arc<BgShared>,
    rt: Arc<dyn Rt>,
    cfg: BgConfig,
) {
    shared.stats.scheduler_running.store(true, Ordering::Release);
    let mut slots: HashMap<ScopeId, Slot> = HashMap::new();
    let mut subs: HashMap<ScopeId, Box<dyn LogSubscription>> = HashMap::new();
    let mut steps: HashMap<ScopeId, StepFut> = HashMap::new();
    let mut wakers: HashMap<ScopeId, Waker> = HashMap::new();
    let mut backoff_attempts: HashMap<ScopeId, u32> = HashMap::new();
    let mut gen: u64 = 0;
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        // Read BEFORE the generation below: a bump after this read is
        // either seen by the reconcile or makes the park return.
        let seen_bumps = shared.gen_bumps.load(Ordering::Acquire);
        let Some(store) = store.upgrade() else {
            break; // the store is gone; so is this task (§8.2)
        };
        // Reconcile (§4.3) when the generation moved.
        let current_gen = { store.st().scopes_gen };
        if current_gen != gen {
            reconcile(
                &store,
                &shared,
                &mut slots,
                &mut subs,
                &mut steps,
                &mut wakers,
                &mut gen,
                current_gen,
            );
        }
        // Drain the ready queue under the per-wake budget (§4.2).
        let pass_started = rt.now();
        let mut completed = 0usize;
        while completed < cfg.sched_budget_steps {
            if rt.now() - pass_started >= cfg.sched_budget_time {
                break;
            }
            let Some(scope) = shared.pop_ready() else {
                break;
            };
            if drive(
                &store, &shared, &rt, &cfg, scope, &mut slots, &mut subs, &mut steps, &mut wakers,
                &mut backoff_attempts,
            )
            .await
            {
                completed += 1;
            }
        }
        drop(store);
        if completed >= cfg.sched_budget_steps {
            // The budget is spent: yield to the core, then go around —
            // the remaining queue is still there (§4.2).
            crate::YieldNow { yielded: false }.await;
            continue;
        }
        // Hold ONE timer, for the earliest backoff deadline, only while
        // some scope is in backoff (§4.2, C8).
        // ONE timer, for the EARLIEST backoff deadline (§4.2, C8) —
        // HashMap order is arbitrary, and picking the first Backoff slot
        // would sleep past a near retry because a far one came first.
        let next_backoff = slots.values().filter_map(|slot| match slot {
            Slot::Backoff { at } => Some(*at),
            _ => None,
        }).min();
        if let Some(at) = next_backoff {
            let now = rt.now();
            if at > now {
                // The backoff timer must not stall every OTHER scope (M5):
                // sleep until the deadline OR a park wake, whichever first.
                let mut timer = rt.sleep(at - now);
                std::future::poll_fn(|cx| {
                    if timer.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(());
                    }
                    let mut w = lock(&shared.sched_waker);
                    if shared.shutdown.load(Ordering::Acquire)
                        || !shared.ready_is_empty()
                        || shared.gen_bumps.load(Ordering::Acquire) != seen_bumps
                    {
                        return Poll::Ready(());
                    }
                    *w = Some(cx.waker().clone());
                    Poll::Pending
                })
                .await;
            }
            let now = rt.now();
            let due: Vec<ScopeId> = slots
                .iter()
                .filter_map(|(scope, slot)| match slot {
                    Slot::Backoff { at } if *at <= now => Some(*scope),
                    _ => None,
                })
                .collect();
            for scope in due {
                shared.queue(scope);
            }
            continue;
        }
        // Idle: park with no timer (C8), woken by a queued scope, by the
        // materializer's resume, or by the store's Drop. Check-and-
        // register under the waker's lock — the barrier that rules out a
        // lost wakeup.
        std::future::poll_fn(|cx| {
            let mut w = lock(&shared.sched_waker);
            if shared.shutdown.load(Ordering::Acquire)
                || !shared.ready_is_empty()
                || shared.gen_bumps.load(Ordering::Acquire) != seen_bumps
            {
                return Poll::Ready(());
            }
            *w = Some(cx.waker().clone());
            Poll::Pending
        })
        .await;
        shared.stats.scheduler_wakes.fetch_add(1, Ordering::Relaxed);
    }
    shared.stats.scheduler_running.store(false, Ordering::Release);
}

/// One ready scope's turn (§4.2): poll its step once — only when its own
/// waker fired — or start/resume it. Returns whether a step COMPLETED
/// (the budget's unit).
#[allow(clippy::too_many_arguments)]
async fn drive<D: BlockDevice + 'static, P: RedoPlan + 'static>(
    store: &Arc<PageStore<D, P>>,
    shared: &Arc<BgShared>,
    rt: &Arc<dyn Rt>,
    cfg: &BgConfig,
    scope: ScopeId,
    slots: &mut HashMap<ScopeId, Slot>,
    subs: &mut HashMap<ScopeId, Box<dyn LogSubscription>>,
    steps: &mut HashMap<ScopeId, StepFut>,
    wakers: &mut HashMap<ScopeId, Waker>,
    backoff_attempts: &mut HashMap<ScopeId, u32>,
) -> bool {
    if let Some(fut) = steps.get_mut(&scope) {
        let waker = wakers
            .get(&scope)
            .expect("a running step has a waker")
            .clone();
        shared.stats.step_polls.fetch_add(1, Ordering::Relaxed);
        match fut.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Ready((scope, sub, outcome)) => {
                steps.remove(&scope);
                wakers.remove(&scope);
                handle_outcome(
                    store, shared, rt, cfg, scope, sub, outcome, slots, subs, backoff_attempts,
                );
                true
            }
            Poll::Pending => {
                // Parked again (on the log or on the gate); its next wake
                // re-queues it. It is not in the queue now.
                false
            }
        }
    } else {
        match slots.get(&scope).copied() {
            Some(Slot::Paused) => {
                // Only a drain resume queues a paused scope; re-check the
                // state before resubscribing (a spurious queue keeps
                // waiting — the next resume re-queues it).
                let still_paused = { store.st().scopes.get(&scope).map(|s| s.paused) };
                if still_paused != Some(false) {
                    return false;
                }
                start_step(store, shared, scope, slots, subs, steps, wakers);
                true
            }
            Some(Slot::Backoff { at }) if at <= rt.now() => {
                start_step(store, shared, scope, slots, subs, steps, wakers);
                true
            }
            // `Running` without a step: a Continue re-queued the scope
            // after handing the subscription back (D4's next quantum).
            // No slot: reconcile queued a fresh scope before its slot
            // existed, or the slot was dropped meanwhile — start if (still)
            // attached; otherwise reconcile cleans up.
            Some(Slot::Running) | None => {
                let attached = { store.st().scopes.contains_key(&scope) };
                if attached {
                    start_step(store, shared, scope, slots, subs, steps, wakers);
                    true
                } else {
                    false
                }
            }
            Some(Slot::Dead) | Some(Slot::Backoff { .. }) => false,
        }
    }
}

/// Starts a step for `scope`: reuse the stored subscription, or create
/// one lazily (D3) from the scope's ingested LSN — which orders itself
/// after recovery and after any reader's pull by construction.
fn start_step<D: BlockDevice + 'static, P: RedoPlan + 'static>(
    store: &Arc<PageStore<D, P>>,
    shared: &Arc<BgShared>,
    scope: ScopeId,
    slots: &mut HashMap<ScopeId, Slot>,
    subs: &mut HashMap<ScopeId, Box<dyn LogSubscription>>,
    steps: &mut HashMap<ScopeId, StepFut>,
    wakers: &mut HashMap<ScopeId, Waker>,
) {
    let from = {
        let st = store.st();
        match st.scopes.get(&scope) {
            Some(s) => s.ingested,
            None => return,
        }
    };
    let sub = match subs.remove(&scope) {
        Some(sub) => sub,
        None => {
            let span = cascade_telemetry::Span::noop();
            let ctx = OpCtx::new(TenantContext::for_database(DatabaseId(0)), &span);
            store.log.subscribe(&ctx, scope, from)
        }
    };
    let fut = step(Arc::downgrade(store), scope, sub);
    wakers.insert(
        scope,
        Waker::from(Arc::new(StepWake {
            shared: shared.clone(),
            scope,
        })),
    );
    steps.insert(scope, Box::pin(fut));
    slots.insert(scope, Slot::Running);
    let mut st = store.st();
    if let Some(s) = st.scopes.get_mut(&scope) {
        s.subscribed = true;
    }
    drop(st);
    shared.stats.steps.fetch_add(1, Ordering::Relaxed);
    // The fresh step must be POLLED to park on the log (or serve the
    // chunk already durable): queue the scope — the next drain pop polls
    // it. Deduplicated, so this composes with a caller's own queue call.
    shared.queue(scope);
}

/// What a completed step leaves behind (§4.1, §4.4).
#[allow(clippy::too_many_arguments)] // the scheduler's state, passed as one unit
fn handle_outcome<D: BlockDevice + 'static, P: RedoPlan + 'static>(
    store: &Arc<PageStore<D, P>>,
    shared: &Arc<BgShared>,
    rt: &Arc<dyn Rt>,
    cfg: &BgConfig,
    scope: ScopeId,
    sub: Option<Box<dyn LogSubscription>>,
    outcome: StepOutcome,
    slots: &mut HashMap<ScopeId, Slot>,
    subs: &mut HashMap<ScopeId, Box<dyn LogSubscription>>,
    backoff_attempts: &mut HashMap<ScopeId, u32>,
) {
    if let Some(sub) = sub {
        subs.insert(scope, sub);
    }
    let set_subscribed = |v: bool| {
        let mut st = store.st();
        if let Some(s) = st.scopes.get_mut(&scope) {
            s.subscribed = v;
        }
    };
    match outcome {
        StepOutcome::Continue => {
            // One chunk was the quantum: the scope goes to the BACK of
            // the queue (D4's deficit round robin). The step did real
            // work: its backoff history, if any, is over.
            backoff_attempts.remove(&scope);
            set_subscribed(true);
            shared.queue(scope);
        }
        StepOutcome::Resync => {
            // No subscription stored: the next start resubscribes from
            // `ingested` (§3's overlap rule).
            backoff_attempts.remove(&scope);
            set_subscribed(false);
            shared.queue(scope);
        }
        StepOutcome::Paused => {
            // `pause_scope` already marked the scope urgent and the state
            // paused; the materializer drains it, and its resume
            // re-queues the scope (§7.3). D5: the subscription is gone.
            // The scope did real work: its backoff history is over.
            backoff_attempts.remove(&scope);
            set_subscribed(false);
            slots.insert(scope, Slot::Paused);
        }
        StepOutcome::Retry => {
            set_subscribed(false);
            // The attempt count survives across steps (the slot is
            // Running while a step runs — reading it there would reset
            // the backoff on every retry).
            let attempt = backoff_attempts
                .get(&scope)
                .copied()
                .unwrap_or(0);
            // 10 ms doubling to the ceiling (§4.4).
            let delay = cfg
                .retry_min
                .checked_mul(1u32 << attempt.min(16))
                .unwrap_or(cfg.retry_max)
                .min(cfg.retry_max);
            backoff_attempts.insert(scope, attempt.saturating_add(1));
            cascade_telemetry::log(
                cascade_telemetry::Level::Warn,
                "pagestore_ingest_backoff",
                &[],
            );
            slots.insert(scope, Slot::Backoff { at: rt.now() + delay });
        }
        StepOutcome::Dead => {
            // The sticky ingest failure is already in the scope state
            // (readers see the same error; §4.4, invariant 6).
            backoff_attempts.remove(&scope);
            set_subscribed(false);
            slots.insert(scope, Slot::Dead);
        }
        StepOutcome::Shutdown => {
            set_subscribed(false);
            slots.remove(&scope);
            subs.remove(&scope);
        }
    }
}

/// Reconcile (§4.3): subscribe attached scopes this shard owns that have
/// no slot, and drop slots (steps, subscriptions) whose scope is gone.
/// Detach takes the ingest gate, so a step in its ingesting phase
/// finished its chunk first; a step parked on the log never waits on the
/// gate — its future is simply dropped, which drops the subscription,
/// and the gate is cancel-safe.
#[allow(clippy::too_many_arguments)]
fn reconcile<D: BlockDevice + 'static, P: RedoPlan + 'static>(
    store: &Arc<PageStore<D, P>>,
    shared: &Arc<BgShared>,
    slots: &mut HashMap<ScopeId, Slot>,
    subs: &mut HashMap<ScopeId, Box<dyn LogSubscription>>,
    steps: &mut HashMap<ScopeId, StepFut>,
    wakers: &mut HashMap<ScopeId, Waker>,
    gen: &mut u64,
    current: u64,
) {
    *gen = current;
    let owned: Vec<ScopeId> = {
        let st = store.st();
        st.scopes
            .keys()
            .copied()
            .filter(|scope| shard_of(*scope) == THIS_SHARD)
            .collect()
    };
    for scope in owned {
        if !slots.contains_key(&scope) {
            start_step(store, shared, scope, slots, subs, steps, wakers);
        }
    }
    let gone: Vec<ScopeId> = {
        let st = store.st();
        slots
            .keys()
            .copied()
            .filter(|scope| !st.scopes.contains_key(scope))
            .collect()
    };
    for scope in gone {
        slots.remove(&scope);
        subs.remove(&scope);
        steps.remove(&scope);
        wakers.remove(&scope);
    }
}

// ---------------------------------------------------------------------------
// The materializer
// ---------------------------------------------------------------------------

/// The materializer task (§6): one batch per tick through the shared
/// `flush`, urgent scopes first (§6.2), then park — with a timer only
/// while some scope could need one (§6.1, C8). Errors never end the
/// task (§8.3).
pub(crate) async fn materializer_task<D: BlockDevice + 'static, P: RedoPlan + 'static>(
    weak: Weak<PageStore<D, P>>,
    shared: Arc<BgShared>,
    rt: Arc<dyn Rt>,
    cfg: BgConfig,
) {
    shared
        .stats
        .materializer_running
        .store(true, Ordering::Release);
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        let Some(store) = weak.upgrade() else {
            break; // the store is gone; so is this task (§8.2)
        };
        let scope_pick = store.pick_materialize(&shared);
        let Some(scope) = scope_pick else {
            // Nothing to materialize. Park with a timer only while some
            // scope could need one: the advance deadline while a scope
            // lags (the chains case cannot be reached — `pick` serves
            // every chained scope), nothing at all otherwise.
            let wait = store.materialize_park(&cfg, rt.now());
            drop(store);
            match wait {
                // The timed park wakes early on `wake_mat` too (M6): an
                // urgent pause must not wait out an advance deadline of up
                // to `advance_interval`. Any wake re-runs the pick.
                Some(dur) => {
                    let mut timer = rt.sleep(dur);
                    let mut registered = false;
                    std::future::poll_fn(|cx| {
                        if timer.as_mut().poll(cx).is_ready() || registered {
                            return Poll::Ready(());
                        }
                        let mut w = lock(&shared.mat_waker);
                        if shared.shutdown.load(Ordering::Acquire) {
                            return Poll::Ready(());
                        }
                        let urgent = !lock(&shared.urgent).is_empty();
                        if urgent {
                            return Poll::Ready(());
                        }
                        *w = Some(cx.waker().clone());
                        registered = true;
                        Poll::Pending
                    })
                    .await;
                }
                None => {
                    // Park with no timer (C8). The decision to park and
                    // the registration are ONE step under the waker's
                    // lock: the pick above ran on a state read that a
                    // concurrent core may invalidate the instant it
                    // drops, and a wake landing before the waker is
                    // registered is lost against nothing. So the park
                    // RE-DERIVES the pick under the waker's lock — the
                    // same check-and-register law the drain wait and the
                    // scheduler's park follow. ANY wake re-examines the
                    // world: a wake means state moved, and the pick at
                    // the loop's top decides — not this park's own idea
                    // of work.
                    let mut registered = false;
                    std::future::poll_fn(|cx| {
                        if registered {
                            return Poll::Ready(());
                        }
                        let mut w = lock(&shared.mat_waker);
                        if shared.shutdown.load(Ordering::Acquire) {
                            return Poll::Ready(());
                        }
                        let work = weak
                            .upgrade()
                            .map(|store| store.pick_materialize(&shared).is_some())
                            .unwrap_or(true); // the store is gone: wake and wind down
                        if work {
                            return Poll::Ready(());
                        }
                        *w = Some(cx.waker().clone());
                        registered = true;
                        Poll::Pending
                    })
                    .await;
                }
            }
            continue;
        };
        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(TenantContext::for_database(DatabaseId(0)), &span);
        let flush_result = store.flush(&ctx, scope).await;
        match flush_result {
            Ok(crate::FlushOutcome::Flushed { .. }) => {
                shared.stats.batches.fetch_add(1, Ordering::Relaxed);
            }
            Ok(crate::FlushOutcome::Advanced { .. }) => {
                shared.stats.advances.fetch_add(1, Ordering::Relaxed);
            }
            // A Clean that reached the materializer means the scope
            // cannot make progress right now (a floor pinning `covered`,
            // or an explicit flush racing): one cadence tick before the
            // next look, or the pick would spin the core on it.
            Ok(crate::FlushOutcome::Clean) => {
                drop(store);
                rt.sleep(cfg.materialize_interval).await;
                continue;
            }
            // §8.3: the scope's sticky failure is set by `flush`, its
            // waiters wake through the epoch bump, other scopes go on.
            // A transient error retries after one cadence tick instead
            // of spinning.
            Err(_) => {
                cascade_telemetry::log(
                    cascade_telemetry::Level::Warn,
                    "pagestore_materializer_batch_failed",
                    &[],
                );
                drop(store);
                rt.sleep(cfg.materialize_interval).await;
                continue;
            }
        }
    }
    shared
        .stats
        .materializer_running
        .store(false, Ordering::Release);
}
