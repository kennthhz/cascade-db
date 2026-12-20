# Cascade DB Memory Component: the page cache, working memory, and the ledger

**Status:** Draft v0.4, 2026-12-13, for review by Kenneth. Not implemented. Requirements now lead this document — see [`memory-requirements.md`](memory-requirements.md) (v1.3, phase-tagged, thrice-reviewed); the V1 coding design is [`memory-v1-design.md`](memory-v1-design.md) (v0.4, twice-reviewed + final pass). This document designs the memory component of Cascade DB as a whole: the page cache (`cascade-bpm`), the working-memory kit for everything that is not a page, the boot-time ledger that proves a configuration fits the machine, and the memory laws that the index-organized engine's undo design imposes. It answers three questions Kenneth posed: whether to adopt a PostgreSQL-style shared buffer pool; whether to pre-allocate memory regions for dynamic working memory or rely on Rust's allocator; and how memory management changes when the default engine is index-organized with an undo log instead of PostgreSQL-style multi-version tuples.

**Sources this document builds on.** The architecture of record is [`docs/architecture-design.md`](../../../docs/architecture-design.md) (the page cache is §4.4, its durability rules storage §12.5, the density and budgets §2.4 and §6). The product definition is [`docs/product-definition.md`](../../../docs/product-definition.md) (§4.1 self-sizing cache and bounded undo, §4.6 no-pooler connections, §8.1 per-database accounting). The runtime state tiers are runtime-architecture §4. The engine semantics are [`crates/05-access/AI/engine-semantics.md`](../../05-access/AI/engine-semantics.md) §1 (IOT and undo). Version-word stamping is access layer §13.1 (register D-1, accepted 2026-11-27). The implemented pool is `crates/03-memory/cascade-bpm` (ADR-0003, T6.2, M8) and its context is [`cascade-bpm/AI/CONTEXT.md`](../cascade-bpm/AI/CONTEXT.md).

**Where this document lands in the tree.** The layer map has no memory layer of its own: the page cache sits at L3 (`cascade-pagecache`, implemented as `cascade-bpm`), and everything else memory-shaped is either L0 tooling or a component's internal affair. This document proposes one new L0 crate, `cascade-memkit`, and a set of laws the other designs adopt; it changes no layer boundaries (§10 lists the architecture changes for ratification).

---

## 1. What "the memory component" is

No single component manages memory in Cascade DB, and this document does not propose one that does. A central allocator or a PG-style `MemoryContext` tree would fight the ownership system that already manages lifetimes, and Rule 2/3 (contracts, composition roots) give every component its budget as a constructor parameter. What the system needs instead is five things, each small:

1. **The page cache** — `cascade-bpm`, already built: one pool per NUMA node, sharded page table, single-word pin states, durable-LSN drop-eviction, no write-back. This document does not redesign it; it adds the four pieces it still lacks (§3).
2. **Working memory** — every byte that is not a page: parse trees, plans, executor operators, row batches, session state, temporary-table rows, sort and hash spill buffers. Owned by Rust; accounted by a small kit (`cascade-memkit`, §5).
3. **The ledger** — a boot-time arithmetic that names every pre-allocated region and every cap, sums them, and refuses a configuration that does not fit the machine (§6). The ledger is how the budgets of architecture §6 (50,000 connections, 10,000 open scopes, restart independent of data size) are enforced rather than hoped for.
4. **Admission and backpressure laws** — what happens under memory overload: who waits, who spills, who errors. One law per pressure source (§3.4, §5.4).
5. **The undo-shaped laws** — what the index-organized engine changes about all of the above (§7).

The scope-density rule of architecture §2.4 governs everything below: an idle scope holds memory for its metadata only. The per-scope fixed footprint target in this design is **under 1 KiB** of resident memory for an idle scope (§8), which is what makes 10,000 open scopes a boot-time number and not a run-time worry.

## 2. Decisions already made (this document does not reopen them)

| Decision | Where made | Consequence here |
| :--- | :--- | :--- |
| One shared pool per NUMA node, not one cache per core | ADR-0003; architecture D1 | Core sets (§4.8) require every core of a scope's set to reach its pages without messaging. Per-core caches are dead. |
| The pool is a read cache; compute never writes pages | storage §12.5; product §4.2 | No write-back, no dirty eviction, no bgwriter, no checkpointer, no full-page images. Eviction is a drop. |
| A page whose LSN is above the durable LSN is never evicted; unlogged-modified frames are never evictable in v1 | storage §12.5 M8 | The only eviction constraint is the undurable window; its backpressure is designed in §4.4. |
| Guards are copy-outs (owned 8 KiB `AlignedBuf`, one memcpy per touch) | bpm CONTEXT | v1 keeps it (§3.1); the OLC latch replaces it on the btree path (§3.1). |
| Version words are stamped after commit; status entries retire once stamps are durable | access §13.1, register D-1 | The in-memory status table is a bounded cache of pending stamps, never a history (§7.4). |
| Big operators spill to `TempStore`; temp tables spill when over a budget | architecture §4.3, §4.6 | Spill is the answer to "what if the sort is bigger than RAM"; admission caps are the answer to "what if every session does it at once". |

## 3. Question 1: a shared buffer pool like PostgreSQL?

**Verdict: shared, yes — already decided and built; PG-style, no, in every respect that defines PG's buffer manager.** The useful comparison is not shared-vs-per-core (settled: D1) but what the pool's *job* is. PostgreSQL's buffer manager is the system of record: pages are read into it, changed in it, and written back out of it, so its eviction is expensive (write the victim, flush WAL first), its pin discipline protects in-flight writes, and its auxiliary machinery (bgwriter, checkpointer, full-page images, clock sweep, usage counts) all exist to serve write-back. Cascade's pool is a cache of a log that three other parties (leader, follower, page store) reconstruct identically. A victim costs nothing — drop it — and the only rule is §12.5: never drop what the page store may not have yet. Almost all of PG's buffer machinery has no job here, and keeping it would be cargo cult.

