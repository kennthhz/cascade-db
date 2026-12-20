# SQL MVP — remaining execution plan (slices 6–12)

What this is: the concrete, ordered plan to finish the SQL/catalog MVP.
Slices 1–5 are closed (see `sql-mvp-design.md` §19 for the full record).
This plan refines `sql-mvp-tasks.md` slices 6–12 into executable steps,
folds in every recorded follow-up from the review rounds and the spec
audit, and pins the protocol each slice must follow.

---

## 0. The protocol (every slice, no exceptions)

1. **Red → Green → Gate.** Write the failing tests first (the case IDs
   below), make them pass, then gate: `cargo test -p <crate>` +
   `cargo clippy -p <crate> --all-targets -- -D warnings`, plus a full
   workspace gate when the slice touches shared crates.
2. **Two adversarial review rounds per slice.** Round 1: a fresh
   subagent hunts for bugs and coverage holes against the design doc
   and live PG. Fix everything, re-gate. Round 2: verify the fixes and
   sweep the newly-touched code. Both verdicts + fixes land in §19.
3. **Live-PG is the oracle.** When a doc and a probe disagree, the
   probe wins (that law has already caught three wrong pins). Update
   the doc to match the probe.
4. **Never silently drop.** If the surface is unmodeled, refuse
   (0A000) or surface it in `unsupported` — the masquerade law.
5. **Shared tree.** Two sessions may run at once: commit with explicit
   paths, never `git add -A`. Kenneth's untracked
   `crates/02-storage/cascade-pagestore/src/versions.rs` must never be
   committed. Commits via Write-tool message file + `git commit -F`.
6. **Known flakes.** loadview-EWMA idle-settle and pagestore fakes fail
   under host load; isolated re-run before chasing.

---

## 1. Slice 6 — Catalog (PG-light, transactional DDL)

Goal: the seven real PG catalog tables, seeded from constants verified
against live PostgreSQL, with CREATE/DROP TABLE that participates in
transactions (uncommitted schema visible only to its creator).

### T6.0 — Golden bootstrap fixture (do this FIRST, everything else builds on it)

1. Bring up the reference cluster (recipe, if `/tmp/pgtest` is gone):
   `initdb -D /tmp/pgtest` → start on port 5433 with socket dir
   `/tmp/pgtest`, trust auth, user kennthhz, **C.UTF-8 collation** (the
   byte-identical gates depend on it).
2. Dump the bootstrap rows: the seven tables' self-rows (pg_type,
   pg_attribute, pg_class, pg_attrdef, pg_constraint, pg_index,
   pg_namespace), their index rows, row types, the four type rows for
   int4/int8/text/bool, and the two namespace rows (pg_catalog=11,
   public=2200). OIDs follow PG's real numbering; user objects start at
   FirstNormalObjectId=16384.
3. Generate the fixture (a checked-in constants file) and implement the
   seeder against it. Every OID in the seeder must trace to the fixture
   — no recollection.
4. Red: **CT-8** (the fixture-driven seeding test, row-by-row).

### T6.1 — `cascade-catalog-api` contract

1. Types per design §8.1: `CatalogReader` / `CatalogWriter` /
   `TableInfo` / `CatalogError`. Compile-only + fake stubs.
2. Red: **CT-2** (resolve), **CT-3** (schema version) against the fake.
3. Exit: green + clippy.

### T6.2 — `cascade-catalog` implementation

1. Seven bootstrap descriptors + the seeder + `Mutex<CatalogInner>`.
2. Resolve (reader path), transactional DDL (create/drop inside the
   world transaction), pending-DDL visibility (creator sees own
   uncommitted schema), publish/discard on commit/abort — the hooks
   slice 3's registry already exposes.
3. Red: **CT-1** (open seeds), CT-2.a/b (name resolution + error
   classes), CT-3.a (DDL row fidelity: pg_class/pg_attribute rows match
   the fixture), **CT-4** (concurrent same-name creates — one wins),
   **CT-5/5.a** (transactional DDL both ways: discard leaves nothing;
   publish is atomic), **CT-6/CT-7** (version bump + concurrent
   reader/DDL).
4. Exit: green + clippy.

### Fold-in from §19 (owned here)

- The dispatch registry's publish/discard counter bookkeeping gets its
  first real consumer — re-run the dispatch suite against the catalog.

