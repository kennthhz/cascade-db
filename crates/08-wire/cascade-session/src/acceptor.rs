//! Housekeeper acceptor: boot gate (`57P03`), `max_connections` (`53300`),
//! `max_concurrent_handshakes`, `hide_unknown_database`, and hand-off before auth.

use std::{
    net::SocketAddr,
    sync::{Arc, atomic::AtomicU32},
};

use cascade_pgwire::{
    AuthRequest, BackendMsg, CancelKey, ErrorFields, FrameLimits, FrontendMsg, PgConnection,
    PgStream, ScramServer, StartupConfig, StartupOutcome, WireError, WireRng, read_startup,
    sqlstate,
};
use futures_lite::{AsyncRead, AsyncWrite};

use crate::{
    config::{ConnGaugeGuard, HandoffPayload, SessionConfig},
    contracts::{ConnectionPlacer, CoreId, NodeId, Placement, SessionIntent},
};

/// Result of accepting and classifying an incoming client connection on the housekeeper.
pub enum AcceptAction<S> {
    /// Hand off to a local worker core before auth (`Rt::hand_off`).
    HandOff {
        core: CoreId,
        payload: HandoffPayload<S>,
        conn_guard: ConnGaugeGuard,
        /// The session-memory admission guard (memory FR-5.4, task T7.6):
        /// the receiver drops it at session teardown, releasing the
        /// reserved budget. `None` when the acceptor runs meter-free.
        session_meter: Option<cascade_memkit::meter::MemSessionGuard>,
    },
    /// Proxy whole session to the leader node (managed service only).
    Proxy {
        leader: NodeId,
        payload: HandoffPayload<S>,
        conn_guard: ConnGaugeGuard,
        /// As [`AcceptAction::HandOff::session_meter`].
        session_meter: Option<cascade_memkit::meter::MemSessionGuard>,
    },
    /// Out-of-band query cancellation request.
    Cancel(CancelKey),
    /// Connection was rejected (with a FATAL `ErrorResponse` already sent and closed).
    Rejected,
}

/// Stateless, `SO_REUSEPORT`-ready acceptor running on housekeeper core(s).
pub struct Acceptor {
    cfg: SessionConfig,
    startup_cfg: StartupConfig,
    live_conns: Arc<AtomicU32>,
    in_flight_handshakes: Arc<AtomicU32>,
    /// The session-memory admission meter (memory FR-5.4, task T7.6):
    /// `None` keeps the acceptor meter-free (every existing construction
    /// is unchanged); `Some` gates accepts on the ledger's session budget.
    session_meter: Option<Arc<cascade_memkit::meter::MemMeter>>,
}

impl Acceptor {
    pub fn new(
        cfg: SessionConfig,
        startup_cfg: StartupConfig,
        live_conns: Arc<AtomicU32>,
    ) -> Self {
        Self {
            cfg,
            startup_cfg,
            live_conns,
            in_flight_handshakes: Arc::new(AtomicU32::new(0)),
            session_meter: None,
        }
    }

    /// Attaches the session-memory admission meter (task T7.6): accepts
    /// reserve against the ledger's session budget and release on the
    /// guard's drop (the hand-off carries the guard to the session's
    /// teardown owner).
    pub fn with_session_meter(
        cfg: SessionConfig,
        startup_cfg: StartupConfig,
        live_conns: Arc<AtomicU32>,
        meter: Arc<cascade_memkit::meter::MemMeter>,
    ) -> Self {
        Self {
            cfg,
            startup_cfg,
            live_conns,
            in_flight_handshakes: Arc::new(AtomicU32::new(0)),
            session_meter: Some(meter),
        }
    }

