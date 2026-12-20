//! `MemLedger` — the boot-time budget check (FR-4.1/4.2; task T7.1).
//!
//! The ledger is the proof artifact behind the architecture's budget
//! claims: it names every region, sums only what is resident by
//! construction (F regions, per-scope fixed terms, Class-S caps — session
//! memory is *admission-controlled*, never summed: review M1), computes
//! the self-sizing frame default, shrinks toward the floor before
//! refusing, and refuses an over-committed machine **naming the offending
//! line**. The machine's RAM arrives through [`MachineMemory`] — Rule 4:
//! no component reads the clock or the hardware directly.

use std::fmt;
use std::sync::Arc;

/// The machine's RAM, as the runtime adapter reports it (Rule 4: injected,
/// never read by components). Tests fake it.
pub trait MachineMemory: Send + Sync {
    /// Total physical RAM, bytes. `None` = the host refuses to say (the
    /// ledger then requires an explicit frame size — self-sizing cannot
    /// run blind).
    fn machine_ram(&self) -> Option<u64>;
}

/// The real host's RAM (`sysconf(_SC_PHYS_PAGES) × page size`), provided
/// by the runtime adapter; kept here so tests and the composition root
/// share one definition. Falls back to `None` when the host refuses.
pub struct HostMemory;

impl MachineMemory for HostMemory {
    fn machine_ram(&self) -> Option<u64> {
        let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
        let page = unsafe { libc::sysconf(libc::_SC_PAGE_SIZE) };
        if pages <= 0 || page <= 0 {
            return None;
        }
        Some(pages as u64 * page as u64)
    }
}

/// What kind of region a ledger line is (FR-6.1's render classes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionKind {
    /// Fixed substrate (F): resident by construction.
    Fixed,
    /// Per-scope fixed terms: resident for every open scope.
    PerScope,
    /// Class-S cache caps: resident at cap.
    Cache,
    /// Session working memory: **admission-controlled, never summed**
    /// (review M1's law).
    Session,
    /// The frame regions (computed by the ledger itself).
    Frames,
    /// The ledger's own bookkeeping lines (FR-6.3's report rows).
    Ledger,
}

/// One ledger line: a named region with its cap.
#[derive(Debug, Clone)]
pub struct MemRegion {
    /// The line's name (refusals cite it).
    pub name: String,
    /// The render/report class.
    pub kind: RegionKind,
    /// The region's configured cap.
    pub cap_bytes: u64,
}

/// One NUMA node's frame allocation (computed or explicit).
#[derive(Debug, Clone)]
pub struct FrameAllocation {
    /// The NUMA node these frames live on.
    pub numa: u32,
    /// 8 KiB frame count.
    pub frames: u64,
    /// The region's bytes (hugepage-rounded).
    pub bytes: u64,
}

/// Why `check` refused — the offending line, named (L1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerError {
    /// The resident sum plus the (floored) frame regions exceeds the
    /// machine's safe budget. `line` names the offender.
    OverCommit {
        /// The ledger line that did not fit.
        line: String,
        /// The bytes that line asked for.
        requested_bytes: u64,
        /// The budget it was asked against.
        budget_bytes: u64,
    },
    /// Self-sizing cannot run (the machine refused to report RAM) and no
    /// explicit frame size was configured.
    NoMachineMemory,
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LedgerError::OverCommit { line, requested_bytes, budget_bytes } => write!(
                f,
                "memory ledger over-committed at line '{line}': {requested_bytes} bytes against a {budget_bytes}-byte budget"
            ),
            LedgerError::NoMachineMemory => {
                write!(f, "machine RAM unknown and no explicit frame size configured")
            }
        }
    }
}

impl std::error::Error for LedgerError {}

/// The checked ledger: consumed by the composition root to size pools and
/// reported by the sysview (FR-6.3). (Manual Debug: the machine trait
/// object is not `Debug`.)
pub struct MemLedger {
    machine: Arc<dyn MachineMemory>,
    safety_fraction: f64,
    frame_floor_fraction: f64,
    /// Component-registered non-frame regions.
    regions: Vec<MemRegion>,
    /// Frame allocations per NUMA (computed or explicit).
    frames: Vec<FrameAllocation>,
    /// Whether `frames` came from the self-sizing default (vs operator-
    /// pinned explicit sizes) — a blind machine can self-size only by
    /// refusing.
    frames_selfsized: bool,
    /// Session admission budget — recorded for the report and the accept
    /// path's meter, never part of the resident sum.
    session_budget_bytes: u64,
    /// Set by a successful `check`.
    resident_sum: u64,
}

