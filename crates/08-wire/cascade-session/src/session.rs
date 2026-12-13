//! Per-core `!Send` PostgreSQL session loop (FR-1.4, FR-1.7, FR-2.5, FR-5.2–5.7).
//!
//! The session owns the WIRE half only: transaction-control semantics
//! (`BEGIN`/`COMMIT`/`ROLLBACK`, `25P01`/`25001`/`25P02`) live in the engine
//! behind [`QueryService`], which reports [`ExecOutcome::Txn`] results the
//! session mirrors for `ReadyForQuery`, portal lifetimes, and the GUC stack.

use std::{
    future::Future,
    marker::PhantomData,
    pin::pin,
    rc::Rc,
    sync::{Arc, atomic::AtomicU64},
    task::{Poll, Waker},
};

use cascade_pgwire::{
    AuthRequest, BackendMsg, CancelKey, ErrorFields, FrontendMsg, Md5Auth, PgConnection, PgStream,
    ProtocolVersion, ScramServer, TxnStatus, WireError, WireRng, sqlstate,
};
use futures_lite::{AsyncRead, AsyncWrite};

use crate::{
    config::{HandoffPayload, InFlightGuard, SessionConfig},
    contracts::{CredentialSource, QueryService, RoleSecret, SessionRt},
    protocol::{extended::ExtendedState, simple::handle_simple_query},
    state::SessionState,
};

/// The reaper's view of one live session (dependency-inverted: the runtime
/// adapter implements this over its ring-local registry; this crate never
/// names the runtime). One `id` per session, registered before the first
/// read and unregistered by the caller when `run` returns.
pub trait ReapWatch {
    /// Condemned — the session must close with no further protocol output.
    fn is_dropped(&self, id: u64) -> bool;
    /// The session is parked in its message read (the ONLY reap-eligible state).
    fn set_waiting(&self, id: u64, waiting: bool);
    /// Stores the parked poll's waker — the reaper's wake must land on it.
    fn store_waker(&self, id: u64, waker: &Waker);
    /// Marks the statement window (the stall rule keys on it).
    fn set_in_flight(&self, id: u64, in_flight: bool);
    /// Statement completed — the idle clock resets here.
    fn touch(&self, id: u64);
}

/// One message read, interruptible by the reaper. While parked, the session
/// marks itself `waiting` in its registry entry; a condemnation during the
/// wait returns `Ok(None)` — indistinguishable from EOF at this layer, so
/// the session exits through the ordinary cleanup path. The waker is
/// re-stored on every poll. `reap == None` (reaping disabled) is the plain
/// read, zero overhead.
async fn reap_read<S: AsyncRead + AsyncWrite + Unpin>(
    reap: Option<(&dyn ReapWatch, u64)>,
    conn: &mut PgConnection<S>,
) -> Result<Option<FrontendMsg>, WireError> {
    let Some((watch, id)) = reap else {
        return conn.read_msg().await;
    };
    watch.set_waiting(id, true);
    let mut inner = pin!(conn.read_msg());
    let res = std::future::poll_fn(|cx| {
        if watch.is_dropped(id) {
            return Poll::Ready(Ok(None));
        }
        watch.store_waker(id, cx.waker());
        Future::poll(inner.as_mut(), cx)
    })
    .await;
    watch.set_waiting(id, false);
    res
}

/// One await-able window, interruptible by the reaper — [`reap_read`]
/// generalized to the STATEMENT window (the stall rule's rescue path: a
/// statement wedged past `stall_reap_ms` on a lost io_uring completion is
/// condemned even though it is not parked in its read). Returns `None` when
/// condemned: the caller closes with no further protocol output and the
/// ordinary cleanup runs.
async fn rescoped<F: std::future::Future>(
    reap: Option<(&dyn ReapWatch, u64)>,
    body: F,
) -> Option<F::Output> {
    let Some((watch, id)) = reap else {
        return Some(body.await);
    };
    let mut inner = pin!(body);
    std::future::poll_fn(|cx| {
        if watch.is_dropped(id) {
            return Poll::Ready(None);
        }
        watch.store_waker(id, cx.waker());
        Future::poll(inner.as_mut(), cx).map(Some)
    })
    .await
}

