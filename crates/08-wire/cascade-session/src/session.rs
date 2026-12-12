//! Per-core `!Send` PostgreSQL session loop (FR-1.4, FR-1.7, FR-2.5, FR-5.2–5.7).

use std::{
    marker::PhantomData,
    rc::Rc,
    sync::{Arc, atomic::AtomicU32},
};

use cascade_pgwire::{
    AuthRequest, BackendMsg, CancelKey, ErrorFields, FrontendMsg, Md5Auth, PgConnection, PgStream,
    ProtocolVersion, ScramServer, TxnStatus, WireError, WireRng, sqlstate,
};
use futures_lite::{AsyncRead, AsyncWrite};

use crate::{
    config::{ConnGaugeGuard, HandoffPayload, InFlightGuard, SessionConfig},
    contracts::{CredentialSource, QueryService, RoleSecret, SessionRt},
    protocol::{extended::ExtendedState, simple::handle_simple_query},
    state::SessionState,
};

/// `!Send` per-core session owning one client connection for its entire lifetime.
pub struct Session<S> {
    conn: PgConnection<S>,
    state: SessionState,
    extended: ExtendedState,
    cfg: SessionConfig,
    _conn_guard: ConnGaugeGuard,
    inflight: Arc<AtomicU32>,
    _not_send: PhantomData<Rc<()>>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Session<S> {
    /// Adopts a `HandoffPayload` on the home worker core, runs authentication,
    /// checks `superuser_reserved_connections`, emits initial `ParameterStatus` +
    /// `BackendKeyData` + `ReadyForQuery`, and returns the ready `Session`.
    #[allow(clippy::too_many_arguments)]
    pub async fn authenticate_and_start<C>(
        payload: HandoffPayload<S>,
        cfg: SessionConfig,
        conn_guard: ConnGaugeGuard,
        inflight: Arc<AtomicU32>,
        creds: &C,
        cancel_key: CancelKey,
        rng: &mut dyn WireRng,
    ) -> Result<Option<Self>, WireError>
    where
        C: CredentialSource,
    {
        let stream = match payload.tls {
            Some(tls) => PgStream::from_tls(payload.io, tls, payload.channel_binding),
            None => PgStream::plain(payload.io),
        };
        let mut conn = PgConnection::new(stream, payload.leftover, cfg.frame_limits);

        let Some(role) = creds.lookup_role(payload.db_id, &payload.startup.user) else {
            // Unknown user -> dummy SCRAM + 28P01
            let mut scram = ScramServer::dummy(payload.channel_binding);
            conn.queue(&BackendMsg::Authentication(AuthRequest::Sasl(
                scram.advertised_mechanisms(),
            )))?;
            conn.flush().await?;
            if let Some(FrontendMsg::PasswordOrSasl(p)) = conn.read_msg().await? {
                if let Ok(sf) = scram.handle_client_first(&p, rng) {
                    conn.queue(&BackendMsg::Authentication(AuthRequest::SaslContinue(sf)))?;
                    conn.flush().await?;
                    let _ = conn.read_msg().await?;
                }
            }
            conn.send_fatal_and_close(&ErrorFields::fatal(
                sqlstate::INVALID_PASSWORD,
                "password authentication failed",
            ))
            .await?;
            return Ok(None);
        };

        // Run real authentication (SCRAM-SHA-256/-PLUS or MD5).
        let auth_res = match &role.secret {
            RoleSecret::Scram(verifier) => {
                run_scram_auth(&mut conn, verifier.clone(), payload.channel_binding, rng).await
            }
            RoleSecret::Md5(stored) => run_md5_auth(&mut conn, stored, rng).await,
        };
        if let Err(e) = auth_res {
            conn.send_fatal_and_close(&e.to_fatal_fields()).await?;
            return Ok(None);
        }

        // Post-auth superuser_reserved_connections check (FR-5.1 / FR-5.2).
        let normal_cap = cfg
            .max_connections
            .saturating_sub(cfg.superuser_reserved_connections);
        if conn_guard.current() > normal_cap && !role.is_superuser {
            conn.send_fatal_and_close(&ErrorFields::fatal(
                sqlstate::TOO_MANY_CONNECTIONS,
                "remaining connection slots are reserved for roles with the SUPERUSER attribute",
            ))
            .await?;
            return Ok(None);
        }

        // Emit AuthenticationOk -> NegotiateProtocolVersion (if needed) -> ParameterStatus ->
        // BackendKeyData -> ReadyForQuery('I').
        conn.queue(&BackendMsg::Authentication(AuthRequest::Ok))?;

        let needs_negotiate = (payload.startup.version == ProtocolVersion::V3_2
            && payload.startup.requested_minor > 2)
            || !payload.startup.unrecognized_pq_opts.is_empty();
        if needs_negotiate {
            conn.queue(&BackendMsg::NegotiateProtocolVersion {
                newest_minor: payload.startup.version.minor() as u32,
                unrecognized_options: payload.startup.unrecognized_pq_opts.clone(),
            })?;
        }

        let initial_params = [
            ("server_version", role.server_version.as_str()),
            ("server_encoding", "UTF8"),
            ("client_encoding", "UTF8"),
            ("DateStyle", "ISO, MDY"),
            ("TimeZone", "UTC"),
            ("integer_datetimes", "on"),
            ("standard_conforming_strings", "on"),
            ("is_superuser", if role.is_superuser { "on" } else { "off" }),
            (
                "default_transaction_read_only",
                if payload.read_only { "on" } else { "off" },
            ),
        ];
        for (name, value) in initial_params {
            conn.queue(&BackendMsg::ParameterStatus {
                name: name.into(),
                value: value.into(),
            })?;
        }
        conn.queue(&BackendMsg::BackendKeyData(cancel_key))?;
        conn.queue(&BackendMsg::ReadyForQuery(TxnStatus::Idle))?;
        conn.flush().await?;
        conn.shrink_idle_buffers();

        let state = SessionState::new(
            payload.db_id,
            payload.startup.user,
            payload.read_only,
            &payload.startup.params,
        );
        Ok(Some(Self {
            conn,
            state,
            extended: ExtendedState::new(),
            cfg,
            _conn_guard: conn_guard,
            inflight,
            _not_send: PhantomData,
        }))
    }

    pub fn state(&self) -> &SessionState {
        &self.state
    }

    /// Runs the session message loop until `Terminate`, EOF, drain, or reaper trigger.
    pub async fn run<Q: QueryService>(
        &mut self,
        query: &mut Q,
        rt: &dyn SessionRt,
    ) -> Result<(), WireError> {
        let mut last_activity_ms = rt.now_ms();

        loop {
            if rt.is_reaped() {
                if self.state.txn_status != TxnStatus::Idle {
                    query.rollback_txn(&self.state.ctx);
                }
                return Ok(());
            }
            if rt.is_draining() {
                if self.state.txn_status != TxnStatus::Idle {
                    query.rollback_txn(&self.state.ctx);
                }
                self.conn
                    .send_fatal_and_close(&ErrorFields::fatal(
                        sqlstate::ADMIN_SHUTDOWN,
                        "terminating connection due to administrator command",
                    ))
                    .await?;
                return Ok(());
            }

            if let Some(idle_limit) = self.cfg.idle_session_timeout {
                if rt.now_ms().saturating_sub(last_activity_ms) >= idle_limit.as_millis() as u64 {
                    if self.state.txn_status != TxnStatus::Idle {
                        query.rollback_txn(&self.state.ctx);
                    }
                    self.conn
                        .send_fatal_and_close(&ErrorFields::fatal(
                            "57P05",
                            "terminating connection due to idle-session timeout",
                        ))
                        .await?;
                    return Ok(());
                }
            }

            self.conn.flush_async_if_idle().await?;

            let Some(msg) = self.conn.read_msg().await? else {
                if self.state.txn_status != TxnStatus::Idle {
                    query.rollback_txn(&self.state.ctx);
                }
                return Ok(());
            };

            let _inflight_guard = InFlightGuard::enter(self.inflight.clone());
            self.state.ctx.deadline_ms = self
                .cfg
                .statement_timeout
                .map(|d| rt.now_ms().saturating_add(d.as_millis() as u64));

            match msg {
                FrontendMsg::Terminate => {
                    if self.state.txn_status != TxnStatus::Idle {
                        query.rollback_txn(&self.state.ctx);
                    }
                    return Ok(());
                }
                FrontendMsg::Query(sql) => {
                    handle_simple_query(&mut self.conn, &mut self.state, query, rt, &sql).await?;
                    self.conn.shrink_idle_buffers();
                }
                FrontendMsg::Parse {
                    statement,
                    query: sql,
                    param_types,
                } => {
                    self.extended.handle_parse(
                        &mut self.conn,
                        &mut self.state,
                        query,
                        statement,
                        sql,
                        param_types,
                    )?;
                }
                FrontendMsg::Bind {
                    portal,
                    statement,
                    param_formats,
                    params,
                    result_formats,
                } => {
                    self.extended.handle_bind(
                        &mut self.conn,
                        &mut self.state,
                        query,
                        portal,
                        statement,
                        param_formats,
                        params,
                        result_formats,
                    )?;
                }
                FrontendMsg::Describe { target, name } => {
                    self.extended
                        .handle_describe(&mut self.conn, &mut self.state, target, &name)?;
                }
                FrontendMsg::Execute { portal, max_rows } => {
                    self.extended
                        .handle_execute(&mut self.conn, &mut self.state, query, rt, &portal, max_rows)
                        .await?;
                }
                FrontendMsg::Close { target, name } => {
                    self.extended
                        .handle_close(&mut self.conn, &mut self.state, target, &name)?;
                }
                FrontendMsg::Flush => {
                    self.extended.handle_flush(&mut self.conn).await?;
                }
                FrontendMsg::Sync => {
                    self.extended
                        .handle_sync(&mut self.conn, &mut self.state, query)
                        .await?;
                    self.conn.shrink_idle_buffers();
                }
                FrontendMsg::CopyData(_) | FrontendMsg::CopyDone | FrontendMsg::CopyFail(_) => {
                    // Outside an active COPY IN, these are protocol violations.
                    self.conn
                        .send_fatal_and_close(&ErrorFields::fatal(
                            sqlstate::PROTOCOL_VIOLATION,
                            "unexpected COPY message outside COPY IN",
                        ))
                        .await?;
                    return Ok(());
                }
                FrontendMsg::PasswordOrSasl(_) => {
                    self.conn
                        .send_fatal_and_close(&ErrorFields::fatal(
                            sqlstate::PROTOCOL_VIOLATION,
                            "unexpected authentication message after startup",
                        ))
                        .await?;
                    return Ok(());
                }
                _ => {
                    self.conn
                        .send_fatal_and_close(&ErrorFields::fatal(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "unsupported frontend message",
                        ))
                        .await?;
                    return Ok(());
                }
            }
            last_activity_ms = rt.now_ms();
        }
    }

    pub fn into_stream(self) -> PgStream<S> {
        self.conn.into_inner()
    }
}

async fn run_scram_auth<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut PgConnection<S>,
    verifier: cascade_pgwire::ScramVerifier,
    channel_binding: Option<[u8; 32]>,
    rng: &mut dyn WireRng,
) -> Result<(), WireError> {
    let mut scram = ScramServer::new(verifier, channel_binding);
    conn.queue(&BackendMsg::Authentication(AuthRequest::Sasl(
        scram.advertised_mechanisms(),
    )))?;
    conn.flush().await?;

    let Some(FrontendMsg::PasswordOrSasl(p1)) = conn.read_msg().await? else {
        return Err(WireError::UnexpectedEof);
    };
    let sf = scram.handle_client_first(&p1, rng)?;
    conn.queue(&BackendMsg::Authentication(AuthRequest::SaslContinue(sf)))?;
    conn.flush().await?;

    let Some(FrontendMsg::PasswordOrSasl(p2)) = conn.read_msg().await? else {
        return Err(WireError::UnexpectedEof);
    };
    let server_final = scram.handle_client_final(&p2)?;
    conn.queue(&BackendMsg::Authentication(AuthRequest::SaslFinal(
        server_final,
    )))?;
    Ok(())
}