impl fmt::Debug for MemLedger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemLedger")
            .field("safety_fraction", &self.safety_fraction)
            .field("frame_floor_fraction", &self.frame_floor_fraction)
            .field("regions", &self.regions)
            .field("frames", &self.frames)
            .field("session_budget_bytes", &self.session_budget_bytes)
            .field("resident_sum", &self.resident_sum)
            .finish()
    }
}

impl MemLedger {
    /// A ledger over `machine` with the FR-4.2 defaults (safety 0.90,
    /// floor 0.25 — overridable for tests).
    pub fn new(machine: Arc<dyn MachineMemory>) -> Self {
        MemLedger {
            machine,
            safety_fraction: 0.90,
            frame_floor_fraction: 0.25,
            regions: Vec::new(),
            frames: Vec::new(),
            frames_selfsized: false,
            session_budget_bytes: 0,
            resident_sum: 0,
        }
    }

    /// Registers a non-frame region (components receive their caps from
    /// here — Rule 3's composition-root duty).
    pub fn register_region(&mut self, name: &str, kind: RegionKind, cap_bytes: u64) {
        self.regions.push(MemRegion {
            name: name.to_string(),
            kind,
            cap_bytes,
        });
    }

    /// The session budget: recorded, reported, and handed to the accept
    /// path's meter — but **never summed** into the resident check (the
    /// M1 law this ledger exists to enforce).
    pub fn set_session_budget(&mut self, bytes: u64) {
        self.session_budget_bytes = bytes;
    }

    /// Explicit per-NUMA frame bytes (the operator-pinned path; rounding
    /// to 2 MiB multiples is the caller ledger's duty — see
    /// [`MemLedger::round_to_hugepage`]).
    pub fn set_explicit_frames(&mut self, per_numa_bytes: Vec<(u32, u64)>) {
        self.frames_selfsized = false;
        self.frames = per_numa_bytes
            .into_iter()
            .map(|(numa, bytes)| {
                let bytes = round_to_hugepage(bytes);
                FrameAllocation { numa, frames: bytes / PAGE_BYTES, bytes }
            })
            .collect();
    }

    /// The self-sizing default (FR-4.2): `(machine RAM × safety −
    /// resident) × 0.7`, split across NUMA nodes by core share, rounded
    /// down to 2 MiB multiples.
    pub fn set_selfsized_frames(&mut self, cores_per_numa: &[(u32, usize)]) {
        self.frames_selfsized = true;
        let resident = self.resident_by_construction();
        let budget = self.machine.machine_ram().unwrap_or(0);
        let safe_budget = ((budget as f64) * self.safety_fraction) as u64;
        let total_frames_bytes = (safe_budget.saturating_sub(resident) as f64 * 0.7) as u64;
        let total_cores: usize = cores_per_numa.iter().map(|(_, c)| *c).sum();
        self.frames = cores_per_numa
            .iter()
            .map(|&(numa, cores)| {
                let share = if total_cores == 0 {
                    total_frames_bytes
                } else {
                    total_frames_bytes * cores as u64 / total_cores as u64
                };
                let bytes = round_to_hugepage(share);
                FrameAllocation { numa, frames: bytes / PAGE_BYTES, bytes }
            })
            .collect();
    }

    /// The resident-by-construction sum: F regions + per-scope terms +
    /// Class-S caps. Session regions are **excluded** (admission is live).
    fn resident_by_construction(&self) -> u64 {
        self.regions
            .iter()
            .filter(|r| matches!(r.kind, RegionKind::Fixed | RegionKind::PerScope | RegionKind::Cache))
            .map(|r| r.cap_bytes)
            .sum::<u64>()
            + self.frames.iter().map(|f| f.bytes).sum::<u64>()
    }

