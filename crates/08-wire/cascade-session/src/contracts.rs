//! Narrow boundary contracts consumed by `cascade-session` (L0/L6/L7/L8).
//!
//! Kept trait-only so `cascade-session` never depends on concrete implementations
//! and can be tested in complete isolation with fakes.

use std::time::Duration;

use cascade_pgwire::{
    CopyFormat, ErrorFields, FieldDesc, FormatCode, ScramVerifier, TxnStatus,
};

/// Opaque database identifier (maps to `cascade_types::DatabaseId`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DatabaseId(pub u64);

/// Opaque core identifier (maps to `cascade_types::CoreId`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CoreId(pub u16);

/// Opaque node identifier (maps to `cascade_types::NodeId`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub u32);

/// Operation context propagated on every query (Architecture Rule 8, FR-7.1, FR-7.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpCtx {
    pub db_id: DatabaseId,
    pub tenant_id: Option<u64>,
    pub traceparent: Option<String>,
    pub deadline_ms: Option<u64>,
}

/// Role credentials returned by `CredentialSource` (L6 `cascade-catalog-api`).
#[derive(Clone)]
pub enum RoleSecret {
    Scram(ScramVerifier),
    Md5(String),
    /// Dev/trust mode: no credential exchange — straight to `AuthenticationOk`.
    Trust,
}

#[derive(Clone)]
pub struct RoleRecord {
    pub secret: RoleSecret,
    pub is_superuser: bool,
    pub is_monitor: bool,
    pub server_version: String,
}

pub trait CredentialSource {
    fn lookup_role(&self, db_id: DatabaseId, user: &str) -> Option<RoleRecord>;
}

/// Session read/write intent derived at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionIntent {
    ReadWrite,
    ReadOnly,
}

/// Placement decision returned by `ConnectionPlacer` (L7 `cascade-dataplane`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    Local(CoreId),
    Proxy(NodeId),
    NotReady,
    /// The placement's candidate set has no available worker. The detail
    /// names the rule (e.g. the bound NUMA) in the client's `53300` FATAL.
    NumaFull(String),
}

pub trait ConnectionPlacer {
    fn resolve_database(&self, name: &str) -> Option<DatabaseId>;
    fn place(&self, db_id: DatabaseId, intent: SessionIntent) -> Placement;
}

/// Runtime hooks consumed by `cascade-session` (L0 `cascade-rt-api`).
pub trait SessionRt {
    fn core(&self) -> CoreId;
    fn now_ms(&self) -> u64;
    fn should_yield(&self) -> bool;
    fn is_draining(&self) -> bool;
    fn is_reaped(&self) -> bool;
    fn record_phase(&self, phase: &'static str);
}

/// Result of parsing a SQL statement via `QueryService`.
#[derive(Debug, Clone)]
pub struct ParsedPlan {
    pub param_types: Vec<u32>,
    pub fields: Vec<FieldDesc>,
    pub schema_version: u64,
    pub is_write: bool,
    pub is_non_transactional: bool,
    pub is_copy_in: Option<(CopyFormat, Vec<FormatCode>)>,
    pub is_copy_out: Option<(CopyFormat, Vec<FormatCode>)>,
}

/// Execution outcome of a portal or simple query.
#[derive(Debug, Clone)]
pub enum ExecOutcome {
    Rows {
        fields: Vec<FieldDesc>,
        rows: Vec<Vec<Option<Vec<u8>>>>,
        suspended: bool,
        tag: String,
    },
    Command(String),
    /// A transaction-control statement (`BEGIN`/`COMMIT`/`ROLLBACK`) — the
    /// ENGINE owns transaction semantics (25P01/25001/25P02, commit-as-
    /// rollback) and reports the resulting status so the session layer can
    /// mirror it for `ReadyForQuery`, portal lifetimes, and the GUC stack.
    Txn {
        /// `true` when the transaction ended by committing, `false` when it
        /// ended by an explicit or effective rollback.
        committed: bool,
        status: TxnStatus,
        tag: String,
        /// PG's transaction-control warnings ride alongside a SUCCESSFUL
        /// command: `COMMIT`/`ROLLBACK` with nothing open and nested
        /// `BEGIN` complete normally (CommandComplete) after a
        /// NoticeResponse carrying (SQLSTATE, message) — 25P01/25001.
        /// `None` for the ordinary paths.
        warning: Option<(String, String)>,
    },
    CopyIn {
        format: CopyFormat,
        column_formats: Vec<FormatCode>,
    },
    CopyOut {
        format: CopyFormat,
        column_formats: Vec<FormatCode>,
        chunks: Vec<Vec<u8>>,
        tag: String,
    },
}

/// Boxed error result keeping hot-path `Result` return sizes small (`ErrorFields` is 208B).
pub type SessionResult<T> = Result<T, Box<ErrorFields>>;

/// Query pipeline contract (L8 `cascade-query-api`).
///
/// The mutating methods are `async`: execution may await (WAL durability,
/// cross-core DDL bounces) on the session's home core. The trait is used
/// generically (`Q: QueryService`), so async-fn-in-trait needs no boxing.
/// The returned futures are deliberately `!Send` — a session, its engine,
/// and its ring-local state never cross a core (thread-affinity Rule 10) —
/// which is exactly what this lint warns cannot be guaranteed; suppressed.
#[allow(async_fn_in_trait)]
pub trait QueryService {
    fn schema_version(&self, db_id: DatabaseId) -> u64;
    /// Pure resolution: what the statement means. No I/O, no engine state.
    fn parse(
        &mut self,
        ctx: &OpCtx,
        sql: &str,
        client_param_types: &[u32],
    ) -> SessionResult<ParsedPlan>;
    async fn execute(
        &mut self,
        ctx: &OpCtx,
        sql: &str,
        params: &[Option<Vec<u8>>],
        result_formats: &[FormatCode],
        max_rows: u32,
        cursor_offset: usize,
    ) -> SessionResult<ExecOutcome>;
    async fn copy_in_chunk(&mut self, ctx: &OpCtx, data: &[u8]) -> SessionResult<()>;
    async fn copy_in_finish(&mut self, ctx: &OpCtx) -> SessionResult<String>;
    fn copy_in_abort(&mut self, ctx: &OpCtx);
    async fn begin_txn(&mut self, ctx: &OpCtx) -> SessionResult<()>;
    async fn commit_txn(&mut self, ctx: &OpCtx) -> SessionResult<()>;
    async fn rollback_txn(&mut self, ctx: &OpCtx);
    /// The session layer refused a statement by its own rules (25001
    /// transaction-block guard, 25006 read-only) while a transaction was
    /// open: the ENGINE's transaction must enter the aborted state (25P02
    /// for every later statement until COMMIT-as-rollback/ROLLBACK), and
    /// its pending work is discarded. Idempotent.
    fn txn_aborted(&mut self, ctx: &OpCtx);
}

/// Usage metrics sink (L0 `cascade-telemetry`).
pub trait UsageSink: Send + Sync {
    fn on_connect(&self, db_id: DatabaseId);
    fn on_disconnect(&self, db_id: DatabaseId);
    fn on_query(&self, db_id: DatabaseId, elapsed: Duration);
}
