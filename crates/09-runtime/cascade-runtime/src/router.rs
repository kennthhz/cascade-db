//! Router v2 (step 2b): accept → cascade-session startup (PG-18 state
//! machine) → place by DB affinity + the §5.2 composite → hand off
//! (spec §5.1, §5.2; FR-9 through FR-13).
//!
//! What changed in the wire migration: the housekeeper no longer
//! AUTHENTICATES — the startup state machine (GSSENC/SSL negotiation,
//! protocol 3.0 & 3.2, startup parameters, `CancelRequest` dispatch) runs
//! through `cascade_session::Acceptor`, and AUTHENTICATION moved to the
//! worker (hand-off BEFORE auth: the worker adopts the fd and runs SCRAM/
//! MD5/trust against the process credential source, so the database's
//! own catalog answers the verifier lookup). The §10.2 and orchestrator
//! structure of the serving loop is unchanged: blocking accept bounded by
//! the orchestrator's next tick deadline, ticks polled at the top of
//! every pass, the Tier C writer on this ring, the drain after the loop.
//!
//! The housekeeper thread runs its own *unpinned* executor
//! (`Placement::Unbound`): affinity is already set by `pin_current`, so the
//! thread stays CFS-scheduled (R5) while the executor gives us
//! `SharedSender::connect()` and the shared channel the fd crosses on.