    /// Runs the accept → startup → placement pipeline on `io`.
    pub async fn accept_one<S, P>(
        &self,
        io: S,
        peer: SocketAddr,
        read_only_listener: bool,
        placer: &P,
        rng: &mut dyn WireRng,
    ) -> Result<AcceptAction<S>, WireError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
        P: ConnectionPlacer,
    {
        // Bound concurrent handshakes on the housekeeper.
        let Some(_hs_guard) = ConnGaugeGuard::try_acquire(
            self.in_flight_handshakes.clone(),
            self.cfg.max_concurrent_handshakes,
        ) else {
            let mut conn = PgConnection::new(PgStream::plain(io), Vec::new(), self.cfg.frame_limits);
            conn.send_fatal_and_close(&ErrorFields::fatal(
                sqlstate::TOO_MANY_CONNECTIONS,
                "too many concurrent handshakes",
            ))
            .await?;
            return Ok(AcceptAction::Rejected);
        };

        let outcome = match read_startup(PgStream::plain(io), &self.startup_cfg).await {
            Ok(o) => o,
            Err(e) => return Err(e),
        };

        let (stream, msg, leftover) = match outcome {
            StartupOutcome::Cancel(key) => return Ok(AcceptAction::Cancel(key)),
            StartupOutcome::Startup {
                stream,
                msg,
                leftover,
            } => (stream, msg, leftover),
            _ => return Err(WireError::UnsupportedFeature("unknown startup outcome".into())),
        };

        // Enforce hard max_connections cap (superuser_reserved checked post-auth on home core).
        let Some(conn_guard) =
            ConnGaugeGuard::try_acquire(self.live_conns.clone(), self.cfg.max_connections)
        else {
            let mut conn = PgConnection::new(stream, leftover, self.cfg.frame_limits);
            conn.send_fatal_and_close(&ErrorFields::fatal(
                sqlstate::TOO_MANY_CONNECTIONS,
                "sorry, too many clients already",
            ))
            .await?;
            return Ok(AcceptAction::Rejected);
        };

        // Session-memory admission (memory FR-5.4, task T7.6): the meter's
        // budget is the ledger's; the guard rides the hand-off and releases
        // at session teardown. Refusal answers `53300` like the count gate.
        let session_meter = match &self.session_meter {
            Some(meter) => match cascade_memkit::meter::MemSessionGuard::try_acquire(Arc::clone(meter)) {
                Some(guard) => Some(guard),
                None => {
                    let mut conn = PgConnection::new(stream, leftover, self.cfg.frame_limits);
                    conn.send_fatal_and_close(&ErrorFields::fatal(
                        sqlstate::TOO_MANY_CONNECTIONS,
                        "sorry, too many clients already",
                    ))
                    .await?;
                    return Ok(AcceptAction::Rejected);
                }
            },
            None => None,
        };

        let Some(db_id) = placer.resolve_database(&msg.database) else {
            let mut conn = PgConnection::new(stream, leftover, self.cfg.frame_limits);
            if self.cfg.hide_unknown_database {
                run_dummy_scram(&mut conn, rng).await?;
                conn.send_fatal_and_close(&ErrorFields::fatal(
                    sqlstate::INVALID_PASSWORD,
                    "password authentication failed",
                ))
                .await?;
            } else {
                conn.send_fatal_and_close(&ErrorFields::fatal(
                    sqlstate::INVALID_CATALOG_NAME,
                    format!("database \"{}\" does not exist", msg.database),
                ))
                .await?;
            }
            return Ok(AcceptAction::Rejected);
        };

        let read_only = read_only_listener
            || msg.params.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("default_transaction_read_only")
                    && (v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true"))
            });
        let intent = if read_only {
            SessionIntent::ReadOnly
        } else {
            SessionIntent::ReadWrite
        };

        match placer.place(db_id, intent) {
            Placement::NotReady => {
                let mut conn = PgConnection::new(stream, leftover, self.cfg.frame_limits);
                conn.send_fatal_and_close(&ErrorFields::fatal(
                    sqlstate::CANNOT_CONNECT_NOW,
                    "the database system is starting up",
                ))
                .await?;
                Ok(AcceptAction::Rejected)
            }
            Placement::NumaFull(detail) => {
                let mut conn = PgConnection::new(stream, leftover, self.cfg.frame_limits);
                conn.send_fatal_and_close(&ErrorFields::fatal(sqlstate::TOO_MANY_CONNECTIONS, detail))
                    .await?;
                Ok(AcceptAction::Rejected)
            }
            Placement::Local(core) => {
                let (raw_io, tls, channel_binding) = stream.into_parts();
                Ok(AcceptAction::HandOff {
                    core,
                    payload: HandoffPayload {
                        io: raw_io,
                        peer,
                        tls,
                        channel_binding,
                        startup: msg,
                        leftover,
                        db_id,
                        read_only,
                    },
                    conn_guard,
                    session_meter,
                })
            }
            Placement::Proxy(leader) => {
                let (raw_io, tls, channel_binding) = stream.into_parts();
                Ok(AcceptAction::Proxy {
                    leader,
                    payload: HandoffPayload {
                        io: raw_io,
                        peer,
                        tls,
                        channel_binding,
                        startup: msg,
                        leftover,
                        db_id,
                        read_only,
                    },
                    conn_guard,
                    session_meter,
                })
            }
        }
    }
}

async fn run_dummy_scram<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut PgConnection<S>,
    rng: &mut dyn WireRng,
) -> Result<(), WireError> {
    let mut scram = ScramServer::dummy(conn.stream().channel_binding());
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
    Ok(())
}

#[allow(dead_code)]
fn _limits_used(_: FrameLimits) {}