**What "a cache of the log" means — and does not mean.** It names the *source of truth*, not the *contents of memory*. The pool caches **finished page images** fetched through `PageSource::get_page` — real heap pages (in v1, PG-style pages holding multiple row versions per page), never raw log records. Compute never replays WAL, never deduplicates log entries, and never computes visibility from the log: the page store folds the log into pages before compute sees them, and visibility is decided from version words and slot states in the page plus the in-memory status table — PG's tuple-headers-plus-clog model. The write path applies *new* redo records to a cached page immediately after logging them, which is applying one record to one page, not log scanning. The difference from PG's pool is not what memory holds; it is which direction pages flow: PG writes dirty pages out, Cascade only receives finished pages and drops them.

What the shared design keeps from PG is the discipline, not the machinery: a process-wide page table, short-lived pins, exclusive pins for writers, and pins never held across an await (Tier A law, runtime §4.1).

What this document adds is the four PG capabilities Cascade still lacks. Three are already named as open questions in the bpm context; the fourth is new.

### 3.1. The latch: copy-out today, OLC with the btree

The v1 pin word (EXCL / CLAIM / shared count) plus copy-out guards gives every reader a stable `'static` snapshot and makes hand-over-hand traversals deadlock-free: no latch is held across the next page lookup, so there is no latch-ordering problem at all. The cost is one 8 KiB memcpy per touch, and the cost multiplies exactly where the default engine puts its hottest path: an old-version read on IOT walks the leaf plus an undo chain of depth D, so it is D+1 copies (§7.2).

The design position: **keep copy-out for v1; land the OLC read-write latch with `cascade-btree-core`, as already planned; version-validate shared reads on the B-tree walk so a leaf visit is pin-free when the version word has not moved.** Undo pages stay on copy-out reads — a chain walk holds nothing while it computes. Do not replace copy-out everywhere: in-place shared reads reintroduce pin-held-across-processing and make every higher-layer structure that stashes page references latch-aware. The boundary is deliberate: the B-tree gets OLC because its descent pattern is known and its version validation is cheap; everything else keeps snapshots.

The recycled `AlignedBuf` pool (§5.2) is what makes the remaining copies cheap: a per-core freelist turns the memcpy's allocation into a pointer bump.

### 3.2. Scan admission: the ring-buffer analogue

PG protects its cache from sequential floods with a small per-operation ring buffer. Cascade will face the same flood the first time an executor runs a full scan or an analytics batch: every fetched page would otherwise be admitted as if it were hot, and one scan can evict a tenant's whole working set — the noisy-neighbor failure in memory instead of in the log.

Design: `Bpm::page` (and the future OLC read) takes an `AccessHint` — `Normal` (default) or `Scan`. A `Scan` page is admitted into a **bounded per-core scan ring** (fixed slot count, config in the ledger) instead of the shared page table; the ring's oldest slot is dropped to admit the next, and a second touch of the same page (the executor re-reading, or a subsequent probe) promotes it into the shared table as `Normal`. The effect is PG's ring with one refinement: a page touched twice within a scan is probably hot, so it graduates. Scan pages obey the same §12.5 law; dropping them is always legal once durable-covered.

The `AccessHint` parameter is reserved in the `cascade-bpm` API now (a two-variant enum, `#[non_exhaustive]`) so the executor's scan operators can already pass it; the ring itself is v1.5, landed when the executor's first full-scan exists to measure against.

### 3.3. Miss dedup: CLAIM as the in-flight registry

Concurrent misses of the same page each read `PageSource` outside all locks (deliberate — no I/O under locks). The bpm context defers a registry "until measured". The design position: **the CLAIM bit is the registry.** The loader claims the table slot before it starts I/O; a second lookup finds the slot CLAIMed and returns `Contended` (the engine already owns retry-on-`Contended`); the loader installs under the claim and releases. No new structure, no waiter queue, no cross-core wake-up (which glommio forbids cheaply anyway) — the cost of a duplicated read under contention is replaced by a bounded retry loop that yields. What must be added: `lookup` returning `Contended` for a claimed-but-not-resident slot must be distinguishable from `Contended` on an exclusive pin, so the engine's retry is a short yield-and-retry rather than a full plan-B. This stays measurement-gated exactly as the context says; the design exists so that when the measurement fires, the fix does not need a new structure.

### 3.4. The undurable window: a law, not a refusal

Storage §12.5's open question — "memory pressure when the durable LSN lags, and the backpressure it puts on writers" — is answered here. Facts that shape it:

- A page becomes undurable only when a mini-transaction applies to it, and a mini-transaction **logs its records at apply time**, not at commit (architecture §4.4). An in-flight transaction's pages are therefore durable-covered within one log flush, *independent of when the transaction commits*.
- So the undurable resident set is, in steady state, bounded by flush latency × apply rate — at the 2 ms commit budget and tens of thousands of applies per second, on the order of a hundred pages per NUMA pool. It is a safety-valve number, not a steady-state constraint.
- It grows without bound only when the log store is stalled or fenced — exactly when `PoolFull` storms would otherwise be the whole answer.

**Law: the mini-transaction seam enforces a per-scope undurable-page cap before it appends.** The seam (whose home is decision D-4 — recommendation (a), a module in `cascade-bpm`) counts, per scope, frames whose page LSN is above the durable LSN. Before reserving an LSN range, if `undurable(scope) + group_pages ≥ cap`, it awaits `Log::wait_durable(oldest_applied_lsn_of_scope)` with a bounded wait (default: 10 group-commit budgets, config); on timeout it fails the mini-transaction with a distinct error (`LogStalled`), which propagates as a transient failure like any fencing error. The wait is pre-append, so no LSN is reserved that cannot be applied; it self-clocks against the log's own progress and cannot deadlock (the log advances independently of the waiter, or the wait times out). One consequence is stated rather than hidden: **the wait may run while the mini holds page latches**, because the cap is checkable only once the walked pages are known — under a log stall, page groups on that scope stall behind it, bounded by the wait limit and narrower than the commit stall already in progress. `PoolFull` remains the eviction ladder's honest last resort, but with the cap in force it indicates a genuine defect rather than an afternoon of log lag.

