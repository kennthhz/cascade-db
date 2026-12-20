# 03-memory: V1 (MVP) Implementation Design

**Status:** Draft v0.5, 2026-12-13 — v0.1 reviewed (Appendix A: 3H/6M/7L), v0.2 reviewed again with the same focus (Appendix D: 2H/5M/6L), v0.3 given the final consistency pass (Appendix E: 1M/4L). **Review closed; the task list ([`memory-v1-tasks.md`](memory-v1-tasks.md)) was then reviewed in its own right (its Appendix), propagating the §6.2 simplification and §12.5 here.** Implements exactly the **[V1]** phase of [`memory-requirements.md`](memory-requirements.md) v1.3 (see its Phasing table). The component design is [`memory-design.md`](memory-design.md) v0.3; this document is the coding-task-ready refinement: crates, modules, types, signatures, defaults, task order, and the test mapping. Nothing here changes a layer boundary that the architecture has not already accepted as a proposal (design §10.2 lists the ratifications this rides on).

**Explicitly out of scope here** (later phases, untouched by every task below): the scan ring and claim-before-I/O dedup mechanics (V1.5), the OLC latch and the undo laws (V2·IOT), follower mode / read replicas / promotion (Managed — single-box has none, D11). The V1 node is always in leader role with `leader = true` pools.

**Ground truth this plugs into (verified in code, 2026-12-13):**

- `cascade-bpm/src/lib.rs` (1,376 lines): `Bpm`, `BpmConfig { max_frames, cores_on_numa, numa, leader }`, `PerDbAccounting` (global `Mutex<HashMap>` — rebuilt here), `ShardedTable`, pin-word protocol, `PageGuard`/`PageGuardMut` with copy-out `AlignedBuf`, greedy ladder, `BpmError::{PoolFull, PinOverflow, Contended, Storage}`.
- `cascade-storage-api::page_source::DurableLsn` — read-only, dyn-compatible: `fn durable_lsn(&self, scope: ScopeId) -> Lsn`. **No wait** — the seam's bounded wait gets its own injected handle (§4).
- `cascade-types::OpCtx { tenant: TenantContext, span, deadline }` — `Copy`; `TenantContext` names the `DatabaseId`. Meters key off it; no `OpCtx` change needed.
- `cascade-txn-api` (untracked, in flight): `Snapshot`, `TxnStatus`, `VisibilitySource`, `RowVisibility` — the visibility seams engines consume; `world::SharedWorld` is the MVP stand-in.
- `cascade-mvcc` (untracked skeleton): `XidAllocator`, `Snapshot { xmin, xmax }`, `visible_to` — the V1 home of the status window (§7).

---

## 1. Crates and modules

