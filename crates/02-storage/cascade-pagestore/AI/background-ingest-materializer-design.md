# Page Store Background Ingest and Background Materializer

**Status:** Draft v0.1 for review, 2026-11-29.
**Implements:** storage-layer-design.md §6.1 to §6.3 and §6.6 (pagestore slice 2, the remainder after the redo-chains restructure).
**Brief:** Kenneth's work-item handoff of 2026-11-29 ("page store background ingest + background materializer"), referred to below as *the brief*. Its constraint names (C1 to C8) and requirement names (FR-1 to FR-8) are kept.
**Code baseline.** `main` at `d5d9874` still has the slice-1 store (eager apply, no chains) and a log store without its flusher task, `pending.rs` or `tests/flusher.rs`. The redo-chains restructure (`38bed81`), its review fix (`1eb3c6a`), `enforce_chain_bound`, `max_chain_records`, `routing_cursor`, `RedoPlan::route`/`apply_to_image` and the log store's `start_flusher`/`PumpRt` exist only on Kenneth's machine. This document takes their shape from the brief. Where it depends on a detail of that code it says so, and Section 12 lists what to check against it before implementation starts.

---

## 1. Decisions at a glance

| # | Question | Decision |
|---|---|---|
| D1 | Chain bound: pause or inline flush (FR-5, open point 1) | **Pause when the materializer runs; inline flush when it does not.** One bound check, two responses, chosen by whether `start` was called. The pause is woken by the materializer's publish through a drain epoch. Hysteresis: pause at the high-water mark, resume at a low-water mark. |
| D2 | Who owns the subscriptions (FR-1) | **The scheduler task, in task-local state**, not `StoreState`. `Box<dyn LogSubscription>` is `!Send` and its `next()` future borrows it, so it cannot live behind the store's `Mutex` in a `Send + Sync` object. `StoreState` keeps only what is `Send`: the set of attached scopes, a generation counter and per-scope flags. |
| D3 | When a subscription is created (open point 3) | **Lazily, by the scheduler**, when it reconciles its slots against the attached set. It subscribes from the scope's **ingested** LSN, which equals the materialized LSN right after `open`. This removes the "store needs `Rt` before attach" problem and orders itself after recovery by construction. |
| D4 | Scheduler shape and fairness (FR-2, open point 2) | **Event-driven, no cadence.** Each scope has at most one in-flight *step* (wait for a chunk, take the ingest gate, ingest that chunk). Steps are polled only when their own waker fires, from a FIFO ready queue. A completed step re-queues its scope at the back. One chunk per step is the quantum. A per-wake budget makes the task yield to its core. |
| D5 | Partial chunks (open point 2) | **No carried remainder.** A step ingests its whole chunk unless it pauses. On a pause, the step drops the rest of the chunk and the subscription. Resume resubscribes from `ingested`. A paused scope holds nothing, which is §6.2's "the log simply stays in the log store longer" taken literally. |
| D6 | Batch selection (FR-4, open point 4) | **One scope per batch** (the doublewrite header has one `scope` field, and its format is out of scope). **Each batch is the scope's whole chained set as of one snapshot**, which always fits because the page bound stays within one doublewrite capacity. Oldest-first decides *which scope* goes next, not which pages. Partial (oldest-K-pages) batches are deferred; see Section 6.4. |
| D7 | Task lifecycle (FR-6) | Two tasks, each holding a `Weak<PageStore>` and **never holding a strong handle while parked**. `PageStore`'s `Drop` sets a shutdown flag and wakes both tasks, because an idle task has no timer that would otherwise notice. Errors never end a task. |
| D8 | Recovery (FR-7) | Unchanged. `open` recovers. `start` is called after `open`, so the scheduler's first reconcile subscribes from the recovered LSN. |

---

## 2. What changes, in one picture

```text
                  LogSource (log store)                       BlockDevice
                  ├─ subscribe(scope, from) ──┐                   ▲
                  └─ read_log (pull path) ─┐  │                   │ doublewrite → home → manifest
                                           │  │                   │
  reader: get_page / catch_up              │  │   ┌───────────────┴────────────┐
    ingest_to ──► ingest gate ──► ingest_records ◄── scheduler task (one)       │
                                   (decode, route,   │  slots: scope → Sub      │
                                    chain push,      │  ready queue (FIFO)      │
                                    ingested++,      └──────────────────────────┘
                                    bound check)
                                           │ chains, ingested          ┌──────────────────────┐
                                           ▼                           │ materializer task    │
                                    StoreState (Mutex) ◄───────────────┤ (one)                │
                                    + BgShared (wakers, epochs)        │ snapshot → write_batch│
                                                                       │ → fold → manifest     │
                                                                       │ → retention → epoch++ │
                                                                       └──────────────────────┘
```

