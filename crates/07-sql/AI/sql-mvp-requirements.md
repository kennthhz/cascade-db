# 06-catalog + 07-sql: MVP SQL Vertical — Functional Requirements

**Status:** Draft v1.1, 2026-12-13, for Kenneth's review.
**Scope:** The first real SQL pipeline — analyzer → planner → executor — with a minimal catalog, running on an in-memory table engine. Spans layers L4/L5 (prerequisite), L6 (catalog), L8 (pipeline), plus one small adapter in L9.
**Design:** [sql-mvp-design.md](sql-mvp-design.md) (comes next; contains the full test-case matrix).
**References:** [architecture-design.md](../../../docs/architecture-design.md) §4.7 + §4.9, [product-definition.md](../../../docs/product-definition.md) §5.3, [access-api design](../../05-access/cascade-access-api/AI/access-api-design.md) (the pre-written contract this builds).

---

## 1. Executive summary (for readers new to Cascade)

**Cascade** is a PostgreSQL-compatible database written in Rust: it speaks the PostgreSQL wire protocol and SQL dialect on top of a rewritten storage engine. This document specifies one milestone: the **first real SQL pipeline** — the code that turns a SQL statement into executed work against stored tables.

**What works before this milestone.** A client can connect with `psql` or any PostgreSQL driver; the wire protocol, authentication, and statement transport all work. Behind them sits a demo engine with one fixed table. A full storage stack (write-ahead log, page store, buffer cache) exists below, with nothing SQL-facing running on it yet.

**What this milestone adds.** After it, a client can:

- create and drop tables (`CREATE TABLE t (a int, b text, PRIMARY KEY (a))`)
- insert, select, update, and delete rows — with filters, ordering, limits, and `$n` parameters
- use transactions (`BEGIN` / `COMMIT` / `ROLLBACK`, Read Committed isolation)
- ask `EXPLAIN` how a statement will run
- query the system catalog (`pg_class`, `pg_attribute`, …) like real PostgreSQL

Errors carry PostgreSQL's SQLSTATE codes; command tags and wire formats (text and binary) match PostgreSQL byte-for-byte. Nothing touches disk yet — the table engine is in-memory — but every layer between the wire and the data is real and final-shaped.

```text
psql → pgwire ✅ → session ✅ → [NEW] query service (L8)
                                     ↓
                     [NEW] analyzer → planner → executor
                                     ↓            ↓
                     [NEW] catalog (L6)   [NEW] table contract (L4/L5, in-memory engine)
                                     ↓
                     storage ✅ (untouched this milestone)
```

**The five design choices, and why:**

1. **The catalog is stored as ordinary tables** — the PostgreSQL, Oracle, SQL Server, and MySQL 8 model. `CREATE TABLE` writes rows into catalog tables through the same table machinery that stores user data. DDL becomes transactional for free (a rolled-back `CREATE TABLE` leaves nothing behind), and `pg_class` is queryable with no extra code.

2. **A pre-designed table-access contract is implemented in full, with an in-memory engine as its first implementation.** The contract — snapshot-based visibility, conflicts reported as values the caller decides on, waiting for other transactions, statement-scoped writes — was designed and reviewed in an earlier pass. This milestone compiles it, builds an in-memory multi-version engine on it, and writes a conformance suite against it. When the real on-disk heap engine lands next, it must pass the same suite. Durability across restart is the next milestone and changes no SQL-visible behavior.