use std::{
    cell::RefCell,
    io::{Read, Write},
    net::TcpStream,
    os::unix::io::{FromRawFd, IntoRawFd, RawFd},
    pin::Pin,
    sync::{
        atomic::Ordering,
        Arc,
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use cascade_session::{
    AcceptAction, Acceptor, CancelRegistry, ConnectionPlacer, CoreId, DatabaseId, Placement,
    SessionIntent, SessionConfig,
};
use glommio::{
    channels::shared_channel::{ConnectedSender, SharedSender},
    LocalExecutorBuilder, Placement as ExecutorPlacement,
};

use crate::{
    accept::AcceptLoop,
    config::{NumaAffinity},
    handoff::Handoff,
    tierc::{Catalog, ClusterSnapshot, TierCPlane},
    wire_adapter::OsWireRng,
};

/// PG too_many_connections — the FR-12/R10 refusal code.
const TOO_MANY_CONNECTIONS: &str = "53300";

/// One worker's route: a connected sender into that worker's channel, its
/// NUMA node, and its live connection counter (shared with the worker).
struct Route {
    sender: ConnectedSender<Handoff>,
    numa: u32,
    counter: Arc<crate::stats::WorkerCounters>,
}

/// One candidate for the composite pick — the pure decision's input view,
/// extracted from [`Route`] (which holds executor-bound senders) so the
/// full ordering matrix is unit-testable without an executor.
struct Candidate {
    numa: u32,
    load: u64,
    cpu_milli: u64,
}

/// The §5.2 load composite (FR-11, R9 phase two) as ONE ordering key,
/// lexicographic in the spec's listed order: active connections, then
/// recent CPU utilization (the reactor's published EWMA), then NIC
/// proximity — which is a TIE-BREAKER ONLY, and meaningful only for
/// `cross` DBs: a `single` DB's candidate set is already one NUMA, so
/// proximity cannot discriminate within it, and the key holds its
/// component at 0 across that set. `None` NIC (undiscovered) is inert
/// the same way. Each component is consulted only when every earlier
/// one ties; strict `<` keeps first-route-wins on full ties —
/// deterministic, as the count-only router was.
fn composite_key(
    c: &Candidate,
    placement: &crate::tierc::Placement,
    nic_numa: Option<u32>,
) -> (u64, u64, u64) {
    let nic = match (placement.affinity, nic_numa) {
        (NumaAffinity::Cross, Some(nic)) if c.numa != nic => 1,
        _ => 0,
    };
    (c.load, c.cpu_milli, nic)
}

/// The pure pick: filter to the placement's candidate set (I13 affinity
/// restriction, A7 availability cap), order by the composite key, return
/// the winner's index. Extracted for the exact-matrix unit tests.
fn pick(
    candidates: &[Candidate],
    placement: &crate::tierc::Placement,
    nic_numa: Option<u32>,
    cap: u32,
) -> Option<usize> {
    let mut best: Option<(usize, (u64, u64, u64))> = None;
    for (i, c) in candidates.iter().enumerate() {
        // I13: single-affinity DBs consider only their bound NUMA's
        // workers; cross DBs the whole machine.
        if placement.affinity == NumaAffinity::Single && Some(c.numa) != placement.bound_numa {
            continue;
        }
        if c.load >= cap as u64 {
            continue; // A7: per-worker availability cap
        }
        let key = composite_key(c, placement, nic_numa);
        if best.map_or(true, |(_, b)| key < b) {
            best = Some((i, key));
        }
    }
    best.map(|(i, _)| i)
}

/// The router: the housekeeper-side placer. `ConnectionPlacer` is
/// implemented over the SAME §5.2 composite the old `route()` used — the
/// acceptor asks WHERE a connection belongs; the pick logic is unchanged
/// (the T5.6 exact ordering matrix below still pins it).
pub(crate) struct Router {
    routes: Vec<Route>,
    max_conns_per_worker: u32,
    tierc: Arc<Catalog>,
    /// The NIC's NUMA node (§5.2's proximity tie-breaker, T5.6). Boot
    /// resolves it once — from config or sysfs discovery — and the NIC
    /// does not move; `None` leaves the tie-breaker inert.
    nic_numa: Option<u32>,
    /// The database name each `DatabaseId` resolved from — the acceptor
    /// calls `resolve_database` immediately before `place`, both on this
    /// single thread, so remembering the LAST pair is sound (the Tier C
    /// placement resolves by NAME, the contract carries only the id).
    last_db: RefCell<Option<(DatabaseId, String)>>,
}

impl ConnectionPlacer for Router {
    fn resolve_database(&self, name: &str) -> Option<DatabaseId> {
        // The single-box slice routes ANY database name (the old resolve
        // fell back to the cluster default placement for unknown names).
        let id = DatabaseId(db_hash(name));
        *self.last_db.borrow_mut() = Some((id, name.to_owned()));
        Some(id)
    }

    fn place(&self, _db_id: DatabaseId, _intent: SessionIntent) -> Placement {
        // FR-28's read on the routing path: one pointer copy, no lock.
        // The serving catalog is published before the accept loop opens
        // (FR-6, §10.1 step 7 → 9), so the `None` arm is defensive —
        // refuse cannot_connect_now rather than route from an absent
        // catalog.
        let guard = self.tierc.load();
        let Some(snapshot) = guard.as_ref() else {
            return Placement::NotReady;
        };
        let name = self
            .last_db
            .borrow()
            .as_ref()
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| "dev".to_owned());
        let placement = snapshot.resolve(Some(&name));
        let candidates: Vec<Candidate> = self
            .routes
            .iter()
            .map(|r| Candidate {
                numa: r.numa,
                load: r.counter.connections.load(Ordering::Relaxed),
                cpu_milli: r.counter.cpu_ewma_milli.load(Ordering::Relaxed),
            })
            .collect();
        match pick(&candidates, &placement, self.nic_numa, self.max_conns_per_worker) {
            Some(idx) => Placement::Local(CoreId(idx as u16)),
            // FR-12 (R10): a single-affinity DB with no available worker on
            // its bound NUMA is refused, naming the NUMA — never silently
            // crossed. A cross DB with no capacity anywhere gets the same
            // code without a NUMA (§5.2 rules only the single case).
            None => Placement::NumaFull(match (placement.affinity, placement.bound_numa) {
                (NumaAffinity::Single, Some(numa)) => format!(
                    "single-affinity database {name:?} is bound to NUMA {numa}, \
                     which has no available workers"
                ),
                (NumaAffinity::Single, None) => format!(
                    "single-affinity database {name:?} has no bound NUMA with available workers"
                ),
                (NumaAffinity::Cross, _) => {
                    "all workers are at their connection capacity".to_owned()
                }
            }),
        }
    }
}

fn db_hash(name: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

impl Router {
    /// The §5.2 composite pick over live routes (kept for the chooser's
    /// doc; the pick itself now runs through `ConnectionPlacer::place`).
    fn route_idx(&self, db: DatabaseId, intent: SessionIntent) -> Placement {
        ConnectionPlacer::place(self, db, intent)
    }

    /// Hand the connection to the chosen worker as a bare fd (FR-13) with
    /// its parsed startup. Takes ownership of the stream and always
    /// disposes of it exactly once: either the fd crosses, or it is closed
    /// here. The admission gauge counts from THIS instant (the handoff
    /// window must not read as idle — see the note at the increment).
    fn route_payload(&self, payload: Handoff, core: CoreId) {
        let idx = core.0 as usize;
        let handoff = Handoff {
            fd: payload.fd,
            peer: payload.peer,
            startup: payload.startup,
            leftover: payload.leftover,
            read_only: payload.read_only,
            database_id: payload.database_id,
        };
        match self.routes[idx].sender.try_send(handoff) {
            Ok(()) => {
                // The gauge counts ADMITTED connections from the instant
                // of admission, not from when the worker gets around to
                // the session — otherwise a worker descheduled between
                // handoff and count reads as idle and every accept in the
                // window piles onto it (observed: two sequential test
                // clients both routed to one worker under full-suite
                // load). The session end is the only decreter.
                self.routes[idx]
                    .counter
                    .connections
                    .fetch_add(1, Ordering::Relaxed);
            }
            Err(dead) => {
                // Channel full or worker gone: the fd must not leak. Recover
                // it from the error and close.
                let fd = match dead {
                    glommio::GlommioError::Closed(glommio::ResourceType::Channel(h)) => h.fd,
                    glommio::GlommioError::WouldBlock(glommio::ResourceType::Channel(h)) => h.fd,
                    _ => unreachable!("try_send only fails with Closed/WouldBlock"),
                };
                drop(unsafe { TcpStream::from_raw_fd(fd) });
            }
        }
    }

    /// The housekeeper serving loop: accept (blocking, but bounded by the
    /// orchestrator's next tick deadline — sleeps between events, FR-5),
    /// run the cascade-session startup state machine (bounded in time by
    /// the same handshake budget, H1), hand off, and never touch the fd
    /// again (FR-13). Between accept returns, due background ticks fire
    /// (T4.1, D9: the serving housekeeper *is* the background-work home).
    ///
    /// Shutdown (T4.4): every loop exit re-checks the shutdown flag; a set
    /// flag breaks the loop (a blocked `accept(2)` is woken by `shutdown(2)`
    /// on a dup of the listener fd — the EINVAL lands in the dead-listener
    /// arm), a connection that raced the flag is refused with PG `57P01`
    /// rather than routed, and after the loop the serving thread runs the
    /// whole §10.2 drain ([`crate::shutdown::run_drain`]).
    #[allow(clippy::too_many_arguments)]
    pub fn serve(
        listener: AcceptLoop,
        senders: Vec<SharedSender<Handoff>>,
        numas: Vec<u32>,
        counters: Vec<Arc<crate::stats::WorkerCounters>>,
        tierc_plane: TierCPlane,
        initial: ClusterSnapshot,
        max_conns_per_worker: u32,
        nic_numa: Option<u32>,
        handshake_timeout_ms: u64,
        tick_init: crate::orchestrator::OrchestratorInit,
        shutdown: Option<crate::shutdown::ServingShutdown>,
        drain: Vec<(u32, bool, SharedSender<crate::shutdown::DrainMsg>)>,
        reap: Option<crate::reaper::ReapInit>,
        cancel_registry: Arc<CancelRegistry>,
    ) {
        let ex = LocalExecutorBuilder::new(ExecutorPlacement::Unbound)
            .name("cascade-hk-ring")
            .make()
            .expect("housekeeper executor");
        ex.run(async move {
            let mut routes = Vec::with_capacity(senders.len());
            for ((sender, numa), counter) in senders.into_iter().zip(numas).zip(counters) {
                routes.push(Route {
                    sender: sender.connect().await,
                    numa,
                    counter,
                });
            }
            let router = Router {
                routes,
                max_conns_per_worker,
                tierc: Arc::clone(&tierc_plane.catalog),
                nic_numa,
                last_db: RefCell::new(None),
            };
            // The startup's time budget (H1, `handshake_timeout_ms`): a
            // silent or trickling client must not park THIS loop — with it
            // gone, every tick, the Tier C writer, and shutdown all went
            // with it. `None` = the config disabled the bound. Enforced
            // exactly as the old handshake enforced it: `SO_RCVTIMEO` on
            // the accepted socket (any single blocked read) plus a total
            // deadline checked at every read boundary.
            let handshake_budget = (handshake_timeout_ms > 0)
                .then(|| Duration::from_millis(handshake_timeout_ms));
            // The acceptor (step 2b): cascade-session's startup state
            // machine. Its own `max_connections` gate stays inert here —
            // the per-worker cap (A7) is the routing decision's business,
            // and admission counting stays in the route (one source of
            // truth: the gauge the composite reads).
            let acceptor = Acceptor::new(
                SessionConfig {
                    // A hard cap no realistic fixture reaches: refusals for
                    // capacity are the placer's NUMA-aware call above.
                    max_connections: u32::MAX,
                    ..SessionConfig::default()
                },
                cascade_pgwire::StartupConfig::default(), // SSL declined ('N'), protocol 3.0 & 3.2
                Arc::new(std::sync::atomic::AtomicU32::new(0)),
            );

            // The orchestrator is serving-thread-local (its jobs may hold
            // executor-bound state). Assemble it here, before the accept
            // loop, so the first tick can never fire into an unregistered
            // job: the stall watch (T4.1).
            let wakeups = tick_init.wakeups;
            let mut orchestrator = crate::orchestrator::Orchestrator::from_counters(
                tick_init.interval,
                tick_init.ticks,
                tick_init.max_late_us,
            );
            orchestrator.register(Box::new(crate::orchestrator::StallWatch::new(
                tick_init.stalls,
                tick_init.stall_soft,
                tick_init.stall_hard,
            )));
            // The drain channels (T4.4) — connected here on the serving
            // executor. Family order is load-bearing (T4.5): a `connect`
            // blocks until the peer endpoint connects on its own executor,
            // so the serving side must connect the families in the SAME
            // order the workers do (handoff → drain → reap).
            let mut drain_senders = Vec::with_capacity(drain.len());
            for (numa, is_home, tx) in drain {
                drain_senders.push((numa, is_home, tx.connect().await));
            }
            // The reaper (T4.5, FR-34) runs after the drain; its fanout
            // targets EVERY worker: idle connections live on all rings.
            if let Some(init) = reap {
                let mut senders = Vec::with_capacity(init.senders.len());
                for tx in init.senders {
                    senders.push(tx.connect().await);
                }
                orchestrator.register(Box::new(crate::reaper::IdleReaper::new(
                    senders, init.stats,
                )));
            }
            // Tier C's serialized writer and the boot publication (T5.3,
            // FR-6/FR-29, §10.1 step 7): the writer installs on THIS ring —
            // the accept loop below stays closed until the initial snapshot
            // has stored on every reactor's catalog.
            let published = crate::tierc::start_writer(tierc_plane, initial).await;
            published
                .await
                .expect("the writer publishes the boot snapshot before serving");
            // The shutdown flag read every loop pass. `None` on a
            // listenerless boot (nothing accepts, nothing drains — D9).
            let shutdown_flagged = |flag: Option<&Arc<std::sync::atomic::AtomicBool>>| {
                flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false)
            };

            let (stats, listener) = listener.into_parts();
            loop {
                // One delegation per pass: the Tier C writer (FR-29) and its
                // write-channel forwarders live HERE — a DDL bounce completes
                // only when an accept return hands the ring back.
                glommio::yield_if_needed().await;
                // One wakeup = one accept(2) return, timed out or not.
                wakeups.fetch_add(1, Ordering::Relaxed);
                // Ticks poll at the TOP of every pass (the M1 review find).
                orchestrator.poll_due();
                // The serving quantum (DDL bounce latency vs tick pacing —
                // see the history in the old loop's comment; unchanged).
                const SERVING_QUANTUM: Duration = Duration::from_millis(50);
                let park = orchestrator.until_next().min(SERVING_QUANTUM);
                crate::accept::set_recv_timeout(&listener, park)
                    .expect("SO_RCVTIMEO set");
                let stream = match listener.accept() {
                    Ok((s, _)) => s,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            || e.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        if shutdown_flagged(shutdown.as_ref().map(|s| &s.flag)) {
                            break;
                        }
                        continue;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                        if shutdown_flagged(shutdown.as_ref().map(|s| &s.flag)) {
                            break;
                        }
                        continue;
                    }
                    // Transient accept failure (the peer aborted its
                    // connect): real PostgreSQL continues, and so do we.
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => {
                        if shutdown_flagged(shutdown.as_ref().map(|s| &s.flag)) {
                            break;
                        }
                        continue;
                    }
                    // Listener dead — genuinely, or woken by the shutdown
                    // `shutdown(2)`. The flag tells the two apart.
                    Err(_) => {
                        if shutdown_flagged(shutdown.as_ref().map(|s| &s.flag)) {
                            break;
                        }
                        return;
                    }
                };
                // §10.2 step 1: stop accepting. A connection that raced the
                // flag is refused with PG 57P01, then closed.
                if shutdown_flagged(shutdown.as_ref().map(|s| &s.flag)) {
                    let mut refused = stream;
                    let _ = crate::shutdown::send_fatal_to_stream(
                        &mut refused,
                        crate::shutdown::ADMIN_SHUTDOWN,
                        "terminating connection: the server is shutting down",
                    );
                    break;
                }
                // Transactional request/response traffic is dominated by
                // small segments: with Nagle on, each response's later
                // segments wait out the peer's delayed ACK (tens of ms on
                // WSL2). Real PostgreSQL sets nodelay on accepted sockets
                // too.
                let _ = stream.set_nodelay(true);
                stats.accepted.fetch_add(1, Ordering::Relaxed);
                // Step 2b: the startup state machine runs on the
                // housekeeper, bounded by the handshake budget (H1) — the
                // same blocking shape as the old handshake, over the new
                // PG-18 state machine. AUTH happens on the worker.
                let peer = stream
                    .peer_addr()
                    .unwrap_or_else(|_| std::net::SocketAddr::from(([0, 0, 0, 0], 0)));
                let bounded = BlockingIo::new(stream, handshake_budget);
                match acceptor
                    .accept_one(bounded, peer, false, &router, &mut OsWireRng)
                    .await
                {
                    Ok(AcceptAction::HandOff { core, payload, .. }) => {
                        let fd: RawFd = payload.io.into_raw_fd();
                        router.route_payload(
                            Handoff {
                                fd,
                                peer: payload.peer,
                                startup: payload.startup,
                                leftover: payload.leftover,
                                read_only: payload.read_only,
                                database_id: payload.db_id,
                            },
                            core,
                        );
                    }
                    Ok(AcceptAction::Cancel(key)) => {
                        // Out-of-band cancellation: validate + dispatch
                        // (constant-time secret check inside), then close —
                        // the acceptor dropped the cancel connection's
                        // stream already; the reply is silence, per PG.
                        let _ = cancel_registry.dispatch(&key);
                    }
                    Ok(AcceptAction::Proxy { payload, .. }) => {
                        // Single-box never proxies (no leader election);
                        // dropping closes the connection.
                        drop(payload.io);
                    }
                    Ok(AcceptAction::Rejected) => {}
                    // A rejection was already sent (or the peer vanished,
                    // or the budget blew — nothing sent, like the old H1):
                    // dropping the BlockingIo closes it.
                    Err(_) => {}
                }
                // Ticks wait for the next loop pass — at most one handshake
                // of lateness (unchanged from the old loop).
            }

            // The accept loop broke on the flag: §10.2 steps 2–4 run right
            // here, on the serving thread, before the executor drops.
            if let Some(ctx) = &shutdown {
                ctx.trace.record("accept-stopped");
                crate::shutdown::run_drain(ctx, &drain_senders).await;
            }
        });
    }
}

