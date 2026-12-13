//! `PageSource`: compute reads pages (§4.5). A page comes back exactly as
//! of an LSN — every record for it below `at_lsn` applied, none at or
//! above (§4.5 promise 1, S17's end-LSN rule). Commits never wait on this
//! contract; only a cache miss pays it.

use cascade_types::{Lsn, LocalBoxFuture, ScopeId};

use crate::error::StoreError;
use crate::types::{PageImage, PageKey, ReaderId};
use crate::OpCtx;

/// The page store's read face (§4.5).
pub trait PageSource: Send + Sync {
    /// The page exactly as of `at_lsn`: every record for the page with an
    /// LSN below `at_lsn` is applied, and none at or above it. The
    /// returned image's page LSN is at or below `at_lsn` (§4.5 promise 1).
    fn get_page<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        page: PageKey,
        at_lsn: Lsn,
    ) -> LocalBoxFuture<'a, Result<PageImage, StoreError>>;

    /// Every page on disk reflects the log up to here.
    fn materialized_lsn(&self, scope: ScopeId) -> Result<Lsn, StoreError>;

    /// The oldest `at_lsn` this page store can still serve for the scope:
    /// any request at or above it succeeds (§4.5 promise 5). Without page
    /// versions (v1) only the newest image of each page is held, so this
    /// is the LSN through which those images are complete, in memory or on
    /// disk — at or above [`materialized_lsn`](Self::materialized_lsn),
    /// since a page changed since the last flush is held only in memory.
    /// A request below it is served only if the image's page LSN is at or
    /// below `at_lsn`, and fails with `TooOld` otherwise; a leader, whose
    /// requests move forward with its own writes, never sees `TooOld`.
    fn oldest_readable_lsn(&self, scope: ScopeId) -> Result<Lsn, StoreError>;

    /// A reader promises it will not ask for pages below `lsn`. The page
    /// store may discard page versions below the minimum over all readers
    /// (§4.5). A floor below
    /// [`oldest_readable_lsn`](Self::oldest_readable_lsn) is refused with
    /// `TooOld { oldest }` and records nothing — a reader that
    /// needs older data must resync. `ReaderId(0)` is reserved (it names
    /// the store's own persisted promise in
    /// [`read_floor_holders`](Self::read_floor_holders)) and is refused.
    fn set_read_floor<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        reader: ReaderId,
        lsn: Lsn,
    ) -> LocalBoxFuture<'a, Result<(), StoreError>>;

    /// The reader leaves: its floor is forgotten, and the oldest readable
    /// LSN may rise as a result. An unknown reader is a no-op.
    fn release_read_floor<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        reader: ReaderId,
    ) -> LocalBoxFuture<'a, Result<(), StoreError>>;

    /// Every registered floor of the scope, each with how far that reader
    /// is behind the ingested LSN — the surface an operator reads to
    /// free page-version space by releasing stuck readers.
    fn read_floor_holders(&self, scope: ScopeId) -> Result<Vec<ReaderFloor>, StoreError>;
}

/// One registered reader's floor (§4.5): the oldest LSN the reader may
/// still ask for, and how far behind it is.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReaderFloor {
    pub reader: ReaderId,
    /// The reader's registered floor.
    pub lsn: Lsn,
    /// `ingested − lsn`, saturating.
    pub lag_bytes: u64,
}

impl ReaderFloor {
    /// A holders-report entry. `lag_bytes` is `ingested − lsn`, saturating.
    pub fn new(reader: ReaderId, lsn: Lsn, ingested: Lsn) -> Self {
        Self {
            reader,
            lsn,
            lag_bytes: ingested.0.saturating_sub(lsn.0),
        }
    }
}

/// The scope's durable LSN as compute sees it (§12.5): the end of the
/// scope's contiguous durable log prefix, published by the log store and
/// read by the page cache. The cache fetches an evicted page at this LSN
/// (a leader; a follower or read replica fetches at its applied LSN — the
/// managed service, later) and never evicts a page whose page LSN is
/// above it, because the page store may not have its changes yet.
///
/// A narrow, dyn-compatible *view* so the page cache never depends on the
/// log store — the same split as [`PageSource`]. The authoritative
/// implementation is the log store's own `LogSink::durable_lsn`; this
/// trait carries the published number to consumers that must not hold a
/// log handle. Monotone by construction: the durable prefix only grows.
pub trait DurableLsn: Send + Sync {
    /// The end of the scope's contiguous durable prefix, right now.
    /// Infallible — a view over published state; log failures surface on
    /// the log path (§8.1), not here.
    fn durable_lsn(&self, scope: ScopeId) -> Lsn;
}
