//! Session configuration, `HandoffPayload`, and panic-safe RAII guards.

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

use cascade_pgwire::{FrameLimits, ParsedStartup};

use crate::contracts::DatabaseId;

/// TCP keepalive settings applied on accepted sockets (FR-5.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpKeepaliveConfig {
    pub enabled: bool,
    pub idle: Duration,
    pub interval: Duration,
    pub retries: u32,
}

impl Default for TcpKeepaliveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            idle: Duration::from_secs(60),
            interval: Duration::from_secs(10),
            retries: 6,
        }
    }
}

/// Session and acceptor configuration (`Send + Sync`).
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub max_connections: u32,
    pub superuser_reserved_connections: u32,
    pub max_concurrent_handshakes: u32,
    /// `false` (3D000) default in single-box OSS for ORM compatibility;
    /// `true` (dummy SCRAM + 28P01) default in multi-tenant managed service.
    pub hide_unknown_database: bool,
    pub authentication_timeout: Duration,
    pub statement_timeout: Option<Duration>,
    pub idle_in_transaction_session_timeout: Option<Duration>,
    pub idle_session_timeout: Option<Duration>,
    pub tcp_keepalive: TcpKeepaliveConfig,
    pub frame_limits: FrameLimits,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            max_connections: 50_000,
            superuser_reserved_connections: 3,
            max_concurrent_handshakes: 1_024,
            hide_unknown_database: false,
            authentication_timeout: Duration::from_secs(60),
            statement_timeout: None,
            idle_in_transaction_session_timeout: None,
            idle_session_timeout: None,
            tcp_keepalive: TcpKeepaliveConfig::default(),
            frame_limits: FrameLimits::default(),
        }
    }
}

/// Crosses from housekeeper to home worker via `Rt::hand_off` (`Send`).
pub struct HandoffPayload<S> {
    pub io: S,
    pub peer: SocketAddr,
    pub tls: Option<rustls::ServerConnection>,
    pub channel_binding: Option<[u8; 32]>,
    pub startup: ParsedStartup,
    pub leftover: Vec<u8>,
    pub db_id: DatabaseId,
    pub read_only: bool,
}

/// RAII guard for live connection count — decrements on normal drop or panic unwind.
pub struct ConnGaugeGuard {
    counter: Arc<AtomicU32>,
}

impl ConnGaugeGuard {
    /// Attempts to increment `counter` up to `limit` (CAS loop).
    pub fn try_acquire(counter: Arc<AtomicU32>, limit: u32) -> Option<Self> {
        loop {
            let cur = counter.load(Ordering::Relaxed);
            if cur >= limit {
                return None;
            }
            if counter
                .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return Some(Self { counter });
            }
        }
    }

    pub fn current(&self) -> u32 {
        self.counter.load(Ordering::Acquire)
    }
}

impl Drop for ConnGaugeGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// RAII guard for in-flight statement count (used by graceful drain).
pub struct InFlightGuard {
    counter: Arc<AtomicU64>,
}

impl InFlightGuard {
    pub fn enter(counter: Arc<AtomicU64>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self { counter }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn raii_guards_decrement_on_panic_unwind() {
        let conn_ctr = Arc::new(AtomicU32::new(0));
        let inflight_ctr = Arc::new(AtomicU64::new(0));

        let res = catch_unwind(AssertUnwindSafe(|| {
            let _cg = ConnGaugeGuard::try_acquire(conn_ctr.clone(), 2).unwrap();
            let _ig = InFlightGuard::enter(inflight_ctr.clone());
            assert_eq!(conn_ctr.load(Ordering::Acquire), 1);
            assert_eq!(inflight_ctr.load(Ordering::Acquire), 1);
            panic!("simulated session panic");
        }));
        assert!(res.is_err());
        assert_eq!(conn_ctr.load(Ordering::Acquire), 0);
        assert_eq!(inflight_ctr.load(Ordering::Acquire), 0);
    }

    #[test]
    fn conn_gauge_enforces_hard_cap() {
        let ctr = Arc::new(AtomicU32::new(0));
        let g1 = ConnGaugeGuard::try_acquire(ctr.clone(), 1).unwrap();
        assert!(ConnGaugeGuard::try_acquire(ctr.clone(), 1).is_none());
        drop(g1);
        assert!(ConnGaugeGuard::try_acquire(ctr, 1).is_some());
    }
}
