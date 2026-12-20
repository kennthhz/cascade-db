//! The debug engine behind [`cascade_session::QueryService`] (step 2b of
//! the wire migration): the statement semantics that used to live inline in
//! the old `session.rs` wire loop, extracted so `cascade-session` owns the
//! wire half and this module owns the engine half.
//!
//! Everything here is byte-for-byte parity with the old loop: SQLSTATEs,
//! command tags, FR-27 commit order (`durable_commit`), the pg_stat_database
//! ledger rules (commits/rollbacks/statement counting — T4.6), the Tier C
//! DDL bounce (T5.4/T5.5), and the FR-15 abandon path.

use std::{rc::Rc, sync::Arc, sync::atomic::{AtomicU64, Ordering}};

use cascade_pgwire::{ErrorFields, FieldDesc, FormatCode, TxnStatus};
use cascade_session::{
    DatabaseId, ExecOutcome, OpCtx, ParsedPlan, QueryService, SessionResult,
};

use crate::{
    session::{Row, Table, Wal, debug_row_image},
    sql::{Col, SqlError, Stmt, TableKind},
    tenant::TenantCounters,
};

/// The session's Tier C wiring (T5.4), handed over by its worker: the
/// write-funnel route (the DDL bounce's first hop — FR-29), this reactor's
/// core id (the fan-out's issuer-first ordering key), and the worker's own
/// catalog (the pointer-load read behind `debug_roles()`). All three are
/// ring-local by construction.
pub struct Tierc {
    pub write: crate::submit::SubmitHandle,
    pub core: u32,
    pub catalog: Arc<crate::tierc::Catalog>,
}

/// Process-wide transaction-id source for WAL records. The debug slice runs
/// one process; per-DB xid generators come with the catalog.
static NEXT_XID: AtomicU64 = AtomicU64::new(1);

fn next_xid() -> u64 {
    NEXT_XID.fetch_add(1, Ordering::Relaxed)
}

/// Process-wide commit_ts source — the WP2 stand-in: a logical-only
/// monotonic counter starting at 1 (never 0, which is VersionWord EMPTY).
static NEXT_COMMIT_TS: AtomicU64 = AtomicU64::new(1);

fn next_commit_ts() -> cascade_types::Hlc {
    cascade_types::Hlc(NEXT_COMMIT_TS.fetch_add(1, Ordering::Relaxed))
}

/// The debug table's storage segment in WAL records (one logical table in
/// the debug slice; the catalog assigns real segments in later milestones).
pub const DEV_TABLE_SEG: cascade_types::SegmentId = cascade_types::SegmentId(1);

/// The engine's own transaction state — the single source of truth for
/// transaction semantics (`25P01`/`25P02`/commit-as-rollback), mirrored by
/// the session layer from [`ExecOutcome::Txn`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EngineTxn {
    Idle,
    InTxn,
    /// A statement failed inside the transaction; only ROLLBACK (and
    /// COMMIT, which acts as rollback) is accepted until then.
    Failed,
}

fn err_field(code: &str, message: impl Into<String>) -> Box<ErrorFields> {
    Box::new(ErrorFields::error(code, message))
}

fn sql_err(e: &SqlError) -> Box<ErrorFields> {
    err_field(e.code(), e.to_string())
}

/// The debug engine: per-connection state over the worker-shared
/// [`Table`] — pending (uncommitted) rows, the transaction status, and the
/// wiring for WAL, the demo heap, and Tier C. `Rc` ⇒ `!Send` by
/// construction; it lives and dies on its session's ring.
pub struct DebugEngine {
    table: Rc<Table>,
    pending: Vec<Row>,
    txn: EngineTxn,
    stats: Arc<crate::stats::WorkerCounters>,
    tenants: Arc<TenantCounters>,
    wal: Option<Wal>,
    heap: Option<Arc<crate::demoheap::DemoHeap>>,
    tierc: Option<Tierc>,
}

