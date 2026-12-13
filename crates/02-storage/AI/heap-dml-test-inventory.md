# Heap-dml test inventory (for review)

What every test in the heap-dml arc tries to do, and which class it
belongs to: **HAPPY** (the feature works), **CORNER** (an edge of the
design's own envelope), **ERROR** (a bad input refuses, by name, with
nothing written), **PROPERTY** (a law that holds across a domain, not
one example), **DIFFERENTIAL** (store vs an independent replay, byte
for byte), **CRASH** (a cut at a durability point; recovery equals the
acknowledged log). Every design-row test was also **mutation-run**: the
specific defect its row names was introduced once, the test failed, the
code restored — recorded per test below.

The arc's commits: `3fce629` (Task 1, WAL bytes), `ef73370` (Task 2,
slot states), `175d036`/`6c96f06` (review rounds 1–2), `52fa28d`
(PG18-comparison amendments), `3e97c78` (Task 3, prune), `139fd2b`
(Task 4, redo dispatch), `71abb04` (Task 5, routing), `097bf0f`
(Task 6, crash+soak), `57eec34` (Task 7, differential), `22f1d4a`
(Tasks 3–7 review round).

---

## Layer 1 — cascade-wal-format: the record bytes

`tests/golden.rs` — the one-way door, pinned byte for byte.

| Test | Does | Class |
|---|---|---|
| `heap_insert_v2_bytes_are_pinned` (F01a) | Type 10's every byte: type byte, segment, page, slot, cell verbatim. | HAPPY + format pin |
| `heap_stamp_deleter_bytes_are_pinned` (F01b) | Type 11's 21-byte payload: xmax at +10, flags at +18, clear byte at +20. | HAPPY + pin |
| `heap_relink_bytes_are_pinned` (F01c) | Type 12's all 18 payload bytes (review round 1 added the first 10 — a field reorder that kept the total had passed). | HAPPY + pin |
| `heap_slot_free_bytes_are_pinned` (F01d) | Type 14's 10 bytes. | HAPPY + pin |
| `heap_dml_records_round_trip` (F02) | All five types decode back to exactly what encoded them, incl. a prune with all three verdict lists populated. | HAPPY |
| `heap_prune_payload_layout_is_pinned` (F02b) | The prune's count/list arithmetic: counts at +8/+18/+26, lists between, lead segment/page pinned. | CORNER + pin |
| `heap_dml_damage_refuses` (F03) | For EVERY new type: a torn record (decode errs; the walker names Truncated), a bad CRC, a CRC-valid unknown type 15 — the refusal is *named*, not a CRC catch. | ERROR ×3 ×5 types |
| `a_prune_whose_counts_disagree_with_its_payload_refuses` | A CRC-valid prune claiming empty lists while carrying 10 verdict bytes → Corruption. Exists to make silent verdict-dropping impossible. | ERROR/corner · mutation: exact-end check `!=` → `>`, fails |
| `a_stamp_deleter_with_a_non_canonical_clear_byte_refuses` | clear byte = 7 → Corruption (only 0/1 canonical). | ERROR/corner · mutation: `!= 0` normalization restored, fails |

`src/lib.rs` unit tests — the shared laws, extended to the new family:

| Test | Does | Class |
|---|---|---|
| `encoded_len_matches_encoded_size` | Reserve-before-encode holds for every variant incl. the five new ones (the writer's watermark cannot walk off a record). | PROPERTY |
| `every_variant_roundtrips_with_sampled_payloads` | decode inverts encode for every variant, sampled payloads, seeded RNG. | HAPPY/PROPERTY |
| `header_xid_is_variant_xid_or_zero...` | The header-xid law across all 14 txn-carrying vs no-txn types. | PROPERTY |
| `unknown_type_byte_is_reported`, `payload_length_mismatch_is_corruption`, `unknown_version_is_reported` | Named refusals (pre-existing laws, unchanged). | ERROR |

`tests/walker.rs` — pre-existing frame-walker laws (truncation, CRC,
version), untouched.

---

## Layer 2 — cascade-page: the page format

`src/lib.rs` in-file tests — pre-existing layout goldens and boundary
laws, **untouched by the arc**: `layout_golden_literals`,
`full_boundary_is_exact` (291 cells), `append_boundary_holds_in_every_
page_state`, `malformed_images_are_refused`, etc. That they pass
unchanged IS test P06's evidence (marker-free M6-era pages parse
byte-identically). `next_word_bit_layout_is_pinned` was extended to pin
all five assigned flag bits (HAS_NEXT, HEAP_ONLY, TOAST,
`NEXT_XMAX_LOCK_ONLY = 1<<3`, `NEXT_XMAX_UPDATES_KEY = 1<<4`).

