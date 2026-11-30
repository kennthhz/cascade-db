# Page Store Background Ingest and Background Materializer

**Status:** Draft v0.2 for review, 2026-11-30. v0.2 applies the adversarial review against `main` at `ada0808` (Section 18): three correctness holes in the existing flush path that a background materializer turns from rare into routine, three load limits, and three corrections to v0.1's own claims.
**Implements:** storage-layer-design.md §6.1 to §6.3 and §6.6 (pagestore slice 2, the remainder after the redo-chains restructure).
**Brief:** Kenneth's work-item handoff of 2026-11-29 ("page store background ingest + background materializer"), referred to below as *the brief*. Its constraint names (C1 to C8) and requirement names (FR-1 to FR-8) are kept.
**Code baseline.** `main` at `ada0808` (2026-11-30): redo chains (`41c3b11`), the review fixes (`ada0808`), the log store's flusher task (`98c985b`) and waiter protocol (`2e23b22`). v0.1 was written against `d5d9874`, before those were pushed, and took their shape from the brief; v0.2 checks every claim against the code.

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
| D9 | Prerequisite fixes (v0.2) | Before background mode is turned on: **R1** the batch's LSN is captured in the same lock hold as the chain copy; **R2** the publish (chain trim + cache install) happens inside the home-gate hold; **R4** a batch never folds past the scope's lowest read floor. See Section 18. |
| D10 | Spurious `TooOld` for leader misses (v0.2) | **Kenneth to decide** (Section 18, R3). Recommended: the buffer pool retries a `TooOld` miss once at a freshly read durable LSN. |
| D11 | Scheduler sharding (v0.2) | One scheduler **per chosen core**, scopes assigned by hash. Still a shared scheduler, not a task per scope (§6.2). v1 may start with one shard; the assignment function exists from the start (Section 18, L3). |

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
2. **Snapshot, one state-lock hold, at a record boundary** (C1): `L = min(ingested, lowest read floor)` (R4); for every page with a chain, a copy of the chain records ending at or below `L`. Records past `L` stay pending. **`L` is captured in this same hold and is what the doublewrite header records** (R1). Today's `snapshot` reads `ingested` in a later lock hold, after composing, so with ingest running concurrently on another core the header names an LSN whose records are not all in the batch, and recovery's completion of that batch would skip them for good.
   - Bases need no re-check. Only the flush-gate holder publishes, so a chained page's base cannot change while the gate is held. A base that is not cached (`evict` keeps chained pages' bases, so this is rare) is loaded from disk, and the disk copy equals what publish last cached. (v0.1 proposed a prefetch and a C3 re-check here; the flush gate makes it unnecessary.)
3. Compose each page (`RedoPlan::apply_to_image` over its chain slice, S17 skips included) outside the lock.
4. `write_batch`: doublewrite, sync, home images and records, sync.
5. **Publish (fold), one state-lock hold taken *inside the home-gate hold*, before `install` releases the gate** (R2): for each batch page, set the cached base to the composed image with its page LSN, and remove the chain records the batch carried (`retain(c.start >= materialized_through)`, as today). Pages that gained records after the snapshot keep those as their new, shorter chain. Update `chain_records`, `chained_pages` and `head_since`. Today the trim runs after `install` has released the home gate. A routing cursor or reader that loads the just-installed image from disk in that window sees the new base with the untrimmed chain. `get_page` retries on its consistency predicate, but `routing_cursor` returns that pair as it is, counts the folded records' fill twice and mis-routes. Publishing under the home gate closes the window, because every disk load takes that gate. `routing_cursor` also gains `get_page`'s predicate as a second line of defense.
6. **Recompute** `materialized = min(lowest remaining chain start, ingested)`, read in one hold. Records in `[L, materialized)` changed no page, or they would have a chain.
7. `persist_manifest` with that value (unchanged: write, sync, rename, sync namespace).
8. `report_retention` (unchanged; only after 7, C5).
9. Clear the doublewrite area (unchanged).
10. Bump `drain_epoch` and wake its waiters and the scheduler's paused slots (Section 7).