impl DebugEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        table: Rc<Table>,
        stats: Arc<crate::stats::WorkerCounters>,
        tenants: Arc<TenantCounters>,
        wal: Option<Wal>,
        heap: Option<Arc<crate::demoheap::DemoHeap>>,
        tierc: Option<Tierc>,
    ) -> Self {
        Self {
            table,
            pending: Vec::new(),
            txn: EngineTxn::Idle,
            stats,
            tenants,
            wal,
            heap,
            tierc,
        }
    }

    /// Executes one parsed statement, returning its outcome. Errors carry
    /// the SQLSTATE the client sees. This is the old wire-loop `execute`,
    /// with every `out.send*` replaced by an [`ExecOutcome`].
    async fn execute_stmt(&mut self, stmt: Stmt) -> Result<ExecOutcome, Box<ErrorFields>> {
        // The hot-path shape (FR-20/FR-21): context and span borrowed, per
        // statement, nothing global. (The context is the session's dev
        // context — the same shape the old loop constructed once.)
        let ctx = crate::tenant::dev_context();
        let span = cascade_telemetry::Span::noop();
        crate::tenant::debug_hot_path(&ctx, &span, &self.tenants);
        // FR-33: attempted statements (parse errors never got here). Empty
        // statements are protocol no-ops real PostgreSQL counts as neither
        // a command nor a transaction.
        if !matches!(stmt, Stmt::Empty) {
            self.stats.statements.fetch_add(1, Ordering::Relaxed);
        }

        // Aborted transaction: every statement but ROLLBACK is refused (PG
        // 25P02); COMMIT acts as ROLLBACK. BEGIN is the PG exception: it
        // warns (25001 "already in progress") and leaves the state ABORTED
        // — never a fresh transaction.
        if self.txn == EngineTxn::Failed && !matches!(stmt, Stmt::Rollback) {
            if stmt == Stmt::Commit {
                self.pending.clear();
                self.txn = EngineTxn::Idle;
                self.stats.rollbacks.fetch_add(1, Ordering::Relaxed);
                return Ok(ExecOutcome::Txn {
                    committed: false,
                    status: TxnStatus::Idle,
                    tag: "ROLLBACK".into(),
                    warning: None,
                });
            }
            if stmt == Stmt::Begin {
                return Ok(ExecOutcome::Txn {
                    committed: false,
                    status: TxnStatus::FailedTxn,
                    tag: "BEGIN".into(),
                    warning: Some((
                        "25001".into(),
                        "there is already a transaction in progress".into(),
                    )),
                });
            }
            return Err(err_field(
                "25P02",
                "current transaction is aborted, commands ignored until end of transaction block",
            ));
        }

        match stmt {
            Stmt::Empty => Ok(ExecOutcome::Command(String::new())),
            Stmt::Begin => {
                // PG: a nested BEGIN provokes a warning and the state of
                // the transaction is NOT affected (sql-begin.html) — the
                // command completes, it does not error.
                if self.txn == EngineTxn::InTxn {
                    return Ok(ExecOutcome::Txn {
                        committed: false,
                        status: TxnStatus::InTxn,
                        tag: "BEGIN".into(),
                        warning: Some((
                            "25001".into(),
                            "there is already a transaction in progress".into(),
                        )),
                    });
                }
                self.txn = EngineTxn::InTxn;
                Ok(ExecOutcome::Txn {
                    committed: true,
                    status: TxnStatus::InTxn,
                    tag: "BEGIN".into(),
                    warning: None,
                })
            }
            Stmt::Commit => {
                match self.txn {
                    EngineTxn::Idle => {
                        // PG: COMMIT with nothing open "does no harm" — a
                        // warning (25P01) and a normal CommandComplete
                        // (sql-commit.html), never an error. Driver
                        // teardown issues this routinely.
                        return Ok(ExecOutcome::Txn {
                            committed: true,
                            status: TxnStatus::Idle,
                            tag: "COMMIT".into(),
                            warning: Some((
                                "25P01".into(),
                                "there is no transaction in progress".into(),
                            )),
                        });
                    }
                    EngineTxn::InTxn => {
                        // FR-27 order: WAL append → fdatasync → *then*
                        // apply and ack. A flush failure errors before the
                        // table is touched and before the client sees
                        // COMMIT — the txn becomes Failed, and its COMMIT
                        // (or ROLLBACK) discards the pending rows.
                        if let Some(wal) = self.wal.as_ref() {
                            durable_commit(wal, &self.pending).await?;
                        }
                        for row in self.pending.drain(..) {
                            self.table.insert(row);
                        }
                        self.stats.commits.fetch_add(1, Ordering::Relaxed);
                    }
                    EngineTxn::Failed => unreachable!("handled above"),
                }
                self.txn = EngineTxn::Idle;
                Ok(ExecOutcome::Txn {
                    committed: true,
                    status: TxnStatus::Idle,
                    tag: "COMMIT".into(),
                    warning: None,
                })
            }
            Stmt::Rollback => {
                if self.txn == EngineTxn::Idle {
                    // PG: same "does no harm" law as COMMIT-when-idle.
                    return Ok(ExecOutcome::Txn {
                        committed: false,
                        status: TxnStatus::Idle,
                        tag: "ROLLBACK".into(),
                        warning: Some((
                            "25P01".into(),
                            "there is no transaction in progress".into(),
                        )),
                    });
                }
                self.pending.clear();
                self.txn = EngineTxn::Idle;
                self.stats.rollbacks.fetch_add(1, Ordering::Relaxed);
                Ok(ExecOutcome::Txn {
                    committed: false,
                    status: TxnStatus::Idle,
                    tag: "ROLLBACK".into(),
                    warning: None,
                })
            }
            Stmt::Insert { id, val } => {
                let row = (id, val);
                match self.txn {
                    EngineTxn::InTxn => self.pending.push(row),
                    // An autocommit INSERT is its own transaction: same FR-27
                    // order — its WAL record is durable before the ack.
                    EngineTxn::Idle => {
                        if let Some(wal) = self.wal.as_ref() {
                            // A failed autocommit write is an aborted
                            // implicit transaction (PG counts xact_rollback
                            // for it); the txn never left Idle, so no later
                            // rollback path would count it — count it here.
                            if let Err(e) =
                                durable_commit(wal, std::slice::from_ref(&row)).await
                            {
                                self.stats.rollbacks.fetch_add(1, Ordering::Relaxed);
                                return Err(e);
                            }
                        }
                        self.table.insert(row);
                        self.stats.commits.fetch_add(1, Ordering::Relaxed);
                    }
                    EngineTxn::Failed => unreachable!("handled above"),
                }
                Ok(ExecOutcome::Command("INSERT 0 1".into()))
            }
            Stmt::Select { table, cols, filter } => match table {
                TableKind::Debug => {
                    // Own uncommitted inserts are visible inside the
                    // transaction; committed rows come from the table.
                    // (Insertion order across the two sources is not
                    // interleaved — accepted slice cut.)
                    let mut rows = self.pending.clone();
                    rows.extend(self.table.snapshot());
                    if let Some(id) = filter {
                        rows.retain(|(rid, _)| *rid == id);
                    }
                    let fields: Vec<FieldDesc> = cols.iter().map(field_desc).collect();
                    let wire_rows: Vec<Vec<Option<Vec<u8>>>> = rows
                        .iter()
                        .map(|(id, val)| {
                            let mut r: Vec<Option<Vec<u8>>> =
                                Vec::with_capacity(cols.len());
                            for c in &cols {
                                r.push(Some(
                                    match c {
                                        Col::Id => id.to_string(),
                                        Col::Val => val.clone(),
                                        Col::Payload => unreachable!("debug_table has no payload"),
                                    }
                                    .into_bytes(),
                                ));
                            }
                            r
                        })
                        .collect();
                    let n = wire_rows.len();
                    Ok(ExecOutcome::Rows {
                        fields,
                        rows: wire_rows,
                        suspended: false,
                        tag: format!("SELECT {n}"),
                    })
                }
                TableKind::Demo => {
                    // Catalog presence: the relation exists only when the
                    // runtime was booted with demo_rows > 0.
                    let Some(heap) = self.heap.as_ref() else {
                        return Err(err_field("42P01", "relation \"demo\" does not exist"));
                    };
                    let (first, last) = match filter {
                        Some(id) => (id.max(0) as u32, (id.max(0) as u32).min(heap.rows())),
                        None => (1, heap.rows()),
                    };
                    let fields: Vec<FieldDesc> = cols.iter().map(field_desc).collect();
                    let mut wire_rows = Vec::new();
                    let mut sent = 0u64;
                    if first != 0 {
                        for id in first..=last {
                            let Some((rid, payload)) = heap.row(id) else { continue };
                            let mut r: Vec<Option<Vec<u8>>> = Vec::with_capacity(cols.len());
                            for c in &cols {
                                r.push(Some(
                                    match c {
                                        Col::Id => rid.to_string(),
                                        Col::Val => unreachable!("demo has no val"),
                                        Col::Payload => payload.to_string(),
                                    }
                                    .into_bytes(),
                                ));
                            }
                            wire_rows.push(r);
                            sent += 1;
                        }
                    }
                    Ok(ExecOutcome::Rows {
                        fields,
                        rows: wire_rows,
                        suspended: false,
                        tag: format!("SELECT {sent}"),
                    })
                }
            },
            Stmt::DebugWorker => {
                let name = std::thread::current()
                    .name()
                    .unwrap_or("unnamed")
                    .to_owned();
                Ok(ExecOutcome::Rows {
                    fields: vec![text_field("debug_worker")],
                    rows: vec![vec![Some(name.into_bytes())]],
                    suspended: false,
                    tag: "SELECT 1".into(),
                })
            }
            Stmt::DebugRoles => {
                // T5.4's observable: the role names live in THIS reactor's
                // Tier C snapshot. The read is the FR-28 pointer copy —
                // names are extracted synchronously inside the guard's
                // scope (a Guard never spans an .await), then returned.
                let Some(tierc) = self.tierc.as_ref() else {
                    return Err(err_field(
                        "58000",
                        "the Tier C catalog is not wired to this session",
                    ));
                };
                let names: Vec<String> = {
                    let guard = tierc.catalog.load();
                    let Some(snap) = guard.as_ref() else {
                        return Err(err_field(
                            crate::tierc::CANNOT_CONNECT_NOW,
                            "the database system is starting up",
                        ));
                    };
                    snap.roles().map(str::to_owned).collect()
                };
                let n = names.len();
                Ok(ExecOutcome::Rows {
                    fields: vec![text_field("role")],
                    rows: names.into_iter().map(|s| vec![Some(s.into_bytes())]).collect(),
                    suspended: false,
                    tag: format!("SELECT {n}"),
                })
            }
            Stmt::DebugDatabases => {
                let Some(tierc) = self.tierc.as_ref() else {
                    return Err(err_field(
                        "58000",
                        "the Tier C catalog is not wired to this session",
                    ));
                };
                let rows: Vec<(String, &'static str, Option<u32>)> = {
                    let guard = tierc.catalog.load();
                    let Some(snap) = guard.as_ref() else {
                        return Err(err_field(
                            crate::tierc::CANNOT_CONNECT_NOW,
                            "the database system is starting up",
                        ));
                    };
                    snap.databases()
                        .map(|(name, affinity, numa)| (name.to_owned(), affinity, numa))
                        .collect()
                };
                let fields = vec![
                    text_field("database"),
                    text_field("affinity"),
                    text_field("numa"),
                ];
                let wire_rows: Vec<Vec<Option<Vec<u8>>>> = rows
                    .into_iter()
                    .map(|(name, affinity, numa)| {
                        vec![
                            Some(name.into_bytes()),
                            Some(affinity.as_bytes().to_vec()),
                            Some(
                                numa.map(|n| n.to_string())
                                    .unwrap_or_else(|| "-".into())
                                    .into_bytes(),
                            ),
                        ]
                    })
                    .collect();
                let n = wire_rows.len();
                Ok(ExecOutcome::Rows {
                    fields,
                    rows: wire_rows,
                    suspended: false,
                    tag: format!("SELECT {n}"),
                })
            }
            Stmt::AlterDatabaseAffinity { name, .. } => {
                // FR-38's honest refusal: parsed and validated at resolution,
                // then refused unsupported_feature — the migration runner
                // (§2.5.4) is a Phase 7+ deliverable. Nothing bounces.
                Err(err_field(
                    "0A000",
                    format!(
                        "ALTER DATABASE {name} SET numa_affinity is not supported by this engine \
                         (the migration runner is a later deliverable)"
                    ),
                ))
            }
            Stmt::CreateRole { name } => {
                // FR-29's DDL path (T5.4): the statement LEAVES the session —
                // it bounces through the write channel to the serialized Tier
                // C writer, and the reply is built from the writer's ack.
                if self.txn == EngineTxn::InTxn {
                    return Err(err_field(
                        "25001",
                        "CREATE ROLE cannot run inside a transaction block",
                    ));
                }
                let Some(tierc) = self.tierc.as_ref() else {
                    return Err(err_field(
                        "58000",
                        "the Tier C mutation path is not wired to this session",
                    ));
                };
                let issuer = tierc.core;
                let change = crate::tierc::TierCChange::CreateRole { name };
                match tierc
                    .write
                    .submit_to(move || async move { crate::tierc::submit_change(issuer, change).await })
                    .await
                {
                    Ok(Ok(crate::tierc::TierCAck::Applied))
                    | Ok(Ok(crate::tierc::TierCAck::Pending(_))) => {
                        Ok(ExecOutcome::Command("CREATE ROLE".into()))
                    }
                    Ok(Ok(crate::tierc::TierCAck::PublicationLost(n))) => Err(err_field(
                        "58000",
                        format!(
                            "the change applied at the Tier C writer, but {n} publication(s) \
                             can never reach their reactors (refused or lost); this system \
                             may serve stale roles until restart, and retrying reports a \
                             duplicate"
                        ),
                    )),
                    Ok(Ok(crate::tierc::TierCAck::Failed(e))) => {
                        let (code, message) = e.pg();
                        Err(err_field(code, message))
                    }
                    Ok(Err(e)) | Err(e) => Err(err_field(
                        "58000",
                        format!("the Tier C writer did not confirm the change: {e}"),
                    )),
                }
            }
            Stmt::CreateDatabase { name, affinity } => {
                // T5.5's DDL, the CreateRole bounce exactly.
                if self.txn == EngineTxn::InTxn {
                    return Err(err_field(
                        "25001",
                        "CREATE DATABASE cannot run inside a transaction block",
                    ));
                }
                let Some(tierc) = self.tierc.as_ref() else {
                    return Err(err_field(
                        "58000",
                        "the Tier C mutation path is not wired to this session",
                    ));
                };
                let issuer = tierc.core;
                let change = crate::tierc::TierCChange::CreateDatabase { name, affinity };
                match tierc
                    .write
                    .submit_to(move || async move { crate::tierc::submit_change(issuer, change).await })
                    .await
                {
                    Ok(Ok(crate::tierc::TierCAck::Applied))
                    | Ok(Ok(crate::tierc::TierCAck::Pending(_))) => {
                        Ok(ExecOutcome::Command("CREATE DATABASE".into()))
                    }
                    Ok(Ok(crate::tierc::TierCAck::PublicationLost(n))) => Err(err_field(
                        "58000",
                        format!(
                            "the change applied at the Tier C writer, but {n} publication(s) \
                             can never reach their reactors (refused or lost); routing may \
                             serve stale placement until restart, and retrying reports a \
                             duplicate"
                        ),
                    )),
                    Ok(Ok(crate::tierc::TierCAck::Failed(e))) => {
                        let (code, message) = e.pg();
                        Err(err_field(code, message))
                    }
                    Ok(Err(e)) | Err(e) => Err(err_field(
                        "58000",
                        format!("the Tier C writer did not confirm the change: {e}"),
                    )),
                }
            }
        }
    }
}

