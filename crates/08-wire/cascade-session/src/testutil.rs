//! Session test fakes (`FakeQueryService`, `FakeCredentialSource`, `FakePlacer`, `FakeRt`).

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use cascade_pgwire::{CopyFormat, ErrorFields, FieldDesc, FormatCode};

use crate::contracts::{
    ConnectionPlacer, CoreId, CredentialSource, DatabaseId, ExecOutcome, OpCtx, ParsedPlan,
    Placement, QueryService, RoleRecord, SessionIntent, SessionResult, SessionRt, UsageSink,
};

pub type FakeRowSet = (Vec<FieldDesc>, Vec<Vec<Option<Vec<u8>>>>);

#[derive(Default)]
pub struct FakeQueryService {
    pub schema_ver: u64,
    pub rows_by_sql: HashMap<String, FakeRowSet>,
    pub fail_on_sql: HashMap<String, ErrorFields>,
    pub copy_in_chunks: Vec<Vec<u8>>,
    pub fail_copy_in_after: Option<usize>,
    pub rollbacks: usize,
    pub commits: usize,
}

impl QueryService for FakeQueryService {
    fn schema_version(&self, _db_id: DatabaseId) -> u64 {
        self.schema_ver
    }

    fn parse(
        &mut self,
        _ctx: &OpCtx,
        sql: &str,
        client_param_types: &[u32],
    ) -> SessionResult<ParsedPlan> {
        if let Some(err) = self.fail_on_sql.get(sql) {
            return Err(Box::new(err.clone()));
        }
        let upper = sql.trim().to_ascii_uppercase();
        let is_write = upper.starts_with("INSERT")
            || upper.starts_with("UPDATE")
            || upper.starts_with("DELETE");
        let is_non_transactional = upper.starts_with("CREATE DATABASE")
            || upper.starts_with("DROP DATABASE");
        let fields = self
            .rows_by_sql
            .get(sql)
            .map(|(f, _)| f.clone())
            .unwrap_or_default();
        Ok(ParsedPlan {
            param_types: client_param_types.to_vec(),
            fields,
            schema_version: self.schema_ver,
            is_write,
            is_non_transactional,
            is_copy_in: if upper.starts_with("COPY") && upper.contains("FROM STDIN") {
                Some((CopyFormat::Text, vec![FormatCode::Text]))
            } else {
                None
            },
            is_copy_out: if upper.starts_with("COPY") && upper.contains("TO STDOUT") {
                Some((CopyFormat::Text, vec![FormatCode::Text]))
            } else {
                None
            },
        })
    }

    fn execute(
        &mut self,
        _ctx: &OpCtx,
        sql: &str,
        _params: &[Option<Vec<u8>>],
        _result_formats: &[FormatCode],
        max_rows: u32,
        cursor_offset: usize,
    ) -> SessionResult<ExecOutcome> {
        if let Some(err) = self.fail_on_sql.get(sql) {
            return Err(Box::new(err.clone()));
        }
        let upper = sql.trim().to_ascii_uppercase();
        if upper.starts_with("COPY") && upper.contains("FROM STDIN") {
            return Ok(ExecOutcome::CopyIn {
                format: CopyFormat::Text,
                column_formats: vec![FormatCode::Text],
            });
        }
        if upper.starts_with("COPY") && upper.contains("TO STDOUT") {
            return Ok(ExecOutcome::CopyOut {
                format: CopyFormat::Text,
                column_formats: vec![FormatCode::Text],
                chunks: vec![b"1\ta\n".to_vec(), b"2\tb\n".to_vec()],
                tag: "COPY 2".into(),
            });
        }
        if let Some((fields, all_rows)) = self.rows_by_sql.get(sql) {
            let remaining = all_rows.len().saturating_sub(cursor_offset);
            let take = if max_rows == 0 {
                remaining
            } else {
                (max_rows as usize).min(remaining)
            };
            let slice = all_rows[cursor_offset..cursor_offset + take].to_vec();
            let suspended = cursor_offset + take < all_rows.len();
            let tag = format!("SELECT {}", slice.len());
            return Ok(ExecOutcome::Rows {
                fields: fields.clone(),
                rows: slice,
                suspended,
                tag,
            });
        }
        if upper.starts_with("INSERT") {
            return Ok(ExecOutcome::Command("INSERT 0 1".into()));
        }
        Ok(ExecOutcome::Command("OK".into()))
    }