`tests/contract.rs`:

| Test | Does | Class |
|---|---|---|
| `slot_states_parse_report_and_refuse_p01` | Markers parse; `slots()` reports states (slot 0's offset pinned concretely at 8162); `cell()` refuses Dead/Redirect BY NAME carrying the state; `iter()` stays live-only; `set_xmax`/`set_next` refuse markers. | HAPPY + CORNER + ERROR |
| `parse_refuses_broken_markers_p01` | Redirect target out of range; target a marker (redirect-to-redirect, redirect-to-Dead); redirect-to-self; illegal encodings (0xC001, 0xD000, 0xE001, 0xFFFF — stray marker bits refuse). | ERROR ×4 classes |
| `append_into_reuses_only_unused_slots_p04` | Reuse fills an Unused slot without growth; Live refuses (SlotNotFree); Dead refuses (only vacuum releases); out-of-range refuses as data, not panic. | HAPPY + ERROR · mutation: reuse gate deleted, fails |
| `cell_refuses_an_unused_slot_p04` | The Unused arm of `cell()`'s refusal (round-1 gap). | ERROR |
| `append_into_never_writes_inside_the_slot_array` | The hostile post-prune shape (13 slots, slot 0 Unused non-final, free_offset 60, cells at the tail): a width-fitting cell is refused Full with the image byte-identical and still parseable; the fit lands exactly at the true bound; width still refuses first. The blocking round-1 bug's law. | CORNER/PROPERTY · mutation: bound reverted to the slot's own entry, fails |
| `the_worked_example_prunes_byte_for_byte_p02` | The design's D3 worked example: slot words after the prune (Redirect/Dead/Live/Dead), survivor bytes verbatim at the tail, free_offset reset exactly, gap zeroed, slot_count unchanged. | HAPPY · mutation: gap not zeroed, fails |
| `malformed_plans_refuse_atomically_p03` | Twelve malformed plans — free of Dead/Unused, redirect target out-of-range/Unused/self, relink on marker/freed slot, duplicate verdicts, both closure forms — each refuses with the image BYTE-IDENTICAL and still parseable. Plus (review round): an existing image marker pointing at a freed slot refuses; the closing whole-chain-death form applies and the page parses. | ERROR ×13 · mutation: the image-marker closure walk deleted, the new case passes unrefused — caught |
| `a_re_prune_retargets_the_marker_p05` | The marker retargets to the newer version, the old target goes Dead, the survivor is verbatim. | CORNER · mutation: retarget dropped, fails |
| `an_empty_plan_reproduces_a_packed_page_byte_for_byte_p06` | An all-empty prune on a packed page changes nothing — the strongest layout pin (it caught the inverted compaction order during development). | PROPERTY (no-op) |
| `the_whole_chain_death_prune_demotes_and_frees_in_one_pass_p07` | Redirect marker + dead tip freed in ONE pass (the PG18 verdict); post-transform closure passes; zero survivors resets the region. | CORNER · mutation: pre-transform closure reading refuses the demotion, fails |
| `redo_primitives_apply_over_raw_images` | The D4 surface over raw images: fresh-page init (D8), reuse, beyond-slot_count refusal writing nothing, corrupt cell refusing before any write, the deleter stamp's clear-then-OR (a shared-lock hint survives; `clear_next` ends the chain and drops HEAP_ONLY), flags outside the lock mask refusing before writes, relink and slot-free refusals (double free). | HAPPY + ERROR |

---

## Layer 3 — cascade-redo: record → page apply

Pre-existing laws (context, unchanged): first insert initializes and
matches the reference; applied LSN = the record's end; the S17 skip
skips validation; spill leaves the page identical; unplaceable/corrupt
cell/base refusals; reserved families refused not inert; LegacyInsert
loud refusal; page-neutral records inert; the fill-cursor laws.

| Test | Does | Class |
|---|---|---|
| `heap_dml_records_skip_and_apply_by_page_lsn_r01` | For all five types: below the page LSN → Skipped with a byte-identical image; at the page LSN → Applied with page_lsn = the record's end. | PROPERTY (idempotence) · mutation: S17 deleted from the SlotFree arm, fails |
| `insert_v2_placements_r02` | Fresh page initializes (D8); fresh slot appends; beyond slot_count refuses AT ANY FULLNESS writing nothing; Live refuses reuse; Unused reuses without growth. | HAPPY + ERROR |
| `the_cross_page_group_replays_and_is_idempotent_r03` | The cross-page update group (11, 12 on the old page; 10 on the new) composes byte-identically from a cold replay; the second pass is all Skipped; a pointer-less relink refuses by name; the HEAP_ONLY cross-page link refuses as SelfContradiction; a legal cross-page link carries NO HEAP_ONLY (law 1). | HAPPY + PROPERTY + ERROR |

---

## Layer 4 — cascade-pagestore: routing, ingest, serving, durability

### The S-suite (`tests/heap_dml.rs`)

Shared deterministic scenario: a type-5 era (two rows by the cursor),
the switch (a named insert), a HOT update on one page (11, 12, 10 —
the link heap-only), a cross-page update (two pages — the link carries
NO HEAP_ONLY), a delete (clear_next), the whole-chain-death prune,
vacuum (two slot-frees), slot reuse. Every group is a checkpoint in
the reference. The oracle (`common::Reference`): type-5 replays with
the page format alone (`append_cell` + spill); records 10–14 replay
through `cascade_redo::apply_record` — the same primitive the store
runs (D10). Neither side can vouch for itself.

| Test | Does | Class |
|---|---|---|
| `the_mixed_log_serves_the_replay_at_every_point_s01` | The whole scenario, never flushed: every page equals the replay byte for byte at the end AND as-of every checkpoint (chain-slice serving). | DIFFERENTIAL |
| `the_same_log_flushed_between_groups_s02` | The same log, flush between every phase — the doublewrite, home files and manifest in the path. | DIFFERENTIAL + durability corner |
| `the_era_switch_never_misroutes_s03` | A real type-5 spill behind it (3000-byte rows across pages), post-switch work on fresh named pages — no record mis-routed. | CORNER + DIFFERENTIAL |
| `the_chain_bound_counts_every_record_s04` | Three chained records (10, 11, 10) hold the chain at 3; the next record crosses the bound and the inline flush drains it exactly there — were 11 uncounted, the flush would fire one record later. | CORNER/PROPERTY · mutation class: an uncounted 11 changes the flush point |
| `a_prune_never_disturbs_the_routing_laws_s05` | A prune on the cursor's page leaves by-name routing intact; a second scope's pure type-5 era is untouched; a record-10 insert provably opens a fresh page by name. | CORNER |
| `an_aborted_inserts_bytes_leave_with_the_prune_s08` | The never-committed group (insert + its own delete, group-end on an ABORT): the store applies BOTH records; the page shows a live cell with the deleter stamped and the chain cleared; the committed prune removes the bytes; the served page never contains them; then a flush whose chain ends AT the prune publishes correct page_lsn metadata and the final verify passes (the review-round-9 shape). | CORNER + ERROR-adjacent · mutation: prunes stop marking slots Dead, fails on both the slot state and the leak assert |

### Crash and soak (`tests/crash.rs`)

| Test | Does | Class |
|---|---|---|
| `heap_dml_cuts_at_every_flush_operation_s06` | The mixed log flushes with a cut armed at EVERY device operation, both before and after each — every reopening catches up and every page equals the replay byte for byte; the store then keeps going with another heap-DML cycle and survives a plain crash after it. | CRASH (exhaustive cuts) |
| `heap_dml_random_cuts_across_a_long_run_s07` | 240 seeds; each mixes 4 type-5 pushes : 1 heap-DML cycle : catch-up : flush per 8-step rotation; a crash armed at a random step and operation; reopen, catch up, verify whole. Asserts ≥ 20 real crashes and > 2000 pages verified. | CRASH (randomized soak) |

### Differential (`tests/differential.rs`)

| Test | Does | Class |
|---|---|---|
| `random_mixed_workloads_equal_the_replay_t01` | 200 mixed groups — type-5 on segments 1–4, `HeapDmlGen` groups on segment 5 (the eras never share one: D2) — on a squeezed store; checkpoints and full byte comparisons every 40 groups; the whole history read as-of at the end. | DIFFERENTIAL · mutation: routing treats prunes as page-neutral (never chained, never applied), fails |
| `replay_until_every_boundary_equals_the_replay_t02` | After EVERY group of an update/delete/prune workload, every page read as-of that boundary equals the replay at that boundary — the chain is still live, so a skipped or mis-ordered record shows immediately. End-of-run history cannot do this: later prunes re-converge the bytes; below the materialized point the answer is TooOld. | DIFFERENTIAL (per-boundary) · mutation: the compose loop drops the first pending record, fails |

The generator (`HeapDmlGen`): a shadow model of each cycle page's slot
states (live with MVCC-delete and chain-link words, Redirect markers,
Dead, Unused; roots carry index entries) producing random legal plans —
inserts (fresh or reuse), HOT updates of updatable roots (stamping the
redirect TARGET, never the marker — the 500-seed legality bug the
review caught), deletes of tips and standalone rows, mid-page and
retirement prunes computed by the engine planner's rules (live tip →
redirect the root + free the middles; dead tip → the whole chain
frees, the Redirect → Dead demotion included), vacuum, reuse. Plans
are data — the generator's only duty is legality, proven by a 200-seed
× 200-group sweep with zero refusals.

