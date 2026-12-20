# 03-memory: V1 (MVP) Coding Task Breakdown

**Status:** v1.1, 2026-12-13 — v1.0 adversarially reviewed on correctness and completeness (Appendix F: 5M/6L, all applied; mirrors synced in requirements v1.3 phasing/FR-3.3 and design v0.5 §6.2/§12). Expands the task breakdown of [`memory-v1-design.md`](memory-v1-design.md) v0.5 (§10) into fully-described TDD tasks.
**Requirements:** [memory-requirements.md](memory-requirements.md) v1.3, **[V1] phase only** (its Phasing table is the scope authority). | **Design:** [memory-v1-design.md](memory-v1-design.md) v0.4 (types, signatures, defaults, failure paths — cited per task as §).
**Methodology:** Strict **Red → Green → Gate** TDD, matching the house style (`wire-tasks.md`). Every task writes failing tests first, implements the minimum to pass, and verifies exit criteria before moving on. A task that lands anything `Send + Sync` on a shared path carries its Rule 11 loom/stress item in its own Red list.

**Ratification gates (design §11):**
- ~~M-8 gates T1.1~~ **CLEARED — Kenneth ratified M-1..M-9, 2026-12-19** (T1.1/T4.2 executed under that ratification).
- **D-4 still gates T8.5 only** (the `pub(crate)` flip — everything else in Slice D proceeds).
- **§12 open points** are decisions, not blockers: if Kenneth answers them before the relevant task starts, the task bakes the answer in; otherwise the task implements the design default and the answer amends it.
- Executor-side dependencies that are *named here but owned elsewhere*: FR-5.3's `ArenaFull` → spill/`54000` translation (07-sql, at the operator boundary) and B12's portal-pin enforcement surface (executor/heap-AM seam). This document assigns their *tests* (T10.2); their code lands with the executor's own tasks.

**Working notes:** two sessions share this tree — land each task with path-scoped commits (`git commit --only -- <paths>`); full-workspace test + `cargo clippy --all-targets -- -D warnings` is every task's gate; heredoc commit messages mangle — Write the message to a file and use `-F`.

---

## Slice A — Parallel foundations (no inter-dependencies; start all seven at once)

- **T1.1 — `PageId` kind field + golden pack/unpack (`cascade-types`)**
  - *Goal*: Reserve the page-kind attribution (design §2, decision M-8) without changing any existing ID's bytes.
  - *Red*: Golden tests: existing `PageId` values construct/compare/hash byte-identically before and after the change; `kind()` returns `Data` for every pre-existing construction path; `undo()`/`status()`/`columnar()` constructors produce distinct kinds that never collide in `HashMap` placement with data IDs of the same scope/page; debug-format round-trips.
  - *Green*: Add the kind representation to the `PageId` struct (field or reserved discriminant — confirm the layout against the current struct first; the pool stays kind-agnostic except attribution).
  - *Exit Criteria*: `cascade-types` suite + clippy green; **zero** changes to any downstream `PageId` consumer required (compile is the proof); goldens pin the packing.

- **T2.1 — Accounting v2: registration model (`cascade-bpm`, scope-host touch)**
  - *Goal*: Replace the global-mutex `PerDbAccounting` (the review-H2 hot-path lock) with registry + descriptor-held cells (design §5).
  - *Red*: Gauge-exactness: N pins/unpins across simulated cores → `pinned(db)` exact at every step (cross-thread, driven from the existing non-glommio test harness). Idempotent `register` returns the same cell for a repeated DB id. Unregister with `pinned(db) > 0` is refused (returns Err, cell retained). Underflow test: a double-unpin trips the `debug_assert` in debug builds (review TL-L1 corrected the v1.0 wording — release builds *wrap*, they do not saturate; wrapping is a guard-law defect caught in debug, and `snapshot()` clamps its reads).
  - *Green*: `PerDbAccounting { registry: RwLock<HashMap<DatabaseId, Arc<AtomicU64>>> }` with `register/on_pin/on_unpin/snapshot` exactly as §5; `on_pin/on_unpin` are associated functions on cells (no map access). Wire the scope host to call `register` at scope open and hand the cell to engine instances.
  - *Exit Criteria*: Pool suite green with the new accounting; gauge feed (`MemSysView` consumer comes in T7.3 — expose the cells now, test the snapshot()) exact; clippy clean; the old `Mutex<HashMap>` code deleted in the same commit.