    fn copy_in_chunk(&mut self, _ctx: &OpCtx, data: &[u8]) -> SessionResult<()> {
        if let Some(limit) = self.fail_copy_in_after {
            if self.copy_in_chunks.len() >= limit {
                return Err(Box::new(ErrorFields::error(
                    "22P02",
                    "invalid input syntax in COPY",
                )));
            }
        }
        self.copy_in_chunks.push(data.to_vec());
        Ok(())
    }

    fn copy_in_finish(&mut self, _ctx: &OpCtx) -> SessionResult<String> {
        Ok(format!("COPY {}", self.copy_in_chunks.len()))
    }

    fn copy_in_abort(&mut self, _ctx: &OpCtx) {
        self.copy_in_chunks.clear();
    }

    fn begin_txn(&mut self, _ctx: &OpCtx) -> SessionResult<()> {
        Ok(())
    }

    fn commit_txn(&mut self, _ctx: &OpCtx) -> SessionResult<()> {
        self.commits += 1;
        Ok(())
    }

    fn rollback_txn(&mut self, _ctx: &OpCtx) {
        self.rollbacks += 1;
    }
}

#[derive(Default)]
pub struct FakeCredentialSource {
    pub roles: HashMap<(DatabaseId, String), RoleRecord>,
}

impl CredentialSource for FakeCredentialSource {
    fn lookup_role(&self, db_id: DatabaseId, user: &str) -> Option<RoleRecord> {
        self.roles.get(&(db_id, user.to_owned())).cloned()
    }
}

pub struct FakePlacer {
    pub dbs: HashMap<String, DatabaseId>,
    pub placement: Placement,
}

impl ConnectionPlacer for FakePlacer {
    fn resolve_database(&self, name: &str) -> Option<DatabaseId> {
        self.dbs.get(name).copied()
    }

    fn place(&self, _db_id: DatabaseId, _intent: SessionIntent) -> Placement {
        self.placement
    }
}

#[derive(Default)]
pub struct FakeRt {
    pub core: u16,
    pub now_ms: AtomicU64,
    pub should_yield: AtomicBool,
    pub draining: AtomicBool,
    pub reaped: AtomicBool,
    pub phases: Arc<Mutex<Vec<&'static str>>>,
}

impl SessionRt for FakeRt {
    fn core(&self) -> CoreId {
        CoreId(self.core)
    }

    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }

    fn should_yield(&self) -> bool {
        self.should_yield.load(Ordering::Acquire)
    }

    fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    fn is_reaped(&self) -> bool {
        self.reaped.load(Ordering::Acquire)
    }

    fn record_phase(&self, phase: &'static str) {
        self.phases.lock().unwrap().push(phase);
    }
}

#[derive(Default)]
pub struct FakeUsageSink {
    pub connects: AtomicU64,
    pub disconnects: AtomicU64,
    pub queries: AtomicU64,
}

impl UsageSink for FakeUsageSink {
    fn on_connect(&self, _db_id: DatabaseId) {
        self.connects.fetch_add(1, Ordering::Relaxed);
    }

    fn on_disconnect(&self, _db_id: DatabaseId) {
        self.disconnects.fetch_add(1, Ordering::Relaxed);
    }

    fn on_query(&self, _db_id: DatabaseId, _elapsed: Duration) {
        self.queries.fetch_add(1, Ordering::Relaxed);
    }
}