/// Make one transaction durable, in FR-27 order, and return the commit
/// record's end boundary (⇒ `durable >= boundary` on `Ok`). Every
/// reservation of the transaction is taken *before* the first fill — the
/// COMMIT record's byte range exists before any earlier record becomes
/// flushable — so a crash mid-fill leaves an unfilled hole at the tear
/// point and the filled watermark (therefore every flush) stops there: no
/// partial transaction can ever become durable or be acked.
async fn durable_commit(wal: &Wal, rows: &[Row]) -> Result<(), Box<ErrorFields>> {
    use cascade_types::{Lsn, TxnId, VersionWord};
    use cascade_wal::{WalRecord, WalWriter};

    let xid = next_xid();
    let writer: &WalWriter = &wal.writer;
    // Encode every cell BEFORE any reservation (the reserve-before-encode
    // law, F3): an error after `BeginTxn` reserved would drop the
    // reservation unfilled — a torn log whose filled watermark never
    // advances, wedging every later commit on the DB.
    let mut cells = Vec::with_capacity(rows.len());
    for (id, val) in rows {
        cells.push(
            cascade_page::encode_cell(
                VersionWord::uncommitted(TxnId(xid)),
                &debug_row_image(*id, val),
            )
            .map_err(|e| err_field("54000", format!("row image too large for a heap cell: {e}")))?,
        );
    }
    let begin = writer.append_wal(&WalRecord::BeginTxn { xid });
    let mut inserts = Vec::with_capacity(rows.len());
    for cell in cells {
        inserts.push(writer.append_wal(&WalRecord::HeapInsert {
            xid,
            segment: DEV_TABLE_SEG,
            cell,
        }));
    }
    let commit = writer.append_wal(&WalRecord::CommitTxn {
        xid,
        commit_ts: next_commit_ts(),
    });
    let end: Lsn = commit.end();

    // Crash-point barrier (T3.3 harness): every reservation exists, no
    // byte is visible yet. A kill here replays as "nothing happened".
    crate::recovery::crash_barrier("reserved").await;
    let _ = begin.fill();
    for r in inserts {
        let _ = r.fill();
    }
    // Barrier: begin + inserts filled and visible, the commit record
    // reserved but unfilled. A kill here replays as "transaction rolled
    // back".
    crate::recovery::crash_barrier("midfill").await;
    let _ = commit.fill();

    // M6: durability rides the sink (the local log store).
    writer.flush_wal_sink(end).await.map_err(|e| {
        Box::new(ErrorFields::error(
            "58000",
            format!("wal flush failed: {e}"),
        ))
    })?;
    // Barrier: durable, not yet acked — the window FR-27's ordering
    // exists for. A kill here replays a commit the client never saw
    // (in-doubt); the replay applies it either way.
    crate::recovery::crash_barrier("synced").await;
    Ok(())
}