    /// The boot check (L1): with explicit/selfsized frames in place,
    /// shrink the frame regions toward the floor if the machine is tight;
    /// refuse — naming the offending line — only when even the floor does
    /// not fit. Session memory is never in this arithmetic.
    pub fn check(&mut self) -> Result<(), LedgerError> {
        let ram = self.machine.machine_ram();
        let explicit = !self.frames_selfsized && !self.frames.is_empty();

        // The machine RAM drives the budget; a blind machine with explicit
        // frames passes (the operator pinned the sizes — nothing to
        // compare); a blind machine relying on self-sizing cannot run.
        let ram = match ram {
            Some(ram) => ram,
            None if explicit => {
                self.resident_sum = self.resident_by_construction();
                return Ok(());
            }
            None => return Err(LedgerError::NoMachineMemory),
        };
        let budget = ((ram as f64) * self.safety_fraction) as u64;
        let floor_bytes_per_pool =
            ((ram as f64) * self.frame_floor_fraction) as u64 / self.frames.len().max(1) as u64;

        // Shrink frames toward the floor FIRST (the floor is the frames'
        // own minimum — never a refusal line), then walk the named regions:
        // the FIRST region that does not fit against the post-shrink
        // budget is the offender L1 names.
        let non_frame: u64 = self
            .regions
            .iter()
            .filter(|r| matches!(r.kind, RegionKind::Fixed | RegionKind::PerScope | RegionKind::Cache))
            .map(|r| r.cap_bytes)
            .sum();
        let frames_total: u64 = self.frames.iter().map(|f| f.bytes).sum();
        if non_frame + frames_total > budget {
            let allowed = budget.saturating_sub(non_frame);
            let floor_total = floor_bytes_per_pool * self.frames.len().max(1) as u64;
            let target = allowed.max(floor_total);
            let scale = target as f64 / frames_total.max(1) as f64;
            for f in &mut self.frames {
                let bytes = round_to_hugepage(((f.bytes as f64) * scale) as u64);
                f.bytes = bytes;
                f.frames = bytes / PAGE_BYTES;
            }
        }

        let frames_total: u64 = self.frames.iter().map(|f| f.bytes).sum();
        let mut remaining = budget.saturating_sub(frames_total);
        let mut overflow_line: Option<String> = None;
        for r in &self.regions {
            if matches!(r.kind, RegionKind::Session) {
                continue; // admission-controlled, never summed (M1)
            }
            if r.cap_bytes > remaining {
                overflow_line = Some(r.name.clone());
                break;
            }
            remaining = remaining.saturating_sub(r.cap_bytes);
        }
        if let Some(line) = overflow_line {
            return Err(LedgerError::OverCommit {
                line,
                requested_bytes: non_frame + frames_total,
                budget_bytes: budget,
            });
        }
        // The frames themselves may still exceed the budget after the
        // floor clamp (a floor above the budget is a config defect).
        if non_frame + frames_total > budget {
            return Err(LedgerError::OverCommit {
                line: "frames (even at the floor)".to_string(),
                requested_bytes: non_frame + frames_total,
                budget_bytes: budget,
            });
        }

        self.resident_sum = non_frame + frames_total;
        Ok(())
    }

    /// Frames allocated on `numa` (FR-1.10's assigner consult). `None`
    /// when that NUMA has no frames.
    pub fn frames_per_numa(&self, numa: u32) -> Option<u64> {
        self.frames
            .iter()
            .find(|f| f.numa == numa)
            .map(|f| f.frames)
    }

    /// The report rows (FR-6.3): every region, the frame lines, the
    /// session budget (recorded, admission-controlled), and the resident
    /// sum the check blessed.
    pub fn report(&self) -> Vec<(String, RegionKind, u64)> {
        let mut rows: Vec<(String, RegionKind, u64)> = self
            .regions
            .iter()
            .map(|r| (r.name.clone(), r.kind, r.cap_bytes))
            .collect();
        for f in &self.frames {
            rows.push((format!("frames[numa={}]", f.numa), RegionKind::Frames, f.bytes));
        }
        rows.push((
            "session_budget (admission-controlled)".to_string(),
            RegionKind::Session,
            self.session_budget_bytes,
        ));
        rows.push((
            "RESIDENT SUM (checked)".to_string(),
            RegionKind::Ledger,
            self.resident_sum,
        ));
        rows
    }
}

/// The 2 MiB hugepage multiple the frame regions round to (FR-4.3).
pub const HUGEPAGE_BYTES: u64 = 2 * 1024 * 1024;
/// The page bytes frames are counted in.
pub const PAGE_BYTES: u64 = 8 * 1024;

