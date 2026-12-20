# 03-memory: What Is Left

**Status:** Current as of 2026-12-19. Plain-language ledger of remaining work for the memory component. Read this before picking up any memory task.

---

## What is done

Everything in the V1 scope that does not wait on another component:

- All four documents exist and are reviewed (requirements, component design, V1 implementation design, task list).
- The buffer pool does everything the laws require: versioned placement (affinity flips can't serve stale pages), per-database accounting with no hot-path lock, claim-first loads (one read per missing page, failed loads install nothing), the undurable window with its cap and wait, and guard buffers that recycle.
- The mini-transaction seam exists: the commit law (cap → wait → reserve → submit → apply) works, failures invalidate the group's frames, and the log range is released with no hole.
- memkit exists: statement arenas with caps, per-core buffer recycling, byte meters, session admission, the boot-time ledger, and the memory sysview surface.
- The status window exists with the log-rebuild escape (trimming is off until the stamper lands).
- The laws are tested: noisy neighbor, graceful stall degradation, never-evict-above-durable, density proxy, drain sweep — all green. Clippy is clean.

## Waiting on you (decisions)

1. **D-4** — the seam lives in the buffer-pool crate, and the raw write functions go private. Gates the last Slice D step (T8.5).
2. **D-2** — who builds the real transaction-layer pieces (status table wiring, lock manager).
3. **§12 open points** — four defaults are in place; the one with a real cost is the **stamper**: without it in V1, the status window grows ~0.9 GB/day at high write rates. Decide: pull the stamper forward, or accept the growth with the cap + log-rebuild escape.

## Waiting on other components (blocked, not forgotten)

- **T10.2 (B12 portal-pin test)** — needs the executor's statement-scoped pin discipline to exist.
- **FR-5.3's spill-or-error translation** — owned by the SQL executor at the operator boundary.
- **The ledger's wiring into `bin/cascade-server`** — the M1 server is a bare CLI with demo pools; wire when pools become bpm-backed.
- **`cascade-sysview-api`** — the crate the sysview trait impl waits for.
- **`cascade-sim` seeds** — the sim crate doesn't exist yet; the laws run as integration tests meanwhile.
- **The catalog's affinity feed** — the placement swap mechanism (the boot-static producer exists).
- **The runtime tick** — drives the frontier pass in production (tests drive it directly).
- **The status window's trim floor** — activates when the stamper lands.

## Later by design (phase-gated, in the requirements' phasing table)

- **V1.5**: the scan ring (API is reserved), waiter ergonomics for claimed loads.
- **V2·IOT**: the OLC latch, undo residency visibility, the undo laws' active halves.
- **Managed service**: follower mode, read replicas, promotion (single-box never runs them).

## Known debts (small, named)

- **Rule 11**: the undurable tracker needs a dedicated multi-threaded stress/loom test (unit tests + concurrent exercise exist; the dedicated test is an hour of work).
- **Commit-path allocations**: `encode_with_flags` returns a `Vec` — an `encode_into` in wal-format would make the commit path allocation-free end to end.
- **`page_exclusive` has no hint variant** (only `page_with_hint` exists) — symmetric when the ring lands.

## The rule that stays

Every change to memory behavior updates the requirements, the design, and this ledger in the same commit. A test that stops holding blocks the milestone — that is the whole system.
