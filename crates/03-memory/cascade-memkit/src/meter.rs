//! `MemMeter` — byte gauges per database + session admission (FR-3.4,
//! FR-5.4; task T6.4). Same registration model as the BPM's accounting:
//! per-database cells behind a copy-on-write map, hot paths on handles
//! only. v1 records; per-database *limits* arrive with the governor
//! (product §8.1) — but the local caps (session budget) enforce from
//! birth, because a cap does not need a governor, only a number.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use cascade_types::DatabaseId;

use crate::error::SessionAdmitError;

/// One database's gauges (cell contents).
#[derive(Debug, Default)]
pub struct DbGauges {
    /// Peak bytes the statement arena reported for this database.
    pub statement_peak: AtomicU64,
    /// Temporary-table bytes held in memory (temptable reports it).
    pub temp_in_memory: AtomicU64,
}

/// The kit's byte meters. Registration-model cells (review H2's law):
/// hot paths run on handles; the map serves report-time lookups only.
pub struct MemMeter {
    cells: ArcSwap<HashMap<DatabaseId, Arc<DbGauges>>>,
    registry_lock: Mutex<()>,
    /// The ledger's session budget (bytes) — FR-5.4's admission number.
    session_budget_bytes: u64,
    /// The per-session state cap reserved at admit (conservative: the
    /// budget is consumed by cap, released by `note_session_end`).
    session_cap_bytes: u64,
    live_sessions: AtomicU64,
    session_bytes: AtomicU64,
}

impl MemMeter {
    /// A meter with the ledger's session numbers (T7.2 wires them from
    /// `MemConfig`).
    pub fn new(session_budget_bytes: u64, session_cap_bytes: u64) -> Self {
        assert!(
            session_cap_bytes > 0 && session_budget_bytes >= session_cap_bytes,
            "session budget must cover at least one session cap"
        );
        MemMeter {
            cells: ArcSwap::from_pointee(HashMap::new()),
            registry_lock: Mutex::new(()),
            session_budget_bytes,
            session_cap_bytes,
            live_sessions: AtomicU64::new(0),
            session_bytes: AtomicU64::new(0),
        }
    }

    /// The meter for `db`: registered cells return lock-free; an
    /// unregistered database lazily registers (once, under the mutex).
    fn cell_for(&self, db: DatabaseId) -> Arc<DbGauges> {
        if let Some(c) = self.cells.load().get(&db) {
            return Arc::clone(c);
        }
        let _reg = self.registry_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = self.cells.load().get(&db) {
            return Arc::clone(c);
        }
        let current = Arc::clone(&self.cells.load());
        let mut next: HashMap<DatabaseId, Arc<DbGauges>> = HashMap::clone(&current);
        let cell = next
            .entry(db)
            .or_insert_with(|| Arc::new(DbGauges::default()))
            .clone();
        self.cells.store(Arc::new(next));
        cell
    }

