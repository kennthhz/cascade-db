# 06-catalog + 07-sql: MVP SQL Vertical — Implementation Design

**Status:** Draft v0.1, 2026-12-13.
**Requirements:** [sql-mvp-requirements.md](sql-mvp-requirements.md) (v1.1). This doc turns every FR into types, traits, and test cases; it does not re-argue them.
**Reused designs (implemented, not restated):** the table contract per [access-api design](../../05-access/cascade-access-api/AI/access-api-design.md) §5–§9 — this doc lists only its deltas. Parser/lowering per [parser CONTEXT](../cascade-pg-parser/AI/CONTEXT.md).
**Method:** Red → Green → Gate TDD. The test matrix in §15 is the spec tests are written against, before bodies.

---

## 1. Design decisions

These resolve the requirements doc's open questions (§12) and pin the shapes the code follows.

**D1 — One shared transaction world per database (resolves Q1).**
`cascade-txn-api` ships a `SharedWorld`: one instance per database, `Send + Sync`, shared by every session. It owns the xid counter, the status table (who is in progress / committed / aborted), the wait registry, the row-lock table, and the closed timestamp. Each session's transaction is a `TxnCtx` created by the world (per-core, `!Send`, as the contract requires). Rationale: cross-session conflict detection must work — session B must see that session A holds an uncommitted row — and that requires shared status. The limitation, stated openly: the status table and wait registry are MVP-grade (`Mutex<HashMap>` + parked wakers), correct for a single node with light DDL concurrency, and are replaced wholesale by the real transaction layer (`cascade-scope-txn`) later. Single-session behavior is identical either way. Deadlock detection is out of scope for the MVP world (waits end in `TimedOut` only); the scripted test world still injects deadlocks for the suite.

**D2 — The catalog mimics PostgreSQL's, including OIDs (resolves Q2).**
One OID space per database; user objects start at `FirstNormalObjectId` = **16384**; the catalog tables carry PostgreSQL's real OIDs (`pg_type`=1247, `pg_attribute`=1249, `pg_class`=1259, `pg_attrdef`=2604, `pg_constraint`=2606, `pg_index`=2610, `pg_namespace`=2615), and namespaces `pg_catalog`=11, `public`=2200. Seven catalog tables: the five original plus **`pg_attrdef`** (column defaults, as PG — not folded into `pg_attribute`) and **`pg_constraint`** (`contype 'p'` PK rows and PG-17-style `'n'` NOT NULL rows). At every open the catalog re-seeds: the catalog tables' own `pg_class` rows (`relkind 'r'`), their bootstrap indexes (`relkind 'i'` — `pg_class_oid_index`, `pg_class_relname_nsp_index`, …), a composite row-type `pg_type` row per relation (`typtype 'c'`), and the four built-in type rows — so `SELECT * FROM pg_class` looks like PostgreSQL's, not a reduced copy. Constants this design pins from memory are the confident ones (table OIDs, type OIDs, namespace OIDs, `FirstNormalObjectId`, `relam` btree=403, bootstrap owner OID 10); everything else (function OIDs, row-type OIDs, index OIDs) is generated from a **live PostgreSQL dump** as a golden fixture (CT-8) — never from recollection.

**D3 — `EXPLAIN` is rendered by the planner at plan time (resolves Q3).**
The plan object renders its own lines (`Seq Scan on public.t`, `Filter: (a = 42)`, …). No runtime stats — there is no cost model, and the executor never renders plan text. `EXPLAIN` returns one text row per line, column name `QUERY PLAN`.

**D4 — SQLSTATE-carrying errors stay L8-local (resolves Q4).**
`cascade-query-api` defines `EngineError` with an explicit `code` field. `cascade-error` is untouched this milestone; the runtime adapter maps `EngineError` → wire `ErrorFields` in one place. Revisit when a second layer needs codes.

**D5 — Execution is pull, row-at-a-time; operators are private (from requirements FR-5).**
The executor's operator types are `pub(crate)`. Its public surface is the `run` entry point in §11. Nothing else in the workspace names an operator.

**D6 — The catalog's read path is an in-memory snapshot derived from catalog tables.**
Catalog *tables* are the record; a per-database snapshot (`name → TableInfo`) is the read path the analyzer uses. DDL writes catalog rows inside the transaction (so rollback cleans up for free) and applies to the snapshot only at commit, together with a schema-version bump — PostgreSQL's relcache-invalidation model in miniature. A table created inside a transaction is visible to its creator before commit via the catalog's per-transaction pending list; nobody else sees it until commit.

**D7 — `cascade-pgtypes` owns the wire codec and a self-contained value enum.**
The wire formats live in `cascade-pgtypes` as functions over a small `SqlValue` enum (`Null | Int32 | Int64 | Text | Bool`). `cascade-access-api`'s `Datum` maps to `SqlValue` with a total 4-arm match at the executor boundary. This keeps the A7 exception shape (pgtypes stays below access-api) and gives the analyzer/planner/executor one encoding authority.

**D8 — The parser's owned view widens in place.**
`cascade-pg-parser`'s `Stmt`/`Expr` enums grow the MVP shapes (§7). This breaks `cascade-runtime/src/sql.rs` (the DebugEngine resolver) and any other match site — they migrate in the same slice; the full-workspace gate is the net (established law: new Stmt variants break downstream matches).

## 2. Crate map

| Crate | Layer | New? | Contains |
| :--- | :--- | :--- | :--- |
| `cascade-txn-api` | L4 | new | Contract types (§3) + `SharedWorld` (D1) + `ScriptedWorld` (fake feature) |
| `cascade-access-api` | L5 | new dir exists | Contract + fake + conformance per access-api design; deltas in §4 |
| `cascade-access-dispatch` | L5 | new | `Table`/`TableScan`/`Maintenance` enums, `forward_all`, `abort_unresolved`, `TableRegistry` |
| `cascade-catalog-api` | L6 | new | `CatalogReader`/`CatalogWriter` contracts + suite (§8.1) |
| `cascade-catalog` | L6 | fill stub | Bootstrap descriptors, snapshot, pending-DDL, publish/discard (§8.2) |
| `cascade-pgtypes` | L7→L8 family | extend | `SqlValue` + wire codec + value ordering (§6) |
| `cascade-pg-parser` | L8 | extend | Widened owned view (§7) |
| `cascade-query-api` | L8 | new | `QueryService` contract, `EngineError`, result types + suite (§12.1) |
| `cascade-sql-analyzer` | L8 | new | Parse tree → `BoundQuery` (§9) |
| `cascade-sql-planner` | L8 | fill stub | `BoundQuery` → `Plan` + EXPLAIN text (§10) |
| `cascade-sql-exec` | L8 | fill stub | Pull-row operators, evaluator, write paths (§11) |
| `cascade-query` | L8 | new | The per-connection engine (§12.2) |
| `cascade-runtime` | L9/root | extend | Adapter + boot wiring (§13) |

Dependency edges (all downward or lateral): txn-api → cascade-types. access-api → txn-api, pgtypes (A7 exception), telemetry. dispatch → access-api. catalog-api → txn-api, pgtypes. catalog → catalog-api, dispatch, txn-api. analyzer → pg-parser, catalog-api, pgtypes. planner → analyzer. exec → planner, dispatch, txn-api, pgtypes. query-api → pgtypes, telemetry. query → query-api, analyzer, planner, exec, catalog-api, dispatch, txn-api. runtime → everything (composition root). The session gains no dependency.

## 3. `cascade-txn-api`

### 3.1 Contract types (access-api design §4, verbatim shapes)

```rust
pub struct Snapshot { pub read_ts: Hlc, pub own: Option<OwnView> }        // Copy
pub struct OwnView { pub top: TxnId, pub horizon: TxnId }                 // Copy
pub enum TxnStatus { InProgress { top: TxnId }, Committed { ts: Hlc }, Aborted }
pub trait VisibilitySource: Send + Sync { fn status(&self, xid: TxnId) -> TxnStatus; }
pub enum Visibility { Visible, CommittedAfterSnapshot { commit_ts: Hlc }, InProgress { holder: TxnId }, Aborted }
pub enum RowVisibility { Live, NotBornYet, Deleted { own: bool } }
impl Snapshot {
    pub fn visible(&self, w: VersionWord, src: &dyn VisibilitySource) -> Visibility;
    pub fn row_visible(&self, c: VersionWord, d: Option<VersionWord>, src: &dyn VisibilitySource) -> RowVisibility;
}
```

`visible`/`row_visible` implement layer §6.6's truth tables exactly (creator table: zero refuses, own-aborted/own-at-or-above-horizon → `NotBornYet`, own-below-horizon → born, other-in-progress/aborted → not born, other-committed → `ts <= read_ts`, committed → `ts <= read_ts`; deleter table likewise). Pure and total; a zero creator word returns `Aborted` (page refusal is the engine's job). S1 truth-table tests live here.

Waiting and locks (C14):

```rust
pub struct LockKey { pub space: u64, pub key: Vec<u8> }                   // Clone, Eq, Hash
pub enum WaitFor { Txn(TxnId), SharedLocks(LockKey), Key(LockKey) }
pub enum Waited { Resolved, TimedOut, Deadlock, LockTimeout }
pub trait WaitSource: Send + Sync {
    fn wait<'a>(&'a self, ctx: &'a OpCtx<'_>, waiter: TxnId, what: WaitFor,
               deadline: Option<Instant>) -> LocalBoxFuture<'a, Waited>;
    fn signal(&self, key: &LockKey);
}
pub enum LockMode { KeyShare, Share, NoKeyUpdate, Update }                // Copy, Eq
pub struct LockHolder { pub xid: TxnId, pub mode: LockMode }
pub trait RowLockTable: Send + Sync {
    fn try_acquire(&self, key: &LockKey, holder: TxnId, mode: LockMode) -> Result<(), Vec<LockHolder>>;
    fn conflicting(&self, key: &LockKey, me: TxnId, mode: LockMode) -> Vec<LockHolder>;
    fn copy_locks(&self, from: &LockKey, to: &LockKey);
}
pub trait TxnClock: Send + Sync { fn issue(&self) -> Hlc; }               // monotonic
pub trait EpochSource: Send + Sync { fn current(&self) -> Epoch; }
```

Transaction context (C5, C15, R-T7):

```rust
pub struct TxnServices { pub clock: Arc<dyn TxnClock>, pub status: Arc<dyn VisibilitySource>,
                         pub waits: Arc<dyn WaitSource>, pub epochs: Arc<dyn EpochSource>,
                         pub locks: Arc<dyn RowLockTable> }               // Clone
pub struct SchemaVersion(pub u64);
pub struct SpecId(pub u64);
pub struct StmtCtx { pub snapshot: Snapshot, pub serial: u64, pub schema_version: SchemaVersion }
pub enum Liveness { Fenced { scope: ScopeId }, Poisoned, Failed }
pub struct Fenced { pub scope: ScopeId }
pub enum Poison { Io, Fenced }
impl TxnCtx {   // !Send; built only by the transaction layer
    pub async fn begin_statement(&mut self) -> Result<&mut StmtCtx, Fenced>;
    pub fn end_statement(&mut self) -> Vec<(u64, SpecId)>;
    pub fn stmt(&self) -> &StmtCtx;
    pub async fn fresh_snapshot(&mut self) -> Result<Snapshot, Fenced>;
    pub fn check_live(&self) -> Result<(), Liveness>;
    pub fn poison(&self, why: Poison);
    pub fn mark_failed(&self);
    pub fn xid(&self) -> Option<TxnId>;
    pub fn write_xid(&mut self) -> TxnId;
    pub fn wait_deadline(&self) -> Option<Instant>;
    pub fn register_spec(&mut self, rel: u64) -> SpecId;
    pub fn resolve_spec(&mut self, rel: u64, id: SpecId);
    pub fn record_stamp(&mut self, pos: StampPos);
    pub fn services(&self) -> &TxnServices;
    pub fn read_view(&self) -> ReadView;
}
pub enum Isolation { ReadCommitted, RepeatableRead, Serializable }
```

### 3.2 `SharedWorld` (D1) — the MVP's per-database transaction stand-in