The cap is per scope, in pages, configured in the ledger (default: 1,024 pages ≈ 8 MiB per scope — a stalled log for tens of milliseconds at full write rate should not trip it). Counting is one atomic per apply on a per-scope cell already needed for accounting; Rule 11 requires a loom test for the counter's use (§9).

### 3.5. What is explicitly not adopted from PG

- **Clock sweep / usage counts.** The greedy ladder plus scan admission covers the two failure modes usage counts exist for (hot-page protection, scan pollution). LRU-K stays open in the bpm context and stays closed until a measured eviction problem says otherwise; the ladder's shape does not change.
- **bgwriter, checkpointer, full-page images, WAL-before-data.** Dead with the write-back era (M8). Their replacements — materialization pacing on the page store — live in the page store's design, not here.
- **`shared_buffers` as a fraction the operator must size.** Product §4.1 promises a cache that sizes itself; §6.2 closes that requirement with a concrete reading.

### 3.6. Placement is versioned: NUMA affinity migration (from the requirements review, finding H1)

The placement function (§1 of the bpm context: `single` → the database's bound pool; `cross` → the frozen `home_numa` hash) has a hole the shipped design never addressed: **a database's NUMA affinity can change** (runtime §2.5.4 mode switching). If a page is cached in the old home pool and the affinity flips — or flips back quickly — the same `PageId` would map to a different pool while a stale copy sits in the old one, and a lookup could serve it. Dwell time (D8's hysteresis) makes this rare; correctness must not depend on it.

**Law: placement is a versioned function.** The current version arrives from the catalog/Tier C placement snapshot (the same machinery as `CoreAssignment`) and advances monotonically on any affinity change. Lookups and installs consult the current version only; every frame records the version under which it was installed, and a lookup hit on a stale-version frame is treated as a miss — the frame becomes an ordinary clean victim the ladder reuses. No synchronous sweep exists: stale-pool copies are unreachable, and unreachable durable-covered frames are already droppable. The companion law: **affinity feasibility is checked at assignment time** — a `single`-affinity database whose working set cannot fit its bound pool is refused by the assigning component using the ledger's numbers; the pool has no cross-pool fallback (I4b stands).

Cost: one version load (an `ArcSwap` read) per lookup already touching Tier C, and one version word per frame. Pinned by a differential test (§9, B11): affinity flip, including an immediate flip back, never serves a stale image.

---

## 4. Question 2: pre-allocate memory regions, or rely on Rust?

**Verdict: split by memory class; the question is a false binary.** Three properties decide a byte's home: whether its *geometry* is fixed at boot, whether the *machinery* underneath it (NUMA binding, O_DIRECT, io_uring) requires raw memory the allocator never sees, and whether its *budget* must be provable before the first connection accepts. The classes:

| Class | What lives there | Management | Examples |
| :--- | :--- | :--- | :--- |
| **F — fixed substrate** | Bytes whose geometry is fixed at boot, or that NUMA/I-O machinery must own as raw memory | Pre-allocated mappings, pre-faulted, registered in the ledger | Page frames per NUMA (exists); log staging buffers; blockdev and io_uring fixed buffers; per-core recycled buffer pools (§5.2) |
| **D — dynamic working memory** | Bytes whose size and lifetime follow a statement or session | Rust owns lifetimes; `CoreArena` owns wholesale free and the cap; meters count | Parse trees, bound queries, plans, executor operators, row batches, PL/pgSQL frames, temp-table rows under the spill budget |
| **S — capped caches** | Collections that grow with use and must stop | Rust-owned, hard entry/byte cap + LRU at birth | Prepared statements per session, plan store, captured plans, statement-text entries, per-core schema cache |
| **T — transient unbounded work** | Operators whose input size is data-dependent | Declared work-memory cap; spill to `TempStore` at the cap; `MemError` only when spill fails | Sorts, hash joins, aggregates, materializations, temp tables past the in-memory budget |

**Why Class F is pre-allocated.** Four reasons, none of them nostalgia for PG's `shmem`:

1. `mbind` binds a *mapping*, not an allocator return. NUMA affinity for `single`-affinity databases — invariant I4b of the runtime spec — cannot be delivered through a general allocator. The BPM already proves the pattern: `mmap` + `mbind` + pre-fault, per NUMA node.
2. O_DIRECT and io_uring need pinned, aligned buffers with lifetimes the ring can trust. Those are raw-memory objects by nature.
3. The allocator adds jitter exactly on the p99: allocations at or above glibc's mmap threshold (128 KiB default) are `mmap`/`munmap`'d per operation — a fresh page fault and a syscall teardown on every use. Row batches and guard copies live at exactly that size. Pre-faulted per-core pools turn that into a pointer bump.
4. The ledger (§6) can only *prove* a boot configuration if the big regions have boot-time sizes. "The page cache is 62% of RAM and the rest sums to 4 GiB" is a checkable sentence; "the allocator will probably be fine" is not.

**Why Class D is *not* pre-allocated.** Pre-sizing per-session regions reproduces the failure product §4.6 exists to kill: PostgreSQL's per-process memory is the reason 50,000 connections need a pooler. The geometry of a plan or a batch is unknowable in advance; the lifetime is lexical and the compiler already enforces it; and pre-allocation turns every cap into a hard partition that a quiet session wastes and a busy session cannot borrow. Rust's allocator, with per-core arenas above it (§5.1), gives the same page-fault profile as a pre-sized region for the working set that actually recurs, without the partitions.

**What Rust does *not* give, and what the kit therefore adds:** byte accounting (the governor's whole data set for memory, and the input to every cap), wholesale free (one reset instead of per-object drops on the statement path), and a spill boundary (the moment "too big for memory" becomes "on disk, still correct"). PostgreSQL's `palloc`/`MemoryContext` exists for exactly these three, plus lifetime management C lacks. Cascade adopts the first three and deletes the fourth — the borrow checker is the memory context.

## 5. `cascade-memkit`: the working-memory kit (new L0 crate)

Small, dependency-free, no async, no I/O, `!Send` types everywhere core locality matters. It owns four primitives; it owns no policy — caps come from the ledger through each component's config (Rule 3).

### 5.1. `CoreArena` — the per-statement bump arena

```rust
// API shape per the V1 implementation design (§6.1 there is authoritative):
// lifetime-parameterized — allocations stay valid while later allocations
// happen; an &mut-self borrow would make holding two arena objects
// simultaneously uncompilable (V1 review R2-H2).
pub struct CoreArena<'a> { /* !Send + !Sync; interior mutability over the bump pointer */ }
impl<'a> CoreArena<'a> {
    pub fn scoped<R>(ctx: &OpCtx<'_>, cap: usize, f: impl FnOnce(&CoreArena<'a>) -> R) -> MemResult<R>;
    pub fn alloc<T: Copy>(&self, value: T) -> MemResult<&'a mut T>;       // bump; no Drop runs
    pub fn alloc_slice<T: Copy>(&self, len: usize) -> MemResult<&'a mut [T]>;
    // reset is implicit at scope end: chunks return to the per-core pool
}
```

- **Not a general allocator.** Operators that want an owned value with a life of its own use `Box` as usual. The arena is for the statement-shaped majority: datum cells, batch rows, plan-node scratch. Wholesale reset at scope end returns chunks to the per-core pool (§5.2) — free cost O(chunks), per-object `Drop` traffic gone. NUMA locality is free: chunks first-touch on core-pinned reactor threads, so they land on the owning core's node; no explicit binding unless measurement says otherwise.
- **The cap is the point.** `cap` is the statement's work memory (ledger §6; product §8.1's `statement_memory` reservation). Allocation past the cap returns `MemError::ArenaFull`; the executor's translation rule is §5.4's — spill if the operator can, else PostgreSQL's out-of-memory error. One counter (`added − reset`) is the meter input for free.
- **`!Send` by type** (Rule 10): an arena lives and dies on its owning core; passing one across cores fails to compile. Nested statements (PL/pgSQL, triggers via `NestedCtx`) open child scopes; a child's cap is checked against the parent's remaining budget, so a recursive function cannot multiply its way past `statement_memory`.
- **Who does not use it:** the BPM's guard copies (pools, §5.2), redo encoding, the log writer, and anything that outlives the statement (plans are `Box`ed out of the arena when captured — an explicit copy, capped by the plan store's Class-S budget).

### 5.2. Pools — per-core recycled buffers

```rust
// Send buffers + home-shard return, per the V1 implementation design (§6.2
// there is authoritative): an Rc-held pool is !Send, which would make the
// foreign-core fallback unimplementable (V1 review R2-M2). Each shard is
// touched only by its own core (foreign drops go to the allocator), so the
// shard lists are plain non-atomic — final review TL-M5 simplified the
// earlier lock-free/CAS sketch, whose ABA "hazard" could not exist.
pub struct BufPool<const SIZE: usize> { /* per-core freelist, single-accessor; Send + Sync */ }
impl BufPool { pub fn acquire(&self, core: CoreId) -> PooledBuf<SIZE>; }   // RAII; home-shard return
```

- Fixed sizes only: 8 KiB (guard copies), 64 KiB (row-batch chunks), the wire output buffer. A `PooledBuf` returned on its home core pushes to that core's list; dropped on a foreign core it falls back to the global allocator and counts a recycle miss — the home id travels in the buffer; the gauge exposes the recycle rate.
- The shard lists are plain non-atomic (single-accessor invariant, debug-asserted) — no Rule 11 item for them; the byte gauge remains the only shared state (loom like any counter).
- Depths register in the ledger. The pool exists because guard copies and row batches are the two allocations on the hottest paths in the system (§3.1, §4 Class F reason 3); everything else stays on the allocator.

### 5.3. Meters — bytes to the governor

- `MemMeter` hangs off `OpCtx` (Rule 8: identity travels explicitly, never in thread-locals). Gauges: `statement` (arena), `session`, `temp_in_memory`, and the BPM's existing per-database pin gauge. Reports flow through telemetry's existing `UsageSink` — **memkit adds no new cross-component contract**; it is a library whose types components hold.
- v1 records and enforces only local caps; per-database *limits* arrive with the governor (product §8.1). The reservation is the meter's existence, as the architecture requires.

### 5.4. The OOM law

Four invariants, stated so a reviewer can check each:

1. **No abort on the request path.** Allocation failure is a value (`MemError`), never `handle_alloc_error`/abort; the lint in §9 bans it outside memkit. The kernel's OOM killer is never part of the design; if the ledger is honored, the kernel never sees the pressure.
2. **Every growth site names its class and cap at birth.** Uncapped growth (a cache without a cap, an operator without a spill) is a review-blocking defect, like a missing conformance suite.
3. **Degradation order: wait → shrink → refuse → error.** Wait: backpressure (§3.4 for the undurable window; log group commit already self-limits). Shrink: evict (BPM), spill (Class T), trim (Class S LRU). Refuse: admission — the accept path checks live sessions and session-memory gauges against the ledger before placement; statements past a non-spillable cap fail with PostgreSQL's out-of-memory SQLSTATE. Error: a controlled per-scope or per-session failure, never a hang, never a kill.
4. **Spill is always bounded by `TempStore` accounting** (architecture §4.3: per-database accounting through `OpCtx`), so Class T pressure moves from RAM to disk quota, where the governor can see and later limit it.

---

## 6. The ledger: proving the configuration fits the machine

The ledger is not a component — it is an artifact the composition root builds before any component exists, and a sysview afterwards. Rule 3 keeps it there: the binary reads config, constructs the ledger, checks it, and hands each region its number.

### 6.1. The boot arithmetic

```text
fixed      = Σ per-NUMA frame regions            (BpmConfig × NUMA nodes)
           + log staging + blockdev fixed bufs   (from the storage configs)
           + per-core pools: guards 8 KiB × depth, batch chunks 64 KiB × depth,
             wire buffers                        (cores × depth × size)
per-scope  = scope handle + table-registry entry + txn-status shard slot + empty
             lock table                          (target: ≤ 1 KiB idle; × 10,000)
sessions   = max_sessions × (session state cap + statement arena cap)   (× 50,000)
caches     = plan store + captured plans + statement texts
             + per-core schema caches            (each Class S, each capped)
check:     fixed + per_scope + sessions + caches ≤ machine RAM × 0.9
```

`MemLedger::check()` at boot refuses an over-committed config with the offending line named; live usage of every region reports into the `cascade_memory` sysview (a `SystemViewProvider`, architecture §4.1). The per-scope and per-session terms are *cap products* — the ledger sums worst cases, so the check is conservative and never false-negative.

### 6.2. The self-sizing reading (product §4.1, architecture §4.12)

"A page cache that sizes itself to the machine" is a **boot-time default, not a run-time resize**: `frames` defaults to `(machine RAM − ledger fixed − sessions − caches) × 0.7`, divided across NUMA nodes in proportion to their core counts, rounded to hugepage multiples. The operator sets fractions and caps, never byte counts — product §4.1's rule that settings exist for limits and policy, not health. Run-time resize is explicitly out of scope: unmapping live frames under load buys nothing, risks the §12.5 invariants, and a restart applies the new size at zero data cost — the ledger's per-region arithmetic is independent of data size, which is the same property that makes restart cheap (architecture §6, "restart independent of data size").

### 6.3. NUMA and hugepages

Each NUMA's frame count rounds to 2 MiB multiples and the mapping advises `MADV_HUGEPAGE` — 8 KiB frames inside huge pages cut the TLB pressure the copy-out memcpy amplifies (§3.1). THP-always hosts get the same behavior transparently; the madvise is belt-and-braces, behind a boot flag, kept until measured to matter (decision M-6). io_uring registered buffers count in the ledger under their owners (storage configs); memkit knows nothing about them.

---

## 7. Question 3: memory management under IOT + undo (not PG-style MVCC)

PostgreSQL's MVCC keeps every version of a row in the heap itself: a read touches one buffer, and cleanup is a separate subsystem (vacuum) with its own memory (dead-tuple arrays, FSM). The index-organized engine inverts both halves: **the newest version is in the leaf and older versions are deltas on undo pages**, which are ordinary logged pages in the *same* cache (engine-semantics §1). Every consequence below follows from that one inversion plus one accounting identity.

### 7.1. The undo residency identity

> **Undo resident bytes ≈ (undo bytes written per second) × (retention seconds), capped by the per-database undo cap.**

Retention seconds = how long the oldest active snapshot (the cleanup watermark) lags the newest write. Undo residency is therefore a function of *write rate and reader age*, **not of data size** — the memory expression of product §4.1's "undo growth is bounded and visible". This identity drives three design facts:

1. **Cache budgeting.** A hot table being updated at U MB/s of deltas with a 60-second watermark lag holds ~60·U MB of undo in cache — on the order of the table's hot leaf set, sometimes larger. Capacity planning (and the ledger's per-database view) must treat undo as a first-class consumer, not overhead.
2. **The undo cap is a memory cap too.** The per-database maximum undo size (product §4.1) bounds disk, cache, and page-store alike with one number. When it binds, the engine must force resolution — cancel the oldest transaction or fail the reader — which is precisely the open product decision §4.1 leaves open. This document's contribution: **memory pressure joins retention age as a trigger of that same decision**, computed from the identity above (residency past its per-database cap), so whichever limit bites first fires the one shared mechanism (decision M-4 ratifies the trigger; the cancel-vs-fail choice remains product's open decision, unchanged).
3. **Visibility, per database, in a sysview:** undo bytes resident, undo bytes per second, the watermark's age, and the identity of the oldest holder (architecture §4.5 already assigns `cascade-watermark` the holder; the meter makes it queryable).