/// Rounds `bytes` down to a 2 MiB multiple (FR-4.2's self-sizing law;
/// explicit sizes round here too so the hugepage advice always sees
/// aligned regions).
pub fn round_to_hugepage(bytes: u64) -> u64 {
    (bytes / HUGEPAGE_BYTES) * HUGEPAGE_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedRam(u64);
    impl MachineMemory for FixedRam {
        fn machine_ram(&self) -> Option<u64> {
            Some(self.0)
        }
    }
    struct BlindMachine;
    impl MachineMemory for BlindMachine {
        fn machine_ram(&self) -> Option<u64> {
            None
        }
    }

    // **L1**: an over-committed config fails naming the offending line; a
    // tight-but-legal config passes.
    #[test]
    fn ledger_refuses_overcommit_naming_the_line() {
        let mut ledger = MemLedger::new(Arc::new(FixedRam(4 * 1024 * 1024 * 1024))); // 4 GiB
        ledger.set_explicit_frames(vec![(0, 2 * 1024 * 1024 * 1024), (1, 1024 * 1024 * 1024)]);
        ledger.register_region("plan_cache", RegionKind::Cache, 3 * 1024 * 1024 * 1024); // blows the rest
        let err = ledger.check().expect_err("over-commit refuses");
        match err {
            LedgerError::OverCommit { line, .. } => assert_eq!(line, "plan_cache", "the line is named"),
            other => panic!("unexpected error: {other:?}"),
        }

        // Tight but legal: the same frames, a cache that fits.
        let mut ledger = MemLedger::new(Arc::new(FixedRam(4 * 1024 * 1024 * 1024)));
        ledger.set_explicit_frames(vec![(0, 2 * 1024 * 1024 * 1024), (1, 1024 * 1024 * 1024)]);
        ledger.register_region("plan_cache", RegionKind::Cache, 512 * 1024 * 1024);
        ledger.check().expect("tight-but-legal passes");
    }

    // **FR-4.2**: the self-sizing default shrinks toward the floor on a
    // tight machine and refuses only below the floor.
    #[test]
    fn selfsizing_shrinks_to_the_floor_before_refusing() {
        // 8 GiB machine: resident small, frames self-size.
        let mut ledger = MemLedger::new(Arc::new(FixedRam(8 * 1024 * 1024 * 1024)));
        ledger.set_selfsized_frames(&[(0, 4), (1, 4)]);
        ledger.check().expect("healthy machine self-sizes");
        let f0 = ledger.frames_per_numa(0).expect("numa 0 has frames");
        let f1 = ledger.frames_per_numa(1).expect("numa 1 has frames");
        assert_eq!(f0, f1, "equal core shares split equally");
        // 0.9×8G × 0.7 ≈ 5.0G per the formula; frames are hugepage-rounded.
        assert!(f0 * PAGE_BYTES <= 6 * 1024 * 1024 * 1024, "within the formula's order");

        // 1 GiB machine with a 950 MiB cache: frames shrink toward the
        // floor, and the cache still does not fit → refuse naming the
        // cache (the region walk's offender, L1).
        let mut ledger = MemLedger::new(Arc::new(FixedRam(1024 * 1024 * 1024)));
        ledger.register_region("plan_cache", RegionKind::Cache, 950 * 1024 * 1024);
        ledger.set_selfsized_frames(&[(0, 2)]);
        let err = ledger.check().expect_err("floor cannot save this");
        let line = match &err {
            LedgerError::OverCommit { line, .. } => line.clone(),
            other => panic!("unexpected error: {other:?}"),
        };
        assert_eq!(line, "plan_cache", "refusal names the line");
    }

    // **The M1 law**: session memory is admission-controlled, never summed
    // — a huge session budget never breaks the boot check.
    #[test]
    fn session_budget_never_enters_the_resident_sum() {
        let mut ledger = MemLedger::new(Arc::new(FixedRam(2 * 1024 * 1024 * 1024)));
        ledger.set_selfsized_frames(&[(0, 2)]);
        ledger.set_session_budget(64 * 1024 * 1024 * 1024); // 64 GiB of caps on a 2 GiB machine
        ledger.check().expect("sessions are live-admission, not a boot term");
        let report = ledger.report();
        assert!(report
            .iter()
            .any(|(name, kind, _)| name.contains("session_budget") && *kind == RegionKind::Session));
    }

    // A blind machine (RAM unknown) with no explicit frames refuses —
    // self-sizing cannot run blind (FR-4.1).
    #[test]
    fn blind_machine_requires_explicit_frames() {
        let mut ledger = MemLedger::new(Arc::new(BlindMachine));
        ledger.set_selfsized_frames(&[(0, 2)]);
        let err = ledger.check().expect_err("blind self-sizing refuses");
        assert_eq!(err, LedgerError::NoMachineMemory);

        // Explicit frames on a blind machine: nothing to compare against —
        // the check passes (the operator pinned the sizes; the ledger
        // records them).
        let mut ledger = MemLedger::new(Arc::new(BlindMachine));
        ledger.set_explicit_frames(vec![(0, 256 * 1024 * 1024)]);
        ledger.check().expect("explicit frames need no machine RAM");
    }

    // The hugepage rounding law (FR-4.3's shape): frame regions land on
    // 2 MiB multiples.
    #[test]
    fn frame_rounding_is_hugepage_exact() {
        assert_eq!(round_to_hugepage(3 * 1024 * 1024 + 7), 2 * 1024 * 1024);
        assert_eq!(round_to_hugepage(2 * 1024 * 1024), 2 * 1024 * 1024);
        assert_eq!(round_to_hugepage(1024 * 1024), 0, "below one hugepage rounds to zero");
    }
}