3. **Execution is pull-based and row-at-a-time** (PostgreSQL's execution model), with operators private to the engine. This fits the storage contract, which is row-shaped — reads yield one row and its physical location; writes take one row's location — and keeps the OLTP hot path (point lookups, single-row updates) allocation-free. Batch/vectorized execution is out of scope for v1 and *not blocked*: it arrives later as a second engine behind a shared surface (parser, analyzer, plan, snapshots, transactions), meeting the row engine only at fragment boundaries (FR-5).

4. **Crates follow the architecture document's layer map** — a catalog contract and catalog (L6), and a query contract, analyzer, planner, executor, and engine (L8), each with its own conformance suite and in-memory fake. The existing session layer connects to the new engine through a thin adapter in the server binary; the demo engine stays untouched.

5. **Everything is verified by contract suites plus a live-client gate.** Each new contract ships a conformance suite run against its in-memory fake; the milestone ends with `psql` driving the full stack through every statement in the surface.

**Explicitly out of scope** (each refused with `0A000 feature not supported`, or simply absent): joins, subqueries, aggregates, `DISTINCT`, `RETURNING`, `ON CONFLICT`, indexes beyond the primary key, `ALTER TABLE`, savepoints, extra schemas, views, sequences, any data type beyond `int4`/`int8`/`text`/`bool`, `COPY`, and durability across restart.

## 2. The four decisions this doc builds on

1. **The catalog is stored as normal tables.** PostgreSQL stores its catalog in its own tables; we do the same. `CREATE TABLE` writes rows into catalog tables through the ordinary table contract, so DDL is transactional for free (a rolled-back `CREATE TABLE` leaves nothing behind), `pg_class` and friends are queryable with no extra code, and there is no separate "replay DDL log at startup" mechanism to write and later throw away.
2. **The table-access layer lands in full.** The contract (`cascade-access-api`) was already designed and reviewed — we implement it now, including its conformance suite, so the real heap engine later has to pass the same tests instead of new ones. One small addition: an `Int32` value type (the design left the datum set open until the first consumer showed up; that consumer is this milestone).
3. **Crate layout follows the architecture doc.** New crates: `cascade-catalog-api` + `cascade-catalog` (L6) and `cascade-query-api` + `cascade-sql-analyzer` + `cascade-sql-planner` + `cascade-sql-exec` + `cascade-query` (L8). One wrinkle: the session (L9) currently owns the `QueryService` trait, and L8 must not depend on L9. So L8 defines the same contract with its own result types, and a small adapter in the runtime (the composition root, which may depend on everything) maps between them. The session and `DebugEngine` stay untouched.
4. **Scope: the full MVP on the in-memory engine.** Everything above runs on the fake; the heap engine (T6.4) is the next milestone, not this one.

---

## 3. FR-1 — The table contract (layers L4/L5)

**What this is.** The seam between SQL and storage engines. The executor calls it; every engine implements it; today's only implementation is in-memory, which is exactly what lets SQL land before the real engine does.

Three crates:

- **`cascade-txn-api`** (L4) — the transaction pieces an engine needs to decide what rows it may read and write: snapshots, the visibility rule, waiting for another transaction to end, and the statement context (begin/end statement, savepoint-style sub-ids). Ships a scripted fake that tests drive instead of a real transaction manager.
- **`cascade-access-api`** (L5) — the contract itself: the `TableAccess` trait (insert/update/delete/scan/…), row and locator types, the error type with its SQLSTATE mapping, and key-encoding helpers. Feature `fake`: a complete in-memory engine — multi-version rows, conflict checks with waiting, unique checks, speculative insertions, error injection. Feature `conformance`: the S1–S13 test suite that every engine (fake now, heap later) must pass.
- **`cascade-access-dispatch`** (L5) — the enum `Table { Fake, Heap, Iot }` the executor actually holds. Only the `Fake` arm exists in this milestone; adding an arm later is a compile event, not a contract change.

**Rules:**

- The visibility truth tables, the wait protocol ("wait through the seam, never spin"), the conflict rules (a conflict is a *value* the executor decides on; a failed statement is an *error* that blocks commit), and the SQLSTATE mapping are exactly as pre-designed. Do not re-derive them here — the design doc for this milestone cites them, it does not restate them.
- `Datum` gains `Int32(i32)` and `ColumnType` gains `Int4`; keys use the existing integer encoding (all widths canonicalize to i64, so int4/int8 interleave correctly).
- The executor's obligations are fixed: begin and end a statement around every statement, abort any speculative insertions it left unresolved, re-check rows another transaction committed mid-statement (Read Committed), and treat a failed write statement as poisoning the rest of the transaction until rollback.

## 4. FR-2 — The catalog (layer L6)

**What this is.** The catalog answers "what tables exist and what do their columns look like". It has two crates: `cascade-catalog-api` (the contract other layers call) and `cascade-catalog` (the implementation, which stores its own rows through the table contract).

**Contract (`cascade-catalog-api`):**

- **Read:** resolve `(schema, table)` to a full description — column names, types, nullability, primary key. Reads take the statement's schema version so a statement sees one consistent schema throughout.
- **Write:** `create_table` / `drop_table`, executed inside the caller's transaction — never as side effects.
- **Version lease:** the catalog hands each statement a schema version; it bumps the version when DDL commits, which is what invalidates prepared statements (the session already re-resolves on version change).
- Ships a conformance suite + in-memory fake (Rule 6: every contract does).

**Implementation (`cascade-catalog`):**

- Catalog rows live in **seven tables built from hard-coded bootstrap descriptors**, mimicking PostgreSQL's catalog: `pg_type`, `pg_attribute`, `pg_class`, `pg_attrdef` (column defaults, as PG — not folded into `pg_attribute`), `pg_constraint` (PK + NOT NULL rows, PG-17-style), `pg_index`, `pg_namespace`. The catalog is "bootstrap-aware code over normal tables" — no special storage path, no direct log access (architecture §4.7).
- **Identifiers follow PG's OID model.** One OID space per database, assigned by the catalog, stable, never reused. The catalog tables carry PostgreSQL's real OIDs (`pg_type`=1247, `pg_attribute`=1249, `pg_class`=1259, `pg_attrdef`=2604, `pg_constraint`=2606, `pg_index`=2610, `pg_namespace`=2615; namespaces `pg_catalog`=11, `public`=2200); user tables, indexes, and constraints allocate from 16384 (`FirstNormalObjectId`). `pg_attribute.attnum` is 1-based (PG's law); `relowner`=10, `relam`=403 (btree). Built-in type OIDs match PG: int4=23, int8=20, text=25, bool=16.
- **Golden bootstrap values** (every constant not pinned above — function OIDs, row-type OIDs, index OIDs — plus the seeded rows' full column values) are generated from a **live PostgreSQL dump**, never from recollection. The catalog's open-seeding test compares row-by-row against that fixture.
- At every open the catalog re-seeds: the seven tables' own `pg_class` rows, their bootstrap indexes as `relkind 'i'` rows with PG's real index names, a composite `pg_type` row (`typtype 'c'`) per relation, the namespace rows, and the four type rows — so `SELECT * FROM pg_class` looks like PostgreSQL's, not a reduced copy.

**DDL semantics:**

| Case | Result |
| :--- | :--- |
| `CREATE TABLE t (…)` | New catalog rows; schema version bumps at commit |
| Same name twice | Error `42P07 duplicate_table` |
| Same column twice | Error `42701 duplicate_column` |
| 0 columns, or > 1600 | Refused (PG's limit) |
| `PRIMARY KEY` (single or multi-column) | Becomes a unique index in the table's descriptor; its columns are implicitly NOT NULL |
| `DROP TABLE missing` | Error `42P01` |
| `DROP TABLE IF EXISTS missing` | No-op |
| `CREATE TABLE` inside `BEGIN … ROLLBACK` | Leaves nothing (transactional DDL — tested explicitly) |
| `CREATE TABLE` inside `BEGIN … COMMIT` | Visible to everyone after commit |

**Queryable catalogs:** `SELECT * FROM pg_class`, `pg_attribute`, `pg_type`, `pg_namespace`, `pg_index`, `pg_attrdef`, `pg_constraint` work through the normal executor — they are real tables seeded with PostgreSQL-faithful rows. Catalog tables are read-only for SQL DML (`42501`). **Documented deviations from PG:** no `pg_proc`/`pg_am`/`pg_authid` yet (reference columns carry PG's real OIDs; joins to them fail until those catalogs land), no system columns (`ctid`/`xmin`), no `oid`/`regclass`/`int2vector` *types* (id columns render as int8; `indkey` renders `"1 2"` exactly as PG's int2vector does), no `information_schema`, and full ORM introspection needs joins (out of scope — the shapes are final so joins later run unchanged).

## 5. FR-3 — The analyzer (L8)

**What this is.** Turns a parsed statement plus the catalog into a fully-resolved statement: every table is a table id, every column a column id, every expression carries a type. Resolves nothing it can't — unknown things are errors with PostgreSQL's exact codes, and anything parsed but outside the MVP is `0A000 feature not supported`, never a fake syntax error.

**Name resolution:**

- `search_path` is `pg_catalog, public` (PG's order). Unqualified `t` finds `public.t`; `pg_class` finds the catalog table; `public.t` works qualified.
- Unknown schema → `3F000`; unknown table in a read/write → `42P01`; duplicate table in CREATE → `42P07`.

**Type rules:**

- Untyped literals ('42', 'true') coerce to the target column or comparison type, as PG does.
- A mismatch PG would reject (int into text) → `42883 operator does not exist` — PG's actual error for implicit casts it won't do.
- A constant that overflows its target column (`99999999999` into int4) → `22003 numeric value out of range`, caught at plan time before any row is touched.
- `$n` parameters infer their type from position (the INSERT target column, the comparison operand). Undetermined → text, as PG does.

**Privileges:** none this milestone. The analyzer has a check seam, but it ships pass-through (everyone is implicitly an owner). Real privilege checks land with `cascade-authz` later.

## 6. FR-4 — The planner (L8)

**What this is.** Turns the resolved statement into a physical plan. Pure: no I/O, no awaits, deterministic. The MVP has no cost model — so `EXPLAIN` output honestly has no cost fields (we don't print fake numbers).

**Plan shapes (the complete set for this milestone):**

- `SeqScan { table, projection, filter, order_by, limit }` — one node carrying everything a read needs (splitting into finer operator trees is a later optimization; for this MVP the plan is the blueprint, the executor the machine).
- `Insert { table, rows }`, `Update { table, filter, assignments }`, `Delete { table, filter }`.
- `CreateTable`, `DropTable` — DDL is planned like anything else; the executor routes it to the catalog writer inside the transaction.
- `Explain { inner }`.

**Ordering:** `ORDER BY col [ASC|DESC]`, multiple keys, on projected or source columns; NULLs sort last ascending / first descending — PG's default. ORDER BY on arbitrary expressions is `0A000` this milestone.

## 7. FR-5 — The executor (L8)

**What this is.** Runs a plan against the `Table` dispatch enum, one row at a time (Volcano-style; batching is a later optimization).

**Pieces:**

- Read operators: scan (drives `TableScan`), filter, project, sort, limit.
- Write operators: insert / update / delete, each following the contract's caller obligations (statement begin/end, unresolved-speculation abort, wait policy).
- One **expression evaluator** shared by WHERE, projection, SET, and ORDER BY keys — written once, used four times:
  - Arithmetic `+ - * / %` on int4/int8 (int4 op int4 → int4, mixed promotes to int8; overflow → `22003`; divide by zero → `22012`).
  - Comparisons `= <> < > <= >=` on all four types; NULL propagates (`NULL <> NULL` is NULL, not true).
  - `AND`/`OR`/`NOT` with PG's three-valued logic; `IS [NOT] NULL`; text concatenation `||`.
  - Anything else → `0A000`.
- **Read Committed re-check:** if an UPDATE/DELETE meets a row another transaction committed mid-statement, fetch the newest version, re-run the predicate against it, then apply or skip. Plain SELECTs simply skip rows that vanished from their snapshot.
- Cooperative yielding: row loops consult an injected yield hook at batch boundaries (the real runtime hookup comes with the adapter).

**Execution model — pull, row-at-a-time, and the future analytical engine.**

- The execution model is **pull**: a parent operator asks its child for the next row; the data unit is one row. Push-based execution is out of scope for v1.
- Operator types are **engine-private** to `cascade-sql-exec`. The stable public surface is "execute this plan, get rows" (the `QueryService` contract) — nothing else binds the executor to row-at-a-time. This is deliberate: it is what makes the future engine additive instead of a rewrite.
- **The future vectorized engine lands as a second engine, not a refactor of this one.** The split, so both sides stay honest:

  | Shared (one copy, both paths) | Separate (per engine) |
  | :--- | :--- |
  | Parser, analyzer, bound query | Executor operators |
  | Catalog, type system, coercion rules | Storage: row tables vs column segments |
  | Transaction context, snapshots, visibility | Evaluation kernels (interpreter vs SIMD) |
  | Plan representation + EXPLAIN | Statistics feeding the planner |
  | Dataplane routing, session contract | |

- **Semantics stay identical across engines.** The rules (NULL three-valued logic, overflow, division by zero) are defined once in `cascade-pgtypes`; both engines consume the same bound expressions; a differential test harness holds the two evaluators to the same answers.
- **The columnar copy is read-only.** Writes always go to the row store; the columnar side is populated in the background and answers visibility from the same snapshots. The analytical engine therefore never touches the write path, conflicts, or re-checks.
- Data crossing engines converts once, at the fragment boundary; the planner co-locates same-engine subtrees to minimize conversions. **Nothing in this milestone builds the fragment seam** — it is defined when the second engine exists.

## 8. FR-6 — The query service (L8) and the L9 adapter

**What this is.** The crate the session actually talks to. `cascade-query-api` is the contract; `cascade-query` is the per-connection engine implementing it.

**Contract (`cascade-query-api`):** the same method shapes the session's L9 trait already has (`parse`, `execute`, transaction control, copy hooks, `schema_version`), but with L8-owned result types — column descriptors, the `Rows`/`Command`/`Txn` outcome enum, transaction status, and an error type carrying SQLSTATE plus PG's optional fields (detail, hint, position, table, column, constraint). L8 owning its own types is what keeps the layering clean; the adapter maps them mechanically. Ships a conformance suite + scripted fake.

**Engine (`cascade-query`), per connection:**

- Owns transaction semantics — the same model `DebugEngine` uses today: the engine, not the session, decides `25P01` (no transaction), `25P02` (aborted transaction refuses statements), and COMMIT-after-error acting as ROLLBACK. It reports transaction outcomes so the session mirrors them for `ReadyForQuery`.
- **Autocommit:** a statement outside `BEGIN` is its own transaction — committed when the statement ends.
- **Prepared statements:** unnamed overwrite, named duplicates refuse (`42P05`/`42P03`), `$n` parameters bound at execute, portals with `max_rows` resumption (the session already drives all of this; the engine just answers).
- **COPY:** refused `0A000` this milestone (the session's COPY plumbing stays wired; the engine's refusal is the only change).
- **Error fidelity:** every error carries its 5-char SQLSTATE, and where PG adds context, so do we — `42P01` names the table, `23505` names the constraint, `42703` the column, `22003`/`22012` the offending value.
- **Command tags** byte-identical to PG: `SELECT n`, `INSERT 0 n`, `UPDATE n`, `DELETE n`, `CREATE TABLE`, `DROP TABLE`, `EXPLAIN`, `BEGIN`, `COMMIT`, `ROLLBACK`.

**EXPLAIN:** `EXPLAIN <statement>` returns one text row per plan node — `Seq Scan on public.t`, `Filter: (a = 42)`, `Order By: b DESC`, `Insert on public.t` — no cost fields (there is no cost model; we don't invent one).

**The L9 adapter (in the runtime, the composition root):** a small type implementing the session's `QueryService` trait by delegating to the L8 engine and mapping result types. `DebugEngine` and its boot path stay as-is; a boot flag selects which engine serves the dev database. Session changes: none.

## 9. FR-7 — The SQL surface

**Statements (the complete set; everything else parses via libpg_query and gets `0A000`):**

| Statement | Notes |
| :--- | :--- |
| `CREATE TABLE t (col type [constraints], …)` | Types and constraints below |
| `DROP TABLE t [IF EXISTS]` | |
| `INSERT INTO t [(cols)] VALUES (…), (…)` | Multi-row; `$n` params |
| `SELECT [expr, …] FROM t [WHERE …] [ORDER BY …] [LIMIT n [OFFSET m]]` | Expressions per FR-5's evaluator |
| `UPDATE t SET col = expr, … [WHERE …]` | |
| `DELETE FROM t [WHERE …]` | |
| `EXPLAIN stmt` | Per FR-6 |
| `BEGIN` / `START TRANSACTION`, `COMMIT` / `END`, `ROLLBACK` | Read Committed only; other isolation levels → `0A000` |

**Types (frozen for this milestone):** `int4` (aliases `INTEGER`, `INT`), `int8` (`BIGINT`), `text` (`VARCHAR` accepted as alias), `bool` (`BOOLEAN`). Wire formats — text and binary — match PostgreSQL byte-for-byte: binary int4 is 4 bytes big-endian, int8 is 8, bool is 1, text is raw UTF-8. Unmodeled types → `0A000`. Note on `serial`: PostgreSQL does NOT refuse it — serial is a notational convenience the server expands to `integer NOT NULL DEFAULT nextval(...)` — so the refusal is OURS (an honest feature gap: the sequence semantics are unmodeled), and it must not be worded as PG's own error. Same for `numeric`, dates, timestamps, `uuid`, `bytea`, arrays, `json`.

**Column constraints (the MVP set):** `NOT NULL` (violation `23502`), `PRIMARY KEY` (violation `23505`, constraint named `<table>_pkey`), `DEFAULT <literal>` (constant literals only). `UNIQUE`, `CHECK`, `REFERENCES`, `COLLATE` → `0A000`.

**Transaction semantics:**

- Own uncommitted writes are visible to later statements in the same transaction; other transactions' writes appear only after commit (Read Committed, with the mid-statement re-check from FR-5).
- `ROLLBACK` discards everything since `BEGIN`. `SAVEPOINT` is out of scope (§11) — it parses and gets `0A000`.
- Multi-statement simple-query batches keep the session's landed rule (no wrapping implicit transaction — a documented earlier cut, unchanged).
- `UPDATE`/`DELETE` with no `WHERE` touches every row; zero affected rows is fine (`UPDATE 0`).

## 10. FR-8 — Constraints and gates

- **Layering.** New dependency edges point downward only: txn-api → cascade-types; access-api → txn-api + pgtypes (the pre-approved exception) + telemetry; access-dispatch → access-api; catalog-api → types; catalog → catalog-api + access-dispatch + txn-api; analyzer → pg-parser + catalog-api + pgtypes; planner → analyzer; exec → planner + access-dispatch + txn-api; query-api → pgtypes + telemetry (and nothing L9); query → query-api + analyzer + planner + exec + catalog-api. The session gains no new dependencies.
- **Every contract ships a suite and a fake** (Rule 6): txn-api truth tables, access-api S1–S13 plus the property test, catalog create/resolve/rollback suite, query-api scripted-statement suite. All run against fakes now; real engines re-run them later.
- **TDD Red → Green → Gate.** Tests against stubbed APIs before bodies; each crate gated by `cargo test -p` and `clippy -p --all-targets -- -D warnings`; the milestone gate is the full workspace test + clippy run.
- **Invariants carried:** `OpCtx` on every contract call; `Span` parameters present (no-op wiring this milestone); no raw I/O anywhere here (nothing touches storage); no `unsafe`.
- **Live-client gate:** a new psql smoke test drives the whole stack — CREATE TABLE → INSERT (params, binary format) → SELECT (WHERE/ORDER BY/LIMIT) → UPDATE → DELETE → BEGIN/COMMIT/ROLLBACK → EXPLAIN → DROP TABLE → `SELECT * FROM pg_class`. All existing tests stay green; `DebugEngine` keeps its own suite untouched.

## 11. Non-goals (each refused with `0A000` or simply absent)

Joins and subqueries; aggregates, `GROUP BY`, `DISTINCT`, window functions; `RETURNING`; `ON CONFLICT`; `FOR UPDATE` (the lock machinery exists in the contract, but no SQL surface yet); `CREATE INDEX` and `UNIQUE` constraints; `ALTER TABLE`; `TRUNCATE`; `SAVEPOINT`; extra schemas; views; sequences and `serial`; `GRANT`; `COPY` execution; `information_schema`; `psql \d` introspection; plan caching beyond the session's existing prepare/invalidation; numeric/temporal/uuid/json/bytea types; non-default collations; spill and memory accounting; the real transaction manager (status table, lock manager, closed timestamp — the scripted fake stands in); **durability across restart** (the in-memory engine forgets everything — schema and data persist once the heap engine lands); push-based execution; vectorized/columnar execution (reserved, not refused: it lands later as a second engine behind the shared surface — see FR-5).

## 12. Open questions for the design doc

Five decisions the design doc must make. Q1 carries real design weight; the rest are ownership choices.

**Q1 — Where does transaction truth live: per connection or per database?**

This milestone has no real transaction manager (no lock manager, no commit-status table); the transaction layer ships as a library with a scripted test world standing in for it. The question: when two psql sessions are open on the same database, do their transactions share one world — one source of truth for who is running and who committed — or does each session get its own? The concrete case that forces a choice: two sessions writing the same row. Session B must detect that session A holds an uncommitted change and wait or conflict. If each session has a private world, B's world has never heard of A's transaction id and cannot answer "is this row busy?" — cross-session conflict detection is silently broken. A shared world per database answers correctly but needs small pieces of shared atomic state (the machinery the real transaction manager will own later). The design doc picks one and states the other's limitation.

**Q2 — Do the catalog's own tables appear in `pg_class`?**

In real PostgreSQL, `pg_class` contains a row for itself and for every other catalog table. Mirroring that (bootstrapping the catalog tables' own rows with fixed reserved ids) is more faithful — some tools and ORMs assume it — and costs a bootstrap step plus reserved ids that every `pg_class` test must account for. The alternative lists only user tables.

**Q3 — Who renders `EXPLAIN` output, the planner or the executor?**

The plan shape and filter text are known at plan time; row counts only at run time. Planner-side rendering is testable without executing anything and lives in one place; executor-side rendering would allow runtime statistics later. One owner must be picked.

**Q4 — Where do SQLSTATE codes live?**

`cascade-error` (the workspace-wide error enum) cannot carry a specific SQLSTATE today. This milestone produces precise codes (`42P01`, `23505`, …) that must reach the client with exact values. Option A: upgrade `cascade-error` now — the architecturally correct home, but a change touching every crate. Option B: keep the code-carrying error type local to the new query contract and map it at the adapter — smaller and self-contained, revisited when a second layer needs it.

**Q5 — How will big analytical results reach the client?**

The session layer materializes every row of a query before sending anything. Fine for OLTP; a problem for a future analytical query returning millions of rows. The fix — chunked or columnar delivery — means changing the session's result contract. Out of this milestone's scope and independent of the executor, but recorded so it is attributed to the session boundary, not the executor, when analytics land.