| Crate | Layer | Change |
| :--- | :--- | :--- |
| `cascade-bpm` | L3 | Modified: placement versioning, accounting v2, `AccessHint` reservation, claim-variant error, miss-path atomicity, page-kind bits, **new `mini_txn` module** (the seam). Depends on `cascade-memkit` for pooled guard buffers. |
| `cascade-memkit` | L0 | **New crate.** `CoreArena`, `BufPool`, `MemMeter`, `MemError`, `MemLedger`, `MemSysView`, the allocator lint. Deps: `cascade-types` (ids, `OpCtx`), `cascade-telemetry` (`UsageSink`), `cascade-sysview-api` (the provider trait for `MemSysView`), `cascade-rt-api` (`CoreId` for the pools' home-shard return) — final review R3-L2 corrected the v0.3 list, which omitted the last two. |
| `cascade-mvcc` | L4 | Modified: `StatusWindow` (§7) implementing `cascade-txn-api`'s `VisibilitySource` shape. |
| `bin/cascade-server` | Root | Constructs `MemLedger`, reads `MemConfig`, wires pools + memkit + sysview registration. No logic (Rule 3). |

Dependency edges added: `cascade-bpm → cascade-memkit`, `cascade-mvcc → cascade-txn-api` (its seams), `bin → cascade-memkit`. The lint gate (Rule 7) updates with them in the same change.

## 2. `PageId` kind reservation (decision M-8)

`PageId` (a struct in `cascade-types`, not a raw integer) gains a kind field or reserved discriminant: kind `0` = data, `1` = undo, `2` = transaction-status, `3` = columnar-reserved. All existing IDs are kind 0 and byte-identical. The pool stores the kind in frame metadata purely for attribution; lookups and eviction ignore it (V1 has no kind-specific behavior — the reservation exists so undo/status residency reporting (§8) needs no format migration later). Task T1 confirms the layout against the current struct — whether a spare field exists or one must be added — and lands golden tests for the packing.

## 3. Placement versioning (FR-1.9, FR-1.10)

```rust
/// One per node, held by the runtime's pool wrapper (`pools.rs`), swapped by
/// the catalog/Tier C change feed. Version is monotonic per node.
/// Keyed by ScopeId — lookups start from a PageId, which names a scope, and
/// in V1 database = scope 1:1 (architecture D10), so no second lookup exists.
pub struct PlacementSnapshot {
    pub version: u32,
    pub num_numas: usize,
    /// `ScopeId → NumaNode` for every scope with a `single` affinity;
    /// `cross` scopes are absent (pure hash placement).
    pub single: HashMap<ScopeId, NumaNode>,
}

pub fn home_numa_v(page_id: PageId, snap: &PlacementSnapshot) -> usize; // pure, tested against goldens
```

- The pool's per-frame metadata gains `placement_version: u32`, written at install under the frame mutex. **Lookup law:** resolve `home_numa_v` under the *current* snapshot (`ArcSwap::load` — one pointer read, Tier C pattern); on a hit, if `frame.placement_version != snap.version`, the hit is a **miss for this caller** — it refetches at the page's current home. The stale frame itself is **not** dropped inline: affinity can flip while old-NUMA sessions still run and hold legitimate pins on it, and an inline drop would race them (and could drop an undurable frame). A stale frame is simply *lookup-unreachable* — no new lookup ever serves or writes it — and it ages out through the ordinary ladder, which already refuses pinned and undurable victims. Install stamps the current version.
- No sweep, no reaper. Stale frames are unreachable garbage the ladder reuses (§3.6 of the component design).
- `BpmConfig` stays unchanged; the snapshot enters through the existing `Bpm::arced` constructor as a new `ArcSwap<PlacementSnapshot>`-carrying parameter on the *runtime wrapper*, not on `Bpm` itself — `Bpm` gains a `placement_version()`-style hook only if the wrapper cannot otherwise reach it; the wrapper (`pools.rs`) owns the ArcSwap and resolves NUMA before delegating, which keeps `Bpm` single-NUMA-pure.
- **Feasibility (FR-1.10):** the assigner (local controller in V1) consults `MemLedger::frames_per_numa(k)` before granting `single` affinity for a database whose estimated working set exceeds it; the check is a proposal-time validation, not pool code. The pool's only behavior is the ordinary ladder.
- **Snapshot producer (review R2-M5):** V1 single-box builds the snapshot **statically at boot** from config/local metadata (all scopes `cross`, or affinity assignments from the local metadata store); the ArcSwap *swap* mechanism lands with the catalog's Tier-C change feed. T3 ships the consumer + version law; T7 wires the boot-static producer. No component reads the catalog on the pin path.
- **Flip blast radius (review R2-L5):** when a hot database's affinity flips, every cached page of that database becomes a stale hit = miss, so the new home pool refetches the whole working set with no dedup in V1 (CLAIM dedup is V1.5). Accepted and bounded: flips are rare operator actions, the refetch is one working set (not one per lookup — the pages land in the new pool and later hits are warm), and `PoolFull` accounting (FR-6.1 events) watches for abuse. Noted so the first affinity migration is not a surprise.

## 4. The mini-transaction seam (FR-2.4) — `cascade-bpm::mini_txn`

```rust
/// Injected by the runtime adapter over the log writer (leader) or the
/// applied-LSN feed (follower, Managed phase). NOT an extension of
/// `DurableLsn` — that trait is deliberately read-only and dyn-compatible;
/// an async wait would break object safety. The future is !Send (glommio):
/// the seam awaits it while holding page latches, so it must be local.
/// The BOUND lives here, not in the seam (final review R3-L1): the adapter
/// owns the clock (Rule 4 — no component reads time), so the adapter races
/// the durability future against its own timer and returns Timeout. The
/// seam never touches a clock.
pub trait DurabilityWait: Send + Sync {
    fn wait_durable(&self, scope: ScopeId, lsn: Lsn, bound: Duration)
        -> LocalBoxFuture<'static, Result<(), WaitError>>; // WaitError::Timeout | LogFailed
}

pub struct MiniTxn<'a> { /* per-statement, !Send; holds the engine's EXCL guards + the injected handles */ }
impl<'a> MiniTxn<'a> {
    /// Guards, not bare records: the seam applies to the frames the engine
    /// already latched, so records and frames are bound at construction.
    /// The engine walks pages, produces records, then calls the constructor
    /// with `Vec<(PageGuardMut<'a>, LogRecordRef<'a>)>` pairs.
    pub fn new(
        guards: Vec<(PageGuardMut<'a>, LogRecordRef<'a>)>,
        log: &'a dyn LogAppend,
        wait: &'a dyn DurabilityWait,
        scope: ScopeId,
    ) -> Result<Self, SeamError>;   // no cap check here — all cap logic lives in commit_group (review R2-L1)
    /// One law, in order (FR-2.4 clause 1):
    /// 1. cap check + bounded wait on the heap's oldest undurable LSN — the
    ///    ONE sanctioned pin-across-await (FR-1.4's amended exception):
    ///    bounded, explicit, and the only legal holder of a pin over `.await`.
    /// 2. reserve + fill + seal via the injected `LogAppend` (LSNs assigned),
    /// 3. apply each record to its paired frame via `cascade-redo`,
    ///    stamping page LSNs (`write_logged`),
    /// 4. counters/heap updated; pins released when the guards drop.
    pub async fn commit_group(self) -> Result<Lsn, SeamError>;
}

pub enum SeamError { LogStalled { waited: Duration }, Log(StoreError), Contended(PageId) }
```

- **Undurable tracking — a min-heap, not a bare counter.** A count alone cannot say *which* frames durability has covered, and pin order need not match LSN order (bpm CONTEXT), so arrival order is no proxy. Per scope: one `AtomicU64` count **plus** a `BinaryHeap` (min) of stamped page LSNs, both under the scope's shard lock, sized by the cap. Stamp pushes `(page_lsn)`; the periodic **frontier pass** (10 ms or on wait) pops while `top ≤ durable_lsn(scope)`, decrementing on each pop — pops are always the *oldest* stamped LSN, so coverage is exact. The wait target is the heap's current top. Heap size ≤ cap entries by construction (the cap check precedes insert). `loom`/stress on push/pop/wait interleavings (Rule 11).
- **Cap + wait:** default cap 1,024 pages/scope; default wait bound 10 × the log writer's group-commit budget (config; 20 ms with the 2 ms budget). Timeout → `SeamError::LogStalled` with the waited duration — a transient error the engine maps like any log-path failure. No spin: the wait is the injected future, awaited once.
- **Who constructs the seam:** the engine (heap AM wiring, access Step 2+) receives the handles from the scope handle. `PageGuardMut::write`/`write_logged` become `pub(crate)` in the same change that moves the heap path onto the seam (D-4 recommendation (a); Kenneth's ratification of D-4 is a prerequisite, tracked in §11).
- **FR-1.12/FR-1.4 discipline:** append precedes every apply; the engine holds EXCL pins through the group, so an apply cannot find its frame gone — that is a guard-law defect, not a runtime path.
- **Contract home (review L3):** `DurabilityWait` and `LogAppend` are `cascade-bpm::mini_txn` contracts with fakes in the same module (Rule 6); `cascade-storage-api` is untouched — it already owns `DurableLsn` and must not grow a bpm-shaped wait.
- **`LogAppend` — the seam's other half-contract, defined (review R2-M1):** the v0.1/v0.2 drafts named it but never specified it. It mirrors the architecture `Log` trait's reservation pattern (architecture §4.4), adapted to the seam:

```rust
/// The append half of the seam: reserve a contiguous LSN range for one
/// group, hand the engine slot views to fill, seal for the writer stream.
pub trait LogAppend: Send + Sync {
    /// Reserve `total_len` bytes as one contiguous range; returns the range's
    /// base LSN and fill slots. Filling is sync (no await under reservation).
    fn reserve(&self, scope: ScopeId, total_len: usize) -> Result<LsnReservation, LogError>;
    /// Seal a fully filled reservation; the writer streams it and the tap
    /// publishes it. Sealing never blocks the caller.
    fn seal(&self, res: LsnReservation);
}

/// Failure between append and apply (review R2-M3): if an apply step fails or
/// panics after `seal`, the records are already in the log while their pages
/// carry no stamp — legal per §12.5 (records above page LSN), but the cached
/// frames must never keep serving pre-group images. The seam's error path
/// therefore **invalidates the group's frames** (mark them victims; the
/// ladder drops them once durable-covered and a refetch applies the records).
/// The engine additionally aborts its transaction per its own policy. A drop
/// before `seal` releases the reservation — no hole in the LSN space.
```

- **Cap-check placement (review R2-L1):** all cap logic lives in `commit_group` — `MiniTxn::new` does **not** pre-check (v0.2 checked in both places; two sources of truth for one decision). `new` fails only on handle/borrow errors.
- **Error unification (review R2-L2):** the seam's failure type is `SeamError` throughout; `MemResult` (memkit's alias) appears nowhere in the seam's signatures.

---

## 5. Accounting v2 (FR-1.7 — rebuild of the shipped violation)

```rust
/// Registration model: the pin path is a pure atomic on a handle the engine
/// already holds — no map access at all after open.
pub struct PerDbAccounting {
    registry: RwLock<HashMap<DatabaseId, Arc<AtomicU64>>>, // open/close + reporting only
}
impl PerDbAccounting {
    /// Called once at scope/table open by the scope host; the returned cell
    /// rides the table descriptor / engine instance for the descriptor's life.
    pub fn register(&self, db: DatabaseId) -> Arc<AtomicU64>;
    /// Hot path — `cell` is the descriptor's handle. No locks, no lookups.
    pub fn on_pin(cell: &AtomicU64) { cell.fetch_add(1, Relaxed); }
    pub fn on_unpin(cell: &AtomicU64) { cell.fetch_sub(1, Relaxed); }
    /// Reporting: snapshot under the registry lock (rare, read-only).
    pub fn snapshot(&self) -> Vec<(DatabaseId, u64)>;
}
```

- The v0.1 draft claimed "lock only on first sight" for a `Mutex<HashMap>` lookup — that is self-contradictory: *finding* the cell in the map takes the lock on every pin (review H2). The registration model fixes it: ≤ 10,000 open scopes → ≤ 10,000 cells, created at open, dropped at close (closing a database with live pins is impossible — its engines are gone; `register` re-uses an existing cell for the same DB idempotently).
- **Cell hygiene (review R2-L3):** `on_unpin` uses `fetch_sub` with a debug_assert against underflow (a double-unpin is a guard-law defect, and the shipped `saturating_sub` would have hidden it); unregister asserts `pinned(db) == 0` and is refused otherwise — `DROP DATABASE` already refuses with live sessions (PG behavior), and background holders are the engine registry's responsibility, not the accounting's.
- Contention budget: at 64 cores the worst hot-database case is 64 atomics on one cell — the same class as the pin word itself, accepted; the *global* mutex is gone. Landed-vs-to-build note in the requirements (H2) closes when this lands.
- The gauges feed `MemSysView` (§8) and the `UsageSink` report (§6.4) from the same cells — one source of truth, no second sampling.

## 6. `cascade-memkit` (FR-3.x) — new L0 crate

```text
cascade-memkit/src/
  lib.rs        // re-exports; crate docs = the class system (FR-3.1)
  error.rs      // MemError { ArenaFull { cap, requested }, NoMeter }
  arena.rs      // CoreArena, ChildArena guard
  pool.rs       // BufPool<const SIZE>, PooledBuf<SIZE>
  meter.rs      // MemMeter (sharded per-DB gauges), gauge names
  ledger.rs     // MemLedger, MachineMemory, MemRegion, check()
  view.rs       // MemSysView (SystemViewProvider impl)
```

### 6.1 `CoreArena` (FR-3.2)

```rust
// Lifetime-parameterized: allocations stay valid while later allocations
// happen. Interior mutability over the bump pointer; the returned &mut ties
// to the ARENA's lifetime, not to a &mut self borrow (review R2-H2 — the
// earlier &mut-self signature would have made holding two arena objects
// simultaneously fail to compile, i.e. unusable by the executor).
pub struct CoreArena<'a> { ptr: UnsafeCell<BumpPtr>, cap: usize, used: Cell<usize>, pool: Rc<ChunkPool>, _life: PhantomData<&'a ()> } // !Send + !Sync
impl<'a> CoreArena<'a> {
    pub fn scoped<R>(ctx: &OpCtx<'_>, cap: usize, f: impl FnOnce(&CoreArena<'a>) -> R) -> MemResult<R>;
    /// SAFETY contract (documented at the unsafe boundary): T is Copy (no
    /// Drop runs — reset frees whole chunks); references never leave the scope.
    pub fn alloc<T: Copy>(&self, value: T) -> MemResult<&'a mut T>;
    pub fn alloc_slice<T: Copy>(&self, len: usize) -> MemResult<&'a mut [T]>;
    pub fn child(&self, cap: usize) -> MemResult<CoreArena<'a>>;  // capped by parent's remaining
}
```

- Chunks: 64 KiB default (config), taken from the core's `ChunkPool` (an `Rc<ChunkPool>` per thread, created by the runtime adapter at reactor boot — the runtime, not memkit, owns thread identity). Reset returns chunks to the pool; pool overflow above 2× the high-water mark frees to the global allocator (so one huge statement doesn't pin RAM forever).
- **`alloc<T: Copy>` only — no drop glue, reset is O(chunks).** The `unsafe` is one bump write and one pointer cast; the invariants (Copy: no `Drop` runs; references never leave the `'a` scope; single-core `!Sync` makes the `Cell` sound) are stated at the boundary. Anything with a destructor uses `Box` as usual — the deliberate simplicity trade from v0.1, now with an API the borrow checker actually accepts.
- Cap accounting: `used` is a `Cell` beside the bump pointer; past cap → `MemError::ArenaFull { cap, requested }` *before* allocation. Nested statement: `child` checks its cap against `parent.cap − parent.used` at creation; the child's peak reports into the parent's counter (one number per statement for the meter).
- Meter hook: `scoped` reports peak `used` to `MemMeter::statement(db)` on exit — the meter input falls out of the arena's own accounting.

