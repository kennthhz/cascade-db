//! `MemConfig` — the memory config surface (FR-4.1–4.4; task T7.2).
//! Product §4.1's law: settings exist for limits and policy, not health —
//! operators set fractions and caps, never byte counts they must derive.

/// The memory configuration. Every default here is asserted by test
/// (`config_defaults_match_the_design`) — the ledger's worked example and
/// the design §9 table are the authority.
#[derive(Debug, Clone)]
pub struct MemConfig {
    /// Explicit frame bytes per NUMA; `None` → self-size (FR-4.2).
    pub frame_fraction: Option<f64>,
    /// Shrink-to-floor fraction of RAM (the self-sizing default's floor).
    pub frame_floor_fraction: f64,
    /// The boot check's safety fraction of machine RAM.
    pub ledger_safety: f64,
    /// Per-scope undurable-page cap (FR-2.4's write backpressure).
    pub undurable_cap_pages: u64,
    /// The seam's wait bound, in group-commit budgets (×10 ≈ 20 ms with
    /// the 2 ms budget).
    pub undurable_wait_group_commits: u32,
    /// The statement arena cap (product §8.1's per-tier values arrive with
    /// the governor).
    pub statement_arena_cap: u64,
    /// Per-session state cap.
    pub session_state_cap: u64,
    /// The session budget (live admission at accept, FR-5.4) — 16 GiB so
    /// 50,000 sessions at the full 256 KiB cap fit with headroom
    /// (review R2-M4).
    pub session_budget: u64,
    /// Arena chunk size (per-core pool).
    pub chunk_size: u32,
    /// Guard-buffer pool depth per core.
    pub guard_pool_depth: u32,
    /// `MADV_HUGEPAGE` on the frame mapping (decision M-6: off by
    /// default, kept until measured).
    pub hugepage_madvise: bool,
}

impl Default for MemConfig {
    fn default() -> Self {
        MemConfig {
            frame_fraction: None,
            frame_floor_fraction: 0.25,
            ledger_safety: 0.90,
            undurable_cap_pages: 1_024,
            undurable_wait_group_commits: 10,
            statement_arena_cap: 1024 * 1024,
            session_state_cap: 256 * 1024,
            session_budget: 16 * 1024 * 1024 * 1024,
            chunk_size: 64 * 1024,
            guard_pool_depth: 64,
            hugepage_madvise: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // L2's defaults half: every field's default matches the design §9
    // table (memory-v1-design.md).
    #[test]
    fn config_defaults_match_the_design() {
        let c = MemConfig::default();
        assert_eq!(c.frame_fraction, None);
        assert!((c.frame_floor_fraction - 0.25).abs() < f64::EPSILON);
        assert!((c.ledger_safety - 0.90).abs() < f64::EPSILON);
        assert_eq!(c.undurable_cap_pages, 1_024);
        assert_eq!(c.undurable_wait_group_commits, 10);
        assert_eq!(c.statement_arena_cap, 1024 * 1024);
        assert_eq!(c.session_state_cap, 256 * 1024);
        assert_eq!(c.session_budget, 16 * 1024 * 1024 * 1024);
        assert_eq!(c.chunk_size, 64 * 1024);
        assert_eq!(c.guard_pool_depth, 64);
        assert!(!c.hugepage_madvise, "M-6: off by default");
        // The FR-4.4 arithmetic: the budget admits the full 50,000-session
        // budget at the full cap (review R2-M4).
        assert!(
            c.session_budget >= 50_000 * c.session_state_cap,
            "the budget admits 50k sessions at full cap"
        );
    }
}
