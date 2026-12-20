# 03-memory: Functional Requirements (page cache, working memory, ledger)

**Status:** v1.3, 2026-12-13 — draft v0.1 adversarially reviewed (round 1, Appendix A: 3H/8M/6L, all fixed), re-reviewed for completeness with PostgreSQL/InnoDB/Oracle/SQL Server/CockroachDB/TiDB/Aurora cross-checks and a full product/architecture/layer-map trace (round 2, Appendix C: 5M/6L, all fixed), then amended during the V1 implementation reviews ([`memory-v1-design.md`](memory-v1-design.md) Appendices D–E): FR-1.4 (the pin-across-await exception for the seam's bounded wait), FR-3.2 (the arena's API shape), FR-3.3 (Send buffers + home-shard return — the final pass found the `!Send` wording contradicted this FR's own foreign-core clause), FR-8.3 (the pre-stamper trim phase note). Every requirement is phase-tagged (Phasing table below). Scope: L3 page cache (`cascade-bpm`, the architecture's `cascade-pagecache`), the proposed L0 working-memory kit (`cascade-memkit`), the boot-time ledger, and the memory-side admission/backpressure/observability requirements. Engine-internal memory (undo segment layout, IOT leaf formats) is owned by the access layer; this document states only the *interface laws* the memory layer imposes on engines (§8) and flags cross-layer requirements for their owners.

**Landed vs to-build.** FR-1.1–FR-1.6 and FR-1.8 describe the shipped pool (ADR-0003, T6.2, M8) — with the deviations flagged in FR-1.7. FR-2.x, FR-3.x, FR-4.x, FR-5.x, FR-7.x and the interface laws are to build. FR-6 is partially landed (pin gauges only).

**Scope boundaries.** This document covers the *compute* side of memory only. The page store's and log store's own buffer management is storage's design ([storage-layer-design.md](../../02-storage/AI/storage-layer-design.md)); the ledger (§4) counts their regions but specifies nothing about them. The log writer's staging buffers likewise: counted, not designed, here.

**Phasing.** Every requirement belongs to exactly one phase; the table below is the authority (round-2 review requirement). Tags in FR text follow the same vocabulary.

