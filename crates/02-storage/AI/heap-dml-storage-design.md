# Heap update and delete — the storage side

**Status:** v0.1 draft for Kenneth's review, 2026-12-13. Written against `main` at `08737ca`.
**Implements:** the storage half of the heap engine's MVCC milestone (heap design §4, §9; page design D1–D6): the log record types 10–14, the page format's slot-state amendment, the redo apply functions, and the page store's ingest of them.
**Brief:** Kenneth's request of 2026-12-13: an implementation design and a task list for update and delete support, review first. This is 02-storage's slice of access-layer Step 4 — not the heap engine itself.

---

## 1. What update and delete are, in plain language

PostgreSQL-style tables keep every version of a row. Today Cascade DB can only append: one log record type (heap insert) puts a new row on a page, and that is all. Two operations are missing:

- **Update.** Never overwrite the row. Write a new version, mark the old one as replaced, and link old to new so readers can still find the old one. When the new version fits on the same page and no indexed column changed, the link stays on the page ("HOT"), which is the cheap path.
- **Delete.** Do not remove anything. Mark the row's newest version as deleted.

Both work by **stamping** the old version's header words: the deleter field names the transaction that killed it, and the chain pointer names its successor. Those stamps are one log record each. Later, a cleanup pass called **prune** physically removes the dead bytes — and prune's decisions depend on transaction state the page store does not have, so a prune log record carries the *verdicts*, never the reasons.

The page store's job in all of this: when it ingests the log, apply these records to the pages it builds, exactly as the leader did. That is what makes a follower, a restart, or the page store's own background builder all produce byte-identical pages.

What this design is **not**: the heap engine. Conflict checks, visibility, row locks, prune planning, the free-space map — those live in `cascade-heap` and its layer-4 dependencies (visibility, row locks, cleanup watermark), which do not exist yet. This design makes the storage tier able to *replay* those operations the day the engine emits them, and lands nothing that depends on the engine.

---

## 2. What exists today, verified

| Piece | State |
|---|---|
| Record types 1–9 | `cascade-wal-format`: BeginTxn(1), Commit(2), Abort(3), LegacyInsert(4), HeapInsert(5), ClosedTsHeartbeat(6), HlcHighWater(7), BulkLoad(8), UnloggedMarker(9). **10 and up are free.** |
| The heap cell | `cascade-page`: `[len u16][xmin u64][xmax u64][next u64][payload]`, 26 bytes fixed. `xmax` (deleter) and `next` (chain pointer) fields exist in the bytes; **nothing writes them yet**. |
| Page mutators | `PageMut::set_xmax(slot, word)` and `set_next(slot, word)` **already exist** — the deleter stamp and the chain link are one line each on a pinned page. What is missing is slot states, the prune transform, slot reuse, and marker-safe accessors. |
| Redo | `cascade-redo::apply_record` applies HeapInsert only; page-neutral for markers; refuses LegacyInsert, BulkLoad, UnloggedMarker loudly. |
| Page store | `HeapInsertRedo` routes inserts by the sequential-fill cursor (`SegmentFill`), derived from the open page's header plus the pending chain's fill lengths. Updates and deletes would change that state (below). |
| The designs upstream | Heap design §4 (DML paths), §9 (records 10–14 proposed), page design D1–D6 (slot states, prune, redo primitives). Both are drafted, reviewed, and their decisions are Proposed — Kenneth has accepted H9 (sequential fill) only. |

---

## 3. Scope

**In this design:**

- `cascade-wal-format`: record types 10–14 with byte-exact payload layouts, golden-pinned.
- `cascade-page`: the slot-state amendment (Live / Redirect / Dead / Unused), marker-aware accessors, `PrunePlan` + `apply_prune` (compact-on-prune), `append_into` (slot reuse), and the redo primitives as a `redo` module.
- `cascade-redo`: `apply_record` dispatches the new types to those primitives; the sequential-fill rule keeps applying to type 5.
- `cascade-pagestore`: `HeapInsertRedo` becomes a plan that routes 10–14 by their named pages, applies them, and keeps its cursor law working across prunes.