- **T3.1 — Placement versioning: consumer + law (`pools.rs`, `cascade-bpm`)**
  - *Goal*: Versioned page→pool placement with the stale-hit-as-miss law (design §3; FR-1.9). Producer arrives in T7.5 — this task defines and tests the consumer against hand-built snapshots.
  - *Red*: **B11** (differential, fakes only): cache pages under snapshot A; swap to snapshot B (an affinity flip); every served image is the current-home image; stale frames are never served. Pinned-stale case: hold a pin on a stale frame across the flip — the pinned frame is *not* dropped, the pin holder finishes normally, the frame ages out only after unpin (ladder-visible). Flip-and-flip-back case: A→B→A with the same page — no stale image ever served. `home_numa_v` goldens: `single`-affinity scope → its NUMA; `cross` scope → frozen hash; unknown scope → hash (the safe default).
  - *Green*: `PlacementSnapshot { version: u32, num_numas, single: HashMap<ScopeId, NumaNode> }` (keyed by **ScopeId**); `ArcSwap<PlacementSnapshot>` owned by the runtime wrapper; `home_numa_v`; per-frame `placement_version` stamp written at install; stale-hit → miss for the caller (refetch at current home), stale frame left to the ladder.
  - *Exit Criteria*: B11 + goldens green; existing placement parity goldens (the wrapper's current tests) still pass; clippy clean.

- **T4.1 — Miss-path atomicity + the claim variant (`cascade-bpm`)**
  - *Goal*: Failed loads install nothing; claims release on failure/panic; `Contended` distinguishes a claimed load from an exclusive pin (design §3/T4; FR-1.8, FR-1.12, FR-2.3's V1 half).
  - *Red*: **B13**: a `PageSource` fake that fails mid-load (and a variant that panics mid-load) leaves the table slot absent, the claim released, and a subsequent lookup takes the full miss path — no partial image is ever observable. Claim-variant test: a lookup concurrent with a claimed (in-flight) load returns `BpmError::Contended` with the *claimed* marker distinguishable from the exclusive-pin case (match-tested). Panic-release test joins the existing panic tests.
  - *Green*: **Claim-before-I/O** in the miss path (task-list review TL-M1 corrected "claim-before-install": the claim must cover the read, or FR-2.3's "at most one concurrent read" is unenforceable); claim released on every failure/panic path; the `Contended` error carries the distinguishable variant (enum arm or flag — keep `#[non_exhaustive]` hygiene). Concurrent lookups during a claim receive `Contended(claimed)` and retry-yield — de-facto dedup falls out; the V1.5 remainder is waiter *ergonomics* only (the phasing table's V1.5 row was re-worded to match — it wrongly claimed claim-before-I/O itself was V1.5).
  - *Exit Criteria*: B13 + variant tests green; the existing publish-race and pool-full tests unmodified and green; clippy clean. (Dedup *mechanics* beyond this stay V1.5 — this task adds no waiter queue.)

- **T4.2 — `AccessHint` API reservation (`cascade-bpm`)**
  - *Goal*: Reserve the scan-admission API now so the executor can already pass hints; build **no ring** (V1.5, decision M-1).
  - *Red*: **B8**: `AccessHint` is `#[non_exhaustive]`, `Normal` is the default, and every existing pool test passes byte-identically when rewritten to pass `AccessHint::Normal` explicitly; a `Scan` hint is accepted by the signature and behaves exactly as `Normal` today (pinned by test so v1.5's ring cannot silently change v1 behavior).
  - *Green*: Add the parameter to the lookup entry points; thread it to a no-op.
  - *Exit Criteria*: B8 green; full pool suite green; clippy clean.

- **T6.1 — `cascade-memkit` scaffold: error, class docs, lint gate (`cascade-memkit` new)**
  - *Goal*: The L0 crate's skeleton with the failure model locked before any allocator exists (design §1, §6; FR-3.1, FR-3.5).
  - *Red*: **K6** as a CI job step: the disallowed-method lint fires on a fixture that calls `handle_alloc_error` outside memkit, and does not fire inside memkit's own `MemError` construction. **K7** compile-fail fixtures: `CoreArena`/`BufPool`/`PooledBuf`/`ChunkPool` refuse `Send`/`Sync` assertions where the design says so (assert via a `static_assertions`-style test or a trait-based compile-fail). Crate docs state the four memory classes (FR-3.1) verbatim from the requirements.
  - *Green*: Crate skeleton (`error.rs` with `MemError::{ArenaFull { cap, requested }, NoMeter}`, `SessionAdmitError`; lib docs; empty arena/pool/meter/ledger/view modules with typed stubs); `clippy.toml` disallowed-methods entry; the dependency-edge lint file gains `bpm → memkit`, `mvcc → txn-api`, `bin → memkit` (design §1 — the CI check must fail on any other new edge).
  - *Exit Criteria*: Stub crate compiles; K6/K7 fixtures behave as specified; dependency-edge gate green; clippy clean.

- **T9.1 — `StatusWindow` core, trimming disabled (`cascade-mvcc`)**
  - *Goal*: The bounded per-scope status window with V1's honest bound law (design §7; FR-8.3's phase note): structure + gauges + **no trim path active**.
  - *Red*: Unit: `note_in_flight`/`note_resolved`/`status` truth table over base/extend boundaries (`Known`/`TooOld`/`Future`); growth is one byte per word; `base_word` never moves in V1 (a `trim_below` call is accepted but is a no-op under the V1 `TrimPolicy::Disabled` — pinned by test so the post-stamper activation is a one-line policy change, reviewed then). Gauge exposes `base_word`, `len`, `cap`. Poison tolerance: a poisoned lock never wedges lookups (unwrap-or-else pattern, tested).
  - *Green*: `StatusWindow { inner: RwLock<Inner> }`, `Inner { base_word, entries: Vec<u8> }`, one byte per word (0 unknown / 1 in-flight / 2 committed / 3 aborted); ledger-facing gauge; `trim_below` present but gated by the disabled policy; sub-ids ride the same word space (nothing extra).
  - *Exit Criteria*: Unit suite green; `loom` not yet required here (single lock, no trim) — the U6 loom lands with the trim path in T9.2; clippy clean; `cascade-mvcc → cascade-txn-api` edge added.


---

## Slice B — memkit completion + first consumers (after T6.1; intra-slice order: T6.2/T6.3/T6.4 first, T5.1 after T6.3, T6.5 after T6.2, T9.2 after T9.1)

- **T6.2 — `CoreArena`: lifetime-parameterized bump arena (`cascade-memkit`)**
  - *Goal*: The statement arena exactly as §6.1 — allocations stay valid while later allocations happen (review R2-H2's API).
  - *Red*: **K1**: reset returns chunk count/bytes to the `ChunkPool` exactly; **K2**: `ArenaFull { cap, requested }` *before* allocation past cap; **K3**: `child(cap)` refuses past `parent.cap − parent.used`, parent unaffected by child failure, child peak reports into the parent counter. Usage-shape test: allocate A, hold it, allocate B, hold both, write through both — compiles and passes (the R2-H2 regression test; fails to compile against any `&mut self` regression). Meter hook: `scoped` reports peak to the meter (fake meter).
  - *Green*: `CoreArena<'a>` with `UnsafeCell<BumpPtr>` + `Cell<usize>`, `alloc<T: Copy>(&self) -> MemResult<&'a mut T>`, `alloc_slice`, `child(&self, cap)`, `scoped(ctx, cap, f)`; chunk overflow beyond 2× high-water frees to the global allocator; the one `unsafe` with its SAFETY comment (Copy-only, scope-bound references, `!Sync`-justified `Cell`).
  - *Exit Criteria*: K1–K3 + usage-shape green; clippy clean (the `unsafe` block must be clippy-clean too).

- **T6.3 — `BufPool`/`PooledBuf`: Send buffers, home-shard return (`cascade-memkit`)**
  - *Goal*: Fixed-size recycled buffers implementable exactly as FR-3.3 (review R2-M2's Send design).
  - *Red*: **K4 both halves**: acquire/drop on the home core recycles (gauge shows hit); a `PooledBuf` *moved* to another core's task and dropped there frees to the allocator + recycle miss (gauge shows miss). Single-accessor discipline test: a shard touched by a non-home core trips the debug assertion (the invariant that replaces the v0.1 ABA machinery — see Green). Send/Sync assertions on `BufPool`/`PooledBuf` (K7 fixtures extended).
  - *Green*: **Simplified per task-list review TL-M5**: each shard has exactly one producer *and* one consumer — its home core (foreign drops go to the allocator, never pushed cross-core) — so the shard is a plain non-atomic freelist (`UnsafeCell` + debug-assert on the accessing core); no CAS, no Treiber stack, **no ABA question at all** (v0.1's ABA "verification" verified a hazard that cannot exist under the single-accessor invariant). `BufPool` itself stays `Send + Sync` (the `Arc` and the atomic gauge are shared); only shard *access* is single-threaded.
  - *Exit Criteria*: K4 + ABA + Send assertions green; a loom or stress pass on push/pop interleaving (the Treiber stack is Rule-11 material); clippy clean.

- **T6.4 — `MemMeter`: registration cells, gauges, session admission (`cascade-memkit`)**
  - *Goal*: Byte gauges per database + the FR-5.4 admission primitive (design §6.3, §6.4).
  - *Red*: **K5**: gauges attributed per database from `OpCtx`; conformance against telemetry's `UsageSink` fake (report carries the DB tag). Admission test: `try_admit_session` admits under budget, refuses at/over with `SessionAdmitError`, `note_session_end` releases; concurrent-admit overshoot bounded by in-flight accepts (documented tolerance — test the documented bound, not zero overshoot). Gauge names fixed: `statement_peak`, `session`, `temp_in_memory`, `live_sessions`.
  - *Green*: Registry cells per §5's model (report-time lookups only), `try_admit_session`/`note_session_end` with `fetch_add` on the budget gauge; UsageSink report path.
  - *Exit Criteria*: K5 + admission tests green; clippy clean.

- **T6.5 — Per-core `ChunkPool` at reactor boot (`cascade-runtime`)**
  - *Goal*: The runtime adapter creates each core's `ChunkPool` (design §6.1) so arenas get NUMA-local first-touch chunks.
  - *Red*: Test in the runtime's existing suite: each reactor thread observes its own pool instance (thread-local), chunks allocated on one core never service another (pool identity assertions); boot creates exactly one pool per worker.
  - *Green*: Thread-local `Rc<ChunkPool>` installed at reactor start; exposed to memkit through the agreed handle.
  - *Exit Criteria*: Runtime suite green; no behavioral change to existing runtime tests; clippy clean.

- **T5.1 — Guard copy-outs onto `BufPool` (`cascade-bpm`, `cascade-memkit`)**
  - *Goal*: The hottest allocation in the system (the 8 KiB guard copy) stops hitting the global allocator (design §6.2 "first consumer"; FR-3.3's consumer half).
  - *Red*: **K4-extended at the BPM level**: `page()` under load allocates from the pool (recycle gauge advances, allocator-counting test hook shows no global allocs on the warm path); guards dropped after the owning statement still recycle on-core; pool exhaustion falls back to the allocator transparently (correctness unchanged).
  - *Green*: `Bpm` (or the runtime wrapper) holds a per-core `BufPool<8192>`; `PageGuard`'s buffer comes from `acquire`; pool depth from `MemConfig` (T7.2 wires config — until then a compile-time default matching the ledger's worked numbers).
  - *Exit Criteria*: Full pool suite green (no behavior change beyond allocation source); recycle gauge visible; clippy clean.

- **T9.2 — Status window escape + `VisibilitySource` impl + the post-stamper trim stub (`cascade-mvcc`)**
  - *Goal*: The cap-pressure escape (log rebuild) and the seam where the stamper's floor plugs in later (design §7; FR-8.3).
  - *Red*: **U4** (differential): for words resolvable from a seeded log, a window lookup *missing* the entry (forced by a **`#[cfg(test)]`-gated** shrink hook — review TL-L4: no shipped backdoor) rebuilds from the log's commit/abort records via `LogSource` and agrees with the window answer; rebuild re-checks the window after the read (no clobbering a concurrently-written newer entry; review TL-L6's concurrency note). Cap-escape test: crossing the ledger cap triggers the rebuild path, not unbounded growth. **U6** loom: trim/extend/read interleave on the (policy-gated) trim path — run now against a test-enabled trim, so the post-stamper activation inherits a proven path.
  - *Green*: Rebuild function behind the `StatusLookup` seam; `VisibilitySource` V1 implementation over window + escape; `TrimPolicy` enum (`Disabled` default, `StampFloor(u64)` for the stamper era) — the stub only.
  - *Exit Criteria*: U4 + U6 + cap-escape green; **`cascade-mvcc → cascade-storage-api` dependency edge added** (review TL-L3 — the rebuild reads `LogSource`); clippy clean.

---

## Slice C — ledger, boot, observability (after T6.2–T6.4; T7.6 after T6.4)

- **T7.1 — `MemLedger` + `MachineMemory` + the boot check (`cascade-memkit`)**
  - *Goal*: Boot-time arithmetic with shrink-to-floor and named refusal (design §6.1/§9; FR-4.1, FR-4.2).
  - *Red*: **L1**: an over-committed config fails `check()` naming the offending region; a tight-but-legal config passes; shrink-to-floor reduces the frame default toward `frame_floor_fraction` before any refusal; below the floor it refuses naming the line. **An explicitly configured `frame_fraction` that overcommits refuses immediately** — shrink applies to the self-sized default path only (review TL-L6). Session memory is *not* a boot-check term (review-M1's law — a test asserts `session_budget` enters admission, not the resident sum).
  - *Green*: `MemLedger`, `MachineMemory` (injected RAM source; the runtime adapter implements it), `MemRegion` rows, `check()`, the self-sizing formula (`(ram × safety − resident) × 0.7`, NUMA split by core-share, 2 MiB rounding, 8 KiB frames), the `frames_per_numa(k)` accessor (FR-1.10's assigner consults it — the local-controller call-site is an external dependency, tracked in the matrix).
  - *Exit Criteria*: L1 + the M1-law test green; clippy clean.

- **T7.2 — `MemConfig` + boot wiring (`cascade-memkit`, `bin/cascade-server`)**
  - *Goal*: The config surface with the design's defaults (design §9; FR-4.1–4.4).
  - *Red*: **L2**: boot refuses an over-committed config end-to-end through the composition root's config path; every `MemConfig` default matches the design table (arena 1 MiB, session state 256 KiB, session budget 16 GiB, undurable cap 1,024 pages, wait 10× group-commit, floor 0.25, safety 0.90, hugepage off, chunk 64 KiB, guard depth 64); sysview registration happens exactly once.
  - *Green*: Config parsing; ledger construction **before** any component; pools from ledger outputs; sysview registration in the binary (Rule 3: wiring, no logic).
  - *Exit Criteria*: L2 + defaults tests green; clippy clean.

- **T7.3 — `MemSysView` + events ring (`cascade-memkit`)**
  - *Goal*: FR-6.1/6.3/6.4 observability from the structures themselves (design §8).
  - *Red*: Coverage test: `cascade_memory` has a row per registered region and values track live gauges across known activity (pin/unpin moves the number between two reads). Events test: `PoolFull`, `LogStalled`, `ArenaFull`, degraded-affinity, hugepage-not-taken each append a well-shaped row; the ring caps at 10k rows (oldest dropped). Ledger rows render with `kind = 'ledger'` (FR-6.3).
  - *Green*: `MemSysView` implements `SystemViewProvider` with both views; gauges pulled from accounting cells (T2.1), meter cells (T6.4), seam counters (T8.2), pool stats — one source of truth, no sampling. **Emission wiring for the bpm-side events lives here** (review TL-M3's split): the ladder's `PoolFull` return site and the mbind-refusal degrade path (FR-6.4's degraded-affinity row) feed the ring; `LogStalled`/apply-failure emissions land with their raising tasks (T8.3/T8.4), `ArenaFull` with T6.2.
  - *Exit Criteria*: Coverage + events + ledger-row tests green; clippy clean.

- **T7.4 — Hugepage advice under the flag (bpm frame mapping)** *(small)*
  - *Goal*: FR-4.3 (decision M-6): `MADV_HUGEPAGE` on the frame mapping, off by default.
  - *Red*: **B7**: frame counts round to 2 MiB multiples; madvise applied when the flag is set and not when unset (the off-default is pinned); refused/failed advice degrades silently (no boot failure).
  - *Green*: Apply madvise in the mapping path behind `hugepage_madvise`.
  - *Exit Criteria*: B7 green; existing mapping tests untouched and green; clippy clean.

- **T7.5 — Boot-static `PlacementSnapshot` producer (`bin/cascade-server`)**
  - *Goal*: The round-2 producer gap (review R2-M5): build the snapshot before any catalog feed exists.
  - *Red*: Producer tests: all-`cross` config → empty `single` map; local-metadata affinity → populated `single` map; version starts at 1; the wrapper serves the boot snapshot to T3.1's consumer.
  - *Green*: Build from config/local metadata at boot. The ArcSwap *swap* mechanism lands with the catalog's change feed — external dependency, tracked in the matrix.
  - *Exit Criteria*: Producer tests green; T3.1 passes against the real boot snapshot; clippy clean.

- **T7.6 — Session admission wiring (`cascade-session` acceptor)**
  - *Goal*: FR-5.4's call-site: the acceptor consults `try_admit_session` before placement (design §6.4).
  - *Red*: Acceptor test: over-budget refuses with PostgreSQL `53300` (via `cascade-error`) before any placement; under-budget admits and proceeds; `note_session_end` fires on disconnect teardown.
  - *Green*: One call before `ConnectionPlacer::place`; error mapping via `cascade-error`.
  - *Exit Criteria*: Acceptor tests green; session suite unbroken; clippy clean.

---

## Slice D — the mini-transaction seam (after T2.1, T6.x; T8.5 additionally gated on D-4)

- **T8.1 — Seam contracts + fakes + conformance (`cascade-bpm::mini_txn`)**
  - *Goal*: `DurabilityWait`, `LogAppend`, `SeamError`, `LsnReservation` exactly as design §4, with Rule 6 fakes (review L3's contract home).
  - *Red*: Conformance suite (generic over the traits, run against the in-module fakes): `reserve` returns contiguous base LSNs and fill slots; filling is sync; `seal` publishes; a dropped `LsnReservation` releases its range (no hole); `wait_durable(scope, lsn, bound)` resolves on durability advance, returns `WaitError::Timeout` at the bound (fake timer), `LogFailed` on log error — the adapter owns the clock (final review R3-L1).
  - *Green*: The two traits + error types + fakes, per §4's signatures (`DurabilityWait::wait_durable(scope, lsn, bound: Duration)`; `LogAppend::reserve/seal`).
  - *Exit Criteria*: Conformance green against fakes; clippy clean.

- **T8.2 — Per-scope undurable heap + frontier pass (`cascade-bpm::mini_txn`)**
  - *Goal*: The review-H1 min-heap: exact coverage tracking (design §4).
  - *Red*: Heap truth-table: stamp pushes `(page_lsn)`; the frontier pass pops exactly the entries ≤ `durable_lsn(scope)` and decrements once per pop (oldest-first — randomized LSN insertion order is the point, pin it); heap size ≤ cap by construction; gauge = count. **Determinism requirement (review TL-M2): tests drive the pass directly** through an injected entry point — the 10 ms cadence is production wiring, never a test's timing assumption. **Stress/loom**: push/pop/pass interleavings (Rule 11).
  - *Green*: `BinaryHeap` (min via reversed ordering) + `AtomicU64` per scope under the shard lock; pass cadence 10 ms or on wait — **the production driver is the runtime's shared background tick (runtime §9's scheduler), wired by the runtime adapter** (named external dependency; the pass is also the FR-6.1 gauge freshness bound).
  - *Exit Criteria*: Truth-table + stress green; clippy clean.

- **T8.3 — `MiniTxn` commit path (`cascade-bpm::mini_txn`)**
  - *Goal*: The four-step law (design §4): cap check + bounded wait → reserve/fill/seal → apply + stamp → heap update (FR-2.4).
  - *Red*: **B4**: cap reached → the next group *waits*, and completes once the fake durability advances; no `PoolFull` storm. **B5**: frozen durable LSN past the bound → `SeamError::LogStalled { waited }`, pool consistent. **B6**: per-scope undurable gauge equals the heap state between operations. Ordering test: append strictly precedes every apply (FR-2.4 clause 1 — assert via record/apply interleaving hooks in the fakes). No-cap-check-in-new test (review R2-L1): `new` fails only on handle errors. **Commit-path NFR test (review TL-M4, owns FR-4.4's third bullet):** an allocation-counting hook asserts the happy-path `commit_group` performs zero global-allocator calls and O(1) atomics.
  - *Green*: `MiniTxn::new(Vec<(PageGuardMut, LogRecordRef)>, log, wait, scope) -> Result<Self, SeamError>`; `commit_group(self)` implementing the law; `SeamError::{LogStalled { waited }, Log(StoreError), Contended(PageId)}`; **`LogStalled` events-ring emission wired here** (review TL-M3 — the raising site feeds the ring; the ring itself is T7.3's).
  - *Exit Criteria*: B4/B5/B6 + ordering + new-failure tests green; clippy clean.

- **T8.4 — Frame-invalidation failure path (`cascade-bpm::mini_txn`)**
  - *Goal*: The review-R2-M3 recovery: appended-but-unapplied groups never leave stale frames serving (FR-1.12's discipline at the seam).
  - *Red*: Apply-failure test: a redo-apply fake that fails (and one that panics) mid-group → the group's frames are marked victims; once the fake durability covers them, the ladder drops them and a refetch (which applies the recorded log) returns the *post-group* image; drop-before-seal releases the reservation with no LSN hole.
  - *Green*: Error path invalidates paired frames; reservation drop = release; engine-level abort remains the engine's policy (documented at the seam); apply-failure surfaces in the events ring alongside `LogStalled` (TL-M3's emission split).
  - *Exit Criteria*: Failure-path tests green; pool consistency assertions hold throughout; clippy clean.

- **T8.5 — `pub(crate)` flip of `write`/`write_logged`** *(gated: D-4 ratification + the heap path moved onto the seam)*
  - *Goal*: The D-4 recommendation-(a) endgame — only the seam mutates pages (FR-1.1; architecture §4.4).
  - *Red*: Compile-fail fixtures: external `write`/`write_logged` use stops compiling; the heap path's existing callers all route through `MiniTxn`.
  - *Green*: Visibility flip + caller migration, in one commit.
  - *Exit Criteria*: Workspace compiles with the raw writers crate-private; full suite green.

---

## Slice E — sim, external-seam tests, final gate (after everything)

- **T10.1 — Sim seeds + property invariants (`cascade-sim`, `cascade-testkit`)**
  - *Goal*: The §9.5 continuous invariants and the two memory sim tests, leader-only single node (V1 shape).
  - *Red*: **L3** (ring-independent form): a scan flood on one database does not push another database's hot set out beyond the floor (ladder + `PoolFull` accounting); **L4**: a stalled log store yields the §5.4 degradation order — wait → shrink → refuse → controlled error, no storm, no hang, no kill. **P1–P4** wired into the sim's step checks: purge never frees below the watermark; never evict above durable; no region exceeds its ledger cap; `Snapshot::visible` agreement across leader/page-store rebuild.
  - *Green*: Harness seeds + invariant checks after every sim step.
  - *Exit Criteria*: L3/L4 green across the seed sweep; P1–P4 continuously asserted; clippy clean.

- **T10.2 — Portal-pin test at the executor seam (B12)** *(external seam — lands with the executor/heap-AM)*
  - *Goal*: FR-1.13's test: an idle portal holds zero pins between fetches.
  - *Red*: **B12**: open a cursor over a table, idle across fetches; `pin_count` returns to its baseline after each statement; only session state + snapshot persist (review M4/V1-M4's ownership).
  - *Green*: The assertion helper in testkit + the executor-side statement-scoped guard discipline it verifies.
  - *Exit Criteria*: B12 green once the executor seam exists; tracked as blocked-until-executor until then.

- **T10.3 — Density + drain checks (`cascade-sim`/system test)**
  - *Goal*: FR-4.4's ≤ 1 KiB × 10,000 idle scopes and FR-9.2's drain law.
  - *Red*: Density: open 10,000 idle scopes on the reference config; resident per-scope bytes ≤ 1 KiB by gauge assertion. Drain: sessions ending release all pins (no pin outlives its statement; a shutdown sweep sees zero pinned frames).
  - *Green*: The two checks as sim/system tests.
  - *Exit Criteria*: Both green on the reference config; clippy clean.

- **T10.4 — Final gate: the FR → test matrix run**
  - *Goal*: Prove coverage — run every matrix row (impl design Appendix B) as a passing test.
  - *Red→Green*: The matrix, executed: each row's named test exists and passes; any red row blocks the milestone.
  - *Exit Criteria*: Full-workspace `cargo test` + `cargo clippy --all-targets -- -D warnings` green; matrix report attached to the task's completion note.

---

## Coverage matrix 1: every [V1] FR → tasks → tests

| FR | Tasks | Tests |
| :--- | :--- | :--- |
| FR-1.1 | landed + T5.1 (allocation source), T8.5 (seam-only mutation) | pool suite; K4-extended |
| FR-1.2 | landed + T3.1 | placement goldens; B11 |
| FR-1.3 | landed + T7.4 | B7 |
| FR-1.4 | landed + T8.3 (exception path) | ordering test in T8.3 |
| FR-1.5 | landed + T1.1 (kind attribution) | kind goldens; §12.5 suite |
| FR-1.6 | landed | existing ladder tests |
| FR-1.7 | T2.1 | gauge exactness; register/unregister tests |
| FR-1.8 | landed + T4.1 | panic tests; B13 |
| FR-1.9 | T3.1 + T7.5 | B11 + producer tests |
| FR-1.10 | T7.1 (`frames_per_numa`) + assigner call-site (external) | L1-adjacent |
| FR-1.11 | no code (architecture §9 lints) | cited gate |
| FR-1.12 | T4.1 | B13 |
| FR-1.13 | T10.2 (external seam) | B12 |
| FR-2.2 (API) | T4.2 | B8 |
| FR-2.3 (V1 half) | T4.1 | claim-variant test; claim-before-I/O exclusivity (TL-M1 alignment — the V1.5 row in the requirements' phasing table was re-worded to waiter ergonomics only) |
| FR-2.4 | T8.1–T8.4 | B4, B5, B6; conformance; heap stress/loom |
| FR-3.1 | T6.1 (class docs) | K6/K7 fixtures + review gate |
| FR-3.2 | T6.2 | K1–K3 + usage-shape |
| FR-3.3 | T6.3 + T5.1 | K4 + ABA + Send |
| FR-3.4 | T6.4 | K5 + admission |
| FR-3.5 | T6.1 | K6 |
| FR-4.1 | T7.1 | L1 |
| FR-4.2 | T7.1 | shrink tests |
| FR-4.3 | T7.4 | B7 |
| FR-4.4 | T7.2 + T10.3 + **T8.3** (commit-path NFR test, added TL-M4) | defaults; density; allocation-counting |
| FR-5.1 | T8.3 + T10.1 | B4/B5; L4 |
| FR-5.2 | T8.3 | B4 |
| FR-5.3 | executor-side dependency (07-sql) | executor suite |
| FR-5.4 | T6.4 + T7.6 | admission + acceptor tests |
| FR-5.5 | temptable/TempStore (owned there) | — |
| FR-6.1 | T7.3 (+ cells from T2.1/T6.4/T8.2) | L2; coverage test |
| FR-6.3 | T7.3 | ledger-row test |
| FR-6.4 | T7.3 | events-ring test |
| FR-8.1 | T9.1 (law honored: one clock) | U4 differential |
| FR-8.3 | T9.1 + T9.2 | U4, U6, cap-escape |
| FR-9.1 | structural (nothing to save) | existing crash suites |
| FR-9.2 | T10.3 | drain check |
| §9.5 P1–P4 | T10.1 | sim step checks |

## Coverage matrix 2: implementation-design section → tasks

| Design section | Tasks |
| :--- | :--- |
| §1 crates/modules/dep edges | T6.1 (scaffold + lint file) |
| §2 PageId kind | T1.1 |
| §3 placement versioning | T3.1 + T7.5 |
| §4 seam | T8.1–T8.5 |
| §5 accounting v2 | T2.1 |
| §6 memkit | T6.1–T6.5 + T5.1 + T7.6 |
| §7 status window | T9.1–T9.2 |
| §8 observability | T7.3 |
| §9 config/defaults | T7.1 + T7.2 |
| §10 stream map | this document |
| §11 prerequisites | per-task gates in the header |
| §12 open points | ratification notes (header) |

## Coverage matrix 3: test ID → owning task

B3-variant → T4.1 · B4/B5/B6 → T8.2–T8.3 · B7 → T7.4 · B8 → T4.2 · B11 → T3.1 · B12 → T10.2 (external seam) · B13 → T4.1 · B14-family (kind goldens) → T1.1 · K1–K3 → T6.2 · K4 → T6.3 + T5.1 · K5 → T6.4 · K6/K7 → T6.1 · U4 → T9.2 · U6 → T9.2 · L1 → T7.1 · L2 → T7.2 · L3/L4 → T10.1 · P1–P4 → T10.1 · density/drain → T10.3.

## Completeness statement

Every [V1]-phase requirement row of the impl design's Appendix B, every section of the impl design, and every named test maps to at least one task above; the two executor-side items (FR-5.3's translation, B12) are external-seam entries with their tests assigned here. A task that lands shared mutable state carries its Rule 11 item in its own Red list. Any future requirement or design change must update this document in the same commit, or the final gate (T10.4) fails by construction.

---

## Appendix F: adversary review of the task list (2026-12-13)

Focus: correctness of each task's Red/Green/Exit against design §, and completeness at task granularity. 5 Medium, 6 Low; all applied in v1.1, with mirror syncs into requirements v1.3 (phasing table, FR-3.3) and design v0.5 (§6.2, §12.5).

| # | Sev | Finding | Resolution |
| :--- | :--- | :--- | :--- |
| TL-M1 | M | **The phasing table's V1.5 row contradicted FR-2.3's V1 law.** FR-2.3 says "at most one concurrent read of a given page runs" — that *is* claim-before-I/O exclusivity, i.e. V1 behavior; the phasing table deferred "claim-before-I/O dedup" to V1.5, and T4.1's Green said "claim-before-install", a third variant that makes the claim unobservable (install is already under the shard lock). Three documents, three different claims about the same mechanism. | All aligned: V1 = claim covers the read (T4.1 Green corrected); de-facto dedup falls out of retry-on-`Contended`; V1.5's remainder is waiter *ergonomics* only. Phasing table re-worded; requirements v1.3. |
| TL-M2 | M | **The frontier pass had no production driver and no test-determinism story.** A 10 ms cadence run by a real timer makes tests slow and flaky, and nobody owned the tick in production. | T8.2: tests drive the pass through an injected entry point (cadence is never a test timing assumption); the production driver is named — the runtime's shared background tick (runtime §9), an external wiring dependency. |
| TL-M3 | M | **Events-ring emission points were unassigned.** T7.3 tests the ring, but nothing fed it: `PoolFull`/mbind-degrade from bpm, `LogStalled` from the seam, `ArenaFull` from the arena — each raises in a different task, and the ring would have shipped empty. | Emission split across the raising tasks: bpm-side in T7.3, `LogStalled` in T8.3, apply-failure in T8.4, `ArenaFull` in T6.2. |
| TL-M4 | M | **FR-4.4's commit-path NFR had no test owner.** "No allocator traffic, O(1) uncontended atomics" appeared in the requirements and the coverage matrix's FR-4.4 row pointed only at defaults + density. | T8.3's Red gains the allocation-counting assertion on the happy path; the FR-4.4 matrix row now names it. |
| TL-M5 | M | **`BufPool` was over-engineered, and its "verification" verified a non-existent hazard.** Each shard has exactly one producer and one consumer (its home core — foreign drops go to the allocator, never pushed), so the Treiber stack, the CAS, and the ABA discussion were all dead weight; K4's ABA test verified a hazard that cannot exist. | T6.3, design §6.2, requirements FR-3.3, and component design §5.2 all simplified: plain non-atomic per-core lists, single-accessor invariant debug-asserted, no loom item for the lists (the gauge keeps its counter-level Rule 11 note). |
| TL-L1 | L | T2.1's Red claimed release builds "saturate" — false: `debug_assert` is debug-only; release wraps. | Wording corrected; `snapshot()` clamps reads. |
| TL-L2 | L | Slice B/C headers understated intra-slice dependencies (T5.1 needs T6.3; T6.5 needs T6.2's type; T9.2 needs T9.1). | Headers state the intra-slice order. |
| TL-L3 | L | T9.2's rebuild adds a new dependency edge (`cascade-mvcc → cascade-storage-api` for `LogSource`) that no exit criteria mentioned. | Added to T9.2's Exit Criteria. |
| TL-L4 | L | T9.2's "test-only shrink hook" could ship as a backdoor into a component whose whole V1 point is that trimming is off. | `#[cfg(test)]`-gated, stated. |
| TL-L5 | L | `MiniTxn::new` returns `Result` with nothing to fail on (cap check is in `commit_group`; guards arrive by value). | Design §12.5 records it as an implementer's choice; T8.3 keeps the no-cap-check test. |
| TL-L6 | L | T7.1: shrink-to-floor applied ambiguously to explicit configs. | Explicit `frame_fraction` overcommit refuses immediately; shrink is default-path only. Stated in T7.1's Red. |

**Verdict:** coverage held (no FR or design section lost its task); the defects were mechanism-level mismatches between documents and one over-engineering. With TL-M5's simplification the slice-B pool task loses its loom item; with TL-M1's alignment the claim story is one law in three documents instead of three. Matrices 1–3 updated in place.