/// A blocking-adapter stream: the housekeeper's startup state machine runs
/// over `std::net::TcpStream` I/O EXACTLY as the old `pg::handshake` did —
/// blocking reads bounded by the socket's `SO_RCVTIMEO` plus a total
/// deadline (H1). Every poll completes synchronously, so the async startup
/// future resolves within its first poll and the ring is blocked for the
/// handshake's duration, as before — the accept loop's tick interleave
/// semantics are untouched.
struct BlockingIo {
    stream: TcpStream,
    deadline: Option<Instant>,
}

impl BlockingIo {
    fn new(stream: TcpStream, budget: Option<Duration>) -> Self {
        // The per-read bound (the old handshake's `SO_RCVTIMEO`); cleared
        // when the budget is disabled.
        let _ = crate::accept::set_stream_recv_timeout(&stream, budget);
        Self {
            stream,
            deadline: budget.map(|d| Instant::now() + d),
        }
    }

    fn into_raw_fd(self) -> RawFd {
        // Hand-off boundary: clear the handshake-only socket timeout (an
        // idle session is legal; idle policy belongs to the reaper).
        let _ = crate::accept::set_stream_recv_timeout(&self.stream, None);
        self.stream.into_raw_fd()
    }

    fn expired(&self) -> bool {
        self.deadline.map(|d| Instant::now() >= d).unwrap_or(false)
    }
}