fn text_field(name: &str) -> FieldDesc {
    FieldDesc {
        name: name.into(),
        table_oid: 0,
        column_attnum: 0,
        type_oid: 25, // TEXT
        type_size: -2,
        type_mod: -1,
        format: FormatCode::Text,
    }
}

fn field_desc(c: &Col) -> FieldDesc {
    let (name, oid, typlen) = match c {
        Col::Id => ("id", 23_i32, 4_i16),    // INT4
        Col::Val => ("val", 25, -2),         // TEXT
        Col::Payload => ("payload", 25, -2), // TEXT
    };
    FieldDesc {
        name: name.into(),
        table_oid: 0,
        column_attnum: 0,
        type_oid: oid as u32,
        type_size: typlen,
        type_mod: -1,
        format: FormatCode::Text,
    }
}

impl QueryService for DebugEngine {
    fn schema_version(&self, _db_id: DatabaseId) -> u64 {
        1
    }

    /// Pure resolution: parse via the real PG grammar (ADR 0002) and fix-
    /// schema resolve. No engine state, no I/O.
    fn parse(
        &mut self,
        _ctx: &OpCtx,
        sql: &str,
        client_param_types: &[u32],
    ) -> SessionResult<ParsedPlan> {
        let stmt = crate::sql::parse(sql.trim()).map_err(|e| sql_err(&e))?;
        let fields = match &stmt {
            Stmt::Select { cols, .. } => cols.iter().map(field_desc).collect(),
            Stmt::DebugWorker => vec![text_field("debug_worker")],
            Stmt::DebugRoles => vec![text_field("role")],
            Stmt::DebugDatabases => vec![
                text_field("database"),
                text_field("affinity"),
                text_field("numa"),
            ],
            _ => Vec::new(),
        };
        Ok(ParsedPlan {
            param_types: client_param_types.to_vec(),
            fields,
            schema_version: 1,
            is_write: matches!(stmt, Stmt::Insert { .. }),
            is_non_transactional: matches!(stmt, Stmt::CreateRole { .. } | Stmt::CreateDatabase { .. }),
            is_copy_in: None,
            is_copy_out: None,
        })
    }