async fn run_md5_auth<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut PgConnection<S>,
    stored: &str,
    rng: &mut dyn WireRng,
) -> Result<(), WireError> {
    let md5 = Md5Auth::new(rng);
    conn.queue(&BackendMsg::Authentication(AuthRequest::Md5Password(
        md5.salt(),
    )))?;
    conn.flush().await?;
    let Some(FrontendMsg::PasswordOrSasl(p)) = conn.read_msg().await? else {
        return Err(WireError::UnexpectedEof);
    };
    md5.verify(&p, stored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        acceptor::{AcceptAction, Acceptor},
        contracts::{CoreId, DatabaseId, Placement},
        testutil::{FakePlacer, FakeQueryService, FakeRt},
    };
    use cascade_pgwire::{
        PROTOCOL_3_0, StartupConfig,
        testutil::{FaultMode, FaultyStream, SeededRng},
    };
    use futures_lite::future::block_on;
    use static_assertions::assert_not_impl_any;
    use std::collections::HashMap;

    assert_not_impl_any!(Session<FaultyStream>: Send, Sync);

    fn startup_pkt(code: u32, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(&code.to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn msg_frame(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(tag);
        out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn acceptor_enforces_boot_gate_hide_unknown_db_and_handoff() {
        block_on(async {
            let mut rng = SeededRng::new(1);
            let live = Arc::new(AtomicU32::new(0));
            let acc = Acceptor::new(SessionConfig::default(), StartupConfig::default(), live.clone());
            let peer: std::net::SocketAddr = "127.0.0.1:54321".parse().unwrap();

            // Unknown DB with hide_unknown_database=false -> 3D000
            let placer = FakePlacer {
                dbs: HashMap::new(),
                placement: Placement::Local(CoreId(0)),
            };
            let s = FaultyStream::new(startup_pkt(PROTOCOL_3_0, b"user\0a\0database\0nope\0\0"), FaultMode::None);
            assert!(matches!(
                acc.accept_one(s, peer, false, &placer, &mut rng).await.unwrap(),
                AcceptAction::Rejected
            ));

            // Boot gate NotReady -> 57P03
            let mut dbs = HashMap::new();
            dbs.insert("app".into(), DatabaseId(1));
            let placer_boot = FakePlacer {
                dbs: dbs.clone(),
                placement: Placement::NotReady,
            };
            let s = FaultyStream::new(startup_pkt(PROTOCOL_3_0, b"user\0a\0database\0app\0\0"), FaultMode::None);
            assert!(matches!(
                acc.accept_one(s, peer, false, &placer_boot, &mut rng).await.unwrap(),
                AcceptAction::Rejected
            ));

            // Happy local handoff with pipelined leftover bytes
            let placer_ok = FakePlacer {
                dbs,
                placement: Placement::Local(CoreId(2)),
            };
            let mut bytes = startup_pkt(PROTOCOL_3_0, b"user\0alice\0database\0app\0\0");
            bytes.extend(msg_frame(b'Q', b"SELECT 1\0"));
            let s = FaultyStream::new(bytes, FaultMode::None);
            match acc.accept_one(s, peer, false, &placer_ok, &mut rng).await.unwrap() {
                AcceptAction::HandOff { core, payload, .. } => {
                    assert_eq!(core, CoreId(2));
                    assert_eq!(payload.db_id, DatabaseId(1));
                    assert!(!payload.leftover.is_empty());
                }
                _ => panic!("expected HandOff"),
            }
        });
    }

    #[test]
    fn session_simple_and_extended_query_end_to_end() {
        block_on(async {
            let live = Arc::new(AtomicU32::new(0));
            let inflight = Arc::new(AtomicU32::new(0));

            // Test simple + extended query directly on Session with FakeQueryService
            let cfg = SessionConfig::default();
            let guard = ConnGaugeGuard::try_acquire(live, 10).unwrap();
            let mut wire_in = Vec::new();
            // Simple: empty query, then BEGIN; INSERT; ROLLBACK, then extended Parse+Bind+Describe+Execute+Sync, then Terminate
            wire_in.extend(msg_frame(b'Q', b"   \0"));
            wire_in.extend(msg_frame(b'Q', b"BEGIN\0"));
            wire_in.extend(msg_frame(b'Q', b"CREATE DATABASE x\0")); // 25001 inside txn -> FailedTxn
            wire_in.extend(msg_frame(b'Q', b"SELECT 1\0")); // 25P02 in FailedTxn
            wire_in.extend(msg_frame(b'Q', b"ROLLBACK\0"));
            wire_in.extend(msg_frame(b'P', b"s1\0SELECT 1\0\x00\x00"));
            wire_in.extend(msg_frame(b'B', b"p1\0s1\0\x00\x00\x00\x00\x00\x00"));
            wire_in.extend(msg_frame(b'D', b"Ss1\0"));
            wire_in.extend(msg_frame(b'D', b"Pp1\0"));
            wire_in.extend(msg_frame(b'E', b"p1\0\x00\x00\x00\x00"));
            wire_in.extend(msg_frame(b'C', b"Smissing\0")); // Close nonexistent -> CloseComplete
            wire_in.extend(msg_frame(b'H', &[])); // Flush
            wire_in.extend(msg_frame(b'S', &[])); // Sync
            wire_in.extend(msg_frame(b'X', &[])); // Terminate

            let stream = PgStream::plain(FaultyStream::new(wire_in, FaultMode::None));
            let conn = PgConnection::new(stream, Vec::new(), cfg.frame_limits);
            let state = SessionState::new(DatabaseId(1), "alice".into(), false, &[]);
            let mut sess = Session {
                conn,
                state,
                extended: ExtendedState::new(),
                cfg,
                _conn_guard: guard,
                inflight,
                _not_send: PhantomData,
            };

            let mut qs = FakeQueryService::default();
            let rt = FakeRt::default();
            sess.run(&mut qs, &rt).await.unwrap();
            assert_eq!(qs.rollbacks, 1);
            assert!(rt.phases.lock().unwrap().contains(&"serialize"));
        });
    }
}