```rust
pub struct SharedWorld { /* Arc<WorldInner> */ }
impl SharedWorld {
    pub fn new(db: DatabaseId) -> Arc<Self>;
    pub fn begin(&self, iso: Isolation) -> TxnCtx;          // read_ts = closed ts; RC/RR same (RC re-snapshots per statement)
    pub async fn commit(&self, txn: TxnCtx) -> Result<Hlc, WorldError>;
    pub fn abort(&self, txn: TxnCtx);
    pub fn savepoint(&self, txn: &mut TxnCtx) -> Savepoint;
    pub fn rollback_to(&self, txn: &mut TxnCtx, sp: Savepoint);
    pub fn set_closed_ts(&self, ts: Hlc);                    // test hook
    pub fn bump_epoch(&self);                                // test hook
    pub fn set_wait_bound(&self, d: Option<Duration>);       // test hook
}
```

Internals: an `AtomicU64` xid counter (tops and sub-ids from one counter, so horizons work); `Mutex<HashMap<TxnId, TxnEntry>>` status (entry: `{ top: Option<TxnId>, state: InProgress|Committed{ts}|Aborted }`; `status(sub)` resolves through `top`, aborted flag first — W6); a wait registry `Mutex<HashMap<WaitKey, Vec<Waker>>>` where `commit`/`abort`/`signal` wake matching waiters (`WaitFor::Txn(x)` keyed on xid and its top; `SharedLocks`/`Key` on the `LockKey`); a `RowLockTableImpl` (one mutex-sharded map of key → holders, released when the holder's transaction ends or its sub-id aborts); commit stamps `Committed { ts: clock.issue() }`, wakes waiters, advances closed ts to `ts` after publication (W6 order: publish, then closed may pass). `TxnCtx` per-txn state is `Rc` (poison flag, failed flag, statement slot, spec registry, savepoint stack) — `!Send` by construction, built on the calling core.

End-of-transaction hook: `SharedWorld::on_end` registers one observer (the catalog uses it to publish/discard pending DDL — §8.2). `ScriptedWorld` (feature `fake`) is the same machinery single-threaded with injection knobs (`inject_deadlock`, `inject_lock_timeout`, scripted statuses) per R-T9; the conformance suites run against it, the server runs against `SharedWorld`.

## 4. `cascade-access-api` — deltas only

Implemented per [access-api design](../../05-access/cascade-access-api/AI/access-api-design.md) §5–§9 as written (C1–C23, FakeTable per §8, suites S1–S13 per §9.2, property test per §9.3). Deltas:

1. **`Datum::Int32(i32)` and `ColumnType::Int4`** (api §12 resolved). Everywhere `Int64` is handled, `Int32` is too: `encode_key`/`unique_probe_key` map `Int32` through `encode_int8(i64::from(v))` (width-canonical ordering already guarantees int4/int8 interleave); `Row`/`RowRef`/projection unchanged; `TableDescriptor::validate` accepts it; wire OID 23 lives in pgtypes (§6), not here.
2. **File layout** as design §2 (ids, row, locator, outcome, scan, caps, descriptor, error, keys, access, fake/, conformance/) plus `row.rs` gains the `Datum`→`SqlValue` mapping helpers (`fn to_sql(&self, ty: ColumnType) -> SqlValue`) used by the executor — a total 4-arm match, no logic.
3. **FakeTable notes**: both flavours exercised by the MVP's tables — a table with a primary key uses the `Iot` flavour (product default), a table without uses `Heap`. `FakeConfig::max_row_bytes` default 8 000 stands.

## 5. `cascade-access-dispatch`

Per design §7: `Table`/`TableScan`/`Maintenance` enums with the `Fake` arm behind the `fake` feature; `forward_all` macro (a new trait method missing from the macro fails the macro's own self-test); free function `abort_unresolved(ctx, txn, unresolved, lookup)`. One addition:

```rust
/// RelId → open table, per database. The catalog and executor share one instance.
pub struct TableRegistry { /* RwLock<HashMap<RelId, TableEntry>> */ }
pub struct TableEntry { pub table: Table, /// Some(txn) while a CREATE TABLE that made it is uncommitted
                        pub owner: Option<TxnId> }
impl TableRegistry {
    pub fn insert(&self, rel: RelId, table: Table, owner: Option<TxnId>);
    pub fn lookup(&self, rel: RelId, viewer: Option<TxnId>) -> Option<Table>;  // pending tables visible to their creator only
    pub fn remove(&self, rel: RelId);
}
```

`Table` is `Clone` (the fake arm is `Arc`-backed), so `lookup` returns by value; executor and catalog hold clones freely.

## 6. `cascade-pgtypes` — the wire module

New module `wire`, self-contained (D7):

```rust
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue { Null, Int32(i32), Int64(i64), Text(String), Bool(bool) }

/// Text input → value (PG rules). Errors carry the SQLSTATE to raise.
pub fn parse_text(oid: TypeOid, s: &str) -> Result<SqlValue, ValueError>;
/// Wire text format for a result column.
pub fn encode_text_wire(v: &SqlValue) -> Vec<u8>;                 // NULL never reaches here (None row cell)
/// Wire binary format: [payload] — the caller frames the 4-byte length.
pub fn encode_binary_wire(v: &SqlValue, oid: TypeOid) -> Result<Vec<u8>, ValueError>;
pub fn decode_binary_wire(oid: TypeOid, bytes: &[u8]) -> Result<SqlValue, ValueError>;
/// Total value ordering within one type; int4/int8 promote to i64.
/// Returns None when either side is NULL (the caller applies NULL rules).
pub fn compare(a: &SqlValue, b: &SqlValue) -> Option<std::cmp::Ordering>;

#[non_exhaustive]
pub enum ValueError {
    InvalidText { oid: TypeOid, input: String },   // 22P02 invalid_text_representation
    NumericOutOfRange { oid: TypeOid, input: String }, // 22003
    InvalidBinary { oid: TypeOid, len: usize },    // 22P03 invalid_binary_representation
    NulInText,                                     // 22021 (from the key encoders' rule)
}
```

Rules pinned (each has a golden test in §15; **verified empirically against a live PostgreSQL 16.16 throwaway cluster, 2026-12-16** — the design's original no-whitespace guess was wrong and the server's answers won): int4/int8 text skips leading AND trailing `isspace`, optional single sign, ≥1 ASCII digit, leading zeros fine; garbage/empty → `InvalidText` (22P02); magnitude beyond range → `NumericOutOfRange` (22003). bool text skips whitespace, then matches PG's `boolin`/`pg_parsebool` law case-insensitively (`true/t/yes/y/on/1`, `false/f/no/n/off/0`) **including any UNIQUE prefix of those forms** (`tru`, `tr`, `ye`, `fals`, `of` parse; `o` — a prefix of both `on` and `off` — is 22P02; live-cluster verified). Binary: int4 = 4 bytes BE, int8 = 8 BE, bool = 1 byte (decode per PG's `boolrecv`: ANY nonzero = true — the earlier 0/1-only pin was wrong), text = raw UTF-8; wrong length → `InvalidBinary`; **invalid UTF-8 bytes → `22021` (character_not_in_repertoire, PG's `textrecv` server-encoding check — not 22P02)**. Text wire = the UTF-8 bytes; bool renders `t`/`f`. NUL refused in text everywhere (22021). `compare`: numeric across int4/int8, text bytewise (C collation, D-9g), bool `false < true`, NULL → None.

## 7. `cascade-pg-parser` — the widened owned view

The view stays syntactic (resolves nothing; `Unsupported` names what it refused). Existing variants (`CreateRole`, `CreateDatabase`, `AlterDatabaseSet`, `Begin`/`Commit`/`Rollback`, `Empty`) stay; `Select`/`Insert` widen; new statements join. `Condition`/`Operand`/`Target` are replaced by the expression tree — the DebugEngine resolver migrates in this slice (D8).

```rust
pub enum Stmt {
    Select(Select), Insert(Insert), Update(Update), Delete(Delete),
    CreateTable(CreateTable), DropTable(DropTable),
    Explain(Box<Stmt>),                       // inner restricted to SELECT/INSERT/UPDATE/DELETE
    Begin, Commit, Rollback,
    CreateRole { name: String }, CreateDatabase { name: String, options: Vec<DbOption> },
    AlterDatabaseSet { name: String, parameter: String, value: Option<Value> },
    Empty,
    Unsupported { command: String },
}

pub struct TableRef { pub schema: Option<String>, pub name: String, pub alias: Option<String> }

pub struct Select {
    pub from: Option<TableRef>,               // joins/subqueries → Unsupported downstream (FromListItem kinds refused here)
    pub targets: Vec<Target>,
    pub filter: Option<Expr>,
    pub order_by: Vec<OrderKey>,
    pub limit: Option<LimitValue>, pub offset: Option<LimitValue>,   // Const(i64) | Param(u16); negative → refused downstream
}
pub enum Target {
    Column { table: Option<String>, name: String, alias: Option<String> },
    Star { table: Option<String> },
    Const(Value), Param(u16),
    Unsupported,
}
pub struct OrderKey { pub key: OrderExpr, pub desc: bool }
pub enum OrderExpr { Column { table: Option<String>, name: String }, Ordinal(u16), Alias(String), Unsupported }

pub enum Expr {   // the full MVP grammar; precedence per PG's grammar, parens preserved by structure
    Column { table: Option<String>, name: String }, Param(u16), Const(Value),
    Arith { op: ArithOp, left: Box<Expr>, right: Box<Expr>, },        // Add Sub Mul Div Mod
    Compare { op: CmpOp, left: Box<Expr>, right: Box<Expr> },         // Eq NotEq Lt Gt Le Ge
    Logic { op: LogicOp, left: Box<Expr>, right: Box<Expr> },         // And Or
    Not(Box<Expr>),
    IsNull { expr: Box<Expr>, negate: bool },
    Concat { left: Box<Expr>, right: Box<Expr> },                     // ||
    Unsupported,
}

pub struct Insert { pub table: TableRef, pub columns: Option<Vec<String>>,
                    pub rows: Vec<Vec<InsertValue>> }   // multi-row; DEFAULT keyword → InsertValue::Default
pub enum InsertValue { Const(Value), Param(u16), Default, Unsupported }

pub struct Update { pub table: TableRef, pub assignments: Vec<Assignment>, pub filter: Option<Expr> }
pub struct Assignment { pub column: String, pub value: Expr }

pub struct Delete { pub table: TableRef, pub filter: Option<Expr> }

pub struct CreateTable { pub table: TableRef, pub columns: Vec<ColumnSpec>,
                         pub table_constraints: Vec<TableConstraint> }
pub struct ColumnSpec { pub name: String, pub type_name: String, pub not_null: bool,
                        pub primary_key: bool, pub default: Option<Value>,
                        pub unsupported: Vec<String> }  // named constraint kinds (UNIQUE, CHECK, …) refused downstream
pub enum TableConstraint { PrimaryKey(Vec<String>), Unsupported(String) }
pub struct DropTable { pub names: Vec<TableRef>, pub if_exists: bool }
```

Lowering rules: `A_Expr` kinds map to `Arith`/`Compare`/`Concat` (`||` is `A_Expr` kind `LIKE`? no — PG lowers `||` to an `A_Expr` with operator `"||"`); `BoolExpr` AND/OR → `Logic`, NOT → `Not`; `NullTest` → `IsNull`; `ParamRef` → `Param`; `ColumnRef` multi-field (`t.a`) → `Column { table: Some(t) }`. `TypeCast`, function calls, sublinks, `CaseExpr`, arrays → `Unsupported` (0A000 downstream, never a fake syntax error). `EXPLAIN` wraps only query/DML inners; `EXPLAIN CREATE TABLE …` → `Unsupported { "explain create table" }`. `START TRANSACTION`/`BEGIN WORK` → `Begin`; `END` → `Commit`; `ABORT` → `Rollback`; a `TransactionStmt` carrying isolation/mode options → `Unsupported { "transaction options" }`. `INSERT … SELECT`, `ON CONFLICT`, `RETURNING` → `Unsupported` naming the clause. `Value::Unsupported` still covers typed literals and bit strings.

## 8. Catalog

### 8.1 `cascade-catalog-api` — the contract

```rust
pub struct ColumnInfo { pub id: ColId, pub name: String, pub ty: ColumnType,
                        pub nullable: bool, pub default: Option<Datum> }          // Clone
pub struct IndexInfo { pub id: IndexId, pub name: String, pub columns: Vec<ColId>, pub unique: bool }
/// Everything the analyzer, planner and engine need about one table.
pub struct TableInfo { pub rel: RelId, pub schema: String, pub name: String,
                       pub columns: Vec<ColumnInfo>, pub primary_key: Option<Vec<ColId>>,
                       pub indexes: Vec<IndexInfo> }                              // Clone
pub struct CreateTableSpec { pub schema: String, pub name: String,
                             pub columns: Vec<ColumnSpecInfo> }   // name, ty, nullable=false unless said, default
#[non_exhaustive]
pub enum CatalogError {
    DuplicateTable { name: String },            // 42P07
    DuplicateColumn { name: String },           // 42701
    UndefinedTable { name: String },            // 42P01
    UndefinedSchema { name: String },           // 3F000
    TooManyColumns,                             // 54000 (PG's 1600 limit)
    ReadOnly,                                   // 42501 — pg_* is not SQL-writable
    Internal(String),                           // XX000
}
pub trait CatalogReader: Send + Sync {
    /// Resolves against the committed snapshot; a table this transaction created and has
    /// not committed resolves via its pending list (`viewer`).
    fn resolve_table(&self, schema: &str, name: &str, viewer: Option<TxnId>)
        -> Result<Option<TableInfo>, CatalogError>;
    fn current_version(&self) -> u64;           // the version prepared statements compare against
}
pub trait CatalogWriter: Send + Sync {
    /// Writes catalog rows inside `txn` (transactional DDL), builds the `Table`, and
    /// registers it with `owner = Some(txn.xid())`. Snapshot unchanged until publish.
    fn create_table(&self, txn: &mut TxnCtx, spec: CreateTableSpec) -> Result<RelId, CatalogError>;
    fn drop_table(&self, txn: &mut TxnCtx, schema: &str, name: &str) -> Result<RelId, CatalogError>;
    /// Called by the engine after `commit`: applies pending DDL to the snapshot, bumps
    /// the version, clears the pending entries' owner flags.
    fn publish(&self, txn_id: TxnId);
    /// Called after abort/rollback: drops pending tables from the registry, forgets the pendings.
    fn discard(&self, txn_id: TxnId);
}
```

Both traits are object-safe; the conformance suite (§15 C-group) runs against an in-memory fake world (SharedWorld + fake registry).

### 8.2 `cascade-catalog` — implementation

The catalog mimics PostgreSQL's catalog as closely as the MVP allows (D2). **The goal is a PG-light catalog: same tables, same keys, same OIDs, same naming conventions — trimmed column sets** (`pg_class` here has 11 columns vs PG's ~30; `pg_attribute` 12 vs ~21). Every column present carries PG's value; every column absent is a documented deviation (list at the end of this section). The layout below is PG's; the golden fixture task (CT-8) verifies every constant against a live PostgreSQL dump rather than recollection.

**The seven bootstrap tables** (PG OIDs; `Iot` flavour — all keyed):

| table | OID | columns (name, type) | key / indexes (PG's real names) |
| :--- | :--- | :--- | :--- |
| `pg_type` | 1247 | `oid` int8, `typname` text, `typnamespace` int8, `typtype` text, `typcategory` text, `typisdefined` bool, `typlen` int4, `typbyval` bool, `typalign` text, `typinput` int8, `typoutput` int8, `typreceive` int8, `typsend` int8, `typrelid` int8, `typbasetype` int8, `typnotnull` bool | PK `oid`; unique `typname` (`pg_type_oid_index`, `pg_type_typname_nsp_index`) |
| `pg_attribute` | 1249 | `attrelid` int8, `attname` text, `atttypid` int8, `attlen` int4 (mirror of typlen), `attnum` int4, `attnotnull` bool, `atthasdef` bool, `attidentity` text, `attgenerated` text, `attisdropped` bool, `attcollation` int8, `atttypmod` int4 | PK (`attrelid`, `attnum`) (`pg_attribute_relid_attnum_index`, `pg_attribute_relid_attnam_index`) |
| `pg_class` | 1259 | `oid` int8, `relname` text, `relnamespace` int8, `reltype` int8, `relowner` int8, `relam` int8, `relkind` text, `relpersistence` text, `relnatts` int4, `relhasindex` bool, `relrowsecurity` bool | PK `oid`; unique (`relnamespace`, `relname`) (`pg_class_oid_index`, `pg_class_relname_nsp_index`) |
| `pg_attrdef` | 2604 | `oid` int8, `adrelid` int8, `adnum` int4, `adbin` text, `adsrc` text | PK `oid`; unique (`adrelid`, `adnum`) (`pg_attrdef_adrelid_adnum_index`) |
| `pg_constraint` | 2606 | `oid` int8, `conrelid` int8, `conname` text, `contype` text, `conkey` text (space-separated attnums — PG's int2vector rendering), `confrelid` int8, `convalidated` bool | PK `oid`; unique (`conrelid`, `conname`) (`pg_constraint_conrelid_contype_index`, `pg_constraint_conrelid_conname_index`) |
| `pg_index` | 2610 | `indexrelid` int8, `indrelid` int8, `indnatts` int4, `indisunique` bool, `indisprimary` bool, `indkey` text (int2vector rendering), `indclass` int8 | PK `indexrelid`; unique (`indrelid`, `indkey`) — pin exact PG index names at the golden fixture |
| `pg_namespace` | 2615 | `oid` int8, `nspname` text | PK `oid`; unique `nspname` (`pg_namespace_oid_index`, `pg_namespace_nspname_index`) |

**Id law (D2):** one OID counter per database; bootstrap objects carry PG's fixed OIDs; user tables, indexes, and constraint rows allocate from **16384** upward. `pg_attribute` `attnum` is **1-based** (`attnum = ColId + 1`; access-api `ColId` stays 0-based — the conversion lives at exactly one place, the catalog's row writers). `relowner` = 10 (PG's initdb bootstrap user), `relam` = 403 (btree) for every index, `relpersistence` = `'p'`.

**Seeded at every open** (idempotent; nothing persists this milestone): the seven tables' `pg_class` rows (`relkind 'r'`, `relnamespace` 11, `reltype` = their composite row type), their bootstrap indexes as `pg_class` rows (`relkind 'i'`) + `pg_index` rows, a composite `pg_type` row per relation (`typname` = relation name, `typtype 'c'`, `typrelid` = the relation's OID, `typnamespace` 11 for catalogs / 2200 for user tables), `pg_namespace` rows for `pg_catalog` (11) and `public` (2200), and the four built-in `pg_type` rows with PG's values (`typlen` 4/8/−2/1, `typbyval` t/t/t/f, `typcategory` N/N/S/B, `typtype 'b'`, function-reference OIDs from the golden fixture). A user `CREATE TABLE t (… PRIMARY KEY)` writes: one `pg_class` row (`relkind 'r'`), one composite `pg_type` row, `n` `pg_attribute` rows (1-based attnum), the PK's `pg_class` (`relkind 'i'`, name `t_pkey`) + `pg_index` row (`indisprimary`, `indisunique`), `pg_constraint` rows (`contype 'p'` with `conname t_pkey`; one `contype 'n'` per NOT NULL column, PG-17-style names `t_col_not_null`), and `pg_attrdef` rows for each `DEFAULT` column (with `pg_attribute.atthasdef = true`). `DROP TABLE` deletes stamps all of them.

**Internals:** `Mutex<CatalogInner>` over `{ snapshot: HashMap<(String, String), TableInfo>, pending_creates: HashMap<TxnId, Vec<PendingTable>>, pending_drops: HashMap<TxnId, Vec<RelId>>, version: u64, next_oid: u64 (starts 16384) }` plus `Arc<TableRegistry>` and the seven bootstrap `TableDescriptor`s. `create_table`: validate (names, count ≤ 1600, types known, PK columns absorbed as NOT NULL), allocate OIDs, write the rows above through `Table::insert` under `txn`, build the descriptor, construct the `Table` (Iot flavour iff PK), register with `owner = Some(txn top xid)`, record the pending entry. Duplicate detection rides the catalog tables' unique checks — an in-progress duplicate waits, then surfaces as `CatalogError::DuplicateTable`. `drop_table`: resolve (committed or own-pending), delete-stamp its catalog rows in-txn, record the pending drop. `publish`: apply pendings to the snapshot, remove dropped tables from snapshot + registry, bump `version`. `discard`: drop pending tables from the registry, forget pendings. Reads (`resolve_table`) never touch the engine — snapshot + pending list only.

**Documented deviations from PostgreSQL** (each is a conscious cut, not an oversight):

1. No `pg_proc`, `pg_am`, `pg_authid`, `pg_amop` etc. yet — columns that reference them (`typinput`, `indclass`, `relowner`) carry PG's real OIDs; **joins to those catalogs fail until they exist**. The `42501` read-only guard covers `oid < 16384`.
2. No system columns (`ctid`, `xmin`, `xmax`, `tableoid`) — `SELECT xmin FROM pg_class` is `42703`, matching PG's column-not-exists for the columns we truly lack.
3. No `oid`, `int2vector`, `regclass` *types* yet — id columns render as int8; `indkey`/`conkey` render text exactly as PG's int2vector does (`"1 2"`) but compare as text.
4. No `information_schema` (requirements §11).
5. `attidentity`/`attgenerated` present but always `''` (no sequences).
6. Full ORM introspection (`\d`, pg_dump) needs **joins** — out of scope; the shapes above are final so joins later run unchanged.

**Known MVP limitation (documented, from requirements §4):** `DROP TABLE` vs a concurrent in-flight DML on the same table resolves first-committer-wins without a table lock — the DML may commit into a table that vanishes at the drop's commit. Resolved with the real lock manager later; the statement-level check (`42P01` on next resolve) bounds the exposure.

## 9. `cascade-sql-analyzer`

Input: one `pgp::Stmt` + `&dyn CatalogReader` + leased `SchemaVersion`. Output: `BoundQuery` — fully resolved, every node typed. No I/O; reads are the catalog snapshot.

```rust
pub struct BoundQuery { pub stmt: BoundStatement, pub schema_version: SchemaVersion }
pub enum BoundStatement {
    Select(BoundSelect), Insert(BoundInsert), Update(BoundUpdate), Delete(BoundDelete),
    CreateTable(BoundCreateTable), DropTable(BoundDropTable),
    Begin, Commit, Rollback,
}
pub struct ResolvedTable { pub info: TableInfo }   // columns carry ColId + ColumnType + default
pub struct BoundSelect { pub table: ResolvedTable, pub projection: Vec<BoundTarget>,
                         pub filter: Option<TypedExpr>, pub order_by: Vec<BoundOrderKey>,
                         pub limit: Option<i64>, pub offset: i64 }
pub enum BoundTarget { Column { info: ColumnInfo, output_name: String }, Star,
                       Value { value: Datum, output_name: String } }
pub struct BoundOrderKey { pub key: OrderSource, pub desc: bool }
pub enum OrderSource { Output(usize), Column(ColId) }   // output index (ordinal or alias) or source column
// Tie-break pin (PG, queries-order.html): when a bare ORDER BY name
// matches BOTH an output alias and a source column, "the output column
// is used in such cases" — Output wins over Column.
pub struct BoundInsert { pub table: ResolvedTable, pub columns: Vec<ColId>,   // None-column-list → all in order
                         pub rows: Vec<Vec<InsertSource>> }
pub enum InsertSource { Datum(Datum), Param(u16), Default }
pub struct BoundUpdate { pub table: ResolvedTable, pub assignments: Vec<(ColId, TypedExpr)>, pub filter: Option<TypedExpr> }
pub struct BoundDelete { pub table: ResolvedTable, pub filter: Option<TypedExpr> }
pub struct BoundCreateTable { pub spec: CreateTableSpec }   // analysis validates names/types; execution calls CatalogWriter
pub struct BoundDropTable { pub schema: String, pub name: String, pub if_exists: bool }
```

`TypedExpr` — the evaluator's input, one type on every node:

```rust
pub struct TypedExpr { pub kind: TypedExprKind, pub ty: ColumnType }
pub enum TypedExprKind {
    Column(ColId), Param(u16, ColumnType), Literal(Datum),
    Arith { op: ArithOp, left: Box<TypedExpr>, right: Box<TypedExpr> },   // ty = promoted result type
    Compare { op: CmpOp, left: Box<TypedExpr>, right: Box<TypedExpr> },   // ty = Bool
    Logic { op: LogicOp, left: Box<TypedExpr>, right: Box<TypedExpr> },
    Not(Box<TypedExpr>), IsNull { expr: Box<TypedExpr>, negate: bool },
    Concat { left: Box<TypedExpr>, right: Box<TypedExpr> },               // ty = Text
}
```

**Resolution rules (each maps to a §15 A-case):** `search_path = [pg_catalog, public]`; unknown schema → `3F000`; missing table → `42P01` (with `table` field set); missing column → `42703` (with `column` field). Coercion: a `Value::Text` literal coerces to the context type via `pgtypes::wire::parse_text` (so `'42'` binds as int4 and `'true'` as bool, with `22P02`/`22003` on bad input — plan-time, before any row); numeric literals size-check their target (`22003` on overflow); `Value::Null` fits anywhere; a mismatched pair (int vs text comparison, int `+` text) → `42883 operator does not exist` naming the operator and types. Comparison of int4 with int8 promotes both to int8. Parameters: type inferred from the target column (INSERT) or the other comparison operand; undetermined → text (`25` OID in `param_types`), matching PG's `unknown` fallback. `ORDER BY`: ordinal (1-based into the projection), output alias, or source column; expressions → `0A000`. `LIMIT`/`OFFSET`: non-negative int literal or int param; negative → `2201W`/`2201X` (PG's limit errors). `SELECT *` expands to every source column in order; `SELECT t.*` likewise. `INSERT` column list must cover all non-defaulted NOT NULL columns implicitly — violations surface at execution (`23502`); unknown column in the list → `42703`. Anything the parser marked `Unsupported` → `0A000` naming the feature.

## 10. `cascade-sql-planner`

Pure: `BoundQuery` → `Plan`, no awaits, deterministic (FR-4). The plan is the executor's blueprint; one node carries filter/projection/order/limit for reads.

```rust
pub enum Plan {
    SeqScan(SeqScanPlan),
    Insert(InsertPlan), Update(UpdatePlan), Delete(DeletePlan),
    CreateTable(CreateTablePlan), DropTable(DropTablePlan),
    Explain { lines: Vec<String> },           // D3: rendered here, at plan time
}
pub struct SeqScanPlan { pub rel: RelId, pub projection: Vec<ProjectionItem>,
                         pub filter: Option<TypedExpr>, pub order_by: Vec<(OrderSource, bool /*desc*/)>,
                         pub limit: Option<u64>, pub offset: u64 }
pub enum ProjectionItem { Source { col: ColId, ty: ColumnType, output_name: String, table_oid: u32, attnum: i16 },
                          Literal { value: Datum, output_name: String } }
pub struct InsertPlan { pub rel: RelId, pub columns: Vec<ColId>, pub rows: Vec<Vec<InsertSource>>, pub table: ResolvedTable }
pub struct UpdatePlan { pub rel: RelId, pub assignments: Vec<(ColId, TypedExpr)>, pub filter: Option<TypedExpr>, pub table: ResolvedTable }
pub struct DeletePlan { pub rel: RelId, pub filter: Option<TypedExpr>, pub table: ResolvedTable }
pub struct CreateTablePlan { pub spec: CreateTableSpec }
pub struct DropTablePlan { pub schema: String, pub name: String, pub if_exists: bool }
```

EXPLAIN rendering (`Plan::explain_lines()`): reads → `Seq Scan on <schema>.<name>`, then indented `Filter: <expr>`, `Order By: <key> [DESC], …`, `Limit: n`, `Offset: n`; writes → `Insert on <schema>.<name>` (+ `Columns: …` when a column list was given), `Update on …` (+ `Set: col, …`), `Delete on …`; DDL → `Create Table` / `Drop Table`. Expression text: a small printer over `TypedExpr` (`(a = 42)`, `((a + 1) < b)` — fully parenthesized, PG-style infix). Every rendering rule has a §15 L-case.

## 11. `cascade-sql-exec`

### 11.1 Public surface (D5 — the only `pub` items)

```rust
pub struct ExecEnv {   // one per database, shared by every session
    pub world: Arc<SharedWorld>,
    pub catalog: Arc<CatalogWriter + CatalogReader>,   // concrete `Catalog` (§8.2)
    pub tables: Arc<TableRegistry>,
}
pub struct ExecOutcome { /* mirror of query-api's outcome, built here */ }
pub async fn run(plan: &Plan, env: &ExecEnv, txn: &mut TxnCtx, ctx: &OpCtx<'_>,
                 params: &[Option<Vec<u8>>], result_formats: &[FormatCode-ish],
                 max_rows: u32, cursor_offset: usize) -> Result<ExecOutput, Box<EngineError>>;
```

`ExecOutput` carries `rows: Vec<Vec<Option<Vec<u8>>>>` (wire-encoded per `result_formats`), `affected: u64`, `suspended: bool`, `lines: Vec<String>` (for `EXPLAIN`). Everything below is `pub(crate)`.

### 11.2 Read path

`SeqScan`: open `Table::seq_scan(txn.read_view(), projection-as-ColIds, opts)` (forward); per row: evaluate `filter` (three-valued — NULL or false skips), project (source columns via `RowRef` → `SqlValue` → wire encode by requested format; literals passed through), collect into `rows`. `order_by` sorts the collected rows in memory (comparator: `pgtypes::wire::compare` with NULLS LAST ascending / NULLS FIRST descending per key direction); `offset`/`limit` slice; `max_rows`/`cursor_offset` slice again and set `suspended` when rows remain. Tag `SELECT {n}` counts emitted rows.

### 11.3 Expression evaluator (one evaluator, four call sites)

`eval(&TypedExpr, &RowFrame, params) -> Result<Option<SqlValue>, Box<EngineError>>` — `RowFrame` gives column values for `ColId` (scan row or the row being written). Arithmetic: int4 op int4 → int4 with overflow → `22003`; any int8 operand → int8; `/` and `%` by zero → `22012`; promotion at eval time. Compare: `pgtypes::wire::compare`; NULL operand → NULL (never true/false). Logic: PG's three-valued table (`AND`: false dominates, then NULL; `OR`: true dominates, then NULL; `NOT NULL` → NULL). `IsNull` never NULL. `Concat`: text||text, NULL → NULL; non-text operand → `42883` (coercion already refused int||int at plan time; this is the defensive arm).

### 11.4 Write paths

**Insert** (`InsertPlan`): per row — build `Row` over the table's full column list: `Datum` for given columns (`SqlValue` → `Datum`), `Default` → the column's default, missing → NULL; validate NOT NULL (`23502`, `column` field); `Table::insert(txn, row)` under `Wait`. Outcomes: `Done` → count++, continue; `UniqueViolation` → `23505` with constraint name `<table>_pkey` + mark statement failed (below); `Conflict::InProgress` (wait bound expired) → skip the row (count unchanged); `CommittedAfterSnapshot` → `fetch_latest_committed` on the conflict key, re-run the unique situation → `23505` or retry once; `TamError::StatementFailed{cause}` → statement failure. Multi-row insert is NOT atomic per row: the first failure fails the statement — rows already inserted in this statement stay (visible per the statement's own writes), the transaction enters the failed state, and `COMMIT` later acts as rollback. This matches PG (no per-row savepoints without `ON CONFLICT`).

**Update** (`UpdatePlan`): seq scan over all columns; per row: evaluate filter → `Table::update(txn, loc, new_row, changed)` where `new_row` = old row with assignments applied (evaluated against the old row) and `changed` = assigned `ColId`s. Pre-check NOT NULL on the new row (`23502`). Outcomes: `Done` → count++; `NotVisible` → skip; `Conflict::InProgress` → skip; `CommittedAfterSnapshot` → `fetch_latest_committed`, re-evaluate the filter against the newest version, apply or skip (R-E4, Read Committed); `UniqueViolation`/`StatementFailed` → statement failure (23505). `StatementFailed` handling (D-14, no savepoints in MVP): `txn.mark_failed()`, the engine's session state flips to `FailedTxn`, the statement returns the mapped error, all later statements in the txn get `25P02`, `COMMIT` acts as rollback.

**Delete** (`DeletePlan`): as update with `Table::delete(txn, loc)`; count deletes.

**DDL** (`CreateTablePlan`/`DropTablePlan`): call `CatalogWriter` inside the txn; on `CatalogError` map per §14. `DROP TABLE IF EXISTS` missing → no-op. Tags `CREATE TABLE` / `DROP TABLE`.

**EXPLAIN** (`Plan::Explain`): return `lines` as one text row each, tag `EXPLAIN`.

`abort_unresolved` runs after every statement that touched tables (R-E1): `end_statement()` → unresolved list → `dispatch::abort_unresolved(ctx, txn, list, lookup = tables)`. Errors here surface as `XX000` (they are bugs).

## 12. `cascade-query`

### 12.1 `cascade-query-api` — the contract

```rust
#[derive(Debug, Clone)]
pub struct ColumnDesc { pub name: String, pub table_oid: u32, pub column_attnum: i16,
                        pub type_oid: u32, pub type_size: i16, pub type_mod: i32 }   // format rides with the row
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnStatus { Idle, InTxn, FailedTxn }
#[derive(Debug, Clone)]
pub struct ParsedPlan { pub param_types: Vec<u32>, pub fields: Vec<ColumnDesc>, pub schema_version: u64,
                        pub is_write: bool, pub is_non_transactional: bool,
                        pub is_copy_in: Option<(CopyFormat, Vec<FormatCode>)>,
                        pub is_copy_out: Option<(CopyFormat, Vec<FormatCode>)> }
pub enum ExecOutcome { Rows { fields: Vec<ColumnDesc>, rows: Vec<Vec<Option<Vec<u8>>>>,
                              suspended: bool, tag: String },
                       Command(String),
                       Txn { committed: bool, status: TxnStatus, tag: String } }   // Copy arms refused: 0A000 for COPY here
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineError { pub code: &'static str, pub message: String, pub detail: Option<String>,
                         pub hint: Option<String>, pub position: Option<u32>, pub table: Option<String>,
                         pub column: Option<String>, pub constraint: Option<String> }  // D4
pub type QueryResult<T> = Result<T, Box<EngineError>>;
#[allow(async_fn_in_trait)]  // futures are !Send (thread-per-core); same law as the L9 contract
pub trait QueryService {
    fn schema_version(&self, db: DatabaseId) -> u64;
    fn parse(&mut self, ctx: &OpCtx<'_>, sql: &str, client_param_types: &[u32]) -> QueryResult<ParsedPlan>;
    async fn execute(&mut self, ctx: &OpCtx<'_>, sql: &str, params: &[Option<Vec<u8>>],
                     result_formats: &[FormatCode], max_rows: u32, cursor_offset: usize)
        -> QueryResult<ExecOutcome>;
    async fn begin_txn(&mut self, ctx: &OpCtx<'_>) -> QueryResult<()>;
    async fn commit_txn(&mut self, ctx: &OpCtx<'_>) -> QueryResult<()>;
    async fn rollback_txn(&mut self, ctx: &OpCtx<'_>);
    fn txn_aborted(&mut self, ctx: &OpCtx<'_>);
    // copy hooks: parse reports 0A000 for COPY; execute refuses with the same code.
}
```

(`CopyFormat`/`FormatCode` re-exported shape-compatible types live here — the adapter maps them to pgwire's. A scripted fake + conformance suite (§15 Q-group) cover tags, SQLSTATEs, txn outcomes, portal resumption, param binding.)

### 12.2 `cascade-query` — the engine

Per connection: `struct QueryEngine { db: DatabaseId, env: Arc<ExecEnv>, txn: Option<TxnCtx>, status: EngineTxn /* Idle|InTxn|Failed */, prepared_version: u64 }`.

- **`parse`**: `pgp::parse` (42601 with PG's text + position on failure) → analyzer (`lease current version`) → `ParsedPlan`. `param_types` = analyzer's inferred OIDs, merged with client-supplied OIDs (client wins per wire FR-3.2). `fields` for SELECT/EXPLAIN from the projection; empty otherwise. `is_write` for INSERT/UPDATE/DELETE/CREATE/DROP; `is_non_transactional` false for everything (transactional DDL — the requirements §4 win); COPY → `0A000` here.
- **`execute`**: the state machine, mirroring DebugEngine's law: `Failed` refuses everything but ROLLBACK/COMMIT (`25P02`; COMMIT-as-rollback reports `Txn { committed: false, …, "ROLLBACK" }`); BEGIN in-txn → `25001` **as a WARNING with CommandComplete (PG: the txn state is not affected — and in an ABORTED txn BEGIN warns the same way and stays aborted)**; COMMIT/ROLLBACK in Idle → `25P01` **as a WARNING with CommandComplete (PG: "does no harm")**. DML/DDL flow: re-parse + re-analyze (no plan cache — the session's version check re-parses when DDL bumped the version), ensure a txn (`begin` when autocommit — the statement runs in its own transaction committed at statement end), `exec::run(plan, env, txn, …)`, map to `ExecOutcome` (write statements → `Command` tag; SELECT/EXPLAIN → `Rows`). Autocommit commits at statement end (world commit; on commit error → statement error, txn discarded). Explicit COMMIT: `world.commit` → `catalog.publish` → `Txn { committed: true, Idle, "COMMIT" }`; explicit ROLLBACK: `world.abort` → `catalog.discard` → `Txn { committed: false, Idle, "ROLLBACK" }`. `txn_aborted` (session-driven refusal): mark status Failed + `txn.mark_failed()`.
- **Params**: decoded by `pgtypes::wire` (`parse_text`/`decode_binary_wire`) against `param_types`; a decode error → `22P02`/`22003` with position of the param.
- **Result formats**: `FormatCode::Binary` per column → `encode_binary_wire`; Text → `encode_text_wire`; NULL → `None` cell. Wrong-format count never reaches the engine (session validates).
- **`schema_version`**: `catalog.current_version()`.

## 13. Runtime adapter and boot wiring

New module `crates/09-runtime/cascade-runtime/src/query_adapter.rs`:

```rust
pub struct QueryEngineAdapter { inner: cascade_query::QueryEngine }
impl cascade_session::QueryService for QueryEngineAdapter { /* 1:1 delegation; map ColumnDesc→FieldDesc
    (format Text), EngineError→ErrorFields (severity Error, code/message/detail/hint/position/table/column/
    constraint), ExecOutcome arm-by-arm (CopyFormat/FormatCode mapped), TxnStatus passthrough */ }
```

Boot (`boot.rs`): a `RuntimeConfig` flag `sql_engine: bool` (default `false`; `--engine=sql` sets it). When set, the first worker constructs `ExecEnv { SharedWorld::new(dev_db), Catalog::open(world, registry), TableRegistry }` once (a `Send + Sync` bundle), and every session's engine slot becomes `QueryEngineAdapter::new(QueryEngine::new(db, env.clone()))` instead of `DebugEngine::new(...)`. DebugEngine, its stats paths, and its Tier C wiring stay exactly as they are; only the engine-slot construction branches. A new psql smoke test (`tests/sql_smoke.rs`) boots with `--engine=sql` and drives the full surface live (§15 S-group).

## 14. Error mapping table (complete)

| Source | `EngineError.code` | message shape | fields |
| :--- | :--- | :--- | :--- |
| `pgp::ParseError` | `42601` | PG's text | position |
| unknown schema | `3F000` | `invalid schema name: "x"` | — |
| missing table (DML/read) | `42P01` | `relation "x" does not exist` | table |
| duplicate table | `42P07` | `relation "x" already exists` | table |
| duplicate column (DDL) | `42701` | `column "x" specified more than once` | column |
| missing column | `42703` | `column "x" does not exist` | column |
| operator/type mismatch | `42883` | `operator does not exist: int4 + text` | — |
| unsupported feature | `0A000` | `<feature> is not supported` | — |
| bad literal text | `22P02` | `invalid input syntax for type integer: "x"` | position |
| numeric overflow | `22003` | `value "x" is out of range for type integer` | position |
| bad binary param | `22P03` | `incorrect binary data format` | position |
| division by zero | `22012` | `division by zero` | — |
| bad LIMIT/OFFSET | `2201W`/`2201X` | PG's wording | — |
| NOT NULL violation | `23502` | `null value in column "c" … violates not-null constraint` | column, table |
| unique violation | `23505` | `duplicate key value violates unique constraint "t_pkey"` | constraint, table |
| statement failed (prior failure) | `25P02` | `current transaction is aborted, commands ignored until end of transaction block` | — |
| no transaction (COMMIT/ROLLBACK in idle) | `25P01` as a WARNING + CommandComplete | `there is no transaction in progress` — PG: "Issuing COMMIT when not inside a transaction does no harm, but it will provoke a warning message" (sql-commit.html); the command SUCCEEDS, so drivers' teardown COMMITs keep working | — |
| nested BEGIN | `25001` as a WARNING + CommandComplete | `there is already a transaction in progress` — PG: "Issuing BEGIN when already inside a transaction block will provoke a warning message. The state of the transaction is not affected" (sql-begin.html); the txn state is UNCHANGED — and BEGIN in an ABORTED txn warns the same way and stays aborted | — |
| schema stale (second re-analysis also stale) | `40001` | `schema changed; restart the statement` | — |
| row too large | `54000` | PG's wording | — |
| catalog write to pg_* via SQL | `42501` | `permission denied: system catalog is read-only` | table |
| `TooManyColumns` | `54000` | `tables can have at most 1600 columns` | table |
| world commit failure | `58000` | `commit failed: {reason}` | — |

Message-shape note (PS-2's byte-identical gate): PG's 42703/23502 messages carry relation context — `column "x" of relation "t" does not exist`, `null value in column "c" of relation "t" violates not-null constraint` — where this table shows the short forms. Render the context form when the statement names a relation; psql/libpq clients parse either, but byte-identical smoke needs the full form.

## 15. Test matrix (TDD spec)

Rules: every case is a test written **against stubbed public APIs before bodies** (Red), one `#[test]` or one proptest each; per-crate gates are `cargo test -p` + `cargo clippy -p --all-targets -- -D warnings`; the milestone gate is full-workspace test + clippy. Case-ID prefixes: TX txn-api, AC access-api, DP dispatch, WT pgtypes wire, PA parser, CT catalog, AN analyzer, PL planner, EX executor, QE query engine, AD adapter, PS psql smoke.

### 15.1 `cascade-txn-api`

**TX-1 truth tables (S1, one test per truth-table row):** the 7 creator rows and 6 deleter rows of layer §6.6, each with a scripted status source: zero word refuses; own-aborted and own-at-or-above-horizon → `NotBornYet`; own-below-horizon → born; other-in-progress/aborted → not born; other-committed above/below read_ts; committed above/below read_ts; deleter side likewise (own-aborted → `Live`, own-below-horizon → `Deleted{own}`, other-in-progress → `Live`, other-committed → per ts, committed → per ts).

**TX-2 `SharedWorld` behavior:**

- TX-2.1 begin→write_xid→commit: `Committed{ts}` visible to a second txn's `begin_statement` snapshot.
- TX-2.2 two txns, same row word: B's `row_visible` sees A's in-flight word as `InProgress{holder=A}`; after A commits, `CommittedAfterSnapshot` for B's old snapshot, `Live` for B's new statement snapshot (Read Committed re-snapshot).
- TX-2.3 wait/wake: B waits `WaitFor::Txn(A)`; A commits → B woken, wait resolves `Resolved`.
- TX-2.4 wait bound expiry → `TimedOut`; `set_wait_bound` + virtual-ish deadline.
- TX-2.5 abort wakes waiters; waiter re-checks → row `Live` again.
- TX-2.6 savepoint/rollback_to: sub-ids ≥ savepoint marked `Aborted` in status; their locks dropped; earlier subs unaffected.
- TX-2.7 locks: `try_acquire` refuse when a live conflicting holder exists; `conflicting` excludes self; `copy_locks` moves holders to the new key; holders of an ended txn are never reported.
- TX-2.8 publish-before-closed: after commit returns, closed ts ≥ commit ts (W6 order).
- TX-2.9 concurrent same-world txns: 2 threads × 50 txns, no torn status (SharedWorld is Sync; smoke-grade, no loom this milestone — the real transaction layer gets the loom treatment per Rule 11).

### 15.2 `cascade-access-api` + dispatch

- **AC-1** S1–S13 conformance suite runs green against `ScriptedWorld` harness, both flavours, in `tests/conformance.rs`; skip lists asserted exactly (AC-1.1 heap flavour, AC-1.2 IOT flavour, AC-1.3 through `Table` via dispatch). Full case list per access-api design §9.2 — not restated here.
- **AC-2 Int32 delta cases:** `encode_key` int4/int8 interleave ordering; `unique_probe_key` with int4 pkey; descriptor `validate` with `Int4`; `Datum::to_sql`/from-SqlValue mapping totality (4-arm both directions).
- **AC-3** property test (C12) green: engine-vs-fake runner self-check (fake heap vs fake IOT, rows by value, outcomes equal after locator mapping).
- **DP-1** suite-through-`Table` (AC-1.3) + `TableRegistry` pending-visibility: `lookup(rel, viewer=creator)` sees a pending table; a non-creator gets `None`; `publish` clears `owner`; `discard` removes it.

DP-1 pending-visibility lives with the catalog tests (§15.6 CT-group) — same fixture, both crates' tests use it.

### 15.3 `cascade-pgtypes` wire module (WT-x)

- WT-1 int4 text parse: `42`, `+42`, `-7`, `007` → ok; `""`, `" 42"`, `"42 "`, `"4x"`, `""` → `InvalidText`; `2147483648` → `NumericOutOfRange`; int8 analogues.
- WT-2 bool text: all 10 accepted forms case-insensitive; `maybe` → `InvalidText`.
- text round-trip incl. multi-byte UTF-8; NUL → refused at key encoding (`22021` domain, not wire).
- WT-3 text wire encode: `42`→`b"42"`, `-1`→`b"-1"`, bool→`b"t"`/`f`? — no: wire text for bool is `t`/`f` (PG renders bool text as `t`/`f`, not `true`/`false`. pin it).
- WT-4 binary vectors byte-exact: int4 `42` → `00 00 00 04 00 00 00 2A` (len-prefixed at the frame layer; the module returns 4 BE bytes), int8 `-1` → 8 BE bytes, bool 1 byte `0/1`, text raw UTF-8, NULL → `None` cell at the row level.
- WT-5 binary decode: wrong length → `InvalidBinary` (`22P03`); bool byte >1 → `InvalidBinary`.
- WT-6 `compare`: int4 vs int8 promotion ordering; text bytewise; bool false<true; either NULL → `None`.
- WT-7 `encode_text_wire` for bool → `t`/`f`; for NULL — never called on Null (row cells carry `None`).

### 15.4 Parser (PA-x)

- PA-1 golden shapes (parse → expected owned view): the full §7 grammar surface — select star/cols+alias/qualified/`t.*`/literals+params in targets; filter/order/limit/offset; insert (multi-row, col list, $n, DEFAULT); update multi-set; delete; create table (inline PK, table-level PK, NOT NULL, DEFAULT, named unsupported constraints surface in `unsupported`); drop if exists; explain wrapping; begin/commit/rollback + START TRANSACTION/END/ABORT; unsupported commands → `Unsupported{command}` with the short name.
- PA-2 expression goldens: precedence shapes (`a=1 AND b=2 OR c=3` → `Logic{Or, Logic{And, …}, …}`); parens override; `NOT a = 1` → `Not(Compare)`; `IS NULL`/`IS NOT NULL`; `a || b`; arithmetic chains `a + b * 2`; `$1 + $2`; column-col compare `a = b`; qualified `t.a = 1`; typed literal `'42'::int4` → `Value::Unsupported`→ refused `0A000` downstream (PA-2.x asserts the shape).
- PA-3 parse errors carry PG's message + position (`syntax error at or near …`), multi-statement strings split upstream (session's splitter).

### 15.5 Catalog (CT-x)

- CT-1 open: seven bootstrap tables exist; `pg_class` self-lists all seven (`relkind 'r'`) **and** their bootstrap indexes (`relkind 'i'`, PG's real index names); `pg_type` lists the four built-ins with PG's values *and* one composite row-type row per relation; `pg_namespace` lists `pg_catalog` (11) + `public` (2200).
- CT-2 resolve: committed table resolvable; unknown → `None`; schema-missing DML (`foo.bar`) → `42P01` naming the qualified name (resolve returns `Option`; `UndefinedSchema` is CREATE-only).
- CT-2.a `pg_*` write refusal: SQL INSERT/UPDATE/DELETE into any relation with `oid < 16384` → `42501` (executor guard before plan dispatch) — the catalog API itself never exposes this path.
- CT-2.b pending DDL visibility: create-in-txn resolvable by creator (viewer), `None` for others; publish makes it visible to all; discard removes from registry; DROP in-txn hides from creator; publish removes from snapshot+registry.
- CT-3 version: `current_version` bumps only at publish; two DDL txns sequential commits → 1→2.
- CT-3.a DDL row fidelity: `CREATE TABLE t (a int4 PRIMARY KEY, b text DEFAULT 'x')` writes — `pg_class` row for `t` (relkind 'r', relnamespace 2200, relnatts 2, relhasindex true, relowner 10), composite `pg_type` row for `t`, 2 `pg_attribute` rows (attnum 1-based, `attnotnull` on `a`), `pg_class` + `pg_index` rows for `t_pkey` (relkind 'i', indisprimary), `pg_constraint` rows (`'p'` named `t_pkey`; `'n'` named `t_a_not_null`), `pg_attrdef` row (adnum 2, adsrc `'x'`, `atthasdef` true on b). Every constant checked against the golden fixture.
- CT-4 concurrent same-name creates: B waits on the catalog row conflict, then `DuplicateTable` after A commits (via the catalog tables' unique checks).
- CT-5 DDL transactionality: CREATE + INSERT (data rows) + ROLLBACK → neither visible; CREATE + INSERT + COMMIT → both visible.
- CT-5.x drop transactionality mirror.
- CT-6 `42P01` for DML on a table that exists only in another session's pending DDL (viewer filtering keeps it invisible).
- CT-7 catalog DML refusal: SQL INSERT/UPDATE/DELETE into any relation with `oid < 16384` → `42501`, including `pg_class` itself.
- CT-8 golden bootstrap fixture: the expected bootstrap rows (all seven tables' self-rows, index rows, row types, the four type rows' full column values, namespace rows) are generated **from a live PostgreSQL dump** (`psql` against PG 16) and pinned as a fixture; the catalog's open-seeding test compares row-by-row against it. No OID constant in the seeder may come from recollection — any value not pinned in this doc comes from the fixture.

### 15.6 Analyzer (AN-x)

- AN-1 resolution happy paths: `t` → public.t; `pg_class` → catalog; `public.t` qualified; alias resolution in targets (`SELECT a AS x` → output name `x`).
- AN-2 each failure case with its exact error: `42P01` (table, with `table` field), `42703` (column), `3F000` (unknown schema in DML — `foo.bar`), `42883` (int vs text compare; int `+` text), `0A000` (each parser `Unsupported` shape and ORDER BY expressions), `22003` at plan time (INSERT constant into int4 beyond range).
- AN-3 coercion matrix: `'42'`→int4/int8; `'true'`/`'t'`/`'1'`→bool (all 12 forms + unique prefixes); `42`→text refused `42883` (PG refuses implicit int→text); NULL literal anywhere; numeric literal into int4 within range; `42.5` (Value::Float) into int4 → `0A000` — OUR honest cut: PG's assignment cast ROUNDS float→int and succeeds, so there is no PG error to mirror; the refusal names the unmodeled coercion, and the difference is documented (revisit with `numeric`).
- AN-4 param inference: INSERT target column type; comparison operand; SELECT `SELECT $1` → text fallback (OID 25); a param used twice with conflicting inferences resolves first-wins (documented MVP cut).
- AN-5 ORDER BY forms: ordinal, alias, source column, `DESC`, multiple keys; expression → 0A000.
- AN-6 LIMIT/OFFSET: literal, param, negative → 2201W/2201X.
- AN-7 `SELECT *` expansion and `t.*`; mixed `SELECT *, a` — PG allows `*, a`? Yes, PG allows it; MVP: `*, a` → `0A000` (simpler expansion rule; document).

### 15.7 Planner (PL-x)

- PL-1 bound→plan equality per statement shape (§10 types): select with filter/order/limit; insert multi-row; update; delete; create/drop.
- PL-2 EXPLAIN lines golden per node: `Seq Scan on public.t` / `Filter: (a = 42)` / `Order By: b DESC, c` / `Limit: 5` / `Offset: 2` / `Insert on public.t` + `Columns: (a, b)` / `Update on public.t` + `Set: b, c` / `Delete on public.t` / `Create Table` / `Drop Table`; fully parenthesized expression printer goldens (`(a = 42)`, `((a + 1) < b)`, `(a || b)`).
- PL-3 limit/offset arithmetic: offset applied before limit; `LIMIT ALL` → None.
- PL-4 the printer is total over `TypedExpr` (an exhaustiveness test walking every kind).

### 15.8 Executor (EX-x)

- EX-1 evaluator units: int4/int8 arithmetic incl. promotion (int4+int8→int8), overflow → `22003`, `/0` and `%0` → `22012`; three-valued AND/OR/NOT truth table (all 9 AND/OR cells + NOT); compare NULL propagation (`NULL <> NULL` → NULL); `IS NULL`/`IS NOT NULL`; concat; NULL operand concat → NULL.
- EX-2 read path E2E (SharedWorld + FakeTable + catalog with one seeded table `t(a int4 PRIMARY KEY, b text, c bool)`):
  - insert 3 rows → `INSERT 0 3` tag from count; select * returns them in insertion order (IOT flavour: PK order `1,2,3`).
  - select with filter (`a = 2`, `a < 3 AND b = 'x'`, `b || '!' = 'x!'`), order by (`b DESC`, multi-key, NULLS: insert NULL b, ORDER BY b ASC → NULL last; DESC → NULL first), limit/offset windows.
  - projection: subset, reorder; expression projections (`SELECT a+1`) → `0A000` this milestone (documented cut — the evaluator serves WHERE/SET/ORDER expressions; §7 Target has no expression arm).
  - update: count, predicate, sets b only → changed={b}; NOT NULL violation on c → `23502`; pk change allowed (IOT locator moves); update by pk to duplicate → `23505` constraint `t_pkey`.
  - delete: count; where-absent → `DELETE 0`; select after delete gone.
- EX-3 visibility: own-txn writes visible to later statements in same txn; other-txn uncommitted never visible; after commit visible in new statement (RC re-snapshot).
- EX-4 Read Committed re-check: A scans `UPDATE t SET c=true WHERE a=1` opens scan; B updates row a=1 and commits mid-scan (scripted interleaving via SharedWorld: A's scan yields stale version → `CommittedAfterSnapshot` → fetch_latest_committed → re-evaluate filter (a=1 still true) → applies to newest version → count=1, final state = B's changes + A's c=true).
- EX-5 statement failure: dup pk inside txn → 23505, next statement → 25P02, COMMIT acts as rollback, ROLLBACK discards.
- EX-6 autocommit: statement outside txn commits at end; failure discards.
- EX-7 max_rows/cursor: 100-row select, max_rows=10 → suspended=true, cursor advance resumes; the final CommandComplete tag counts **this Execute's emitted rows only** (PG semantics: after a PortalSuspended, the next CommandComplete counts the rows of that Execute, not the total).
- EX-8 catalog guard lives in `run()` before plan dispatch: DML on a relation with `oid < 16384` → `42501`.

### 15.9 Query engine (QE-x)

- QE-1 parse→ParsedPlan: param_types OIDs (int4=23, int8=20, text=25, bool=16, unknown→25), fields for SELECT/EXPLAIN, is_write flags, schema_version = catalog version.
- QE-2 execute tags byte-identical: `SELECT n`, `INSERT 0 n`, `UPDATE n`, `DELETE n`, `CREATE TABLE`, `DROP TABLE`, `BEGIN`, `COMMIT`, `ROLLBACK`, `EXPLAIN`; `INSERT 0 3` for a 3-row insert.
- QE-3 txn paths: BEGIN→InTxn outcome; COMMIT in idle → 25P01 **WARNING + CommandComplete**; BEGIN in txn → 25001 **WARNING + CommandComplete, state unchanged**; failed-txn: DML → 25P02 (BEGIN in failed → 25001 warning, state stays aborted); COMMIT-as-rollback outcome shape; ROLLBACK discards (select after rollback sees pre-txn state).
- QE-4 params: text and binary decode; binary param into int4 column; NUL-bearing text input → `22P02` via `parse_text` (PostgreSQL text cannot contain 0x00).
- QE-5 result formats: all-text rows byte-exact vs `encode_text_wire`; all-binary rows byte-exact vs `encode_binary_wire`; mixed [0,1] per column.
- QE-6 max_rows suspension: engine honors max_rows/cursor_offset (EX-7 engine side).
- QE-7 COPY/CREATE DATABASE/CREATE ROLE → 0A000 with PG-ish messages.
- QE-8 schema-version bump: create table (bumps version) → engine.parse of old SQL re-leases; prepared-statement re-validation via session (already landed) picks it up.

### 15.10 Adapter + live smoke (AD-x / PS-x)

- AD-1 adapter maps ColumnDesc↔FieldDesc, EngineError→ErrorFields (severity/code/message/detail/hint/position/table/column/constraint 1:1), ExecOutcome arms 1:1, TxnStatus passthrough; `CopyFormat`/`FormatCode` mapping total.
- AD-2 boot: `--engine=sql` flag selects the adapter; unset → DebugEngine path byte-identical behavior (existing tests stay green).
- PS-1 psql live smoke (tests/sql_smoke.rs): boot server with --engine= real engine; script drives: CREATE TABLE → INSERT (multi-row) → SELECT (filter/order/limit) → UPDATE → DELETE → BEGIN/INSERT/COMMIT → BEGIN/INSERT/ROLLBACK → EXPLAIN → DROP TABLE → `SELECT * FROM pg_class` → `SELECT * FROM pg_attribute WHERE attrelid = <oid>`. Assert outputs byte-identical to PG 16's rendering for this surface (tags + error text where applicable).
- PS-2 error-path smoke: 42P01/42703/23505/25P02 via psql, output byte-identical.

## 16. Landing order (Red → Green → Gate per slice)

0. **Plumbing:** new crates in workspace members; Cargo.toml edges per §2; `proptest` dev-dep for access-api.
1. **`cascade-txn-api`:** contract types + S1 truth tables (TX-1); then `SharedWorld` + `ScriptedWorld` (TX-2). Gate.
2. **`cascade-access-api`:** types/keys (AC-2), FakeTable, suites S1–S13 (AC-1), Int32 delta cases. Gate.
3. **`cascade-access-dispatch`:** enums + `forward_all` + `abort_unresolved` + registry (DP-1). Gate.
4. **`cascade-pgtypes` wire module:** `SqlValue` + codec (WT-1..7). Gate.
5. **`cascade-pg-parser` widening + `cascade-runtime/src/sql.rs` migration** (PA-1..3; D8 — the DebugEngine resolver migrates to the widened view in the same commit). Gate.
6. **Catalog:** `cascade-catalog-api` + `cascade-catalog` (CT-1..7). Gate.
7. **Analyzer** (AN-1..7). Gate.
8. **Planner** (PL-1..4). Gate.
9. **Executor** (EX-1..8). Gate.
10. **`cascade-query-api` + `cascade-query`** (QE-1..8). Gate.
11. **Adapter + boot flag + psql smoke** (AD-1..2, PS-1..2). Gate.
12. **Milestone gate:** full-workspace `cargo test` + `cargo clippy --workspace --all-targets -- -D warnings`; all 511+ existing tests green; `DebugEngine` suite untouched.

## 17. Risks

- **Parser widening breaks downstream matches** (D8): `cascade-runtime/src/sql.rs` migrates in slice 5; `bin/bench` matches on the runtime `Stmt`, not the parser's — verify at the slice gate, not assumed.
- **`SharedWorld` Sync-but-MVP-grade:** single `Mutex<HashMap>` status table; correct for MVP concurrency levels; the real `cascade-scope-txn` replaces it (Rule 11's loom requirement attaches to that layer, not this stand-in).
- **Executor memory:** reads materialize rows before ORDER BY/LIMIT — fine at MVP scale, bounded by FakeTable sizes; spill is a non-goal (§11).
- **`pgtypes` float-into-int coercion gap** (AN-3 pin): float literals into int columns are refused `0A000` (unmodeled coercion) where PG's assignment cast would round and succeed — an honest documented difference; revisit with `numeric`.
- **Catalog publish/discard hooks** ride `SharedWorld::on_end`; a missed hook leaks a pending entry — the catalog's `publish`/`discard` are called by the engine's commit/rollback paths (§12.2), not by the world, so the contract is explicit: engine owns the call order (commit → publish; abort → discard).

## 18. What lands after this milestone

- Heap AM (T6.4) behind the same access contract — suites re-run, engine swap at the descriptor level.
- Real transaction layer (`cascade-scope-txn`) replaces `SharedWorld` wholesale.
- Vectorized engine per FR-5's shared/separate split; fragment seam (`Batch`) defined then.
- Fragment streaming of large results (Q5) at the session boundary.

## 19. In-flight implementation state (living section — updated as slices land)

**Slice 1 (`cascade-txn-api`) — CLOSED. Two review rounds complete.**
- Round 2 verified all 7 round-1 fixes; its own findings B-1..B-7 all fixed (B-1 drop_registration compares which txn; B-2 copy_locks under one locks acquisition; B-3 rollback_to clears a rolled current-statement sub — regression tx2_20; B-4 on_end cloned out and invoked outside its mutex; B-5 epoch re-check inside the flip critical section; B-6 signal consumed in one lock round-trip; B-7 wake() drains under lock, wakes outside).
- **40/40 tests green, clippy `-D` clean.** B-1 has no deterministic in-crate test (the wait futures are !Send, so a parked-future interleaving cannot be staged on one thread) — the fix is structural and reviewer-verified.
- Round 1 findings all fixed: (1) commit/abort/rollback_to now collect `keys_held_by` and wake `WaitTarget::Key` waiters; (2) wait() registers-then-re-checks (lost-wakeup closed) with a `WaitFuture` Drop guard forgetting registrations; (3) `try_acquire` conflict-scan+grant under one locks lock; (4) refused commits and dropped contexts end the transaction via `end_txn_inner` + `impl Drop for TxnCtx` (no zombies); (5) commit ts issued UNDER the status lock at flip time, closed lifts in the same critical section (W6); read-only commits lift nothing; (6) `stmt_horizon` pinned at `begin_statement`, reused by `fresh_snapshot`; (7) timer re-armed on registration refresh via `WaiterEntry.timer_due`.
- Round-2 reviewer running: verify fixes + hunt for regressions in the changed code. On its verdict: fix → gate → slice 1 closed.

**Slice 2 (`cascade-access-api`) — review round 1 (coverage audit) fixes applied; all gates green.**
- The audit (completeness matrix vs §9.2 + probe-verified defects) found F1–F12 engine defects + F13–F20 coverage holes. ALL blocking + should-fix items fixed:
  - F1 (CRITICAL): `unreachable!` panic on IOT pre-row check when the wait bound expires — KeyBusy now maps to `Conflict(InProgress)` (a value per design §8.3 step 2).
  - F2 (HIGH): IOT pk-changing updates broke fetch both directions — chain_end/older are now FLAVOUR-AWARE (heap chains are row-based via `next`; IOT chains are PER KEY) and the four-corner S3.2 matrix (old/cur snapshot × old/new locator) pins the law.
  - F3 (HIGH): W3 was dead code (`sub < top` never true; stamp_deleter had no W3) — the guard now fires on "an earlier statement of MY OWN transaction" via `TxnCtx::stmt_sub`, and S6.5 uses FOR UPDATE (was Share, which tested copy_locks instead).
  - F4 (HIGH): own-delete-then-reinsert of one key wrongly rejected — ANY own-in-progress delete word frees the key (PG law), not just same-statement deletes.
  - F5 (HIGH): uncommitted truncate was a dirty read admitting duplicate keys — redesigned: truncate only records the pending owner; the TRUNCATING txn sees an empty table via `truncation_hides`; dead marks go global at COMMIT; abort clears the flag only (also fixes F10's resurrection); concurrent truncate refused.
  - F6: fetch/fetch_latest_committed poison on Fenced (§6.11). F7 (next session's slice): cross-table locator debug_assert. F8: per-key signal COUNTS (one signal wakes every waiter on the key). F9: complete_speculative removes spec_keys. F11: unknown-index scan errors at first next. F12: shipped DBG prints removed.
  - Coverage: F13 exact per-flavour case lists asserted; F14 S10.2 skip-and-continue; F15 done (S6.5 Update); F16 done (S3.1b/S3.2 pk-move); F17/F18 partial (S4 policy rows via lock_row, WaitExpired sqlstate); F20 partial (RowTooLarge payload, WaitExpired sqlstate).
- **Gates: 7/7 conformance tests, 40/40 txn-api, clippy -D clean.**
- **Round 2 (fix verification + hunt) — all four blockers fixed with their discriminating cases:**
  - N1 (CRITICAL): write_row's W3 branch was STILL dead (`sub < top` inverted — subs allocate after their top); now mirrors stamp_deleter's guard (status under MY top + not my current statement's sub). The update path's pre-savepoint FOR UPDATE survives the rollback.
  - N2 (CRITICAL): F4's fix nulled the delete word but row 4 still convicted — own-in-progress delete now SKIPS the version (`continue`), restoring row 1 for foreign spec-aborts too. Discriminating cases: S7.7 (same-txn delete-then-reinsert), S7.8 (own spec-abort-then-reinsert).
  - N3 (HIGH): build_index's naive raw-key count failed any updated table — now counts only versions VISIBLE at the snapshot through row_visible.
  - N4 (HIGH): complete_speculative now signals the arbitrating key (a parked loser wakes and re-checks into KeyBusy(CAS) — the executor's R-E4 fetch then sees the violation); S8.5 pins it.
  - Also: N5 truncation_hides in fetch_latest_committed + build_index; N10 refused truncate allocates no write id; F12 DBG-CC/DBG-UC prints removed; F15's S6.5 now genuinely FOR UPDATE.
- Deferred (next session): N7 (InProgress.holder top-resolution), N9 (spec on non-unique index refusal), N11-class corners, F19's deeper runner invariants, F20's remaining items (Budget 0, rescan-with-range, Int32 everywhere, fixture_nopk group), S13.2's INSERT..SELECT form, scans surfacing Fenced/Poisoned mid-scan.
**Slice 3 (`cascade-access-dispatch`) — CLOSED pending review rounds. All gates green.**
- The `Table`/`TableScan`/`Maintenance` enums forward to the Fake arm; `impl TableAccess for Table` makes the WHOLE S-suite run through the front door (heap flavour's skip list asserted exactly); every method surface exercised through the enum (insert/update/fetch/scan/index-scan-unknown-index-error/lock_row/spec/complete/build-twice/truncate/maintenance). The registry's pending-DDL visibility (creator-only until publish, discard removes) and abort_unresolved (first-error-after-all-attempts; missing-table debug_assert pinned in lib.rs) are green.
- Gates: dispatch tests 4/4, clippy -D clean; access-api 7/7 + txn-api 40/40 regression-checked.
- Note: access-api's fake module exports widened (FakeScan/FakeMaint pub) for the arm types; SpecId added to lib re-exports.
- The one-arm irrefutable-pattern law: dispatch sites use `#[allow(irrefutable_let_patterns)]` with comments — they become refutable when Heap/Iot arms land.
- **Round 2 (final verification) — F1/F2 fixed + notes applied; slice 3 CLOSED:**
**Slice 5 (`cascade-pg-parser` widening + runtime migration, T5.1/T5.2) — CLOSED (two review rounds, 26 findings, all fixed or recorded).**
- The owned view now models the MVP SQL surface (§7's types as written): SELECT (TableRef with schema/alias, widened targets incl. Const/Param, full Expr tree — Arith/Cmp/Logic/Not/IsNull/Concat with PG precedence preserved by structure —, ORDER BY with Ordinal, LIMIT/OFFSET with folded negatives refused downstream), INSERT (multi-row, column lists, $n, DEFAULT keyword, DEFAULT VALUES), UPDATE/DELETE, CREATE TABLE (ColumnSpec with typemod/identity/generated/collate/named-constraint surfacing in `unsupported`; named table-level constraints too), DROP TABLE (name-LIST lowering — PG 16's objects are name-part lists, probe-verified), EXPLAIN (queries only; the grammar refuses EXPLAIN CREATE TABLE — ParseError is the honest shape; ANALYZE → Unsupported).
- **Runtime migrated (T5.2, D8)**: sql.rs consumes the widened view — Target::Column{table,name,alias} (qualified/aliased → 0A000), Expr::Compare{Eq} both written orders, INSERT rows shape, new statement kinds refused 0A000; DebugEngine suite untouched.
- **Live-PG probes drove the semantics**: START TRANSACTION ISOLATION → Unsupported (options non-empty); ABORT → Rollback (its own kind is TransStmtRollback ✓); ROLLBACK TO SAVEPOINT is TransStmtRollbackTo (7) — its own kind, 0A000; INSERT..SELECT refused via from_clause; DEFAULT VALUES = select_stmt NULL; DROP TABLE objects are NAME-LISTS (String parts), not RangeVar — probe-verified against the throwaway cluster.
- **Review round 1 (subagent, live-cluster + vendored-parser probes) — FIX-FIRST verdict, 15 findings, all addressed:**
  - F1 (BLOCKING): PG's select_clause accepts ORDER BY/LIMIT/OFFSET on bare VALUES and they change WHICH rows are written (`VALUES (1),(2) LIMIT 1` writes one row — server-verified); the parser dropped them → wrong-write divergence. Now refused (`Unsupported{"insert"}`). The `plain_select_core` comment claiming "PG's grammar puts none there" was false — corrected.
  - F2 (HIGH): `LIMIT ALL` arrives as a NULL A_Const and means NO LIMIT (design PL-3) — was refusing the whole statement; now lowers to `limit: None`.
  - F3 (HIGH): CREATE TEMP/UNLOGGED TABLE lowered as plain permanent tables (relpersistence "t"/"u" unread) — an object-kind lie; refused unless relpersistence == "p".
  - F4 (HIGH): the runtime filter normalization ignored the Column's `table` prefix — `WHERE t.id = 5` resolved (PG: 42P01 missing-FROM); now refused 0A000 like the target path. Same lines: the filter column was case-FOLDED (`to_ascii_lowercase`) so `WHERE "ID" = 5` resolved like `id` — PG's lexer downcases unquoted identifiers only; exact match restored (unquoted still works — the tree is already downcased).
  - F5 (MEDIUM): top-level `VALUES (1),(2)` lowered to an empty Select — the statement's data vanished from the view; now `Unsupported{"values"}`.
  - F6 (MEDIUM): ONLY on SELECT/UPDATE/DELETE silently dropped (`inh=false` unread); refused — inheritance is unmodeled.
  - F7 (MEDIUM): COMMIT/ROLLBACK/BEGIN AND CHAIN lost `chain` — the next transaction's state would silently diverge from PG; refused as "transaction options".
  - F8 (MEDIUM): 2-name type qualifications other than `pg_catalog.x` (e.g. `public.mytype`) lost their schema — resolving the bare name could pick a different type; now flagged "qualified type name" (pg_catalog still folds).
  - F9 (MEDIUM): ParseError dropped PG's caret position (cursorpos) — position now rides through (`ParseError.position`, `SqlError::Syntax{position}`) so the wire layer can render 42601's caret (§14's pin).
  - F10 (COVERAGE): 16 new parser tests + 2 runtime tests pinning every gap (NOT over Compare, IS NOT NULL negate, column-col and qualified compares, `$1+$2`, typed literals, SET/COPY command names, EXPLAIN-wraps-DML, and a regression pin per fix above).
  - F11 (MED/LOW): ORDER BY 0 / 70000 were feature-refusals — PG answers 42P10 (validation); `Ordinal` widened to i64 and ANY int rides through for the analyzer to judge.
  - F12 (LOW): limit_value's A_Expr branch was DEAD for unary minus (the grammar folds it — comment was false) and WRONG for binary (`LIMIT 2-1` lowered as Const(-1)!); branch removed — arithmetic LIMIT/OFFSET refused, never mis-lowered.
  - F13 (LOW): fold_logic `.expect()` on a malformed wrapper → lowers Unsupported like every other unmodeled shape (the crate never panics on input).
  - **Recorded, not fixed (pre-existing, outside slice 5):** F14 — INSERT column lists are IGNORED by resolve_insert (`(bogus, val)` accepted; the old parser ignored them too); the "UndefinedColumn for wrong INSERT columns" law lands with the analyzer/executor slices. F15 — behavior TIGHTENED: `SELECT id AS x` was 0A000-safe... it now refuses where HEAD silently dropped the alias and served the column (the fixed schema cannot render PG's named output column); no test relied on the old behavior.
  - Verified non-defects (probe-confirmed): precedence fully faithful incl. 3-arg AND flattening; `((a))` unwraps; `a + b IS NULL` rides; `TABLE t` expands to Star+RangeVar (PG17 grammar = PG16 behavior); ragged VALUES rows pass through untouched (analyzer's problem); `double precision` → "float8" (PG's own fold); ON COMMIT PRESERVE ROWS allowed (same semantics); cs.constraints loop defensive-dead but harmless.
- Gates after fixes: parser 48/48 + clippy -D clean; runtime 29 binaries / 232 tests green; the loadview-EWMA idle-settle flake fired twice (host-noise-sensitive — the known class, rerun law). Round 2 (verification) pending.
- **Review round 2 (subagent, vendored-parser + live-PG probes) — FIX-FIRST, 11 findings B1–B11; all 13 round-1 fixes verified COMPLETE, tests all discriminating, no wrong-shape assertions:**
  - B1 (HIGH): `FETCH FIRST … WITH TIES` lowered byte-identical to plain LIMIT — WITH TIES returns MORE rows than the count when ties exist (live-PG proof: 3 rows vs 2 on probe_t(1,2,2,3)), the exact masquerade class of F1. Now refused (`limit_option == WithTies`); probe pinned that plain LIMIT and FETCH FIRST … ONLY BOTH carry `LimitOption::Count` — only WITH TIES is the divergence, so ONLY stays accepted-as-LIMIT. Discriminating test `fetch_first_with_ties_refuses_but_only_is_limit`.
  - B2 (MEDIUM): the bare-SELECT branch (debug functions) returned before the order/limit/offset refusal — `SELECT debug_worker() LIMIT 0` SERVED the row PG would suppress (wrong result, new over-acceptance introduced by the widening). Refusal hoisted to the top of resolve_select, covering both branches; test `bare_selects_obey_the_clause_refusal_and_name_case`.
  - B3 (MEDIUM): `SELECT zz.* FROM debug_table` expanded unconditionally (PG: 42P01 missing-FROM); qualified Star now refused 0A000 — same law as F4's Column fix. Test `qualified_star_refuses`.
  - B4 (MEDIUM): `RangeVar.catalogname` dropped — `postgres.public.t` lowered as 2-part (PG refuses cross-database refs, 0A000); now refused at every TableRef producer via `range_var_unmodeled` (SELECT/INSERT/UPDATE/DELETE/CREATE TABLE; DROP 3-part lists already refused by shape). Test `catalog_qualified_refs_refuse`.
  - B5 (MEDIUM): `Alias.colnames` dropped — `t AS a(x, y)` renamed columns change what the analyzer binds; refused (plain aliases still modeled). Test `alias_column_renames_refuse`.
  - B6 (MEDIUM): `TypeName.array_bounds` dropped — `int4[]` lowered as scalar int4; now surfaces "array type" in unsupported. B7 (LOW): `STORAGE`/`COMPRESSION` dropped (probe: storage_name="plain"/compression="lz4" are plain strings); now surface in unsupported. Test `array_and_toast_columns_surface`.
  - B8 (LOW): ALTER DATABASE SET with multi-value args lowered to `value: None`, contradicting the function's own doc; now refuses (PG: 22023). Test `alter_database_multi_value_set_refuses`.
  - B9 (LOW): quoted function names matched case-insensitively (`"DEBUG_WORKER"()` resolved as debug_worker; PG quoted = case-sensitive, 42883); exact match restored for the debug-function names (unquoted still downcased by PG's lexer). Runtime test pins both.
  - **Recorded, not fixed (error-CLASS notes, refuse-correctly-already):** B10 — INSERT id outside i32 → 0A000 (PG: 22003); LIMIT 5.5 → 0A000 (PG: 42804) — the error-class landing is the analyzer/error-table slice's work. B11 — `TableRef.schema` is ignored by the runtime resolver (`whatever.debug_table` resolves; PG resolves via search_path — identical for public, 42P01 divergence only for a bad schema) — fixed-schema-stand-in class, same bucket as F14.
  - Gates after the round-2 fixes: parser 53/53, runtime 29 binaries / 234 tests green, clippy -D clean both crates. **SLICE 5 CLOSED.**
- **Spec-fidelity audit (postgresql.org/docs/current cross-check, live-PG verified — user-requested): 7 bugs + 1 unowned gap + 4 refusal-shape defects found; 6 fixed + G1 fixed in the same pass, 2 recorded:**
  - B1 (CRITICAL) FIXED: the runtime ignored the relation's schema qualifier — `INSERT INTO nosuchschema.debug_table` WROTE the public row (PG: 42P01 naming the qualified relation). `check_schema` now accepts only `public`/absent at both INSERT and SELECT. Test pins qualified-name error text + public-form success.
  - B2 (HIGH) FIXED end-to-end: COMMIT/ROLLBACK with nothing open and nested BEGIN answered ERRORS (25P01/25001) where PG documents WARNINGS + success ("does no harm"; "the state of the transaction is not affected") — the driver-teardown killer. `ExecOutcome::Txn` gained `warning: Option<(code, message)>`; `apply_txn_outcome` renders a WARNING-severity NoticeResponse before CommandComplete; the DebugEngine + the session's fake now warn-and-succeed on all three, and BEGIN in an ABORTED txn warns (25001) and leaves the txn aborted (was a wrong 25P02 refusal). Runtime query.rs + session suites green.
  - B3 (MEDIUM) FIXED: bool text input accepted only the 12 full forms — PG's `pg_parsebool` accepts any UNIQUE PREFIX (`tru`/`tr`/`ye`/`fals`/`of` parse; `o` is ambiguous → 22P02). Implemented + live-cluster vectors pinned (WT-2b).
  - B4 (MEDIUM) FIXED: 2201Z does not exist in PG's error registry — negative OFFSET is **2201X** (invalid_row_count_in_result_offset_clause), LIMIT −1 is 2201W. All parser comments + §9/§14/AN-6 pins corrected.
  - B5 (MEDIUM) FIXED: invalid UTF-8 in binary text answered 22P02; PG's textrecv answers **22021**. New `ValueError::InvalidEncoding` (22021); test pins it alongside NulInText.
  - B6 (LOW) FIXED: `OFFSET NULL` refused the statement; PG treats NULL as OFFSET 0 (and LIMIT ALL/LIMIT NULL as no limit). The null-constant filter now covers both sides. Test pins `LIMIT NULL OFFSET 1`.
  - B7 (LOW) FIXED: `numa_affinity` matched case-insensitively — a quoted `"NUMA_AFFINITY"` is an unknown name under PG's identifier law. Exact match at both CREATE and ALTER paths. Tests pin the quoted forms → 0A000.
  - G1 (GAP-UNOWNED) FIXED: `serial`/`smallserial`/`bigserial` lowered as fully-modeled plain columns (the grammar hands over the bare name — the sequence/NOT NULL/DEFAULT are analysis-time); the masquerade law now flags "serial type" in `ColumnSpec.unsupported` → downstream 0A000. FR-9's "with PG's wording" corrected in the requirements (PG accepts serial; the refusal is ours).
  - RECORDED (refusal-shape, refuse-correctly-already; the analyzer/error-table slice owns): INSERT arity mismatch → 0A000 (PG: 42601); bigint-range literal into int4 → 0A000 (PG: 22003; §9 already pins 22003 for the analyzer); `WHERE id = 'x'` → 0A000 (PG: 22P02 via parse_text at coercion, §9 pins it); `ALTER DATABASE SET numa_affinity = DEFAULT` → 22023 (PG succeeds — reset-to-inherit semantics; owned by the DDL slice).
  - Doc pins corrected in the same pass: AN-3 float-into-int → `0A000` honest cut (PG's assignment cast ROUNDS and succeeds — 42883 was never a PG answer); OrderSource tie-break pinned (PG: output column wins over source column); §14 message-shape note (42703/23502 carry relation context in PG's messages).
  - Version-skew notes recorded: docs/current is PG 19, vendored grammar PG 17, golden cluster PG 16.16 — benign for this surface today; PG 18's protocol 3.2 is a pgwire-layer concern outside this codec. Text-compare C-collation scope: PS-1's byte-identical gate must keep a C/C.UTF-8 reference cluster (a libc-locale server sorts non-ASCII differently).
  - Gates after all fixes: pgtypes 22, parser 55, runtime sql 9, session 3 binaries, runtime 29 binaries / 234 tests — all green.
**Slice 4 (`cascade-pgtypes` wire module, T4.1) — IMPLEMENTED + gated, pending review rounds.**
- `src/wire.rs`: `SqlValue` (Null/Int32/Int64/Text/Bool), `ValueError` (InvalidText 22P02 / NumericOutOfRange 22003 / InvalidBinary 22P03 / NulInText 22021), `parse_text` (PG-exact per live-cluster golden vectors), `encode_text_wire` (bool → t/f), `encode_binary_wire`/`decode_binary_wire` (byte-exact BE framing; boolrecv's any-nonzero-true law; NUL refused), `compare` (int4/int8 promotion, C-collation text, bool, NULL → None).
- **Golden source: a throwaway PostgreSQL 16.16 cluster (initdb in /tmp/pgtest, socket /tmp/pgtest, port 5433)** — the CT-8 approach applied to the codec; every WT-1/2 vector is the server's own answer. Design §6's whitespace + bool-binary pins were CORRECTED to the server's law.
- Gates: pgtypes 18 unit + 9 contract tests green, clippy -D clean. Next: review rounds 1–2, then slice 5 (parser widening).
- **Review round 1 (inline — agent route rate-limited; live-cluster probes):** the implementation MATCHES the server everywhere probed, including the subtle \v-exclusion discriminator (PG's int whitespace class = space/\t/\n/\f/\r exactly — Rust's `is_ascii_whitespace` shares it; pinned WT-1b). Two TEST bugs fixed (panicking helper; "False" on the true-side list); compare's i32::MIN promotion edge pinned; an uncompilable literal form-feed escape replaced with `\u{000C}`.
- **Review round 2 (verification pass, inline):** probed non-ASCII whitespace (U+00A0) and Arabic-Indic digits — PG refuses, Rust refuses by construction (pinned WT-2b); encode/decode symmetry and §14's SQLSTATE classes re-checked; Datum↔SqlValue mapping (D7) lands with the executor (slice 9). SLICE 4 CLOSED.
**Slice 3 (`cascade-access-dispatch`) — CLOSED.**
- **Review round 1 (SHIP verdict, should-fixes applied):** (1) the fake-off build is now exercisable — `default-features = false` on the access-api edge + `match *self` empty-enum idiom + cfg-gated LocatorFlavour re-export + a `--no-default-features` gate; (2) registry insert debug_asserts a pending overwrite; (3) txn-api/telemetry moved to dev-deps (FR-8.1's exact edge list); (4) publish/discard short-circuit on a pending counter (the per-commit 10k-scan cost); (5/6) missing-table should_panic + first-error-wins tests (the rel-binding assert caught the test's own shared-fixture mistake); (7) Send+Sync pinned; (8) comment fixed; (9) rel-binding debug_assert in abort_unresolved; (10) RegistryRef deleted; (12) no-op allows removed; (13) deviations recorded here: abort_unresolved takes `&dyn Fn(RelId) -> Option<Table>` (clone-out) instead of §7's borrow sketch, and hand-written exhaustive matches replace `forward_all` (the drift guards verified equivalent: new method fails the impl compile, new arm fails every match, suite pins behavior).
- **Review round 2 (final verification) — F1/F2 fixed + notes applied; slice 3 CLOSED:**
  - F1 (MEDIUM): the `default-features = false` edge was INERT — cargo ignores it unless the workspace template carries it (and warns it becomes a hard error). Fixed at `[workspace.dependencies]`; the feature-off build now genuinely excludes fake+conformance (verified via `cargo test --no-default-features`: the integration tests gate themselves out via `#![cfg(feature = "fake")]` — the lib's empty-enum methods stay unconditional per C2, with a crate-root `cfg_attr` allow for their unused parameters).
  - F2 (MEDIUM): the pending-counter read moved UNDER the lock — a pre-lock Relaxed load could skip a real scan (a committed transaction's pending table would never publish). Two-line fix in publish/discard.
  - F3 (LOW): `registry.remove` of a pending entry now decrements the counter (a leaked count permanently disabled the short-circuit).
  - F6a: the should_panic test is `#[cfg(debug_assertions)]`. F4's note: the first-error test can't discriminate first-vs-second while both tokens yield the same `Unsupported` value — production code verified correct by inspection; a discriminating variant rides the next slice's error-diversity work.
  - All gates re-run green in BOTH feature configs; access-api 7/7 + txn-api 40/40 regression-checked.