/// `!Send` per-core session owning one client connection for its entire lifetime.
pub struct Session<S> {
    conn: PgConnection<S>,
    state: SessionState,
    extended: ExtendedState,
    cfg: SessionConfig,
    inflight: Arc<AtomicU64>,
    _not_send: PhantomData<Rc<()>>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Session<S> {
    /// Adopts a `HandoffPayload` on the home worker core, runs authentication,
    /// checks `superuser_reserved_connections` against `conn_total` (the live
    /// admitted-connection count INCLUDING this one), emits initial
    /// `ParameterStatus` + `BackendKeyData` + `ReadyForQuery`, and returns the
    /// ready `Session`. `Ok(None)` means the connection was refused (FATAL
    /// sent and closed): unknown user or over the reserved-slot line.
    #[allow(clippy::too_many_arguments)]
    pub async fn authenticate_and_start<C>(
        payload: HandoffPayload<S>,
        cfg: SessionConfig,
        inflight: Arc<AtomicU64>,
        creds: &C,
        cancel_key: CancelKey,
        rng: &mut dyn WireRng,
        conn_total: u32,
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
            // Unknown user -> dummy SCRAM + 28P01 (mock exchange: the flow
            // must not reveal that the role does not exist).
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

        // Run real authentication (SCRAM-SHA-256/-PLUS, MD5, or trust).
        let auth_res = match &role.secret {
            RoleSecret::Scram(verifier) => {
                run_scram_auth(&mut conn, verifier.clone(), payload.channel_binding, rng).await
            }
            RoleSecret::Md5(stored) => run_md5_auth(&mut conn, stored, rng).await,
            RoleSecret::Trust => Ok(()),
        };
        if let Err(e) = auth_res {
            conn.send_fatal_and_close(&e.to_fatal_fields()).await?;
            return Ok(None);
        }

        // Post-auth superuser_reserved_connections check (FR-5.1 / FR-5.2):
        // only superusers may land in the reserved band.
        let normal_cap = cfg
            .max_connections
            .saturating_sub(cfg.superuser_reserved_connections);
        if conn_total > normal_cap && !role.is_superuser {
            conn.send_fatal_and_close(&ErrorFields::fatal(
                sqlstate::TOO_MANY_CONNECTIONS,
                "remaining connection slots are reserved for roles with the SUPERUSER attribute",
            ))
            .await?;
            return Ok(None);
        }

        // AuthenticationOk -> NegotiateProtocolVersion (if needed) ->
        // ParameterStatus -> BackendKeyData -> ReadyForQuery('I').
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
            inflight,
            _not_send: PhantomData,
        }))
    }

    pub fn state(&self) -> &SessionState {
        &self.state
    }

    /// Runs the session message loop until `Terminate`, EOF, drain, reaper
    /// condemnation, or cancel. `reap` carries the caller-registered watch +
    /// session id (reaping disabled when `None`). On return the caller owns
    /// cleanup of its own bookkeeping (reaper entry, connection gauge); the
    /// session's own cleanup — a mid-transaction abort through
    /// `QueryService::rollback_txn` — runs here (FR-15).
    pub async fn run<Q: QueryService>(
        &mut self,
        query: &mut Q,
        rt: &dyn SessionRt,
        reap: Option<(&dyn ReapWatch, u64)>,
    ) -> Result<(), WireError> {
        let mut last_activity_ms = rt.now_ms();
        loop {
            // A cancel (composed into `is_reaped` by the adapter) closes the
            // session silently between statements. Draining is NOT checked
            // here: a draining session must stay alive to refuse its NEXT
            // statement with a wire 57P01 (§10.2 step 2b), which `process`
            // sends per message.
            if rt.is_reaped() {
                return Ok(());
            }
            if let Some(idle_limit) = self.cfg.idle_session_timeout {
                if rt.now_ms().saturating_sub(last_activity_ms) >= idle_limit.as_millis() as u64 {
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

            // The read (reaper-interruptible), then the statement window
            // (reaper-interruptible via `rescoped`), mirroring the runtime
            // session loop's structure one-for-one.
            let msg = match reap_read(reap, &mut self.conn).await {
                Ok(m) => m,
                Err(WireError::UnexpectedEof) => return Ok(()),
                Err(e) => {
                    // Framing violation: answer 08P01, then close — the
                    // stream can no longer be trusted.
                    let _ = self.conn.send_fatal_and_close(&e.to_fatal_fields()).await;
                    return Ok(());
                }
            };

            let close = rescoped(reap, self.process(msg, query, rt, reap)).await;
            // `None` is the stall abort: close with no further protocol
            // output (the wedged op may itself have been a response write).
            if close != Some(false) {
                break;
            }
            last_activity_ms = rt.now_ms();
        }
        // FR-15 cleanup: a mid-txn exit (disconnect, Terminate, drain,
        // reaper, cancel) aborts. The engine's rollback is the single
        // place the abandoned transaction is accounted.
        if self.state.txn_status != TxnStatus::Idle {
            query.rollback_txn(&self.state.ctx).await;
            self.state.txn_status = TxnStatus::Idle;
        }
        Ok(())
    }

    /// Processes one message inside the reaper-rescoped statement window.
    /// Returns `true` to close the connection. The drain refusal (57P01)
    /// precedes the in-flight increment, so a refused statement never
    /// counts as work (the §10.2 2c guarantee's flip side).
    async fn process<Q: QueryService>(
        &mut self,
        msg: Option<FrontendMsg>,
        query: &mut Q,
        rt: &dyn SessionRt,
        reap: Option<(&dyn ReapWatch, u64)>,
    ) -> bool {
        let Some(msg) = msg else {
            // EOF — or the reaper condemned the connection while it waited
            // for the client; indistinguishable here, both close.
            return true;
        };
        // §10.2 step 2b: draining refuses the NEXT statement — anything
        // already read before the flag was set still ran. The rollback of
        // an open transaction happens in `run`'s cleanup, not here.
        if rt.is_draining() {
            let _ = self
                .conn
                .send_fatal_and_close(&ErrorFields::fatal(
                    sqlstate::ADMIN_SHUTDOWN,
                    "terminating connection: the server is shutting down",
                ))
                .await;
            return true;
        }
        // The drain's wait counts this statement as in-flight until its
        // response went out (§10.2 step 2c); the guard balances the
        // increment on EVERY exit, unwinding included.
        let _inflight = InFlightGuard::enter(self.inflight.clone());
        // §10.2 2b's race window: the flag may have flipped between the
        // check above and this increment. Re-check with the statement
        // counted — the drain wait can then never declare victory over a
        // statement it never saw, and the slipped statement is refused,
        // not executed.
        if rt.is_draining() {
            let _ = self
                .conn
                .send_fatal_and_close(&ErrorFields::fatal(
                    sqlstate::ADMIN_SHUTDOWN,
                    "terminating connection: the server is shutting down",
                ))
                .await;
            return true;
        }
        self.state.ctx.deadline_ms = self
            .cfg
            .statement_timeout
            .map(|d| rt.now_ms().saturating_add(d.as_millis() as u64));
        // The stall rule's clock starts here; every other exit path leaves
        // the entry to the caller's unregister.
        if let Some((watch, id)) = reap {
            watch.set_in_flight(id, true);
        }

        let close = self.dispatch(msg, query, rt).await.unwrap_or(true);
        if !close {
            // The statement just COMPLETED — its response is out. The
            // reaper's idle clock resets here, never at statement start.
            if let Some((watch, id)) = reap {
                watch.set_in_flight(id, false);
                watch.touch(id);
            }
        }
        close
    }

    async fn dispatch<Q: QueryService>(
        &mut self,
        msg: FrontendMsg,
        query: &mut Q,
        rt: &dyn SessionRt,
    ) -> Result<bool, WireError> {
        match msg {
            FrontendMsg::Terminate => Ok(true),
            FrontendMsg::Query(sql) => {
                handle_simple_query(&mut self.conn, &mut self.state, query, rt, &sql).await?;
                self.conn.shrink_idle_buffers();
                Ok(false)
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
                Ok(false)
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
                Ok(false)
            }
            FrontendMsg::Describe { target, name } => {
                self.extended
                    .handle_describe(&mut self.conn, &self.state, target, &name)?;
                Ok(false)
            }
            FrontendMsg::Execute { portal, max_rows } => {
                self.extended
                    .handle_execute(&mut self.conn, &mut self.state, query, rt, &portal, max_rows)
                    .await?;
                Ok(false)
            }
            FrontendMsg::Close { target, name } => {
                self.extended
                    .handle_close(&mut self.conn, &mut self.state, target, &name)?;
                Ok(false)
            }
            FrontendMsg::Flush => {
                self.extended.handle_flush(&mut self.conn).await?;
                Ok(false)
            }
            FrontendMsg::Sync => {
                self.extended
                    .handle_sync(&mut self.conn, &mut self.state, query)
                    .await?;
                self.conn.shrink_idle_buffers();
                Ok(false)
            }
            FrontendMsg::CopyData(_) | FrontendMsg::CopyDone | FrontendMsg::CopyFail(_) => {
                // Outside an active COPY IN, these are protocol violations.
                self.conn
                    .send_fatal_and_close(&ErrorFields::fatal(
                        sqlstate::PROTOCOL_VIOLATION,
                        "unexpected COPY message outside COPY IN",
                    ))
                    .await?;
                Ok(true)
            }
            FrontendMsg::PasswordOrSasl(_) => {
                self.conn
                    .send_fatal_and_close(&ErrorFields::fatal(
                        sqlstate::PROTOCOL_VIOLATION,
                        "unexpected authentication message after startup",
                    ))
                    .await?;
                Ok(true)
            }
            _ => {
                self.conn
                    .send_fatal_and_close(&ErrorFields::fatal(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "unsupported frontend message",
                    ))
                    .await?;
                Ok(true)
            }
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
            let live = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let acc = Acceptor::new(SessionConfig::default(), StartupConfig::default(), live);
            let peer: std::net::SocketAddr = "127.0.0.1:54321".parse().unwrap();

            // Unknown DB with hide_unknown_database=false -> 3D000
            let placer = FakePlacer {
                dbs: HashMap::new(),
                placement: Placement::Local(CoreId(0)),
            };
            let s = FaultyStream::new(
                startup_pkt(PROTOCOL_3_0, b"user\0a\0database\0nope\0\0"),
                FaultMode::None,
            );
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
            let s = FaultyStream::new(
                startup_pkt(PROTOCOL_3_0, b"user\0a\0database\0app\0\0"),
                FaultMode::None,
            );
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
            let inflight = Arc::new(AtomicU64::new(0));

            // Simple + extended query directly on Session with FakeQueryService
            let cfg = SessionConfig::default();
            let mut wire_in = Vec::new();
            // Simple: empty query, then BEGIN; CREATE DATABASE (25001 inside txn);
            // SELECT (25P02 in FailedTxn); DISCARD ALL (25001 in txn, PG-faithful);
            // ROLLBACK; then extended Parse+Bind+Describe+Execute,
            // Close-nonexistent, Flush, Sync, Terminate
            wire_in.extend(msg_frame(b'Q', b"   \0"));
            wire_in.extend(msg_frame(b'Q', b"BEGIN\0"));
            wire_in.extend(msg_frame(b'Q', b"CREATE DATABASE x\0")); // 25001 inside txn -> FailedTxn
            wire_in.extend(msg_frame(b'Q', b"SELECT 1\0")); // 25P02 in FailedTxn
            wire_in.extend(msg_frame(b'Q', b"DISCARD ALL\0")); // 25001 in txn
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
                inflight,
                _not_send: PhantomData,
            };

            let mut qs = FakeQueryService::default();
            let rt = FakeRt::default();
            sess.run(&mut qs, &rt, None).await.unwrap();
            assert_eq!(qs.rollbacks, 1);
            assert!(rt.phases.lock().unwrap().contains(&"serialize"));
        });
    }
}
