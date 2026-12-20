//! Live `psql` TCP smoke test against `cascade-session` + `cascade-pgwire` (SCRAM-SHA-256).

use std::{
    collections::HashMap,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    pin::Pin,
    process::Command,
    sync::{Arc, atomic::AtomicU32, atomic::AtomicU64},
    task::{Context, Poll},
    thread,
};

use cascade_pgwire::{
    CopyFormat, FieldDesc, FormatCode, ScramVerifier, StartupConfig,
    testutil::SeededRng,
};
use cascade_session::{
    AcceptAction, Acceptor, CancelRegistry, ConnectionPlacer, CoreId, CredentialSource,
    DatabaseId, ExecOutcome, NodeId, OpCtx, ParsedPlan, Placement, QueryService, RoleRecord,
    RoleSecret, Session, SessionConfig, SessionIntent, SessionResult, SessionRt,
};
use futures_lite::{AsyncRead, AsyncWrite, future::block_on};

/// Thin blocking-to-AsyncRead/AsyncWrite adapter for test-only `std::net::TcpStream`.
struct TestTcp(TcpStream);

impl AsyncRead for TestTcp {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(self.0.read(buf))
    }
}

impl AsyncWrite for TestTcp {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(self.0.write(buf))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.0.flush())
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
        Poll::Ready(Ok(()))
    }
}

struct TestPlacer;
impl ConnectionPlacer for TestPlacer {
    fn resolve_database(&self, name: &str) -> Option<DatabaseId> {
        (name == "app").then_some(DatabaseId(1))
    }
    fn place(&self, _db_id: DatabaseId, _intent: SessionIntent) -> Placement {
        Placement::Local(CoreId(0))
    }
}

struct TestCreds(HashMap<(DatabaseId, String), RoleRecord>);
impl CredentialSource for TestCreds {
    fn lookup_role(&self, db_id: DatabaseId, user: &str) -> Option<RoleRecord> {
        self.0.get(&(db_id, user.to_owned())).cloned()
    }
}

struct TestRt;
impl SessionRt for TestRt {
    fn core(&self) -> CoreId {
        CoreId(0)
    }
    fn now_ms(&self) -> u64 {
        0
    }
    fn should_yield(&self) -> bool {
        false
    }
    fn is_draining(&self) -> bool {
        false
    }
    fn is_reaped(&self) -> bool {
        false
    }
    fn record_phase(&self, _phase: &'static str) {}
}

struct ScriptedQuery;
impl QueryService for ScriptedQuery {
    fn schema_version(&self, _db_id: DatabaseId) -> u64 {
        1
    }
    fn parse(
        &mut self,
        _ctx: &OpCtx,
        _sql: &str,
        _client_param_types: &[u32],
    ) -> SessionResult<ParsedPlan> {
        Ok(ParsedPlan {
            param_types: vec![],
            fields: vec![],
            schema_version: 1,
            is_write: false,
            is_non_transactional: false,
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
        if s.eq_ignore_ascii_case("SELECT greeting") {
            return Ok(ExecOutcome::Rows {
                fields: vec![FieldDesc {
                    name: "greeting".into(),
                    table_oid: 0,
                    column_attnum: 0,
                    type_oid: 25,
                    type_size: -1,
                    type_mod: -1,
                    format: FormatCode::Text,
                }],
                rows: vec![vec![Some(b"hello from cascade-pgwire".to_vec())]],
                suspended: false,
                tag: "SELECT 1".into(),
            });
        }
        if s.to_ascii_uppercase().starts_with("COPY") {
            return Ok(ExecOutcome::CopyOut {
                format: CopyFormat::Text,
                column_formats: vec![FormatCode::Text, FormatCode::Text],
                chunks: vec![b"1\ta\n".to_vec(), b"2\tb\n".to_vec()],
                tag: "COPY 2".into(),
            });
        }
        Ok(ExecOutcome::Command("OK".into()))
    }
    async fn copy_in_chunk(&mut self, _ctx: &OpCtx, _data: &[u8]) -> SessionResult<()> {
        Ok(())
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
    async fn rollback_txn(&mut self, _ctx: &OpCtx) {}
    fn txn_aborted(&mut self, _ctx: &OpCtx) {}
}

#[test]
fn real_psql_connects_with_scram_and_runs_queries_and_copy() {
    // Skip gracefully if psql is not installed on the host.
    if Command::new("psql").arg("--version").output().is_err() {
        eprintln!("skipping psql smoke test: psql not found");
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (tcp, peer) = listener.accept().unwrap();
        let mut rng = SeededRng::new(2026);
        let live = Arc::new(AtomicU32::new(0));
        let inflight = Arc::new(AtomicU64::new(0));
        let cfg = SessionConfig::default();
        let acceptor = Acceptor::new(cfg.clone(), StartupConfig::default(), live);

        let mut roles = HashMap::new();
        roles.insert(
            (DatabaseId(1), "alice".into()),
            RoleRecord {
                secret: RoleSecret::Scram(ScramVerifier::from_password(
                    "s3cret",
                    b"0123456789abcdef",
                    4096,
                )),
                is_superuser: false,
                is_monitor: false,
                server_version: "18.1".into(),
            },
        );
        let creds = TestCreds(roles);
        let cancel_reg = CancelRegistry::new(NodeId(1));

        block_on(async {
            let AcceptAction::HandOff {
                core,
                payload,
                conn_guard: _guard,
                session_meter: _session_meter,
            } = acceptor
                .accept_one(TestTcp(tcp), peer, false, &TestPlacer, &mut rng)
                .await
                .unwrap()
            else {
                panic!("expected HandOff");
            };
            let _ = _guard;

            let (cancel_key, _flag, _cguard) =
                cancel_reg.register(core, payload.startup.version, &mut rng);
            let mut sess = Session::authenticate_and_start(
                payload,
                cfg,
                inflight,
                &creds,
                cancel_key,
                &mut rng,
                1,
            )
            .await
            .unwrap()
            .expect("SCRAM auth must succeed");

            let mut qs = ScriptedQuery;
            sess.run(&mut qs, &TestRt, None).await.unwrap();
        });
    });

    let out = Command::new("psql")
        .env("PGPASSWORD", "s3cret")
        .args([
            "-h",
            "127.0.0.1",
            "-p",
            &addr.port().to_string(),
            "-U",
            "alice",
            "-d",
            "app",
            "-X",
            "-q",
            "-t",
            "-A",
            "-c",
            "SELECT 1",
            "-c",
            "SELECT greeting",
            "-c",
            "COPY t TO STDOUT",
        ])
        .output()
        .expect("failed to spawn psql");

    server.join().unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "psql failed: status={:?}, stderr={stderr}",
        out.status
    );
    assert_eq!(stdout, "1\nhello from cascade-pgwire\n1\ta\n2\tb\n");
}