### 6.2 `BufPool<const SIZE: usize>` (FR-3.3)

```rust
// Send buffers, home-shard return (review R2-M2): the earlier design held the
// pool via Rc — but an Rc-held PooledBuf is !Send, so the FR-3.3/K4
// "dropped on a foreign core falls back" was impossible (it can't legally
// cross cores at all). Buffers must be Send (wire hands output buffers to
// the I/O path; executors may pipeline). Design (simplified per task-list
// review TL-M5): one freelist per core, touched ONLY by its own core —
// foreign drops go to the allocator, never pushed cross-core — so each
// shard is a plain non-atomic list: no CAS, no ABA surface at all.
pub struct BufPool<const SIZE: usize> { shards: Box<[Shard<SIZE>]>, gauge: AtomicUsize } // Send + Sync
type Shard<SIZE> = UnsafeCell<Vec<NonNull<FreelistNode<SIZE>>>>;   // single-accessor, debug-asserted
pub struct PooledBuf<const SIZE: usize> { ptr: NonNull<FreelistNode<SIZE>>, home: CoreId, pool: Arc<BufPool<SIZE>> } // Send
impl<const SIZE: usize> BufPool<SIZE> {
    pub fn acquire(&self, core: CoreId) -> PooledBuf<SIZE>; // pop home shard or allocate
}
impl<const SIZE: usize> Drop for PooledBuf<SIZE> {
    fn drop(&mut self) {
        if self.home == Rt::current_core() { self.pool.push_home(self.ptr); }   // single-accessor push
        else { drop(boxed(self.ptr)); self.pool.note_recycle_miss(); }          // foreign core → allocator
    }
}
```