The fold (step 5) happens after the home sync and before the manifest, as `write_batch` marks pages clean today. That is what frees chain memory early. The pause is woken at step 10, after the manifest, so a waiter that wakes and finds a sticky flush failure sees a final answer.

**Why whole-scope batches (D6).** §6.3 defines `materialized` as "the lowest LSN that still has an unwritten record in any chain". A batch of only the oldest K pages would leave pages on disk *ahead* of the manifest's materialized LSN. CONTEXT.md's first invariant says on-disk pages are *exactly* the replay below the materialized LSN, because a heap insert names a segment and is routed by the segment's open page: an open page on disk that is ahead of the manifest makes recovery route the replayed record to the next page, so it lands twice. `routing_cursor` on `main` does not make routing robust to this: it reads the open page's on-disk fill and adds the pending fill, and after a restart the chains are empty while the disk page already holds the replayed records.

So v1 takes the whole chained set of the scope as of one snapshot. It always fits: the bound check runs before each record is routed, so the number of chained pages never exceeds `max_dirty_pages`, which `Config::validate` keeps within one doublewrite capacity. Today's `snapshot` sorts oldest first and then **silently truncates** to `dw_capacity()`. Under R1 a truncated batch would again record an `L` whose records are not all in it, so the truncation becomes a **refusal** (the existing "snapshot exceeds the doublewrite capacity" sticky error). With whole-scope batches, "oldest first" orders scopes, and within a scope every chain goes.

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

These are log-store and page-store behaviors the design leans on, checked against `ada0808`.

1. **Subscriptions already wait passively** (v0.1 got this wrong). `StoreSubscription::next` calls `flush_until(scope, pos)` only when `pos` equals the durable LSN, and `flush_until` returns at once when `durable >= lsn`. So it never flushes, and the subscription parks on the waiter list. No log-store change is needed. A clean-up that removes the dead call would make this explicit.
2. **One waker per park.** On `main`, each `Pending` poll of `next()` pushes a waker. The scheduler polls only on wake (Section 4.2), so this is safe, but a test should pin that an idle scope's waiter list does not grow across scheduler wakes.
3. **Chunk size.** The log store's subscription serves 1 MiB chunks, hard-coded. The quantum (D4) is one chunk, so this is the fairness unit. Making it the subscriber's choice (a `max_bytes` on `subscribe`) is a later, optional contract change.
4. **Per-record commit point** (Section 3): chain pushes and the `ingested` advance in one state-lock hold. Confirmed in `ingest` on `main`.
5. **`routing_cursor` and disk-ahead pages** (Section 6.3): not robust today. Only the deferred partial batches would need it.
7. **The log store's recent-log cache is 16 MiB store-wide** (`DEFAULT_CACHE_CAP`). A page store lagging further than that reads the log from disk on the scheduler's core. This is expected under lag, and it is why lag is a reported metric (FR-8).
6. **The `Rt` fake.** The tests use the log store's `PumpRt` pattern. If it lives in `cascade-logstore/tests/`, copy the ~100 lines into `cascade-pagestore/tests/common/` (or lift it into `cascade-rt-api` behind a `fake` feature, which is the better home once two crates use it).

---

## 13. Invariants, checked