Nothing on the commit path changes (C2). The page store still sees only a `LogSource`.

---

## 3. The shared record path (FR-3, C7)

Today `ingest` both pulls chunks and processes their records. It is split in two:

```rust
/// Under the scope's ingest gate. Processes records of `bytes` (which start at
/// `from`) until `stop`, the end of the bytes, or the chain bound.
async fn ingest_records(
    &self, ctx: &OpCtx<'_>, scope: ScopeId,
    from: Lsn, bytes: &[u8], stop: Option<Lsn>,
) -> Result<Progress, StoreError>;

enum Progress {
    /// Every record below `stop` (or the whole slice) is ingested.
    Done { ingested: Lsn },
    /// The chain bound was reached at a record boundary; nothing at or after
    /// `at` was ingested. Only returned in background mode (D1).
    Paused { at: Lsn },
}
```

- The **pull path** (`ingest_to`, used by `get_page` and `catch_up`) keeps its `read_log` loop and its existing checks (contiguity, nothing past the reported durable LSN, `NotRecordBoundary`, `BeyondDurable`), then hands each chunk to `ingest_records`.
- The **push path** (the scheduler's step, Section 4.3) makes the same chunk checks against the subscription's chunk and hands it to the same function. The chunk checks move into one helper, `check_chunk`, used by both.
- Both paths hold the scope's ingest gate for the call, so there is never more than one ingester per scope (FR-3's "no split brain").

**Overlap rule.** The two paths can overlap: a reader may have pulled past the subscription's position. Under the gate, `ingest_records` reads `ingested` and:

| Chunk relative to `ingested` | Action |
|---|---|
| `chunk.end <= ingested` | Nothing to do. Returns `Done`. The scheduler drops the subscription and resubscribes from `ingested`, so it stops re-reading log a reader already consumed. |
| `chunk.start < ingested < chunk.end` | Skip records until a record starts exactly at `ingested`. If no record starts there, the log is damaged (both LSNs are record boundaries of the same log), and the scope's ingest fails stickily. |
| `chunk.start == ingested` | Normal case. |
| `chunk.start > ingested` | A gap. Impossible for a subscription created from `ingested`; treated as damage like today's contiguity check. |

**Per-record commit point.** For each record, routing and applying the plan may await (a base page read from disk), but the record's effects become visible in **one state-lock hold**: its chain entries are pushed and `ingested` moves to its end together. This is what makes dropping a step mid-chunk safe (detach, shutdown): `ingested` is always on a record boundary and every chain entry below it is present. If the chains branch already updates them in one hold, this is a check, not a change.

The chain-bound check runs at the top of each record, before routing, at a record boundary (as `enforce_chain_bound` does today). Section 7 gives its two responses.

---

## 4. Subscriptions and the scheduler (FR-1, FR-2)

### 4.1. Ownership

`LogSubscription` is `!Send`, and `next(&mut self)` returns a future that borrows the subscription. So neither the subscription nor its pending future can be stored in `StoreState` (a `std::sync::Mutex` inside a `Send + Sync` store), and storing both side by side would be self-referential. The brief's "keep the `Box<dyn LogSubscription>` per scope in `StoreState`" is therefore replaced by:

- **In `StoreState` (shared, `Send`):** per scope, `subscribed: bool` and `paused: bool` (for stats and for the materializer's priority), plus a store-wide `scopes_gen: u64` bumped by attach, detach and `open`.
- **In the scheduler task (core-local, `!Send` is fine):** `slots: HashMap<ScopeId, Slot>`.

```rust
enum Slot {
    /// A step future is in the ready set: waiting for a chunk, waiting for the
    /// gate, or ingesting. The step owns the subscription and hands it back.
    Running,
    /// Paused at the chain bound (D1, D5). No subscription, no future.
    Paused,
    /// Waiting to retry after a transient error, until `at`.
    Backoff { at: Instant, attempt: u32 },
    /// Ingest failed stickily, or the log scope is gone. Holds nothing until
    /// the scope is detached (and, for an unknown scope, attached again).
    Dead,
}
```

A **step** is one future that owns the subscription for its duration:

```rust
async fn step(weak: Weak<PageStore<D, P>>, scope: ScopeId, mut sub: Box<dyn LogSubscription>)
    -> (ScopeId, Box<dyn LogSubscription>, StepOutcome)
{
    // 1. Park on the log. Holds the subscription only: no page-store handle.
    let chunk = sub.next().await;
    // 2. Upgrade only now; a dropped store ends the step.
    let Some(store) = weak.upgrade() else { return (scope, sub, StepOutcome::Shutdown) };
    // 3. Ingest gate (fair, FIFO, cancel-safe), then the shared record path.
    let outcome = store.ingest_pushed(scope, chunk).await;
    (scope, sub, outcome)
}
```

`StepOutcome` is `Continue` (re-queue at the back), `Resync` (resubscribe from `ingested`, overlap rule), `Paused`, `Retry(err)`, `Dead(err)` or `Shutdown`.

### 4.2. The ready queue and wakeups

The scheduler is one task that multiplexes the step futures. It has no dependency on the `futures` crate (not in the workspace). It keeps a small ready set of its own, about a hundred lines:

- Each step future is polled with its **own waker**. Waking it pushes its `ScopeId` into a shared `Mutex<VecDeque<ScopeId>>` (deduplicated with a per-scope "queued" bit) and wakes the scheduler task's waker. These wakers are `Send + Sync`, because the log store's flusher wakes them from another core.
- The scheduler polls **only scopes whose waker fired**, in FIFO order. It never re-polls a parked `next()` without its wake. This matters beyond cost: on `main`, every `Pending` poll of `StoreSubscription::next` pushes another waker onto the log scope's waiter list, so an executor that polled every parked scope "once per pass" would grow that list on every pass until the next durable advance.
- **Per-wake budget.** After `sched_budget_steps` completed steps (default 16) or `sched_budget_time` (default 500 µs, measured with `Rt::now`), the scheduler re-queues itself and yields, so it shares its core with compute.

**Fairness law (FR-2).** A scope's step processes at most one chunk (one quantum, bounded by the log store's chunk size, 1 MiB today) before its scope goes to the back of the queue. A parked or idle scope is not in the queue at all. A scope waiting on its ingest gate (a reader holds it) is parked on the gate's waker and is not in the queue either. So no scope's park, gate wait or disk read delays another scope's ingest. This is deficit round robin with a quantum of one chunk, the log store's §5.4 policy at chunk granularity.

**Idle cost (C8).** An idle scope has one waker registered in the log store's waiter list and nothing else: no task, no timer, no poll. The scheduler task parks with no timer when its queue is empty and no slot is in `Backoff`. It holds at most one timer, for the earliest backoff deadline, only while some scope is in backoff.

### 4.3. Reconcile

On every wake, before draining the queue, the scheduler compares its `scopes_gen` with the store's. If they differ, it reconciles:

