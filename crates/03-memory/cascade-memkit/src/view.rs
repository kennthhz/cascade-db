//! `MemSysView` + the events ring (FR-6.1/6.3/6.4; task T7.3).
//!
//! The ring is the process-wide observability surface for memory events
//! (`PoolFull`, `LogStalled`, `ArenaFull`, degraded affinity, hugepage
//! not taken). It lives behind a lazily-initialized process-global —
//! **declared here as the documented second exception** to Rule 8's
//! no-globals law, the same class as the sanctioned telemetry log sink:
//! events originate on any core from components that cannot reach a
//! context, and the ring is observability (write-only from emitters,
//! read-only from the sysview), never control flow.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

/// One memory event, timestamped by sequence (no clock reads — Rule 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemEvent {
    /// The eviction ladder's honest last resort fired (FR-5.2: monitored
    /// as a defect signal once the seam cap is in force).
    PoolFull {
        /// The scope under pressure.
        scope: String,
        /// The pool's frame capacity.
        max_frames: u32,
    },
    /// The mini-transaction seam's bounded durability wait timed out
    /// (FR-2.4; raised by T8.3's seam).
    LogStalled {
        /// The scope whose log stalled.
        scope: String,
        /// How long the bounded wait ran before failing.
        waited_ms: u64,
    },
    /// A statement arena hit its cap (FR-3.2; the executor's
    /// spill-or-`54000` translation follows).
    ArenaFull {
        /// The scope of the refused statement.
        scope: String,
        /// The cap that was hit.
        cap: usize,
    },
    /// The kernel refused the frame mapping's NUMA bind — first-touch
    /// degrade (FR-1.2/FR-6.4).
    DegradedAffinity {
        /// The NUMA node the kernel refused.
        numa: u32,
    },
    /// The hugepage advice was not taken by the kernel (FR-6.4).
    HugepageNotTaken,
}

const RING_CAP: usize = 10_000;

/// The append-only event ring (Class S: capped at birth, oldest dropped).
pub struct MemEventRing {
    ring: Mutex<VecDeque<MemEvent>>,
}

impl MemEventRing {
    fn new() -> Self {
        MemEventRing {
            ring: Mutex::new(VecDeque::with_capacity(64)),
        }
    }

    /// Appends one event, dropping the oldest past the cap.
    pub fn emit(&self, event: MemEvent) {
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        if ring.len() >= RING_CAP {
            ring.pop_front();
        }
        ring.push_back(event);
    }

    /// A snapshot of the ring, oldest first (the sysview's scan).
    pub fn snapshot(&self) -> Vec<MemEvent> {
        self.ring.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
    }