### 7.2. Chain walks: the read path's memory shape

An old-version read is leaf copy + D undo copies (D = chain depth to the reader's visible version). Three consequences, and the design's answers:

- **Depth is bounded by retention, not by workload age.** A walk's cost is D+1 page touches; D cannot exceed the versions accumulated within the retention window. Deep chains are therefore *cold* chains — produced long ago, evicted, refetched from the page store at the durable LSN. Correct (§12.5), merely slow: IOT's "snapshot too old" is a **latency**, not an error, until the undo cap fires the §7.1 decision.
- **Locality keeps the common case warm.** Chains are written by the updating transaction immediately before the reader needs them, so the chain pages of *recently* updated rows are cache-resident by construction. The design hardens this with the segment-layout answer: **undo segments are per write core, per scope** — a transaction appends its undo into its own core's current undo page for the scope (engine-semantics' open "per transaction, per core, or shared" question, answered here from the memory side). This buys: no EXCL-pin contention on undo pages between cores (each core owns its cursor page); NUMA-local chain pages (Tier B scoping, runtime §4); and readers walking a hot row's chain hit one or two warm pages instead of D cold ones (decision M-3, owned jointly with the IOT design — the purge and recovery halves of segment layout stay the IOT design's).
- **Copy-out multiplies, and that is acceptable — for undo.** §3.1 keeps copy-out for undo reads even after the btree gets OLC: a chain walk holds no latch across its next lookup, so walk and concurrent purge cannot deadlock by construction. The recycled pool makes each copy cheap. If measurement shows old-version reads dominating p99, the escape hatch is bounded: pin the *chain head* record count into the leaf (a mini-transaction-local "version cache" in the row header) — reserved, not designed (reconsidered on measurement, like architecture Appendix A patterns).