---

## 2. Slice 7 — Analyzer

Goal: parse tree + catalog → fully typed statement (`BoundQuery`),
PG-exact error classes, literal coercion, parameter inference.

### T7.1 — Resolution

1. Files per design §9: `resolve.rs` (names, scopes), `expr.rs`
   (typing), `stmt.rs` (statement shapes).
2. Red: **AN-1** (happy paths: `t`→public.t, qualified, aliases),
   **AN-2** (every failure with its exact SQLSTATE), **AN-5** (ORDER BY
   forms), **AN-6** (LIMIT/OFFSET incl. negative → 2201W/2201X),
   AN-7 (`*, a` → 0A000).
3. **Apply the OrderSource tie-break pin** (design §9): bare ORDER BY
   name matching both an output alias and a source column → the output
   column wins (PG's documented rule).
4. **Correct §9's unknown-schema pin when landing**: the live probe
   answers **42P01** (`relation "nosuch.t" does not exist`) for a bad
   schema qualifier on a relation — not 3F000. The doc was corrected by
   the audit's probe law; the code must follow the probe.

### T7.2 — Coercion + params

1. Red: **AN-3** (the coercion matrix: `'42'`→int4/int8, `'true'`/bool
   forms + unique prefixes via `parse_text`, `42`→text → 42883, NULL
   anywhere, float-into-int → **0A000** as our documented cut), **AN-4**
   (param inference from INSERT target / comparison operand; SELECT
   `$1` → text fallback OID 25; first-wins on conflict).
2. Files: `coerce.rs` (the table), param inference in `resolve.rs`.

### Fold-ins from §19 (owned here)

- **INSERT column lists are validated here** (§19 F14): unknown column
  → 42703; the list must cover all non-defaulted NOT NULL columns
  (23502 surfaces at execution).
- `WHERE id = 'x'` → 22P02 at plan time (coercion via `parse_text`).
- bigint-range literal into int4 → 22003 at plan time (§9's pin).

---

## 3. Slice 8 — Planner

Goal: Bound → Plan for every statement shape; EXPLAIN rendering.

### T8.1 — Plan types + lowering

1. `Plan`/`SeqScanPlan`/… per design §10.
2. Red: **PL-1** (every statement shape lowers), **PL-3** (LIMIT/OFFSET
   arithmetic, negative refused downstream).

### T8.2 — EXPLAIN rendering

1. `Plan::explain_lines()` + a total expression printer over every
   `TypedExpr` kind (non-total match is a compile error — law).
2. Red: **PL-2** (goldens, PG-shaped lines without costs), **PL-4**
   (printer totality).
3. Exit both tasks: green + clippy.

---

## 4. Slice 9 — Executor

Goal: PG-exact evaluation and row-at-a-time (pull) execution over the
FakeTable engine; writes with Read Committed re-check.

### T9.1 — Evaluator

1. `eval.rs` over `TypedExpr` + `RowFrame`; **one evaluator, four call
   sites** (filter, projection, assignment, default).
2. Red: **EX-1** (arith promotion int4→int8, overflow 22003, div-by-0
   22012, 3VL truth tables, comparison/concat NULL propagation, IS
   NULL).
3. **Datum↔SqlValue mapping lands here** (§19 D7): the wire codec's
   `SqlValue` becomes the executor's cell value; wire encoding is then
   a direct map.

### T9.2 — Read path

1. `read.rs`: scan → filter → project → sort → limit, encoded through
   the wire module.
2. Red: **EX-2** read bullets + **EX-7** (per-Execute row counting for
   portal slicing).

### T9.3 — Write paths + RC re-check

1. `write.rs` + the outcome-mapping table (design §11.4).
2. Red: **EX-2** write bullets, **EX-3** (visibility through the fake),
   **EX-4** (Read Committed re-check: a row changed under us is
   re-evaluated), **EX-5** (statement failure → 25P02 → commit-as-
   rollback), **EX-6** (autocommit), **EX-8** (catalog guard: DDL in
   the same txn as DML is sequenced correctly).
3. Exit all three tasks: green + clippy.

### Fold-ins from §19 (owned here)

- INSERT arity mismatch → **42601** with PG's message ("INSERT has more
  target columns than expressions"), replacing today's 0A000.
- INSERT column-list NOT NULL enforcement → 23502.

---

## 5. Slice 10 — `cascade-query-api` + `cascade-query`

Goal: the L8 contract the session talks to, with a scripted fake +
conformance suite, then the real engine on SharedWorld + catalog.

### T10.1 — Contract + suite

1. Contract types per design §12.1 (`QueryService`, `ExecOutcome`,
   `ParsedPlan`, `EngineError`).
2. Red: **QE-1/QE-2/QE-5** (plan shapes, command tags, result formats)
   against the fake.
3. **Carry the warning law over**: the contract's `ExecOutcome::Txn`
   already carries `warning`; the fake + suite must exercise the
   25P01/25001 warning paths (they are now PG-pinned in §14).

### T10.2 — `QueryEngine`

1. The state machine per design §12.2: autocommit law, the warning
   paths (BEGIN-in-txn / COMMIT-ROLLBACK-idle / BEGIN-in-aborted),
   commit-as-rollback, catalog publish/discard on commit/abort.
2. Red: **QE-3** (txn paths incl. the new warning semantics), **QE-4**
   (params end-to-end), **QE-6** (portal slices), **QE-7** (COPY /
   CREATE DATABASE refusals), **QE-8** (schema-version bump forces
   re-analysis).
3. Exit: green + clippy; the T10.1 suite now runs against BOTH engines.

### Fold-in from §19 (owned here)

- `ALTER DATABASE SET numa_affinity = DEFAULT` — the reset-to-inherit
  form: PG accepts it (we answer 22023 today). Model the reset (the
  affinity row returns to inherit) or pin the refusal deliberately
  before slice 11 freezes the smoke script.

---

## 6. Slice 11 — Adapter + boot + live smoke

Goal: real engine behind the existing session, selected by a boot
flag; real psql end-to-end.

### T11.1 — Adapter + flag

1. `query_adapter.rs` maps `ExecOutcome`/`EngineError` ↔ pgwire
   (totality law: every variant matched).
2. `boot.rs` gains the `sql_engine` flag; **unset = DebugEngine,
   byte-identical** (the existing suite is the guard).
3. Red: **AD-1** (mapping totality), **AD-2** (flag selects; unset
   byte-identical).

### T11.2 — psql live smoke

1. The smoke script IS the test: **PS-1** (byte-identical output vs the
   reference cluster, C.UTF-8, over the full MVP surface), **PS-2**
   (error responses: code, message, position, fields — including the
   relation-context message forms).
2. Green: whatever the smoke exposes (fixes ride here).
3. Exit: PS-1/PS-2 green; existing tests green.

---

## 7. Slice 12 — Milestone gate

1. `cargo test --workspace` (the pre-existing storage-api page-source
   failure stays excluded) + `cargo clippy --workspace --all-targets
   -- -D warnings`.
2. DebugEngine suite untouched and green; commit ledger complete; §19
   updated to "milestone closed" with the final test counts.

---

## 8. Recorded follow-ups ledger (who owns what)

| Follow-up | Owner slice | Case |
| :--- | :--- | :--- |
| INSERT column-list validation (42703/23502) | 7 | §19 F14 |
| `WHERE id = 'x'` → 22P02 plan-time | 7 | AN-3/§9 |
| bigint literal into int4 → 22003 | 7 | §9 |
| float-into-int → 0A000 (documented cut) | 7 | AN-3 |
| ORDER BY alias-vs-source: output wins | 7 | §9 pin |
| Unknown schema → 42P01 (doc fix vs §9's 3F000) | 7 | audit probe |
| INSERT arity → 42601 | 9 | audit B10 |
| Datum↔SqlValue unification (D7) | 9 | §19 |
| `SET numa_affinity = DEFAULT` reset-or-pin | 10 | audit |
| Warning law in the real engine | 10 | §12.2/§14 |
| Message context forms ("of relation") | 9/11 | §14 note |
| PG 18 protocol 3.2 (CancelRequest secret) | post-MVP pgwire | audit skew note |

## 9. Risks and standing laws

- The live cluster (`/tmp/pgtest:5433`) may be gone when work resumes —
  the T6.0 recipe rebuilds it in minutes.
- loadview-EWMA + pagestore-fake flakes: rerun isolated.
- versions.rs stays untracked; push is manual (WSL2).
- Each slice lands as its own commit with explicit paths, message via
  Write + `git commit -F`.