- an attached scope with no slot gets `subscribe(ctx, scope, ingested)` and a `Running` step;
- a slot whose scope is no longer attached is dropped (its step future too, which drops the subscription and, if the step was waiting on the gate, leaves the gate's queue: the gate is cancel-safe);
- detach takes the ingest gate, so a step in its ingesting phase finishes its chunk first; detach never waits on a parked step.

`attach_scope` and `detach_scope` bump `scopes_gen` after their manifest write succeeds and wake the scheduler. `open` sets it to 1 and `start` wakes the scheduler once, so the first reconcile subscribes every recovered scope.

### 4.4. Subscription errors

| Error from `next()` or from ingest | Slot becomes | Why |
|---|---|---|
| `Truncated`, `Corruption`, `Unsupported` (`Sticky::data`) | `Dead`; the scope's `ingest_failed` is set | The existing sticky-ingest law (CONTEXT.md invariant 6). Readers get the same error. |
| `UnknownScope` | `Dead` | The log scope was dropped. A later detach removes the slot. |
| `Failed { scope }`, `Io` | `Backoff`, 10 ms doubling to 1 s | A failed log epoch is followed by a reopen (§8.1), after which the durable log reads again. The page store has no way to know when, so it retries. |
| Flush failed for the scope (`flush_failed`) | `Paused`, never resumed | Nothing can drain its chains, so ingesting more only grows memory. Readers past `ingested` get the flush error (Section 7.4). |

None of these ends the scheduler task.

---

## 5. Recap of the ingest-side state

```text
ScopeState (existing, plus):
  subscribed: bool          // scheduler has a Running slot
  paused: bool              // at the chain bound (or flush failed)
  chain_records: usize      // existing (max_chain_records is checked against it)
  chained_pages: usize      // existing as dirty_count / chain map size
  head_since: Option<Instant>  // when the oldest current chain got its first record
  lag_bytes() = ingested - materialized

StoreState (existing, plus):
  scopes_gen: u64

BgShared (new, Arc, Send + Sync; held by the store and both tasks):
  shutdown: AtomicBool
  sched_waker, mat_waker: Mutex<Option<Waker>>   // AtomicWaker-like
  ready: Mutex<ReadyQueue>                        // ScopeIds, dedup bit
  drain_epoch: AtomicU64 + WaiterList             // FR-5's wake
  urgent: Mutex<HashSet<ScopeId>>                 // scopes the materializer must serve next
  stats: BgStats                                  // FR-8
```

---

## 6. The materializer (FR-4)

### 6.1. When it runs

The materializer is one task. It parks with **no timer** while no scope has chains and no scope has `ingested > materialized`. It wakes for any of:

1. **Urgent:** a scope reached the chain bound (pause), or a reader is waiting on a paused scope. Served immediately.
2. **Soft watermark:** a scope's chains reached half of either bound (`max_chain_records / 2`, `max_dirty_pages / 2`). The scheduler wakes the materializer when a step crosses it. In steady state this keeps scopes from ever reaching the pause.
3. **Cadence:** while any scope has chains, a timer of `materialize_interval` (default 20 ms) bounds how long a lightly written page waits to reach disk and, with it, how far retention lags.
4. **Advance-only:** a scope with no chains but `ingested > materialized` (heartbeats, commit records) is advanced without a page write (today's `FlushOutcome::Advanced`) at most every `advance_interval` (default 1 s), or sooner when its lag exceeds `advance_lag_bytes` (default 64 MiB). Without this rate limit, every closed-timestamp heartbeat on an otherwise idle scope would cost a manifest write and two syncs.

The first chain on a quiet store is created by the scheduler (or a reader's pull), which wakes the materializer.

### 6.2. Which scope goes next

Per tick, the materializer takes one batch and then re-checks for urgent work, so a paused scope never waits behind more than one batch. Order:

1. Scopes in `urgent`, oldest request first.
2. Scopes over the soft watermark, by fullness (the larger of the two bound fractions).
3. Remaining scopes with chains, by `head_since`, oldest first. Ties by `ScopeId`.
4. Advance-only scopes that are due.

LSNs are per scope and cannot be compared across scopes, which is why "oldest" across scopes is wall time (`head_since`) and not an LSN. Within a scope, oldest-first is the chain start LSN.

### 6.3. One batch

This is today's `flush` with the snapshot taken over chains instead of dirty pages, and stays one protocol shared with the explicit `flush` (the housekeeper's and tests' entry point):

1. Take the **flush gate** (C4: the materializer never takes an ingest gate, so a reader or step holding one can never wait on the materializer while the materializer waits on it).
2. **Snapshot, one state-lock hold, at a record boundary** (C1): `L = ingested`; for every page with a chain, the base image (cache, or the page's disk copy is loaded first, see below) and the chain records ending at or below `L`. Records at or after `L` stay in their chains.
   - A base not in the cache must be read from disk before composing. That read happens **before** the snapshot's lock hold, under the home gate, as a "prefetch bases for chained pages" step. The snapshot then re-checks C3's predicate (`chain[0].start >= base.page_lsn`) for each page in the same hold and retries the prefetch for a page whose base changed. This keeps C3's single-hold rule: no split read of base and chain.
3. Compose each page (`RedoPlan::apply_to_image` over its chain slice, S17 skips included) outside the lock.
4. `write_batch`, unchanged: doublewrite, sync, home images and records, sync.
5. **Publish (fold), one state-lock hold:** for each batch page, set the cached base to the composed image with its page LSN, and remove the chain records the batch carried (those ending at or below `L`). Pages that gained records after the snapshot keep those as their new, shorter chain. Update `chain_records`, `chained_pages` and `head_since`.
6. **Recompute** `materialized = min(lowest remaining chain start, ingested)`, read in one hold. Records in `[L, materialized)` changed no page, or they would have a chain.
7. `persist_manifest` with that value (unchanged: write, sync, rename, sync namespace).
8. `report_retention` (unchanged; only after 7, C5).
9. Clear the doublewrite area (unchanged).
10. Bump `drain_epoch` and wake its waiters and the scheduler's paused slots (Section 7).

The fold (step 5) happens after the home sync and before the manifest, as `write_batch` marks pages clean today. That is what frees chain memory early. The pause is woken at step 10, after the manifest, so a waiter that wakes and finds a sticky flush failure sees a final answer.

**Why whole-scope batches (D6).** §6.3 defines `materialized` as "the lowest LSN that still has an unwritten record in any chain". A batch of only the oldest K pages would leave pages on disk *ahead* of the manifest's materialized LSN. CONTEXT.md's first invariant says on-disk pages are *exactly* the replay below the materialized LSN, because a heap insert names a segment and is routed by the segment's open page: an open page on disk that is ahead of the manifest makes recovery route the replayed record to the next page, so it lands twice. The chains branch's `routing_cursor` (C3) may already make routing robust to this, since it reads "the base from cache or disk, an evicted materialized page must count its on-disk fill", but that is not in the code this document can see.

So v1 takes the whole chained set of the scope as of one snapshot. It always fits: the page bound (`max_dirty_pages`, the number of pages with chains) stays within one doublewrite capacity, which `Config::validate` already enforces. The snapshot-exceeds-capacity refusal stays as the broken-invariant guard. With whole-scope batches, "oldest first" orders scopes, and within a scope every chain goes.

### 6.4. Partial batches, deferred

Partial batches would let a scope with a few very hot pages and many cold ones write only the hot ones. They need a proof, and a crash-suite cut, that recovery routes correctly when a home page is ahead of the manifest. Revisit when a profile shows whole-scope batches writing too much.

### 6.5. Law (FR-4)

Only the materializer and the explicit `flush` write pages, and both go through the flush gate and the same batch function. The inline flush of D1's fallback mode is a call to that same function from the ingest path, as today.

---

## 7. The chain-memory bound (FR-5)

### 7.1. Decision

| Mode | When | At the bound |
|---|---|---|
| **Background** | `start` was called (both tasks running) | **Pause**: the ingester stops at the record boundary, wakes the materializer as urgent, and waits for the drain epoch. |
| **Inline** (fallback) | no `start` (unit tests, tools, a store without an `Rt`) | **Inline flush**, today's `enforce_chain_bound` behavior. |

The mode is one `AtomicBool` set by `start`. Every existing suite opens the store without `start` and therefore runs the inline mode it runs today, unchanged. This mirrors the log store's staging (inline first, background later) and keeps the slice-1 path as a working, tested fallback, as the brief asks.

**Why pause in background mode.** The latency is about the same either way: the ingester waits for one batch (doublewrite write and sync, home write and sync, manifest write, sync and rename). But with the pause:

- the waiting task does no page-store write I/O on its own reactor (§6.1's "commits never wait for it" and §6.4's "a read never changes disk state", in spirit);
- several waiters (the scheduler's slot and readers of the same scope) share one drain instead of racing for the flush gate;
- the scheduler is never blocked: a paused scope just leaves the queue (D5), so other scopes keep ingesting during the drain. With inline flush on the scheduler task, one scope's flush would stall every scope's ingest, which breaks FR-2's fairness law.

**Latency bound.** A reader that hits a paused scope waits at most one materializer batch for that scope after the materializer picks it up. Because urgent scopes go first and the materializer re-checks urgency between batches, that is at most two batches. A batch of up to `max_dirty_pages` pages costs roughly `max_dirty_pages × 8 KiB × 2` bytes written plus four syncs. With the default 1024 pages that is about 16 MiB and four syncs, so a few milliseconds to tens of milliseconds on NVMe. That is the number §6.2 says the bound must be set against. The soft watermark (Section 6.1) exists so that this wait is the exception.

### 7.2. Hysteresis and admission

- **Pause** when, at a record boundary, `chain_records >= max_chain_records` or `chained_pages >= max_dirty_pages`.
- **Resume** when both are at or below 3/4 of their bound (`resume_fraction`, default 0.75). Without the gap, ingest and the materializer would alternate one record at a time.
- **Admission rule:** a record is always admitted when the scope has no chains. Otherwise a record that alone exceeds a bound would pause forever, since a full drain cannot make room for it. (A record touches a few pages; `max_dirty_pages >= 1` is already validated.)
- In practice a whole-scope batch empties every chain that ended at or below `L`, so after a drain the scope is far below the resume mark.

### 7.3. The wake

The materializer bumps `drain_epoch` after every batch (step 10), and after a batch that failed (so waiters see the failure instead of hanging). A waiter's protocol, after the log store's `pending::WaiterList`:

```text
loop {
    e = drain_epoch.load()
    lock state; if !over_resume_mark(scope) || flush_failed(scope): break
    register waker for epoch > e     // check-then-register under the WaiterList lock: no lost wakeup
    unlock; park
}
```

- **A reader** (pull path) that hits the bound releases its ingest gate, marks the scope urgent, waits as above, then takes the gate again and continues from `ingested`. It never waits while holding a gate.
- **The scheduler's step** that hits the bound returns `Paused`. The scheduler drops the rest of the chunk and the subscription (D5) and sets the slot to `Paused`. On the next epoch bump the materializer pushes each paused scope that is now below the resume mark into the ready queue; the scheduler resubscribes it from `ingested`.

### 7.4. Flush failure during a pause

If the scope's flush has failed (S19, sticky), its chains can never drain. Waiters wake on the failure's epoch bump and return the sticky flush error. The scheduler leaves the slot `Paused` permanently. Reads at or below `ingested` are still served from base plus chains, as today.

---

## 8. Task lifecycle and failure (FR-6)

### 8.1. Starting

```rust
impl<D: BlockDevice + 'static, P: RedoPlan + 'static> PageStore<D, P> {
    /// Starts the scheduler and the materializer on the calling core, through
    /// `rt`. Called once, after `open`. A second call is refused.
    pub fn start(self: &Arc<Self>, rt: Arc<dyn Rt>, cfg: BgConfig) -> Result<(), StoreError>;
}
```

- `start` takes `BgConfig` (Section 11) separately from `Config`, so that `open`'s signature and every existing test stay unchanged.
- Both tasks run on the calling core, as the log store's flusher does. A deployment that wants them on different cores can later split this into `start_scheduler` and `start_materializer`; nothing in the design depends on them sharing a core.
- The materializer uses its own core's `BlockHandle` (`dev.local()`), as §8 requires.
- `cascade-pagestore` gains a dependency on `cascade-rt-api` (the log store already has one).

### 8.2. Never pinning the store

Both tasks hold `Weak<PageStore>` and `Arc<BgShared>`.

- **No strong handle across a park.** The scheduler's step parks in `sub.next()` holding only the subscription (which holds the log store, not the page store; there is no cycle). The scheduler task itself parks on `BgShared`'s waker. The materializer parks on its waker or its timer. Each upgrades the `Weak` only for the work that follows a wake, and drops it before parking again.
- **`Drop` for `PageStore`** sets `BgShared::shutdown` and wakes both tasks. This is needed because an idle task has no timer (C8) and would otherwise never notice the drop, keeping its subscriptions and through them the log store alive forever. On waking, a task that sees `shutdown` or fails to upgrade drops its state and returns.

### 8.3. Errors never end a task

- A batch that fails sets the scope's sticky `flush_failed` (existing law), bumps the drain epoch and continues with other scopes. A failed scope is skipped by the materializer from then on.
- Subscription errors follow Section 4.4.
- A panic is not caught. A panicking task is a bug, and the tests below assert that none of the failure paths panic.

The rule behind both: a dead task strands every future waiter on every scope, which is worse than any single scope's failure.

---

## 9. Recovery (FR-7)

No new recovery step. `open` does what it does today: reads the manifest, finishes an interrupted batch, measures files, sweeps orphans. It sets each scope's `ingested = materialized`. `start` runs afterwards, and the scheduler's first reconcile subscribes every scope from its `ingested`, which is §6.6's "resubscribes from that LSN". Records between the materialized LSN and a page's on-disk LSN cannot exist under whole-scope batches (Section 6.3), and S17's skip covers redelivery anyway (C6).

The one crash cut the brief asks to confirm, "batch installed, manifest not yet advanced", is already in the crash matrix (it enumerates every operation of a flush, and the manifest write follows the home sync). The background tasks call the same batch function, so the matrix covers them. One new cut is added: a crash between the fold (step 5) and the manifest write, which is the only new in-memory step, to show that the fold has no on-disk effect.

---

## 10. Observability (FR-8)

`ScopeStats` gains:

| Field | Meaning |
|---|---|
| `lag_bytes` | `ingested − materialized`: §6.2's "the page store reports its lag" |
| `chain_records`, `chained_pages` | current chain memory against the two bounds |
| `paused` | at the bound, or permanently because the flush failed |
| `subscribed` | the scheduler has a running slot for it |
| `last_batch_pages`, `last_batch_lsn` | the last batch the materializer (or `flush`) wrote |

A new `PageStore::bg_stats()` returns store-wide counters: `scheduler_running`, `materializer_running`, `scheduler_wakes`, `steps`, `step_polls`, `batches`, `advances`, `pauses`, `resumes`. They are plain atomics updated by the tasks, so tests read them after pumping the rig, with no polling inside the tasks. `step_polls` is what the idle-cost test counts.

---

## 11. Configuration

`Config` is unchanged except for what the chains branch already added (`max_chain_records`). The background tasks take their own:

```rust
pub struct BgConfig {
    pub sched_budget_steps: usize,       // 16
    pub sched_budget_time: Duration,     // 500 µs
    pub materialize_interval: Duration,  // 20 ms, while any chain exists
    pub advance_interval: Duration,      // 1 s, advance-only manifest moves
    pub advance_lag_bytes: u64,          // 64 MiB
    pub soft_fraction: f32,              // 0.5 of either bound wakes the materializer
    pub resume_fraction: f32,            // 0.75 of either bound resumes ingest
    pub retry_min: Duration,             // 10 ms
    pub retry_max: Duration,             // 1 s
}
```

All are starting values to tune by benchmark. Validation: `0 < soft_fraction <= resume_fraction < 1`.

---

## 12. Dependencies to check before implementation

These are facts about code this document could not see, or log-store behavior that the page store now leans on.

1. **Subscriptions must wait passively.** On `main`, `StoreSubscription::next` calls `flush_until(scope, pos)` when it reaches the durable LSN ("waiting triggers a flush"). With the page store subscribed to every scope, a write-heavy scope's subscription sits at the tail and would force a log flush every time it catches up, which defeats the group-commit window and §5.4's rule that scopes with waiting commits go first. Now that the log store has a flusher task (on Kenneth's machine), the subscription should park on durable advances without urging a flush. **If the branch still calls `flush_until`, change that in the log store first.**
2. **One waker per park.** On `main`, each `Pending` poll of `next()` pushes a waker. The scheduler polls only on wake (Section 4.2), so this is safe, but a test should pin that an idle scope's waiter list does not grow across scheduler wakes.
3. **Chunk size.** The log store's subscription serves 1 MiB chunks, hard-coded. The quantum (D4) is one chunk, so this is the fairness unit. Making it the subscriber's choice (a `max_bytes` on `subscribe`) is a later, optional contract change.
4. **Per-record commit point** (Section 3): chain pushes and the `ingested` advance in one state-lock hold. Check on the chains branch.
5. **`routing_cursor` and disk-ahead pages** (Section 6.3): needed only for the deferred partial batches.
6. **The `Rt` fake.** The tests use the log store's `PumpRt` pattern. If it lives in `cascade-logstore/tests/`, copy the ~100 lines into `cascade-pagestore/tests/common/` (or lift it into `cascade-rt-api` behind a `fake` feature, which is the better home once two crates use it).

---

## 13. Invariants, checked

| | How this design keeps it |
|---|---|
| **C1** exact replay below materialized | Whole-scope batch from one snapshot at a record boundary; manifest after home sync; `materialized` recomputed in one hold after the fold (Section 6.3). |
| **C2** commit independence | Only `LogSource` is used; nothing on the commit path changes. Dependency 1 removes the one place where the page store's subscription could have pushed on the log flusher. |
| **C3** single-hold base + chain | Snapshot re-checks the predicate in its one hold after prefetching bases; the fold replaces base and trims the chain in one hold; reads are unchanged. |
| **C4** gate order | Steps and readers: ingest gate only, released before any pause. Materializer: flush then home, never ingest. Admin: all three in order. State lock never across an await. |
| **C5** promise 5 order | Unchanged batch function: home sync → manifest → `set_retained_from`. |
| **C6** S17 idempotence | Overlap rule skips already-ingested records; composing skips records the base carries; recovery resubscribes from `ingested = materialized`. |
| **C7** plan seam | One `ingest_records` for both paths; one batch function for materializer, `flush` and inline mode. |
| **C8** idle cost | Idle scope: one registered waker. Idle tasks: parked, no timers. Timers exist only while chains exist (materializer) or a scope is in backoff (scheduler). |

---

## 14. Tests

All new tests run on a manual-clock `Rt` (`PumpRt`: spawned futures are collected, `pump()` polls ready tasks until no progress, `advance(dur)` fires sleeps), over the real log store on `MemBlockDevice`. No executor, no wall clock.

| FR | Test |
|---|---|
| FR-1 | Attach, start, append through the log sink, pump: the scope's `ingested` advances with no `get_page` call. Detach: the slot and subscription are gone (`subscribed == false`), and a later append to another scope still flows. |
| FR-2 | Two scopes, one written continuously, one idle: both are subscribed; the written one advances; the idle one's `step_polls` stays at its initial poll across many pumps. A third scope whose ingest gate is held by a parked reader does not delay the written scope. Budget: with 100 queued chunks, one wake processes at most `sched_budget_steps` and re-queues itself. |
| FR-3 | Append via the sink only, pump: chains and `ingested` advance. Then read every page and compare byte for byte with a second store that only pulls. Overlap: a reader pulls ahead mid-stream, then the scheduler delivers the overlapping chunk: no double application (differential replay passes), and the scheduler resyncs. |
| FR-4 | Append N groups, never flush or read, advance the clock past `materialize_interval`, pump: pages are on disk, `materialized == ingested`, and with `report_retention` the log store's holder reports the value. Advance-only: heartbeat-only appends move the manifest no more than once per `advance_interval`. |
| FR-5 | Tiny bounds, one hot page: chain memory never exceeds the bound; the scope pauses, the materializer drains, ingest resumes, and the final pages equal the replay. Reader variant: a `get_page` above the paused point completes after the drain without itself writing (device write counter attributed to the materializer). Inline variant: the same workload without `start` keeps today's inline flush behavior. Admission: on a scope with no chains, a record that alone exceeds a bound is admitted (no permanent pause). |
| FR-6 | Drop the last strong handle while both tasks are parked and idle: both tasks finish on the next pump, and the log store's strong count falls back. Inject a sync failure: the scope is `flush_failed` and paused, waiters return the error, other scopes keep materializing, both tasks stay alive. Inject `Failed` from the subscription: backoff, then resume when the log scope reopens. |
| FR-7 | The existing crash matrix passes unchanged. New: crash after the fold and before the manifest; reopen, start, pump: pages equal the replay. New: crash while running with background tasks at random cuts (extend the 240-seed soak to start the tasks). |
| FR-8 | Stats reflect lag, pause, subscription and last batch at each step of the FR-4 and FR-5 tests. |
| Dep 2 | Idle scope's log-store waiter count stays at one across 100 scheduler wakes caused by another scope. |

Acceptance is the brief's: all existing suites unchanged (they run inline mode), new tests per FR, workspace gate and clippy clean, and `AI/CONTEXT.md` plus storage-layer-design.md §6.3's slice note updated to describe slice 2.

---

## 15. Implementation order

Each step leaves the workspace green.

1. **Extract `ingest_records` and `check_chunk`** from `ingest`; the pull path calls them. No behavior change; all suites pass.
2. **Batch function over chains**: snapshot with base prefetch and the C3 re-check, fold, recompute `materialized`, drain epoch bump. `flush` and inline mode call it. No behavior change visible to the suites.
3. **`BgShared`, `start`, `Drop`, the materializer task** (Sections 6, 8). FR-4 and FR-6 tests.
4. **The scheduler task**: slots, step futures, ready queue, reconcile, error table (Section 4). FR-1, FR-2, FR-3 tests. Requires dependency 1 to be settled.
5. **Pause mode**: hysteresis, admission, waiter protocol, reader and scheduler responses (Section 7). FR-5 tests.
6. **Stats** (Section 10) and the docs update.

---

## 16. Alternatives considered

- **A task per scope.** Simplest code, but §6.2 rejects it and it breaks C8: every attached scope would hold a task.
- **Polling every scope's `next()` once per pass** (the brief's sketch). Correct, but every idle scope costs a poll per pass, and on today's log store every poll of a parked subscription adds a waker to its waiter list. Poll-on-wake gives the same fairness for zero idle cost.
- **Subscriptions in `StoreState`.** Not expressible: `!Send` inside a `Send + Sync` object, and the pending future borrows the subscription.
- **Carrying a paused chunk's remainder.** Up to one chunk (1 MiB) of memory per paused scope, for nothing: the log store's recent-log cache serves the resubscribe.
- **Inline flush in background mode.** Makes the scheduler stall every scope during one scope's flush, and puts write I/O back on readers' reactors.
- **Mixed-scope batches.** Fewer syncs under many lightly written scopes, but needs a doublewrite format change, which is out of scope. The manifest already holds every scope in one block, so a later step can coalesce *advance-only* manifest moves of many scopes into one write without any format change.

---

## 17. Questions for Kenneth

1. **D6 (whole-scope batches).** Is the chains branch's routing already robust to a home page ahead of the manifest? If yes, partial oldest-K batches can come in now instead of later.
2. **Dependency 1.** Does the branch's `StoreSubscription::next` still call `flush_until`? If so, the change to park passively belongs in the log store before step 4.
3. **Pause latency.** Is "at most two batches, a few to tens of milliseconds" acceptable for a leader's miss at a recent LSN, or should the default bounds be smaller so that one batch is cheaper?
