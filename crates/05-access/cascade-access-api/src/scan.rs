//! Scan types (access-api design §5.5).

use crate::locator::RowLocator;
use crate::row::RowRef;

/// One scan-yielded row: the projected values and where the version lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRow {
    /// The projected columns.
    pub row: RowRef,
    /// The row version's locator.
    pub loc: RowLocator,
}

/// Scan direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Ascending.
    Forward,
    /// Descending (ordered scans only).
    Backward,
}

/// Sequential-scan options.
#[derive(Debug, Clone)]
pub struct SeqScanOpts {
    /// Which way to walk.
    pub dir: Direction,
    /// An engine-private resume position, when resuming a suspended scan.
    pub resume: Option<ResumeHint>,
    /// Reserved for the serializable-isolation design; carries nothing in
    /// this milestone.
    pub ssi: Option<SsiReporter>,
    /// Pages one `next` may read before it yields to the reactor. 0 means
    /// the engine's default.
    pub page_budget: u32,
}

impl Default for SeqScanOpts {
    fn default() -> Self {
        SeqScanOpts {
            dir: Direction::Forward,
            resume: None,
            ssi: None,
            page_budget: 0,
        }
    }
}

/// Index-scan options.
#[derive(Debug, Clone)]
pub struct IndexScanOpts {
    /// Which way to walk.
    pub dir: Direction,
    /// Serve rows from index entries alone (entries carry their own
    /// visibility).
    pub index_only: bool,
    /// Reserved for the serializable-isolation design.
    pub ssi: Option<SsiReporter>,
    /// Pages one `next` may read before it yields.
    pub page_budget: u32,
}

/// The rescan bindings: for an index scan, a new key range; `None` keeps the
/// old one (access layer §6.8).
#[derive(Debug, Clone, Default)]
pub struct ScanParams {
    /// The new range, when the scan is re-bound.
    pub range: Option<cascade_pgtypes::KeyRange>,
}

/// An engine-private scan position (C4). Opaque; the engine creates it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeHint(pub(crate) Box<[u8]>);

impl ResumeHint {
    /// Engines construct resume hints through this hidden constructor.
    #[doc(hidden)]
    pub fn engine_new(bytes: Box<[u8]>) -> Self {
        ResumeHint(bytes)
    }

    /// The hint's bytes (engine-private format).
    #[doc(hidden)]
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

/// Reserved for the serializable-isolation design. Carries nothing in this
/// milestone.
#[derive(Debug, Clone, Default)]
pub struct SsiReporter {
    _reserved: (),
}
