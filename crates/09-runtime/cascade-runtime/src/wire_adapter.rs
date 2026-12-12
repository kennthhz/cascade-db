//! Step 2a adapters bridging `cascade-session` (`08-wire`) boundary contracts
//! to `cascade-runtime`'s existing Tier C catalog, auth policy, and drain/reaper hooks.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use cascade_pgwire::{ErrorFields, FieldDesc, FormatCode, ScramVerifier};
use cascade_session::{
    ConnectionPlacer, CoreId, CredentialSource, DatabaseId, ExecOutcome, OpCtx, ParsedPlan,
    Placement, QueryService, RoleRecord, RoleSecret, SessionIntent, SessionResult, SessionRt,
};

use crate::{pg::AuthPolicy, tierc::Catalog};

/// Bridges `cascade-runtime`'s `AuthPolicy` to `cascade_session::CredentialSource`.
pub struct RuntimeCredAdapter {
    roles: HashMap<String, RoleRecord>,
}

impl RuntimeCredAdapter {
    pub fn from_auth_policy(policy: &AuthPolicy, server_version: impl Into<String>) -> Self {
        let ver = server_version.into();
        let mut roles = HashMap::new();
        if let AuthPolicy::ScramSha256(users) = policy {
            for u in users.values() {
                let verifier = ScramVerifier {
                    iterations: u.verifier.iters,
                    salt: u.verifier.salt.clone(),
                    stored_key: u.verifier.stored_key,
                    server_key: u.verifier.server_key,
                };
                roles.insert(
                    u.name.clone(),
                    RoleRecord {
                        secret: RoleSecret::Scram(verifier),
                        is_superuser: true,
                        is_monitor: true,
                        server_version: ver.clone(),
                    },
                );
            }
        }
        Self { roles }
    }
}

impl CredentialSource for RuntimeCredAdapter {
    fn lookup_role(&self, _db_id: DatabaseId, user: &str) -> Option<RoleRecord> {
        self.roles.get(user).cloned()
    }
}

/// Bridges `cascade-runtime`'s Tier C `Catalog` to `cascade_session::ConnectionPlacer`.
pub struct RuntimePlacerAdapter {
    catalog: Arc<Catalog>,
    default_core: CoreId,
}

impl RuntimePlacerAdapter {
    pub fn new(catalog: Arc<Catalog>, default_core: CoreId) -> Self {
        Self {
            catalog,
            default_core,
        }
    }
}

impl ConnectionPlacer for RuntimePlacerAdapter {
    fn resolve_database(&self, name: &str) -> Option<DatabaseId> {
        let snap = self.catalog.load();
        if snap.is_none() {
            // Boot gate: let `place()` return `Placement::NotReady` (57P03).
            return Some(DatabaseId(0));
        }
        // Deterministic hash of database name -> DatabaseId for single-box routing.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in name.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        Some(DatabaseId(h))
    }

    fn place(&self, _db_id: DatabaseId, _intent: SessionIntent) -> Placement {
        if self.catalog.load().is_none() {
            return Placement::NotReady;
        }
        Placement::Local(self.default_core)
    }
}

/// Bridges `cascade-runtime`'s drain flag, reaper flag, and monotonic clock to `SessionRt`.
pub struct RuntimeRtAdapter {
    core: CoreId,
    boot: Instant,
    draining: Arc<AtomicBool>,
    reaped: Arc<AtomicBool>,
}

impl RuntimeRtAdapter {
    pub fn new(core: CoreId, draining: Arc<AtomicBool>, reaped: Arc<AtomicBool>) -> Self {
        Self {
            core,
            boot: Instant::now(),
            draining,
            reaped,
        }
    }
}

impl SessionRt for RuntimeRtAdapter {
    fn core(&self) -> CoreId {
        self.core
    }

    fn now_ms(&self) -> u64 {
        self.boot.elapsed().as_millis() as u64
    }

    fn should_yield(&self) -> bool {
        false
    }

    fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    fn is_reaped(&self) -> bool {
        self.reaped.load(Ordering::Acquire)
    }

    fn record_phase(&self, _phase: &'static str) {}
}

/// Minimal `QueryService` adapter over `cascade-runtime`'s debug SQL parser (`crate::sql`).
#[derive(Default)]
pub struct RuntimeDebugQueryAdapter {
    rows: Vec<(i32, String)>,
}

impl QueryService for RuntimeDebugQueryAdapter {
    fn schema_version(&self, _db_id: DatabaseId) -> u64 {
        1
    }

    fn parse(
        &mut self,
        _ctx: &OpCtx,
        sql: &str,
        client_param_types: &[u32],
    ) -> SessionResult<ParsedPlan> {
        let upper = sql.trim().to_ascii_uppercase();
        Ok(ParsedPlan {
            param_types: client_param_types.to_vec(),
            fields: vec![],
            schema_version: 1,
            is_write: upper.starts_with("INSERT")
                || upper.starts_with("UPDATE")
                || upper.starts_with("DELETE"),
            is_non_transactional: upper.starts_with("CREATE DATABASE")
                || upper.starts_with("DROP DATABASE"),
            is_copy_in: None,
            is_copy_out: None,
        })
    }

    fn execute(
        &mut self,
        _ctx: &OpCtx,
        sql: &str,
        _params: &[Option<Vec<u8>>],
        _result_formats: &[FormatCode],
        _max_rows: u32,
        _cursor_offset: usize,
    ) -> SessionResult<ExecOutcome> {
        let s = sql.trim();
        if s.eq_ignore_ascii_case("SELECT 1") {
            return Ok(ExecOutcome::Rows {
                fields: vec![FieldDesc {
                    name: "?column?".into(),
                    table_oid: 0,
                    column_attnum: 0,
                    type_oid: 23,
                    type_size: 4,
                    type_mod: -1,
                    format: FormatCode::Text,
                }],
                rows: vec![vec![Some(b"1".to_vec())]],
                suspended: false,
                tag: "SELECT 1".into(),
            });
        }
        Err(Box::new(ErrorFields::error(
            "0A000",
            format!("debug adapter does not yet execute: {s}"),
        )))
    }

    fn copy_in_chunk(&mut self, _ctx: &OpCtx, _data: &[u8]) -> SessionResult<()> {
        Ok(())
    }

    fn copy_in_finish(&mut self, _ctx: &OpCtx) -> SessionResult<String> {
        Ok(format!("COPY {}", self.rows.len()))
    }

    fn copy_in_abort(&mut self, _ctx: &OpCtx) {}

    fn begin_txn(&mut self, _ctx: &OpCtx) -> SessionResult<()> {
        Ok(())
    }

    fn commit_txn(&mut self, _ctx: &OpCtx) -> SessionResult<()> {
        Ok(())
    }

    fn rollback_txn(&mut self, _ctx: &OpCtx) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placer_adapter_respects_empty_catalog_boot_gate() {
        let cat = Arc::new(Catalog::empty());
        let placer = RuntimePlacerAdapter::new(cat, CoreId(0));
        let db = placer.resolve_database("app").unwrap();
        assert_eq!(placer.place(db, SessionIntent::ReadWrite), Placement::NotReady);
    }

    #[test]
    fn rt_adapter_reflects_drain_and_reap_flags() {
        let draining = Arc::new(AtomicBool::new(false));
        let reaped = Arc::new(AtomicBool::new(false));
        let rt = RuntimeRtAdapter::new(CoreId(1), draining.clone(), reaped.clone());
        assert_eq!(rt.core(), CoreId(1));
        assert!(!rt.is_draining());
        assert!(!rt.is_reaped());

        draining.store(true, Ordering::Release);
        reaped.store(true, Ordering::Release);
        assert!(rt.is_draining());
        assert!(rt.is_reaped());
    }
}