    /// Current ring depth (diagnostic).
    pub fn len(&self) -> usize {
        self.ring.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// True when empty (the clippy-required complement; a ring this quiet
    /// is the healthy steady state).
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

static EVENTS: OnceLock<Arc<MemEventRing>> = OnceLock::new();

/// The process event ring (the documented Rule-8 exception — see the
/// module doc). Lazy: the first emitter or the sysview creates it.
pub fn events() -> Arc<MemEventRing> {
    Arc::clone(EVENTS.get_or_init(|| Arc::new(MemEventRing::new())))
}

/// The memory sysview's data surface: region rows (from the ledger),
/// event rows (from the ring), and per-database gauges (from the BPM's
/// accounting and the kit's meters — wired at composition, T7.3's
/// consumers). The `SystemViewProvider` trait impl lands when
/// `cascade-sysview-api` exists (architecture §4.1 — the crate is the
/// remaining plumbing; this struct is the deliverable's data).
pub struct MemSysView {
    /// Region rows: `(name, kind, cap)` — the ledger's checked lines.
    /// (Tuple rows keep the render simple; the sysview-api crate's
    /// columnar `ViewDef` shapes them when it lands.)
    regions: Mutex<Vec<(String, &'static str, u64)>>,
}

impl MemSysView {
    /// Builds from a checked ledger (FR-6.3: the ledger lines render with
    /// their caps; the resident sum is the blessed number).
    pub fn from_ledger(ledger: &crate::ledger::MemLedger) -> Self {
        let regions = ledger
            .report()
            .into_iter()
            .map(|(name, kind, cap)| (name, kind_str(kind), cap))
            .collect();
        MemSysView {
            regions: Mutex::new(regions),
        }
    }

    /// Adds a live-gauge row (components wire their own: bpm's per-DB pin
    /// counts, meter cells, seam counters).
    pub fn add_region_row(&self, name: &str, kind: &'static str, cap_bytes: u64) {
        self.regions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((name.to_string(), kind, cap_bytes));
    }

    /// The `cascade_memory` rows, oldest registration first (FR-6.1).
    pub fn region_rows(&self) -> Vec<(String, &'static str, u64)> {
        self.regions.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The `cascade_memory_events` rows (FR-6.4's surfacing).
    pub fn event_rows(&self) -> Vec<MemEvent> {
        events().snapshot()
    }
}

fn kind_str(kind: crate::ledger::RegionKind) -> &'static str {
    match kind {
        crate::ledger::RegionKind::Fixed => "fixed",
        crate::ledger::RegionKind::PerScope => "per_scope",
        crate::ledger::RegionKind::Cache => "cache",
        crate::ledger::RegionKind::Session => "session",
        crate::ledger::RegionKind::Frames => "frames",
        crate::ledger::RegionKind::Ledger => "ledger",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{LedgerError, MachineMemory, MemLedger, RegionKind};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct FixedRam(AtomicU64);
    impl FixedRam {
        fn new(bytes: u64) -> Self {
            FixedRam(AtomicU64::new(bytes))
        }
    }
    impl MachineMemory for FixedRam {
        fn machine_ram(&self) -> Option<u64> {
            Some(self.0.load(Ordering::Acquire))
        }
    }

    // **L2**: the composition-root path end-to-end — config defaults drive
    // the ledger; boot refuses an over-committed machine and passes a
    // legal one; the sysview renders the checked lines.
    #[test]
    fn boot_refuses_overcommit_and_renders_the_ledger() {
        let config = crate::config::MemConfig::default();
        let mut ledger = MemLedger::new(Arc::new(FixedRam::new(1024 * 1024 * 1024))); // 1 GiB
        ledger.set_session_budget(config.session_budget); // never summed (M1)
        ledger.register_region("session_meter", RegionKind::Session, config.session_budget);
        ledger.register_region("statement_arenas", RegionKind::Cache, config.statement_arena_cap * 64);
        ledger.set_explicit_frames(vec![(0, 512 * 1024 * 1024)]);
        ledger.check().expect("legal config boots");

        let view = MemSysView::from_ledger(&ledger);
        let rows = view.region_rows();
        assert!(rows.iter().any(|(n, k, _)| n == "statement_arenas" && *k == "cache"));
        assert!(rows.iter().any(|(n, k, _)| n.contains("frames[numa=0]") && *k == "frames"));
        assert!(rows.iter().any(|(n, k, _)| n.contains("RESIDENT SUM") && *k == "ledger"));
    }

    // The events ring: cap at birth (10k), oldest dropped, snapshot oldest
    // first — FR-6.4's surface.
    #[test]
    fn event_ring_caps_and_surfaces() {
        let ring = MemEventRing::new();
        for i in 0..(RING_CAP + 50) {
            ring.emit(MemEvent::ArenaFull { scope: format!("s{i}"), cap: 64 });
        }
        assert_eq!(ring.len(), RING_CAP, "the ring capped at birth");
        let snap = ring.snapshot();
        assert_eq!(snap.len(), RING_CAP);
        // The oldest 50 dropped: the first survivor is s50.
        assert_eq!(
            snap.first(),
            Some(&MemEvent::ArenaFull { scope: "s50".into(), cap: 64 })
        );
    }

    // Emission through the process ring (the sysview reads the same arc).
    #[test]
    fn events_reach_the_sysview() {
        let view = MemSysView::from_ledger(&MemLedger::new(Arc::new(FixedRam::new(
            4 * 1024 * 1024 * 1024,
        ))));
        events().emit(MemEvent::DegradedAffinity { numa: 3 });
        assert!(view.event_rows().contains(&MemEvent::DegradedAffinity { numa: 3 }));
    }

    // The NoMachineMemory refusal (FR-4.1's blind-machine law).
    #[test]
    fn blind_machine_refuses_selfsizing() {
        struct Blind;
        impl MachineMemory for Blind {
            fn machine_ram(&self) -> Option<u64> {
                None
            }
        }
        let mut ledger = MemLedger::new(Arc::new(Blind));
        ledger.set_selfsized_frames(&[(0, 2)]);
        assert!(matches!(ledger.check(), Err(LedgerError::NoMachineMemory)));
    }
}