impl futures_lite::AsyncRead for BlockingIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.expired() {
            // Our clock, not the peer's — the H1 deadline. Nothing is sent
            // (writing to a peer stalled this hard could itself block).
            return Poll::Ready(Err(std::io::ErrorKind::WouldBlock.into()));
        }
        Poll::Ready(Read::read(&mut self.stream, buf))
    }
}

impl futures_lite::AsyncWrite for BlockingIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.expired() {
            return Poll::Ready(Err(std::io::ErrorKind::WouldBlock.into()));
        }
        Poll::Ready(Write::write(&mut self.stream, buf))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Write::flush(&mut self.stream))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The full §5.2 ordering matrix, EXACT — synthetic candidates, no
    /// executor. The tie-review rule (exactly-tied, asserted, not
    /// approximately) lives here: the NIC-decisive cases construct
    /// literal equality in the leading components.
    fn cand(numa: u32, load: u64, cpu_milli: u64) -> Candidate {
        Candidate { numa, load, cpu_milli }
    }

    fn place(affinity: NumaAffinity, bound: Option<u32>) -> crate::tierc::Placement {
        crate::tierc::Placement { affinity, bound_numa: bound }
    }

    #[test]
    fn count_is_primary_cpu_secondary() {
        let cs = [cand(0, 0, 900), cand(1, 1, 0)];
        // Count 0 wins over count 1 even with nine times the CPU —
        // utilization never overturns the primary key.
        assert_eq!(pick(&cs, &place(NumaAffinity::Cross, None), None, 200), Some(0));
        // At an exact count tie the EWMA decides.
        let tied = [cand(0, 2, 500), cand(1, 2, 100)];
        assert_eq!(pick(&tied, &place(NumaAffinity::Cross, None), None, 200), Some(1));
    }

    #[test]
    fn nic_decides_only_on_exact_ties_and_only_cross() {
        let cs = [cand(0, 1, 0), cand(1, 1, 0)]; // exact (count, cpu) tie
        let cross = place(NumaAffinity::Cross, None);
        // NIC on numa 1: the nic-local candidate wins the exact tie...
        assert_eq!(pick(&cs, &cross, Some(1), 200), Some(1));
        // ...and the OTHER nic-local candidate wins when the NIC sits on
        // numa 0 — proximity is symmetric, only ties break.
        assert_eq!(pick(&cs, &cross, Some(0), 200), Some(0));
        // Count breaks the tie first: proximity never overturns it.
        let cs2 = [cand(0, 0, 0), cand(1, 1, 0)];
        assert_eq!(pick(&cs2, &cross, Some(1), 200), Some(0));
        // A `single` candidate set is one NUMA: proximity is inert (0
        // across the set), and the first candidate wins the exact tie.
        let single = place(NumaAffinity::Single, Some(0));
        let cs_single = [cand(0, 1, 0), cand(0, 1, 7)];
        assert_eq!(pick(&cs_single, &single, Some(1), 200), Some(0));
    }

    #[test]
    fn single_affinity_filters_to_bound_numa_and_cap_excludes() {
        // I13: single-affinity DBs consider only their bound NUMA's workers.
        let cs = [cand(0, 5, 0), cand(1, 0, 0)];
        let single = place(NumaAffinity::Single, Some(0));
        assert_eq!(pick(&cs, &single, None, 200), Some(0));
        // A7: at-cap workers are excluded from the candidate set.
        assert_eq!(pick(&cs, &single, None, 5), None);
        // The cross DB still sees the whole machine.
        let cross = place(NumaAffinity::Cross, None);
        assert_eq!(pick(&cs, &cross, None, 200), Some(1));
    }
}
