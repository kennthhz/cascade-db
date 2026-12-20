# 06-catalog + 07-sql: MVP SQL Vertical — TDD Task Breakdown

**Status:** Finalized v1.0, 2026-12-13.
**Design:** [sql-mvp-design.md](sql-mvp-design.md) | **Requirements:** [sql-mvp-requirements.md](sql-mvp-requirements.md).
**Methodology:** Strict **Red → Green → Gate** TDD. Every task begins by writing failing tests against public API stubs, implements the minimal body, and verifies its exit criteria before moving on. Case IDs refer to the design doc's test matrix (§15). Known baseline: `cascade-storage-api`'s page-source conformance test fails on `main` (pre-existing, unrelated — excluded from every gate below).

---

## Slice 1 — `cascade-txn-api` (L4)

- **T1.1 — Contract types + truth tables**
  - *Goal*: The transaction seam's types compile and the visibility law is proven.
  - *Red*: TX-1 — 13 truth-table tests (7 creator rows + 6 deleter rows) against a scripted status source.
  - *Green*: `snapshot.rs` (`Snapshot`/`OwnView`/`TxnStatus`/`Visibility`/`RowVisibility`/`VisibilitySource`), `wait.rs`, `lock.rs`, `ctx.rs` stubs, `isolation.rs` per design §3.1.
  - *Exit*: `cargo test -p cascade-txn-api` green; clippy `-D` clean.

- **T1.2 — `SharedWorld` + `ScriptedWorld`**
  - *Goal*: A working per-database transaction world for the server and the suites.
  - *Red*: TX-2.1–2.9 — commit visibility, cross-session conflict detection, wait/wake, timeout, abort wake, savepoint sub-id abort, lock table laws, publish-before-closed, concurrency smoke.
  - *Green*: `world.rs` — xid counter, status map, wait registry, `RowLockTableImpl`, commit/abort/savepoint/rollback_to, `on_end` hook; `fake.rs` `ScriptedWorld` with injection knobs.
  - *Exit*: Both worlds pass their cases; clippy `-D` clean.

## Slice 2 — `cascade-access-api` (L5)

- **T2.1 — Contract types + keys**
  - *Goal*: The table contract's types per access-api design §5, plus the Int32 delta.
  - *Red*: AC-2 — int4/int8 key interleave, unique probe, descriptor validate, `Datum`↔`SqlValue` mapping totality.
  - *Green*: `ids.rs`, `row.rs` (+ `Datum::Int32`), `locator.rs`, `outcome.rs`, `scan.rs`, `caps.rs`, `descriptor.rs`, `error.rs` (with `sqlstate()`), `keys.rs`.
  - *Exit*: green + clippy.

- **T2.2 — Traits + FakeTable**
  - *Goal*: The contract traits and the in-memory engine.
  - *Red*: FakeTable unit tests (resolution both flavours, unique check, wait loop) per access-api design §8.
  - *Green*: `access.rs` traits, `fake/` module.
  - *Exit*: green + clippy.

- **T2.3 — Conformance suite + property test**
  - *Goal*: S1–S13 green on both flavours; the runner proven by the fake-vs-fake property test.
  - *Red→Green in one task*: the suite IS the test; the fake is the first implementation under it.
  - *Green*: `conformance/` (S2–S13 groups per design §9.2), `proptest` harness (C12).
  - *Exit*: `tests/conformance.rs` green both flavours; skip lists asserted; clippy.

## Slice 3 — `cascade-access-dispatch`

- **T3.1 — Dispatch enums + registry**
  - *Goal*: The executor's public `Table` enum with one arm, plus the RelId→Table registry with pending-DDL visibility.
  - *Red*: DP-1 — `forward_all` self-test; `TableRegistry` pending visibility (creator sees own pending table, others `None`; publish/discard transitions).
  - *Green*: enums + macro + `abort_unresolved` + `TableRegistry`.
  - *Exit*: green + clippy.

## Slice 4 — `cascade-pgtypes` wire module

