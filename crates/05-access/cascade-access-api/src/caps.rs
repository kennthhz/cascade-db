//! Engine capabilities and statistics (access-api design §5.6).

/// Capabilities for the planner. Correctness never depends on them: a plan
/// that needs a capability the engine lacks must not be chosen, but a row
/// read is correct on every engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AmCapabilities {
    /// Scans can return rows in key order.
    pub ordered_scans: bool,
    /// Scans support mark/restore (merge joins).
    pub mark_restore: bool,
    /// Index-only scans work (entries carry their own visibility).
    pub index_only: bool,
    /// `count(*)` has a fast path.
    pub count_star_fast: bool,
}

/// The table statistics the planner reads (§11: the exact shape is the
/// planner's design's call; this is the MVP cut).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TableStats {
    /// The engine's row estimate.
    pub row_estimate: f64,
    /// The fraction of versions that are dead.
    pub dead_fraction: f32,
    /// Free pages the engine knows of.
    pub free_pages: u32,
}

/// One maintenance step's budget (access layer §11.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// The pages one step may touch.
    pub pages: u32,
}

/// One maintenance step's progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// More work remains.
    pub more: bool,
}
