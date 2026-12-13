//! What crosses from the housekeeper to a worker (FR-13).
//!
//! Step 2b of the wire migration: the handoff now carries the PARSED
//! startup (`cascade_session::ParsedStartup`) and any bytes the startup
//! state machine consumed past the `StartupMessage` (`leftover`) — the
//! worker adopts the fd, then runs AUTHENTICATION (SCRAM-SHA-256/-PLUS/MD5,
//! or trust) on its own ring against the process's credential source, and
//! only then emits `AuthenticationOk`/`ReadyForQuery`. The housekeeper no
//! longer authenticates (the old `pg::handshake` is retired).
//!
//! (The control-signal plane of T4.2/FR-31 retired with storage migration
//! step M8; the drain (T4.4) and reaper (T4.5) families keep the topology
//! rule: housekeeper → designated reactor, never reactor-to-reactor.)
//!
//! Channel construction rule (learned the hard way in the T4.2 tests):
//! the two endpoints of a `shared_channel` must `connect()` on
//! *different* executors — `connect` awaits the peer's connect, and a
//! pending connector is re-polled on every reactor loop pass, so a
//! sequential same-executor pair deadlocks *spinning* at 100% CPU
//! forever, never idling. Production satisfies this structurally
//! (router-side senders, worker-side receivers).

use std::{net::SocketAddr, os::unix::io::RawFd};

use cascade_pgwire::ParsedStartup;

#[derive(Debug)]
pub struct Handoff {
    /// Owning descriptor. The receiving reactor adopts it onto its own ring;
    /// from `into_raw_fd` on the housekeeper to adoption on the worker,
    /// exactly one side owns it at any time.
    pub fd: RawFd,
    pub peer: SocketAddr,
    /// The validated startup the housekeeper's acceptor parsed — user,
    /// database, protocol version, and session parameters.
    pub startup: ParsedStartup,
    /// Bytes the startup decoder consumed past the `StartupMessage`
    /// (pipelined frontend messages) — they belong to the worker's
    /// `PgConnection`, never the housekeeper.
    pub leftover: Vec<u8>,
    /// Session intent derived at startup: read-only listeners and
    /// `default_transaction_read_only = on` mark the session read-only.
    pub read_only: bool,
    /// The placement-layer database identity (a stable hash of the
    /// database name in the single-box slice).
    pub database_id: cascade_session::DatabaseId,
}