    async fn execute(
        &mut self,
        _ctx: &OpCtx,
        sql: &str,
        _params: &[Option<Vec<u8>>],
        _result_formats: &[FormatCode],
        _max_rows: u32,
        _cursor_offset: usize,
    ) -> SessionResult<ExecOutcome> {
        let stmt = crate::sql::parse(sql.trim()).map_err(|e| sql_err(&e))?;
        self.execute_stmt(stmt).await
    }

    async fn copy_in_chunk(&mut self, _ctx: &OpCtx, _data: &[u8]) -> SessionResult<()> {
        Err(err_field(
            "0A000",
            "COPY FROM STDIN is not supported by this engine",
        ))
    }

    async fn copy_in_finish(&mut self, _ctx: &OpCtx) -> SessionResult<String> {
        Ok("COPY 0".into())
    }

    fn copy_in_abort(&mut self, _ctx: &OpCtx) {}

    async fn begin_txn(&mut self, _ctx: &OpCtx) -> SessionResult<()> {
        Ok(())
    }

    async fn commit_txn(&mut self, _ctx: &OpCtx) -> SessionResult<()> {
        Ok(())
    }

    /// The FR-15 abandon path: a disconnect, drain, reaper condemnation, or
    /// cancel mid-transaction aborts. Pending rows were never WAL-appended
    /// (the WAL write happens at COMMIT, so nothing of this txn was
    /// reserved) — discarding them leaves nothing behind for replay.
    /// pg_stat_database parity: an abandoned transaction is a rollback (T4.6).
    async fn rollback_txn(&mut self, _ctx: &OpCtx) {
        if self.txn != EngineTxn::Idle {
            self.pending.clear();
            self.txn = EngineTxn::Idle;
            self.stats.rollbacks.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The session refused a statement by its own rules (25001/25006) while
    /// a transaction was open: the engine's transaction enters the aborted
    /// state, so a later COMMIT acts as rollback and every other statement
    /// is refused 25P02. Idempotent.
    fn txn_aborted(&mut self, _ctx: &OpCtx) {
        if self.txn == EngineTxn::InTxn {
            self.pending.clear();
            self.txn = EngineTxn::Failed;
        }
    }
}