**Out of scope, owned elsewhere:**

- **The heap engine's DML paths** (finding versions, conflict checks, row locks, HOT decisions, prune *planning*, the free-space map) — `cascade-heap`, access-layer Step 4. This design gives it the bytes; it arrives with its own slice.
- **The background commit stamper** (layer §13.1 decision D-1: replace in-flight words with commit timestamps after commit). It will add its own record family; this design reserves type bytes 16–19 for it so the table does not fragment.
- **The free-space map records (40–41)** — deferred with the FSM format decision (heap §12). Post-switch placement without an FSM means: new rows go to the tail page; dead space in earlier pages is reclaimed only when that page prunes (its own tail compacts). Bounded, understood, and the heap engine's to refine.
- **Branches** — read their parent pages at the fork LSN; that is the versions design's problem, parked separately.

---

## 4. Decisions at a glance

| # | Question | Decision |
|---|---|---|
| D1 | Which records | Heap §9's table, verbatim: 10 `HEAP_INSERT_V2`, 11 `HEAP_STAMP_DELETER`, 12 `HEAP_RELINK`, 13 `HEAP_PRUNE`, 14 `HEAP_SLOT_FREE`. Bytes 15 and 16–19 reserved (15 spare for the heap; 16–19 for the transaction layer's post-commit stamper, D-1). FSM records 40–41 deferred. |
| D2 | Who names the page | Every new record names `(segment, page_no, slot)` — replay takes placement from the record, no cursor. The sequential-fill cursor keeps serving type 5 only. A scope's log is cleanly ordered: its type-5 era, then its type-10 era; the two never interact, because the switch and first prune are the same milestone. |
| D3 | Slot states | The page design's D1 amendment, in place while the heap format is still major 0 (its `format_version` of 1 is major 0, minor 1 — no persisted deployment yet). Live / Redirect / Dead / Unused, marked in the u16 slot value's high bits. |
| D4 | Prune replay | The `HEAP_PRUNE` record carries verdicts (`free`, `redirects`, `relink`), never a watermark. `apply_prune` validates the whole plan against the image, refuses atomically, and compacts in the same pass. |
| D5 | Idempotence | Unchanged: a record applies only if its start LSN is at or above the page LSN. Prune records are idempotent the same way — the compacted image is the answer, and a re-applied prune is skipped by LSN. |
| D6 | Group atomicity | A HOT update is one group: records 11, 12, 10 in that order. The page store applies groups in LSN order; nothing below a group boundary is a replay state (S16). |
| D7 | Fill state after prune | The cursor derivation reads the post-prune header (free_offset moved up; slot_count never shrinks). Post-switch scopes route by name, so the cursor only ever serves type-5-era scopes, which never prune — the two states never mix. |
| D8 | Blank and fresh pages | `HEAP_INSERT_V2` on a never-written page initializes it; on a `Unused` slot it reuses (`append_into`); on a Live/Dead/Redirect slot it is corruption, refused. |
| D9 | `max_chain_records` | Counts every page record: 10–14 each count as one chain record against the bound, exactly as type 5 does. |
| D10 | The differential harness | `Reference::apply` learns the new records by replaying them through the same primitives the store uses — the differential law survives unchanged. |

---

## 5. The record types (one-way door: golden tests pin every byte)

