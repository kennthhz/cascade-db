//! Narrow boundary contracts consumed by `cascade-session` (L0/L6/L7/L8).
//!
//! Kept trait-only so `cascade-session` never depends on concrete implementations
//! and can be tested in complete isolation with fakes.

use std::time::Duration;

use cascade_pgwire::{
    CopyFormat, ErrorFields, FieldDesc, FormatCode, ScramVerifier,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Local(CoreId),
    Proxy(NodeId),
    NotReady,
    NumaFull,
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
pub trait QueryService {
    fn schema_version(&self, db_id: DatabaseId) -> u64;
    fn parse(
        &mut self,
        ctx: &OpCtx,
        sql: &str,
        client_param_types: &[u32],
    ) -> SessionResult<ParsedPlan>;
    fn execute(
        &mut self,
        ctx: &OpCtx,
        sql: &str,
        params: &[Option<Vec<u8>>],
        result_formats: &[FormatCode],
        max_rows: u32,
        cursor_offset: usize,
    ) -> SessionResult<ExecOutcome>;
    fn copy_in_chunk(&mut self, ctx: &OpCtx, data: &[u8]) -> SessionResult<()>;
    fn copy_in_finish(&mut self, ctx: &OpCtx) -> SessionResult<String>;
    fn copy_in_abort(&mut self, ctx: &OpCtx);
    fn begin_txn(&mut self, ctx: &OpCtx) -> SessionResult<()>;
    fn commit_txn(&mut self, ctx: &OpCtx) -> SessionResult<()>;
    fn rollback_txn(&mut self, ctx: &OpCtx);
}

/// Usage metrics sink (L0 `cascade-telemetry`).
pub trait UsageSink: Send + Sync {
    fn on_connect(&self, db_id: DatabaseId);
    fn on_disconnect(&self, db_id: DatabaseId);
    fn on_query(&self, db_id: DatabaseId, elapsed: Duration);
}