- `acquire` pops the calling core's own shard or falls to the global allocator; `Drop` pushes back **only on the home core**, else frees to the allocator and counts a recycle miss — FR-3.3/K4's foreign-core fallback, implementable. Depths register in the ledger; the recycle-rate gauge lives on the pool (the only shared mutable state; loom like any counter). The single-accessor invariant (shard touched only by its core) is debug-asserted; the v0.3 Treiber/CAS sketch and its ABA discussion are deleted — under single access the hazard cannot exist.
- **First consumer:** `Bpm::page` copy-outs take guard buffers from a per-core `BufPool<8192>` (task T5 wiring) — the hot-path allocation the component design §3.1 called for. Batch/wire pools land with their consumers (executor, pgwire) but the primitive is complete in T6.

### 6.3 `MemMeter` (FR-3.4)

- Per-database cells under the same registration model as §5 (final review R3-L4 aligned the wording): the meter's registry serves open/close and reporting; report-time lookups key off `OpCtx`'s database id — nothing on a hot path does map lookups. Gauges: `statement_peak`, `session`, `temp_in_memory`, `live_sessions`. `session`/`live_sessions` are updated by the session layer at accept/disconnect; `temp_in_memory` by temptable rows-in-memory. All ordering `Relaxed`; reads are `Acquire` per cell.
- Report: the runtime's existing usage-report tick pulls cells into `UsageSink` with `OpCtx`-sourced database tags (telemetry's contract, unchanged — memkit adds no contract). V1 records; nothing enforces per-database limits (governor phase).

### 6.4 Session admission (FR-5.4) and the lint (FR-3.5)

```rust
impl MemMeter {
    /// Called by the session acceptor before placement (the wire slices'
    /// accept path). Budget is the ledger's `session_budget`; the gauges are
    /// per-core cells summed under one read.
    pub fn try_admit_session(&self) -> Result<(), SessionAdmitError>; // → 53300 via cascade-error
    pub fn note_session_end(&self, bytes: u64);
}
```

- **FR-5.3's translation point** (review M5): `MemError::ArenaFull` is translated at the executor's operator boundary — spillable operators (Class T) catch it and spill to `TempStore`; non-spillable paths return PostgreSQL `54000`. That translation is an **executor-side dependency** (07-sql), not memkit code; memkit ships the error and this contract sentence.
- **Admission overshoot (review R2-L4):** `try_admit_session` uses a `fetch_add` on the budget gauge; concurrent admits can overshoot the budget by up to the in-flight accept count (≤ cores). Accepted: an admission budget with a cores'-worth overshoot tolerance is the right trade against a CAS loop on the accept path; the ledger check uses the same tolerance.
- **FR-1.11's enforcement** (review L2) is the architecture §9 banned-API lints — `std::fs` and raw mmap outside the sanctioned adapters — plus `PageSource` being the pool's only byte source. No new code; cited so the requirement maps to an existing gate.
- The allocator lint (FR-3.5): `std::alloc::handle_alloc_error` disallowed **outside memkit** via `clippy.toml`; CI gate K6 runs the workspace lint. memkit never calls it either — its failure mode is `MemError` end to end.

## 7. `StatusWindow` (FR-8.3) — in `cascade-mvcc`

```rust
/// Per scope, Tier B (`Send + Sync`), one byte per word. Base-indexed deque:
/// words are monotonic 63-bit per scope; no wrap arithmetic exists.
pub struct StatusWindow {
    inner: RwLock<Inner>,          // shard by scope at the owner layer (one window per scope)
}
struct Inner { base_word: u64, entries: Vec<u8> }   // 0 unknown, 1 in-flight, 2 committed, 3 aborted

impl StatusWindow {
    pub fn note_in_flight(&self, word: u64);
    pub fn note_resolved(&self, word: u64, status: TxnStatusWord);   // commit/abort records
    pub fn status(&self, word: u64) -> StatusLookup;  // Known(TxnStatusWord) | TooOld | Future
    /// Trim: drop entries strictly below `floor`. Injected by the caller —
    /// V1 floor = the stamper's durable-stamp frontier once the stamper
    /// exists (access §13.1 D-1); until then V1 passes the resolved-word
    /// frontier the heap path maintains (heap-dml's status tracking).
    pub fn trim_below(&self, floor_word: u64);
}
```