All payloads are little-endian, fields packed in this order. The frame around them (`cascade-wal-format`'s header, length, CRC, LSN, epoch) is unchanged.

```text
10  HEAP_INSERT_V2      [segment u32][page_no u32][slot u16][cell verbatim]
11  HEAP_STAMP_DELETER   [segment u32][page_no u32][slot u16]
                       [xmax u64][next_flags u16][clear_next u8]
12  HEAP_RELINK          [segment u32][page_no u32][slot u16][next u64]
13  HEAP_PRUNE           [segment u32][page_no u32]
                       [free_count u32][free slots u16 × n]
                       [redirect_count u32][(from u16, to u16) × n]
                       [relink_count u32][(slot u16, next u64) × n]
14  HEAP_SLOT_FREE       [segment u32][page_no u32][slot u16]
```

- `HEAP_STAMP_DELETER` writes the deleter word and the next word's flag bits (`XMAX_LOCK_ONLY`, `XMAX_UPDATES_KEY`); `clear_next` also zeroes the pointer and `HEAP_ONLY` (a pure delete — heap §4.3). **The flag apply is clear-then-OR, never replace** (PG18 comparison finding 2 — PG: `*infomask &= ~lock_mask; if (bits) *infomask |= …`, `heapam_xlog.c:316-335`): the apply clears exactly the lock-flag bits the format defines, then ORs the record's — every other flag bit (e.g. `HAS_MANAGER_LOCKS`, set by `FOR SHARE` on the same cell) survives replay, mirroring record 12's preserve-law (heap §4.2, V17). The two lock bits are pinned in the page format as `NEXT_XMAX_LOCK_ONLY = 1<<3`, `NEXT_XMAX_UPDATES_KEY = 1<<4`; the record carries only the bits it means to set.
- `HEAP_RELINK` writes the pointer and `HEAP_ONLY` only, preserving the lock flags (heap §4.2, round-3 fix V17).
- `HEAP_PRUNE`'s verdict lists are the page design's `PrunePlan`, serialized in full — replay validates the plan against the image and refuses atomically on any failure (page design D2). The `free` list carries both Live slots (cell removed → Dead) and Redirect markers (the chain's last version died → D1's Redirect → Dead demotion, PG's whole-chain-death, `pruneheap.c:1171-1179`); validation and closure run on the post-transform redirect set; apply order redirects-then-frees.
- Bytes 15, 16–19 reserved as in D1.

---

## 6. The page format amendment (page design D1–D4, condensed)

- **Slot states** in the u16 slot value's high bits: `Live = 0x0000..0x1FFF` (an offset, today's only state), `Redirect = 0x8000 | target`, `Dead = 0xC000`, `Unused = 0xE000`. `slot_count` never shrinks; indices never renumber — they are half of a row version's address.
- **Marker-safe accessors**: `cell(slot)`, `set_xmax`, `set_next`, and the redo primitives refuse markers explicitly. Today `cell_offset` would read a marker as an offset and panic on bounds — the contract is a diagnosable refusal.
- **`parse` extends structurally**: markers are valid slot states; redirect targets are checked live and in range; `iter()` stays live-only; a new `slots()` iterator exposes `(slot, state)` for maintenance and prune planning.
- **`apply_prune(plan)`**: validate-then-apply — slots in range, redirect targets live, plan closed (no redirect points at a slot the plan frees) — then markers, relinks, and a tail compaction that copies surviving cells verbatim, rewrites slot offsets, resets `free_offset`, and zeroes the gap.
- **`append_into(slot, xmin, cell)`**: fills an `Unused` slot without growing the page; `append_cell` keeps its exact semantics and goldens.
- **Version call**: amend in place — the heap format is still major 0 (its stored `format_version` of 1 is major.minor: major 0, minor 1), and no marker-bearing page has ever been persisted. Pinned in `AI/CONTEXT.md` at landing: from the first persisted deployment, slot-encoding changes are a major bump.

---

## 7. The redo layer

`apply_record` gains five arms. Each dispatches to `cascade-page`'s new redo primitives (page design D4 — the format authority is the one legal writer of heap page bytes):

| Record | Applied by | Refuses when |
|---|---|---|
| 10 `HEAP_INSERT_V2` | `apply_heap_insert_v2(img, page, slot, cell)` — `append_into` on an `Unused` slot, fresh append at `slot == slot_count` | The cell is corrupt; the slot is Live/Dead/Redirect; the slot is beyond `slot_count` (any fullness — PG's offset law refuses `offsetNumber > limit` regardless of space, `bufpage.c:289-294`); the page is full at `slot == slot_count` |
| 11 `HEAP_STAMP_DELETER` | `apply_stamp_deleter(img, slot, xmax, next_flags, clear_next)` | The slot is a marker; the slot is out of range |
| 12 `HEAP_RELINK` | `apply_relink(img, slot, next)` — preserves the lock flags | The same as 11; plus a self-contradictory record: `HEAP_ONLY` set while the pointer names another page (HOT is never cross-page — PG asserts it at redo, `heapam_xlog.c:717-721`) |
| 13 `HEAP_PRUNE` | `apply_prune(img, plan)` — decode the verdict lists, validate whole-plan | The plan fails validation (slot out of range; a verdict's from-state wrong — `free` names a non-Live non-Redirect slot, a redirect source neither Live nor Redirect, a relink on a marker; a redirect target not live/in-range/heap-only; the plan not closed on the post-transform redirect set; survivors over the region) |
| 14 `HEAP_SLOT_FREE` | `apply_slot_free(img, slot)` | The slot is Live (would alias a future append onto a reachable row) or already Unused (a double free — PG asserts the shape at vacuum, `pruneheap.c:1674-1677`); Redirect frees only through the engine's row-gone rule, which orders the call (D1's table) |

All five keep the four redo laws: self-contained per page (a prune's verdicts ride in the record), deterministic, versioned, idempotent by LSN. Idempotence is the caller's page-LSN check, exactly as for inserts today.

The page store's cursor law keeps working across prunes (D7): post-switch scopes route by name, and a type-5-era scope never sees a prune, so the two never mix.

---

## 8. The page store's ingest

- **Routing.** Records 10–14 route to their named page — the cursor is not consulted. Type 5 keeps the sequential-fill cursor exactly as today. The plan refuses a 10–14 record that arrives in a scope still in its type-5 era? No — it cannot: the type-5 era ends when the leader upgraded, and upgrade is a deploy boundary; but a scope restored from an old backup plus new writes could straddle. The rule is simpler and total: **each record routes by its own type** — 5 by the cursor, 10–14 by name — and the two rules never consult each other. (The straddle consequence, pinned at the Tasks 3–7 review: record 10 moves the segment's `high`, so a type-5 record arriving after the switch — the old-backup-plus-new-writes case — routes by a post-DML page's header and lands where THAT says. The store does not refuse it; upgrade is a deploy boundary and a correctly-produced log never straddles. A straddling log is caught the way every placement bug is: the differential compares the served pages against the replay byte for byte.)
- **The chain.** Records 10–14 join the page's pending chain like inserts do, in LSN order, each one counted against `max_chain_records` (D9). A read's chain slice applies them in order; the prune among them transforms the composed state exactly as the leader's did, because the verdicts are the record.
- **`Route`'s `fill_len`.** For 10: the cell's length (it consumes tail space when the slot is new). For 11, 12, 13, 14: zero. The fill cursor folds these only when routing a later type-5 insert, which cannot follow the switch (D2) — so the folding law is unchanged and never exercised across the boundary.
- **Group order.** A HOT update's 11 → 12 → 10 land on possibly two pages: 11 and 12 on the old version's page, 10 on the new slot's page. Each page's chain receives its own records in LSN order; a read's chain slice per page composes the group exactly.

---

## 9. Crash windows and idempotence

| Crash point | On reopen |
|---|---|
| Any single record of a group synced, its group's last record not | The doublewrite holds no batch for that group; recovery does not complete it. The group's records are re-applied from the log on catch-up (idempotent by LSN). |
| The whole group synced, before the manifest | Recovery completes the doublewrite batch as today. The pages carry the group; the manifest catches up. |
| A prune applied, then a crash before later records | The compacted image is durable; later records re-apply onto it by slot. Slots never move, so the named-slot records re-apply exactly. |

The crash matrix gains cuts at each new record type's sync point; the soak extends to update/delete workloads.

---

## 10. Alignment

| Source | Requirement | How this meets it |
|---|---|---|
| Architecture §3.2 | `cascade-pagestore` merges the log into pages | Unchanged responsibility; more record families |
| Heap design §9, H8 | Record types 10–14, named page and slot, type 5 replayable forever | Verbatim |
| Page design D1–D4 | Slot states, plan-carried prune, compact-on-prune, redo primitives as the format authority's surface | Section 6 |
| Storage §12.4 | The four redo laws | Section 7 |
| S16 | The group is the unit of atomicity | D6 |
| S17 | Idempotent by LSN | Section 9 |
| Product §5.5 | `UPDATE` and `DELETE` work | This is their storage half |
| Heap design §12 | Row-lock flag bits and the FSM layout are due before Step 4 | The flag bits are named here (the next word's flag field); the FSM is deferred with its consequence stated (Section 3) |

---

## 11. Test design

Written before the code of each task; each case names the mutation that must make it fail. The oracle: a pure replay in the test that applies the same records through the same primitives to a scratch image — the differential law, per workload.

**Format and goldens (Task: `cascade-wal-format`)**

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| F01 | Encode each of the five records with hand-written fields. | The bytes equal the pinned goldens, field for field. | Any field moves, or a type byte changes. |
| F02 | Decode what encode produced, for every record type, including a prune with all three verdict lists populated. | Equal to the input. | Not a round trip. |
| F03 | Decode each type with, one at a time: a truncated tail, a wrong CRC, a wrong type byte. | Each is refused by the frame walker. | A malformed record decodes. |

**Page format amendment (Task: `cascade-page`)**

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| P01 | Append cells, mark a slot `Dead`, mark another `Redirect(target)`; parse. | `slots()` reports the states; redirect target checked live and in range; `cell(marker)` refuses with a distinct error. | A marker is read as an offset. |
| P02 | `apply_prune` with the page design's worked example (§D3's before-page). | The after-page matches the worked example byte for byte; `free_offset` reset; slot indices unchanged. | Cells move slots, or the gap is not zeroed. |
| P03 | `apply_prune` with a plan that frees a slot the plan also redirects; or redirects to a Dead slot; or names a slot out of range. | Refused atomically — the image is untouched. | A partial transform lands. |
| P04 | `append_into` on an `Unused` slot; on a Live slot. | The first fills the slot without growing the page; the second refuses. | A Live slot is reused. |
| P05 | A `Redirect → Redirect` retarget (re-prune after a HOT update). | The marker retargets; the newly freed slot goes `Dead`. | The retarget is refused or the old target stays live. |
| P06 | The format locks: the amendment still parses a marker-free M6-era page. | Byte-identical behavior for pages without markers. | Old pages stop parsing. |
| P07 | The whole-chain-death prune: a page carrying `Redirect(2)` from an earlier prune whose last version (slot 2) has since died; the plan `free: [0, 2]`. | One pass: slot 0 demoted Redirect → Dead, slot 2 freed; post-transform closure passes (no redirects survive). | A pre-transform closure reading refuses the only legal plan, stranding the chain behind extra vacuum passes. |

**Redo (Task: `cascade-redo`)**

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| R01 | Apply records 10–14 to scratch images, below and above the page LSN. | Applied / `Skipped` by the LSN law, per record. | Idempotence breaks for any new type. |
| R02 | Apply record 10 to a `Unused` slot and to a Live slot. | Applied; refused. | A Live slot accepts a cell. |
| R03 | Apply a HOT group (11, 12, 10) to two pages in one pass; replay from scratch. | Byte-identical images, including across the page boundary of the group. | Replay diverges from the leader's composition. |

**Page store ingest (Task: `cascade-pagestore`)**

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| S01 | Ingest a log of inserts then updates (HOT and non-HOT) then deletes then prunes, never flushing. Read every page at the log's end and at every earlier boundary. | Byte-equal to the replay oracle at every point. | Any divergence, or a newer-than-asked answer. |
| S02 | The same log, flushed between every group. | The same reads, after each flush. | Prune + doublewrite interact wrongly. |
| S03 | A scope that starts with type-5 inserts then switches to type 10. | The cursor serves the type-5 prefix by name thereafter; no record is mis-routed. | The cursor claims a type-10 record, or a type-5 record lands past the switch. |
| S04 | `max_chain_records` reached with mixed record types. | The bound counts every page record; the pause behaves as today. | 11–14 are uncounted. |
| S05 | A prune whose verdicts free the page the cursor names (a type-5-era scope cannot hit this; a post-switch scope can). | The cursor derivation reads the post-prune header and never routes a type-5 insert to a compacted page. | The cursor's fill state disagrees with the header. |
| S06 | Crash cuts at every operation of an update/delete/prune log; reopen and catch up. | Every page equals the replay. | Any cut breaks replay. |
| S07 | The 240-seed soak extended to update/delete/prune workloads. | The same. | A seed fails. |
| S08 | A delete of a row whose create was in the same never-committed group (an aborted insert). | The page store applies both records; the page shows the slot as the prune leaves it. | An aborted row's bytes leak into a served page. |

**Contract and differential (Task: harness)**

| # | Setup and action | Expected | Must fail when |
|---|---|---|---|
| T01 | The differential harness replays update/delete/prune logs through the same primitives. | Live pages equal replay, byte for byte, over random workloads (the heap design's replay-equivalence test, run through the page store). | The store and the replay diverge. |
| T02 | `replay_until(lsn)` over an update/delete workload. | Every intermediate read equals the replay. | A record is skipped twice, or applied out of order. |

---

## 12. Tasks

Each task is one or more commits: its tests written first and failing, then the code, then the mutation from the test's last column run once, then the gate, then commit. The gate is storage-scoped for code-only tasks — but **any task that adds or reshapes a shared type (a `WalRecord` variant, a `PageError` variant) must gate the full workspace**: every exhaustive match on that type anywhere in the tree breaks (round 2's finding: cascade-runtime's replay walked into the new family). Clippy stays zero-warning workspace-wide.

| Task | What | Tests first |
|---|---|---|
| 1 | `cascade-wal-format`: types 10–14, payload codecs, golden bytes | F01–F03 |
| 2 | `cascade-page`: slot states, marker-safe accessors, `slots()`, `append_into` | P01, P04 |
| 3 | `cascade-page`: `PrunePlan`, `apply_prune` (validate-then-apply, compact-on-prune), `apply_slot_free` | P02, P03, P05, P06 |
| 4 | `cascade-redo`: dispatch records 10–14 to the primitives; the sequential-fill cursor keeps serving type 5 | R01–R03 |
| 5 | `cascade-pagestore`: the plan routes by name, the chain counts new records, the cursor law across prunes | S01–S05 |
| 6 | Crash cuts and the soak extension | S06–S08 |
| 7 | Differential harness: `Reference::apply` learns records 10–14 through the primitives; `replay_until` | T01, T02 |

Tasks 4 and 5 are where update and delete become real to the page store; everything before is format and law, everything after is proof under crash and concurrency.

---

## 13. What this deliberately does not cover

- **The heap engine's DML paths** — conflict checks, visibility, HOT decisions, prune *planning*, row locks, the free-space map. They are `cascade-heap`'s Step 4, and they need the layer-4 components (visibility source, status table, lock manager, cleanup watermark) that do not exist yet. When they land, this storage slice is already able to replay their output.
- **The background commit stamper** (layer decision D-1). Its record family is reserved (bytes 16–19) and its apply is one more dispatch arm later.
- **The free-space map records** (40–41) and post-switch placement beyond the hint page. Deferred with the FSM format decision; the consequence — dead space in earlier heap pages is not reused until the FSM lands — is stated and accepted for the MVP.
- **`cascade-index`** — index entries carry their own visibility words and are stamped by the same transactions; index vacuum is a separate pass in a separate crate (heap H6).