| | How this design keeps it |
|---|---|
| **C1** exact replay below materialized | Whole-scope batch (truncation refused) from one snapshot whose `L` is captured in the copy's hold (R1); manifest after home sync; `materialized` recomputed in one hold after the fold (Section 6.3). |
| **C2** commit independence | Only `LogSource` is used; nothing on the commit path changes. The subscription parks without flushing (Section 12, item 1). |
| **C3** single-hold base + chain | Bases are stable under the flush gate; the fold replaces base and trims the chain in one hold, inside the home gate (R2), so no disk load can pair a new base with an untrimmed chain; `routing_cursor` gains the predicate too. |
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
| R1 | Without background tasks, on today's code (so the test fails first): a `flush` whose snapshot awaits a disk load while a concurrent `catch_up` ingests more records; crash after the doublewrite sync; reopen; the replay check finds the records ingested during the await. |
| R2 | A hook in `install` that holds the task between the home-gate release and the trim, while a routing cursor on another task loads the just-installed open page: the routed page must equal the reference replay. Fails on today's code. |
| R3 | A buffer-pool miss that reads durable `D`, then the scheduler ingests past `D` and the materializer folds the page, then the miss calls `get_page(D)`. With the chosen fix the miss succeeds. |
| R4 | A reader registers floor `F`; records past `F` arrive; a batch runs: the page's base stays at or below `F`, and a read at `F` succeeds. |

Acceptance is the brief's: all existing suites unchanged (they run inline mode), new tests per FR, workspace gate and clippy clean, and `AI/CONTEXT.md` plus storage-layer-design.md §6.3's slice note updated to describe slice 2.

---

## 15. Implementation order

Each step leaves the workspace green.

0. **Prerequisite fixes on today's code** *(R1, R2 and R3 landed on `main` in `ed5ea5a`, `027a84d`, `e35af79` and `1152d0c`, each with a regression test proven by mutation; R4 is still open)*, each with its failing test first: R1 (capture `L` in the copy's hold, refuse truncation), R2 (publish inside the home gate, predicate in `routing_cursor`), R4 (cap `L` at the lowest read floor). These are bugs in the existing `flush` path that only concurrency exposes, so they land before anything runs concurrently by design.
1. **Extract `ingest_records` and `check_chunk`** from `ingest`; the pull path calls them. No behavior change; all suites pass.
2. **Batch function over chains**: snapshot, fold, recompute `materialized`, drain epoch bump. `flush` and inline mode call it. No behavior change visible to the suites.
3. **`BgShared`, `start`, `Drop`, the materializer task** (Sections 6, 8). FR-4 and FR-6 tests.
4. **The scheduler task**: slots, step futures, ready queue, reconcile, error table, shard assignment (Section 4, D11). FR-1, FR-2, FR-3 tests.
5. **Pause mode**: hysteresis, admission, waiter protocol, reader and scheduler responses (Section 7). FR-5 tests.
6. **Stats** (Section 10) and the docs update.

---

## 16. Alternatives considered

- **A task per scope.** Simplest code, but §6.2 rejects it and it breaks C8: every attached scope would hold a task.
- **Polling every scope's `next()` once per pass** (the brief's sketch). Correct, but every idle scope costs a poll per pass, and on today's log store every poll of a parked subscription adds a waker to its waiter list. Poll-on-wake gives the same fairness for zero idle cost.
- **Subscriptions in `StoreState`.** Not expressible: `!Send` inside a `Send + Sync` object, and the pending future borrows the subscription.
- **Carrying a paused chunk's remainder.** Up to one chunk (1 MiB) of memory per paused scope. Dropping it costs at most re-reading that one chunk on resume, which may come from disk because the log store's recent-log cache is only 16 MiB store-wide (v0.1 claimed the cache would always serve it). One chunk per pause is cheap next to a batch.
- **Inline flush in background mode.** Makes the scheduler stall every scope during one scope's flush, and puts write I/O back on readers' reactors.
- **Mixed-scope batches.** Fewer syncs under many lightly written scopes, but needs a doublewrite format change, which is out of scope. The manifest already holds every scope in one block, so a later step can coalesce *advance-only* manifest moves of many scopes into one write without any format change.

---

## 17. Questions for Kenneth