| Phase | Meaning | Requirements |
| :--- | :--- | :--- |
| **[V1]** | The first product release: heap engine, single-box edition complete, managed-service compute node (no followers yet). Everything the MVP needs to be correct and safe. | FR-1.1–1.8, FR-1.11–1.13, FR-2.4, FR-3.1–3.5, FR-4.1–4.4, FR-5.1–5.5, FR-6.1, FR-6.3, FR-6.4, FR-8.1, FR-8.3, FR-9.1–9.2, and the v1 halves of FR-1.10, FR-2.2 (API only), FR-2.3 (CLAIM variant of `Contended`), FR-1.9 (versioned placement lands with the pool, the migration test rides with mode switching) |
| **[V1.5]** | First hardening pass, measurement-gated, before IOT. | FR-2.2 (the scan ring itself), FR-2.3 waiter ergonomics (retry-yield tuning; the claim-before-I/O exclusivity itself is **V1** per FR-2.3's law — task-list review TL-M1 corrected this row, which wrongly deferred the claim to V1.5) |
| **[V2·IOT]** | Lands with the index-organized engine: undo laws, OLC latch, undo residency visibility. | FR-2.1, FR-6.2, FR-8.2, FR-8.4 |
| **[Managed]** | Required only when followers, read replicas and promotion ship (managed service; single-box never runs them, D11). | FR-7.1–7.3 |
| **[Deferred]** | Named non-goals — see §11. | §11 items |

**Sources:** [product-definition.md](../../../docs/product-definition.md) §4.1, §4.2, §4.6, §8.1; [architecture-design.md](../../../docs/architecture-design.md) §2.4, §4.4, §4.8, §4.11, §4.12, §6, §8; storage §12.5; runtime §2.5, §4, §8; [cascade-bpm/AI/CONTEXT.md](../cascade-bpm/AI/CONTEXT.md).

---

## 1. Page cache core (`cascade-bpm`)

- **FR-1.1 — Page-image cache over `PageSource`.**
  - The pool caches finished page images fetched through `PageSource::get_page(scope, page, at_lsn)`. It holds no log records, never reads the log, never writes a page anywhere (no flush, no write-back, no checkpoint).
  - Compute-side page changes are applied only through the mini-transaction seam (FR-2.4); raw `write`/`write_logged` access is removed once the seam lands (D-4 recommendation (a)).
- **FR-1.2 — Shared per NUMA node (Rule 10).**
  - Exactly one pool instance per NUMA node, `Send + Sync`, shared by every core on that node behind `Arc`. A page's home pool is derived from `PageId` and the database's NUMA affinity read from the catalog (Tier C): `single` affinity → the database's bound NUMA pool only; `cross` affinity → `home_numa(PageId)` by the frozen placement hash (ADR-0003 item 5).
  - For `single`-affinity databases, hot-path touches are NUMA-local (runtime invariant I4b). A refused `mbind` degrades to first-touch with a warning, surfaced in the memory sysview (FR-6.4).
- **FR-1.3 — Frames in pre-allocated memory.**
  - Frame bytes live in an `mmap`+`mbind` region sized by config (`max_frames`, 8 KiB frames), pre-faulted at boot, never allocated per touch from the global allocator. The region's size registers in the ledger (FR-4.1).
- **FR-1.4 — Pin discipline (Rule 11).**
  - Per-frame pin state is one atomic word (EXCL writer / CLAIM load-or-eviction / shared count). Pins are RAII (`PageGuard`/`PageGuardMut`) and pinned pages are never evicted. The pool never spins: contention returns `BpmError::Contended` and the caller retries at its own level, yielding through `Rt::should_yield`.
  - **Pin-across-await law (amended in review round 3):** callers never hold a pin across an await. The **one sanctioned exception is the mini-transaction seam's durability wait** (FR-2.4), which holds EXCL pins across a *bounded* wait by design — the cap is checkable only once the walked pages are known. Any other await under a pin is a defect. The two requirements were contradictory until this clause existed.
  - Every `Send + Sync` structure on the commit path (pin word protocol, page-table shards, seam counters) has a `loom` test (Rule 11).
- **FR-1.5 — Durable-LSN rules (storage §12.5).**
  - A page's page LSN is the end LSN of the last record applied to it. The pool takes an injected `DurableLsn` view (constructor argument; the pool never depends on the log store).
  - A page whose page LSN is above the scope's durable LSN is never evicted. A durable-covered page is dropped with no I/O. An unlogged-modified frame (no covering page LSN) is never evicted in v1, **and the set of producers of unlogged-modified frames is a closed, enumerated list** (v1: none — temporary tables live in session memory, not pool pages). Any new producer must add a residency cap and an out-of-memory error path to this contract in the same change; an uncapped unlogged producer is a review-blocking defect, because the no-eviction rule would otherwise be an unbounded residency leak (review finding M3).
  - A miss fetches the page exactly as of the scope's durable LSN on a leader, or the follower's applied LSN when `leader = false`; a follower's fetch must never return a page newer than its read snapshot (the `leader` config flag is load-bearing).
  - **Page-kind attribution:** `PageId` reserves a kind field (or the scope's page space is partitioned into kind ranges) from day one, so that per-database residency can be split into data / undo / status / columnar (when it arrives) without a format change later. The pool stays kind-agnostic except for accounting attribution and the gauges of FR-6.1/FR-6.2 (review finding M4).
- **FR-1.6 — Eviction ladder.**
  - Victim selection is the greedy in-pool ladder: free frame → fresh frame → clean unpinned victim → durable-covered unpinned victim → `PoolFull`. The ladder never writes a victim; `PoolFull` is an honest last-resort signal (see FR-5.2 for the cap that keeps it rare).
- **FR-1.7 — Per-database accounting.**
  - Live pin counts per database increment on real pin/unpin (no sampling) and are reported through the usage surface (FR-6.1). Accounting must add no global lock to the pin path: counters are sharded per database (or per-core aggregated and summed on read), never one mutex shared by all databases.
  - **Known violation, to be rebuilt:** the shipped `PerDbAccounting` is one global `std::sync::Mutex<HashMap<DatabaseId, u64>>` locked on every pin and unpin — a single cross-database lock on the hottest path in the system, which at 50,000 connections serializes every core on every page touch (review finding H2). This is a to-build item, not a landed one; any work that pins the hot path must not build on it.
- **FR-1.8 — Panic safety.**
  - A guard dropped by panic unwinding releases its pin and claim. Poisoned locks never wedge the pool (the poison-tolerance rule of the shipped code is a requirement, not an accident).
- **FR-1.9 — Placement is versioned (NUMA affinity migration).**
  - The page → home-pool placement is a versioned function: the current version comes from the catalog/Tier C placement snapshot (the same source as `CoreAssignment`), and versions advance monotonically when a database's NUMA affinity changes (runtime §2.5.4 mode switching).
  - Lookups and installs consult the **current** version only. Every frame records the placement version under which it was installed; a lookup hit on a frame whose version is stale is treated as a miss (the frame becomes an ordinary clean victim — it is never served, never re-pinned). No synchronous sweep is required: stale-pool copies are unreachable and the ladder reuses them.
  - Correctness must not rely on migration dwell time: an affinity change followed by a quick reversal must never serve a stale image (review finding H1; pinned by the differential test in the design's test spec).
- **FR-1.10 — Affinity feasibility.** [V1]
  - Assigning `single` affinity to a database whose working set cannot fit its bound pool's frames is refused at assignment time, by the assigning component, informed by the ledger's numbers. The pool offers no cross-pool fallback for `single`-affinity databases (runtime invariant I4b stands); its only answer at capacity is the ordinary ladder/`PoolFull` behavior (review finding H1, second half).
- **FR-1.11 — No double buffering, plaintext only.** [V1]
  - Every page byte enters the pool through `PageSource` and leaves only by being dropped: the pool performs no file I/O, holds no mapping of its own, and adds no second copy of any page the OS file cache might hold — product §4.2's explicit "no double buffering between our page cache and the operating system's file cache" promise, stated here as a testable rule.
  - The pool holds **plaintext** page images: at-rest encryption lives below `PageSource` (storage §4.7 `KeyProvider`); the pool never holds keys and never requests ciphertext. (Aurora-precedent: the compute cache is plaintext; encryption is at rest.)
- **FR-1.12 — A failed load installs nothing.** [V1]
  - A `PageSource` read that fails, or a loader that panics mid-load, leaves the page table unchanged — no partial page is ever visible to any lookup, and no claim survives the failure. Tested in the pool suite alongside FR-1.8's panic release.
- **FR-1.13 — Idle portals never hold pins.** [V1]
  - Pins are statement-scoped. A cursor or portal between fetches persists only its row locator and its snapshot — never a pin, a latch, or a guard buffer. (PostgreSQL lesson: portals that hold buffer pins stall `VACUUM` for as long as the client idles; here an idle portal must neither stall eviction nor extend its memory footprint beyond session state.) The snapshot's effect on the cleanup watermark is the transaction layer's business; the memory layer owns only the pin half.

## 2. Page-cache additions

- **FR-2.1 — OLC latch for the B-tree path.**
  - When `cascade-btree-core` lands, its page reads use an optimistic latch (version-validated shared read) instead of copy-out. All other consumers, including undo chain walks, keep copy-out guards (a walk holds no latch across its next lookup).
  - The OLC latch and its version-validation protocol are `loom`-tested; a failed validation retries the read.
- **FR-2.2 — Scan admission (`AccessHint`).**
  - The lookup API takes an `AccessHint` (`#[non_exhaustive]`; `Normal` default). `Scan`-hinted pages install into a bounded per-core ring, not the shared page table; ring slots drop oldest-first, observing FR-1.5. A second touch of a ringed page promotes it into the shared table.
  - A `Scan` hint on a page already resident in the shared table hits the resident copy without demotion; the ring is install-on-miss only (review finding M8). Ring pages are excluded from `evict_page` and diagnostic scans but counted in the FR-6.1 gauges.
  - API reservation is v1; the ring is v1.5, landed with the executor's first full scan.
- **FR-2.3 — Miss deduplication via CLAIM.**
  - A loader claims the table slot before starting `PageSource` I/O; concurrent lookups of the same missing page observe `Contended` (distinguishable claim variant) and retry. At most one concurrent read of a given page runs; if a load is abandoned or fails, the claim releases (panic-safe, FR-1.8) and a retry may start a new read (review finding L2 — the guarantee is concurrency exclusivity, not exactly-once).
- **FR-2.4 — Undurable-window backpressure (mini-transaction seam).**
  - Ordering first: a group's records are appended to the log **before** any of them is applied to latched pages, and no page leaves the cache while any record of its group is above the durable LSN (the FR-1.5 eviction rule is the enforcement of the second half; review finding L3).
  - The seam counts, per scope, frames whose page LSN is above the durable LSN. Before appending a group, if `undurable(scope) + group_pages ≥ cap` (config, default 1,024 pages), the seam awaits durability of the scope's oldest applied LSN with a bounded wait (injected timer; default bound is 10 group-commit budgets, config). On wait timeout the mini-transaction fails with a distinct transient error (`LogStalled`); no LSN is ever reserved that cannot be applied.
  - **The wait may run while the mini holds page latches** (the cap is only checkable once the walked pages are known). This is a stated consequence, not an accident: under a log stall, page groups on that scope stall behind the wait, bounded by the wait limit, and strictly narrower than the commit stall already in progress on the same scope. The wait must be cooperative (yielding), never a spin (review finding M2).
  - On a follower or read replica the wait source is the applied LSN, not a local log.
  - The per-scope counter is lock-free on the apply path (Rule 11 loom test).

## 3. Working memory kit (`cascade-memkit`, new L0 crate)

- **FR-3.1 — Memory classes.** Every allocation site belongs to exactly one class and names its cap at birth: **F** fixed substrate (pre-allocated regions), **D** dynamic working memory (arena + meter), **S** capped caches (entry/byte cap + eviction policy), **T** transient unbounded work (declared work-memory cap, spills at the cap). Uncapped growth is a review-blocking defect.
- **FR-3.2 — `CoreArena` (per-statement bump arena).** [V1]
  - Statement-scoped, `!Send`, bump allocation, wholesale reset at scope end. A byte cap (the statement's work memory, from config) returns `MemError::ArenaFull` when exceeded; the executor's translation rule is FR-5.3.
  - **API shape (from the V1 review, R2-H2):** allocations must remain valid while later allocations happen — an `&mut self`-borrowing `alloc` would make holding two arena objects simultaneously impossible to compile. The arena is lifetime-parameterized (`CoreArena<'a>` with interior mutability over an `UnsafeCell` bump pointer; `alloc<T: Copy>(&self) -> MemResult<&'a mut T>`), the `no-Drop-runs` invariant documented at the `unsafe` boundary.
  - Nested statements (PL/pgSQL, triggers) open child arenas capped by the parent's remaining budget; a child's failure does not corrupt the parent.
  - Chunks recycle through a per-core pool (FR-3.3) at reset.
- **FR-3.3 — Per-core buffer pools.**
  - Fixed-size recycled buffers (guard copies, row-batch chunks, wire output), **`Send`** so output buffers may cross cores legally, backed by one freelist per core **touched only by its own core** (final review TL-M5: foreign drops go to the allocator, never pushed cross-core, so each shard is single-accessor — a plain non-atomic list, no CAS, no ABA surface). A buffer dropped on a foreign core falls back to the global allocator and counts a recycle miss (gauged, FR-6.1) — the home-shard id travels in the buffer (API shape from the V1 review, R2-M2: an `Rc`-held pool would be `!Send` and make this clause unimplementable).
- **FR-3.4 — Meters.**
  - `MemMeter` hangs off `OpCtx` (Rule 8: identity travels explicitly) and reports named byte gauges (`statement`, `session`, `temp_in_memory`) through telemetry's existing `UsageSink`. memkit adds no new cross-component contract. v1 records; per-database limits arrive with the governor (product §8.1).
- **FR-3.5 — No abort on the request path.**
  - Allocation failure is a value (`MemError`), never `handle_alloc_error`/abort/panic; enforced by CI lint outside memkit (§9 of the design).

## 4. The ledger

- **FR-4.1 — Boot-time arithmetic.** The composition root constructs a ledger naming every F-class region (frame regions per NUMA, log staging, blockdev fixed buffers, per-core pool depths), every per-scope fixed term, and every Class-S cache cap. **The boot check sums only terms that are resident by construction** — F regions, per-scope fixed terms, and Class-S caps. Session working memory is *not* summed as a cap product: it is admission-controlled live at accept (FR-5.4) against a budget constant in the ledger, because summing 50,000 worst-case arena caps would strand tens of GiB that quiet sessions never touch (review finding M1). `check()` refuses a configuration whose resident sum exceeds machine RAM × safety fraction (0.9), naming the offending line. Machine RAM is read through the runtime adapter (Rule 4); no component reads it directly.
- **FR-4.2 — Self-sizing default.** With no explicit size, `frames` defaults to `(machine RAM − ledger resident sum) × 0.7`, divided across NUMA nodes by core counts, rounded to 2 MiB hugepage multiples. If the default overcommits the machine, boot shrinks the frame default toward a configured minimum floor before refusing — refusal only when even the floor does not fit (review finding M7). Operators set fractions and caps, never byte counts (product §4.1 "limits and policy, not health"). Run-time resize of the frame region is out of scope; a restart applies a new size.
- **FR-4.3 — Hugepage advice.** The frame mapping advises `MADV_HUGEPAGE` behind a boot flag (off by default, kept until measured, decision M-6).
- **FR-4.4 — Measurable targets (the budgets as requirements).**
  - Per-scope idle footprint ≤ 1 KiB × 10,000 open scopes per node (architecture §2.4, §6), asserted by gauge in a density test.
  - The session budget is sized for 50,000 connections per node (architecture §6); FR-5.4's admission check passes at that count with the default session cap.
  - **Commit path:** no allocator traffic, and at most O(1) uncontended atomic operations added by the memory layer, on any commit-path step (architecture §4.8's contention budget). Pins, copies, and meters on the commit path obey this.
  - **Follower apply is allocation-flat:** applying a record group allocates from Class-F pools only (architecture §6's < 100 ms lag budget).
  - The ledger check passes on the reference node (64 cores / 2 NUMA / 256 GiB, defaults).

## 5. Admission, backpressure, and the OOM law

- **FR-5.1 — Degradation order.** Under memory pressure the system degrades in this order: wait (backpressure: FR-2.4; log group commit) → shrink (evict, spill Class T to `TempStore`, trim Class S by LRU) → refuse (admission) → controlled error. Never a hang, never a kernel OOM, never an abort (FR-3.5).
- **FR-5.2 — Write admission.** The seam cap (FR-2.4) is the write-side bound; `PoolFull` after the cap indicates a defect and is monitored as such (FR-6.1).
- **FR-5.3 — Statement admission.** A statement that exceeds its arena cap spills if its operators can spill (Class T, into `TempStore`, per-database accounted), else fails with PostgreSQL's out-of-memory SQLSTATE `54000` (`ERRCODE_OUT_OF_MEMORY`, class 54, mapped by `cascade-error`). Spill is always preferred over error (review finding L1 corrected the class).
- **FR-5.4 — Session admission.** The accept path checks live session count and the live session-memory gauge sum (per-core counters summed on read, the runtime's Tier-B metrics pattern) against the ledger's session budget before placement, and refuses with `53300` (`too_many_connections`) when the budget is exhausted.
- **FR-5.5 — Spill bounds.** Class T spill is accounted per database through `OpCtx` into `TempStore` (architecture §4.3); the memory side guarantees the *trigger* (cap reached → spill) and the accounting hook, not the disk management.

## 6. Observability

- **FR-6.1 — Memory sysview (`cascade_memory` and per-database views).** A `SystemViewProvider` reports, per region: configured cap, live bytes, and, where applicable: per-database pin/residency counts (real, not sampled), hit/miss and eviction counters, ring and pool recycle gauges, per-scope undurable counts, arena cap headroom, degraded-affinity flags (FR-1.2), and `PoolFull` occurrence counters.
- **FR-6.2 — Undo retention visibility.** Per database: undo bytes resident, undo bytes per second, watermark age, and the identity of the oldest holder. (The holder itself is `cascade-watermark`'s data; the memory layer surfaces the residency numbers its meters produce.) This is the memory side of product §4.1's "bounded and visible" undo.
- **FR-6.3 — Ledger report.** The boot-time ledger check and its outcome are queryable (the configured regions, their caps, and the machine budget they were checked against).
- **FR-6.4 — Degraded-mode surfacing.** Any degradation (mbind refusal, hugepage advice not taken) is visible in the sysview, not only in logs.

## 7. Roles: leader, follower, replica, promotion

- **FR-7.1 — Follower mode.** With `leader = false`, misses fetch at the follower's applied LSN and never return a page newer than the follower's read snapshot (FR-1.5). Follower apply (record groups from the feed) touches resident pages only, applies whole groups atomically, uses pooled Class-F buffers, and drops records for non-resident pages at zero memory cost. In-flight apply buffers are bounded (bounded batch count); sustained overflow is backpressure toward the feed, never unbounded buffering.
- **FR-7.2 — Promotion.** On promotion, the pool's durable-LSN view is replaced with the new leader's view, and the seam's wait source (FR-2.4) switches to the leader's in the same swap. The swap is atomic with respect to lookups: a lookup sees the old view's rules or the new view's, never a mix.
  - **No page-table scan is required or permitted at promotion:** followers apply only durable records (architecture §2.3), so no cached page's LSN can exceed the newly confirmed durable LSN. The invalidation clause of the earlier draft is therefore vacuous by design, and its literal reading (scan all frames for stale LSNs) would have put an O(frames) pass — roughly 22 M frames on a 175 GiB pool — inside the failover budget (review finding H3). Compliance is asserted by test, not by mechanism: the promotion test asserts that no frame's page LSN exceeds the confirmed durable LSN.
- **FR-7.3 — Replicas.** Read replicas run the same pool with `leader = false` semantics; nothing in the memory layer distinguishes a follower from a read replica.

## 8. Interface laws on engines (cross-layer requirements)

- **FR-8.1 — One clock.** The cleanup watermark gates undo freeing, status retirement, and heap prune/vacuum. The memory layer provides no second clock and no purge of its own.
- **FR-8.2 — Undo residency is attributable.** Undo pages are in-scope pages; per-database accounting (FR-1.7) attributes them automatically. The undo-residency cap trigger (residency past the per-database cap forces resolution — cancel-oldest or fail-reader, product decision open) is *owned by `cascade-maintenance`/the engine*; the memory layer supplies the residency numbers (FR-6.2) and the same eviction/§12.5 laws as any other page.
- **FR-8.3 — Status window bounds.** The per-scope transaction status window (Tier B, `Send + Sync`) is bounded by stamp durability (access §13.1 D-1): entries retire when their stamp records are durable (leader) or applied (follower). It is a base-indexed deque over the monotonic word space (no wrap arithmetic). Subtransaction ids share the same per-scope monotonic word space (access layer §6.6 — every writing statement allocates one), so one deque covers top-level and subtransaction words; no second structure exists. Its gauge crossing the ledger cap surfaces a stamper defect. Loom-tested on the trim/extend boundary.
  - **Phase note (from the V1 implementation review, finding V1-H3):** the trim law is only fully satisfiable once the D-1 background stamper exists — and the stamper is explicitly *not* in the landed heap scope (heap-dml reserves record bytes 16–19 for it), and V1 builds no status pages. V1 therefore ships the window with **trimming disabled**: bound = the ledger cap, escape at cap pressure = status rebuild from the log's commit/abort records, trim activates when the stamper lands and drives the floor from fully-stamped words (`StampPos`). Pre-stamper growth arithmetic belongs in the stamper's landing decision (V1 impl design §12.4).
- **FR-8.4 — Purge needs no cache coordination.** Freeing undo segments requires no cache invalidation: freed segments' pages were already durable-covered and droppable.

## 9. Crash, restart, and shutdown

- **FR-9.1 — Nothing to save.** On graceful shutdown or crash, the pool writes nothing: cached pages are dropped, and recovery refetches from the page store. Restart cost is independent of data size (bounded by config × cores × scopes × sessions, per the ledger).
- **FR-9.2 — Drain.** Graceful shutdown releases pins as sessions end; no session can hold a pin across shutdown longer than its statement (pins never span awaits, FR-1.4).

## 10. Config surface (product §4.1: limits and policy, not health)

Configurable: frame fraction / explicit `max_frames` per NUMA, per-core pool depths, statement arena cap, session count and session-memory budget, Class-S cache caps, undurable cap per scope, undurable wait bound, scan-ring size, hugepage flag, ledger safety fraction. Non-configurable (fixed by design): the §12.5 eviction rules, the class system, the degradation order, the durable-LSN fetch rules.

---

## 11. Deferred (named so their absence is a decision, not an oversight)

- **TOAST out-of-line value memory** (decompression buffers, detoast copies): owner is the access layer's TOAST design; this document reserves only that detoasted values are Class D and flow through meters (FR-3.4).
- **Per-operator work-memory multipliers** (PG's `hash_mem_multiplier` lesson: hash joins legitimately want several times a sort's budget): v1 has one cap per statement; per-operator-class multipliers arrive with the first measured hash-heavy workload that a single cap starves.
- **Cache warm-up at open** (the `pg_prewarm` analogue): single-box restart starts cold by design (FR-9.1); a warm-up or replay-ahead mode is deferred until a measured restart-latency complaint exists. The managed service's warm followers are the real answer there.
- **A memory broker that rebalances budgets between consumers at run time** (SQL Server's memory brokers): deferred to the governor's enforcement phase (product §8.1); until then budgets are static and admission is live.
- **InnoDB's old/young LRU midpoint** as an alternative scan protection, and a BAS_VACUUM-style ring for heap vacuum's access pattern: both are fallbacks to evaluate only if the ring underperforms in the B2/L3 measurements.
- **Per-database eviction fairness inside a pool** (beyond the scan ring): v1 has none; the ring plus sim test `memory_noisy_neighbor_in_sim` are the guard. Reconsider when the governor enforces memory limits (product §8.1).
- **Columnar pool placement** (same pool with a page-kind tag vs its own layer): bpm CONTEXT's open question; the FR-1.5 kind reservation keeps both doors open.
- **Run-time page-cache resize**: out of scope (FR-4.2); restart applies new sizes. (InnoDB ships online resize; we deliberately do not — see FR-4.2's rationale.)
- **In-flight load dedup beyond CLAIM** (waiter queuing/broadcast): deferred until measured, per bpm CONTEXT.

---

## Appendix: adversary review of draft v0.1 (2026-12-13)

Findings from the same-day adversarial pass, graded H/M/L; every fix is applied in this v1.0 text.

| # | Sev | Finding | Resolution |
| :--- | :--- | :--- | :--- |
| H1 | H | **Placement was not versioned.** FR-1.2 derived a page's home pool from `PageId` + current affinity, but said nothing about affinity *migration* (runtime §2.5.4). An affinity change (or a quick flip back) could leave the same page cached in two pools; the old copy becomes reachable again and stale images get served — a correctness hole that dwell time only hides. Also unspecified: a `single`-affinity database whose working set exceeds its bound pool. | New FR-1.9 (versioned placement, stale frames are ordinary victims, correctness independent of dwell time) and FR-1.10 (feasibility refused at assignment time; no cross-pool fallback, I4b stands). Design test `affinity_flip_never_serves_stale` added. |
| H2 | H | **FR-1.7 was already violated by shipped code.** The shipped `PerDbAccounting` is one global `Mutex<HashMap>` locked on *every* pin and unpin — a single cross-database lock on the hottest path, serialized across all cores at 50,000 connections. The draft's FR-1.x section read as "already built", hiding the violation. | Landed-vs-to-build table added at the top; FR-1.7 names the shipped violation explicitly as to-rebuild (sharded or per-core-aggregated counters). |
| H3 | H | **FR-7.2's invalidation clause was unimplementable as written.** "Pages above the confirmed durable LSN are invalidated" implies an O(frames) scan (~22 M frames on a 175 GiB pool) inside the failover budget — and the clause is vacuous anyway, because followers never apply non-durable records (architecture §2.3). | FR-7.2 rewritten: no scan, mechanism removed, compliance asserted by test; the seam's wait-source switch joins the same atomic swap. |
| M1 | M | **Ledger session term was ambiguous**: the design's worked example says session caps are "admitted against a live gauge", while FR-4.1 summed "every session cap product" — two different arithmetic laws (50k × 1 MiB caps = 50 GiB stranded). | FR-4.1 fixed: the boot check sums resident-by-construction terms only; session memory is live-admission (FR-5.4) against a budget constant. Design §8 updated to match. |
| M2 | M | **FR-2.4's wait runs under page latches** (the cap is checkable only after the walked pages are known), and the draft neither said so nor bounded the wait. Under a log stall, latch-held waits would silently amplify the stall across the scope's trees. | FR-2.4 states the consequence explicitly, defaults the bound (10 group-commit budgets), forbids spinning. |
| M3 | M | **Unlogged frames are an unbounded residency class**: "never evicted in v1" with no inventory of producers and no cap law — one new unlogged writer would leak the pool. | FR-1.5: closed, enumerated producer list (v1: none); new producers require cap + OOM path in the same change; review-blocking otherwise. |
| M4 | M | **Undo residency (FR-6.2) presumes the pool can tell undo pages from data pages** — it cannot, with today's opaque frames; the bpm context's page-kind question was columnar-only and unanswered. | FR-1.5: `PageId` reserves a kind field (or kind-partitioned ranges) from day one; pool stays kind-agnostic except attribution/gauges. Decision M-8 in the design. |
| M5 | M | **No measurable targets.** The budgets (10k scopes, 50k connections, 2 ms commit, <100 ms lag, per-scope ≤1 KiB) appeared in the design but not as testable requirements. | New FR-4.4, one bullet per budget with its enforcement point. |
| M6 | M | **No pool-level promotion tests existed** (the design's test spec had status-window promotion U5 only). | Design test spec gains B9 (view-swap atomicity) and B10 (no frame above confirmed durable after promotion; no scan performed). |
| M7 | M | **Self-sizing default could refuse to boot** on small machines: no shrink-to-floor law existed between the default and refusal. | FR-4.2: shrink toward a configured floor; refuse only below the floor. |
| M8 | M | **Scan-hint edge cases unspecified**: hint on an already-resident page (demote? hit?), and ring pages invisible to `evict_page`/diagnostics. | FR-2.2: resident hit without demotion; install-on-miss only; ring pages excluded from scans, counted in gauges. |
| L1 | L | **Wrong SQLSTATE class**: FR-5.3 said "Class 53/54000-family" — `54000` is class 54 (`program_limit_exceeded`); class 53 is `insufficient_resources`. FR-5.4 named no code at all. | FR-5.3 → `54000`; FR-5.4 → `53300`. |
| L2 | L | **FR-2.3 overclaimed "exactly one read completes"** — false across loader panic/abandonment (a retry legitimately re-reads). | Reworded to at-most-one-concurrent; retries may re-read after release. |
| L3 | L | **Mini-transaction ordering was implicit** (log-before-apply, no page leaves before durable — architecture §4.4's promise, storage §12.5's invariant). | Stated as FR-2.4's first clause. |
| L4 | L | **Contention-budget traceability missing**: architecture §4.8's "at most one contended atomic, no locks" on the commit path was never carried into a memory requirement. | FR-4.4, third bullet. |
| L5 | L | **TOAST, columnar, fairness, resize, dedup-deferral were scattered or unnamed.** | New §11 Deferred, each with its owner/reopen trigger. |
| L6 | L | **Status-window sub-id space ambiguous** (do savepoint words share the deque?). | FR-8.3: sub-ids share the same monotonic word space (access §6.6); one deque, no second structure. |

Propagated to [`memory-design.md`](memory-design.md): §3.6 (placement versioning), §3.4 (wait default + latch consequence), §8 (ledger law), §9 (B9/B10 and the affinity test), §10.1 (decisions M-8, M-9).

---

## Appendix B: traceability matrix (round 2 — every requirement has a source)

**PostgreSQL cross-check** (buffer manager and memory machinery, PG 17–19):

| PG mechanism | Cascade requirement | Relationship |
| :--- | :--- | :--- |
| Shared buffer pool + buffer mapping lock partitioning | FR-1.2, FR-1.4 (sharded table, pin word) | Same shape; ours is per NUMA node, not process-global |
| Clock sweep / usage counts | FR-1.6 ladder (deliberately simpler) | Not adopted; §3.5 of the design |
| Bulk-read strategy ring buffers (`BAS_BULKREAD`) | FR-2.2 `AccessHint::Scan` ring | Adopted, with second-touch promotion |
| Per-backend copy of pages / pin-and-read in place | FR-1.4 copy-out guards, FR-2.1 OLC for btree | Hybrid: copy-out generally, OLC on the btree path |
| `work_mem` per operator + spill to temp files | FR-3.2 arena cap, FR-5.3 spill-first | Adopted; one cap per statement, multipliers deferred (§11) |
| `temp_buffers` per session for temp tables | Architecture §4.6 temptable (session memory + `TempStore`) | Owned by temptable; memory side is FR-3.4's `temp_in_memory` gauge |
| `clog` + hint bits + freezing | FR-8.3 status window; access §13.1 stamping | Effect adopted (bounded commit log); freeze scan deliberately rejected (D-1) |
| `shared_buffers` sizing / `huge_pages` | FR-4.2 self-sizing, FR-4.3 hugepage advice | Adopted as boot-time default, no operator byte counts |
| `pg_buffercache`, `pg_stat_io` | FR-6.1 sysview | Adopted as built-in views, no extension |
| Portals holding buffer pins across fetches (stalls `VACUUM`) | **FR-1.13 — explicitly forbidden** | PG lesson adopted as a prohibition |
| `pg_prewarm` | Deferred (§11) | Not adopted for v1; warm followers are the managed answer |
| Double buffering with the OS file cache | **FR-1.11 — forbidden** (product §4.2) | Structural: the pool has no file I/O at all |
| Full-page writes / WAL-before-data | Dead (storage §12.5) | No write-back exists to protect |
| `maintenance_work_mem` dead-tuple arrays | Nothing — page-at-a-time vacuum (heap design) | Not needed; the table-wide arrays do not exist here |

**Other engines:**

| Engine mechanism | Cascade requirement | Relationship |
| :--- | :--- | :--- |
| InnoDB old/young LRU midpoint (scan protection) | FR-2.2 ring | Same goal, different mechanism; midpoint is the §11 fallback |
| InnoDB undo tablespaces + history-list monitoring | FR-6.2, FR-8.2 (undo residency identity) | Adopted in undo-page form (same cache as data) |
| InnoDB online buffer-pool resize | Deferred (§11) | Deliberately not adopted (FR-4.2) |
| InnoDB change buffer / doublewrite | Nothing (compute side) | Page-store-side concerns; out of scope by the header note |
| Oracle undo retention + `ORA-01555` | FR-8.2 cap triggers; design §7.1 | Snapshot-too-old is latency first, then the capped resolution decision (product's open decision) |
| Oracle ASMM/AMM automatic memory management | FR-4.1 ledger + FR-4.2 self-sizing | Boot-time arithmetic instead of run-time rebalancing |
| SQL Server memory brokers / resource governor | FR-3.4 meters + FR-5.4 admission now; rebalancing deferred (§11) | Governor phase (product §8.1) |
| CockroachDB memory monitor + query quotas; TiDB `tidb_mem_quota_query` + OOM spill | FR-3.5, FR-5.3 | Same law: failure is a value, spill before error |
| Aurora compute page cache (plaintext, no write-back) | FR-1.1, FR-1.11 | Same model |

**Product definition:**

| Product requirement | Delivered by |
| :--- | :--- |
| §4.1 no vacuum on the default engine | FR-8.2/FR-8.4 memory-side laws (engine owns the mechanism) |
| §4.1 bounded, visible undo | FR-6.2, FR-8.2 |
| §4.1 self-sizing page cache, no tuning | FR-4.2, FR-4.4 |
| §4.2 log is the database, no checkpoints | FR-1.1, FR-1.5 (drop-eviction is what makes "no checkpoint" true) |
| §4.2 no double buffering on compute | FR-1.11 |
| §4.6 50,000 connections, session state per core | FR-4.4, FR-5.4, FR-3.2 |
| §8.1 per-database accounting from v1; statement memory later | FR-1.7, FR-3.4, FR-5.3 |

**Architecture design (v0.10.2) and layer map:**

| Architecture statement | Delivered by |
| :--- | :--- |
| §3.2 `cascade-pagecache` responsibility (never written back; mini-transactions as the only page change) | FR-1.1, FR-1.5, FR-2.4 |
| §4.4 page-cache promises (page LSN rule, durable-LSN eviction, miss fill, follower mode) | FR-1.5, FR-7.1 |
| §4.4 mini-transactions are the only way to change a page | FR-2.4 (seam; D-4 pending) |
| §2.4 density: idle scope holds metadata only, no tasks | FR-4.4 (≤ 1 KiB × 10,000) |
| §4.8 shared-memory engine, contention budget | FR-4.4 (commit path: no allocator traffic, O(1) uncontended atomics), FR-1.4 (Rule 11 loom) |
| §4.11 composition roots construct implementations | FR-4.1 (the ledger is theirs) |
| §4.12 self-sizing page cache; per-database accounting from v1 | FR-4.2, FR-1.7 |
| §6 budgets (2 ms commit, <10 s failover, 50 k conns, 10 k scopes, <100 ms lag, restart independent of data size) | FR-4.4, FR-9.1, FR-7.1 |
| §8 testing tiers (differential, sim, loom) | Design §9 test spec |
| Rule 6 (contracts ship fakes + conformance) | `DurableLsn` fake exists; memkit is a library, tested by K1–K7 |
| Rule 8 (context travels explicitly) | FR-3.4 meters hang off `OpCtx` |
| Layer map: `cascade-pagecache` is L3; no memory layer of its own | Design §10.2 must add `cascade-memkit` to the L0 component list (round-2 finding R2-M4) |

---

## Appendix C: adversary review round 2 (2026-12-13)

Scope of this round: completeness sweep (missing requirements), cross-check against PostgreSQL / InnoDB / Oracle / SQL Server / CockroachDB / TiDB / Aurora, and a full trace against product-definition, architecture-design, and the layer map. Round-1 findings were all verified fixed before this pass.

| # | Sev | Finding | Resolution |
| :--- | :--- | :--- | :--- |
| R2-M1 | M | **Product §4.2's double-buffering promise had no requirement.** "No double buffering between our page cache and the OS file cache" was true structurally but unstated and untestable; nothing stopped a future direct file I/O path. Also unstated: the pool holds plaintext pages (encryption is at rest only) — left implicit, someone could "optimize" by caching ciphertext or holding keys. | New FR-1.11. |
| R2-M2 | M | **Partial-install edge was unspecified**: a `PageSource` failure or loader panic mid-install could theoretically expose a half-written frame (the claim released, the table slot half-filled). | New FR-1.12: failed loads install nothing; tested with FR-1.8. |
| R2-M3 | M | **No portal/pin law.** PostgreSQL's real-world lesson: idling cursors hold buffer pins and stall `VACUUM`. Cascade's analogue is worse-stakes: an idle portal holding pins would stall eviction and, through the watermark, purge. Nothing forbade it. | New FR-1.13 (pins are statement-scoped; portals persist locators + snapshot only); design test B12. |
| R2-M4 | M | **`cascade-memkit` does not exist in the architecture's component list** (§3.2/layer map). The requirements referenced an L0 crate the architecture has never heard of — under architecture §"What this document is not", adding a component requires changing that document first. | Design §10.2 now proposes the architecture addition explicitly (L0, next to `cascade-telemetry`); decision M-5 covers the crate's existence. |
| R2-M5 | M | **Scope ambiguity**: nothing said the page store's and log store's own memory are out of scope, and the ledger's relationship to them (counts but does not specify) was implicit. | Header scope-boundaries note added. |
| R2-L1 | L | Class D NUMA locality was unstated (are arenas NUMA-local?). | FR-3.2: first-touch on core-pinned reactor threads; revisit on measurement. |
| R2-L2 | L | PG's `hash_mem_multiplier` nuance (hash ops want more than sorts) unaddressed. | §11 deferred with trigger. |
| R2-L3 | L | No `pg_prewarm` analogue decision (cold single-box restart). | §11 deferred; warm followers are the managed answer. |
| R2-L4 | L | SQL Server memory-broker rebalancing analogue unaddressed. | §11 deferred to governor phase. |
| R2-L5 | L | InnoDB midpoint-LRU and BAS_VACUUM-style vacuum rings: alternatives/fallbacks unnamed. | §11 named as fallbacks behind the B2/L3 measurements. |
| R2-L6 | L | Encryption posture of the compute cache unstated. | Folded into FR-1.11 (plaintext; keys live below `PageSource`). |

**Cross-checks that confirmed the document as written (no change needed):** the §12.5 drop-eviction model against Aurora's no-write-back compute cache; pin discipline and Rule 11 against PG's LWLock partitioning practice; `work_mem`/spill against TiDB and CockroachDB memory quotas; InnoDB history-list visibility against FR-6.2; Oracle's ASMM against the ledger's boot-time reading; PG ring buffers against FR-2.2; density (idle-scope cost) against architecture §2.4 and FR-4.4; restart independence against FR-9.1 and the ledger arithmetic.

CONTINUE