    /// The statement's arena peak, attributed to `db` (FR-3.4's meter
    /// input — the arena's `peak()` falls out of its own accounting).
    /// Max-updating: concurrent statements keep the highest peak.
    pub fn record_statement(&self, db: DatabaseId, peak: usize) {
        let cell = self.cell_for(db);
        let peak = peak as u64;
        let mut cur = cell.statement_peak.load(Ordering::Relaxed);
        while peak > cur {
            match cell.statement_peak.compare_exchange_weak(
                cur,
                peak,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    /// The statement peak recorded for `db` (report surface).
    pub fn statement_peak(&self, db: DatabaseId) -> u64 {
        self.cells
            .load()
            .get(&db)
            .map(|c| c.statement_peak.load(Ordering::Acquire))
            .unwrap_or(0)
    }

    /// Temptable rows-in-memory gauge (temptable reports; v1 records).
    pub fn note_temp_bytes(&self, db: DatabaseId, bytes: u64) {
        self.cell_for(db).temp_in_memory.store(bytes, Ordering::Release);
    }

    /// FR-5.4 admission: reserves one session's cap against the budget.
    /// Concurrent admits may overshoot by at most the number of in-flight
    /// accepts (≤ cores) — a documented tolerance against a CAS loop on
    /// the accept path (review TL-M4/R2-L4); the rollback below keeps the
    /// gauge honest for refusers.
    pub fn try_admit_session(&self) -> Result<(), SessionAdmitError> {
        let live = self.live_sessions.fetch_add(1, Ordering::AcqRel) + 1;
        let bytes = self
            .session_bytes
            .fetch_add(self.session_cap_bytes, Ordering::AcqRel)
            + self.session_cap_bytes;
        let count_ok = live <= self.session_budget_bytes / self.session_cap_bytes.max(1);
        let bytes_ok = bytes <= self.session_budget_bytes;
        if count_ok && bytes_ok {
            Ok(())
        } else {
            self.live_sessions.fetch_sub(1, Ordering::AcqRel);
            self.session_bytes
                .fetch_sub(self.session_cap_bytes, Ordering::AcqRel);
            Err(SessionAdmitError::BudgetExhausted)
        }
    }

    /// Session end: releases the reserved cap (the acceptor calls this on
    /// teardown, task T7.6).
    pub fn note_session_end(&self) {
        let prev = self.live_sessions.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev >= 1, "session end without an admit");
        self.session_bytes
            .fetch_sub(self.session_cap_bytes, Ordering::AcqRel);
    }

    /// `(live_sessions, reserved_session_bytes)` — the sysview/governor
    /// surface and the accept path's gauge inputs.
    pub fn session_gauges(&self) -> (u64, u64) {
        (
            self.live_sessions.load(Ordering::Acquire),
            self.session_bytes.load(Ordering::Acquire),
        )
    }

    /// The registered database set with each cell's gauges (report-time;
    /// T7.3 renders these into `cascade_memory`).
    pub fn snapshot(&self) -> Vec<(DatabaseId, u64, u64)> {
        self.cells
            .load()
            .iter()
            .map(|(db, c)| {
                (
                    *db,
                    c.statement_peak.load(Ordering::Acquire),
                    c.temp_in_memory.load(Ordering::Acquire),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cascade_types::DatabaseId;

    // K5: statement peaks attributed per database from the record call —
    // max-updating, per-database isolated, report surface agrees.
    #[test]
    fn meter_gauges_track_database_identity() {
        let m = MemMeter::new(16 * 1024 * 1024, 64 * 1024);
        m.record_statement(DatabaseId(1), 512);
        m.record_statement(DatabaseId(1), 2048); // higher peak wins
        m.record_statement(DatabaseId(1), 1024); // lower peak does not
        m.record_statement(DatabaseId(2), 9999); // other database isolated
        assert_eq!(m.statement_peak(DatabaseId(1)), 2048);
        assert_eq!(m.statement_peak(DatabaseId(2)), 9999);
        assert_eq!(m.statement_peak(DatabaseId(3)), 0, "unregistered reads zero");
        let snap = m.snapshot();
        assert_eq!(snap.len(), 2, "two registered databases");
        assert!(snap.contains(&(DatabaseId(1), 2048, 0)));
    }

    // K5/FR-5.4: admission admits under budget, refuses at exhaustion,
    // releases cleanly on session end — and the rollback keeps the gauges
    // honest for refusers.
    #[test]
    fn session_admission_honors_the_budget() {
        // Budget admits exactly 3 sessions at 1 KiB cap.
        let m = MemMeter::new(3 * 1024, 1024);
        m.try_admit_session().expect("admit 1");
        m.try_admit_session().expect("admit 2");
        m.try_admit_session().expect("admit 3");
        assert_eq!(m.session_gauges(), (3, 3 * 1024));
        assert_eq!(
            m.try_admit_session(),
            Err(SessionAdmitError::BudgetExhausted),
            "the 4th refuses"
        );
        assert_eq!(m.session_gauges(), (3, 3 * 1024), "the refusal rolled back");
        m.note_session_end();
        m.note_session_end();
        m.try_admit_session().expect("slot freed by session end");
        m.note_session_end();
        m.note_session_end();
        assert_eq!(m.session_gauges(), (0, 0), "all released");
    }

    // Corner: zero-cap meter construction is refused (a budget that admits
    // nothing but divides by nothing is a config defect, not a runtime case).
    #[test]
    #[should_panic(expected = "session budget must cover")]
    fn zero_cap_construction_panics() {
        let _ = MemMeter::new(1024, 0);
    }
}

/// RAII session-admission guard (task T7.6): acquired by the session
/// acceptor beside the connection-count guard; its Drop releases the
/// reserved cap. `None` from [`MemSessionGuard::try_acquire`] means the
/// budget refused — the acceptor answers `53300`.
pub struct MemSessionGuard {
    meter: Arc<MemMeter>,
}

impl MemSessionGuard {
    /// Admits a session: `Some(guard)` reserves the cap; `None` refuses.
    pub fn try_acquire(meter: Arc<MemMeter>) -> Option<Self> {
        meter.try_admit_session().ok()?;
        Some(MemSessionGuard { meter })
    }

    /// Releases early (explicit teardown); the Drop is otherwise the
    /// release point.
    pub fn release(self) {
        // `note_session_end` runs in the Drop; consuming self here makes
        // the release exactly-once.
    }
}

impl Drop for MemSessionGuard {
    fn drop(&mut self) {
        self.meter.note_session_end();
    }
}

#[cfg(test)]
mod guard_tests {
    use super::*;

    // T7.6's guard: acquire reserves, drop releases, refuse returns None.
    #[test]
    fn mem_session_guard_acquires_and_releases() {
        let m = Arc::new(MemMeter::new(2 * 1024, 1024));
        let g1 = MemSessionGuard::try_acquire(Arc::clone(&m));
        assert!(g1.is_some(), "admit 1");
        let g2 = MemSessionGuard::try_acquire(Arc::clone(&m));
        assert!(g2.is_some(), "admit 2");
        assert!(MemSessionGuard::try_acquire(Arc::clone(&m)).is_none(), "budget of 2 refuses the 3rd");
        assert_eq!(m.session_gauges(), (2, 2048), "the refusal rolled back");
        drop(g1);
        assert_eq!(m.session_gauges(), (1, 1024), "drop releases");
        let g3 = MemSessionGuard::try_acquire(Arc::clone(&m));
        assert!(g3.is_some(), "the freed slot re-admits");
    }
}