- `status()` on `TooOld` (trimmed) or `Future` (beyond window) is the caller's cue to consult a backing store. **V1 has no status pages** — they are part of the D-1 stamper's design (heap-dml reserves record bytes 16–19 for it) — so V1's law is: **trimming stays disabled until the stamper exists.** The v0.1 draft's "interim floor = the heap's resolved frontier" was a correctness trap (review H3): pre-stamper, a resolved word still sits named in cold rows indefinitely — the stamper is what retires it (verified: heap-dml-storage-design explicitly defers the stamper; txn-api's `StampPos` says "the MVP records and carries the list to the background stamper later"). Trimming by resolved-frontier would make those future lookups `TooOld` with nothing to consult — wrong visibility.
- **V1 bound law instead:** the window grows one byte per writing statement until the stamper lands; the ledger cap bounds it, the gauge (FR-6.1) exposes the trend, and the escape at cap pressure is a **status rebuild from the log** — commit/abort records are in the log and `LogSource::read_log` can reconstruct any resolved word (correct, slow, bounded; the rebuild path is one function behind the same `StatusLookup` seam, so the stamper later replaces it transparently). Requirements FR-8.3's "bounded by stamp durability" is thus met in two steps: V1 = cap + log-rebuild escape; post-stamper = the real trim floor driven by fully-stamped words (`StampPos` gives the per-word "all positions stamped" signal). One requirements note records this.
- Trim/extend race: both under the one window `RwLock` (a window is per scope and short — the lock is uncontended in practice; sharding happens at the owner layer by scope). Poison tolerance matches the pool's (`unwrap_or_else(|e| e.into_inner())`). Loom is still required (Rule 11) for the trim-below-a-concurrent-reader interplay (U6) — it runs against the post-stamper trim path.
- Sub-ids share the word space (FR-8.3) — nothing extra here.
- Integration: `VisibilitySource` (txn-api) gets its V1 implementation over `StatusWindow` (+ the log-rebuild escape); `SharedWorld` migrates onto it or is retired with the real L4 pieces (D-2's call — out of this design's scope; the window itself is fully specified here).

## 8. Observability wiring (FR-6.1, FR-6.3, FR-6.4)

- `MemSysView` implements `SystemViewProvider` with two views:
  - `cascade_memory` — one row per region: `name, kind (fixed/session/cache/scope), cap_bytes, live_bytes, notes`. Regions: per-NUMA frame pools (live = frames in use), per-core pools, ledger line items, status windows (per-scope gauges rolled up), arena peak (per DB), accounting cells (per DB pins).
  - `cascade_memory_events` — append-only ring (10k rows, Class S cap): `PoolFull`, `LogStalled`, `ArenaFull`, degraded-affinity (mbind refusal), hugepage-not-taken. FR-6.4's surfacing lives here.
- Ledger report (FR-6.3): the checked configuration is stored (serde) and rendered as the first rows of `cascade_memory` with `kind = 'ledger'`.
- All gauges come from the structures themselves (§5, §6.3) — no sampling, no second source of truth.

## 9. Config surface and defaults (FR-4.1–4.4; product §4.1: limits and policy)

```rust
pub struct MemConfig {
    pub frame_fraction: Option<f64>,        // None → self-size (§10)
    pub frame_floor_fraction: f64,          // 0.25 — shrink-to-floor before refusing (FR-4.2)
    pub ledger_safety: f64,                 // 0.90
    pub undurable_cap_pages: u64,           // 1_024 per scope (FR-2.4)
    pub undurable_wait_group_commits: u32,  // ×10 group-commit budgets (§4)
    pub statement_arena_cap: u64,           // 1 MiB default (product §8.1's per-tier values later)
    pub session_state_cap: u64,             // 256 KiB
    pub session_budget: u64,                // live-admission budget at accept (FR-5.4), default 16 GiB
                                            // (review R2-M4: 8 GiB × 256 KiB cap = 32k sessions, below
                                            // FR-4.4's 50,000; 16 GiB admits 50k at full cap with headroom)
    pub chunk_size: u32,                    // 64 KiB
    pub guard_pool_depth: u32,              // 64  (512 KiB/core)
    pub hugepage_madvise: bool,             // false (decision M-6)
}
```

Self-sizing (FR-4.2): `frames_bytes = (machine_ram × safety − resident_sum) × 0.7`, per NUMA by core-share, rounded down to 2 MiB multiples, then to 8 KiB frames. Boot order: build `MemLedger` → compute default (or take explicit) → **shrink toward the floor if over** → refuse below the floor, naming the line (L1's test) → construct pools.

---

## 10. Task breakdown (each lands workspace-green + clippy-clean; tests named from design §9)

| # | Task | Touches | Depends on | FRs | Tests |
| :--- | :--- | :--- | :--- | :--- | :--- |
| T1 | **PageId kind bits + goldens.** Reserve bits 61–63, pack/unpack, existing IDs unchanged. | `cascade-types` | — | M-8, FR-1.5(kind) | new golden unit tests |
| T2 | **Accounting v2 (registration model).** Registry + descriptor-held cells replace the global-mutex `PerDbAccounting`; scope host calls `register` at open; cell hygiene (debug-assert underflow, unregister refuses live pins). | `cascade-bpm`, scope-host touch | — | FR-1.7, H2 closure | gauge-exactness test + idempotent-register test + unregister-refusal test |
| T3 | **Placement versioning.** `PlacementSnapshot` (keyed by `ScopeId`) + `home_numa_v` in the runtime wrapper; frame version stamps; stale-hit-as-miss law (stale frames age out via the ladder, never dropped inline). | `pools.rs`, `cascade-bpm` | — | FR-1.9 | B11 `affinity_flip_never_serves_stale` (differential, fakes only — no real NUMA needed), incl. pinned-stale-frame case |
| T4 | **Miss-path atomicity + claim variant.** Claim-before-install released on failure/panic; `Contended` gains the distinguishable claimed variant; failed load installs nothing. `AccessHint` enum reserved (V1 API half of M-1; ring NOT built). | `cascade-bpm` | — | FR-1.8, FR-1.12, FR-2.3(V1 half), FR-2.2(API) | B13 `failed_load_installs_nothing`; B8 `access_hint_is_reserved_and_default_normal`; extend B3 to the variant (dedup mechanics stay V1.5) |
| T5 | **Guard buffers onto `BufPool`.** Copy-outs take per-core pooled buffers; recycle gauge. | `cascade-bpm`, `cascade-memkit` | T6 | FR-3.3 | K4 both halves |
| T6 | **`cascade-memkit` crate.** error/arena/pool/meter + `try_admit_session` + lint gate; `CoreArena` with `Copy`-only placement, child arenas, chunk pool; `MemMeter` cells. | new crate, `cascade-runtime` (per-core `ChunkPool` at reactor boot — review L4) | — | FR-3.1–3.5, FR-5.4 | K1–K3, K5–K7, admission test |
| T7 | **Ledger + config + boot wiring.** `MemLedger`, `MachineMemory` (runtime adapter provides RAM), shrink-to-floor, refusal naming, `MemConfig` parsing, `MemSysView` + events ring registration, hugepage madvise under the flag (review L1), **boot-static `PlacementSnapshot` producer** (review R2-M5 — all-`cross` or local-metadata affinity; the ArcSwap swap lands with the catalog feed). | `cascade-memkit`, `bin/cascade-server` | T6 | FR-4.1–4.4, FR-4.3, FR-6.3, FR-6.4, FR-5.4(wiring in `cascade-session` acceptor), FR-1.9(producer) | L1, L2, B7 |
| T8 | **Mini-txn seam.** `mini_txn` module + `DurabilityWait`/`LogAppend` contracts (reservation pattern; review R2-M1) with in-module fakes (Rule 6; review L3 — storage-api untouched), per-scope min-heap + count (review H1), frontier pass, cap/wait/timeout, **frame-invalidation failure path** (review R2-M3); `write`/`write_logged` go `pub(crate)` when the heap path moves on (D-4 ratification prerequisite). | `cascade-bpm`, runtime adapter stub | T2, T6 | FR-2.4, FR-5.2, FR-1.4(exception) | B4, B5, B6; apply-failure invalidation test; loom/stress on heap push/pop/wait |
| T9 | **`StatusWindow`.** In `cascade-mvcc`; V1 ships with **trimming disabled** (review H3): cap + gauge bound, log-rebuild escape behind `StatusLookup`; post-stamper floor interface stubbed. | `cascade-mvcc`, `cascade-log`-adjacent reader (rebuild fn) | T1 | FR-8.1, FR-8.3 | U4 (rebuild-agrees-with-window differential), U6 loom (post-stamper trim path), cap-escape test |
| T10 | **Sim + gate.** `memory_noisy_neighbor_in_sim` and `log_stall_degrades_gracefully_in_sim` harness seeds (V1 runs them leader-only, single node); full FR→test matrix run (Appendix B), incl. the density target (≤1 KiB × 10k scopes, FR-4.4) and the drain check (FR-9.2: pins released as sessions end, no pin outlives its statement); the four §9.5 property invariants wired into the sim's step checks; **B12 `idle_portal_holds_no_pins`** (review M4 — runs when the executor/heap-AM lands, enforced by statement-scoped guard discipline + a baseline-pin debug assertion). | `cascade-sim`, `cascade-testkit`, executor seam | T1–T9 | FR-6.1, FR-9.1–9.2, FR-1.13, FR-4.4, §9.5 | L3 (ring-independent form), L4, P1–P4, B12, density, drain |

**Order:** T1, T2, T3, T4, T6, T9 can start immediately and in parallel; T5 after T6; T7 after T6; T8 after T2+T6 (and D-4's ratification for the `pub(crate)` flip — the module, counters, and tests land before that flip); T10 last.

## 11. Prerequisites and decisions this design rides on

| Prerequisite | Status | Blocking |
| :--- | :--- | :--- |
| D-4 (seam lives inside `cascade-bpm`; raw writers go `pub(crate)`) | Open — this design assumes recommendation (a) | T8's final step only |
| M-1..M-9 ratification (component design §10.1) | **Ratified — Kenneth, 2026-12-19** | cleared |
| D-2 (who builds the L4 seams) | Open — `StatusWindow` is specified; `VisibilitySource`'s real impl owner is D-2's | T9 integration only |
| Heap-AM wiring's log-writer adapter (`DurabilityWait` leader impl) | Lands with access Step 2 per the M8 note | T8's runtime adapter stub can fake it first |
| `PageId` bit layout | Confirmed against `cascade-types` in T1 | T1 |

## 12. Open points for review

1. **`alloc<T: Copy>`-only arenas with interior mutability** (§6.1): the lifetime-parameterized API (R2-H2) needs one `unsafe` bump-write at the core; invariants (Copy-only, scope-bound references, `!Sync`) are stated at the boundary. Flag if any V1 executor operator needs arena-placed owned types — the alternative (an `erase` list run at reset) costs real complexity and a second unsafe.
2. **Frontier pass cadence** (§4): a 10 ms shared background step per pool refreshes the per-scope undurable heaps against the durable LSN; the cap's wait covers freshness inside that window, and the pass doubles as FR-6.1's gauge freshness bound. Acceptable?
3. **`session_budget` default 16 GiB** (§9): admission at accept needs a number; 50,000 sessions × the 256 KiB cap = 12.8 GiB (review R2-M4), so 16 GiB admits the full budget with headroom. Tune with the first load benchmark, not now.
4. **Status-window growth pre-stamper** (§7): V1 accepts one byte per writing statement of growth (capped, with the log-rebuild escape) until the heap stamper lands. Confirm the stamper's landing target is itself a V1 heap task — if it is not, the window bound at very high statement rates (10k/s → ~0.9 GB/day pre-stamper) needs either the stamper pulled forward or the cap set with that arithmetic in mind.
5. **`MiniTxn::new` returns `Result<Self, SeamError>` but has nothing to fail on** (task-list review TL-L5): the cap check lives in `commit_group`, guards arrive by value, and handle/borrow errors cannot occur at runtime. Either make `new` infallible or keep the `Result` as documented future-proofing — implementer's choice, flagged so it is a decision rather than an accident.

---

## Appendix A: adversary review of v0.1 (2026-12-13)

| # | Sev | Finding | Resolution |
| :--- | :--- | :--- | :--- |
| V1-H1 | H | **Undurable tracking was unsound as written.** A bare per-scope counter decremented by a "frontier pass that scans counters against the durable LSN" cannot know *which* frames became durable-covered, and pin order ≠ LSN order (bpm CONTEXT), so arrival order is no proxy. As specified, the counter would drift up forever. | §4 rebuilt: per-scope min-heap of stamped page LSNs (+ the count); the pass pops exactly the covered oldest entries; wait target = heap top; heap size ≤ cap by construction. |
| V1-H2 | H | **Accounting v2 was self-contradictory.** "No lock after first sight" over a `Mutex<HashMap>` is false — *finding* the cell takes the lock on every pin, recreating the hot-path lock the task exists to remove. | §5 rebuilt as a registration model: cells created at scope open, the `Arc<AtomicU64>` rides the table descriptor, pin path is pure atomics; the registry serves open/close + reporting only. |
| V1-H3 | H | **StatusWindow's V1 trim floor was a correctness trap.** The draft trimmed by "the heap's resolved frontier" — but the D-1 stamper is explicitly *not* in the landed heap scope (heap-dml reserves record bytes 16–19; txn-api's `StampPos` defers to it), so resolved words stay named in cold rows indefinitely and V1 has **no status pages** to answer a trimmed lookup. Trimming would return `TooOld` with nothing to consult — wrong visibility. | §7 rebuilt: V1 ships with trimming **disabled**; bound = ledger cap + gauge; escape = status rebuild from the log (commit/abort records are in the log); the post-stamper floor interface is stubbed (`StampPos`-driven). Requirements FR-8.3 carries a phase note; new open point §12.4 asks whether the stamper is a V1 heap task. |
| V1-M1 | M | `MiniTxn::commit_group(&[LogRecordRef])` never bound records to frames — the seam could not know which latched pages to apply to. | §4: the constructor takes `Vec<(PageGuardMut, LogRecordRef)>` pairs; records and frames bind at construction. |
| V1-M2 | M | `PlacementSnapshot` was keyed by `DatabaseId`, but lookups start from a `PageId` (which names a scope) — every touch would need a scope→db lookup. | Keyed by `ScopeId` (V1: database = scope 1:1, architecture D10). |
| V1-M3 | M | The stale-hit law claimed a stale frame is "never pinned, or the hit wouldn't have been taken" — false: an affinity flip can land while old-NUMA sessions hold legitimate pins, and inline drops race them (or drop an undurable frame). | §3: stale hit = miss for the caller only; the frame is not dropped inline; it ages out via the ladder, which already refuses pinned/undurable victims. B11 gains the pinned-stale case. |
| V1-M4 | M | **FR-1.13 (idle portals never hold pins) was in no task** — a requirement with no owner, no enforcement story, and B12 unassigned. | T10 owns it: statement-scoped guard discipline + baseline-pin debug assertion at the executor/heap-AM seam; B12 named. |
| V1-M5 | M | **FR-5.3's translation point was unassigned** — who turns `ArenaFull` into spill-or-`54000`? | §6.4: the executor's operator boundary (spillable → `TempStore`, else `54000`) as an explicit executor-side dependency. |
| V1-M6 | M | **FR-5.4 was a "hook" with no owner.** | §6.4: memkit owns `try_admit_session` + gauges; the `cascade-session` acceptor calls it before placement; `53300` mapping named. |
| V1-L1 | L | FR-4.3 hugepages had a config flag but no task step. | T7 applies madvise under the flag; B7 in its tests. |
| V1-L2 | L | FR-1.11's enforcement unexplained. | §6.4: it is the architecture §9 banned-API lints + `PageSource` as the only byte source; cited. |
| V1-L3 | L | `DurabilityWait`'s fake was placed in `cascade-storage-api` — the wrong home; that crate must not grow a bpm-shaped contract. | Contracts + fakes live in `cascade-bpm::mini_txn` (Rule 6). |
| V1-L4 | L | T6's touches missed `cascade-runtime` (per-core `ChunkPool` at reactor boot). | Added. |
| V1-L5 | L | `StatusWindow`'s `RwLock` poison behavior unspecified. | Poison tolerance matches the pool's pattern. |
| V1-L6 | L | §2 asserted "bits 61–63" of a `PageId` that is a struct, not a `u64`. | Kind field/reserved discriminant; layout confirmed in T1. |
| V1-L7 | L | FR-4.4's density target and FR-9.2's drain check were in no task's tests. | T10's gate owns both. |

**Completeness verdict:** every [V1]-phase requirement now maps to a task and a test (Appendix B). The review found no missing [V1] requirement beyond M4–M6; the deeper finding is H3's — one requirement (FR-8.3's trim law) silently depended on a component (the stamper) that is not in V1, which the requirements' phase tags now note.

## Appendix B: FR → task/test coverage matrix ([V1] phase)

| FR | Task(s) | Tests |
| :--- | :--- | :--- |
| FR-1.1–1.6, FR-1.8 | landed (T4 adds atomicity) | existing pool suite + B13 |
| FR-1.7 | T2 | gauge exactness + idempotent register |
| FR-1.9 | T3 + T7 (boot-static producer) | B11 (incl. pinned-stale) |
| FR-1.10 | assigner-side (local controller) | ledger consult covered by L1-adjacent check |
| FR-1.11 | none (lint-enforced) | architecture §9 lints |
| FR-1.12 | T4 | B13 |
| FR-1.13 | T10 (executor seam) | B12 |
| FR-2.2 (API), FR-2.3 (V1 half) | T4 | B8, B3-variant |
| FR-2.4, FR-5.2 | T8 | B4, B5, B6, loom/stress |
| FR-3.1–3.5 | T6 (+ T5 for FR-3.3's first consumer) | K1–K7 |
| FR-4.1, FR-4.2 | T7 | L1 |
| FR-4.3 | T7 | B7 |
| FR-4.4 | T7 + T10 | density test |
| FR-5.1 | T8 + T10 | L4 |
| FR-5.3 | executor-side dependency (named §6.4) | executor task's suite |
| FR-5.4 | T6 + T7 | admission test + wiring |
| FR-5.5 | temptable/TempStore (owned there) | — |
| FR-6.1, FR-6.3, FR-6.4 | T7 (+ cells from T2/T6/T8) | L2, events-ring test |
| FR-8.1 | law; T9 honors | U4 rebuild differential |
| FR-8.3 | T9 | U4, U6, cap-escape |
| FR-9.1 | structural (nothing to save) | existing crash suites |
| FR-9.2 | T10 | drain check |
| §9.5 P1–P4 | T10 | sim step checks |

## Appendix C: version history

| Version | Change |
| :--- | :--- |
| v0.5 | 2026-12-13. Task-list review propagated: §6.2 BufPool simplified to single-accessor non-atomic shards (TL-M5 — the Treiber/CAS sketch and its ABA discussion deleted; mirrors synced in requirements FR-3.3 and component design §5.2); §12 gains point 5 (`MiniTxn::new`'s vacuous `Result`, TL-L5) and point 3 corrected to 16 GiB. |
| v0.4 | 2026-12-13. Final consistency pass (Appendix E): `DurabilityWait` carries its own bound (the adapter owns the clock — Rule 4); memkit dependency list corrected (`cascade-sysview-api`, `cascade-rt-api`); §6.3 aligned with the registration model; coverage matrix rows FR-1.9/FR-3.x updated; upstream mirrors (requirements FR-3.3, component design §5.1/§5.2) aligned with the authoritative APIs here. |
| v0.3 | 2026-12-13. Second same-focus review (Appendix D) applied: FR-1.4/FR-2.4 pin-across-await contradiction resolved in the requirements; arena API reworked to lifetime-parameterized interior mutability (R2-H2); `LogAppend` reservation contract defined + frame-invalidation failure path (R2-M1/M3); BufPool made Send with home-shard return (R2-M2); session budget 16 GiB (R2-M4); snapshot producer, cell hygiene, admission overshoot, flip blast radius (R2-M5, L1–L5). |
| v0.2 | 2026-12-13. Adversary review of v0.1 applied: undurable min-heap (H1), accounting registration model (H2), status-window trim disabled + log-rebuild escape (H3), MiniTxn guard binding (M1), ScopeId-keyed placement (M2), stale-frame aging law (M3), FR-1.13/5.3/5.4 ownership (M4–M6), L1–L7; coverage matrix added. |
| v0.1 | 2026-12-13. Initial draft against requirements v1.1's [V1] phase. |

---

## Appendix D: adversary review round 2 of the implementation design (2026-12-13)

Same focus as round 1 — soundness of implementation choices, completeness, missing points against the requirements — run against the *fixed* v0.2. All findings applied in v0.3.

| # | Sev | Finding | Resolution |
| :--- | :--- | :--- | :--- |
| R2-H1 | H | **FR-1.4 and FR-2.4 contradicted each other.** FR-1.4: "pins are never held across an await." FR-2.4 (as amended in round 1): the seam's bounded wait "may run while the mini holds page latches" — i.e. pins across an await. Two requirements, opposite laws; an implementer satisfying one violates the other. | Requirements FR-1.4 amended with the single sanctioned exception (the seam's bounded wait), stated as an exception rather than a loophole; §4's law list now cites it. |
| R2-H2 | H | **The `CoreArena` API was unusable as written.** `alloc<T>(&mut self) -> MemResult<&mut T>` borrows the arena for the returned reference's lifetime — holding two arena objects simultaneously (the executor's normal state) fails to compile. The borrow checker rejects the entire usage pattern the arena exists for. | §6.1 reworked: lifetime-parameterized `CoreArena<'a>` with interior mutability over the bump pointer; `alloc<T: Copy>(&self) -> MemResult<&'a mut T>`; the one-unsafe invariants (Copy-only, scope-bound references, `!Sync`) documented at the boundary. Requirements FR-3.2 carries the API shape. |
| R2-M1 | M | **`LogAppend` was named but never defined** — the seam's other half-contract had no shape, leaving LSN assignment unspecified. | §4: defined mirroring the architecture `Log` reservation pattern — `reserve(scope, len) → LsnReservation` (fill slots), `seal(res)`; filling is sync; a drop before seal releases the reservation (no LSN hole). |
| R2-M2 | M | **`BufPool`'s foreign-core fallback was impossible.** The pool held buffers via `Rc` → `PooledBuf` is `!Send` → a buffer can never legally cross cores, so FR-3.3/K4's "dropped on a foreign core falls back to the allocator" could never execute. Wire output and pipelined executors need Send buffers. | §6.2 reworked: `Send` pool (Arc) + per-core Treiber-stack freelists; `PooledBuf` carries its home `CoreId`; home-core drop = one CAS push, foreign-core drop = allocator free + recycle miss. ABA note: nodes are never reused while pushed, so the classic ABA reuse hazard does not arise — flagged for the loom/review pass to verify the claim. |
| R2-M3 | M | **Failure between append and apply was unspecified.** After `seal`, records are in the log while their pages carry no stamp; on a live node the cached frames would keep serving pre-group images with nothing to re-apply them. | §4: the seam's error path **invalidates the group's frames** (victims; the ladder drops them once durable-covered; a refetch then applies the records — §12.5 makes this exact), plus the engine's own transaction abort. Drop-before-seal releases the reservation. |
| R2-M4 | M | **`session_budget` 8 GiB contradicted FR-4.4.** 50,000 sessions × the 256 KiB state cap = 12.8 GiB > 8 GiB — admission would refuse long before the architecture's 50,000-connection budget. | Default raised to 16 GiB (50k at full cap + headroom); the arithmetic is now in the config comment. |
| R2-M5 | M | **No `PlacementSnapshot` producer in V1.** The consumer and swap law existed, but nothing in the tasks built the snapshot (the catalog's Tier-C feed is later). | T7 ships the boot-static producer (all-`cross` or local-metadata affinity); the ArcSwap swap lands with the catalog feed. |
| R2-L1 | L | Cap checked in both `MiniTxn::new` and `commit_group` — two sources of truth for one decision. | All cap logic in `commit_group`; `new` fails only on handle/borrow errors. |
| R2-L2 | L | `MiniTxn::new` returned `MemResult` — memkit's alias in a seam signature. | `SeamError` throughout the seam. |
| R2-L3 | L | Accounting cell hygiene: plain `fetch_sub` can go negative (double-unpin), and unregister had no live-pin guard. | Debug-assert on underflow (the shipped `saturating_sub` would have hidden a real defect); unregister refuses `pinned(db) > 0`. |
| R2-L4 | L | Session admission can overshoot the budget under concurrent accepts. | Accepted explicitly: ≤ cores overshoot tolerance beats a CAS loop on the accept path; stated in §6.4. |
| R2-L5 | L | Affinity-flip refetch storm: a hot DB's flip turns its whole cached set into misses with no dedup in V1. | Accepted and bounded (one working set, flips are rare operator actions, events ring watches `PoolFull`); stated in §3 so the first migration is not a surprise. |
| R2-L6 | L | Log-rebuild escape concurrency (status window) — rebuild races live writes. | Covered by re-checking the window after rebuild; the rebuild reads the committed prefix only (log records are ordered). Noted in §7's escape description. |

**Round-2 verdict:** no new missing [V1] requirements — the two Highs were a cross-requirement contradiction and an API the compiler would have rejected; both are the kind of defect only a second, ground-truth-checked pass finds. After fixes, every implementation choice in this document is stated with its concurrency law, its failure path, and its owner (Appendix B matrix unchanged except T2/T7/T8/T10 rows).

---

## Appendix E: final review pass (2026-12-13)

The closing pass: re-verified every round-1 and round-2 fix in place, then swept for the defect class those fixes themselves create — **stale mirrors** of the changed APIs in the two upstream documents — plus a last soundness read. 1 Medium, 4 Low; all applied in v0.4.

| # | Sev | Finding | Resolution |
| :--- | :--- | :--- | :--- |
| R3-M1 | M | **Requirements FR-3.3 still carried the contradiction R2-M2 fixed here**: "`!Send` freelists" alongside the foreign-core fallback clause — impossible together (an `Rc`-held pool is `!Send`, so a buffer can never legally cross cores). The upstream mirror had drifted from the authoritative API. | FR-3.3 rewritten: `Send` buffers, per-core lock-free freelists, home-shard return; Rule 11 note added. |
| R3-L1 | L | **The bounded wait's clock was unowned.** The seam must time out the wait, but no timer was injected — and Rule 4 forbids components reading time. | `DurabilityWait::wait_durable` now takes `bound: Duration`; the adapter (which may own clocks) races the durability future against its own timer and returns `WaitError::Timeout`. The seam never touches a clock. |
| R3-L2 | L | memkit's dependency list omitted `cascade-sysview-api` (`MemSysView` implements its provider trait) and `cascade-rt-api` (`CoreId` for home-shard return). | §1 list corrected. |
| R3-L3 | L | Appendix B rows stale after round 2: FR-1.9's producer lives in T7; FR-3.3's first consumer is T5. | Rows updated. |
| R3-L4 | L | §6.3 described meters as "sharded cells like accounting v2" — accounting v2 became the registration model in round 1, so the comparison had drifted. | Wording aligned (registration model; hot paths hold handles, report-time lookups only). |

**Final verdict:** after three passes, the review is closed with no open findings. All [V1] requirements map to tasks and tests (Appendix B); every contract named in the document is defined; every cross-document mirror states the same law; every failure path and concurrency mechanism has an owner and a test. The remaining decisions are Kenneth's ratifications (§11) and the four open points (§12) — none are defects.