1. **R3 (spurious `TooOld` on leader misses).** Pick one: (a) the buffer pool retries a `TooOld` miss once at a freshly read durable LSN (recommended: no contract change, and the retry always succeeds unless another fold races it); (b) a leader read mode on `get_page` that means "the newest version, at least `at_lsn`"; (c) the materializer never folds a page past the durable LSN as last read by any reader. Option (c) cannot close the race, because the pool reads the durable LSN before the page store hears about the read.
2. **L2 (sync amplification).** Accept per-scope batches for the single server and measure, or plan a doublewrite format v2 with multi-scope batches before the multi-tenant managed service?
3. **Pause latency.** Is "at most two batches, a few to tens of milliseconds" acceptable for a leader's miss at a recent LSN, or should the default bounds be smaller so that one batch is cheaper?
4. **R4 (read floors).** Confirm that a batch must not fold past the lowest registered read floor. `set_read_floor` is recorded today but not honored, which is harmless only while nobody folds concurrently with a reader that registered one.

---

## 18. Adversarial review (v0.2)

The review was done against `main` at `ada0808`, looking for (a) correctness under concurrent load and (b) disagreement with storage-layer-design.md and the architecture. The pattern behind most findings is the same: the background materializer runs concurrently with ingest *by design*. Today a flush runs either inline under the ingest gate or from the housekeeper, so ingest and flush of one scope rarely overlap, and the existing flush path has holes that only that overlap exposes.

### 18.1. Correctness

**Status (2026-11-30):** R1, R2 and R3 are fixed on `main` (`1152d0c`), as is R5 (the `get_page` retry yields). R4 is still open.

| # | Severity | Finding | Fix (in this design) |
|---|---|---|---|
| **R1** | Data loss after a crash | `snapshot` copies the chains in one lock hold, releases the lock, composes every page (awaiting a disk load for any uncached base), and only then reads `ingested` in a later hold. That value is what `write_batch` puts in the doublewrite header. Ingest on another core can run at any point between the two holds, even with no await, and the records it adds sit in live chains, not in the batch. A crash after the doublewrite sync and before the manifest makes recovery complete the batch and set `materialized = ingested = header LSN` (`recover`, step 2). Those records are never replayed. The same happens if `snapshot`'s silent truncation to `dw_capacity()` ever fires. | Capture `L` in the copy's hold, record `L` in the header, and refuse truncation (Section 6.3, step 2; D6). |
| **R2** | Mis-route (layout diverges from the replay; duplicate after restart) | `install` releases the home gate and only then does `write_batch` trim the chains and cache the new base. A `routing_cursor` on another core that misses the cache in that window loads the new disk image (its `slots` were just updated, so `may_be_on_disk` is true) and pairs it with the untrimmed chain. Unlike `get_page`, the cursor has no consistency predicate, so it counts the folded records' fill twice. The miss is possible because a fresh page that went into the batch has no cached base until the publish. | Publish inside the home-gate hold, and add the predicate to `routing_cursor` (Section 6.3, step 5). |
| **R3** | Spurious errors under write load | The buffer pool's miss reads `durable_lsn(scope)` and then calls `get_page(at = D)` (`cascade-bpm`, `page` and `page_mut`), with no retry on `TooOld`. If the scheduler ingests past `D` and the materializer folds the page before the compose, the base's page LSN is above `D` and the read fails `TooOld`. Today folds happen only at the bound or from the housekeeper. With a 20 ms cadence on hot pages this becomes routine. For a leader the newer page is the right answer anyway, because its pool never holds a page whose changes are not durable. | Kenneth to choose (Section 17, question 1). Recommended: one pool retry at a fresh durable LSN. |
| **R4** | Contract violation | `set_read_floor` promises that versions at or above the floor stay readable (§4.5). Any fold to `L` above a registered floor makes reads between the floor and `L` fail `TooOld`. Inline flush already ignores floors; a background materializer makes it continuous. | `L = min(ingested, lowest floor)` (Section 6.3, step 2). Chain records past `L` stay pending, which the existing `materialized_through` trim already supports. |
| R5 | Spin | `get_page`'s consistency retry loops without an await when the page is cached, so during the R2 window a reader on another core spins on the state mutex. R2's fix removes the window; the loop should still `yield` on retry. | Note for the implementation. |

### 18.2. Load