---

## The mutation ledger (every "must fail when" proven once)

| # | Mutation (the defect introduced) | Test that caught it |
|---|---|---|
| 1 | Marker read as a raw offset in `cell()` | P01 |
| 2 | The Unused-reuse gate deleted from `append_into` | P04 |
| 3 | `append_into`'s bound reverted to the slot's own entry | boundary law |
| 4 | Prune's gap not zeroed | P02 |
| 5 | Redirect markers applied before validation (partial transform) | P03 |
| 6 | Retarget dropped from the prune apply | P05 |
| 7 | Closure read pre-transform (the demotion refused) | P07 |
| 8 | PRUNE's exact-end check weakened to `>` (verdicts silently dropped) | prune-strictness golden |
| 9 | clear_next byte normalized (`!= 0`) | clear-byte golden |
| 10 | S17 deleted from the HeapSlotFree arm | R01 |
| 11 | Record 10 routed by the cursor instead of its name | S01–S05 (4 of 5 fail) |
| 12 | Prunes stop marking freed slots Dead | S08 |
| 13 | Routing treats prunes as page-neutral | T01 |
| 14 | The compose loop drops the first pending record | T02 |
| 15 | The image-marker closure walk deleted | P03 (new case) |

One deliberate non-catch, recorded so nobody chases it: an S17
off-by-one on the relink arm is invisible to the differential BY DESIGN
— the reference replays through the same primitive (D10) — and R01
catches it at the primitive level. That division of labor is why both
layers exist.

---

## What the tests do NOT cover (known limits, stated for review)

1. **Cross-page HOT chains in the generator** — `HeapDmlGen`'s chains
   never cross pages; cross-page links are covered by the deterministic
   S-scenario and R03 only.
2. **The shared-primitive blind spot** — above; the reference and the
   store share `apply_record`, so primitive-internal defects belong to
   the primitive's own law tests.
3. **Era-straddling logs** — D2 says a correctly-produced log never
   mixes type-5 and heap-DML eras on one segment, and no test feeds one
   (the generator structurally cannot). If a log ever did, the
   differential would catch the mis-placement, but no test proves that
   today.
4. **Multi-scope heap-DML concurrency** — the background/scheduler
   machinery (`background.rs`, `concurrency.rs`) is exercised with
   type-5 workloads only; heap-DML records ride the same code paths but
   no test mixes scopes with heap-DML groups under backpressure.
5. **Real-device coverage** — `real_device.rs` (O_DIRECT power-cut
   gate) remains type-5 only.
6. **versions.rs** — the parked page-versions design; untracked, not
   part of this arc, deliberately untested here.