**Walk safety under purge** — the invariant that makes all of this correct: a snapshot registered in the cleanup watermark pins *the whole chain it may walk*, in cache or in the page store; purge never frees below the watermark (engine-semantics invariant 4). The walk itself re-reads `roll_ptr` from each copy it holds and never trusts a page it has not copied; if a concurrent purge truncates a segment the snapshot legitimately still needs, that is a watermark bug, caught by the differential test in §9 — not a tolerated race.

### 7.3. Eviction, purge, and one clock

Undo pages, status pages, and leaf pages obey the same §12.5 law — droppable once durable-covered, refetchable at the durable LSN. Nothing special-cases undo in the ladder. Purge (segment-granularity freeing) interacts with the cache in exactly one way worth stating: **freed undo segments' cached pages become ordinary durable-covered pages that the ladder drops for free** — purge needs no cache invalidation, no coordinated drop, because dropping was always legal. The one clock — the cleanup watermark — gates undo freeing (engine-semantics), status retirement (below), and heap prune/vacuum alike.

### 7.4. The transaction status table: bounded by stamping, not by history

The visibility rule needs a word → status lookup for every unstamped version word. Access §13.1 (D-1) decided the words are stamped after commit through the log, and *status entries retire once their stamps are durable*. The memory design inherits the law and fixes the structure:

- **The in-memory status table is a cache of pending stamps, never a ledger of history.** Trim floor = the durability of the stamp records: on a leader, entries whose stamps are durable are dropped; on followers, the same floor arrives through the watermark/stamp records they already apply. A lookup that misses in memory reads the *status pages* (the durable backing store, architecture §4.2's format list) through the pool — the rare, slow path that stamp lag makes rarer.
- **Structure: a base-indexed deque over the 63-bit word space, never a ring.** Words are monotonic per scope and cannot wrap (product §4.1), so PG's modulo-segment `clog` arithmetic — built for 32-bit wrap — has no job here. `StatusWindow { base_word, entries: Vec<StatusByte> }`, one byte per word (`InFlight`, `Committed`, `Aborted`, suboverflow), front-trimmed to the floor, tail-extended by allocation. Sharded per scope; Tier B; Rule 11 loom tests on the trim/extend boundary (§9).
- **Size is stamp lag, not history.** At 10,000 writing statements per second and a stamping lag of five seconds, the window is ~50,000 live bytes. The failure mode that would grow it forever — stamping never completing — is a stamper defect, surfaced as the window's gauge crossing its cap (ledger), not as unbounded memory.
- **Promotion reuses the architecture's no-log-scan property:** the follower's window was maintained from the same applied records; a promoted follower's window is current by construction, and in-flight entries ride the replayed commit/abort records (architecture §4.5).

This is PG's `clog` *effect* — a compact, bounded commit-log — with PG's *freezing scan* deliberately rejected: no whole-table pass is ever needed, because stamping (not freezing) is what retires state, exactly as access §13.1 argued.

### 7.5. What disappears from PG's memory story

For the default engine: no visibility-map pages, no free-space map (B-tree free space lives in-page), no dead-tuple TID arrays sized by `maintenance_work_mem` (purge is watermark-driven at segment granularity, holding at most one segment's worth of state), no freezing bookkeeping, no hint-bit write traffic, no wraparound arithmetic anywhere. The heap engine keeps FSM and prune/vacuum state, but the heap design's page-at-a-time vacuum bounds vacuum working memory to one page plus its index entries — the table-wide dead-tuple arrays PG needs do not exist here either.

### 7.6. Followers, replicas, restart

- **Follower apply is allocation-flat:** record groups apply to resident pages only; dropped records for non-resident pages cost nothing; apply buffers are Class F pooled. The < 100 ms follower-lag budget (architecture §6) is unaffected by cache depth: a follower's chain walks that miss refetch from the page store at the follower's applied LSN, same as a leader's, and the BPM's `leader: false` config (already in `BpmConfig`) is what keeps a follower's refetch from crossing its snapshot.
- **Restart is independent of data size** because every region above is bounded by config × cores × scopes × sessions — never by row count. Recovery cost is the page store's materialization lag (storage's budget, not memory's). The ledger is the *proof artifact* for the architecture's budget claim: it is the sentence that says the number does not appear anywhere.
- **Read replicas** hold their own pools and windows under the same laws; nothing here is leader-only except the seam's `wait_durable` source (§3.4), which followers replace with their applied LSN.

---

## 8. The budgets, against the architecture's numbers

| Architecture budget (§6) | Memory side of the claim | Where enforced |
| :--- | :--- | :--- |
| Commit p99 2 ms | No allocation jitter on the commit path: Class F pools for guard copies and log staging; the seam's undurable wait is pre-append and bounded (§3.4) | §5.2 pools; §3.4 cap |
| Failover < 10 s for ≤ 10,000 scopes | Per-scope idle footprint ≤ 1 KiB; follower status window current by construction; no memory work at promotion (§7.4) | §6.1 ledger; §7.4 |
| 50,000 connections per node | Sessions are Class D/S: caps in the ledger, admission at accept (§5.4), no pre-partitioned per-session regions | §6.1; §5.4 |
| 10,000 open scopes, most idle | Per-scope fixed term in the ledger; idle scope holds metadata only (architecture §2.4) | §6.1 |
| Follower lag < 100 ms | Follower apply is allocation-flat (§7.6) | §7.6 |
| Restart independent of data size | Every region bounded by config × cores × scopes × sessions; ledger is the proof artifact (§7.6) | §6.1 |

Worked example for the ledger, at 64 cores / 2 NUMA nodes / 256 GiB RAM / default config: frames ≈ 0.7 × (256 − ~6) GiB ≈ 175 GiB (87.5 per NUMA); pools ≈ 64 × (1 MiB guards + 0.5 MiB batches + 0.25 MiB wire) ≈ 112 MiB; per-scope ≈ 10,000 × 1 KiB ≈ 10 MiB; sessions ≈ 50,000 × (64 KiB state + 1 MiB arena cap) ≈ 53 GiB — but sessions do **not** enter the boot check as a cap product: the check sums only terms resident by construction (F regions, per-scope fixed, Class-S caps), and session memory is admission-controlled live at accept against the ledger's session budget (requirements FR-4.1/FR-5.4, review finding M1 — summing worst-case arena caps would strand 50+ GiB quiet sessions never touch). The live gauges are what the sysview and the governor watch.

## 9. Test spec (written before implementation, per the project's design bar)

Every item names its class from architecture §8. Unit = pure; Contract = generic suite over a trait; Component = real component + fakes; Differential = two implementations agree; Sim = `cascade-sim`; Loom = interleaving exploration (Rule 11).

### 9.1. `cascade-bpm` additions (extends the existing `tests/pool.rs`)

| # | Test | Class | What it pins |
| :--- | :--- | :--- | :--- |
| B1 | `scan_hint_pages_land_in_ring_and_graduate` | Component | A `Scan`-hinted fetch installs into a bounded ring, not the shared table; a second touch promotes it to the shared table as `Normal`; ring eviction drops oldest, durable-covered only. |
| B2 | `scan_flood_leaves_hot_pages_resident` | Differential | Load a hot set, run a 100× larger scan through the ring; assert hot-set hit rate ≥ floor and hot pages never evicted by the flood. The noisy-neighbor invariant, in memory. |
| B3 | `claimed_slot_dedups_concurrent_miss` | Component | Two concurrent lookups of a missing page: exactly one `PageSource` read completes; the loser receives `Contended` (claim variant) and succeeds on retry. |
| B4 | `undurable_cap_waits_then_admits` | Component | Drive `durable_lsn` stale (fake `DurableLsn`); apply groups until the seam cap; assert the next mini waits and completes when durability advances; no `PoolFull` storm. |
| B5 | `log_stall_fails_minis_with_log_stalled` | Component | Freeze the durable LSN past the bounded wait; assert `LogStalled` surfaces as a transient error and the pool stays consistent. |
| B6 | `undurable_counter_matches_ladder_state` | Differential | Per-scope undurable gauge equals the count of frames with `page_lsn > durable` sampled between operations. |
| B7 | `hugepage_rounding_and_madvise` | Unit | Frame counts round to 2 MiB multiples; madvise flag applied under the boot flag; off by default. |
| B8 | `access_hint_is_reserved_and_default_normal` | Contract | The `AccessHint` enum is `#[non_exhaustive]`; default behavior byte-identical to today's suite. |
| B9 | `promotion_view_swap_is_atomic` | Component (with the scope host's promotion test) | During the swap, every lookup applies the old view's rules or the new view's, never a mix; the seam's wait source switches in the same swap. |
| B10 | `promotion_performs_no_scan_and_holds_no_stale_page` | Component | After promotion, no frame's page LSN exceeds the confirmed durable LSN (assertion-style, from FR-7.2: followers never apply non-durable records, so the check must pass without any scan); a scan, if observed, is a failure. |
| B11 | `affinity_flip_never_serves_stale` | Differential | Cache a page under affinity A, migrate the database to affinity B (and back, immediately); every served image is the current one; stale-version frames are never served and eventually reused by the ladder (FR-1.9, review H1). |
| B12 | `idle_portal_holds_no_pins` | Component | A cursor opened over a table, then idle across fetches, holds zero pins, latches, or guard buffers between messages; only its session state and snapshot exist (FR-1.13 — the PG portal-pin lesson). |
| B13 | `failed_load_installs_nothing` | Component | A `PageSource` that fails mid-load (or a loader that panics) leaves the table slot unchanged and the claim released; no lookup ever observes a partial image (FR-1.12). |

### 9.2. `cascade-memkit` (new crate's suite)

| # | Test | Class | What it pins |
| :--- | :--- | :--- | :--- |
| K1 | `arena_reset_returns_all_chunks` | Unit | After scope end, chunk count and bytes return to the per-core pool exactly; no per-object drop ordering needed by callers. |
| K2 | `arena_cap_refuses_and_reports` | Unit | Allocation past `cap` → `MemError::ArenaFull` with bytes-requested; under cap → Ok. |
| K3 | `nested_arena_capped_by_parent` | Unit | A child scope cannot exceed the parent's remaining budget; parent unaffected by child failure. |
| K4 | `pool_recycle_same_core` / `pool_fallback_foreign_core` | Component | Acquire/drop on one core recycles; a buffer dropped on a foreign core falls back to the allocator and the recycle-rate gauge reflects it. |
| K5 | `meter_gauges_track_op_ctx_identity` | Contract | Gauges attributed per database from `OpCtx`; conformance against telemetry's `UsageSink` contract. |
| K6 | `no_handle_alloc_error_outside_memkit` | Lint (CI) | The §5.4 law as a compile-time gate: `handle_alloc_error`/`abort` banned outside memkit. |
| K7 | `arena_is_not_send` | Compile-fail | `CoreArena`, `PooledBuf`, `BufPool` are `!Send`; a `Send` assertion fails to build. |

### 9.3. The IOT/undo memory laws (tests owned with the IOT engine, specified here)

| # | Test | Class | What it pins |
| :--- | :--- | :--- | :--- |
| U1 | `chain_walk_concurrent_with_purge` | Differential | Reconstructed versions equal versions rebuilt from a serial replay of the same log, while purge runs concurrently; a truncation a live snapshot needed is a test failure (the §7.2 watermark bug-catcher). |
| U2 | `chain_walk_crossing_evicted_pages` | Differential | Walks over chains whose undo pages were dropped and refetched from the page store produce identical results to warm-cache walks. Cold "snapshot too old" is latency, not error. |
| U3 | `undo_residency_tracks_identity` | Component | Resident undo bytes ≈ rate × retention (± page granularity) on a synthetic workload; gauge per database. |
| U3b | `undo_cap_forces_resolution` | Component | The cap fires: oldest transaction cancelled or reader failed per the (still-open) product decision; undo residency drops below cap afterwards. |
| U4 | `status_window_trim_floor_is_stamp_durability` | Component | Entries whose stamps are durable disappear from the window; a missing entry's lookup reads status pages through the pool and agrees. |
| U5 | `status_window_survives_promotion` | Component | A follower promoted mid-stamp-lag resolves unstamped words identically to the old leader; in-flight entries ride replayed records. |
| U6 | `status_window_trim_extend_loom` | Loom | Trim and extend racing on the sharded per-scope window; every interleaving keeps `base_word` ≤ every lookup and no entry dropped before its floor. |
| U7 | `per_core_undo_segments_no_cross_core_excl` | Differential | Two cores writing undo on one scope never contend on one undo page's EXCL pin; chain pages of a transaction are NUMA-local (I4b). |
| U8 | `heap_vacuum_memory_bounded_per_page` | Component | Page-at-a-time vacuum holds ≤ one page + its index entries' worth of working memory, pinned by gauge assertion. |

### 9.4. Ledger and sim

| # | Test | Class | What it pins |
| :--- | :--- | :--- | :--- |
| L1 | `ledger_refuses_overcommit_naming_the_line` | Unit | A config whose sum exceeds RAM fails with the offending region named; a tight-but-legal config boots. |
| L2 | `ledger_regions_report_live_usage` | Component | `cascade_memory` sysview rows match region gauges; per-DB pin gauge counts real pins (bpm invariant 4). |
| L3 | `memory_noisy_neighbor_in_sim` | Sim | One database's scan flood does not change another's hit rate beyond a floor (pairs with B2 at system level); one database's undo burst does not move another's watermark. |
| L4 | `log_stall_degrades_gracefully_in_sim` | Sim | A stalled log store produces the §5.4 order: wait → shrink → refuse → controlled error; no `PoolFull` storm, no hang, no kill. |

### 9.5. Property invariants (continuous, not one-off)

1. **Purge never frees below the watermark** — checked continuously in sim across undo, status, and heap paths.
2. **A page never evicted above durable** — bpm invariant, extended to the ring (B1) and the seam (B4–B6).
3. **No region exceeds its ledger cap** — gauge assertions in every long sim run.
4. **`Snapshot::visible` agreement:** a version reconstructed by a chain walk equals the status-table's answer for its word — differential across leader, follower, and page-store rebuilds (pairs with architecture §8's differential tier).

## 10. Decisions for Kenneth, and changes proposed to other documents

### 10.1. Decisions

**Status: DECIDED — Kenneth, 2026-12-19. All nine ratified as recommended** (recorded in the working-tree docs; the amendments of §10.2 ride with this ratification).


| # | Decision | Recommendation |
| :--- | :--- | :--- |
| M-1 | Reserve `AccessHint` in the BPM API now, implement the scan ring in v1.5 | Reserve now (B8 pins the API); ring lands with the executor's first full scan, measured against B2. |
| M-2 | Home of the undurable-cap enforcement: the mini-transaction seam (inside `cascade-bpm`, per D-4 recommendation (a)) | The seam. It is the only mutator; the BPM exposes the per-scope counter, the seam waits. Pairs with D-4's ratification. |
| M-3 | Undo segment layout: per write core, per scope (the memory-locality half) | Adopt here; the purge/recovery halves remain the IOT design's. Amends engine-semantics §1's open question with a decided memory half. |
| M-4 | Undo-cap trigger includes memory residency (§7.1) | Adopt: one mechanism, two triggers (age, residency). The cancel-vs-fail reader choice stays open with the product. |
| M-5 | `cascade-memkit` as a new L0 crate vs folding into `cascade-types` | Separate crate: allocation primitives are a different concern from identifiers/OpCtx; keeps L0 small and Rule-6-testable. |
| M-6 | Hugepage madvise default | Off by default, boot flag to enable, kept until measured (§6.3). |
| M-7 | Run-time page-cache resize | Out of scope; restart applies new size (§6.2). |
| M-8 | `PageId` reserves a page-kind field (or kind-partitioned ranges) from day one | Reserve now: undo/status/columnar residency attribution (FR-6.2) and the columnar-pool question (bpm CONTEXT) both need it; adding it after data exists means a format migration. Pool stays kind-agnostic otherwise. |
| M-9 | `single`-affinity feasibility is checked at assignment time by the assigning component | The pool has no cross-pool fallback (I4b); the assigner (cluster / local controller / placement strategy) consults the ledger's numbers. Added from review finding H1's second half. |

### 10.2. Changes proposed to other documents (none take effect until ratified)

- **architecture-design.md** (§3.2/§4.1): add `cascade-memkit` to the L0 component list (next to `cascade-telemetry`) — the requirements reference an L0 crate the architecture does not yet list, and architecture rule ("changing a component list requires changing this document first") makes this a required entry, not a courtesy (round-2 finding R2-M4).
- **architecture-design.md** (§4.4, §4.12): the page-cache section gains the `AccessHint` reservation and the undurable-cap law; §4.12's self-sizing row gains the §6.2 reading. The memory ledger joins the composition-root duties (§4.11).
- **storage-layer-design.md** (§12.5): the open question "memory pressure when the durable LSN lags" is answered: the seam cap is the backpressure law; `PoolFull` remains the ladder's last resort.
- **engine-semantics.md** (§1): the open question "undo segment layout" gains its memory half: per write core, per scope (M-3); purge/recovery stay with the IOT design.
- **cascade-bpm/AI/CONTEXT.md**: the open questions list gains resolutions: dedup = CLAIM (§3.3, measurement-gated), backpressure = the seam cap (§3.4), OLC boundary = btree-only (§3.1), plus the `AccessHint` reservation.
- **runtime-architecture.md** (§4 Tier A): Tier A working memory is arena-based (§5.1) with caps from the ledger; the tier table gains the meter.

### Appendix: version history

| Version | Change |
| :--- | :--- |
| v0.5 | 2026-12-19. M-1..M-9 ratified by Kenneth — §10.1 marked decided; cross-doc amendments (§10.2) ride with the ratification. |
| v0.4 | 2026-12-13. Final consistency pass (V1 review round 3): §5.1/§5.2 mirrors aligned with the authoritative V1 implementation design — lifetime-parameterized arena API (R2-H2) and Send home-shard pool (R2-M2); Rule 11 note updated for the lock-free freelists. |
| v0.3 | 2026-12-13. Requirements round 2 propagated: §9 B12 (portal pins) and B13 (failed-load atomicity); §5.1 arena NUMA note; §10.2 memkit proposed into the architecture's L0 component list (R2-M4). Requirements are now v1.1 with phase tags: V1 = heap/single-box MVP + managed compute; V1.5 = scan ring + dedup; V2·IOT = OLC + undo laws; Managed = FR-7 roles. |
| v0.2 | 2026-12-13. Adversarial review of the requirements draft propagated: §3.6 placement versioning (H1), §3.4 wait bound + latch consequence (M2), §8 ledger law fixed to live session admission (M1), §9 B9–B11 (M6, H1), decisions M-8/M-9. Requirements now lead this document: see [`memory-requirements.md`](memory-requirements.md) v1.0 and its review appendix. |
| v0.1 | 2026-12-13. Initial draft: the three questions answered; `cascade-memkit` proposed; the ledger; the four BPM additions; the IOT/undo laws; the test spec; decisions M-1 to M-7. |