- **T4.1 — `SqlValue` + wire codec + ordering**
  - *Goal*: One encoding authority for wire formats and value ordering.
  - *Red*: WT-1..7 — text parse rules per type, bool forms, text/binary round-trips with byte-exact vectors, binary decode errors, `compare` ordering, NUL refusal.
  - *Green*: `wire.rs` per design §6.
  - *Exit*: green + clippy.

## Slice 5 — Parser widening + DebugEngine migration

- **T5.1 — Widen the owned view**
  - *Goal*: The parser models the full MVP grammar (design §7) syntactically.
  - *Red*: PA-1 (statement goldens), PA-2 (expression goldens incl. precedence/parens/IS NULL/concat/params), PA-3 (PG's error text + position).
  - *Green*: new `Stmt`/`Expr` shapes + lowering from the protobuf tree; `Unsupported` for everything unmodeled.
  - *Exit*: green + clippy.

- **T5.2 — Migrate the DebugEngine resolver**
  - *Goal*: `cascade-runtime/src/sql.rs` compiles against the widened view; DebugEngine behavior unchanged.
  - *Red*: existing runtime tests (its suite is the red — they fail to compile until sql.rs migrates).
  - *Green*: `sql.rs` consumes `Expr` (column = const only, as today) instead of `Condition`/`Operand`.
  - *Exit*: runtime tests green; DebugEngine suite untouched; clippy.

## Slice 6 — Catalog (PG-light, D2)

- **T6.0 — Golden bootstrap fixture (do first)**
  - *Goal*: Every bootstrap constant verified against real PostgreSQL, not recollection.
  - *Red*: CT-8 — the fixture-driven seeding test (fails: no seeder yet).
  - *Green*: dump the seven tables' self-rows, index rows, row types, four type rows, namespace rows from local PG 16 (`psql`); generate the fixture (compact table-formats or hand-verified constants file); implement the seeder against it.
  - *Exit*: CT-8 green row-by-row; every OID in the seeder traceable to the fixture or pinned in design §8.2.

- **T6.1 — `cascade-catalog-api` contract**
  - *Goal*: The catalog contract compiles with its fake-driven suite stubs.
  - *Red*: CT-2 (resolve), CT-3 (version) against a fake catalog.
  - *Green*: `CatalogReader`/`CatalogWriter`/`TableInfo`/`CatalogError` per design §8.1.
  - *Exit*: green + clippy.

- **T6.2 — `cascade-catalog` implementation**
  - *Goal*: Bootstrap, resolve, transactional DDL, pending-DDL visibility, publish/discard.
  - *Red*: CT-1 (open seeding), CT-2.a/b, CT-3.a (DDL row fidelity), CT-4 (concurrent same-name creates), CT-5/5.a (transactional DDL both ways), CT-6, CT-7.
  - *Green*: seven bootstrap descriptors + seeder + `Mutex<CatalogInner>` + create/drop/publish/discard per design §8.2.
  - *Exit*: green + clippy.

## Slice 7 — Analyzer

- **T7.1 — `BoundQuery` types + resolution**
  - *Goal*: Parse tree + catalog → fully typed statement.
  - *Red*: AN-1 (happy paths), AN-2 (every failure with its exact SQLSTATE), AN-5/AN-6 (ORDER BY forms, LIMIT/OFFSET rules).
  - *AN-7* (`*, a` → `0A000`) rides T7.1's red list.
  - *Green*: `resolve.rs`, `coerce.rs`, `expr.rs`, `stmt.rs` per design §9.
  - *Exit*: green + clippy.

- **T7.2 — Coercion + params**
  - *Goal*: PG's literal coercion and `$n` inference.
  - *Red*: AN-3 (coercion matrix incl. the float-into-int `42883` cut), AN-4 (param inference, first-wins).
  - *Green*: the coercion table in `coerce.rs`.
  - *Exit*: green + clippy.

## Slice 8 — Planner

- **T8.1 — `Plan` types + lowering**
  - *Goal*: Bound → Plan for every statement shape.
  - *Red*: PL-1, PL-3 (limit/offset arithmetic).
  - *Green*: `Plan`/`SeqScanPlan`/… per design §10.
  - *Exit*: green + clippy.

- **T8.2 — EXPLAIN rendering**
  - *Goal*: PG-shaped lines without costs.
  - *Red*: PL-2 goldens; PL-4 (printer totality over every `TypedExpr` kind).
  - *Green*: `Plan::explain_lines()` + the expression printer.
  - *Exit*: green + clippy.

## Slice 9 — Executor

- **T9.1 — Evaluator**
  - *Goal*: One evaluator, PG-exact semantics.
  - *Red*: EX-1 (arith/promotion/overflow/div0, 3VL truth tables, compare/concat NULL propagation, IS NULL).
  - *Green*: `eval.rs` over `TypedExpr` + `RowFrame`.
  - *Exit*: green + clippy.

- **T9.2 — Read path**
  - *Goal*: Scan → filter → project → sort → limit, wire-encoded.
  - *Red*: EX-2 read-path bullets + EX-7 (per-Execute row counting).
  - *Green*: `read.rs` operators over `Table::seq_scan`.
  - *Exit*: green + clippy.

- **T9.3 — Write paths + RC re-check**
  - *Goal*: Insert/Update/Delete with PG's outcome mapping and Read Committed re-check.
  - *Red*: EX-2 write bullets, EX-3 (visibility), EX-4 (RC re-check), EX-5 (statement failure → 25P02 → commit-as-rollback), EX-6 (autocommit), EX-8 (catalog guard).
  - `write.rs` + outcome-mapping table (design §11.4).
  - *Exit*: green + clippy.

## Slice 10 — `cascade-query-api` + `cascade-query`

- **T10.1 — Contract + suite**
  - *Goal*: The L8 contract compiles; a scripted fake + suite covers the wire-visible behavior.
  - *Red*: QE-1/QE-2/QE-5 (plan shapes, tags, formats) against the fake engine.
  - *Green*: contract types (§12.1) + `testutil` fake.
  - *Exit*: green + clippy.

- **T10.2 — `QueryEngine`**
  - *Goal*: The real engine on `SharedWorld` + catalog.
  - *Red*: QE-3 (txn paths), QE-4 (params), QE-6 (portal slices), QE-7 (COPY/CREATE DATABASE refusals), QE-8 (schema-version bump).
  - *Green*: engine state machine per design §12.2 — autocommit law, `25P01`/`25P02`/`25001`/commit-as-rollback, catalog publish/discard on commit/abort.
  - *Exit*: green + clippy; the T10.1 suite now runs against the real engine too.

## Slice 11 — Adapter + boot + live smoke

- **T11.1 — `QueryEngineAdapter` + boot flag**
  - *Goal*: The session talks to the real engine; DebugEngine path untouched.
  - *Red*: AD-1 (mapping totality), AD-2 (flag selects; unset → DebugEngine byte-identical).
  - *Green*: `query_adapter.rs` + `boot.rs` `sql_engine` flag + `ExecEnv` construction.
  - *Exit*: green + clippy.

- **T11.2 — psql live smoke**
  - *Goal*: The full surface over real psql, byte-identical output.
  - *Red*: PS-1/PS-2 — the smoke script IS the test.
  - *Green*: whatever the smoke exposes (fixes ride here).
  - *Exit*: PS-1/PS-2 green; existing tests green.

## Slice 12 — Milestone gate

- **T12.1 — Full workspace gate**
  - *Goal*: everything green together.
  - *Red→Green*: the gate itself.
  - *Exit*: `cargo test --workspace` (storage-api page-source failure excluded as pre-existing) + `cargo clippy --workspace --all-targets -- -D warnings`; 511+ existing tests green; DebugEngine suite untouched.

---

## Cross-slice notes

- **Two parallel-load flakes on main** (loadview EWMA, pagestore fakes) are isolation-green; re-run isolated before chasing.
- **Formatting law:** heredoc commits mangle — Write tool + `git commit -F`.
- **Two sessions share the tree:** commit with `--only -- <paths>` when needed.
- **Every slice's gate:** `cargo test -p <crate>` + `cargo clippy -p <crate> --all-targets -- -D warnings`.
- **Sequencing insight (from the requirements):** slices 1–10 build the engine against fakes; slice 11 wires it live. Each slice leaves the workspace green, so the heap engine can start after slice 3 without waiting for this milestone to finish.