| # | Finding | Consequence | Recommendation |
|---|---|---|---|
| **L1** | The **home gate is store-wide** and `install` holds it across every write and sync of the batch's home phase (each touched file's sync and a `sync_namespace`). | With a materializer running continuously over many scopes, the gate is held a large share of the time. Every disk read in the store waits behind it: reader misses and the routing cursor's evicted-page loads, for every scope. A reader on scope A waits for scope B's syncs. | Per-file (or per-segment) home gates before background mode is used multi-tenant. CONTEXT.md already names this as the narrowing to do if a profile cares; the background materializer is that profile. |
| **L2** | **Sync amplification.** One batch is one scope, one doublewrite area serves the whole store, and each batch costs 1 doublewrite sync, 2 syncs per touched segment, a namespace sync, 2 for the manifest and 1 to clear the doublewrite: at least 6 syncs. | Materialization throughput is bounded by batches per second, not bytes. With many lightly written scopes, each batch writes a few pages for 6+ syncs. A round over 1,000 active scopes costs thousands of syncs, so the cadence cannot be met, lag grows and pauses spread. | Cheap now: skip `sync_namespace` in `install` when no file was created; drop the doublewrite-clear sync (recovery already ignores a batch below the manifest's LSN, and an equal one is idempotent to redo); coalesce advance-only manifest moves across scopes. Larger: multi-scope batches (doublewrite format v2), Section 17, question 2. |
| **L3** | **One scheduler core and one store-wide state mutex.** Every scope's decode and route runs on one task, and `routing_cursor` clones the open page's 8 KiB image under the store-wide mutex for every record. | Aggregate ingest is capped at what one core can route. The mutex is shared with every reader and with the materializer's publish, and its hold time includes an 8 KiB copy per record. | Shard the scheduler by scope across the chosen cores (D11), still a shared scheduler per §6.2 and §8's "cores chosen at boot". Have `routing_cursor` return the open page's fill (parsed header) instead of the image. Move to a per-scope state lock before background mode carries production load. |
| L4 | **A pause moves pressure from memory to the log disk.** A paused or slow scope keeps its retention holder back, and the log store's low-water mark fails data appends for **every** scope on the stream (§5.4, item 7). | A slow page store for one scope can fill the shared log disk and stop other scopes' commits, which is the noisy-neighbor problem §1.1 exists to prevent. | Report page-store lag through the log store's holder lag (`retention_holders`) and rely on §4.4 promise 6's size limit when it is built. Until then, alert on `lag_bytes`. |

### 18.3. Consistency with the architecture

- **§6.4, "a read never changes disk state":** kept. Reads compose into a copy, and in background mode a paused reader waits for the materializer instead of flushing.
- **§6.2, "a leader's miss at a recent LSN then waits for ingest to catch up":** in background mode it can also wait for one or two batches (Section 7.1). That is consistent with §6.2's own sizing note, which is why the soft watermark exists.
- **§8, "background work runs as tasks on cores chosen at boot":** one scheduler on one core fits the letter but caps throughput (L3). The sharded scheduler fits it better.
- **§2.4 and §5.3, "an idle scope holds no task and no timer":** this design keeps it. The log store's own flusher does not quite: it wakes every window (300 µs) even with nothing staged. That is store-wide, not per scope, so it does not break §5.3's letter, but it is a steady cost on an idle server. The page store deliberately does not copy that pattern (D7), which is why it needs the `Drop` wake.
- **§4.5 read floors:** see R4.

### 18.4. Corrections to v0.1

1. v0.1 said the subscription forces log flushes at the tail. It does not (Section 12, item 1).
2. v0.1 put a prefetch and a C3 re-check in the snapshot. The flush gate makes bases stable, so both are gone (Section 6.3, step 2).
3. v0.1 said the recent-log cache would serve every resubscribe. It is 16 MiB store-wide (Section 16).
4. v0.1 assumed the chains branch might already tolerate pages ahead of the manifest. It does not (Section 6.3), which confirms D6.
